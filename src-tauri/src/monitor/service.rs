//! 常驻调度：轮询循环 + 手动触发 + 采集互斥（busy 原子标志）+ 状态推送 +
//! 告警异步派发（独立任务 + 串行锁，修复旧版"告警发送阻塞采集锁"的问题）。

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::model::{CollectResult, StatusEvent, utcnow_iso};
use crate::monitor::alerts;
use crate::monitor::engine::{self, CollectCtx};
use crate::store::watchlist;

/// 轮询间隔下限（秒），与旧版 run_loop 的 max(60, interval) 一致
const MIN_INTERVAL_SECONDS: u64 = 60;

/// 上一轮失败后，下一轮采集前先等这么久；连续失败逐次翻倍，直到回到正常轮询间隔。
/// 上游截断、瞬时抖动这类失败下一轮就能自愈，不必干等整个间隔；
/// 逐次拉长则避免上游长时间不可用时被密集请求。
const RETRY_BASE_SECS: u64 = 30;

/// 连续失败 `fail_streak` 次（从 1 起）之后，下一轮采集前等多少秒
fn delay_after_failure(fail_streak: u32, interval: u64) -> u64 {
    let factor = 1u64 << fail_streak.saturating_sub(1).min(u32::BITS - 1);
    RETRY_BASE_SECS.saturating_mul(factor).min(interval)
}

/// 一轮结束后到下一轮采集前等多少秒，同时更新连续失败计数。
/// 被跳过（已有采集在跑）不算成败：计数不变，也不缩短等待。
fn next_delay(fail_streak: &mut u32, result: &CollectResult, interval: u64) -> u64 {
    if result.skipped {
        return interval;
    }
    if result.ok {
        *fail_streak = 0;
        return interval;
    }
    *fail_streak = fail_streak.saturating_add(1);
    delay_after_failure(*fail_streak, interval)
}

pub struct MonitorService {
    ctx: Arc<CollectCtx>,
    busy: AtomicBool,
    interval_secs: AtomicU64,
    last_result: Mutex<Option<CollectResult>>,
    /// 告警派发串行锁：防止上一轮告警未发完时新一轮又并发发送
    alert_lock: Arc<tokio::sync::Mutex<()>>,
}

impl MonitorService {
    pub fn new(ctx: Arc<CollectCtx>) -> Arc<Self> {
        let interval = ctx.config.read().poll_interval_seconds;
        Arc::new(Self {
            ctx,
            busy: AtomicBool::new(false),
            interval_secs: AtomicU64::new(interval.max(MIN_INTERVAL_SECONDS)),
            last_result: Mutex::new(None),
            alert_lock: Arc::new(tokio::sync::Mutex::new(())),
        })
    }

    pub fn interval_seconds(&self) -> u64 {
        self.interval_secs.load(Ordering::Relaxed).max(MIN_INTERVAL_SECONDS)
    }

    /// 设置页热更新轮询间隔（下一轮睡眠生效）
    pub fn set_interval_seconds(&self, seconds: u64) {
        self.interval_secs
            .store(seconds.max(MIN_INTERVAL_SECONDS), Ordering::Relaxed);
    }

    pub fn is_busy(&self) -> bool {
        self.busy.load(Ordering::SeqCst)
    }

    pub fn last_result(&self) -> Option<CollectResult> {
        self.last_result.lock().expect("last_result lock poisoned").clone()
    }

    /// 通知设置页"发送测试通知"：用已保存配置向指定通道发一条测试消息
    pub async fn send_test(&self, channel: crate::model::Channel) -> (String, Option<String>) {
        let cfg = self.ctx.config.read();
        alerts::send_test(&self.ctx, &cfg, channel).await
    }

    fn emit(&self, state: &str, message: &str) {
        self.ctx.sink.emit(StatusEvent {
            state: state.into(),
            message: message.into(),
            at: utcnow_iso(),
        });
    }

    /// 常驻轮询：先立即采一次，再按间隔循环（由 lib.rs spawn）。
    /// 上一轮失败时下一轮提前重试（见 RETRY_BASE_SECS），连续失败逐次拉长回正常间隔。
    pub async fn run(self: Arc<Self>) {
        let mut fail_streak: u32 = 0;
        loop {
            let result = self.collect(false).await;
            let delay = next_delay(&mut fail_streak, &result, self.interval_seconds());
            tokio::time::sleep(Duration::from_secs(delay)).await;
        }
    }

