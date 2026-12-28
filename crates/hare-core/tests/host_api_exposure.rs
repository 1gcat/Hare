//! 宿主与插件双向能力暴露审计 —— 防止「协议/能力已在某一侧实现，却忘了在另一侧接线或漏配权限」。
//!
//! ## 约定（本审计的判据）
//!
//! 1. **宿主能力（`PluginHandle` → `host/*`）**：
//!    `PluginHandle`（`crates/plugin-api/src/host/plugin_handle.rs`）上的公开方法，
//!    除 `NO_HOST_COUNTERPART` 外，都必须完整覆盖三层：
//!    - 协议方法常量（`crates/plugin-protocol/src/methods.rs`：`pub mod host`）
//!    - 宿主分发分支（`crates/hare-core/src/plugin_framework/host_handler.rs` 调 `handle.<方法>`）
//!    - SDK 代理方法（`crates/plugin-sdk-rust/src/host_proxy.rs`）
//!    - `override_icon_cache` 位于 `NO_HOST_COUNTERPART`（仅内置组件可用），且**不得**出现在 `methods::host` 中。
//!
//! 2. **插件能力（`plugin/*` 双向对称）**：
//!    `crates/plugin-protocol/src/methods.rs` 中 `pub mod plugin` 的每个 `plugin/*` 常量
//!    （包含 P2 的 `SYNC_CANDIDATES`、`KEYWORD_OPTIMIZE_BATCH`、`KEYWORD_INJECT_BATCH` 等），
//!    必须在宿主侧（`RemoteComponent` / `process.rs` / `client.rs`）被调用，
//!    且必须在 SDK 侧（`crates/plugin-sdk-rust/src/runtime.rs`）被分发处理。
//!
//! 3. **`host/*` 权限归属全覆盖**：
//!    `methods::host` 的每个常量必须在 `host_handler.rs` 中有显式归属：
//!    要么在 `EXPECTED_HOST_PERMISSIONS` 中对应 8 类 `PluginPermission` 高危权限之一（且其 match 分支
//!    确实调用了 `require_permission(PluginPermission::<Perm>, ...)`），要么列入 `DEFAULT_OPEN_BASE_CAPABILITIES`
//!    默认开放基础能力白名单，防止后续新增高危 RPC 漏配权限门控。
//!
//! 4. **错误码映射覆盖**：
//!    校验 `crates/plugin-protocol/src/error.rs` 中的 3.0 协议错误码与
//!    `crates/plugin-sdk-rust/src/host_proxy.rs`（`From<JsonRpcError> for HostError`）及
//!    `host_handler.rs` 的权限/配额映射一致。
//!
//! 运行：`cargo test -p hare-core --test host_api_exposure`

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

// ============================ 清单（唯一需要人工维护的部分）============================

/// 不需要在宿主侧存在的例外（用户约定）。
///
/// - `new`：构造函数，没有 `self` 参数，不在本审计的方法集合内；
/// - `plugin_id`：插件身份元数据，进程内直接可取，无宿主能力可委托；
/// - `override_icon_cache`：协议 3.0 起收归内置组件专用，不再向第三方插件暴露 `host/icon.override_cache`。
const NO_HOST_COUNTERPART: &[&str] = &["plugin_id", "override_icon_cache"];

/// 必须在 `host_handler.rs` 中调用 `self.require_permission(PluginPermission::<variant>, ...)` 的高危 `host/*` 常量。
///
/// 第 2 项为 `PluginPermission` 枚举变体名（对应 manifest `[permissions].allow` 的 8 类高危权限）。
const EXPECTED_HOST_PERMISSIONS: &[(&str, &str)] = &[
    // shell
    ("SHELL_OPEN", "Shell"),
    ("SHELL_OPEN_FOLDER", "Shell"),
    ("SHELL_EXECUTE_COMMAND", "Shell"),
    // elevation
    ("SHELL_EXECUTE_ELEVATION", "Elevation"),
    // model
    ("MODEL_LIST", "Model"),
    ("MODEL_INFO", "Model"),
    ("MODEL_CHAT", "Model"),
    ("MODEL_STREAM_CHAT", "Model"),
    ("MODEL_EMBEDDING", "Model"),
    ("MODEL_SIMILARITY", "Model"),
    // clipboard
    ("CLIPBOARD_SET_TEXT", "Clipboard"),
    ("PARAMETER_RESOLVE", "Clipboard"),
    // window
    ("WINDOW_ACTIVATE_BY_PROCESS", "Window"),
    ("WINDOW_ACTIVATE_BY_PID", "Window"),
    ("WINDOW_ACTIVATE_BY_TITLE", "Window"),
    // apps
    ("APP_ENUMERATE", "Apps"),
    ("APP_LAUNCH", "Apps"),
    // events
    ("HOTKEY_SUBSCRIBE", "Events"),
    ("INSTALLATION_SUBSCRIBE", "Events"),
    ("FOCUS_SUBSCRIBE", "Events"),
    // path_external（其中 PATH_RESOLVE 对非 App* 目录触发 PathExternal 门控）
    ("PATH_RESOLVE", "PathExternal"),
    ("PATH_RESOLVE_LNK", "PathExternal"),
    ("PATH_LOCALIZED_NAMES", "PathExternal"),
    ("RESOURCE_UPLOAD", "PathExternal"),
];

/// 无需 `[permissions]` 声明、默认对插件开放的基础 `host/*` 能力白名单（受命名空间与配额约束）。
const DEFAULT_OPEN_BASE_CAPABILITIES: &[&str] = &[
    "LOG",
    "NOTIFY",
    "GET_LOCALE",
    "GET_THEME",
    "THEME_GET_SYSTEM",
    "PLATFORM_CAPABILITIES",
    "SDK_CONFIG_UPDATE",
    "ICON_GET",
    "ICON_EXTRACT",
    "ICON_REFRESH",
    "APP_ICON_PATH",
    "PARAMETER_COUNT_USER",
    "PARAMETER_HAS_SYSTEM",
    "RESOURCE_PUT",
    "RESOURCE_GET",
    "RESOURCE_DELETE",
    "RESOURCE_LIST",
    "CACHE_PUT",
    "CACHE_GET",
    "CACHE_DELETE",
    "CACHE_CLEANUP",
    "TIMER_SET_TIMEOUT",
    "TIMER_SET_INTERVAL",
    "TIMER_CANCEL",
    "TIMER_CANCEL_ALL",
    "HOTKEY_UNSUBSCRIBE",
    "INSTALLATION_UNSUBSCRIBE",
    "FOCUS_UNSUBSCRIBE",
    "MODEL_STREAM_CANCEL",
];

// ============================ 待审计源码路径 ============================

const PLUGIN_HANDLE_SRC: &str = "crates/plugin-api/src/host/plugin_handle.rs";
const PROTOCOL_METHODS_SRC: &str = "crates/plugin-protocol/src/methods.rs";
const PROTOCOL_MANIFEST_SRC: &str = "crates/plugin-protocol/src/manifest.rs";
const PROTOCOL_ERROR_SRC: &str = "crates/plugin-protocol/src/error.rs";
const HOST_HANDLER_SRC: &str = "crates/hare-core/src/plugin_framework/host_handler.rs";
const SDK_PROXY_SRC: &str = "crates/plugin-sdk-rust/src/host_proxy.rs";
const SDK_RUNTIME_SRC: &str = "crates/plugin-sdk-rust/src/runtime.rs";
const REMOTE_COMPONENT_SRC: &str = "crates/plugin-host/src/adapter/remote_component.rs";
const PLUGIN_PROCESS_SRC: &str = "crates/plugin-host/src/process.rs";
const PLUGIN_CLIENT_SRC: &str = "crates/plugin-host/src/client.rs";

