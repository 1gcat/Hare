use async_trait::async_trait;
use hare_plugin_api::services::parameter::provider::{ProviderError, SystemParameterProvider};

use crate::clipboard::LinuxClipboardManager;

/// `{clipboard}` 参数提供者。
pub struct LinuxClipboardProvider;

#[async_trait]
impl SystemParameterProvider for LinuxClipboardProvider {
    async fn get_value(&self) -> Result<String, ProviderError> {
        LinuxClipboardManager::new()
            .get_text()
            .map_err(|e| ProviderError::GetValueFailed(e.to_string()))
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
        LinuxClipboardManager::new()
            .get_text()
            .map_err(|e| ProviderError::GetValueFailed(e.to_string()))
    }
}
