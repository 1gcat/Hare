//! 问 AI 会话服务：封装异步历史持久化与流式问答编排。
//!
//! 对外由 `AppState::agent_service()` 暴露；所有 `AgentHistoryStore` 磁盘写盘经
//! `crate::runtime::spawn_blocking` 异步执行，终态/取消态持久化策略集中收敛在此，
//! 确保 UI 视图层不直接写盘且不持有取消落盘判定规则。

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use hare_plugin_api::host::PluginHandle;
use hare_plugin_api::services::model::{ModelChatMessage, ModelService};
use parking_lot::RwLock;
use tokio::sync::{mpsc, watch};

use crate::core::agent::{
    AgentAnswer, AgentHistoryStore, AgentPluginSummary, AgentReference, AgentStreamEvent,
    AskRequest, AssistantConversation, AssistantConversationSummary, AssistantHistoryMessage,
    AssistantMessageRole, ComponentNavigation, HelpAgentSettings, ManualHit, SettingsManual,
    ask_from_config_stream,
};
use crate::core::config::ConfigManager;
use crate::core::i18n::I18nManager;
use crate::runtime::{spawn, spawn_blocking};

/// 生成内存中未落盘临时消息的递增序号，避免设置页重渲染时 GPUI 元素 id 冲突。
static UNSAVED_MESSAGE_SEQ: AtomicU64 = AtomicU64::new(1);

/// `AgentService::start_stream_turn` 推送事件给前端的有界通道容量，防止消费滞后引发无界内存增长。
const AGENT_TURN_EVENT_CAPACITY: usize = 256;

/// 终态事件发送到有界通道的最大等待时长，确保前端可收到终态且不被停滞消费端永久阻塞。
const TERMINAL_EVENT_SEND_TIMEOUT: Duration = Duration::from_secs(5);

/// 非增量控制事件（工具状态、过渡语、界面导航）在有界通道满时的最大等待时长。
const CONTROL_EVENT_SEND_TIMEOUT: Duration = Duration::from_millis(500);

/// 缓存的设置说明书快照及其失效指纹（仅限本文件内 `AgentManualCache` 使用）。
///
/// 失效条件：当前界面语言或 `ConfigManager::registry_generation()` 任一发生变化，
/// 或 `AppState` 替换 `ConfigManager` / `I18nManager` 时显式清空。
struct CachedManual {
    /// 构建该份说明书快照时的界面语言码。
    language: String,
    /// 构建该份说明书快照时的 `ConfigManager::registry_generation()` 代数。
    registry_generation: u64,
    /// 共享的不可变设置说明书。
    manual: Arc<SettingsManual>,
}

/// 跨 `AgentService` 克隆及 `AppState::agent_service()` 共享的设置说明书缓存容器。
///
/// 由 `AppState` 持有并在构造 `AgentService` 时注入，也可由 `AgentService::new` 独立创建；
/// 通过 `parking_lot::RwLock` 保护单槽位快照，在即时检索热路径仅短持读锁并克隆 `Arc`。
#[derive(Default)]
pub(crate) struct AgentManualCache {
    /// 最近一次构建的说明书快照与指纹；`None` 表示尚未构建或已被失效清空。
    entry: RwLock<Option<CachedManual>>,
}

impl AgentManualCache {
    /// 清空当前缓存的设置说明书快照（用于替换 `ConfigManager` 或 `I18nManager` 时强制失效）。
    pub(crate) fn clear(&self) {
        *self.entry.write() = None;
    }
}

/// 终态流式事件写入 `AgentHistoryStore` 的持久化结果。
///
/// 由 `AgentService` 后台流式排空任务产出并通过 `AgentTurnEvent` 回传给设置页等消费方，
/// 用于区分「无需落盘 / 写入成功 / 会话已删除 / 写盘失败」。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TerminalPersistOutcome {
    /// 无需写入（非终态事件，或首字前/仅思考空白时取消的空回答）。
    Skipped,
    /// 已成功原子写入历史存储。
    Saved,
    /// 目标会话在流式期间已被删除，未写入且不得复活。
    ConversationDeleted,
    /// 写盘失败，携带错误详情以便 UI 展示错误提示并在当前视图保留未落盘回复。
    Failed(String),
}

/// `AgentService::start_stream_turn` 向调用方推送的流式事件包装。
///
/// 仅在宿主进程内通过通道向设置页或测试消费方传递；终态事件在发往通道前已完成异步落盘。
#[derive(Debug, Clone)]
pub struct AgentTurnEvent {
    /// 底层智能体流式事件（正文增量、过渡语、工具运行或终态事件）。
    pub event: AgentStreamEvent,
    /// 若为终态事件，携带对应的持久化结果；非终态事件固定为 `TerminalPersistOutcome::Skipped`。
    pub persist_outcome: TerminalPersistOutcome,
}

/// 启动一次「问 AI」流式问答回合所需的不可变输入载荷。
///
/// 由设置页收集导航与触发词快照后传入 `AgentService::start_stream_turn`。
pub struct AgentTurnRequest {
    /// 目标会话 id（须已通过 `append_user_message` 持久化本轮用户提问）。
    pub conv_id: String,
    /// 本次用户提问正文。
    pub question: String,
    /// 设置页组件导航目录快照。
    pub navigation: Vec<ComponentNavigation>,
    /// 组件 id → 触发方式文本映射。
    pub triggers: HashMap<String, String>,
    /// 本轮提问前采集的已安装插件只读摘要。
    pub plugins: Vec<AgentPluginSummary>,
    /// 发往模型的多轮历史上下文（已过滤错误消息且不含本次新提问）。
    pub history: Vec<ModelChatMessage>,
}

/// 单次「问 AI」流式回合的控制与事件接收句柄。
///
/// 由 `AgentService::start_stream_turn` 返回；即使调用方提前丢弃该句柄（如窗口关闭），
/// 后台流式任务仍会完整运行至终态并将结果写入 `AgentHistoryStore`。
pub struct AgentTurnHandle {
    /// 取消信号发送端；发送 `true` 可抢占正在进行的模型流或工具执行。
    cancel_tx: watch::Sender<bool>,
    /// 有界流式事件与落盘结果接收端。
    events_rx: mpsc::Receiver<AgentTurnEvent>,
}

