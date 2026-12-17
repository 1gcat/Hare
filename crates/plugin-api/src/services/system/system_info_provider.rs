use std::fs::File;

/// 系统信息提供器 trait，定义操作系统环境查询与句柄校验原语。
///
/// 由各平台 crate 实现系统字体枚举、OS 版本字符串读取及普通磁盘文件句柄判定；
/// 仅由宿主内部经 `PlatformServices` 与 `HostApi` 调用，不暴露给第三方插件 `PluginHost`/`PluginHandle`。
pub trait SystemInfoProvider: Send + Sync {
    /// 枚举当前系统已安装的字体家族名称（去重、非空）。
    ///
    /// 参数：无。
    /// 返回：系统可用字体家族名称列表；枚举失败或当前平台无可用字体时返回空列表。
    fn list_system_fonts(&self) -> Vec<String>;

    /// 获取当前操作系统的可读版本描述字符串。
    ///
    /// 参数：无。
    /// 返回：版本描述（如 `"Windows 11 Pro 24H2 (Build 26100)"` 或 `"Ubuntu 24.04.1 LTS"`）；读取失败时返回 `None`。
    fn os_version(&self) -> Option<String>;

    /// 校验已打开的文件句柄是否指向普通磁盘文件（拒绝字符设备、命名管道或非普通文件）。
    ///
    /// 参数：`file` - 已打开的标准库文件句柄引用。
    /// 返回：确认为普通磁盘文件返回 `true`，否则或查询失败返回 `false`。
    fn is_regular_disk_file(&self, file: &File) -> bool;
}
