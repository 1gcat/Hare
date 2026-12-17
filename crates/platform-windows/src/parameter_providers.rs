//! Windows 平台系统参数提供者实现

use hare_plugin_api::services::parameter::provider::{ProviderError, SystemParameterProvider};
use tracing::{debug, warn};

thread_local! {
    static UI_AUTOMATION: once_cell::unsync::OnceCell<uiautomation::UIAutomation> =
        const { once_cell::unsync::OnceCell::new() };
}

/// 剪贴板参数提供者（Windows 实现）
///
/// 从系统剪贴板获取当前的文本内容
pub struct WindowsClipboardProvider;

/// 将剪贴板文本读取结果收敛为参数值；剪贴板为空或非文本格式时静默降级，真实异常记录告警。
///
/// 参数：`result` - `arboard::Clipboard::get_text` 的返回结果。
/// 返回：剪贴板文本内容，无法读取时返回空字符串。
fn resolve_clipboard_text(result: Result<String, arboard::Error>) -> String {
    match result {
        Ok(text) => text,
        Err(arboard::Error::ContentNotAvailable) => {
            debug!("剪贴板为空或不包含文本内容，使用空字符串");
            String::new()
        }
        Err(e) => {
            warn!("无法获取剪贴板文本: {:?}, 使用空字符串", e);
            String::new()
        }
    }
}

#[async_trait::async_trait]
impl SystemParameterProvider for WindowsClipboardProvider {
    /// 获取当前剪贴板内容
    ///
    /// 返回：剪贴板文本内容，失败时返回空字符串（不返回错误，保证降级可用）
    async fn get_value(&self) -> Result<String, ProviderError> {
        match arboard::Clipboard::new() {
            Ok(mut clipboard) => Ok(resolve_clipboard_text(clipboard.get_text())),
            Err(e) => {
                warn!("无法初始化剪贴板: {:?}, 使用空字符串", e);
                Ok(String::new())
            }
        }
    }
}

/// 窗口句柄参数提供者（Windows 实现）
///
/// 从 Windows API 获取当前的前台窗口句柄
pub struct WindowsWindowHandleProvider;

#[async_trait::async_trait]
impl SystemParameterProvider for WindowsWindowHandleProvider {
    /// 获取当前前台窗口句柄
    ///
    /// 返回：十进制格式的窗口句柄字符串，失败时返回 "0"
    async fn get_value(&self) -> Result<String, ProviderError> {
        unsafe {
            use windows::Win32::UI::WindowsAndMessaging::GetForegroundWindow;

            let hwnd = GetForegroundWindow();
            if hwnd.0.is_null() {
                warn!("无法获取前台窗口句柄，返回 0");
                return Ok("0".to_string());
            }

            Ok((hwnd.0 as isize).to_string())
        }
    }
}

/// 选中文本参数提供者（Windows 实现）
///
/// 使用 Windows UI Automation API 获取焦点元素的选中文本
/// 设计原则：
/// - 不污染剪贴板
/// - 优雅降级：如果无法获取，返回空字符串
pub struct WindowsSelectionProvider;

impl WindowsSelectionProvider {
    /// 检查是否为 COM 模式变更错误
    fn is_com_changed_mode(err: &uiautomation::Error) -> bool {
        // RPC_E_CHANGED_MODE: 0x80010106
        const RPC_E_CHANGED_MODE: i32 = -2147417850;
        err.code() == RPC_E_CHANGED_MODE
    }

    /// 创建 UIAutomation 实例，处理 COM 模式冲突
    fn create_ui_automation() -> Result<uiautomation::UIAutomation, uiautomation::Error> {
        match uiautomation::UIAutomation::new() {
            Ok(automation) => Ok(automation),
            Err(e) if Self::is_com_changed_mode(&e) => {
                // 当前线程已用 STA 初始化，uiautomation::UIAutomation::new() 会尝试 MTA 初始化从而失败。
                // 这里改用 new_direct()，避免重复初始化 COM。
                uiautomation::UIAutomation::new_direct()
            }
            Err(e) => Err(e),
        }
    }

