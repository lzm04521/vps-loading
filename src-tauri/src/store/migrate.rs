//! 老库升级：products 从"按名字唯一"换成"按上游编号唯一"。
//! 规则见 doc/20261227-设计文档-商品身份换为上游编号.md 第 2 节。

use rusqlite::Connection;

use crate::store::{Database, PRODUCTS_COLUMNS, PRODUCTS_INDEXES, meta};

/// 升级前 products 表的列（不含 source_id）
const LEGACY_COLUMNS: &str = "id, vendor_key, series_key, series_name, name, price, price_usd, \
     region, region_cn, region_flag, unit, spec_json, route, ip_attr, promo, promo_exp, \
     buy_url, buy_mode, blog_url, order_text, status, active, first_seen, last_seen, last_change";

/// 需要时升级（products 表存在且没有 source_id 列）。返回这次是否做了升级
pub fn upgrade(db: &Database) -> Result<bool, String> {
    if !db.with_conn(needs_upgrade).map_err(|e| format!("检查数据库结构失败: {e}"))? {
        return Ok(false);
    }
    db.with_tx(rebuild).map_err(|e| format!("重建商品表失败: {e}"))?;
    tracing::info!("数据库已升级：商品改按上游编号区分");
    Ok(true)
}

/// products 表存在、且没有 source_id 列才算需要升级（新库建出来就是新结构）
pub(crate) fn needs_upgrade(conn: &Connection) -> rusqlite::Result<bool> {
    let table: i64 = conn.query_row(
        "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = 'products'",
        [],
        |r| r.get(0),
    )?;
    if table == 0 {
        return Ok(false);
    }
    let column: i64 = conn.query_row(
        "SELECT COUNT(*) FROM pragma_table_info('products') WHERE name = 'source_id'",
        [],
        |r| r.get(0),
    )?;
    Ok(column == 0)
}

