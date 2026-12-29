---
name: gpui-fast-conventions
description: Hare gpui-fast 后端工程规范：单后端特性收敛、保留子树依赖追踪、uniform_list 稳定域 ID、滚动层/滚动容器约束与诊断手段
condition:
  - 'gpui-pre|gpui-fast|gpui_fast'
  - 'uniform_list|overflow_(x_|y_)?scroll\('
  - 'default_global|update_global|global_mut'
  - 'ScrollHandle::offset|\.offset\(|logical_scroll_top|layout_stats|GPUI_VIEW_RETENTION|GPUI_SCROLL_LAYERS'
scope:
  - tool:edit(app/Cargo.toml)
  - tool:write(app/Cargo.toml)
  - tool:edit(app/src/**/*.rs)
  - tool:write(app/src/**/*.rs)
---

# Hare `gpui-fast` 与 `gpui-kit 1.2` 运行时规范

Hare 宿主 `app/` 统一使用 `gpui-fast` 后端（经 `gpui-kit` 门面暴露）。以下约束直接对应 `gpui-fast` 的保留子树、增量布局与 GPU 滚动层机制，违反会导致双后端编译、视图显示陈旧或帧优化失效。

## 1. 纯 `gpui-fast` 依赖与单门面约束（`app/Cargo.toml`）

- **禁止回引入 `gpui-pre`**：Cargo 特性是累加的；`app/Cargo.toml` 中 `[dependencies]` 与 `[dev-dependencies]` 的 `gpui-kit` 以及 `gpui-shell` MUST 均设置 `default-features = false` 并显式启用 `gpui-fast`，确保 `cargo tree -p hare-gpui -i gpui` 为空。
- **Rust 代码单门面**：`app/src/` 统一通过 `gpui_kit::*`（与 `gpui_shell::*`）导入，禁止直接写 `gpui_fast::*` / `gpui_fast_platform::*` 或添加 `[patch]` 覆写。

## 2. 保留子树与依赖追踪（`gpui-fast` retained mode）

- **非 GPUI 可变状态必须显式通知**：`gpui-fast` 自动追踪 `Entity`、`Global`、`ScrollHandle`、`ListState` 与窗口输入状态，但**无法感知** `Arc<AppState>`、`Mutex`、`RefCell`、`Atomic*` 或系统时钟的外部修改。修改此类状态影响渲染时 MUST 在对应视图调用 `cx.notify()`（或经 `Entity::update` 通知），否则保留子树会复用上一帧旧画面。
- **禁止在绘制期无条件写状态或通知**：严禁在 `render`、`prepaint` 或 `paint` 中无条件调用 `cx.notify()`、`cx.global_mut()`、`cx.update_global()` 或写入同值 `Global`——即使值未变化也会在 `gpui-fast` 中每帧标脏依赖视图，彻底破坏保留子树复用。

## 3. 稳定领域 `ElementId`（增量布局节点复用）

- `gpui-fast` 经 `ElementId` 路径哈希跨帧复用 Taffy 布局节点；`uniform_list` 闭包检查的是**返回行根元素**的 `ElementId`，外层无 ID 会退回下标键控。
- 对具备领域身份的动态/可过滤/可重排列表（搜索结果、底栏动作、全局搜索命中、标签/预览/引用列表），MUST 将稳定领域 ID 直接挂在行根与交互控件上（如 `("result-row", item.id)`），并对外部数据可能出现的重复键做确定性消歧；禁止使用列表下标充当这类条目的 `ElementId`。

## 4. 滚动容器与滚动层保护

- **原始滚动容器子元素不得定满高度**：裸 `.overflow_y_scroll()` / `.overflow_x_scroll()` 仅按直接子元素布局边界计算可滚范围；直接子元素写 `size_full()` / `h_full()` 会令可滚范围塌缩为 0（仅允许确需禁滚并由内部子视图接管滚动的容器，如 `plugin_view` 宿主槽）。常规满高滚动区应保持子元素按内容撑开或改用 `.overflow_y_scrollbar()`（`Scrollable`）。
- **避免在 `render` 中读取滚动偏移**：在 `render` 中调用 `ScrollHandle::offset()` / `logical_scroll_top()` 会把纯滚动帧标成内容变更，导致容器退出 `gpui-fast` GPU 瓦片滚动层（仅事件回调、流式跟随或测试中按需读取；列表判底优先 `is_scrolled_to_end()`）。

## 5. 浮层越窗与排查验证

- `gpui-fast` 下 `PopupMenu` / `ContextMenu` / `Popover` / `Tooltip` 默认启用 `extend_beyond_window`（`Dialog` / `Sheet` / `Notification` 留在窗内），设计紧凑悬浮窗菜单时应知悉其可越出窗口边界。
- 怀疑保留子树或滚动层引起陈旧绘制时，可用环境变量 `GPUI_VIEW_RETENTION=0` 或 `GPUI_SCROLL_LAYERS=0` 对照验证；增量布局回归测试使用 `#[gpui_kit::test]` + `Window::reset_layout_stats()` / `Window::layout_stats()` 断言 `nodes_reused > 0`。
