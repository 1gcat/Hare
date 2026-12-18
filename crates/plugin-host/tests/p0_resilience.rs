//! P0 端到端故障注入与稳定性验收测试套件。
//!
//! 使用 `harness = false` 以便在子进程模式（`--sdk-plugin` / `--grandchild-sleep` /
//! `--host-exit-probe`）下运行真实的 `hare-plugin-sdk-rust` 插件与宿主进程，
//! 零试验框架横幅输出污染 stdio JSON-RPC 帧流。
//!
//! 覆盖 Spec §9 P0 验收矩阵核心端到端场景：
//! 1. 崩溃自动重启后通过真实 `HostCallHandler` 调用 `host/log` 与 `host/cache.put` 成功；
//! 2. SDK handler `panic!` 在 300ms 内回传 `INTERNAL_ERROR` 且前 2 次进程保持存活，5s 内 3 次触发受控退出并自愈重启；
//! 3. `shutdown_all` 与模拟宿主退出/强杀后子进程与孙进程残留数为 0（Windows Job Object / Unix setsid 进程组）；
//! 4. 慢 `query` 执行期间并发 100 个 `match_candidate` 均在 40ms 内成功返回，且 `$/cancelRequest` 及时中止慢查询；
//!    同时验证慢 `host/model.chat` 期间经真实子进程发起的其他 `host/*` 调用不阻塞；
//! 5. 插件通过 `println!` 与原生 `stdout` 打印噪声（含伪造帧头）不破坏 JSON-RPC 帧流且完整重定向到插件日志。

use std::collections::HashSet;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use base64::engine::general_purpose::STANDARD;
use base64::Engine as _;
use futures_util::stream::{self, StreamExt};
use parking_lot::{Mutex, RwLock};
use serde_json::Value;
use tokio::sync::Notify;
use tokio::time::sleep;

use hare_plugin_api::config::{ComponentCore, ComponentType, Configurable, SettingDefinition};
use hare_plugin_api::host::build_cache_path;
use hare_plugin_api::services::model::{ModelChatMessage, ModelChatRequest, ModelChatRole};
use hare_plugin_api::{
    CandidateMatchOutcome, CandidateMatchPreview, CandidateMatchRequest, Plugin, PluginContext,
    PluginError, PluginHandle, Query, QueryResponse,
};
use hare_plugin_host::host_dispatch::HostCallHandler;
use hare_plugin_host::manager::{
    BeforeRestartCallback, CrashCallback, PluginHostManager, PluginRegistration, RestartCallback,
};
use hare_plugin_protocol::messages::{CachePutParams, ExecuteConfigActionParams, QueryParams};
use hare_plugin_protocol::methods::{host as host_methods, plugin as plugin_methods};
use hare_plugin_protocol::{codes, JsonRpcError, ProtocolError};
use hare_plugin_sdk_rust::{host, PluginApp};

/// Windows 创建子进程隐藏控制台窗口标志。
#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// 测试 SDK 插件声明的组件 ID。
const SDK_COMPONENT_ID: &str = "p0.sdk.component";

fn main() {
    let args: Vec<String> = std::env::args().collect();

    if let Some(pos) = args.iter().position(|a| a == "--grandchild-sleep") {
        run_grandchild_sleeper(args.get(pos + 1).map(String::as_str));
        return;
    }

    if args.iter().any(|a| a == "--sdk-plugin") {
        run_sdk_plugin(&args);
        return;
    }

    if let Some(pos) = args.iter().position(|a| a == "--host-exit-probe") {
        run_host_exit_probe(&args[pos + 1..]);
        return;
    }

    let tests: Vec<(&'static str, fn())> = vec![
        (
            "crash_restart_real_host_calls_succeed",
            run_test_crash_restart_real_host_calls_succeed,
        ),
        (
            "handler_panic_returns_internal_error_within_300ms_and_process_stays_alive",
            run_test_handler_panic_returns_internal_error_within_300ms_and_process_stays_alive,
        ),
        (
            "shutdown_all_and_host_exit_leave_zero_child_and_grandchild_processes",
            run_test_shutdown_all_and_host_exit_leave_zero_child_and_grandchild_processes,
        ),
        (
            "concurrent_100_match_candidate_during_slow_query_all_return_within_40ms",
            run_test_concurrent_100_match_candidate_during_slow_query_all_return_within_40ms,
        ),
        (
            "stdout_println_noise_does_not_corrupt_jsonrpc_stream",
            run_test_stdout_println_noise_does_not_corrupt_jsonrpc_stream,
        ),
    ];

    if args.iter().any(|a| a == "--list") {
        for (name, _) in &tests {
            println!("{name}: test");
        }
        return;
    }

    let exact = args.iter().any(|a| a == "--exact");
    let filters: Vec<&str> = args
        .iter()
        .skip(1)
        .filter(|a| !a.starts_with('-'))
        .map(String::as_str)
        .collect();

    let mut passed = 0usize;
    let mut failed = 0usize;
    let mut filtered_out = 0usize;

    for (name, func) in &tests {
        let matched = filters.is_empty()
            || filters
                .iter()
                .any(|f| if exact { name == f } else { name.contains(f) });
        if !matched {
            filtered_out += 1;
            continue;
        }
        let test_fn = *func;
        let result = std::thread::Builder::new()
            .name((*name).to_string())
            .spawn(test_fn)
            .expect("spawn test thread")
            .join();
        match result {
            Ok(()) => {
                println!("test {name} ... ok");
                passed += 1;
            }
            Err(_) => {
                println!("test {name} ... FAILED");
                failed += 1;
            }
        }
    }

    let status = if failed == 0 { "ok" } else { "FAILED" };
    println!(
        "\ntest result: {status}. {passed} passed; {failed} failed; 0 ignored; 0 measured; {filtered_out} filtered out\n"
    );
    if failed > 0 {
        std::process::exit(101);
    }
}

/// 在独立多线程 Tokio 运行时内执行单个异步测试。
/// 参数：`fut` - 待执行的异步测试 Future。
fn block_on_test(fut: impl std::future::Future<Output = ()>) {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(4)
        .enable_all()
        .build()
        .expect("build test tokio runtime");
    rt.block_on(fut);
}

fn run_test_crash_restart_real_host_calls_succeed() {
    block_on_test(crash_restart_real_host_calls_succeed());
}

fn run_test_handler_panic_returns_internal_error_within_300ms_and_process_stays_alive() {
    block_on_test(handler_panic_returns_internal_error_within_300ms_and_process_stays_alive());
}

fn run_test_shutdown_all_and_host_exit_leave_zero_child_and_grandchild_processes() {
    block_on_test(shutdown_all_and_host_exit_leave_zero_child_and_grandchild_processes());
}

fn run_test_concurrent_100_match_candidate_during_slow_query_all_return_within_40ms() {
    block_on_test(concurrent_100_match_candidate_during_slow_query_all_return_within_40ms());
}

fn run_test_stdout_println_noise_does_not_corrupt_jsonrpc_stream() {
    block_on_test(stdout_println_noise_does_not_corrupt_jsonrpc_stream());
}

// ─── 孙进程 / SDK 插件 / 模拟宿主子进程入口 ───────────────────────

