//! 离线插件卸载全量清理集成测试（目录、日志、缓存、资源、配置、智能触发与反馈）。

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::Arc;

use hare_core::builtin_plugin::config::smart_trigger_config::SmartTriggerConfigComponent;
use hare_core::core::config::event::{create_plugin_event_bus, PluginEventSender};
use hare_core::core::config::store::ConfigStore;
use hare_core::core::config::{ConfigManager, SmartTriggerSettings, SMART_TRIGGER_CONFIG_ID};
use hare_core::core::host::{Host, NoopHost};
use hare_core::core::i18n::I18nManager;
use hare_core::plugin_framework::plugin_manager::PluginManager;
use hare_core::plugin_framework::trigger_feedback::TriggerFeedbackStore;
use hare_core::sdk::HostApi;
use hare_plugin_api::mock::helpers::mock_platform_services;
use hare_plugin_api::mock::{StubModelService, StubParameterResolver};
use hare_plugin_api::services::path::{KnownPath, PathResolver};
use hare_plugin_api::services::resource::AppResourceService;
use hare_plugin_api::services::storage::local_storage::LocalStorageService;
use hare_plugin_api::services::theme::{Theme, ThemeProvider};
use hare_plugin_api::services::timer::TokioTimerManager;
use hare_plugin_api::HostApiError;
use tokio::task::JoinHandle;

/// 测试用最小合法清单（[plugin] 必填字段 + components.provides）。
const SAMPLE_MANIFEST: &str = r#"
[plugin]
id = "com.example.sample"
name = "Sample Plugin"
version = "1.2.3"
description = "未加载插件的列表测试"
author = "tester"
mode = "inline"
triggerKeywords = []
supportedOs = ["windows"]
priority = 100

[components]
provides = ["data_source"]
"#;

/// 启动测试用 `PluginRuntimeEvent` 消费循环，把事件路由到 `ConfigManager::handle_plugin_event`。
fn spawn_plugin_event_bus(cm: &Arc<ConfigManager>) -> (PluginEventSender, JoinHandle<()>) {
    let (tx, mut rx) = create_plugin_event_bus(32);
    let cm = Arc::clone(cm);
    let handle = hare_core::runtime::spawn(async move {
        loop {
            match rx.recv().await {
                Ok(ev) => cm.handle_plugin_event(&ev).await,
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
            }
        }
    });
    (tx, handle)
}

