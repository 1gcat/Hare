//! 崩溃重启与生命周期集成测试插件（fixture）的可执行体。
//!
//! 本二进制是 `tests/fixtures/crash-restart-plugin/manifest.toml` 声明的
//! `runtime.command` 产物：以 LSP Content-Length 帧在 stdio 上响应宿主的
//! `plugin/*` RPC，供 `hare-plugin-host` 与 `hare-core` 的集成测试复用。
//! 通过命令行参数按需切换组件 ID、初始化失败注入、配置 schema、PID 日志、
//! 多组件模式及宿主回调探测行为；不作为产品二进制发布。

use std::io::{BufRead, BufReader, Write};
use std::path::Path;
use std::process::Stdio;

use hare_plugin_api::config::{FieldUiMetadata, SchemaNode, SettingDefinition, WidgetHint};
use hare_plugin_protocol::codec::encode_frame;
use hare_plugin_protocol::error::JsonRpcError;
use hare_plugin_protocol::jsonrpc::{Message, Request, RequestId, Response};
use hare_plugin_protocol::methods::{host as host_methods, plugin as plugin_methods};
use hare_plugin_protocol::PROTOCOL_VERSION;

/// 本 fixture 默认声明的组件 id（测试依赖它构造冲突场景）。
pub const FIXTURE_COMPONENT_ID: &str = "fixture.hello";

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if let Some(pos) = args.iter().position(|a| a == "--grandchild-sleep") {
        if let Some(pid_file) = args.get(pos + 1) {
            let tmp_path = format!("{pid_file}.tmp");
            let _ = std::fs::write(&tmp_path, format!("{}\n", std::process::id()));
            let _ = std::fs::rename(&tmp_path, pid_file);
        }
        std::thread::sleep(std::time::Duration::from_secs(60));
        return;
    }

    if let Some(pos) = args.iter().position(|a| a == "--spawn-grandchild") {
        if let Some(pid_file) = args.get(pos + 1) {
            if let Ok(exe) = std::env::current_exe() {
                let _ = std::process::Command::new(exe)
                    .args(["--grandchild-sleep", pid_file])
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .spawn();
            }
        }
    }

    let component_id =
        flag_value(&args, "--component-id").unwrap_or_else(|| FIXTURE_COMPONENT_ID.to_string());
    let hang_init_marker = flag_value(&args, "--hang-init-on-marker");
    let hang_discover_marker = flag_value(&args, "--hang-discover-on-marker");
    let fail_init_marker = flag_value(&args, "--fail-init-on-marker");
    let fail_init = args.iter().any(|a| a == "--fail-init");
    let with_settings = args.iter().any(|a| a == "--with-settings");
    let pid_log = flag_value(&args, "--pid-log");
    let multi_enabled_log = flag_value(&args, "--multi-component");
    let mut stored_settings = serde_json::json!({ "apiKey": "" });

    let stdin = std::io::stdin();
    let mut input = BufReader::new(stdin.lock());
    let stdout = std::io::stdout();
    let mut output = stdout.lock();

    while let Some(body) = read_frame_sync(&mut input) {
        let request: Request = match serde_json::from_slice(&body) {
            Ok(req) => req,
            Err(_) => continue,
        };

        if request.method == plugin_methods::INITIALIZE {
            if let Some(ref path) = pid_log {
                if let Ok(mut f) = std::fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(path)
                {
                    let _ = writeln!(f, "{}", std::process::id());
                }
            }
            if let Some(marker) = hang_init_marker.as_deref() {
                if wait_on_marker_until_eof(marker, &mut input) {
                    return;
                }
            }
        } else if request.method == plugin_methods::GET_COMPONENTS {
            if let Some(marker) = hang_discover_marker.as_deref() {
                if wait_on_marker_until_eof(marker, &mut input) {
                    return;
                }
            }
        }

        let should_fail_init = fail_init
            || fail_init_marker
                .as_deref()
                .is_some_and(|marker| Path::new(marker).exists());
        let response = if request.method == plugin_methods::INIT && should_fail_init {
            Response::err(
                request.id.clone(),
                JsonRpcError::new(-32000, "simulated plugin/init failure"),
            )
        } else if request.method == plugin_methods::ON_ENABLED_CHANGED {
            if let Some(ref path) = multi_enabled_log {
                let params_val: serde_json::Value =
                    hare_plugin_protocol::parse_raw(request.params.as_deref()).unwrap_or_default();
                let comp_id = params_val
                    .get("componentId")
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                let enabled = params_val
                    .get("enabled")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                if let Ok(mut f) = std::fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(path)
                {
                    let _ = writeln!(f, "{comp_id}={enabled}");
                }
            }
            Response::ok(request.id.clone(), None)
        } else if request.method == plugin_methods::GET_SETTINGS_SCHEMA && with_settings {
            let schema = build_test_settings_schema();
            Response::with_result(request.id.clone(), &schema).unwrap()
        } else if request.method == plugin_methods::GET_SETTINGS && with_settings {
            Response::with_result(request.id.clone(), &stored_settings).unwrap()
        } else if request.method == plugin_methods::APPLY_SETTINGS && with_settings {
            if let Ok(params) =
                hare_plugin_protocol::parse_raw::<serde_json::Value>(request.params.as_deref())
            {
                if let Some(settings) = params.get("settings") {
                    stored_settings = settings.clone();
                }
            }
            Response::with_result(request.id.clone(), &serde_json::json!({})).unwrap()
        } else if request.method == plugin_methods::EXECUTE_CONFIG_ACTION {
            let action =
                hare_plugin_protocol::parse_raw::<serde_json::Value>(request.params.as_deref())
                    .ok()
                    .and_then(|v| v.get("action").and_then(|a| a.as_str()).map(str::to_string));
            match action.as_deref() {
                Some("probe_host_calls") => {
                    handle_probe_host_calls(&request, &mut input, &mut output)
                }
                Some("set_test_timer") => handle_set_test_timer(&request, &mut input, &mut output),
                _ => handle(&request, &component_id, multi_enabled_log.is_some()),
            }
        } else {
            handle(&request, &component_id, multi_enabled_log.is_some())
        };

        if !write_message(&mut output, &Message::Response(response)) {
            return;
        }
    }
}

