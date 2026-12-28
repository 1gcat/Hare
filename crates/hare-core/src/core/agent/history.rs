//! 问 AI 多会话历史单文件原子持久化存储。
//!
//! 将多轮对话持久化在 `<app_data_dir>/assistant_history.json`，
//! 写入采用同目录唯一 UUID `.tmp` + `sync_all` + `rename` 原子替换策略，
//! 并在 JSON 损坏时自动备份为 `.json.bak` 后以空列表恢复。

use crate::core::agent::AgentReference;
use hare_plugin_api::services::model::{ModelChatMessage, ModelChatRole};
use parking_lot::{Mutex, RwLock};
use serde::{Deserialize, Serialize};
use std::io::Write;
use std::path::{Path, PathBuf};
use tracing::{debug, warn};
use uuid::Uuid;

/// 历史文件格式版本号。
const HISTORY_VERSION: u32 = 1;

/// 历史会话保留上限；超出后优先淘汰未置顶且最旧的会话。
const MAX_CONVERSATIONS: usize = 100;

/// 单个会话内允许保留的最大消息条数；超出后按时间正序淘汰最早消息，防止单会话无限膨胀。
const MAX_MESSAGES_PER_CONVERSATION: usize = 200;

/// 首条提问自动生成会话标题的最大字符数。
const AUTO_TITLE_MAX_CHARS: usize = 32;

/// 反序列化缺失 `version` 字段时的默认版本。
fn default_history_version() -> u32 {
    HISTORY_VERSION
}

/// 问 AI 历史持久化文件根结构。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AssistantHistoryFile {
    /// 文件格式版本号（当前为 `1`）。序列化键名 `version`。
    #[serde(rename = "version", default = "default_history_version")]
    pub version: u32,
    /// 已保存的会话列表。序列化键名 `conversations`。
    #[serde(rename = "conversations", default)]
    pub conversations: Vec<AssistantConversation>,
}

impl Default for AssistantHistoryFile {
    /// 构造默认版本的空历史文件。
    fn default() -> Self {
        Self {
            version: HISTORY_VERSION,
            conversations: Vec::new(),
        }
    }
}

/// 单条问 AI 会话记录。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AssistantConversation {
    /// 会话唯一标识（UUID v4）。序列化键名 `id`。
    #[serde(rename = "id", default)]
    pub id: String,
    /// 会话标题（首条提问自动截断生成，或用户手工重命名）。序列化键名 `title`。
    #[serde(rename = "title", default)]
    pub title: String,
    /// 是否为用户手工自定义标题。序列化键名 `titleCustom`。
    #[serde(rename = "titleCustom", default)]
    pub title_custom: bool,
    /// 是否置顶。序列化键名 `pinned`。
    #[serde(rename = "pinned", default)]
    pub pinned: bool,
    /// 创建时间（Unix 毫秒时间戳）。序列化键名 `createdAt`。
    #[serde(rename = "createdAt", default)]
    pub created_at: i64,
    /// 最近消息更新时间（Unix 毫秒时间戳）。序列化键名 `updatedAt`。
    #[serde(rename = "updatedAt", default)]
    pub updated_at: i64,
    /// 会话内按时间正序排列的消息列表。序列化键名 `messages`。
    #[serde(rename = "messages", default)]
    pub messages: Vec<AssistantHistoryMessage>,
}

/// 历史消息角色。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum AssistantMessageRole {
    /// 用户提问消息。序列化值 `"user"`。
    #[default]
    #[serde(rename = "user")]
    User,
    /// 助手答复消息。序列化值 `"assistant"`。
    #[serde(rename = "assistant")]
    Assistant,
}

/// 单条历史对话消息。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AssistantHistoryMessage {
    /// 消息唯一标识（UUID v4）。序列化键名 `id`。
    #[serde(rename = "id", default)]
    pub id: String,
    /// 消息发送角色。序列化键名 `role`。
    #[serde(rename = "role", default)]
    pub role: AssistantMessageRole,
    /// 消息正文。序列化键名 `content`。
    #[serde(rename = "content", default)]
    pub content: String,
    /// 工具调用轮次产生的过渡正文列表。序列化键名 `intermediates`。
    #[serde(rename = "intermediates", default)]
    pub intermediates: Vec<String>,
    /// 本条答复关联的可跳转设置引用。序列化键名 `references`。
    #[serde(rename = "references", default)]
    pub references: Vec<AgentReference>,
    /// 创建时间（Unix 毫秒时间戳）。序列化键名 `createdAt`。
    #[serde(rename = "createdAt", default)]
    pub created_at: i64,
    /// 是否为错误展示消息；构造模型上下文时自动跳过。序列化键名 `isError`。
    #[serde(rename = "isError", default)]
    pub is_error: bool,
    /// 是否因用户点击「停止生成」而保留的部分回答（仍保留在模型上下文中）。序列化键名 `stopped`。
    #[serde(rename = "stopped", default)]
    pub stopped: bool,
}

/// 侧栏历史列表摘要（派生视图，不落盘）。
#[derive(Debug, Clone)]
pub struct AssistantConversationSummary {
    /// 会话唯一标识。
    pub id: String,
    /// 会话显示标题。
    pub title: String,
    /// 是否置顶。
    pub pinned: bool,
    /// 最近消息更新时间（Unix 毫秒时间戳）。
    pub updated_at: i64,
    /// 会话内的消息总数。
    pub message_count: usize,
}

