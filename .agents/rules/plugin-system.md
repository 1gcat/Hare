---
description: 插件系统总览：inventory 自动注册、Configurable 生命周期、CandidatePipeline、SearchPipeline、事件驱动解耦
condition: "inventory::submit|collect_all_builtin_entries|PluginRuntimeEvent|Configurable|CandidatePipeline|SearchPipeline|builtin_registry"
scope: "tool:read(crates/hare-core/src/builtin_plugin/**), tool:edit(crates/hare-core/src/builtin_plugin/**), tool:write(crates/hare-core/src/builtin_plugin/**), tool:read(crates/hare-core/src/plugin_framework/**), tool:edit(crates/hare-core/src/plugin_framework/**), tool:write(crates/hare-core/src/plugin_framework/**), tool:read(crates/hare-core/src/core/**), tool:edit(crates/hare-core/src/core/**), tool:write(crates/hare-core/src/core/**), tool:read(crates/plugin-api/src/plugin/**), tool:edit(crates/plugin-api/src/plugin/**), tool:write(crates/plugin-api/src/plugin/**), tool:read(crates/plugin-api/src/host/**), tool:edit(crates/plugin-api/src/host/**), tool:write(crates/plugin-api/src/host/**)"
---

# 插件系统总览

## 内置组件自动注册 (inventory)

- 内置组件通过 `inventory` crate 实现编译期自动发现。新增组件 **无需** 修改 `lib.rs`
- 每个组件文件底部通过 `::inventory::submit!` 块注册。启动时 `kernel::init` 经 `PluginManager::init_builtins` 调用 `builtin_registry::collect_all_builtin_entries()` 遍历所有条目并统一注册（注册编排的唯一权威是 PluginManager）
- 8 种 Entry 类型对应 8 种组件类别：`ExecutorEntry`、`DataSourceEntry`、`KeywordOptimizerEntry`、`KeywordInjectorEntry`、`SearchEngineEntry`、`ScoreBoosterEntry`、`PluginEntry`、`ConfigEntry`
- `InventoryContext` 负责懒创建并缓存 `PluginHandle`，相同 `handle_key` 的组件共享同一个 handle
- `ConfigEntry` 配合 `ConfigComponentFactory` 用于纯配置组件（仅实现 `Configurable`，无其他领域 trait）
- 新增组件的步骤：在对应目录创建 `.rs` 文件（并在目录 `mod.rs` 声明）→ 实现 trait → 添加 `inventory::submit!` 块 → `cargo build` 即自动生效

## Plugin Inspector

- 开发用调试面板，**始终编译**，录制开关由 `AppState::is_debug_mode()` 运行时控制
- 后端：`plugin_framework/inspector.rs` 维护 ring buffer (容量 200)，记录每次 `route_query_ui` 的 trace_id、raw_query、mode、耗时
- GPUI 设置页直接读取 `AppState::get_inspector()` 的组件清单与最近查询日志
- 视图：设置页 > 调试工具（插件检查器）页面，包含组件清单表格、查询日志

## Configurable 生命周期

配置变更遵循 6 步流水线（`core/config/manager.rs`）：剥离 transient 字段（`strip_transient`）→ 校验（`validate_settings`）→ 写入内存（`apply_settings`）→ 原子持久化（`save_to_storage_async`，失败则回滚内存）→ 副作用（`on_settings_changed`）→ 广播 `ConfigEvent`。内置 `Configurable` 默认 `CommitPolicy::ImmediateAllowed`（即时提交），远端插件 `RemoteComponent` 覆写为 `CommitPolicy::Staged`；组件 `runtime_state` 走独立文件 5s 防抖紧凑落盘。

## 候选项管道（CandidatePipeline）

- `CandidatePipeline::collect()` 是异步方法，按注册顺序调用每个 DataSource 的 `fetch_candidates()`
- 采集后的候选项经过 KeywordOptimizer 链处理关键词
- 候选项缓存在 `SessionDispatcher` 中，通过 `refresh_candidates()` 触发重新采集（GPUI 搜索页可直接调用，配置变更/插件加载等经事件通道同样触发）。搜索 **必须** 使用缓存数据

## SearchPipeline

- `SearchPipeline::search()` 接收查询、缓存候选项与协作取消门（`QueryRevisionGate`），返回排序后的 top_k 结果，并在 Phase-2 Top-K 投影阶段经 `plugin_framework/highlight.rs` 统一计算匹配高亮区间（`HighlightSpan`）
- 当前搜索引擎严格通过 `ComponentType::SearchEngine` 组件的启用状态（`enabled`）切换（内置 `standard` / `nucleo` / `launchy` 三引擎）。**仅** 允许一个搜索引擎同时启用
- ScoreBooster 在搜索引擎打分后追加分数修正（历史频率、查询亲和度）

## 事件驱动解耦

- `PluginManager`（`plugin_framework/plugin_manager.rs`）不再持有 `ConfigManager` 直接引用。通过双通道事件总线与 `ConfigManager`、`SessionDispatcher` 事件驱动解耦：
  1. `PluginRuntimeEvent` 通道 — `PluginManager` 发布插件生命周期事件（加载/卸载/崩溃）
  2. `ConfigEvent` 通道 — `ConfigManager` 发布配置变更事件
  3. 三层解耦：`PluginManager` → `PluginRuntimeEvent` → `ConfigManager`（监听并同步注册/解注册） → `ConfigEvent` → `SessionDispatcher`（监听并重建管道）
- `ConfigEntry` 通过 `builtin_plugin/config/` 中的纯配置组件在 `builtin_registry.rs` 中注册，内置组件的所有 Entry 类型统一在 `builtin_registry` 中管理

## 依赖方向

见 `AGENTS.md` 的顶层目录职责表。