/// 构造 `--with-settings` 模式使用的最小文本配置项 schema（字段 `apiKey`）。
///
/// 参数：无。
/// 返回：单字段 `SettingDefinition` 列表。
fn build_test_settings_schema() -> Vec<SettingDefinition> {
    let mut schema = SchemaNode::string();
    schema.default = Some(serde_json::json!(""));
    vec![SettingDefinition {
        key: "apiKey".to_string(),
        schema,
        ui: FieldUiMetadata {
            pointer: "/apiKey".to_string(),
            label: "API Key".to_string(),
            description: "test api key".to_string(),
            note: None,
            group: None,
            order: 0,
            visible: true,
            read_only: false,
            sensitive: false,
            visible_when: None,
            widget: Some(WidgetHint::Text),
            action: None,
            detail_action: None,
            drop: None,
        },
    }]
}

/// 从同步 BufRead 读取一条完整的 LSP Content-Length 帧体。
fn read_frame_sync(input: &mut impl BufRead) -> Option<Vec<u8>> {
    let mut content_length = None;
    loop {
        let mut line = String::new();
        match input.read_line(&mut line) {
            Ok(0) | Err(_) => return None,
            Ok(_) => {}
        }
        let trimmed = line.trim_end();
        if trimmed.is_empty() {
            break;
        }
        if let Some(rest) = trimmed.split_once(':') {
            if rest.0.trim().eq_ignore_ascii_case("content-length") {
                if let Ok(value) = rest.1.trim().parse::<usize>() {
                    content_length = Some(value);
                }
            }
        }
    }
    let len = content_length?;
    let mut body = vec![0u8; len];
    input.read_exact(&mut body).ok()?;
    Some(body)
}

/// 将 JSON-RPC 消息编码为 LSP 帧并 flush 到 stdout。
fn write_message(output: &mut impl Write, msg: &Message) -> bool {
    let Ok(payload) = serde_json::to_vec(msg) else {
        return false;
    };
    let frame = encode_frame(&payload);
    output.write_all(&frame).is_ok() && output.flush().is_ok()
}

/// 反向发起一次 `host/log` 与一次 `host/cache.put`，等待宿主响应并汇总结果与当前进程 PID。
fn handle_probe_host_calls(
    request: &Request,
    input: &mut impl BufRead,
    output: &mut impl Write,
) -> Response {
    let (log_ok, log_err) = call_host_sync(
        input,
        output,
        9001,
        host_methods::LOG,
        serde_json::json!({
            "level": "info",
            "message": "probe from fixture plugin",
        }),
    );
    let (cache_ok, cache_err) = call_host_sync(
        input,
        output,
        9002,
        host_methods::CACHE_PUT,
        serde_json::json!({
            "domain": "probe",
            "key": "restart-check",
            "bytesB64": "b2s=",
        }),
    );

    Response::with_result(
        request.id.clone(),
        &serde_json::json!({
            "pid": std::process::id(),
            "logOk": log_ok,
            "logError": log_err,
            "cachePutOk": cache_ok,
            "cachePutError": cache_err,
        }),
    )
    .unwrap()
}

/// 反向发起一次 30 秒超时定时器注册（`host/timer.set_timeout`），用于触发崩溃恢复期的 `cancel_timer` 竞态窗口。
///
/// 参数：`request` - 原始动作请求；`input`/`output` - 与宿主通信的 stdio 帧流。
/// 返回：包含 `pid`、`timerOk` 与 `timerError` 的 JSON-RPC 响应。
fn handle_set_test_timer(
    request: &Request,
    input: &mut impl BufRead,
    output: &mut impl Write,
) -> Response {
    let (timer_ok, timer_err) = call_host_sync(
        input,
        output,
        9103,
        host_methods::TIMER_SET_TIMEOUT,
        serde_json::json!({ "delayMs": 30000 }),
    );
    Response::with_result(
        request.id.clone(),
        &serde_json::json!({
            "pid": std::process::id(),
            "timerOk": timer_ok,
            "timerError": timer_err,
        }),
    )
    .unwrap()
}

