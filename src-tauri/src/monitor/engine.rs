//! 单次采集循环：条件请求 → 304/哈希短路 → 解析归一化 → 空结果/数量骤降拒绝 →
//! 事务内 diff 出事件 → 落库并更新游标。
//! 与旧版 collector.py 行为对齐；6 段重复的"计数→record_poll→meta_set→return"
//! 收敛为一个 finish_poll 收尾函数。

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use std::time::Instant;

use sha2::{Digest, Sha256};

use crate::config::ConfigStore;
use crate::model::{CollectResult, StatusEvent, utcnow_iso};
use crate::monitor::diff;
use crate::monitor::normalize;
use crate::provider::{FetchOutcome, SourceProvider};
use crate::store::{catalog, events, meta, polls, source_history, watchlist, Database};

/// 引擎对 UI 的出站口抽象（引擎不感知 Tauri；测试注入假 sink）
pub trait StatusSink: Send + Sync {
    fn emit(&self, event: StatusEvent);
}

/// Windows 原生通知出口抽象（alerts 不感知 Tauri；测试注入假实现）
pub trait Notifier: Send + Sync {
    fn notify(&self, title: &str, body: &str) -> Result<(), String>;
}

/// 一次构造、全应用共享的依赖上下文（手工依赖注入容器）
pub struct CollectCtx {
    pub config: Arc<ConfigStore>,
    pub db: Arc<Database>,
    pub provider: Arc<dyn SourceProvider>,
    pub sink: Arc<dyn StatusSink>,
    /// 告警通道复用的 HTTP 客户端
    pub http: reqwest::Client,
    /// Windows 原生通知出口（windows 告警通道用）
    pub notifier: Arc<dyn Notifier>,
}

/// 已落库、待告警处理的事件
#[derive(Debug, Clone)]
pub struct PendingEvent {
    pub event_id: i64,
    pub product_id: i64,
    pub event_type: crate::model::EventType,
    pub created_at: String,
}

/// 未变化/失败路径的统一收尾：落 polls 行 + meta 游标，返回 CollectResult。
/// `new_cursors` 为 Some 时把这次响应里的游标写入 meta（304/哈希命中路径），没带的写空串。
#[allow(clippy::too_many_arguments)]
fn finish_poll(
    db: &Database,
    fetched_at: &str,
    duration_ms: u128,
    http_status: Option<i64>,
    counts: Option<(i64, i64, i64)>,
    etag: Option<&str>,
    last_modified: Option<&str>,
    error: Option<&str>,
    new_cursors: Option<(&Option<String>, &Option<String>)>,
) -> CollectResult {
    let record = polls::PollRecord {
        fetched_at,
        http_status,
        changed: false,
        total: counts.map(|c| c.0),
        ok: counts.map(|c| c.1),
        oos: counts.map(|c| c.2),
        duration_ms: duration_ms as i64,
        etag,
        last_modified,
        error,
    };
    if let Err(e) = db.record_poll(&record) {
        tracing::warn!("记录采集结果失败: {e}");
    }
    if let Err(e) = db.meta_set("last_checked", fetched_at) {
        tracing::warn!("更新 last_checked 失败: {e}");
    }
    if let Err(e) = db.meta_set("last_error", error.unwrap_or("")) {
        tracing::warn!("更新 last_error 失败: {e}");
    }
    if let Some((etag, lm)) = new_cursors {
        // 版本标记以这次响应为准，没带就清空
        let _ = db.meta_set("etag", etag.as_deref().unwrap_or(""));
        let _ = db.meta_set("last_modified", lm.as_deref().unwrap_or(""));
    }
    CollectResult {
        ok: error.is_none(),
        not_modified: http_status == Some(304),
        changed: false,
        http_status: http_status.map(|s| s as u16),
        fetched_at: Some(fetched_at.to_string()),
        duration_ms: duration_ms as i64,
        total: counts.map(|c| c.0),
        ok_count: counts.map(|c| c.1),
        oos_count: counts.map(|c| c.2),
        error: error.map(str::to_string),
        ..Default::default()
    }
}

fn current_counts(db: &Database) -> Option<(i64, i64, i64)> {
    db.counts().ok().map(|c| (c.total, c.ok, c.oos))
}

/// 库里的版本标记；空串等于没有（数据源不返回版本标记时存的是空串）
fn stored_cursor(db: &Database, key: &str) -> Option<String> {
    db.meta_get(key).ok().flatten().filter(|v| !v.is_empty())
}

