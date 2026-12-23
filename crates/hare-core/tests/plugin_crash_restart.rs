//! 真实 HostApi + PluginManager + PluginHostCallHandler 崩溃重启与生命周期集成测试。
//!
//! 使用 `harness = false` 顺序执行全部子进程集成测试（避免并发抢占导致超时抖动），
//! 并复用 `hare-plugin-host` 的轻量 `fixture_plugin` 示例二进制作为第三方插件可执行体
//! （不链接重型 `hare-core`，避免测试产物触发安装器 64 MiB 单文件安全上限）。

use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use hare_core::core::config::event::{
    create_plugin_event_bus, PluginEventReceiver, PluginRuntimeEvent,
};
use hare_core::core::config::ConfigManager;
use hare_core::core::host::{Host, NoopHost};
use hare_core::core::i18n::I18nManager;
use hare_core::plugin_framework::plugin_manager::PluginManager;
use hare_core::plugin_framework::{PluginRegistry, SessionDispatcher};
use hare_core::sdk::HostApi;
use hare_plugin_api::host::HostApiError;
use hare_plugin_api::mock::helpers::mock_platform_services;
use hare_plugin_api::mock::{StubModelService, StubParameterResolver, StubStorageService};
use hare_plugin_api::services::path::{KnownPath, PathResolver};
use hare_plugin_api::services::resource::AppResourceService;
use hare_plugin_api::services::timer::TokioTimerManager;

/// 获取（必要时按需编译）`hare-plugin-host` 提供的轻量 `fixture_plugin` 示例可执行文件路径，并在测试进程内缓存。
///
/// 参数：无。
/// 返回：已编译的 `fixture_plugin` 可执行文件静态路径引用；构建失败或无法定位产物时 panic。
fn fixture_bin() -> &'static PathBuf {
    static BIN_PATH: OnceLock<PathBuf> = OnceLock::new();
    BIN_PATH.get_or_init(|| {
        let is_release = !cfg!(debug_assertions);
        let workspace_root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .and_then(Path::parent)
            .expect("resolve workspace root");
        let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
        let mut cmd = std::process::Command::new(cargo);
        cmd.arg("build")
            .arg("--manifest-path")
            .arg(workspace_root.join("crates/plugin-host/Cargo.toml"))
            .arg("--example")
            .arg("fixture_plugin")
            .arg("--message-format=json");
        if is_release {
            cmd.arg("--release");
        }
        let output = cmd
            .output()
            .expect("run cargo build --example fixture_plugin");
        assert!(
            output.status.success(),
            "cargo build --example fixture_plugin failed:\n{}",
            String::from_utf8_lossy(&output.stderr)
        );

        let stdout = String::from_utf8_lossy(&output.stdout);
        for line in stdout.lines() {
            let Ok(msg) = serde_json::from_str::<serde_json::Value>(line) else {
                continue;
            };
            if msg.get("reason").and_then(|v| v.as_str()) == Some("compiler-artifact")
                && msg
                    .get("target")
                    .and_then(|t| t.get("name"))
                    .and_then(|n| n.as_str())
                    == Some("fixture_plugin")
            {
                if let Some(exe) = msg.get("executable").and_then(|v| v.as_str()) {
                    return PathBuf::from(exe);
                }
            }
        }
        panic!(
            "failed to locate fixture_plugin executable in cargo build output:\n{}",
            stdout
        );
    })
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.iter().any(|a| a == "--list") {
        println!("crash_restart_preserves_real_host_api_handle_and_calls_succeed: test");
        println!("shutdown_all_third_party_stops_plugin_and_unregisters_handles: test");
        println!("concurrent_reload_during_crash_restart_preserves_host_api_handle: test");
        println!("restart_failure_after_before_restart_releases_host_api_handle: test");
        println!(
            "concurrent_uninstall_during_crash_restart_spawn_cancels_promptly_and_balances_events: test"
        );
        println!(
            "concurrent_reload_during_crash_restart_balances_events_and_avoids_collision: test"
        );
        println!(
            "transactional_init_failure_rolls_back_process_host_api_and_restart_context: test"
        );
        println!(
            "set_third_party_enabled_stops_and_restarts_process_and_partial_disable_keeps_running: test"
        );
        println!("overwrite_upgrade_rolls_back_to_working_previous_version_on_init_failure: test");
        println!("crash_restart_init_failure_rolls_back_and_emits_error_without_running: test");
        println!("reload_disabled_plugin_persists_enabled_and_restores_components: test");
        return;
    }

    let filters: Vec<&str> = args
        .iter()
        .skip(1)
        .filter(|a| !a.starts_with('-'))
        .map(String::as_str)
        .collect();

    let run_all = filters.is_empty();
    let should_run = |name: &str| run_all || filters.iter().any(|f| name.contains(f));
    if should_run("crash_restart_preserves_real_host_api_handle_and_calls_succeed") {
        hare_core::runtime::block_on(
            crash_restart_preserves_real_host_api_handle_and_calls_succeed(),
        );
        println!("test crash_restart_preserves_real_host_api_handle_and_calls_succeed ... ok");
    }
    if should_run("shutdown_all_third_party_stops_plugin_and_unregisters_handles") {
        hare_core::runtime::block_on(
            shutdown_all_third_party_stops_plugin_and_unregisters_handles(),
        );
        println!("test shutdown_all_third_party_stops_plugin_and_unregisters_handles ... ok");
    }
    if should_run("concurrent_reload_during_crash_restart_preserves_host_api_handle") {
        hare_core::runtime::block_on(
            concurrent_reload_during_crash_restart_preserves_host_api_handle(),
        );
        println!("test concurrent_reload_during_crash_restart_preserves_host_api_handle ... ok");
    }
    if should_run("restart_failure_after_before_restart_releases_host_api_handle") {
        hare_core::runtime::block_on(
            restart_failure_after_before_restart_releases_host_api_handle(),
        );
        println!("test restart_failure_after_before_restart_releases_host_api_handle ... ok");
    }
    if should_run(
        "concurrent_uninstall_during_crash_restart_spawn_cancels_promptly_and_balances_events",
    ) {
        hare_core::runtime::block_on(
            concurrent_uninstall_during_crash_restart_spawn_cancels_promptly_and_balances_events(),
        );
        println!(
            "test concurrent_uninstall_during_crash_restart_spawn_cancels_promptly_and_balances_events ... ok"
        );
    }
    if should_run("concurrent_reload_during_crash_restart_balances_events_and_avoids_collision") {
        hare_core::runtime::block_on(
            concurrent_reload_during_crash_restart_balances_events_and_avoids_collision(),
        );
        println!(
            "test concurrent_reload_during_crash_restart_balances_events_and_avoids_collision ... ok"
        );
    }
    if should_run("transactional_init_failure_rolls_back_process_host_api_and_restart_context") {
        hare_core::runtime::block_on(
            transactional_init_failure_rolls_back_process_host_api_and_restart_context(),
        );
        println!(
            "test transactional_init_failure_rolls_back_process_host_api_and_restart_context ... ok"
        );
    }
    if should_run(
        "set_third_party_enabled_stops_and_restarts_process_and_partial_disable_keeps_running",
    ) {
        hare_core::runtime::block_on(
            set_third_party_enabled_stops_and_restarts_process_and_partial_disable_keeps_running(),
        );
        println!(
            "test set_third_party_enabled_stops_and_restarts_process_and_partial_disable_keeps_running ... ok"
        );
    }
    if should_run("overwrite_upgrade_rolls_back_to_working_previous_version_on_init_failure") {
        hare_core::runtime::block_on(
            overwrite_upgrade_rolls_back_to_working_previous_version_on_init_failure(),
        );
        println!(
            "test overwrite_upgrade_rolls_back_to_working_previous_version_on_init_failure ... ok"
        );
    }
    if should_run("crash_restart_init_failure_rolls_back_and_emits_error_without_running") {
        hare_core::runtime::block_on(
            crash_restart_init_failure_rolls_back_and_emits_error_without_running(),
        );
        println!(
            "test crash_restart_init_failure_rolls_back_and_emits_error_without_running ... ok"
        );
    }
    if should_run("reload_disabled_plugin_persists_enabled_and_restores_components") {
        hare_core::runtime::block_on(
            reload_disabled_plugin_persists_enabled_and_restores_components(),
        );
        println!("test reload_disabled_plugin_persists_enabled_and_restores_components ... ok");
    }
}

/// 辅助事件转发器：将 `PluginRuntimeEvent` 广播实时转发至 `mpsc` 并自动回复 `PluginLoaded.ack`，
/// 供仅测试 `PluginManager` + `PluginHostManager` 而不挂接完整 `CM`/`SD` 管线的用例使用。
fn spawn_ack_passthrough(
    mut rx: PluginEventReceiver,
) -> tokio::sync::mpsc::UnboundedReceiver<PluginRuntimeEvent> {
    let (fwd_tx, fwd_rx) = tokio::sync::mpsc::unbounded_channel();
    hare_core::runtime::spawn(async move {
        loop {
            match rx.recv().await {
                Ok(ev) => {
                    match &ev {
                        PluginRuntimeEvent::PluginLoaded { ack: Some(ack), .. } => {
                            ack.reply(Ok(()));
                        }
                        PluginRuntimeEvent::PluginUnloaded { ack: Some(ack), .. } => {
                            ack.reply(Ok(()));
                        }
                        PluginRuntimeEvent::SyncPluginConfig { ack, .. } => {
                            ack.reply(Ok(true));
                        }
                        _ => {}
                    }
                    if fwd_tx.send(ev).is_err() {
                        break;
                    }
                }
                Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
            }
        }
    });
    fwd_rx
}

/// 检查指定 PID 进程是否仍存活。
fn is_pid_alive(pid: u32) -> bool {
    #[cfg(windows)]
    {
        let out = std::process::Command::new("tasklist")
            .args(["/FI", &format!("PID eq {pid}"), "/NH"])
            .output()
            .expect("tasklist runs");
        String::from_utf8_lossy(&out.stdout).contains(&pid.to_string())
    }
    #[cfg(unix)]
    {
        std::process::Command::new("kill")
            .args(["-0", &pid.to_string()])
            .status()
            .map(|s| s.success())
            .unwrap_or(false)
    }
}

/// 指向测试临时目录的路径解析器，供真实 `HostApi` 在本地缓存目录落盘验证。
struct TempPathResolver {
    root: PathBuf,
}