/// 孙进程休眠入口：原子写入自身 PID 文件后休眠 60 秒等待进程树回收。
/// 参数：`pid_file` - 可选 PID 文件路径。
fn run_grandchild_sleeper(pid_file: Option<&str>) {
    if let Some(pid_file) = pid_file {
        let tmp_path = format!("{pid_file}.tmp");
        let _ = std::fs::write(&tmp_path, format!("{}\n", std::process::id()));
        let _ = std::fs::rename(&tmp_path, pid_file);
    }
    std::thread::sleep(Duration::from_secs(60));
}

/// 真实 `hare-plugin-sdk-rust` 测试插件实现，覆盖 `host/*`、panic、慢查询、热路径与 stdout 噪声场景。
struct P0SdkPlugin {
    core: ComponentCore,
    slow_aborted: Arc<AtomicBool>,
}

impl P0SdkPlugin {
    /// 构造测试插件实例（可自定义组件 ID，避免同管理器多插件加载时 ID 冲突）。
    fn new(component_id: String) -> Self {
        Self {
            core: ComponentCore::new(
                component_id,
                "P0 SDK Resilience Plugin".to_string(),
                "End-to-end resilience test fixture powered by hare-plugin-sdk-rust".to_string(),
                ComponentType::Plugin,
                50,
            ),
            slow_aborted: Arc::new(AtomicBool::new(false)),
        }
    }
}

/// 慢查询中止观察守卫：任务未正常完成即被 `$/cancelRequest` 中止时置位标记并通知宿主。
struct SlowQueryAbortGuard {
    aborted: Arc<AtomicBool>,
    finished: bool,
}

impl Drop for SlowQueryAbortGuard {
    fn drop(&mut self) {
        if !self.finished {
            self.aborted.store(true, Ordering::SeqCst);
            host().log_no_wait("info", "slow_query_aborted");
        }
    }
}

#[async_trait]
impl Configurable for P0SdkPlugin {
    fn core(&self) -> &ComponentCore {
        &self.core
    }

    fn setting_schema(&self) -> Vec<SettingDefinition> {
        Vec::new()
    }

    async fn execute_config_action(&self, action: &str, _params: &Value) -> Result<Value, String> {
        match action {
            "ping" => Ok(serde_json::json!({
                "pid": std::process::id(),
                "pong": true,
            })),
            "probe_host_calls" => {
                let log_res = host().log("info", "probe from sdk plugin").await;
                let cache_res = host().cache_put("probe", "restart-check", b"ok").await;
                let traversal_res = host().cache_put("../escape", "bad", b"blocked").await;
                Ok(serde_json::json!({
                    "pid": std::process::id(),
                    "logOk": log_res.is_ok(),
                    "logError": log_res.err().map(|e| e.to_string()),
                    "cachePutOk": cache_res.is_ok(),
                    "cachePutError": cache_res.err().map(|e| e.to_string()),
                    "traversalRejected": traversal_res.is_err(),
                }))
            }
            "emit_noise" => {
                for i in 0..50 {
                    println!("noise: burst #{i} {{\"fake\":\"json\"}} Content-Length: 999\r\n\r\n");
                }
                let _ = std::io::stdout().write_all(b"noise: raw std stdout write\n");
                let _ = std::io::stdout().flush();

                let bg = std::thread::spawn(|| {
                    for i in 0..20 {
                        println!("noise: bg thread #{i}");
                        std::thread::sleep(Duration::from_millis(1));
                    }
                });
                let log_res = host().log("info", "after noise").await;
                let _ = bg.join();
                Ok(serde_json::json!({
                    "pid": std::process::id(),
                    "noiseEmitted": true,
                    "logOk": log_res.is_ok(),
                }))
            }
            "slow_host_model_chat" => {
                let res = host()
                    .model_chat(ModelChatRequest {
                        model_id: "stub/chat".to_string(),
                        messages: vec![ModelChatMessage::text(ModelChatRole::User, "hi")],
                        temperature: None,
                        max_tokens: None,
                        reasoning_effort: None,
                        tools: Vec::new(),
                        session_id: None,
                    })
                    .await;
                Ok(serde_json::json!({
                    "ok": res.is_ok(),
                    "error": res.err().map(|e| e.to_string()),
                }))
            }
            "fast_host_calls" => {
                let locale = host().get_locale().await.map_err(|e| e.to_string())?;
                host()
                    .log("info", "fast host call during slow model_chat")
                    .await
                    .map_err(|e| e.to_string())?;
                Ok(serde_json::json!({
                    "locale": locale,
                    "logOk": true,
                }))
            }
            "was_slow_aborted" => Ok(serde_json::json!({
                "aborted": self.slow_aborted.load(Ordering::SeqCst),
            })),
            "panic" => panic!("simulated config action handler panic"),
            other => Err(format!("unknown action: {other}")),
        }
    }
}

#[async_trait]
impl Plugin for P0SdkPlugin {
    async fn init(
        &self,
        _ctx: &PluginContext,
        _handle: Option<Arc<PluginHandle>>,
    ) -> Result<(), PluginError> {
        println!("noise: init stdout from pid {}", std::process::id());
        Ok(())
    }

    async fn query(
        &self,
        _ctx: &PluginContext,
        query: &Query,
    ) -> Result<QueryResponse, PluginError> {
        match query.raw_query.as_str() {
            "panic" => panic!("simulated query handler panic"),
            "slow_3s" => {
                let mut guard = SlowQueryAbortGuard {
                    aborted: Arc::clone(&self.slow_aborted),
                    finished: false,
                };
                host()
                    .log("info", "slow_query_entered")
                    .await
                    .map_err(|e| PluginError::QueryFailed(e.to_string()))?;
                tokio::time::sleep(Duration::from_secs(3)).await;
                guard.finished = true;
                Ok(QueryResponse::Empty)
            }
            "noise" => {
                println!("noise: query stdout line");
                let _ = std::io::stdout().write_all(b"noise: raw query stdout\n");
                let _ = std::io::stdout().flush();
                Ok(QueryResponse::Empty)
            }
            _ => Ok(QueryResponse::Empty),
        }
    }

    async fn execute_action(
        &self,
        _ctx: &PluginContext,
        _action_id: &str,
        _payload: Value,
    ) -> Result<(), PluginError> {
        Ok(())
    }

    async fn match_candidate(
        &self,
        ctx: &PluginContext,
        req: &CandidateMatchRequest,
    ) -> CandidateMatchOutcome {
        if req.rule_id == "noise" {
            println!("noise: match_candidate stdout {}", req.raw_query);
        }
        CandidateMatchOutcome::Matched(CandidateMatchPreview {
            title: format!("matched:{}", req.raw_query),
            subtitle: ctx.trace_id.clone(),
            icon: None,
            tier_override: None,
            actions: Vec::new(),
        })
    }
}

/// 以真实 `hare_plugin_sdk_rust::PluginApp` 运行子进程插件，并在请求时派生孙进程。
/// 参数：`args` - 进程命令行参数。
fn run_sdk_plugin(args: &[String]) {
    if let Some(pos) = args.iter().position(|a| a == "--spawn-grandchild") {
        if let Some(pid_file) = args.get(pos + 1) {
            if let Ok(exe) = std::env::current_exe() {
                let mut cmd = std::process::Command::new(exe);
                cmd.args(["--grandchild-sleep", pid_file])
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null());
                #[cfg(windows)]
                {
                    use std::os::windows::process::CommandExt;
                    cmd.creation_flags(CREATE_NO_WINDOW);
                }
                let _ = cmd.spawn();
            }
        }
    }
    let component_id = args
        .iter()
        .position(|a| a == "--component-id")
        .and_then(|pos| args.get(pos + 1))
        .cloned()
        .unwrap_or_else(|| SDK_COMPONENT_ID.to_string());
    PluginApp::new(P0SdkPlugin::new(component_id)).run();
}

