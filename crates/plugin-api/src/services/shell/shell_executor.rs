use super::types::{CommandRunMode, InstallerLaunchResult};
use crate::host::error::HostApiError;
use crate::host::open_target::OpenTarget;
use async_trait::async_trait;
use std::path::Path;

/// Shell 执行器 trait，定义平台原语。
/// 平台实现者实现各原语方法，PluginHandle 通过注入的 ShellExecutor 委托调用。
#[async_trait]
pub trait ShellExecutor: Send + Sync {
    /// 使用系统默认方式打开目标（文件/网址/文件夹）。
    /// 参数：target - 打开目标枚举。
    /// 返回：成功返回 Ok(())，失败返回 HostApiError。
    async fn shell_open(&self, target: &OpenTarget) -> Result<(), HostApiError>;

    /// 在文件资源管理器中打开指定路径的父目录并选中该文件。
    /// 参数：path - 要打开所在位置的文件路径。
    /// 返回：成功返回 Ok(())，失败返回 HostApiError。
    async fn shell_open_folder(&self, path: &str) -> Result<(), HostApiError>;

    /// 以管理员权限启动程序。
    /// 参数：path - 要以管理员身份运行的程序路径。
    /// 返回：成功返回 Ok(())，失败返回 HostApiError。
    async fn shell_execute_elevation(&self, path: &str) -> Result<(), HostApiError>;

    /// 执行命令字符串。
    /// 参数：command - 要执行的命令字符串；mode - 执行方式（后台静默 / 可见控制台窗口）。
    /// 返回：成功返回 Ok(())，失败返回 HostApiError。
    async fn shell_execute_command(
        &self,
        command: &str,
        mode: CommandRunMode,
    ) -> Result<(), HostApiError>;

    /// 以非提权方式启动外部安装程序，并等待其完成权限确认交接或提前取消退出。
    ///
    /// 宿主专用，不向第三方插件暴露。
    /// 参数：`path` - 安装程序路径；`args` - 命令行参数列表；`ready_signal_path` - 握手文件路径。
    /// 返回：安装程序写入握手文件返回 `ReadyForHostExit`；用户取消提权返回 `Cancelled`；启动或异常退出返回 `HostApiError`。
    async fn launch_installer(
        &self,
        path: &str,
        args: &[String],
        ready_signal_path: &Path,
    ) -> Result<InstallerLaunchResult, HostApiError>;
}