/// 一次审计所需的全部源码输入（抽成结构体便于用合成变更自测每类漏检）。
struct Sources<'a> {
    handle: &'a str,
    protocol: &'a str,
    manifest: &'a str,
    error_defs: &'a str,
    handler: &'a str,
    proxy: &'a str,
    sdk_runtime: &'a str,
    remote_component: &'a str,
    plugin_process: &'a str,
    plugin_client: &'a str,
}

/// 解析后的各层符号集合，供断言与下限自检复用。
struct Parsed {
    handle_methods: BTreeSet<String>,
    protocol_host_methods: BTreeMap<String, String>,
    protocol_plugin_methods: BTreeMap<String, String>,
    manifest_permissions: BTreeSet<String>,
    protocol_error_codes: BTreeMap<String, i32>,
    dispatched: BTreeSet<String>,
    proxied: BTreeSet<String>,
    handler_calls: BTreeSet<String>,
    handler_arm_permissions: BTreeMap<String, BTreeSet<String>>,
    host_plugin_calls: BTreeSet<String>,
    sdk_plugin_handlers: BTreeSet<String>,
}

/// 执行全部审计规则，返回问题描述列表（空 = 通过）。
fn audit(sources: &Sources<'_>) -> Vec<String> {
    let parsed = parse(sources);
    let mut problems = Vec::new();

    // ── 一、host/* 三层暴露审计 ─────────────────────────────────────────

    // ① host/* 协议方法必须在 host_handler 有分发分支。
    let undispatched = diff(&parsed.protocol_host_methods, |k| {
        parsed.dispatched.contains(k)
    });
    if !undispatched.is_empty() {
        problems.push(format!(
            "以下 host/* 协议方法没有 host_handler 分发分支：\n{}",
            dump(&undispatched)
        ));
    }

    // ② host/* 协议方法必须有 SDK 代理（第三方插件才知道怎么调）。
    let no_proxy = diff(&parsed.protocol_host_methods, |k| {
        parsed.proxied.contains(k)
    });
    if !no_proxy.is_empty() {
        problems.push(format!(
            "以下 host/* 协议方法没有 SDK 代理方法（第三方插件无法调用）：\n{}\n\
             请补 crates/plugin-sdk-rust/src/host_proxy.rs 的代理方法。",
            dump(&no_proxy)
        ));
    }

    // ③ SDK 代理引用的 host:: 常量必须真实存在。
    let ghost_refs: BTreeSet<String> = parsed
        .proxied
        .iter()
        .filter(|n| !parsed.protocol_host_methods.contains_key(*n))
        .cloned()
        .collect();
    if !ghost_refs.is_empty() {
        problems.push(format!(
            "SDK 代理引用了协议里不存在的 host:: 常量：\n{}",
            dump(&ghost_refs)
        ));
    }

    // ④ 除 NO_HOST_COUNTERPART 外，PluginHandle 的公开方法必须被 host_handler 调用。
    let unexposed: BTreeSet<String> = parsed
        .handle_methods
        .iter()
        .filter(|name| {
            !NO_HOST_COUNTERPART.contains(&name.as_str()) && !parsed.handler_calls.contains(*name)
        })
        .cloned()
        .collect();
    if !unexposed.is_empty() {
        problems.push(format!(
            "以下 PluginHandle 方法在宿主侧不可达（host_handler 未调用 handle.<方法>）：\n{}\n\
             请补齐三层：host/* 协议方法 + 分发分支 + SDK 代理；\
             确属内置专用或元数据的例外须加进 NO_HOST_COUNTERPART 并写明理由。",
            dump(&unexposed)
        ));
    }

    // ⑤ NO_HOST_COUNTERPART 清单不得腐烂；且 override_icon_cache 必须仍在例外表且已从 methods::host 移除。
    let ghost_exceptions: BTreeSet<String> = NO_HOST_COUNTERPART
        .iter()
        .map(|n| n.to_string())
        .filter(|n| !parsed.handle_methods.contains(n))
        .collect();
    if !ghost_exceptions.is_empty() {
        problems.push(format!(
            "NO_HOST_COUNTERPART 里的名字在 PluginHandle 上已不存在，请删除：\n{}",
            dump(&ghost_exceptions)
        ));
    }
    let stale_exceptions: BTreeSet<String> = NO_HOST_COUNTERPART
        .iter()
        .map(|n| n.to_string())
        .filter(|n| parsed.handler_calls.contains(n))
        .collect();
    if !stale_exceptions.is_empty() {
        problems.push(format!(
            "NO_HOST_COUNTERPART 里的方法其实已可达，不该留在例外清单：\n{}",
            dump(&stale_exceptions)
        ));
    }
    if !NO_HOST_COUNTERPART.contains(&"override_icon_cache") {
        problems
            .push("override_icon_cache 必须显式列入内置专用豁免表 NO_HOST_COUNTERPART".to_string());
    }
    let override_in_protocol: BTreeSet<String> = parsed
        .protocol_host_methods
        .iter()
        .filter(|(k, v)| k.contains("OVERRIDE") || v.contains("override_cache"))
        .map(|(k, v)| format!("{k} = \"{v}\""))
        .collect();
    if !override_in_protocol.is_empty() {
        problems.push(format!(
            "override_icon_cache 已收归内置专用，不得再出现在 methods::host 中：\n{}",
            dump(&override_in_protocol)
        ));
    }

    // ── 二、plugin/* 双向对称审计 ───────────────────────────────────────

    let missing_host_plugin_calls = diff(&parsed.protocol_plugin_methods, |k| {
        parsed.host_plugin_calls.contains(k)
    });
    if !missing_host_plugin_calls.is_empty() {
        problems.push(format!(
            "以下 plugin/* 协议方法在宿主侧（RemoteComponent / process / client）未被调用：\n{}",
            dump(&missing_host_plugin_calls)
        ));
    }

    let missing_sdk_plugin_handlers = diff(&parsed.protocol_plugin_methods, |k| {
        parsed.sdk_plugin_handlers.contains(k)
    });
    if !missing_sdk_plugin_handlers.is_empty() {
        problems.push(format!(
            "以下 plugin/* 协议方法在 SDK（runtime.rs）没有分发处理：\n{}",
            dump(&missing_sdk_plugin_handlers)
        ));
    }

    let ghost_host_plugin_calls: BTreeSet<String> = parsed
        .host_plugin_calls
        .iter()
        .filter(|n| !parsed.protocol_plugin_methods.contains_key(*n))
        .cloned()
        .collect();
    if !ghost_host_plugin_calls.is_empty() {
        problems.push(format!(
            "宿主侧引用了协议里不存在的 plugin:: 常量：\n{}",
            dump(&ghost_host_plugin_calls)
        ));
    }

    let ghost_sdk_plugin_handlers: BTreeSet<String> = parsed
        .sdk_plugin_handlers
        .iter()
        .filter(|n| !parsed.protocol_plugin_methods.contains_key(*n))
        .cloned()
        .collect();
    if !ghost_sdk_plugin_handlers.is_empty() {
        problems.push(format!(
            "SDK runtime 引用了协议里不存在的 plugin:: 常量：\n{}",
            dump(&ghost_sdk_plugin_handlers)
        ));
    }

    // ── 三、host/* 权限映射表与 host_handler 门控一致性审计 ───────────────

    let expected_perm_map: BTreeMap<String, String> = EXPECTED_HOST_PERMISSIONS
        .iter()
        .map(|(m, p)| ((*m).to_string(), (*p).to_string()))
        .collect();
    let base_allow_set: BTreeSet<String> = DEFAULT_OPEN_BASE_CAPABILITIES
        .iter()
        .map(|m| (*m).to_string())
        .collect();

    // 1. 两个表不得有交集。
    let overlap: BTreeSet<String> = expected_perm_map
        .keys()
        .filter(|k| base_allow_set.contains(*k))
        .cloned()
        .collect();
    if !overlap.is_empty() {
        problems.push(format!(
            "host/* 方法不能同时属于高危权限表与默认开放白名单：\n{}",
            dump(&overlap)
        ));
    }

    // 2. 8 类 PluginPermission 变体必须全部在权限映射表中出现，且无未知权限变体。
    let mapped_perms: BTreeSet<String> = expected_perm_map.values().cloned().collect();
    let missing_perms: BTreeSet<String> = parsed
        .manifest_permissions
        .difference(&mapped_perms)
        .cloned()
        .collect();
    if !missing_perms.is_empty() {
        problems.push(format!(
            "以下 PluginPermission 变体未在 EXPECTED_HOST_PERMISSIONS 中覆盖：\n{}",
            dump(&missing_perms)
        ));
    }
    let unknown_perms: BTreeSet<String> = mapped_perms
        .difference(&parsed.manifest_permissions)
        .cloned()
        .collect();
    if !unknown_perms.is_empty() {
        problems.push(format!(
            "EXPECTED_HOST_PERMISSIONS 引用了 manifest.rs 中不存在的权限变体：\n{}",
            dump(&unknown_perms)
        ));
    }

    // 3. 每个 methods::host 常量都必须显式归属于权限表或白名单之一。
    let unclassified_host: BTreeSet<String> = parsed
        .protocol_host_methods
        .keys()
        .filter(|k| !expected_perm_map.contains_key(*k) && !base_allow_set.contains(*k))
        .cloned()
        .collect();
    if !unclassified_host.is_empty() {
        problems.push(format!(
            "以下 host/* 方法未在权限分类表或默认开放白名单中显式归属（防止高危 RPC 漏配权限校验）：\n{}",
            dump(&unclassified_host)
        ));
    }

    // 4. 清单中不应残留已删除的 host/* 常量。
    let stale_classified: BTreeSet<String> = expected_perm_map
        .keys()
        .chain(base_allow_set.iter())
        .filter(|k| !parsed.protocol_host_methods.contains_key(*k))
        .cloned()
        .collect();
    if !stale_classified.is_empty() {
        problems.push(format!(
            "权限分类表/白名单中包含 methods::host 已不存在的常量：\n{}",
            dump(&stale_classified)
        ));
    }

    // 5. 逐分支核对 host_handler.rs 实际调用的 require_permission(...) 与期望权限完全一致。
    for (method_const, expected_perm) in &expected_perm_map {
        match parsed.handler_arm_permissions.get(method_const) {
            None => problems.push(format!(
                "host_handler.rs 未找到 host::{method_const} 的 match 分支"
            )),
            Some(actual_perms) if !actual_perms.contains(expected_perm) => problems.push(format!(
                "host::{method_const} 应在 host_handler.rs 中校验 PluginPermission::{expected_perm}，实际调用: {:?}",
                actual_perms
            )),
            Some(actual_perms) if actual_perms.len() > 1 => problems.push(format!(
                "host::{method_const} 在 host_handler.rs 中声明了多个权限检查: {:?}",
                actual_perms
            )),
            Some(_) => {}
        }
    }
    for base_const in &base_allow_set {
        match parsed.handler_arm_permissions.get(base_const) {
            None => problems.push(format!(
                "host_handler.rs 未找到基础能力 host::{base_const} 的 match 分支"
            )),
            Some(actual_perms) if !actual_perms.is_empty() => problems.push(format!(
                "基础能力 host::{base_const} 列在默认开放白名单，但 host_handler.rs 分支却调用了 require_permission: {:?}",
                actual_perms
            )),
            Some(_) => {}
        }
    }

    // ── 四、错误码映射覆盖审计 ─────────────────────────────────────────

    let required_codes = [
        ("PERMISSION_DENIED", -32004),
        ("QUOTA_EXCEEDED", -32005),
        ("REQUEST_CANCELLED", -32006),
        ("CACHE_VERSION_MISMATCH", -32007),
        ("METHOD_NOT_FOUND", -32601),
        ("PLUGIN_CRASHED", -32001),
        ("PLUGIN_ERROR", -32000),
        ("INVALID_PARAMS", -32602),
        ("INTERNAL_ERROR", -32603),
    ];
    for (name, expected_val) in required_codes {
        match parsed.protocol_error_codes.get(name) {
            Some(&actual) if actual == expected_val => {}
            Some(&actual) => problems.push(format!(
                "protocol error code codes::{name} 期望为 {expected_val}，实际为 {actual}"
            )),
            None => problems.push(format!(
                "crates/plugin-protocol/src/error.rs 缺少错误码常量 codes::{name}"
            )),
        }
    }

    let from_rpc_block = extract_from_jsonrpc_error_block(sources.proxy);
    let expected_host_error_arms = [
        ("codes::PERMISSION_DENIED", "PermissionDenied"),
        ("codes::QUOTA_EXCEEDED", "QuotaExceeded"),
        ("codes::METHOD_NOT_FOUND", "MethodNotFound"),
        ("codes::PLUGIN_CRASHED", "TransportClosed"),
    ];
    match from_rpc_block {
        None => problems.push(
            "crates/plugin-sdk-rust/src/host_proxy.rs 缺少 `impl From<JsonRpcError> for HostError`"
                .to_string(),
        ),
        Some(block) => {
            let cleaned = strip_rust_comments(block);
            let arms = extract_match_arms_in_block(&cleaned);
            for (code_ref, variant) in expected_host_error_arms {
                let self_variant = format!("Self::{variant}");
                let full_variant = format!("HostError::{variant}");
                let matched_same_arm = arms.iter().any(|(pattern, body)| {
                    pattern.contains(code_ref)
                        && (body.contains(&self_variant) || body.contains(&full_variant))
                });
                if !matched_same_arm {
                    problems.push(format!(
                        "HostProxy `From<JsonRpcError> for HostError` 缺少同一分支内的 {code_ref} => HostError::{variant} 映射"
                    ));
                }
            }
            let has_fallback_arm = arms
                .iter()
                .any(|(_, body)| body.contains("Self::Rpc") || body.contains("HostError::Rpc"));
            if !has_fallback_arm {
                problems.push(
                    "HostProxy `From<JsonRpcError> for HostError` 缺少兜底 Rpc 映射".to_string(),
                );
            }
        }
    }

    let handler_prod = strip_rust_comments(strip_tests_module(sources.handler));
    if !handler_prod.contains("codes::PERMISSION_DENIED") {
        problems.push("host_handler.rs 缺少 codes::PERMISSION_DENIED 返回映射".to_string());
    }
    if !handler_prod.contains("codes::QUOTA_EXCEEDED") {
        problems.push("host_handler.rs 缺少 codes::QUOTA_EXCEEDED 返回映射".to_string());
    }

    problems
}

