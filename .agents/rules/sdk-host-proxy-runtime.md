---
description: 第三方插件 SDK host() 代理与 3.0 关停序列 — 生产态经 OnceLock 代理，mock 测试态支持 with_host 作用域桩；关停先发 plugin/shutdown 再关 stdin EOF
condition: "HOST_PROXY|fn host\\(|run_with_io|with_host|stdin|EOF|select!|HostProxy|host_proxy|plugin/shutdown"
scope: "tool:read(crates/plugin-sdk-rust/**), tool:edit(crates/plugin-sdk-rust/**), tool:write(crates/plugin-sdk-rust/**), tool:read(crates/plugin-host/**), tool:edit(crates/plugin-host/**), tool:write(crates/plugin-host/**), tool:read(crates/hare-core/src/plugin_framework/host_handler.rs), tool:edit(crates/hare-core/src/plugin_framework/host_handler.rs), tool:write(crates/hare-core/src/plugin_framework/host_handler.rs)"
---

# SDK host() 代理与进程退出契约（3.0）

## host() 代理

- **生产态**（`#[cfg(not(test))]`，`crates/plugin-sdk-rust/src/runtime.rs`）：SDK 用 `HOST_PROXY: OnceLock<Arc<HostProxy>>` 存宿主代理，`host()` 返回其 `Arc`；在 `run()` / `run_with_io()` 握手初始化之前（且无局部作用域注入时）调用 `host()` **panic**
- **局部作用域注入与测试态**：`with_host(proxy, fut)` 仅在 `#[cfg(any(test, feature = "mock"))]` 下提供，而 `PluginAppBuilder::with_host_proxy(proxy)`（即 `PluginApp::builder().with_host_proxy(proxy)`）无条件公开；二者均基于 `tokio::task_local! SCOPED_HOST_PROXY` 在异步/请求派发作用域内覆盖 `host()`，支持并行 `#[tokio::test]` 无全局状态冲突；`host()` 优先读取 `SCOPED_HOST_PROXY`，未命中再回退全局 `HOST_PROXY`（SDK crate 内部 `#[cfg(test)]` 下全局 `HOST_PROXY` 使用 `RwLock<Option<Arc<HostProxy>>>` 配合 `TestHostProxyGuard` 复位）
- `HostProxy`（`crates/plugin-sdk-rust/src/host_proxy.rs`）暴露强类型宿主能力方法：`model_list`/`model_info`/`model_chat`/`model_stream_chat`（返回 `ModelChatStream`）/`model_embedding`/`model_similarity`/`get_theme`/`get_locale` 等，内部走 JSON-RPC 到宿主 `host/*` 端点

## 关键陷阱

- **生产路径禁止仅依赖 `task_local!` 传递全局代理**：`tokio::task_local!` 不跨非受控 `tokio::spawn` 继承，dispatch task 内自行 spawn 的任务调 `host()` 会 panic（`cannot access a task-local storage value`）→ 表现为插件 RPC 超时（如 `Configuration apply failed: timeout`）。生产全局回退必须保持 `OnceLock`；`SCOPED_HOST_PROXY` 仅服务 `with_host` 异步测试桩与 `with_host_proxy` 显式作用域覆盖
- `host()` 在生产态只能在 `run()` 握手之后、插件 dispatch 回调内调用

## 3.0 优雅关停与进程退出

- **关停序列**（`PluginProcess::shutdown` in `crates/plugin-host/src/process.rs`）：
  1. 标记 `ProcessState::Stopped`（早于任何终止动作，防止 watchdog 误判崩溃触发重启）
  2. 发送 `plugin/shutdown` RPC（经 `shutdown_plugin_once` 幂等发送，上限 1.5s 且不超过总预算）→ SDK（`crates/plugin-sdk-rust/src/runtime.rs`）依次执行全部组件的 `Configurable::shutdown().await` 及 `PluginAppBuilder::on_shutdown` 清理钩子
  3. 关闭 stdin（`close_transport()`）→ SDK `read_task` 收到 stdin EOF 后退出主循环（`RuntimeExitReason::Eof`）并排空出站消息
  4. 等待 watchdog 回收进程；超时则通过 `force_kill()`（Job Object / 句柄 / `taskkill`）强杀并等待释放文件锁，最后 `terminate_job()` 清理孙进程
- 插件侧：`Configurable::shutdown()` 与 `on_shutdown` 应在 1.5s 预算内完成，stdin EOF 后不得继续持有阻塞资源；拖沓会让宿主走强杀兜底路径