impl PathResolver for TempPathResolver {
    fn resolve_path(&self, path: KnownPath) -> Result<String, HostApiError> {
        let sub = match path {
            KnownPath::AppCacheDir => "cache",
            KnownPath::AppDataDir => "data",
            KnownPath::AppConfigDir => "config",
            KnownPath::AppLogDir => "logs",
            KnownPath::AppIconCacheDir => "icons",
            _ => "other",
        };
        let dir = self.root.join(sub);
        std::fs::create_dir_all(&dir).map_err(|e| HostApiError::PathResolutionFailed {
            path: format!("{path:?}"),
            reason: e.to_string(),
        })?;
        Ok(dir.to_string_lossy().to_string())
    }
}

fn build_real_host_api(root: &Path) -> Arc<HostApi> {
    let mut platform = mock_platform_services();
    platform.path_resolver = Arc::new(TempPathResolver {
        root: root.to_path_buf(),
    });
    Arc::new(
        HostApi::builder(root.join("icons").to_string_lossy().to_string())
            .platform(platform)
            .parameter_resolver(Arc::new(StubParameterResolver))
            .timer_manager(Arc::new(TokioTimerManager::new()))
            .storage_service(Arc::new(StubStorageService))
            .app_resource(Arc::new(AppResourceService::new(
                root.join("app_icons").to_string_lossy().to_string(),
            )))
            .model_service(Arc::new(StubModelService))
            .notify_callback(|_, _| {})
            .hide_window_callback(|| {})
            .show_window_callback(|| {})
            .is_window_visible_callback(|| false)
            .set_window_position_callback(|_, _| {})
            .build()
            .expect("构建测试 HostApi 失败"),
    )
}

fn kill_pid(pid: u32) {
    #[cfg(windows)]
    {
        let status = std::process::Command::new("taskkill")
            .args(["/F", "/PID", &pid.to_string()])
            .status()
            .expect("taskkill runs");
        assert!(status.success(), "taskkill failed for pid {pid}");
    }
    #[cfg(unix)]
    {
        let status = std::process::Command::new("kill")
            .args(["-9", &pid.to_string()])
            .status()
            .expect("kill runs");
        assert!(status.success(), "kill -9 failed for pid {pid}");
    }
}

/// 真实 `HostApi` + `PluginHostCallHandler` + `PluginManager` 崩溃自动重启端到端测试：
/// 触发插件崩溃并等待自动重启完成，断言重启后新进程调用 `host/log` 与 `host/cache.put` 返回 Ok
/// 且缓存真实落盘（不再报 "PluginHandle not found"）。
async fn crash_restart_preserves_real_host_api_handle_and_calls_succeed() {
    let root = tempfile::tempdir().expect("tempdir");
    let app_data = root.path().join("app-data");
    let plugin_dir = app_data.join("plugins").join("probe-plugin");
    let bin_dir = plugin_dir.join("bin");
    std::fs::create_dir_all(&bin_dir).expect("create bin dir");

    std::fs::copy(fixture_bin(), bin_dir.join("fixture_plugin.exe"))
        .expect("copy test fixture exe");

    let plugin_id = "com.example.core-crash-probe";
    let manifest = format!(
        r#"
[plugin]
id = "{plugin_id}"
name = "Core Crash Probe"
version = "1.0.0"
description = "real HostApi crash restart probe"
author = "hare"
mode = "inline"
triggerKeywords = []
supportedOs = ["windows", "linux"]
priority = 100

[runtime]
command = "./bin/fixture_plugin.exe"
args = ["--component-id", "core.crash.probe"]
startupTimeout = 10
autoRestart = true
maxRestart = 3

[components]
provides = ["plugin"]
"#
    );
    std::fs::write(plugin_dir.join("manifest.toml"), manifest).expect("write manifest");

    let config_dir = app_data.join("config");
    let cm = Arc::new(ConfigManager::new(config_dir));
    let host_api = build_real_host_api(root.path());
    let i18n = I18nManager::load(root.path().join("nonexistent-locales"));
    let (tx, raw_rx) = create_plugin_event_bus(32);
    let mut rx = spawn_ack_passthrough(raw_rx);

    let pm = PluginManager::new();
    pm.set_plugin_event_tx(tx);
    pm.set_host_api(host_api.clone());
    pm.set_i18n_manager(i18n);
    pm.set_config_reader(cm);
    pm.init_host_manager(&app_data, std::collections::HashSet::new());

    let host: Arc<dyn Host> = Arc::new(NoopHost::default());
    pm.load_all_third_party(host).await;

    let initial_reg = loop {
        match tokio::time::timeout(Duration::from_secs(10), rx.recv())
            .await
            .expect("等待初始 PluginLoaded 超时")
            .expect("plugin event channel closed")
        {
            PluginRuntimeEvent::PluginLoaded { bundle: reg, .. } if reg.plugin_id == plugin_id => {
                break reg
            }
            _ => continue,
        }
    };

    let initial_probe = tokio::time::timeout(
        Duration::from_secs(5),
        initial_reg.configurables[0]
            .execute_config_action("probe_host_calls", &serde_json::json!({})),
    )
    .await
    .expect("初始 probe 超时")
    .expect("初始 probe RPC 应成功");
    assert_eq!(initial_probe["logOk"], serde_json::json!(true));
    assert_eq!(initial_probe["cachePutOk"], serde_json::json!(true));
    let old_pid = initial_probe["pid"]
        .as_u64()
        .expect("probe 必须返回插件 pid") as u32;

    // 强杀插件进程模拟崩溃
    kill_pid(old_pid);

    // 等待崩溃卸载事件与自动重启重新加载事件
    let mut saw_unloaded = false;
    let restarted_reg = loop {
        match tokio::time::timeout(Duration::from_secs(15), rx.recv())
            .await
            .expect("等待崩溃重启 PluginLoaded 超时")
            .expect("plugin event channel closed")
        {
            PluginRuntimeEvent::PluginUnloaded { bundle: reg, .. }
                if reg.plugin_id == plugin_id =>
            {
                saw_unloaded = true;
            }
            PluginRuntimeEvent::PluginLoaded { bundle: reg, .. } if reg.plugin_id == plugin_id => {
                break reg;
            }
            _ => continue,
        }
    };
    assert!(saw_unloaded, "崩溃后应先发送 PluginUnloaded");

    // 核心断言：重启后的新进程调用 host/log 与 host/cache.put 必须全部返回 Ok
    let restarted_probe = tokio::time::timeout(
        Duration::from_secs(5),
        restarted_reg.configurables[0]
            .execute_config_action("probe_host_calls", &serde_json::json!({})),
    )
    .await
    .expect("重启后 probe 超时")
    .expect("重启后 probe RPC 应成功");

    assert_eq!(
        restarted_probe["logOk"],
        serde_json::json!(true),
        "重启后 host/log 必须成功: {restarted_probe}"
    );
    assert_eq!(
        restarted_probe["cachePutOk"],
        serde_json::json!(true),
        "重启后 host/cache.put 必须成功（不得报 PluginHandle not found）: {restarted_probe}"
    );
    let new_pid = restarted_probe["pid"].as_u64().expect("新进程 pid") as u32;
    assert_ne!(new_pid, old_pid, "重启后应为新进程 PID");

    // 核对缓存字节真实落盘可读
    let handle = host_api
        .get_plugin_handle(plugin_id)
        .expect("重启后 HostApi 必须持有插件句柄");
    let cached = tokio::time::timeout(
        Duration::from_secs(2),
        handle.cache_get("probe", "restart-check"),
    )
    .await
    .expect("cache_get 超时")
    .expect("cache_get 不得报错");
    assert_eq!(cached.as_deref(), Some(b"ok".as_slice()));

    // 清理：卸载插件并注销 HostApi 句柄
    pm.uninstall(plugin_id, Arc::new(NoopHost::default()))
        .await
        .expect("uninstall cleanup succeeds");
}

/// 验证 `PluginManager::shutdown_all_third_party` 关停全部第三方插件子进程并清理 `HostApi` 句柄。
async fn shutdown_all_third_party_stops_plugin_and_unregisters_handles() {
    let root = tempfile::tempdir().expect("tempdir");
    let app_data = root.path().join("app-data");
    let plugin_dir = app_data.join("plugins").join("shutdown-probe");
    let bin_dir = plugin_dir.join("bin");
    std::fs::create_dir_all(&bin_dir).expect("create bin dir");

    std::fs::copy(fixture_bin(), bin_dir.join("fixture_plugin.exe"))
        .expect("copy test fixture exe");

    let plugin_id = "com.example.core-shutdown-probe";
    let manifest = format!(
        r#"
[plugin]
id = "{plugin_id}"
name = "Core Shutdown Probe"
version = "1.0.0"
description = "shutdown_all_third_party probe"
author = "hare"
mode = "inline"
triggerKeywords = []
supportedOs = ["windows", "linux"]
priority = 100

[runtime]
command = "./bin/fixture_plugin.exe"
args = ["--component-id", "core.crash.probe"]
startupTimeout = 10
autoRestart = true
maxRestart = 3

[components]
provides = ["plugin"]
"#
    );
    std::fs::write(plugin_dir.join("manifest.toml"), manifest).expect("write manifest");

    let config_dir = app_data.join("config");
    let cm = Arc::new(ConfigManager::new(config_dir));
    let host_api = build_real_host_api(root.path());
    let i18n = I18nManager::load(root.path().join("nonexistent-locales"));
    let (tx, raw_rx) = create_plugin_event_bus(32);
    let mut rx = spawn_ack_passthrough(raw_rx);

    let pm = PluginManager::new();
    pm.set_plugin_event_tx(tx);
    pm.set_host_api(host_api.clone());
    pm.set_i18n_manager(i18n);
    pm.set_config_reader(cm);
    pm.init_host_manager(&app_data, std::collections::HashSet::new());

    let host: Arc<dyn Host> = Arc::new(NoopHost::default());
    pm.load_all_third_party(host).await;

    let reg = loop {
        match tokio::time::timeout(Duration::from_secs(10), rx.recv())
            .await
            .expect("等待初始 PluginLoaded 超时")
            .expect("plugin event channel closed")
        {
            PluginRuntimeEvent::PluginLoaded { bundle: reg, .. } if reg.plugin_id == plugin_id => {
                break reg
            }
            _ => continue,
        }
    };

    let probe = tokio::time::timeout(
        Duration::from_secs(5),
        reg.configurables[0].execute_config_action("probe_host_calls", &serde_json::json!({})),
    )
    .await
    .expect("probe 超时")
    .expect("probe RPC 应成功");
    let pid = probe["pid"].as_u64().expect("pid") as u32;
    assert!(host_api.get_plugin_handle(plugin_id).is_some());

    tokio::time::timeout(
        Duration::from_secs(5),
        pm.shutdown_all_third_party(Duration::from_secs(3)),
    )
    .await
    .expect("shutdown_all_third_party 超时");

    assert!(
        host_api.get_plugin_handle(plugin_id).is_none(),
        "shutdown_all_third_party 后必须注销第三方插件的 HostApi 句柄"
    );

    // 验证子进程已退出（Windows tasklist / Unix kill -0）
    let alive = {
        #[cfg(windows)]
        {
            let out = std::process::Command::new("tasklist")
                .args(["/FI", &format!("PID eq {pid}"), "/NH"])
                .output()
                .expect("tasklist runs");
            String::from_utf8_lossy(&out.stdout).contains(&pid.to_string())
        }
        #[cfg(unix)]
        {
            std::process::Command::new("kill")
                .args(["-0", &pid.to_string()])
                .status()
                .map(|s| s.success())
                .unwrap_or(false)
        }
    };
    assert!(!alive, "shutdown_all_third_party 后子进程必须已退出");
}

