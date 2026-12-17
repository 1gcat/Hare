#![cfg(target_os = "linux")]
//! Linux platform implementations of hare-plugin-api traits.

mod app_enumerator;
mod app_launcher;
mod autostart;
mod capabilities;
mod clipboard;
mod focus_monitor;
mod hotkey;
mod icon;
mod installation_monitor;
mod lnk_resolver;
mod parameter_providers;
mod path_resolver;
mod platform_services;
mod resource_loader;
mod shell;
mod single_instance;
mod system_info;
mod theme;
mod utils;
mod window;
mod window_positioner;

pub use app_enumerator::LinuxAppEnumerator;
pub use app_launcher::LinuxAppLauncher;
pub use autostart::LinuxAutoStartManager;
pub use capabilities::linux_capabilities;
pub use clipboard::LinuxClipboardManager;
pub use focus_monitor::LinuxFocusMonitor;
pub use hotkey::LinuxHotkeyManager;
pub use icon::LinuxIconExtractor;
pub use installation_monitor::LinuxInstallationMonitor;
pub use lnk_resolver::LinuxLnkResolver;
pub use parameter_providers::{
    LinuxClipboardProvider, LinuxSelectionProvider, LinuxWindowHandleProvider,
};
pub use path_resolver::LinuxPathResolver;
pub use platform_services::linux_platform_services;
pub use resource_loader::LinuxResourceLoader;
pub use shell::LinuxShellExecutor;
pub use single_instance::{
    acquire_single_instance, SecondaryInstanceCallback, SingleInstanceStatus,
};
pub use system_info::LinuxSystemInfoProvider;
pub use theme::{start_system_theme_monitor, LinuxThemeProvider};
pub use utils::exe_dir;
pub use window::LinuxWindowManager;
pub use window_positioner::LinuxWindowPositioner;