    /// 获取缓存的 UIAutomation 实例
    fn get_ui_automation() -> Result<uiautomation::UIAutomation, uiautomation::Error> {
        UI_AUTOMATION.with(|cell| {
            if let Some(automation) = cell.get() {
                return Ok(automation.clone());
            }

            let automation = Self::create_ui_automation()?;
            let _ = cell.set(automation.clone());
            Ok(automation)
        })
    }
}

#[async_trait::async_trait]
impl SystemParameterProvider for WindowsSelectionProvider {
    /// 获取当前焦点元素的选中文本
    ///
    /// 返回：选中的文本内容，失败或无选中时返回空字符串（不返回错误，保证降级可用）
    async fn get_value(&self) -> Result<String, ProviderError> {
        use uiautomation::patterns::UITextPattern;

        let automation = match Self::get_ui_automation() {
            Ok(a) => a,
            Err(e) => {
                tracing::debug!("创建 UIAutomation 失败: {}, 返回空字符串", e);
                return Ok(String::new());
            }
        };

        let focused_element = match automation.get_focused_element() {
            Ok(element) => element,
            Err(e) => {
                tracing::debug!("无法获取焦点元素: {}, 返回空字符串", e);
                return Ok(String::new());
            }
        };

        let text_pattern: UITextPattern = match focused_element.get_pattern() {
            Ok(pattern) => pattern,
            Err(e) => {
                tracing::debug!("焦点元素不支持 TextPattern: {}, 返回空字符串", e);
                return Ok(String::new());
            }
        };

        let selections = match text_pattern.get_selection() {
            Ok(selections) => selections,
            Err(e) => {
                tracing::debug!("无法获取选中范围: {}, 返回空字符串", e);
                return Ok(String::new());
            }
        };

        if let Some(first_selection) = selections.first() {
            match first_selection.get_text(-1) {
                Ok(text) => {
                    tracing::debug!("成功获取选中文本: {} 字符", text.len());
                    return Ok(text);
                }
                Err(e) => {
                    tracing::debug!("无法获取选中文本内容: {}", e);
                }
            }
        }

        Ok(String::new())
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    use tracing::span::{Attributes, Id, Record};
    use tracing::{Event, Level, Metadata, Subscriber};

    use super::resolve_clipboard_text;

    /// 统计 `WARN` 级别事件的最小 tracing 订阅器。
    ///
    /// 仅限本测试模块使用，用于验证剪贴板空内容/非文本格式不产生告警日志。
    struct WarnCounter {
        /// 记录收到的 `WARN` 级别事件数量。
        warns: Arc<AtomicUsize>,
    }

    impl Subscriber for WarnCounter {
        fn enabled(&self, _metadata: &Metadata<'_>) -> bool {
            true
        }

        fn new_span(&self, _span: &Attributes<'_>) -> Id {
            Id::from_u64(1)
        }

        fn record(&self, _span: &Id, _values: &Record<'_>) {}

        fn record_follows_from(&self, _span: &Id, _follows: &Id) {}

        fn event(&self, event: &Event<'_>) {
            if *event.metadata().level() == Level::WARN {
                self.warns.fetch_add(1, Ordering::Relaxed);
            }
        }

        fn enter(&self, _span: &Id) {}

        fn exit(&self, _span: &Id) {}
    }

    /// 剪贴板为空或非文本格式（`ContentNotAvailable`）属于正常状态，应静默降级为空串且不记 WARN；
    /// 真实访问失败（如 `ClipboardOccupied`）仍应记录 WARN 并降级为空串。
    #[test]
    fn content_not_available_does_not_emit_warn() {
        let warns = Arc::new(AtomicUsize::new(0));
        let subscriber = WarnCounter {
            warns: Arc::clone(&warns),
        };

        tracing::subscriber::with_default(subscriber, || {
            assert_eq!(resolve_clipboard_text(Ok("hello".to_string())), "hello");
            assert_eq!(
                resolve_clipboard_text(Err(arboard::Error::ContentNotAvailable)),
                ""
            );
            assert_eq!(
                warns.load(Ordering::Relaxed),
                0,
                "ContentNotAvailable 不应触发 WARN 告警"
            );

            assert_eq!(
                resolve_clipboard_text(Err(arboard::Error::ClipboardOccupied)),
                ""
            );
            assert_eq!(
                warns.load(Ordering::Relaxed),
                1,
                "ClipboardOccupied 属于异常访问冲突，仍应记录 WARN"
            );
        });
    }
}
