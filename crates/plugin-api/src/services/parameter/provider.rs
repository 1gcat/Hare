//! 系统参数提供者 trait 定义与剪贴板截断公共契约

/// 剪贴板系统参数读取的最大字节上限（64 KiB），防止超大剪贴板内容拖垮搜索栏唤起。
pub const MAX_CLIPBOARD_PARAM_BYTES: usize = 64 * 1024;

/// 将剪贴板文本按 UTF-8 字符边界安全截断至不超过 `max_bytes` 字节。
///
/// 参数：`text` - 原始剪贴板文本；`max_bytes` - 允许保留的最大 UTF-8 字节长度。
/// 返回：长度 `<= max_bytes` 的合法 UTF-8 字符串（未超限时零拷贝原样返回）。
pub fn truncate_clipboard_text(mut text: String, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text;
    }
    let mut end = max_bytes;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    text.truncate(end);
    text
}

/// 系统参数提供者错误
#[derive(Debug, thiserror::Error)]
pub enum ProviderError {
    /// 无法获取参数值
    #[error("无法获取参数值: {0}")]
    GetValueFailed(String),
}

/// 系统参数提供者 trait
///
/// 设计原则：
/// - 每个 Provider 负责获取一种系统参数
/// - 通过依赖注入到 HostApi，便于测试和跨平台实现
/// - 异步接口，支持需要 I/O 操作的参数获取
///
/// 架构说明：
/// - trait 定义在功能模块内，与 IconExtractor、ShellExecutor 等保持一致
/// - 平台实现在 platform-windows / platform-linux 的 parameter_providers.rs
#[async_trait::async_trait]
pub trait SystemParameterProvider: Send + Sync {
    /// 获取参数值
    ///
    /// 返回：参数值的字符串表示，失败返回 ProviderError
    async fn get_value(&self) -> Result<String, ProviderError>;

    /// 本提供者是否直接复用剪贴板数据源（如 Linux 上 `{selection}` 退化读取系统剪贴板）。
    ///
    /// 返回 `true` 时，宿主在捕获参数快照时复用已读取的 `clipboard` 文本，避免对同一剪贴板重复 I/O。
    /// 默认返回 `false`（独立数据源，如 Windows UIA 选中文本或单测桩）。
    fn shares_clipboard_source(&self) -> bool {
        false
    }
}

#[cfg(test)]
mod tests {
    use super::{MAX_CLIPBOARD_PARAM_BYTES, truncate_clipboard_text};

    #[test]
    fn truncate_clipboard_text_preserves_utf8_char_boundary() {
        assert_eq!(truncate_clipboard_text("hello".to_string(), 10), "hello");
        assert_eq!(truncate_clipboard_text("AB野".to_string(), 5), "AB野");
        // 4 字节落在 3 字节汉字 '野'（字节 2..5）中间，应回退到字节 2
        assert_eq!(truncate_clipboard_text("AB野".to_string(), 4), "AB");
        assert_eq!(truncate_clipboard_text("野".to_string(), 2), "");
        assert_eq!(MAX_CLIPBOARD_PARAM_BYTES, 64 * 1024);
    }
}
