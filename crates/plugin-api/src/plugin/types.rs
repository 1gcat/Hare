use crate::config::Configurable;
use crate::plugin::cached_candidate::{CachedCandidateData, CandidateIndex};
use crate::services::icon_request::IconRequest;
use crate::services::parameter::types::ParameterSnapshot;
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use std::borrow::Cow;
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

pub type CandidateId = u64;

/// 执行目标类型枚举，用于 ActionExecutor 注册和查找。
/// 序列化键名显式标注（serde-rename 契约），与 as_str() 前端词表一致。
#[derive(Debug, Clone, Copy, Hash, Eq, PartialEq, Serialize, Deserialize)]
pub enum TargetType {
    /// 文件路径目标（exe/lnk/url 等，由对应 executor 启动）。
    #[serde(rename = "Path")]
    Path,
    /// 应用目标（应用枚举器产物，经 AppLauncher 启动）。
    #[serde(rename = "App")]
    App,
    /// 文件目标（系统关联打开）。
    #[serde(rename = "File")]
    File,
    /// URL 目标（浏览器打开）。
    #[serde(rename = "Url")]
    Url,
    /// 命令目标（shell 执行）。
    #[serde(rename = "Command")]
    Command,
    /// 内置命令目标（宿主 app_command 通道）。
    #[serde(rename = "BuiltinCommand")]
    BuiltinCommand,
    /// 沉浸式插件面板候选 —— 选中即唤醒插件面板（宿主内置 PluginWakeExecutor
    /// 消费，不注册第三方执行器）。前端词表键名 "Plugin"。
    #[serde(rename = "Plugin")]
    Plugin,
}

impl TargetType {
    pub fn as_str(&self) -> &'static str {
        match self {
            TargetType::Path => "Path",
            TargetType::App => "App",
            TargetType::File => "File",
            TargetType::Url => "Url",
            TargetType::Command => "Command",
            TargetType::BuiltinCommand => "BuiltinCommand",
            TargetType::Plugin => "Plugin",
        }
    }
}

/// 执行目标
#[derive(Debug, Clone, Serialize, Deserialize, Eq, Hash, PartialEq)]
pub enum ExecutionTarget {
    #[serde(rename = "path")]
    Path(String),
    #[serde(rename = "app")]
    App(String),
    #[serde(rename = "file")]
    File(String),
    #[serde(rename = "url")]
    Url(String),
    #[serde(rename = "command")]
    Command(String),
    #[serde(rename = "builtinCommand")]
    BuiltinCommand(String),
    /// 沉浸式插件面板候选 —— 载荷为插件 id，选中后由宿主内置
    /// PluginWakeExecutor 唤醒其面板（wake_plugin）。
    #[serde(rename = "plugin")]
    Plugin(String),
}

impl ExecutionTarget {
    pub fn target_type(&self) -> TargetType {
        match self {
            ExecutionTarget::Path(_) => TargetType::Path,
            ExecutionTarget::App(_) => TargetType::App,
            ExecutionTarget::File(_) => TargetType::File,
            ExecutionTarget::Url(_) => TargetType::Url,
            ExecutionTarget::Command(_) => TargetType::Command,
            ExecutionTarget::BuiltinCommand(_) => TargetType::BuiltinCommand,
            ExecutionTarget::Plugin(_) => TargetType::Plugin,
        }
    }

    pub fn payload(&self) -> &str {
        match self {
            ExecutionTarget::Path(s) => s,
            ExecutionTarget::App(s) => s,
            ExecutionTarget::File(s) => s,
            ExecutionTarget::Url(s) => s,
            ExecutionTarget::Command(s) => s,
            ExecutionTarget::BuiltinCommand(s) => s,
            ExecutionTarget::Plugin(s) => s,
        }
    }
}

/// 返回 `ExecutionContext::target` 的反序列化默认值（无入参，返回空路径目标，无错误）。
fn default_execution_target() -> ExecutionTarget {
    ExecutionTarget::Path(String::new())
}

/// 执行上下文
///
/// 可序列化：远端 ActionExecutor 经 RPC 收到完整执行上下文（与进程内一致）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExecutionContext {
    #[serde(rename = "target", default = "default_execution_target")]
    pub target: ExecutionTarget,
    #[serde(rename = "displayName", default)]
    pub display_name: String,
    /// 用户输入的参数列表
    #[serde(rename = "userArgs", default)]
    pub user_args: Vec<String>,
    /// 系统参数快照（不透明句柄）
    #[serde(rename = "parameterSnapshot", default)]
    pub parameter_snapshot: ParameterSnapshot,
    /// 宿主当前界面语言（如 "zh-Hans"）；由宿主在执行分发时填充，
    /// 远端 ActionExecutor 经 RPC 透传进插件上下文（进程内执行器直接用）。
    #[serde(rename = "locale", default)]
    pub locale: String,
}

impl Default for ExecutionContext {
    fn default() -> Self {
        Self {
            target: default_execution_target(),
            display_name: String::new(),
            user_args: Vec::new(),
            parameter_snapshot: ParameterSnapshot::empty(),
            locale: String::new(),
        }
    }
}

/// 执行错误
#[derive(Debug, thiserror::Error)]
pub enum ExecutionError {
    #[error("Execution failed: {0}")]
    Failed(String),

    #[error("Executor not found for target type: {0:?}")]
    NotFound(TargetType),

    #[error("Unsupported action: {0:?}:{1}")]
    UnsupportedAction(TargetType, String),

    /// 窗口唤醒失败，携带回退目标
    /// Executor 声明回退策略，Registry 负责执行回退
    #[error("Window activation failed, fallback to: {fallback_action}")]
    ActivationFailed { fallback_action: String },
}

/// 注册错误
#[derive(Debug, thiserror::Error)]
pub enum RegistrationError {
    #[error("Action '{action_id}' for {target_type:?} is already registered")]
    ActionConflict {
        target_type: TargetType,
        action_id: String,
    },
}

// 这个是一个搜索候选项
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SearchCandidate {
    // 候选项的唯一标识符
    #[serde(rename = "id")]
    pub id: CandidateId,
    // 表示用于显示在搜索结果中的名称
    #[serde(rename = "name")]
    pub name: String,
    // 表示用于显示在搜索结果中的图标
    #[serde(rename = "icon")]
    pub icon: IconRequest,
    // 执行目标，替代原 launch_method
    #[serde(rename = "target")]
    pub target: ExecutionTarget,
    // 表示该候选项的关键词，即怎么可以确认用户想要启动这个候选项
    #[serde(rename = "keywords")]
    pub keywords: Vec<String>,
    // 固定的权重偏移，用于在计算分数时考虑该候选项的固定权重。由每个数据源来控制各自的权重
    #[serde(rename = "bias")]
    pub bias: f64,
    /// 触发关键词列表，用于行内模式的精确匹配
    #[serde(rename = "triggerKeywords")]
    pub trigger_keywords: Vec<String>,
}

/// 分数明细的计入方式 —— 标识该项是加权加分还是乘法系数。
///
/// 跨 IPC 序列化，由引擎/增强器构造，前端按 kind 渲染明细形态：
/// 加法项显示 `score × weight = 乘积`，乘法项显示 `× 系数`，
/// 避免把乘法系数误读为加分项导致总分无法核对。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum ScoreDetailKind {
    /// 加权加分项：该项的 score × weight 计入总分（默认）。
    #[default]
    #[serde(rename = "add")]
    Add,
    /// 乘法系数项：该项的 score 乘到当前累计分数上（如长度比率、溢出惩罚、抑制因子）。
    #[serde(rename = "multiply")]
    Multiply,
}

/// 搜索候选项的单条详细评分明细（跨 IPC 序列化）。
///
/// 内置搜索引擎与增强器使用 `Cow::Borrowed` 静态文案零堆分配构造，
/// 远端组件反序列化得到 `Cow::Owned`，JSON 线格式与 `String` 完全一致。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ScoreDetail {
    /// 基础分
    #[serde(rename = "score")]
    pub score: f64,
    /// 当前权重分
    #[serde(rename = "weight")]
    pub weight: f64,
    /// 分数来源描述（JSON 序列化为普通字符串，内置路径使用静态借用零堆分配）
    #[serde(rename = "description")]
    pub description: Cow<'static, str>,
    /// 该项的计入方式：add = 加权加分，multiply = 乘法系数
    #[serde(rename = "kind", default)]
    pub kind: ScoreDetailKind,
}