/// 问 AI 多会话历史存储器。
///
/// 使用 `io_lock`（`parking_lot::Mutex`）串行化写操作与原子落盘，
/// 通过 `data`（`parking_lot::RwLock`）仅在克隆快照与落盘成功后的最终提交时短持锁，
/// 确保落盘期间并发读不被写锁阻塞，且落盘失败时保留原内存状态。
pub struct AgentHistoryStore {
    /// 历史文件路径；为 `None` 时仅在内存中维护（用于测试兜底）。
    path: Option<PathBuf>,
    /// 受读写锁保护的内存权威状态；写操作先释放读锁完成落盘再短持写锁提交。
    data: RwLock<AssistantHistoryFile>,
    /// 写操作与磁盘原子替换的串行锁：避免并发写基于陈旧快照互相覆盖。
    io_lock: Mutex<()>,
}

impl AgentHistoryStore {
    /// 从指定路径打开问 AI 历史存储。
    ///
    /// 文件不存在或内容为空时懒创建并返回空会话列表（不提前创建文件）；
    /// JSON 解析失败时记录告警并将损坏文件备份为 `.json.bak`，随后以空列表恢复。
    ///
    /// 参数：`path` - 历史文件绝对或相对路径（通常为 `<app_data_dir>/assistant_history.json`）。
    /// 返回：已加载或已恢复的 `AgentHistoryStore` 实例。
    pub fn open(path: PathBuf) -> Self {
        let data = load_or_recover(&path);
        Self {
            path: Some(path),
            data: RwLock::new(data),
            io_lock: Mutex::new(()),
        }
    }

    /// 创建纯内存历史存储（不落盘，用于测试兜底）。
    pub fn in_memory() -> Self {
        Self {
            path: None,
            data: RwLock::new(AssistantHistoryFile::default()),
            io_lock: Mutex::new(()),
        }
    }

    /// 在 `io_lock` 串行保护下基于当前快照构造下一状态，先原子落盘再短持写锁提交。
    ///
    /// 参数：`build_next` - 基于当前内存快照构造 `(下一状态, 返回值)`；返回 `None` 时跳过落盘并直接返回 `Ok(None)`。
    /// 返回：成功时返回 `Some(返回值)` 或 `None`；落盘失败时返回 `Err` 且原内存状态保持不变。
    fn try_update_and_persist<T>(
        &self,
        build_next: impl FnOnce(&AssistantHistoryFile) -> Option<(AssistantHistoryFile, T)>,
    ) -> Result<Option<T>, String> {
        let _io_guard = self.io_lock.lock();
        let built = {
            let data = self.data.read();
            build_next(&data)
        };
        let Some((next, result)) = built else {
            return Ok(None);
        };
        if let Some(path) = &self.path {
            write_atomic(path, &next)?;
        }
        *self.data.write() = next;
        Ok(Some(result))
    }

    /// 单次持读锁同时返回匹配关键词的会话摘要列表与历史会话总数，消除分次加锁 TOCTOU 与冗余全量排序。
    ///
    /// 参数：`query` - 搜索关键词；非空时对标题与消息正文执行大小写不敏感子串过滤。
    /// 返回：`(按 pinned DESC, updated_at DESC 排列的匹配摘要列表, 历史存储中的会话总条数)`。
    pub fn list_summaries_with_total(
        &self,
        query: &str,
    ) -> (Vec<AssistantConversationSummary>, usize) {
        let needle = query.trim().to_lowercase();
        let data = self.data.read();
        let total_count = data.conversations.len();
        let mut matched: Vec<(usize, &AssistantConversation)> = data
            .conversations
            .iter()
            .enumerate()
            .filter(|(_, conv)| matches_query(conv, &needle))
            .collect();
        matched.sort_by(|(idx_a, a), (idx_b, b)| {
            b.pinned
                .cmp(&a.pinned)
                .then_with(|| b.updated_at.cmp(&a.updated_at))
                .then_with(|| idx_b.cmp(idx_a))
        });
        let summaries = matched
            .into_iter()
            .map(|(_, conv)| AssistantConversationSummary {
                id: conv.id.clone(),
                title: conv.title.clone(),
                pinned: conv.pinned,
                updated_at: conv.updated_at,
                message_count: conv.messages.len(),
            })
            .collect();
        (summaries, total_count)
    }

    /// 列出历史会话摘要，按 `pinned DESC, updated_at DESC` 排序。
    ///
    /// 参数：`query` - 搜索关键词；非空时对标题与消息正文执行大小写不敏感子串过滤。
    /// 返回：满足过滤条件的会话摘要列表。
    pub fn list_summaries(&self, query: &str) -> Vec<AssistantConversationSummary> {
        self.list_summaries_with_total(query).0
    }

    /// 按会话 id 读取完整会话详情。
    ///
    /// 参数：`id` - 会话唯一标识。
    /// 返回：匹配到的会话克隆；不存在时返回 `None`。
    pub fn get(&self, id: &str) -> Option<AssistantConversation> {
        let data = self.data.read();
        data.conversations.iter().find(|c| c.id == id).cloned()
    }

