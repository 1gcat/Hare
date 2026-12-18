# hare-plugin-sdk-rust

[English](README.md) | **简体中文**

Hare 第三方插件官方 Rust SDK（面向 **3.0** 协议 `PROTOCOL_VERSION = "3.0"`），封装 LSP 帧异步传输、并发调度、panic 隔离、有界日志追踪、`HostProxy` 强类型代理与 `MockHostProxy` 并行测试替身。

> 完整可编译工程见仓库根目录 [`plugin-template/`](../../plugin-template/README.zh-CN.md)、[`examples/plugins/inline-smart-demo/`](../../examples/plugins/inline-smart-demo/README.zh-CN.md) 与 [`examples/plugins/panel-ui-demo/`](../../examples/plugins/panel-ui-demo/README.zh-CN.md)。

---

## 快速开始（`PluginApp::builder()`）

### 1. 混合或纯组件入口

```rust
use hare_plugin_sdk_rust::{host, PluginApp};

fn main() {
    // 从 HARE_PLUGIN_ID 预置插件 ID，使构造期间即可使用 t_key()
    hare_plugin_sdk_rust::init();

    PluginApp::builder()
        .with_plugin(MyPlugin::new())
        // 也可只注册流水线组件而无需空的 Plugin 样板：
        // .with_data_source(MyDataSource::new())
        // .with_search_engine(MyEngine::new())
        .worker_threads(2)
        .max_concurrency(16)
        .on_shutdown(|| async {
            let _ = host().log("info", "shutting down cleanly").await;
        })
        .run();
}
```

> 单 `Plugin` 简单插件也可继续使用快捷入口 `hare_plugin_sdk_rust::run(MyPlugin::new())` 或 `PluginApp::new(MyPlugin::new()).run()`。

### 2. SDK 运行时保证

- **并发双池调度**：`read_task` 为唯一 stdin 读取者，`write_task` 为唯一原始 stdout 写入者；入站请求分别通过热路径池与常规路径池（默认各 16 并发）在 `tokio::spawn` 上并发执行，支持 `$/cancelRequest` 主动中止在途任务。
- **Stdout 保护**：启动期重定向进程级 fd 1，避免第三方库意外 `println!` 污染 JSON-RPC 帧；所有插件日志写向 `stderr`（宿主采集至 `plugin-logs/<plugin-id>.log`）。
- **Panic 隔离与自愈**：单个 handler panic 被捕获并回传结构化 `INTERNAL_ERROR`，5 秒内累计 ≥ 3 次 panic 时排空错误帧后受控退出，交由宿主按退避策略拉起。
- **有界日志与追踪**：内置 `tracing-subscriber` 遵循 `HARE_PLUGIN_LOG` / `RUST_LOG`（默认 `info`），仅将 `WARN` / `ERROR` 经有界通道（容量 `256`，满时 `try_send` 丢弃防反压）转发为 `host/log`；入站请求自动附着 `trace_id` span。
- **候选索引缓存（3.0）**：`plugin/sync_candidates` 分片重组并提交不可变 `Arc<CandidateIndex>`，热路径 `plugin/calculate_scores` 与 `booster_*` 零图标序列化开销，过期时自动返回 `CACHE_VERSION_MISMATCH (-32007)` 触发宿主补发。

---

## 强类型 `HostProxy` 与 `HostError`

调用 `hare_plugin_sdk_rust::host()` 获取当前运行时（或单元测试 `with_host` 作用域内）的 `Arc<HostProxy>`。所有 51 个 `host/*` 方法均返回结构化 `Result<T, HostError>`（单向非阻塞日志 `log_no_wait` 除外）：

```rust
pub enum HostError {
    Rpc { code: i32, message: String },
    PermissionDenied(String), // -32004: manifest [permissions].allow 缺失对应权限
    QuotaExceeded(String),    // -32005: 超过定时器/订阅/通知/磁盘/模型配额
    MethodNotFound(String),   // -32601: 宿主不支持该方法
    Timeout,
    TransportClosed,
    Encode(String),
    Decode(String),
}
```

### 方法清单与权限归属

