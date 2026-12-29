//! RemoteComponent — 远程插件组件的统一承载结构。
//!
//! 一个逻辑组件对应一个 `RemoteComponent` 实例，同时实现 `Configurable`、
//! `DataSource`、`ActionExecutor`、`Plugin` 四个 trait，消除原先多 adapter
//! 之间对 `RemoteConfigurableAdapter` 的机械委托。

use async_trait::async_trait;
use hare_plugin_api::config::{
    CommitPolicy, ComponentCore, ComponentType, ConfigActionDef, ConfigError, Configurable,
    SettingDefinition,
};
use hare_plugin_api::{
    ActionExecutor, CachedCandidateData, CandidateId, CandidateIndex, CandidateIndexEntry,
    CandidateMatchOutcome, CandidateMatchRequest, DataSource, ExecutionContext, ExecutionError,
    KeywordInjector, KeywordInputSource, KeywordOptimizer, PanelInteraction, Plugin, PluginContext,
    PluginError, PluginHandle, PluginMetadata, Query, QueryResponse, ResultAction, ScoreBooster,
    ScoreDetail, ScoreDetailKind, ScoredCandidate, SearchCandidate, SearchEngine, TargetType,
    keyword_trigger_match,
};
use parking_lot::RwLock;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::borrow::Cow;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use crate::circuit_breaker::TriggerCircuitBreaker;
use crate::client::JsonRpcClient;
use hare_plugin_protocol::messages::*;
use hare_plugin_protocol::methods::plugin as plugin_methods;
use hare_plugin_protocol::{ProtocolError, codes};

/// `plugin/match_query` 的 RPC 兜底超时（严格大于 `SessionDispatcher::CUSTOM_MATCH_TIMEOUT` = 100ms）。
///
/// 使用范围：仅 `RemoteComponent::match_query`。故意大于外层 100ms 路由超时，使外层计时器
/// 确定性胜出、向 `TriggerCircuitBreaker` 记录超时，并经 `call_cancellable` 发送 `$/cancelRequest`；
/// 仅在直接调用 `RemoteComponent::match_query`（无外层限时）时作为兜底保护。
const MATCH_QUERY_TIMEOUT: Duration = Duration::from_millis(150);

/// `plugin/match_candidate` 的 RPC 兜底超时（严格大于 `trigger_matcher::TRIGGER_REFINE_DEADLINE` = 40ms）。
///
/// 使用范围：仅 `RemoteComponent::match_candidate`。故意大于外层 40ms 精判截止时间，
/// 避免内层先返回 `Ok(Unavailable)` 掩盖外层超时导致 `TriggerCircuitBreaker` 永不触发；
/// 外层超时 drop 时由 `call_cancellable` 立即向插件发送 `$/cancelRequest`。
const MATCH_CANDIDATE_TIMEOUT: Duration = Duration::from_millis(80);

/// `plugin/sync_candidates` 每次分片发送的最大索引条目数（确保单帧远低于 16 MiB 上限）。
pub const SYNC_CANDIDATES_CHUNK_SIZE: usize = 2_000;

/// 单个 `plugin/sync_candidates` 分片 RPC 的超时时长。
const SYNC_CANDIDATES_TIMEOUT: Duration = Duration::from_secs(10);

/// 远端 `SearchEngine::calculate_scores` 与 `ScoreBooster::boost` 热路径默认超时时长。
const SEARCH_RPC_TIMEOUT: Duration = Duration::from_secs(5);

/// 远端 `ScoreBooster::record` 确认记录默认超时时长。
const BOOSTER_RECORD_TIMEOUT: Duration = Duration::from_secs(2);

/// `KeywordOptimizer::optimize_batch` 与 `KeywordInjector::inject_keywords_batch` 的单批 RPC 条数上限。
pub const KEYWORD_BATCH_CHUNK_SIZE: usize = 256;

/// `KeywordInjector::inject_keywords_batch` 的单批序列化字节预算（8 MiB，远低于 16 MiB `MAX_FRAME_SIZE`）。
const KEYWORD_INJECT_BATCH_MAX_BYTES: usize = 8 * 1024 * 1024;

/// 单批关键词优化 / 注入 RPC 超时时长。
const KEYWORD_BATCH_TIMEOUT: Duration = Duration::from_secs(10);

/// `plugin/sync_candidates` 借用版出站参数，避免分片推送时深度克隆候选索引切片。
///
/// 使用范围：仅限 `RemoteComponent::send_sync_candidates_locked` 序列化出站，字段名与 `SyncCandidatesParams` 严格一致。
#[derive(Serialize)]
struct SyncCandidatesParamsRef<'a> {
    /// 候选索引版本号（全局单调递增序列，与 `CandidateIndex.version` 对齐）。
    #[serde(rename = "version")]
    version: u64,
    /// 当前分片从 0 开始的序号。
    #[serde(rename = "chunkIndex")]
    chunk_index: u32,
    /// 本次同步的总分片数（至少为 1）。
    #[serde(rename = "totalChunks")]
    total_chunks: u32,
    /// 本分片携带的轻量化候选索引条目切片。
    #[serde(rename = "entries")]
    entries: &'a [CandidateIndexEntry],
}

/// `plugin/booster_boost` 借用版出站参数，消除热路径增强时的双重 `Vec<ScoredCandidate>` 深拷贝。
///
/// 使用范围：仅限 `RemoteComponent::boost` 序列化出站，字段名与 `BoosterBoostParams` 严格一致。
#[derive(Serialize)]
struct BoosterBoostParamsRef<'a> {
    /// 目标 `ScoreBooster` 组件 ID。
    #[serde(rename = "componentId")]
    component_id: &'a str,
    /// 宿主当前 `CandidateIndex` 版本号。
    #[serde(rename = "cacheVersion")]
    cache_version: u64,
    /// 引擎计算出的当前分数切片。
    #[serde(rename = "scored")]
    scored: &'a [ScoredCandidate],
    /// 用户查询词。
    #[serde(rename = "query")]
    query: &'a str,
}

/// `plugin/keyword_optimize_batch` 借用版出站参数，避免分片拷贝关键词字符串列表。
///
/// 使用范围：仅限 `RemoteComponent::optimize_batch` 序列化出站，字段名与 `KeywordOptimizeBatchParams` 严格一致。
#[derive(Serialize)]
struct KeywordOptimizeBatchParamsRef<'a> {
    /// 目标 `KeywordOptimizer` 组件 ID。
    #[serde(rename = "componentId")]
    component_id: &'a str,
    /// 待批量优化的关键词切片。
    #[serde(rename = "keywords")]
    keywords: &'a [String],
}

/// `plugin/keyword_inject_batch` 借用版出站参数，避免分片深拷贝完整候选项（含大图标字节）。
///
/// 使用范围：仅限 `RemoteComponent::inject_keywords_batch` 序列化出站，字段名与 `KeywordInjectBatchParams` 严格一致。
#[derive(Serialize)]
struct KeywordInjectBatchParamsRef<'a> {
    /// 目标 `KeywordInjector` 组件 ID。
    #[serde(rename = "componentId")]
    component_id: &'a str,
    /// 待注入关键词的候选项切片。
    #[serde(rename = "candidates")]
    candidates: &'a [SearchCandidate],
}

/// 仅统计字节长度的零分配写入器，用于高效测量候选项 JSON 序列化字节预算。
///
/// 使用范围：仅限本文件内 `serialized_json_len`。
struct ByteCountWriter(usize);

impl std::io::Write for ByteCountWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0 = self.0.saturating_add(buf.len());
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// 零堆分配计算任意可序列化值的紧凑 JSON 字节长度。
///
/// 参数：`value` - 待测量的可序列化引用。
/// 返回：紧凑 JSON 字节数；序列化失败时返回 `usize::MAX`。
fn serialized_json_len<T: Serialize + ?Sized>(value: &T) -> usize {
    let mut counter = ByteCountWriter(0);
    match serde_json::to_writer(&mut counter, value) {
        Ok(()) => counter.0,
        Err(_) => usize::MAX,
    }
}

/// `inject_keywords_batch` 分片计划项：表示一个可安全发送的连续切片或单个超限需跳过的候选项。
///
/// 使用范围：仅限本文件内 `plan_inject_batches` 与 `RemoteComponent::inject_keywords_batch`。
#[derive(Debug, PartialEq, Eq)]
enum InjectBatchStep {
    /// 连续候选项切片区间（条数 `<= max_items` 且序列化体积 `<= max_bytes`）。
    Send(std::ops::Range<usize>),
    /// 单个候选项自身序列化体积即超过预算，跳过发送以保护跨进程传输管道。
    SkipOversized {
        /// 超限候选项在输入切片中的位置下标。
        index: usize,
        /// 该候选项序列化后的 JSON 字节数。
        bytes: usize,
    },
}

/// 按条数上限与序列化字节预算拆分候选项批量注入分片计划（保序、零克隆）。
///
/// 参数：`candidates` - 输入候选项切片；`max_items` - 单批最大条数；`max_bytes` - 单批最大序列化字节数。
/// 返回：覆盖全部输入下标的有序分片计划序列。
fn plan_inject_batches(
    candidates: &[SearchCandidate],
    max_items: usize,
    max_bytes: usize,
) -> Vec<InjectBatchStep> {
    let max_items = max_items.max(1);
    let mut steps = Vec::new();
    let mut batch_start: Option<usize> = None;
    let mut batch_bytes: usize = 0;

    for (idx, candidate) in candidates.iter().enumerate() {
        // 额外计入 1 字节 JSON 数组逗号分隔符开销
        let item_bytes = serialized_json_len(candidate).saturating_add(1);
        if item_bytes > max_bytes {
            if let Some(start) = batch_start.take() {
                steps.push(InjectBatchStep::Send(start..idx));
                batch_bytes = 0;
            }
            steps.push(InjectBatchStep::SkipOversized {
                index: idx,
                bytes: item_bytes,
            });
            continue;
        }

        if let Some(start) = batch_start {
            let current_count = idx - start;
            if current_count >= max_items || batch_bytes.saturating_add(item_bytes) > max_bytes {
                steps.push(InjectBatchStep::Send(start..idx));
                batch_start = Some(idx);
                batch_bytes = item_bytes;
            } else {
                batch_bytes = batch_bytes.saturating_add(item_bytes);
            }
        } else {
            batch_start = Some(idx);
            batch_bytes = item_bytes;
        }
    }

    if let Some(start) = batch_start {
        steps.push(InjectBatchStep::Send(start..candidates.len()));
    }
    steps
}

/// 远端 `calculate_scores` / `booster_boost` 响应条目的宽容反序列化投影。
///
/// `serde_json` 会将插件产出的 `f64::NAN` / `f64::INFINITY` 序列化为 JSON `null`；
/// 用 `Option<f64>` 接收可防止单条异常分数导致整批响应解析失败，随后由 `filter_finite_scores` 剔除。
/// 仅限本文件 (`remote_component.rs`) 内使用。
#[derive(Deserialize)]
struct WireScoredCandidate {
    /// 候选项唯一标识符。
    #[serde(rename = "candidateId")]
    candidate_id: CandidateId,
    /// 候选项分数；JSON `null` 表示插件产出 `NaN` / 无穷大，将被安全过滤。
    #[serde(rename = "score")]
    score: Option<f64>,
    /// 分数明细列表（缺省为空数组）。
    #[serde(rename = "detailedScore", default)]
    detailed_score: Vec<WireScoreDetail>,
}

/// 远端分数明细的宽容反序列化投影。
///
/// 仅限本文件 (`remote_component.rs`) 内使用。
#[derive(Deserialize)]
struct WireScoreDetail {
    /// 明细基础分；JSON `null` 表示非有限数值。
    #[serde(rename = "score")]
    score: Option<f64>,
    /// 明细权重；JSON `null` 表示非有限数值。
    #[serde(rename = "weight")]
    weight: Option<f64>,
    /// 明细描述文案。
    #[serde(rename = "description")]
    description: String,
    /// 分数计入方式（缺省按 `Add` 处理）。
    #[serde(rename = "kind", default)]
    kind: ScoreDetailKind,
}

/// 过滤远端返回的非有限（`NaN` / `INFINITY` / JSON `null`）分数条目。
///
/// 参数：`component_id` - 组件 ID（仅用于告警日志）；`raw` - 远端返回的原始分数条目列表。
/// 返回：仅包含有限分数的 `ScoredCandidate` 列表，防止 `f64::total_cmp` 将 `NaN` 排至首位。
fn filter_finite_scores(component_id: &str, raw: Vec<WireScoredCandidate>) -> Vec<ScoredCandidate> {
    let mut filtered_count = 0usize;
    let mut out = Vec::with_capacity(raw.len());
    for entry in raw {
        let Some(score) = entry.score.filter(|s| s.is_finite()) else {
            filtered_count += 1;
            continue;
        };
        let detailed_score = entry
            .detailed_score
            .into_iter()
            .filter_map(|detail| {
                let d_score = detail.score.filter(|s| s.is_finite())?;
                let d_weight = detail.weight.filter(|w| w.is_finite())?;
                Some(ScoreDetail {
                    score: d_score,
                    weight: d_weight,
                    description: Cow::Owned(detail.description),
                    kind: detail.kind,
                })
            })
            .collect();
        out.push(ScoredCandidate {
            candidate_id: entry.candidate_id,
            score,
            detailed_score,
        });
    }
    if filtered_count > 0 {
        tracing::warn!(
            component_id = component_id,
            filtered_count = filtered_count,
            "远端组件返回包含 NaN/无穷大的异常分数条目，已安全过滤"
        );
    }
    out
}

/// 交互策略刷新单飞合并器：同一组件最多仅允许 1 个并发刷新任务在途，
/// 在途期间收到的任意多次 `POLICY_CHANGED` 通知合并为最多 1 次尾随补刷。
///
/// 仅限 `RemoteComponent` 内部使用。
#[derive(Debug, Default)]
struct PolicyRefreshGate {
    /// 是否有策略刷新任务正在执行（单飞门闩）。
    in_flight: AtomicBool,
    /// 在途刷新期间是否又收到新的变更通知，需要补跑一轮。
    dirty: AtomicBool,
}

/// 远程插件组件的种类与专属数据。
///
/// 判断字段归属的标准：
/// - 只有某个种类需要 → 放入对应 variant；
/// - 所有种类都需要（如 Configurable 相关的缓存）→ 保留在 `RemoteComponent` struct 层面。
#[derive(Debug)]
pub enum RemoteComponentKind {
    DataSource,
    ActionExecutor {
        target_types: Vec<TargetType>,
        result_actions: Vec<ResultAction>,
    },
    /// 搜索引擎 —— 参与搜索管道（与内置引擎互斥，仅允许一个启用）。
    SearchEngine,
    Plugin {
        /// 插件级元数据 —— 与 `PluginRegistration.metadata` 共享同一 `Arc`（唯一源），
        /// 由 build_components 一次性构造后不可变。
        metadata: Arc<PluginMetadata>,
        /// 交互策略缓存：discover 拉初始值，查询/设置变更时经 RPC 刷新
        /// （PanelInteraction 是插件级语义——仅 Plugin 组件持有；
        /// 内置插件在每次会话推送时同步求值，远端以此对齐）。
        interaction_policy: RwLock<PanelInteraction>,
    },
    /// 分数增强器 —— 引擎打分后追加分数修正（多个可同时启用）。
    ScoreBooster,
    /// 关键词优化器 —— 候选管道中扩展关键词。
    /// 优化属性（input_source / priority）为声明属性，经 keyword_optimizer_info
    /// RPC 拉取缓存（discover 初始值），设置变更时经 RPC 刷新。
    KeywordOptimizer {
        info: RwLock<KeywordOptimizerInfo>,
    },
    /// 关键词注入器 —— 基于候选项完整上下文注入额外关键词。
    KeywordInjector,
}

pub struct RemoteComponent {
    /// 身份核心。内置插件与远程插件共享同一身份模型。
    pub core: ComponentCore,

    // ── 通信 ──
    pub client: Arc<JsonRpcClient>,