/// 意图裁决器所需的单条候选轻量信号 —— 供内置热路径跳过 `Vec<ScoreDetail>` 与字符串解析。
///
/// 使用范围：`SearchEngine::calculate_scores_fast` 与 `ScoreBooster::boost_fast` 产出，
/// `SearchPipeline::search_fast` 聚合，由 `IntentArbiter` 消费（仅宿主进程内流转，不跨 RPC）。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CandidateArbiterSignals {
    /// 是否获得真实有效的搜索引擎匹配（等价于无 `"固定偏移(无匹配)"` 哨兵且引擎基础分 `> 1e-9`）。
    pub has_valid_engine_match: bool,
    /// 是否由 `QueryAffinityBooster` 产出严格大于零的查询亲和分（`> 0.0`）。
    pub has_positive_query_affinity: bool,
}

// 这个是一个搜索候选项的分数
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ScoredCandidate {
    // 表示该候选项的分数
    #[serde(rename = "candidateId")]
    pub candidate_id: CandidateId,
    // 表示该候选项的分数
    #[serde(rename = "score")]
    pub score: f64,
    //表示该候选项得来的详细的分数：加法项按 sum(score × weight) 计入，
    //乘法项按系数乘入（引擎先乘系数再加加法项，增强器仅产出加法项）
    #[serde(rename = "detailedScore")]
    pub detailed_score: Vec<ScoreDetail>,
}

// 表示一个数据源
#[async_trait]
pub trait DataSource: Configurable {
    async fn fetch_candidates(&self) -> CachedCandidateData;
}

// 表示对搜索的候选项的搜索关键字做优化的组件，通常是对搜索关键字进行扩展或者优化，以提高搜索的召回率
#[async_trait]
pub trait KeywordOptimizer: Configurable {
    // 根据关键词优化出一组新关键词，通常是对关键词进行分词、扩展或转换
    async fn optimize(&self, keyword: &str) -> Vec<String>;
    /// 批量优化关键词列表：返回值与 `keywords` 顺序和长度一一对应。
    /// 默认逐条委托给 `optimize`，内置组件无需额外实现；远端组件可覆写为批量 RPC。
    async fn optimize_batch(&self, keywords: &[String]) -> Vec<Vec<String>> {
        let mut results = Vec::with_capacity(keywords.len());
        for keyword in keywords {
            results.push(self.optimize(keyword).await);
        }
        results
    }
    // 获得优先级，优先级小的优化器会先被调用，优先级相同的优化器会按照注册的顺序被调用
    fn get_priority(&self) -> u32;
    // 声明本优化器消费的关键词产物来源。候选管道按 KeywordInputSource 分层执行，
    // 优化器只读取其声明来源的关键词，输出追加到最终关键词池。
    // 默认 Refined：对归一化小写基与后续派生词的精化产物全集做变换（安全、幂等）。
    fn input_source(&self) -> KeywordInputSource {
        KeywordInputSource::Refined
    }
}

/// 关键词优化器输入来源 —— 候选关键词管道中的产物引用。
///
/// 候选管道按此枚举确定每个优化器的输入：产物有序累积且不回流到已执行层，
/// 杜绝缩写器反复作用于派生词的词根污染（如 `QQ yin le`→`QQ`→`qq`）。
/// 本枚举替代旧 `uses_context: bool`（"跑整个累积池 vs 只跑原始名"的粗糙二分），
/// 将输入来源显式建模为受控 DAG（DAG-lite）：系统内建产物 + 对其他优化器
/// 输出的命名引用，第三方优化器可声明消费任意已注册优化器的产物。
/// 跨 IPC 序列化（keyword_optimizer_info RPC / 设置 schema），键名 camelCase。
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum KeywordInputSource {
    /// 原始展示名（大小写保留，未折叠空格）。
    /// 仅供依赖原始大小写的缩写器消费（如驼峰缩写）；原始名不进入最终关键词池。
    #[serde(rename = "originalName")]
    OriginalName,
    /// 归一化小写基：去版本号 + 小写 + 折叠连续空格。
    /// 候选管道的公共起点，始终在管道内建生成并进最终关键词池
    /// （对齐 legacy original_lower 语义；含版本完整名另作增强关键词进池）。
    #[serde(rename = "normalizedBase")]
    NormalizedBase,
    /// 精化产物全集：归一化基与所有已产出关键词的累积池。
    /// 供幂等精化器（版本移除/空格处理/符号移除）与通用转换器消费；默认来源。
    #[serde(rename = "refined")]
    #[default]
    Refined,
    /// 指定生产者优化器的输出：本优化器声明消费另一已注册优化器的产物。
    /// 例如首字母提取器依赖拼音转换器输出（`qq yin le`→`qyl`）。
    /// 执行约束：`producer_id` 对应优化器必须已注册且 priority 小于本优化器
    /// （保证按 priority 升序执行时生产者先运行）。违反该约束（producer 未注册/
    /// 未产出/priority 逆序）时消费者静默空输入并记 warn 日志，依赖配置方保证。
    #[serde(rename = "optimizerOutput")]
    OptimizerOutput {
        /// 被引用产物所属优化器的 component_id。
        #[serde(rename = "producerId")]
        producer_id: String,
    },
}

#[async_trait]
pub trait KeywordInjector: Configurable {
    /// 根据候选项的完整上下文注入额外关键字。
    /// 与 KeywordOptimizer 不同，此方法可以访问候选项的 target、icon 等完整信息，
    /// 用于实现"基于候选身份的关键字注入"（如别名）。
    async fn inject_keywords(&self, candidate: &SearchCandidate) -> Vec<String>;

    /// 批量为多个候选项注入额外关键字：返回值与 `candidates` 顺序和长度一一对应。
    /// 默认逐条委托给 `inject_keywords`，内置组件零改动；远端组件可覆写为批量 RPC。
    async fn inject_keywords_batch(&self, candidates: &[SearchCandidate]) -> Vec<Vec<String>> {
        let mut results = Vec::with_capacity(candidates.len());
        for candidate in candidates {
            results.push(self.inject_keywords(candidate).await);
        }
        results
    }
}

// 表示一个搜索引擎，用于计算搜索候选项的分数
// 用于根据搜索候选项的分数进行排序
// 搜索引擎通常计算的是一个候选项与用户输入之间的关系
#[async_trait]
pub trait SearchEngine: Configurable {
    /// 预同步轻量化候选索引（默认空操作，内置引擎零开销；远端引擎经 `plugin/sync_candidates` 推送）。
    async fn sync_candidates(&self, _index: &CandidateIndex) {}

    /// 计算候选项与查询词的匹配分数。
    async fn calculate_scores(&self, index: &CandidateIndex, query: &str) -> Vec<ScoredCandidate>;

    /// 热路径快速打分：内置引擎可跳过 `detailed_score` 明细分配、直接产出 `CandidateArbiterSignals`，
    /// 并在评分循环中检查 `gate` 实现协作取消。
    ///
    /// 默认实现在门控有效时回落调用 `calculate_scores` 并返回空 `signals`（调用方据此回落解析 `detailed_score`）；
    /// 第三方远端引擎无需覆写。
    /// 参数：`index` - 轻量化候选索引；`query` - 已预处理的查询词；`gate` - 可选查询版本门控。
    /// 返回：完整执行返回 `Some((candidates, signals))`；版本门控过期中止返回 `None`。
    async fn calculate_scores_fast(
        &self,
        index: &CandidateIndex,
        query: &str,
        gate: Option<&QueryRevisionGate>,
    ) -> Option<(Vec<ScoredCandidate>, Vec<CandidateArbiterSignals>)> {
        if gate.is_some_and(|g| !g.is_current()) {
            return None;
        }
        let scored = self.calculate_scores(index, query).await;
        if gate.is_some_and(|g| !g.is_current()) {
            return None;
        }
        Some((scored, Vec::new()))
    }

    /// 计算候选项标题在当前查询词下的高亮区间（UTF-8 字节半开区间）。
    ///
    /// 仅由宿主在 Phase-2 Top-K 投影阶段调用，绝不进入 `calculate_scores_fast` 热路径；
    /// 默认返回空向量，第三方远端引擎无需覆写且零额外 RPC 开销。
    /// 参数：`title` - 候选项原始展示标题；`query` - 归一化后的查询词。
    /// 返回：按起始偏移升序且合并重叠后的 [`HighlightSpan`] 列表。
    fn highlight_title(&self, _title: &str, _query: &str) -> Vec<HighlightSpan> {
        Vec::new()
    }
}

// 表示一个分数优化器，用于对搜索候选项的分数进行优化
// 用于根据搜索候选项的分数进行排序
// 分数优化器则是计算的是 *所有* 候选项与用户输入之间的关系
#[async_trait]
pub trait ScoreBooster: Configurable {
    /// 预同步轻量化候选索引（默认空操作，内置增强器零开销；远端增强器经 `plugin/sync_candidates` 推送）。
    async fn sync_candidates(&self, _index: &CandidateIndex) {}

