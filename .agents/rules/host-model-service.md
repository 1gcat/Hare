---
description: 宿主统一模型池服务层 — ModelManager 聚合多协议 ModelProvider（OpenAI 兼容 / Anthropic / Ollama / 第三方），经 ModelService trait 与 host/model.* RPC 面向系统功能、内置插件与第三方插件一视同仁暴露
condition: "ModelManager|ModelProvider|ModelService|AnthropicProvider|AnthropicAuthMode|ModelPickerFilter|WidgetHint::Model|ModelThinkingBlock|model\\.list|model\\.info|model\\.chat|model\\.stream_chat|model\\.stream_cancel|model\\.stream_chunk|model\\.embedding|model\\.similarity|MODEL_CONFIG_ID|ModelError|FetchModelsError|ConnectionTestOutcome"
scope: "tool:read(crates/hare-core/src/core/model/**), tool:edit(crates/hare-core/src/core/model/**), tool:write(crates/hare-core/src/core/model/**), tool:read(crates/hare-core/src/builtin_plugin/config/model_config.rs), tool:edit(crates/hare-core/src/builtin_plugin/config/model_config.rs), tool:write(crates/hare-core/src/builtin_plugin/config/model_config.rs), tool:edit(crates/hare-core/src/builtin_plugin/config/help_agent_config.rs), tool:write(crates/hare-core/src/builtin_plugin/config/help_agent_config.rs), tool:edit(crates/hare-core/src/core/agent/**), tool:write(crates/hare-core/src/core/agent/**), tool:edit(app/src/settings/models/**), tool:write(app/src/settings/models/**), tool:edit(app/src/settings/model_picker.rs), tool:write(app/src/settings/model_picker.rs), tool:edit(app/src/settings/assistant.rs), tool:write(app/src/settings/assistant.rs), tool:edit(crates/plugin-protocol/src/methods.rs), tool:write(crates/plugin-protocol/src/methods.rs), tool:read(crates/hare-core/src/plugin_framework/host_handler.rs), tool:edit(crates/hare-core/src/plugin_framework/host_handler.rs), tool:write(crates/hare-core/src/plugin_framework/host_handler.rs), tool:read(crates/plugin-api/src/services/model/**), tool:edit(crates/plugin-api/src/services/model/**), tool:write(crates/plugin-api/src/services/model/**), tool:read(crates/hare-core/src/builtin_plugin/triggerable/translator/**), tool:edit(crates/hare-core/src/builtin_plugin/triggerable/translator/**), tool:write(crates/hare-core/src/builtin_plugin/triggerable/translator/**)"
---

# 宿主统一模型池服务层

宿主（`crates/hare-core`）对 AI 模型的管理与调用统一收敛到 `crates/hare-core/src/core/model/` 纯模型池服务层，**不分散在消费插件或视图层中**；模型管理仅管理提供商与启用模型，不维护全局默认对话/向量模型，不耦合任何消费方。

## 结构

- `ModelManager`（`core/model/mod.rs`）聚合所有 `Arc<dyn ModelProvider>`（含多实例内置提供方与第三方插件提供方），本身 `impl ModelService`。按 `model_id` 的首个 `{provider}/` 前缀路由到对应 provider，并以不可变 `ModelCatalogSnapshot` 保证提供方映射与模型清单同代一致
- 统一模型配置组件 ID：`MODEL_CONFIG_ID = "model-config"`（`core/model/settings.rs` 常量），持久化纯提供商清单 `ModelConfigSettings { providers: Vec<ProviderConfig> }`，由 `builtin_plugin/config/model_config.rs`（`ModelConfigComponent`）注册与校验
- `core/model/` 子模块：
  - `settings.rs`：`ModelConfigSettings`、`ProviderConfig`（含 `preset_id`、`plan_id`、`anthropic_auth`）、`ProviderProtocol`（`OpenAiCompatible` / `Anthropic` / `Ollama`）、`AnthropicAuthMode`（`XApiKey` / `Bearer`）、`ModelEntryConfig`（`Chat` / `Embedding`）、`validate_model_config_settings`
  - `presets.rs`：14 家内置厂商与计费套餐两级只读静态目录（`VendorPreset` / `PlanPreset` / `ProtocolEndpoint`，含按量 API 与 OpenCode Go / 阿里云百炼 Token Plan & Coding Plan / 小米 Token Plan / 智谱 Coding Plan / Kimi Code / 火山方舟 Coding Plan / MiniMax 大陆与国际版等），经 `builtin_vendors()` / `find_vendor()` / `find_plan()` / `find_endpoint()` / `default_provider_id_base()` / `generate_provider_id()` 暴露；视图层不得另行维护厂商地址表或推荐模型表
  - `discovery.rs`：远端连通性探测（`test_provider_connection` 返回 `ConnectionTestResult`，经 `ConnectionTestOutcome::{ModelsListed, ListingUnsupported}` 区分「已列出模型」与「端点可达但不开放 `/models`」）与模型清单拉取（`fetch_remote_models` 返回 `Result<Vec<DiscoveredModel>, FetchModelsError>`，遇 HTTP 404/405 返回 `FetchModelsError::ListingUnsupported` 供 UI 回退至 `PlanPreset::suggested_models`）；GPUI 视图层禁止直接发起 `reqwest` / `ollama-rs` 请求
  - `openai_compatible_provider.rs` / `anthropic_provider.rs` / `ollama_provider.rs`：三种内置协议实现，统一通过 `list_configured_models` 暴露显式纳管的启用模型；`AnthropicProvider` 零新增外部依赖，原生处理 `x-api-key` 与 `Authorization: Bearer` 互斥鉴权及多轮工具调用中的 `thinking_blocks` 原样回传
  - `embedding_cache.rs` / `model_profiles.rs` / `compose.rs`：embedding 缓存、模板档案与模板渲染
