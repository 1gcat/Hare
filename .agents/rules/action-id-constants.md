---
description: 动作 ID 归属与常量位置 — 跨层共享的内置动作 ID 常量留在宿主 L2 core/action_ids.rs，禁止塞进 plugin-api 公共 SDK
condition:
  - '"activate_window"'
  - 'fallback_action\s*:\s*"'
  - 'action_id\s*(==|!=)\s*"'
  - 'action_id\s*:\s*"execute"|"actionId"\s*:\s*"execute"'
  - 'pub const ACTION_[A-Z_]+\s*:\s*&str'
scope:
  - tool:read(crates/hare-core/src/core/action_ids.rs)
  - tool:edit(crates/hare-core/src/core/action_ids.rs)
  - tool:write(crates/hare-core/src/core/action_ids.rs)
  - tool:edit(crates/hare-core/src/builtin_plugin/executor/**)
  - tool:write(crates/hare-core/src/builtin_plugin/executor/**)
  - tool:edit(crates/hare-core/src/builtin_plugin/triggerable/file_search/**)
  - tool:write(crates/hare-core/src/builtin_plugin/triggerable/file_search/**)
  - tool:edit(crates/hare-core/src/builtin_plugin/detector/**)
  - tool:write(crates/hare-core/src/builtin_plugin/detector/**)
  - tool:edit(crates/hare-core/src/plugin_framework/**)
  - tool:write(crates/hare-core/src/plugin_framework/**)
  - tool:edit(crates/plugin-api/**)
  - tool:write(crates/plugin-api/**)
---

# 动作 ID 归属与常量位置

动作 ID（`ResultAction.id` / 确认载荷 `actionId` / `fallback_action`）按 `(TargetType, action_id)` 注册，**不是全局标识**：它属于声明它的那个执行器/插件。常量留在宿主内部，严禁进入公共 SDK。

## 分层

| 归属 | 常量位置 | 可见性 |
|---|---|---|
| 跨层共享的内置动作（`SessionDispatcher` L3 路由/快捷键投影与 `builtin_plugin` L4 执行器/插件共用，如 `ACTION_EXECUTE`、`ACTION_ACTIVATE_WINDOW`、`ACTION_EXECUTE_ADMIN`、`ACTION_OPEN_FOLDER`、`ACTION_FILE_SEARCH_*`） | `crates/hare-core/src/core/action_ids.rs`（宿主内部 L2） | `pub const` |
| 单个内置执行器/插件私有且不参与 `SessionDispatcher` 裁决的动作 | 该执行器/插件文件内 | `const` / `pub(crate)` |
| 第三方插件的动作 | 插件自己的代码内 | 插件私有 |
| SDK 默认动作（`ActionExecutor::supported_actions` 默认实现） | `crates/plugin-api/src/plugin/types.rs` 的内联值 | 不额外导出常量 |

- 跨模块消费方（`crates/hare-core/src/plugin_framework/session_dispatcher/confirm.rs`、`panel_policy.rs` 与 `crates/hare-core/src/builtin_plugin/executor/`、`triggerable/file_search/`）统一从 `crate::core::action_ids` 导入
- **禁止** L3（`plugin_framework/`）反向导入 L4（`builtin_plugin/`）中的常量

## 禁止

- **禁止** 往 `crates/plugin-api` 添加内置执行器的动作 ID 常量（包括 `ACTION_ACTIVATE_WINDOW`）。`plugin-api` 是面向所有第三方开发者的公共契约面，内置实现的动作 ID 一旦进入 SDK，第三方会误以为它是公共契约、后续改不动
- **禁止** 在执行器或调度器里重复声明同值常量（`const WAKE_ACTION_ID` 这类）
- **禁止** 在构造/比较处写裸字面量：`fallback_action: "execute"`、`action_id == "execute"`、`action_id: "execute"`

```rust
// ❌ 内置动作进了公共 SDK
// crates/plugin-api/src/plugin/types.rs
pub const ACTION_ACTIVATE_WINDOW: &str = "activate_window";

// ❌ 重复声明
const WAKE_ACTION_ID: &str = "activate_window";

// ✅ 宿主 L2 统一持有，L3 与 L4 共同消费（不进 plugin-api）
// crates/hare-core/src/core/action_ids.rs
pub const ACTION_EXECUTE: &str = "execute";
pub const ACTION_ACTIVATE_WINDOW: &str = "activate_window";
// builtin_plugin/executor/window_activate_executor.rs & plugin_framework/session_dispatcher/confirm.rs
use crate::core::action_ids::{ACTION_ACTIVATE_WINDOW, ACTION_EXECUTE};
```

## 原因

动作 ID 是字符串，不是类型：两处声明改一处另一处**没有编译错误**。调度器用 ID 判断「这是默认动作吗、这是唤醒动作吗」，声明处改名后路由退化成恒 false，表现是「开关打开了但回车不唤醒」，只能靠日志与真机复现。而把内置 ID 提升进 SDK，会让公共契约与宿主实现绑死，第三方插件作者无法判断哪些 ID 是自己可以用的。

## 豁免

- 插件**面板/行内动作**（`Plugin::execute_action` 的 action id，如 `builtin_plugin/detector/*` 的 `CustomPanel.actions`、translator 的 `copy_primary`）是插件私有的消息契约，不进入 `ExecutorRegistry` 路由，可用字面量；一旦它被宿主确认管道按 ID 裁决，就必须改走常量
- 只在单个文件内声明与使用的执行器私有动作（如 `plugin_framework/plugin_wake_executor.rs` 中 `PluginWakeExecutor` 的 `open`）用一个文件内 `const` 即可，不需要导出到 `core/action_ids.rs`