    // 记录用户输入了这个查询时，选择的是这个候选项
    async fn record(&self, candidate_id: CandidateId, index: &CandidateIndex, query: &str);
    // 根据用户历史输入的查询与选择的候选项，优化当前查询所得到的所有候选项的分数
    async fn boost(
        &self,
        candidates: &mut Vec<ScoredCandidate>,
        index: &CandidateIndex,
        query: &str,
    );

    /// 热路径快速增强：支持跳过 `detailed_score` 分配、同步维护 `CandidateArbiterSignals` 与协作取消。
    ///
    /// 当 `signals` 非空且与 `candidates` 等长时，内置增强器可免去明细分配并更新信号；
    /// 当 `signals` 为空（上游为第三方引擎）时，内置增强器按常规写入 `ScoreDetail` 以保持回落裁决等价。
    /// 默认实现在门控有效时委托给 `boost`，并按 `candidate_id` 对齐已有 `signals`（防止远端增强器重排/过滤后错位）。
    /// 参数：`candidates` - 候选分数列表；`signals` - 与候选对齐的裁决信号（空表示回落模式）；
    ///       `index` - 轻量化候选索引；`query` - 查询词；`gate` - 可选查询版本门控。
    /// 返回：完整执行返回 `true`，被版本门控取消返回 `false`。
    async fn boost_fast(
        &self,
        candidates: &mut Vec<ScoredCandidate>,
        signals: &mut Vec<CandidateArbiterSignals>,
        index: &CandidateIndex,
        query: &str,
        gate: Option<&QueryRevisionGate>,
    ) -> bool {
        if gate.is_some_and(|g| !g.is_current()) {
            return false;
        }
        let saved_signals: Option<Vec<(CandidateId, CandidateArbiterSignals)>> =
            if !signals.is_empty() && signals.len() == candidates.len() {
                Some(
                    candidates
                        .iter()
                        .zip(signals.iter().copied())
                        .map(|(c, sig)| (c.candidate_id, sig))
                        .collect(),
                )
            } else {
                None
            };
        self.boost(candidates, index, query).await;
        if gate.is_some_and(|g| !g.is_current()) {
            return false;
        }
        if let Some(prev) = saved_signals {
            let same_order = candidates.len() == prev.len()
                && candidates
                    .iter()
                    .zip(prev.iter())
                    .all(|(c, (id, _))| c.candidate_id == *id);
            if !same_order {
                let by_id: HashMap<CandidateId, CandidateArbiterSignals> =
                    prev.into_iter().collect();
                signals.clear();
                signals.reserve(candidates.len());
                for c in candidates.iter() {
                    signals.push(by_id.get(&c.candidate_id).copied().unwrap_or_default());
                }
            }
        }
        true
    }
}

/// 动作执行器 trait
/// 每个 Executor 可以声明支持多种 TargetType 和多种 Action
/// Executor 继承 Configurable，以支持统一配置管理和发现
#[async_trait]
pub trait ActionExecutor: Configurable {
    /// 返回该 Executor 支持的目标类型集合
    fn supported_target_types(&self) -> Vec<TargetType>;

    /// 返回该 Executor 支持的动作列表
    fn supported_actions(&self) -> Vec<ResultAction> {
        vec![ResultAction {
            id: "execute".to_string(),
            label: "common.run".to_string(),
            icon: IconRequest::Path(String::new()),
            is_default: true,
            shortcut_key: String::new(),
            enters_session: false,
            keep_window_open: false,
        }]
    }

    /// 根据动作 ID 执行对应的操作
    /// 参数：ctx - 执行上下文；action_id - 动作 ID
    /// 返回：执行成功返回 Ok(())，失败返回 ExecutionError
    async fn execute(&self, ctx: &ExecutionContext, action_id: &str) -> Result<(), ExecutionError>;
}

/// 查询来源通道 —— 标识查询进入后端的入口。
///
/// 仅 GUI 通道参与会话写入与查询版本域：会话写入由入口结构保证
/// （宿主的 GUI 查询入口是唯一的会话写点），版本域（`QueryRevisionGate`）
/// 同样只覆盖 GUI 查询与热键唤醒；CLI 与面板通道为只读辅助路径 ——
/// 不改写会话、不分配版本号、结果不作废。
///
/// 序列化键名显式标注（serde-rename 契约）：本枚举经 PluginContext 跨 RPC
/// 传输到远端插件进程，键名更改会使旧 SDK 二进制反序列化失败。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum QueryChannel {
    /// 主窗口 GUI 查询（bridge_query，用户搜索栏输入）—— 唯一允许改写会话的通道。
    #[default]
    #[serde(rename = "ui")]
    Ui,
    /// 本地 CLI HTTP 查询（/v1/query，外部进程只读辅助路径）。
    #[serde(rename = "cli")]
    Cli,
    /// 沉浸式/行内插件面板内查询（bridge_query 显式指定插件）——
    /// GUI 进程内只读辅助路径：不改写会话、不参与用户输入版本竞争。
    #[serde(rename = "panel")]
    Panel,
}

/// 查询版本门控：宿主在会写会话的查询入口（GUI 查询、热键唤醒）分配
/// 单调递增版本号，供插件在写入跨查询共享状态（如翻译结果缓存）前判断
/// 自身查询是否已被更新的查询取代。
///
/// 只读入口（CLI/面板查询）不分配版本号，其结果不作废。
/// 仅宿主进程内使用（内置插件经 PluginContext 注入）；不跨 RPC 传输，
/// 远端插件或直接构造的上下文无门控，此时视为始终为最新。
#[derive(Debug, Clone)]
pub struct QueryRevisionGate {
    /// 当前查询被分配的版本号。
    revision: u64,
    /// 宿主侧「最新已分配版本」计数器（每次查询入口 fetch_add）。
    latest: Arc<AtomicU64>,
}

impl QueryRevisionGate {
    /// 创建门控：revision 为当前查询的版本号，latest 为共享的最新版本计数器。
    pub fn new(revision: u64, latest: Arc<AtomicU64>) -> Self {
        Self { revision, latest }
    }

    /// 当前查询的版本号，供日志与追踪使用。
    pub fn revision(&self) -> u64 {
        self.revision
    }

    /// 当前查询是否仍是最新：成立才允许写入跨查询共享状态。
    pub fn is_current(&self) -> bool {
        self.latest.load(Ordering::Acquire) == self.revision
    }
}

/// 请求级上下文，在宿主与插件之间共享。
/// 服务于插件生命周期/查询/动作调用，并携带日志关联 ID。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PluginContext {
    // 当前的请求 ID
    #[serde(rename = "trace_id", default)]
    pub trace_id: String,
    // 当前的请求 ID
    #[serde(rename = "query_id", default)]
    pub query_id: Option<String>,
    // 处理当前请求的插件 ID
    #[serde(rename = "plugin_id", default)]
    pub plugin_id: Option<String>,
    /// 查询版本门控（宿主注入；#[serde(skip)] 不跨 RPC 传输，
    /// 远端插件或直接构造的上下文为 None，此时视为始终为最新）。
    #[serde(skip)]
    pub query_revision_gate: Option<QueryRevisionGate>,
    /// 查询来源通道（宿主注入；远端插件经 RPC 反序列化时缺省视为 GUI 通道）。
    #[serde(rename = "query_channel", default)]
    pub query_channel: QueryChannel,
    /// 宿主当前界面语言（如 "zh-Hans"），供插件生成本地化文本；
    /// 远端插件反序列化缺省为空串，可经 host/i18n.get_locale 主动查询。
    #[serde(rename = "locale", default)]
    pub locale: String,
}

impl PluginContext {
    pub fn new(trace_id: &str) -> Self {
        Self {
            trace_id: trace_id.to_string(),
            query_id: None,
            plugin_id: None,
            query_revision_gate: None,
            query_channel: QueryChannel::Ui,
            locale: String::new(),
        }
    }

    pub fn with_query(&mut self, query_id: String) {
        self.query_id = Some(query_id);
    }

    pub fn with_plugin_id(&mut self, plugin_id: String) {
        self.plugin_id = Some(plugin_id);
    }

    /// 注入查询版本门控（宿主查询入口调用）。
    pub fn set_query_revision_gate(&mut self, gate: QueryRevisionGate) {
        self.query_revision_gate = Some(gate);
    }

    /// 当前查询是否仍是最新；无门控（远端插件、测试、mock）恒为 true。
    pub fn is_query_current(&self) -> bool {
        self.query_revision_gate
            .as_ref()
            .is_none_or(|g| g.is_current())
    }

    /// 当前查询的版本号；无门控时为 0，仅供日志使用。
    pub fn query_revision(&self) -> u64 {
        self.query_revision_gate
            .as_ref()
            .map_or(0, |g| g.revision())
    }