    /// 触发一次采集（自动/手动共用）。busy 时立即返回 skipped。
    pub async fn collect(&self, force: bool) -> CollectResult {
        if self.busy.swap(true, Ordering::SeqCst) {
            let result = CollectResult {
                ok: false,
                skipped: true,
                error: Some("已有采集任务在进行中".into()),
                ..Default::default()
            };
            self.emit("skipped", "已有采集任务在进行中");
            return result;
        }

        self.emit("running", if force { "手动强制采集开始" } else { "开始采集" });
        let (result, pending) = engine::run_collect_cycle(&self.ctx, force).await;
        self.busy.store(false, Ordering::SeqCst);
        *self.last_result.lock().expect("last_result lock poisoned") = Some(result.clone());

        let (state, message) = if !result.ok {
            (
                "error",
                result.error.clone().unwrap_or_else(|| "采集失败".into()),
            )
        } else if result.changed {
            (
                "done",
                format!(
                    "采集完成：{} 款（有货 {} / 售罄 {}），新增 {}，下线 {}，事件 {}",
                    result.total.unwrap_or(0),
                    result.ok_count.unwrap_or(0),
                    result.oos_count.unwrap_or(0),
                    result.added.unwrap_or(0),
                    result.removed.unwrap_or(0),
                    result.events.unwrap_or(0),
                ),
            )
        } else {
            (
                "done",
                if result.not_modified {
                    "数据未变化（304）".to_string()
                } else {
                    "数据无变化".to_string()
                },
            )
        };
        // 先发"关注没找回"的系统通知，再告诉前端采集完成：
        // 前端一收到完成就会把名单取走，顺序反了这边可能读不到
        self.notify_watch_notice();
        self.emit(state, &message);

        // 告警派发独立任务：不阻塞本次返回与下一次采集
        if !pending.is_empty() {
            let ctx = self.ctx.clone();
            let alert_lock = self.alert_lock.clone();
            tokio::spawn(async move {
                // 串行化：上一轮告警未发完时排队等待，避免并发轰炸通道
                let _guard = alert_lock.lock().await;
                let n = alerts::process_events(&ctx, &pending).await;
                if n > 0 {
                    tracing::info!("告警处理完成：{n} 条");
                }
            });
        }

        result
    }

