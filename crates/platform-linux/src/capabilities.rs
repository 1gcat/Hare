pub use hare_plugin_api::{PlatformCapabilities, PlatformCapability};
use std::collections::HashSet;

/// Linux 平台能力集：覆盖启动器在 Linux 上可用的能力；管理员提权与窗口激活做降级。
pub fn linux_capabilities() -> PlatformCapabilities {
    PlatformCapabilities::new(HashSet::from([
        PlatformCapability::IconExtraction,
        PlatformCapability::ShellOpen,
        // RunAsAdmin：通过 pkexec 尽力支持，失败时返回错误
        PlatformCapability::RunAsAdmin,
        PlatformCapability::AppEnumeration,
        PlatformCapability::AppLaunch,
        // WindowActivation：尽力用 wmctrl/xdotool，不可用时返回 false
        PlatformCapability::WindowActivation,
        PlatformCapability::AutoStart,
        PlatformCapability::HotkeyListening,
        PlatformCapability::InstallationMonitoring,
    ]))
}