/// 解析各层源码。
fn parse(sources: &Sources<'_>) -> Parsed {
    let handle_prod = strip_tests_module(sources.handle);
    let handler_prod = strip_tests_module(sources.handler);
    let proxy_prod = strip_tests_module(sources.proxy);
    let sdk_runtime_prod = strip_tests_module(sources.sdk_runtime);
    let remote_comp_prod = strip_tests_module(sources.remote_component);
    let process_prod = strip_tests_module(sources.plugin_process);
    let client_prod = strip_tests_module(sources.plugin_client);

    let mut host_plugin_calls = idents_after(remote_comp_prod, "plugin_methods::");
    host_plugin_calls.extend(idents_after(process_prod, "plugin_methods::"));
    host_plugin_calls.extend(idents_after(client_prod, "plugin_methods::"));

    Parsed {
        handle_methods: pub_methods(handle_prod),
        protocol_host_methods: protocol_mod_methods(sources.protocol, "host", "\"host/"),
        protocol_plugin_methods: protocol_mod_methods(sources.protocol, "plugin", "\"plugin/"),
        manifest_permissions: enum_variants(sources.manifest, "PluginPermission"),
        protocol_error_codes: protocol_error_codes(sources.error_defs),
        dispatched: idents_after(handler_prod, "host::"),
        proxied: idents_after(proxy_prod, "host::"),
        handler_calls: calls_on(handler_prod, "handle"),
        handler_arm_permissions: parse_handler_arm_permissions(handler_prod),
        host_plugin_calls,
        sdk_plugin_handlers: idents_after(sdk_runtime_prod, "plugin_methods::"),
    }
}

