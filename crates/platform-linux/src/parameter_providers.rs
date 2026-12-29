use async_trait::async_trait;
use hare_plugin_api::services::parameter::provider::{
    MAX_CLIPBOARD_PARAM_BYTES, ProviderError, SystemParameterProvider, truncate_clipboard_text,
};

use crate::clipboard::LinuxClipboardManager;

/// 在阻塞线程池中读取系统剪贴板文本并按 64 KiB UTF-8 字符边界截断，
/// 避免 `arboard` 的 X11/Wayland 同步通信阻塞 Tokio 工作线程或超大剪贴板拖垮唤起。
/// 参数：无。
/// 返回：读取成功返回有界剪贴板文本；后台任务异常或剪贴板访问失败返回 `ProviderError::GetValueFailed`。
async fn read_clipboard_text_async() -> Result<String, ProviderError> {
    tokio::task::spawn_blocking(|| {
        LinuxClipboardManager::new()
            .get_text()
            .map(|text| truncate_clipboard_text(text, MAX_CLIPBOARD_PARAM_BYTES))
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

/// `{selection}`：尽力从剪贴板读取；声明 `shares_clipboard_source() == true` 供宿主复用单次读取结果。
pub struct LinuxSelectionProvider;

#[async_trait]
impl SystemParameterProvider for LinuxSelectionProvider {
    async fn get_value(&self) -> Result<String, ProviderError> {
        read_clipboard_text_async().await
    }

    fn shares_clipboard_source(&self) -> bool {
        true
    }
}
