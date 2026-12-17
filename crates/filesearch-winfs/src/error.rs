// Derived from `mustafaahci/goz` (MIT License). See `LICENSE-MIT` in this crate root.

//! `filesearch-winfs` 统一错误定义模块。

#[cfg(windows)]
use windows_sys::Win32::Foundation::GetLastError;

/// 底层 Win32 API 调用失败信息（错误码与静态操作名称）。
///
/// 供底层 Win32 封装模块及 `filesearch-daemon` 卷/日志错误码判定使用。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WinError {
    /// Win32 错误码（通常来自 `GetLastError()` 或直接返回的错误值/HRESULT）。
    pub code: u32,
    /// 失败的 Win32 操作静态上下文标签，非空。
    pub context: &'static str,
}

impl std::fmt::Display for WinError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} failed: Win32 error {}", self.context, self.code)
    }
}

impl std::error::Error for WinError {}

/// `filesearch-winfs` 高层安全校验、Known Folder 与提权控制错误枚举。
///
/// 由 `pipe_sd`、`pipe_trust`、`known_folders` 与 `service_control` 返回，
/// 供 `filesearch-daemon` 与 `hare-core` 内置 `file-search` 插件消费。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WinfsError {
    /// 底层 Win32 API 调用失败（保留原始错误码与操作标签）。
    Win32(WinError),
    /// 命名管道服务端 Owner SID 不属于特权白名单（Fail-Closed 拒绝连接）。
    UntrustedPipeOwner(String),
    /// 用户取消了 UAC 提权授权对话框（对应 `ERROR_CANCELLED`）。
    ElevationCancelled,
    /// 输入路径、句柄或参数非法（如路径缺失、非文件或未返回进程句柄）。
    InvalidInput(String),
    /// 标准文件系统或进程 I/O 操作失败。
    Io(String),
}

impl WinfsError {
    /// 从 Win32 错误码与操作上下文构造 [`WinfsError::Win32`]。
    ///
    /// 参数：`code` 为 Win32 错误码，`context` 为操作标签。
    /// 返回：包装后的 [`WinfsError`]。
    pub fn win32(code: u32, context: &'static str) -> Self {
        Self::Win32(WinError { code, context })
    }

    /// 提取底层 Win32 错误码（仅当变体为 [`WinfsError::Win32`] 时返回 `Some`）。
    ///
    /// 返回：原始 Win32 错误码；非 Win32 类错误返回 `None`。
    pub fn win32_code(&self) -> Option<u32> {
        match self {
            Self::Win32(err) => Some(err.code),
            _ => None,
        }
    }
}

impl From<WinError> for WinfsError {
    fn from(value: WinError) -> Self {
        Self::Win32(value)
    }
}

impl From<std::io::Error> for WinfsError {
    fn from(value: std::io::Error) -> Self {
        Self::Io(value.to_string())
    }
}

impl std::fmt::Display for WinfsError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Win32(err) => write!(f, "{err}"),
            Self::UntrustedPipeOwner(reason) => {
                write!(f, "untrusted named pipe server owner: {reason}")
            }
            Self::ElevationCancelled => write!(f, "elevation cancelled by user"),
            Self::InvalidInput(msg) => write!(f, "invalid input: {msg}"),
            Self::Io(msg) => write!(f, "I/O error: {msg}"),
        }
    }
}

impl std::error::Error for WinfsError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Win32(err) => Some(err),
            _ => None,
        }
    }
}

/// 从当前线程 `GetLastError()` 构造 [`WinError`]。
///
/// 必须在 Win32 调用失败后立即调用，避免后续分配或系统调用覆盖线程局部错误码。
#[cfg(windows)]
pub(crate) fn last_error(context: &'static str) -> WinError {
    // SAFETY: GetLastError 无前置条件且不接受参数。
    let code = unsafe { GetLastError() };
    WinError { code, context }
}
