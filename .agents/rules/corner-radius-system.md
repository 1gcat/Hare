---
name: corner-radius-system
description: 全仓统一 G1 圆角标尺、同心派生、内壁圆角闭环（适配 gpui-fast 圆角裁切边界）与跨平台窗口外廓规范，禁止裸像素/原生 rounded_full 与自研 Squircle
condition:
  - '\.rounded(_[a-z]+)?\('
  - 'window_radius|window_corner_radii|window_corner_radius'
  - '(?i)squircle'
scope:
  - tool:edit(app/src/**/*.rs)
  - tool:write(app/src/**/*.rs)
  - tool:edit(examples/plugins/**/*.js)
  - tool:write(examples/plugins/**/*.js)
---

# Hare 全局圆角设计系统规范

全仓（设置窗、搜索窗与 `gpui-shell` 插件脚本）统一采用 **GPUI 原生 G1 标准圆弧 + `gpui-kit` 语义标尺 + `app/src/corner.rs` 同心几何派生**，严禁另起炉灶引入自研 Squircle 或硬编码圆角字面量。

## 1. 语义 Token 优先，严禁裸写圆角数值

- **Rust 视图（`app/src/`）**：禁止出现 `.rounded(px(...))`、`.rounded(rems(...))`；一律从 `cx.theme()` 语义标尺或 `crate::corner` 派生读取：
  - `none`：`cx.theme().radius_tokens().none` / `.rounded_none()`（贴边分割面、展开态折叠头底角、平铺贴边窗口角）
  - `sm`：`cx.theme().radius_tokens().sm`（默认 `3px`：微小标签、搜索栏触发词/锁入胶囊、`source_badge`）
  - `md`：`cx.theme().radius`（默认 `6px`：按钮、输入框、列表项、候选图标容器、次级信息块）
  - `lg`：`cx.theme().radius_lg`（默认 `8px`：卡片、表格外框、主从面板外框、弹窗、AI 消息气泡）
  - `xl`：`cx.theme().radius_tokens().xl`（默认 `12px`：空态大容器、大型卡片）
- **第三方插件脚本（`gpui-shell` JS）**：禁止 `.rounded(4)` / `.rounded(6)` / `.rounded(8)` 等裸数字；一律解构 `const { radius } = cx.theme();` 并使用 `radius.sm` / `radius.md` / `radius.lg` / `radius.xl` / `radius.full`。
- **例外边界**：仅 `app/src/theme.rs` 的主题锚点定义与 `app/src/corner.rs` 的 1px 边框扣减函数允许像素字面量。

## 2. 禁止裸调 GPUI 原生 `.rounded_full()`

- **原因**：`gpui` 原生 `.rounded_full()` 绕过主题，在方角主题（`theme.radius == px(0.)`）下会留下孤立圆形/胶囊破坏整体一致性。
- **正确做法**：引入 `gpui_kit::component::ThemeStyled as _`，调用 `.rounded_full_style(cx)` 或 `.rounded(cx.theme().radius_full())`，且仅用于真圆形指示点、开关、滑块、头像与胶囊页签。

## 3. 嵌套同心与圆角裁切闭环（`gpui-fast` 边界）

- **同心公式**：嵌套表面必须经 `crate::corner::concentric_radius(outer, inset)` 或 `border_inner_radius(outer)` 派生，满足 `inner = max(0, outer - inset)`。搜索窗列表行须经 `launcher_row_radius(frame.effective_radius, inset, cx.theme().radius)` 随窗口外圆角联动收敛。
- **圆角裁切能力与显式内壁圆角（强制）**：
  - `gpui-fast`（`fast/rounded_clip.rs`，D3D11 / wgpu 均已实现）仅在容器**同时裁切双轴**（`.overflow_hidden()` + `.rounded(r)`）时按内壁曲线裁切子元素；**不带 `.overflow_hidden()` 的容器**（如 `render_setting_group`、需保留外扩焦点环的卡片）及**单轴滚动容器**（`.overflow_y_scroll()` / `.overflow_y_scrollbar()`）仍不会圆角裁切子元素。
  - 按 `gpui-kit` Design Guides（不要假定父圆角替子表面裁切），凡 `.border_1().rounded(r)` 容器中紧贴顶部或底部且自带背景色/悬停态的子元素（表头、底栏、沉浸顶栏、折叠头、背景图），MUST 显式施加对应的 `.rounded_tl/.rounded_tr/.rounded_bl/.rounded_br(border_inner_radius(r))`；折叠容器展开时底两角必须归零。

## 4. 跨平台窗口外廓单一权威

- **标准应用窗（`SettingsWindow`）**：`Theme.window_radius` 设为 `px(8.)`（Windows 11 / macOS 走 OS 原生 `Decorations::Server`，Linux CSD 由 `WindowBorder` 托管并自动在贴边/最大化时归零）。`SettingsShell` 触及底角的区域（侧栏底左、内容区/脏状态条底右）必须消费 `window_corner_radii(window, cx)`。
- **无边框悬浮搜索窗（`SearchWindow`）**：统一经 `crate::corner::launcher_frame_for_window` 解析 `LauncherFrameGeometry`：
  - `Decorations::Client`（Linux Wayland CSD）：外框已由 `WindowBorder` 托管，`draws_own_border == false`，禁止绘制第二层边框；
  - `Decorations::Server`：有透明合成能力时绘制单层 1px 边框与配置圆角；无合成器（如无合成 X11）时自动降级为 `0px` 杜绝黑角。

## 示例

```rust
// 错误：裸像素 + 未设显式内壁圆角（无双轴 overflow_hidden 时表头直角外溢）+ 原生 rounded_full
v_flex().border_1().rounded(px(8.0))
    .child(h_flex().bg(secondary))
    .child(div().size_2().rounded_full().bg(dot_color))

// 正确：语义 Token + 显式内壁单角闭环 + 跟随主题方化的 rounded_full_style
let header_r = crate::corner::border_inner_radius(cx.theme().radius_lg);
v_flex().border_1().rounded(cx.theme().radius_lg).overflow_hidden()
    .child(h_flex().rounded_tl(header_r).rounded_tr(header_r).bg(secondary))
    .child(div().size_2().rounded_full_style(cx).bg(dot_color))
```
