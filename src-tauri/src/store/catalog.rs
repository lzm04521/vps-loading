//! vendors / series / products 主数据访问。
//! 事务内复用的写入函数以 `&Connection` 自由函数提供（采集引擎的事务里调用）。

use std::collections::HashMap;

use rusqlite::{params, Connection};

use crate::model::{
    Counts, FilterStats, ProductPage, ProductQuery, ProductView, RegionChip, RouteChip,
    RouteTag, Scene, VendorStat,
};
use crate::monitor::normalize::ProductDraft;
use crate::store::Database;
use crate::store::derive::{
    DeriveInput, Derived, REGION_CODES, derive, route_matches, scene_matches,
};

/// 商品身份：(商家键, 系列键, 商品名)
pub type ProductKey = (String, String, String);

/// products 的精简行（采集认商品、比库存和价格用）
#[derive(Debug, Clone)]
pub struct ProductRow {
    pub id: i64,
    /// 上游编号；老记录升级后先写占位值，第一轮采集再对上或认领
    pub source_id: String,
    pub vendor_key: String,
    pub series_key: String,
    pub name: String,
    pub status: i64,
    pub price_usd: Option<f64>,
    pub region: String,
    pub buy_url: String,
}

/// 告警匹配/消息拼装需要的完整产品信息（联表 vendors + watchlist）
#[derive(Debug, Clone)]
pub struct ProductFull {
    pub id: i64,
    pub vendor_key: String,
    pub vendor_name: String,
    pub series_name: String,
    pub name: String,
    pub price: String,
    pub price_usd: Option<f64>,
    pub region: String,
    pub region_cn: String,
    pub route: String,
    pub unit: String,
    pub promo: String,
    pub buy_url: String,
    pub status: i64,
    pub watched: bool,
}

// ---------- 事务内自由函数 ----------

pub fn upsert_vendor(conn: &Connection, key: &str, name: &str, logo: &str) -> rusqlite::Result<()> {
    conn.execute(
        "INSERT INTO vendors(key, name, logo) VALUES(?, ?, ?) \
         ON CONFLICT(key) DO UPDATE SET name = excluded.name, logo = excluded.logo",
        params![key, name, logo],
    )?;
    Ok(())
}

pub fn upsert_series(
    conn: &Connection,
    vendor_key: &str,
    key: &str,
    name: &str,
    region: &str,
) -> rusqlite::Result<()> {
    conn.execute(
        "INSERT INTO series(vendor_key, key, name, region) VALUES(?, ?, ?, ?) \
         ON CONFLICT(vendor_key, key) DO UPDATE SET name = excluded.name, region = excluded.region",
        params![vendor_key, key, name, region],
    )?;
    Ok(())
}

pub fn insert_product(conn: &Connection, p: &ProductDraft, now: &str) -> rusqlite::Result<i64> {
    conn.execute(
        "INSERT INTO products(
            source_id, vendor_key, series_key, series_name, name, price, price_usd,
            region, region_cn, region_flag, unit, spec_json, route, ip_attr,
            promo, promo_exp, buy_url, buy_mode, blog_url, order_text,
            status, active, first_seen, last_seen, last_change
        ) VALUES(?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,1,?,?,?)",
        params![
            p.source_id,
            p.vendor_key,
            p.series_key,
            p.series_name,
            p.name,
            p.price,
            p.price_usd,
            p.region,
            p.region_cn,
            p.region_flag,
            p.unit,
            p.spec_json,
            p.route,
            p.ip_attr,
            p.promo,
            p.promo_exp,
            p.buy_url,
            p.buy_mode,
            p.blog_url,
            p.order_text,
            p.status,
            now,
            now,
            now,
        ],
    )?;
    Ok(conn.last_insert_rowid())
}

/// 按本轮数据更新一行：连编号和四个身份字段一起写，上游改名、挪系列、认领换编号都在这里落实
pub fn update_product(conn: &Connection, pid: i64, p: &ProductDraft, now: &str) -> rusqlite::Result<()> {
    conn.execute(
        "UPDATE products SET
            source_id = ?, vendor_key = ?, series_key = ?, series_name = ?, name = ?,
            price = ?, price_usd = ?, region = ?, region_cn = ?,
            region_flag = ?, unit = ?, spec_json = ?, route = ?, ip_attr = ?,
            promo = ?, promo_exp = ?, buy_url = ?, buy_mode = ?, blog_url = ?,
            order_text = ?, status = ?, active = 1, last_seen = ?
        WHERE id = ?",
        params![
            p.source_id,
            p.vendor_key,
            p.series_key,
            p.series_name,
            p.name,
            p.price,
            p.price_usd,
            p.region,
            p.region_cn,
            p.region_flag,
            p.unit,
            p.spec_json,
            p.route,
            p.ip_attr,
            p.promo,
            p.promo_exp,
            p.buy_url,
            p.buy_mode,
            p.blog_url,
            p.order_text,
            p.status,
            now,
            pid,
        ],
    )?;
    Ok(())
}

pub fn set_last_change(conn: &Connection, pid: i64, ts: &str) -> rusqlite::Result<()> {
    conn.execute("UPDATE products SET last_change = ? WHERE id = ?", params![ts, pid])?;
    Ok(())
}

/// 把本轮未见的 active 产品置为下线，返回下线数量
pub fn mark_inactive(conn: &Connection, seen_at: &str) -> rusqlite::Result<i64> {
    let n = conn.execute(
        "UPDATE products SET active = 0 WHERE active = 1 AND last_seen <> ?",
        params![seen_at],
    )?;
    Ok(n as i64)
}

/// 事务内查询当前快照计数（total, ok, oos）
pub fn snapshot_counts(conn: &Connection) -> rusqlite::Result<(i64, i64, i64)> {
    conn.query_row(
        "SELECT COUNT(*),
                COALESCE(SUM(status = 1), 0),
                COALESCE(SUM(status = 0), 0)
         FROM products WHERE active = 1",
        [],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    )
}

// ---------- Database 方法 ----------