    // ── 私有缓存 ──
    cached_settings: RwLock<serde_json::Value>,
    cached_schema: RwLock<Vec<SettingDefinition>>,
    /// 配置动作缓存。`config_actions()` 是 `Configurable` trait 的通用方法，
    /// 所有组件类型均可能使用，因此放在 struct 层面而非 kind variant 内部。
    cached_actions: RwLock<Vec<ConfigActionDef>>,
    /// 默认启用状态：discover 时经 RPC 拉取（与内置 `default_enabled()` 语义一致）。
    cached_default_enabled: RwLock<bool>,
    /// `host/plugin.policy_changed` 单飞合并门闩（限制单组件最多 1 个并发刷新任务）。
    policy_refresh: PolicyRefreshGate,
    /// 远端 `SearchEngine` / `ScoreBooster` 连续超时熔断器（按 `component_id` 隔离慢故障）。
    search_circuit_breaker: TriggerCircuitBreaker,
    /// `calculate_scores` / `boost` 热路径超时上限（默认 5s；测试可注入短超时）。
    search_rpc_timeout: Duration,

    // ── 种类与专属数据 ──
    pub kind: RemoteComponentKind,
}

/// Helper: convert a ProtocolError to a ConfigError.
fn to_config_error(e: ProtocolError) -> ConfigError {
    ConfigError::ApplyFailed(e.to_string())
}
impl std::fmt::Debug for RemoteComponent {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RemoteComponent")
            .field("core", &self.core)
            .field("cached_settings", &self.cached_settings.read())
            .field("cached_schema", &self.cached_schema.read())
            .field("cached_actions", &self.cached_actions.read())
            .field("kind", &self.kind)
            .finish()
    }
}

impl RemoteComponent {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        component_id: String,
        component_name: String,
        component_description: String,
        component_type: ComponentType,
        priority: u32,
        client: Arc<JsonRpcClient>,
        schema: Vec<SettingDefinition>,
        settings: serde_json::Value,
        actions: Vec<ConfigActionDef>,
        default_enabled: bool,
        kind: RemoteComponentKind,
    ) -> Self {
        Self {
            core: ComponentCore::new(
                component_id,
                component_name,
                component_description,
                component_type,
                priority,
            ),
            client,
            cached_settings: RwLock::new(settings),
            cached_schema: RwLock::new(schema),
            cached_actions: RwLock::new(actions),
            cached_default_enabled: RwLock::new(default_enabled),
            policy_refresh: PolicyRefreshGate::default(),
            search_circuit_breaker: TriggerCircuitBreaker::new(),
            search_rpc_timeout: SEARCH_RPC_TIMEOUT,
            kind,
        }
    }

    /// 构造时覆盖搜索热路径超时与熔断策略（仅供单元测试注入短超时与短冷却）。
    #[cfg(test)]
    pub(crate) fn with_search_resilience_for_test(
        mut self,
        timeout: Duration,
        threshold: u32,
        cooldown: Duration,
    ) -> Self {
        self.search_rpc_timeout = timeout;
        self.search_circuit_breaker = TriggerCircuitBreaker::with_config(threshold, cooldown);
        self
    }

    /// 将自身转换为 `DataSource` trait object，仅在 kind 为 DataSource 时成功。
    pub fn as_data_source(self: Arc<Self>) -> Option<Arc<dyn DataSource>> {
        matches!(self.kind, RemoteComponentKind::DataSource).then(|| self as Arc<dyn DataSource>)
    }

    /// 将自身转换为 `ActionExecutor` trait object，仅在 kind 为 ActionExecutor 时成功。
    pub fn as_action_executor(self: Arc<Self>) -> Option<Arc<dyn ActionExecutor>> {
        matches!(self.kind, RemoteComponentKind::ActionExecutor { .. })
            .then(|| self as Arc<dyn ActionExecutor>)
    }

    /// 将自身转换为 `Plugin` trait object，仅在 kind 为 Plugin 时成功。
    pub fn as_plugin(self: Arc<Self>) -> Option<Arc<dyn Plugin>> {
        matches!(self.kind, RemoteComponentKind::Plugin { .. }).then(|| self as Arc<dyn Plugin>)
    }
    /// 将自身转换为 `SearchEngine` trait object，仅在 kind 为 SearchEngine 时成功。
    pub fn as_search_engine(self: Arc<Self>) -> Option<Arc<dyn SearchEngine>> {
        matches!(self.kind, RemoteComponentKind::SearchEngine)
            .then(|| self as Arc<dyn SearchEngine>)
    }

    /// 将自身转换为 `ScoreBooster` trait object，仅在 kind 为 ScoreBooster 时成功。
    pub fn as_score_booster(self: Arc<Self>) -> Option<Arc<dyn ScoreBooster>> {
        matches!(self.kind, RemoteComponentKind::ScoreBooster)
            .then(|| self as Arc<dyn ScoreBooster>)
    }

    /// 将自身转换为 `KeywordOptimizer` trait object，仅在 kind 为 KeywordOptimizer 时成功。
    pub fn as_keyword_optimizer(self: Arc<Self>) -> Option<Arc<dyn KeywordOptimizer>> {
        matches!(self.kind, RemoteComponentKind::KeywordOptimizer { .. })
            .then(|| self as Arc<dyn KeywordOptimizer>)
    }

    /// 将自身转换为 `KeywordInjector` trait object，仅在 kind 为 KeywordInjector 时成功。
    pub fn as_keyword_injector(self: Arc<Self>) -> Option<Arc<dyn KeywordInjector>> {
        matches!(self.kind, RemoteComponentKind::KeywordInjector)
            .then(|| self as Arc<dyn KeywordInjector>)
    }

    pub fn is_data_source(&self) -> bool {
        matches!(self.kind, RemoteComponentKind::DataSource)
    }

    pub fn is_action_executor(&self) -> bool {
        matches!(self.kind, RemoteComponentKind::ActionExecutor { .. })
    }

    pub fn is_plugin(&self) -> bool {
        matches!(self.kind, RemoteComponentKind::Plugin { .. })
    }
    /// 是否为搜索引擎组件。
    pub fn is_search_engine(&self) -> bool {
        matches!(self.kind, RemoteComponentKind::SearchEngine)
    }

    /// 是否为分数增强器组件。
    pub fn is_score_booster(&self) -> bool {
        matches!(self.kind, RemoteComponentKind::ScoreBooster)
    }

    /// 是否为关键词优化器组件。
    pub fn is_keyword_optimizer(&self) -> bool {
        matches!(self.kind, RemoteComponentKind::KeywordOptimizer { .. })
    }

    /// 是否为关键词注入器组件。
    pub fn is_keyword_injector(&self) -> bool {
        matches!(self.kind, RemoteComponentKind::KeywordInjector)
    }

    /// 判断本组件是否绑定了指定的 RPC 客户端实例（用于 `POLICY_CHANGED` 通知代际校验）。
    pub(crate) fn same_client(&self, client: &Arc<JsonRpcClient>) -> bool {
        Arc::ptr_eq(&self.client, client)
    }
}
#[async_trait]
impl Configurable for RemoteComponent {
    fn core(&self) -> &ComponentCore {
        &self.core
    }

    fn setting_schema(&self) -> Vec<SettingDefinition> {
        self.cached_schema.read().clone()
    }

    /// 第三方远端插件保持显式暂存提交策略，避免值变更时跨进程频繁触发持久化与 RPC。
    fn commit_policy(&self) -> CommitPolicy {
        CommitPolicy::Staged
    }

    fn get_settings(&self) -> serde_json::Value {
        self.cached_settings.read().clone()
    }

    fn config_actions(&self) -> Vec<ConfigActionDef> {
        self.cached_actions.read().clone()
    }

    /// 默认启用状态来自插件自声明（discover 时经 RPC 拉取），与内置组件一致。
    fn default_enabled(&self) -> bool {
        *self.cached_default_enabled.read()
    }

    async fn apply_settings(&self, settings: serde_json::Value) -> Result<(), ConfigError> {
        let client = self.client.clone();
        let component_id = self.core.component_id().to_string();
        let settings_clone = settings.clone();
        client
            .call::<_, serde_json::Value>(
                plugin_methods::APPLY_SETTINGS,
                ApplySettingsParams {
                    component_id,
                    settings: settings_clone,
                },
                Duration::from_secs(5),
            )
            .await
            .map_err(to_config_error)?;
        *self.cached_settings.write() = settings;
        // 设置变更可能改变交互策略（如 on-enter 模式开关）：
        // 应用成功后立即刷新策略缓存，避免 reemit_current_session 推送旧策略
        // （内置插件每次推送同步求值，远端以此对齐）。
        self.refresh_interaction_policy().await;
        if self.is_keyword_optimizer() {
            self.refresh_keyword_optimizer_info().await;
        }
        Ok(())
    }

    async fn validate_settings(&self, settings: &serde_json::Value) -> Result<(), ConfigError> {
        // 1. 宿主侧 Schema 校验（key 合法性、类型、对象结构、数值/数组约束等）
        //    宿主 Schema 是最终权威，插件校验只能补充不能取代。
        let contribution = self.settings_contribution()?;
        contribution
            .validate_values(settings)
            .map_err(ConfigError::ValidationFailed)?;

        // 2. 插件侧业务校验（通过 RPC 委托远程插件）
        let client = self.client.clone();
        let component_id = self.core.component_id().to_string();
        let settings_clone = settings.clone();
        let result: ValidateSettingsResult = client
            .call(
                plugin_methods::VALIDATE_SETTINGS,
                ValidateSettingsParams {
                    component_id,
                    settings: settings_clone,
                },
                Duration::from_secs(5),
            )
            .await
            .map_err(to_config_error)?;
        if let Some(error) = result.error {
            return Err(ConfigError::ValidationFailed(error));
        }
        Ok(())
    }

    async fn execute_config_action(
        &self,
        action: &str,
        params: &serde_json::Value,
    ) -> Result<serde_json::Value, String> {
        let client = self.client.clone();
        let component_id = self.core.component_id().to_string();
        let action = action.to_string();
        let params = params.clone();
        let result: Result<serde_json::Value, ProtocolError> = client
            .call::<_, serde_json::Value>(
                plugin_methods::EXECUTE_CONFIG_ACTION,
                ExecuteConfigActionParams {
                    component_id,
                    action,
                    params,
                },
                Duration::from_secs(10),
            )
            .await;
        result.map_err(|e| e.to_string())
    }

    /// 通知远端插件指定组件启用态已变更（调用 `plugin/on_enabled_changed` RPC）。
    async fn on_enabled_changed(&self, enabled: bool) {
        let component_id = self.core.component_id().to_string();
        let result: Result<serde_json::Value, _> = self
            .client
            .call(
                plugin_methods::ON_ENABLED_CHANGED,
                OnEnabledChangedParams {
                    component_id: component_id.clone(),
                    enabled,
                },
                Duration::from_secs(5),
            )
            .await;
        match result {
            Ok(_) | Err(ProtocolError::TransportClosed) => {}
            Err(ProtocolError::Rpc { code, .. }) if code == codes::METHOD_NOT_FOUND => {}
            Err(e) => {
                tracing::warn!(
                    component_id = %component_id,
                    enabled,
                    error = %e,
                    "通知远端组件启用状态变更失败"
                );
            }
        }
    }

    /// 退出前发送 `plugin/shutdown` RPC（1.5s 超时，进程生命周期内幂等）。
    async fn shutdown(&self) {
        self.client
            .shutdown_plugin_once(Duration::from_millis(1500))
            .await;
    }
}

#[async_trait]
impl DataSource for RemoteComponent {
    async fn fetch_candidates(&self) -> CachedCandidateData {
        assert!(
            matches!(self.kind, RemoteComponentKind::DataSource),
            "RemoteComponent {} is not a DataSource but fetch_candidates() was called",
            self.core.component_id()
        );

        let result: Result<FetchCandidatesResult, _> = self
            .client
            .call(
                plugin_methods::FETCH_CANDIDATES,
                FetchCandidatesParams {
                    component_id: self.core.component_id().to_string(),
                },
                Duration::from_secs(30),
            )
            .await;

        match result {
            Ok(data) => {
                let mut cache = CachedCandidateData::new();
                for candidate in data.candidates {
                    cache.add_candidate(candidate);
                }
                cache
            }
            Err(e) => {
                tracing::warn!(
                    "DataSource {} fetch_candidates failed: {}",
                    self.core.component_id(),
                    e
                );
                CachedCandidateData::new()
            }
        }
    }
}

#[async_trait]
impl ActionExecutor for RemoteComponent {
    fn supported_target_types(&self) -> Vec<TargetType> {
        match &self.kind {
            RemoteComponentKind::ActionExecutor { target_types, .. } => target_types.clone(),
            _ => panic!(
                "RemoteComponent {} is not an ActionExecutor but supported_target_types() was called",
                self.core.component_id()
            ),
        }
    }

    fn supported_actions(&self) -> Vec<ResultAction> {
        match &self.kind {
            RemoteComponentKind::ActionExecutor { result_actions, .. } => result_actions.clone(),
            _ => panic!(
                "RemoteComponent {} is not an ActionExecutor but supported_actions() was called",
                self.core.component_id()
            ),
        }
    }

    async fn execute(&self, ctx: &ExecutionContext, action_id: &str) -> Result<(), ExecutionError> {
        assert!(
            matches!(self.kind, RemoteComponentKind::ActionExecutor { .. }),
            "RemoteComponent {} is not an ActionExecutor but execute() was called",
            self.core.component_id()
        );

        // 完整执行上下文原样透传（与进程内 ActionExecutor 一致），
        // 不再重建伪 PluginContext（旧实现丢弃 target 等字段并伪造 trace_id）。
        let result: Result<ExecutorExecuteResult, _> = self
            .client
            .call(
                plugin_methods::EXECUTOR_EXECUTE,
                ExecutorExecuteParams {
                    component_id: self.core.component_id().to_string(),
                    execution_ctx: ctx.clone(),
                    action_id: action_id.to_string(),
                },
                Duration::from_secs(30),
            )
            .await;

        match result {
            Ok(r) => {
                if let Some(error) = r.error {
                    Err(ExecutionError::Failed(error))
                } else {
                    Ok(())
                }
            }
            Err(e) => Err(ExecutionError::Failed(e.to_string())),
        }
    }
}

#[async_trait]
impl Plugin for RemoteComponent {
    async fn init(
        &self,
        ctx: &PluginContext,
        _handle: Option<Arc<PluginHandle>>,
    ) -> Result<(), PluginError> {
        assert!(
            matches!(self.kind, RemoteComponentKind::Plugin { .. }),
            "RemoteComponent {} is not a Plugin but init() was called",
            self.core.component_id()
        );
        // 远端进程无宿主句柄（跨进程不可序列化），init 语义为通知插件进程完成初始化；
        // 平台能力由插件侧经 host() 的 host/* RPC 访问。
        // METHOD_NOT_FOUND（旧 SDK 插件无 init 方法）= 无初始化需求，静默完成
        // （与引入 init RPC 前的 no-op 行为一致）；其他错误向上传播。
        let metadata = match &self.kind {
            RemoteComponentKind::Plugin { metadata, .. } => metadata,
            _ => unreachable!("kind 已在上面断言为 Plugin"),
        };
        let result: Result<serde_json::Value, _> = self
            .client
            .call(
                plugin_methods::INIT,
                InitParams {
                    plugin_id: metadata.id.clone(),
                    ctx: ctx.clone(),
                },
                Duration::from_secs(10),
            )
            .await;
        match result {
            Ok(_) => Ok(()),
            Err(hare_plugin_protocol::ProtocolError::Rpc { code, .. })
                if code == codes::METHOD_NOT_FOUND =>
            {
                Ok(())
            }
            Err(e) => Err(PluginError::InitFailed(e.to_string())),
        }
    }

    /// 交互策略：返回查询时刷新的缓存值（与内置每次查询同步求值语义对齐）。
    /// 仅 Plugin 组件有策略（kind 已断言为 Plugin）。
    fn interaction_policy(&self) -> PanelInteraction {
        match &self.kind {
            RemoteComponentKind::Plugin {
                interaction_policy, ..
            } => interaction_policy.read().clone(),
            _ => panic!(
                "RemoteComponent {} is not a Plugin but interaction_policy() was called",
                self.core.component_id()
            ),
        }
    }