/// 剥离文件末尾的 `#[cfg(test)] mod tests` 块，避免测试引用掩盖生产代码缺失。
fn strip_tests_module(src: &str) -> &str {
    let mut from = 0usize;
    while let Some(idx) = src[from..].find("#[cfg(test)]") {
        let abs = from + idx;
        let after = src[abs + "#[cfg(test)]".len()..].trim_start();
        if after.starts_with("mod tests") {
            return &src[..abs];
        }
        from = abs + "#[cfg(test)]".len();
    }
    src
}

/// 协议方法名集合中，`keep` 判定为 false 的条目。
fn diff(protocol: &BTreeMap<String, String>, keep: impl Fn(&str) -> bool) -> BTreeSet<String> {
    protocol
        .keys()
        .filter(|k| !keep(k.as_str()))
        .cloned()
        .collect()
}

// ============================ 解析与渲染工具 ============================

/// 仓库根（本文件位于 `crates/hare-core/tests/`）。
fn repo_path(rel: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .join(rel)
}

/// 读取待审计源码（相对仓库根）。
fn read(rel: &str) -> String {
    let path = repo_path(rel);
    std::fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("无法读取待审计源码 {}: {e}", path.display()))
}

fn is_ident_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

fn skip_ws(bytes: &[u8], mut i: usize) -> usize {
    while i < bytes.len() && bytes[i].is_ascii_whitespace() {
        i += 1;
    }
    i
}

/// 扫描 `recv . name (` 调用（允许跨空白/换行），返回被调方法名集合。
fn calls_on(src: &str, recv: &str) -> BTreeSet<String> {
    let bytes = src.as_bytes();
    let mut out = BTreeSet::new();
    let mut from = 0usize;
    while let Some(idx) = src[from..].find(recv) {
        let at = from + idx;
        from = at + recv.len();
        if at > 0 && is_ident_byte(bytes[at - 1]) {
            continue;
        }
        let mut i = skip_ws(bytes, at + recv.len());
        if bytes.get(i) != Some(&b'.') {
            continue;
        }
        i = skip_ws(bytes, i + 1);
        let start = i;
        while i < bytes.len() && is_ident_byte(bytes[i]) {
            i += 1;
        }
        if i == start {
            continue;
        }
        let name = src[start..i].to_string();
        if bytes.get(skip_ws(bytes, i)) == Some(&b'(') {
            out.insert(name);
        }
    }
    out
}

/// 扫描 `prefix` 之后紧跟的标识符（如 `host::SHELL_OPEN` → `SHELL_OPEN`）。
fn idents_after(src: &str, prefix: &str) -> BTreeSet<String> {
    let bytes = src.as_bytes();
    let mut out = BTreeSet::new();
    let mut from = 0usize;
    while let Some(idx) = src[from..].find(prefix) {
        let at = from + idx;
        from = at + prefix.len();
        if at >= 2 && bytes[at - 1] == b':' && bytes[at - 2] == b':' {
            continue;
        }
        let mut i = from;
        while i < bytes.len() && is_ident_byte(bytes[i]) {
            i += 1;
        }
        if i > from {
            out.insert(src[from..i].to_string());
        }
    }
    out
}

/// 抽取 `pub (async) fn NAME(...)` 中「首个参数为 self」的方法名（排除同文件自由函数）。
fn pub_methods(src: &str) -> BTreeSet<String> {
    let bytes = src.as_bytes();
    let mut out = BTreeSet::new();
    let mut from = 0usize;
    while let Some(idx) = src[from..].find("pub ") {
        let at = from + idx;
        from = at + 4;
        let mut i = skip_ws(bytes, at + 3);
        if src[i..].starts_with("async") {
            i = skip_ws(bytes, i + "async".len());
        }
        if !src[i..].starts_with("fn") {
            continue;
        }
        i = skip_ws(bytes, i + 2);
        let start = i;
        while i < bytes.len() && is_ident_byte(bytes[i]) {
            i += 1;
        }
        if i == start {
            continue;
        }
        let name = src[start..i].to_string();
        let mut j = skip_ws(bytes, i);
        if bytes.get(j) != Some(&b'(') {
            continue;
        }
        j += 1;
        let param_start = j;
        while j < bytes.len() && bytes[j] != b',' && bytes[j] != b')' {
            j += 1;
        }
        let first_param: String = src[param_start..j]
            .chars()
            .filter(|c| !c.is_whitespace())
            .collect();
        if matches!(first_param.as_str(), "&self" | "self" | "&mutself") {
            out.insert(name);
        }
    }
    out
}