/// 发送单条 `host/*` 请求并阻塞等待同 ID 响应。
fn call_host_sync(
    input: &mut impl BufRead,
    output: &mut impl Write,
    id: u64,
    method: &str,
    params: serde_json::Value,
) -> (bool, Option<String>) {
    let req =
        Message::Request(Request::with_params(RequestId::Number(id), method, &params).unwrap());
    if !write_message(output, &req) {
        return (false, Some("failed to write host request".to_string()));
    }
    while let Some(body) = read_frame_sync(input) {
        if let Ok(Message::Response(resp)) = serde_json::from_slice::<Message>(&body) {
            if resp.id == RequestId::Number(id) {
                return match resp.error {
                    None => (true, None),
                    Some(err) => (false, Some(err.message)),
                };
            }
        }
    }
    (
        false,
        Some("stdin closed while waiting for host response".to_string()),
    )
}

/// 从命令行参数读取指定标志后的字符串值。
fn flag_value(args: &[String], flag: &str) -> Option<String> {
    args.iter()
        .position(|a| a == flag)
        .and_then(|pos| args.get(pos + 1))
        .cloned()
}

/// 若标志文件存在，则原子写入 `<marker>.entered`（记录当前 PID）并阻塞读取 stdin 直到 EOF。
/// 返回 `true` 表示触发了等待且 stdin 已关闭（应直接退出）。
fn wait_on_marker_until_eof(marker: &str, input: &mut impl BufRead) -> bool {
    if !Path::new(marker).exists() {
        return false;
    }
    let entered = format!("{marker}.entered");
    let tmp = format!("{entered}.tmp");
    let _ = std::fs::write(&tmp, format!("{}\n", std::process::id()));
    let _ = std::fs::rename(&tmp, &entered);
    while read_frame_sync(input).is_some() {}
    true
}

/// 按请求方法与模式构造标准 JSON-RPC 响应。
///
/// 参数：`request` - 宿主发来的 JSON-RPC 请求；`component_id` - 单组件模式声明的组件 ID；
///       `multi_component` - 是否返回 `core.multi.plugin` + `core.multi.exec` 双组件。
/// 返回：对应方法的成功响应；未支持的方法返回 `METHOD_NOT_FOUND`。
fn handle(request: &Request, component_id: &str, multi_component: bool) -> Response {
    let result = match request.method.as_str() {
        plugin_methods::INITIALIZE => serde_json::json!({
            "protocolVersion": PROTOCOL_VERSION,
        }),
        plugin_methods::GET_COMPONENTS => {
            if multi_component {
                serde_json::json!([
                    {
                        "componentId": "core.multi.plugin",
                        "componentName": "Multi Plugin",
                        "componentDescription": "multi plugin probe",
                        "componentType": "Plugin",
                        "kind": { "type": "plugin" },
                        "priority": 50,
                    },
                    {
                        "componentId": "core.multi.exec",
                        "componentName": "Multi Exec",
                        "componentDescription": "multi exec probe",
                        "componentType": "ActionExecutor",
                        "kind": { "type": "action_executor", "targetTypes": ["Path"] },
                        "priority": 50,
                    }
                ])
            } else {
                serde_json::json!([{
                    "componentId": component_id,
                    "componentName": "Fixture Hello",
                    "componentDescription": "crash restart integration test fixture",
                    "componentType": "Plugin",
                    "kind": { "type": "plugin" },
                    "priority": 50,
                }])
            }
        }
        plugin_methods::GET_SETTINGS_SCHEMA => serde_json::json!([]),
        plugin_methods::GET_SETTINGS => serde_json::json!({}),
        plugin_methods::APPLY_SETTINGS => serde_json::json!({}),
        plugin_methods::VALIDATE_SETTINGS => serde_json::json!({}),
        plugin_methods::CONFIG_ACTIONS => serde_json::json!([]),
        plugin_methods::GET_DEFAULT_ENABLED => serde_json::json!(true),
        plugin_methods::SUPPORTED_TARGET_TYPES => serde_json::json!(["Path"]),
        plugin_methods::SUPPORTED_ACTIONS => serde_json::json!([{
            "id": "multi_open",
            "label": "Multi Open",
            "icon": { "type": "path", "value": "" },
            "isDefault": false,
            "shortcutKey": "",
            "entersSession": false,
            "keepWindowOpen": false
        }]),
        plugin_methods::SHUTDOWN => serde_json::Value::Null,
        other => {
            return Response::err(
                request.id.clone(),
                JsonRpcError::new(
                    hare_plugin_protocol::codes::METHOD_NOT_FOUND,
                    format!("fixture: unknown method {}", other),
                ),
            );
        }
    };
    Response::with_result(request.id.clone(), &result).unwrap()
}