    async fn query(
        &self,
        ctx: &PluginContext,
        query: &Query,
    ) -> Result<QueryResponse, PluginError> {
        let metadata = match &self.kind {
            RemoteComponentKind::Plugin { metadata, .. } => metadata,
            _ => panic!(
                "RemoteComponent {} is not a Plugin but query() was called",
                self.core.component_id()
            ),
        };

        self.client
            .call_cancellable::<_, QueryResponse>(
                plugin_methods::QUERY,
                QueryParams {
                    plugin_id: metadata.id.clone(),
                    ctx: ctx.clone(),
                    query: query.clone(),
                },
                Duration::from_secs(30),
            )
            .await
            .map_err(|e| PluginError::QueryFailed(e.to_string()))
    }

    /// 查询匹配：经 RPC 询问插件是否接管当前输入（响应为布尔值）。
    ///
    /// 超时故意远小于常规 5s 约定——本方法在按键热路径上执行，慢判定直接等于输入延迟。
    /// - 旧 SDK 未实现该方法（`METHOD_NOT_FOUND`）→ 用同一份框架关键词判定兜底（与改动前行为一致）；
    /// - 其他错误/超时 → 按不命中处理并告警，不阻塞输入。
    async fn match_query(&self, raw_query: &str, declared_trigger_keywords: &[String]) -> bool {
        if !matches!(self.kind, RemoteComponentKind::Plugin { .. }) {
            panic!(
                "RemoteComponent {} is not a Plugin but match_query() was called",
                self.core.component_id()
            );
        }
        let result: Result<bool, _> = self
            .client
            .call_cancellable(
                plugin_methods::MATCH_QUERY,
                MatchQueryParams {
                    raw_query: raw_query.to_string(),
                    trigger_keywords: declared_trigger_keywords.to_vec(),
                },
                MATCH_QUERY_TIMEOUT,
            )
            .await;
        match result {
            Ok(verdict) => verdict,
            Err(ProtocolError::Rpc { code, .. }) if code == codes::METHOD_NOT_FOUND => {
                keyword_trigger_match(declared_trigger_keywords, raw_query).is_some()
            }
            Err(e) => {
                tracing::warn!(
                    component_id = self.core.component_id(),
                    error = %e,
                    "插件查询匹配失败，按不命中处理"
                );
                false
            }
        }
    }

    /// 第一候选项精判：经 `plugin/match_candidate` RPC 询问远端插件是否命中及动态预览。
    ///
    /// - `Ok(outcome)` → 原样返回；
    /// - `Err(METHOD_NOT_FOUND)` → 旧 SDK 未实现，静默返回 `CandidateMatchOutcome::Unavailable`；
    /// - 其他 RPC/传输/超时错误 → 记 `warn!` 后返回 `CandidateMatchOutcome::Unavailable`。
    async fn match_candidate(
        &self,
        ctx: &PluginContext,
        req: &CandidateMatchRequest,
    ) -> CandidateMatchOutcome {
        let metadata = match &self.kind {
            RemoteComponentKind::Plugin { metadata, .. } => metadata,
            _ => panic!(
                "RemoteComponent {} is not a Plugin but match_candidate() was called",
                self.core.component_id()
            ),
        };
        let result: Result<CandidateMatchOutcome, _> = self
            .client
            .call_cancellable(
                plugin_methods::MATCH_CANDIDATE,
                MatchCandidateParams {
                    plugin_id: metadata.id.clone(),
                    ctx: ctx.clone(),
                    request: req.clone(),
                },
                MATCH_CANDIDATE_TIMEOUT,
            )
            .await;
        match result {
            Ok(outcome) => outcome,
            Err(ProtocolError::Rpc { code, .. }) if code == codes::METHOD_NOT_FOUND => {
                CandidateMatchOutcome::Unavailable
            }
            Err(e) => {
                tracing::warn!(
                    component_id = self.core.component_id(),
                    rule_id = %req.rule_id,
                    error = %e,
                    "插件第一候选项精判失败，按不可用处理"
                );
                CandidateMatchOutcome::Unavailable
            }
        }
    }

    async fn execute_action(
        &self,
        ctx: &PluginContext,
        action_id: &str,
        payload: serde_json::Value,
    ) -> Result<(), PluginError> {
        let metadata = match &self.kind {
            RemoteComponentKind::Plugin { metadata, .. } => metadata,
            _ => panic!(
                "RemoteComponent {} is not a Plugin but execute_action() was called",
                self.core.component_id()
            ),
        };

        self.client
            .call_cancellable::<_, serde_json::Value>(
                plugin_methods::EXECUTE_ACTION,
                ExecuteActionParams {
                    plugin_id: metadata.id.clone(),
                    ctx: ctx.clone(),
                    action_id: action_id.to_string(),
                    payload,
                },
                Duration::from_secs(30),
            )
            .await
            .map_err(|e| PluginError::ActionFailed(e.to_string()))?;
        Ok(())
    }
}

impl RemoteComponent {
    /// 异步调度交互策略刷新（单飞 + 尾随合并）：同一组件最多仅允许 1 个在途刷新任务，
    /// 突发大量 `host/plugin.policy_changed` 通知合并为最多 1 次尾随补刷，防止任务风暴。
    pub(crate) fn schedule_interaction_policy_refresh(self: &Arc<Self>) {
        if !self.is_plugin() {
            return;
        }
        self.policy_refresh.dirty.store(true, Ordering::SeqCst);
        if self
            .policy_refresh
            .in_flight
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            return;
        }
        let comp = Arc::clone(self);
        tokio::spawn(async move {
            loop {
                comp.policy_refresh.dirty.store(false, Ordering::SeqCst);
                comp.refresh_interaction_policy().await;

                if !comp.policy_refresh.dirty.load(Ordering::SeqCst) {
                    comp.policy_refresh.in_flight.store(false, Ordering::SeqCst);
                    if comp.policy_refresh.dirty.load(Ordering::SeqCst)
                        && comp
                            .policy_refresh
                            .in_flight
                            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
                            .is_ok()
                    {
                        continue;
                    }
                    break;
                }
            }
        });
    }

    /// 经 RPC 刷新交互策略缓存（仅在 discover、apply_settings 及收到 `host/plugin.policy_changed` 时按需调用）。
    /// 策略为插件级语义：非 Plugin 组件（DataSource/Executor）无策略，直接跳过。
    /// 失败静默：策略保持上次值（新协议方法，老 SDK 插件可能回 METHOD_NOT_FOUND）。
    pub(crate) async fn refresh_interaction_policy(&self) {
        let RemoteComponentKind::Plugin {
            interaction_policy, ..
        } = &self.kind
        else {
            return;
        };
        let result: Result<PanelInteraction, _> = self
            .client
            .call(
                plugin_methods::INTERACTION_POLICY,
                InteractionPolicyParams {
                    component_id: self.core.component_id().to_string(),
                },
                Duration::from_secs(5),
            )
            .await;
        if let Ok(policy) = result {
            *interaction_policy.write() = policy;
        }
    }
    /// 经 RPC 分片同步 `CandidateIndex` 至远端插件进程（同进程多组件按已同步版本号单调去重）。
    ///
    /// 参数：`index` - 宿主最新的不可变轻量化候选索引。
    /// 返回：所有分片均被插件进程确认或已有 ≥ `index.version` 的更新版本完成同步时返回 `Ok(())`；
    /// 任一分片失败返回对应 `ProtocolError`。
    pub async fn sync_candidates(&self, index: &CandidateIndex) -> Result<(), ProtocolError> {
        let mut state = self.client.lock_synced_index().await;
        if state.version.is_some_and(|v| v >= index.version) {
            return Ok(());
        }
        self.send_sync_candidates_locked(index, &mut state).await
    }

    /// 在持有 `sync_lock` 的前提下发送 `plugin/sync_candidates` 全部分片并推进单调版本与代际。
    async fn send_sync_candidates_locked(
        &self,
        index: &CandidateIndex,
        state: &mut crate::client::SyncedIndexState,
    ) -> Result<(), ProtocolError> {
        if state.version == Some(index.version) {
            // 若对端对同一版本回报失配而发生重同步，先清除同版本标记避免后续请求误跳过。
            state.version = None;
        }
        if index.entries.is_empty() {
            self.client
                .call::<_, serde_json::Value>(
                    plugin_methods::SYNC_CANDIDATES,
                    SyncCandidatesParamsRef {
                        version: index.version,
                        chunk_index: 0,
                        total_chunks: 1,
                        entries: &[],
                    },
                    SYNC_CANDIDATES_TIMEOUT,
                )
                .await?;
        } else {
            let total_chunks = index.entries.len().div_ceil(SYNC_CANDIDATES_CHUNK_SIZE) as u32;
            for (chunk_idx, entries) in index.entries.chunks(SYNC_CANDIDATES_CHUNK_SIZE).enumerate()
            {
                self.client
                    .call::<_, serde_json::Value>(
                        plugin_methods::SYNC_CANDIDATES,
                        SyncCandidatesParamsRef {
                            version: index.version,
                            chunk_index: chunk_idx as u32,
                            total_chunks,
                            entries,
                        },
                        SYNC_CANDIDATES_TIMEOUT,
                    )
                    .await?;
            }
        }

        state.version = Some(index.version);
        state.epoch = state.epoch.saturating_add(1);
        self.client.publish_sync_epoch(state.epoch);
        Ok(())
    }

    /// 处理热路径 RPC 收到 `CACHE_VERSION_MISMATCH` 后的版本检查与按需补同步。
    ///
    /// 返回 `Ok(true)` 表示 `index.version` 现已同步（可重试原 RPC），`Ok(false)` 表示
    /// 进程内已有更新版本 (`> index.version`)，本次调用携带的快照已过期应直接跳过重试。
    async fn resync_on_version_mismatch(
        &self,
        index: &CandidateIndex,
        epoch_before: u64,
    ) -> Result<bool, ProtocolError> {
        let mut state = self.client.lock_synced_index().await;
        if state.version.is_some_and(|v| v > index.version) {
            return Ok(false);
        }
        if state.epoch != epoch_before && state.version == Some(index.version) {
            return Ok(true);
        }
        self.send_sync_candidates_locked(index, &mut state).await?;
        Ok(true)
    }

    /// 执行依赖远端 `CandidateIndex` 的热路径 RPC：
    /// 1. 熔断开启时直接短路返回 `Ok(None)`；
    /// 2. 遇 `CACHE_VERSION_MISMATCH` 按同步代际去重并单调补发 `sync_candidates` 后重试一次
    ///    （若已有更新版本 `> index.version` 同步完成则跳过过期重传与无效重试，返回 `Ok(None)`）；
    /// 3. 成功时重置连续超时计数，超时时累加并触发熔断。
    async fn call_with_cache_resync<P, R>(
        &self,
        index: &CandidateIndex,
        timeout: Duration,
        cancellable: bool,
        method: &str,
        mut build_params: impl FnMut() -> P,
    ) -> Result<Option<R>, ProtocolError>
    where
        P: Serialize,
        R: DeserializeOwned,
    {
        let component_id = self.core.component_id();
        if self.search_circuit_breaker.is_open(component_id) {
            tracing::debug!(
                component_id = component_id,
                method = method,
                "远端搜索/增强组件处于超时熔断冷却期，跳过 RPC"
            );
            return Ok(None);
        }

        let epoch_before = self.client.sync_epoch();
        let first = if cancellable {
            self.client
                .call_cancellable::<P, R>(method, build_params(), timeout)
                .await
        } else {
            self.client
                .call::<P, R>(method, build_params(), timeout)
                .await
        };

        let outcome = match first {
            Err(ProtocolError::Rpc { code, .. }) if code == codes::CACHE_VERSION_MISMATCH => {
                match self.resync_on_version_mismatch(index, epoch_before).await {
                    Ok(true) => {
                        tracing::debug!(
                            component_id = component_id,
                            method = method,
                            cache_version = index.version,
                            "远端返回 CACHE_VERSION_MISMATCH，索引已对齐并重试一次"
                        );
                        if cancellable {
                            self.client
                                .call_cancellable::<P, R>(method, build_params(), timeout)
                                .await
                        } else {
                            self.client
                                .call::<P, R>(method, build_params(), timeout)
                                .await
                        }
                    }
                    Ok(false) => {
                        tracing::debug!(
                            component_id = component_id,
                            method = method,
                            stale_version = index.version,
                            "候选索引已有更新版本同步完成，跳过过期快照重同步与重试"
                        );
                        return Ok(None);
                    }
                    Err(sync_err) => Err(sync_err),
                }
            }
            other => other,
        };

        match outcome {
            Ok(result) => {
                self.search_circuit_breaker.record_success(component_id);
                Ok(Some(result))
            }
            Err(ProtocolError::Timeout) => {
                self.search_circuit_breaker.record_timeout(component_id);
                Err(ProtocolError::Timeout)
            }
            Err(err) => Err(err),
        }
    }

    /// 经 RPC 刷新优化器属性缓存（input_source / priority 为声明字段）。
    /// 仅 KeywordOptimizer 组件有属性；失败静默保持上次值。
    async fn refresh_keyword_optimizer_info(&self) {
        let RemoteComponentKind::KeywordOptimizer { info } = &self.kind else {
            return;
        };
        let result: Result<KeywordOptimizerInfo, _> = self
            .client
            .call(
                plugin_methods::KEYWORD_OPTIMIZER_INFO,
                KeywordOptimizerInfoParams {
                    component_id: self.core.component_id().to_string(),
                },
                Duration::from_secs(5),
            )
            .await;
        match result {
            Ok(meta) => *info.write() = meta,
            Err(e) => {
                // 刷新失败保留上次值（候选管道按旧属性排序），告警便于诊断，不阻断设置流程。
                tracing::warn!(
                    "KeywordOptimizer {} 属性刷新失败: {}",
                    self.core.component_id(),
                    e
                );
            }
        }
    }

    /// 发起单批关键词优化 / 注入 RPC，在失败或返回长度与输入不匹配时记录告警并降级为空集合。
    ///
    /// 返回的外部 `Vec` 长度恒等于 `expected_len`，确保上层按位置回填候选项时不错位。
    async fn call_keyword_batch_chunk<P: Serialize>(
        &self,
        method: &str,
        params: P,
        expected_len: usize,
        op_name: &str,
    ) -> Vec<Vec<String>> {
        let result: Result<Vec<Vec<String>>, _> = self
            .client
            .call(method, params, KEYWORD_BATCH_TIMEOUT)
            .await;
        match result {
            Ok(batch) if batch.len() == expected_len => batch,
            Ok(batch) => {
                tracing::warn!(
                    component_id = self.core.component_id(),
                    expected = expected_len,
                    actual = batch.len(),
                    "{} 返回长度与输入不匹配，本批降级为空集合",
                    op_name
                );
                vec![Vec::new(); expected_len]
            }
            Err(e) => {
                tracing::warn!(
                    component_id = self.core.component_id(),
                    batch_len = expected_len,
                    error = %e,
                    "{} 批量 RPC 失败，本批降级为空集合",
                    op_name
                );
                vec![Vec::new(); expected_len]
            }
        }
    }
}
#[async_trait]
impl SearchEngine for RemoteComponent {
    async fn sync_candidates(&self, index: &CandidateIndex) {
        assert!(
            matches!(self.kind, RemoteComponentKind::SearchEngine),
            "RemoteComponent {} is not a SearchEngine but sync_candidates() was called",
            self.core.component_id()
        );
        if let Err(e) = RemoteComponent::sync_candidates(self, index).await {
            tracing::warn!(
                component_id = self.core.component_id(),
                version = index.version,
                error = %e,
                "SearchEngine 预同步候选索引失败，将在下次查询按需重同步"
            );
        }
    }

    async fn calculate_scores(&self, index: &CandidateIndex, query: &str) -> Vec<ScoredCandidate> {
        assert!(
            matches!(self.kind, RemoteComponentKind::SearchEngine),
            "RemoteComponent {} is not a SearchEngine but calculate_scores() was called",
            self.core.component_id()
        );
        let result = self
            .call_with_cache_resync::<_, Vec<WireScoredCandidate>>(
                index,
                self.search_rpc_timeout,
                true,
                plugin_methods::CALCULATE_SCORES,
                || CalculateScoresParams {
                    component_id: self.core.component_id().to_string(),
                    cache_version: index.version,
                    query: query.to_string(),
                },
            )
            .await;
        match result {
            Ok(Some(scored)) => filter_finite_scores(self.core.component_id(), scored),
            Ok(None) => Vec::new(),
            Err(e) => {
                // 远端引擎故障：本次查询退化为空结果（插件禁用即恢复），不静默回退本地引擎。
                tracing::error!(
                    "SearchEngine {} calculate_scores failed: {}",
                    self.core.component_id(),
                    e
                );
                Vec::new()
            }
        }
    }
}