/// 提取 `pub mod <mod_name> { ... }` 内以 `value_prefix` 开头的 `pub const` 常量名 → 方法字符串。
fn protocol_mod_methods(src: &str, mod_name: &str, value_prefix: &str) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    let target_header = format!("pub mod {mod_name}");
    let mut in_target_mod = false;
    let mut brace_depth: usize = 0;

    for line in src.lines() {
        let trimmed = line.trim();
        if !in_target_mod {
            if trimmed.starts_with(&target_header) && trimmed.contains('{') {
                in_target_mod = true;
                brace_depth = trimmed
                    .bytes()
                    .filter(|&b| b == b'{')
                    .count()
                    .saturating_sub(trimmed.bytes().filter(|&b| b == b'}').count());
            }
            continue;
        }

        brace_depth = brace_depth
            .saturating_add(trimmed.bytes().filter(|&b| b == b'{').count())
            .saturating_sub(trimmed.bytes().filter(|&b| b == b'}').count());
        if brace_depth == 0 {
            break;
        }

        let Some(rest) = trimmed.strip_prefix("pub const ") else {
            continue;
        };
        let Some((name, tail)) = rest.split_once(": &str = ") else {
            continue;
        };
        let value = tail.trim().trim_end_matches(';').trim();
        if value.starts_with(value_prefix) {
            out.insert(name.trim().to_string(), value.trim_matches('"').to_string());
        }
    }
    out
}

/// 解析 `pub enum <enum_name> { ... }` 中的变体名集合。
fn enum_variants(src: &str, enum_name: &str) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    let header = format!("pub enum {enum_name}");
    let Some(start) = src.find(&header) else {
        return out;
    };
    let Some(open_rel) = src[start..].find('{') else {
        return out;
    };
    let body_start = start + open_rel + 1;
    let Some(body_end_rel) = find_matching_brace(&src[body_start..]) else {
        return out;
    };
    let body = &src[body_start..body_start + body_end_rel];
    for line in body.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty()
            || trimmed.starts_with("//")
            || trimmed.starts_with('#')
            || !trimmed.ends_with(',')
        {
            continue;
        }
        let ident: String = trimmed
            .bytes()
            .take_while(|&b| is_ident_byte(b))
            .map(char::from)
            .collect();
        if !ident.is_empty() {
            out.insert(ident);
        }
    }
    out
}

/// 解析 `crates/plugin-protocol/src/error.rs` 中 `pub mod codes` 的整型常量表。
fn protocol_error_codes(src: &str) -> BTreeMap<String, i32> {
    let mut out = BTreeMap::new();
    let Some(start) = src.find("pub mod codes") else {
        return out;
    };
    let Some(open_rel) = src[start..].find('{') else {
        return out;
    };
    let body_start = start + open_rel + 1;
    let Some(body_end_rel) = find_matching_brace(&src[body_start..]) else {
        return out;
    };
    let body = &src[body_start..body_start + body_end_rel];
    for line in body.lines() {
        let trimmed = line.trim();
        let Some(rest) = trimmed.strip_prefix("pub const ") else {
            continue;
        };
        let Some((name, tail)) = rest.split_once(": i32 = ") else {
            continue;
        };
        if let Ok(code) = tail.trim().trim_end_matches(';').trim().parse::<i32>() {
            out.insert(name.trim().to_string(), code);
        }
    }
    out
}

/// 剥离 Rust 源码中的 `//` 行注释与嵌套 `/* ... */` 块注释，保留字符串、原始字符串与字符字面量内部文本。
fn strip_rust_comments(src: &str) -> String {
    let bytes = src.as_bytes();
    let mut out = String::with_capacity(src.len());
    let mut copy_from = 0usize;
    let mut i = 0usize;

    while i < bytes.len() {
        let b = bytes[i];
        if b >= 0x80 {
            let ch_len = src[i..].chars().next().map_or(1, char::len_utf8);
            i += ch_len;
            continue;
        }

        // 原始字符串 `r"..."` / `r#"..."#` / `br#"..."#` / `cr#"..."#`
        if b == b'r' {
            let is_raw_prefix = i == 0
                || !is_ident_byte(bytes[i - 1])
                || (matches!(bytes[i - 1], b'b' | b'c')
                    && (i == 1 || !is_ident_byte(bytes[i - 2])));
            if is_raw_prefix {
                let mut hashes = 0usize;
                let mut j = i + 1;
                while j < bytes.len() && bytes[j] == b'#' {
                    hashes += 1;
                    j += 1;
                }
                if j < bytes.len() && bytes[j] == b'"' {
                    i = j + 1;
                    while i < bytes.len() {
                        if bytes[i] == b'"' {
                            let mut close = i + 1;
                            let mut seen = 0usize;
                            while close < bytes.len() && seen < hashes && bytes[close] == b'#' {
                                seen += 1;
                                close += 1;
                            }
                            if seen == hashes {
                                i = close;
                                break;
                            }
                        }
                        i += src[i..].chars().next().map_or(1, char::len_utf8);
                    }
                    continue;
                }
            }
        }

        // 普通字符串字面量 `"..."`
        if b == b'"' {
            i += 1;
            while i < bytes.len() {
                if bytes[i] == b'\\' {
                    i += 1;
                    if i < bytes.len() {
                        i += src[i..].chars().next().map_or(1, char::len_utf8);
                    }
                    continue;
                }
                if bytes[i] == b'"' {
                    i += 1;
                    break;
                }
                i += src[i..].chars().next().map_or(1, char::len_utf8);
            }
            continue;
        }

        // 字符字面量 `'x'` / `'\''`（避免把生命周期 `'a` 当成字符字面量）
        if b == b'\'' {
            if i + 2 < bytes.len() && bytes[i + 1] == b'\\' {
                let mut j = i + 2;
                j += src[j..].chars().next().map_or(1, char::len_utf8);
                while j < bytes.len() && bytes[j] != b'\'' && bytes[j] != b'\n' && j - i <= 14 {
                    j += src[j..].chars().next().map_or(1, char::len_utf8);
                }
                if j < bytes.len() && bytes[j] == b'\'' {
                    i = j + 1;
                    continue;
                }
            } else if i + 2 < bytes.len() && bytes[i + 1] != b'\'' && bytes[i + 1] != b'\n' {
                let ch_len = src[i + 1..].chars().next().map_or(1, char::len_utf8);
                if i + 1 + ch_len < bytes.len() && bytes[i + 1 + ch_len] == b'\'' {
                    i = i + 2 + ch_len;
                    continue;
                }
            }
            i += 1;
            continue;
        }

        // 行注释 `// ...`
        if b == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'/' {
            out.push_str(&src[copy_from..i]);
            i += 2;
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
            copy_from = i;
            continue;
        }

        // 支持嵌套的块注释 `/* ... */`
        if b == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'*' {
            out.push_str(&src[copy_from..i]);
            out.push(' ');
            i += 2;
            let mut depth = 1usize;
            while i < bytes.len() && depth > 0 {
                if bytes[i] == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'*' {
                    depth += 1;
                    i += 2;
                } else if bytes[i] == b'*' && i + 1 < bytes.len() && bytes[i + 1] == b'/' {
                    depth -= 1;
                    i += 2;
                } else {
                    i += 1;
                }
            }
            copy_from = i;
            continue;
        }

        i += 1;
    }

    out.push_str(&src[copy_from..]);
    out
}

