---
description: 配置组件命名规范 — component_id 用 kebab-case + -config 后缀，setting key 用 snake_case
condition: "component_id|kebab|snake_case|_CONFIG_ID|ComponentCore::new"
scope: "tool:edit(crates/hare-core/src/builtin_plugin/**), tool:write(crates/hare-core/src/builtin_plugin/**), tool:edit(crates/hare-core/src/core/**), tool:write(crates/hare-core/src/core/**), tool:edit(app/src/settings/**), tool:write(app/src/settings/**)"
---

# 配置组件命名规范

- `component_id`：**必须** 使用 kebab-case，**必须** 以 `-config` 后缀结尾（如 `"hotkey-config"`、`"window-behavior-config"`、`"appearance-config"`）。此后缀用于标识该组件为配置组件，与 `-source`（DataSource）、`-executor`（ActionExecutor）等命名惯例保持一致
- Setting JSON key：**必须** 使用 snake_case（如 `"open_search_bar"`、`"is_esc_hide_window_priority"`）
- GPUI 设置页直接经 `ConfigManager` 读取当前值，key 名与后端一致
- 新增/重命名 key 时，schema、持久化结构与设置页视图 **同一 commit** 中同步修改
- GPUI 视图需要定位组件时，优先直接导入 `hare_core` 导出的 `pub const *_CONFIG_ID` 常量（如 `HELP_AGENT_CONFIG_ID`、`APPEARANCE_CONFIG_ID`、`SMART_TRIGGER_CONFIG_ID`、`WINDOW_BEHAVIOR_CONFIG_ID`、`MODEL_CONFIG_ID`）；仅当组件 ID 私有于 `builtin_plugin/config/` 无共享常量时（如 `"icon-override-config"`），才在视图写字面量并在改 ID 时**同一 commit** 同步。
