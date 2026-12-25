//! 验证通过平台服务的 `HostApi::list_system_fonts()` 枚举系统字体不产生 fontdb 损坏字体告警，
//! 且返回非空、无重复、无空项的可用字体名称清单。

use std::collections::HashSet;
use std::io;
use std::sync::{Arc, Mutex};

use hare_core::sdk::HostApi;
#[cfg(target_os = "linux")]
use hare_platform_linux::{
    LinuxPathResolver as PlatformPathResolver, linux_platform_services as platform_services,
};
#[cfg(windows)]
use hare_platform_windows::{
    WindowsPathResolver as PlatformPathResolver, windows_platform_services as platform_services,
};
use hare_plugin_api::mock::{StubModelService, StubParameterResolver, StubStorageService};
use hare_plugin_api::services::resource::AppResourceService;
use hare_plugin_api::services::timer::TokioTimerManager;
use tracing_subscriber::fmt::MakeWriter;

/// 将 tracing 输出写入共享内存缓冲区的 writer 工厂。
///
/// 仅限本集成测试使用，用于断言字体枚举过程不产生第三方库 WARN 日志。
#[derive(Clone)]
struct CaptureMakeWriter {
    /// 共享日志字节缓冲区，由多个线程并发写入。
    buffer: Arc<Mutex<Vec<u8>>>,
}

/// 单次写入句柄，持有对共享日志缓冲区的引用。
///
/// 仅限本集成测试使用。
struct CaptureWriter {
    /// 指向 `CaptureMakeWriter` 持有的共享缓冲区。
    buffer: Arc<Mutex<Vec<u8>>>,
}

impl<'a> MakeWriter<'a> for CaptureMakeWriter {
    type Writer = CaptureWriter;

    fn make_writer(&'a self) -> Self::Writer {
        CaptureWriter {
            buffer: Arc::clone(&self.buffer),
        }
    }
}

impl io::Write for CaptureWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let mut guard = self.buffer.lock().expect("log buffer lock poisoned");
        guard.extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// 枚举系统字体应返回非空、无重复且无空项的字体清单，且不触发 fontdb 的 malformed font 告警。
#[test]
fn get_fonts_enumerates_without_fontdb_warnings() {
    let buffer = Arc::new(Mutex::new(Vec::new()));
    let writer = CaptureMakeWriter {
        buffer: Arc::clone(&buffer),
    };
    let _ = tracing_subscriber::fmt()
        .with_writer(writer)
        .with_ansi(false)
        .with_max_level(tracing::Level::WARN)
        .try_init();

    let resolver = Arc::new(PlatformPathResolver::new());
    let platform = platform_services(0, resolver, ".".to_string(), ".".to_string());
    let host_api = Arc::new(
        HostApi::builder("mock_icons".to_string())
            .platform(platform)
            .parameter_resolver(Arc::new(StubParameterResolver))
            .timer_manager(Arc::new(TokioTimerManager::new()))
            .storage_service(Arc::new(StubStorageService))
            .app_resource(Arc::new(AppResourceService::new("mock_icons".to_string())))
            .model_service(Arc::new(StubModelService))
            .notify_callback(|_, _| {})
            .hide_window_callback(|| {})
            .show_window_callback(|| {})
            .is_window_visible_callback(|| false)
            .set_window_position_callback(|_, _| {})
            .build()
            .expect("构建测试 HostApi 失败"),
    );

    // 在未初始化 COM 的新线程上调用，验证与 Tokio worker 线程一致的调用环境。
    let fonts = std::thread::spawn(move || host_api.list_system_fonts())
        .join()
        .expect("font enumeration thread panicked");

    assert!(!fonts.is_empty(), "系统字体列表不应为空");
    assert!(
        fonts.iter().all(|name| !name.trim().is_empty()),
        "系统字体列表不应包含空白项"
    );
    let unique: HashSet<&str> = fonts.iter().map(String::as_str).collect();
    assert_eq!(unique.len(), fonts.len(), "系统字体列表不应包含重复项");

    #[cfg(windows)]
    {
        assert!(
            fonts.iter().any(|name| {
                name.eq_ignore_ascii_case("Arial")
                    || name.eq_ignore_ascii_case("Segoe UI")
                    || name.eq_ignore_ascii_case("Consolas")
            }),
            "系统字体列表应包含常见 Windows 字体，实际前 10 项: {:?}",
            fonts.iter().take(10).collect::<Vec<_>>()
        );
    }

    let logs =
        String::from_utf8_lossy(&buffer.lock().expect("log buffer lock poisoned")).into_owned();
    assert!(
        !logs.contains("fontdb") && !logs.contains("Failed to load a font face"),
        "枚举系统字体不应输出 fontdb 告警日志，实际日志:\n{logs}"
    );
}