impl AgentTurnHandle {
    /// 触发取消当前流式回合（若后台回合已结束则返回 `false`）。
    pub fn cancel(&self) -> bool {
        self.cancel_tx.send(true).is_ok()
    }

    /// 接收下一条带持久化状态的流式事件；后台回合完全结束并关闭通道时返回 `None`。
    pub async fn recv(&mut self) -> Option<AgentTurnEvent> {
        self.events_rx.recv().await
    }

    /// 拆分为 `(取消信号发送端, 事件接收端)`，便于视图状态单独持有取消权并由前台任务泵消费事件。
    pub fn split(self) -> (watch::Sender<bool>, mpsc::Receiver<AgentTurnEvent>) {
        (self.cancel_tx, self.events_rx)
    }
}

/// 问 AI 历史视图只读快照。
///
/// 由 `AgentService::history_snapshot` 从内存历史索引原子读取，仅用于驱动 UI 展示与列表筛选，
/// 持久化权威始终归 `AgentHistoryStore`。
#[derive(Debug, Clone)]
pub struct AssistantHistorySnapshot {
    /// 按当前搜索关键词过滤后的侧栏摘要列表（按置顶与更新时间降序）。
    pub summaries: Vec<AssistantConversationSummary>,
    /// 历史存储中的会话总条数（不受搜索词影响）。
    pub total_count: usize,
    /// 解析后的当前选中会话 id；会话不存在或为空草稿时为 `None`。
    pub active_conversation_id: Option<String>,
    /// 解析后的当前选中会话完整详情；与 `active_conversation_id` 保持一致。
    pub active: Option<AssistantConversation>,
}

/// 从终态流式事件提取的标准化助手消息字段，仅限本文件内落盘与未落盘兜底使用。
struct TerminalMessageParts {
    /// 答复正文或错误详情。
    content: String,
    /// 工具调用轮产生的过渡语列表。
    intermediates: Vec<String>,
    /// 可跳转设置引用列表。
    references: Vec<AgentReference>,
    /// 是否为错误展示消息。
    is_error: bool,
    /// 是否因用户中止生成而保留的部分回答。
    stopped: bool,
}

/// 问 AI 会话服务：统一协调历史读写与流式问答生命周期。
///
/// 由 `AppState::agent_service()` 构造并提供给 GPUI 设置页及测试使用；
/// 所有写盘操作均通过 `crate::runtime::spawn_blocking` 调度到阻塞线程池执行。
#[derive(Clone)]
pub struct AgentService {
    /// 历史会话原子持久化存储。
    store: Arc<AgentHistoryStore>,
    /// 聚合模型服务（按全局 model_id 路由）。
    model_service: Arc<dyn ModelService>,
    /// 配置管理器（读取助手模型配置与说明书 schema）。
    config: Arc<ConfigManager>,
    /// 后端多语言翻译管理器。
    i18n: Arc<I18nManager>,
    /// 核心宿主句柄（供工具打开浏览器或写剪贴板）。
    handle: Arc<PluginHandle>,
    /// 设置说明书进程内共享缓存（按语言码与配置注册表代数失效）。
    manual_cache: Arc<AgentManualCache>,
}

impl AgentService {
    /// 创建 `AgentService` 实例（使用独立的设置说明书缓存）。
    ///
    /// 参数：`store` - 历史存储；`model_service` - 模型服务；`config` - 配置管理器；
    /// `i18n` - 翻译服务；`handle` - 核心宿主句柄。
    pub fn new(
        store: Arc<AgentHistoryStore>,
        model_service: Arc<dyn ModelService>,
        config: Arc<ConfigManager>,
        i18n: Arc<I18nManager>,
        handle: Arc<PluginHandle>,
    ) -> Self {
        Self::with_manual_cache(
            store,
            model_service,
            config,
            i18n,
            handle,
            Arc::new(AgentManualCache::default()),
        )
    }

    /// 使用调用方共享的 `AgentManualCache` 创建 `AgentService`（供 `AppState::agent_service()` 复用缓存）。
    ///
    /// 参数：`store` - 历史存储；`model_service` - 模型服务；`config` - 配置管理器；
    /// `i18n` - 翻译服务；`handle` - 核心宿主句柄；`manual_cache` - 共享说明书缓存容器。
    /// 返回：构造完成的 `AgentService`。
    pub(crate) fn with_manual_cache(
        store: Arc<AgentHistoryStore>,
        model_service: Arc<dyn ModelService>,
        config: Arc<ConfigManager>,
        i18n: Arc<I18nManager>,
        handle: Arc<PluginHandle>,
        manual_cache: Arc<AgentManualCache>,
    ) -> Self {
        Self {
            store,
            model_service,
            config,
            i18n,
            handle,
            manual_cache,
        }
    }

    /// 读取并归一化当前 AI 助手设置（`model_id` 与可选 `reasoning_effort`）。
    ///
    /// 返回：供设置页或「问 AI」内部设置抽屉展示的强类型 `HelpAgentSettings`。
    pub fn configured_settings(&self) -> HelpAgentSettings {
        super::configured_agent_settings(&self.config)
    }

    /// 检查 AI 助手是否已绑定模型池中已启用的可用对话模型。
    ///
    /// 返回：仅当 `help-agent-config.model_id` 非空且模型池中存在对应 `ModelKind::Chat` 模型时返回 `true`。
    pub fn is_model_configured(&self) -> bool {
        super::configured_agent_model_id(&self.config, self.model_service.as_ref()).is_some()
    }

    /// 获取与当前语言码及配置注册表代数一致的缓存设置说明书；若已失效则按需重建并回填缓存。
    /// 返回：共享的不可变 `Arc<SettingsManual>`。
    fn cached_manual(&self) -> Arc<SettingsManual> {
        let language = self.i18n.current_language();
        let registry_generation = self.config.registry_generation();
        if let Some(cached) = self.manual_cache.entry.read().as_ref()
            && cached.language == language
            && cached.registry_generation == registry_generation
        {
            return Arc::clone(&cached.manual);
        }

        let manual = Arc::new(SettingsManual::build(&self.config, &self.i18n));
        *self.manual_cache.entry.write() = Some(CachedManual {
            language,
            registry_generation,
            manual: Arc::clone(&manual),
        });
        manual
    }

