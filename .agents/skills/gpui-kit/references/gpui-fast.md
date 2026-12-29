# GPUI Fast Backend Reference

Distilled from official GPUI Kit (`https://gpui-kit.com/docs/faq.md`, `view-cache.md`, `element_id.md`, `shell/hosting.md`) and `longbridge/gpui-fast` (`docs/architecture.md`, `docs/retained-mode.md`, `docs/scroll-layers.md`) for `gpui-kit 1.2.0` + `gpui-fast 0.1.25`.

## 1. Cargo Feature Configuration (Pure Fast, No Dual Compilation)

By default `gpui-kit` enables `gpui-pre` (upstream standalone GPUI). Cargo features are additive, so any crate in the dependency graph (including `[dev-dependencies]`) that keeps default features enabled will pull upstream `gpui` back in alongside `gpui-fast`.

To build desktop applications exclusively with `gpui-fast`:

```toml
[dependencies]
gpui-kit = { version = "1.2.0", default-features = false, features = ["gpui-fast", "component", "assets", "x11"] }
# If embedding gpui-shell, align its backend feature as well:
gpui-shell = { version = "1.2.0", default-features = false, features = ["gpui-fast", "quickjs"] }

[dev-dependencies]
gpui-kit = { version = "1.2.0", default-features = false, features = ["test-support"] }
```

- Keep all Rust imports strictly through `gpui_kit::*` (and `gpui_shell::*`); do not add `[patch]` overrides or `extern crate` aliases.
- Verify pure-Fast resolution with `cargo tree -p <app> -i gpui` (empty for both normal and `--all-features` / test targets) and `cargo tree -p <app> -i gpui-fast`. Note: `Cargo.lock` may still list upstream `gpui` metadata because `gpui-kit` / `gpui-shell` declare weak features (`gpui?/test-support`, `gpui?/inspector`, `gpui_platform?/x11`); `cargo tree` is the authoritative check for what actually compiles.
- **Windows manifest caveat**: `gpui-fast-windows` enables `windows-manifest` by default (`resources/gpui.rc` → `RT_MANIFEST(1)` with `PerMonitorV2` DPI, `SegmentHeap`, `asInvoker`, Common Controls 6.0). If the host binary also links its own `.res` (e.g. `RT_GROUP_ICON(1)`) and MSVC `link.exe` rejects two `.res` inputs (`LNK1241`), the host must either merge `RT_MANIFEST(1)` into its single `.res` while enabling `gpui-fast-platform/windows-manifest-provided-by-host`, or wait for `gpui-kit` to forward that feature.

## 2. Automatic Retained Subtrees & Dependency Tracking

In `gpui-fast`, **every** view (`Entity<V: Render>` or `AnyView`) is a retained subtree, whether or not `.cached(style)` is used:

- **Reused**: nothing the view read changed and its bounds/mask/text-style/opacity are unchanged → `gpui-fast` skips `render`, layout, `prepaint`, and `paint`, copying last frame's output ranges and nested records.
- **Spliced**: a parent view's own dependencies are unchanged and only a nested `Entity<V>` changed → `gpui-fast` copies the parent's output stretches around the rebuilt child.
- **What `gpui-fast` tracks automatically**:
  - `Entity` reads/updates/notifications;
  - `Global` reads (`cx.global` / `cx.has_global` presence);
  - `ScrollHandle` and `ListState` version bumps;
  - ambient window input (`window.mouse_position()`, `window.modifiers()`, `window.capslock()`);
  - hitbox hover states.
- **Application obligations (critical)**:
  1. **Untracked state must notify**: `gpui-fast` cannot observe `Rc<RefCell<T>>`, `Cell<T>`, `Mutex<T>`, `Arc<AppState>`, atomics, thread-locals, or wall-clock time (`Instant::now()`). Any mutation to such state that affects rendered output MUST call `cx.notify()` on the reading view (or go through an `Entity::update` that notifies), otherwise the view may replay stale output.
  2. **Never write globals or notify unconditionally during draw**: calling `cx.notify()`, `cx.global_mut()`, or `cx.update_global()` during `render`, `prepaint`, or `paint` — even writing the same value — marks the dependency dirty every frame and defeats retention. Only notify/write when values actually change.
  3. **Targeted timer/driver notifications**: a timer or driver that only updates another view should call `cx.notify(target_entity_id)` instead of updating the owning view.

## 3. Incremental Layout & Stable `ElementId`s