    /// 生成带当前插件命名空间前缀的翻译键（`plugin.<plugin_id>.<key>`）。
    ///
    /// 无全局状态（直接读取 `self.plugin_id`），可在并行单元测试中安全使用。
    /// 若 `self.plugin_id` 为 `None` 或空串，则原样返回 `key`。
    pub fn t_key(&self, key: &str) -> String {
        match self.plugin_id.as_deref().filter(|id| !id.is_empty()) {
            Some(plugin_id) => format!("plugin.{plugin_id}.{key}"),
            None => key.to_string(),
        }
    }
}

/// 发送给插件查询处理器的标准化查询载荷。
/// 服务于查询分发和插件侧搜索逻辑。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Query {
    /// 本次查询的唯一标识，取自 bridge_query 中生成的 trace_id，用于日志关联和插件上下文。
    #[serde(rename = "id", default)]
    pub id: String,
    /// 用户在搜索栏中输入的原始字符串，未经任何处理，用于触发器匹配和日志记录。
    #[serde(rename = "raw_query", default)]
    pub raw_query: String,
    /// 派生自 raw_query 的搜索词。普通搜索为全小写形式，插件模式为剥离触发关键词后的剩余部分。
    #[serde(rename = "search_term", default)]
    pub search_term: String,
    /// 是否由用户显式确认（如按 Enter）触发的查询。
    /// 行内插件手动模式（PanelQueryTrigger::OnEnter）用它区分确认查询与预览查询；默认 false。
    #[serde(rename = "confirm", default)]
    pub confirm: bool,
    /// 本次输入是否来自粘贴/大段一次性插入（视图层提示信号），默认 false。
    #[serde(rename = "isPaste", default)]
    pub is_paste: bool,
}

/// 插件面板查询触发方式的通用语义。
/// 服务于宿主判断行内插件模式下输入后是否自动发起查询。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum PanelQueryTrigger {
    /// 输入后自动触发查询（默认；配合 query_debounce_ms 防抖）。
    #[default]
    #[serde(rename = "onInput")]
    OnInput,
    /// 输入不自动触发查询，由用户按 Enter 手动触发。
    #[serde(rename = "onEnter")]
    OnEnter,
}

/// 插件面板按键绑定 —— 声明式按键契约的最小单元。
/// 服务于宿主解释执行：插件声明按键 → 宿主翻译为动作语义。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PanelKeyBinding {
    /// 按键格式："Enter" | "Ctrl+Enter" | "Escape" | "Tab" | "a"。
    #[serde(rename = "key")]
    pub key: String,
    /// 按键触发的动作。
    #[serde(rename = "action")]
    pub action: PanelKeyAction,
}

/// 面板按键动作 —— 宿主解释执行的动作语义。
/// 服务于插件面板的完整按键权声明（键盘状态机契约）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind")]
pub enum PanelKeyAction {
    /// 确认当前面板状态（Enter 标准语义，宿主 confirmQuery 三分支）：
    /// 面板有可执行动作时执行默认动作（如复制结果），否则发起确认查询（翻译/计算/失败重试等）。
    #[serde(rename = "confirm")]
    Confirm,
    /// 执行面板动作：None = 执行面板默认动作（不指定）；Some(id) = 执行指定动作。
    #[serde(rename = "executeAction")]
    ExecuteAction {
        /// 动作 ID：None = 执行面板默认动作；Some = 执行指定动作。
        #[serde(rename = "actionId")]
        action_id: Option<String>,
    },
    /// 返回默认面板。
    #[serde(rename = "goBack")]
    GoBack,
    /// 跳转到同一插件内的子面板。
    #[serde(rename = "gotoPanel")]
    GotoPanel {
        #[serde(rename = "panelId")]
        panel_id: String,
    },
    /// 触发插件自定义动作（经面板动作通道回插件，action 即插件动作 ID）。
    #[serde(rename = "custom")]
    Custom {
        #[serde(rename = "action")]
        action: String,
        #[serde(rename = "args")]
        args: serde_json::Value,
    },
}

/// 插件面板响应携带的通用交互策略。
/// 服务于宿主处理输入查询触发时机，不属于插件持久化配置。
///
/// 形态语义（行内/沉浸式均为同一份策略，宿主无条件推送）：
/// - `bindings` 对行内与沉浸式**均生效**——沉浸式全屏面板的退出
///   只能靠插件声明（宿主零兜底），裁剪会导致无法退出；
/// - `query_trigger` / `query_debounce_ms` 仅行内形态有消费方
///   （沉浸式隐藏搜索栏，无输入触发路径），闲置时无实害。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct PanelInteraction {
    /// 查询触发方式：onInput 输入自动触发 / onEnter 由用户按 Enter 手动触发。
    #[serde(rename = "queryTrigger", default)]
    pub query_trigger: PanelQueryTrigger,
    /// 后续输入触发查询前的防抖延迟，单位为毫秒（仅 onInput 模式生效）。
    #[serde(rename = "queryDebounceMs", default)]
    pub query_debounce_ms: u64,
    /// 面板按键绑定列表 —— 声明式按键契约（声明即接管：命中绑定由宿主解释执行，
    /// 未声明的键一律交还浏览器/输入框，宿主不做兜底）。
    /// 反序列化缺省为空列表（旧插件未声明时按键全部放行）。
    #[serde(rename = "bindings", default)]
    pub bindings: Vec<PanelKeyBinding>,
}

/// 插件查询响应 —— 一次查询的展示结果契约（跨 IPC 序列化，字段键名与前端
/// `BridgeQueryResponse.mode` 词表对齐）。
///
/// 由 `Plugin::query` / 宿主流程返回，经 SessionDispatcher 路由后包装为
/// `BridgeQueryResponse` 下发前端；四种变体对应前端不同的展示形态。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum QueryResponse {
    /// 候选列表结果 —— 默认搜索与插件均可返回，前端按列表渲染。
    ///
    /// 空列表即空结果（前端映射 mode "search" + 空数组，展示形态层面
    /// 不区分 List/Empty）。
    #[serde(rename = "list")]
    List {
        /// 排序后的候选项列表（含动作、占位符统计、触发关键词等展示元数据）。
        #[serde(rename = "results")]
        results: Vec<ListItem>,
    },
    /// 插件自定义面板 —— 触发式插件接管会话时的渲染结果。
    ///
    /// `keep_search_bar` 决定面板形态：true 为行内面板（保留搜索栏，前端
    /// mode "plugin_panel"），false 为全页面接管（mode "plugin_immersive"）。
    #[serde(rename = "customPanel")]
    CustomPanel {
        /// 面板类型标识，前端按此选择面板组件渲染。
        #[serde(rename = "panelType")]
        panel_type: String,
        /// 面板数据（自由 JSON，面板自行定义结构）。
        #[serde(rename = "data")]
        data: serde_json::Value,
        /// 面板动作列表（供 Enter 执行默认动作 / 面板内动作切换）。
        #[serde(rename = "actions")]
        actions: Vec<ResultAction>,
        /// 是否保留搜索栏（true = 行内面板；false = 全页面接管）。
        #[serde(rename = "keepSearchBar")]
        keep_search_bar: bool,
    },
    /// 空结果 —— 无任何展示内容。
    ///
    /// 前端映射 mode "search" + 空数组（与 `List` 空列表行为一致）。
    /// 注意：插件命中触发词后即使返回 Empty 也是「已处理」，
    /// 不得继续 fallback 到默认搜索。
    #[serde(rename = "empty")]
    Empty,
    /// 行内参数模式：后端检测到触发关键词+空格后自动进入。
    /// 前端据此清空搜索栏并展示参数输入 UI。
    #[serde(rename = "inlineParam")]
    InlineParam {
        /// 目标候选项 ID（确认时回传执行）。
        #[serde(rename = "candidateId")]
        candidate_id: CandidateId,
        /// 命中的触发关键词（前端展示 + 退出判定镜像使用）。
        #[serde(rename = "triggerKeyword")]
        trigger_keyword: String,
        /// 该候选项要求的用户参数个数（前端据此校验输入完整性）。
        #[serde(rename = "userArgCount")]
        user_arg_count: usize,
    },
}

/// 文本高亮区间（原始字符串上的 UTF-8 字节半开区间 `[start, end)`）。
///
/// 跨宿主与插件进程序列化时，消费方需保证 `start <= end` 且两端均落在合法 UTF-8 字符边界上。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct HighlightSpan {
    /// 高亮起始字节偏移（含）。
    #[serde(rename = "start", default)]
    pub start: u32,
    /// 高亮结束字节偏移（不含）。
    #[serde(rename = "end", default)]
    pub end: u32,
}