/// 执行一次采集。返回 (结果, 待告警事件)。
pub async fn run_collect_cycle(ctx: &CollectCtx, force: bool) -> (CollectResult, Vec<PendingEvent>) {
    let started = Instant::now();
    let fetched_at = utcnow_iso();
    let cfg = ctx.config.read();
    // 升级后的第一轮采集：旧记录还没认领，这一轮必须真的取、真的进事务
    let settling = ctx.db.meta_get("identity_settled").ok().flatten().as_deref() == Some("0");

    let (etag, last_modified) = if force || settling {
        (None, None)
    } else {
        (
            stored_cursor(&ctx.db, "etag"),
            stored_cursor(&ctx.db, "last_modified"),
        )
    };

    // 1. 拉取
    let outcome = match ctx
        .provider
        .fetch(
            &cfg.source_url,
            &cfg.request,
            etag.as_deref(),
            last_modified.as_deref(),
        )
        .await
    {
        Ok(o) => o,
        Err(e) => {
            let msg = e.to_string();
            tracing::warn!("采集失败：{msg}");
            return (
                finish_poll(
                    &ctx.db,
                    &fetched_at,
                    started.elapsed().as_millis(),
                    None,
                    current_counts(&ctx.db),
                    etag.as_deref(),
                    last_modified.as_deref(),
                    Some(&msg),
                    None,
                ),
                vec![],
            );
        }
    };

    // 2. 304 短路
    let (text, resp_etag, resp_lm) = match outcome {
        FetchOutcome::NotModified {
            etag,
            last_modified,
        } => {
            tracing::debug!("数据未变化（304）");
            return (
                finish_poll(
                    &ctx.db,
                    &fetched_at,
                    started.elapsed().as_millis(),
                    Some(304),
                    current_counts(&ctx.db),
                    etag.as_deref(),
                    last_modified.as_deref(),
                    None,
                    Some((&etag, &last_modified)),
                ),
                vec![],
            );
        }
        FetchOutcome::Modified {
            text,
            etag,
            last_modified,
        } => (text, etag, last_modified),
    };

    // 3. 内容哈希短路
    let content_hash = {
        let mut hasher = Sha256::new();
        hasher.update(text.as_bytes());
        format!("{:x}", hasher.finalize())
    };
    if !force && !settling
        && ctx.db.meta_get("content_hash").ok().flatten().as_deref() == Some(content_hash.as_str())
    {
        tracing::debug!("内容哈希未变化，跳过 diff");
        return (
            finish_poll(
                &ctx.db,
                &fetched_at,
                started.elapsed().as_millis(),
                Some(200),
                current_counts(&ctx.db),
                resp_etag.as_deref(),
                resp_lm.as_deref(),
                None,
                Some((&resp_etag, &resp_lm)),
            ),
            vec![],
        );
    }

    // 4. 解析 + 归一化
    let snapshot = match ctx.provider.parse(&text).map(|payload| normalize::normalize(&payload)) {
        Ok(s) => s,
        Err(e) => {
            let msg = e.to_string();
            tracing::error!("解析失败：{msg}");
            return (
                finish_poll(
                    &ctx.db,
                    &fetched_at,
                    started.elapsed().as_millis(),
                    Some(200),
                    current_counts(&ctx.db),
                    etag.as_deref(),
                    last_modified.as_deref(),
                    Some(&msg),
                    None,
                ),
                vec![],
            );
        }
    };

    // 5. 空结果 / 数量骤降拒绝（避免误判全部下架）。一款上游商品算一个身份
    let groups = group_by_source_id(&snapshot.products);
    if groups.is_empty() {
        return refuse(
            &ctx.db,
            &fetched_at,
            started,
            &etag,
            &last_modified,
            "解析结果为空，已拒绝本次更新（避免误判全部下架）",
        );
    }
    // 分母用本轮之前的在用数：下线的行只增不删，拿全表行数比的话总有一天每轮都被拒。
    // 升级后的第一轮不判（见上）
    let previous_active = ctx.db.active_product_count().unwrap_or(0);
    if !settling && previous_active > 0 && (groups.len() as i64) < previous_active / 2 {
        return refuse(
            &ctx.db,
            &fetched_at,
            started,
            &etag,
            &last_modified,
            &format!(
                "套餐数量异常下降（{previous_active} -> {}），已拒绝本次更新（避免误判全部下架）",
                groups.len()
            ),
        );
    }

    // 6. 事务内 diff + 落库
    let is_first = ctx.db.meta_get("initialized").ok().flatten().as_deref() != Some("1")
        && previous_active == 0;
    let mut pending: Vec<PendingEvent> = Vec::new();
    let mut added: i64 = 0;

    let tx_outcome = ctx.db.with_tx(|tx| {
        // 首次入库、升级后的第一轮：新品照常入库但不发新品事件
        apply_snapshot(
            tx,
            &snapshot,
            &groups,
            &fetched_at,
            is_first || settling,
            &mut pending,
            &mut added,
        )?;
        let removed = catalog::mark_inactive(tx, &fetched_at)?;
        // 升级后第一轮的关注检查，和"第一轮完成"标记在同一个事务里落库
        if settling {
            let lost = watchlist::settle_watch_check(tx, &fetched_at)?;
            if !lost.is_empty() {
                tracing::info!("升级后有 {} 个关注的商品没找回", lost.len());
            }
            meta::set(tx, "identity_settled", "1")?;
        }
        source_history::upsert(tx, &snapshot.history)?;
        let (total, ok_count, oos_count) = catalog::snapshot_counts(tx)?;
        let duration = started.elapsed().as_millis();
        let changed_any = !pending.is_empty() || added > 0 || removed > 0;

        polls::record(
            tx,
            &polls::PollRecord {
                fetched_at: &fetched_at,
                http_status: Some(200),
                changed: changed_any,
                total: Some(total),
                ok: Some(ok_count),
                oos: Some(oos_count),
                duration_ms: duration as i64,
                etag: resp_etag.as_deref(),
                last_modified: resp_lm.as_deref(),
                error: None,
            },
        )?;
        meta::set(tx, "initialized", "1")?;
        meta::set(tx, "last_checked", &fetched_at)?;
        meta::set(tx, "last_success", &fetched_at)?;
        meta::set(tx, "last_error", "")?;
        meta::set(tx, "content_hash", &content_hash)?;
        // 版本标记以这次响应为准，没带就清空
        meta::set(tx, "etag", resp_etag.as_deref().unwrap_or(""))?;
        meta::set(tx, "last_modified", resp_lm.as_deref().unwrap_or(""))?;
        if changed_any {
            meta::set(tx, "last_data_change", &fetched_at)?;
        }
        Ok((total, ok_count, oos_count, removed, changed_any))
    });

    match tx_outcome {
        Ok((total, ok_count, oos_count, removed, changed_any)) => {
            let duration_ms = started.elapsed().as_millis();
            if changed_any {
                tracing::info!(
                    "采集完成：{total} 款，有货 {ok_count}，售罄 {oos_count}，新增 {added}，下线 {removed}，事件 {}",
                    pending.len()
                );
            }
            (
                CollectResult {
                    ok: true,
                    changed: changed_any,
                    http_status: Some(200),
                    fetched_at: Some(fetched_at),
                    duration_ms: duration_ms as i64,
                    total: Some(total),
                    ok_count: Some(ok_count),
                    oos_count: Some(oos_count),
                    added: Some(added),
                    removed: Some(removed),
                    events: Some(pending.len() as i64),
                    ..Default::default()
                },
                pending,
            )
        }
        Err(e) => {
            let msg = format!("数据库写入失败: {e}");
            tracing::error!("{msg}");
            (
                finish_poll(
                    &ctx.db,
                    &fetched_at,
                    started.elapsed().as_millis(),
                    Some(200),
                    current_counts(&ctx.db),
                    etag.as_deref(),
                    last_modified.as_deref(),
                    Some(&msg),
                    None,
                ),
                vec![],
            )
        }
    }
}

/// 拒绝更新路径（空结果 / 数量骤降）：错误级日志 + 常规失败收尾
fn refuse(
    db: &Database,
    fetched_at: &str,
    started: Instant,
    etag: &Option<String>,
    last_modified: &Option<String>,
    message: &str,
) -> (CollectResult, Vec<PendingEvent>) {
    tracing::error!("{message}");
    (
        finish_poll(
            db,
            fetched_at,
            started.elapsed().as_millis(),
            Some(200),
            current_counts(db),
            etag.as_deref(),
            last_modified.as_deref(),
            Some(message),
            None,
        ),
        vec![],
    )
}

/// 一组本轮商品的去向：ById / Adopted 带库中行的下标，New = 新品
#[derive(Debug, Clone, Copy, PartialEq)]
enum Disposition {
    ById(usize),
    Adopted(usize),
    New,
}

/// 按上游编号分组；BTreeMap 让组的顺序与上游无关
fn group_by_source_id(
    products: &[normalize::ProductDraft],
) -> BTreeMap<&str, Vec<&normalize::ProductDraft>> {
    let mut groups: BTreeMap<&str, Vec<&normalize::ProductDraft>> = BTreeMap::new();
    for product in products {
        groups.entry(product.source_id.as_str()).or_default().push(product);
    }
    groups
}

/// 五项认领的键：商家键、系列键、商品名、地区、购买链接
fn five_key(
    vendor_key: &str,
    series_key: &str,
    name: &str,
    region: &str,
    buy_url: &str,
) -> [String; 5] {
    [vendor_key.into(), series_key.into(), name.into(), region.into(), buy_url.into()]
}

/// 三项认领的键：商家键、系列键、商品名
fn triple_key(vendor_key: &str, series_key: &str, name: &str) -> [String; 3] {
    [vendor_key.into(), series_key.into(), name.into()]
}

