//! linux_platform_services — Linux 平台实现的统一工厂。

use std::sync::Arc;

use hare_plugin_api::platform::PlatformServices;

use crate::app_enumerator::LinuxAppEnumerator;
use crate::app_launcher::LinuxAppLauncher;
use crate::autostart::LinuxAutoStartManager;
use crate::capabilities::linux_capabilities;
use crate::clipboard::LinuxClipboardManager;
use crate::focus_monitor::LinuxFocusMonitor;
use crate::hotkey::LinuxHotkeyManager;
use crate::icon::LinuxIconExtractor;
use crate::installation_monitor::LinuxInstallationMonitor;
use crate::lnk_resolver::LinuxLnkResolver;
use crate::parameter_providers::{
    LinuxClipboardProvider, LinuxSelectionProvider, LinuxWindowHandleProvider,
};
use crate::path_resolver::LinuxPathResolver;
use crate::resource_loader::LinuxResourceLoader;
use crate::shell::LinuxShellExecutor;
use crate::system_info::LinuxSystemInfoProvider;
use crate::theme::LinuxThemeProvider;
use crate::window::LinuxWindowManager;
use crate::window_positioner::LinuxWindowPositioner;

/// 装配 Linux 平台实现的统一集合。
pub fn linux_platform_services(
    main_window_handle: isize,
    path_resolver: Arc<LinuxPathResolver>,
    default_app_icon_path: String,
    default_web_icon_path: String,
) -> PlatformServices {
    PlatformServices {
        capabilities: linux_capabilities(),
        icon_extractor: Arc::new(LinuxIconExtractor::new(
            default_app_icon_path,
            default_web_icon_path,
        )),
        shell_executor: Arc::new(LinuxShellExecutor::new()),
        window_manager: Arc::new(LinuxWindowManager::new()),
        window_positioner: Arc::new(LinuxWindowPositioner::new()),
        path_resolver,
        app_enumerator: Arc::new(LinuxAppEnumerator::new()),
        app_launcher: Arc::new(LinuxAppLauncher::new()),
        lnk_resolver: Arc::new(LinuxLnkResolver::new()),
        resource_loader: Arc::new(LinuxResourceLoader::new()),
        clipboard_provider: Arc::new(LinuxClipboardProvider),
        window_handle_provider: Arc::new(LinuxWindowHandleProvider),
        selection_provider: Arc::new(LinuxSelectionProvider),
        autostart_manager: Arc::new(LinuxAutoStartManager::new()),
        hotkey_manager: Arc::new(LinuxHotkeyManager::new()),
        installation_monitor: Arc::new(LinuxInstallationMonitor::new()),
        focus_monitor: Arc::new(LinuxFocusMonitor::new(main_window_handle)),
        clipboard_manager: Arc::new(LinuxClipboardManager::new()),
        theme_provider: Arc::new(LinuxThemeProvider),
        system_info: Arc::new(LinuxSystemInfoProvider::new()),
    }
}