- trait 与公共数据类型定义在 `crates/plugin-api/src/services/model/`：
  - `ModelService`（消费侧：`list_models` / `model_info` / `chat` / `stream_chat` / `embedding` / `similarity`）
  - `ModelProvider`（实现侧，额外含 `provider_id` / `cache_namespace`）
  - `ModelInfo` 含 `provider`（实例 ID）与 `provider_name`（用户配置显示名，空串时由消费方回退 `provider`）
  - `ModelThinkingBlock` / `ModelChatMessage::thinking_blocks` / `ModelStreamChunk::ThinkingBlocks`：多轮推理块端到端结构化透传

## 约束

- **纯模型池与就地配置**：严禁重新引入全局默认对话/向量模型或把消费方配置塞回常规设置或模型管理页；系统功能（如「问 AI」的 `help-agent-config` 归属 `Category::Assistant` 并由页内顶栏与设置 Sheet 管理）、内置插件（如 `translator`）与第三方插件一律按需从模型池自主选用模型
- **声明式选模一视同仁**：任意配置组件（内置或第三方）均可使用 `SchemaBuilder::model(..., ModelPickerFilter)` / `WidgetHint::Model { filter }` 声明原生模型池选择器，由 `app/src/settings/model_picker.rs` 与 `ComponentForm` 自动渲染实时下拉、失效保底回显与「前往模型管理…」跳转
- **禁止** 在 `builtin_plugin/` 的消费插件或 `app/` 视图中直接实现模型接入/网络探测——推理经 `PluginHandle` 或 `ModelManager` 调用，连通性测试与模型发现经 `ModelManager` 委托 `discovery.rs`
- 内置或插件模型配置变更经 `ModelManager::handle_config_event` 响应 `MODEL_CONFIG_ID`：先摘除上一代内置提供方 ID（不误删第三方插件提供方），再注册启用中的新内置提供方并原子刷新快照
- 配置组件 `apply_settings` 必须先做 schema 与 `validate_model_config_settings` 校验，解析或校验失败直接返回 `ConfigError::ValidationFailed` 拒绝保存
- provider 的 `cache_namespace()` 仅使用 `provider:base_url`（或协议前缀 + `base_url`），**禁止** 把全量 models JSON 掺入命名空间——否则无关配置改动会清空整个 embedding 缓存

## 对外 RPC（内置与第三方插件能力完全对等）

- 第三方插件经 `host/model.list`、`host/model.info`、`host/model.chat`、`host/model.stream_chat`、`host/model.stream_cancel`、`host/model.embedding`、`host/model.similarity`（`crates/plugin-protocol/src/methods.rs`）访问宿主模型池；除 `host/model.stream_cancel` 为默认开放清理能力外，其余均受 `PluginPermission::Model` 鉴权
- `host/model.stream_chat` 经 `PluginEventSink::notify_reliable`（256 槽有界 FIFO 独立通道）向插件推送 `plugin/model.stream_chunk`（含 `Delta` / `Thinking` / `ThinkingBlocks` / `ToolCalls` / `Usage` / `Done` / `Error`）；受全局 4 路并发信号量约束，`stream_cancel`、`detach_event_sink()` 或慢消费投递失败时必须立即中止上游流并经 RAII guard 归还信号量许可
- `host_handler.rs` 分发这些 RPC 到 `PluginHandle` / `ModelManager`，`ModelError` → JSON-RPC 错误码映射在 `model_error_to_rpc`
