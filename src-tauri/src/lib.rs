pub mod commands;
pub mod config;
pub mod logging;
pub mod model;
pub mod monitor;
pub mod provider;
pub mod secrets;
pub mod store;

use std::path::Path;
use std::sync::Arc;

use tauri::Manager;

use config::ConfigStore;
use monitor::engine::{CollectCtx, StatusSink};
use monitor::service::MonitorService;
use store::Database;

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    tauri::Builder::default()
        // 单实例：必须最先注册；二次启动唤起主窗口
        .plugin(tauri_plugin_single_instance::init(|app, _args, _cwd| {
            show_main_window(app);
        }))
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_autostart::init(
            tauri_plugin_autostart::MacosLauncher::LaunchAgent,
            // 开机自启附加参数：静默进托盘，不弹主窗口
            Some(vec!["--hidden"]),
        ))
        // 应用内自动更新：更新源为公开仓库 Release 的 latest.json（tauri.conf.json plugins.updater），
        // 安装包由 CI 用 TAURI_SIGNING_PRIVATE_KEY 签名，客户端用内置公钥校验
        .plugin(tauri_plugin_updater::Builder::new().build())
        .plugin(tauri_plugin_process::init())
        .plugin(tauri_plugin_notification::init())
        .setup(|app| {
            let handle = app.handle().clone();
            let config_dir = handle
                .path()
                .app_config_dir()
                .expect("无法确定应用配置目录");
            std::fs::create_dir_all(&config_dir)
                .map_err(|e| format!("创建配置目录失败: {e}"))?;

            let config = Arc::new(
                ConfigStore::load_from(config_dir.join("config.json"))
                    .map_err(|e| format!("加载配置失败: {e}"))?,
            );

            // 日志先于数据库初始化：打开库或升级失败时才有日志可查
            let log_dir = handle.path().app_log_dir().expect("无法确定日志目录");
            let log_level = config.read().settings.log_level.clone();
            let log_reload = match logging::init_logging(&log_dir, &log_level) {
                Ok(h) => Some(h),
                // 日志初始化失败不阻塞应用；级别改动退化为重启生效
                Err(e) => {
                    eprintln!("{e}");
                    None
                }
            };
            // panic=abort 下闪退无痕：hook 同步直写 panic.log，成败均安装
            logging::install_panic_hook(&log_dir);

            // 打不开或升级失败：记日志、弹窗说明后退出，不带着旧结构继续跑（托盘、采集都不初始化）
            let db_path = config_dir.join("monitor.db");
            let db = match Database::open(&db_path) {
                Ok(db) => db,
                Err(e) => {
                    tracing::error!("数据库打不开或升级失败，应用退出：{e}");
                    show_startup_error(&handle, startup_error_text(&db_path, &e));
                    return Ok(());
                }
            };
            let db = Arc::new(db);

            // 开机自启按设置显式对齐一次：首次安装（默认 autoStart=true）也要注册成功
            {
                use tauri_plugin_autostart::ManagerExt;
                let autolaunch = handle.autolaunch();
                let want = config.read().settings.auto_start;
                let result = if want {
                    autolaunch.enable()
                } else {
                    autolaunch.disable()
                };
                if let Err(e) = result {
                    tracing::warn!("对齐开机自启设置失败: {e}");
                }
            }

            let sink: Arc<dyn StatusSink> = Arc::new(commands::IpcSink { app: handle.clone() });
            let notifier: Arc<dyn monitor::engine::Notifier> = Arc::new(commands::WindowsNotifier {
                app: handle.clone(),
            });
            let ctx = Arc::new(CollectCtx {
                config: config.clone(),
                db: db.clone(),
                provider: provider::default_provider(),
                sink,
                http: reqwest::Client::new(),
                notifier,
            });
            let service = MonitorService::new(ctx);

            app.manage(commands::AppState {
                config,
                db,
                service: service.clone(),
                log_dir,
                log_reload,
            });

            setup_tray(app)?;

            // 主窗口默认不可见（tauri.conf.json visible=false）：仅开机自启（--hidden）保持托盘静默，
            // 桌面双击（不带参数）正常显示
            if !std::env::args().any(|a| a == "--hidden") {
                show_main_window(app.handle());
            }

            // 采集调度常驻任务：启动先立即采一次，再按间隔轮询
            tauri::async_runtime::spawn(async move {
                service.run().await;
            });
            Ok(())
        })
        // 关窗 = 隐藏到托盘；退出走托盘菜单
        .on_window_event(|window, event| {
            if window.label() == "main"
                && let tauri::WindowEvent::CloseRequested { api, .. } = event
            {
                api.prevent_close();
                let _ = window.hide();
            }
        })
        .invoke_handler(tauri::generate_handler![
            commands::summary_get,
            commands::products_list,
            commands::filter_stats,
            commands::vendors_list,
            commands::watch_toggle,
            commands::notice_take,
            commands::events_list,
            commands::source_history_list,
            commands::alerts_list,
            commands::alert_delete,
            commands::alerts_clear,
            commands::polls_list,
            commands::rules_list,
            commands::rule_create,
            commands::rule_update,
            commands::rule_delete,
            commands::collect_manual,
            commands::notify_test,
            commands::config_get,
            commands::config_update,
            commands::legacy_import,
            commands::app_open_log_dir,
        ])
        .run(tauri::generate_context!())
        .expect("error while running tauri application");
}