    /// 追加一条用户提问消息；若 `conv_id` 为 `None` 或目标会话已不存在，则懒创建新会话。
    ///
    /// 新建会话时以首条提问生成不超过 32 字符的单行标题，并在超过 100 条上限时
    /// 优先淘汰非置顶且最旧的会话，随后原子落盘。
    ///
    /// 参数：`conv_id` - 目标会话 id（为空或不存在时新建）；`content` - 用户提问文本。
    /// 返回：更新后的会话快照与实际写入的会话 id；写盘失败时返回错误信息。
    pub fn append_user_message(
        &self,
        conv_id: Option<&str>,
        content: &str,
    ) -> Result<(AssistantConversation, String), String> {
        let now = now_millis();
        let msg = AssistantHistoryMessage {
            id: Uuid::new_v4().to_string(),
            role: AssistantMessageRole::User,
            content: content.to_string(),
            intermediates: Vec::new(),
            references: Vec::new(),
            created_at: now,
            is_error: false,
            stopped: false,
        };

        Ok(self
            .try_update_and_persist(|data| {
                let mut next = data.clone();
                let existing_idx =
                    conv_id.and_then(|id| next.conversations.iter().position(|c| c.id == id));

                let updated_conv = if let Some(idx) = existing_idx {
                    let mut conv = next.conversations.remove(idx);
                    if conv.title.is_empty() && !conv.title_custom {
                        conv.title = auto_title(content);
                    }
                    conv.updated_at = now.max(conv.updated_at);
                    conv.messages.push(msg);
                    trim_messages_to_cap(&mut conv.messages);
                    next.conversations.push(conv.clone());
                    conv
                } else {
                    let new_id = Uuid::new_v4().to_string();
                    let conv = AssistantConversation {
                        id: new_id,
                        title: auto_title(content),
                        title_custom: false,
                        pinned: false,
                        created_at: now,
                        updated_at: now,
                        messages: vec![msg],
                    };
                    // 先腾出 1 个槽位再入队，避免 100 条全置顶或时钟回拨时刚创建的新会话被立即反杀淘汰。
                    evict_to(&mut next.conversations, MAX_CONVERSATIONS.saturating_sub(1));
                    next.conversations.push(conv.clone());
                    conv
                };

                let target_id = updated_conv.id.clone();
                Some((next, (updated_conv, target_id)))
            })?
            .expect("append_user_message 恒构造下一状态"))
    }

    /// 向指定会话追加一条助手答复消息（含过渡语、设置引用及错误/停止标记）。
    ///
    /// 若目标会话在流式回答期间已被删除，则静默返回 `Ok(None)`，绝不复活已删会话。
    ///
    /// 参数：`conv_id` - 目标会话 id；`content` - 答复正文；`intermediates` - 过渡正文列表；
    /// `references` - 可跳转设置引用；`is_error` - 是否为错误消息；`stopped` - 是否被用户中止。
    /// 返回：会话存在时返回更新后的会话快照；不存在时返回 `Ok(None)`；写盘失败返回错误。
    pub fn append_assistant_message(
        &self,
        conv_id: &str,
        content: String,
        intermediates: Vec<String>,
        references: Vec<AgentReference>,
        is_error: bool,
        stopped: bool,
    ) -> Result<Option<AssistantConversation>, String> {
        self.try_update_and_persist(|data| {
            let idx = data.conversations.iter().position(|c| c.id == conv_id)?;
            let now = now_millis();
            let msg = AssistantHistoryMessage {
                id: Uuid::new_v4().to_string(),
                role: AssistantMessageRole::Assistant,
                content,
                intermediates,
                references,
                created_at: now,
                is_error,
                stopped,
            };

            let mut next = data.clone();
            let mut conv = next.conversations.remove(idx);
            conv.updated_at = now.max(conv.updated_at);
            conv.messages.push(msg);
            trim_messages_to_cap(&mut conv.messages);
            next.conversations.push(conv.clone());
            Some((next, conv))
        })
    }

    /// 重命名指定会话（自动去除首尾空白并标记 `title_custom = true`）。
    ///
    /// 不修改 `updated_at`，避免改名导致列表顺序跳动；空白标题将被拒绝。
    ///
    /// 参数：`id` - 会话 id；`title` - 新标题。
    /// 返回：`Ok(true)` 表示已更新；`Ok(false)` 表示会话不存在；标题为空白或写盘失败返回 `Err`。
    pub fn rename(&self, id: &str, title: &str) -> Result<bool, String> {
        let trimmed = title.trim();
        if trimmed.is_empty() {
            return Err("会话标题不能为空".to_string());
        }

        Ok(self
            .try_update_and_persist(|data| {
                let idx = data.conversations.iter().position(|c| c.id == id)?;
                let mut next = data.clone();
                next.conversations[idx].title = trimmed.to_string();
                next.conversations[idx].title_custom = true;
                Some((next, ()))
            })?
            .is_some())
    }

    /// 切换指定会话的置顶状态（不修改 `updated_at`）。
    ///
    /// 参数：`id` - 会话 id。
    /// 返回：会话存在时返回切换后的 `Some(pinned)`；不存在返回 `Ok(None)`；写盘失败返回 `Err`。
    pub fn toggle_pin(&self, id: &str) -> Result<Option<bool>, String> {
        self.try_update_and_persist(|data| {
            let idx = data.conversations.iter().position(|c| c.id == id)?;
            let mut next = data.clone();
            let new_pinned = !next.conversations[idx].pinned;
            next.conversations[idx].pinned = new_pinned;
            Some((next, new_pinned))
        })
    }

    /// 删除指定会话。
    ///
    /// 参数：`id` - 会话 id。
    /// 返回：`Ok(true)` 表示已删除；`Ok(false)` 表示会话不存在；写盘失败返回 `Err`。
    pub fn delete(&self, id: &str) -> Result<bool, String> {
        Ok(self
            .try_update_and_persist(|data| {
                let idx = data.conversations.iter().position(|c| c.id == id)?;
                let mut next = data.clone();
                next.conversations.remove(idx);
                Some((next, ()))
            })?
            .is_some())
    }

    /// 清空全部历史会话并原子落盘。
    ///
    /// 返回：成功返回 `Ok(())`；写盘失败返回错误信息。
    pub fn clear_all(&self) -> Result<(), String> {
        self.try_update_and_persist(|data| {
            let mut next = data.clone();
            next.conversations.clear();
            Some((next, ()))
        })?;
        Ok(())
    }