    /// 按当前配置与译文执行即时关键词检索，返回可供设置页直接跳转的字段命中列表。
    ///
    /// 复用按 `(语言码, 配置注册表代数)` 缓存的 `Arc<SettingsManual>`，避免每次按键重建全量 schema。
    /// 参数：`query` - 用户在提问框输入的关键词；`limit` - 最大返回条数。
    /// 返回：按匹配相关性降序排列的 `ManualHit` 列表（空白输入返回空列表）。
    pub fn search_manual(&self, query: &str, limit: usize) -> Vec<ManualHit> {
        if query.trim().is_empty() || limit == 0 {
            return Vec::new();
        }
        self.cached_manual().search(query, limit)
    }

    /// 从内存历史状态列出匹配关键词的会话摘要。
    ///
    /// 参数：`query` - 搜索关键词（空串返回全部）。
    /// 返回：按置顶优先、更新时间倒序排列的会话摘要列表。
    pub fn list_summaries(&self, query: &str) -> Vec<AssistantConversationSummary> {
        self.store.list_summaries(query)
    }

    /// 单次持读锁从内存历史状态同时获取过滤后摘要列表及未过滤总数。
    ///
    /// 参数：`query` - 搜索关键词。
    /// 返回：`(过滤后摘要列表, 会话总数)`。
    pub fn list_summaries_with_total(
        &self,
        query: &str,
    ) -> (Vec<AssistantConversationSummary>, usize) {
        self.store.list_summaries_with_total(query)
    }

    /// 按会话 id 读取完整会话详情（纯内存读锁，无磁盘 I/O）。
    ///
    /// 参数：`conv_id` - 会话唯一标识。
    /// 返回：命中时返回会话详情克隆，否则返回 `None`。
    pub fn get_conversation(&self, conv_id: &str) -> Option<AssistantConversation> {
        self.store.get(conv_id)
    }

    /// 构造一次同步到 UI 层的历史视图只读快照。
    ///
    /// 参数：`active_id` - 当前选中的会话 id；`query` - 搜索过滤词；
    /// `select_latest_if_empty` - 未选中任何会话且摘要非空时是否默认定位最新会话。
    /// 返回：包含摘要列表、总数与当前会话详情的 `AssistantHistorySnapshot`。
    pub fn history_snapshot(
        &self,
        active_id: Option<&str>,
        query: &str,
        select_latest_if_empty: bool,
    ) -> AssistantHistorySnapshot {
        let (summaries, total_count) = self.list_summaries_with_total(query);
        let mut resolved_id = active_id.map(str::to_string);
        if select_latest_if_empty
            && resolved_id.is_none()
            && let Some(first) = summaries.first()
        {
            resolved_id = Some(first.id.clone());
        }
        let active = resolved_id.as_deref().and_then(|id| self.store.get(id));
        if active.is_none() {
            resolved_id = None;
        }
        AssistantHistorySnapshot {
            summaries,
            total_count,
            active_conversation_id: resolved_id,
            active,
        }
    }

    /// 为指定会话构造发往模型的多轮上下文消息列表（跳过错误消息，保留已停止消息）。
    ///
    /// 参数：`conv_id` - 会话 id；`max_messages` - 最多保留的消息条数。
    /// 返回：时间正序的 `ModelChatMessage` 列表。
    pub fn build_model_history(&self, conv_id: &str, max_messages: usize) -> Vec<ModelChatMessage> {
        self.store.build_model_history(conv_id, max_messages)
    }

    /// 异步重命名指定会话并在后台线程池原子落盘。
    ///
    /// 参数：`id` - 目标会话 id；`title` - 新标题。
    /// 返回：`Ok(true)` 表示重命名成功，`Ok(false)` 表示会话不存在；标题为空或写盘/任务失败返回 `Err`。
    pub async fn rename_conversation(&self, id: &str, title: &str) -> Result<bool, String> {
        let store = self.store.clone();
        let id = id.to_string();
        let title = title.to_string();
        spawn_blocking(move || store.rename(&id, &title))
            .await
            .map_err(|error| format!("重命名会话后台任务失败: {error}"))?
    }

    /// 异步切换指定会话的置顶状态并原子落盘。
    ///
    /// 参数：`id` - 目标会话 id。
    /// 返回：会话存在时返回切换后的 `Some(pinned)`，不存在返回 `Ok(None)`；写盘或任务失败返回 `Err`。
    pub async fn toggle_pin_conversation(&self, id: &str) -> Result<Option<bool>, String> {
        let store = self.store.clone();
        let id = id.to_string();
        spawn_blocking(move || store.toggle_pin(&id))
            .await
            .map_err(|error| format!("切换会话置顶后台任务失败: {error}"))?
    }

    /// 异步删除指定会话并原子落盘。
    ///
    /// 参数：`id` - 待删除会话 id。
    /// 返回：`Ok(true)` 表示已删除，`Ok(false)` 表示会话不存在；写盘或任务失败返回 `Err`。
    pub async fn delete_conversation(&self, id: &str) -> Result<bool, String> {
        let store = self.store.clone();
        let id = id.to_string();
        spawn_blocking(move || store.delete(&id))
            .await
            .map_err(|error| format!("删除会话后台任务失败: {error}"))?
    }

    /// 异步清空全部历史会话并原子落盘。
    ///
    /// 返回：成功返回 `Ok(())`；写盘或任务失败返回错误信息。
    pub async fn clear_all_conversations(&self) -> Result<(), String> {
        let store = self.store.clone();
        spawn_blocking(move || store.clear_all())
            .await
            .map_err(|error| format!("清空历史会话后台任务失败: {error}"))?
    }

    /// 异步追加一条用户提问消息；若 `conv_id` 为 `None` 或会话已不存在则懒创建新会话并落盘。
    ///
    /// 参数：`conv_id` - 目标会话 id；`content` - 用户提问文本。
    /// 返回：`(更新后的会话快照, 实际会话 id)`；写盘或任务失败返回错误信息。
    pub async fn append_user_message(
        &self,
        conv_id: Option<&str>,
        content: &str,
    ) -> Result<(AssistantConversation, String), String> {
        let store = self.store.clone();
        let conv_id = conv_id.map(str::to_string);
        let content = content.to_string();
        spawn_blocking(move || store.append_user_message(conv_id.as_deref(), &content))
            .await
            .map_err(|error| format!("保存用户提问后台任务失败: {error}"))?
    }