/// 事务内可用的商品行（全部行，不限在用状态；采集认商品用，索引由调用方建）
pub fn product_rows_conn(conn: &Connection) -> rusqlite::Result<Vec<ProductRow>> {
    let mut stmt = conn.prepare(
        "SELECT id, source_id, vendor_key, series_key, name, status, price_usd, region, buy_url
         FROM products ORDER BY id",
    )?;
    let rows = stmt.query_map([], |row| {
        Ok(ProductRow {
            id: row.get(0)?,
            source_id: row.get(1)?,
            vendor_key: row.get(2)?,
            series_key: row.get(3)?,
            name: row.get(4)?,
            status: row.get(5)?,
            price_usd: row.get(6)?,
            region: row.get(7)?,
            buy_url: row.get(8)?,
        })
    })?;
    rows.collect()
}

// ---------- 库存页筛选的派生条件 ----------
// 场景、线路、地区、配置、预算由套餐的文本现算，SQL 写不出来，所以分两段：
// 第一段按 SQL 条件读出候选行、算派生值；第二段把留下的套餐 id 拼进 WHERE，再走原来的计数和分页。

/// 查询用的表连接（计数、分页、第一段读候选行共用）
const FROM_SQL: &str = "FROM products p
     JOIN vendors v ON v.key = p.vendor_key
     LEFT JOIN watchlist w ON w.product_id = p.id";

/// 文本条件（地区、线路）的取值：None 或空串都算没设
fn non_empty(v: &Option<String>) -> Option<&str> {
    v.as_deref().filter(|s| !s.is_empty())
}

/// 有派生条件（场景、线路、地区、配置、预算）时才走两段式
fn derived_active(query: &ProductQuery) -> bool {
    !query.scenes.is_empty()
        || non_empty(&query.region).is_some()
        || non_empty(&query.route).is_some()
        || query.min_cpu.is_some()
        || query.min_ram_gb.is_some()
        || query.min_disk_gb.is_some()
        || query.min_bandwidth_mbps.is_some()
        || query.min_traffic_gb.is_some()
        || query.max_monthly_cny.is_some()
}

/// 第一段：按 SQL 条件读出候选行，逐行算派生值
fn load_derived(conn: &Connection, query: &ProductQuery) -> rusqlite::Result<Vec<(i64, Derived)>> {
    let (where_sql, params) = build_where(query);
    let mut stmt = conn.prepare(&format!(
        "SELECT p.id, p.series_name, p.name, p.region_cn, p.route, p.ip_attr, p.promo, p.blog_url,
                p.price, p.unit, p.spec_json
         {FROM_SQL}
         WHERE {where_sql}"
    ))?;
    let rows = stmt.query_map(
        rusqlite::params_from_iter(params.iter().map(|p| p.as_ref())),
        row_to_derived,
    )?;
    rows.collect()
}

/// 一行候选行 → (id, 派生值)；列顺序同 `load_derived` 的 SELECT
fn row_to_derived(row: &rusqlite::Row) -> rusqlite::Result<(i64, Derived)> {
    // 派生输入借的是文本，各列先读成字符串
    let series_name: String = row.get(1)?;
    let name: String = row.get(2)?;
    let region_cn: String = row.get(3)?;
    let route: String = row.get(4)?;
    let ip_attr: String = row.get(5)?;
    let promo: String = row.get(6)?;
    let blog_url: String = row.get(7)?;
    let price: String = row.get(8)?;
    let unit: String = row.get(9)?;
    let spec_json: String = row.get(10)?;
    let derived = derive(&DeriveInput {
        region_cn: &region_cn,
        route: &route,
        ip_attr: &ip_attr,
        promo: &promo,
        blog_url: &blog_url,
        price: &price,
        unit: &unit,
        name: &name,
        series_name: &series_name,
        spec_json: &spec_json,
    });
    Ok((row.get(0)?, derived))
}

/// 场景、配置、预算（地区、线路之外的派生条件）
fn passes_common(d: &Derived, query: &ProductQuery) -> bool {
    // 未知场景命令层已拒绝，这里直接跳过
    query
        .scenes
        .iter()
        .filter_map(|s| Scene::parse(s))
        .all(|scene| scene_matches(d, scene))
        && passes_tier(query.min_cpu, d.spec.cpu)
        && passes_tier(query.min_ram_gb, d.spec.ram_gb)
        && passes_tier(query.min_disk_gb, d.spec.disk_gb)
        && passes_tier(query.min_bandwidth_mbps, d.spec.bandwidth_mbps)
        && passes_tier(query.min_traffic_gb, d.spec.traffic_gb)
        && passes_budget(query.max_monthly_cny, d.monthly_cny)
}

/// 配置档位：设了档位（大于 0）才生效，套餐的值不低于档位才留；不限流量是 999999，任何档位都过
fn passes_tier(tier: Option<f64>, value: f64) -> bool {
    tier.is_none_or(|t| t <= 0.0 || value >= t)
}

/// 预算：设了上限（大于 0）才生效，月均价无值或超出上限的套餐不留
fn passes_budget(budget: Option<f64>, monthly_cny: Option<f64>) -> bool {
    budget.is_none_or(|b| b <= 0.0 || monthly_cny.is_some_and(|x| x <= b))
}

/// 地区：套餐的分组代码等于所选代码
fn passes_region(d: &Derived, query: &ProductQuery) -> bool {
    non_empty(&query.region).is_none_or(|code| d.region_code == code)
}

/// 线路：套餐的线路带所选标签
fn passes_route(d: &Derived, query: &ProductQuery) -> bool {
    match non_empty(&query.route) {
        // 未知标签命令层已拒绝，走到这里说明取值不合法：不命中任何套餐
        Some(tag) => RouteTag::parse(tag).is_some_and(|tag| route_matches(&d.route, tag)),
        None => true,
    }
}

/// 地区行的数字：按地区代码计数，按 REGION_CODES 的顺序排，表外的代码（OTHER）排最后；
/// 已选地区在计数里没有时补一条 0，排在它自己的表位置上
fn region_chips(rows: &[&Derived], query: &ProductQuery) -> Vec<RegionChip> {
    let mut counts: HashMap<&str, i64> = HashMap::new();
    for d in rows {
        *counts.entry(d.region_code).or_insert(0) += 1;
    }
    if let Some(code) = non_empty(&query.region) {
        counts.entry(code).or_insert(0);
    }
    let mut chips: Vec<RegionChip> = counts
        .into_iter()
        .map(|(code, count)| RegionChip { code: code.to_string(), count })
        .collect();
    // 表内代码按表位置排；同为表外代码时数量多的在前
    chips.sort_by(|x, y| {
        region_rank(&x.code)
            .cmp(&region_rank(&y.code))
            .then(y.count.cmp(&x.count))
    });
    chips
}

