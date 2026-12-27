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
use crate::store::{catalog, events, meta, polls, source_history, Database};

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

    let etag = if force {
        None
    } else {
        stored_cursor(&ctx.db, "etag")
    };
    let last_modified = if force {
        None
    } else {
        stored_cursor(&ctx.db, "last_modified")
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
    if !force && ctx.db.meta_get("content_hash").ok().flatten().as_deref() == Some(content_hash.as_str())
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

    // 5. 空结果 / 数量骤降拒绝（避免误判全部下架）。同名商品只算一个身份
    let groups = group_by_identity(&snapshot.products);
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
    let previous_count = ctx.db.product_count().unwrap_or(0);
    if previous_count > 0 && (groups.len() as i64) < previous_count / 2 {
        return refuse(
            &ctx.db,
            &fetched_at,
            started,
            &etag,
            &last_modified,
            &format!(
                "套餐数量异常下降（{previous_count} -> {}），已拒绝本次更新（避免误判全部下架）",
                groups.len()
            ),
        );
    }

    // 6. 事务内 diff + 落库
    let is_first = ctx.db.meta_get("initialized").ok().flatten().as_deref() != Some("1")
        && previous_count == 0;
    let mut pending: Vec<PendingEvent> = Vec::new();
    let mut added: i64 = 0;

    let tx_outcome = ctx.db.with_tx(|tx| {
        apply_snapshot(
            tx,
            &snapshot,
            &groups,
            &fetched_at,
            is_first,
            &mut pending,
            &mut added,
        )?;
        let removed = catalog::mark_inactive(tx, &fetched_at)?;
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

/// 按身份分组；BTreeMap 让组的顺序与上游无关
fn group_by_identity(
    products: &[normalize::ProductDraft],
) -> BTreeMap<catalog::ProductKey, Vec<&normalize::ProductDraft>> {
    let mut groups: BTreeMap<catalog::ProductKey, Vec<&normalize::ProductDraft>> = BTreeMap::new();
    for product in products {
        let key: catalog::ProductKey = (
            product.vendor_key.clone(),
            product.series_key.clone(),
            product.name.clone(),
        );
        groups.entry(key).or_default().push(product);
    }
    groups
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

/// 同名商品只落库一款。组里唯一 → 它；库里已有这条记录 → 地区和购买链接都相同的那款，
/// 再退到地区唯一的；其余按固定顺序取第一个，与上游顺序无关
fn pick_candidate<'a>(
    cands: &[&'a normalize::ProductDraft],
    old: Option<&catalog::ProductRow>,
) -> &'a normalize::ProductDraft {
    if let [only] = cands {
        return only;
    }
    if let Some(old) = old {
        let exact: Vec<&normalize::ProductDraft> = cands
            .iter()
            .copied()
            .filter(|p| p.region == old.region && p.buy_url == old.buy_url)
            .collect();
        if let [only] = exact[..] {
            return only;
        }
        let same_region: Vec<&normalize::ProductDraft> =
            cands.iter().copied().filter(|p| p.region == old.region).collect();
        if let [only] = same_region[..] {
            return only;
        }
    }
    cands.iter().copied().min_by_key(|p| sort_key(p)).expect("分组后每组至少一款")
}

/// 事务体：主数据 upsert + 产品 diff 出事件（写入 pending）。
/// `groups` 是按身份分好的本轮商品，每组只落库一款（见 `pick_candidate`）
#[allow(clippy::too_many_arguments)]
fn apply_snapshot(
    tx: &rusqlite::Transaction,
    snapshot: &normalize::Snapshot,
    groups: &BTreeMap<catalog::ProductKey, Vec<&normalize::ProductDraft>>,
    fetched_at: &str,
    is_first: bool,
    pending: &mut Vec<PendingEvent>,
    added: &mut i64,
) -> rusqlite::Result<()> {
    for vendor in &snapshot.vendors {
        catalog::upsert_vendor(tx, &vendor.key, &vendor.name, &vendor.logo)?;
    }
    for series in &snapshot.series {
        catalog::upsert_series(tx, &series.vendor_key, &series.key, &series.name, &series.region)?;
    }

    let existing: HashMap<catalog::ProductKey, catalog::ProductRow> = catalog::product_rows_conn(tx)?
        .into_iter()
        .map(|row| ((row.vendor_key.clone(), row.series_key.clone(), row.name.clone()), row))
        .collect();
    for (key, candidates) in groups {
        // 同名商品只落库一款：延续库里已有的那一条，没有才按固定顺序取
        let product = pick_candidate(candidates, existing.get(key));
        let Some(old) = existing.get(key) else {
            let pid = catalog::insert_product(tx, product, fetched_at)?;
            *added += 1;
            if !is_first {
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
    use crate::model::RequestConfig;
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

    /// 一个商家、一个系列下若干商品的旧文件形态数据；每款给（商品名, 地区, 购买链接, 有货）
    fn payload(products: &[(&str, &str, &str, bool)]) -> String {
        let items: Vec<serde_json::Value> = products
            .iter()
            .map(|(name, region, buy_url, ok)| {
                serde_json::json!({
                    "name": name, "region": region, "buy_url": buy_url, "price_usd": 5.0, "status": ok
                })
            })
            .collect();
        serde_json::json!({
            "vendors": [{"key": "evoxt", "name": "Evoxt", "series": [
                {"key": "Standard", "name": "Standard", "products": items}]}],
            "history": []
        })
        .to_string()
    }

    /// 库里指定商品名的行：(地区, 购买链接, 是否在用, 库存)
    fn stored_row(db: &Database, name: &str) -> (String, String, i64, i64) {
        db.with_conn(|c| {
            c.query_row(
                "SELECT region, buy_url, active, status FROM products WHERE name = ?1",
                [name],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
        })
        .unwrap()
    }

    fn draft(region: &str, buy_url: &str) -> normalize::ProductDraft {
        let mut d = sample_product_draft();
        d.region = region.into();
        d.buy_url = buy_url.into();
        d
    }

    fn stored(region: &str, buy_url: &str) -> catalog::ProductRow {
        catalog::ProductRow {
            id: 1,
            source_id: String::new(),
            vendor_key: "vultr".into(),
            series_key: "默认".into(),
            name: "东京 1C1G".into(),
            status: 1,
            price_usd: Some(5.0),
            region: region.into(),
            buy_url: buy_url.into(),
        }
    }

    /// 组内选取：唯一取它；有库中记录时延续地区与购买链接都相同的那款；
    /// 购买链接变了但地区唯一仍取它；都对不上或新商品按（购买链接, 地区, 价格）取最小，
    /// 三项都相同再比落库内容的指纹。与输入顺序无关
    #[test]
    fn pick_candidate_rules() {
        let tokyo = draft("东京", "https://b.example/buy");
        let osaka = draft("大阪", "https://a.example/buy");
        assert_eq!(pick_candidate(&[&tokyo][..], None).region, "东京");
        for cands in [[&tokyo, &osaka], [&osaka, &tokyo]] {
            assert_eq!(pick_candidate(&cands[..], Some(&stored("大阪", "https://a.example/buy"))).region, "大阪");
            assert_eq!(pick_candidate(&cands[..], Some(&stored("大阪", "https://new.example/buy"))).region, "大阪");
            assert_eq!(pick_candidate(&cands[..], Some(&stored("名古屋", "https://n.example/buy"))).region, "大阪");
            assert_eq!(pick_candidate(&cands[..], None).region, "大阪");
        }
    }

    /// 排序键三项（购买链接、地区、价格文本）全打平时也不能靠上游顺序定：
    /// 两款只差库存状态，调换输入顺序选中的必须是同一款
    #[test]
    fn pick_candidate_breaks_sort_key_ties_without_input_order() {
        let mut in_stock = draft("东京", "https://same.example/buy");
        let mut sold_out = draft("东京", "https://same.example/buy");
        in_stock.status = 1;
        sold_out.status = 0;
        let forward = pick_candidate(&[&in_stock, &sold_out][..], None);
        let backward = pick_candidate(&[&sold_out, &in_stock][..], None);
        assert_eq!((forward.status, backward.status), (0, 0));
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

    /// 同名商品的顺序调换、没被选中的那款变化，都不影响库里的记录；库里那款消失才换
    #[tokio::test]
    async fn same_name_product_keeps_stored_row_regardless_of_order() {
        let dir = tempfile::tempdir().unwrap();
        let a = ("VM-1", "东京", "https://a.example/buy", true);
        let b = ("VM-1", "大阪", "https://b.example/buy", false);
        let a_sold_out = ("VM-1", "东京", "https://a.example/buy", false);
        let provider = ScriptedProvider::new(vec![
            Some((payload(&[a, b]), None, None)),
            Some((payload(&[b, a]), None, None)),
            Some((payload(&[b, a_sold_out]), None, None)),
            Some((payload(&[b]), None, None)),
        ]);
        let ctx = test_ctx(dir.path(), provider);

        let (r1, _) = run_collect_cycle(&ctx, false).await;
        assert_eq!((r1.added, r1.events), (Some(1), Some(0)));
        assert_eq!(
            stored_row(&ctx.db, "VM-1"),
            ("东京".to_string(), "https://a.example/buy".to_string(), 1, 1)
        );

        let (r2, _) = run_collect_cycle(&ctx, false).await;
        assert_eq!((r2.changed, r2.events), (false, Some(0)));
        assert_eq!(
            stored_row(&ctx.db, "VM-1"),
            ("东京".to_string(), "https://a.example/buy".to_string(), 1, 1)
        );

        let (r3, _) = run_collect_cycle(&ctx, false).await;
        assert_eq!(r3.events, Some(1));
        assert_eq!(
            stored_row(&ctx.db, "VM-1"),
            ("东京".to_string(), "https://a.example/buy".to_string(), 1, 0)
        );

        let (r4, _) = run_collect_cycle(&ctx, false).await;
        assert_eq!((r4.added, r4.removed, r4.events), (Some(0), Some(0), Some(0)));
        assert_eq!(
            stored_row(&ctx.db, "VM-1"),
            ("大阪".to_string(), "https://b.example/buy".to_string(), 1, 0)
        );
    }

    /// 库中那一条的地区和购买链接都变了：落到固定顺序第一款，身份不变，不算新品也不算下线
    #[tokio::test]
    async fn fallback_keeps_identity_when_stored_row_no_longer_matches() {
        let dir = tempfile::tempdir().unwrap();
        let provider = ScriptedProvider::new(vec![
            Some((payload(&[("VM-1", "东京", "https://a.example/buy", true)]), None, None)),
            Some((payload(&[("VM-1", "大阪", "https://b.example/buy", true)]), None, None)),
        ]);
        let ctx = test_ctx(dir.path(), provider);
        run_collect_cycle(&ctx, false).await;

        let (r2, _) = run_collect_cycle(&ctx, false).await;
        assert_eq!((r2.added, r2.removed), (Some(0), Some(0)));
        assert_eq!(ctx.db.product_count().unwrap(), 1);
        assert_eq!(
            stored_row(&ctx.db, "VM-1"),
            ("大阪".to_string(), "https://b.example/buy".to_string(), 1, 1)
        );
    }

    /// 数量骤降按身份数算：6 款变 2 个身份要拒绝，哪怕同名商品加起来有 6 款
    #[tokio::test]
    async fn count_guard_counts_identities_not_same_name_products() {
        let dir = tempfile::tempdir().unwrap();
        let names: Vec<String> = (1..=6).map(|i| format!("P{i}")).collect();
        let urls: Vec<String> = (1..=6).map(|i| format!("https://x.example/{i}")).collect();
        let six: Vec<(&str, &str, &str, bool)> = names
            .iter()
            .zip(&urls)
            .map(|(name, url)| (name.as_str(), "东京", url.as_str(), true))
            .collect();
        // P1 加上 5 款同名的 VM-1：商品 6 款，身份只有 2 个
        let mut two_identities: Vec<(&str, &str, &str, bool)> = vec![six[0]];
        for url in &urls[1..] {
            two_identities.push(("VM-1", "东京", url.as_str(), true));
        }
        let provider = ScriptedProvider::new(vec![
            Some((payload(&six), None, None)),
            Some((payload(&two_identities), None, None)),
        ]);
        let ctx = test_ctx(dir.path(), provider);
        run_collect_cycle(&ctx, false).await;

        let (r2, _) = run_collect_cycle(&ctx, false).await;
        assert!(!r2.ok);
        assert!(r2.error.unwrap().contains("套餐数量异常下降（6 -> 2）"), "应按身份数拒绝");
        assert_eq!(ctx.db.counts().unwrap().total, 6);
    }

    /// 响应不带版本标记：清掉库里的旧标记，下一轮请求不再带条件头
    #[tokio::test]
    async fn response_without_validators_clears_stored_cursor() {
        let dir = tempfile::tempdir().unwrap();
        let provider = ScriptedProvider::new(vec![
            Some((payload(&[("VM-1", "东京", "https://a.example/buy", true)]), None, None)),
            Some((payload(&[("VM-1", "东京", "https://a.example/buy", true)]), None, None)),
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
        let text = payload(&[("VM-1", "东京", "https://a.example/buy", true)]);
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
