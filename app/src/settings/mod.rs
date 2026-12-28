//! 设置窗口：分类导航、组件设置、插件管理、市场、关于与检查器。

mod about;
mod appearance_preview;
mod assistant;
mod chrome;
mod debug;
mod form;
mod model_picker;
mod models;
mod plugins;
mod schema;
mod shell;

/// 设置窗口根节点的快捷键上下文名称。
pub(crate) const SETTINGS_KEY_CONTEXT: &str = "SettingsWindow";

gpui_kit::actions!(
    settings_window,
    [
        /// 响应 `Esc` 的分层回退或关闭设置窗口动作。
        CloseSettings,
        /// 响应 macOS `Cmd+W` 的直接关窗动作（绕过 `Esc` 分层回退，直接走统一关窗保护）。
        CloseSettingsWindow,
        /// 响应 `Ctrl+K` / `Ctrl+F`（macOS 另支持 `Cmd+K` / `Cmd+F`）聚焦侧栏全局设置搜索框。
        FocusSettingsSearch,
    ]
);

/// 注册设置窗口专属快捷键绑定。
///
/// 应在 `gpui_kit::init(cx)` 之后调用，确保 `CloseSettings` 的 `Esc` 绑定在 `SettingsWindow`
/// 上下文生效，不覆盖下层输入控件及框架浮层的默认 `Cancel` / `Escape` 优先级；
/// `Ctrl+K` / `Ctrl+F`（macOS 另支持 `Cmd+K` / `Cmd+F`）绑定至 `FocusSettingsSearch`；
/// macOS 下的 `Cmd+W` 单独绑定至 `CloseSettingsWindow`，直接进入关窗确认/冲刷流程。
///
/// 参数：`cx` - GPUI 应用上下文。
pub fn register_keybindings(cx: &mut gpui_kit::App) {
    cx.bind_keys([
        gpui_kit::KeyBinding::new("escape", CloseSettings, Some(SETTINGS_KEY_CONTEXT)),
        gpui_kit::KeyBinding::new("ctrl-k", FocusSettingsSearch, Some(SETTINGS_KEY_CONTEXT)),
        gpui_kit::KeyBinding::new("ctrl-f", FocusSettingsSearch, Some(SETTINGS_KEY_CONTEXT)),
        #[cfg(target_os = "macos")]
        gpui_kit::KeyBinding::new("cmd-w", CloseSettingsWindow, Some(SETTINGS_KEY_CONTEXT)),
        #[cfg(target_os = "macos")]
        gpui_kit::KeyBinding::new("cmd-k", FocusSettingsSearch, Some(SETTINGS_KEY_CONTEXT)),
        #[cfg(target_os = "macos")]
        gpui_kit::KeyBinding::new("cmd-f", FocusSettingsSearch, Some(SETTINGS_KEY_CONTEXT)),
    ]);
}

pub use shell::SettingsShell as SettingsView;
