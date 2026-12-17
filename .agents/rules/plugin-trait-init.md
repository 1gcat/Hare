---
description: Plugin Trait Init — 区分内置插件（PluginFactory(&InventoryContext) 或 init 接收 Some(PluginHandle)）与 3.0 第三方子进程插件（handle 固定为 None，经 host() HostProxy 访问宿主）
condition: "impl Plugin for|fn init\\(|PluginFactory|InventoryContext"
scope: "tool:edit(crates/hare-core/src/builtin_plugin/**), tool:write(crates/hare-core/src/builtin_plugin/**), tool:edit(crates/hare-core/src/plugin_framework/builtin_registry.rs), tool:write(crates/hare-core/src/plugin_framework/builtin_registry.rs), tool:edit(crates/hare-core/src/plugin_framework/session_dispatcher/**), tool:write(crates/hare-core/src/plugin_framework/session_dispatcher/**), tool:edit(crates/hare-core/src/kernel.rs), tool:write(crates/hare-core/src/kernel.rs), tool:edit(crates/plugin-api/src/plugin/**), tool:write(crates/plugin-api/src/plugin/**), tool:edit(crates/plugin-api/src/host/**), tool:write(crates/plugin-api/src/host/**), tool:edit(crates/plugin-sdk-rust/**), tool:write(crates/plugin-sdk-rust/**)"
---

# Plugin Trait Init

- `Plugin::init()`（`crates/plugin-api/src/plugin/plugin_trait.rs`）是 async 方法：`async fn init(&self, ctx: &PluginContext, handle: Option<Arc<PluginHandle>>) -> Result<(), PluginError>`（请求级上下文 + 可选插件服务句柄）
- **内置插件**（进程内、生命周期与宿主一致）：
  - **构造期获取**：可在 `inventory` 工厂 `PluginFactory = fn(&InventoryContext) -> BuiltinPluginSpec`（`crates/hare-core/src/plugin_framework/builtin_registry.rs`）中通过 `InventoryContext::get_handle(...)` / `i18n_manager()` 获取 `Arc<PluginHandle>` 与 `Arc<I18nManager>`（如 `file-search`）；
  - **init 期接收**：也可在 `kernel::init`（`crates/hare-core/src/kernel.rs`）Phase B 之后统一 `init` 循环中接收 `Some(handle)`（由 `host_api.register(...)` 发放）并保存到自身状态，供 `query` / `execute_action` 经句柄访问平台能力（如 `translator`）。
  - 宿主 MUST 在 Phase B 注册完成后对全部内置插件调用 `init()`（遍历 `SessionDispatcher::plugin_registry().get_all_with_metadata()`），确保 `init_ctx.locale` 携带持久化语言且句柄发放完备。
  - **内置纯组件**（`DataSource` / `ActionExecutor` / `KeywordInjector` / `Configurable`）通过工厂接收 `&InventoryContext`（`ctx.get_handle(...)`）或构造函数 `new(handle: Arc<PluginHandle>)` 获取 `PluginHandle` 是允许的。
- **3.0 第三方子进程插件**：
  - 跨进程无宿主句柄，`SessionDispatcher::run_plugin_init_barrier`（`crates/hare-core/src/plugin_framework/session_dispatcher/pipeline.rs`）经 `plugin/init` RPC 触发 `init()` 时，`handle` 参数固定为 `None`；
  - 第三方插件**禁止**（也无法）持有 `PluginHandle`，平台能力统一经 `hare_plugin_sdk_rust::host()` 返回的 `HostProxy`（`host/*` JSON-RPC）访问；`PluginContext` 仅携带 `trace_id`、`query_id`、`locale`、`plugin_id` 等请求级信息，**无**句柄访问渠道。