    /// 升级后有关注没找回：补一条系统通知，只发一次。
    /// 发不出去只记日志，名单还在，下一次采集后再试
    fn notify_watch_notice(&self) {
        let notice = match self.ctx.db.with_conn(watchlist::read_watch_notice) {
            Ok(notice) => notice,
            Err(e) => {
                tracing::warn!("读取关注提醒名单失败: {e}");
                return;
            }
        };
        let Some(notice) = notice.filter(|n| !n.items.is_empty()) else {
            return;
        };
        if self.ctx.db.meta_get("watch_notice_notified").ok().flatten().as_deref() == Some("1") {
            return;
        }
        let body = format!(
            "有 {} 个关注的商品没找回：升级后的数据里没找到它们，请到库存页确认后重新关注",
            notice.items.len()
        );
        match self.ctx.notifier.notify("VPS Monitor", &body) {
            Ok(()) => {
                if let Err(e) = self.ctx.db.meta_set("watch_notice_notified", "1") {
                    tracing::warn!("记录关注提醒已发送失败: {e}");
                }
            }
            Err(e) => tracing::warn!("关注提醒的系统通知发送失败: {e}"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::ConfigStore;
    use crate::model::{Counts, StatusEvent};
    use crate::monitor::engine::StatusSink;
    use crate::provider::SourceError;
    use crate::store::Database;
    use async_trait::async_trait;

    /// 收集状态事件的假 sink
    struct CapturingSink(std::sync::Mutex<Vec<StatusEvent>>);

    impl StatusSink for CapturingSink {
        fn emit(&self, event: StatusEvent) {
            self.0.lock().unwrap().push(event);
        }
    }

    // provider trait 需要 async_trait；直接复用 kyoa 的实现太重，测试里用 mock
    struct FailingProvider;

    #[async_trait]
    impl crate::provider::SourceProvider for FailingProvider {
        async fn fetch(
            &self,
            _url: &str,
            _request: &crate::model::RequestConfig,
            _etag: Option<&str>,
            _last_modified: Option<&str>,
        ) -> Result<crate::provider::FetchOutcome, SourceError> {
            Err(SourceError::Network("模拟网络失败".into()))
        }

        fn parse(&self, _text: &str) -> Result<serde_json::Value, SourceError> {
            Err(SourceError::Parse("不应被调用".into()))
        }
    }

    fn test_ctx(dir: &std::path::Path) -> Arc<CollectCtx> {
        struct NoopNotifier;
        impl crate::monitor::engine::Notifier for NoopNotifier {
            fn notify(&self, _title: &str, _body: &str) -> Result<(), String> {
                Ok(())
            }
        }
        let config = Arc::new(ConfigStore::load_from(dir.join("config.json")).unwrap());
        let db = Arc::new(Database::open(&dir.join("monitor.db")).unwrap());
        let sink: Arc<dyn StatusSink> = Arc::new(CapturingSink(std::sync::Mutex::new(Vec::new())));
        Arc::new(CollectCtx {
            config,
            db,
            provider: Arc::new(FailingProvider),
            sink,
            http: reqwest::Client::new(),
            notifier: Arc::new(NoopNotifier),
        })
    }

    #[tokio::test]
    async fn collect_failure_is_recorded_not_fatal() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = test_ctx(dir.path());
        let service = MonitorService::new(ctx.clone());

        let result = service.collect(false).await;
        assert!(!result.ok);
        assert!(!result.skipped);
        assert!(result.error.as_deref().unwrap().contains("模拟网络失败"));

        // 失败也落 polls 一行 + last_error
        let polls = ctx.db.list_polls(10).unwrap();
        assert_eq!(polls.len(), 1);
        assert!(polls[0].error.is_some());
        assert_eq!(
            ctx.db.meta_get("last_error").unwrap(),
            Some(result.error.unwrap())
        );
        assert!(service.last_result().is_some());
        assert!(!service.is_busy());
    }

    #[tokio::test]
    async fn busy_returns_skipped() {
        let dir = tempfile::tempdir().unwrap();
        let service = MonitorService::new(test_ctx(dir.path()));
        service.busy.store(true, Ordering::SeqCst);
        let result = service.collect(false).await;
        assert!(result.skipped);
        assert!(!result.ok);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn interval_updates_apply() {
        let dir = tempfile::tempdir().unwrap();
        let service = MonitorService::new(test_ctx(dir.path()));
        assert_eq!(service.interval_seconds(), 180); // 默认
        service.set_interval_seconds(10);
        assert_eq!(service.interval_seconds(), 60); // 下限 60
        service.set_interval_seconds(300);
        assert_eq!(service.interval_seconds(), 300);
    }

    #[test]
    fn retry_delay_backs_off_to_interval() {
        // 30 → 60 → 120 → 回到正常间隔后不再变
        assert_eq!(delay_after_failure(1, 180), 30);
        assert_eq!(delay_after_failure(2, 180), 60);
        assert_eq!(delay_after_failure(3, 180), 120);
        assert_eq!(delay_after_failure(4, 180), 180);
        // 正常间隔比首次重试还短时，不超过正常间隔
        assert_eq!(delay_after_failure(1, 60), 30);
        assert_eq!(delay_after_failure(2, 60), 60);
        // 连续失败次数再大也不溢出
        assert_eq!(delay_after_failure(u32::MAX, 180), 180);
        // 计数为 0 时也不该出错
        assert_eq!(delay_after_failure(0, 180), 30);
    }

    /// 轮询循环里的计数规则：失败加一并缩短等待，被跳过不算成败，成功清零
    #[test]
    fn next_delay_tracks_failure_streak() {
        let failed = CollectResult::default();
        let skipped = CollectResult {
            skipped: true,
            ..Default::default()
        };
        let succeeded = CollectResult {
            ok: true,
            ..Default::default()
        };

        let mut streak = 0;
        // 首次失败 30 秒，再失败 60 秒
        assert_eq!(next_delay(&mut streak, &failed, 180), 30);
        assert_eq!(next_delay(&mut streak, &failed, 180), 60);
        // 被跳过：等正常间隔，且不改变计数——下一次失败仍按第 3 次算（120 秒），第 4 次才回到 180
        assert_eq!(next_delay(&mut streak, &skipped, 180), 180);
        assert_eq!(next_delay(&mut streak, &failed, 180), 120);
        assert_eq!(next_delay(&mut streak, &failed, 180), 180);
        // 成功后清零
        assert_eq!(next_delay(&mut streak, &succeeded, 180), 180);
        assert_eq!(next_delay(&mut streak, &failed, 180), 30);
    }

    /// 固定返回一份正文的假数据源
    struct StaticProvider(String);

    #[async_trait]
    impl crate::provider::SourceProvider for StaticProvider {
        async fn fetch(
            &self,
            _url: &str,
            _request: &crate::model::RequestConfig,
            _etag: Option<&str>,
            _last_modified: Option<&str>,
        ) -> Result<crate::provider::FetchOutcome, SourceError> {
            Ok(crate::provider::FetchOutcome::Modified {
                text: self.0.clone(),
                etag: None,
                last_modified: None,
            })
        }

        fn parse(&self, text: &str) -> Result<serde_json::Value, SourceError> {
            serde_json::from_str(text).map_err(|e| SourceError::Parse(e.to_string()))
        }
    }

    /// 记下发过的系统通知
    struct RecordingNotifier(std::sync::Mutex<Vec<(String, String)>>);

    impl crate::monitor::engine::Notifier for RecordingNotifier {
        fn notify(&self, title: &str, body: &str) -> Result<(), String> {
            self.0.lock().unwrap().push((title.into(), body.into()));
            Ok(())
        }
    }

    /// 采两轮，返回 (库, 发过的系统通知)。`notice` 是升级后写下的关注名单
    async fn collect_with_notice(notice: Option<&str>) -> (Arc<crate::store::Database>, Vec<(String, String)>) {
        let dir = tempfile::tempdir().unwrap();
        let config = Arc::new(ConfigStore::load_from(dir.path().join("config.json")).unwrap());
        let db = Arc::new(Database::open(&dir.path().join("monitor.db")).unwrap());
        let notifier = Arc::new(RecordingNotifier(std::sync::Mutex::new(Vec::new())));
        let text = r#"{"vendors":[{"key":"evoxt","name":"Evoxt","series":[{"key":"Standard","name":"Standard","products":[
            {"id":"p1","name":"A","region":"东京","buy_url":"https://a.example/buy","price_usd":5.0,"status":true}]}]}],"history":[]}"#;
        let ctx = Arc::new(CollectCtx {
            config,
            db: db.clone(),
            provider: Arc::new(StaticProvider(text.into())),
            sink: Arc::new(CapturingSink(std::sync::Mutex::new(Vec::new()))),
            http: reqwest::Client::new(),
            notifier: notifier.clone(),
        });
        if let Some(notice) = notice {
            ctx.db.meta_set("watch_notice", notice).unwrap();
        }
        let service = MonitorService::new(ctx);
        service.collect(false).await;
        service.collect(false).await;
        let sent = notifier.0.lock().unwrap().clone();
        (db, sent)
    }

    /// 升级后有关注没找回：系统通知只发一次（之后的采集不再发）
    #[tokio::test]
    async fn system_notification_is_sent_once() {
        let (db, sent) = collect_with_notice(Some(
            r#"{"items":[{"vendorName":"云悠","seriesName":"默认","name":"东京 1C1G"}]}"#,
        ))
        .await;
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].0, "VPS Monitor");
        assert!(sent[0].1.contains("1 个关注"), "{}", sent[0].1);
        assert_eq!(db.meta_get("watch_notice_notified").unwrap().as_deref(), Some("1"));
    }

    /// 没有名单就不发
    #[tokio::test]
    async fn no_notification_without_notice() {
        let (_, sent) = collect_with_notice(None).await;
        assert!(sent.is_empty());
    }

    // Counts 字段被 summary 使用，避免未使用告警的编译期引用
    #[test]
    fn counts_type_usable() {
        let c = Counts::default();
        assert_eq!(c.total, 0);
    }
}