    /// 异步向指定会话追加一条助手消息并原子落盘；若目标会话已不存在则静默返回 `Ok(None)`。
    ///
    /// 参数：`conv_id` - 目标会话 id；`content` - 正文；`intermediates` - 过渡语列表；
    /// `references` - 设置引用列表；`is_error` - 是否为错误消息；`stopped` - 是否为用户取消停止。
    /// 返回：会话存在时返回更新后的快照，已删除返回 `Ok(None)`；写盘或任务失败返回错误信息。
    pub async fn append_assistant_message(
        &self,
        conv_id: &str,
        content: String,
        intermediates: Vec<String>,
        references: Vec<AgentReference>,
        is_error: bool,
        stopped: bool,
    ) -> Result<Option<AssistantConversation>, String> {
        let store = self.store.clone();
        let conv_id = conv_id.to_string();
        spawn_blocking(move || {
            store.append_assistant_message(
                &conv_id,
                content,
                intermediates,
                references,
                is_error,
                stopped,
            )
        })
        .await
        .map_err(|error| format!("保存助手消息后台任务失败: {error}"))?
    }

    /// 启动一次「问 AI」后端流式问答回合，统一驱动流式模型调用、消费取消信号并按策略持久化终态/取消态。
    ///
    /// 后台通过 `crate::runtime::spawn` 运行独立任务，所有终态事件先经 `spawn_blocking`
    /// 原子落盘后再封装为 `AgentTurnEvent` 发往返回句柄；即便外部接收端关闭，后端仍会完成落盘。
    ///
    /// 参数：`req` - 本回合提问载荷（会话 id、提问正文、导航、触发词与上下文历史）。
    /// 返回：用于接收事件与发送取消信号的 `AgentTurnHandle`。
    pub fn start_stream_turn(&self, req: AgentTurnRequest) -> AgentTurnHandle {
        let (cancel_tx, cancel_rx) = watch::channel(false);
        let (agent_tx, mut agent_rx) = mpsc::channel::<AgentStreamEvent>(128);
        let (events_tx, events_rx) = mpsc::channel::<AgentTurnEvent>(AGENT_TURN_EVENT_CAPACITY);

        let store = self.store.clone();
        let model_service = self.model_service.clone();
        let config = self.config.clone();
        let i18n = self.i18n.clone();
        let handle = self.handle.clone();
        let AgentTurnRequest {
            conv_id,
            question,
            navigation,
            triggers,
            plugins,
            history,
        } = req;

        spawn(async move {
            let session_id = conv_id.clone();
            let ask_fut = async move {
                ask_from_config_stream(
                    AskRequest {
                        service: model_service,
                        config,
                        i18n,
                        handle,
                        question: &question,
                        navigation: &navigation,
                        triggers: &triggers,
                        plugins: &plugins,
                        history,
                        session_id: Some(&session_id),
                    },
                    agent_tx,
                    cancel_rx,
                )
                .await;
            };
            let drain_fut = async move {
                while let Some(event) = agent_rx.recv().await {
                    let is_terminal = matches!(
                        event,
                        AgentStreamEvent::Completed(_)
                            | AgentStreamEvent::Cancelled(_)
                            | AgentStreamEvent::Error(_)
                    );
                    let is_delta = matches!(event, AgentStreamEvent::TextDelta(_));
                    let persist_outcome = persist_terminal_event(&store, &conv_id, &event).await;
                    let turn_event = AgentTurnEvent {
                        event,
                        persist_outcome,
                    };
                    if is_terminal {
                        // 终态事件已完成落盘：使用带短超时的有界发送，既确保正常消费方必达，
                        // 又防止被停滞的 UI 接收端永久阻塞后台任务退出。
                        let _ = tokio::time::timeout(
                            TERMINAL_EVENT_SEND_TIMEOUT,
                            events_tx.send(turn_event),
                        )
                        .await;
                    } else if is_delta {
                        if let Err(mpsc::error::TrySendError::Full(_)) =
                            events_tx.try_send(turn_event)
                        {
                            tracing::debug!(conv_id, "问 AI 流式事件通道已满，丢弃冗余增量分片");
                        }
                    } else {
                        let _ = tokio::time::timeout(
                            CONTROL_EVENT_SEND_TIMEOUT,
                            events_tx.send(turn_event),
                        )
                        .await;
                    }
                }
            };
            tokio::join!(ask_fut, drain_fut);
        });

        AgentTurnHandle {
            cancel_tx,
            events_rx,
        }
    }
}

/// 判断用户主动停止生成后产出的部分结果是否需要持久化成一条助手气泡。
///
/// 参数：`answer` - `AgentStreamEvent::Cancelled` 携带的部分回答。
/// 返回：正文非全空白、或存在过渡语、或存在设置引用时返回 `true`；仅含空白或无有效内容时返回 `false`。
pub fn should_persist_cancelled_answer(answer: &AgentAnswer) -> bool {
    !answer.answer.trim().is_empty()
        || !answer.intermediates.is_empty()
        || !answer.references.is_empty()
}

/// 将终态流式事件标准化为待持久化字段；非终态或无需落盘的空取消事件返回 `None`。
fn extract_terminal_message_parts(event: &AgentStreamEvent) -> Option<TerminalMessageParts> {
    match event {
        AgentStreamEvent::Completed(answer) => Some(TerminalMessageParts {
            content: answer.answer.clone(),
            intermediates: answer.intermediates.clone(),
            references: answer.references.clone(),
            is_error: false,
            stopped: false,
        }),
        AgentStreamEvent::Cancelled(answer) => {
            if !should_persist_cancelled_answer(answer) {
                return None;
            }
            Some(TerminalMessageParts {
                content: answer.answer.clone(),
                intermediates: answer.intermediates.clone(),
                references: answer.references.clone(),
                is_error: false,
                stopped: true,
            })
        }
        AgentStreamEvent::Error(message) => Some(TerminalMessageParts {
            content: message.clone(),
            intermediates: Vec::new(),
            references: Vec::new(),
            is_error: true,
            stopped: false,
        }),
        AgentStreamEvent::TextDelta(_)
        | AgentStreamEvent::IntermediateCommitted(_)
        | AgentStreamEvent::ToolRunning { .. }
        | AgentStreamEvent::UiAction(_) => None,
    }
}