/// 启动失败对话框的正文。打开库失败不一定是升级引起的（比如文件损坏），所以不把话说死
fn startup_error_text(db_path: &Path, err: &str) -> String {
    format!(
        "本地数据打不开或升级失败，应用无法启动。\n\n原因：\n{err}\n\n升级前的数据库备份（如已生成）在：\n{}\n\n请保留数据目录里的全部文件，并把这个窗口的内容反馈给开发者。",
        store::backup_path_for(db_path).display()
    )
}

/// 启动失败时弹系统对话框，用户点掉后退出。
/// 用不等待的方式：对话框插件会把对话框派回主线程的事件循环，在这里等它关掉会互相卡死
fn show_startup_error(app: &tauri::AppHandle, text: String) {
    use tauri_plugin_dialog::{DialogExt, MessageDialogKind};
    app.dialog()
        .message(text)
        .title("VPS 库存监控")
        .kind(MessageDialogKind::Error)
        .show(|_| std::process::exit(1));
}

/// 显示（并聚焦）主窗口——托盘菜单/左键点击/二次启动共用
fn show_main_window(app: &tauri::AppHandle) {
    if let Some(win) = app.get_webview_window("main") {
        let _ = win.unminimize();
        let _ = win.show();
        let _ = win.set_focus();
    }
}

/// 托盘：菜单（打开主窗口/立即采集/退出）+ 左键点击唤起
fn setup_tray(app: &mut tauri::App) -> Result<(), Box<dyn std::error::Error>> {
    use tauri::menu::{Menu, MenuItem};
    use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};

    let show = MenuItem::with_id(app, "show", "打开主窗口", true, None::<&str>)?;
    let collect = MenuItem::with_id(app, "collect", "立即采集", true, None::<&str>)?;
    let quit = MenuItem::with_id(app, "quit", "退出", true, None::<&str>)?;
    let menu = Menu::with_items(app, &[&show, &collect, &quit])?;

    let icon = app
        .default_window_icon()
        .ok_or("缺少默认窗口图标，无法创建托盘")?
        .clone();

    let tray = TrayIconBuilder::with_id("main-tray")
        .icon(icon)
        .tooltip("VPS 库存监控")
        .menu(&menu)
        .show_menu_on_left_click(false)
        .on_menu_event(|app, event| match event.id.as_ref() {
            "show" => show_main_window(app),
            "collect" => {
                let handle = app.clone();
                tauri::async_runtime::spawn(async move {
                    let service = handle.state::<commands::AppState>().service.clone();
                    service.collect(false).await;
                });
            }
            "quit" => app.exit(0),
            _ => {}
        })
        .on_tray_icon_event(|tray, event| {
            if let TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                ..
            } = event
            {
                show_main_window(tray.app_handle());
            }
        })
        .build(app)?;
    // 托盘图标需与应用同生命周期
    app.manage(tray);
    Ok(())
}

/// 在资源管理器中打开目录（opener 插件）
pub fn open_in_explorer(dir: &std::path::Path) -> Result<(), String> {
    tauri_plugin_opener::open_path(dir.to_string_lossy().to_string(), None::<&str>)
        .map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scaffold_ok() {
        assert_eq!(1 + 1, 2);
    }

    /// 启动失败对话框要说清原因和备份在哪
    #[test]
    fn startup_error_text_mentions_reason_and_backup() {
        let db_path = std::path::Path::new(r"C:\Users\me\AppData\Roaming\com.vpsmonitor.app\monitor.db");
        let text = startup_error_text(db_path, "重建商品表失败: 磁盘已满");
        assert!(text.contains("应用无法启动"), "{text}");
        assert!(text.contains("重建商品表失败: 磁盘已满"), "{text}");
        assert!(text.contains("monitor.db.bak"), "{text}");
    }
}