/// 离线（停机/未加载）插件卸载时，必须彻底清理：
/// 安装目录、日志（.log / .log.1 / .log.old）、plugin-data、plugin-cache、
/// StorageService resources、hare_config.json、smart-trigger-config 及 TriggerFeedbackStore。
#[tokio::test]
async fn uninstall_offline_plugin_cleans_data_cache_resources_logs_smart_trigger_and_feedback() {
    struct FixedCacheResolver(PathBuf);
    impl PathResolver for FixedCacheResolver {
        fn resolve_path(&self, known: KnownPath) -> Result<String, HostApiError> {
            match known {
                KnownPath::AppCacheDir => Ok(self.0.to_string_lossy().to_string()),
                other => Err(HostApiError::PathResolutionFailed {
                    path: format!("{other:?}"),
                    reason: "unsupported in test".into(),
                }),
            }
        }
    }
    struct TestThemeProvider;
    impl ThemeProvider for TestThemeProvider {
        fn current_system_theme(&self) -> Result<Theme, HostApiError> {
            Ok(Theme::Light)
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let app_data = dir.path().join("app-data");
    let plugin_id = "com.example.sample";
    let plugin_dir = app_data.join("plugins").join("manually-placed-dir");
    std::fs::create_dir_all(&plugin_dir).unwrap();
    std::fs::write(plugin_dir.join("manifest.toml"), SAMPLE_MANIFEST).unwrap();

    // 准备所有残留目录与文件
    let data_dir = app_data.join("plugin-data").join(plugin_id);
    std::fs::create_dir_all(&data_dir).unwrap();
    std::fs::write(data_dir.join("state.db"), b"data").unwrap();

    let cache_root = app_data.join("plugin-cache");
    let cache_dir = cache_root.join(plugin_id);
    std::fs::create_dir_all(&cache_dir).unwrap();
    std::fs::write(cache_dir.join("cached.bin"), b"cache").unwrap();

    let resources_dir = app_data.join("resources").join(plugin_id);
    std::fs::create_dir_all(&resources_dir).unwrap();
    std::fs::write(resources_dir.join("blob.bin"), b"blob").unwrap();

    let logs_dir = app_data.join("plugin-logs");
    std::fs::create_dir_all(&logs_dir).unwrap();
    for suffix in [".log", ".log.1", ".log.old"] {
        std::fs::write(logs_dir.join(format!("{plugin_id}{suffix}")), b"log").unwrap();
    }

    let config_dir = app_data.join("config");
    std::fs::create_dir_all(&config_dir).unwrap();
    std::fs::write(
        config_dir.join("hare_config.json"),
        serde_json::to_string_pretty(&serde_json::json!({
            "version": "3",
            "components": {
                "sample-comp": {
                    "enabled": false,
                    "settings": { "secret": "drop-me" }
                },
                "builtin-keep": {
                    "enabled": true,
                    "settings": { "k": "v" }
                },
                "smart-trigger-config": {
                    "enabled": true,
                    "settings": {
                        "disabled_plugins": [plugin_id, "com.example.keep"]
                    }
                }
            },
            "plugins": {
                plugin_id: {
                    "enabled": false,
                    "componentIds": ["sample-comp"]
                }
            }
        }))
        .unwrap(),
    )
    .unwrap();

    let feedback_store = Arc::new(TriggerFeedbackStore::new());
    feedback_store.record_confirm(plugin_id, "r1", "hello", true);
    feedback_store.record_skip("world", plugin_id);
    feedback_store.record_confirm("com.example.keep", "r1", "keep", false);

    let cm = Arc::new(ConfigManager::new(config_dir.clone()));
    cm.register(Arc::new(SmartTriggerConfigComponent::new(
        feedback_store.clone(),
    )))
    .await
    .unwrap();
    cm.load_from_storage().await.unwrap();

    let mut platform = mock_platform_services();
    platform.path_resolver = Arc::new(FixedCacheResolver(cache_root.clone()));
    platform.theme_provider = Arc::new(TestThemeProvider);
    let host_api = Arc::new(
        HostApi::builder(app_data.join("icons").to_string_lossy().to_string())
            .platform(platform)
            .parameter_resolver(Arc::new(StubParameterResolver))
            .timer_manager(Arc::new(TokioTimerManager::new()))
            .storage_service(Arc::new(LocalStorageService::new(
                app_data.to_string_lossy().as_ref(),
            )))
            .app_resource(Arc::new(AppResourceService::new(
                app_data.join("icons").to_string_lossy().to_string(),
            )))
            .model_service(Arc::new(StubModelService))
            .notify_callback(|_, _| {})
            .hide_window_callback(|| {})
            .show_window_callback(|| {})
            .is_window_visible_callback(|| false)
            .set_window_position_callback(|_, _| {})
            .build()
            .unwrap(),
    );

    let pm = PluginManager::new();
    let (tx, bus_task) = spawn_plugin_event_bus(&cm);
    pm.set_plugin_event_tx(tx);
    pm.set_host_api(host_api);
    pm.set_i18n_manager(I18nManager::load(dir.path().join("nonexistent-locales")));
    pm.set_config_reader(cm.clone());
    let cm_for_flush = cm.clone();
    pm.set_runtime_state_flusher(Arc::new(move || {
        cm_for_flush.flush_runtime_state();
    }));
    pm.set_feedback_store(feedback_store.clone());
    pm.init_host_manager(&app_data, HashSet::new());

    let host: Arc<dyn Host> = Arc::new(NoopHost::default());
    pm.uninstall(plugin_id, host).await.unwrap();
    bus_task.abort();
    let _ = bus_task.await;

    assert!(!plugin_dir.exists(), "安装目录应已删除");
    assert!(!data_dir.exists(), "plugin-data/<id> 应已删除");
    assert!(!cache_dir.exists(), "plugin-cache/<id> 应已删除");
    assert!(!resources_dir.exists(), "resources/<id> 应已删除");
    for suffix in [".log", ".log.1", ".log.old"] {
        assert!(
            !logs_dir.join(format!("{plugin_id}{suffix}")).exists(),
            "日志文件 {plugin_id}{suffix} 应已删除"
        );
    }

    let disk = ConfigStore::new(config_dir).load().unwrap();
    assert!(!disk.plugins.contains_key(plugin_id));
    assert!(!disk.components.contains_key("sample-comp"));
    assert!(disk.components.contains_key("builtin-keep"));

    let st_settings: SmartTriggerSettings =
        serde_json::from_value(cm.get_settings(SMART_TRIGGER_CONFIG_ID).unwrap()).unwrap();
    assert!(
        st_settings.is_plugin_enabled(plugin_id),
        "卸载后 smart-trigger-config 不得残留该插件的 disabled_plugins 条目"
    );
    assert!(
        !st_settings.is_plugin_enabled("com.example.keep"),
        "其他插件的 smart-trigger-config 条目不得受影响"
    );

    assert_eq!(
        feedback_store.affinity_score(plugin_id, "r1"),
        0.0,
        "卸载后 TriggerFeedbackStore 规则亲和分应清除"
    );
    assert!(
        feedback_store.query_override("world", plugin_id).is_none(),
        "卸载后 TriggerFeedbackStore 查询覆盖应清除"
    );
    assert!(
        feedback_store.affinity_score("com.example.keep", "r1") > 0.0,
        "其他插件的反馈记录不得受影响"
    );
}