/// 插件返回给宿主的搜索结果项。
/// 服务于结果聚合、排序与 UI 渲染。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ListItem {
    // 这个是候选项的唯一标识符
    #[serde(rename = "id")]
    pub id: CandidateId,
    #[serde(rename = "title")]
    pub title: String,
    #[serde(rename = "subtitle")]
    pub subtitle: String,
    #[serde(rename = "icon")]
    pub icon: IconRequest,
    #[serde(rename = "score")]
    pub score: f64,
    // 一个动作列表中只可以有一个默认动作，默认动作会在用户直接按下回车时被触发（由程序员保证）
    #[serde(rename = "actions")]
    pub actions: Vec<ResultAction>,
    /// 目标类型字符串，供前端 ResultItemProvider 匹配使用
    #[serde(rename = "targetType")]
    pub target_type: String,
    /// 用户参数 {} 的数量
    #[serde(rename = "userArgCount")]
    pub user_arg_count: usize,
    /// 是否包含系统参数（{clip}, {hwnd}, {selection}）
    #[serde(rename = "hasSystemParams")]
    pub has_system_params: bool,
    /// 触发关键词列表
    #[serde(rename = "triggerKeywords")]
    pub trigger_keywords: Vec<String>,
    /// 动态触发项的插件来源徽章（如 "计算器" / "翻译" / "网址"）；None 表示普通搜索候选项。
    #[serde(rename = "sourceBadge", default)]
    pub source_badge: Option<String>,
    /// 动态触发项关联的插件与规则引用；None 表示非动态第一候选项。
    #[serde(rename = "pluginTrigger", default)]
    pub plugin_trigger: Option<PluginTriggerRef>,
    /// 标题中匹配查询词的高亮区间（UTF-8 字节半开区间，已排序并合并重叠）。
    #[serde(rename = "titleHighlights", default)]
    pub title_highlights: Vec<HighlightSpan>,
    /// 副标题中匹配查询词的高亮区间（UTF-8 字节半开区间，已排序并合并重叠）。
    #[serde(rename = "subtitleHighlights", default)]
    pub subtitle_highlights: Vec<HighlightSpan>,
}

/// 动态触发项的插件与规则引用 —— 用于标识第一候选项的归属。
/// 服务于列表项确认时路由到 `ConfirmRequest::PluginTrigger`，跨 IPC 序列化。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginTriggerRef {
    /// 所属插件的唯一 ID。
    #[serde(rename = "pluginId")]
    pub plugin_id: String,
    /// 命中的 `MatchRule` ID。
    #[serde(rename = "ruleId")]
    pub rule_id: String,
}

/// 挂载在查询结果上的动作项。
/// 服务于用户触发后的 Plugin::execute_action 执行流程。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ResultAction {
    // 这个是动作的唯一标识符，通常是一个字符串，由插件定义
    #[serde(rename = "id")]
    pub id: String,
    // 这个是动作的显示名称，用于展示在 UI 上
    #[serde(rename = "label")]
    pub label: String,
    // 这个是该选项的图标，用于展示在 UI 上
    #[serde(rename = "icon")]
    pub icon: IconRequest,
    // 是不是默认的动作，默认的动作会在用户直接按下回车时被触发
    #[serde(rename = "isDefault")]
    pub is_default: bool,
    /// 快捷键提示，格式如 "Shift+Enter"、"Ctrl+Enter"
    /// 前端根据此字段匹配修饰键到 action 的映射
    #[serde(rename = "shortcutKey")]
    pub shortcut_key: String,
    /// 为 true 时表示该动作将切换进入插件会话（视图确认时不隐藏主窗口）；默认 false。
    #[serde(rename = "entersSession", default)]
    pub enters_session: bool,
    /// 为 true 时表示直接执行后仍保持主窗口打开（对应 Direct { hide_window: false }）；默认 false。
    #[serde(rename = "keepWindowOpen", default)]
    pub keep_window_open: bool,
}

fn default_regex_min_len() -> usize {
    1
}

fn default_over_min_len() -> usize {
    2
}

fn default_max_len() -> usize {
    2048
}

fn default_true() -> bool {
    true
}

/// 第一候选项触发的置信层级（数值越小优先级越高）。
/// 服务于声明式规则分组与意图裁决排序，跨 `plugin-api` / `hare-core` 使用；
/// `PartialOrd`/`Ord` 保证 `Strict < Ambiguous < Fallback`，便于 `max()` 强制只允许降级。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum MatchTier {
    /// 强形态：语法结构无歧义（带 scheme URL、本地路径、有效数学表达式等）；序列化键名 "strict"。
    #[serde(rename = "strict")]
    Strict = 1,
    /// 弱形态 / 精确功能词：裸域名、功能关键词等，常与书签/应用碰撞；序列化键名 "ambiguous"。
    #[serde(rename = "ambiguous")]
    Ambiguous = 2,
    /// 泛文本兜底：匹配任意文本，仅在本地搜索无有效命中时置顶；序列化键名 "fallback"。
    #[serde(rename = "fallback")]
    Fallback = 3,
}

/// 粗筛命中后的第二层精判策略。
/// 服务于 `MatchRule` 声明及宿主调度 `Plugin::match_candidate` 时决定是否发起精判与降级策略。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum RefineMode {
    /// 纯声明式：不调用 `match_candidate` 钩子（零 IPC），直接使用声明标题/描述，确认时默认进入插件会话；默认策略，键名 "none"。
    #[default]
    #[serde(rename = "none")]
    None,
    /// 预览增强：粗筛命中后调用 `match_candidate` 获取动态标题/动作；超时或旧 SDK 返回不可用时退化为静态候选；键名 "preview"。
    #[serde(rename = "preview")]
    Preview,
    /// 必需精判：粗筛命中后必须由 `match_candidate` 返回 `Matched` 才生成候选；超时或失败按不命中跳过；键名 "required"。
    #[serde(rename = "required")]
    Required,
}

/// 声明式第一候选项触发规则 —— 挂在 `PluginMetadata.match_rules` 与 `manifest.toml` 中。
/// 服务于宿主进程内零热路径 IPC 粗筛预编译与第一候选项匹配分发。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind")]
pub enum MatchRule {
    /// 正则形态匹配：`ambiguous = false` 申请 `Strict`（受宿主哨兵校验约束），`ambiguous = true` 为 `Ambiguous`；键名 "regex"。
    #[serde(rename = "regex")]
    Regex {
        /// 规则唯一标识（同一插件内非空且唯一）。
        #[serde(rename = "id")]
        id: String,
        /// 静态展示标题（支持 `{input}` 占位符，内置插件支持 i18n key）。
        #[serde(rename = "label")]
        label: String,
        /// 可选补充说明；None 表示未提供描述。
        #[serde(rename = "description", default)]
        description: Option<String>,
        /// Rust `regex` 表达式字符串，由宿主预编译并施加 1 MiB 体积限制。
        #[serde(rename = "pattern")]
        pattern: String,
        /// 是否声明为弱形态（true 时归为 `Ambiguous`，false 时申请 `Strict`）；默认 false。
        #[serde(rename = "ambiguous", default)]
        ambiguous: bool,
        /// 最小字符数门槛（按 Unicode 标量字符计数）；默认 1。
        #[serde(rename = "minLength", default = "default_regex_min_len")]
        min_length: usize,
        /// 最大字符数门槛（按 Unicode 标量字符计数）；默认 2048。
        #[serde(rename = "maxLength", default = "default_max_len")]
        max_length: usize,
        /// 粗筛命中后的精判模式；默认 `RefineMode::None`。
        #[serde(rename = "refine", default)]
        refine: RefineMode,
    },
    /// 精确功能词匹配（恒归 `Ambiguous`）；键名 "keyword"。
    #[serde(rename = "keyword")]
    Keyword {
        /// 规则唯一标识（同一插件内非空且唯一）。
        #[serde(rename = "id")]
        id: String,
        /// 静态展示标题。
        #[serde(rename = "label")]
        label: String,
        /// 可选补充说明；None 表示未提供描述。
        #[serde(rename = "description", default)]
        description: Option<String>,
        /// 大小写不敏感精确匹配词表。
        #[serde(rename = "keywords")]
        keywords: Vec<String>,
        /// 粗筛命中后的精判模式；默认 `RefineMode::None`。
        #[serde(rename = "refine", default)]
        refine: RefineMode,
    },
    /// 泛文本兜底规则（宿主强制归为 `Fallback`，绝不越权提级）；键名 "over"。
    #[serde(rename = "over")]
    Over {
        /// 规则唯一标识（同一插件内非空且唯一）。
        #[serde(rename = "id")]
        id: String,
        /// 静态展示标题。
        #[serde(rename = "label")]
        label: String,
        /// 可选补充说明；None 表示未提供描述。
        #[serde(rename = "description", default)]
        description: Option<String>,
        /// 最小字符数门槛（宿主强制钳位 ≥ 2，禁止单字符触发兜底）；默认 2。
        #[serde(rename = "minLength", default = "default_over_min_len")]
        min_length: usize,
        /// 最大字符数门槛；默认 2048。
        #[serde(rename = "maxLength", default = "default_max_len")]
        max_length: usize,
        /// 可选排除正则（命中即不触发，如翻译排除纯算式/纯数字）；None 表示无排除规则。
        #[serde(rename = "exclude", default)]
        exclude: Option<String>,
        /// 粗筛命中后的精判模式；默认 `RefineMode::None`。
        #[serde(rename = "refine", default)]
        refine: RefineMode,
    },
}

