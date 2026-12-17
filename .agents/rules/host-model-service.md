---
description: 宿主统一模型服务层 — ModelManager 聚合 ModelProvider，经 ModelService trait 暴露，translate/AI 助手/语义搜索及第三方插件消费 host/model.* RPC
condition: "ModelManager|ModelProvider|ModelService|ModelDefaults|model\\.list|model\\.defaults|model\\.chat|model\\.embedding|model\\.similarity|MODEL_CONFIG_ID|ModelError"
scope: "tool:read(crates/hare-core/src/core/model/**), tool:edit(crates/hare-core/src/core/model/**), tool:write(crates/hare-core/src/core/model/**), tool:read(crates/hare-core/src/builtin_plugin/config/model_config.rs), tool:edit(crates/hare-core/src/builtin_plugin/config/model_config.rs), tool:write(crates/hare-core/src/builtin_plugin/config/model_config.rs), tool:edit(crates/hare-core/src/builtin_plugin/config/help_agent_config.rs), tool:write(crates/hare-core/src/builtin_plugin/config/help_agent_config.rs), tool:edit(crates/hare-core/src/core/agent/**), tool:write(crates/hare-core/src/core/agent/**), tool:edit(app/src/settings/models/**), tool:write(app/src/settings/models/**), tool:edit(crates/plugin-protocol/src/methods.rs), tool:write(crates/plugin-protocol/src/methods.rs), tool:read(crates/hare-core/src/plugin_framework/host_handler.rs), tool:edit(crates/hare-core/src/plugin_framework/host_handler.rs), tool:write(crates/hare-core/src/plugin_framework/host_handler.rs), tool:read(crates/plugin-api/src/services/model/**), tool:edit(crates/plugin-api/src/services/model/**), tool:write(crates/plugin-api/src/services/model/**), tool:read(crates/hare-core/src/builtin_plugin/triggerable/translator/**), tool:edit(crates/hare-core/src/builtin_plugin/triggerable/translator/**), tool:write(crates/hare-core/src/builtin_plugin/triggerable/translator/**)"
---

# 宿主统一模型服务层

宿主（`crates/hare-core`）对 AI 模型的访问统一收敛到 `crates/hare-core/src/core/model/` 模型服务层，**不分散在消费插件或视图层中**。

## 结构

- `ModelManager`（`core/model/mod.rs`）聚合所有 `Arc<dyn ModelProvider>`（含多实例内置提供方与插件提供方），本身 `impl ModelService`。按 `model_id` 的首个 `{provider}/` 前缀路由到对应 provider，并以不可变 `ModelCatalogSnapshot` 保证提供方映射、模型清单与全局默认解析同代一致
- 统一模型配置组件 ID：`MODEL_CONFIG_ID = "model-config"`（`core/model/settings.rs` 常量），持久化顶层 `ModelConfigSettings`（`defaults: ModelDefaultsSettings` + `providers: Vec<ProviderConfig>`），由 `builtin_plugin/config/model_config.rs`（`ModelConfigComponent`）注册与校验
- `core/model/` 子模块：
  - `settings.rs`：`ModelConfigSettings`、`ModelDefaultsSettings`、`ProviderConfig`、`ProviderProtocol`、`ModelEntryConfig`（`Chat` / `Embedding`）、`validate_model_config_settings`
  - `presets.rs`：只读内置厂商预设静态表（`builtin_presets()` / `find_preset()`）与唯一实例 ID 生成/校验（`generate_provider_id()` / `is_valid_provider_id()`），视图层不得另行维护厂商地址表
  - `discovery.rs`：远端连通性探测（`test_provider_connection`）与可搜索模型拉取元数据补全（`fetch_remote_models`，含 OpenAI `/models` 启发式分类与 Ollama `/api/tags` + 并发 `/api/show`）；GPUI 视图层禁止直接发起 `reqwest` / `ollama-rs` 请求
  - `ollama_provider.rs` / `openai_compatible_provider.rs`：内置协议实现，统一通过 `list_configured_models` 暴露显式纳管的启用模型
  - `embedding_cache.rs` / `model_profiles.rs` / `compose.rs`：embedding 缓存、模板档案与模板渲染
- trait 与公共数据类型定义在 `crates/plugin-api/src/services/model/`：
  - `ModelService`（消费侧：`list_models` / `model_info` / `default_models` / `chat` / `stream_chat` / `embedding` / `similarity`）
  - `ModelProvider`（实现侧，额外含 `provider_id` / `cache_namespace`）
  - `ModelInfo` 含 `provider`（实例 ID）与 `provider_name`（用户配置显示名，空串时由消费方回退 `provider`）
  - `ModelDefaults`（`chat_model: Option<String>`、`embedding_model: Option<String>`）：当默认目标所属提供商或模型被禁用时解析为 `None`，持久化设置保留以便重新启用后恢复

## 约束

- **禁止** 在 `builtin_plugin/` 的消费插件或 `app/` 视图中直接实现模型接入/网络探测——推理经 `PluginHandle` 或 `ModelManager` 调用，连通性测试与模型发现经 `ModelManager` 委托 `discovery.rs`
- 内置或插件模型配置变更经 `ModelManager::handle_config_event` 响应 `MODEL_CONFIG_ID`：先摘除上一代内置提供方 ID（不误删第三方插件提供方），再注册启用中的新内置提供方并原子刷新快照
- 配置组件 `apply_settings` 必须先做 schema 与 `validate_model_config_settings` 校验，解析或校验失败直接返回 `ConfigError::ValidationFailed` 拒绝保存（防止静默清空提供商与 API Key）
- provider 的 `cache_namespace()` 仅使用 `provider:base_url`，**禁止** 把全量 models JSON 掺入命名空间——否则无关配置改动会清空整个 embedding 缓存
- 消费方（如 `translator`、`help-agent-config`）下拉选项统一复用 `core::model::build_chat_model_options`，首项为 `modelId: ""` 的「跟随全局默认」

## 对外 RPC

- 第三方插件经 `host/model.list`、`host/model.defaults`、`host/model.chat`、`host/model.embedding`、`host/model.similarity`（`crates/plugin-protocol/src/methods.rs`）访问宿主模型能力（`PluginPermission::Model` 鉴权）
- `host_handler.rs` 分发这些 RPC 到 `PluginHandle` / `ModelManager`，`ModelError` → JSON-RPC 错误码映射在 `model_error_to_rpc`