/// 验证崩溃后处于 `detach_event_sink().await` 窗口期间并发调用 `PluginManager::reload`：
/// `on_crash` 不得注销新重载插件的 `HostApi` 句柄，且重载后的新进程调用 `host/log` 与
/// `host/cache.put` 均返回 Ok。
async fn concurrent_reload_during_crash_restart_preserves_host_api_handle() {
    use hare_plugin_api::services::timer::{TimerCallback, TimerId, TimerManager, TimerMode};
    use std::sync::atomic::{AtomicU64, Ordering};
    use tokio::sync::Notify;

    struct PausingCancelTimerManager {
        next_id: AtomicU64,
        cancel_entered: Arc<Notify>,
        cancel_proceed: Arc<Notify>,
    }

    #[async_trait::async_trait]
    impl TimerManager for PausingCancelTimerManager {
        fn allocate_id(&self) -> TimerId {
            TimerId::new(self.next_id.fetch_add(1, Ordering::SeqCst))
        }

        async fn set_timer_with_id(
            &self,
            _id: TimerId,
            _delay: Duration,
            _mode: TimerMode,
            _callback: TimerCallback,
        ) -> Result<(), HostApiError> {
            Ok(())
        }

        async fn cancel_timer(&self, _id: TimerId) -> Result<(), HostApiError> {
            self.cancel_entered.notify_one();
            self.cancel_proceed.notified().await;
            Ok(())
        }

        async fn cancel_all(&self) -> Result<(), HostApiError> {
            Ok(())
        }
    }

    let root = tempfile::tempdir().expect("tempdir");
    let app_data = root.path().join("app-data");
    let plugin_dir = app_data.join("plugins").join("reload-race-probe");
    let bin_dir = plugin_dir.join("bin");
    std::fs::create_dir_all(&bin_dir).expect("create bin dir");

    std::fs::copy(fixture_bin(), bin_dir.join("fixture_plugin.exe"))
        .expect("copy test fixture exe");

    let plugin_id = "com.example.core-reload-race";
    let manifest = format!(
        r#"
[plugin]
id = "{plugin_id}"
name = "Core Reload Race"
version = "1.0.0"
description = "concurrent reload during crash probe"
author = "hare"
mode = "inline"
triggerKeywords = []
supportedOs = ["windows", "linux"]
priority = 100

[runtime]
command = "./bin/fixture_plugin.exe"
args = ["--component-id", "core.crash.probe"]
startupTimeout = 10
autoRestart = true
maxRestart = 3

[components]
provides = ["plugin"]
"#
    );
    std::fs::write(plugin_dir.join("manifest.toml"), manifest).expect("write manifest");

    let cancel_entered = Arc::new(Notify::new());
    let cancel_proceed = Arc::new(Notify::new());
    let timer_mgr = Arc::new(PausingCancelTimerManager {
        next_id: AtomicU64::new(1),
        cancel_entered: cancel_entered.clone(),
        cancel_proceed: cancel_proceed.clone(),
    });

    let mut platform = mock_platform_services();
    platform.path_resolver = Arc::new(TempPathResolver {
        root: root.path().to_path_buf(),
    });
    let host_api = Arc::new(
        HostApi::builder(root.path().join("icons").to_string_lossy().to_string())
            .platform(platform)
            .parameter_resolver(Arc::new(StubParameterResolver))
            .timer_manager(timer_mgr)
            .storage_service(Arc::new(StubStorageService))
            .app_resource(Arc::new(AppResourceService::new(
                root.path().join("app_icons").to_string_lossy().to_string(),
            )))
            .model_service(Arc::new(StubModelService))
            .notify_callback(|_, _| {})
            .hide_window_callback(|| {})
            .show_window_callback(|| {})
            .is_window_visible_callback(|| false)
            .set_window_position_callback(|_, _| {})
            .build()
            .expect("构建测试 HostApi 失败"),
    );

    let config_dir = app_data.join("config");
    let cm = Arc::new(ConfigManager::new(config_dir));
    let i18n = I18nManager::load(root.path().join("nonexistent-locales"));
    let (tx, raw_rx) = create_plugin_event_bus(32);
    let mut rx = spawn_ack_passthrough(raw_rx);

    let pm = Arc::new(PluginManager::new());
    pm.set_plugin_event_tx(tx);
    pm.set_host_api(host_api.clone());
    pm.set_i18n_manager(i18n);
    pm.set_config_reader(cm);
    pm.init_host_manager(&app_data, std::collections::HashSet::new());

    let host: Arc<dyn Host> = Arc::new(NoopHost::default());
    pm.load_all_third_party(host.clone()).await;

    let initial_reg = loop {
        match tokio::time::timeout(Duration::from_secs(10), rx.recv())
            .await
            .expect("等待初始 PluginLoaded 超时")
            .expect("plugin event channel closed")
        {
            PluginRuntimeEvent::PluginLoaded { bundle: reg, .. } if reg.plugin_id == plugin_id => {
                break reg
            }
            _ => continue,
        }
    };

    // 先在宿主注册一个定时器，使 handle_crash 的 detach_event_sink().await 进入 PausingCancelTimerManager
    let timer_res = tokio::time::timeout(
        Duration::from_secs(5),
        initial_reg.configurables[0]
            .execute_config_action("set_test_timer", &serde_json::json!({})),
    )
    .await
    .expect("set_test_timer 超时")
    .expect("set_test_timer RPC 应成功");
    assert_eq!(timer_res["timerOk"], serde_json::json!(true));
    let old_pid = timer_res["pid"].as_u64().expect("pid") as u32;

    // 触发崩溃并等待 handle_crash 卡在 detach_event_sink().await 窗口内（plugins/processes 已移除，on_crash 尚未执行）
    let entered_wait = cancel_entered.notified();
    kill_pid(old_pid);
    tokio::time::timeout(Duration::from_secs(5), entered_wait)
        .await
        .expect("handle_crash 应进入 cancel_timer 窗口");

    // 在该竞态窗口内并发调用 PluginManager::reload
    let pm_for_reload = pm.clone();
    let host_for_reload = host.clone();
    let reload_task =
        tokio::spawn(async move { pm_for_reload.reload(plugin_id, host_for_reload).await });

    // 留出时间让 reload 推进到 hm.load/hm.unload 等待点，再放行 handle_crash 的 cancel_timer
    tokio::time::sleep(Duration::from_millis(80)).await;
    cancel_proceed.notify_one();

    tokio::time::timeout(Duration::from_secs(15), reload_task)
        .await
        .expect("并发 reload 不得超时")
        .expect("reload task join")
        .expect("并发 reload 必须成功");

    // 取最新加载的 PluginLoaded 注册包（排除首次及可能排队的事件）
    let mut latest_reg = None;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while tokio::time::Instant::now() < deadline {
        match tokio::time::timeout(Duration::from_millis(200), rx.recv()).await {
            Ok(Some(PluginRuntimeEvent::PluginLoaded { bundle: reg, .. }))
                if reg.plugin_id == plugin_id =>
            {
                latest_reg = Some(reg);
            }
            Ok(Some(_)) => continue,
            _ => break,
        }
    }
    let reloaded_reg = latest_reg.expect("reload 后必须收到新的 PluginLoaded 注册包");

    // 断言 HostApi 句柄未被 handle_crash 的 on_crash 误删，新进程调用 host/* 全部成功
    assert!(
        host_api.get_plugin_handle(plugin_id).is_some(),
        "并发 reload 后 HostApi 句柄不得被旧崩溃回调抹除"
    );
    let probe = tokio::time::timeout(
        Duration::from_secs(5),
        reloaded_reg.configurables[0]
            .execute_config_action("probe_host_calls", &serde_json::json!({})),
    )
    .await
    .expect("reload 后 probe 超时")
    .expect("reload 后 probe RPC 应成功");
    assert_eq!(
        probe["logOk"],
        serde_json::json!(true),
        "reload 后 host/log 必须成功: {probe}"
    );
    assert_eq!(
        probe["cachePutOk"],
        serde_json::json!(true),
        "reload 后 host/cache.put 必须成功（不得报 PluginHandle not found）: {probe}"
    );

    pm.uninstall(plugin_id, Arc::new(NoopHost::default()))
        .await
        .expect("uninstall cleanup succeeds");
}

