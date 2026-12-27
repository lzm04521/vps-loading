//! SQLite 持久化层（rusqlite bundled，沿用旧版 10 表 schema 与 WAL）。
//! 组织方式：`Database` 仅持有连接与事务助手；各表的数据访问按文件拆分
//! （meta / catalog / events / polls / rules / watchlist / alerts / source_history），
//! 事务内复用的函数以 `&Connection` 自由函数形式提供（Transaction 自动解引用传入）。

pub mod alerts;
pub mod catalog;
pub mod derive;
pub mod events;
pub mod meta;
pub mod migrate;
pub mod polls;
pub mod rules;
pub mod source_history;
pub mod watchlist;

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Duration;

use rusqlite::{Connection, TransactionBehavior};

/// products 的列定义。新库建表（`schema`）与老库升级（`migrate`）共用，两处结构不会走样。
/// 对 source_id 的约束只能写在这里：老库先执行 `schema` 时还没有这一列，单独的语句会报错
pub(crate) const PRODUCTS_COLUMNS: &str = "id INTEGER PRIMARY KEY AUTOINCREMENT,
    source_id TEXT NOT NULL,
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
    spec_json TEXT NOT NULL DEFAULT '{}',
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
    UNIQUE (source_id)";

pub(crate) const PRODUCTS_INDEXES: &str = "CREATE INDEX IF NOT EXISTS idx_products_status ON products(status);
CREATE INDEX IF NOT EXISTS idx_products_vendor ON products(vendor_key);
CREATE INDEX IF NOT EXISTS idx_products_region ON products(region_cn);
CREATE INDEX IF NOT EXISTS idx_products_price ON products(price_usd);
CREATE INDEX IF NOT EXISTS idx_products_active ON products(active);";