/// 地区代码在展示顺序里的位置；表外代码（OTHER）排在全部表内代码之后
fn region_rank(code: &str) -> usize {
    REGION_CODES
        .iter()
        .position(|c| *c == code)
        .unwrap_or(REGION_CODES.len())
}

impl Database {
    pub fn product_rows(&self) -> rusqlite::Result<Vec<ProductRow>> {
        self.with_conn(product_rows_conn)
    }

    /// 在用（未下线）的商品数：数量骤降保护按它判断
    pub fn active_product_count(&self) -> rusqlite::Result<i64> {
        self.with_conn(|c| {
            c.query_row("SELECT COUNT(*) FROM products WHERE active = 1", [], |r| r.get(0))
        })
    }

    pub fn product_count(&self) -> rusqlite::Result<i64> {
        self.with_conn(|c| c.query_row("SELECT COUNT(*) FROM products", [], |r| r.get(0)))
    }

    pub fn get_product_full(&self, product_id: i64) -> rusqlite::Result<Option<ProductFull>> {
        self.with_conn(|c| {
            let mut stmt = c.prepare(
                "SELECT p.id, p.vendor_key, v.name, p.series_name, p.name, p.price, p.price_usd,
                        p.region, p.region_cn, p.route, p.unit, p.promo, p.buy_url, p.status,
                        CASE WHEN w.product_id IS NULL THEN 0 ELSE 1 END
                 FROM products p
                 JOIN vendors v ON v.key = p.vendor_key
                 LEFT JOIN watchlist w ON w.product_id = p.id
                 WHERE p.id = ?",
            )?;
            let mut rows = stmt.query_map(params![product_id], |row| {
                Ok(ProductFull {
                    id: row.get(0)?,
                    vendor_key: row.get(1)?,
                    vendor_name: row.get(2)?,
                    series_name: row.get(3)?,
                    name: row.get(4)?,
                    price: row.get(5)?,
                    price_usd: row.get(6)?,
                    region: row.get(7)?,
                    region_cn: row.get(8)?,
                    route: row.get(9)?,
                    unit: row.get(10)?,
                    promo: row.get(11)?,
                    buy_url: row.get(12)?,
                    status: row.get(13)?,
                    watched: row.get::<_, i64>(14)? != 0,
                })
            })?;
            rows.next().transpose()
        })
    }

    /// 总览计数（含 24h 事件/告警数）
    pub fn counts(&self) -> rusqlite::Result<Counts> {
        let since = (chrono::Utc::now() - chrono::Duration::hours(24))
            .to_rfc3339_opts(chrono::SecondsFormat::Secs, false);
        self.with_conn(|c| {
            let (total, ok, oos) = c.query_row(
                "SELECT COUNT(*),
                        COALESCE(SUM(status = 1), 0),
                        COALESCE(SUM(status = 0), 0)
                 FROM products WHERE active = 1",
                [],
                |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?, row.get::<_, i64>(2)?)),
            )?;
            // 只数商品还在用的关注（下线的商品不再计入）
            let watched: i64 = c.query_row(
                "SELECT COUNT(*) FROM watchlist w JOIN products p ON p.id = w.product_id
                 WHERE p.active = 1",
                [],
                |r| r.get(0),
            )?;
            let events_24h: i64 = c.query_row(
                "SELECT COUNT(*) FROM events WHERE created_at >= ?",
                params![since],
                |r| r.get(0),
            )?;
            let alerts_24h: i64 = c.query_row(
                "SELECT COUNT(*) FROM alerts WHERE sent_at >= ?",
                params![since],
                |r| r.get(0),
            )?;
            Ok(Counts {
                total,
                ok,
                oos,
                watched,
                events_24h,
                alerts_24h,
            })
        })
    }

    pub fn query_products(&self, query: &ProductQuery) -> rusqlite::Result<ProductPage> {
        let limit = query.limit.clamp(1, 2000);
        let offset = query.offset.max(0);
        let order_sql = sort_sql(&query.sort);

        self.with_conn(|c| {
            let (where_sql, params) = build_where(query);
            // 派生条件 SQL 写不出来：先把候选行按派生值筛一遍，留下的套餐 id 拼进 WHERE，
            // 计数和分页两条 SQL 共用；没有派生条件时不追加，走原来的查询
            let id_filter = if derived_active(query) {
                let kept: Vec<i64> = load_derived(c, query)?
                    .into_iter()
                    .filter(|(_, d)| {
                        passes_common(d, query) && passes_region(d, query) && passes_route(d, query)
                    })
                    .map(|(id, _)| id)
                    .collect();
                if kept.is_empty() {
                    return Ok(ProductPage { total: 0, items: vec![] });
                }
                let ids = kept.iter().map(i64::to_string).collect::<Vec<_>>().join(", ");
                format!(" AND p.id IN ({ids})")
            } else {
                String::new()
            };
            let base_sql = format!("{FROM_SQL} WHERE {where_sql}{id_filter}");
            let total: i64 = c.query_row(
                &format!("SELECT COUNT(*) {base_sql}"),
                rusqlite::params_from_iter(params.iter().map(|p| p.as_ref())),
                |r| r.get(0),
            )?;

            let mut stmt = c.prepare(&format!(
                "SELECT p.id, p.vendor_key, v.name, p.series_key, p.series_name, p.name,
                        p.price, p.price_usd, p.region, p.region_cn, p.region_flag, p.unit,
                        p.spec_json, p.route, p.ip_attr, p.promo, p.promo_exp, p.buy_url,
                        p.buy_mode, p.blog_url, p.order_text, p.status, p.first_seen,
                        p.last_seen, p.last_change,
                        CASE WHEN w.product_id IS NULL THEN 0 ELSE 1 END
                 {base_sql}
                 ORDER BY {order_sql}
                 LIMIT ? OFFSET ?"
            ))?;
            let mut all_params = params;
            all_params.push(Box::new(limit));
            all_params.push(Box::new(offset));
            let rows = stmt.query_map(
                rusqlite::params_from_iter(all_params.iter().map(|p| p.as_ref())),
                row_to_product_view,
            )?;
            let items = rows.collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(ProductPage { total, items })
        })
    }

    /// 库存页地区、线路标签上的联动数量。
    /// 地区行的数字不含地区条件（其余条件含线路都算），线路行的数字不含线路条件（其余条件含地区都算）；
    /// SQL 条件对两行都生效
    pub fn filter_stats(&self, query: &ProductQuery) -> rusqlite::Result<FilterStats> {
        self.with_conn(|c| {
            let rows = load_derived(c, query)?; // SQL 条件已生效
            // 地区行：去掉地区条件，其余全算（含线路）
            let for_region_chips: Vec<&Derived> = rows
                .iter()
                .filter(|(_, d)| passes_common(d, query) && passes_route(d, query))
                .map(|(_, d)| d)
                .collect();
            // 线路行：去掉线路条件，其余全算（含地区）。两组并列，不是包含关系
            let for_route_chips: Vec<&Derived> = rows
                .iter()
                .filter(|(_, d)| passes_common(d, query) && passes_region(d, query))
                .map(|(_, d)| d)
                .collect();
            // 线路行固定列出全部标签，没有套餐的记 0
            let routes = RouteTag::ALL
                .iter()
                .map(|&tag| RouteChip {
                    tag: tag.as_str().to_string(),
                    count: for_route_chips
                        .iter()
                        .filter(|d| route_matches(&d.route, tag))
                        .count() as i64,
                })
                .collect();
            Ok(FilterStats {
                region_total: for_region_chips.len() as i64,
                regions: region_chips(&for_region_chips, query),
                route_total: for_route_chips.len() as i64,
                routes,
            })
        })
    }

    pub fn list_vendors(&self) -> rusqlite::Result<Vec<VendorStat>> {
        self.with_conn(|c| {
            let mut stmt = c.prepare(
                "SELECT v.key, v.name, v.logo,
                        COUNT(p.id) AS total,
                        COALESCE(SUM(CASE WHEN p.status = 1 THEN 1 ELSE 0 END), 0) AS ok
                 FROM vendors v
                 LEFT JOIN products p ON p.vendor_key = v.key AND p.active = 1
                 GROUP BY v.key
                 HAVING total > 0
                 ORDER BY total DESC, v.name ASC",
            )?;
            let rows = stmt.query_map([], |row| {
                Ok(VendorStat {
                    key: row.get(0)?,
                    name: row.get(1)?,
                    logo: row.get(2)?,
                    total: row.get(3)?,
                    ok: row.get(4)?,
                })
            })?;
            rows.collect()
        })
    }
}