/// 验证崩溃重启在 `before_restart` 注册 `HostApi` 句柄后若 `load_under_lock` 失败，
/// 必须回滚注销 `HostApi` 句柄并释放 `HostApi <-> PluginHandle` 引用环（无内存泄漏）。
async fn restart_failure_after_before_restart_releases_host_api_handle() {
    let root = tempfile::tempdir().expect("tempdir");
    let app_data = root.path().join("app-data");
    let plugin_dir = app_data.join("plugins").join("restart-fail-probe");
    let bin_dir = plugin_dir.join("bin");
    std::fs::create_dir_all(&bin_dir).expect("create bin dir");

    let bin_path = bin_dir.join("fixture_plugin.exe");
    std::fs::copy(fixture_bin(), &bin_path).expect("copy test fixture exe");

    let plugin_id = "com.example.core-restart-fail";
    let manifest = format!(
        r#"
[plugin]
id = "{plugin_id}"
name = "Core Restart Fail"
version = "1.0.0"
description = "restart failure rollback probe"
author = "hare"
mode = "inline"
triggerKeywords = []
supportedOs = ["windows", "linux"]
priority = 100

[runtime]
command = "./bin/fixture_plugin.exe"
args = ["--component-id", "core.crash.probe"]
startupTimeout = 10
autoRestart = true
maxRestart = 3

[components]
provides = ["plugin"]
"#
    );
    std::fs::write(plugin_dir.join("manifest.toml"), manifest).expect("write manifest");

    let config_dir = app_data.join("config");
    let cm = Arc::new(ConfigManager::new(config_dir));
    let host_api = build_real_host_api(root.path());
    let host_api_weak = Arc::downgrade(&host_api);
    let i18n = I18nManager::load(root.path().join("nonexistent-locales"));
    let (tx, raw_rx) = create_plugin_event_bus(32);
    let mut rx = spawn_ack_passthrough(raw_rx);

    let pm = PluginManager::new();
    pm.set_plugin_event_tx(tx);
    pm.set_host_api(host_api.clone());
    pm.set_i18n_manager(i18n);
    pm.set_config_reader(cm);
    pm.init_host_manager(&app_data, std::collections::HashSet::new());

    let host: Arc<dyn Host> = Arc::new(NoopHost::default());
    pm.load_all_third_party(host).await;

    let reg = loop {
        match tokio::time::timeout(Duration::from_secs(10), rx.recv())
            .await
            .expect("等待初始 PluginLoaded 超时")
            .expect("plugin event channel closed")
        {
            PluginRuntimeEvent::PluginLoaded { bundle: reg, .. } if reg.plugin_id == plugin_id => {
                break reg
            }
            _ => continue,
        }
    };
    let probe = tokio::time::timeout(
        Duration::from_secs(5),
        reg.configurables[0].execute_config_action("probe_host_calls", &serde_json::json!({})),
    )
    .await
    .expect("probe 超时")
    .expect("probe 应成功");
    let old_pid = probe["pid"].as_u64().expect("pid") as u32;

    // 强杀插件进程释放 exe 锁，并删除可执行文件令后续重启 load_under_lock 必然失败
    kill_pid(old_pid);
    // 等待 PluginUnloaded 确认崩溃已被捕获、旧进程句柄已释放
    loop {
        match tokio::time::timeout(Duration::from_secs(10), rx.recv())
            .await
            .expect("等待 PluginUnloaded 超时")
            .expect("channel closed")
        {
            PluginRuntimeEvent::PluginUnloaded { bundle: u, .. } if u.plugin_id == plugin_id => {
                break
            }
            _ => continue,
        }
    }
    for _ in 0..10 {
        if std::fs::remove_file(&bin_path).is_ok() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(
        !bin_path.exists(),
        "测试应能删除已退出插件的可执行文件以制造重启失败"
    );

    // 越过第 1 次 1s 退避并等待 handle_crash 执行 before_restart -> load_under_lock(Err)
    tokio::time::sleep(Duration::from_millis(1600)).await;

    assert!(
        host_api.get_plugin_handle(plugin_id).is_none(),
        "重启失败后必须回滚注销 HostApi 句柄，不得泄漏"
    );

    // 释放外部持有者后 HostApi 不得因残留 PluginHandle 引用环泄漏
    drop(reg);
    drop(host_api);
    pm.shutdown_all_third_party(Duration::from_secs(2)).await;
    drop(pm);
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(
        host_api_weak.upgrade().is_none(),
        "释放全部外部引用后 HostApi 不得因句柄引用环泄漏"
    );
}

/// 在临时文件系统中阻塞等待，直到文件出现或超时。
async fn wait_for_file(path: &Path, timeout: Duration) {
    tokio::time::timeout(timeout, async {
        while !path.exists() {
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("等待标记文件出现超时: {}", path.display()));
}

struct RaceTestHarness {
    _root: tempfile::TempDir,
    plugin_dir: PathBuf,
    marker: PathBuf,
    entered: PathBuf,
    cm: Arc<ConfigManager>,
    host_api: Arc<HostApi>,
    pm: PluginManager,
    host: Arc<dyn Host>,
    events: Arc<parking_lot::Mutex<Vec<(&'static str, String)>>>,
    event_rx: tokio::sync::watch::Receiver<usize>,
    bus_task: tokio::task::JoinHandle<()>,
    sd_task: tokio::task::JoinHandle<()>,
    old_pid: u32,
}

impl RaceTestHarness {
    /// 构建真实 `ConfigManager` + `SessionDispatcher` + `PluginManager` 事务消费总线并完成初始加载。
    async fn setup(dir_name: &str, plugin_id: &str, flag: &str, startup_timeout_secs: u64) -> Self {
        let root = tempfile::tempdir().expect("tempdir");
        let app_data = root.path().join("app-data");
        let plugin_dir = app_data.join("plugins").join(dir_name);
        let bin_dir = plugin_dir.join("bin");
        std::fs::create_dir_all(&bin_dir).expect("create bin dir");

        std::fs::copy(fixture_bin(), bin_dir.join("fixture_plugin.exe"))
            .expect("copy test fixture exe");

        let marker = root.path().join("hang.marker");
        let entered = root.path().join("hang.marker.entered");
        let args_json = serde_json::to_string(&vec![
            "--component-id".to_string(),
            "core.crash.probe".to_string(),
            flag.to_string(),
            marker.to_string_lossy().to_string(),
        ])
        .expect("serialize args");

        let manifest = format!(
            r#"
[plugin]
id = "{plugin_id}"
name = "Core Race Probe"
version = "1.0.0"
description = "crash restart race probe"
author = "hare"
mode = "inline"
triggerKeywords = []
supportedOs = ["windows", "linux"]
priority = 100

[runtime]
command = "./bin/fixture_plugin.exe"
args = {args_json}
startupTimeout = {startup_timeout_secs}
autoRestart = true
maxRestart = 3

[components]
provides = ["plugin"]
"#
        );
        std::fs::write(plugin_dir.join("manifest.toml"), manifest).expect("write manifest");

        let config_dir = app_data.join("config");
        let cm = Arc::new(ConfigManager::new(config_dir));
        let host_api = build_real_host_api(root.path());
        let i18n = I18nManager::load(root.path().join("nonexistent-locales"));
        let (tx, mut rx) = create_plugin_event_bus(32);

        let sd = Arc::new(SessionDispatcher::new(Arc::new(PluginRegistry::new())));
        sd.set_config_reader(cm.clone());
        let mut cm_rx = cm.event_sender().subscribe();
        let sd_loop = sd.clone();
        let sd_task = hare_core::runtime::spawn(async move {
            loop {
                match cm_rx.recv().await {
                    Ok(ev) => sd_loop.handle_config_event(&ev).await,
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                }
            }
        });

        let events = Arc::new(parking_lot::Mutex::new(Vec::<(&'static str, String)>::new()));
        let (event_tx, mut event_rx) = tokio::sync::watch::channel(0usize);
        let cm_loop = cm.clone();
        let events_loop = events.clone();
        let bus_task = hare_core::runtime::spawn(async move {
            loop {
                match rx.recv().await {
                    Ok(ev) => {
                        cm_loop.handle_plugin_event(&ev).await;
                        let entry = match &ev {
                            PluginRuntimeEvent::PluginLoaded { bundle: reg, .. } => {
                                Some(("loaded", reg.plugin_id.clone()))
                            }
                            PluginRuntimeEvent::PluginUnloaded { bundle: reg, .. } => {
                                Some(("unloaded", reg.plugin_id.clone()))
                            }
                            PluginRuntimeEvent::SyncPluginConfig { .. } => None,
                        };
                        if let Some(entry) = entry {
                            events_loop.lock().push(entry);
                            event_tx.send_modify(|n| *n += 1);
                        }
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                }
            }
        });

        let pm = PluginManager::new();
        pm.set_plugin_event_tx(tx);
        pm.set_host_api(host_api.clone());
        pm.set_i18n_manager(i18n);
        pm.set_config_reader(cm.clone());
        pm.init_host_manager(&app_data, std::collections::HashSet::new());

        let host: Arc<dyn Host> = Arc::new(NoopHost::default());
        pm.load_all_third_party(host.clone()).await;

        tokio::time::timeout(Duration::from_secs(10), async {
            while cm.find_configurable("core.crash.probe").is_none() {
                event_rx.changed().await.expect("event_tx closed");
            }
        })
        .await
        .expect("等待初始组件注册到 ConfigManager 超时");

        let initial_probe = tokio::time::timeout(
            Duration::from_secs(5),
            cm.find_configurable("core.crash.probe")
                .unwrap()
                .execute_config_action("probe_host_calls", &serde_json::json!({})),
        )
        .await
        .expect("初始 probe 超时")
        .expect("初始 probe 应成功");
        let old_pid = initial_probe["pid"].as_u64().expect("pid") as u32;

        Self {
            _root: root,
            plugin_dir,
            marker,
            entered,
            cm,
            host_api,
            pm,
            host,
            events,
            event_rx,
            bus_task,
            sd_task,
            old_pid,
        }
    }

    fn event_counts(&self, plugin_id: &str) -> (usize, usize, Vec<(&'static str, String)>) {
        let recorded = self.events.lock().clone();
        let loaded = recorded
            .iter()
            .filter(|(k, id)| *k == "loaded" && id == plugin_id)
            .count();
        let unloaded = recorded
            .iter()
            .filter(|(k, id)| *k == "unloaded" && id == plugin_id)
            .count();
        (loaded, unloaded, recorded)
    }

    async fn wait_for_event_counts(
        &mut self,
        plugin_id: &str,
        expected_loaded: usize,
        expected_unloaded: usize,
    ) {
        tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                let (loaded, unloaded, _) = self.event_counts(plugin_id);
                if loaded >= expected_loaded && unloaded >= expected_unloaded {
                    break;
                }
                self.event_rx.changed().await.expect("event_tx closed");
            }
        })
        .await
        .expect("等待 PluginRuntimeEvent 计数超时");
        let (loaded, unloaded, recorded) = self.event_counts(plugin_id);
        assert_eq!(loaded, expected_loaded, "事件流: {recorded:?}");
        assert_eq!(
            unloaded, expected_unloaded,
            "PluginLoaded 与 PluginUnloaded 必须严格平衡: {recorded:?}"
        );
    }

    async fn shutdown(self) {
        self.bus_task.abort();
        let _ = self.bus_task.await;
        self.sd_task.abort();
        let _ = self.sd_task.await;
    }
}

/// 并发 `uninstall` 命中 `handle_crash` 的 `PluginProcess::spawn`（20s `startupTimeout`）时：
/// 必须迅速取消在途握手（< 3s）、不复活、`PluginLoaded`/`PluginUnloaded` 严格成对平衡、
/// `ConfigManager` 与 `HostApi` 不留残留。
async fn concurrent_uninstall_during_crash_restart_spawn_cancels_promptly_and_balances_events() {
    let plugin_id = "com.example.core-uninstall-spawn-race";
    let mut h = RaceTestHarness::setup(
        "uninstall-spawn-race",
        plugin_id,
        "--hang-init-on-marker",
        20,
    )
    .await;

    // 武装重启握手挂起标志后强杀原进程
    std::fs::write(&h.marker, "1").expect("write hang marker");
    kill_pid(h.old_pid);

    // 等待崩溃解注册完成并进入 handle_crash 的 PluginProcess::spawn 握手等待窗口
    wait_for_file(&h.entered, Duration::from_secs(6)).await;
    h.wait_for_event_counts(plugin_id, 1, 1).await;
    assert!(h.cm.find_configurable("core.crash.probe").is_none());

    let start = std::time::Instant::now();
    tokio::time::timeout(
        Duration::from_secs(3),
        h.pm.uninstall(plugin_id, h.host.clone()),
    )
    .await
    .expect("uninstall 必须在 3s 内立即取消在途重启 spawn，不得干等 20s startupTimeout")
    .expect("uninstall 应成功");
    assert!(start.elapsed() < Duration::from_secs(3));

    h.wait_for_event_counts(plugin_id, 1, 1).await;
    assert!(h.cm.find_configurable("core.crash.probe").is_none());
    assert!(h.host_api.get_plugin_handle(plugin_id).is_none());
    assert!(!h.plugin_dir.exists());

    h.shutdown().await;
}

/// 并发 `reload` 命中 `handle_crash` 在替换 `ctx2` 后的 `discover_components` 窗口时：
/// 必须迅速取消在途发现、不发生组件 ID 冲突且 `PluginLoaded`/`PluginUnloaded` 严格平衡。
async fn concurrent_reload_during_crash_restart_balances_events_and_avoids_collision() {
    let plugin_id = "com.example.core-reload-discover-race";
    let mut h = RaceTestHarness::setup(
        "reload-discover-race",
        plugin_id,
        "--hang-discover-on-marker",
        10,
    )
    .await;

    std::fs::write(&h.marker, "1").expect("write hang-discover marker");
    kill_pid(h.old_pid);

    // 等待 handle_crash 已插入 ctx2 并进入 discover_components（此时 hm.plugins 为 None）
    wait_for_file(&h.entered, Duration::from_secs(6)).await;
    h.wait_for_event_counts(plugin_id, 1, 1).await;
    // 摘除挂起标志，令随后的 reload 正常完成握手与发现
    let _ = std::fs::remove_file(&h.marker);

    tokio::time::timeout(
        Duration::from_secs(5),
        h.pm.reload(plugin_id, h.host.clone()),
    )
    .await
    .expect("reload 必须在 5s 内完成（不得挂起或碰撞）")
    .expect("reload 必须成功");

    h.wait_for_event_counts(plugin_id, 2, 1).await;

    let comp =
        h.cm.find_configurable("core.crash.probe")
            .expect("reload 后 ConfigManager 必须持有活跃组件");
    let probe = tokio::time::timeout(
        Duration::from_secs(5),
        comp.execute_config_action("probe_host_calls", &serde_json::json!({})),
    )
    .await
    .expect("reload 后 probe 超时")
    .expect("reload 后 probe RPC 应成功");
    assert_eq!(probe["logOk"], serde_json::json!(true));
    assert_eq!(probe["cachePutOk"], serde_json::json!(true));

    tokio::time::timeout(
        Duration::from_secs(5),
        h.pm.uninstall(plugin_id, h.host.clone()),
    )
    .await
    .expect("uninstall cleanup timeout")
    .expect("uninstall cleanup succeeds");
    h.wait_for_event_counts(plugin_id, 2, 2).await;
    assert!(h.cm.find_configurable("core.crash.probe").is_none());

    h.shutdown().await;
}

/// 真实子进程事务化 `plugin/init` 失败回滚测试：
/// `plugin/init` 返回错误时，必须立即关停子进程、清理 `restart_contexts`（绝不进入崩溃自动重启循环）、
/// 回滚 `HostApi` / `ConfigManager` / `SessionDispatcher` 路由、并将插件标为 `Error` 态记录诊断原因。
async fn transactional_init_failure_rolls_back_process_host_api_and_restart_context() {
    use hare_plugin_api::PluginRuntimeState;

    let root = tempfile::tempdir().expect("tempdir");
    let app_data = root.path().join("app-data");
    let plugin_dir = app_data.join("plugins").join("init-fail-probe");
    let bin_dir = plugin_dir.join("bin");
    std::fs::create_dir_all(&bin_dir).expect("create bin dir");

    std::fs::copy(fixture_bin(), bin_dir.join("fixture_plugin.exe"))
        .expect("copy test fixture exe");

    let pid_log = root.path().join("init_pids.log");
    let plugin_id = "com.example.init-fail-probe";
    let args_json = serde_json::to_string(&vec![
        "--component-id".to_string(),
        "core.crash.probe".to_string(),
        "--fail-init".to_string(),
        "--pid-log".to_string(),
        pid_log.to_string_lossy().to_string(),
    ])
    .expect("serialize args");

    let manifest = format!(
        r#"
[plugin]
id = "{plugin_id}"
name = "Init Fail Probe"
version = "1.0.0"
description = "transactional init failure rollback"
author = "hare"
mode = "inline"
triggerKeywords = ["ifail"]
supportedOs = ["windows", "linux", "macos"]
priority = 10

[runtime]
command = "./bin/fixture_plugin.exe"
args = {args_json}
startupTimeout = 10
autoRestart = true
maxRestart = 3

[components]
provides = ["plugin"]
"#
    );
    std::fs::write(plugin_dir.join("manifest.toml"), manifest).expect("write manifest");

    let config_dir = app_data.join("config");
    let cm = Arc::new(ConfigManager::new(config_dir));
    let host_api = build_real_host_api(root.path());
    let i18n = I18nManager::load(root.path().join("nonexistent-locales"));
    let (tx, mut rx) = create_plugin_event_bus(32);

    let sd = Arc::new(SessionDispatcher::new(Arc::new(PluginRegistry::new())));
    sd.set_config_reader(cm.clone());
    let mut cm_rx = cm.event_sender().subscribe();
    let sd_loop = sd.clone();
    let sd_task = hare_core::runtime::spawn(async move {
        loop {
            match cm_rx.recv().await {
                Ok(ev) => sd_loop.handle_config_event(&ev).await,
                Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
            }
        }
    });
    let cm_loop = cm.clone();
    let pm_bus_task = hare_core::runtime::spawn(async move {
        loop {
            match rx.recv().await {
                Ok(ev) => cm_loop.handle_plugin_event(&ev).await,
                Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
            }
        }
    });

    let pm = PluginManager::new();
    pm.set_plugin_event_tx(tx);
    pm.set_host_api(host_api.clone());
    pm.set_i18n_manager(i18n);
    pm.set_config_reader(cm.clone());
    pm.init_host_manager(&app_data, std::collections::HashSet::new());

    let host: Arc<dyn Host> = Arc::new(NoopHost::default());
    let reload_res = pm.reload(plugin_id, host).await;
    assert!(
        reload_res.is_err(),
        "plugin/init 失败时事务化加载必须返回 Err: {reload_res:?}"
    );

    let pid_text = std::fs::read_to_string(&pid_log).expect("pid log written");
    let spawned_pids: Vec<u32> = pid_text
        .lines()
        .filter_map(|l| l.trim().parse::<u32>().ok())
        .collect();
    assert_eq!(spawned_pids.len(), 1, "初次加载应拉起 1 次子进程");
    let pid = spawned_pids[0];

    // 给操作系统一点时间释放进程表项并跨越 1s 崩溃重启退避窗口，验证不进入崩溃自动重启循环
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert!(
        !is_pid_alive(pid),
        "init 失败回滚后子进程 {pid} 必须已关闭退出"
    );
    let pid_text_after = std::fs::read_to_string(&pid_log).expect("pid log readable");
    let spawned_after: Vec<u32> = pid_text_after
        .lines()
        .filter_map(|l| l.trim().parse::<u32>().ok())
        .collect();
    assert_eq!(
        spawned_after.len(),
        1,
        "init 失败清理 restart_contexts 后绝不得进入崩溃自动重启循环: {spawned_after:?}"
    );

    assert!(
        host_api.get_plugin_handle(plugin_id).is_none(),
        "HostApi 句柄必须被回滚注销"
    );
    assert!(
        cm.find_configurable("core.crash.probe").is_none(),
        "ConfigManager 注册必须回滚"
    );
    assert!(
        sd.plugin_registry().get(plugin_id).is_none() && !sd.is_plugin_enabled(plugin_id),
        "SessionDispatcher 不得开放路由"
    );

    let list = pm.list_plugins(&cm, &sd);
    let info = list
        .iter()
        .find(|p| p.plugin_id == plugin_id)
        .expect("插件列表必须保留失败条目");
    assert_eq!(info.state, PluginRuntimeState::Error);
    let diag = pm
        .last_error(plugin_id)
        .expect("必须记录 init 失败诊断原因");
    assert!(
        diag.contains("init"),
        "诊断原因应包含 init 失败信息: {diag}"
    );

    pm_bus_task.abort();
    sd_task.abort();
    let _ = pm_bus_task.await;
    let _ = sd_task.await;
}

/// 真实子进程 `set_third_party_enabled` 与部分/全部组件禁控集成测试：
/// 1. 仅禁用多组件插件中的 ActionExecutor 时，子进程保持运行并收到 `on_enabled_changed(false)`，执行器退出路由；
/// 2. 调用 `set_third_party_enabled(false)` 时，先发送 `on_enabled_changed(false)` 再停进程并持久化 `Disabled`；
/// 3. 调用 `set_third_party_enabled(true)` 时，按需重新拉起新进程并恢复 `Running` 态。
async fn set_third_party_enabled_stops_and_restarts_process_and_partial_disable_keeps_running() {
    use hare_core::core::config::store::ConfigStore;
    use hare_core::core::config::ConfigEvent;
    use hare_core::plugin_framework::{ConfirmRequest, SearchPipeline, SessionDispatcherError};
    use hare_plugin_api::config::ComponentType;
    use hare_plugin_api::services::IconRequest;
    use hare_plugin_api::PluginRuntimeState;
    use hare_plugin_api::{
        CachedCandidateData, ExecutionTarget, Query, QueryResponse, SearchCandidate,
    };

    let root = tempfile::tempdir().expect("tempdir");
    let app_data = root.path().join("app-data");
    let plugin_dir = app_data.join("plugins").join("multi-lifecycle");
    let bin_dir = plugin_dir.join("bin");
    std::fs::create_dir_all(&bin_dir).expect("create bin dir");

    std::fs::copy(fixture_bin(), bin_dir.join("fixture_plugin.exe"))
        .expect("copy test fixture exe");

    let pid_log = root.path().join("multi_pids.log");
    let enabled_log = root.path().join("enabled_events.log");
    let plugin_id = "com.example.multi-lifecycle";
    let args_json = serde_json::to_string(&vec![
        "--multi-component".to_string(),
        enabled_log.to_string_lossy().to_string(),
        "--pid-log".to_string(),
        pid_log.to_string_lossy().to_string(),
    ])
    .expect("serialize args");

    let manifest = format!(
        r#"
[plugin]
id = "{plugin_id}"
name = "Multi Lifecycle"
version = "1.0.0"
description = "partial & full disable probe"
author = "hare"
mode = "inline"
triggerKeywords = ["mlife"]
supportedOs = ["windows", "linux", "macos"]
priority = 10

[runtime]
command = "./bin/fixture_plugin.exe"
args = {args_json}
startupTimeout = 10
autoRestart = true
maxRestart = 3

[components]
provides = ["plugin", "action_executor"]
"#
    );
    std::fs::write(plugin_dir.join("manifest.toml"), manifest).expect("write manifest");

    let config_dir = app_data.join("config");
    let cm = Arc::new(ConfigManager::new(config_dir.clone()));
    cm.load_from_storage().await.unwrap();
    let host_api = build_real_host_api(root.path());
    let i18n = I18nManager::load(root.path().join("nonexistent-locales"));
    let (tx, mut rx) = create_plugin_event_bus(32);

    let pm = Arc::new(PluginManager::new());
    pm.set_plugin_event_tx(tx);
    pm.set_host_api(host_api.clone());
    pm.set_i18n_manager(i18n);
    pm.set_config_reader(cm.clone());
    pm.init_host_manager(&app_data, std::collections::HashSet::new());

    let sd = Arc::new(SessionDispatcher::new(Arc::new(PluginRegistry::new())));
    sd.set_config_reader(cm.clone());
    let host: Arc<dyn Host> = Arc::new(NoopHost::default());

    let mut cm_rx = cm.event_sender().subscribe();
    let sd_loop = sd.clone();
    let pm_loop = pm.clone();
    let host_loop = host.clone();
    let sd_task = hare_core::runtime::spawn(async move {
        loop {
            match cm_rx.recv().await {
                Ok(ev) => {
                    sd_loop.handle_config_event(&ev).await;
                    if let ConfigEvent::EnabledChanged {
                        component_id,
                        component_type,
                        enabled: false,
                    } = &ev
                    {
                        if *component_type != ComponentType::SearchEngine {
                            pm_loop
                                .stop_if_all_components_disabled(component_id, host_loop.clone())
                                .await;
                        }
                    }
                }
                Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
            }
        }
    });
    let cm_loop = cm.clone();
    let pm_bus_task = hare_core::runtime::spawn(async move {
        loop {
            match rx.recv().await {
                Ok(ev) => cm_loop.handle_plugin_event(&ev).await,
                Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
            }
        }
    });

    pm.load_all_third_party(host.clone()).await;
    assert_eq!(
        pm.last_error(plugin_id),
        None,
        "多组件插件加载不应产生错误诊断"
    );

    let pids_1: Vec<u32> = std::fs::read_to_string(&pid_log)
        .unwrap()
        .lines()
        .filter_map(|l| l.trim().parse::<u32>().ok())
        .collect();
    assert_eq!(pids_1.len(), 1);
    let pid_1 = pids_1[0];
    assert!(is_pid_alive(pid_1));

    // 1. 仅禁用 ActionExecutor 组件 → 进程必须保持运行，仅执行器组件收到 on_enabled_changed(false)
    cm.set_enabled("core.multi.exec", false).unwrap();
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            if let Ok(log) = std::fs::read_to_string(&enabled_log) {
                if log.contains("core.multi.exec=false") {
                    break;
                }
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .expect("应收到 core.multi.exec 的 on_enabled_changed(false)");

    assert!(
        is_pid_alive(pid_1),
        "仅禁用部分组件时子进程 {pid_1} 必须继续存活"
    );
    assert!(
        sd.is_plugin_enabled(plugin_id),
        "主 Plugin 组件仍应保持可路由"
    );
    // 确认执行器已从 get_actions 与 resolve 退出路由
    sd.set_search_pipeline(SearchPipeline::without_engine(Vec::new(), 10));
    let mut cache = CachedCandidateData::new();
    cache.add_candidate(SearchCandidate {
        id: 0,
        name: "demo.txt".into(),
        icon: IconRequest::Path(String::new()),
        target: ExecutionTarget::Path("C:\\tmp\\demo.txt".into()),
        keywords: vec!["demo.txt".into()],
        bias: 0.0,
        trigger_keywords: Vec::new(),
    });
    sd.set_cached_candidates(cache);
    let q = Query {
        id: "q-partial".into(),
        raw_query: "demo.txt".into(),
        search_term: "demo.txt".into(),
        confirm: false,
        is_paste: false,
    };
    let routed = sd.route_query_ui("q-partial", &q).await.unwrap();
    let QueryResponse::List { results } = &routed.response else {
        panic!("预期返回列表");
    };
    assert!(
        !results[0].actions.iter().any(|a| a.id == "multi_open"),
        "禁用的 ActionExecutor 动作不得出现在 get_actions 结果中"
    );
    let confirm_err = sd
        .route_confirm(
            "c-partial",
            ConfirmRequest::Candidate {
                candidate_id: results[0].id,
                action_id: "multi_open".into(),
                query_text: "demo.txt".into(),
                user_args: Vec::new(),
                generation: routed.generation,
                candidate_generation: 0,
            },
        )
        .await
        .unwrap_err();
    assert!(
        matches!(confirm_err, SessionDispatcherError::ExecutionError(ref m) if m.contains("Unsupported action")),
        "禁用的 ActionExecutor 必须不可路由执行: {confirm_err}"
    );
    let info_partial = pm
        .list_plugins(&cm, &sd)
        .into_iter()
        .find(|p| p.plugin_id == plugin_id)
        .unwrap();
    assert_eq!(info_partial.state, PluginRuntimeState::Running);
    assert!(info_partial.enabled);

    // 2. 全插件禁用 → 通知 on_enabled_changed(false) + 优雅关停进程 + Disabled 态
    pm.set_third_party_enabled(plugin_id, false, host.clone())
        .await
        .expect("set_third_party_enabled(false) 应成功");
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(!is_pid_alive(pid_1), "禁用后子进程 {pid_1} 必须已退出");
    let log_after_disable = std::fs::read_to_string(&enabled_log).unwrap_or_default();
    assert!(
        log_after_disable.contains("core.multi.plugin=false"),
        "停进程前必须发送 on_enabled_changed(false): {log_after_disable}"
    );

    let info_disabled = pm
        .list_plugins(&cm, &sd)
        .into_iter()
        .find(|p| p.plugin_id == plugin_id)
        .unwrap();
    assert_eq!(info_disabled.state, PluginRuntimeState::Disabled);
    assert!(!info_disabled.enabled);

    let persisted = ConfigStore::new(config_dir.clone()).load().unwrap();
    assert!(!persisted.plugins[plugin_id].enabled);

    // 3. 重新启用 → 按需拉起新进程并恢复 Running 态
    pm.set_third_party_enabled(plugin_id, true, host.clone())
        .await
        .expect("set_third_party_enabled(true) 应按需拉起插件");
    let pids_2: Vec<u32> = std::fs::read_to_string(&pid_log)
        .unwrap()
        .lines()
        .filter_map(|l| l.trim().parse::<u32>().ok())
        .collect();
    assert_eq!(pids_2.len(), 2, "重新启用应启动新进程: {pids_2:?}");
    let pid_2 = pids_2[1];
    assert_ne!(pid_1, pid_2);
    assert!(is_pid_alive(pid_2));

    let info_enabled = pm
        .list_plugins(&cm, &sd)
        .into_iter()
        .find(|p| p.plugin_id == plugin_id)
        .unwrap();
    assert_eq!(info_enabled.state, PluginRuntimeState::Running);
    assert!(info_enabled.enabled);

    pm.uninstall(plugin_id, host).await.unwrap();
    pm_bus_task.abort();
    sd_task.abort();
    let _ = pm_bus_task.await;
    let _ = sd_task.await;
}

/// 构造包含轻量 `fixture_plugin` 二进制的插件包目录，供覆盖升级、崩溃回滚与禁用重载用例复用。
///
/// 参数：`dir` - 目标插件目录；`plugin_id` - 插件 ID；`version` - 版本号；`extra_args` - 附加给夹具进程的命令行参数。
/// 返回：无（写入失败时 panic）。
fn build_fixture_plugin_dir(dir: &Path, plugin_id: &str, version: &str, extra_args: &[String]) {
    let bin_dir = dir.join("bin");
    std::fs::create_dir_all(&bin_dir).expect("create bin dir");
    std::fs::copy(fixture_bin(), bin_dir.join("fixture_plugin.exe")).expect("copy fixture exe");
    let mut full_args = vec!["--component-id".to_string(), "core.crash.probe".to_string()];
    full_args.extend(extra_args.iter().cloned());
    let args_json = serde_json::to_string(&full_args).expect("serialize args");
    let manifest = format!(
        r#"
[plugin]
id = "{plugin_id}"
name = "Rollback Probe"
version = "{version}"
description = "overwrite upgrade rollback test"
author = "hare"
mode = "inline"
triggerKeywords = ["rb"]
supportedOs = ["windows", "linux", "macos"]
priority = 10

[runtime]
command = "./bin/fixture_plugin.exe"
args = {args_json}
startupTimeout = 10
autoRestart = true
maxRestart = 3

[components]
provides = ["plugin"]
"#
    );
    std::fs::write(dir.join("manifest.toml"), manifest).expect("write manifest");
}

/// 无损覆盖升级回滚验收测试：
/// 已安装并运行中的 v1.0.0 插件（含用户持久化配置），使用会在 `plugin/init` 失败的 v2.0.0 包调用
/// `install(..., overwrite=true)` 时，必须返回 `Err`、删除失败新目录、从 `.backup-*` 恢复原目录、
/// 重新拉起 v1.0.0 至 `Running` 态，并完好保留已有用户配置。
async fn overwrite_upgrade_rolls_back_to_working_previous_version_on_init_failure() {
    use hare_core::core::config::store::ConfigStore;
    use hare_plugin_api::PluginRuntimeState;

    let root = tempfile::tempdir().expect("tempdir");
    let app_data = root.path().join("app-data");
    let config_dir = app_data.join("config");
    let pid_log = root.path().join("rollback_pids.log");
    let plugin_id = "com.example.rollback-probe";

    let v1_src = root.path().join("pkg-v1");
    build_fixture_plugin_dir(
        &v1_src,
        plugin_id,
        "1.0.0",
        &[
            "--with-settings".to_string(),
            "--pid-log".to_string(),
            pid_log.to_string_lossy().to_string(),
        ],
    );
    let v2_src = root.path().join("pkg-v2");
    build_fixture_plugin_dir(
        &v2_src,
        plugin_id,
        "2.0.0",
        &[
            "--with-settings".to_string(),
            "--fail-init".to_string(),
            "--pid-log".to_string(),
            pid_log.to_string_lossy().to_string(),
        ],
    );

    let cm = Arc::new(ConfigManager::new(config_dir.clone()));
    let host_api = build_real_host_api(root.path());
    let i18n = I18nManager::load(root.path().join("nonexistent-locales"));
    let (tx, mut rx) = create_plugin_event_bus(32);

    let sd = Arc::new(SessionDispatcher::new(Arc::new(PluginRegistry::new())));
    sd.set_config_reader(cm.clone());
    let mut cm_rx = cm.event_sender().subscribe();
    let sd_loop = sd.clone();
    let sd_task = hare_core::runtime::spawn(async move {
        loop {
            match cm_rx.recv().await {
                Ok(ev) => sd_loop.handle_config_event(&ev).await,
                Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
            }
        }
    });
    let cm_loop = cm.clone();
    let pm_bus_task = hare_core::runtime::spawn(async move {
        loop {
            match rx.recv().await {
                Ok(ev) => cm_loop.handle_plugin_event(&ev).await,
                Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
            }
        }
    });

    let pm = PluginManager::new();
    pm.set_plugin_event_tx(tx);
    pm.set_host_api(host_api.clone());
    pm.set_i18n_manager(i18n);
    pm.set_config_reader(cm.clone());
    pm.init_host_manager(&app_data, std::collections::HashSet::new());

    let host: Arc<dyn Host> = Arc::new(NoopHost::default());

    // 1. 安装并运行 v1.0.0
    let v1_info = pm
        .install(&v1_src, false, host.clone())
        .await
        .expect("v1.0.0 安装应成功");
    assert_eq!(v1_info.version, "1.0.0");
    assert_eq!(v1_info.state, PluginRuntimeState::Running);

    // 写入用户自定义配置（覆盖升级失败回滚后必须保留）
    let user_settings = serde_json::json!({ "apiKey": "keep-my-v1-secret" });
    cm.apply_settings("core.crash.probe", user_settings.clone())
        .await
        .expect("保存 v1 用户配置应成功");

    // 1.5 验证 inspect_package 正确识别已安装版本（供设置页切换为覆盖升级模式）
    let inspected_v2 = pm.inspect_package(&v2_src).expect("v2.0.0 预检应成功");
    assert_eq!(inspected_v2.manifest.plugin.version, "2.0.0");
    assert_eq!(
        inspected_v2.installed_version.as_deref(),
        Some("1.0.0"),
        "inspect_package 必须返回当前已安装的旧版本号"
    );

    // 2. 用会触发 plugin/init 失败的 v2.0.0 执行覆盖升级
    let upgrade_res = pm.install(&v2_src, true, host.clone()).await;
    assert!(
        upgrade_res.is_err(),
        "v2.0.0 init 失败时覆盖升级必须返回 Err: {upgrade_res:?}"
    );

    // 3. 验证已从 .backup-* 回滚到 v1.0.0，且重新运行并保留用户配置
    let plugins_dir = app_data.join("plugins");
    assert!(
        plugins_dir.join(plugin_id).join("manifest.toml").is_file(),
        "回滚后磁盘上 v1.0.0 插件目录必须完好存在"
    );
    let residual_transient: Vec<String> = std::fs::read_dir(&plugins_dir)
        .unwrap()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().to_string())
        .filter(|name| name.starts_with(".staging-") || name.starts_with(".backup-"))
        .collect();
    assert!(
        residual_transient.is_empty(),
        "回滚完成后不得残留 .staging-* 或 .backup-* 目录: {residual_transient:?}"
    );

    let installed_manifest = pm
        .get_manifest(plugin_id)
        .expect("回滚后旧版 v1.0.0 目录与清单必须存在");
    assert_eq!(
        installed_manifest.plugin.version, "1.0.0",
        "回滚后磁盘版本必须恢复为 1.0.0"
    );

    let list = pm.list_plugins(&cm, &sd);
    let restored = list
        .iter()
        .find(|p| p.plugin_id == plugin_id)
        .expect("回滚后插件必须仍在列表中");
    assert_eq!(
        restored.state,
        PluginRuntimeState::Running,
        "回滚后旧版 v1.0.0 必须已重新拉起并处于 Running 态"
    );
    assert_eq!(restored.version, "1.0.0");

    let disk = ConfigStore::new(config_dir).load().expect("load config");
    assert_eq!(
        disk.components.get("core.crash.probe").map(|c| &c.settings),
        Some(&user_settings),
        "覆盖升级失败回滚后必须完整保留用户配置"
    );

    let pid_text = std::fs::read_to_string(&pid_log).expect("pid log readable");
    let pids: Vec<u32> = pid_text
        .lines()
        .filter_map(|l| l.trim().parse::<u32>().ok())
        .collect();
    assert!(
        pids.len() >= 3,
        "应至少经历 v1 启动 → v2 失败 → v1 回滚重启 3 次进程拉起: {pids:?}"
    );
    let restored_pid = *pids.last().unwrap();
    assert!(
        is_pid_alive(restored_pid),
        "回滚重启后的 v1.0.0 进程 {restored_pid} 必须存活"
    );

    pm.uninstall(plugin_id, host).await.unwrap();
    pm_bus_task.abort();
    sd_task.abort();
    let _ = pm_bus_task.await;
    let _ = sd_task.await;
}

/// 记录 `emit_plugin_state_changed` 事件序列的测试宿主，供验证崩溃重启回滚与禁用重载状态广播。
struct RecordingStateHost {
    inner: NoopHost,
    states: parking_lot::Mutex<Vec<(String, hare_plugin_api::PluginRuntimeState, bool)>>,
}

impl RecordingStateHost {
    fn new() -> Self {
        Self {
            inner: NoopHost::default(),
            states: parking_lot::Mutex::new(Vec::new()),
        }
    }

    fn snapshot(&self) -> Vec<(String, hare_plugin_api::PluginRuntimeState, bool)> {
        self.states.lock().clone()
    }

    fn clear(&self) {
        self.states.lock().clear();
    }
}

impl Host for RecordingStateHost {
    fn hide_main_window(&self) {
        self.inner.hide_main_window();
    }
    fn show_main_window(&self) {
        self.inner.show_main_window();
    }
    fn is_main_window_visible(&self) -> bool {
        self.inner.is_main_window_visible()
    }
    fn set_main_window_position(&self, x: i32, y: i32) {
        self.inner.set_main_window_position(x, y);
    }
    fn main_window_position(&self) -> Option<(i32, i32)> {
        self.inner.main_window_position()
    }
    fn monitor_info(&self) -> Vec<hare_plugin_api::services::window::MonitorInfo> {
        self.inner.monitor_info()
    }
    fn show_settings_window(&self) {
        self.inner.show_settings_window();
    }
    fn show_settings_about(&self) {
        self.inner.show_settings_about();
    }
    fn hide_settings_window(&self) {
        self.inner.hide_settings_window();
    }
    fn set_settings_window_title(&self, title: &str) {
        self.inner.set_settings_window_title(title);
    }
    fn notify(&self, title: &str, body: &str) {
        self.inner.notify(title, body);
    }
    fn exit(&self) {
        self.inner.exit();
    }
    fn emit_session_state(&self, event: hare_core::core::session_state::SessionStateEvent) {
        self.inner.emit_session_state(event);
    }
    fn emit_candidates_ready(&self) {
        self.inner.emit_candidates_ready();
    }
    fn emit_config_changed(&self, config_component_id: &str, component_type: &str) {
        self.inner
            .emit_config_changed(config_component_id, component_type);
    }
    fn emit_inspector_state_updated(&self) {
        self.inner.emit_inspector_state_updated();
    }
    fn emit_icon_updated(
        &self,
        candidate_generation: u64,
        id: hare_plugin_api::CandidateId,
        icon: &str,
    ) {
        self.inner.emit_icon_updated(candidate_generation, id, icon);
    }
    fn emit_plugin_installed(&self, plugin_id: &str, name: &str, version: &str) {
        self.inner.emit_plugin_installed(plugin_id, name, version);
    }
    fn emit_plugin_uninstalled(&self, plugin_id: &str) {
        self.inner.emit_plugin_uninstalled(plugin_id);
    }
    fn emit_plugin_state_changed(
        &self,
        plugin_id: &str,
        state: hare_plugin_api::PluginRuntimeState,
        enabled: bool,
    ) {
        self.states
            .lock()
            .push((plugin_id.to_string(), state, enabled));
    }
    fn emit_update_state_changed(&self) {
        self.inner.emit_update_state_changed();
    }
    fn tray_set_visible(&self, visible: bool) {
        self.inner.tray_set_visible(visible);
    }
    fn tray_update_language(&self) {
        self.inner.tray_update_language();
    }
    fn tray_set_game_mode(&self, checked: bool) {
        self.inner.tray_set_game_mode(checked);
    }
    fn tray_set_update_available(&self, version: Option<&str>) {
        self.inner.tray_set_update_available(version);
    }
}

/// 崩溃重启后 `plugin/init` 失败的事务化回滚端到端验证：
/// 初次加载成功 → 武装 `--fail-init-on-marker` 后强杀进程触发崩溃自动重启 →
/// 重启进程在 `SessionDispatcher` 阶段 `plugin/init` 失败 →
/// 必须回滚新子进程、清除 `restart_contexts`（不进入重启循环）、清理 `CM`/`SD`/`HostApi`、
/// 记录 `last_error`、列表呈现 `Error`，且崩溃后仅发出 `Crashed` → `Error`（绝不提前发出 `Running`）。
async fn crash_restart_init_failure_rolls_back_and_emits_error_without_running() {
    use hare_plugin_api::PluginRuntimeState;

    let root = tempfile::tempdir().expect("tempdir");
    let app_data = root.path().join("app-data");
    let plugin_dir = app_data.join("plugins").join("crash-init-fail");
    let pid_log = root.path().join("crash_init_fail_pids.log");
    let fail_marker = root.path().join("fail-init.marker");
    let plugin_id = "com.example.crash-init-fail";

    build_fixture_plugin_dir(
        &plugin_dir,
        plugin_id,
        "1.0.0",
        &[
            "--fail-init-on-marker".to_string(),
            fail_marker.to_string_lossy().to_string(),
            "--pid-log".to_string(),
            pid_log.to_string_lossy().to_string(),
        ],
    );

    let config_dir = app_data.join("config");
    let cm = Arc::new(ConfigManager::new(config_dir));
    let host_api = build_real_host_api(root.path());
    let i18n = I18nManager::load(root.path().join("nonexistent-locales"));
    let (tx, mut rx) = create_plugin_event_bus(32);

    let sd = Arc::new(SessionDispatcher::new(Arc::new(PluginRegistry::new())));
    sd.set_config_reader(cm.clone());
    let mut cm_rx = cm.event_sender().subscribe();
    let sd_loop = sd.clone();
    let sd_task = hare_core::runtime::spawn(async move {
        loop {
            match cm_rx.recv().await {
                Ok(ev) => sd_loop.handle_config_event(&ev).await,
                Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
            }
        }
    });
    let cm_loop = cm.clone();
    let pm_bus_task = hare_core::runtime::spawn(async move {
        loop {
            match rx.recv().await {
                Ok(ev) => cm_loop.handle_plugin_event(&ev).await,
                Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
            }
        }
    });

    let pm = PluginManager::new();
    pm.set_plugin_event_tx(tx);
    pm.set_host_api(host_api.clone());
    pm.set_i18n_manager(i18n);
    pm.set_config_reader(cm.clone());
    pm.init_host_manager(&app_data, std::collections::HashSet::new());

    let state_host = Arc::new(RecordingStateHost::new());
    let host: Arc<dyn Host> = state_host.clone();
    pm.load_all_third_party(host.clone()).await;

    let pids_initial: Vec<u32> = std::fs::read_to_string(&pid_log)
        .expect("initial pid log")
        .lines()
        .filter_map(|l| l.trim().parse::<u32>().ok())
        .collect();
    assert_eq!(pids_initial.len(), 1);
    let old_pid = pids_initial[0];
    assert!(is_pid_alive(old_pid));
    assert!(cm.find_configurable("core.crash.probe").is_some());
    assert!(sd.plugin_registry().get(plugin_id).is_some());

    // 清空初始加载状态记录，武装 init 失败标记后强杀进程触发崩溃重启
    state_host.clear();
    std::fs::write(&fail_marker, "1").expect("write fail-init marker");
    kill_pid(old_pid);

    // 等待崩溃重启回滚并发出 Error 状态事件
    tokio::time::timeout(Duration::from_secs(12), async {
        loop {
            let states = state_host.snapshot();
            if states
                .iter()
                .any(|(id, st, _)| id == plugin_id && *st == PluginRuntimeState::Error)
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("崩溃重启 init 失败后应在超时内回滚并发出 Error 状态事件");

    // 跨越下一次退避窗口（2s），确认已清除 restart_contexts 且不再循环拉起新进程
    tokio::time::sleep(Duration::from_millis(2300)).await;
    let pids_after: Vec<u32> = std::fs::read_to_string(&pid_log)
        .expect("pid log after rollback")
        .lines()
        .filter_map(|l| l.trim().parse::<u32>().ok())
        .collect();
    assert_eq!(
        pids_after.len(),
        2,
        "应仅拉起初次 + 1 次重启，init 失败回滚后绝不得循环重启: {pids_after:?}"
    );
    assert!(
        !is_pid_alive(pids_after[1]),
        "重启后 init 失败的子进程 {} 必须已关停退出",
        pids_after[1]
    );

    let states = state_host.snapshot();
    assert!(
        !states
            .iter()
            .any(|(id, st, _)| id == plugin_id && *st == PluginRuntimeState::Running),
        "崩溃重启 init 失败路径绝不得发出 Running 状态事件: {states:?}"
    );
    assert_eq!(
        states,
        vec![
            (plugin_id.to_string(), PluginRuntimeState::Crashed, false),
            (plugin_id.to_string(), PluginRuntimeState::Error, false),
        ],
        "崩溃重启 init 失败应严格按 Crashed -> Error 广播状态"
    );

    assert!(
        host_api.get_plugin_handle(plugin_id).is_none(),
        "回滚后 HostApi 句柄必须已注销"
    );
    assert!(
        cm.find_configurable("core.crash.probe").is_none(),
        "回滚后 ConfigManager 不得残留组件"
    );
    assert!(
        sd.plugin_registry().get(plugin_id).is_none() && !sd.is_plugin_enabled(plugin_id),
        "回滚后 SessionDispatcher 不得开放路由"
    );
    let info = pm
        .list_plugins(&cm, &sd)
        .into_iter()
        .find(|p| p.plugin_id == plugin_id)
        .expect("列表应保留失败插件条目");
    assert_eq!(info.state, PluginRuntimeState::Error);
    let diag = pm
        .last_error(plugin_id)
        .expect("必须记录 init 失败诊断原因");
    assert!(diag.contains("init"), "诊断原因应包含 init: {diag}");

    pm_bus_task.abort();
    sd_task.abort();
    let _ = pm_bus_task.await;
    let _ = sd_task.await;
}

/// 禁用态插件调用 `PluginManager::reload` 成功时的持久化一致性端到端验证：
/// 禁用插件（且所有组件处于禁用态）→ 调用 `reload` →
/// 必须成功拉起进程、更新 `plugins[id].enabled = true`（内存与磁盘）、恢复被禁用组件，
/// 且仅在恢复完成后发出权威 `(Running, true)` 状态事件（不产生运行态与持久化态漂移）。
async fn reload_disabled_plugin_persists_enabled_and_restores_components() {
    use hare_core::core::config::store::ConfigStore;
    use hare_plugin_api::PluginRuntimeState;

    let root = tempfile::tempdir().expect("tempdir");
    let app_data = root.path().join("app-data");
    let config_dir = app_data.join("config");
    let plugin_dir = app_data.join("plugins").join("reload-disabled-e2e");
    let pid_log = root.path().join("reload_disabled_pids.log");
    let plugin_id = "com.example.reload-disabled-e2e";

    build_fixture_plugin_dir(
        &plugin_dir,
        plugin_id,
        "1.0.0",
        &[
            "--pid-log".to_string(),
            pid_log.to_string_lossy().to_string(),
        ],
    );

    let cm = Arc::new(ConfigManager::new(config_dir.clone()));
    cm.load_from_storage().await.unwrap();
    let host_api = build_real_host_api(root.path());
    let i18n = I18nManager::load(root.path().join("nonexistent-locales"));
    let (tx, mut rx) = create_plugin_event_bus(32);

    let sd = Arc::new(SessionDispatcher::new(Arc::new(PluginRegistry::new())));
    sd.set_config_reader(cm.clone());
    let mut cm_rx = cm.event_sender().subscribe();
    let sd_loop = sd.clone();
    let sd_task = hare_core::runtime::spawn(async move {
        loop {
            match cm_rx.recv().await {
                Ok(ev) => sd_loop.handle_config_event(&ev).await,
                Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
            }
        }
    });
    let cm_loop = cm.clone();
    let pm_bus_task = hare_core::runtime::spawn(async move {
        loop {
            match rx.recv().await {
                Ok(ev) => cm_loop.handle_plugin_event(&ev).await,
                Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
            }
        }
    });

    let pm = PluginManager::new();
    pm.set_plugin_event_tx(tx);
    pm.set_host_api(host_api);
    pm.set_i18n_manager(i18n);
    pm.set_config_reader(cm.clone());
    pm.init_host_manager(&app_data, std::collections::HashSet::new());

    let state_host = Arc::new(RecordingStateHost::new());
    let host: Arc<dyn Host> = state_host.clone();
    pm.load_all_third_party(host.clone()).await;

    // 模拟全部组件被禁用后整包停用进入 Disabled 态
    cm.set_enabled("core.crash.probe", false)
        .expect("disable component");
    pm.set_third_party_enabled(plugin_id, false, host.clone())
        .await
        .expect("disable plugin");
    assert!(!cm.is_plugin_persisted_enabled(plugin_id));
    let info_disabled = pm
        .list_plugins(&cm, &sd)
        .into_iter()
        .find(|p| p.plugin_id == plugin_id)
        .unwrap();
    assert_eq!(info_disabled.state, PluginRuntimeState::Disabled);

    state_host.clear();
    pm.reload(plugin_id, host.clone())
        .await
        .expect("reload on Disabled plugin should succeed");

    assert!(
        cm.is_plugin_persisted_enabled(plugin_id),
        "禁用态插件 reload 成功后内存持久化启用态必须更新为 true"
    );
    let disk = ConfigStore::new(config_dir).load().expect("load config");
    assert!(
        disk.plugins[plugin_id].enabled,
        "禁用态插件 reload 成功后磁盘 plugins[id].enabled 必须更新为 true"
    );
    assert!(
        cm.is_enabled("core.crash.probe"),
        "此前全部禁用的非冲突组件应在 reload 成功后恢复启用"
    );
    let info_after = pm
        .list_plugins(&cm, &sd)
        .into_iter()
        .find(|p| p.plugin_id == plugin_id)
        .unwrap();
    assert_eq!(info_after.state, PluginRuntimeState::Running);
    assert!(info_after.enabled);
    assert_eq!(
        state_host.snapshot(),
        vec![(plugin_id.to_string(), PluginRuntimeState::Running, true)],
        "reload 禁用插件成功后应仅广播权威 (Running, true) 事件"
    );

    pm.uninstall(plugin_id, host).await.unwrap();
    pm_bus_task.abort();
    sd_task.abort();
    let _ = pm_bus_task.await;
    let _ = sd_task.await;
}
