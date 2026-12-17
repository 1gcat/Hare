---
description: 配置数据流分层规范 — 运行时类型、存储类型、转换函数的三层职责分离
condition:
  - 'get_settings'
  - 'get_component_setting'
scope: "tool:read(crates/hare-core/src/builtin_plugin/config/**), tool:edit(crates/hare-core/src/builtin_plugin/config/**), tool:write(crates/hare-core/src/builtin_plugin/config/**), tool:read(crates/hare-core/src/core/config/**), tool:edit(crates/hare-core/src/core/config/**), tool:write(crates/hare-core/src/core/config/**), tool:read(crates/hare-core/src/core/bias_rule.rs), tool:edit(crates/hare-core/src/core/bias_rule.rs), tool:write(crates/hare-core/src/core/bias_rule.rs), tool:edit(crates/hare-core/src/core/model/settings.rs), tool:write(crates/hare-core/src/core/model/settings.rs), tool:edit(crates/hare-core/src/core/agent/settings.rs), tool:write(crates/hare-core/src/core/agent/settings.rs), tool:edit(crates/hare-core/src/core/exclusion_rule.rs), tool:write(crates/hare-core/src/core/exclusion_rule.rs), tool:edit(crates/hare-core/src/state/app_state.rs), tool:write(crates/hare-core/src/state/app_state.rs), tool:read(crates/hare-core/src/kernel.rs), tool:edit(crates/hare-core/src/kernel.rs), tool:write(crates/hare-core/src/kernel.rs), tool:read(crates/hare-core/src/plugin_framework/session_dispatcher/**), tool:edit(crates/hare-core/src/plugin_framework/session_dispatcher/**), tool:write(crates/hare-core/src/plugin_framework/session_dispatcher/**), tool:read(crates/hare-core/src/plugin_framework/candidate_pipeline.rs), tool:edit(crates/hare-core/src/plugin_framework/candidate_pipeline.rs), tool:write(crates/hare-core/src/plugin_framework/candidate_pipeline.rs), tool:read(crates/hare-core/src/plugin_framework/executor_registry.rs), tool:edit(crates/hare-core/src/plugin_framework/executor_registry.rs), tool:write(crates/hare-core/src/plugin_framework/executor_registry.rs), tool:read(crates/hare-core/src/window/**), tool:edit(crates/hare-core/src/window/**), tool:write(crates/hare-core/src/window/**), tool:read(crates/plugin-api/src/services/**), tool:edit(crates/plugin-api/src/services/**), tool:write(crates/plugin-api/src/services/**)"
---

# 配置数据流分层规范
| 层 | 位置 | 包含 | 禁止 |
|---|---|---|---|
| **运行时类型** | `core/` 或 `crates/plugin-api/` | 消费方需要的纯数据 struct，`#[derive(Debug, Clone)]` | `#[derive(Serialize, Deserialize)]`、持久化逻辑 |
| **存储类型**（Settings） | `core/config/<component>_settings.rs`、`core/<domain>/settings.rs`（同域消费侧持有配置 id + 结构，如 `core/model/settings.rs`、`core/agent/settings.rs`）或 `builtin_plugin/config/<component>.rs` | serde struct，`#[derive(Serialize, Deserialize)]`，每字段 `#[serde(rename, default)]` | 引用 `ConfigManager`、包含业务方法 |
| **转换函数** | 与存储类型同文件 | `pub(crate) fn settings_to_xxx(settings: &Settings) -> RuntimeType` | 依赖 `ConfigManager` |

> **投影类型不属于运行时类型**：`core/config/models.rs` 中只承载下发形状的类型
> （组件概览、组件 schema）可 derive serde 并逐字段 `#[serde(rename)]`；被业务逻辑
> 消费的配置运行时类型仍禁止 derive serde。投影如何派生见 `projection-single-source` 规则。

## 配置默认值来源

- 配置默认值**唯一来源是后端**：serde `default` / `default = "fn"` + schema `.default(...)`
  必须指向同一常量；GPUI 设置页与插件兜底表单都消费 schema 值，不写死默认值。
- 若 schema 下发 `.default`，视图优先消费下发值；确需展示层回退时，回退值**必须**注释互指后端 default 函数，且仅作展示，不参与业务裁决。

## 依赖方向

- 运行时类型（`core/`）→ 无业务依赖，被所有层引用
- 共享存储类型 + 转换函数 + `*_CONFIG_ID`（L2 `core/config/<component>_settings.rs`）→ 供 L3（`plugin_framework/` / `window/`）、L4（`builtin_plugin/` / `state/`）、L6（`kernel.rs`）及 `app/` 统一导入
- 仅组件私有的存储类型（无跨层消费者）→ 留在 `builtin_plugin/config/<component>.rs`，可引用 `core/` 中的运行时类型

**禁止**：
- **禁止** L3（`plugin_framework/`、`window/`）或 L2（`core/`）反向导入 L4（`builtin_plugin/`）中的 Settings 类型、ID 常量或转换函数；跨层共享配置必须落在 L2 `core/config/`
- 存储类型/转换函数所在模块 import `ConfigManager`
- 运行时类型做 serde 反序列化（那属于转换函数的职责）
- 消费方直接 `serde_json::from_value::<RuntimeType>` 跳过 Settings 类型
- 裸单字段读取（如已废弃并移除的 `ConfigManager::get_component_setting(...).as_bool()/.as_str()`）：绕过 Settings 类型与 serde 默认值会导致字段改名/改默认值时静默漂移；该方法已从全仓移除，禁止重新引入或手写裸 JSON 字段探测，统一用 `get_settings(...)` + `serde_json::from_value::<Settings>`

## 消费方标准写法

```rust
// bias 示例
let rules: Vec<BiasRule> = config_manager
    .get_settings("bias-config")
    .and_then(|v| match serde_json::from_value::<BiasSettings>(v) {
        Ok(s) => Some(s),
        Err(e) => {
            tracing::warn!(error = %e, "反序列化 bias-config 失败，回退默认");
            None
        }
    })
    .map(|s| bias_settings_to_rules(&s))
    .unwrap_or_default();

// hotkey 示例
let hotkey_config = config_manager
    .get_settings("hotkey-config")
    .and_then(|v| serde_json::from_value::<HotkeySettings>(v).ok())
    .map(|s| settings_to_hotkey_config(&s));
```

## 三种生命周期角色

| 组件 | 运行时类型位置 | 存储类型位置 | 转换函数位置 |
|---|---|---|---|
| 快捷键（hotkey） | `crates/plugin-api/src/services/hotkey/types.rs` (`HotkeyConfig`) | `crates/hare-core/src/core/config/hotkey_settings.rs` (`HotkeySettings`) | `crates/hare-core/src/core/config/hotkey_settings.rs` |
| 固定偏移（bias） | `crates/hare-core/src/core/bias_rule.rs` (`BiasRule`) | `crates/hare-core/src/core/config/bias_settings.rs` (`BiasSettings`) | `crates/hare-core/src/core/config/bias_settings.rs` |

新增类似组件时**必须**按此表创建对应的三件套。

> 注意：上表仅为示例（hotkey、bias），其他配置组件（appearance、general、smart_trigger、window_behavior、exclusion 等共享 Settings 在 `core/config/*_settings.rs`；仅组件自用的配置如 auto_refresh_config、icon_override_config、candidate_registry_config、installation_monitor_config 在 `builtin_plugin/config/<component>.rs`）同样遵循三层分离原则：运行时类型在 `core/` 或 `crates/plugin-api/src/services/<domain>/types.rs`；存储类型和转换函数在 `core/config/` 或 `builtin_plugin/config/<component>.rs`。