/// 第一候选项精判请求载荷 —— 传给 `Plugin::match_candidate` 与 `plugin/match_candidate` RPC。
/// 服务于第二层按需精判与动态预览生成。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CandidateMatchRequest {
    /// 命中的 `MatchRule` ID。
    #[serde(rename = "ruleId")]
    pub rule_id: String,
    /// 用户当前原始输入文本（未经小写折叠）。
    #[serde(rename = "rawQuery")]
    pub raw_query: String,
    /// 本次输入是否来自粘贴/大段一次性插入；默认 false。
    #[serde(rename = "isPaste", default)]
    pub is_paste: bool,
}

/// 第一候选项精判预览结果 —— `CandidateMatchOutcome::Matched` 的内部载荷。
/// 服务于覆盖静态声明展示文案、图标、允许降级的层级及动作列表。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CandidateMatchPreview {
    /// 动态预览主标题（如算式求值结果 `= 7`）。
    #[serde(rename = "title")]
    pub title: String,
    /// 动态预览副标题；缺省为空串。
    #[serde(rename = "subtitle", default)]
    pub subtitle: String,
    /// 可选图标覆盖；None 表示复用插件元数据图标。
    #[serde(rename = "icon", default)]
    pub icon: Option<IconRequest>,
    /// 可选层级覆盖：宿主强制仅允许降级（`max(declared, override)`），禁止越权升级；None 表示沿用规则声明层级。
    #[serde(rename = "tierOverride", default)]
    pub tier_override: Option<MatchTier>,
    /// 候选动作列表；为空时宿主补默认「进入插件」动作。
    #[serde(rename = "actions", default)]
    pub actions: Vec<TriggerAction>,
}

/// 精判钩子的三态返回结果 —— 显式区分「命中」「插件主动否决」与「未实现/不可用退化」。
/// 服务于 `Plugin::match_candidate` 返回值与 `plugin/match_candidate` 跨进程 RPC 响应。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status")]
pub enum CandidateMatchOutcome {
    /// 精判通过：使用返回的预览与动作覆盖静态声明；序列化标签 "matched"。
    #[serde(rename = "matched")]
    Matched(CandidateMatchPreview),
    /// 插件主动否决：本次输入不满足语义条件，无论 Preview 还是 Required 均不产出候选；序列化标签 "rejected"。
    #[serde(rename = "rejected")]
    Rejected,
    /// 未实现精判 / RPC 超时 / 旧 SDK 返回 METHOD_NOT_FOUND（trait 默认实现即返回本变体）；序列化标签 "unavailable"。
    #[serde(rename = "unavailable")]
    Unavailable,
}

/// 动态第一候选项上的单个可执行动作。
/// 服务于 `CandidateMatchPreview.actions` 声明，并由宿主缓存后映射为 `ResultAction` 与确认行为。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TriggerAction {
    /// 动作唯一标识（在插件内区分默认/次级动作）。
    #[serde(rename = "id")]
    pub id: String,
    /// UI 展示名称（支持 i18n key 或本地化文本）。
    #[serde(rename = "label")]
    pub label: String,
    /// 可选动作图标；None 表示无自定义图标。
    #[serde(rename = "icon", default)]
    pub icon: Option<IconRequest>,
    /// 是否为默认动作（用户直接按 Enter 时触发）；默认 false。
    #[serde(rename = "isDefault", default)]
    pub is_default: bool,
    /// 快捷键提示字符串（如 "Ctrl+Enter"）；缺省为空串。
    #[serde(rename = "shortcutKey", default)]
    pub shortcut_key: String,
    /// 动作执行语义（直执行或进入插件会话）。
    #[serde(rename = "behavior")]
    pub behavior: TriggerActionBehavior,
}

/// 触发动作的执行语义 —— 决定用户确认后是直执行动作还是锁入插件会话。
/// 服务于 `TriggerAction.behavior` 声明与宿主 `ConfirmRequest::PluginTrigger` 路由。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "mode")]
pub enum TriggerActionBehavior {
    /// 直接调用 `Plugin::execute_action(ctx, action_id, payload)`，不进入插件面板；序列化标签 "direct"。
    #[serde(rename = "direct")]
    Direct {
        /// 执行后是否隐藏主窗口；默认 true。
        #[serde(rename = "hideWindow", default = "default_true")]
        hide_window: bool,
    },
    /// 携带初始输入进入插件会话（Inline 胶囊锁入 / Panel 沉浸式面板）；序列化标签 "enterSession"。
    #[serde(rename = "enterSession")]
    EnterSession {
        /// 传入首次 `Plugin::query` 的初始内容；None 表示沿用当前 `raw_query`。
        #[serde(rename = "initialQuery", default)]
        initial_query: Option<String>,
        /// 首次进入时是否将 `Query.confirm` 置为 true（使 OnEnter 模式插件立即执行）；默认 true。
        #[serde(rename = "autoConfirm", default = "default_true")]
        auto_confirm: bool,
    },
}

/// 单个插件实例的静态元数据描述。
/// 服务于注册中心索引、触发词路由与插件发现/展示。
/// 第三方插件的取值由宿主从 `manifest.toml` 构造，内置插件由代码构造。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PluginMetadata {
    #[serde(rename = "id")]
    pub id: String,
    #[serde(rename = "name")]
    pub name: String,
    #[serde(rename = "version")]
    pub version: String,
    #[serde(rename = "description")]
    pub description: String,
    #[serde(rename = "author")]
    pub author: String,
    /// 触发关键词列表 —— **语义随形态而变**：
    /// - 行内形态（Inline）：路由触发词。宿主把它随判定请求交给插件（`Plugin::match_query`
    ///   的 `declared_trigger_keywords`，默认实现即据此判「触发词 + 空格」），并据此推导
    ///   交给插件的查询词：命中关键词规则 → 取触发词之后的剩余（模型 keywords），
    ///   否则取原始输入（模型 custom）；
    /// - 沉浸式形态（Panel）：**候选搜索关键字**——宿主不将其写入触发词路由，
    ///   而是注入到该插件的默认搜索候选项匹配关键字中（用户输入该词显示候选项）。
    #[serde(rename = "triggerKeywords")]
    pub trigger_keywords: Vec<String>,
    /// 动态触发说明（可选）—— 无触发词、由插件自定义 `match_query` 判定时，
    /// 说明满足什么形态的输入会被命中（如"输入形如网址时"）。
    /// 用于设置页展示与 AI 助手的设置说明书，不参与路由判定。内置插件填 i18n key，第三方取自 manifest。
    #[serde(rename = "triggerDescription", default)]
    pub trigger_description: Option<String>,
    #[serde(rename = "supportedOs")]
    pub supported_os: Vec<String>,
    #[serde(rename = "priority")]
    pub priority: u32,
    /// 插件种类（宿主管辖的运行属性）：内置代码构造恒为 Builtin；
    /// 第三方由 plugin-host 加载时强制覆盖为 ThirdParty（防插件谎报）。
    #[serde(rename = "kind", default)]
    pub kind: PluginKind,
    /// 全局唤醒快捷键（如 "Ctrl+E"），可空。
    #[serde(rename = "hotkey", default)]
    pub hotkey: Option<String>,
    /// 插件显示图标（data URL，如 "data:image/png;base64,..."），可空表示无图标。
    /// 内置与第三方统一为数据，消费方直接透传。
    #[serde(rename = "icon", default)]
    pub icon: Option<String>,
    /// 插件形态：inline = 行内插件（触发词路由，保留搜索栏）；panel = 独立插件
    /// （候选/热键唤出，唤醒后接管搜索窗口）。决定热键唤醒资格与图标展示门控。
    /// 缺省 Panel：旧插件无此字段时按 panel 处理（兼容旧热键插件行为）。
    #[serde(rename = "mode", default)]
    pub mode: PluginMode,
    /// 声明式第一候选项触发规则列表（由宿主预编译用于零热路径 IPC 粗筛）；缺省为空。
    #[serde(rename = "matchRules", default)]
    pub match_rules: Vec<MatchRule>,
}