/// 组装 WHERE 条件与参数（count 与列表两查共用）
fn build_where(query: &ProductQuery) -> (String, Vec<Box<dyn rusqlite::ToSql>>) {
    let mut where_sql = String::from("p.active = 1");
    let mut params: Vec<Box<dyn rusqlite::ToSql>> = Vec::new();

    match query.status.as_str() {
        "in" => where_sql.push_str(" AND p.status = 1"),
        "out" => where_sql.push_str(" AND p.status = 0"),
        _ => {}
    }
    // 供应商多选：过滤空串后非空列表拼 IN；None / 空列表 = 不过滤
    let vendors: Vec<String> = query
        .vendors
        .as_deref()
        .unwrap_or_default()
        .iter()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
        .collect();
    if !vendors.is_empty() {
        let placeholders = vec!["?"; vendors.len()].join(", ");
        where_sql.push_str(&format!(" AND p.vendor_key IN ({placeholders})"));
        for v in vendors {
            params.push(Box::new(v));
        }
    }
    if let Some(q) = query.q.as_deref().filter(|s| !s.trim().is_empty()) {
        let like = format!("%{}%", q.trim());
        where_sql.push_str(
            " AND (p.name LIKE ? OR p.series_name LIKE ? OR v.name LIKE ? \
               OR p.region_cn LIKE ? OR p.route LIKE ? OR p.promo LIKE ? \
               OR p.promo_exp LIKE ? OR p.ip_attr LIKE ? OR p.spec_json LIKE ?)",
        );
        for _ in 0..9 {
            params.push(Box::new(like.clone()));
        }
    }
    if let Some(min) = query.min_price {
        where_sql.push_str(" AND p.price_usd >= ?");
        params.push(Box::new(min));
    }
    if let Some(max) = query.max_price {
        where_sql.push_str(" AND p.price_usd <= ?");
        params.push(Box::new(max));
    }
    if query.watch {
        where_sql.push_str(" AND w.product_id IS NOT NULL");
    }
    (where_sql, params)
}

fn row_to_product_view(row: &rusqlite::Row) -> rusqlite::Result<ProductView> {
    let spec_json: String = row.get(12)?;
    let spec = serde_json::from_str(&spec_json).unwrap_or_else(|_| serde_json::json!({}));
    Ok(ProductView {
        id: row.get(0)?,
        vendor_key: row.get(1)?,
        vendor_name: row.get(2)?,
        series_key: row.get(3)?,
        series_name: row.get(4)?,
        name: row.get(5)?,
        price: row.get(6)?,
        price_usd: row.get(7)?,
        region: row.get(8)?,
        region_cn: row.get(9)?,
        region_flag: row.get(10)?,
        unit: row.get(11)?,
        spec,
        route: row.get(13)?,
        ip_attr: row.get(14)?,
        promo: row.get(15)?,
        promo_exp: row.get(16)?,
        buy_url: row.get(17)?,
        buy_mode: row.get(18)?,
        blog_url: row.get(19)?,
        order_text: row.get(20)?,
        status: row.get::<_, i64>(21)? != 0,
        first_seen: row.get(22)?,
        last_seen: row.get(23)?,
        last_change: row.get(24)?,
        watched: row.get::<_, i64>(25)? != 0,
    })
}