/// 一遍认领：去向还是 New 的组、还没被占用的行，各按给定的键归堆；
/// 某个键恰好一组、恰好一行（且 `eligible` 认可这个键）才认领。返回这次认领的 (组下标, 行下标)
fn claim<K, FG, FR>(
    groups: &[(&str, &normalize::ProductDraft)],
    rows: &[catalog::ProductRow],
    out: &mut [Disposition],
    row_used: &mut [bool],
    group_key: FG,
    row_key: FR,
    eligible: impl Fn(&K) -> bool,
) -> Vec<(usize, usize)>
where
    K: Eq + std::hash::Hash,
    FG: Fn(&normalize::ProductDraft) -> K,
    FR: Fn(&catalog::ProductRow) -> K,
{
    let mut row_buckets: HashMap<K, Vec<usize>> = HashMap::new();
    for (ri, row) in rows.iter().enumerate() {
        if !row_used[ri] {
            row_buckets.entry(row_key(row)).or_default().push(ri);
        }
    }
    let mut group_buckets: HashMap<K, Vec<usize>> = HashMap::new();
    for (gi, (_, product)) in groups.iter().enumerate() {
        if out[gi] == Disposition::New {
            group_buckets.entry(group_key(product)).or_default().push(gi);
        }
    }
    let mut claimed = Vec::new();
    for (key, gis) in group_buckets {
        let [gi] = gis[..] else { continue };
        if !eligible(&key) {
            continue;
        }
        let Some([ri]) = row_buckets.get(&key).map(Vec::as_slice) else {
            continue;
        };
        out[gi] = Disposition::Adopted(*ri);
        row_used[*ri] = true;
        claimed.push((gi, *ri));
    }
    claimed
}

/// 三遍认：编号 → 五项 → 三项。后两遍都只在本轮还没对上的组和行之间进行，
/// 且要求"恰好一组对恰好一行"；一行最多被对上或认领一次。
/// 三项那一遍还要求这个三元组本轮总共只来了一组：同名多款不走三项认领，
/// 否则同名组里新增的一款会接到库中同名的另一条旧记录上
fn match_round<'a>(
    groups: &[(&'a str, &'a normalize::ProductDraft)],
    rows: &'a [catalog::ProductRow],
) -> Vec<Disposition> {
    let mut out = vec![Disposition::New; groups.len()];
    let mut row_used = vec![false; rows.len()];

    // 1. 按编号：库里的编号唯一，天然一对一
    let by_source: HashMap<&str, usize> =
        rows.iter().enumerate().map(|(i, r)| (r.source_id.as_str(), i)).collect();
    for (gi, (source_id, _)) in groups.iter().enumerate() {
        if let Some(&ri) = by_source.get(source_id) {
            out[gi] = Disposition::ById(ri);
            row_used[ri] = true;
        }
    }

    // 2. 按五项认领
    for (gi, ri) in claim(
        groups,
        rows,
        &mut out,
        &mut row_used,
        |p| five_key(&p.vendor_key, &p.series_key, &p.name, &p.region, &p.buy_url),
        |r| five_key(&r.vendor_key, &r.series_key, &r.name, &r.region, &r.buy_url),
        |_| true,
    ) {
        tracing::info!(
            "按五项认领：{}/{} 旧编号 {} → 新编号 {}",
            rows[ri].vendor_key,
            rows[ri].name,
            rows[ri].source_id,
            groups[gi].0
        );
    }

    // 3. 按三项认领：本轮每个三元组来了几组（数全部组，不只是还没对上的）
    let mut triple_all: HashMap<[String; 3], usize> = HashMap::new();
    for (_, product) in groups {
        *triple_all
            .entry(triple_key(&product.vendor_key, &product.series_key, &product.name))
            .or_default() += 1;
    }
    for (gi, ri) in claim(
        groups,
        rows,
        &mut out,
        &mut row_used,
        |p| triple_key(&p.vendor_key, &p.series_key, &p.name),
        |r| triple_key(&r.vendor_key, &r.series_key, &r.name),
        |key| triple_all.get(key) == Some(&1),
    ) {
        tracing::info!(
            "按三项认领：{}/{} 旧编号 {} → 新编号 {}",
            rows[ri].vendor_key,
            rows[ri].name,
            rows[ri].source_id,
            groups[gi].0
        );
    }
    out
}

/// 固定顺序的排序键：先比（购买链接, 地区, 价格文本），三项都相同再比落库内容的指纹。
/// 这样选取不依赖上游顺序；连指纹都相同则两款落库内容一致，取哪个都一样
fn sort_key(p: &normalize::ProductDraft) -> (String, String, String, String) {
    (
        p.buy_url.clone(),
        p.region.clone(),
        p.price.clone(),
        stored_fingerprint(p),
    )
}

/// 排序键打平时的次级比较键：除身份与排序键前三项外，所有会写进 products 的字段。
/// 字段顺序决定平局时选谁（库存状态排最后、"0" 在前，即只差库存时选售罄那款），调整顺序会改变选取结果；
/// 以后给 products 新增落库字段时要同步这里
fn stored_fingerprint(p: &normalize::ProductDraft) -> String {
    [
        p.series_name.clone(),
        format!("{:?}", p.price_usd),
        p.region_cn.clone(),
        p.region_flag.clone(),
        p.unit.clone(),
        p.spec_json.clone(),
        p.route.clone(),
        p.ip_attr.clone(),
        p.promo.clone(),
        p.promo_exp.clone(),
        p.blog_url.clone(),
        p.buy_mode.clone(),
        p.order_text.clone(),
        p.status.to_string(),
    ]
    .join("\u{1f}")
}

/// 同一编号来了多款（上游把一个编号用在两款上，或旧文件地址下同地区同名的两款）：一个编号只有一行。
/// 组里唯一 → 它；库里已有这个编号的行 → 五项都和它相同的那款，保持延续；
/// 其余按固定顺序取第一（见 `sort_key`），与上游顺序无关
fn pick_representative<'a>(
    cands: &[&'a normalize::ProductDraft],
    old: Option<&catalog::ProductRow>,
) -> &'a normalize::ProductDraft {
    if let [only] = cands {
        return only;
    }
    if let Some(old) = old {
        let key = five_key(&old.vendor_key, &old.series_key, &old.name, &old.region, &old.buy_url);
        let exact: Vec<&normalize::ProductDraft> = cands
            .iter()
            .copied()
            .filter(|p| five_key(&p.vendor_key, &p.series_key, &p.name, &p.region, &p.buy_url) == key)
            .collect();
        if let [only] = exact[..] {
            return only;
        }
    }
    tracing::info!(
        "同一编号来了多款：{}（{} 款），按固定顺序取第一",
        cands[0].source_id,
        cands.len()
    );
    cands.iter().copied().min_by_key(|p| sort_key(p)).expect("分组后每组至少一款")
}

