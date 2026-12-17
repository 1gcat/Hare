use serde::{Deserialize, Serialize};

/// Shell 打开目标类型（支持跨进程 JSON-RPC 序列化）。
///
/// 使用范围：宿主 `PluginHandle::shell_open`、平台 `ShellExecutor` 与插件 `host/shell.open` 协议载荷；
/// 平台层根据变体选择不同的系统调用。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", content = "value")]
pub enum OpenTarget {
    /// 使用系统默认程序打开本地文件，载荷为文件路径（序列化标签 `"file"`）。
    #[serde(rename = "file")]
    File(String),
    /// 使用默认浏览器打开网址，载荷为 URL 字符串（序列化标签 `"url"`）。
    #[serde(rename = "url")]
    Url(String),
    /// 使用文件资源管理器打开文件夹，载荷为目录路径（序列化标签 `"folder"`）。
    #[serde(rename = "folder")]
    Folder(String),
}
