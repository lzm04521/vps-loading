use std::fs;
use std::path::{Path, PathBuf};
use std::sync::RwLock;

use thiserror::Error;

use crate::model::AppConfig;

#[derive(Debug, Error)]
pub enum ConfigError {
    #[error("IO 错误: {0}")]
    Io(#[from] std::io::Error),
    #[error("配置文件损坏: {0}")]
    Corrupted(String),
}

/// config.json 的原子读写存储。
/// 先写磁盘再提交内存，保证磁盘成功后内存才更新。
#[derive(Debug)]
pub struct ConfigStore {
    path: PathBuf,
    config: RwLock<AppConfig>,
}

impl ConfigStore {
    /// 从指定路径加载；文件不存在 → 返回默认配置（不视为错误）；JSON 损坏 → Corrupted。
    pub fn load_from(path: PathBuf) -> Result<Self, ConfigError> {
        let mut config = match fs::read_to_string(&path) {
            Ok(text) => {
                serde_json::from_str(&text).map_err(|e| ConfigError::Corrupted(e.to_string()))?
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => AppConfig::default(),
            Err(e) => return Err(e.into()),
        };
        // 老配置：旧默认数据源地址切到新地址，并把迁移标记落盘
        if config.migrate_source_url()
            && let Err(e) = Self::save_to_disk(&config, &path)
        {
            // 写不回去也不阻塞启动：内存里已生效，下次保存设置时会一并落盘
            eprintln!("迁移数据源地址后写回配置失败: {e}");
        }
        Ok(Self {
            path,
            config: RwLock::new(config),
        })
    }

    /// 读取当前配置的快照
    pub fn read(&self) -> AppConfig {
        self.config.read().expect("config lock poisoned").clone()
    }

    /// 应用变更并原子落盘；返回更新后的配置快照
    pub fn update<F: FnOnce(&mut AppConfig)>(&self, f: F) -> Result<AppConfig, ConfigError> {
        self.try_update::<_, std::convert::Infallible>(|c| {
            f(c);
            Ok(())
        })
        .map(|r| r.expect("Infallible 不可能为 Err"))
    }

    /// 校验+变更原子化：闭包返回 Err 时不落盘不改内存
    pub fn try_update<F, E>(&self, f: F) -> Result<Result<AppConfig, E>, ConfigError>
    where
        F: FnOnce(&mut AppConfig) -> Result<(), E>,
    {
        let mut next = self.read();
        if let Err(e) = f(&mut next) {
            return Ok(Err(e));
        }
        Self::save_to_disk(&next, &self.path)?;
        *self.config.write().expect("config lock poisoned") = next.clone();
        Ok(Ok(next))
    }

    pub fn config_path(&self) -> &Path {
        &self.path
    }

    fn save_to_disk(config: &AppConfig, path: &Path) -> Result<(), ConfigError> {
        let json = serde_json::to_string_pretty(config)
            .map_err(|e| ConfigError::Corrupted(e.to_string()))?;
        let tmp = path.with_extension("json.tmp");
        fs::write(&tmp, json)?;
        fs::rename(&tmp, path)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_file_yields_defaults() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nonexistent-config.json");
        let store = ConfigStore::load_from(path.clone()).unwrap();
        let cfg = store.read();
        assert_eq!(cfg.poll_interval_seconds, 180);
        assert_eq!(cfg.settings.language, "zh-CN");
        // 缺省配置已是迁移过的状态：不写盘
        assert!(!path.exists());
        assert!(cfg.source_url_migrated);
    }

    /// 老配置：旧默认地址切到新地址，标记落盘，其余设置原样
    #[test]
    fn legacy_config_is_migrated_and_saved() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        fs::write(&path, r#"{"sourceUrl":"https://kyoa.de/data.js","pollIntervalSeconds":120}"#).unwrap();
        let cfg = ConfigStore::load_from(path.clone()).unwrap().read();
        assert_eq!(cfg.source_url, crate::model::DEFAULT_SOURCE_URL);
        assert!(cfg.source_url_migrated);
        assert_eq!(cfg.poll_interval_seconds, 120);
        let saved = fs::read_to_string(&path).unwrap();
        assert!(saved.contains("https://kyoa.de/api/catalog"), "{saved}");
        assert!(saved.contains("sourceUrlMigrated"), "{saved}");
    }

    /// 迁移过之后用户手动填回旧地址：重启加载不再改写，也不写盘
    #[test]
    fn manual_revert_to_legacy_url_is_respected() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        fs::write(&path, r#"{"sourceUrl":"https://kyoa.de/data.js","sourceUrlMigrated":true}"#).unwrap();
        let before = fs::read_to_string(&path).unwrap();
        let cfg = ConfigStore::load_from(path.clone()).unwrap().read();
        assert_eq!(cfg.source_url, "https://kyoa.de/data.js");
        assert_eq!(fs::read_to_string(&path).unwrap(), before);
    }

    /// 标记为 false 但地址不是旧默认值：只置标记并写回，地址不动
    #[test]
    fn flag_is_set_without_touching_a_non_legacy_url() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        fs::write(&path, r#"{"sourceUrl":"https://kyoa.de/api/catalog"}"#).unwrap();
        let cfg = ConfigStore::load_from(path.clone()).unwrap().read();
        assert_eq!(cfg.source_url, "https://kyoa.de/api/catalog");
        assert!(cfg.source_url_migrated);
        assert!(fs::read_to_string(&path).unwrap().contains("sourceUrlMigrated"));
    }

    #[test]
    fn corrupted_json_is_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        fs::write(&path, "{ not valid json !!").unwrap();
        let err = ConfigStore::load_from(path).unwrap_err();
        assert!(matches!(err, ConfigError::Corrupted(_)), "got: {err:?}");
    }

    #[test]
    fn update_saves_and_roundtrips() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        let store = ConfigStore::load_from(path.clone()).unwrap();

        store
            .update(|c| {
                c.poll_interval_seconds = 300;
                c.telegram.chat_id = "12345".into();
            })
            .unwrap();

        let reloaded = ConfigStore::load_from(path).unwrap();
        let cfg = reloaded.read();
        assert_eq!(cfg.poll_interval_seconds, 300);
        assert_eq!(cfg.telegram.chat_id, "12345");
    }

    #[test]
    fn try_update_rejects_without_side_effect() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        let store = ConfigStore::load_from(path.clone()).unwrap();

        let err = "非法间隔";
        let outcome: Result<(), String> = store
            .try_update::<_, String>(|_| Err(err.to_string()))
            .unwrap()
            .map(|_| ());
        assert_eq!(outcome.unwrap_err(), err);
        // 未落盘：文件不存在；内存未变
        assert!(!path.exists());
        assert_eq!(store.read().poll_interval_seconds, 180);

        store
            .try_update::<_, String>(|c| {
                c.webhook.url = "https://example.com/hook".into();
                Ok(())
            })
            .unwrap()
            .unwrap();
        assert_eq!(store.read().webhook.url, "https://example.com/hook");
    }

    /// 机密隔离守卫：telegram token 只进 keyring，config.json 不出现任何 token 字段
    #[test]
    fn config_file_has_no_token_field() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        let store = ConfigStore::load_from(path.clone()).unwrap();
        store.update(|c| c.telegram.chat_id = "42".into()).unwrap();

        let raw = fs::read_to_string(&path).unwrap();
        assert!(!raw.to_lowercase().contains("token"));
    }
}