#[async_trait]
impl ScoreBooster for RemoteComponent {
    async fn sync_candidates(&self, index: &CandidateIndex) {
        assert!(
            matches!(self.kind, RemoteComponentKind::ScoreBooster),
            "RemoteComponent {} is not a ScoreBooster but sync_candidates() was called",
            self.core.component_id()
        );
        if let Err(e) = RemoteComponent::sync_candidates(self, index).await {
            tracing::warn!(
                component_id = self.core.component_id(),
                version = index.version,
                error = %e,
                "ScoreBooster 预同步候选索引失败，将在下次查询按需重同步"
            );
        }
    }

    async fn record(&self, candidate_id: CandidateId, index: &CandidateIndex, query: &str) {
        assert!(
            matches!(self.kind, RemoteComponentKind::ScoreBooster),
            "RemoteComponent {} is not a ScoreBooster but record() was called",
            self.core.component_id()
        );
        let timeout = self.search_rpc_timeout.min(BOOSTER_RECORD_TIMEOUT);
        let result = self
            .call_with_cache_resync::<_, serde_json::Value>(
                index,
                timeout,
                false,
                plugin_methods::BOOSTER_RECORD,
                || BoosterRecordParams {
                    component_id: self.core.component_id().to_string(),
                    cache_version: index.version,
                    candidate_id,
                    query: query.to_string(),
                },
            )
            .await;
        if let Err(e) = result {
            tracing::warn!(
                "ScoreBooster {} record failed: {}",
                self.core.component_id(),
                e
            );
        }
    }

    async fn boost(
        &self,
        candidates: &mut Vec<ScoredCandidate>,
        index: &CandidateIndex,
        query: &str,
    ) {
        assert!(
            matches!(self.kind, RemoteComponentKind::ScoreBooster),
            "RemoteComponent {} is not a ScoreBooster but boost() was called",
            self.core.component_id()
        );
        let scored_slice: &[ScoredCandidate] = candidates.as_slice();
        let result = self
            .call_with_cache_resync::<_, Vec<WireScoredCandidate>>(
                index,
                self.search_rpc_timeout,
                true,
                plugin_methods::BOOSTER_BOOST,
                || BoosterBoostParamsRef {
                    component_id: self.core.component_id(),
                    cache_version: index.version,
                    scored: scored_slice,
                    query,
                },
            )
            .await;
        match result {
            Ok(Some(scored)) => {
                *candidates = filter_finite_scores(self.core.component_id(), scored)
            }
            Ok(None) => {}
            Err(e) => {
                // 增强失败：保留引擎原分数（无增强，结果不劣于无该组件）。
                tracing::warn!(
                    "ScoreBooster {} boost failed: {}",
                    self.core.component_id(),
                    e
                );
            }
        }
    }
}

#[async_trait]
impl KeywordOptimizer for RemoteComponent {
    async fn optimize(&self, keyword: &str) -> Vec<String> {
        assert!(
            matches!(self.kind, RemoteComponentKind::KeywordOptimizer { .. }),
            "RemoteComponent {} is not a KeywordOptimizer but optimize() was called",
            self.core.component_id()
        );
        let result: Result<Vec<String>, _> = self
            .client
            .call(
                plugin_methods::KEYWORD_OPTIMIZE,
                KeywordOptimizeParams {
                    component_id: self.core.component_id().to_string(),
                    keyword: keyword.to_string(),
                    input_source: self.input_source(),
                },
                Duration::from_secs(10),
            )
            .await;
        match result {
            Ok(keywords) => keywords,
            Err(e) => {
                // 优化失败：跳过该组件（召回略降，候选仍可搜索）。
                tracing::warn!(
                    "KeywordOptimizer {} optimize failed: {}",
                    self.core.component_id(),
                    e
                );
                Vec::new()
            }
        }
    }

    async fn optimize_batch(&self, keywords: &[String]) -> Vec<Vec<String>> {
        assert!(
            matches!(self.kind, RemoteComponentKind::KeywordOptimizer { .. }),
            "RemoteComponent {} is not a KeywordOptimizer but optimize_batch() was called",
            self.core.component_id()
        );
        if keywords.is_empty() {
            return Vec::new();
        }
        let mut out = Vec::with_capacity(keywords.len());
        for chunk in keywords.chunks(KEYWORD_BATCH_CHUNK_SIZE) {
            let batch = self
                .call_keyword_batch_chunk(
                    plugin_methods::KEYWORD_OPTIMIZE_BATCH,
                    KeywordOptimizeBatchParamsRef {
                        component_id: self.core.component_id(),
                        keywords: chunk,
                    },
                    chunk.len(),
                    "KeywordOptimizer optimize_batch",
                )
                .await;
            out.extend(batch);
        }
        out
    }

    fn input_source(&self) -> KeywordInputSource {
        match &self.kind {
            RemoteComponentKind::KeywordOptimizer { info } => info.read().input_source.clone(),
            _ => panic!(
                "RemoteComponent {} is not a KeywordOptimizer but input_source() was called",
                self.core.component_id()
            ),
        }
    }

    fn get_priority(&self) -> u32 {
        match &self.kind {
            RemoteComponentKind::KeywordOptimizer { info } => info.read().priority,
            _ => panic!(
                "RemoteComponent {} is not a KeywordOptimizer but get_priority() was called",
                self.core.component_id()
            ),
        }
    }
}

#[async_trait]
impl KeywordInjector for RemoteComponent {
    async fn inject_keywords(&self, candidate: &SearchCandidate) -> Vec<String> {
        assert!(
            matches!(self.kind, RemoteComponentKind::KeywordInjector),
            "RemoteComponent {} is not a KeywordInjector but inject_keywords() was called",
            self.core.component_id()
        );
        let result: Result<Vec<String>, _> = self
            .client
            .call(
                plugin_methods::KEYWORD_INJECT,
                KeywordInjectParams {
                    component_id: self.core.component_id().to_string(),
                    candidate: candidate.clone(),
                },
                Duration::from_secs(10),
            )
            .await;
        match result {
            Ok(keywords) => keywords,
            Err(e) => {
                // 注入失败：跳过该组件（召回略降，候选仍可搜索）。
                tracing::warn!(
                    "KeywordInjector {} inject_keywords failed: {}",
                    self.core.component_id(),
                    e
                );
                Vec::new()
            }
        }
    }

