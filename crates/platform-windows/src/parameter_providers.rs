//! Windows 平台系统参数提供者实现

use hare_plugin_api::services::parameter::provider::{
    MAX_CLIPBOARD_PARAM_BYTES, ProviderError, SystemParameterProvider, truncate_clipboard_text,
};
use std::sync::OnceLock;
use std::sync::mpsc;
use std::time::Duration;
use tracing::{debug, warn};
use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx, CoUninitialize};

/// UIA 选中文本读取的最大字符上限（64 KiB 字符），避免超大选区造成内存与 IPC 阻塞。
const MAX_SELECTION_CHARS: i32 = 64 * 1024;
/// UIA 选中文本查询超时（500ms），避免卡死的前台窗口拖慢启动器唤起或阻塞 Tokio worker。
const SELECTION_QUERY_TIMEOUT: Duration = Duration::from_millis(500);
/// UIA 工作线程有界队列容量，前台窗口无响应时快速丢弃溢出请求防止积压。
const UIA_QUEUE_CAPACITY: usize = 4;

/// 专用 MTA COM 初始化守卫 — 在 UIA 工作线程入口初始化多线程套间，退出时配对反初始化。
///
/// 仅限本文件内 `run_uia_worker` 专用线程使用。
struct MtaComGuard {
    /// 当前守卫是否需要调用 `CoUninitialize` 平衡引用计数。
    should_uninit: bool,
}

impl MtaComGuard {
    /// 以 `COINIT_MULTITHREADED` 模式初始化当前线程的 COM 套间。
    /// 参数：无。
    /// 返回：初始化后的 COM 守卫（失败或模式冲突时记录告警且析构不调用反初始化）。
    ///
    /// # Safety
    /// 必须在专用 UIA 后台线程顶部调用。
    unsafe fn init() -> Self {
        const RPC_E_CHANGED_MODE: i32 = -2147417850; // 0x80010106
        // SAFETY: 专用工作线程仅在入口初始化一次 MTA COM，析构时配对释放。
        let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        if hr.is_ok() {
            Self {
                should_uninit: true,
            }
        } else if hr.0 == RPC_E_CHANGED_MODE {
            Self {
                should_uninit: false,
            }
        } else {
            warn!("UIA 工作线程初始化 MTA COM 失败: {:?}", hr);
            Self {
                should_uninit: false,
            }
        }
    }
}

impl Drop for MtaComGuard {
    fn drop(&mut self) {
        if self.should_uninit {
            // SAFETY: 与 MtaComGuard::init 成功的 CoInitializeEx 在同一线程配对调用。
            unsafe {
                CoUninitialize();
            }
        }
    }
}

/// UIA 选中文本查询请求 — 从异步调用方投递至专用 MTA UIA 工作线程。
///
/// 仅限本文件内用于隔离阻塞式跨进程 UIAutomation 调用。
struct UiaRequest {
    /// 回传查询结果的一次性异步通道发送端。
    reply: tokio::sync::oneshot::Sender<String>,
}

/// 剪贴板参数提供者（Windows 实现）
///
/// 从系统剪贴板获取当前的文本内容
pub struct WindowsClipboardProvider;

