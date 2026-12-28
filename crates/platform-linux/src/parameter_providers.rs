use async_trait::async_trait;
use hare_plugin_api::services::parameter::provider::{ProviderError, SystemParameterProvider};

use crate::clipboard::LinuxClipboardManager;

/// 在阻塞线程池中读取系统剪贴板文本，避免 `arboard` 的 X11/Wayland 同步通信阻塞 Tokio 工作线程。
/// 参数：无。
/// 返回：读取成功返回剪贴板文本；后台任务异常或剪贴板访问失败返回 `ProviderError::GetValueFailed`。
async fn read_clipboard_text_async() -> Result<String, ProviderError> {
    tokio::task::spawn_blocking(|| {
        LinuxClipboardManager::new()
            .get_text()
            .map_err(|e| ProviderError::GetValueFailed(e.to_string()))
    })
    .await
    .map_err(|e| ProviderError::GetValueFailed(format!("读取剪贴板后台任务异常退出: {e}")))?
}

/// `{clipboard}` 参数提供者。
pub struct LinuxClipboardProvider;

#[async_trait]
impl SystemParameterProvider for LinuxClipboardProvider {
    async fn get_value(&self) -> Result<String, ProviderError> {
        read_clipboard_text_async().await
    }
}

/// `{hwnd}` 在 Linux 无对应概念，返回空。
pub struct LinuxWindowHandleProvider;

#[async_trait]
impl SystemParameterProvider for LinuxWindowHandleProvider {
    async fn get_value(&self) -> Result<String, ProviderError> {
        Ok(String::new())
    }
}

/// `{selection}`：尽力从剪贴板读取。
pub struct LinuxSelectionProvider;

#[async_trait]
impl SystemParameterProvider for LinuxSelectionProvider {
    async fn get_value(&self) -> Result<String, ProviderError> {
        read_clipboard_text_async().await
    }
}