`gpui-fast` retains Taffy layout nodes across frames (`fast/layout.rs` + `fast/layout_key.rs`), comparing style fingerprints, child lists, and text measurements (carry + replay) before dirtying a node.

- Nodes are matched across frames by the hash of the `ElementId` path from the root (falling back to sibling position when an element has no `ElementId`).
- For `uniform_list` and `list`, `fast::layout_key::layout_as_list_item` checks `fast_element_id()` on the **root element returned by the row closure**. If the row root has no `ElementId`, `gpui-fast` falls back to positional index keying (`with_list_item_layout_key(index)`), so inserting or reordering rows causes layout node churn.
- **Rule**: put stable domain-derived `ElementId`s (e.g. `("result-row", item.id)`) directly on the row root returned by `uniform_list` / dynamic lists, with collision-free disambiguation when external data can contain duplicate keys.

## 4. Scroll Layers & GPU Tile Compositing

On Windows (D3D11), Linux (wgpu), and macOS (Metal), `gpui-fast` promotes active scroll containers (`overflow_x_scroll` / `overflow_y_scroll`) after two consecutive scrolled frames into cached GPU tile layers (`fast/layers/`):

- **Preserve scroll layers**: scroll via `ScrollHandle` / `ListState` rather than custom offsets; avoid reading `ScrollHandle::offset()` or `logical_scroll_top()` inside `render` (which turns scroll-only frames into content-changed repaints). Reading `ListState::is_scrolled_to_end()` is explicitly fast-pathed.
- **Bypass conditions (expected, not bugs)**: non-opaque / translucent / gradient / rounded-corner backgrounds under the viewport, deferred/anchored elements inside the scrolled content, a focused text input inside the content, or an active animation frame on the scrolling view fall back cleanly to direct drawing.
- **Test hooks**: `Window::set_scroll_layers(bool)` and `Window::set_hover_freeze(bool)` allow deterministic test control (during wheel scrolls, `hover_freeze` pauses hover updates for 100 ms under a still pointer).

## 5. Behavioral Differences vs Upstream `gpui-pre`

- **Rounded overflow clipping (`fast/rounded_clip.rs`)**: implemented in both `gpui-fast-d3d11` and `gpui-fast-wgpu`. When **both** `overflow.x` and `overflow.y` clip (`.overflow_hidden()`) on a `.rounded(...)` element, descendants are clipped to the curved inner padding edge. Containers without dual-axis `.overflow_hidden()` (or single-axis `.overflow_y_scroll()` / `.overflow_y_scrollbar()`) still do not clip corners to a curve, so flush children there still need explicit concentric inner radii.
- **Popup overflow (`extend_beyond_window`)**: `gpui-component` automatically enables `extend_beyond_window` on `PopupMenu`, `ContextMenu`, `Popover`, `Tooltip`, and dropdowns on macOS, Windows, Wayland, and composited X11. `Dialog`, `Sheet`, and `Notification` remain inside the window.
- **Accessibility replay (`fast/a11y.rs`)**: retained views replay AccessKit logs instead of forcing full redraws when assistive technology is attached.
- **Windows headless renderer**: unlike upstream GPUI 0.3, `gpui-fast-windows` + `gpui-fast-d3d11` wire `headless-renderer` under `test-support`.

## 6. Diagnostics, Profiling & Testing

- **Runtime escape hatches** (compare incremental vs from-scratch output when diagnosing stale visuals):
  - `GPUI_VIEW_RETENTION=0` — disables retained subtrees and scroll layers.
  - `GPUI_SCROLL_LAYERS=0` — disables scroll layers only.
  - `GPUI_A11Y_ACTIVE=1` — forces AccessKit tree construction under `test-support`.
- **Layout/retention counters** (`#[cfg(any(test, feature = "test-support"))]`):
  - `window.reset_layout_stats()` and `window.layout_stats() -> gpui_kit::LayoutStats` expose `frames`, `nodes_reused`, `nodes_created`, `style_writes`, `views_reused`, `views_built`, `layer_frames_composited`, and phase timings for deterministic regression tests.
- **Development build speed tip** (root `Cargo.toml`, optional):
  - Optimizing `gpui-fast`, `gpui-component`, `taffy`, `ttf-parser` (and for `gpui-shell`: `quickjs-jit-sys` + `quickjs-jit-core`, NOT the thin `quickjs-jit` facade) at `opt-level = 3` in `[profile.dev.package]` dramatically speeds up debug runtime while keeping app code fast to rebuild.