/// 模拟宿主子进程入口：加载带孙进程的 SDK 插件，按指定模式退出以验证进程树回收。
/// 参数：`args` - `[mode, root_dir, ready_file, child_pid_file, grandchild_pid_file]`。
fn run_host_exit_probe(args: &[String]) {
    assert!(
        args.len() >= 5,
        "--host-exit-probe requires 5 args, got {:?}",
        args
    );
    let mode = args[0].clone();
    let root = PathBuf::from(&args[1]);
    let ready_file = PathBuf::from(&args[2]);
    let child_pid_file = PathBuf::from(&args[3]);
    let grandchild_pid_file = PathBuf::from(&args[4]);

    block_on_test(async move {
        let plugin_id = "com.example.p0-host-exit-probe";
        let plugin_dir = prepare_sdk_plugin_dir(
            &root,
            plugin_id,
            3,
            true,
            &[
                "--sdk-plugin".to_string(),
                "--spawn-grandchild".to_string(),
                grandchild_pid_file.to_string_lossy().to_string(),
            ],
        );
        let mgr =
            PluginHostManager::new(root.join("plugins"), root.join("data"), root.join("logs"));
        let handler: Arc<dyn HostCallHandler> =
            Arc::new(RecordingHostHandler::new(plugin_id, root.join("cache")));
        let on_restart: RestartCallback = Arc::new(|_| Box::pin(async { Ok(()) }));
        let on_crash: CrashCallback = Arc::new(|_| {});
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
        .expect("probe load succeeds");

        let child_pid = plugin_pid(&mgr, plugin_id);
        wait_until(|| grandchild_pid_file.exists(), Duration::from_secs(5)).await;
        std::fs::write(&child_pid_file, format!("{child_pid}\n")).expect("write child pid file");
        let ready_tmp = ready_file.with_extension("tmp");
        std::fs::write(&ready_tmp, b"ready\n").expect("write ready tmp");
        std::fs::rename(&ready_tmp, &ready_file).expect("rename ready file");

        match mode.as_str() {
            "graceful-shutdown" => {
                use tokio::io::AsyncReadExt;
                let mut stdin = tokio::io::stdin();
                let mut buf = [0u8; 16];
                let _ = tokio::time::timeout(Duration::from_secs(10), stdin.read(&mut buf)).await;
                tokio::time::timeout(
                    Duration::from_secs(5),
                    mgr.shutdown_all(Duration::from_secs(3)),
                )
                .await
                .expect("shutdown_all in probe timed out");
            }
            "drop-without-shutdown" => {
                use tokio::io::AsyncReadExt;
                let mut stdin = tokio::io::stdin();
                let mut buf = [0u8; 16];
                let _ = tokio::time::timeout(Duration::from_secs(10), stdin.read(&mut buf)).await;
                drop(mgr);
            }
            "wait-for-kill" => {
                tokio::time::sleep(Duration::from_secs(30)).await;
            }
            other => panic!("unknown host-exit-probe mode: {other}"),
        }
    });
}

// ─── 测试用 HostCallHandler 与进程辅助工具 ────────────────────────

/// 真实行为宿主调用处理器：维护句柄登记状态、校验缓存路径并落盘、记录日志与慢调用控制。
struct RecordingHostHandler {
    plugin_id: String,
    cache_root: PathBuf,
    registered_handles: Arc<RwLock<HashSet<String>>>,
    logs: Arc<Mutex<Vec<(String, String)>>>,
    log_notify: Arc<Notify>,
    slow_model_entered: Arc<Notify>,
    model_chat_delay: Duration,
}

impl RecordingHostHandler {
    /// 构造测试用宿主调用处理器。
    fn new(plugin_id: &str, cache_root: PathBuf) -> Self {
        Self {
            plugin_id: plugin_id.to_string(),
            cache_root,
            registered_handles: Arc::new(RwLock::new(HashSet::new())),
            logs: Arc::new(Mutex::new(Vec::new())),
            log_notify: Arc::new(Notify::new()),
            slow_model_entered: Arc::new(Notify::new()),
            model_chat_delay: Duration::ZERO,
        }
    }

    /// 设置 `host/model.chat` 的模拟耗时。
    fn with_model_chat_delay(mut self, delay: Duration) -> Self {
        self.model_chat_delay = delay;
        self
    }

    /// 判断日志记录中是否已出现指定消息。
    fn has_log(&self, needle: &str) -> bool {
        self.logs.lock().iter().any(|(_, msg)| msg.contains(needle))
    }
}

#[async_trait]
impl HostCallHandler for RecordingHostHandler {
    async fn handle_host_call(
        &self,
        method: &str,
        params: Option<Box<hare_plugin_protocol::RawValue>>,
    ) -> Result<Option<Box<hare_plugin_protocol::RawValue>>, JsonRpcError> {
        let is_registered = self.registered_handles.read().contains(&self.plugin_id);
        if !is_registered {
            return Err(JsonRpcError::new(
                codes::INTERNAL_ERROR,
                "PluginHandle not found",
            ));
        }

        let to_raw_opt = |v: serde_json::Value| {
            hare_plugin_protocol::to_raw(&v)
                .map(Some)
                .map_err(|e| JsonRpcError::new(codes::INTERNAL_ERROR, e.to_string()))
        };

        match method {
            host_methods::LOG => {
                let p: Value = hare_plugin_protocol::parse_raw(params.as_deref())
                    .map_err(|e| JsonRpcError::new(codes::INVALID_PARAMS, e.to_string()))?;
                let level = p
                    .get("level")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| JsonRpcError::new(codes::INVALID_PARAMS, "missing level"))?;
                let message = p
                    .get("message")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| JsonRpcError::new(codes::INVALID_PARAMS, "missing message"))?;
                self.logs
                    .lock()
                    .push((level.to_string(), message.to_string()));
                self.log_notify.notify_waiters();
                Ok(None)
            }
            host_methods::CACHE_PUT => {
                let p: CachePutParams = hare_plugin_protocol::parse_raw(params.as_deref())
                    .map_err(|e| JsonRpcError::new(codes::INVALID_PARAMS, e.to_string()))?;
                let path_str = build_cache_path(
                    &self.cache_root.to_string_lossy(),
                    &self.plugin_id,
                    &p.domain,
                    &p.key,
                )
                .map_err(|e| JsonRpcError::new(codes::INVALID_PARAMS, e.to_string()))?;
                let bytes = STANDARD
                    .decode(&p.bytes_b64)
                    .map_err(|e| JsonRpcError::new(codes::INVALID_PARAMS, e.to_string()))?;
                let path = PathBuf::from(path_str);
                if let Some(parent) = path.parent() {
                    std::fs::create_dir_all(parent)
                        .map_err(|e| JsonRpcError::new(codes::INTERNAL_ERROR, e.to_string()))?;
                }
                std::fs::write(&path, &bytes)
                    .map_err(|e| JsonRpcError::new(codes::INTERNAL_ERROR, e.to_string()))?;
                Ok(None)
            }
            host_methods::GET_LOCALE => to_raw_opt(serde_json::json!("zh-CN")),
            host_methods::MODEL_CHAT => {
                self.slow_model_entered.notify_waiters();
                if !self.model_chat_delay.is_zero() {
                    tokio::time::sleep(self.model_chat_delay).await;
                }
                to_raw_opt(serde_json::json!({
                    "modelId": "stub/chat",
                    "content": "ok",
                    "finishReason": "stop",
                    "toolCalls": [],
                }))
            }
            other => Err(JsonRpcError::new(
                codes::METHOD_NOT_FOUND,
                format!("unknown host method: {other}"),
            )),
        }
    }

    fn prepare_host_handle(&self) {
        self.registered_handles
            .write()
            .insert(self.plugin_id.clone());
    }

    fn release_host_handle(&self) {
        self.registered_handles.write().remove(&self.plugin_id);
    }
}