    /// 为指定会话构造发往模型的上下文消息列表。
    ///
    /// 自动跳过 `is_error == true` 的错误消息，保留 `stopped == true` 的部分回答，
    /// 截取最近 `max_messages` 条有效消息并保持时间正序。
    ///
    /// 参数：`conv_id` - 会话 id；`max_messages` - 最大保留消息条数。
    /// 返回：时间正序的 `ModelChatMessage` 列表；会话不存在或 `max_messages == 0` 时返回空列表。
    pub fn build_model_history(&self, conv_id: &str, max_messages: usize) -> Vec<ModelChatMessage> {
        if max_messages == 0 {
            return Vec::new();
        }
        let data = self.data.read();
        let Some(conv) = data.conversations.iter().find(|c| c.id == conv_id) else {
            return Vec::new();
        };

        let valid: Vec<&AssistantHistoryMessage> =
            conv.messages.iter().filter(|m| !m.is_error).collect();
        let start = valid.len().saturating_sub(max_messages);
        valid[start..]
            .iter()
            .map(|m| {
                let role = match m.role {
                    AssistantMessageRole::User => ModelChatRole::User,
                    AssistantMessageRole::Assistant => ModelChatRole::Assistant,
                };
                ModelChatMessage::text(role, m.content.clone())
            })
            .collect()
    }
}

/// 获取当前 Unix 毫秒时间戳。
fn now_millis() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

/// 从首条用户提问提取单行自动标题（最多 `AUTO_TITLE_MAX_CHARS` 个字符）。
fn auto_title(content: &str) -> String {
    let first_line = content
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or("");
    first_line
        .replace(['\r', '\n'], " ")
        .chars()
        .take(AUTO_TITLE_MAX_CHARS)
        .collect()
}

/// 判断会话是否命中搜索关键词（`needle` 已转为小写；空串恒命中）。
fn matches_query(conv: &AssistantConversation, needle: &str) -> bool {
    if needle.is_empty() {
        return true;
    }
    if conv.title.to_lowercase().contains(needle) {
        return true;
    }
    conv.messages
        .iter()
        .any(|m| m.content.to_lowercase().contains(needle))
}

/// 当单个会话内的消息条数超过 `MAX_MESSAGES_PER_CONVERSATION` 时裁剪最早的多余消息。
/// 参数：`messages` - 按时间正序排列的会话消息列表。
/// 返回：无。
fn trim_messages_to_cap(messages: &mut Vec<AssistantHistoryMessage>) {
    if messages.len() > MAX_MESSAGES_PER_CONVERSATION {
        let excess = messages.len() - MAX_MESSAGES_PER_CONVERSATION;
        messages.drain(..excess);
    }
}

/// 当会话数超过 `max_len` 时，按 `(pinned ASC, updated_at ASC)` 淘汰多余条数。
fn evict_to(conversations: &mut Vec<AssistantConversation>, max_len: usize) {
    while conversations.len() > max_len {
        let Some((victim_idx, _)) = conversations
            .iter()
            .enumerate()
            .min_by_key(|(_, conv)| (conv.pinned, conv.updated_at))
        else {
            break;
        };
        conversations.remove(victim_idx);
    }
}

/// 从磁盘加载历史文件；缺失或为空返回默认空结构，损坏时备份为 `.json.bak` 并恢复为空列表。
fn load_or_recover(path: &Path) -> AssistantHistoryFile {
    if !path.exists() {
        debug!("问 AI 历史文件不存在，使用空历史启动: {:?}", path);
        return AssistantHistoryFile::default();
    }
    let content = match std::fs::read_to_string(path) {
        Ok(content) => content,
        Err(e) => {
            warn!(
                "读取问 AI 历史文件失败，将备份并恢复空历史: {:?}, 错误: {}",
                path, e
            );
            backup_corrupted(path);
            return AssistantHistoryFile::default();
        }
    };
    if content.trim().is_empty() {
        debug!("问 AI 历史文件为空，使用空历史启动: {:?}", path);
        return AssistantHistoryFile::default();
    }
    match serde_json::from_str::<AssistantHistoryFile>(&content) {
        Ok(file) => {
            debug!(
                "成功加载问 AI 历史文件: {:?}（{} 个会话）",
                path,
                file.conversations.len()
            );
            file
        }
        Err(e) => {
            warn!(
                "问 AI 历史文件解析失败，将备份并恢复空历史: {:?}, 错误: {}",
                path, e
            );
            backup_corrupted(path);
            AssistantHistoryFile::default()
        }
    }
}

/// 将损坏的历史文件重命名为 `.json.bak`（若已存在旧备份则先移除）。
fn backup_corrupted(path: &Path) {
    if !path.exists() {
        return;
    }
    let backup_path = path.with_extension("json.bak");
    if backup_path.exists() {
        std::fs::remove_file(&backup_path).ok();
    }
    match std::fs::rename(path, &backup_path) {
        Ok(()) => warn!(
            "已备份损坏的问 AI 历史文件: {:?} -> {:?}",
            path, backup_path
        ),
        Err(e) => warn!(
            "备份损坏的问 AI 历史文件失败: {:?} -> {:?}, 错误: {}",
            path, backup_path, e
        ),
    }
}