/// 排序白名单（与旧版 SORT_SQL 一致）
fn sort_sql(sort: &str) -> &'static str {
    match sort {
        "price_asc" => "p.price_usd IS NULL, p.price_usd ASC, p.name ASC",
        "price_desc" => "p.price_usd IS NULL, p.price_usd DESC, p.name ASC",
        "name" => "p.name COLLATE NOCASE ASC",
        "change" => "COALESCE(p.last_change, p.first_seen) DESC",
        "vendor" => "v.name COLLATE NOCASE ASC, p.price_usd IS NULL, p.price_usd ASC",
        _ => "p.status DESC, p.price_usd IS NULL, p.price_usd ASC, p.name ASC",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::monitor::normalize::test_util;
    use crate::store::test_db;

    #[test]
    fn seed_query_and_counts() {
        let db = test_db();
        let d1 = test_util::sample_product_draft();
        let mut d2 = test_util::sample_product_draft();
        d2.name = "东京 2C2G".into();
        d2.source_id = "vultr-default-tokyo-2c2g".into();
        d2.status = 0;
        // 第二个商家，验证供应商多选过滤
        let mut d3 = test_util::sample_product_draft();
        d3.vendor_key = "bwg".into();
        d3.name = "东京 1C1G BWG".into();
        d3.source_id = "bwg-default-tokyo-1c1g".into();
        d3.status = 0;

        db.with_tx(|tx| {
            upsert_vendor(tx, "vultr", "Vultr", "")?;
            upsert_vendor(tx, "bwg", "BandwagonHost", "")?;
            upsert_series(tx, "vultr", "默认", "默认", "东京")?;
            upsert_series(tx, "bwg", "默认", "默认", "东京")?;
            insert_product(tx, &d1, "2026-01-01T00:00:00+00:00")?;
            insert_product(tx, &d2, "2026-01-01T00:00:00+00:00")?;
            insert_product(tx, &d3, "2026-01-01T00:00:00+00:00")?;
            Ok(())
        })
        .unwrap();

        assert_eq!(db.product_count().unwrap(), 3);

        let page = db
            .query_products(&ProductQuery {
                status: "in".into(),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(page.total, 1);
        assert_eq!(page.items[0].name, "东京 1C1G");

        // 供应商多选：单选一家 / 多选两家 / 空数组（=不过滤）/ 不传
        let by_vendors = |vendors: Option<Vec<&str>>| {
            db.query_products(&ProductQuery {
                vendors: vendors.map(|v| v.into_iter().map(String::from).collect()),
                ..Default::default()
            })
            .unwrap()
            .total
        };
        assert_eq!(by_vendors(Some(vec!["vultr"])), 2);
        assert_eq!(by_vendors(Some(vec!["vultr", "bwg"])), 3);
        assert_eq!(by_vendors(Some(vec![])), 3);
        assert_eq!(by_vendors(None), 3);

        let counts = db.counts().unwrap();
        assert_eq!((counts.total, counts.ok, counts.oos), (3, 1, 2));

        let vendors = db.list_vendors().unwrap();
        assert_eq!(vendors.len(), 2);
        assert_eq!(vendors[0].total, 2);
    }

    #[test]
    fn mark_inactive_and_list() {
        let db = test_db();
        let d = test_util::sample_product_draft();
        db.with_tx(|tx| {
            upsert_vendor(tx, "vultr", "Vultr", "")?;
            upsert_series(tx, "vultr", "默认", "默认", "东京")?;
            insert_product(tx, &d, "2026-01-01T00:00:00+00:00")
        })
        .unwrap();

        let rows = db.product_rows().unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].id, 1);
        assert_eq!(rows[0].source_id, "vultr-default-tokyo-1c1g");
        assert_eq!(rows[0].name, "东京 1C1G");
        assert_eq!((rows[0].region.as_str(), rows[0].buy_url.as_str()), ("JP", "https://example.com/buy"));

        // 下一轮未见 → 下线
        let removed = db
            .with_tx(|tx| mark_inactive(tx, "2026-01-02T00:00:00+00:00"))
            .unwrap();
        assert_eq!(removed, 1);
        assert_eq!(db.query_products(&ProductQuery::default()).unwrap().total, 0);
    }

    /// 一款上游商品一条记录：名字、地区都不同也只是编号相同，也不允许
    #[test]
    fn source_id_is_unique_in_products() {
        let db = test_db();
        let d = test_util::sample_product_draft();
        db.with_tx(|tx| {
            upsert_vendor(tx, "vultr", "Vultr", "")?;
            upsert_series(tx, "vultr", "默认", "默认", "东京")?;
            insert_product(tx, &d, "2026-01-01T00:00:00+00:00")?;
            let mut same_id = d.clone();
            same_id.name = "东京 2C2G".into();
            same_id.region = "US".into();
            assert!(insert_product(tx, &same_id, "2026-01-01T00:00:00+00:00").is_err());
            Ok(())
        })
        .unwrap();
        assert_eq!(db.product_count().unwrap(), 1);
    }

    /// 更新时连编号和四个身份字段一起写：上游改名、挪系列、换编号都在这里落实
    #[test]
    fn update_product_rewrites_identity_fields() {
        let db = test_db();
        let mut d = test_util::sample_product_draft();
        db.with_tx(|tx| {
            upsert_vendor(tx, "vultr", "Vultr", "")?;
            upsert_vendor(tx, "dmit", "DMIT", "")?;
            upsert_series(tx, "vultr", "默认", "默认", "东京")?;
            upsert_series(tx, "dmit", "Pro", "Pro", "洛杉矶")?;
            insert_product(tx, &d, "2026-01-01T00:00:00+00:00")?;
            Ok(())
        })
        .unwrap();

        d.source_id = "dmit-pro-lax-1c1g".into();
        d.vendor_key = "dmit".into();
        d.series_key = "Pro".into();
        d.series_name = "Pro".into();
        d.name = "洛杉矶 1C1G".into();
        db.with_tx(|tx| update_product(tx, 1, &d, "2026-02-01T00:00:00+00:00"))
            .unwrap();

        let rows = db.product_rows().unwrap();
        assert_eq!(rows.len(), 1);
        let row = &rows[0];
        assert_eq!(row.id, 1);
        assert_eq!(row.source_id, "dmit-pro-lax-1c1g");
        assert_eq!(row.vendor_key, "dmit");
        assert_eq!(row.series_key, "Pro");
        assert_eq!(row.name, "洛杉矶 1C1G");
    }

    /// 总览的"关注"数只数商品还在用的
    #[test]
    fn watched_count_only_counts_active_products() {
        let db = test_db();
        let d = test_util::sample_product_draft();
        let pid = db
            .with_tx(|tx| {
                upsert_vendor(tx, "vultr", "Vultr", "")?;
                upsert_series(tx, "vultr", "默认", "默认", "东京")?;
                insert_product(tx, &d, "2026-01-01T00:00:00+00:00")
            })
            .unwrap();
        assert_eq!(db.toggle_watch(pid).unwrap(), Some(true));
        assert_eq!(db.counts().unwrap().watched, 1);

        // 商品下线后不再计入；关注本身还在
        db.with_tx(|tx| mark_inactive(tx, "2026-01-02T00:00:00+00:00"))
            .unwrap();
        let counts = db.counts().unwrap();
        assert_eq!(counts.watched, 0);
        assert_eq!(counts.total, 0);
    }

    /// 在用数不含已下线的行；全表行数照旧
    #[test]
    fn active_product_count_excludes_inactive() {
        let db = test_db();
        let d1 = test_util::sample_product_draft();
        let mut d2 = test_util::sample_product_draft();
        d2.name = "东京 2C2G".into();
        d2.source_id = "vultr-default-tokyo-2c2g".into();
        db.with_tx(|tx| {
            upsert_vendor(tx, "vultr", "Vultr", "")?;
            upsert_series(tx, "vultr", "默认", "默认", "东京")?;
            insert_product(tx, &d1, "2026-01-01T00:00:00+00:00")?;
            insert_product(tx, &d2, "2026-01-01T00:00:00+00:00")?;
            Ok(())
        })
        .unwrap();
        assert_eq!(db.active_product_count().unwrap(), 2);

        db.with_tx(|tx| {
            tx.execute("UPDATE products SET active = 0 WHERE source_id = ?1", [&d2.source_id])?;
            Ok(())
        })
        .unwrap();
        assert_eq!(db.active_product_count().unwrap(), 1);
        assert_eq!(db.product_count().unwrap(), 2);
    }

    /// 造一款套餐用的一行
    struct Seed<'a> {
        name: &'a str,
        region_cn: &'a str,
        route: &'a str,
        spec_json: &'a str,
        price: &'a str,
        unit: &'a str,
        status: i64,
        promo: &'a str,
        promo_exp: &'a str,
        blog_url: &'a str,
        ip_attr: &'a str,
    }

    /// 入库 7 款套餐，返回 id。下面各用例的期望值都由这张表算出：
    ///
    /// | # | 名称 | 地区代码 | 线路标签 | 场景 | CPU / 内存 / 存储 / 带宽 / 流量 | 月均价 | 有货 |
    /// |---|---|---|---|---|---|---|---|
    /// | 1 | 东京 1C1G | JP | Softbank | 含优惠码、有测评报告 | 1 / 1 / 10 / 1000 / 1024 | 36.3 | 是 |
    /// | 2 | 洛杉矶 2C2G | US（Los Angeles 归美国） | CN2GIA、9929、CMIN2 | 三网优化、欧美线路 | 2 / 2 / 20 / 500 / 2048 | 5.0 | 是 |
    /// | 3 | 洛杉矶 4C4G | US | CN2GT、10099、CMI | 欧美线路 | 4 / 4 / 40 / 100 / 500 | 39.9 | 否 |
    /// | 4 | 香港 8C8G | MULTI（带斜杠） | 9929 | 三网优化 | 8 / 8 / 160 / 2500 / 不限 | 176.7 | 是 |
    /// | 5 | 法兰克福 CN2GIA | DE | CN2GIA、CMIN2 | 三网优化、欧美线路、ISP / 家宽 | 16 / 16 / 320 / 10000 / 16384 | 500.0 | 是 |
    /// | 6 | 玩具机 | TOY | 无 | 无 | 1 / 0.5 / 5 / 100 / 500 | 0.8 | 是 |
    /// | 7 | 普通线路 | US | 无 | 欧美线路、ISP / 家宽 | 规格全缺（都是 0） | 2167.8 | 否 |
    fn seed_filter_fixture(db: &Database) -> Vec<i64> {
        let rows = [
            Seed { name: "东京 1C1G", region_cn: "日本东京", route: "软银",
                spec_json: r#"{"💻 CPU":"1核","🔧 内存":"1GB","💾 存储":"10GB","🌐 流量":"1TB","⚡ 带宽":"1G"}"#,
                price: "$5.00", unit: "月", status: 1, promo: "NEW10", promo_exp: "",
                blog_url: "https://example.com/review", ip_attr: "" },
            Seed { name: "洛杉矶 2C2G", region_cn: "Los Angeles", route: "CN2GIA+9929+CMIN2",
                spec_json: r#"{"💻 CPU":"2核","🔧 内存":"2GB","💾 存储":"20GB","🌐 流量":"2TB","⚡ 带宽":"500Mbps"}"#,
                price: "¥60", unit: "年", status: 1, promo: "", promo_exp: "", blog_url: "", ip_attr: "" },
            Seed { name: "洛杉矶 4C4G", region_cn: "美国", route: "CN2GT+10099+CMI",
                spec_json: r#"{"💻 CPU":"4核","🔧 内存":"4GB","💾 存储":"40GB","🌐 流量":"500GB","⚡ 带宽":"100Mbps"}"#,
                price: "$66", unit: "年", status: 0, promo: "", promo_exp: "长期有效", blog_url: "#", ip_attr: "" },
            Seed { name: "香港 8C8G", region_cn: "香港/新加坡/日本", route: "三网9929优化",
                spec_json: r#"{"💻 CPU":"8核","🔧 内存":"8GB","💾 存储":"160GB","🌐 流量":"不限流量","⚡ 带宽":"2.5Gb"}"#,
                price: "C$33.99", unit: "月", status: 1, promo: "", promo_exp: "", blog_url: "", ip_attr: "" },
            Seed { name: "法兰克福 CN2GIA", region_cn: "德国", route: "电信/联通CN2GIA，移动CMIN2",
                spec_json: r#"{"💻 CPU":"16核","🔧 内存":"16GB","💾 存储":"320GB","🌐 流量":"16TB","⚡ 带宽":"10Gbps","🏠 IP 属性":"Hinet家宽"}"#,
                price: "￥499.99", unit: "月", status: 1, promo: "", promo_exp: "", blog_url: "", ip_attr: "" },
            Seed { name: "玩具机", region_cn: "玩具LXC", route: "",
                spec_json: r#"{"💻 CPU":"1核","🔧 内存":"512M","💾 存储":"5GB","🌐 流量":"500G","⚡ 带宽":"100Mb"}"#,
                price: "¥10", unit: "年", status: 1, promo: "", promo_exp: "", blog_url: "", ip_attr: "" },
            Seed { name: "普通线路", region_cn: "美国", route: "普通直连", spec_json: "{}",
                price: "$299", unit: "月", status: 0, promo: "", promo_exp: "", blog_url: "", ip_attr: "动态家宽" },
        ];
        db.with_tx(|tx| {
            upsert_vendor(tx, "bwg", "BandwagonHost", "")?;
            upsert_series(tx, "bwg", "默认", "默认", "")?;
            let mut ids = Vec::new();
            for r in &rows {
                let mut d = test_util::sample_product_draft();
                d.vendor_key = "bwg".into();
                d.name = r.name.into();
                d.source_id = format!("bwg-default-{}", r.name);
                d.region_cn = r.region_cn.into();
                d.route = r.route.into();
                d.spec_json = r.spec_json.into();
                d.price = r.price.into();
                d.price_usd = None;
                d.unit = r.unit.into();
                d.status = r.status;
                d.promo = r.promo.into();
                d.promo_exp = r.promo_exp.into();
                d.blog_url = r.blog_url.into();
                d.ip_attr = r.ip_attr.into();
                ids.push(insert_product(tx, &d, "2026-01-01T00:00:00+00:00")?);
            }
            Ok(ids)
        })
        .unwrap()
    }

    /// 查询结果的套餐名，排序后返回（断言不依赖返回顺序）
    fn names(db: &Database, query: &ProductQuery) -> Vec<String> {
        let mut v: Vec<String> = db
            .query_products(query)
            .unwrap()
            .items
            .into_iter()
            .map(|p| p.name)
            .collect();
        v.sort();
        v
    }

    fn sorted(v: &[&str]) -> Vec<String> {
        let mut s: Vec<String> = v.iter().map(|x| x.to_string()).collect();
        s.sort();
        s
    }

    fn regions(s: &FilterStats) -> Vec<(String, i64)> {
        s.regions.iter().map(|r| (r.code.clone(), r.count)).collect()
    }

    fn routes(s: &FilterStats) -> Vec<(String, i64)> {
        s.routes.iter().map(|r| (r.tag.clone(), r.count)).collect()
    }

    fn pairs(v: &[(&str, i64)]) -> Vec<(String, i64)> {
        v.iter().map(|(k, n)| (k.to_string(), *n)).collect()
    }

    #[test]
    fn query_without_derived_filters_is_unchanged() {
        let db = test_db();
        seed_filter_fixture(&db);
        assert_eq!(names(&db, &ProductQuery::default()).len(), 7);
        let page = db.query_products(&ProductQuery { limit: 2, ..Default::default() }).unwrap();
        assert_eq!((page.total, page.items.len()), (7, 2));
        let q = ProductQuery { status: "in".into(), ..Default::default() };
        assert_eq!(names(&db, &q).len(), 5);
    }

    #[test]
    fn scene_filters() {
        let db = test_db();
        seed_filter_fixture(&db);
        let run = |scenes: &[&str]| {
            names(&db, &ProductQuery {
                scenes: scenes.iter().map(|s| s.to_string()).collect(),
                ..Default::default()
            })
        };
        assert_eq!(run(&["china_opt"]), sorted(&["洛杉矶 2C2G", "香港 8C8G", "法兰克福 CN2GIA"]));
        assert_eq!(run(&["apac"]), vec!["东京 1C1G".to_string()]);
        assert_eq!(run(&["eu_us"]), sorted(&["洛杉矶 2C2G", "洛杉矶 4C4G", "法兰克福 CN2GIA", "普通线路"]));
        assert_eq!(run(&["isp_home"]), sorted(&["法兰克福 CN2GIA", "普通线路"]));
        assert_eq!(run(&["has_promo"]), vec!["东京 1C1G".to_string()]);
        assert_eq!(run(&["has_review"]), vec!["东京 1C1G".to_string()]);
        // 多个场景要同时满足
        assert_eq!(run(&["china_opt", "eu_us"]), sorted(&["洛杉矶 2C2G", "法兰克福 CN2GIA"]));
    }

    #[test]
    fn route_and_region_filters() {
        let db = test_db();
        seed_filter_fixture(&db);
        let run = |q: ProductQuery| names(&db, &q);
        // CN2 不命中 CN2GIA / CN2GT，CMI 不命中 CMIN2
        assert_eq!(run(ProductQuery { route: Some("CN2GIA".into()), ..Default::default() }), sorted(&["洛杉矶 2C2G", "法兰克福 CN2GIA"]));
        assert_eq!(run(ProductQuery { route: Some("CN2GT".into()), ..Default::default() }), vec!["洛杉矶 4C4G".to_string()]);
        assert_eq!(run(ProductQuery { route: Some("CMI".into()), ..Default::default() }), vec!["洛杉矶 4C4G".to_string()]);
        assert_eq!(run(ProductQuery { route: Some("9929".into()), ..Default::default() }), sorted(&["洛杉矶 2C2G", "香港 8C8G"]));
        assert_eq!(run(ProductQuery { route: Some("Softbank".into()), ..Default::default() }), vec!["东京 1C1G".to_string()]);
        // 地区按分组代码：Los Angeles 归美国，带斜杠的归多节点
        assert_eq!(run(ProductQuery { region: Some("US".into()), ..Default::default() }), sorted(&["洛杉矶 2C2G", "洛杉矶 4C4G", "普通线路"]));
        assert_eq!(run(ProductQuery { region: Some("MULTI".into()), ..Default::default() }), vec!["香港 8C8G".to_string()]);
        assert_eq!(run(ProductQuery { region: Some("TOY".into()), ..Default::default() }), vec!["玩具机".to_string()]);
        // 派生条件和 SQL 条件叠加
        assert_eq!(run(ProductQuery { region: Some("US".into()), scenes: vec!["china_opt".into()], ..Default::default() }), vec!["洛杉矶 2C2G".to_string()]);
        assert_eq!(run(ProductQuery { status: "in".into(), route: Some("9929".into()), ..Default::default() }), sorted(&["洛杉矶 2C2G", "香港 8C8G"]));
    }

    #[test]
    fn spec_and_budget_filters() {
        let db = test_db();
        seed_filter_fixture(&db);
        let run = |q: ProductQuery| names(&db, &q);
        let min_cpu = |v: f64| ProductQuery { min_cpu: Some(v), ..Default::default() };
        let min_ram_gb = |v: f64| ProductQuery { min_ram_gb: Some(v), ..Default::default() };
        let min_disk_gb = |v: f64| ProductQuery { min_disk_gb: Some(v), ..Default::default() };
        let min_bandwidth_mbps = |v: f64| ProductQuery { min_bandwidth_mbps: Some(v), ..Default::default() };
        let min_traffic_gb = |v: f64| ProductQuery { min_traffic_gb: Some(v), ..Default::default() };
        let max_monthly_cny = |v: f64| ProductQuery { max_monthly_cny: Some(v), ..Default::default() };
        assert_eq!(run(min_cpu(4.0)), sorted(&["洛杉矶 4C4G", "香港 8C8G", "法兰克福 CN2GIA"]));
        assert_eq!(run(min_ram_gb(0.75)), sorted(&["东京 1C1G", "洛杉矶 2C2G", "洛杉矶 4C4G", "香港 8C8G", "法兰克福 CN2GIA"]));
        assert_eq!(run(min_disk_gb(20.0)), sorted(&["洛杉矶 2C2G", "洛杉矶 4C4G", "香港 8C8G", "法兰克福 CN2GIA"]));
        assert_eq!(run(min_bandwidth_mbps(500.0)), sorted(&["东京 1C1G", "洛杉矶 2C2G", "香港 8C8G", "法兰克福 CN2GIA"]));
        // 不限流量算无限
        assert_eq!(run(min_traffic_gb(2048.0)), sorted(&["洛杉矶 2C2G", "香港 8C8G", "法兰克福 CN2GIA"]));
        // 36.3 / 5.0 / 39.9 / 0.8 四款在 40 以内
        assert_eq!(run(max_monthly_cny(40.0)), sorted(&["东京 1C1G", "洛杉矶 2C2G", "洛杉矶 4C4G", "玩具机"]));
        // 规格全缺的套餐在设了档位后被排除，其余 6 款都在
        let got = run(min_cpu(1.0));
        assert_eq!(got.len(), 6);
        assert!(!got.contains(&"普通线路".to_string()));
    }

    #[test]
    fn search_hits_spec_ip_attr_and_promo_exp() {
        let db = test_db();
        seed_filter_fixture(&db);
        let run = |q: &str| names(&db, &ProductQuery { q: Some(q.into()), ..Default::default() });
        assert_eq!(run("Hinet"), vec!["法兰克福 CN2GIA".to_string()]); // 规格里的 IP 属性
        assert_eq!(run("动态家宽"), vec!["普通线路".to_string()]); // ip_attr
        assert_eq!(run("长期有效"), vec!["洛杉矶 4C4G".to_string()]); // 优惠码说明
    }

    #[test]
    fn derived_filter_with_no_match_returns_empty_page() {
        let db = test_db();
        seed_filter_fixture(&db);
        // 夹具里没有「纯 CN2」的套餐
        let page = db.query_products(&ProductQuery { route: Some("CN2".into()), ..Default::default() }).unwrap();
        assert_eq!((page.total, page.items.len()), (0, 0));
    }

    #[test]
    fn derived_filters_keep_pagination() {
        let db = test_db();
        seed_filter_fixture(&db);
        let page = db
            .query_products(&ProductQuery { route: Some("9929".into()), limit: 1, offset: 1, ..Default::default() })
            .unwrap();
        assert_eq!((page.total, page.items.len()), (2, 1));
        assert_eq!(page.items[0].name, "香港 8C8G"); // 默认排序下「洛杉矶 2C2G」排第一
    }

    #[test]
    fn filter_stats_facets() {
        let db = test_db();
        seed_filter_fixture(&db);
        let all = db.filter_stats(&ProductQuery::default()).unwrap();
        assert_eq!((all.region_total, all.route_total), (7, 7));
        assert_eq!(regions(&all), pairs(&[("US", 3), ("JP", 1), ("DE", 1), ("TOY", 1), ("MULTI", 1)])); // 表顺序
        let all_routes = pairs(&[
            ("CN2GIA", 2), ("CTGGIA", 0), ("9929", 2), ("CMIN2", 2), ("10099", 1), ("4837", 0), ("CMI", 1),
            ("CN2", 0), ("CN2GT", 1), ("Softbank", 1), ("IIJ", 0), ("直连优化", 0), ("移动优化", 0), ("国际线路", 0),
        ]);
        assert_eq!(routes(&all), all_routes);

        // 选了地区：地区行数字不变，线路行按地区重算
        let s = db.filter_stats(&ProductQuery { region: Some("US".into()), ..Default::default() }).unwrap();
        assert_eq!((s.region_total, s.route_total), (7, 3));
        assert_eq!(regions(&s), regions(&all));
        assert_eq!(routes(&s), pairs(&[
            ("CN2GIA", 1), ("CTGGIA", 0), ("9929", 1), ("CMIN2", 1), ("10099", 1), ("4837", 0), ("CMI", 1),
            ("CN2", 0), ("CN2GT", 1), ("Softbank", 0), ("IIJ", 0), ("直连优化", 0), ("移动优化", 0), ("国际线路", 0),
        ]));

        // 选了线路：线路行数字不变，地区行按线路重算
        let s = db.filter_stats(&ProductQuery { route: Some("9929".into()), ..Default::default() }).unwrap();
        assert_eq!((s.region_total, s.route_total), (2, 7));
        assert_eq!(regions(&s), pairs(&[("US", 1), ("MULTI", 1)]));
        assert_eq!(routes(&s), all_routes);

        // SQL 条件对两行都生效
        let s = db.filter_stats(&ProductQuery { status: "in".into(), ..Default::default() }).unwrap();
        assert_eq!((s.region_total, s.route_total), (5, 5));
        assert_eq!(regions(&s), pairs(&[("US", 1), ("JP", 1), ("DE", 1), ("TOY", 1), ("MULTI", 1)]));
    }

    #[test]
    fn filter_stats_keeps_selected_region_at_zero() {
        let db = test_db();
        seed_filter_fixture(&db);
        // 已选地区在其他条件下没有套餐：仍以 0 返回，排在自己的表位置上
        let s = db
            .filter_stats(&ProductQuery {
                region: Some("HK".into()),
                scenes: vec!["isp_home".into()],
                ..Default::default()
            })
            .unwrap();
        assert_eq!(regions(&s), pairs(&[("HK", 0), ("US", 1), ("DE", 1)]));
        assert_eq!((s.region_total, s.route_total), (2, 0));
    }
}