/// 插件形态 —— 决定唤醒方式与展示形态。
/// 与 PluginKind（内置/第三方）正交；序列化键名 "inline"/"panel"。
///
/// Inline = 触发词路由（trigger_keywords 生效）；Panel = 触发词不参与路由
/// （转为候选搜索关键字），仅经热键（hotkey）或候选项选中唤醒，且响应必须为
/// `CustomPanel{keep_search_bar: false}`（全窗口接管）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum PluginMode {
    /// 行内插件：仅关键词唤醒，结果/面板嵌入搜索窗口（保留搜索栏）。
    #[serde(rename = "inline")]
    Inline,
    /// 独立插件：触发词转为候选搜索关键字，仅经热键（hotkey）或候选项选中唤醒，
    /// 响应必须为 `CustomPanel{keep_search_bar: false}`（全窗口接管）。
    #[default]
    #[serde(rename = "panel")]
    Panel,
}

/// 插件种类 —— 区分内置（编译进二进制）与第三方（外部子进程）。
///
/// 跨 IPC 序列化（`PluginInfo.kind` / 前端行模型），也是 PluginManager 统一视图的判别字段；
/// 前端以 JSON 键名 "builtin"/"third-party" 作联合类型判断。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum PluginKind {
    /// 编译进二进制、由 inventory 自动发现的内置插件。
    #[serde(rename = "builtin")]
    Builtin,
    /// 外部子进程加载的第三方插件（子进程 + stdio JSON-RPC）。
    #[default]
    #[serde(rename = "third-party")]
    ThirdParty,
}

/// 插件层统一错误类型。
/// 服务于生命周期/查询/动作/设置相关错误在宿主与插件间传播。
#[derive(Debug, thiserror::Error)]
pub enum PluginError {
    #[error("Plugin not found: {0}")]
    NotFound(String),

    #[error("Plugin initialization failed: {0}")]
    InitFailed(String),

    #[error("Query failed: {0}")]
    QueryFailed(String),

    #[error("Action execution failed: {0}")]
    ActionFailed(String),

    #[error("Invalid setting: {0}")]
    InvalidSetting(String),
}

