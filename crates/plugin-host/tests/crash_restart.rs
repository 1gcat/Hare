//! 崩溃自动重启链路的端到端集成测试。
//!
//! 使用真实 fixture 插件二进制（`tests/fixtures/crash-restart-plugin/src/main.rs`，
//! 在 `Cargo.toml` 中声明为 `[[example]]` 并在测试期按需编译）走完整链路：
//! load（spawn + 握手 + discover）→ 测试用强杀进程模拟崩溃 → watchdog 检测
//! → crash_loop → handle_crash（崩溃即解注册）→ 复用 load 重启。
//!
//! 覆盖场景：
//! 1. 崩溃 → 自动重启成功，组件重新注册（on_crash/on_restart 各触发一次）
//! 2. max_restart 超限 → 放弃重启，登记清空且不再有重注册
//! 3. 组件 id 冲突 → load 被预检拒绝（ComponentIdCollision）
//! 4. unload → 进程真正退出、插件目录可删除（回归 stdin 不关闭导致的进程残留）

use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use tokio::time::sleep;

use hare_plugin_api::config::Configurable;
use hare_plugin_api::{PluginKind, PluginMode};
use hare_plugin_host::host_dispatch::HostCallHandler;
use hare_plugin_host::manager::{
    BeforeRestartCallback, CrashCallback, PluginHostManager, PluginLoadError, PluginRegistration,
    RestartCallback,
};
use hare_plugin_protocol::codes::METHOD_NOT_FOUND;
use hare_plugin_protocol::error::JsonRpcError;