/// 为指定目标路径生成同目录带 UUID 唯一后缀的临时文件路径。
///
/// 参数：`path` - 最终目标文件路径。
/// 返回：同目录下的 `<file_name>.<uuid>.tmp` 路径；若 `path` 缺少有效文件名则返回错误。
fn unique_temp_path(path: &Path) -> Result<PathBuf, String> {
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| format!("无效的问 AI 历史文件路径: {:?}", path))?;
    let tmp_name = format!("{}.{}.tmp", file_name, Uuid::new_v4().simple());
    Ok(match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent.join(tmp_name),
        _ => PathBuf::from(tmp_name),
    })
}

/// 原子写入历史文件：确保父目录存在 → 写同目录唯一 UUID `.tmp` → `sync_all()` → `rename` 替换目标。
///
/// 写入、刷盘或原子替换任意阶段失败时，关闭文件句柄后 best-effort 清理临时文件并返回错误。
///
/// 参数：`path` - 目标历史文件路径；`file` - 待落盘的历史文件快照。
/// 返回：成功返回 `Ok(())`；任意阶段失败返回中文错误说明。
fn write_atomic(path: &Path, file: &AssistantHistoryFile) -> Result<(), String> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent).map_err(|e| format!("创建问 AI 历史目录失败: {e}"))?;
    }
    let content =
        serde_json::to_string_pretty(file).map_err(|e| format!("序列化问 AI 历史失败: {e}"))?;

    let tmp_path = unique_temp_path(path)?;
    let write_result = (|| -> Result<(), String> {
        {
            let mut tmp_file = std::fs::File::create(&tmp_path)
                .map_err(|e| format!("创建问 AI 历史临时文件失败: {e}"))?;
            tmp_file
                .write_all(content.as_bytes())
                .map_err(|e| format!("写入问 AI 历史临时文件失败: {e}"))?;
            tmp_file
                .sync_all()
                .map_err(|e| format!("刷盘问 AI 历史临时文件失败: {e}"))?;
        }
        std::fs::rename(&tmp_path, path).map_err(|e| format!("原子替换问 AI 历史文件失败: {e}"))?;
        Ok(())
    })();
    if let Err(err) = write_result {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(err);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::agent::AgentReference;
    use hare_plugin_api::services::model::ModelChatRole;

    fn sample_ref() -> AgentReference {
        AgentReference {
            component_id: "appearance-config".to_string(),
            component_name: "外观".to_string(),
            field_key: "theme".to_string(),
            field_label: "主题".to_string(),
        }
    }

    #[test]
    fn history_store_lazy_create_reload_search_pin_rename_and_clear() {
        let dir = tempfile::tempdir().expect("创建临时目录失败");
        let path = dir.path().join("assistant_history.json");

        // 1. open 新路径 -> 空列表，且懒创建不提前落盘
        let store = AgentHistoryStore::open(path.clone());
        assert!(store.list_summaries("").is_empty());
        assert!(!path.exists(), "open 缺失文件不应提前落盘");

        // 2. append_user_message(None, "第一行标题很长很长...\n第二行") -> 自动生成 <=32 字符单行标题并落盘
        let long_first_line = "第一行标题非常非常长一二三四五六七八九十一二三四五六七八九十零";
        let question = format!("{long_first_line}\n第二行内容包含关键字Alpha");
        let (conv1, id1) = store
            .append_user_message(None, &question)
            .expect("追加首条用户消息失败");
        assert_eq!(conv1.id, id1);
        assert!(!conv1.title_custom);
        assert!(!conv1.title.contains('\n'));
        assert!(!conv1.title.contains('\r'));
        assert!(conv1.title.chars().count() <= 32);
        assert!(path.exists(), "写入消息后应原子落盘");
        assert!(!path.with_extension("tmp").exists(), "不应残留 .tmp 文件");

        let updated_after_msg = store
            .append_assistant_message(
                &id1,
                "答复正文".to_string(),
                vec!["先查设置".to_string()],
                vec![sample_ref()],
                false,
                false,
            )
            .expect("追加助手消息失败")
            .expect("会话应存在");
        assert_eq!(updated_after_msg.messages.len(), 2);
        let original_updated_at = updated_after_msg.updated_at;

        // 3. 重新 open 同一路径 -> 完整还原会话与消息（含 references）
        let reloaded = AgentHistoryStore::open(path.clone());
        let got1 = reloaded.get(&id1).expect("重载后应能读取会话");
        assert_eq!(got1.messages.len(), 2);
        assert_eq!(got1.messages[1].intermediates, vec!["先查设置".to_string()]);
        assert_eq!(got1.messages[1].references.len(), 1);
        assert_eq!(
            got1.messages[1].references[0].component_id,
            "appearance-config"
        );
        assert_eq!(got1.messages[1].references[0].field_key, "theme");

        // 4. rename(id, "   ") 拒绝；rename(id, "自定义标题") 成功且不改变 updated_at
        assert!(reloaded.rename(&id1, "   ").is_err(), "空白标题应被拒绝");
        assert!(
            reloaded
                .rename(&id1, "  自定义标题  ")
                .expect("重命名不应报错"),
            "存在的会话应重命名成功"
        );
        let renamed = reloaded.get(&id1).expect("重命名后会话应存在");
        assert_eq!(renamed.title, "自定义标题");
        assert!(renamed.title_custom);
        assert_eq!(
            renamed.updated_at, original_updated_at,
            "重命名不应改变 updated_at"
        );

        // 5. toggle_pin -> 置顶会话排在更新的非置顶会话前；list_summaries("关键字") 同时匹配标题与正文
        let (_, id2) = reloaded
            .append_user_message(None, "第二个会话包含Beta")
            .expect("创建第二个会话失败");
        assert_eq!(reloaded.toggle_pin(&id1).expect("置顶失败"), Some(true));

        let all = reloaded.list_summaries("");
        assert_eq!(all.len(), 2);
        assert_eq!(all[0].id, id1, "置顶会话应排在非置顶会话之前");
        assert!(all[0].pinned);
        assert_eq!(all[1].id, id2);

        let by_title = reloaded.list_summaries("自定义");
        assert_eq!(by_title.len(), 1);
        assert_eq!(by_title[0].id, id1);

        let by_body_case_insensitive = reloaded.list_summaries("alpha");
        assert_eq!(by_body_case_insensitive.len(), 1);
        assert_eq!(by_body_case_insensitive[0].id, id1);

        let by_second_body = reloaded.list_summaries("beta");
        assert_eq!(by_second_body.len(), 1);
        assert_eq!(by_second_body[0].id, id2);

        // 6. clear_all -> 清空并落盘
        reloaded.clear_all().expect("清空历史失败");
        assert!(reloaded.list_summaries("").is_empty());
        let reopened_after_clear = AgentHistoryStore::open(path);
        assert!(reopened_after_clear.list_summaries("").is_empty());
    }

    #[test]
    fn history_store_evicts_oldest_unpinned_over_100_limit_and_recovers_corrupt_json() {
        let dir = tempfile::tempdir().expect("创建临时目录失败");
        let path = dir.path().join("assistant_history.json");
        let store = AgentHistoryStore::open(path.clone());

        // 1. 置顶 1 条最早会话 + 写入 105 条新会话 -> 总数钳位 100 且置顶会话仍存活
        let (_, pinned_id) = store
            .append_user_message(None, "最早置顶会话")
            .expect("创建置顶会话失败");
        assert_eq!(store.toggle_pin(&pinned_id).expect("置顶失败"), Some(true));

        for i in 0..105 {
            store
                .append_user_message(None, &format!("普通会话-{i}"))
                .expect("批量创建会话失败");
        }

        let summaries = store.list_summaries("");
        assert_eq!(summaries.len(), 100, "会话总数应钳位到 100");
        assert!(
            store.get(&pinned_id).is_some(),
            "置顶的最早会话应在淘汰非置顶旧会话时存活"
        );
        // 最早一批未置顶会话（0..=5）应已被淘汰，最新的 104 应存活
        assert!(summaries.iter().any(|s| s.title == "普通会话-104"));
        assert!(!summaries.iter().any(|s| s.title == "普通会话-0"));

        // 2. 写入损坏 JSON 后 open -> 生成 .json.bak 备份并以空列表启动不 panic
        std::fs::write(&path, "{not valid json").expect("写入损坏 JSON 失败");
        let recovered = AgentHistoryStore::open(path.clone());
        assert!(recovered.list_summaries("").is_empty());
        assert!(
            dir.path().join("assistant_history.json.bak").exists(),
            "应生成 .json.bak 备份"
        );

        // 再次遇到损坏 JSON 时应覆盖旧 .json.bak 而不报错
        std::fs::write(&path, "{broken again").expect("写入第二次损坏 JSON 失败");
        let recovered_again = AgentHistoryStore::open(path);
        assert!(recovered_again.list_summaries("").is_empty());
        assert_eq!(
            std::fs::read_to_string(dir.path().join("assistant_history.json.bak"))
                .expect("读取备份失败"),
            "{broken again"
        );
    }

    #[test]
    fn build_model_history_skips_errors_keeps_stopped_and_deleted_conv_does_not_resurrect() {
        let dir = tempfile::tempdir().expect("创建临时目录失败");
        let path = dir.path().join("assistant_history.json");
        let store = AgentHistoryStore::open(path);

        // 1. 追加 user、is_error=true assistant、stopped=true assistant -> build_model_history 跳过错误、保留 stopped
        let (_, conv_id) = store
            .append_user_message(None, "第一问")
            .expect("追加第一问失败");
        store
            .append_assistant_message(
                &conv_id,
                "模型超时错误".to_string(),
                vec![],
                vec![],
                true,
                false,
            )
            .expect("追加错误消息失败")
            .expect("会话应存在");
        store
            .append_user_message(Some(&conv_id), "第二问")
            .expect("追加第二问失败");
        store
            .append_assistant_message(
                &conv_id,
                "部分回答".to_string(),
                vec![],
                vec![],
                false,
                true,
            )
            .expect("追加停止消息失败")
            .expect("会话应存在");

        let history = store.build_model_history(&conv_id, 20);
        assert_eq!(history.len(), 3, "应跳过 is_error 消息但保留 stopped 消息");
        assert_eq!(history[0].role, ModelChatRole::User);
        assert_eq!(history[0].content, "第一问");
        assert_eq!(history[1].role, ModelChatRole::User);
        assert_eq!(history[1].content, "第二问");
        assert_eq!(history[2].role, ModelChatRole::Assistant);
        assert_eq!(history[2].content, "部分回答");

        // 截断窗口仅取最近 2 条正序
        let limited = store.build_model_history(&conv_id, 2);
        assert_eq!(limited.len(), 2);
        assert_eq!(limited[0].content, "第二问");
        assert_eq!(limited[1].content, "部分回答");

        // 2. delete(id) 后调用 append_assistant_message(id, ...) -> 返回 Ok(None) 且会话总数仍为 0
        assert!(store.delete(&conv_id).expect("删除会话失败"));
        let res = store
            .append_assistant_message(
                &conv_id,
                "滞后到达的回答".to_string(),
                vec![],
                vec![],
                false,
                false,
            )
            .expect("滞后追加不应返回 Err");
        assert!(res.is_none(), "已删除会话不应被复活");
        assert!(store.list_summaries("").is_empty(), "会话总数仍应为 0");
    }

    #[test]
    fn serde_roundtrip_uses_exact_spec_keys_and_defaults() {
        let dir = tempfile::tempdir().expect("创建临时目录失败");
        let path = dir.path().join("assistant_history.json");
        let store = AgentHistoryStore::open(path.clone());

        let (_, id) = store
            .append_user_message(None, "测试字段名")
            .expect("追加用户消息失败");
        store.rename(&id, "定制名称").expect("重命名失败");
        store
            .append_assistant_message(
                &id,
                "回答".to_string(),
                vec!["过渡".to_string()],
                vec![sample_ref()],
                false,
                true,
            )
            .expect("追加助手消息失败");

        let raw = std::fs::read_to_string(&path).expect("读取落盘 JSON 失败");
        let json: serde_json::Value = serde_json::from_str(&raw).expect("应为合法 JSON");
        assert_eq!(json["version"], 1);
        let conv = &json["conversations"][0];
        assert!(conv.get("titleCustom").is_some());
        assert!(conv.get("createdAt").is_some());
        assert!(conv.get("updatedAt").is_some());
        let assistant_msg = &conv["messages"][1];
        assert_eq!(assistant_msg["role"], "assistant");
        assert!(assistant_msg.get("createdAt").is_some());
        assert_eq!(assistant_msg["isError"], false);
        assert_eq!(assistant_msg["stopped"], true);

        // 缺省字段的旧/精简 JSON 应能通过 #[serde(default)] 正常反序列化
        let minimal =
            r#"{"conversations":[{"id":"c1","messages":[{"role":"user","content":"hi"}]}]}"#;
        let parsed: AssistantHistoryFile =
            serde_json::from_str(minimal).expect("缺省字段应能反序列化");
        assert_eq!(parsed.version, 1);
        assert_eq!(parsed.conversations[0].id, "c1");
        assert!(!parsed.conversations[0].title_custom);
        assert_eq!(
            parsed.conversations[0].messages[0].role,
            AssistantMessageRole::User
        );
    }

    #[test]
    fn missing_target_operations_and_in_memory_fallback_behave_cleanly() {
        let store = AgentHistoryStore::in_memory();
        assert!(
            !store
                .rename("missing", "新名")
                .expect("不存在 id 应返回 Ok(false)")
        );
        assert_eq!(
            store
                .toggle_pin("missing")
                .expect("不存在 id 应返回 Ok(None)"),
            None
        );
        assert!(!store.delete("missing").expect("不存在 id 应返回 Ok(false)"));
        assert!(store.build_model_history("missing", 20).is_empty());

        // 指向已删除会话 id 调用 append_user_message 时懒创建新会话
        let (conv, old_id) = store.append_user_message(None, "旧会话").unwrap();
        assert!(store.delete(&old_id).unwrap());
        let (new_conv, new_id) = store
            .append_user_message(Some(&conv.id), "重启新会话")
            .unwrap();
        assert_ne!(new_id, old_id);
        assert_eq!(new_conv.title, "重启新会话");
    }

    #[test]
    fn new_conversation_survives_when_100_conversations_are_pinned_or_clock_skewed() {
        let dir = tempfile::tempdir().expect("创建临时目录失败");
        let path = dir.path().join("assistant_history.json");
        let store = AgentHistoryStore::open(path.clone());

        // 1. 构造 100 条全部置顶的会话
        let mut pinned_ids = Vec::with_capacity(MAX_CONVERSATIONS);
        for i in 0..MAX_CONVERSATIONS {
            let (_, id) = store
                .append_user_message(None, &format!("置顶会话-{i}"))
                .expect("创建会话失败");
            assert_eq!(store.toggle_pin(&id).expect("置顶失败"), Some(true));
            pinned_ids.push(id);
        }

        // 2. 再新建第 101 条会话：不得自淘汰，应淘汰最早的置顶会话 0
        let (created, new_id) = store
            .append_user_message(None, "第101条新会话")
            .expect("第101条新会话应创建成功");
        assert_eq!(created.id, new_id);
        assert_eq!(store.list_summaries("").len(), MAX_CONVERSATIONS);
        assert!(
            store.get(&new_id).is_some(),
            "新建会话在 100 条全置顶时必须存活"
        );
        let with_reply = store
            .append_assistant_message(
                &new_id,
                "正常答复".to_string(),
                vec![],
                vec![],
                false,
                false,
            )
            .expect("追加助手消息不应报错");
        assert!(with_reply.is_some(), "刚新建的会话应可继续追加助手消息");
        assert!(
            store.get(&pinned_ids[0]).is_none(),
            "全置顶超限时应淘汰最早的置顶会话"
        );
        assert!(
            store.get(&pinned_ids[1]).is_some(),
            "其余较新的置顶会话应保留"
        );

        // 3. 模拟系统时钟回拨（现有 100 条非置顶会话 updated_at 远高于当前时间）
        let future_file = AssistantHistoryFile {
            version: HISTORY_VERSION,
            conversations: (0..MAX_CONVERSATIONS)
                .map(|i| AssistantConversation {
                    id: format!("future-{i}"),
                    title: format!("未来会话-{i}"),
                    title_custom: false,
                    pinned: false,
                    created_at: i64::MAX - 1_000 + i as i64,
                    updated_at: i64::MAX - 1_000 + i as i64,
                    messages: vec![],
                })
                .collect(),
        };
        std::fs::write(
            &path,
            serde_json::to_string_pretty(&future_file).expect("序列化失败"),
        )
        .expect("写入测试文件失败");

        let skewed_store = AgentHistoryStore::open(path);
        let (_, fresh_id) = skewed_store
            .append_user_message(None, "时钟回拨后新建会话")
            .expect("时钟回拨场景应创建成功");
        assert_eq!(skewed_store.list_summaries("").len(), MAX_CONVERSATIONS);
        assert!(
            skewed_store.get(&fresh_id).is_some(),
            "时钟回拨下新建会话也必须存活"
        );
        assert!(
            skewed_store.get("future-0").is_none(),
            "应淘汰旧会话中 updated_at 最小的一条"
        );
    }

    #[test]
    fn history_store_preserves_state_on_write_error_and_uses_unique_temp_file() {
        let dir = tempfile::tempdir().expect("创建临时目录失败");
        let path = dir.path().join("assistant_history.json");
        let store = AgentHistoryStore::open(path.clone());

        let tmp_1 = unique_temp_path(&path).expect("应生成唯一临时路径");
        let tmp_2 = unique_temp_path(&path).expect("应生成唯一临时路径");
        assert_ne!(tmp_1, tmp_2, "每次原子写入应生成不同的临时文件名");
        assert_ne!(
            tmp_1,
            path.with_extension("tmp"),
            "不应再使用固定 .tmp 文件名"
        );

        let (_, id) = store
            .append_user_message(None, "初始会话")
            .expect("首次写入应成功");
        let leftover_after_ok: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .filter_map(|entry| entry.ok())
            .filter(|entry| entry.file_name().to_string_lossy().ends_with(".tmp"))
            .collect();
        assert!(
            leftover_after_ok.is_empty(),
            "正常写入后不应残留 .tmp 文件: {leftover_after_ok:?}"
        );

        // 将目标路径替换为非空目录，触发 rename 写盘失败并检验内存状态保留与临时文件清理
        std::fs::remove_file(&path).unwrap();
        std::fs::create_dir_all(path.join("blocker")).unwrap();
        let rename_err = store.rename(&id, "不应生效的新标题");
        assert!(rename_err.is_err(), "目标为非空目录时应返回写盘失败");

        let summaries = store.list_summaries("");
        assert_eq!(summaries.len(), 1);
        assert_eq!(summaries[0].id, id);
        assert_eq!(summaries[0].title, "初始会话");

        let leftover_after_err: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .filter_map(|entry| entry.ok())
            .filter(|entry| entry.file_name().to_string_lossy().ends_with(".tmp"))
            .collect();
        assert!(
            leftover_after_err.is_empty(),
            "写盘失败后不应残留 .tmp 文件: {leftover_after_err:?}"
        );

        // 无效父路径（父路径为普通文件）触发写盘失败时原内存状态同样保持不变
        let file_parent = dir.path().join("not_a_dir");
        std::fs::write(&file_parent, b"file").unwrap();
        let bad_store = AgentHistoryStore::open(file_parent.join("assistant_history.json"));
        assert!(bad_store.append_user_message(None, "不会落盘").is_err());
        assert!(bad_store.list_summaries("").is_empty());
    }

    #[test]
    fn history_store_reads_are_not_blocked_while_io_lock_is_held() {
        let store = std::sync::Arc::new(AgentHistoryStore::in_memory());
        let (_, id) = store.append_user_message(None, "并发读验证").unwrap();

        let _io_guard = store.io_lock.lock();
        let store_for_reader = store.clone();
        let id_for_reader = id.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let summaries = store_for_reader.list_summaries("");
            let got = store_for_reader.get(&id_for_reader);
            let history = store_for_reader.build_model_history(&id_for_reader, 10);
            let _ = tx.send((summaries.len(), got.is_some(), history.len()));
        });

        let (summary_len, has_conv, history_len) = rx
            .recv_timeout(std::time::Duration::from_secs(2))
            .expect("持有 io_lock 期间并发读不应被阻塞");
        assert_eq!(summary_len, 1);
        assert!(has_conv);
        assert_eq!(history_len, 1);
    }

    /// 回归测试 [H-25]：`list_summaries_with_total` 单次持锁返回过滤结果与总条数，
    /// 且单会话追加超过 `MAX_MESSAGES_PER_CONVERSATION` 条消息时自动裁剪最旧消息。
    #[test]
    fn list_summaries_with_total_and_per_conversation_message_cap() {
        let store = AgentHistoryStore::in_memory();
        let (_, id1) = store.append_user_message(None, "alpha-0").unwrap();
        let (_, _id2) = store.append_user_message(None, "beta-only").unwrap();

        let (matched, total) = store.list_summaries_with_total("alpha");
        assert_eq!(total, 2);
        assert_eq!(matched.len(), 1);
        assert_eq!(matched[0].id, id1);

        for idx in 1..=(MAX_MESSAGES_PER_CONVERSATION + 25) {
            if idx % 2 == 0 {
                store
                    .append_user_message(Some(&id1), &format!("msg-{idx}"))
                    .unwrap();
            } else {
                store
                    .append_assistant_message(
                        &id1,
                        format!("msg-{idx}"),
                        Vec::new(),
                        Vec::new(),
                        false,
                        false,
                    )
                    .unwrap();
            }
        }

        let conv = store.get(&id1).expect("目标会话应存在");
        assert_eq!(conv.messages.len(), MAX_MESSAGES_PER_CONVERSATION);
        assert_eq!(
            conv.messages.first().map(|m| m.content.as_str()),
            Some("msg-26"),
            "超出上限后应淘汰最早的 26 条消息"
        );
        assert_eq!(
            conv.messages.last().map(|m| m.content.as_str()),
            Some("msg-225")
        );
    }
}