    async fn inject_keywords_batch(&self, candidates: &[SearchCandidate]) -> Vec<Vec<String>> {
        assert!(
            matches!(self.kind, RemoteComponentKind::KeywordInjector),
            "RemoteComponent {} is not a KeywordInjector but inject_keywords_batch() was called",
            self.core.component_id()
        );
        if candidates.is_empty() {
            return Vec::new();
        }
        let mut out = Vec::with_capacity(candidates.len());
        for step in plan_inject_batches(
            candidates,
            KEYWORD_BATCH_CHUNK_SIZE,
            KEYWORD_INJECT_BATCH_MAX_BYTES,
        ) {
            match step {
                InjectBatchStep::Send(range) => {
                    let chunk = &candidates[range];
                    let batch = self
                        .call_keyword_batch_chunk(
                            plugin_methods::KEYWORD_INJECT_BATCH,
                            KeywordInjectBatchParamsRef {
                                component_id: self.core.component_id(),
                                candidates: chunk,
                            },
                            chunk.len(),
                            "KeywordInjector inject_keywords_batch",
                        )
                        .await;
                    out.extend(batch);
                }
                InjectBatchStep::SkipOversized { index, bytes } => {
                    tracing::warn!(
                        component_id = self.core.component_id(),
                        candidate_index = index,
                        bytes = bytes,
                        limit = KEYWORD_INJECT_BATCH_MAX_BYTES,
                        "单个候选项序列化体积超过批量注入帧预算，跳过该候选项以保护跨进程传输"
                    );
                    out.push(Vec::new());
                }
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transport::codec::{read_frame, write_frame};
    use hare_plugin_api::{
        CandidateMatchOutcome, CandidateMatchPreview, CandidateMatchRequest, PluginKind,
        PluginMode, TriggerAction, TriggerActionBehavior,
    };
    use hare_plugin_protocol::JsonRpcError;
    use hare_plugin_protocol::jsonrpc::{Message, RequestId, Response};
    use tokio::io::BufReader;
    use tokio::sync::mpsc;

    fn make_plugin_component(client: Arc<JsonRpcClient>) -> RemoteComponent {
        let metadata = Arc::new(PluginMetadata {
            id: "com.example.remote".into(),
            name: "Remote".into(),
            version: "0.1.0".into(),
            description: String::new(),
            author: String::new(),
            trigger_keywords: Vec::new(),
            trigger_description: None,
            supported_os: vec!["windows".into()],
            priority: 100,
            kind: PluginKind::ThirdParty,
            hotkey: None,
            icon: None,
            mode: PluginMode::Inline,
            match_rules: Vec::new(),
        });
        RemoteComponent::new(
            "com.example.remote".into(),
            "Remote".into(),
            String::new(),
            ComponentType::Plugin,
            100,
            client,
            Vec::new(),
            serde_json::Value::Null,
            Vec::new(),
            true,
            RemoteComponentKind::Plugin {
                metadata,
                interaction_policy: RwLock::new(PanelInteraction::default()),
            },
        )
    }

    fn connected_client() -> (
        Arc<JsonRpcClient>,
        BufReader<tokio::io::DuplexStream>,
        tokio::io::DuplexStream,
    ) {
        let (h2p_w, h2p_r) = tokio::io::duplex(16 * 1024);
        let (p2h_w, p2h_r) = tokio::io::duplex(16 * 1024);
        let (req_tx, _req_rx) = mpsc::channel(8);
        let (notif_tx, _notif_rx) =
            mpsc::channel::<(String, Option<Box<hare_plugin_protocol::RawValue>>)>(8);
        let client = JsonRpcClient::new(BufReader::new(p2h_r), h2p_w, req_tx, notif_tx);
        (client, BufReader::new(h2p_r), p2h_w)
    }

    /// 验证 `RemoteComponent::match_candidate` 在收到 `METHOD_NOT_FOUND` 或超时时降级为 `Unavailable`。
    #[tokio::test]
    async fn remote_match_candidate_maps_method_not_found_and_timeout_to_unavailable() {
        let (client, mut plugin_rx, mut plugin_tx) = connected_client();
        let component = make_plugin_component(client);
        let ctx = PluginContext::new("trace-1");
        let req = CandidateMatchRequest {
            rule_id: "r1".into(),
            raw_query: "1+1".into(),
            is_paste: false,
        };

        let server = tokio::spawn(async move {
            // 第一次：返回 METHOD_NOT_FOUND
            let frame1 = read_frame(&mut plugin_rx).await.unwrap();
            let msg1: Message = serde_json::from_slice(&frame1).unwrap();
            let id1 = match msg1 {
                Message::Request(r) => r.id,
                other => panic!("expected Request, got {other:?}"),
            };
            let resp1 = Response::err(
                id1,
                JsonRpcError::new(codes::METHOD_NOT_FOUND, "method not found"),
            );
            write_frame(&mut plugin_tx, &serde_json::to_vec(&resp1).unwrap())
                .await
                .unwrap();

            // 第二次：故意延迟超过 40ms 触发超时
            let frame2 = read_frame(&mut plugin_rx).await.unwrap();
            let msg2: Message = serde_json::from_slice(&frame2).unwrap();
            let id2 = match msg2 {
                Message::Request(r) => r.id,
                other => panic!("expected Request, got {other:?}"),
            };
            tokio::time::sleep(Duration::from_millis(120)).await;
            let resp2 = Response::with_result(id2, &CandidateMatchOutcome::Rejected).unwrap();
            let _ = write_frame(&mut plugin_tx, &serde_json::to_vec(&resp2).unwrap()).await;
        });

        let outcome_not_found = component.match_candidate(&ctx, &req).await;
        assert_eq!(outcome_not_found, CandidateMatchOutcome::Unavailable);

        let outcome_timeout = component.match_candidate(&ctx, &req).await;
        assert_eq!(outcome_timeout, CandidateMatchOutcome::Unavailable);

        server.await.unwrap();
    }

    /// 验证 `RemoteComponent::match_candidate` 透传 `Matched` 与 `Rejected`，并正确发送 `plugin/match_candidate` 参数。
    #[tokio::test]
    async fn remote_match_candidate_preserves_matched_and_rejected() {
        let (client, mut plugin_rx, mut plugin_tx) = connected_client();
        let component = make_plugin_component(client);
        let ctx = PluginContext::new("trace-2");
        let req = CandidateMatchRequest {
            rule_id: "calc".into(),
            raw_query: "3+4".into(),
            is_paste: true,
        };

        let expected_preview = CandidateMatchPreview {
            title: "= 7".into(),
            subtitle: "计算器".into(),
            icon: None,
            tier_override: None,
            actions: vec![TriggerAction {
                id: "copy".into(),
                label: "复制结果".into(),
                icon: None,
                is_default: true,
                shortcut_key: "Enter".into(),
                behavior: TriggerActionBehavior::Direct { hide_window: true },
            }],
        };
        let expected_preview_clone = expected_preview.clone();

        let server = tokio::spawn(async move {
            // 第一次：校验请求方法与载荷，返回 Matched
            let frame1 = read_frame(&mut plugin_rx).await.unwrap();
            let msg1: Message = serde_json::from_slice(&frame1).unwrap();
            let req1 = match msg1 {
                Message::Request(r) => r,
                other => panic!("expected Request, got {other:?}"),
            };
            assert_eq!(req1.method, plugin_methods::MATCH_CANDIDATE);
            let params1: MatchCandidateParams =
                hare_plugin_protocol::parse_raw(req1.params.as_deref()).unwrap();
            assert_eq!(params1.plugin_id, "com.example.remote");
            assert_eq!(params1.ctx.trace_id, "trace-2");
            assert_eq!(params1.request.rule_id, "calc");
            assert_eq!(params1.request.raw_query, "3+4");
            assert!(params1.request.is_paste);

            let resp1 = Response::with_result(
                req1.id,
                &CandidateMatchOutcome::Matched(expected_preview_clone),
            )
            .unwrap();
            write_frame(&mut plugin_tx, &serde_json::to_vec(&resp1).unwrap())
                .await
                .unwrap();

            // 第二次：返回 Rejected
            let frame2 = read_frame(&mut plugin_rx).await.unwrap();
            let msg2: Message = serde_json::from_slice(&frame2).unwrap();
            let id2 = match msg2 {
                Message::Request(r) => r.id,
                other => panic!("expected Request, got {other:?}"),
            };
            let resp2 = Response::with_result(id2, &CandidateMatchOutcome::Rejected).unwrap();
            write_frame(&mut plugin_tx, &serde_json::to_vec(&resp2).unwrap())
                .await
                .unwrap();
        });

        let matched = component.match_candidate(&ctx, &req).await;
        assert_eq!(matched, CandidateMatchOutcome::Matched(expected_preview));

        let rejected = component.match_candidate(&ctx, &req).await;
        assert_eq!(rejected, CandidateMatchOutcome::Rejected);

        server.await.unwrap();
    }

    #[tokio::test]
    async fn remote_component_sends_cancel_request_on_timeout_and_drop() {
        use hare_plugin_protocol::messages::CancelRequestParams;
        use hare_plugin_protocol::methods::cancel as cancel_methods;

        let (client, mut plugin_rx, plugin_tx) = connected_client();
        let component = Arc::new(make_plugin_component(client));
        let ctx = PluginContext::new("trace-cancel");
        let req = CandidateMatchRequest {
            rule_id: "slow".into(),
            raw_query: "test".into(),
            is_paste: false,
        };

        // 1. match_candidate 超时 (40ms) → 自动发 $/cancelRequest
        let comp_mc = component.clone();
        let ctx_mc = ctx.clone();
        let req_mc = req.clone();
        let mc_task = tokio::spawn(async move { comp_mc.match_candidate(&ctx_mc, &req_mc).await });
        let frame1 = tokio::time::timeout(Duration::from_secs(2), read_frame(&mut plugin_rx))
            .await
            .expect("must receive match_candidate Request")
            .unwrap();
        let req_id1 = match serde_json::from_slice::<Message>(&frame1).unwrap() {
            Message::Request(r) => r.id,
            other => panic!("expected match_candidate Request, got {other:?}"),
        };
        let outcome = tokio::time::timeout(Duration::from_secs(2), mc_task)
            .await
            .expect("match_candidate task must time out promptly")
            .unwrap();
        assert_eq!(outcome, CandidateMatchOutcome::Unavailable);

        let cancel_frame1 =
            tokio::time::timeout(Duration::from_millis(300), read_frame(&mut plugin_rx))
                .await
                .expect("timeout must emit $/cancelRequest")
                .unwrap();
        match serde_json::from_slice::<Message>(&cancel_frame1).unwrap() {
            Message::Notification(n) => {
                assert_eq!(n.method, cancel_methods::CANCEL_REQUEST);
                let params: CancelRequestParams =
                    hare_plugin_protocol::parse_raw(n.params.as_deref()).unwrap();
                assert_eq!(params.id, req_id1);
            }
            other => panic!("expected $/cancelRequest Notification, got {other:?}"),
        }

        // 2. query Future 被 select! 取消（drop）→ 直接收到 plugin/query（零冗余 interaction_policy），drop 后发 $/cancelRequest
        let comp_q = component.clone();
        let ctx_q = ctx.clone();
        let query_obj = Query {
            id: "q-cancel".into(),
            raw_query: "hello".into(),
            search_term: "hello".into(),
            confirm: false,
            is_paste: false,
        };
        let (query_sent_tx, query_sent_rx) = tokio::sync::oneshot::channel::<RequestId>();
        let server_q = tokio::spawn(async move {
            // 直接收到 plugin/query（不经过 interaction_policy）
            let frame_q = tokio::time::timeout(Duration::from_secs(2), read_frame(&mut plugin_rx))
                .await
                .expect("must receive query Request")
                .unwrap();
            let id_q = match serde_json::from_slice::<Message>(&frame_q).unwrap() {
                Message::Request(r) => {
                    assert_eq!(r.method, plugin_methods::QUERY);
                    r.id
                }
                other => panic!("expected query Request, got {other:?}"),
            };
            let _ = query_sent_tx.send(id_q.clone());

            // 之后必须收到 $/cancelRequest(id_q)
            let cancel_frame =
                tokio::time::timeout(Duration::from_millis(300), read_frame(&mut plugin_rx))
                    .await
                    .expect("dropping query Future must emit $/cancelRequest")
                    .unwrap();
            match serde_json::from_slice::<Message>(&cancel_frame).unwrap() {
                Message::Notification(n) => {
                    assert_eq!(n.method, cancel_methods::CANCEL_REQUEST);
                    let params: CancelRequestParams =
                        hare_plugin_protocol::parse_raw(n.params.as_deref()).unwrap();
                    assert_eq!(params.id, id_q);
                }
                other => panic!("expected $/cancelRequest Notification, got {other:?}"),
            }
            (plugin_rx, plugin_tx)
        });

        tokio::select! {
            _ = comp_q.query(&ctx_q, &query_obj) => panic!("query should not finish"),
            res = tokio::time::timeout(Duration::from_secs(2), query_sent_rx) => {
                res.expect("query must be sent within 2s").unwrap();
            }
        }
        let (mut plugin_rx, _plugin_tx) = tokio::time::timeout(Duration::from_secs(2), server_q)
            .await
            .expect("server_q must finish")
            .unwrap();

        // 3. execute_action Future 被 drop → 必须发 $/cancelRequest
        let (act_sent_tx, act_sent_rx) = tokio::sync::oneshot::channel::<RequestId>();
        let server_a = tokio::spawn(async move {
            let frame_a = tokio::time::timeout(Duration::from_secs(2), read_frame(&mut plugin_rx))
                .await
                .expect("must receive execute_action Request")
                .unwrap();
            let id_a = match serde_json::from_slice::<Message>(&frame_a).unwrap() {
                Message::Request(r) => {
                    assert_eq!(r.method, plugin_methods::EXECUTE_ACTION);
                    r.id
                }
                other => panic!("expected execute_action Request, got {other:?}"),
            };
            let _ = act_sent_tx.send(id_a.clone());

            let cancel_frame =
                tokio::time::timeout(Duration::from_millis(300), read_frame(&mut plugin_rx))
                    .await
                    .expect("dropping execute_action Future must emit $/cancelRequest")
                    .unwrap();
            match serde_json::from_slice::<Message>(&cancel_frame).unwrap() {
                Message::Notification(n) => {
                    assert_eq!(n.method, cancel_methods::CANCEL_REQUEST);
                    let params: CancelRequestParams =
                        hare_plugin_protocol::parse_raw(n.params.as_deref()).unwrap();
                    assert_eq!(params.id, id_a);
                }
                other => panic!("expected $/cancelRequest Notification, got {other:?}"),
            }
        });

        tokio::select! {
            _ = component.execute_action(&ctx, "act", serde_json::Value::Null) => {
                panic!("execute_action should not finish");
            }
            res = tokio::time::timeout(Duration::from_secs(2), act_sent_rx) => {
                res.expect("execute_action must be sent within 2s").unwrap();
            }
        }
        tokio::time::timeout(Duration::from_secs(2), server_a)
            .await
            .expect("server_a must finish")
            .unwrap();
    }

    #[tokio::test]
    async fn remote_query_skips_redundant_interaction_policy_rpc_and_apply_settings_refreshes_it() {
        use tokio::io::AsyncWriteExt;

        let (client, mut plugin_rx, mut plugin_tx) = connected_client();
        let component = Arc::new(make_plugin_component(client));
        let ctx = PluginContext::new("trace-no-policy");
        let query = Query {
            id: "q-1".into(),
            raw_query: "hi".into(),
            search_term: "hi".into(),
            confirm: false,
            is_paste: false,
        };

        let comp_task = Arc::clone(&component);
        let server = tokio::spawn(async move {
            // 1. 两次 query 必须直接收到 plugin/query，绝不能先发 plugin/interaction_policy
            for _ in 0..2 {
                let frame =
                    tokio::time::timeout(Duration::from_secs(2), read_frame(&mut plugin_rx))
                        .await
                        .unwrap()
                        .unwrap();
                let req = match serde_json::from_slice::<Message>(&frame).unwrap() {
                    Message::Request(r) => r,
                    other => panic!("expected Request, got {other:?}"),
                };
                assert_eq!(
                    req.method,
                    plugin_methods::QUERY,
                    "query() 期间不得发起冗余的 plugin/interaction_policy RPC"
                );
                let resp = Response::with_result(req.id, &QueryResponse::Empty).unwrap();
                write_frame(&mut plugin_tx, &serde_json::to_vec(&resp).unwrap())
                    .await
                    .unwrap();
                plugin_tx.flush().await.unwrap();
            }

            // 2. apply_settings 成功后会触发一次 plugin/interaction_policy 刷新策略缓存
            let f_apply = tokio::time::timeout(Duration::from_secs(2), read_frame(&mut plugin_rx))
                .await
                .unwrap()
                .unwrap();
            let id_apply = match serde_json::from_slice::<Message>(&f_apply).unwrap() {
                Message::Request(r) => {
                    assert_eq!(r.method, plugin_methods::APPLY_SETTINGS);
                    r.id
                }
                other => panic!("expected APPLY_SETTINGS, got {other:?}"),
            };
            write_frame(
                &mut plugin_tx,
                &serde_json::to_vec(&Response::ok(id_apply, None)).unwrap(),
            )
            .await
            .unwrap();
            plugin_tx.flush().await.unwrap();

            let f_policy = tokio::time::timeout(Duration::from_secs(2), read_frame(&mut plugin_rx))
                .await
                .unwrap()
                .unwrap();
            let id_policy = match serde_json::from_slice::<Message>(&f_policy).unwrap() {
                Message::Request(r) => {
                    assert_eq!(r.method, plugin_methods::INTERACTION_POLICY);
                    r.id
                }
                other => panic!("expected INTERACTION_POLICY after apply_settings, got {other:?}"),
            };
            let updated_policy = PanelInteraction {
                query_debounce_ms: 250,
                ..PanelInteraction::default()
            };
            let resp_policy = Response::with_result(id_policy, &updated_policy).unwrap();
            write_frame(&mut plugin_tx, &serde_json::to_vec(&resp_policy).unwrap())
                .await
                .unwrap();
            plugin_tx.flush().await.unwrap();
        });

        assert!(matches!(
            comp_task.query(&ctx, &query).await.unwrap(),
            QueryResponse::Empty
        ));
        assert!(matches!(
            comp_task.query(&ctx, &query).await.unwrap(),
            QueryResponse::Empty
        ));
        comp_task
            .apply_settings(serde_json::json!({}))
            .await
            .unwrap();
        assert_eq!(comp_task.interaction_policy().query_debounce_ms, 250);

        server.await.unwrap();
    }

    #[tokio::test]
    async fn remote_component_configurable_dispatches_on_enabled_changed_and_shutdown() {
        use tokio::io::AsyncWriteExt;

        let (client, mut plugin_rx, mut plugin_tx) = connected_client();
        let comp = RemoteComponent::new(
            "comp.ds".into(),
            "DS".into(),
            String::new(),
            ComponentType::DataSource,
            50,
            client,
            vec![],
            serde_json::json!({}),
            vec![],
            true,
            RemoteComponentKind::DataSource,
        );

        let server = tokio::spawn(async move {
            // 1. plugin/on_enabled_changed
            let f1 = tokio::time::timeout(Duration::from_secs(2), read_frame(&mut plugin_rx))
                .await
                .unwrap()
                .unwrap();
            let id1 = match serde_json::from_slice::<Message>(&f1).unwrap() {
                Message::Request(r) => {
                    assert_eq!(r.method, plugin_methods::ON_ENABLED_CHANGED);
                    let p: OnEnabledChangedParams =
                        hare_plugin_protocol::parse_raw(r.params.as_deref()).unwrap();
                    assert_eq!(p.component_id, "comp.ds");
                    assert!(!p.enabled);
                    r.id
                }
                other => panic!("expected Request, got {other:?}"),
            };
            write_frame(
                &mut plugin_tx,
                &serde_json::to_vec(&Response::ok(id1, None)).unwrap(),
            )
            .await
            .unwrap();
            plugin_tx.flush().await.unwrap();

            // 2. plugin/shutdown
            let f2 = tokio::time::timeout(Duration::from_secs(2), read_frame(&mut plugin_rx))
                .await
                .unwrap()
                .unwrap();
            let id2 = match serde_json::from_slice::<Message>(&f2).unwrap() {
                Message::Request(r) => {
                    assert_eq!(r.method, plugin_methods::SHUTDOWN);
                    r.id
                }
                other => panic!("expected Request, got {other:?}"),
            };
            write_frame(
                &mut plugin_tx,
                &serde_json::to_vec(&Response::ok(id2, None)).unwrap(),
            )
            .await
            .unwrap();
            plugin_tx.flush().await.unwrap();
        });

        Configurable::on_enabled_changed(&comp, false).await;
        Configurable::shutdown(&comp).await;
        tokio::time::timeout(Duration::from_secs(2), server)
            .await
            .unwrap()
            .unwrap();
    }

    /// 验证突发大量 `POLICY_CHANGED` 通知经单飞合并器后：同时在途 RPC 恒 ≤ 1，且 50 次突发折叠为最多 2 次 RPC（1 次在途 + 1 次尾随）。
    #[tokio::test]
    async fn schedule_interaction_policy_refresh_coalesces_burst_to_single_flight() {
        use std::sync::atomic::AtomicUsize;
        use tokio::io::AsyncWriteExt;

        let (client, mut plugin_rx, mut plugin_tx) = connected_client();
        let comp = Arc::new(make_plugin_component(client));

        let first_started = Arc::new(tokio::sync::Notify::new());
        let release_first = Arc::new(tokio::sync::Notify::new());
        let second_done = Arc::new(tokio::sync::Notify::new());
        let rpc_count = Arc::new(AtomicUsize::new(0));

        let first_started_s = Arc::clone(&first_started);
        let release_first_s = Arc::clone(&release_first);
        let second_done_s = Arc::clone(&second_done);
        let rpc_count_s = Arc::clone(&rpc_count);

        let server = tokio::spawn(async move {
            // 1. 收到首条 plugin/interaction_policy 请求，暂不响应以模拟慢 RPC 窗口
            let f1 = tokio::time::timeout(Duration::from_secs(2), read_frame(&mut plugin_rx))
                .await
                .unwrap()
                .unwrap();
            let id1 = match serde_json::from_slice::<Message>(&f1).unwrap() {
                Message::Request(r) => {
                    assert_eq!(r.method, plugin_methods::INTERACTION_POLICY);
                    r.id
                }
                other => panic!("expected Request, got {other:?}"),
            };
            rpc_count_s.fetch_add(1, Ordering::SeqCst);
            first_started_s.notify_waiters();

            // 等待测试端灌入 50 次突发通知后，再确认期间没有第 2 个并发请求到达
            release_first_s.notified().await;
            assert!(
                tokio::time::timeout(Duration::from_millis(30), read_frame(&mut plugin_rx))
                    .await
                    .is_err(),
                "首条刷新在途期间不得并发发出第二条 plugin/interaction_policy RPC"
            );

            let p1 = PanelInteraction {
                query_debounce_ms: 111,
                ..PanelInteraction::default()
            };
            write_frame(
                &mut plugin_tx,
                &serde_json::to_vec(&Response::with_result(id1, &p1).unwrap()).unwrap(),
            )
            .await
            .unwrap();
            plugin_tx.flush().await.unwrap();

            // 2. 尾随合并补刷应只发出 1 次，并带回最新策略
            let f2 = tokio::time::timeout(Duration::from_secs(2), read_frame(&mut plugin_rx))
                .await
                .unwrap()
                .unwrap();
            let id2 = match serde_json::from_slice::<Message>(&f2).unwrap() {
                Message::Request(r) => {
                    assert_eq!(r.method, plugin_methods::INTERACTION_POLICY);
                    r.id
                }
                other => panic!("expected Request, got {other:?}"),
            };
            rpc_count_s.fetch_add(1, Ordering::SeqCst);
            let p2 = PanelInteraction {
                query_debounce_ms: 555,
                ..PanelInteraction::default()
            };
            write_frame(
                &mut plugin_tx,
                &serde_json::to_vec(&Response::with_result(id2, &p2).unwrap()).unwrap(),
            )
            .await
            .unwrap();
            plugin_tx.flush().await.unwrap();
            second_done_s.notify_waiters();

            // 确认不再出现第 3 条冗余 RPC
            assert!(
                tokio::time::timeout(Duration::from_millis(50), read_frame(&mut plugin_rx))
                    .await
                    .is_err(),
                "突发通知折叠后不应出现第 3 次刷新 RPC"
            );
        });

        let wait_first = first_started.notified();
        comp.schedule_interaction_policy_refresh();
        tokio::time::timeout(Duration::from_secs(2), wait_first)
            .await
            .expect("首条策略刷新应启动");

        // 突发 50 次通知全部应合并为单次尾随刷新
        for _ in 0..50 {
            comp.schedule_interaction_policy_refresh();
        }
        let wait_second = second_done.notified();
        release_first.notify_waiters();
        tokio::time::timeout(Duration::from_secs(2), wait_second)
            .await
            .expect("尾随合并刷新应完成");

        server.await.unwrap();
        assert_eq!(rpc_count.load(Ordering::SeqCst), 2);
        // 等待后台任务写回缓存
        tokio::time::timeout(Duration::from_secs(1), async {
            loop {
                if comp.interaction_policy().query_debounce_ms == 555 {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("缓存策略应更新为最新尾随结果 555");
    }

    /// 验证 `RemoteComponent::match_query` 经 `call_cancellable` 发出，外层取消时主动发送 `$/cancelRequest`。
    #[tokio::test]
    async fn remote_match_query_emits_cancel_request_when_dropped() {
        use hare_plugin_protocol::messages::CancelRequestParams;
        use hare_plugin_protocol::methods::cancel as cancel_methods;

        let (client, mut plugin_rx, _plugin_tx) = connected_client();
        let comp = Arc::new(make_plugin_component(client));

        let (seen_tx, seen_rx) = tokio::sync::oneshot::channel::<RequestId>();
        let server = tokio::spawn(async move {
            let frame = tokio::time::timeout(Duration::from_secs(2), read_frame(&mut plugin_rx))
                .await
                .unwrap()
                .unwrap();
            let req_id = match serde_json::from_slice::<Message>(&frame).unwrap() {
                Message::Request(r) => {
                    assert_eq!(r.method, plugin_methods::MATCH_QUERY);
                    r.id
                }
                other => panic!("expected match_query Request, got {other:?}"),
            };
            let _ = seen_tx.send(req_id.clone());

            let cancel =
                tokio::time::timeout(Duration::from_millis(300), read_frame(&mut plugin_rx))
                    .await
                    .expect("drop match_query Future 后必须发出 $/cancelRequest")
                    .unwrap();
            match serde_json::from_slice::<Message>(&cancel).unwrap() {
                Message::Notification(n) => {
                    assert_eq!(n.method, cancel_methods::CANCEL_REQUEST);
                    let params: CancelRequestParams =
                        hare_plugin_protocol::parse_raw(n.params.as_deref()).unwrap();
                    assert_eq!(params.id, req_id);
                }
                other => panic!("expected $/cancelRequest, got {other:?}"),
            }
        });

        tokio::select! {
            _ = comp.match_query("hello world", &[]) => panic!("match_query should remain pending"),
            res = tokio::time::timeout(Duration::from_secs(2), seen_rx) => {
                res.expect("match_query request must arrive").unwrap();
            }
        }
        server.await.unwrap();
    }

    #[tokio::test]
    async fn remote_engine_resyncs_on_version_mismatch_and_filters_nan_scores() {
        use tokio::io::AsyncWriteExt;

        let (client, mut plugin_rx, mut plugin_tx) = connected_client();
        let engine = RemoteComponent::new(
            "com.example.engine".into(),
            "Remote Engine".into(),
            String::new(),
            ComponentType::SearchEngine,
            10,
            client,
            Vec::new(),
            serde_json::Value::Null,
            Vec::new(),
            true,
            RemoteComponentKind::SearchEngine,
        );

        let index = hare_plugin_api::CandidateIndex {
            version: 2,
            entries: vec![
                hare_plugin_api::CandidateIndexEntry {
                    id: 1,
                    name: "Alpha".into(),
                    target: hare_plugin_api::ExecutionTarget::Path("C:\\alpha.exe".into()),
                    keywords: vec!["alpha".into()],
                    bias: 0.0,
                },
                hare_plugin_api::CandidateIndexEntry {
                    id: 2,
                    name: "Beta".into(),
                    target: hare_plugin_api::ExecutionTarget::Path("C:\\beta.exe".into()),
                    keywords: vec!["beta".into()],
                    bias: 0.0,
                },
                hare_plugin_api::CandidateIndexEntry {
                    id: 3,
                    name: "Gamma".into(),
                    target: hare_plugin_api::ExecutionTarget::Path("C:\\gamma.exe".into()),
                    keywords: vec!["gamma".into()],
                    bias: 1.5,
                },
            ],
        };

        let server = tokio::spawn(async move {
            // 1. 首次收到 plugin/calculate_scores(cacheVersion=2) → 回 CACHE_VERSION_MISMATCH(-32007)
            let f1 = tokio::time::timeout(Duration::from_secs(2), read_frame(&mut plugin_rx))
                .await
                .unwrap()
                .unwrap();
            let req1 = match serde_json::from_slice::<Message>(&f1).unwrap() {
                Message::Request(r) => r,
                other => panic!("expected Request, got {other:?}"),
            };
            assert_eq!(req1.method, plugin_methods::CALCULATE_SCORES);
            let p1: CalculateScoresParams =
                hare_plugin_protocol::parse_raw(req1.params.as_deref()).unwrap();
            assert_eq!(p1.component_id, "com.example.engine");
            assert_eq!(p1.cache_version, 2);
            assert_eq!(p1.query, "gam");

            let mismatch = Response::err(
                req1.id,
                JsonRpcError::new(codes::CACHE_VERSION_MISMATCH, "stale cache"),
            );
            write_frame(&mut plugin_tx, &serde_json::to_vec(&mismatch).unwrap())
                .await
                .unwrap();
            plugin_tx.flush().await.unwrap();

            // 2. 宿主必须自动补发 plugin/sync_candidates(version=2)
            let f2 = tokio::time::timeout(Duration::from_secs(2), read_frame(&mut plugin_rx))
                .await
                .unwrap()
                .unwrap();
            let req2 = match serde_json::from_slice::<Message>(&f2).unwrap() {
                Message::Request(r) => r,
                other => panic!("expected Request, got {other:?}"),
            };
            assert_eq!(req2.method, plugin_methods::SYNC_CANDIDATES);
            let sync_params: SyncCandidatesParams =
                hare_plugin_protocol::parse_raw(req2.params.as_deref()).unwrap();
            assert_eq!(sync_params.version, 2);
            assert_eq!(sync_params.chunk_index, 0);
            assert_eq!(sync_params.total_chunks, 1);
            assert_eq!(sync_params.entries.len(), 3);
            write_frame(
                &mut plugin_tx,
                &serde_json::to_vec(&Response::ok(req2.id, None)).unwrap(),
            )
            .await
            .unwrap();
            plugin_tx.flush().await.unwrap();

            // 3. 宿主重发 plugin/calculate_scores(cacheVersion=2) → 返回含 NaN 与 INFINITY 的分数
            let f3 = tokio::time::timeout(Duration::from_secs(2), read_frame(&mut plugin_rx))
                .await
                .unwrap()
                .unwrap();
            let req3 = match serde_json::from_slice::<Message>(&f3).unwrap() {
                Message::Request(r) => r,
                other => panic!("expected Request, got {other:?}"),
            };
            assert_eq!(req3.method, plugin_methods::CALCULATE_SCORES);
            let p3: CalculateScoresParams =
                hare_plugin_protocol::parse_raw(req3.params.as_deref()).unwrap();
            assert_eq!(p3.cache_version, 2);

            let mixed_scores = vec![
                ScoredCandidate {
                    candidate_id: 1,
                    score: f64::NAN,
                    detailed_score: Vec::new(),
                },
                ScoredCandidate {
                    candidate_id: 2,
                    score: f64::INFINITY,
                    detailed_score: Vec::new(),
                },
                ScoredCandidate {
                    candidate_id: 3,
                    score: 42.0,
                    detailed_score: Vec::new(),
                },
            ];
            let resp3 = Response::with_result(req3.id, &mixed_scores).unwrap();
            write_frame(&mut plugin_tx, &serde_json::to_vec(&resp3).unwrap())
                .await
                .unwrap();
            plugin_tx.flush().await.unwrap();
        });

        let scores = engine.calculate_scores(&index, "gam").await;
        server.await.unwrap();
        assert_eq!(scores.len(), 1, "NaN 与 INFINITY 条目必须被过滤");
        assert_eq!(scores[0].candidate_id, 3);
        assert_eq!(scores[0].score, 42.0);
    }

    #[tokio::test]
    async fn sync_candidates_chunks_large_index_at_2000_entries_per_frame() {
        use tokio::io::AsyncWriteExt;

        let (client, mut plugin_rx, mut plugin_tx) = connected_client();
        let engine = RemoteComponent::new(
            "com.example.chunk".into(),
            "Chunk Engine".into(),
            String::new(),
            ComponentType::SearchEngine,
            10,
            client,
            Vec::new(),
            serde_json::Value::Null,
            Vec::new(),
            true,
            RemoteComponentKind::SearchEngine,
        );

        let entries: Vec<hare_plugin_api::CandidateIndexEntry> = (1..=5_000u64)
            .map(|i| hare_plugin_api::CandidateIndexEntry {
                id: i,
                name: format!("App {i}"),
                target: hare_plugin_api::ExecutionTarget::Path(format!("C:\\apps\\app{i}.exe")),
                keywords: vec![format!("app{i}")],
                bias: 0.0,
            })
            .collect();
        let index = hare_plugin_api::CandidateIndex {
            version: 7,
            entries,
        };

        let server = tokio::spawn(async move {
            let mut received_chunks = Vec::new();
            for expected_idx in 0..3u32 {
                let frame =
                    tokio::time::timeout(Duration::from_secs(2), read_frame(&mut plugin_rx))
                        .await
                        .unwrap()
                        .unwrap();
                let req = match serde_json::from_slice::<Message>(&frame).unwrap() {
                    Message::Request(r) => r,
                    other => panic!("expected Request, got {other:?}"),
                };
                assert_eq!(req.method, plugin_methods::SYNC_CANDIDATES);
                let params: SyncCandidatesParams =
                    hare_plugin_protocol::parse_raw(req.params.as_deref()).unwrap();
                assert_eq!(params.version, 7);
                assert_eq!(params.chunk_index, expected_idx);
                assert_eq!(params.total_chunks, 3);
                received_chunks.push(params);

                write_frame(
                    &mut plugin_tx,
                    &serde_json::to_vec(&Response::ok(req.id, None)).unwrap(),
                )
                .await
                .unwrap();
                plugin_tx.flush().await.unwrap();
            }
            assert_eq!(received_chunks[0].entries.len(), 2_000);
            assert_eq!(received_chunks[1].entries.len(), 2_000);
            assert_eq!(received_chunks[2].entries.len(), 1_000);
            received_chunks
        });

        engine.sync_candidates(&index).await.unwrap();
        let chunks = server.await.unwrap();
        let assembled: Vec<hare_plugin_api::CandidateIndexEntry> =
            chunks.into_iter().flat_map(|c| c.entries).collect();
        assert_eq!(assembled.len(), 5_000);
        assert_eq!(assembled[0].id, 1);
        assert_eq!(assembled[4_999].id, 5_000);
    }

    /// 验证远端 `SearchEngine` 连续超时后触发熔断器短路热路径 RPC，冷却期满半开探测成功后恢复。
    #[tokio::test]
    async fn remote_engine_trips_circuit_breaker_on_timeouts_and_recovers_after_cooldown() {
        use tokio::io::AsyncWriteExt;

        let (client, mut plugin_rx, mut plugin_tx) = connected_client();
        let engine = RemoteComponent::new(
            "com.example.slow.engine".into(),
            "Slow Engine".into(),
            String::new(),
            ComponentType::SearchEngine,
            10,
            client,
            Vec::new(),
            serde_json::Value::Null,
            Vec::new(),
            true,
            RemoteComponentKind::SearchEngine,
        )
        .with_search_resilience_for_test(
            Duration::from_millis(35),
            3,
            Duration::from_millis(40),
        );

        let index = CandidateIndex {
            version: 1,
            entries: vec![hare_plugin_api::CandidateIndexEntry {
                id: 1,
                name: "Item".into(),
                target: hare_plugin_api::ExecutionTarget::Path("C:\\item.exe".into()),
                keywords: vec!["item".into()],
                bias: 0.0,
            }],
        };

        let server = tokio::spawn(async move {
            // 前 3 次 calculate_scores 故意超过 35ms 不响应（读到请求 + $/cancelRequest 通知）
            for _ in 0..3 {
                let frame =
                    tokio::time::timeout(Duration::from_secs(2), read_frame(&mut plugin_rx))
                        .await
                        .unwrap()
                        .unwrap();
                match serde_json::from_slice::<Message>(&frame).unwrap() {
                    Message::Request(r) => assert_eq!(r.method, plugin_methods::CALCULATE_SCORES),
                    other => panic!("expected calculate_scores Request, got {other:?}"),
                }
                let cancel =
                    tokio::time::timeout(Duration::from_millis(300), read_frame(&mut plugin_rx))
                        .await
                        .expect("timeout must emit $/cancelRequest")
                        .unwrap();
                assert!(matches!(
                    serde_json::from_slice::<Message>(&cancel).unwrap(),
                    Message::Notification(n) if n.method == hare_plugin_protocol::methods::cancel::CANCEL_REQUEST
                ));
            }

            // 熔断期内的调用不得发送任何 RPC；冷却期满后第 4 次半开探测应正常送达并恢复
            let probe_frame =
                tokio::time::timeout(Duration::from_secs(2), read_frame(&mut plugin_rx))
                    .await
                    .unwrap()
                    .unwrap();
            let req = match serde_json::from_slice::<Message>(&probe_frame).unwrap() {
                Message::Request(r) => {
                    assert_eq!(r.method, plugin_methods::CALCULATE_SCORES);
                    r
                }
                other => panic!("expected half-open probe Request, got {other:?}"),
            };
            let ok_scores = vec![ScoredCandidate {
                candidate_id: 1,
                score: 88.0,
                detailed_score: Vec::new(),
            }];
            write_frame(
                &mut plugin_tx,
                &serde_json::to_vec(&Response::with_result(req.id, &ok_scores).unwrap()).unwrap(),
            )
            .await
            .unwrap();
            plugin_tx.flush().await.unwrap();
        });

        for _ in 0..3 {
            assert!(engine.calculate_scores(&index, "item").await.is_empty());
        }
        assert!(
            engine
                .search_circuit_breaker
                .is_open("com.example.slow.engine")
        );

        // 熔断冷却期内立即短路返回空，不发 RPC
        let started = std::time::Instant::now();
        assert!(engine.calculate_scores(&index, "item").await.is_empty());
        assert!(started.elapsed() < Duration::from_millis(20));

        // 冷却期满放行半开探测，成功后恢复闭合
        tokio::time::sleep(Duration::from_millis(50)).await;
        let recovered = engine.calculate_scores(&index, "item").await;
        assert_eq!(recovered.len(), 1);
        assert_eq!(recovered[0].score, 88.0);
        assert!(
            !engine
                .search_circuit_breaker
                .is_open("com.example.slow.engine")
        );

        server.await.unwrap();
    }

    /// 验证 `ScoreBooster::boost` 与 `record` 的版本失配重同步、`NaN` 过滤与同进程 `sync_candidates` 去重。
    #[tokio::test]
    async fn remote_booster_resyncs_filters_nan_and_dedups_process_sync() {
        use tokio::io::AsyncWriteExt;

        let (client, mut plugin_rx, mut plugin_tx) = connected_client();
        let engine = RemoteComponent::new(
            "com.example.shared.engine".into(),
            "Engine".into(),
            String::new(),
            ComponentType::SearchEngine,
            10,
            Arc::clone(&client),
            Vec::new(),
            serde_json::Value::Null,
            Vec::new(),
            true,
            RemoteComponentKind::SearchEngine,
        );
        let booster = RemoteComponent::new(
            "com.example.shared.booster".into(),
            "Booster".into(),
            String::new(),
            ComponentType::ScoreBooster,
            10,
            client,
            Vec::new(),
            serde_json::Value::Null,
            Vec::new(),
            true,
            RemoteComponentKind::ScoreBooster,
        );

        let index = CandidateIndex {
            version: 5,
            entries: vec![
                hare_plugin_api::CandidateIndexEntry {
                    id: 1,
                    name: "One".into(),
                    target: hare_plugin_api::ExecutionTarget::Path("C:\\one.exe".into()),
                    keywords: vec!["one".into()],
                    bias: 0.0,
                },
                hare_plugin_api::CandidateIndexEntry {
                    id: 2,
                    name: "Two".into(),
                    target: hare_plugin_api::ExecutionTarget::Path("C:\\two.exe".into()),
                    keywords: vec!["two".into()],
                    bias: 0.0,
                },
            ],
        };

        let server = tokio::spawn(async move {
            // 1. 同进程 engine + booster 先后调用 sync_candidates(version=5)：只会收到 1 次 sync_candidates
            let f_sync = tokio::time::timeout(Duration::from_secs(2), read_frame(&mut plugin_rx))
                .await
                .unwrap()
                .unwrap();
            let req_sync = match serde_json::from_slice::<Message>(&f_sync).unwrap() {
                Message::Request(r) => r,
                other => panic!("expected SYNC_CANDIDATES, got {other:?}"),
            };
            assert_eq!(req_sync.method, plugin_methods::SYNC_CANDIDATES);
            write_frame(
                &mut plugin_tx,
                &serde_json::to_vec(&Response::ok(req_sync.id, None)).unwrap(),
            )
            .await
            .unwrap();
            plugin_tx.flush().await.unwrap();

            // 2. boost 首次返回 CACHE_VERSION_MISMATCH → 自动补发 sync_candidates → 重试返回含 NaN 分数
            let f_boost1 = tokio::time::timeout(Duration::from_secs(2), read_frame(&mut plugin_rx))
                .await
                .unwrap()
                .unwrap();
            let req_boost1 = match serde_json::from_slice::<Message>(&f_boost1).unwrap() {
                Message::Request(r) => r,
                other => panic!("expected BOOSTER_BOOST, got {other:?}"),
            };
            assert_eq!(req_boost1.method, plugin_methods::BOOSTER_BOOST);
            write_frame(
                &mut plugin_tx,
                &serde_json::to_vec(&Response::err(
                    req_boost1.id,
                    JsonRpcError::new(codes::CACHE_VERSION_MISMATCH, "resync"),
                ))
                .unwrap(),
            )
            .await
            .unwrap();
            plugin_tx.flush().await.unwrap();

            let f_resync = tokio::time::timeout(Duration::from_secs(2), read_frame(&mut plugin_rx))
                .await
                .unwrap()
                .unwrap();
            let req_resync = match serde_json::from_slice::<Message>(&f_resync).unwrap() {
                Message::Request(r) => r,
                other => panic!("expected SYNC_CANDIDATES retry, got {other:?}"),
            };
            assert_eq!(req_resync.method, plugin_methods::SYNC_CANDIDATES);
            write_frame(
                &mut plugin_tx,
                &serde_json::to_vec(&Response::ok(req_resync.id, None)).unwrap(),
            )
            .await
            .unwrap();
            plugin_tx.flush().await.unwrap();

            let f_boost2 = tokio::time::timeout(Duration::from_secs(2), read_frame(&mut plugin_rx))
                .await
                .unwrap()
                .unwrap();
            let req_boost2 = match serde_json::from_slice::<Message>(&f_boost2).unwrap() {
                Message::Request(r) => r,
                other => panic!("expected BOOSTER_BOOST retry, got {other:?}"),
            };
            let boosted_resp = vec![
                ScoredCandidate {
                    candidate_id: 1,
                    score: f64::NAN,
                    detailed_score: Vec::new(),
                },
                ScoredCandidate {
                    candidate_id: 2,
                    score: 18.0,
                    detailed_score: Vec::new(),
                },
            ];
            write_frame(
                &mut plugin_tx,
                &serde_json::to_vec(&Response::with_result(req_boost2.id, &boosted_resp).unwrap())
                    .unwrap(),
            )
            .await
            .unwrap();
            plugin_tx.flush().await.unwrap();

            // 3. booster_record 仅传 cacheVersion + candidateId + query
            let f_rec = tokio::time::timeout(Duration::from_secs(2), read_frame(&mut plugin_rx))
                .await
                .unwrap()
                .unwrap();
            let req_rec = match serde_json::from_slice::<Message>(&f_rec).unwrap() {
                Message::Request(r) => r,
                other => panic!("expected BOOSTER_RECORD, got {other:?}"),
            };
            assert_eq!(req_rec.method, plugin_methods::BOOSTER_RECORD);
            let rec_params: BoosterRecordParams =
                hare_plugin_protocol::parse_raw(req_rec.params.as_deref()).unwrap();
            assert_eq!(rec_params.cache_version, 5);
            assert_eq!(rec_params.candidate_id, 2);
            assert_eq!(rec_params.query, "two");
            write_frame(
                &mut plugin_tx,
                &serde_json::to_vec(&Response::ok(req_rec.id, None)).unwrap(),
            )
            .await
            .unwrap();
            plugin_tx.flush().await.unwrap();
        });

        engine.sync_candidates(&index).await.unwrap();
        // 同进程 booster 对同版本再调用应直接命中去重
        booster.sync_candidates(&index).await.unwrap();

        let mut scored = vec![
            ScoredCandidate {
                candidate_id: 1,
                score: 10.0,
                detailed_score: Vec::new(),
            },
            ScoredCandidate {
                candidate_id: 2,
                score: 9.0,
                detailed_score: Vec::new(),
            },
        ];
        ScoreBooster::boost(&booster, &mut scored, &index, "two").await;
        assert_eq!(scored.len(), 1);
        assert_eq!(scored[0].candidate_id, 2);
        assert_eq!(scored[0].score, 18.0);

        ScoreBooster::record(&booster, 2, &index, "two").await;
        server.await.unwrap();
    }

    /// 验证旧版 `CandidateIndex` 快照在已有更高版本同步后遇到 `CACHE_VERSION_MISMATCH` 时：
    /// 不得重传旧版分片、不得回退进程内 `synced_version`、也不得发起注定失败的重试请求。
    #[tokio::test]
    async fn stale_snapshot_mismatch_does_not_regress_version_or_resend_chunks() {
        use std::sync::atomic::AtomicUsize;
        use tokio::io::AsyncWriteExt;

        let (client, mut plugin_rx, mut plugin_tx) = connected_client();
        let engine = RemoteComponent::new(
            "com.example.monotonic.engine".into(),
            "Monotonic Engine".into(),
            String::new(),
            ComponentType::SearchEngine,
            10,
            Arc::clone(&client),
            Vec::new(),
            serde_json::Value::Null,
            Vec::new(),
            true,
            RemoteComponentKind::SearchEngine,
        );
        let booster = RemoteComponent::new(
            "com.example.monotonic.booster".into(),
            "Monotonic Booster".into(),
            String::new(),
            ComponentType::ScoreBooster,
            10,
            Arc::clone(&client),
            Vec::new(),
            serde_json::Value::Null,
            Vec::new(),
            true,
            RemoteComponentKind::ScoreBooster,
        );

        let index_v9 = CandidateIndex {
            version: 9,
            entries: vec![hare_plugin_api::CandidateIndexEntry {
                id: 1,
                name: "Old".into(),
                target: hare_plugin_api::ExecutionTarget::Path("C:\\old.exe".into()),
                keywords: vec!["old".into()],
                bias: 0.0,
            }],
        };
        let index_v10 = CandidateIndex {
            version: 10,
            entries: vec![hare_plugin_api::CandidateIndexEntry {
                id: 1,
                name: "New".into(),
                target: hare_plugin_api::ExecutionTarget::Path("C:\\new.exe".into()),
                keywords: vec!["new".into()],
                bias: 0.0,
            }],
        };

        let sync_v9_count = Arc::new(AtomicUsize::new(0));
        let sync_v10_count = Arc::new(AtomicUsize::new(0));
        let calc_v9_count = Arc::new(AtomicUsize::new(0));
        let record_v9_count = Arc::new(AtomicUsize::new(0));

        let sync_v9_s = Arc::clone(&sync_v9_count);
        let sync_v10_s = Arc::clone(&sync_v10_count);
        let calc_v9_s = Arc::clone(&calc_v9_count);
        let record_v9_s = Arc::clone(&record_v9_count);

        let server = tokio::spawn(async move {
            while let Ok(frame) = read_frame(&mut plugin_rx).await {
                let req = match serde_json::from_slice::<Message>(&frame).unwrap() {
                    Message::Request(r) => r,
                    other => panic!("expected Request, got {other:?}"),
                };
                match req.method.as_str() {
                    plugin_methods::SYNC_CANDIDATES => {
                        let p: SyncCandidatesParams =
                            hare_plugin_protocol::parse_raw(req.params.as_deref()).unwrap();
                        if p.version == 9 {
                            sync_v9_s.fetch_add(1, Ordering::SeqCst);
                        } else if p.version == 10 {
                            sync_v10_s.fetch_add(1, Ordering::SeqCst);
                        }
                        write_frame(
                            &mut plugin_tx,
                            &serde_json::to_vec(&Response::ok(req.id, None)).unwrap(),
                        )
                        .await
                        .unwrap();
                        plugin_tx.flush().await.unwrap();
                    }
                    plugin_methods::CALCULATE_SCORES => {
                        let p: CalculateScoresParams =
                            hare_plugin_protocol::parse_raw(req.params.as_deref()).unwrap();
                        assert_eq!(p.cache_version, 9);
                        calc_v9_s.fetch_add(1, Ordering::SeqCst);
                        write_frame(
                            &mut plugin_tx,
                            &serde_json::to_vec(&Response::err(
                                req.id,
                                JsonRpcError::new(
                                    codes::CACHE_VERSION_MISMATCH,
                                    "already at version 10",
                                ),
                            ))
                            .unwrap(),
                        )
                        .await
                        .unwrap();
                        plugin_tx.flush().await.unwrap();
                    }
                    plugin_methods::BOOSTER_RECORD => {
                        let p: BoosterRecordParams =
                            hare_plugin_protocol::parse_raw(req.params.as_deref()).unwrap();
                        assert_eq!(p.cache_version, 9);
                        record_v9_s.fetch_add(1, Ordering::SeqCst);
                        write_frame(
                            &mut plugin_tx,
                            &serde_json::to_vec(&Response::err(
                                req.id,
                                JsonRpcError::new(
                                    codes::CACHE_VERSION_MISMATCH,
                                    "already at version 10",
                                ),
                            ))
                            .unwrap(),
                        )
                        .await
                        .unwrap();
                        plugin_tx.flush().await.unwrap();
                    }
                    other => panic!("unexpected RPC: {other}"),
                }
            }
        });

        // 1. 先同步最新版本 v10
        engine.sync_candidates(&index_v10).await.unwrap();
        assert_eq!(sync_v10_count.load(Ordering::SeqCst), 1);

        // 2. 持有过期快照 v9 的查询与确认先后触发 -32007：
        //    不得重传 v9、不得重试 v9、也不得回退宿主侧已同步版本 10
        let stale_scores = engine.calculate_scores(&index_v9, "old").await;
        assert!(stale_scores.is_empty());
        ScoreBooster::record(&booster, 1, &index_v9, "old").await;

        assert_eq!(
            sync_v9_count.load(Ordering::SeqCst),
            0,
            "不得下发过期 v9 分片"
        );
        assert_eq!(
            calc_v9_count.load(Ordering::SeqCst),
            1,
            "不得对过期 v9 发起无效重试"
        );
        assert_eq!(
            record_v9_count.load(Ordering::SeqCst),
            1,
            "不得对过期 v9 发起无效 record 重试"
        );

        // 3. 验证进程级 synced_version 仍保持为 10（v9 与 v10 调用 sync_candidates 均不再重发）
        engine.sync_candidates(&index_v9).await.unwrap();
        engine.sync_candidates(&index_v10).await.unwrap();
        assert_eq!(sync_v9_count.load(Ordering::SeqCst), 0);
        assert_eq!(sync_v10_count.load(Ordering::SeqCst), 1);
        assert!(
            !engine
                .search_circuit_breaker
                .is_open("com.example.monotonic.engine")
        );

        client.close_transport();
        let _ = tokio::time::timeout(Duration::from_secs(1), server).await;
    }

    /// 验证多个并发请求同时遭遇 `CACHE_VERSION_MISMATCH` 时，经 sync_lock + sync_epoch 去重：
    /// 全量分片仅发送一轮（不会发生 N 次惊群重传），其余并发等待方直接复用已同步索引重试成功。
    #[tokio::test]
    async fn concurrent_mismatch_resyncs_coalesce_without_stampede() {
        use std::sync::atomic::AtomicUsize;
        use tokio::io::AsyncWriteExt;

        let (client, mut plugin_rx, mut plugin_tx) = connected_client();
        let engine = Arc::new(RemoteComponent::new(
            "com.example.stampede.engine".into(),
            "Stampede Engine".into(),
            String::new(),
            ComponentType::SearchEngine,
            10,
            Arc::clone(&client),
            Vec::new(),
            serde_json::Value::Null,
            Vec::new(),
            true,
            RemoteComponentKind::SearchEngine,
        ));

        let entries: Vec<hare_plugin_api::CandidateIndexEntry> = (1..=2_500u64)
            .map(|i| hare_plugin_api::CandidateIndexEntry {
                id: i,
                name: format!("App {i}"),
                target: hare_plugin_api::ExecutionTarget::Path(format!("C:\\app{i}.exe")),
                keywords: vec![format!("app{i}")],
                bias: 0.0,
            })
            .collect();
        let index = Arc::new(CandidateIndex {
            version: 3,
            entries,
        });

        let sync_frame_count = Arc::new(AtomicUsize::new(0));
        let retry_calc_count = Arc::new(AtomicUsize::new(0));
        let sync_frame_s = Arc::clone(&sync_frame_count);
        let retry_calc_s = Arc::clone(&retry_calc_count);

        let server = tokio::spawn(async move {
            // 1. 故意先收齐全部 4 个并发首调 calculate_scores 再统一回 -32007，
            //    确保 4 个任务在任何 sync_candidates 开始前同时采样到 epoch_before=0 并全部走进失配路径。
            let mut initial_ids = Vec::with_capacity(4);
            for _ in 0..4 {
                let frame =
                    tokio::time::timeout(Duration::from_secs(2), read_frame(&mut plugin_rx))
                        .await
                        .unwrap()
                        .unwrap();
                let req = match serde_json::from_slice::<Message>(&frame).unwrap() {
                    Message::Request(r) => r,
                    other => panic!("expected initial CALCULATE_SCORES, got {other:?}"),
                };
                assert_eq!(req.method, plugin_methods::CALCULATE_SCORES);
                initial_ids.push(req.id);
            }
            for id in initial_ids {
                write_frame(
                    &mut plugin_tx,
                    &serde_json::to_vec(&Response::err(
                        id,
                        JsonRpcError::new(codes::CACHE_VERSION_MISMATCH, "need sync"),
                    ))
                    .unwrap(),
                )
                .await
                .unwrap();
            }
            plugin_tx.flush().await.unwrap();

            // 2. 随后只允许收到 1 轮分片同步（2,500 条 = 2 片）与 4 次重试 calculate_scores
            let mut synced_v3 = false;
            while retry_calc_s.load(Ordering::SeqCst) < 4 {
                let frame =
                    tokio::time::timeout(Duration::from_secs(2), read_frame(&mut plugin_rx))
                        .await
                        .unwrap()
                        .unwrap();
                let req = match serde_json::from_slice::<Message>(&frame).unwrap() {
                    Message::Request(r) => r,
                    other => panic!("expected Request, got {other:?}"),
                };
                match req.method.as_str() {
                    plugin_methods::SYNC_CANDIDATES => {
                        let p: SyncCandidatesParams =
                            hare_plugin_protocol::parse_raw(req.params.as_deref()).unwrap();
                        assert_eq!(p.version, 3);
                        assert_eq!(p.total_chunks, 2);
                        let n = sync_frame_s.fetch_add(1, Ordering::SeqCst) + 1;
                        if p.chunk_index + 1 == p.total_chunks {
                            synced_v3 = true;
                        }
                        assert!(
                            n <= 2,
                            "并发失配禁止惊群重传：收到第 {n} 个 sync_candidates 分片"
                        );
                        write_frame(
                            &mut plugin_tx,
                            &serde_json::to_vec(&Response::ok(req.id, None)).unwrap(),
                        )
                        .await
                        .unwrap();
                        plugin_tx.flush().await.unwrap();
                    }
                    plugin_methods::CALCULATE_SCORES => {
                        assert!(synced_v3, "必须先完成全部分片同步再发起重试");
                        let p: CalculateScoresParams =
                            hare_plugin_protocol::parse_raw(req.params.as_deref()).unwrap();
                        assert_eq!(p.cache_version, 3);
                        retry_calc_s.fetch_add(1, Ordering::SeqCst);
                        let ok = vec![ScoredCandidate {
                            candidate_id: 1,
                            score: 77.0,
                            detailed_score: Vec::new(),
                        }];
                        write_frame(
                            &mut plugin_tx,
                            &serde_json::to_vec(&Response::with_result(req.id, &ok).unwrap())
                                .unwrap(),
                        )
                        .await
                        .unwrap();
                        plugin_tx.flush().await.unwrap();
                    }
                    other => panic!("unexpected RPC: {other}"),
                }
            }
        });

        let results = futures_util::future::join_all((0..4).map(|i| {
            let engine = Arc::clone(&engine);
            let index = Arc::clone(&index);
            async move { engine.calculate_scores(&index, &format!("q{i}")).await }
        }))
        .await;

        server.await.unwrap();
        assert_eq!(
            sync_frame_count.load(Ordering::SeqCst),
            2,
            "4 路并发失配应折叠为恰好 1 轮同步（2 个分片）"
        );
        assert_eq!(retry_calc_count.load(Ordering::SeqCst), 4);
        for res in results {
            assert_eq!(res.len(), 1);
            assert_eq!(res[0].score, 77.0);
        }
    }

    /// 验证 `RemoteComponent::optimize_batch`：
    /// 1. 空输入零 RPC；
    /// 2. 超过 256 条时按 256 分片；
    /// 3. 单批 RPC 错误或返回长度不匹配时，仅该批降级为空集合且其余分片与索引对齐不受影响。
    #[tokio::test]
    async fn remote_keyword_optimize_batch_chunks_at_256_and_degrades_on_failure_or_mismatch() {
        use tokio::io::AsyncWriteExt;

        let (client, mut plugin_rx, mut plugin_tx) = connected_client();
        let optimizer = RemoteComponent::new(
            "com.example.opt".into(),
            "Remote Opt".into(),
            String::new(),
            ComponentType::KeywordOptimizer,
            20,
            client,
            Vec::new(),
            serde_json::Value::Null,
            Vec::new(),
            true,
            RemoteComponentKind::KeywordOptimizer {
                info: RwLock::new(KeywordOptimizerInfo {
                    input_source: KeywordInputSource::NormalizedBase,
                    priority: 20,
                }),
            },
        );

        assert!(optimizer.optimize_batch(&[]).await.is_empty());

        let keywords: Vec<String> = (0..300).map(|i| format!("kw-{i}")).collect();

        let server = tokio::spawn(async move {
            // 第一轮 300 条：第 1 批 (256) 返回 RPC 错误，第 2 批 (44) 正常返回
            let f1 = tokio::time::timeout(Duration::from_secs(2), read_frame(&mut plugin_rx))
                .await
                .unwrap()
                .unwrap();
            let req1 = match serde_json::from_slice::<Message>(&f1).unwrap() {
                Message::Request(r) => r,
                other => panic!("expected Request, got {other:?}"),
            };
            assert_eq!(req1.method, plugin_methods::KEYWORD_OPTIMIZE_BATCH);
            let p1: KeywordOptimizeBatchParams =
                hare_plugin_protocol::parse_raw(req1.params.as_deref()).unwrap();
            assert_eq!(p1.component_id, "com.example.opt");
            assert_eq!(p1.keywords.len(), 256);
            assert_eq!(p1.keywords[0], "kw-0");
            assert_eq!(p1.keywords[255], "kw-255");
            write_frame(
                &mut plugin_tx,
                &serde_json::to_vec(&Response::err(
                    req1.id,
                    JsonRpcError::new(codes::INTERNAL_ERROR, "batch 1 failed"),
                ))
                .unwrap(),
            )
            .await
            .unwrap();
            plugin_tx.flush().await.unwrap();

            let f2 = tokio::time::timeout(Duration::from_secs(2), read_frame(&mut plugin_rx))
                .await
                .unwrap()
                .unwrap();
            let req2 = match serde_json::from_slice::<Message>(&f2).unwrap() {
                Message::Request(r) => r,
                other => panic!("expected Request, got {other:?}"),
            };
            assert_eq!(req2.method, plugin_methods::KEYWORD_OPTIMIZE_BATCH);
            let p2: KeywordOptimizeBatchParams =
                hare_plugin_protocol::parse_raw(req2.params.as_deref()).unwrap();
            assert_eq!(p2.keywords.len(), 44);
            assert_eq!(p2.keywords[0], "kw-256");
            assert_eq!(p2.keywords[43], "kw-299");
            let ok2: Vec<Vec<String>> = p2
                .keywords
                .iter()
                .map(|k| vec![format!("{k}-ok")])
                .collect();
            write_frame(
                &mut plugin_tx,
                &serde_json::to_vec(&Response::with_result(req2.id, &ok2).unwrap()).unwrap(),
            )
            .await
            .unwrap();
            plugin_tx.flush().await.unwrap();

            // 第二轮 300 条：第 1 批 (256) 返回长度不匹配（1 条），第 2 批 (44) 正常返回
            let f3 = tokio::time::timeout(Duration::from_secs(2), read_frame(&mut plugin_rx))
                .await
                .unwrap()
                .unwrap();
            let req3 = match serde_json::from_slice::<Message>(&f3).unwrap() {
                Message::Request(r) => r,
                other => panic!("expected Request, got {other:?}"),
            };
            let mismatch = vec![vec!["wrong-len".to_string()]];
            write_frame(
                &mut plugin_tx,
                &serde_json::to_vec(&Response::with_result(req3.id, &mismatch).unwrap()).unwrap(),
            )
            .await
            .unwrap();
            plugin_tx.flush().await.unwrap();

            let f4 = tokio::time::timeout(Duration::from_secs(2), read_frame(&mut plugin_rx))
                .await
                .unwrap()
                .unwrap();
            let req4 = match serde_json::from_slice::<Message>(&f4).unwrap() {
                Message::Request(r) => r,
                other => panic!("expected Request, got {other:?}"),
            };
            let p4: KeywordOptimizeBatchParams =
                hare_plugin_protocol::parse_raw(req4.params.as_deref()).unwrap();
            let ok4: Vec<Vec<String>> = p4
                .keywords
                .iter()
                .map(|k| vec![format!("{k}-round2")])
                .collect();
            write_frame(
                &mut plugin_tx,
                &serde_json::to_vec(&Response::with_result(req4.id, &ok4).unwrap()).unwrap(),
            )
            .await
            .unwrap();
            plugin_tx.flush().await.unwrap();
        });

        let res1 = optimizer.optimize_batch(&keywords).await;
        assert_eq!(res1.len(), 300);
        assert!(res1[..256].iter().all(|v| v.is_empty()));
        assert_eq!(res1[256], vec!["kw-256-ok"]);
        assert_eq!(res1[299], vec!["kw-299-ok"]);

        let res2 = optimizer.optimize_batch(&keywords).await;
        assert_eq!(res2.len(), 300);
        assert!(res2[..256].iter().all(|v| v.is_empty()));
        assert_eq!(res2[256], vec!["kw-256-round2"]);
        assert_eq!(res2[299], vec!["kw-299-round2"]);

        server.await.unwrap();
    }

    /// 验证 `RemoteComponent::inject_keywords_batch` 的 256 分片、RPC 失败及长度不匹配降级。
    #[tokio::test]
    async fn remote_keyword_inject_batch_chunks_at_256_and_degrades_on_failure_or_mismatch() {
        use hare_plugin_api::ExecutionTarget;
        use hare_plugin_api::services::IconRequest;
        use tokio::io::AsyncWriteExt;

        let (client, mut plugin_rx, mut plugin_tx) = connected_client();
        let injector = RemoteComponent::new(
            "com.example.inj".into(),
            "Remote Inj".into(),
            String::new(),
            ComponentType::KeywordInjector,
            50,
            client,
            Vec::new(),
            serde_json::Value::Null,
            Vec::new(),
            true,
            RemoteComponentKind::KeywordInjector,
        );

        assert!(injector.inject_keywords_batch(&[]).await.is_empty());

        let candidates: Vec<SearchCandidate> = (0..300)
            .map(|i| SearchCandidate {
                id: i as u64,
                name: format!("App-{i}"),
                icon: IconRequest::Path(String::new()),
                target: ExecutionTarget::Path(format!("C:\\app-{i}.exe")),
                keywords: vec![format!("k-{i}")],
                bias: 0.0,
                trigger_keywords: Vec::new(),
            })
            .collect();

        let server = tokio::spawn(async move {
            // 第一轮 300 条：第 1 批 (256) 成功，第 2 批 (44) 返回 RPC 错误
            let f1 = tokio::time::timeout(Duration::from_secs(2), read_frame(&mut plugin_rx))
                .await
                .unwrap()
                .unwrap();
            let req1 = match serde_json::from_slice::<Message>(&f1).unwrap() {
                Message::Request(r) => r,
                other => panic!("expected Request, got {other:?}"),
            };
            assert_eq!(req1.method, plugin_methods::KEYWORD_INJECT_BATCH);
            let p1: KeywordInjectBatchParams =
                hare_plugin_protocol::parse_raw(req1.params.as_deref()).unwrap();
            assert_eq!(p1.component_id, "com.example.inj");
            assert_eq!(p1.candidates.len(), 256);
            let ok1: Vec<Vec<String>> = p1
                .candidates
                .iter()
                .map(|c| vec![format!("alias:{}", c.name)])
                .collect();
            write_frame(
                &mut plugin_tx,
                &serde_json::to_vec(&Response::with_result(req1.id, &ok1).unwrap()).unwrap(),
            )
            .await
            .unwrap();
            plugin_tx.flush().await.unwrap();

            let f2 = tokio::time::timeout(Duration::from_secs(2), read_frame(&mut plugin_rx))
                .await
                .unwrap()
                .unwrap();
            let req2 = match serde_json::from_slice::<Message>(&f2).unwrap() {
                Message::Request(r) => r,
                other => panic!("expected Request, got {other:?}"),
            };
            let p2: KeywordInjectBatchParams =
                hare_plugin_protocol::parse_raw(req2.params.as_deref()).unwrap();
            assert_eq!(p2.candidates.len(), 44);
            write_frame(
                &mut plugin_tx,
                &serde_json::to_vec(&Response::err(
                    req2.id,
                    JsonRpcError::new(codes::INTERNAL_ERROR, "batch 2 failed"),
                ))
                .unwrap(),
            )
            .await
            .unwrap();
            plugin_tx.flush().await.unwrap();

            // 第二轮 300 条：第 1 批 (256) 成功，第 2 批 (44) 返回长度不匹配 (2 条)
            let f3 = tokio::time::timeout(Duration::from_secs(2), read_frame(&mut plugin_rx))
                .await
                .unwrap()
                .unwrap();
            let req3 = match serde_json::from_slice::<Message>(&f3).unwrap() {
                Message::Request(r) => r,
                other => panic!("expected Request, got {other:?}"),
            };
            let p3: KeywordInjectBatchParams =
                hare_plugin_protocol::parse_raw(req3.params.as_deref()).unwrap();
            let ok3: Vec<Vec<String>> = p3
                .candidates
                .iter()
                .map(|c| vec![format!("r2:{}", c.name)])
                .collect();
            write_frame(
                &mut plugin_tx,
                &serde_json::to_vec(&Response::with_result(req3.id, &ok3).unwrap()).unwrap(),
            )
            .await
            .unwrap();
            plugin_tx.flush().await.unwrap();

            let f4 = tokio::time::timeout(Duration::from_secs(2), read_frame(&mut plugin_rx))
                .await
                .unwrap()
                .unwrap();
            let req4 = match serde_json::from_slice::<Message>(&f4).unwrap() {
                Message::Request(r) => r,
                other => panic!("expected Request, got {other:?}"),
            };
            let mismatch = vec![vec!["a".to_string()], vec!["b".to_string()]];
            write_frame(
                &mut plugin_tx,
                &serde_json::to_vec(&Response::with_result(req4.id, &mismatch).unwrap()).unwrap(),
            )
            .await
            .unwrap();
            plugin_tx.flush().await.unwrap();
        });

        let res1 = injector.inject_keywords_batch(&candidates).await;
        assert_eq!(res1.len(), 300);
        assert_eq!(res1[0], vec!["alias:App-0"]);
        assert_eq!(res1[255], vec!["alias:App-255"]);
        assert!(res1[256..].iter().all(|v| v.is_empty()));

        let res2 = injector.inject_keywords_batch(&candidates).await;
        assert_eq!(res2.len(), 300);
        assert_eq!(res2[0], vec!["r2:App-0"]);
        assert_eq!(res2[255], vec!["r2:App-255"]);
        assert!(res2[256..].iter().all(|v| v.is_empty()));

        server.await.unwrap();
    }

    /// 借用版出站参数结构体序列化后的 JSON 必须与 `plugin-protocol` 对应 owned 结构体字节级等价。
    #[test]
    fn borrowing_param_structs_match_protocol_wire_format() {
        use hare_plugin_api::{ExecutionTarget, services::IconRequest};

        let entry = CandidateIndexEntry {
            id: 7,
            name: "Calc".into(),
            target: ExecutionTarget::Path("C:\\calc.exe".into()),
            keywords: vec!["calc".into()],
            bias: 1.5,
        };
        let sync_owned = SyncCandidatesParams {
            version: 42,
            chunk_index: 1,
            total_chunks: 3,
            entries: vec![entry.clone()],
        };
        let sync_ref = SyncCandidatesParamsRef {
            version: 42,
            chunk_index: 1,
            total_chunks: 3,
            entries: std::slice::from_ref(&entry),
        };
        assert_eq!(
            serde_json::to_value(&sync_ref).unwrap(),
            serde_json::to_value(&sync_owned).unwrap()
        );

        let scored = vec![ScoredCandidate {
            candidate_id: 7,
            score: 88.5,
            detailed_score: Vec::new(),
        }];
        let boost_owned = BoosterBoostParams {
            component_id: "b1".into(),
            cache_version: 42,
            scored: scored.clone(),
            query: "ca".into(),
        };
        let boost_ref = BoosterBoostParamsRef {
            component_id: "b1",
            cache_version: 42,
            scored: &scored,
            query: "ca",
        };
        assert_eq!(
            serde_json::to_value(&boost_ref).unwrap(),
            serde_json::to_value(&boost_owned).unwrap()
        );

        let keywords = vec!["foo".to_string(), "bar".to_string()];
        let opt_owned = KeywordOptimizeBatchParams {
            component_id: "opt1".into(),
            keywords: keywords.clone(),
        };
        let opt_ref = KeywordOptimizeBatchParamsRef {
            component_id: "opt1",
            keywords: &keywords,
        };
        assert_eq!(
            serde_json::to_value(&opt_ref).unwrap(),
            serde_json::to_value(&opt_owned).unwrap()
        );

        let cand = SearchCandidate {
            id: 1,
            name: "Item".into(),
            icon: IconRequest::Path("C:\\item.png".into()),
            target: ExecutionTarget::Path("C:\\item.exe".into()),
            keywords: vec!["item".into()],
            bias: 0.0,
            trigger_keywords: Vec::new(),
        };
        let inj_owned = KeywordInjectBatchParams {
            component_id: "inj1".into(),
            candidates: vec![cand.clone()],
        };
        let inj_ref = KeywordInjectBatchParamsRef {
            component_id: "inj1",
            candidates: std::slice::from_ref(&cand),
        };
        assert_eq!(
            serde_json::to_value(&inj_ref).unwrap(),
            serde_json::to_value(&inj_owned).unwrap()
        );
    }

    /// `plan_inject_batches` 必须同时遵守单批条数与序列化字节预算，并跳过单个超限候选项而不打断邻近批次。
    #[test]
    fn plan_inject_batches_splits_by_byte_budget_and_skips_oversized_items() {
        use hare_plugin_api::{ExecutionTarget, services::IconRequest};

        let make_cand = |id: u64, payload_len: usize| SearchCandidate {
            id,
            name: format!("Item-{id}"),
            icon: IconRequest::Data("A".repeat(payload_len)),
            target: ExecutionTarget::Path("C:\\x.exe".into()),
            keywords: Vec::new(),
            bias: 0.0,
            trigger_keywords: Vec::new(),
        };

        let candidates = vec![
            make_cand(1, 300),
            make_cand(2, 300),
            make_cand(3, 2_000), // 单个即超预算
            make_cand(4, 300),
            make_cand(5, 300),
        ];

        // 预算设为 1000 字节：每条 ~450 字节最多 2 条一批；下标 2 超过 1000 字节必须跳过
        let steps = plan_inject_batches(&candidates, 256, 1_000);
        assert_eq!(steps.len(), 3);
        assert_eq!(steps[0], InjectBatchStep::Send(0..2));
        assert!(matches!(
            steps[1],
            InjectBatchStep::SkipOversized { index: 2, .. }
        ));
        assert_eq!(steps[2], InjectBatchStep::Send(3..5));
    }

    /// 第三方远端插件组件默认保持 `CommitPolicy::Staged`，不继承内置组件的即时提交默认策略。
    #[tokio::test]
    async fn remote_component_defaults_to_staged_commit_policy() {
        let (client, _plugin_rx, _plugin_tx) = connected_client();
        let remote = make_plugin_component(client);
        assert_eq!(remote.commit_policy(), CommitPolicy::Staged);
        assert_eq!(
            remote.settings_contribution().unwrap().commit_policy,
            CommitPolicy::Staged
        );
    }
}