/// 解析已去注释的 `match <expr> { ... }` 主体，拆分为 `(pattern, arm_body)` 列表。
fn parse_match_arms(body: &str) -> Vec<(String, String)> {
    let mut arms = Vec::new();
    let bytes = body.as_bytes();
    let mut i = 0usize;

    while i < bytes.len() {
        i = skip_ws_and_comments(body, i);
        if i >= bytes.len() {
            break;
        }
        let Some(arrow_rel) = find_top_level_arrow(&body[i..]) else {
            break;
        };
        let pattern = body[i..i + arrow_rel].trim().to_string();
        i = skip_ws_and_comments(body, i + arrow_rel + 2);
        if i >= bytes.len() {
            break;
        }

        let arm_body_start = i;
        let arm_body_end = if bytes[i] == b'{' {
            let Some(end_rel) = find_matching_brace(&body[i + 1..]) else {
                break;
            };
            i = i + 1 + end_rel + 1;
            i
        } else {
            let end = find_arm_expr_end(body, i);
            i = end;
            end
        };

        // 跳过可选的尾随逗号
        i = skip_ws_and_comments(body, i);
        if i < bytes.len() && bytes[i] == b',' {
            i += 1;
        }

        arms.push((pattern, body[arm_body_start..arm_body_end].to_string()));
    }

    arms
}

/// 在字符串字面量与括号之外查找首个顶层 `=>` 偏移量。
fn find_top_level_arrow(s: &str) -> Option<usize> {
    let bytes = s.as_bytes();
    let mut i = 0usize;
    let mut in_string = false;
    while i + 1 < bytes.len() {
        let b = bytes[i];
        if in_string {
            if b == b'\\' {
                i += 2;
                continue;
            }
            if b == b'"' {
                in_string = false;
            }
            i += 1;
            continue;
        }
        if b == b'"' {
            in_string = true;
            i += 1;
            continue;
        }
        if b == b'=' && bytes[i + 1] == b'>' {
            return Some(i);
        }
        i += 1;
    }
    None
}

/// 从已去注释代码块中抽取首个 `match ... { ... }` 的分支集合。
fn extract_match_arms_in_block(block: &str) -> Vec<(String, String)> {
    let Some(match_idx) = block.find("match ") else {
        return Vec::new();
    };
    let Some(open_rel) = block[match_idx..].find('{') else {
        return Vec::new();
    };
    let body_start = match_idx + open_rel + 1;
    let Some(body_end_rel) = find_matching_brace(&block[body_start..]) else {
        return Vec::new();
    };
    parse_match_arms(&block[body_start..body_start + body_end_rel])
}

/// 解析 `host_handler.rs` 中 `match method { ... }` 每个 `host::<CONST>` 分支内调用的 `PluginPermission::<Variant>` 集合。
fn parse_handler_arm_permissions(handler_src: &str) -> BTreeMap<String, BTreeSet<String>> {
    let mut out = BTreeMap::new();
    let cleaned = strip_rust_comments(handler_src);
    let Some(match_idx) = cleaned.find("match method") else {
        return out;
    };
    let Some(open_rel) = cleaned[match_idx..].find('{') else {
        return out;
    };
    let body_start = match_idx + open_rel + 1;
    let Some(body_end_rel) = find_matching_brace(&cleaned[body_start..]) else {
        return out;
    };
    let body = &cleaned[body_start..body_start + body_end_rel];

    for (pattern, arm_body) in parse_match_arms(body) {
        let consts = idents_after(&pattern, "host::");
        if !consts.is_empty() {
            let perms = extract_required_permissions(&arm_body);
            for c in consts {
                out.entry(c)
                    .or_insert_with(BTreeSet::new)
                    .extend(perms.iter().cloned());
            }
        }
    }

    out
}

/// 在单条分支体中抽取所有 `require_permission(PluginPermission::Variant, ...)` 的权限变体名（先剥离注释）。
fn extract_required_permissions(arm_body: &str) -> BTreeSet<String> {
    let cleaned = strip_rust_comments(arm_body);
    let mut perms = BTreeSet::new();
    let mut from = 0usize;
    let needle = "require_permission";
    while let Some(idx) = cleaned[from..].find(needle) {
        let call_start = from + idx + needle.len();
        from = call_start;
        if let Some(perm_idx) = cleaned[call_start..].find("PluginPermission::") {
            let ident_start = call_start + perm_idx + "PluginPermission::".len();
            let ident: String = cleaned[ident_start..]
                .bytes()
                .take_while(|&b| is_ident_byte(b))
                .map(char::from)
                .collect();
            if !ident.is_empty() {
                perms.insert(ident);
            }
        }
    }
    perms
}

/// 从 `host_proxy.rs` 抽取 `impl From<JsonRpcError> for HostError { ... }` 代码块。
fn extract_from_jsonrpc_error_block(proxy_src: &str) -> Option<&str> {
    let start = proxy_src.find("impl From<JsonRpcError> for HostError")?;
    let open_rel = proxy_src[start..].find('{')?;
    let body_start = start + open_rel + 1;
    let body_end_rel = find_matching_brace(&proxy_src[body_start..])?;
    Some(&proxy_src[body_start..body_start + body_end_rel])
}

/// 跳过空白与 `//` 行注释。
fn skip_ws_and_comments(src: &str, mut i: usize) -> usize {
    let bytes = src.as_bytes();
    loop {
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if src[i..].starts_with("//") {
            if let Some(nl) = src[i..].find('\n') {
                i += nl + 1;
                continue;
            }
            return bytes.len();
        }
        break;
    }
    i
}

/// 从开括号之后开始查找与之匹配的闭括号 `}` 的偏移量（忽略字符串与行注释中的括号）。
fn find_matching_brace(s: &str) -> Option<usize> {
    let bytes = s.as_bytes();
    let mut depth = 1usize;
    let mut i = 0usize;
    let mut in_string = false;
    while i < bytes.len() {
        let b = bytes[i];
        if in_string {
            if b == b'\\' {
                i += 2;
                continue;
            }
            if b == b'"' {
                in_string = false;
            }
            i += 1;
            continue;
        }
        if s[i..].starts_with("//") {
            if let Some(nl) = s[i..].find('\n') {
                i += nl + 1;
                continue;
            }
            return None;
        }
        match b {
            b'"' => in_string = true,
            b'{' => depth += 1,
            b'}' => {
                depth -= 1;
                if depth == 0 {
                    return Some(i);
                }
            }
            _ => {}
        }
        i += 1;
    }
    None
}

/// 查找无大括号 match 分支表达式的结束位置（遇到 depth==0 的 `,` 或 `}`）。
fn find_arm_expr_end(s: &str, mut i: usize) -> usize {
    let bytes = s.as_bytes();
    let mut depth = 0usize;
    let mut in_string = false;
    while i < bytes.len() {
        let b = bytes[i];
        if in_string {
            if b == b'\\' {
                i += 2;
                continue;
            }
            if b == b'"' {
                in_string = false;
            }
            i += 1;
            continue;
        }
        match b {
            b'"' => in_string = true,
            b'(' | b'{' | b'[' => depth += 1,
            b')' | b']' => depth = depth.saturating_sub(1),
            b'}' if depth == 0 => return i,
            b'}' => depth = depth.saturating_sub(1),
            b',' if depth == 0 => return i,
            _ => {}
        }
        i += 1;
    }
    bytes.len()
}