| 分组 | `HostProxy` 方法（返回类型摘要） | 所需 `[permissions]` |
| --- | --- | --- |
| **日志 / 通知** | `log`、`log_no_wait`、`notify`、`notify_policy_changed` | 无（基础能力） |
| **图标、主题与语言** | `get_icon(&IconRequest) -> Vec<u8>`、`extract_icon`、`refresh_icon`、`app_icon_path`、`get_theme() -> Theme`、`get_system_theme() -> Theme`、`get_locale` | 无（基础能力） |
| **能力集 / SDK 配置 / 参数检查** | `capabilities`、`update_sdk_config`、`count_user_parameters`、`has_system_parameters` | 无（基础能力） |
| **插件本地存储与缓存** | `resource_{upload,put,get,delete,list}`、`cache_{put,get,delete,cleanup}` | 无（强制插件目录隔离与 256 MiB 配额） |
| **定时器** | `set_timeout`、`set_interval`、`cancel_timer`、`cancel_all_timers` | 无（上限 32 个，最小间隔 100ms） |
| **路径（枚举基址）** | `resolve_path(KnownPath::App*)` | 无（基础能力） |
| **Shell 操作** | `shell_open(OpenTarget)`、`shell_open_folder`、`shell_execute_command` | `shell` |
| **管理员提权** | `shell_execute_elevation` | `elevation` |
| **模型调用** | `model_list`、`model_info`、`model_chat`、`model_stream_chat`、`model_embedding`、`model_similarity` | `model` |
| **剪贴板与参数展开** | `set_clipboard_text`、`resolve_parameters`、`resolve_parameters_with_snapshot` | `clipboard` |
| **窗口控制** | `activate_window_by_{process,pid,title}` | `window` |
| **应用管理** | `enumerate_apps() -> Vec<AppInfo>`、`launch_app` | `apps` |
| **事件订阅** | `subscribe_{hotkey,installation,focus}`（退订 `unsubscribe_*` 免权） | `events` |
| **外部用户路径** | `resolve_path`（非 `App*`）、`resolve_lnk_target`、`localized_names_from_dir` | `path_external` |

> `icon.override_cache` 已从第三方协议下线（仅限宿主内置组件）。

### 定时器与事件订阅示例

```rust
use std::time::Duration;
use hare_plugin_api::services::hotkey::types::HotkeyEventFilter;
use hare_plugin_sdk_rust::host;

let host = host();
let timer_id = host
    .set_timeout(Duration::from_secs(5), |id| {
        tracing::info!("timer {id} fired");
    })
    .await?;
host.cancel_timer(timer_id).await?;

host.subscribe_hotkey("keys", HotkeyEventFilter::All, |event| {
    tracing::info!("hotkey: {event:?}");
})
.await?;
```

事件回调与定时器回调应尽快返回，耗时逻辑请自行 `tokio::spawn`。

---

## 并行单元测试（`mock` feature + `MockHostProxy`）

启用 `hare-plugin-sdk-rust = { version = "0.1", features = ["mock"] }` 后，即可在多个 `#[tokio::test]` 中**完全并行**测试插件逻辑（基于 `tokio::task_local!` 作用域隔离，无全局锁争用）：

```rust
#[cfg(test)]
mod tests {
    use hare_plugin_api::PluginContext;
    use hare_plugin_sdk_rust::{with_host, HostError, MockHostProxy};

    #[tokio::test]
    async fn handles_permission_denied() {
        let mock = MockHostProxy::new();
        mock.set_locale("zh-Hans");
        mock.stub_host_error(
            "host/clipboard.set_text",
            HostError::PermissionDenied("clipboard not granted".into()),
        );

        with_host(mock.host_proxy(), async {
            let mut ctx = PluginContext::new("trace-test");
            ctx.with_plugin_id("com.example.demo".into());
            assert_eq!(ctx.t_key("hello"), "plugin.com.example.demo.hello");

            let err = hare_plugin_sdk_rust::host()
                .set_clipboard_text("hi")
                .await
                .unwrap_err();
            assert!(matches!(err, HostError::PermissionDenied(_)));
        })
        .await;
    }
}
```

- 常用打桩方法：`set_locale`、`set_theme`、`set_apps`、`set_icon`、`set_models`、`set_resolved_path`、`stub_result`、`stub_error`、`stub_host_error`、`on_request`、`recorded_calls`、`calls_for`。
- `i18n` 键值生成优先使用无状态的 `ctx.t_key("key")`；无上下文的场景（如初始化期间）可用 `set_plugin_id_for_test("com.example.demo")`（线程局部隔离）配合 `t_key("key")`。

---

## 离线开发 CLI 工具链

通过随仓附带的 `hare` CLI 即可完成脚手架创建、打包前离线合规校验与标准 `.zip` 打包：

```bash
hare plugins new my-plugin --kind inline   # inline | panel | datasource
hare plugins validate ./my-plugin          # 校验 manifest.toml、[permissions]、i18n、[ui]、路径安全
hare plugins pack ./my-plugin --build      # 自动编译 Release 产物、跳过 target/ 与 .git/ 并生成规范 .zip
```

---

## License & 授权边界

- 本 crate（`hare-plugin-sdk-rust`）与 [`hare-plugin-api`](../plugin-api/README.zh-CN.md)、[`hare-plugin-protocol`](../plugin-protocol/README.zh-CN.md)、`hare-plugin-host` 均采用 **Apache-2.0** 许可证。
- Hare 宿主主程序（`hare-gpui` / `hare-core`）采用 **GPL-3.0-only**；插件以独立子进程通过 JSON-RPC 2.0 协议与宿主通信，不构成同一二进制衍生作品。
