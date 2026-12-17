//! 插件安装错误类型定义。
//!
//! 由 PluginInstaller 产生，在 PluginManager 层转换为 PluginManagerError，
//! 最终由 GPUI 设置页映射为用户可见文案。

// ── InstallError ──────────────────────────────────────────────────

/// 插件安装错误类型。
#[derive(Debug, thiserror::Error)]
pub enum InstallError {
    /// 底层文件读写 IO 错误。
    #[error("IO 错误: {0}")]
    Io(#[from] std::io::Error),
    /// Zip 归档解析或读取错误。
    #[error("Zip 错误: {0}")]
    Zip(#[from] zip::result::ZipError),
    /// 插件目录或 `.zip` 包根目录缺少 `manifest.toml`。
    #[error("manifest.toml not found in {source_kind}")]
    MissingManifest {
        /// 来源类型描述（如 `"source directory"` 或 zip 路径）。
        source_kind: String,
    },
    /// 清单声明的 `runtime.command` 可执行文件不存在于插件包内。
    #[error("runtime.command '{command}' not found in plugin package")]
    MissingExecutable {
        /// 清单中声明的 `runtime.command` 原始相对路径。
        command: String,
    },
    /// 清单格式、版本兼容性或安全校验错误。
    #[error("Manifest 错误: {0}")]
    Manifest(String),
    /// 同 ID 插件已存在且未允许覆盖安装。
    #[error("插件已安装: {0}")]
    AlreadyInstalled(String),
}