/// 事务体：整表重建，本地整数编号原样保留，旧记录的编号先写占位值
fn rebuild(tx: &rusqlite::Transaction) -> rusqlite::Result<()> {
    tx.execute_batch(&format!(
        "CREATE TABLE products_new ({PRODUCTS_COLUMNS});
         INSERT INTO products_new(source_id, {LEGACY_COLUMNS})
             SELECT 'legacy:' || id, {LEGACY_COLUMNS} FROM products ORDER BY id;
         DROP TABLE products;
         ALTER TABLE products_new RENAME TO products;
         {PRODUCTS_INDEXES}"
    ))?;
    // 自增计数接到迁移前的最大编号上，不赌删表、改名对它的影响
    let max_id: i64 =
        tx.query_row("SELECT COALESCE(MAX(id), 0) FROM products", [], |r| r.get(0))?;
    if max_id > 0 {
        tx.execute("DELETE FROM sqlite_sequence WHERE name = 'products_new'", [])?;
        let updated =
            tx.execute("UPDATE sqlite_sequence SET seq = ?1 WHERE name = 'products'", [max_id])?;
        if updated == 0 {
            tx.execute(
                "INSERT INTO sqlite_sequence(name, seq) VALUES('products', ?1)",
                [max_id],
            )?;
        }
    }

    // 升级后的第一轮必须真的去取、真的进事务
    meta::set(tx, "content_hash", "")?;
    meta::set(tx, "etag", "")?;
    meta::set(tx, "last_modified", "")?;
    // 升级后的第一轮采集还没跑完
    meta::set(tx, "identity_settled", "0")?;
    // 记下升级这一刻在用的关注
    let watched: Vec<i64> = {
        let mut stmt = tx.prepare(
            "SELECT w.product_id FROM watchlist w JOIN products p ON p.id = w.product_id
             WHERE p.active = 1 ORDER BY w.product_id",
        )?;
        let rows = stmt.query_map([], |r| r.get(0))?;
        rows.collect::<rusqlite::Result<Vec<i64>>>()?
    };
    let watched = serde_json::to_string(&watched)
        .map_err(|e| rusqlite::Error::ToSqlConversionFailure(Box::new(e)))?;
    meta::set(tx, "watch_at_upgrade", &watched)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::EventType;
    use crate::monitor::diff::EventDraft;
    use crate::monitor::normalize::test_util::sample_product_draft;
    use crate::store::{catalog, events};
    use rusqlite::params;
    use std::path::{Path, PathBuf};

    type Row = Vec<rusqlite::types::Value>;
    /// 索引清单：(名字, 建索引语句)
    type IndexList = Vec<(String, Option<String>)>;

    /// 把用现行代码建好的库的 products 表降回升级前的结构：
    /// 没有 source_id，(商家, 系列, 商品名) 唯一
    fn downgrade_products(conn: &Connection) {
        conn.execute_batch(&format!(
            "CREATE TABLE products_old (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                vendor_key TEXT NOT NULL,
                series_key TEXT NOT NULL,
                series_name TEXT NOT NULL DEFAULT '',
                name TEXT NOT NULL,
                price TEXT NOT NULL DEFAULT '',
                price_usd REAL,
                region TEXT NOT NULL DEFAULT '',
                region_cn TEXT NOT NULL DEFAULT '',
                region_flag TEXT NOT NULL DEFAULT '',
                unit TEXT NOT NULL DEFAULT '',
                spec_json TEXT NOT NULL DEFAULT '{{}}',
                route TEXT NOT NULL DEFAULT '',
                ip_attr TEXT NOT NULL DEFAULT '',
                promo TEXT NOT NULL DEFAULT '',
                promo_exp TEXT NOT NULL DEFAULT '',
                buy_url TEXT NOT NULL DEFAULT '',
                buy_mode TEXT NOT NULL DEFAULT '',
                blog_url TEXT NOT NULL DEFAULT '',
                order_text TEXT NOT NULL DEFAULT '',
                status INTEGER NOT NULL DEFAULT 0,
                active INTEGER NOT NULL DEFAULT 1,
                first_seen TEXT NOT NULL,
                last_seen TEXT NOT NULL,
                last_change TEXT,
                UNIQUE (vendor_key, series_key, name)
            );
            INSERT INTO products_old({LEGACY_COLUMNS}) SELECT {LEGACY_COLUMNS} FROM products;
            DROP TABLE products;
            ALTER TABLE products_old RENAME TO products;
            {PRODUCTS_INDEXES}
            DELETE FROM sqlite_sequence WHERE name = 'products_old';
            INSERT INTO sqlite_sequence(name, seq)
                SELECT 'products', COALESCE(MAX(id), 0) FROM products
                WHERE NOT EXISTS (SELECT 1 FROM sqlite_sequence WHERE name = 'products');"
        ))
        .unwrap();
    }

    /// products 的旧行（升级前后都有的 24 列，不含 source_id），逐值可比
    fn dump_products(conn: &Connection) -> Vec<Row> {
        let mut stmt = conn
            .prepare(&format!("SELECT {LEGACY_COLUMNS} FROM products ORDER BY id"))
            .unwrap();
        let count = LEGACY_COLUMNS.split(',').count();
        let rows = stmt
            .query_map([], |row| {
                Ok((0..count)
                    .map(|i| row.get::<_, rusqlite::types::Value>(i).unwrap())
                    .collect())
            })
            .unwrap();
        rows.collect::<Result<Vec<_>, _>>().unwrap()
    }

    /// products 上的索引清单（名字与建索引语句）
    fn product_indexes(conn: &Connection) -> IndexList {
        let mut stmt = conn
            .prepare(
                "SELECT name, sql FROM sqlite_master
                 WHERE type = 'index' AND tbl_name = 'products' ORDER BY name",
            )
            .unwrap();
        let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
        rows.collect::<Result<Vec<_>, _>>().unwrap()
    }

    /// 库里全部表与索引的建表/建索引语句（升级前后可比）
    fn dump_schema(db: &Database) -> Vec<(String, String, Option<String>)> {
        db.with_conn(|c| {
            let mut stmt = c.prepare(
                "SELECT type, name, sql FROM sqlite_master
                 WHERE name NOT LIKE 'sqlite_%' ORDER BY type, name",
            )?;
            let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?;
            rows.collect()
        })
        .unwrap()
    }

    fn dump_meta(db: &Database) -> Vec<(String, Option<String>)> {
        db.with_conn(|c| {
            let mut stmt = c.prepare("SELECT key, value FROM meta ORDER BY key")?;
            let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?;
            rows.collect()
        })
        .unwrap()
    }

    /// 造一个"升级前"的库：3 款商品、商品 1 的一条事件和一条告警、关注商品 2、带版本标记。
    /// 返回库路径、迁移前的行、迁移前的索引清单
    fn legacy_db(dir: &Path) -> (PathBuf, Vec<Row>, IndexList) {
        let path = dir.join("monitor.db");
        let db = Database::open(&path).unwrap();
        let at = "2026-01-01T00:00:00+00:00";
        let ids: Vec<i64> = db
            .with_tx(|tx| {
                catalog::upsert_vendor(tx, "vultr", "Vultr", "")?;
                catalog::upsert_series(tx, "vultr", "默认", "默认", "东京")?;
                let mut ids = Vec::new();
                for (i, name) in ["东京 1C1G", "东京 2C2G", "大阪 1C1G"].iter().enumerate() {
                    let mut draft = sample_product_draft();
                    draft.name = (*name).into();
                    draft.source_id = format!("vultr-default-{i}");
                    ids.push(catalog::insert_product(tx, &draft, at)?);
                }
                Ok(ids)
            })
            .unwrap();
        db.with_tx(|tx| {
            let eid = events::insert(
                tx,
                &EventDraft {
                    product_id: ids[0],
                    event_type: EventType::Restock,
                    old_status: Some(0),
                    new_status: Some(1),
                    old_price_usd: None,
                    new_price_usd: None,
                },
                at,
            )?;
            tx.execute(
                "INSERT INTO alerts(event_id, rule_id, product_id, channel, message, sent_at, status)
                 VALUES(?1, 1, ?2, 'local', '测试告警', ?3, 'sent')",
                params![eid, ids[0], at],
            )?;
            Ok(())
        })
        .unwrap();
        assert_eq!(db.toggle_watch(ids[1]).unwrap(), Some(true));
        db.meta_set("etag", "\"abc\"").unwrap();
        db.meta_set("last_modified", "Mon, 01 Jan 2024 00:00:00 GMT").unwrap();
        db.meta_set("content_hash", "deadbeef").unwrap();

        let (rows, indexes): (Vec<Row>, IndexList) = db
            .with_conn(|c| Ok((dump_products(c), product_indexes(c))))
            .unwrap();
        db.with_conn(|c| {
            downgrade_products(c);
            Ok(())
        })
        .unwrap();
        (path, rows, indexes)
    }

    /// 老库打开即升级：表结构换成新的，旧行、事件、告警、关注原样保留，本地编号接着往下编
    #[test]
    fn upgrade_rebuilds_products_and_keeps_everything() {
        let dir = tempfile::tempdir().unwrap();
        let (path, before, indexes_before) = legacy_db(dir.path());

        let db = Database::open(&path).unwrap();

        let (has_column, create_sql): (i64, String) = db
            .with_conn(|c| {
                let n = c.query_row(
                    "SELECT COUNT(*) FROM pragma_table_info('products') WHERE name = 'source_id'",
                    [],
                    |r| r.get(0),
                )?;
                let sql = c.query_row(
                    "SELECT sql FROM sqlite_master WHERE type = 'table' AND name = 'products'",
                    [],
                    |r| r.get(0),
                )?;
                Ok((n, sql))
            })
            .unwrap();
        assert_eq!(has_column, 1);
        assert!(create_sql.contains("UNIQUE (source_id)"), "{create_sql}");
        assert!(!create_sql.contains("UNIQUE (vendor_key, series_key, name)"), "{create_sql}");

        // 旧行逐列不变，编号先写占位值
        let rows = db.product_rows().unwrap();
        assert_eq!(rows.iter().map(|r| r.id).collect::<Vec<_>>(), [1, 2, 3]);
        for row in &rows {
            assert_eq!(row.source_id, format!("legacy:{}", row.id));
        }
        let after: Vec<Row> = db.with_conn(|c| Ok(dump_products(c))).unwrap();
        assert_eq!(after, before);
        let indexes: IndexList = db.with_conn(|c| Ok(product_indexes(c))).unwrap();
        assert_eq!(indexes, indexes_before);

        // 自增计数接到迁移前的最大编号上
        let new_id = db
            .with_tx(|tx| catalog::insert_product(tx, &sample_product_draft(), "2026-02-01T00:00:00+00:00"))
            .unwrap();
        assert_eq!(new_id, 4);

        // 事件、告警、关注仍挂在原来的商品上
        let list = db.list_events(10, None).unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].product_id, 1);
        let alerts = db.list_alerts(10).unwrap();
        assert_eq!(alerts.len(), 1);
        assert_eq!(alerts[0].product_id, 1);
        let watched: i64 = db
            .with_conn(|c| {
                c.query_row("SELECT COUNT(*) FROM watchlist WHERE product_id = 2", [], |r| r.get(0))
            })
            .unwrap();
        assert_eq!(watched, 1);

        // 版本标记清空、第一轮标记、升级这一刻在用的关注
        for key in ["content_hash", "etag", "last_modified"] {
            assert_eq!(db.meta_get(key).unwrap().as_deref(), Some(""), "{key}");
        }
        assert_eq!(db.meta_get("identity_settled").unwrap().as_deref(), Some("0"));
        assert_eq!(db.meta_get("watch_at_upgrade").unwrap().as_deref(), Some("[2]"));
    }

    /// 升级只做一次：再打开什么都不变
    #[test]
    fn upgrade_is_idempotent() {
        let dir = tempfile::tempdir().unwrap();
        let (path, _, _) = legacy_db(dir.path());
        drop(Database::open(&path).unwrap());

        let db = Database::open(&path).unwrap();
        assert!(!db.with_conn(needs_upgrade).unwrap());
        let (schema, meta) = (dump_schema(&db), dump_meta(&db));
        drop(db);

        let db = Database::open(&path).unwrap();
        assert_eq!(dump_schema(&db), schema);
        assert_eq!(dump_meta(&db), meta);
    }

    /// 新库建出来就是新结构，不需要升级
    #[test]
    fn fresh_database_is_already_upgraded() {
        let db = crate::store::test_db();
        assert!(!db.with_conn(needs_upgrade).unwrap());
        let (create_sql, columns): (String, Vec<String>) = db
            .with_conn(|c| {
                let sql = c.query_row(
                    "SELECT sql FROM sqlite_master WHERE type = 'table' AND name = 'products'",
                    [],
                    |r| r.get(0),
                )?;
                let mut stmt = c.prepare("SELECT name FROM pragma_table_info('products') ORDER BY cid")?;
                let cols = stmt.query_map([], |r| r.get(0))?.collect::<rusqlite::Result<Vec<_>>>()?;
                Ok((sql, cols))
            })
            .unwrap();
        assert!(create_sql.contains("UNIQUE (source_id)"), "{create_sql}");
        assert!(!create_sql.contains("UNIQUE (vendor_key, series_key, name)"), "{create_sql}");
        assert_eq!(columns[1], "source_id");
    }
}
