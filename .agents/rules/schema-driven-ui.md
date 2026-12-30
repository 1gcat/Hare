---
description: 设置页采用 ComponentForm 通用 Schema 表单与子域独立视图分离，schema 只保留数据契约，CommitPolicy 控制即时/暂存提交，strip_transient 单一权威
condition: "SettingDefinition|SchemaBuilder|SchemaKind|WidgetHint|FieldUiMetadata|strip_transient|ComponentForm|CommitPolicy"
scope: "tool:edit(crates/plugin-api/src/config/**), tool:write(crates/plugin-api/src/config/**), tool:edit(crates/hare-core/src/core/config/setting_builders.rs), tool:write(crates/hare-core/src/core/config/setting_builders.rs), tool:edit(crates/hare-core/src/core/config/manager.rs), tool:write(crates/hare-core/src/core/config/manager.rs), tool:edit(crates/hare-core/src/builtin_plugin/config/**), tool:write(crates/hare-core/src/builtin_plugin/config/**), tool:edit(app/src/settings/**), tool:write(app/src/settings/**)"
---

# 设置 schema 的职责与 GPUI 设置页架构

- `SettingDefinition` / `SchemaKind` / `WidgetHint` 是数据契约：默认值、校验、持久化、AI 说明书检索与第三方插件 schema 共用。
- **内置可配置组件**统一经专用通用 Schema 表单视图 `ComponentForm`（`app/src/settings/form/`）渲染，**管理/工具页**按子域独立视图实现（`app/src/settings/models/` `ModelsPage`、`app/src/settings/plugins.rs` `PluginsPage`、`app/src/settings/assistant.rs` `AssistantPage`、`app/src/settings/debug.rs` `DebugPage`、`app/src/settings/about.rs` `AboutPage`），辅以共享 Chrome（`app/src/settings/chrome.rs` 顶栏脊柱/分组容器/`SaveIndicator`）、统一模型选择器（`app/src/settings/model_picker.rs`，驱动 `WidgetHint::Model`）与外观实时预览（`app/src/settings/appearance_preview.rs`），由 `SettingsShell`（`app/src/settings/shell.rs`）经私有 `SettingsSubView` 生命周期契约统一协调；**`SettingsContribution::strip_transient`**（`crates/plugin-api/src/config/setting_def.rs`）是 `transient: true` 字段剔除的**唯一权威**，`ComponentForm`（保存前）与后端 `ConfigManager` 共用该方法，严禁在 UI 层另写第二套递归剔除逻辑。
- **提交策略（`CommitPolicy`）**：内置 `Configurable` 默认 `CommitPolicy::ImmediateAllowed`（值变更即时保存 + 失败回滚 + `SaveIndicator` 反馈）；远端第三方插件 `RemoteComponent` 覆写为 `CommitPolicy::Staged`（显式暂存确认提交）。
- **第三方插件设置**：没有 UI 脚本时复用 `ComponentForm` 原生 schema 页签渲染（支持 text / number / toggle / select / path 等基础控件与受限布局）；有 UI 脚本时经 `app/src/shell.rs`（`gpui-shell`）脚本设置页承载。
- 新增 `SchemaKind` / `WidgetHint` 变体时，同时更新 `app/src/settings/form/` 的渲染与校验支持。
- 设置页的数据来源始终是后端 `ConfigManager`（与 `AppState` 编排入口）；视图不得缓存第二份配置真相。