/// 把集合渲染成便于阅读的多行清单（断言失败时贴出来）。
fn dump(names: &BTreeSet<String>) -> String {
    names
        .iter()
        .map(|n| format!("  - {n}"))
        .collect::<Vec<_>>()
        .join("\n")
}

// ============================ 测试 ============================

struct RealSources {
    handle: String,
    protocol: String,
    manifest: String,
    error_defs: String,
    handler: String,
    proxy: String,
    sdk_runtime: String,
    remote_component: String,
    plugin_process: String,
    plugin_client: String,
}

impl RealSources {
    fn load() -> Self {
        Self {
            handle: read(PLUGIN_HANDLE_SRC),
            protocol: read(PROTOCOL_METHODS_SRC),
            manifest: read(PROTOCOL_MANIFEST_SRC),
            error_defs: read(PROTOCOL_ERROR_SRC),
            handler: read(HOST_HANDLER_SRC),
            proxy: read(SDK_PROXY_SRC),
            sdk_runtime: read(SDK_RUNTIME_SRC),
            remote_component: read(REMOTE_COMPONENT_SRC),
            plugin_process: read(PLUGIN_PROCESS_SRC),
            plugin_client: read(PLUGIN_CLIENT_SRC),
        }
    }

    fn as_sources(&self) -> Sources<'_> {
        Sources {
            handle: &self.handle,
            protocol: &self.protocol,
            manifest: &self.manifest,
            error_defs: &self.error_defs,
            handler: &self.handler,
            proxy: &self.proxy,
            sdk_runtime: &self.sdk_runtime,
            remote_component: &self.remote_component,
            plugin_process: &self.plugin_process,
            plugin_client: &self.plugin_client,
        }
    }
}

#[test]
fn every_plugin_handle_capability_and_protocol_contract_is_aligned() {
    let real = RealSources::load();
    let sources = real.as_sources();
    let parsed = parse(&sources);

    // 解析器自检：条数低于下限说明扫描逻辑失灵，必须失败而不是静默全绿。
    assert!(
        parsed.handle_methods.len() >= 45,
        "解析异常：只从 {PLUGIN_HANDLE_SRC} 解出 {} 个公开方法",
        parsed.handle_methods.len()
    );
    assert!(
        parsed.protocol_host_methods.len() >= 48,
        "解析异常：只从 {PROTOCOL_METHODS_SRC} 解出 {} 个 host/* 方法",
        parsed.protocol_host_methods.len()
    );
    assert!(
        parsed.protocol_plugin_methods.len() >= 28,
        "解析异常：只从 {PROTOCOL_METHODS_SRC} 解出 {} 个 plugin/* 方法",
        parsed.protocol_plugin_methods.len()
    );
    assert_eq!(
        parsed.manifest_permissions.len(),
        8,
        "PluginPermission 变体数变更时须同步更新权限审计"
    );
    assert!(
        parsed.dispatched.len() >= 48,
        "解析异常：{HOST_HANDLER_SRC} 只引用 {} 个 host:: 常量",
        parsed.dispatched.len()
    );
    assert!(
        parsed.proxied.len() >= 48,
        "解析异常：{SDK_PROXY_SRC} 只引用 {} 个 host:: 常量",
        parsed.proxied.len()
    );
    assert!(
        parsed.handler_calls.len() >= 40,
        "解析异常：host_handler 中的 handle 调用解出过少（{}）",
        parsed.handler_calls.len()
    );
    assert!(
        pub_methods(strip_tests_module(&real.proxy)).len() >= 48,
        "解析异常：{SDK_PROXY_SRC} 解出的公开方法过少"
    );
    for p2_method in [
        "SYNC_CANDIDATES",
        "CALCULATE_SCORES",
        "BOOSTER_BOOST",
        "BOOSTER_RECORD",
        "KEYWORD_OPTIMIZE_BATCH",
        "KEYWORD_INJECT_BATCH",
        "SHUTDOWN",
        "ON_ENABLED_CHANGED",
    ] {
        assert!(
            parsed.protocol_plugin_methods.contains_key(p2_method),
            "protocol methods::plugin 缺少核心方法 {p2_method}"
        );
    }

    let problems = audit(&sources);
    assert!(
        problems.is_empty(),
        "宿主/插件双向能力与权限暴露审计失败（{} 项）：\n\n{}",
        problems.len(),
        problems.join("\n\n")
    );
}

/// 自测①：新增一个未暴露的方法 → 审计必须报出它（挡住「忘暴露」）。
#[test]
fn audit_detects_new_unexposed_capability() {
    let mut real = RealSources::load();
    real.handle = real.handle.replace(
        "pub fn plugin_id(&self)",
        "pub async fn probe_undeclared_capability(&self) {}\n    pub fn plugin_id(&self)",
    );
    let problems = audit(&real.as_sources());
    assert!(
        problems
            .iter()
            .any(|p| p.contains("probe_undeclared_capability")),
        "审计没能报出未暴露的新能力（漏检）：\n{}",
        problems.join("\n")
    );
}

/// 自测②：新增 `host/*` 协议常量但没有分发分支 → 审计必须报出它。
#[test]
fn audit_detects_protocol_method_without_dispatch() {
    let mut real = RealSources::load();
    real.protocol = real.protocol.replace(
        "pub const LOG: &str = \"host/log\";",
        "pub const LOG: &str = \"host/log\";\n    pub const PROBE_UNWIRED: &str = \"host/probe.unwired\";",
    );
    let problems = audit(&real.as_sources());
    assert!(
        problems.iter().any(|p| p.contains("PROBE_UNWIRED")),
        "审计没能报出没有分发分支的协议方法（漏检）：\n{}",
        problems.join("\n")
    );
}

/// 自测③：新增一个**已暴露**的方法（分发分支里真的调它）→ 审计不得误报。
#[test]
fn audit_accepts_properly_exposed_capability() {
    let mut real = RealSources::load();
    real.handle = real.handle.replace(
        "pub fn plugin_id(&self)",
        "pub async fn probe_exposed_capability(&self) {}\n    pub fn plugin_id(&self)",
    );
    real.handler = real.handler.replace(
        "host::LOG => {",
        "host::LOG => { let _ = handle.probe_exposed_capability();",
    );
    let problems = audit(&real.as_sources());
    assert!(
        !problems
            .iter()
            .any(|p| p.contains("probe_exposed_capability")),
        "审计误报：已暴露的能力被当成缺陷：\n{}",
        problems.join("\n")
    );
}

/// 自测④：新增 `host/*` 协议常量（已写分发分支）但没有 SDK 代理 → 审计必须报出它。
#[test]
fn audit_detects_protocol_method_without_sdk_proxy() {
    let mut real = RealSources::load();
    real.protocol = real.protocol.replace(
        "pub const LOG: &str = \"host/log\";",
        "pub const LOG: &str = \"host/log\";\n    pub const PROBE_NO_PROXY: &str = \"host/probe.no_proxy\";",
    );
    real.handler = real.handler.replace(
        "host::LOG => {",
        "host::PROBE_NO_PROXY => { let _ = handle.capabilities(); }\n            host::LOG => {",
    );
    let problems = audit(&real.as_sources());
    assert!(
        problems
            .iter()
            .any(|p| p.contains("SDK 代理") && p.contains("PROBE_NO_PROXY")),
        "审计没能报出缺少 SDK 代理的协议方法（漏检）：\n{}",
        problems.join("\n")
    );
    assert!(
        !problems
            .iter()
            .any(|p| p.contains("没有 host_handler 分发分支")),
        "审计误报：已写分发分支的协议方法被当成缺分发：\n{}",
        problems.join("\n")
    );
}