/// 获取（必要时按需编译）`fixture_plugin` 示例可执行文件路径，并在测试进程生命周期内缓存。
fn fixture_bin() -> &'static PathBuf {
    static BIN_PATH: OnceLock<PathBuf> = OnceLock::new();
    BIN_PATH.get_or_init(|| {
        let current_exe = std::env::current_exe().expect("resolve current_exe");
        let is_release = current_exe
            .parent()
            .and_then(|deps| deps.parent())
            .and_then(|profile| profile.file_name())
            .and_then(|name| name.to_str())
            .is_some_and(|name| name == "release");

        let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
        let mut cmd = std::process::Command::new(cargo);
        cmd.arg("build")
            .arg("--manifest-path")
            .arg(manifest_dir.join("Cargo.toml"))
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
/// fixture 插件声明的组件 id（与 fixture_plugin.rs 保持一致）。
const FIXTURE_COMPONENT_ID: &str = "fixture.hello";

/// 测试用 HostCallHandler stub：fixture 不发起 host/* 调用，恒返回 method not found。
struct StubHandler;

#[async_trait::async_trait]
impl HostCallHandler for StubHandler {
    async fn handle_host_call(
        &self,
        _method: &str,
        _params: Option<Box<hare_plugin_protocol::RawValue>>,
    ) -> Result<Option<Box<hare_plugin_protocol::RawValue>>, JsonRpcError> {
        Err(JsonRpcError::new(METHOD_NOT_FOUND, "stub"))
    }
}

/// 从 fixtures 目录组装完整插件布局到临时目录，返回插件目录路径。
///
/// `tests/fixtures/crash-restart-plugin/` 是仓库内的完整插件清单
/// （manifest.toml + bin/ 布局）；运行时只补充编译产物二进制
/// （exe 无法静态入库），并按测试场景改写 plugin.id 与 runtime.maxRestart。
fn prepare_plugin_dir(test_name: &str, plugin_id: &str, max_restart: u32) -> PathBuf {
    let fixture_src =
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/crash-restart-plugin");
    let plugin_dir = std::env::temp_dir()
        .join(format!(
            "hare-crash-test-{}-{}",
            std::process::id(),
            test_name
        ))
        .join("plugin");
    let bin_dir = plugin_dir.join("bin");
    std::fs::create_dir_all(&bin_dir).expect("create bin dir");

    // 复制 manifest 并放入编译产物（与 manifest 的 command 路径对应）
    std::fs::copy(
        fixture_src.join("manifest.toml"),
        plugin_dir.join("manifest.toml"),
    )
    .expect("copy manifest");
    std::fs::copy(fixture_bin(), bin_dir.join("fixture_plugin.exe")).expect("copy fixture binary");

    // 按测试场景改写 manifest：插件 id 与重启上限（仅这两行，字段唯一）
    let manifest_path = plugin_dir.join("manifest.toml");
    let manifest = std::fs::read_to_string(&manifest_path).expect("read manifest");
    let manifest = manifest.replace(
        "id = \"com.example.crash-restart-fixture\"",
        &format!("id = \"{}\"", plugin_id),
    );
    let manifest = manifest.replace("maxRestart = 3", &format!("maxRestart = {}", max_restart));
    std::fs::write(&manifest_path, manifest).expect("rewrite manifest");
    plugin_dir
}

/// 加载一个测试插件，返回 (管理器, 崩溃计数, 重启计数)。
async fn setup_loaded_plugin(
    test_name: &str,
    plugin_id: &str,
    max_restart: u32,
) -> (Arc<PluginHostManager>, Arc<AtomicU32>, Arc<AtomicU32>) {
    let root = std::env::temp_dir().join(format!(
        "hare-crash-test-{}-{}",
        std::process::id(),
        test_name
    ));
    let plugin_dir = prepare_plugin_dir(test_name, plugin_id, max_restart);
    let mgr = PluginHostManager::new(root.join("plugins"), root.join("data"), root.join("logs"));

    let crashed = Arc::new(AtomicU32::new(0));
    let restarted = Arc::new(AtomicU32::new(0));
    let on_crash: CrashCallback = {
        let c = Arc::clone(&crashed);
        Arc::new(move |_prev: PluginRegistration| {
            c.fetch_add(1, Ordering::SeqCst);
        })
    };
    let on_restart: RestartCallback = {
        let r = Arc::clone(&restarted);
        Arc::new(move |_new: PluginRegistration| {
            let r = Arc::clone(&r);
            Box::pin(async move {
                r.fetch_add(1, Ordering::SeqCst);
                Ok(())
            })
        })
    };

    let before_restart: BeforeRestartCallback = Arc::new(|_| {});

    let reg = mgr
        .load(
            &plugin_dir,
            Arc::new(StubHandler),
            on_restart,
            on_crash,
            before_restart,
            0,
            "zh-CN",
        )
        .await
        .expect("initial load succeeds");
    assert_eq!(reg.components.len(), 1, "fixture 声明一个组件");
    assert_eq!(reg.components[0].component_id(), FIXTURE_COMPONENT_ID);
    // 插件级元数据全部取自清单
    assert_eq!(reg.metadata.id, plugin_id);
    assert_eq!(reg.metadata.name, "Crash Restart Fixture");
    assert_eq!(reg.metadata.version, "1.0.0");
    assert_eq!(reg.metadata.priority, 100);
    assert_eq!(reg.metadata.mode, PluginMode::Inline);
    assert_eq!(reg.metadata.kind, PluginKind::ThirdParty);
    assert_eq!(
        reg.metadata.supported_os,
        vec!["windows".to_string(), "linux".to_string()]
    );
    (mgr, crashed, restarted)
}

/// 取插件当前进程的 PID。
fn plugin_pid(mgr: &PluginHostManager, plugin_id: &str) -> u32 {
    mgr.processes
        .get(plugin_id)
        .and_then(|p| p.pid)
        .expect("plugin process registered")
}

/// 强制终止插件进程，模拟崩溃（Windows：taskkill；Unix：kill -9）。
fn kill_plugin(pid: u32) {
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

/// 轮询等待条件成立（崩溃处理是异步链路，需要等待 watchdog/restart 完成）。
async fn wait_until(mut cond: impl FnMut() -> bool, timeout: Duration) {
    tokio::time::timeout(timeout, async {
        loop {
            if cond() {
                return;
            }
            sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("condition not met within timeout");
}

/// 场景 1：崩溃 → 自动重启成功，组件重新注册。
#[tokio::test]
async fn crash_triggers_restart_and_reregisters() {
    let plugin_id = "com.example.crash-test";
    let (mgr, crashed, restarted) = setup_loaded_plugin("restart-ok", plugin_id, 3).await;

    // 第一次崩溃 → 重启成功（新进程 pid 变化）
    let old_pid = plugin_pid(&mgr, plugin_id);
    kill_plugin(old_pid);
    wait_until(
        || {
            mgr.processes
                .get(plugin_id)
                .map(|p| p.pid != Some(old_pid))
                .unwrap_or(false)
        },
        Duration::from_secs(15),
    )
    .await;
    // 计数器由重启回调递增，可能略晚于进程表更新
    wait_until(
        || restarted.load(Ordering::SeqCst) >= 1,
        Duration::from_secs(15),
    )
    .await;
    assert_eq!(crashed.load(Ordering::SeqCst), 1, "崩溃即解注册触发一次");
    assert_eq!(restarted.load(Ordering::SeqCst), 1, "重启成功重注册一次");
    assert!(mgr.plugins.get(plugin_id).is_some(), "重启后组件重新登记");

    // 第二次崩溃 → 再次重启（验证链路可重复）
    let new_pid = plugin_pid(&mgr, plugin_id);
    kill_plugin(new_pid);
    wait_until(
        || {
            mgr.processes
                .get(plugin_id)
                .map(|p| p.pid != Some(new_pid))
                .unwrap_or(false)
        },
        Duration::from_secs(15),
    )
    .await;
    wait_until(
        || restarted.load(Ordering::SeqCst) >= 2,
        Duration::from_secs(15),
    )
    .await;
    assert_eq!(crashed.load(Ordering::SeqCst), 2);
    assert_eq!(restarted.load(Ordering::SeqCst), 2);

    // 清理：优雅卸载（关闭进程）
    mgr.unload(plugin_id).await.expect("unload succeeds");
}

/// 场景 2：max_restart 超限 → 放弃重启，登记清空、不再重注册。
#[tokio::test]
async fn crash_exhausts_max_restart_and_abandons() {
    let plugin_id = "com.example.crash-test";
    // maxRestart = 1：第一次崩溃重启成功，第二次放弃
    let (mgr, crashed, restarted) = setup_loaded_plugin("restart-limit", plugin_id, 1).await;

    let old_pid = plugin_pid(&mgr, plugin_id);
    kill_plugin(old_pid);
    wait_until(
        || {
            mgr.processes
                .get(plugin_id)
                .map(|p| p.pid != Some(old_pid))
                .unwrap_or(false)
        },
        Duration::from_secs(15),
    )
    .await;
    wait_until(
        || restarted.load(Ordering::SeqCst) >= 1,
        Duration::from_secs(15),
    )
    .await;
    assert_eq!(restarted.load(Ordering::SeqCst), 1, "第一次崩溃重启成功");

    // 第二次崩溃 → 超出 max_restart，放弃重启：登记清空且不再恢复
    let new_pid = plugin_pid(&mgr, plugin_id);
    kill_plugin(new_pid);
    wait_until(
        || mgr.plugins.get(plugin_id).is_none(),
        Duration::from_secs(15),
    )
    .await;
    wait_until(
        || crashed.load(Ordering::SeqCst) >= 2,
        Duration::from_secs(15),
    )
    .await;
    assert_eq!(crashed.load(Ordering::SeqCst), 2, "两次崩溃均解注册");
    assert_eq!(restarted.load(Ordering::SeqCst), 1, "超限后不再重启");
    assert!(mgr.processes.get(plugin_id).is_none(), "进程登记已清空");
}

/// 场景 3：组件 id 冲突 → 第二个插件 load 被预检拒绝（ComponentIdCollision）。
#[tokio::test]
async fn colliding_component_id_rejected_on_load() {
    let plugin_id_a = "com.example.crash-a";
    let plugin_id_b = "com.example.crash-b";
    let (mgr, _, _) = setup_loaded_plugin("collision-a", plugin_id_a, 3).await;

    // 插件 B 使用同一 fixture 插件（manifest id 被改写为 B）→ 声明相同组件 id fixture.hello
    let plugin_dir_b = prepare_plugin_dir("collision-b", plugin_id_b, 3);
    let crashed_b = Arc::new(AtomicU32::new(0));
    let restarted_b = Arc::new(AtomicU32::new(0));
    let on_crash_b: CrashCallback = {
        let c = Arc::clone(&crashed_b);
        Arc::new(move |_prev: PluginRegistration| {
            c.fetch_add(1, Ordering::SeqCst);
        })
    };
    let on_restart_b: RestartCallback = {
        let r = Arc::clone(&restarted_b);
        Arc::new(move |_new: PluginRegistration| {
            let r = Arc::clone(&r);
            Box::pin(async move {
                r.fetch_add(1, Ordering::SeqCst);
                Ok(())
            })
        })
    };

    let before_restart_b: BeforeRestartCallback = Arc::new(|_| {});
    let err = mgr
        .load(
            &plugin_dir_b,
            Arc::new(StubHandler),
            on_restart_b,
            on_crash_b,
            before_restart_b,
            0,
            "zh-CN",
        )
        .await
        .expect_err("冲突插件加载必须被拒绝");
    assert!(
        matches!(err, PluginLoadError::ComponentIdCollision { .. }),
        "应为 ComponentIdCollision，实际: {:?}",
        err
    );
    // 冲突插件进程已被 teardown，不留登记
    assert!(mgr.plugins.get(plugin_id_b).is_none());
    assert!(mgr.processes.get(plugin_id_b).is_none());
    // 原插件不受影响
    assert!(mgr.plugins.get(plugin_id_a).is_some());

    mgr.unload(plugin_id_a).await.expect("unload succeeds");
}

/// 查询 PID 是否存活（Windows：tasklist；Unix：kill -0）。
fn process_alive(pid: u32) -> bool {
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

/// 场景 4：unload 必须真正终止插件进程，且插件目录可删除。
/// 回归：shutdown 不关闭 stdin 时进程残留（宿主 client Arc 被 host-call 任务
/// 循环持有 → stdin 永不关闭 → SDK 读任务无 EOF），remove_dir_all 因 exe 镜像
/// 被运行中进程锁定而报"拒绝访问"（os error 5）。
#[tokio::test]
async fn unload_terminates_plugin_process() {
    let plugin_id = "com.example.unload-test";
    let (mgr, _crashed, _restarted) = setup_loaded_plugin("unload-terminates", plugin_id, 3).await;

    let pid = plugin_pid(&mgr, plugin_id);
    assert!(process_alive(pid), "加载后插件进程应存活");

    mgr.unload(plugin_id).await.expect("unload succeeds");

    // 进程必须真正退出（修复前 stdin 永不关闭，进程残留）
    wait_until(|| !process_alive(pid), Duration::from_secs(10)).await;
    assert!(!process_alive(pid), "unload 后插件进程必须退出");

    // 进程退出后 exe 锁释放，插件目录应可完整删除（复现卸载失败的症状）
    let plugin_dir = std::env::temp_dir()
        .join(format!(
            "hare-crash-test-{}-unload-terminates",
            std::process::id()
        ))
        .join("plugin");
    std::fs::remove_dir_all(&plugin_dir).expect("进程退出后插件目录应可删除");
}

/// 跟踪 detach_event_sink 调用次数的测试处理器。
struct TrackingHandler {
    detach_calls: Arc<AtomicU32>,
}

#[async_trait::async_trait]
impl HostCallHandler for TrackingHandler {
    async fn handle_host_call(
        &self,
        _method: &str,
        _params: Option<Box<hare_plugin_protocol::RawValue>>,
    ) -> Result<Option<Box<hare_plugin_protocol::RawValue>>, JsonRpcError> {
        Err(JsonRpcError::new(METHOD_NOT_FOUND, "tracking stub"))
    }

    async fn detach_event_sink(&self) {
        self.detach_calls.fetch_add(1, Ordering::SeqCst);
    }
}

/// 构造带自定义 runtime 参数（autoRestart / args）的测试插件目录。
fn prepare_plugin_dir_with_options(
    test_name: &str,
    plugin_id: &str,
    max_restart: u32,
    auto_restart: bool,
    args: &[String],
) -> PathBuf {
    let plugin_dir = prepare_plugin_dir(test_name, plugin_id, max_restart);
    let manifest_path = plugin_dir.join("manifest.toml");
    let mut manifest = std::fs::read_to_string(&manifest_path).expect("read manifest");
    if !auto_restart {
        manifest = manifest.replace("autoRestart = true", "autoRestart = false");
    }
    if !args.is_empty() {
        let formatted = serde_json::to_string(args).expect("serialize args");
        manifest = manifest.replace(
            "command = \"./bin/fixture_plugin.exe\"",
            &format!("command = \"./bin/fixture_plugin.exe\"\nargs = {formatted}"),
        );
    }
    std::fs::write(&manifest_path, manifest).expect("rewrite manifest");
    plugin_dir
}

/// 场景 5：auto_restart = false 插件异常退出后，必须调用 on_crash 与 detach_event_sink 且不重启。
#[tokio::test]
async fn auto_restart_false_crash_runs_on_crash_and_detaches_event_sink() {
    let root = std::env::temp_dir().join(format!(
        "hare-crash-test-{}-no-autorestart",
        std::process::id()
    ));
    let plugin_id = "com.example.no-autorestart";
    let plugin_dir = prepare_plugin_dir_with_options("no-autorestart", plugin_id, 3, false, &[]);
    let mgr = PluginHostManager::new(root.join("plugins"), root.join("data"), root.join("logs"));

    let crashed = Arc::new(AtomicU32::new(0));
    let restarted = Arc::new(AtomicU32::new(0));
    let detached = Arc::new(AtomicU32::new(0));
    let on_crash: CrashCallback = {
        let c = Arc::clone(&crashed);
        Arc::new(move |_prev: PluginRegistration| {
            c.fetch_add(1, Ordering::SeqCst);
        })
    };
    let on_restart: RestartCallback = {
        let r = Arc::clone(&restarted);
        Arc::new(move |_new: PluginRegistration| {
            let r = Arc::clone(&r);
            Box::pin(async move {
                r.fetch_add(1, Ordering::SeqCst);
                Ok(())
            })
        })
    };
    let handler: Arc<dyn HostCallHandler> = Arc::new(TrackingHandler {
        detach_calls: Arc::clone(&detached),
    });

    let before_restart: BeforeRestartCallback = Arc::new(|_| {});
    mgr.load(
        &plugin_dir,
        handler,
        on_restart,
        on_crash,
        before_restart,
        0,
        "zh-CN",
    )
    .await
    .expect("initial load succeeds");

    let pid = plugin_pid(&mgr, plugin_id);
    kill_plugin(pid);

    wait_until(
        || crashed.load(Ordering::SeqCst) >= 1 && detached.load(Ordering::SeqCst) >= 1,
        Duration::from_secs(5),
    )
    .await;
    wait_until(
        || mgr.plugins.get(plugin_id).is_none() && mgr.processes.get(plugin_id).is_none(),
        Duration::from_secs(5),
    )
    .await;
    assert_eq!(crashed.load(Ordering::SeqCst), 1, "on_crash 必须触发一次");
    assert_eq!(
        detached.load(Ordering::SeqCst),
        1,
        "detach_event_sink 必须触发一次"
    );
    assert_eq!(
        restarted.load(Ordering::SeqCst),
        0,
        "auto_restart=false 不得重启"
    );
}

/// 场景 6：崩溃瞬间并发调用 unload() 或 reload()，不得复活已卸载插件，
/// 也不得误杀/抹除并发重载新实例的重启上下文。
#[tokio::test]
async fn concurrent_crash_and_unload_never_resurrects_or_wipes_reloaded_context() {
    // 6a: 崩溃瞬间并发 unload → 不得复活
    let plugin_id = "com.example.race-unload";
    let (mgr, _crashed, restarted) = setup_loaded_plugin("race-unload", plugin_id, 3).await;
    let pid = plugin_pid(&mgr, plugin_id);

    kill_plugin(pid);
    tokio::time::timeout(Duration::from_secs(10), mgr.unload(plugin_id))
        .await
        .expect("unload must not hang during concurrent crash")
        .expect("unload succeeds");

    sleep(Duration::from_millis(1500)).await;
    assert!(mgr.processes.get(plugin_id).is_none(), "processes 必须为空");
    assert!(mgr.plugins.get(plugin_id).is_none(), "plugins 必须为空");
    assert_eq!(
        restarted.load(Ordering::SeqCst),
        0,
        "并发 unload 后不得重启复活"
    );
    assert!(!process_alive(pid), "原进程必须已退出");

    // 6b: 崩溃瞬间并发 reload（unload + load 新实例），旧实例崩溃事件不得误杀新实例或抹除其重启上下文
    let reload_id = "com.example.race-reload";
    let plugin_dir = prepare_plugin_dir("race-reload", reload_id, 3);
    let root = std::env::temp_dir().join(format!(
        "hare-crash-test-{}-race-reload",
        std::process::id()
    ));
    let reload_mgr =
        PluginHostManager::new(root.join("plugins"), root.join("data"), root.join("logs"));
    let reload_restarted = Arc::new(AtomicU32::new(0));
    let before_count = Arc::new(AtomicU32::new(0));
    let make_callbacks = || {
        let r = Arc::clone(&reload_restarted);
        let b = Arc::clone(&before_count);
        let on_crash: CrashCallback = Arc::new(|_| {});
        let on_restart: RestartCallback = Arc::new(move |_| {
            let r = Arc::clone(&r);
            Box::pin(async move {
                r.fetch_add(1, Ordering::SeqCst);
                Ok(())
            })
        });
        let before_restart: BeforeRestartCallback = Arc::new(move |_| {
            b.fetch_add(1, Ordering::SeqCst);
        });
        (on_restart, on_crash, before_restart)
    };

    let (on_r1, on_c1, br1) = make_callbacks();
    reload_mgr
        .load(
            &plugin_dir,
            Arc::new(StubHandler),
            on_r1,
            on_c1,
            br1,
            0,
            "zh-CN",
        )
        .await
        .expect("initial load succeeds");
    let first_pid = plugin_pid(&reload_mgr, reload_id);

    // 强杀第一代进程并立刻并发执行 unload + load（模拟 reload）
    kill_plugin(first_pid);
    tokio::time::timeout(Duration::from_secs(10), reload_mgr.unload(reload_id))
        .await
        .expect("unload during crash must not hang")
        .expect("unload succeeds");
    let (on_r2, on_c2, br2) = make_callbacks();
    reload_mgr
        .load(
            &plugin_dir,
            Arc::new(StubHandler),
            on_r2,
            on_c2,
            br2,
            0,
            "zh-CN",
        )
        .await
        .expect("reload load succeeds");
    let second_pid = plugin_pid(&reload_mgr, reload_id);
    let second_instance = reload_mgr
        .processes
        .get(reload_id)
        .expect("reloaded process present")
        .instance_id;

    // 越过第一代的退避窗口，验证第二代未被旧崩溃事件误杀或替换
    sleep(Duration::from_millis(1400)).await;
    assert_eq!(
        reload_mgr.processes.get(reload_id).map(|p| p.instance_id),
        Some(second_instance),
        "旧进程崩溃事件不得替换或抹除重载后的新进程实例"
    );
    assert!(process_alive(second_pid), "重载后的新进程必须保持存活");

    // 强杀第二代进程，验证其 restart_contexts 完好无损仍可自动恢复
    kill_plugin(second_pid);
    wait_until(
        || reload_restarted.load(Ordering::SeqCst) >= 1,
        Duration::from_secs(15),
    )
    .await;
    assert_eq!(
        before_count.load(Ordering::SeqCst),
        1,
        "重载后实例崩溃时 before_restart 应正常触发一次"
    );
    reload_mgr.unload(reload_id).await.expect("cleanup unload");
}

/// 场景 7：加载派生孙进程的插件后调用 shutdown_all(3s)，子/孙进程必须全部退出；
/// 释放 Arc<PluginHostManager> 后 Weak::upgrade() 必须为 None。
#[tokio::test]
async fn plugin_host_manager_drops_cleanly_without_arc_cycle_and_shutdown_all_kills_tree() {
    let root = std::env::temp_dir().join(format!(
        "hare-crash-test-{}-shutdown-tree",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&root);
    let pid_file = root.join("grandchild.pid");
    let plugin_id = "com.example.tree-shutdown";
    let plugin_dir = prepare_plugin_dir_with_options(
        "shutdown-tree",
        plugin_id,
        3,
        true,
        &[
            "--spawn-grandchild".to_string(),
            pid_file.to_string_lossy().to_string(),
        ],
    );
    let mgr = PluginHostManager::new(root.join("plugins"), root.join("data"), root.join("logs"));

    let on_crash: CrashCallback = Arc::new(|_| {});
    let on_restart: RestartCallback = Arc::new(|_| Box::pin(async { Ok(()) }));
    let before_restart: BeforeRestartCallback = Arc::new(|_| {});

    mgr.load(
        &plugin_dir,
        Arc::new(StubHandler),
        on_restart,
        on_crash,
        before_restart,
        0,
        "zh-CN",
    )
    .await
    .expect("load with grandchild succeeds");

    let child_pid = plugin_pid(&mgr, plugin_id);
    wait_until(|| pid_file.exists(), Duration::from_secs(5)).await;
    let grandchild_pid: u32 = std::fs::read_to_string(&pid_file)
        .expect("read grandchild pid")
        .trim()
        .parse()
        .expect("valid grandchild pid");
    assert!(process_alive(child_pid), "子进程应存活");
    assert!(process_alive(grandchild_pid), "孙进程应存活");

    tokio::time::timeout(
        Duration::from_secs(6),
        mgr.shutdown_all(Duration::from_secs(3)),
    )
    .await
    .expect("shutdown_all 必须在超时窗口内返回");

    wait_until(
        || !process_alive(child_pid) && !process_alive(grandchild_pid),
        Duration::from_secs(5),
    )
    .await;
    assert!(!process_alive(child_pid), "shutdown_all 后子进程必须退出");
    assert!(
        !process_alive(grandchild_pid),
        "shutdown_all 后孙进程必须由 Job/进程组级联回收"
    );

    let weak = Arc::downgrade(&mgr);
    drop(mgr);
    sleep(Duration::from_millis(100)).await;
    assert!(
        weak.upgrade().is_none(),
        "释放外部 Arc<PluginHostManager> 后不得因 self_arc 强环泄漏"
    );
}

/// 场景 8：before_restart 触发后若重启 load_under_lock 失败，必须回调 release_host_handle 回滚句柄。
#[tokio::test]
async fn restart_failure_after_before_restart_invokes_release_host_handle() {
    struct LifecycleTracker {
        prepare_calls: Arc<AtomicU32>,
        release_calls: Arc<AtomicU32>,
    }

    #[async_trait::async_trait]
    impl HostCallHandler for LifecycleTracker {
        async fn handle_host_call(
            &self,
            _method: &str,
            _params: Option<Box<hare_plugin_protocol::RawValue>>,
        ) -> Result<Option<Box<hare_plugin_protocol::RawValue>>, JsonRpcError> {
            Err(JsonRpcError::new(METHOD_NOT_FOUND, "lifecycle tracker"))
        }

        fn prepare_host_handle(&self) {
            self.prepare_calls.fetch_add(1, Ordering::SeqCst);
        }

        fn release_host_handle(&self) {
            self.release_calls.fetch_add(1, Ordering::SeqCst);
        }
    }

    let root = std::env::temp_dir().join(format!(
        "hare-crash-test-{}-restart-rollback",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&root);
    let plugin_id = "com.example.restart-rollback";
    let plugin_dir = prepare_plugin_dir("restart-rollback", plugin_id, 3);
    let bin_path = plugin_dir.join("bin").join("fixture_plugin.exe");
    let mgr = PluginHostManager::new(root.join("plugins"), root.join("data"), root.join("logs"));

    let crashed = Arc::new(AtomicU32::new(0));
    let before_calls = Arc::new(AtomicU32::new(0));
    let prepare_calls = Arc::new(AtomicU32::new(0));
    let release_calls = Arc::new(AtomicU32::new(0));

    let on_crash: CrashCallback = {
        let c = Arc::clone(&crashed);
        Arc::new(move |_| {
            c.fetch_add(1, Ordering::SeqCst);
        })
    };
    let on_restart: RestartCallback = Arc::new(|_| Box::pin(async { Ok(()) }));
    let before_restart: BeforeRestartCallback = {
        let b = Arc::clone(&before_calls);
        Arc::new(move |_| {
            b.fetch_add(1, Ordering::SeqCst);
        })
    };
    let handler: Arc<dyn HostCallHandler> = Arc::new(LifecycleTracker {
        prepare_calls: Arc::clone(&prepare_calls),
        release_calls: Arc::clone(&release_calls),
    });

    mgr.load(
        &plugin_dir,
        handler,
        on_restart,
        on_crash,
        before_restart,
        0,
        "zh-CN",
    )
    .await
    .expect("initial load succeeds");
    assert_eq!(prepare_calls.load(Ordering::SeqCst), 1);

    let pid = plugin_pid(&mgr, plugin_id);
    kill_plugin(pid);
    wait_until(
        || crashed.load(Ordering::SeqCst) >= 1,
        Duration::from_secs(5),
    )
    .await;
    wait_until(|| !process_alive(pid), Duration::from_secs(5)).await;

    // 删除插件二进制，制造 before_restart 之后的重启 spawn 失败
    for _ in 0..10 {
        if std::fs::remove_file(&bin_path).is_ok() {
            break;
        }
        sleep(Duration::from_millis(50)).await;
    }
    assert!(!bin_path.exists(), "应成功删除测试二进制以触发重启失败");

    wait_until(
        || before_calls.load(Ordering::SeqCst) >= 1 && release_calls.load(Ordering::SeqCst) >= 1,
        Duration::from_secs(6),
    )
    .await;
    assert_eq!(before_calls.load(Ordering::SeqCst), 1);
    assert!(
        release_calls.load(Ordering::SeqCst) >= 1,
        "before_restart 后重启失败必须调用 release_host_handle 回滚句柄"
    );
    assert!(mgr.processes.get(plugin_id).is_none());
    assert!(mgr.plugins.get(plugin_id).is_none());
}

/// 场景 9：崩溃重启正在 `PluginProcess::spawn` 内等待慢握手（`startupTimeout = 20s`）时，
/// 并发调用 `unload` 必须经父取消令牌立即中止握手（不得干等 20s）且不复活、返回 `Ok(None)`。
#[tokio::test]
async fn unload_promptly_cancels_in_flight_restart_spawn() {
    use std::time::Instant;

    let root = std::env::temp_dir().join(format!(
        "hare-crash-test-{}-cancel-spawn",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&root);
    let plugin_id = "com.example.cancel-spawn";
    let marker = root.join("hang-init.marker");
    let entered = root.join("hang-init.marker.entered");
    let plugin_dir = prepare_plugin_dir_with_options(
        "cancel-spawn",
        plugin_id,
        3,
        true,
        &[
            "--hang-init-on-marker".to_string(),
            marker.to_string_lossy().to_string(),
        ],
    );
    // 把 startupTimeout 拉长到 20s：若父取消令牌未传入 spawn，unload 将超时失败
    let manifest_path = plugin_dir.join("manifest.toml");
    let manifest = std::fs::read_to_string(&manifest_path)
        .expect("read manifest")
        .replace("startupTimeout = 10", "startupTimeout = 20");
    std::fs::write(&manifest_path, manifest).expect("rewrite manifest");

    let mgr = PluginHostManager::new(root.join("plugins"), root.join("data"), root.join("logs"));
    let crashed = Arc::new(AtomicU32::new(0));
    let restarted = Arc::new(AtomicU32::new(0));
    let on_crash: CrashCallback = {
        let c = Arc::clone(&crashed);
        Arc::new(move |_| {
            c.fetch_add(1, Ordering::SeqCst);
        })
    };
    let on_restart: RestartCallback = {
        let r = Arc::clone(&restarted);
        Arc::new(move |_| {
            let r = Arc::clone(&r);
            Box::pin(async move {
                r.fetch_add(1, Ordering::SeqCst);
                Ok(())
            })
        })
    };
    let before_restart: BeforeRestartCallback = Arc::new(|_| {});

    tokio::time::timeout(
        Duration::from_secs(10),
        mgr.load(
            &plugin_dir,
            Arc::new(StubHandler),
            on_restart,
            on_crash,
            before_restart,
            0,
            "zh-CN",
        ),
    )
    .await
    .expect("initial load timeout")
    .expect("initial load succeeds");

    std::fs::create_dir_all(&root).expect("create root");
    std::fs::write(&marker, "1").expect("write hang-init marker");
    let old_pid = plugin_pid(&mgr, plugin_id);
    kill_plugin(old_pid);

    wait_until(|| entered.exists(), Duration::from_secs(6)).await;
    let hung_pid: u32 = std::fs::read_to_string(&entered)
        .expect("read hung pid")
        .trim()
        .parse()
        .expect("valid hung pid");
    assert_ne!(hung_pid, old_pid);

    let start = Instant::now();
    let removed = tokio::time::timeout(Duration::from_secs(3), mgr.unload(plugin_id))
        .await
        .expect("unload 必须在 3s 内立即取消在途重启握手，不得干等 20s startupTimeout")
        .expect("unload succeeds");
    let elapsed = start.elapsed();

    assert!(
        elapsed < Duration::from_secs(3),
        "unload 耗时 {:?} 过长，未立即取消在途 spawn",
        elapsed
    );
    assert!(removed.is_none(), "未提交新组件前 unload 应返回 None");
    assert_eq!(crashed.load(Ordering::SeqCst), 1);
    assert_eq!(
        restarted.load(Ordering::SeqCst),
        0,
        "取消后不得调用 on_restart"
    );
    assert!(mgr.plugins.get(plugin_id).is_none());
    assert!(mgr.processes.get(plugin_id).is_none());
    wait_until(|| !process_alive(hung_pid), Duration::from_secs(5)).await;
    let _ = std::fs::remove_dir_all(&root);
}

/// 场景 10：
/// 10a：`handle_crash` 插入新 `ctx2` 后阻塞在 `discover_components` 时并发 `unload`，
///      必须迅速中止发现并返回 `Ok(None)`（`on_restart` 不得触发）；
/// 10b：`handle_crash` 进入 `on_restart` 期间并发 `unload`，必须在 `op_lock` 释放后
///      精确返回已提交的 `Some(PluginRegistration)` 而非在锁外窥视返回 `None`。
#[tokio::test]
async fn unload_during_restart_discover_and_on_restart_returns_accurate_registration() {
    use tokio::sync::Notify;

    // 10a: discover_components 阶段挂起，ctx2 已写入 restart_contexts，plugins 仍为空
    {
        let root = std::env::temp_dir().join(format!(
            "hare-crash-test-{}-cancel-discover",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        let plugin_id = "com.example.cancel-discover";
        let marker = root.join("hang-discover.marker");
        let entered = root.join("hang-discover.marker.entered");
        let plugin_dir = prepare_plugin_dir_with_options(
            "cancel-discover",
            plugin_id,
            3,
            true,
            &[
                "--hang-discover-on-marker".to_string(),
                marker.to_string_lossy().to_string(),
            ],
        );

        let mgr =
            PluginHostManager::new(root.join("plugins"), root.join("data"), root.join("logs"));
        let restarted = Arc::new(AtomicU32::new(0));
        let on_restart: RestartCallback = {
            let r = Arc::clone(&restarted);
            Arc::new(move |_| {
                let r = Arc::clone(&r);
                Box::pin(async move {
                    r.fetch_add(1, Ordering::SeqCst);
                    Ok(())
                })
            })
        };

        tokio::time::timeout(
            Duration::from_secs(10),
            mgr.load(
                &plugin_dir,
                Arc::new(StubHandler),
                on_restart,
                Arc::new(|_| {}),
                Arc::new(|_| {}),
                0,
                "zh-CN",
            ),
        )
        .await
        .expect("initial load timeout")
        .expect("initial load succeeds");

        std::fs::create_dir_all(&root).expect("create root");
        std::fs::write(&marker, "1").expect("write hang-discover marker");
        let old_pid = plugin_pid(&mgr, plugin_id);
        kill_plugin(old_pid);

        wait_until(|| entered.exists(), Duration::from_secs(6)).await;
        let hung_pid: u32 = std::fs::read_to_string(&entered)
            .expect("read hung pid")
            .trim()
            .parse()
            .expect("valid hung pid");

        let removed = tokio::time::timeout(Duration::from_secs(3), mgr.unload(plugin_id))
            .await
            .expect("unload 必须立即取消 discover_components")
            .expect("unload succeeds");
        assert!(removed.is_none());
        assert_eq!(restarted.load(Ordering::SeqCst), 0);
        assert!(mgr.plugins.get(plugin_id).is_none());
        assert!(mgr.processes.get(plugin_id).is_none());
        wait_until(|| !process_alive(hung_pid), Duration::from_secs(5)).await;
        let _ = std::fs::remove_dir_all(&root);
    }

    // 10b: on_restart 执行窗口内并发 unload，必须等待并返回 Some(PluginRegistration)
    {
        let root = std::env::temp_dir().join(format!(
            "hare-crash-test-{}-race-on-restart",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        let plugin_id = "com.example.race-on-restart";
        let plugin_dir = prepare_plugin_dir("race-on-restart", plugin_id, 3);
        let mgr =
            PluginHostManager::new(root.join("plugins"), root.join("data"), root.join("logs"));

        let on_restart_entered = Arc::new(Notify::new());
        let on_restart_proceed = Arc::new(Notify::new());
        let restarted = Arc::new(AtomicU32::new(0));
        let on_restart: RestartCallback = {
            let entered = Arc::clone(&on_restart_entered);
            let proceed = Arc::clone(&on_restart_proceed);
            let r = Arc::clone(&restarted);
            Arc::new(move |_| {
                let entered = Arc::clone(&entered);
                let proceed = Arc::clone(&proceed);
                let r = Arc::clone(&r);
                Box::pin(async move {
                    entered.notify_one();
                    let _ = tokio::time::timeout(Duration::from_secs(5), proceed.notified()).await;
                    r.fetch_add(1, Ordering::SeqCst);
                    Ok(())
                })
            })
        };

        tokio::time::timeout(
            Duration::from_secs(10),
            mgr.load(
                &plugin_dir,
                Arc::new(StubHandler),
                on_restart,
                Arc::new(|_| {}),
                Arc::new(|_| {}),
                0,
                "zh-CN",
            ),
        )
        .await
        .expect("initial load timeout")
        .expect("initial load succeeds");

        let entered_wait = on_restart_entered.notified();
        let old_pid = plugin_pid(&mgr, plugin_id);
        kill_plugin(old_pid);

        tokio::time::timeout(Duration::from_secs(6), entered_wait)
            .await
            .expect("handle_crash 应进入 on_restart");

        let mgr_unload = Arc::clone(&mgr);
        let unload_task = tokio::spawn(async move { mgr_unload.unload(plugin_id).await });
        sleep(Duration::from_millis(50)).await;
        on_restart_proceed.notify_one();

        let removed = tokio::time::timeout(Duration::from_secs(5), unload_task)
            .await
            .expect("unload join timeout")
            .expect("unload task ok")
            .expect("unload succeeds");
        let reg =
            removed.expect("on_restart 完成后 unload 必须原子返回已提交的 PluginRegistration");
        assert_eq!(reg.plugin_id, plugin_id);
        assert_eq!(restarted.load(Ordering::SeqCst), 1);
        assert!(mgr.plugins.get(plugin_id).is_none());
        assert!(mgr.processes.get(plugin_id).is_none());
        let _ = std::fs::remove_dir_all(&root);
    }
}

/// 场景 11：`on_restart` 返回 `Err(reason)`（模拟重启后 `plugin/init` 事务失败）时：
/// `handle_crash` 必须在当前操作锁内回滚新进程、清空 `processes`/`plugins`/`restart_contexts`
/// （绝不进入崩溃自动重启循环）、记录 `last_error` 并回调 `release_host_handle` 与 `on_restart_failed`。
#[tokio::test]
async fn restart_callback_error_rolls_back_process_records_last_error_and_stops_restarting() {
    struct RestartFailureTracker {
        release_calls: Arc<AtomicU32>,
        failed_reasons: Arc<parking_lot::Mutex<Vec<String>>>,
    }

    #[async_trait::async_trait]
    impl HostCallHandler for RestartFailureTracker {
        async fn handle_host_call(
            &self,
            _method: &str,
            _params: Option<Box<hare_plugin_protocol::RawValue>>,
        ) -> Result<Option<Box<hare_plugin_protocol::RawValue>>, JsonRpcError> {
            Err(JsonRpcError::new(METHOD_NOT_FOUND, "tracker"))
        }

        fn release_host_handle(&self) {
            self.release_calls.fetch_add(1, Ordering::SeqCst);
        }

        fn on_restart_failed(&self, reason: &str) {
            self.failed_reasons.lock().push(reason.to_string());
        }
    }

    let root = std::env::temp_dir().join(format!(
        "hare-crash-test-{}-restart-cb-err",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&root);
    let plugin_id = "com.example.restart-cb-err";
    let plugin_dir = prepare_plugin_dir("restart-cb-err", plugin_id, 3);
    let mgr = PluginHostManager::new(root.join("plugins"), root.join("data"), root.join("logs"));

    let crashed = Arc::new(AtomicU32::new(0));
    let restart_attempts = Arc::new(AtomicU32::new(0));
    let release_calls = Arc::new(AtomicU32::new(0));
    let failed_reasons = Arc::new(parking_lot::Mutex::new(Vec::<String>::new()));

    let on_crash: CrashCallback = {
        let c = Arc::clone(&crashed);
        Arc::new(move |_| {
            c.fetch_add(1, Ordering::SeqCst);
        })
    };
    let on_restart: RestartCallback = {
        let attempts = Arc::clone(&restart_attempts);
        Arc::new(move |_| {
            let attempts = Arc::clone(&attempts);
            Box::pin(async move {
                attempts.fetch_add(1, Ordering::SeqCst);
                Err("simulated plugin/init failure after crash restart".to_string())
            })
        })
    };
    let handler: Arc<dyn HostCallHandler> = Arc::new(RestartFailureTracker {
        release_calls: Arc::clone(&release_calls),
        failed_reasons: Arc::clone(&failed_reasons),
    });

    mgr.load(
        &plugin_dir,
        handler,
        on_restart,
        on_crash,
        Arc::new(|_| {}),
        0,
        "zh-CN",
    )
    .await
    .expect("initial load succeeds");

    let old_pid = plugin_pid(&mgr, plugin_id);
    kill_plugin(old_pid);

    wait_until(
        || !failed_reasons.lock().is_empty(),
        Duration::from_secs(10),
    )
    .await;

    // 越过下一次退避窗口（2s），确认 restart_contexts 已清除且不会循环重启
    sleep(Duration::from_millis(2300)).await;
    assert_eq!(crashed.load(Ordering::SeqCst), 1, "只应触发 1 次崩溃解注册");
    assert_eq!(
        restart_attempts.load(Ordering::SeqCst),
        1,
        "on_restart 失败回滚后不得循环重启"
    );
    assert!(
        mgr.processes.get(plugin_id).is_none(),
        "新进程必须已回滚移除"
    );
    assert!(
        mgr.plugins.get(plugin_id).is_none(),
        "新插件注册必须已回滚移除"
    );
    assert!(
        release_calls.load(Ordering::SeqCst) >= 1,
        "回滚必须调用 release_host_handle"
    );
    let diag = mgr
        .last_error(plugin_id)
        .expect("on_restart 失败原因必须写入 last_errors");
    assert!(
        diag.contains("simulated plugin/init failure"),
        "诊断原因不匹配: {diag}"
    );
    assert_eq!(
        failed_reasons.lock().as_slice(),
        &["simulated plugin/init failure after crash restart".to_string()]
    );
    let _ = std::fs::remove_dir_all(&root);
}