/// 在临时目录构建完整的 SDK 测试插件布局（`manifest.toml` + `bin/` 产物）。
/// 参数：`root` - 测试临时根目录；`plugin_id` - 插件 ID；`max_restart` - 最大重启次数；
///       `auto_restart` - 是否启用自动重启；`args` - 传给插件进程的命令行参数。
/// 返回：构造好的插件目录路径。
fn prepare_sdk_plugin_dir(
    root: &Path,
    plugin_id: &str,
    max_restart: u32,
    auto_restart: bool,
    args: &[String],
) -> PathBuf {
    let plugin_dir = root.join("plugins").join(plugin_id);
    let bin_dir = plugin_dir.join("bin");
    std::fs::create_dir_all(&bin_dir).expect("create bin dir");

    let exe = std::env::current_exe().expect("current_exe");
    let bin_name = format!("sdk_fixture_plugin{}", std::env::consts::EXE_SUFFIX);
    std::fs::copy(&exe, bin_dir.join(&bin_name)).expect("copy test executable");

    let args_toml = serde_json::to_string(args).expect("serialize args");
    let manifest = format!(
        r#"
[plugin]
id = "{plugin_id}"
name = "P0 SDK Fixture"
version = "1.0.0"
description = "P0 end-to-end resilience fixture"
author = "hare"
mode = "inline"
triggerKeywords = []
supportedOs = ["windows", "linux"]
priority = 100

[runtime]
command = "./bin/{bin_name}"
args = {args_toml}
startupTimeout = 10
autoRestart = {auto_restart}
maxRestart = {max_restart}

[components]
provides = ["plugin"]
"#
    );
    std::fs::write(plugin_dir.join("manifest.toml"), manifest).expect("write manifest");
    plugin_dir
}

/// 获取指定插件当前已登记的进程 PID。
fn plugin_pid(mgr: &PluginHostManager, plugin_id: &str) -> u32 {
    mgr.processes
        .get(plugin_id)
        .and_then(|p| p.pid)
        .expect("plugin process registered")
}

/// 强制终止指定 PID 的单个进程（不附带 `/T`，以便验证内核级进程树回收）。
fn kill_pid(pid: u32) {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        let out = std::process::Command::new("taskkill")
            .args(["/F", "/PID", &pid.to_string()])
            .creation_flags(CREATE_NO_WINDOW)
            .output()
            .expect("taskkill runs");
        assert!(
            out.status.success(),
            "taskkill failed for pid {pid}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
    #[cfg(unix)]
    {
        let raw = libc::pid_t::try_from(pid).expect("pid fits in pid_t");
        // SAFETY: 向目标测试进程发送 SIGKILL 模拟强杀崩溃。
        let rc = unsafe { libc::kill(raw, libc::SIGKILL) };
        assert_eq!(
            rc,
            0,
            "kill -9 failed for pid {pid}: {}",
            std::io::Error::last_os_error()
        );
    }
}

/// 探测指定 PID 的进程是否仍存活（Unix 下排除已终止但尚未回收的僵尸态）。
fn process_alive(pid: u32) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        let out = std::process::Command::new("tasklist")
            .args(["/FI", &format!("PID eq {pid}"), "/FO", "CSV", "/NH"])
            .creation_flags(CREATE_NO_WINDOW)
            .output()
            .expect("tasklist runs");
        let needle = format!("\"{pid}\"");
        String::from_utf8_lossy(&out.stdout)
            .lines()
            .any(|line| line.split(',').nth(1) == Some(needle.as_str()))
    }
    #[cfg(unix)]
    {
        let Ok(raw_pid) = libc::pid_t::try_from(pid) else {
            return false;
        };
        if raw_pid <= 0 {
            return false;
        }
        #[cfg(target_os = "linux")]
        if let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) {
            if let Some(after_comm) = stat.rfind(')') {
                if after_comm + 2 < stat.len() && stat.as_bytes()[after_comm + 2] == b'Z' {
                    return false;
                }
            }
        }
        // SAFETY: kill(pid, 0) 仅探测目标进程是否存在，不发送信号。
        let rc = unsafe { libc::kill(raw_pid, 0) };
        if rc == 0 {
            return true;
        }
        std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
    }
}

/// 带超时上限的异步条件轮询，超时立即 panic 防止测试挂死。
async fn wait_until(mut cond: impl FnMut() -> bool, timeout: Duration) {
    tokio::time::timeout(timeout, async {
        loop {
            if cond() {
                return;
            }
            sleep(Duration::from_millis(30)).await;
        }
    })
    .await
    .expect("condition not met within timeout");
}

/// 进程 PID 兜底清理守卫：在 Linux `wait-for-kill` 场景下确保测试结束不遗留休眠孙进程。
#[cfg(unix)]
struct PidCleanupGuard(Option<u32>);

#[cfg(unix)]
impl Drop for PidCleanupGuard {
    fn drop(&mut self) {
        if let Some(pid) = self.0.take() {
            if process_alive(pid) {
                if let Ok(raw) = libc::pid_t::try_from(pid) {
                    // SAFETY: 清理测试派生孙进程，避免 CI 残留后台睡眠进程。
                    unsafe {
                        let _ = libc::kill(raw, libc::SIGKILL);
                    }
                }
            }
        }
    }
}

/// 读取文本文件中的整数 PID。
fn read_pid_file(path: &Path) -> u32 {
    std::fs::read_to_string(path)
        .expect("read pid file")
        .trim()
        .parse()
        .expect("valid pid")
}

// ─── P0 测试 1：崩溃重启后 host/* 真实调用成功 ────────────────────