/// 事务体：主数据 upsert + 认商品（按编号、五项、三项）+ 比库存和价格出事件（写入 pending）。
/// `groups` 是按上游编号分好的本轮商品，每组只落库一款（见 `pick_representative`）；
/// `suppress_new_events` 为真时新品照常入库但不发新品事件（首次入库、升级后的第一轮）
#[allow(clippy::too_many_arguments)]
fn apply_snapshot(
    tx: &rusqlite::Transaction,
    snapshot: &normalize::Snapshot,
    groups: &BTreeMap<&str, Vec<&normalize::ProductDraft>>,
    fetched_at: &str,
    suppress_new_events: bool,
    pending: &mut Vec<PendingEvent>,
    added: &mut i64,
) -> rusqlite::Result<()> {
    for vendor in &snapshot.vendors {
        catalog::upsert_vendor(tx, &vendor.key, &vendor.name, &vendor.logo)?;
    }
    for series in &snapshot.series {
        catalog::upsert_series(tx, &series.vendor_key, &series.key, &series.name, &series.region)?;
    }

    // 库里全部商品行（不限在用状态）：曾下线的商品重新出现时沿用原行
    let rows = catalog::product_rows_conn(tx)?;
    let by_source: HashMap<&str, usize> =
        rows.iter().enumerate().map(|(i, r)| (r.source_id.as_str(), i)).collect();
    let reps: Vec<(&str, &normalize::ProductDraft)> = groups
        .iter()
        .map(|(source_id, cands)| {
            (
                *source_id,
                pick_representative(cands, by_source.get(source_id).map(|&i| &rows[i])),
            )
        })
        .collect();
    for ((_, product), disposition) in reps.iter().zip(match_round(&reps, &rows)) {
        let old = match disposition {
            Disposition::ById(i) | Disposition::Adopted(i) => Some(&rows[i]),
            Disposition::New => None,
        };
        let Some(old) = old else {
            let pid = catalog::insert_product(tx, product, fetched_at)?;
            *added += 1;
            if !suppress_new_events {
                let draft = diff::new_product_event(pid, product.status, product.price_usd);
                let eid = events::insert(tx, &draft, fetched_at)?;
                pending.push(PendingEvent {
                    event_id: eid,
                    product_id: pid,
                    event_type: draft.event_type,
                    created_at: fetched_at.to_string(),
                });
            }
            continue;
        };

        let pid = old.id;
        let mut changed = false;
        for draft in diff::product_events(
            pid,
            old.status,
            product.status,
            old.price_usd,
            product.price_usd,
        ) {
            let eid = events::insert(tx, &draft, fetched_at)?;
            pending.push(PendingEvent {
                event_id: eid,
                product_id: pid,
                event_type: draft.event_type,
                created_at: fetched_at.to_string(),
            });
            changed = true;
        }
        catalog::update_product(tx, pid, product, fetched_at)?;
        if changed {
            catalog::set_last_change(tx, pid, fetched_at)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::ConfigStore;
    use crate::model::{RequestConfig, WatchNotice, WatchNoticeItem};
    use crate::monitor::normalize::test_util::sample_product_draft;
    use crate::provider::SourceError;
    use async_trait::async_trait;
    use std::path::Path;
    use std::sync::Mutex;

    /// 一步脚本：Some = 200 响应（正文, ETag, Last-Modified）；None = 网络失败
    type Step = Option<(String, Option<String>, Option<String>)>;

    /// 按脚本依次回应的假数据源，并记下每次请求拿到的版本标记
    struct ScriptedProvider {
        steps: Mutex<Vec<Step>>,
        seen: Mutex<Vec<(Option<String>, Option<String>)>>,
    }

    impl ScriptedProvider {
        fn new(steps: Vec<Step>) -> Arc<Self> {
            Arc::new(Self {
                steps: Mutex::new(steps),
                seen: Mutex::new(Vec::new()),
            })
        }
    }

    #[async_trait]
    impl SourceProvider for ScriptedProvider {
        async fn fetch(
            &self,
            _url: &str,
            _request: &RequestConfig,
            etag: Option<&str>,
            last_modified: Option<&str>,
        ) -> Result<FetchOutcome, SourceError> {
            self.seen
                .lock()
                .unwrap()
                .push((etag.map(str::to_string), last_modified.map(str::to_string)));
            match self.steps.lock().unwrap().remove(0) {
                Some((text, etag, last_modified)) => Ok(FetchOutcome::Modified {
                    text,
                    etag,
                    last_modified,
                }),
                None => Err(SourceError::Network("模拟网络失败".into())),
            }
        }

        fn parse(&self, text: &str) -> Result<serde_json::Value, SourceError> {
            serde_json::from_str(text).map_err(|e| SourceError::Parse(e.to_string()))
        }
    }

    struct NoopSink;
    impl StatusSink for NoopSink {
        fn emit(&self, _event: StatusEvent) {}
    }

    struct NoopNotifier;
    impl Notifier for NoopNotifier {
        fn notify(&self, _title: &str, _body: &str) -> Result<(), String> {
            Ok(())
        }
    }

    /// 临时目录里的一套采集上下文（缺省配置 + 空库）
    fn test_ctx(dir: &Path, provider: Arc<dyn SourceProvider>) -> CollectCtx {
        CollectCtx {
            config: Arc::new(ConfigStore::load_from(dir.join("config.json")).unwrap()),
            db: Arc::new(Database::open(&dir.join("monitor.db")).unwrap()),
            provider,
            sink: Arc::new(NoopSink),
            http: reqwest::Client::new(),
            notifier: Arc::new(NoopNotifier),
        }
    }

    /// 一个商家、一个系列下若干商品的旧文件形态数据；每款给（编号, 商品名, 地区, 购买链接, 有货），
    /// 编号为空串时不带编号字段（走合成编号）
    fn payload(products: &[(&str, &str, &str, &str, bool)]) -> String {
        let items: Vec<serde_json::Value> = products
            .iter()
            .map(|(id, name, region, buy_url, ok)| {
                let mut item = serde_json::json!({
                    "name": name, "region": region, "buy_url": buy_url, "price_usd": 5.0, "status": ok
                });
                if !id.is_empty() {
                    item["id"] = serde_json::json!(id);
                }
                item
            })
            .collect();
        serde_json::json!({
            "vendors": [{"key": "evoxt", "name": "Evoxt", "series": [
                {"key": "Standard", "name": "Standard", "products": items}]}],
            "history": []
        })
        .to_string()
    }

    /// 库里指定编号的行
    fn row(db: &Database, source_id: &str) -> catalog::ProductRow {
        db.product_rows()
            .unwrap()
            .into_iter()
            .find(|r| r.source_id == source_id)
            .unwrap_or_else(|| panic!("库里没有编号 {source_id} 的商品"))
    }

    /// 等到下一毫秒再采下一轮：采集时刻是毫秒精度，"这一轮没见到"靠它判断，
    /// 相邻两轮落在同一毫秒时会分不出哪些是这一轮见过的
    fn next_ms() {
        let now = chrono::Utc::now().timestamp_millis();
        while chrono::Utc::now().timestamp_millis() == now {
            std::thread::sleep(std::time::Duration::from_micros(200));
        }
    }

    /// 库里指定商品名的行数
    fn rows_named(db: &Database, name: &str) -> i64 {
        db.with_conn(|c| {
            c.query_row("SELECT COUNT(*) FROM products WHERE name = ?1", [name], |r| r.get(0))
        })
        .unwrap()
    }

    fn watched_count(db: &Database, product_id: i64) -> i64 {
        db.with_conn(|c| {
            c.query_row(
                "SELECT COUNT(*) FROM watchlist WHERE product_id = ?1",
                [product_id],
                |r| r.get(0),
            )
        })
        .unwrap()
    }

    /// 直接构造一款商品（纯函数用例用）
    fn rep(source_id: &str, name: &str, region: &str, buy_url: &str) -> normalize::ProductDraft {
        let mut d = sample_product_draft();
        d.source_id = source_id.into();
        d.name = name.into();
        d.region = region.into();
        d.buy_url = buy_url.into();
        d
    }

    /// 直接构造一行库中记录（纯函数用例用）
    fn prow(id: i64, source_id: &str, name: &str, region: &str, buy_url: &str) -> catalog::ProductRow {
        catalog::ProductRow {
            id,
            source_id: source_id.into(),
            vendor_key: "vultr".into(),
            series_key: "默认".into(),
            name: name.into(),
            status: 1,
            price_usd: Some(5.0),
            region: region.into(),
            buy_url: buy_url.into(),
        }
    }

    /// 三遍认：编号 → 五项 → 三项。后两遍都要"恰好一组对恰好一行"，一行只被认一次
    #[test]
    fn match_round_by_id_then_five_then_triple() {
        let rows = vec![
            prow(1, "same", "A", "东京", "u1"),        // 按编号
            prow(2, "old5", "B", "东京", "u2"),        // 五项相同 → 认领
            prow(3, "old3", "C", "US", "u3"),         // 三项相同、地区写法变了 → 认领
            prow(4, "legacy:4", "VM-1", "纽约", "u4"), // 同名多款 → 不走三项
            prow(5, "legacy:5", "D", "东京", "u5"),   // 两组撞同一个五项键 → 都不认领
            prow(6, "legacy:6", "E", "东京", "u6"),   // 一组对两行 → 不认领
            prow(7, "legacy:7", "E", "东京", "u6"),
            prow(8, "old8", "F", "东京", "u8"),       // 一行只被认一次
        ];
        let drafts = vec![
            rep("same", "A2", "大阪", "u9"), // 编号对上：名字、地区都变了也是它
            rep("new5", "B", "东京", "u2"),
            rep("new3", "C", "美国", "u3"),
            rep("a", "VM-1", "东京", "ua"),
            rep("b", "VM-1", "大阪", "ub"),
            rep("d1", "D", "东京", "u5"),
            rep("d2", "D", "东京", "u5"),
            rep("e", "E", "东京", "u6"),
            rep("f1", "F", "东京", "u8"),
            rep("f2", "F", "东京", "u88"), // 行 8 已被上一遍认走 → 新品
        ];
        let groups: Vec<(&str, &normalize::ProductDraft)> =
            drafts.iter().map(|d| (d.source_id.as_str(), d)).collect();

        assert_eq!(
            match_round(&groups, &rows),
            vec![
                Disposition::ById(0),
                Disposition::Adopted(1),
                Disposition::Adopted(2),
                Disposition::New,
                Disposition::New,
                Disposition::New,
                Disposition::New,
                Disposition::New,
                Disposition::Adopted(7),
                Disposition::New,
            ]
        );
    }

    /// 上游改名（编号不变）：还是那一行，字段跟着更新，不出事件，关注还在
    #[tokio::test]
    async fn renamed_product_keeps_row_and_watch() {
        let dir = tempfile::tempdir().unwrap();
        let provider = ScriptedProvider::new(vec![
            Some((payload(&[("p1", "A", "东京", "https://a.example/buy", true)]), None, None)),
            Some((payload(&[("p1", "B", "东京", "https://a.example/buy", true)]), None, None)),
        ]);
        let ctx = test_ctx(dir.path(), provider);
        run_collect_cycle(&ctx, false).await;
        let first = row(&ctx.db, "p1");
        assert_eq!((first.name.as_str(), watched_count(&ctx.db, first.id)), ("A", 0));
        assert_eq!(ctx.db.toggle_watch(first.id).unwrap(), Some(true));

        let (r2, _) = run_collect_cycle(&ctx, false).await;
        assert_eq!((r2.added, r2.removed, r2.events), (Some(0), Some(0), Some(0)));
        let after = row(&ctx.db, "p1");
        assert_eq!(after.id, first.id);
        assert_eq!(after.name, "B");
        assert_eq!(watched_count(&ctx.db, first.id), 1);
    }

    /// 编号变了但商家、系列、名称、地区、购买链接五项都相同：认领，换上新编号，不出事件
    #[tokio::test]
    async fn five_key_adoption_rewrites_source_id_without_events() {
        let dir = tempfile::tempdir().unwrap();
        let provider = ScriptedProvider::new(vec![
            Some((payload(&[("old", "A", "东京", "https://a.example/buy", true)]), None, None)),
            Some((payload(&[("new", "A", "东京", "https://a.example/buy", true)]), None, None)),
        ]);
        let ctx = test_ctx(dir.path(), provider);
        run_collect_cycle(&ctx, false).await;
        let first = row(&ctx.db, "old");

        let (r2, _) = run_collect_cycle(&ctx, false).await;
        assert_eq!((r2.added, r2.removed, r2.events), (Some(0), Some(0), Some(0)));
        assert_eq!(row(&ctx.db, "new").id, first.id);
        assert_eq!(ctx.db.product_count().unwrap(), 1);
    }

    /// 单款商品（本轮这个商家、系列、名字只来一组）地区写法变了、编号也变了：按三项认领
    #[tokio::test]
    async fn triple_adoption_when_region_spelling_changes() {
        let dir = tempfile::tempdir().unwrap();
        let provider = ScriptedProvider::new(vec![
            Some((payload(&[("old", "A", "US", "https://a.example/buy", true)]), None, None)),
            Some((payload(&[("new", "A", "美国", "https://a.example/buy", true)]), None, None)),
        ]);
        let ctx = test_ctx(dir.path(), provider);
        run_collect_cycle(&ctx, false).await;
        let first = row(&ctx.db, "old");

        let (r2, _) = run_collect_cycle(&ctx, false).await;
        assert_eq!((r2.added, r2.removed, r2.events), (Some(0), Some(0), Some(0)));
        let after = row(&ctx.db, "new");
        assert_eq!(after.id, first.id);
        assert_eq!(after.region, "美国");
    }

    /// 三项认领的"本轮只来一组"数的是本轮全部组：同名组里别的款已按编号对上，
    /// 剩下这款是新品，也不能去接库里同名的另一条旧记录
    #[test]
    fn triple_adoption_counts_every_group_this_round() {
        let rows = vec![
            prow(1, "a", "VM-1", "东京", "u2"),
            prow(2, "old", "VM-1", "纽约", "u1"),
        ];
        let drafts = [
            rep("a", "VM-1", "东京", "u2"),
            rep("c", "VM-1", "新加坡", "u4"),
        ];
        let groups: Vec<(&str, &normalize::ProductDraft)> =
            drafts.iter().map(|d| (d.source_id.as_str(), d)).collect();

        assert_eq!(
            match_round(&groups, &rows),
            vec![Disposition::ById(0), Disposition::New]
        );
    }

    /// 同名多款后来新增一个地区款：它是新品，不能接管库里那条同名的下线旧记录
    #[tokio::test]
    async fn new_variant_does_not_take_over_same_name_old_row() {
        let dir = tempfile::tempdir().unwrap();
        let provider = ScriptedProvider::new(vec![
            // 旧结构时代的单款记录
            Some((payload(&[("old", "VM-1", "纽约", "https://a.example/buy", true)]), None, None)),
            // 升级后同名多款到齐：都是新品，旧记录下线
            Some((payload(&[
                ("a", "VM-1", "东京", "https://b.example/buy", true),
                ("b", "VM-1", "大阪", "https://c.example/buy", true),
            ]), None, None)),
            // 之后多了一个地区款
            Some((payload(&[
                ("a", "VM-1", "东京", "https://b.example/buy", true),
                ("c", "VM-1", "新加坡", "https://d.example/buy", true),
            ]), None, None)),
        ]);
        let ctx = test_ctx(dir.path(), provider);
        run_collect_cycle(&ctx, false).await;
        let old = row(&ctx.db, "old");
        next_ms();
        run_collect_cycle(&ctx, false).await;

        next_ms();
        let (r3, _) = run_collect_cycle(&ctx, false).await;
        assert_eq!((r3.added, r3.removed), (Some(1), Some(1)));
        let fresh = row(&ctx.db, "c");
        assert_ne!(fresh.id, old.id);
        assert_eq!(fresh.region, "新加坡");
        assert_eq!(ctx.db.product_rows().unwrap().iter().filter(|r| r.id == old.id).count(), 1);
        let old_active: i64 = ctx
            .db
            .with_conn(|c| {
                c.query_row("SELECT active FROM products WHERE id = ?1", [old.id], |r| r.get(0))
            })
            .unwrap();
        assert_eq!(old_active, 0);
    }

    /// 打平后的次级比较覆盖全部会落库的字段：只差任何一个字段的两款，排序键都不相等
    #[test]
    fn sort_key_distinguishes_every_stored_field() {
        let setters: &[fn(&mut normalize::ProductDraft)] = &[
            |p| p.series_name = "x".into(),
            |p| p.price_usd = Some(6.0),
            |p| p.region_cn = "x".into(),
            |p| p.region_flag = "x".into(),
            |p| p.unit = "x".into(),
            |p| p.spec_json = "{}".into(),
            |p| p.route = "x".into(),
            |p| p.ip_attr = "x".into(),
            |p| p.promo = "x".into(),
            |p| p.promo_exp = "x".into(),
            |p| p.buy_mode = "x".into(),
            |p| p.blog_url = "x".into(),
            |p| p.order_text = "x".into(),
            |p| p.status = 0,
        ];
        for set in setters {
            let mut variant = sample_product_draft();
            set(&mut variant);
            assert_ne!(sort_key(&sample_product_draft()), sort_key(&variant));
        }
    }

    /// 同名多款不走三项认领：五项对得上的那一款认领旧行，其余是新品；
    /// 都对不上时宁可让旧行下线，也不接到随便哪个地区上
    #[tokio::test]
    async fn same_name_groups_never_use_triple_adoption() {
        let first_round = payload(&[("old", "VM-1", "纽约", "https://a.example/buy", true)]);

        // 第二轮的两款里有一款五项相同：它接旧行，另一款是新品
        let dir = tempfile::tempdir().unwrap();
        let provider = ScriptedProvider::new(vec![
            Some((first_round.clone(), None, None)),
            Some((payload(&[
                ("a", "VM-1", "纽约", "https://a.example/buy", true),
                ("b", "VM-1", "东京", "https://b.example/buy", true),
            ]), None, None)),
        ]);
        let ctx = test_ctx(dir.path(), provider);
        run_collect_cycle(&ctx, false).await;
        let old = row(&ctx.db, "old");

        next_ms();
        let (r2, _) = run_collect_cycle(&ctx, false).await;
        assert_eq!((r2.added, r2.removed, r2.events), (Some(1), Some(0), Some(1)));
        assert_eq!(row(&ctx.db, "a").id, old.id);
        assert_ne!(row(&ctx.db, "b").id, old.id);

        // 两款的购买链接都和旧行对不上：都是新品，旧行下线
        let dir = tempfile::tempdir().unwrap();
        let provider = ScriptedProvider::new(vec![
            Some((first_round, None, None)),
            Some((payload(&[
                ("a", "VM-1", "纽约", "https://new.example/buy", true),
                ("b", "VM-1", "东京", "https://b.example/buy", true),
            ]), None, None)),
        ]);
        let ctx = test_ctx(dir.path(), provider);
        run_collect_cycle(&ctx, false).await;
        let old = row(&ctx.db, "old");

        next_ms();
        let (r2, _) = run_collect_cycle(&ctx, false).await;
        assert_eq!((r2.added, r2.removed), (Some(2), Some(1)));
        assert_ne!(row(&ctx.db, "a").id, old.id);
        assert_ne!(row(&ctx.db, "b").id, old.id);
        assert_eq!(ctx.db.active_product_count().unwrap(), 2);
    }

    /// 一行只被认领一次：五项认领占了这一行，三项认领就不能再把它给了另一组
    #[tokio::test]
    async fn row_adopted_at_most_once() {
        let dir = tempfile::tempdir().unwrap();
        let provider = ScriptedProvider::new(vec![
            Some((payload(&[("old", "A", "东京", "https://a.example/buy", true)]), None, None)),
            Some((payload(&[
                ("new1", "A", "东京", "https://a.example/buy", true),
                ("new2", "A", "东京", "https://b.example/buy", true),
            ]), None, None)),
        ]);
        let ctx = test_ctx(dir.path(), provider);
        run_collect_cycle(&ctx, false).await;
        let old = row(&ctx.db, "old");

        next_ms();
        let (r2, _) = run_collect_cycle(&ctx, false).await;
        assert_eq!((r2.added, r2.removed), (Some(1), Some(0)));
        assert_eq!(row(&ctx.db, "new1").id, old.id);
        assert_eq!(ctx.db.product_rows().unwrap().iter().filter(|r| r.name == "A").count(), 2);
    }

    /// 同一编号来了多款：库里已有这个编号的行 → 延续五项相同的那款；
    /// 没有可延续的 → 按固定顺序取第一，两款只差库存时也不依赖输入顺序
    #[tokio::test]
    async fn duplicate_source_id_keeps_stored_variant_or_fixed_order() {
        // 库里已有：延续东京那一款，哪怕它这轮售罄
        let dir = tempfile::tempdir().unwrap();
        let provider = ScriptedProvider::new(vec![
            Some((payload(&[("p", "A", "东京", "https://a.example/buy", true)]), None, None)),
            Some((payload(&[
                ("p", "A", "东京", "https://a.example/buy", false),
                ("p", "A", "大阪", "https://b.example/buy", true),
            ]), None, None)),
        ]);
        let ctx = test_ctx(dir.path(), provider);
        run_collect_cycle(&ctx, false).await;

        let (r2, _) = run_collect_cycle(&ctx, false).await;
        assert_eq!((r2.added, r2.removed, r2.events), (Some(0), Some(0), Some(1)));
        let kept = row(&ctx.db, "p");
        assert_eq!((kept.region.as_str(), kept.status), ("东京", 0));

        // 库里没有可延续的：两款购买链接、地区都相同、只差库存，调换输入顺序落库的必须是同一款
        async fn stored_status(text: String) -> i64 {
            let dir = tempfile::tempdir().unwrap();
            let provider = ScriptedProvider::new(vec![Some((text, None, None))]);
            let ctx = test_ctx(dir.path(), provider);
            run_collect_cycle(&ctx, false).await;
            row(&ctx.db, "p").status
        }
        let forward = payload(&[
            ("p", "A", "东京", "https://same.example/buy", true),
            ("p", "A", "东京", "https://same.example/buy", false),
        ]);
        let backward = payload(&[
            ("p", "A", "东京", "https://same.example/buy", false),
            ("p", "A", "东京", "https://same.example/buy", true),
        ]);
        assert_eq!(stored_status(forward).await, stored_status(backward).await);
    }

    /// 旧文件地址没有编号：同地区同名的两款（只差购买链接）并成一条记录
    #[tokio::test]
    async fn old_file_same_region_same_name_keeps_one_row() {
        let dir = tempfile::tempdir().unwrap();
        let provider = ScriptedProvider::new(vec![Some((payload(&[
            ("", "VM-1", "东京", "https://a.example/buy", true),
            ("", "VM-1", "东京", "https://b.example/buy", false),
        ]), None, None))]);
        let ctx = test_ctx(dir.path(), provider);

        let (r1, _) = run_collect_cycle(&ctx, false).await;
        assert_eq!((r1.added, r1.events), (Some(1), Some(0)));
        assert_eq!(rows_named(&ctx.db, "VM-1"), 1);
    }

    /// 数量骤降按本轮之前的在用数判断，不看全表行数：下线行再多也不会误拒
    #[tokio::test]
    async fn count_guard_judges_by_active_rows() {
        let dir = tempfile::tempdir().unwrap();
        let ids: Vec<String> = (0..40).map(|i| format!("p{i:02}")).collect();
        let urls: Vec<String> = (0..40).map(|i| format!("https://x.example/{i}")).collect();
        let items: Vec<(&str, &str, &str, &str, bool)> = ids
            .iter()
            .zip(&urls)
            .map(|(id, url)| (id.as_str(), "商品", "东京", url.as_str(), true))
            .collect();
        let provider = ScriptedProvider::new(vec![
            Some((payload(&items), None, None)),
            Some((payload(&items[..6]), None, None)),
            Some((payload(&items[..2]), None, None)),
        ]);
        let ctx = test_ctx(dir.path(), provider);

        // 第 1 轮：40 款入库
        let (r1, _) = run_collect_cycle(&ctx, false).await;
        assert_eq!(r1.added, Some(40));
        // 模拟时间推移：后 30 款早已下线（全表 40 行、在用 10 行）
        ctx.db
            .with_conn(|c| {
                c.execute("UPDATE products SET active = 0 WHERE source_id >= 'p10'", [])?;
                Ok(())
            })
            .unwrap();
        assert_eq!(ctx.db.active_product_count().unwrap(), 10);

        next_ms();
        // 第 2 轮只剩 6 款：不到全表的一半，但在用数的一半以上 → 接受
        let (r2, _) = run_collect_cycle(&ctx, false).await;
        assert!(r2.ok, "{:?}", r2.error);
        assert_eq!((r2.removed, r2.total), (Some(4), Some(6)));

        // 第 3 轮只剩 2 款：不到在用数的一半 → 拒绝，库不动
        let (r3, _) = run_collect_cycle(&ctx, false).await;
        assert!(!r3.ok);
        assert!(r3.error.unwrap().contains("套餐数量异常下降（6 -> 2）"));
        assert_eq!(ctx.db.active_product_count().unwrap(), 6);
    }

    /// 升级后第一轮：内容哈希、版本标记都对得上也不走短路，请求不带条件头；
    /// 新品照常入库但不出事件；第一轮跑完恢复原样（数量保护另见下一条）
    #[tokio::test]
    async fn settling_round_bypasses_short_circuits() {
        let dir = tempfile::tempdir().unwrap();
        let round2 = payload(&[
            ("p1", "A", "东京", "https://a.example/buy", true),
            ("p2", "B", "东京", "https://b.example/buy", true),
        ]);
        let provider = ScriptedProvider::new(vec![
            Some((payload(&[("p1", "A", "东京", "https://a.example/buy", true)]), None, None)),
            Some((round2.clone(), Some("abc".into()), None)),
            Some((round2.clone(), Some("abc".into()), None)),
        ]);
        let ctx = test_ctx(dir.path(), provider.clone());
        run_collect_cycle(&ctx, false).await;
        // 模拟升级后的状态：库里存的内容哈希、版本标记都与下一轮响应相同
        let hash = {
            let mut hasher = Sha256::new();
            hasher.update(round2.as_bytes());
            format!("{:x}", hasher.finalize())
        };
        ctx.db.meta_set("content_hash", &hash).unwrap();
        ctx.db.meta_set("etag", "abc").unwrap();
        ctx.db.meta_set("identity_settled", "0").unwrap();

        let (r2, _) = run_collect_cycle(&ctx, false).await;
        assert!(r2.ok, "{:?}", r2.error);
        assert_eq!((r2.added, r2.events), (Some(1), Some(0)));
        assert_eq!(provider.seen.lock().unwrap()[1], (None, None));
        assert_eq!(ctx.db.meta_get("identity_settled").unwrap().as_deref(), Some("1"));

        // 之后的轮次恢复：同样的内容走哈希短路（不进事务、不统计事件），请求照常带版本标记
        let (r3, _) = run_collect_cycle(&ctx, false).await;
        assert!(r3.ok && !r3.changed);
        assert_eq!(r3.events, None);
        assert_eq!(provider.seen.lock().unwrap()[2], (Some("abc".into()), None));
    }

    /// 升级后第一轮不判数量骤降（旧记录还没认领时容易被误拒）
    #[tokio::test]
    async fn settling_round_skips_count_guard() {
        let dir = tempfile::tempdir().unwrap();
        let ids: Vec<String> = (0..10).map(|i| format!("p{i}")).collect();
        let urls: Vec<String> = (0..10).map(|i| format!("https://x.example/{i}")).collect();
        let ten: Vec<(&str, &str, &str, &str, bool)> = ids
            .iter()
            .zip(&urls)
            .map(|(id, url)| (id.as_str(), "商品", "东京", url.as_str(), true))
            .collect();
        let provider = ScriptedProvider::new(vec![
            Some((payload(&ten), None, None)),
            Some((payload(&ten[..2]), None, None)),
        ]);
        let ctx = test_ctx(dir.path(), provider);
        run_collect_cycle(&ctx, false).await;
        ctx.db.meta_set("identity_settled", "0").unwrap();

        next_ms();
        let (r2, _) = run_collect_cycle(&ctx, false).await;
        assert!(r2.ok, "{:?}", r2.error);
        assert_eq!(r2.removed, Some(8));
    }

    /// 升级后第一轮只压新品事件；到货、售罄、调价照常比对
    #[tokio::test]
    async fn settling_round_keeps_stock_and_price_events() {
        let dir = tempfile::tempdir().unwrap();
        let round2 = serde_json::json!({
            "vendors": [{"key": "evoxt", "name": "Evoxt", "series": [{"key": "Standard", "name": "Standard", "products": [
                {"id": "p1", "name": "A", "region": "东京", "buy_url": "https://a.example/buy", "price_usd": 6.0, "status": true},
                {"id": "p2", "name": "B", "region": "东京", "buy_url": "https://b.example/buy", "price_usd": 6.0, "status": true}
            ]}]}],
            "history": []
        })
        .to_string();
        let provider = ScriptedProvider::new(vec![
            Some((payload(&[("p1", "A", "东京", "https://a.example/buy", false)]), None, None)),
            Some((round2, None, None)),
        ]);
        let ctx = test_ctx(dir.path(), provider);
        run_collect_cycle(&ctx, false).await;
        ctx.db.meta_set("identity_settled", "0").unwrap();

        let (r2, _) = run_collect_cycle(&ctx, false).await;
        // 到货 + 涨价两条事件；新品 B 没有事件
        assert_eq!((r2.added, r2.events), (Some(1), Some(2)));
    }

    /// 升级后第一轮失败：标记保持"未完成"，下一轮仍按第一轮处理；不写关注名单
    #[tokio::test]
    async fn failed_settling_round_stays_unsettled() {
        let dir = tempfile::tempdir().unwrap();
        let provider = ScriptedProvider::new(vec![
            Some((payload(&[("p1", "A", "东京", "https://a.example/buy", true)]), None, None)),
            None,
        ]);
        let ctx = test_ctx(dir.path(), provider);
        run_collect_cycle(&ctx, false).await;
        ctx.db.meta_set("identity_settled", "0").unwrap();

        let (r2, _) = run_collect_cycle(&ctx, false).await;
        assert!(!r2.ok);
        assert_eq!(ctx.db.meta_get("identity_settled").unwrap().as_deref(), Some("0"));
        assert_eq!(ctx.db.meta_get("watch_notice").unwrap(), None);
    }

    /// 升级后第一轮的关注检查：升级那一刻在用的关注里没接上的进提醒名单，与"第一轮完成"同时落库；
    /// 关注行不删（商品以后回来，关注还在）
    #[tokio::test]
    async fn settling_round_reports_lost_watches() {
        let dir = tempfile::tempdir().unwrap();
        let provider = ScriptedProvider::new(vec![
            Some((payload(&[
                ("a", "A", "东京", "https://a.example/buy", true),
                ("b", "B", "东京", "https://b.example/buy", true),
            ]), None, None)),
            // A 改名后回来，B 没来
            Some((payload(&[("a", "A2", "东京", "https://a.example/buy", true)]), None, None)),
        ]);
        let ctx = test_ctx(dir.path(), provider);
        run_collect_cycle(&ctx, false).await;
        let (a, b) = (row(&ctx.db, "a"), row(&ctx.db, "b"));
        for pid in [a.id, b.id] {
            assert_eq!(ctx.db.toggle_watch(pid).unwrap(), Some(true));
        }
        ctx.db.meta_set("identity_settled", "0").unwrap();
        ctx.db
            .meta_set("watch_at_upgrade", &format!("[{}, {}]", a.id, b.id))
            .unwrap();

        next_ms();
        let (r2, _) = run_collect_cycle(&ctx, false).await;
        assert!(r2.ok, "{:?}", r2.error);
        let notice: WatchNotice =
            serde_json::from_str(&ctx.db.meta_get("watch_notice").unwrap().unwrap()).unwrap();
        assert_eq!(
            notice.items,
            vec![WatchNoticeItem {
                vendor_name: "Evoxt".into(),
                series_name: "Standard".into(),
                name: "B".into(),
            }]
        );
        assert_eq!(ctx.db.meta_get("identity_settled").unwrap().as_deref(), Some("1"));
        // A 接上了：仍在用、仍被关注；B 下线，但关注行还在
        assert_eq!(
            (row(&ctx.db, "a").name, watched_count(&ctx.db, a.id)),
            ("A2".to_string(), 1)
        );
        assert_eq!(ctx.db.active_product_count().unwrap(), 1);
        assert_eq!(watched_count(&ctx.db, b.id), 1);
    }

    /// 升级前就已下线的关注不在名单里：这一轮没接上也不提醒
    #[tokio::test]
    async fn upgrade_time_inactive_watch_is_not_reported() {
        let dir = tempfile::tempdir().unwrap();
        let provider = ScriptedProvider::new(vec![
            Some((payload(&[
                ("a", "A", "东京", "https://a.example/buy", true),
                ("b", "B", "东京", "https://b.example/buy", true),
            ]), None, None)),
            Some((payload(&[("a", "A", "东京", "https://a.example/buy", true)]), None, None)),
        ]);
        let ctx = test_ctx(dir.path(), provider);
        run_collect_cycle(&ctx, false).await;
        let (a, b) = (row(&ctx.db, "a"), row(&ctx.db, "b"));
        assert_eq!(ctx.db.toggle_watch(b.id).unwrap(), Some(true));
        // 升级前 B 已下线：迁移记名单时不会记它
        ctx.db.meta_set("identity_settled", "0").unwrap();
        ctx.db
            .meta_set("watch_at_upgrade", &format!("[{}]", a.id))
            .unwrap();

        let (r2, _) = run_collect_cycle(&ctx, false).await;
        assert!(r2.ok, "{:?}", r2.error);
        assert_eq!(ctx.db.meta_get("watch_notice").unwrap(), None);
    }

    /// 响应不带版本标记：清掉库里的旧标记，下一轮请求不再带条件头
    #[tokio::test]
    async fn response_without_validators_clears_stored_cursor() {
        let dir = tempfile::tempdir().unwrap();
        let provider = ScriptedProvider::new(vec![
            Some((payload(&[("p1", "VM-1", "东京", "https://a.example/buy", true)]), None, None)),
            Some((payload(&[("p1", "VM-1", "东京", "https://a.example/buy", true)]), None, None)),
        ]);
        let ctx = test_ctx(dir.path(), provider.clone());
        ctx.db.meta_set("etag", "W/\"stale\"").unwrap();
        ctx.db.meta_set("last_modified", "Fri, 25 Dec 2026 10:38:05 GMT").unwrap();

        run_collect_cycle(&ctx, false).await;
        assert_eq!(ctx.db.meta_get("etag").unwrap().as_deref(), Some(""));
        assert_eq!(ctx.db.meta_get("last_modified").unwrap().as_deref(), Some(""));

        // 第二轮内容未变，走哈希短路，同样不带旧标记
        run_collect_cycle(&ctx, false).await;
        assert_eq!(provider.seen.lock().unwrap()[1], (None, None));
    }

    /// 响应带了版本标记就覆盖；失败的一轮不动它
    #[tokio::test]
    async fn response_validators_replace_stored_cursor_and_failure_keeps_it() {
        let dir = tempfile::tempdir().unwrap();
        let text = payload(&[("p1", "VM-1", "东京", "https://a.example/buy", true)]);
        let provider = ScriptedProvider::new(vec![
            Some((text, Some("W/\"new\"".into()), Some("Wed, 01 Jan 2026 00:00:00 GMT".into()))),
            None,
        ]);
        let ctx = test_ctx(dir.path(), provider);
        ctx.db.meta_set("etag", "W/\"stale\"").unwrap();

        run_collect_cycle(&ctx, false).await;
        assert_eq!(ctx.db.meta_get("etag").unwrap().as_deref(), Some("W/\"new\""));
        assert_eq!(
            ctx.db.meta_get("last_modified").unwrap().as_deref(),
            Some("Wed, 01 Jan 2026 00:00:00 GMT")
        );

        let (failed, _) = run_collect_cycle(&ctx, false).await;
        assert!(!failed.ok);
        assert_eq!(ctx.db.meta_get("etag").unwrap().as_deref(), Some("W/\"new\""));
    }
}