#[cfg(test)]
mod tests {
    use super::{
        PanelInteraction, PanelKeyAction, PanelKeyBinding, PanelQueryTrigger, PluginContext,
        QueryChannel, QueryRevisionGate,
    };
    use serde_json::json;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU64, Ordering};

    #[test]
    /// 验证门控：计数器未越过时当前查询仍有效，越过后失效。
    fn query_revision_gate_tracks_latest() {
        let latest = Arc::new(AtomicU64::new(2));
        let gate = QueryRevisionGate::new(2, latest.clone());
        assert!(gate.is_current(), "版本号与最新一致时应有效");
        assert_eq!(gate.revision(), 2);

        latest.fetch_add(1, Ordering::Relaxed);
        assert!(!gate.is_current(), "更新的查询到达后应失效");
    }

    #[test]
    /// 验证 PluginContext 门控默认行为与注入行为。
    fn plugin_context_gate_defaults_to_current() {
        let mut ctx = PluginContext::new("trace-1");
        assert!(ctx.is_query_current(), "无门控时应恒为最新");
        assert_eq!(ctx.query_revision(), 0);
        assert_eq!(
            ctx.query_channel,
            QueryChannel::Ui,
            "未显式注入时应缺省为 GUI 通道"
        );

        let latest = Arc::new(AtomicU64::new(1));
        ctx.set_query_revision_gate(QueryRevisionGate::new(1, latest));
        assert!(ctx.is_query_current());
    }

    #[test]
    /// 验证门控与句柄字段不参与序列化（不跨 RPC 传输），反序列化后为 None。
    fn plugin_context_skips_gate_in_serialization() {
        let mut ctx = PluginContext::new("trace-2");
        ctx.set_query_revision_gate(QueryRevisionGate::new(1, Arc::new(AtomicU64::new(1))));
        let json = serde_json::to_string(&ctx).expect("上下文应可序列化");
        assert!(
            !json.contains("revision") && !json.contains("gate"),
            "门控字段不应出现在序列化结果中: {}",
            json
        );
        assert!(
            !json.contains("handle"),
            "句柄字段不应出现在序列化结果中: {}",
            json
        );

        let roundtrip: PluginContext = serde_json::from_str(&json).expect("上下文应可反序列化");
        assert!(
            roundtrip.query_revision_gate.is_none(),
            "反序列化后门控应为 None"
        );
        assert!(roundtrip.is_query_current());
        assert_eq!(
            roundtrip.query_channel,
            QueryChannel::Ui,
            "通道字段应参与序列化且缺省为 GUI 通道"
        );
    }

    #[test]
    /// 验证通道与目标类型的序列化键名契约（serde-rename）。
    fn query_channel_and_target_type_serialize_with_stable_keys() {
        assert_eq!(
            serde_json::to_value(QueryChannel::Ui).unwrap(),
            json!("ui"),
            "GUI 通道键名应为 ui"
        );
        assert_eq!(
            serde_json::to_value(QueryChannel::Cli).unwrap(),
            json!("cli"),
            "CLI 通道键名应为 cli"
        );
        assert_eq!(
            serde_json::to_value(QueryChannel::Panel).unwrap(),
            json!("panel"),
            "面板通道键名应为 panel"
        );

        use super::TargetType;
        assert_eq!(
            serde_json::to_value(TargetType::Plugin).unwrap(),
            json!("Plugin"),
            "插件目标类型键名应与前端词表一致"
        );
        assert_eq!(
            serde_json::to_value(TargetType::Path).unwrap(),
            json!("Path")
        );
    }

    #[test]
    /// 验证面板交互策略的 JSON 字段名、枚举值和默认值。
    fn panel_interaction_serializes_with_stable_contract() {
        let interaction = PanelInteraction {
            query_trigger: PanelQueryTrigger::OnEnter,
            query_debounce_ms: 300,
            bindings: vec![PanelKeyBinding {
                key: "Enter".to_string(),
                action: PanelKeyAction::Confirm,
            }],
        };
        let value = serde_json::to_value(&interaction).expect("交互策略应可序列化");
        assert_eq!(
            value,
            json!({
                "queryTrigger": "onEnter",
                "queryDebounceMs": 300,
                // 完整传输契约：bindings 始终序列化（no-skip-serializing-if），缺省为空列表
                "bindings": [{"key": "Enter", "action": {"kind": "confirm"}}],
            })
        );

        let default_value: PanelInteraction =
            serde_json::from_value(json!({})).expect("缺失交互策略字段时应使用默认值");
        assert_eq!(default_value, PanelInteraction::default());
    }

    #[test]
    fn match_rule_and_outcome_wire_shapes_and_defaults() {
        use super::{
            CandidateMatchOutcome, CandidateMatchPreview, CandidateMatchRequest, MatchRule,
            MatchTier, PluginTriggerRef, RefineMode, TriggerAction, TriggerActionBehavior,
        };

        let regex_rule: MatchRule = serde_json::from_value(json!({
            "kind": "regex",
            "id": "url",
            "label": "Open URL",
            "pattern": "^https?://"
        }))
        .expect("regex rule should deserialize with defaults");
        match regex_rule {
            MatchRule::Regex {
                ambiguous,
                min_length,
                max_length,
                refine,
                ..
            } => {
                assert!(!ambiguous);
                assert_eq!(min_length, 1);
                assert_eq!(max_length, 2048);
                assert_eq!(refine, RefineMode::None);
            }
            _ => panic!("expected Regex"),
        }

        let keyword_rule: MatchRule = serde_json::from_value(json!({
            "kind": "keyword",
            "id": "kw",
            "label": "Keyword",
            "keywords": ["calc", "math"]
        }))
        .expect("keyword rule should deserialize with defaults");
        assert!(matches!(
            keyword_rule,
            MatchRule::Keyword {
                refine: RefineMode::None,
                ..
            }
        ));

        let over_rule: MatchRule = serde_json::from_value(json!({
            "kind": "over",
            "id": "tr",
            "label": "Translate"
        }))
        .expect("over rule should deserialize with defaults");
        match over_rule {
            MatchRule::Over {
                min_length,
                max_length,
                refine,
                ..
            } => {
                assert_eq!(min_length, 2);
                assert_eq!(max_length, 2048);
                assert_eq!(refine, RefineMode::None);
            }
            _ => panic!("expected Over"),
        }

        // MatchTier 数值顺序保证 Strict < Ambiguous < Fallback，方便 max() 强制只降级
        assert!(MatchTier::Strict < MatchTier::Ambiguous);
        assert!(MatchTier::Ambiguous < MatchTier::Fallback);

        let outcome = CandidateMatchOutcome::Unavailable;
        assert_eq!(
            serde_json::to_value(&outcome).unwrap()["status"],
            "unavailable"
        );
        assert_eq!(
            serde_json::to_value(CandidateMatchOutcome::Rejected).unwrap()["status"],
            "rejected"
        );

        let req: CandidateMatchRequest = serde_json::from_value(json!({
            "ruleId": "calc",
            "rawQuery": "1+2"
        }))
        .expect("CandidateMatchRequest should deserialize with isPaste default");
        assert!(!req.is_paste);

        let direct_behavior: TriggerActionBehavior =
            serde_json::from_value(json!({ "mode": "direct" }))
                .expect("Direct behavior should default hideWindow to true");
        assert_eq!(
            direct_behavior,
            TriggerActionBehavior::Direct { hide_window: true }
        );

        let session_behavior: TriggerActionBehavior =
            serde_json::from_value(json!({ "mode": "enterSession" }))
                .expect("EnterSession behavior should default autoConfirm to true");
        assert_eq!(
            session_behavior,
            TriggerActionBehavior::EnterSession {
                initial_query: None,
                auto_confirm: true
            }
        );

        let matched = CandidateMatchOutcome::Matched(CandidateMatchPreview {
            title: "= 3".to_string(),
            subtitle: "1+2".to_string(),
            icon: None,
            tier_override: Some(MatchTier::Ambiguous),
            actions: vec![TriggerAction {
                id: "copy".to_string(),
                label: "Copy".to_string(),
                icon: None,
                is_default: true,
                shortcut_key: "Enter".to_string(),
                behavior: direct_behavior,
            }],
        });
        let matched_json = serde_json::to_value(&matched).unwrap();
        assert_eq!(matched_json["status"], "matched");
        assert_eq!(matched_json["tierOverride"], "ambiguous");
        assert_eq!(matched_json["actions"][0]["behavior"]["hideWindow"], true);
        let roundtrip: CandidateMatchOutcome = serde_json::from_value(matched_json).unwrap();
        assert_eq!(roundtrip, matched);

        let trigger_ref = PluginTriggerRef {
            plugin_id: "calculator".to_string(),
            rule_id: "expr".to_string(),
        };
        let trigger_json = serde_json::to_value(&trigger_ref).unwrap();
        assert_eq!(
            trigger_json,
            json!({ "pluginId": "calculator", "ruleId": "expr" })
        );
    }

    #[test]
    fn legacy_query_list_item_action_and_metadata_deserialize_without_new_fields() {
        use super::{ListItem, PluginMetadata, Query, ResultAction};

        let q: Query = serde_json::from_value(json!({
            "id": "q1", "raw_query": "hi", "search_term": "hi"
        }))
        .expect("legacy Query must parse");
        assert!(!q.is_paste);

        let action: ResultAction = serde_json::from_value(json!({
            "id": "run", "label": "Run", "icon": {"type": "path", "value": ""}, "isDefault": true, "shortcutKey": ""
        }))
        .expect("legacy ResultAction must parse");
        assert!(!action.enters_session);
        assert!(!action.keep_window_open);

        let item: ListItem = serde_json::from_value(json!({
            "id": 1, "title": "t", "subtitle": "s", "icon": {"type": "path", "value": ""},
            "score": 1.0, "actions": [], "targetType": "App",
            "userArgCount": 0, "hasSystemParams": false, "triggerKeywords": []
        }))
        .expect("legacy ListItem must parse");
        assert!(item.source_badge.is_none());
        assert!(item.plugin_trigger.is_none());

        let meta: PluginMetadata = serde_json::from_value(json!({
            "id": "p1", "name": "Legacy", "version": "1.0.0",
            "description": "desc", "author": "author",
            "triggerKeywords": [], "supportedOs": ["windows"], "priority": 100
        }))
        .expect("legacy PluginMetadata must parse");
        assert!(meta.match_rules.is_empty());
    }

    #[tokio::test]
    async fn keyword_optimizer_and_injector_batch_defaults_delegate_itemwise() {
        use super::{
            Configurable, ExecutionTarget, KeywordInjector, KeywordOptimizer, SearchCandidate,
        };
        use crate::config::{ComponentCore, ComponentType, SettingDefinition};
        use crate::services::icon_request::IconRequest;
        use async_trait::async_trait;

        struct DefaultOpt(ComponentCore);
        impl Configurable for DefaultOpt {
            fn core(&self) -> &ComponentCore {
                &self.0
            }
            fn setting_schema(&self) -> Vec<SettingDefinition> {
                Vec::new()
            }
        }
        #[async_trait]
        impl KeywordOptimizer for DefaultOpt {
            async fn optimize(&self, keyword: &str) -> Vec<String> {
                vec![format!("{keyword}-opt")]
            }
            fn get_priority(&self) -> u32 {
                10
            }
        }

        struct DefaultInj(ComponentCore);
        impl Configurable for DefaultInj {
            fn core(&self) -> &ComponentCore {
                &self.0
            }
            fn setting_schema(&self) -> Vec<SettingDefinition> {
                Vec::new()
            }
        }
        #[async_trait]
        impl KeywordInjector for DefaultInj {
            async fn inject_keywords(&self, candidate: &SearchCandidate) -> Vec<String> {
                vec![format!("{}-inj", candidate.name)]
            }
        }

        let opt = DefaultOpt(ComponentCore::new(
            "opt".into(),
            "Opt".into(),
            String::new(),
            ComponentType::KeywordOptimizer,
            10,
        ));
        let opt_res = opt.optimize_batch(&["a".into(), "b".into()]).await;
        assert_eq!(opt_res, vec![vec!["a-opt"], vec!["b-opt"]]);
        assert!(opt.optimize_batch(&[]).await.is_empty());

        let inj = DefaultInj(ComponentCore::new(
            "inj".into(),
            "Inj".into(),
            String::new(),
            ComponentType::KeywordInjector,
            50,
        ));
        let candidates = vec![
            SearchCandidate {
                id: 1,
                name: "One".into(),
                icon: IconRequest::Path(String::new()),
                target: ExecutionTarget::Path("C:\\1.exe".into()),
                keywords: Vec::new(),
                bias: 0.0,
                trigger_keywords: Vec::new(),
            },
            SearchCandidate {
                id: 2,
                name: "Two".into(),
                icon: IconRequest::Path(String::new()),
                target: ExecutionTarget::Path("C:\\2.exe".into()),
                keywords: Vec::new(),
                bias: 0.0,
                trigger_keywords: Vec::new(),
            },
        ];
        let inj_res = inj.inject_keywords_batch(&candidates).await;
        assert_eq!(inj_res, vec![vec!["One-inj"], vec!["Two-inj"]]);
        assert!(inj.inject_keywords_batch(&[]).await.is_empty());
    }

    #[test]
    fn plugin_context_t_key_prefixes_plugin_id_without_global_state() {
        let mut ctx = PluginContext::new("trace-tkey");
        assert_eq!(ctx.t_key("greeting"), "greeting");

        ctx.with_plugin_id("com.example.demo".to_string());
        assert_eq!(ctx.t_key("greeting"), "plugin.com.example.demo.greeting");
        assert_eq!(
            ctx.t_key("settings.title"),
            "plugin.com.example.demo.settings.title"
        );
    }

    #[test]
    fn score_detail_cow_description_preserves_plain_json_string_wire_format() {
        use super::{ScoreDetail, ScoreDetailKind};
        use std::borrow::Cow;

        let detail = ScoreDetail {
            score: 12.5,
            weight: 1.0,
            description: Cow::Borrowed("固定偏移"),
            kind: ScoreDetailKind::Add,
        };
        let encoded = serde_json::to_value(&detail).expect("ScoreDetail 应可序列化");
        assert_eq!(
            encoded,
            json!({
                "score": 12.5,
                "weight": 1.0,
                "description": "固定偏移",
                "kind": "add"
            })
        );
        let decoded: ScoreDetail =
            serde_json::from_value(encoded).expect("ScoreDetail 应可反序列化");
        assert_eq!(decoded.description, "固定偏移");
        assert_eq!(decoded.kind, ScoreDetailKind::Add);
    }

    #[test]
    fn list_item_legacy_json_without_highlights_deserializes_to_empty() {
        let legacy_json = json!({
            "id": 7,
            "title": "Visual Studio Code",
            "subtitle": "C:\\VSCode\\Code.exe",
            "icon": { "type": "path", "value": "C:\\VSCode\\Code.exe" },
            "score": 42.5,
            "actions": [],
            "targetType": "App",
            "userArgCount": 0,
            "hasSystemParams": false,
            "triggerKeywords": ["code"]
        });

        let item: super::ListItem =
            serde_json::from_value(legacy_json).expect("旧版 ListItem JSON 应兼容反序列化");
        assert!(item.title_highlights.is_empty());
        assert!(item.subtitle_highlights.is_empty());

        let reencoded = serde_json::to_value(&item).expect("ListItem 应可完整序列化");
        assert_eq!(reencoded.get("titleHighlights"), Some(&json!([])));
        assert_eq!(reencoded.get("subtitleHighlights"), Some(&json!([])));
    }
}