/// 自测⑤：新增 `plugin/*` 方法在 SDK 缺失处理或宿主未调用 → 审计必须拦截。
#[test]
fn audit_detects_asymmetric_plugin_method() {
    let mut real = RealSources::load();
    real.protocol = real.protocol.replace(
        "pub const SHUTDOWN: &str = \"plugin/shutdown\";",
        "pub const SHUTDOWN: &str = \"plugin/shutdown\";\n    pub const PROBE_ASYNC_SYNC: &str = \"plugin/probe_sync\";",
    );
    let problems = audit(&real.as_sources());
    assert!(
        problems
            .iter()
            .any(|p| p.contains("宿主侧") && p.contains("PROBE_ASYNC_SYNC")),
        "审计未拦截宿主侧缺少调用的 plugin/* 方法：\n{}",
        problems.join("\n")
    );
    assert!(
        problems
            .iter()
            .any(|p| p.contains("runtime.rs") && p.contains("PROBE_ASYNC_SYNC")),
        "审计未拦截 SDK 缺少分发的 plugin/* 方法：\n{}",
        problems.join("\n")
    );
}

/// 自测⑥：高危 `host/*` 方法在 `host_handler.rs` 中缺少 `require_permission` 或出现未归属常量 → 审计必须拦截。
#[test]
fn audit_detects_missing_permission_gate_and_unclassified_host_method() {
    let mut real = RealSources::load();
    real.handler = real.handler.replace(
        "self.require_permission(PluginPermission::Shell, method)?;",
        "// stripped permission check",
    );
    real.protocol = real.protocol.replace(
        "pub const LOG: &str = \"host/log\";",
        "pub const LOG: &str = \"host/log\";\n    pub const UNCLASSIFIED_HOST_CALL: &str = \"host/probe.unclassified\";",
    );
    let problems = audit(&real.as_sources());
    assert!(
        problems
            .iter()
            .any(|p| p.contains("SHELL_OPEN") && p.contains("PluginPermission::Shell")),
        "审计未拦截被移除权限校验的高危 host/* 分支：\n{}",
        problems.join("\n")
    );
    assert!(
        problems
            .iter()
            .any(|p| p.contains("UNCLASSIFIED_HOST_CALL") && p.contains("权限分类表")),
        "审计未拦截未在权限/白名单归属的新增 host/* 常量：\n{}",
        problems.join("\n")
    );
}

/// 自测⑦：若 `override_icon_cache` 重新出现在 `methods::host` 或 `HostError` 丢掉错误码映射 → 审计必须拦截。
#[test]
fn audit_detects_override_icon_cache_leak_and_error_mapping_gap() {
    let mut real = RealSources::load();
    real.protocol = real.protocol.replace(
        "pub const ICON_REFRESH: &str = \"host/icon.refresh\";",
        "pub const ICON_REFRESH: &str = \"host/icon.refresh\";\n    pub const ICON_OVERRIDE_CACHE: &str = \"host/icon.override_cache\";",
    );
    real.proxy = real.proxy.replace("Self::PermissionDenied", "Self::Rpc");
    let problems = audit(&real.as_sources());
    assert!(
        problems
            .iter()
            .any(|p| p.contains("override_icon_cache") && p.contains("ICON_OVERRIDE_CACHE")),
        "审计未拦截 override_icon_cache 重新暴露进 methods::host：\n{}",
        problems.join("\n")
    );
    assert!(
        problems
            .iter()
            .any(|p| p.contains("PermissionDenied") && p.contains("From<JsonRpcError>")),
        "审计未拦截 HostError 错误码映射缺失：\n{}",
        problems.join("\n")
    );
}

/// 自测⑧：注释掉 `require_permission` 调用（`//` 或 `/* ... */`）以及对调 `From<JsonRpcError>` 枚举变体都必须被拦截。
#[test]
fn audit_rejects_commented_permission_gate_and_swapped_error_variants() {
    // 1. 行注释屏蔽 `require_permission`
    let mut commented_line = RealSources::load();
    commented_line.handler = commented_line.handler.replace(
        "self.require_permission(PluginPermission::Shell, method)?;",
        "// self.require_permission(PluginPermission::Shell, method)?;",
    );
    let problems = audit(&commented_line.as_sources());
    assert!(
        problems
            .iter()
            .any(|p| p.contains("SHELL_OPEN") && p.contains("PluginPermission::Shell")),
        "行注释屏蔽 require_permission 后仍通过审计：\n{}",
        problems.join("\n")
    );

    // 2. 块注释屏蔽 `require_permission`
    let mut commented_block = RealSources::load();
    commented_block.handler = commented_block.handler.replace(
        "self.require_permission(PluginPermission::Shell, method)?;",
        "/* self.require_permission(PluginPermission::Shell, method)?; */",
    );
    let problems = audit(&commented_block.as_sources());
    assert!(
        problems
            .iter()
            .any(|p| p.contains("SHELL_OPEN") && p.contains("PluginPermission::Shell")),
        "块注释屏蔽 require_permission 后仍通过审计：\n{}",
        problems.join("\n")
    );

    // 3. 对调 `From<JsonRpcError>` 分支里的错误变体（PERMISSION_DENIED <-> QUOTA_EXCEEDED）
    let mut swapped_variants = RealSources::load();
    swapped_variants.proxy = swapped_variants
        .proxy
        .replace("Self::PermissionDenied", "Self::__TEMP_DENIED__")
        .replace("Self::QuotaExceeded", "Self::PermissionDenied")
        .replace("Self::__TEMP_DENIED__", "Self::QuotaExceeded");
    let problems = audit(&swapped_variants.as_sources());
    assert!(
        problems
            .iter()
            .any(|p| p.contains("codes::PERMISSION_DENIED") && p.contains("PermissionDenied")),
        "对调 HostError 变体后未检出 PERMISSION_DENIED 分支错配：\n{}",
        problems.join("\n")
    );
    assert!(
        problems
            .iter()
            .any(|p| p.contains("codes::QUOTA_EXCEEDED") && p.contains("QuotaExceeded")),
        "对调 HostError 变体后未检出 QUOTA_EXCEEDED 分支错配：\n{}",
        problems.join("\n")
    );

    // 4. 行注释屏蔽 `From<JsonRpcError>` 分支也必须被检出
    let mut commented_error_arm = RealSources::load();
    commented_error_arm.proxy = commented_error_arm.proxy.replace(
        "codes::PERMISSION_DENIED => Self::PermissionDenied(err.message),",
        "// codes::PERMISSION_DENIED => Self::PermissionDenied(err.message),",
    );
    let problems = audit(&commented_error_arm.as_sources());
    assert!(
        problems
            .iter()
            .any(|p| p.contains("codes::PERMISSION_DENIED") && p.contains("PermissionDenied")),
        "注释屏蔽 From<JsonRpcError> 分支后仍通过审计：\n{}",
        problems.join("\n")
    );
}