/// 在历史存储写盘失败时，根据终态流式事件构造一条仅驻留当前会话内存的助手消息，便于界面临时展示与复制。
///
/// 参数：`conv_id` - 目标会话 id；`event` - 终态流式事件。
/// 返回：应展示的临时内存助手消息；非终态或首字前空取消事件返回 `None`。
pub fn unsaved_message_from_terminal_event(
    conv_id: &str,
    event: &AgentStreamEvent,
) -> Option<AssistantHistoryMessage> {
    let parts = extract_terminal_message_parts(event)?;
    let seq = UNSAVED_MESSAGE_SEQ.fetch_add(1, Ordering::Relaxed);
    let created_at = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis().min(i64::MAX as u128) as i64)
        .unwrap_or(0);
    Some(AssistantHistoryMessage {
        id: format!("unsaved-{conv_id}-{seq}"),
        role: AssistantMessageRole::Assistant,
        content: parts.content,
        intermediates: parts.intermediates,
        references: parts.references,
        created_at,
        is_error: parts.is_error,
        stopped: parts.stopped,
    })
}

/// 按后端终态持久化策略将流式事件异步写入 `AgentHistoryStore`。
///
/// 磁盘原子写入在 `crate::runtime::spawn_blocking` 中执行，避免阻塞 Tokio 异步工作线程。
async fn persist_terminal_event(
    store: &Arc<AgentHistoryStore>,
    conv_id: &str,
    event: &AgentStreamEvent,
) -> TerminalPersistOutcome {
    let Some(parts) = extract_terminal_message_parts(event) else {
        return TerminalPersistOutcome::Skipped;
    };

    let store = store.clone();
    let conv_id_owned = conv_id.to_string();
    let write_res = spawn_blocking(move || {
        store.append_assistant_message(
            &conv_id_owned,
            parts.content,
            parts.intermediates,
            parts.references,
            parts.is_error,
            parts.stopped,
        )
    })
    .await;

    match write_res {
        Ok(Ok(Some(_))) => TerminalPersistOutcome::Saved,
        Ok(Ok(None)) => TerminalPersistOutcome::ConversationDeleted,
        Ok(Err(error)) => {
            tracing::warn!(conv_id, "持久化问 AI 流式结果失败: {error}");
            TerminalPersistOutcome::Failed(error)
        }
        Err(join_error) => {
            let msg = format!("持久化问 AI 流式结果任务失败: {join_error}");
            tracing::warn!(conv_id, "{msg}");
            TerminalPersistOutcome::Failed(msg)
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::sync::Arc;

    use async_trait::async_trait;
    use hare_plugin_api::config::{
        ComponentCore, ComponentType, ConfigError, Configurable, SettingDefinition,
    };
    use hare_plugin_api::services::model::ModelStreamChunk;
    use serde_json::{Value, json};
    use tokio::sync::Notify;

    use super::{
        AgentService, AgentTurnRequest, TerminalPersistOutcome, persist_terminal_event,
        should_persist_cancelled_answer,
    };
    use crate::core::agent::tests::{MockAgentModelService, MockRoundBehavior, test_agent_env};
    use crate::core::agent::{
        AgentAnswer, AgentHistoryStore, AgentReference, AgentStreamEvent, AssistantMessageRole,
        HELP_AGENT_CONFIG_ID, HelpAgentSettings,
    };
    use crate::core::config::setting_builders::SchemaBuilder;

    /// 测试用助手模型配置组件桩，固定提供 `"mock/model"`，仅限本文件测试使用。
    struct MockHelpAgentConfig {
        /// 组件基础元数据。
        core: ComponentCore,
    }

    #[async_trait]
    impl Configurable for MockHelpAgentConfig {
        fn core(&self) -> &ComponentCore {
            &self.core
        }

        fn setting_schema(&self) -> Vec<SettingDefinition> {
            vec![
                SchemaBuilder::select("model_id", "Model", "")
                    .default("")
                    .build(),
            ]
        }

        fn get_settings(&self) -> Value {
            json!({ "model_id": "mock/model" })
        }

        async fn apply_settings(&self, _settings: Value) -> Result<(), ConfigError> {
            Ok(())
        }
    }

    #[tokio::test]
    async fn agent_service_cancellation_persists_only_nonempty_answer() {
        let (dir, config, i18n, handle) = test_agent_env().await;
        config
            .register(Arc::new(MockHelpAgentConfig {
                core: ComponentCore::new(
                    HELP_AGENT_CONFIG_ID.to_string(),
                    "Help Agent".to_string(),
                    String::new(),
                    ComponentType::Core,
                    1,
                ),
            }))
            .await
            .unwrap();

        let history_path = dir.path().join("assistant_history.json");
        let store = Arc::new(AgentHistoryStore::open(history_path.clone()));

        // Case 1: 仅流式输出空白/思考等待期间触发取消 -> 不落盘助手消息，持久化结果为 Skipped
        let notify_ws = Arc::new(Notify::new());
        let model_ws = Arc::new(MockAgentModelService::new(
            true,
            vec![MockRoundBehavior::Stream {
                chunks: vec![
                    ModelStreamChunk::Delta("   \n\t ".to_string()),
                    ModelStreamChunk::Done {
                        finish_reason: Some("stop".to_string()),
                    },
                ],
                pause_after_first_delta: Some(notify_ws.clone()),
            }],
        ));
        let service_ws = AgentService::new(
            store.clone(),
            model_ws,
            config.clone(),
            i18n.clone(),
            handle.clone(),
        );
        let (_, conv_ws) = service_ws
            .append_user_message(None, "空白思考时取消")
            .await
            .expect("追加用户消息应成功");

        let mut turn_ws = service_ws.start_stream_turn(AgentTurnRequest {
            conv_id: conv_ws.clone(),
            question: "空白思考时取消".to_string(),
            navigation: Vec::new(),
            triggers: HashMap::new(),
            plugins: Vec::new(),
            history: Vec::new(),
        });

        let first_ws = turn_ws.recv().await.expect("应收到空白流分片");
        assert!(matches!(first_ws.event, AgentStreamEvent::TextDelta(_)));
        assert!(turn_ws.cancel());

        let mut terminal_ws = None;
        while let Some(ev) = turn_ws.recv().await {
            if matches!(ev.event, AgentStreamEvent::Cancelled(_)) {
                terminal_ws = Some(ev);
            }
        }
        let terminal_ws = terminal_ws.expect("应产出 Cancelled 事件");
        assert_eq!(terminal_ws.persist_outcome, TerminalPersistOutcome::Skipped);
        let conv_after_ws = AgentHistoryStore::open(history_path.clone())
            .get(&conv_ws)
            .expect("用户提问会话应存在");
        assert_eq!(
            conv_after_ws.messages.len(),
            1,
            "仅含空白/思考等待时取消不得追加助手消息"
        );

        // Case 2: 已有正文输出后触发取消 -> 后端异步持久化带 stopped 标记的助手消息并返回 Saved
        let notify_text = Arc::new(Notify::new());
        let model_text = Arc::new(MockAgentModelService::new(
            true,
            vec![MockRoundBehavior::Stream {
                chunks: vec![
                    ModelStreamChunk::Delta("可以先打开外观设置，\n".to_string()),
                    ModelStreamChunk::Done {
                        finish_reason: Some("stop".to_string()),
                    },
                ],
                pause_after_first_delta: Some(notify_text.clone()),
            }],
        ));
        let service_text = AgentService::new(store.clone(), model_text, config, i18n, handle);
        let (_, conv_text) = service_text
            .append_user_message(None, "怎么改主题")
            .await
            .expect("追加用户消息应成功");

        let mut turn_text = service_text.start_stream_turn(AgentTurnRequest {
            conv_id: conv_text.clone(),
            question: "怎么改主题".to_string(),
            navigation: Vec::new(),
            triggers: HashMap::new(),
            plugins: Vec::new(),
            history: Vec::new(),
        });

        let first_text = turn_text.recv().await.expect("应收到正文分片");
        assert!(matches!(
            first_text.event,
            AgentStreamEvent::TextDelta(ref s) if s == "可以先打开外观设置，\n"
        ));
        assert!(turn_text.cancel());

        let mut terminal_text = None;
        while let Some(ev) = turn_text.recv().await {
            if matches!(ev.event, AgentStreamEvent::Cancelled(_)) {
                terminal_text = Some(ev);
            }
        }
        let terminal_text = terminal_text.expect("应产出 Cancelled 事件");
        assert_eq!(terminal_text.persist_outcome, TerminalPersistOutcome::Saved);

        let conv_after_text = AgentHistoryStore::open(history_path)
            .get(&conv_text)
            .expect("会话应存在");
        assert_eq!(conv_after_text.messages.len(), 2);
        let saved_reply = &conv_after_text.messages[1];
        assert_eq!(saved_reply.role, AssistantMessageRole::Assistant);
        assert_eq!(saved_reply.content, "可以先打开外观设置，");
        assert!(saved_reply.stopped);
        assert!(!saved_reply.is_error);
    }

    #[test]
    fn should_persist_cancelled_answer_handles_empty_text_intermediates_and_refs() {
        let empty = AgentAnswer {
            answer: "   ".into(),
            intermediates: vec![],
            references: vec![],
        };
        assert!(!should_persist_cancelled_answer(&empty));

        let partial = AgentAnswer {
            answer: "部分正文".into(),
            intermediates: vec![],
            references: vec![],
        };
        assert!(should_persist_cancelled_answer(&partial));

        let only_inter = AgentAnswer {
            answer: "".into(),
            intermediates: vec!["先查设置".into()],
            references: vec![],
        };
        assert!(should_persist_cancelled_answer(&only_inter));

        let only_ref = AgentAnswer {
            answer: "\n\t".into(),
            intermediates: vec![],
            references: vec![AgentReference {
                component_id: "appearance-config".into(),
                component_name: "外观".into(),
                field_key: "subtitle".into(),
                field_label: "副标题".into(),
            }],
        };
        assert!(should_persist_cancelled_answer(&only_ref));
    }

    #[tokio::test]
    async fn persist_terminal_event_blocks_deleted_resurrection_and_surfaces_write_errors() {
        let dir = tempfile::tempdir().expect("创建临时目录失败");
        let history_path = dir.path().join("assistant_history.json");
        let store = Arc::new(AgentHistoryStore::open(history_path.clone()));

        let (_, conv_id) = store
            .append_user_message(None, "问题 A")
            .expect("追加用户消息失败");
        assert!(store.delete(&conv_id).expect("删除失败"));

        let late_event = AgentStreamEvent::Completed(AgentAnswer {
            answer: "迟到终稿".into(),
            intermediates: vec![],
            references: vec![],
        });
        let outcome_deleted = persist_terminal_event(&store, &conv_id, &late_event).await;
        assert_eq!(outcome_deleted, TerminalPersistOutcome::ConversationDeleted);
        assert!(store.get(&conv_id).is_none());

        // 验证写盘路径被目录阻断时返回 TerminalPersistOutcome::Failed
        let (_, conv_err) = store
            .append_user_message(None, "问题 B")
            .expect("追加用户消息失败");
        std::fs::remove_file(&history_path).unwrap();
        std::fs::create_dir_all(history_path.join("blocker")).unwrap();

        let outcome_err = persist_terminal_event(&store, &conv_err, &late_event).await;
        match outcome_err {
            TerminalPersistOutcome::Failed(msg) => assert!(!msg.trim().is_empty()),
            other => panic!("预期 TerminalPersistOutcome::Failed，实际: {other:?}"),
        }
    }

    #[tokio::test]
    async fn agent_service_async_history_crud_updates_snapshots_via_spawn_blocking() {
        let (dir, config, i18n, handle) = test_agent_env().await;
        let history_path = dir.path().join("assistant_history.json");
        let store = Arc::new(AgentHistoryStore::open(history_path));
        let model = Arc::new(MockAgentModelService::new(false, Vec::new()));
        let service = AgentService::new(store, model, config, i18n, handle);

        assert!(!service.is_model_configured());

        let (_, id1) = service
            .append_user_message(None, "第一问")
            .await
            .expect("追加第一问失败");
        service
            .append_assistant_message(&id1, "第一答".into(), vec![], vec![], false, false)
            .await
            .expect("追加第一答失败")
            .expect("会话应存在");
        assert!(
            service
                .rename_conversation(&id1, "自定义会话")
                .await
                .unwrap()
        );
        assert_eq!(
            service.toggle_pin_conversation(&id1).await.unwrap(),
            Some(true)
        );

        let (_, id2) = service
            .append_user_message(None, "第二问")
            .await
            .expect("追加第二问失败");

        let snap = service.history_snapshot(None, "", true);
        assert_eq!(snap.total_count, 2);
        assert_eq!(snap.summaries[0].id, id1, "置顶会话应排在最前");
        assert_eq!(snap.summaries[0].title, "自定义会话");
        assert_eq!(snap.active_conversation_id.as_deref(), Some(id1.as_str()));
        assert_eq!(service.build_model_history(&id1, 10).len(), 2);

        assert!(service.delete_conversation(&id1).await.unwrap());
        let snap_after_del = service.history_snapshot(Some(&id1), "", false);
        assert_eq!(snap_after_del.total_count, 1);
        assert!(snap_after_del.active.is_none());
        assert!(snap_after_del.active_conversation_id.is_none());

        service.clear_all_conversations().await.unwrap();
        let snap_after_clear = service.history_snapshot(None, "", true);
        assert_eq!(snap_after_clear.total_count, 0);
        assert!(snap_after_clear.summaries.is_empty());
        let _ = id2;
    }

    #[tokio::test]
    async fn agent_service_persists_completed_reply_even_when_turn_handle_dropped() {
        let (dir, config, i18n, handle) = test_agent_env().await;
        config
            .register(Arc::new(MockHelpAgentConfig {
                core: ComponentCore::new(
                    HELP_AGENT_CONFIG_ID.to_string(),
                    "Help Agent".to_string(),
                    String::new(),
                    ComponentType::Core,
                    1,
                ),
            }))
            .await
            .unwrap();

        let history_path = dir.path().join("assistant_history.json");
        let store = Arc::new(AgentHistoryStore::open(history_path.clone()));
        let model = Arc::new(MockAgentModelService::new(
            true,
            vec![MockRoundBehavior::Stream {
                chunks: vec![
                    ModelStreamChunk::Delta("后台完成落盘".to_string()),
                    ModelStreamChunk::Done {
                        finish_reason: Some("stop".to_string()),
                    },
                ],
                pause_after_first_delta: None,
            }],
        ));
        let service = AgentService::new(store.clone(), model, config, i18n, handle);
        let (_, conv_id) = service.append_user_message(None, "关窗测试").await.unwrap();

        let turn = service.start_stream_turn(AgentTurnRequest {
            conv_id: conv_id.clone(),
            question: "关窗测试".to_string(),
            navigation: Vec::new(),
            triggers: HashMap::new(),
            plugins: Vec::new(),
            history: Vec::new(),
        });
        // 模拟设置窗关闭，立即释放 UI 接收与取消句柄，后端仍应完成问答并写入历史。
        drop(turn);

        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(3);
        loop {
            if let Some(conv) = AgentHistoryStore::open(history_path.clone()).get(&conv_id)
                && conv.messages.len() == 2
            {
                assert_eq!(conv.messages[1].content, "后台完成落盘");
                assert!(!conv.messages[1].stopped);
                assert!(!conv.messages[1].is_error);
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "释放 AgentTurnHandle 后后端应在超时前持久化完整答复"
            );
            tokio::time::sleep(std::time::Duration::from_millis(15)).await;
        }
    }

    /// 验证 `AgentService::is_model_configured()` 与 `configured_settings()` 仅在显式绑定且模型池可用时返回 `true`。
    #[tokio::test]
    async fn is_model_configured_requires_explicit_enabled_chat_model() {
        use crate::builtin_plugin::config::help_agent_config::HelpAgentConfigComponent;
        use hare_plugin_api::services::model::{ChatCapability, ModelInfo, ModelKind};

        let (dir, config, i18n, handle) = test_agent_env().await;
        let store = Arc::new(AgentHistoryStore::open(
            dir.path().join("assistant_history.json"),
        ));
        config
            .register(Arc::new(HelpAgentConfigComponent::new()))
            .await
            .unwrap();

        let model = Arc::new(
            MockAgentModelService::new(false, Vec::new()).with_catalog(vec![ModelInfo {
                model_id: "deepseek/deepseek-chat".to_string(),
                name: "deepseek-chat".to_string(),
                kind: ModelKind::Chat {
                    context_window: None,
                    max_output: None,
                    supports_stream: true,
                    capabilities: vec![ChatCapability::Tools],
                },
                provider: "deepseek".to_string(),
                provider_name: "DeepSeek".to_string(),
            }]),
        );
        let service = AgentService::new(store, model.clone(), config.clone(), i18n, handle);

        // 1. 助手 model_id 为空 -> 不再回退全局默认，返回 false
        assert!(
            !service.is_model_configured(),
            "未选择助手模型时 is_model_configured() 应返回 false"
        );
        assert_eq!(service.configured_settings(), HelpAgentSettings::default());

        // 2. 显式绑定已启用模型与思考深度 -> true 且 configured_settings() 准确返回
        config
            .apply_settings(
                HELP_AGENT_CONFIG_ID,
                json!({
                    "model_id": "deepseek/deepseek-chat",
                    "reasoning_effort": "low"
                }),
            )
            .await
            .unwrap();
        assert!(service.is_model_configured());
        assert_eq!(
            service.configured_settings(),
            HelpAgentSettings {
                model_id: "deepseek/deepseek-chat".to_string(),
                reasoning_effort: Some("low".to_string()),
            }
        );

        // 3. 所选模型在模型池中被停用/删除 -> false
        model.set_models(Vec::new());
        assert!(
            !service.is_model_configured(),
            "已绑定模型从模型池移除后 is_model_configured() 应返回 false"
        );
    }

    /// 验证 `AgentService::start_stream_turn` 将持久化会话 `conv_id` 透传为每轮流式与非流式降级请求的 `session_id`。
    #[tokio::test]
    async fn agent_service_propagates_conv_id_as_model_session_id_across_rounds_and_fallback() {
        use hare_plugin_api::services::model::{ModelChatResponse, ModelToolCall};

        let (dir, config, i18n, handle) = test_agent_env().await;
        config
            .register(Arc::new(MockHelpAgentConfig {
                core: ComponentCore::new(
                    HELP_AGENT_CONFIG_ID.to_string(),
                    "Help Agent".to_string(),
                    String::new(),
                    ComponentType::Core,
                    1,
                ),
            }))
            .await
            .unwrap();

        let store = Arc::new(AgentHistoryStore::open(
            dir.path().join("assistant_history.json"),
        ));
        let model = Arc::new(MockAgentModelService::new(
            true,
            vec![
                // 第 1 轮：流式触发一次工具调用
                MockRoundBehavior::Stream {
                    chunks: vec![
                        ModelStreamChunk::ToolCalls(vec![ModelToolCall {
                            id: "call_sid".to_string(),
                            name: "read_wiki".to_string(),
                            arguments: r#"{"id":"Home"}"#.to_string(),
                        }]),
                        ModelStreamChunk::Done {
                            finish_reason: Some("tool_calls".to_string()),
                        },
                    ],
                    pause_after_first_delta: None,
                },
                // 第 2 轮：流式返回 NotSupported，自动降级为非流式 chat() 收尾
                MockRoundBehavior::StreamUnsupportedThenChat(ModelChatResponse {
                    model_id: "mock/model".to_string(),
                    content: "已收到会话上下文。".to_string(),
                    finish_reason: Some("stop".to_string()),
                    usage: None,
                    tool_calls: Vec::new(),
                    thinking_blocks: Vec::new(),
                }),
            ],
        ));
        let service = AgentService::new(store, model.clone(), config, i18n, handle);
        let (_, conv_id) = service.append_user_message(None, "检查会话").await.unwrap();

        let mut turn = service.start_stream_turn(AgentTurnRequest {
            conv_id: conv_id.clone(),
            question: "检查会话".to_string(),
            navigation: Vec::new(),
            triggers: HashMap::new(),
            plugins: Vec::new(),
            history: Vec::new(),
        });
        while turn.recv().await.is_some() {}

        let captured = model.captured_requests();
        assert_eq!(captured.len(), 3, "应录制 2 次 stream_chat + 1 次降级 chat");
        for (idx, req) in captured.iter().enumerate() {
            assert_eq!(
                req.session_id.as_deref(),
                Some(conv_id.as_str()),
                "第 {idx} 次模型请求应透传 conv_id 作为 session_id"
            );
        }
    }

    /// 回归测试 [H-25]：`AgentService` 缓存 `Arc<SettingsManual>`，并在语言或组件注册表变化时自动重建。
    #[tokio::test]
    async fn agent_service_caches_manual_and_invalidates_on_language_or_registry_change() {
        let (dir, config, i18n, handle) = test_agent_env().await;
        let store = Arc::new(AgentHistoryStore::open(
            dir.path().join("assistant_history.json"),
        ));
        let model = Arc::new(MockAgentModelService::new(false, Vec::new()));
        let service = AgentService::new(store, model, config.clone(), i18n.clone(), handle);

        let first = service.cached_manual();
        let second = service.cached_manual();
        assert!(
            Arc::ptr_eq(&first, &second),
            "相同语言与组件注册表代数应直接复用缓存的 Arc<SettingsManual>"
        );

        let current_lang = i18n.current_language();
        let next_lang = if current_lang == "en" {
            "zh-Hans"
        } else {
            "en"
        };
        i18n.set_language(next_lang);
        let after_lang = service.cached_manual();
        assert!(
            !Arc::ptr_eq(&first, &after_lang),
            "界面语言切换后必须重建设置说明书缓存"
        );

        config
            .register(Arc::new(MockHelpAgentConfig {
                core: ComponentCore::new(
                    HELP_AGENT_CONFIG_ID.to_string(),
                    "Help Agent".to_string(),
                    String::new(),
                    ComponentType::Core,
                    1,
                ),
            }))
            .await
            .unwrap();
        let after_register = service.cached_manual();
        assert!(
            !Arc::ptr_eq(&after_lang, &after_register),
            "组件注册表变更后必须重建设置说明书缓存"
        );
        assert!(!service.search_manual("model_id", 5).is_empty());
    }

    /// 回归测试 [L-01]：消费端背压不读取超过通道容量（256）的增量分片时，后台不阻塞且终态仍可靠落盘。
    #[tokio::test]
    async fn bounded_turn_channel_handles_backpressure_and_persists_terminal_answer() {
        let (dir, config, i18n, handle) = test_agent_env().await;
        config
            .register(Arc::new(MockHelpAgentConfig {
                core: ComponentCore::new(
                    HELP_AGENT_CONFIG_ID.to_string(),
                    "Help Agent".to_string(),
                    String::new(),
                    ComponentType::Core,
                    1,
                ),
            }))
            .await
            .unwrap();

        let history_path = dir.path().join("assistant_history.json");
        let store = Arc::new(AgentHistoryStore::open(history_path.clone()));
        let mut chunks: Vec<ModelStreamChunk> = (0..400)
            .map(|_| ModelStreamChunk::Delta("a".to_string()))
            .collect();
        chunks.push(ModelStreamChunk::Done {
            finish_reason: Some("stop".to_string()),
        });
        let model = Arc::new(MockAgentModelService::new(
            true,
            vec![MockRoundBehavior::Stream {
                chunks,
                pause_after_first_delta: None,
            }],
        ));
        let service = AgentService::new(store, model, config, i18n, handle);
        let (_, conv_id) = service.append_user_message(None, "背压测试").await.unwrap();

        // 故意持有 handle 但暂不消费，制造超过 256 的背压
        let mut turn = service.start_stream_turn(AgentTurnRequest {
            conv_id: conv_id.clone(),
            question: "背压测试".to_string(),
            navigation: Vec::new(),
            triggers: HashMap::new(),
            plugins: Vec::new(),
            history: Vec::new(),
        });

        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(3);
        loop {
            if let Some(conv) = AgentHistoryStore::open(history_path.clone()).get(&conv_id)
                && conv.messages.len() == 2
            {
                assert_eq!(conv.messages[1].content.len(), 400);
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "即使前端未消费有界通道，后端仍应及时完成落盘"
            );
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }

        // 消费端恢复读取后仍能收到终态 Completed 事件
        let mut saw_completed = false;
        while let Some(ev) = turn.recv().await {
            if matches!(ev.event, AgentStreamEvent::Completed(_)) {
                saw_completed = true;
            }
        }
        assert!(saw_completed, "有界通道在背压释放后应送达终态事件");
    }
}
