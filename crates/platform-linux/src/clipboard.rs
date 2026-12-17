use hare_plugin_api::host::HostApiError;
use hare_plugin_api::services::clipboard::ClipboardManager;
use parking_lot::Mutex;

/// Linux 剪贴板管理器（arboard）。
pub struct LinuxClipboardManager {
    clipboard: Mutex<Option<arboard::Clipboard>>,
}

impl Default for LinuxClipboardManager {
    fn default() -> Self {
        Self::new()
    }
}

impl LinuxClipboardManager {
    pub fn new() -> Self {
        Self {
            clipboard: Mutex::new(arboard::Clipboard::new().ok()),
        }
    }

    pub fn get_text(&self) -> Result<String, HostApiError> {
        let mut guard = self.clipboard.lock();
        if guard.is_none() {
            *guard = arboard::Clipboard::new().ok();
        }
        let Some(cb) = guard.as_mut() else {
            return Err(HostApiError::ExecutionFailed {
                service: "clipboard".into(),
                reason: "无法初始化剪贴板".into(),
            });
        };
        cb.get_text().map_err(|e| HostApiError::ExecutionFailed {
            service: "clipboard".into(),
            reason: e.to_string(),
        })
    }
}

impl ClipboardManager for LinuxClipboardManager {
    fn set_text(&self, text: &str) -> Result<(), HostApiError> {
        let mut guard = self.clipboard.lock();
        if guard.is_none() {
            *guard = arboard::Clipboard::new().ok();
        }
        let Some(cb) = guard.as_mut() else {
            return Err(HostApiError::ExecutionFailed {
                service: "clipboard".into(),
                reason: "无法初始化剪贴板".into(),
            });
        };
        cb.set_text(text.to_string())
            .map_err(|e| HostApiError::ExecutionFailed {
                service: "clipboard".into(),
                reason: e.to_string(),
            })
    }
}