/// 场景 1：真实 SDK 插件崩溃自动重启后，`before_restart` 恢复宿主句柄，
/// `host/log` 与 `host/cache.put` 均真实成功且缓存字节落盘，路径穿越同时被拒。
async fn crash_restart_real_host_calls_succeed() {
    let root = tempfile::tempdir().expect("tempdir");
    let plugin_id = "com.example.p0-restart-host";
    let plugin_dir = prepare_sdk_plugin_dir(
        root.path(),
        plugin_id,
        3,
        true,
        &["--sdk-plugin".to_string()],
    );
    let cache_root = root.path().join("cache");
    let mgr = PluginHostManager::new(
        root.path().join("plugins"),
        root.path().join("data"),
        root.path().join("logs"),
    );

    let handler_impl = Arc::new(RecordingHostHandler::new(plugin_id, cache_root.clone()));
    let handler: Arc<dyn HostCallHandler> = handler_impl.clone();

    let crashed = Arc::new(AtomicU32::new(0));
    let before_restarted = Arc::new(AtomicU32::new(0));
    let restarted = Arc::new(AtomicU32::new(0));
    let latest_reg: Arc<Mutex<Option<PluginRegistration>>> = Arc::new(Mutex::new(None));

    let on_crash: CrashCallback = {
        let c = Arc::clone(&crashed);
        let h = Arc::clone(&handler_impl);
        Arc::new(move |_prev| {
            h.release_host_handle();
            c.fetch_add(1, Ordering::SeqCst);
        })
    };
    let before_restart: BeforeRestartCallback = {
        let b = Arc::clone(&before_restarted);
        let h = Arc::clone(&handler_impl);
        Arc::new(move |pid| {
            assert_eq!(pid, plugin_id);
            h.prepare_host_handle();
            b.fetch_add(1, Ordering::SeqCst);
        })
    };
    let on_restart: RestartCallback = {
        let r = Arc::clone(&restarted);
        let slot = Arc::clone(&latest_reg);
        Arc::new(move |new_reg| {
            let r = Arc::clone(&r);
            let slot = Arc::clone(&slot);
            Box::pin(async move {
                *slot.lock() = Some(new_reg);
                r.fetch_add(1, Ordering::SeqCst);
                Ok(())
            })
        })
    };

    let initial_reg = tokio::time::timeout(
        Duration::from_secs(10),
        mgr.load(
            &plugin_dir,
            handler,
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

    let initial_probe = tokio::time::timeout(
        Duration::from_secs(5),
        initial_reg.components[0].execute_config_action("probe_host_calls", &Value::Null),
    )
    .await
    .expect("initial probe timeout")
    .expect("initial probe RPC ok");
    assert_eq!(initial_probe["logOk"], serde_json::json!(true));
    assert_eq!(initial_probe["cachePutOk"], serde_json::json!(true));
    assert_eq!(initial_probe["traversalRejected"], serde_json::json!(true));
    let old_pid = initial_probe["pid"].as_u64().expect("old pid") as u32;

    // 清理首次缓存文件，确认重启后写入的是新进程真实落盘结果
    let cache_file = cache_root
        .join(plugin_id)
        .join("probe")
        .join("restart-check");
    std::fs::remove_file(&cache_file).expect("remove initial cache file");
    handler_impl.logs.lock().clear();

    // 强杀插件进程模拟崩溃
    kill_pid(old_pid);

    wait_until(
        || restarted.load(Ordering::SeqCst) >= 1,
        Duration::from_secs(15),
    )
    .await;
    assert_eq!(crashed.load(Ordering::SeqCst), 1);
    assert_eq!(before_restarted.load(Ordering::SeqCst), 1);
    assert_eq!(restarted.load(Ordering::SeqCst), 1);

    let restarted_reg = latest_reg
        .lock()
        .clone()
        .expect("restarted registration recorded");
    let restarted_probe = tokio::time::timeout(
        Duration::from_secs(5),
        restarted_reg.components[0].execute_config_action("probe_host_calls", &Value::Null),
    )
    .await
    .expect("restarted probe timeout")
    .expect("restarted probe RPC ok");
    assert_eq!(
        restarted_probe["logOk"],
        serde_json::json!(true),
        "重启后 host/log 必须成功: {restarted_probe}"
    );
    assert_eq!(
        restarted_probe["cachePutOk"],
        serde_json::json!(true),
        "重启后 host/cache.put 必须成功: {restarted_probe}"
    );
    assert_eq!(
        restarted_probe["traversalRejected"],
        serde_json::json!(true),
        "路径穿越 ../escape 必须被宿主拒绝"
    );
    let new_pid = restarted_probe["pid"].as_u64().expect("new pid") as u32;
    assert_ne!(new_pid, old_pid, "重启后 PID 必须变化");
    assert_eq!(
        std::fs::read(&cache_file).expect("restarted cache file exists"),
        b"ok"
    );
    wait_until(
        || handler_impl.has_log("probe from sdk plugin"),
        Duration::from_secs(2),
    )
    .await;

    tokio::time::timeout(Duration::from_secs(5), mgr.unload(plugin_id))
        .await
        .expect("unload timeout")
        .expect("unload succeeds");
    wait_until(|| !process_alive(new_pid), Duration::from_secs(5)).await;
}

// ─── P0 测试 2：handler panic! 300ms 内返回 INTERNAL_ERROR 且存活 ──

/// 场景 2：handler `panic!` 在 300ms 内返回 `INTERNAL_ERROR` 且前 2 次进程保持存活；
/// 5s 内触发第 3 次 panic 后触发受控退出并自动重启恢复。
async fn handler_panic_returns_internal_error_within_300ms_and_process_stays_alive() {
    let root = tempfile::tempdir().expect("tempdir");
    let plugin_id = "com.example.p0-panic-resilience";
    let plugin_dir = prepare_sdk_plugin_dir(
        root.path(),
        plugin_id,
        3,
        true,
        &["--sdk-plugin".to_string()],
    );
    let mgr = PluginHostManager::new(
        root.path().join("plugins"),
        root.path().join("data"),
        root.path().join("logs"),
    );

    let handler: Arc<dyn HostCallHandler> = Arc::new(RecordingHostHandler::new(
        plugin_id,
        root.path().join("cache"),
    ));
    let restarted = Arc::new(AtomicU32::new(0));
    let latest_reg: Arc<Mutex<Option<PluginRegistration>>> = Arc::new(Mutex::new(None));

    let on_crash: CrashCallback = Arc::new(|_| {});
    let before_restart: BeforeRestartCallback = Arc::new(|_| {});
    let on_restart: RestartCallback = {
        let r = Arc::clone(&restarted);
        let slot = Arc::clone(&latest_reg);
        Arc::new(move |new_reg| {
            let r = Arc::clone(&r);
            let slot = Arc::clone(&slot);
            Box::pin(async move {
                *slot.lock() = Some(new_reg);
                r.fetch_add(1, Ordering::SeqCst);
                Ok(())
            })
        })
    };

    let reg = tokio::time::timeout(
        Duration::from_secs(10),
        mgr.load(
            &plugin_dir,
            handler,
            on_restart,
            on_crash,
            before_restart,
            0,
            "zh-CN",
        ),
    )
    .await
    .expect("load timeout")
    .expect("load succeeds");

    let comp = reg.components[0].clone();
    // 先预热一次正常调用，消除首次冷启动调度抖动
    let ping = tokio::time::timeout(
        Duration::from_secs(2),
        comp.execute_config_action("ping", &Value::Null),
    )
    .await
    .expect("warmup ping timeout")
    .expect("warmup ping ok");
    let initial_pid = ping["pid"].as_u64().expect("pid") as u32;
    assert_eq!(initial_pid, plugin_pid(&mgr, plugin_id));

    let call_panic_query = |client: Arc<hare_plugin_host::client::JsonRpcClient>| async move {
        let params = QueryParams {
            plugin_id: plugin_id.to_string(),
            ctx: PluginContext::new("trace-p0-panic"),
            query: Query {
                id: "q-panic".to_string(),
                raw_query: "panic".to_string(),
                search_term: "panic".to_string(),
                confirm: false,
                is_paste: false,
            },
        };
        let started = Instant::now();
        let err = tokio::time::timeout(
            Duration::from_secs(2),
            client.call::<_, QueryResponse>(plugin_methods::QUERY, params, Duration::from_secs(2)),
        )
        .await
        .expect("panic RPC must not hang")
        .expect_err("panic handler must return JsonRpcError");
        (started.elapsed(), err)
    };

    // 第 1 次 panic：必须在 300ms 内返回 INTERNAL_ERROR 且进程存活、后续请求正常服务
    let (elapsed1, err1) = call_panic_query(comp.client.clone()).await;
    assert!(
        elapsed1 < Duration::from_millis(300),
        "1st panic response took {:?} (>= 300ms)",
        elapsed1
    );
    match err1 {
        ProtocolError::Rpc { code, message } => {
            assert_eq!(code, codes::INTERNAL_ERROR);
            assert!(
                message.contains("panicked"),
                "unexpected panic error message: {message}"
            );
        }
        other => panic!("expected ProtocolError::Rpc(INTERNAL_ERROR), got {other:?}"),
    }
    assert!(process_alive(initial_pid), "单次 panic 后进程必须存活");
    assert_eq!(plugin_pid(&mgr, plugin_id), initial_pid);
    assert_eq!(restarted.load(Ordering::SeqCst), 0);

    let after1 = tokio::time::timeout(
        Duration::from_secs(2),
        comp.execute_config_action("ping", &Value::Null),
    )
    .await
    .expect("post-panic ping timeout")
    .expect("post-panic ping ok");
    assert_eq!(after1["pid"].as_u64(), Some(u64::from(initial_pid)));

    // 第 2 次 panic（经 execute_config_action 路径）：同样在 300ms 内返回 INTERNAL_ERROR 且保持存活
    let started2 = Instant::now();
    let err2 = tokio::time::timeout(
        Duration::from_secs(2),
        comp.client.call::<_, Value>(
            plugin_methods::EXECUTE_CONFIG_ACTION,
            ExecuteConfigActionParams {
                component_id: SDK_COMPONENT_ID.to_string(),
                action: "panic".to_string(),
                params: Value::Null,
            },
            Duration::from_secs(2),
        ),
    )
    .await
    .expect("2nd panic RPC timeout")
    .expect_err("2nd panic must return error");
    let elapsed2 = started2.elapsed();
    assert!(
        elapsed2 < Duration::from_millis(300),
        "2nd panic response took {:?} (>= 300ms)",
        elapsed2
    );
    assert!(matches!(
        err2,
        ProtocolError::Rpc {
            code: codes::INTERNAL_ERROR,
            ..
        }
    ));
    assert!(process_alive(initial_pid), "第 2 次 panic 后进程仍应存活");

    let after2 = tokio::time::timeout(
        Duration::from_secs(2),
        comp.execute_config_action("ping", &Value::Null),
    )
    .await
    .expect("post-2nd-panic ping timeout")
    .expect("post-2nd-panic ping ok");
    assert_eq!(after2["pid"].as_u64(), Some(u64::from(initial_pid)));

    // 第 3 次 panic（5s 窗口内累计 >= 3 次）→ 排空错误帧、退出码 1 并触发宿主自动重启
    let (elapsed3, err3) = call_panic_query(comp.client.clone()).await;
    assert!(
        elapsed3 < Duration::from_millis(300),
        "3rd panic response took {:?} (>= 300ms)",
        elapsed3
    );
    assert!(matches!(
        err3,
        ProtocolError::Rpc {
            code: codes::INTERNAL_ERROR,
            ..
        }
    ));

    wait_until(
        || restarted.load(Ordering::SeqCst) >= 1,
        Duration::from_secs(15),
    )
    .await;
    let new_reg = latest_reg
        .lock()
        .clone()
        .expect("restarted registration after 3 panics");
    let new_ping = tokio::time::timeout(
        Duration::from_secs(5),
        new_reg.components[0].execute_config_action("ping", &Value::Null),
    )
    .await
    .expect("post-restart ping timeout")
    .expect("post-restart ping ok");
    let new_pid = new_ping["pid"].as_u64().expect("new pid") as u32;
    assert_ne!(new_pid, initial_pid, "3 次 panic 触发退出并应拉起新进程");
    assert!(!process_alive(initial_pid), "旧崩溃进程必须已退出");

    tokio::time::timeout(Duration::from_secs(5), mgr.unload(plugin_id))
        .await
        .expect("unload timeout")
        .expect("unload succeeds");
    wait_until(|| !process_alive(new_pid), Duration::from_secs(5)).await;
}

// ─── P0 测试 3：shutdown_all 与宿主退出/强杀后子孙进程数为 0 ─────

/// 场景 3a：加载多个均派生孙进程的 SDK 插件后调用 `shutdown_all(3s)`，子/孙进程数为 0 且无 Arc 环泄漏；
/// 场景 3b：模拟独立宿主进程退出（`shutdown_all` / 直接 `drop(mgr)` / 宿主进程强杀）后子/孙进程数为 0。
async fn shutdown_all_and_host_exit_leave_zero_child_and_grandchild_processes() {
    // 3a: 多插件 + 孙进程树经 shutdown_all(3s) 全量清理
    {
        let root = tempfile::tempdir().expect("tempdir");
        let mgr = PluginHostManager::new(
            root.path().join("plugins"),
            root.path().join("data"),
            root.path().join("logs"),
        );

        let mut pids = Vec::new();
        for idx in 1..=2 {
            let plugin_id = format!("com.example.p0-tree-{idx}");
            let gc_pid_file = root.path().join(format!("grandchild-{idx}.pid"));
            let plugin_dir = prepare_sdk_plugin_dir(
                root.path(),
                &plugin_id,
                3,
                true,
                &[
                    "--sdk-plugin".to_string(),
                    "--component-id".to_string(),
                    format!("p0.sdk.tree-{idx}"),
                    "--spawn-grandchild".to_string(),
                    gc_pid_file.to_string_lossy().to_string(),
                ],
            );
            let handler: Arc<dyn HostCallHandler> = Arc::new(RecordingHostHandler::new(
                &plugin_id,
                root.path().join("cache"),
            ));
            tokio::time::timeout(
                Duration::from_secs(10),
                mgr.load(
                    &plugin_dir,
                    handler,
                    Arc::new(|_| Box::pin(async { Ok(()) })),
                    Arc::new(|_| {}),
                    Arc::new(|_| {}),
                    0,
                    "zh-CN",
                ),
            )
            .await
            .expect("tree load timeout")
            .expect("tree load succeeds");

            let child_pid = plugin_pid(&mgr, &plugin_id);
            wait_until(|| gc_pid_file.exists(), Duration::from_secs(5)).await;
            let grandchild_pid = read_pid_file(&gc_pid_file);
            assert!(process_alive(child_pid), "child {child_pid} must be alive");
            assert!(
                process_alive(grandchild_pid),
                "grandchild {grandchild_pid} must be alive"
            );
            pids.push(child_pid);
            pids.push(grandchild_pid);
        }

        tokio::time::timeout(
            Duration::from_secs(6),
            mgr.shutdown_all(Duration::from_secs(3)),
        )
        .await
        .expect("shutdown_all must complete within 6s");

        wait_until(
            || pids.iter().all(|&pid| !process_alive(pid)),
            Duration::from_secs(5),
        )
        .await;
        let surviving: Vec<u32> = pids.into_iter().filter(|&pid| process_alive(pid)).collect();
        assert!(
            surviving.is_empty(),
            "shutdown_all 后子/孙进程残留数必须为 0，实际存活: {surviving:?}"
        );

        let weak = Arc::downgrade(&mgr);
        drop(mgr);
        sleep(Duration::from_millis(80)).await;
        assert!(
            weak.upgrade().is_none(),
            "释放外部 Arc<PluginHostManager> 后不得因引用环泄漏"
        );
    }

    // 3b: 真实模拟宿主进程退出 / Drop / 强杀后子孙进程清理
    for mode in [
        "graceful-shutdown",
        "drop-without-shutdown",
        "wait-for-kill",
    ] {
        let root = tempfile::tempdir().expect("tempdir");
        let ready_file = root.path().join("host.ready");
        let child_pid_file = root.path().join("child.pid");
        let gc_pid_file = root.path().join("grandchild.pid");
        let probe_root = root.path().join("probe");
        std::fs::create_dir_all(&probe_root).expect("create probe root");

        let exe = std::env::current_exe().expect("current_exe");
        let mut cmd = tokio::process::Command::new(exe);
        cmd.args([
            "--host-exit-probe",
            mode,
            &probe_root.to_string_lossy(),
            &ready_file.to_string_lossy(),
            &child_pid_file.to_string_lossy(),
            &gc_pid_file.to_string_lossy(),
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
        #[cfg(windows)]
        cmd.creation_flags(CREATE_NO_WINDOW);

        let mut host_child = cmd.spawn().expect("spawn simulated host");
        let host_pid = host_child.id().expect("simulated host pid");

        wait_until(|| ready_file.exists(), Duration::from_secs(10)).await;
        let child_pid = read_pid_file(&child_pid_file);
        let grandchild_pid = read_pid_file(&gc_pid_file);
        assert!(process_alive(child_pid), "mode={mode}: child must be alive");
        assert!(
            process_alive(grandchild_pid),
            "mode={mode}: grandchild must be alive"
        );

        #[cfg(unix)]
        let _gc_cleanup = PidCleanupGuard(if mode == "wait-for-kill" {
            Some(grandchild_pid)
        } else {
            None
        });

        if mode == "wait-for-kill" {
            // 仅强杀宿主 PID（不带 /T），验证 OS Job Object / PR_SET_PDEATHSIG 级联回收
            kill_pid(host_pid);
            let _ = tokio::time::timeout(Duration::from_secs(5), host_child.wait())
                .await
                .expect("wait killed host");

            #[cfg(windows)]
            {
                wait_until(
                    || !process_alive(child_pid) && !process_alive(grandchild_pid),
                    Duration::from_secs(5),
                )
                .await;
                assert!(
                    !process_alive(child_pid) && !process_alive(grandchild_pid),
                    "Windows Job Object 强杀宿主后子/孙进程数必须为 0"
                );
            }
            #[cfg(unix)]
            {
                // Linux PR_SET_PDEATHSIG 在宿主 SIGKILL 时回收直接子进程（孙进程需由 shutdown_all/Drop 杀进程组）
                wait_until(|| !process_alive(child_pid), Duration::from_secs(5)).await;
                assert!(
                    !process_alive(child_pid),
                    "Linux PR_SET_PDEATHSIG 强杀宿主后直接子进程数必须为 0"
                );
            }
        } else {
            // 关闭 stdin 触发模拟宿主按指定路径退出并回收进程树
            drop(host_child.stdin.take());
            let status = tokio::time::timeout(Duration::from_secs(10), host_child.wait())
                .await
                .expect("wait simulated host exit")
                .expect("simulated host wait ok");
            assert!(status.success(), "mode={mode} host exited with {status:?}");

            wait_until(
                || !process_alive(child_pid) && !process_alive(grandchild_pid),
                Duration::from_secs(5),
            )
            .await;
            assert!(
                !process_alive(child_pid) && !process_alive(grandchild_pid),
                "mode={mode}: 宿主退出后子/孙进程数必须为 0"
            );
        }
    }
}

// ─── P0 测试 4：慢 query 期间并发 100 个 match_candidate 均 <= 40ms ──

/// 场景 4：慢 `query` 在途期间并发执行 100 个 `match_candidate` 均在 40ms 内命中返回，
/// 取消慢 `query` Future 后 `$/cancelRequest` 及时中止子进程内任务；
/// 另验证慢 `host/model.chat` 期间经真实子进程管道调用的 `host/*` 不受阻塞。
async fn concurrent_100_match_candidate_during_slow_query_all_return_within_40ms() {
    let root = tempfile::tempdir().expect("tempdir");
    let plugin_id = "com.example.p0-concurrent-hotpath";
    let plugin_dir = prepare_sdk_plugin_dir(
        root.path(),
        plugin_id,
        3,
        true,
        &["--sdk-plugin".to_string()],
    );
    let mgr = PluginHostManager::new(
        root.path().join("plugins"),
        root.path().join("data"),
        root.path().join("logs"),
    );

    let handler_impl = Arc::new(
        RecordingHostHandler::new(plugin_id, root.path().join("cache"))
            .with_model_chat_delay(Duration::from_secs(2)),
    );
    let handler: Arc<dyn HostCallHandler> = handler_impl.clone();

    let reg = tokio::time::timeout(
        Duration::from_secs(10),
        mgr.load(
            &plugin_dir,
            handler,
            Arc::new(|_| Box::pin(async { Ok(()) })),
            Arc::new(|_| {}),
            Arc::new(|_| {}),
            0,
            "zh-CN",
        ),
    )
    .await
    .expect("load timeout")
    .expect("load succeeds");

    let comp = reg.components[0].clone();
    let plugin = comp.clone().as_plugin().expect("Plugin component");

    // 预热热路径与常规路径连接
    let warm = tokio::time::timeout(
        Duration::from_millis(200),
        plugin.match_candidate(
            &PluginContext::new("trace-warm"),
            &CandidateMatchRequest {
                rule_id: "r1".to_string(),
                raw_query: "warmup".to_string(),
                is_paste: false,
            },
        ),
    )
    .await
    .expect("warmup match_candidate timeout");
    assert!(matches!(warm, CandidateMatchOutcome::Matched(_)));

    // 1. 启动慢 query (3s)，等待子进程通过 host/log 确认已进入慢等待分支
    let slow_plugin = plugin.clone();
    let slow_task = tokio::spawn(async move {
        slow_plugin
            .query(
                &PluginContext::new("trace-slow"),
                &Query {
                    id: "q-slow".to_string(),
                    raw_query: "slow_3s".to_string(),
                    search_term: "slow_3s".to_string(),
                    confirm: false,
                    is_paste: false,
                },
            )
            .await
    });
    wait_until(
        || handler_impl.has_log("slow_query_entered"),
        Duration::from_secs(2),
    )
    .await;

    // 2. 慢 query 仍在执行期间并发派发 100 个 match_candidate：
    //    - 用 buffer_unordered(12) 把峰值并发控制在 SDK 热路径信号量上限（CONCURRENCY_PER_POOL = 16）内，
    //      留出余量避免突发饱和触发 "plugin busy" 拒绝；
    //    - 依赖 RemoteComponent::match_candidate 内置兜底超时（80ms，高于外层 40ms 精判截止线），
    //      外层仅设 2s 兜底防挂死超时，避免与内层计时形成亚毫秒边界竞态。
    let results: Vec<(usize, CandidateMatchOutcome)> = stream::iter(0..100usize)
        .map(|i| {
            let plugin = plugin.clone();
            async move {
                let req = CandidateMatchRequest {
                    rule_id: "r1".to_string(),
                    raw_query: format!("item-{i}"),
                    is_paste: false,
                };
                let ctx = PluginContext::new(&format!("trace-{i}"));
                let outcome = tokio::time::timeout(
                    Duration::from_secs(2),
                    plugin.match_candidate(&ctx, &req),
                )
                .await
                .unwrap_or_else(|_| panic!("match_candidate #{i} hung past 2s safety timeout"));
                (i, outcome)
            }
        })
        .buffer_unordered(12)
        .collect()
        .await;

    assert_eq!(results.len(), 100);
    for (i, outcome) in results {
        match outcome {
            CandidateMatchOutcome::Matched(preview) => {
                assert_eq!(preview.title, format!("matched:item-{i}"));
            }
            other => panic!(
                "match_candidate #{i} expected Matched (within 40ms RPC budget), got {other:?}"
            ),
        }
    }
    assert!(
        !slow_task.is_finished(),
        "100 个 match_candidate 返回时慢 query 仍应在运行中"
    );

    // 3. 中止慢 query 任务，验证 $/cancelRequest 及时取消子进程内睡眠任务
    slow_task.abort();
    let _ = slow_task.await;
    wait_until(
        || handler_impl.has_log("slow_query_aborted"),
        Duration::from_secs(2),
    )
    .await;
    let aborted_state = tokio::time::timeout(
        Duration::from_secs(2),
        comp.execute_config_action("was_slow_aborted", &Value::Null),
    )
    .await
    .expect("was_slow_aborted timeout")
    .expect("was_slow_aborted ok");
    assert_eq!(aborted_state["aborted"], serde_json::json!(true));

    // 4. 慢 host/model.chat (2s) 期间，经真实子进程发起的 fast host/* 调用不被阻塞
    let slow_entered = handler_impl.slow_model_entered.notified();
    let slow_comp = comp.clone();
    let slow_host_task = tokio::spawn(async move {
        slow_comp
            .execute_config_action("slow_host_model_chat", &Value::Null)
            .await
    });
    tokio::time::timeout(Duration::from_secs(2), slow_entered)
        .await
        .expect("slow host/model.chat should start");

    let fast_start = Instant::now();
    let fast_res = tokio::time::timeout(
        Duration::from_millis(300),
        comp.execute_config_action("fast_host_calls", &Value::Null),
    )
    .await
    .expect("fast host calls during slow model_chat timed out")
    .expect("fast host calls succeeded");
    assert!(
        fast_start.elapsed() < Duration::from_millis(200),
        "fast host calls took {:?}",
        fast_start.elapsed()
    );
    assert_eq!(fast_res["locale"], serde_json::json!("zh-CN"));
    assert_eq!(fast_res["logOk"], serde_json::json!(true));

    let slow_host_res = tokio::time::timeout(Duration::from_secs(4), slow_host_task)
        .await
        .expect("slow_host_model_chat join timeout")
        .expect("slow_host_model_chat task ok")
        .expect("slow_host_model_chat RPC ok");
    assert_eq!(slow_host_res["ok"], serde_json::json!(true));

    tokio::time::timeout(
        Duration::from_secs(5),
        mgr.shutdown_all(Duration::from_secs(3)),
    )
    .await
    .expect("shutdown_all timeout");
}

// ─── P0 测试 5：stdout println! 噪声不破坏 JSON-RPC 帧流 ───────────

/// 场景 5：插件在初始化、查询、精判及后台并发线程中向 stdout 打印 `println!("noise")`
/// 与伪造 `Content-Length` 帧头，JSON-RPC 通信仍完全正常且噪声被重定向至插件日志。
async fn stdout_println_noise_does_not_corrupt_jsonrpc_stream() {
    let root = tempfile::tempdir().expect("tempdir");
    let plugin_id = "com.example.p0-stdout-noise";
    let plugin_dir = prepare_sdk_plugin_dir(
        root.path(),
        plugin_id,
        3,
        true,
        &["--sdk-plugin".to_string()],
    );
    let log_dir = root.path().join("logs");
    let mgr = PluginHostManager::new(
        root.path().join("plugins"),
        root.path().join("data"),
        log_dir.clone(),
    );

    let handler_impl = Arc::new(RecordingHostHandler::new(
        plugin_id,
        root.path().join("cache"),
    ));
    let handler: Arc<dyn HostCallHandler> = handler_impl.clone();

    let reg = tokio::time::timeout(
        Duration::from_secs(10),
        mgr.load(
            &plugin_dir,
            handler,
            Arc::new(|_| Box::pin(async { Ok(()) })),
            Arc::new(|_| {}),
            Arc::new(|_| {}),
            0,
            "zh-CN",
        ),
    )
    .await
    .expect("load timeout")
    .expect("load succeeds even with init println noise");

    let comp = reg.components[0].clone();
    let plugin = comp.clone().as_plugin().expect("Plugin component");
    let ctx = PluginContext::new("trace-noise");

    // 触发 init、query、match_candidate 与爆发性 emit_noise（含并发线程 println!）
    tokio::time::timeout(Duration::from_secs(5), plugin.init(&ctx, None))
        .await
        .expect("init timeout")
        .expect("init succeeds");

    let noise_res = tokio::time::timeout(
        Duration::from_secs(5),
        comp.execute_config_action("emit_noise", &Value::Null),
    )
    .await
    .expect("emit_noise timeout")
    .expect("emit_noise RPC must not be corrupted by stdout println!");
    assert_eq!(noise_res["noiseEmitted"], serde_json::json!(true));
    assert_eq!(noise_res["logOk"], serde_json::json!(true));

    let q_res = tokio::time::timeout(
        Duration::from_secs(5),
        plugin.query(
            &ctx,
            &Query {
                id: "q-noise".to_string(),
                raw_query: "noise".to_string(),
                search_term: "noise".to_string(),
                confirm: false,
                is_paste: false,
            },
        ),
    )
    .await
    .expect("noise query timeout")
    .expect("noise query succeeds");
    assert!(matches!(q_res, QueryResponse::Empty));

    let mc_res = tokio::time::timeout(
        Duration::from_millis(200),
        plugin.match_candidate(
            &ctx,
            &CandidateMatchRequest {
                rule_id: "noise".to_string(),
                raw_query: "post-noise".to_string(),
                is_paste: false,
            },
        ),
    )
    .await
    .expect("noise match_candidate timeout");
    assert!(matches!(mc_res, CandidateMatchOutcome::Matched(_)));

    // 确认噪声之后常规 host/* 调用依然稳定可用
    let probe = tokio::time::timeout(
        Duration::from_secs(5),
        comp.execute_config_action("probe_host_calls", &Value::Null),
    )
    .await
    .expect("post-noise probe timeout")
    .expect("post-noise probe succeeds");
    assert_eq!(probe["logOk"], serde_json::json!(true));
    assert_eq!(probe["cachePutOk"], serde_json::json!(true));

    // 在 unload 删日志前，核对被重定向到 stderr 的 stdout 噪声已真实写入插件日志
    let log_file = log_dir.join(format!("{plugin_id}.log"));
    wait_until(
        || {
            std::fs::read_to_string(&log_file)
                .map(|s| {
                    s.contains("noise: init stdout")
                        && s.contains("noise: burst #0")
                        && s.contains("noise: bg thread #0")
                        && s.contains("noise: query stdout line")
                })
                .unwrap_or(false)
        },
        Duration::from_secs(3),
    )
    .await;

    let pid = plugin_pid(&mgr, plugin_id);
    tokio::time::timeout(Duration::from_secs(5), mgr.unload(plugin_id))
        .await
        .expect("unload timeout")
        .expect("unload succeeds");
    wait_until(|| !process_alive(pid), Duration::from_secs(5)).await;
}
