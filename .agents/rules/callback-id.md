---
description: PluginHandle 回调 ID 规范 — ID 自动被 plugin_id 前缀化（宿主 impl PluginHost 处执行），禁止手动添加前缀，注销在 on_settings_changed 或 drop 时
condition: "register_hotkey_callback|unregister_hotkey_callback|register_installation_callback|unregister_installation_callback|register_focus_callback|unregister_focus_callback"
scope: "tool:edit(crates/hare-core/src/**), tool:write(crates/hare-core/src/**), tool:edit(crates/plugin-api/src/host/**), tool:write(crates/plugin-api/src/host/**)"
---

# PluginHandle 回调 ID 规范

- 通过 PluginHandle 注册回调时，ID 自动被 plugin_id 前缀化（如 `"core:search_bar_toggle"`）；前缀化在宿主 `PluginHost` 实现（`HostApi`/mock）内部执行——委托方（PluginHandle）传入 plugin_id 与原始 ID，宿主拼装 `"{plugin_id}:{id}"`。**必须** 避免手动添加前缀
- 回调注销 **必须** 在 `on_settings_changed()` 或组件 drop 时执行