/// 将剪贴板文本读取结果收敛为有界参数值（64 KiB UTF-8 字符边界上限）；
/// 剪贴板为空或非文本格式时静默降级，真实异常记录告警。
///
/// 参数：`result` - `arboard::Clipboard::get_text` 的返回结果。
/// 返回：截断后的剪贴板文本内容，无法读取时返回空字符串。
fn resolve_clipboard_text(result: Result<String, arboard::Error>) -> String {
    match result {
        Ok(text) => truncate_clipboard_text(text, MAX_CLIPBOARD_PARAM_BYTES),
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
    /// 在 blocking 线程池中获取当前剪贴板文本，避免阻塞 Tokio 异步 worker。
    ///
    /// 返回：剪贴板文本内容，失败时返回空字符串（不返回错误，保证降级可用）
    async fn get_value(&self) -> Result<String, ProviderError> {
        match tokio::task::spawn_blocking(|| match arboard::Clipboard::new() {
            Ok(mut clipboard) => resolve_clipboard_text(clipboard.get_text()),
            Err(e) => {
                warn!("无法初始化剪贴板: {:?}, 使用空字符串", e);
                String::new()
            }
        })
        .await
        {
            Ok(text) => Ok(text),
            Err(e) => {
                warn!("剪贴板读取任务异常终止: {:?}, 使用空字符串", e);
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
/// 使用独立 MTA 后台线程承载 Windows UI Automation API，获取焦点元素的有界选中文本。
/// 设计原则：
/// - 绝不在 Tokio worker 或 STA 线程中初始化 UIAutomation
/// - 不污染剪贴板
/// - 优雅降级：超时、队列满或无法获取时返回空字符串
pub struct WindowsSelectionProvider;

impl WindowsSelectionProvider {
    /// 获取或惰性启动全局唯一的 MTA UIA 工作线程请求发送端。
    /// 参数：无。
    /// 返回：工作线程可用时返回发送端引用；线程创建失败时返回 `None`。
    fn uia_sender() -> Option<&'static mpsc::SyncSender<UiaRequest>> {
        static UIA_SENDER: OnceLock<Option<mpsc::SyncSender<UiaRequest>>> = OnceLock::new();
        UIA_SENDER
            .get_or_init(|| {
                let (tx, rx) = mpsc::sync_channel::<UiaRequest>(UIA_QUEUE_CAPACITY);
                match std::thread::Builder::new()
                    .name("hare-uia-selection".to_string())
                    .spawn(move || Self::run_uia_worker(rx))
                {
                    Ok(_) => Some(tx),
                    Err(e) => {
                        warn!("启动 UIA 选中文本工作线程失败: {}", e);
                        None
                    }
                }
            })
            .as_ref()
    }

    /// 专用 MTA 后台线程主循环：初始化一次 MTA COM 与 `UIAutomation`，串行处理选中文本请求。
    /// 参数：`rx` - 请求接收端；所有发送端关闭后线程自动退出。
    /// 返回：无。
    fn run_uia_worker(rx: mpsc::Receiver<UiaRequest>) {
        // SAFETY: 本函数仅在专用后台 OS 线程入口执行一次，析构时于同线程释放 COM。
        let _com_guard = unsafe { MtaComGuard::init() };
        let mut automation: Option<uiautomation::UIAutomation> =
            match uiautomation::UIAutomation::new_direct() {
                Ok(instance) => Some(instance),
                Err(e) => {
                    debug!("UIA 工作线程首次创建 UIAutomation 失败: {}", e);
                    None
                }
            };

        while let Ok(request) = rx.recv() {
            if request.reply.is_closed() {
                continue;
            }
            if automation.is_none() {
                match uiautomation::UIAutomation::new_direct() {
                    Ok(instance) => automation = Some(instance),
                    Err(e) => {
                        debug!("创建 UIAutomation 失败: {}, 返回空字符串", e);
                        let _ = request.reply.send(String::new());
                        continue;
                    }
                }
            }
            let text = automation
                .as_ref()
                .map(Self::read_focused_selection)
                .unwrap_or_default();
            let _ = request.reply.send(text);
        }
    }

    /// 通过既有 `UIAutomation` 实例读取焦点元素的有界选中文本。
    /// 参数：`automation` - 当前 MTA 线程持有的 `UIAutomation` 实例。
    /// 返回：选中文本（最多 `MAX_SELECTION_CHARS` 字符）；失败或无选中时返回空串。
    fn read_focused_selection(automation: &uiautomation::UIAutomation) -> String {
        use uiautomation::patterns::UITextPattern;

        let focused_element = match automation.get_focused_element() {
            Ok(element) => element,
            Err(e) => {
                debug!("无法获取焦点元素: {}, 返回空字符串", e);
                return String::new();
            }
        };

        let text_pattern: UITextPattern = match focused_element.get_pattern() {
            Ok(pattern) => pattern,
            Err(e) => {
                debug!("焦点元素不支持 TextPattern: {}, 返回空字符串", e);
                return String::new();
            }
        };

        let selections = match text_pattern.get_selection() {
            Ok(selections) => selections,
            Err(e) => {
                debug!("无法获取选中范围: {}, 返回空字符串", e);
                return String::new();
            }
        };

        if let Some(first_selection) = selections.first() {
            match first_selection.get_text(MAX_SELECTION_CHARS) {
                Ok(text) => {
                    debug!("成功获取选中文本: {} 字符", text.len());
                    return text;
                }
                Err(e) => {
                    debug!("无法获取选中文本内容: {}", e);
                }
            }
        }

        String::new()
    }

    /// 经有界通道向 UIA 工作线程投递请求并在指定超时内等待响应。
    /// 参数：`sender` - UIA 工作线程有界发送端；`timeout` - 最长等待时长。
    /// 返回：工作线程返回的文本；队列满、通道断开或超时均优雅降级返回空串。
    async fn query_selection_via_channel(
        sender: &mpsc::SyncSender<UiaRequest>,
        timeout: Duration,
    ) -> String {
        let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
        if let Err(e) = sender.try_send(UiaRequest { reply: reply_tx }) {
            debug!("UIA 选中文本查询队列繁忙或已关闭，降级为空字符串: {}", e);
            return String::new();
        }

        match tokio::time::timeout(timeout, reply_rx).await {
            Ok(Ok(text)) => text,
            Ok(Err(_)) => {
                debug!("UIA 工作线程未回传结果，返回空字符串");
                String::new()
            }
            Err(_) => {
                debug!("UIA 选中文本查询超时（{:?}），返回空字符串", timeout);
                String::new()
            }
        }
    }
}

#[async_trait::async_trait]
impl SystemParameterProvider for WindowsSelectionProvider {
    /// 获取当前焦点元素的选中文本
    ///
    /// 返回：选中的文本内容，失败、超时或无选中时返回空字符串（不返回错误，保证降级可用）
    async fn get_value(&self) -> Result<String, ProviderError> {
        let Some(sender) = Self::uia_sender() else {
            return Ok(String::new());
        };
        Ok(Self::query_selection_via_channel(sender, SELECTION_QUERY_TIMEOUT).await)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::mpsc;
    use std::time::{Duration, Instant};

    use hare_plugin_api::services::parameter::provider::SystemParameterProvider;
    use tracing::span::{Attributes, Id, Record};
    use tracing::{Event, Level, Metadata, Subscriber};

    use super::{
        UiaRequest, WindowsClipboardProvider, WindowsSelectionProvider, resolve_clipboard_text,
    };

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

    /// 挂起的 UIA 工作线程应在超时后降级返回空串，且队列满时立即非阻塞返回。
    #[tokio::test]
    async fn query_selection_via_channel_handles_timeout_and_full_queue() {
        let (tx, _rx_hung) = mpsc::sync_channel::<UiaRequest>(1);
        let start = Instant::now();
        let text =
            WindowsSelectionProvider::query_selection_via_channel(&tx, Duration::from_millis(40))
                .await;
        assert_eq!(text, "");
        assert!(
            start.elapsed() < Duration::from_millis(400),
            "超时降级耗时过长: {:?}",
            start.elapsed()
        );

        // 队列容量为 1 且已被上一次请求占满，下一次 try_send 应立即返回而非阻塞等待超时
        let full_start = Instant::now();
        let text_full =
            WindowsSelectionProvider::query_selection_via_channel(&tx, Duration::from_secs(5))
                .await;
        assert_eq!(text_full, "");
        assert!(
            full_start.elapsed() < Duration::from_millis(200),
            "队列满时应立即非阻塞降级，实际耗时 {:?}",
            full_start.elapsed()
        );
    }

    /// 剪贴板与选中文本提供者在 Tokio 运行时上调用应不报错、不卡死。
    #[tokio::test]
    async fn providers_complete_cleanly_on_tokio_runtime() {
        let clipboard = WindowsClipboardProvider;
        let _ = clipboard.get_value().await.expect("剪贴板提供者应返回 Ok");

        let selection = WindowsSelectionProvider;
        let _ = selection
            .get_value()
            .await
            .expect("选中文本提供者应返回 Ok");
    }

    /// 超长剪贴板文本（含跨 64 KiB 字节边界的多字节中文 UTF-8 字符）必须在安全字符边界截断。
    #[test]
    fn clipboard_provider_truncates_text_at_64kib_utf8_boundary() {
        const LIMIT: usize = 64 * 1024;
        // 2 字节 ASCII 前缀 + 25_000 个 3 字节中文字符（总长 75_002 字节），64 KiB = 65_536 落在一个中文字符内部（65_534..65_537）
        let mut huge = String::with_capacity(2 + 25_000 * 3);
        huge.push_str("AB");
        for _ in 0..25_000 {
            huge.push('野');
        }
        assert!(huge.len() > LIMIT);
        assert!(
            !huge.is_char_boundary(LIMIT),
            "测试夹具应让 64 KiB 准确落在多字节 UTF-8 字符内部"
        );

        let truncated = resolve_clipboard_text(Ok(huge));
        assert_eq!(
            truncated.len(),
            65_534,
            "应在最接近 64 KiB 的前一个 UTF-8 字符边界（65_534）截断，实际: {}",
            truncated.len()
        );
        assert!(truncated.starts_with("AB野"));
        assert!(truncated.ends_with('野'));
    }
}
