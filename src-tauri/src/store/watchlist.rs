//! watchlist 表：关注套餐；以及升级后"关注没找回"的名单（存在 meta 表）。

use rusqlite::{params, Connection, OptionalExtension};

use crate::model::{WatchNotice, WatchNoticeItem, utcnow_iso};
use crate::store::{Database, meta};

impl Database {
    /// 切换关注状态；返回 Some(watched) 或 None（套餐不存在）
    pub fn toggle_watch(&self, product_id: i64) -> rusqlite::Result<Option<bool>> {
        self.with_conn(|c| toggle_watch(c, product_id))
    }
}

/// 升级后第一轮的关注检查：升级那一刻在用的关注（`meta.watch_at_upgrade`，本地编号的 JSON 数组）里，
/// 这一轮没被对上的商品写进提醒名单（`meta.watch_notice`）。关注行不删——商品以后回来，关注还在。
/// 返回没找回的关注；没有名单（不是刚升级的库）时什么都不做
pub fn settle_watch_check(conn: &Connection, seen_at: &str) -> rusqlite::Result<Vec<WatchNoticeItem>> {
    let Some(list) = meta::get(conn, "watch_at_upgrade")? else {
        return Ok(Vec::new());
    };
    let ids: Vec<i64> = serde_json::from_str(&list).map_err(|e| {
        rusqlite::Error::FromSqlConversionFailure(0, rusqlite::types::Type::Text, Box::new(e))
    })?;
    let mut lost = Vec::new();
    {
        let mut stmt = conn.prepare(
            "SELECT v.name, p.series_name, p.name
             FROM products p JOIN vendors v ON v.key = p.vendor_key
             WHERE p.id = ?1 AND p.last_seen <> ?2",
        )?;
        for id in ids {
            let item = stmt
                .query_row(params![id, seen_at], |r| {
                    Ok(WatchNoticeItem {
                        vendor_name: r.get(0)?,
                        series_name: r.get(1)?,
                        name: r.get(2)?,
                    })
                })
                .optional()?;
            if let Some(item) = item {
                lost.push(item);
            }
        }
    }
    if lost.is_empty() {
        return Ok(Vec::new());
    }
    let notice = WatchNotice { items: lost };
    let json = serde_json::to_string(&notice)
        .map_err(|e| rusqlite::Error::ToSqlConversionFailure(Box::new(e)))?;
    meta::set(conn, "watch_notice", &json)?;
    Ok(notice.items)
}

fn toggle_watch(conn: &Connection, product_id: i64) -> rusqlite::Result<Option<bool>> {
    let exists: Option<i64> = conn
        .query_row(
            "SELECT 1 FROM products WHERE id = ?",
            params![product_id],
            |row| row.get(0),
        )
        .optional()?;
    if exists.is_none() {
        return Ok(None);
    }
    let watched: Option<i64> = conn
        .query_row(
            "SELECT 1 FROM watchlist WHERE product_id = ?",
            params![product_id],
            |row| row.get(0),
        )
        .optional()?;
    if watched.is_some() {
        conn.execute("DELETE FROM watchlist WHERE product_id = ?", params![product_id])?;
        Ok(Some(false))
    } else {
        conn.execute(
            "INSERT INTO watchlist(product_id, created_at) VALUES(?, ?)",
            params![product_id, utcnow_iso()],
        )?;
        Ok(Some(true))
    }
}

#[cfg(test)]
mod tests {
    use crate::monitor::normalize::test_util;
    use crate::store::catalog;
    use crate::store::test_db;

    fn seed_product(db: &crate::store::Database) -> i64 {
        let draft = test_util::sample_product_draft();
        db.with_tx(|tx| {
            catalog::upsert_vendor(tx, "vultr", "Vultr", "")?;
            catalog::upsert_series(tx, "vultr", "默认", "默认", "东京")?;
            catalog::insert_product(tx, &draft, "2026-01-01T00:00:00+00:00")
        })
        .unwrap()
    }

    #[test]
    fn toggle_watch_roundtrip() {
        let db = test_db();
        let pid = seed_product(&db);
        assert_eq!(db.toggle_watch(pid).unwrap(), Some(true));
        assert_eq!(db.toggle_watch(pid).unwrap(), Some(false));
        assert_eq!(db.toggle_watch(99999).unwrap(), None);
    }
}