/// 建库语句：除 products（按上游编号唯一）外与旧版 db.py 一致；新库直接建，旧库 CREATE IF NOT EXISTS 幂等
pub fn schema() -> String {
    format!(
        r#"CREATE TABLE IF NOT EXISTS meta (
    key TEXT PRIMARY KEY,
    value TEXT
);

CREATE TABLE IF NOT EXISTS vendors (
    key TEXT PRIMARY KEY,
    name TEXT NOT NULL,
    logo TEXT NOT NULL DEFAULT ''
);

CREATE TABLE IF NOT EXISTS series (
    vendor_key TEXT NOT NULL,
    key TEXT NOT NULL,
    name TEXT NOT NULL,
    region TEXT NOT NULL DEFAULT '',
    PRIMARY KEY (vendor_key, key)
);

CREATE TABLE IF NOT EXISTS products ({PRODUCTS_COLUMNS});
{PRODUCTS_INDEXES}

CREATE TABLE IF NOT EXISTS events (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    product_id INTEGER NOT NULL,
    type TEXT NOT NULL,
    old_status INTEGER,
    new_status INTEGER,
    old_price_usd REAL,
    new_price_usd REAL,
    created_at TEXT NOT NULL,
    source TEXT NOT NULL DEFAULT 'poll'
);
CREATE INDEX IF NOT EXISTS idx_events_created ON events(created_at);
CREATE INDEX IF NOT EXISTS idx_events_product ON events(product_id);

CREATE TABLE IF NOT EXISTS polls (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    fetched_at TEXT NOT NULL,
    http_status INTEGER,
    changed INTEGER NOT NULL DEFAULT 0,
    total INTEGER,
    ok INTEGER,
    oos INTEGER,
    duration_ms INTEGER,
    etag TEXT,
    last_modified TEXT,
    error TEXT
);

CREATE TABLE IF NOT EXISTS source_history (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    time_text TEXT NOT NULL,
    occurred_at TEXT,
    name TEXT NOT NULL,
    price TEXT NOT NULL DEFAULT '',
    buy_url TEXT NOT NULL DEFAULT '',
    fingerprint TEXT NOT NULL UNIQUE
);
CREATE INDEX IF NOT EXISTS idx_source_history_time ON source_history(occurred_at);

CREATE TABLE IF NOT EXISTS rules (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    name TEXT NOT NULL,
    enabled INTEGER NOT NULL DEFAULT 1,
    event_types TEXT NOT NULL DEFAULT 'restock',
    vendor_key TEXT,
    region_like TEXT,
    name_like TEXT,
    route_like TEXT,
    min_price_usd REAL,
    max_price_usd REAL,
    only_watchlist INTEGER NOT NULL DEFAULT 0,
    channel TEXT NOT NULL DEFAULT 'local',
    cooldown_minutes INTEGER NOT NULL DEFAULT 30,
    created_at TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS watchlist (
    product_id INTEGER PRIMARY KEY,
    note TEXT NOT NULL DEFAULT '',
    created_at TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS alerts (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    event_id INTEGER NOT NULL,
    rule_id INTEGER NOT NULL,
    product_id INTEGER NOT NULL,
    channel TEXT NOT NULL,
    message TEXT NOT NULL DEFAULT '',
    sent_at TEXT NOT NULL,
    status TEXT NOT NULL,
    error TEXT
);
CREATE INDEX IF NOT EXISTS idx_alerts_sent ON alerts(sent_at);
CREATE INDEX IF NOT EXISTS idx_alerts_product ON alerts(product_id);
CREATE INDEX IF NOT EXISTS idx_alerts_rule ON alerts(rule_id);
"#
    )
}

pub struct Database {
    path: PathBuf,
    conn: Mutex<Connection>,
    /// 数据层已不可用的原因与手动恢复步骤（导入失败、连备份也恢复不回来）。
    /// 一旦记上，之后的每次读写都直接报这个错，直到应用重启
    broken: Mutex<Option<String>>,
}

impl Database {
    /// 打开（不存在则创建）数据库并初始化 schema、播种默认规则。
    pub fn open(path: &Path) -> Result<Self, String> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).map_err(|e| format!("创建数据目录失败: {e}"))?;
        }
        let conn = Self::open_conn(path).map_err(|e| format!("打开数据库失败: {e}"))?;
        let db = Self {
            path: path.to_path_buf(),
            conn: Mutex::new(conn),
            broken: Mutex::new(None),
        };
        // 顺序固定：先升级、再建表——建表语句假定 products 已是新结构
        migrate::upgrade(&db, migrate::Backup::IfMigrating)
            .map_err(|e| format!("升级数据库失败: {e}"))?;
        db.init_schema().map_err(|e| format!("初始化数据库失败: {e}"))?;
        Ok(db)
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    fn open_conn(path: &Path) -> rusqlite::Result<Connection> {
        let conn = Connection::open(path)?;
        conn.busy_timeout(Duration::from_secs(15))?;
        conn.pragma_update(None, "foreign_keys", "ON")?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        Ok(conn)
    }

    fn lock_conn(&self) -> std::sync::MutexGuard<'_, Connection> {
        self.conn.lock().expect("db lock poisoned")
    }

    fn init_schema(&self) -> rusqlite::Result<()> {
        self.lock_conn().execute_batch(&schema())?;
        // 默认规则播种（与旧版一致：仅首次）
        if meta::get(&self.lock_conn(), "rules_seeded")?.as_deref() != Some("1") {
            if self.list_rules(false)?.is_empty() {
                self.create_rule(&rules::default_seed_input())?;
            }
            meta::set(&self.lock_conn(), "rules_seeded", "1")?;
        }
        Ok(())
    }

    /// 数据库已不可用时，每次读写直接返回的错误（带原因和手动恢复步骤）
    fn unavailable(&self) -> Option<rusqlite::Error> {
        self.broken
            .lock()
            .expect("broken lock poisoned")
            .as_ref()
            .map(|reason| {
                rusqlite::Error::SqliteFailure(
                    rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_CANTOPEN),
                    Some(reason.clone()),
                )
            })
    }

    /// 单连接只读/单语句访问
    pub fn with_conn<T>(
        &self,
        f: impl FnOnce(&Connection) -> rusqlite::Result<T>,
    ) -> rusqlite::Result<T> {
        if let Some(e) = self.unavailable() {
            return Err(e);
        }
        let conn = self.lock_conn();
        f(&conn)
    }

    /// IMMEDIATE 事务；闭包内通过 store::* 自由函数共用同一连接
    pub fn with_tx<T>(
        &self,
        f: impl FnOnce(&rusqlite::Transaction) -> rusqlite::Result<T>,
    ) -> rusqlite::Result<T> {
        if let Some(e) = self.unavailable() {
            return Err(e);
        }
        let mut conn = self.lock_conn();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let out = f(&tx)?;
        tx.commit()?;
        Ok(out)
    }

    /// 库文件的备份路径
    pub fn bak_path(&self) -> PathBuf {
        backup_path_for(&self.path)
    }

    /// 导入失败后的收尾：把导入前的备份恢复回去。恢复也失败时数据库已不可用——
    /// 记下状态（之后的每次读写都直接报这个错）并给出手动恢复的步骤
    fn recover_import(&self, cause: String) -> String {
        match self.restore_from_bak() {
            Ok(()) => format!("{cause}，已恢复原来的数据库"),
            Err(e) => {
                let name = self.path.file_name().and_then(|n| n.to_str()).unwrap_or_default();
                let message = format!(
                    "{cause}；自动恢复原数据库也失败（{e}）。数据库已不可用，请退出应用后手动恢复：\
                     把 {} 改名回 {}，并删掉同目录下的 {name}-wal 和 {name}-shm，再重新启动应用",
                    self.bak_path().display(),
                    self.path.display()
                );
                *self.broken.lock().expect("broken lock poisoned") = Some(message.clone());
                message
            }
        }
    }

    /// 备份整个库文件（已有则覆盖）。先把日志并回主文件，备份才是完整的；
    /// 有别的连接占着读时并不完，按失败处理
    pub fn backup_to_bak(&self) -> Result<(), String> {
        let busy: i64 = self
            .with_conn(|c| c.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |r| r.get(0)))
            .map_err(|e| format!("并回数据库日志失败: {e}"))?;
        if busy != 0 {
            return Err("数据库正被占用，日志没能并回，备份取消".into());
        }
        fs::copy(&self.path, self.bak_path()).map_err(|e| format!("备份数据库文件失败: {e}"))?;
        Ok(())
    }

    /// 用备份覆盖回库文件（导入的旧库覆盖或升级失败时用）。
    /// 先把连接切到内存库以释放文件句柄；旧的日志文件先删，免得被套到恢复回来的主文件上
    fn restore_from_bak(&self) -> Result<(), String> {
        {
            let mut conn = self.lock_conn();
            *conn = Connection::open_in_memory().map_err(|e| e.to_string())?;
        }
        self.remove_log_files()?;
        fs::copy(self.bak_path(), &self.path).map_err(|e| format!("恢复数据库备份失败: {e}"))?;
        self.reopen()?;
        self.init_schema().map_err(|e| format!("重建 schema 失败: {e}"))
    }

    /// 删掉库文件旁边的日志文件（-wal / -shm）；本来就没有不算错，删不掉要报出来——
    /// 留着的话会被套到另一份主文件上
    fn remove_log_files(&self) -> Result<(), String> {
        let name = self.path.file_name().and_then(|n| n.to_str()).unwrap_or_default();
        for suffix in ["-wal", "-shm"] {
            match fs::remove_file(self.path.with_file_name(format!("{name}{suffix}"))) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(format!("删除数据库日志文件失败: {e}")),
            }
        }
        Ok(())
    }

    fn reopen(&self) -> Result<(), String> {
        {
            let mut conn = self.lock_conn();
            *conn = Self::open_conn(&self.path).map_err(|e| format!("重开数据库失败: {e}"))?;
        }
        Ok(())
    }

    /// 用旧版数据目录里的 monitor.db 替换当前库（legacy_import 用）。
    /// 覆盖前先把当前的库备份下来；导入的旧库可能还是老结构。
    /// 覆盖库文件、升级导入的旧库，任何一步失败都把备份恢复回去
    pub fn replace_with(&self, src_db: &Path) -> Result<(), String> {
        self.backup_to_bak()?;
        let failed = self
            .swap_file(src_db)
            .and_then(|_| migrate::upgrade(self, migrate::Backup::Skip));
        if let Err(e) = failed {
            return Err(self.recover_import(format!("导入的旧数据库覆盖或升级失败: {e}")));
        }
        self.init_schema().map_err(|e| format!("重建 schema 失败: {e}"))
    }

    /// 把连接切到内存库以释放文件句柄，删掉目标残留的日志文件，复制过来（含 -wal/-shm），重开连接
    fn swap_file(&self, src_db: &Path) -> Result<(), String> {
        {
            let mut conn = self.lock_conn();
            *conn = Connection::open_in_memory().map_err(|e| e.to_string())?;
        }
        self.remove_log_files()?;
        for suffix in ["", "-wal", "-shm"] {
            let from = src_db.with_file_name(format!(
                "{}{suffix}",
                src_db.file_name().and_then(|n| n.to_str()).unwrap_or_default()
            ));
            if !from.exists() {
                continue;
            }
            let to = self.path.with_file_name(format!(
                "{}{suffix}",
                self.path.file_name().and_then(|n| n.to_str()).unwrap_or_default()
            ));
            if suffix.is_empty() {
                // 主库必须存在
                fs::copy(&from, &to).map_err(|e| format!("复制数据库失败: {e}"))?;
            } else {
                let _ = fs::copy(&from, &to);
            }
        }
        self.reopen()
    }
}

/// 库文件的备份路径：monitor.db → monitor.db.bak
pub fn backup_path_for(db_path: &Path) -> PathBuf {
    let name = db_path.file_name().and_then(|n| n.to_str()).unwrap_or_default();
    db_path.with_file_name(format!("{name}.bak"))
}

#[cfg(test)]
pub(crate) fn test_db() -> Database {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.keep().join("monitor.db");
    Database::open(&path).unwrap()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 导入失败后连备份也恢复不回来：数据库标记为不可用，之后的读写直接报错；错误里写明手动恢复步骤
    #[test]
    fn unrecoverable_import_marks_database_broken() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("monitor.db");
        let db = Database::open(&path).unwrap();
        // 没有备份可恢复
        assert!(!backup_path_for(&path).exists());

        let message = db.recover_import("模拟：导入的旧数据库覆盖失败".into());

        assert!(message.contains("数据库已不可用"), "{message}");
        assert!(message.contains("monitor.db.bak"), "{message}");
        assert!(message.contains("-wal") && message.contains("-shm"), "{message}");
        let err = db.with_conn(|_| Ok(())).unwrap_err();
        assert!(err.to_string().contains("数据库已不可用"), "{err}");
    }
}
