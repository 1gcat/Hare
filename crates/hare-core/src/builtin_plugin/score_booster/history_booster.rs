use crate::core::config::setting_builders::SchemaBuilder;
use crate::utils::{days_between, generate_current_date, get_current_time};
use async_trait::async_trait;
use hare_plugin_api::config::{
    ComponentCore, ComponentType, ConfigError, Configurable, SettingDefinition,
};
use hare_plugin_api::{
    CandidateArbiterSignals, CandidateId, CandidateIndex, QueryRevisionGate, ScoreBooster,
    ScoreDetail, ScoreDetailKind, ScoredCandidate,
};
use parking_lot::RwLock;
use serde::{Deserialize, Serialize};
use std::borrow::Cow;
use std::collections::{HashMap, HashSet, VecDeque};
use tracing::{error, warn};

/// 历史启动记录保留的唯一目标上限，超出时淘汰 `latest_launch_time` 最旧的条目，防止运行态无界增长。
const MAX_HISTORY_ENTRIES: usize = 2000;

/// 历史记录增强器的强类型配置结构。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HistoryBoosterSettings {
    #[serde(rename = "history_weight", default = "default_history_weight")]
    pub history_weight: f64,
    #[serde(
        rename = "recent_habit_weight",
        default = "default_recent_habit_weight"
    )]
    pub recent_habit_weight: f64,
    #[serde(rename = "temporal_weight", default = "default_temporal_weight")]
    pub temporal_weight: f64,
    #[serde(rename = "temporal_decay", default = "default_temporal_decay")]
    pub temporal_decay: f64,
}

impl Default for HistoryBoosterSettings {
    fn default() -> Self {
        Self {
            history_weight: default_history_weight(),
            recent_habit_weight: default_recent_habit_weight(),
            temporal_weight: default_temporal_weight(),
            temporal_decay: default_temporal_decay(),
        }
    }
}

fn default_history_weight() -> f64 {
    0.8
}
fn default_recent_habit_weight() -> f64 {
    1.5
}
fn default_temporal_weight() -> f64 {
    0.5
}
fn default_temporal_decay() -> f64 {
    10800.0
}

/// 历史记录增强器的持久化运行态快照。
///
/// 由 `HistoryBoosterInner::snapshot` 产出、`HistoryBoosterInner::restore` 消费，
/// 经 ConfigManager 写入独立的运行态文件（与用户配置分离）。仅限本文件内使用。
#[derive(Debug, Clone, Serialize, Deserialize)]
struct HistoryBoosterState {
    /// 最近 7 天启动次数桶，由新到旧排列
    #[serde(rename = "launch_time", default)]
    launch_time: Vec<LaunchBucketState>,
    /// 历史总启动次数：目标标识 → 累计启动次数
    #[serde(rename = "history_launch_time", default)]
    history_launch_time: HashMap<String, u64>,
    /// 最近一次启动时间：目标标识 → unix 秒时间戳
    #[serde(rename = "latest_launch_time", default)]
    latest_launch_time: HashMap<String, i64>,
}

/// 单个日期桶的运行态快照（该日各目标的启动次数）。
/// 仅限本文件内使用，作为 `HistoryBoosterState::launch_time` 的元素。
#[derive(Debug, Clone, Serialize, Deserialize)]
struct LaunchBucketState {
    /// 桶所属日期（`%Y-%m-%d`，本地时区）
    #[serde(rename = "date", default)]
    date: String,
    /// 该日各目标的启动次数：目标标识 → 次数
    #[serde(rename = "counts", default)]
    counts: HashMap<String, u64>,
}

/// 历史记录增强器内部实现（受外层 `RwLock` 保护，内部使用轻量 `HashMap`）。
#[derive(Debug)]
struct HistoryBoosterInner {
    /// 最近 7 天的启动次数桶：由新到旧，每桶携带所属日期
    launch_time: VecDeque<(String, HashMap<String, u64>)>,
    /// 历史总启动次数
    history_launch_time: HashMap<String, u64>,
    /// 最近一次启动时间（时间戳）
    latest_launch_time: HashMap<String, i64>,
}

impl HistoryBoosterInner {
    fn new() -> Self {
        let mut launch_time = VecDeque::new();
        launch_time.push_front((generate_current_date(), HashMap::new()));
        HistoryBoosterInner {
            launch_time,
            history_launch_time: HashMap::new(),
            latest_launch_time: HashMap::new(),
        }
    }

    /// 记录程序启动，更新所有统计数据并在超出 [`MAX_HISTORY_ENTRIES`] 时淘汰最久未启动条目。
    fn record_launch(&mut self, method_text: &str) {
        self.record_launch_at(method_text, get_current_time());
    }

    /// 在指定时间戳记录程序启动（供生产路径与确定性单元测试共用）。
    ///
    /// 参数：`method_text` - 候选项唯一目标标识；`current_time` - unix 秒时间戳。
    fn record_launch_at(&mut self, method_text: &str, current_time: i64) {
        // 确保日期信息已更新
        self.update_launch_info();

        let method_key = method_text.to_string();

        // 更新今日启动次数（front 桶恒为今天，见 update_launch_info）
        self.launch_time[0]
            .1
            .entry(method_key.clone())
            .and_modify(|count| *count += 1)
            .or_insert(1);

        // 更新历史总启动次数
        self.history_launch_time
            .entry(method_key.clone())
            .and_modify(|count| *count += 1)
            .or_insert(1);

        // 更新最近启动时间
        self.latest_launch_time.insert(method_key, current_time);

        self.evict_if_over_cap();
    }

    /// 若条目总数超过 [`MAX_HISTORY_ENTRIES`]，按 `latest_launch_time` 从最旧开始淘汰多余条目，
    /// 并同步清理 `history_launch_time`、`latest_launch_time` 与 7 天启动桶中的残留键。
    fn evict_if_over_cap(&mut self) {
        if self.history_launch_time.len() <= MAX_HISTORY_ENTRIES
            && self.latest_launch_time.len() <= MAX_HISTORY_ENTRIES
        {
            return;
        }
        let all_keys: HashSet<&String> = self
            .history_launch_time
            .keys()
            .chain(self.latest_launch_time.keys())
            .collect();
        if all_keys.len() <= MAX_HISTORY_ENTRIES {
            return;
        }
        let mut keys_with_time: Vec<(String, i64)> = all_keys
            .into_iter()
            .map(|k| {
                let ts = self.latest_launch_time.get(k).copied().unwrap_or(i64::MIN);
                (k.clone(), ts)
            })
            .collect();
        keys_with_time.sort_by(|a, b| a.1.cmp(&b.1).then_with(|| a.0.cmp(&b.0)));
        let remove_count = keys_with_time.len() - MAX_HISTORY_ENTRIES;
        for (key, _) in keys_with_time.into_iter().take(remove_count) {
            self.history_launch_time.remove(&key);
            self.latest_launch_time.remove(&key);
            for (_, bucket) in &mut self.launch_time {
                bucket.remove(&key);
            }
        }
    }

    /// 计算历史总分（基于所有历史启动次数，对数缩放）
    fn calculate_history_score(&self, method_text: &str) -> f64 {
        if let Some(&count) = self.history_launch_time.get(method_text) {
            (count as f64).ln_1p()
        } else {
            0.0
        }
    }

    /// 计算近期习惯分数（基于最近7天的启动次数，带衰减）
    fn calculate_recent_habit_score(&self, method_text: &str) -> f64 {
        let mut result: f64 = 0.0;
        let mut k: f64 = 1.0;
        self.launch_time.iter().for_each(|(_, day)| {
            if let Some(&time) = day.get(method_text) {
                result += (time as f64) * k;
            }
            k /= 1.3
        });
        result
    }

    /// 计算近期热度分数（对时钟回拨导致的负时间差钳位为 0，衰减常数下限钳位为 1，防止除零或无穷大）。
    ///
    /// 参数：`method_text` - 候选标识；`current_time` - 本轮查询统一采样的当前时间戳；`temporal_decay` - 衰减常数（秒）。
    /// 返回：有限非负短期热度分。
    fn calculate_temporal_score(
        &self,
        method_text: &str,
        current_time: i64,
        temporal_decay: i64,
    ) -> f64 {
        if let Some(&last_launch_time) = self.latest_launch_time.get(method_text) {
            let time_diff = current_time.saturating_sub(last_launch_time).max(0);
            let decay = temporal_decay.max(1) as f64;
            let k = 6.0;
            k / (1.0 + (time_diff as f64) / (decay + 1.0))
        } else {
            0.0
        }
    }

    /// 将 7 天桶对齐到今天：按实际天数补齐中间空桶，跨度 ≥7 天时旧桶全部作废。
    /// 调用方：记录启动前、恢复运行态后。
    fn update_launch_info(&mut self) {
        let today = generate_current_date();
        if self.launch_time.front().map(|(date, _)| date.as_str()) == Some(today.as_str()) {
            return;
        }

        match self
            .launch_time
            .front()
            .and_then(|(date, _)| days_between(date, &today))
        {
            // 与今天相差 1..7 天：逐日补齐空桶
            Some(days) if days < 7 => {
                for _ in 0..days {
                    self.launch_time.push_front((today.clone(), HashMap::new()));
                }
            }
            // 跨度 ≥7 天 / 日期无法解析 / 时钟回拨：旧桶全部过期，以今天重建
            _ => {
                self.launch_time.clear();
                self.launch_time.push_front((today, HashMap::new()));
            }
        }

        while self.launch_time.len() > 7 {
            self.launch_time.pop_back();
        }
    }

    /// 导出运行态快照（供 ConfigManager 写入运行态文件）
    fn snapshot(&self) -> HistoryBoosterState {
        HistoryBoosterState {
            launch_time: self
                .launch_time
                .iter()
                .map(|(date, counts)| LaunchBucketState {
                    date: date.clone(),
                    counts: counts.clone(),
                })
                .collect(),
            history_launch_time: self.history_launch_time.clone(),
            latest_launch_time: self.latest_launch_time.clone(),
        }
    }

    /// 从运行态快照重建内部状态并强制执行条目上限（日期桶对齐由调用方随后执行）。
    fn restore(state: HistoryBoosterState) -> Self {
        let launch_time = state
            .launch_time
            .into_iter()
            .map(|bucket| (bucket.date, bucket.counts))
            .collect();
        let mut inner = HistoryBoosterInner {
            launch_time,
            history_launch_time: state.history_launch_time,
            latest_launch_time: state.latest_launch_time,
        };
        inner.evict_if_over_cap();
        inner
    }
}

/// 历史记录增强器 - 基于历史启动次数、近期习惯和热度对候选项进行分数增强
#[derive(Debug)]
pub struct HistoryBooster {
    core: ComponentCore,
    inner: RwLock<HistoryBoosterInner>,
    settings: RwLock<HistoryBoosterSettings>,
}

impl Default for HistoryBooster {
    fn default() -> Self {
        Self::new()
    }
}

impl HistoryBooster {
    pub fn new() -> Self {
        HistoryBooster {
            core: ComponentCore::new(
                "history-booster".to_string(),
                t_key!("history-booster", "name").to_string(),
                t_key!("history-booster", "description").to_string(),
                ComponentType::ScoreBooster,
                0,
            ),
            inner: RwLock::new(HistoryBoosterInner::new()),
            settings: RwLock::new(HistoryBoosterSettings::default()),
        }
    }
}

#[async_trait]
impl Configurable for HistoryBooster {
    fn core(&self) -> &ComponentCore {
        &self.core
    }

    fn setting_schema(&self) -> Vec<SettingDefinition> {
        vec![
            SchemaBuilder::number(
                "history_weight",
                t_key!("history-booster", "fields.history_weight.label"),
                t_key!("history-booster", "fields.history_weight.desc"),
            )
            .note(t_key!("history-booster", "fields.history_weight.note"))
            .group(t_key!("history-booster", "groups.weight"))
            .order(0)
            .default(0.8)
            .min(0.0)
            .max(10.0)
            .step(0.1)
            .build(),
            SchemaBuilder::number(
                "recent_habit_weight",
                t_key!("history-booster", "fields.recent_habit_weight.label"),
                t_key!("history-booster", "fields.recent_habit_weight.desc"),
            )
            .note(t_key!("history-booster", "fields.recent_habit_weight.note"))
            .group(t_key!("history-booster", "groups.weight"))
            .order(1)
            .default(1.5)
            .min(0.0)
            .max(10.0)
            .step(0.1)
            .build(),
            SchemaBuilder::number(
                "temporal_weight",
                t_key!("history-booster", "fields.temporal_weight.label"),
                t_key!("history-booster", "fields.temporal_weight.desc"),
            )
            .note(t_key!("history-booster", "fields.temporal_weight.note"))
            .group(t_key!("history-booster", "groups.weight"))
            .order(2)
            .default(0.5)
            .min(0.0)
            .max(10.0)
            .step(0.1)
            .build(),
            SchemaBuilder::number(
                "temporal_decay",
                t_key!("history-booster", "fields.temporal_decay.label"),
                t_key!("history-booster", "fields.temporal_decay.desc"),
            )
            .group(t_key!("history-booster", "groups.decay"))
            .order(3)
            .default(10800.0)
            .min(60.0)
            .max(86400.0)
            .step(60.0)
            .build(),
        ]
    }

    fn get_settings(&self) -> serde_json::Value {
        serde_json::to_value(self.settings.read().clone()).unwrap_or_default()
    }

    async fn apply_settings(&self, settings: serde_json::Value) -> Result<(), ConfigError> {
        let parsed: HistoryBoosterSettings = serde_json::from_value(settings).unwrap_or_default();
        *self.settings.write() = parsed;
        Ok(())
    }

    /// 导出启动历史运行态（启动次数桶、总次数、最近启动时间）
    fn runtime_state(&self) -> Option<serde_json::Value> {
        serde_json::to_value(self.inner.read().snapshot()).ok()
    }

    /// 恢复启动历史运行态，并按当前日期对齐 7 天桶。
    /// 运行态文件损坏时告警并从空历史开始（不影响配置项）。
    fn restore_runtime_state(&self, state: serde_json::Value) {
        match serde_json::from_value::<HistoryBoosterState>(state) {
            Ok(snapshot) => {
                let mut inner = self.inner.write();
                *inner = HistoryBoosterInner::restore(snapshot);
                inner.update_launch_info();
            }
            Err(e) => warn!("[HistoryBooster] 运行态恢复失败，使用空历史: {}", e),
        }
    }
}

#[async_trait]
impl ScoreBooster for HistoryBooster {
    /// 记录候选项被选中启动
    async fn record(&self, candidate_id: CandidateId, index: &CandidateIndex, _query: &str) {
        if let Some(entry) = index.get(candidate_id) {
            let method_text = entry.target.payload();
            self.inner.write().record_launch(method_text);
        } else {
            error!(
                "[HistoryBooster] 无法找到候选项数据，无法记录启动，candidate_id: {}",
                candidate_id
            );
        }
    }

    /// 基于历史启动数据增强候选项分数
    async fn boost(
        &self,
        candidates: &mut Vec<ScoredCandidate>,
        index: &CandidateIndex,
        query: &str,
    ) {
        self.apply_boost(candidates, index, query, true);
    }

    /// 热路径快速历史增强：当上游产出完整 `signals` 时跳过 `detailed_score` 分配，
    /// 当上游为第三方引擎（`signals` 为空）时写入零堆 `Cow::Borrowed` 明细以保证 `IntentArbiter` 回落等价；
    /// 按 256 条分块释放读锁并检查 `QueryRevisionGate` 协作取消。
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
        let settings = self.settings.read().clone();
        let temporal_decay = if settings.temporal_decay.is_finite() {
            (settings.temporal_decay as i64).max(1)
        } else {
            default_temporal_decay() as i64
        };
        let current_time = get_current_time();
        let write_details = signals.len() != candidates.len();

        let ctx = HistoryBoostContext {
            index,
            query,
            settings: &settings,
            temporal_decay,
            current_time,
            write_details,
        };

        let mut chunks = candidates.chunks_mut(256).peekable();
        while let Some(chunk) = chunks.next() {
            {
                let inner = self.inner.read();
                Self::apply_boost_chunk(chunk, &inner, &ctx);
            }
            if chunks.peek().is_some() {
                if gate.is_some_and(|g| !g.is_current()) {
                    return false;
                }
                tokio::task::consume_budget().await;
                if gate.is_some_and(|g| !g.is_current()) {
                    return false;
                }
            }
        }
        true
    }
}

/// 历史分数增强单轮只读参数上下文（仅限本文件内 `HistoryBooster::apply_boost_chunk` 使用）。
struct HistoryBoostContext<'a> {
    /// 轻量化候选索引。
    index: &'a CandidateIndex,
    /// 当前查询词。
    query: &'a str,
    /// 本轮采样的权重配置快照。
    settings: &'a HistoryBoosterSettings,
    /// 合法钳位后的时间衰减常数（秒）。
    temporal_decay: i64,
    /// 本轮统一采样的 unix 秒时间戳。
    current_time: i64,
    /// 是否向 `detailed_score` 写入明细：内置快路径（`signals` 与候选等长）时为 `false`，
    /// `boost` 完整路径或远端引擎快路径回落（`signals.len() != candidates.len()`）时为 `true`。
    write_details: bool,
}

impl HistoryBooster {
    /// 对完整候选列表执行历史增强（供 `boost` 调试路径使用）。
    fn apply_boost(
        &self,
        candidates: &mut [ScoredCandidate],
        index: &CandidateIndex,
        query: &str,
        write_details: bool,
    ) {
        let settings = self.settings.read().clone();
        let temporal_decay = if settings.temporal_decay.is_finite() {
            (settings.temporal_decay as i64).max(1)
        } else {
            default_temporal_decay() as i64
        };
        let current_time = get_current_time();
        let inner = self.inner.read();
        let ctx = HistoryBoostContext {
            index,
            query,
            settings: &settings,
            temporal_decay,
            current_time,
            write_details,
        };
        Self::apply_boost_chunk(candidates, &inner, &ctx);
    }

    /// 对单个切片执行历史分数计算；`ctx.write_details == false` 时实现零 `ScoreDetail` 分配。
    fn apply_boost_chunk(
        candidates: &mut [ScoredCandidate],
        inner: &HistoryBoosterInner,
        ctx: &HistoryBoostContext<'_>,
    ) {
        for candidate in candidates.iter_mut() {
            let method_text = match ctx.index.get(candidate.candidate_id) {
                Some(entry) => entry.target.payload(),
                None => continue,
            };

            let history_score = inner.calculate_history_score(method_text);
            let recent_habit_score = inner.calculate_recent_habit_score(method_text);
            let temporal_score =
                inner.calculate_temporal_score(method_text, ctx.current_time, ctx.temporal_decay);

            // 动态权重总和
            let dynamic_score = ctx.settings.history_weight * history_score
                + ctx.settings.recent_habit_weight * recent_habit_score
                + ctx.settings.temporal_weight * temporal_score;

            // 基础分抑制因子：基础匹配分过低时抑制动态权重加成
            // 避免高频使用的无关程序挤占低频使用的精准匹配程序
            // 当用户没有输入时，不启用抑制因子
            let base_score = candidate.score;
            let suppression_factor = if ctx.query.is_empty() {
                1.0
            } else {
                (base_score / 15.0).clamp(0.0, 1.0)
            };

            let boost_value = dynamic_score * suppression_factor;
            candidate.score += boost_value;

            if ctx.write_details {
                candidate.detailed_score.push(ScoreDetail {
                    score: history_score,
                    weight: ctx.settings.history_weight,
                    description: Cow::Borrowed("历史启动分数"),
                    kind: ScoreDetailKind::Add,
                });
                candidate.detailed_score.push(ScoreDetail {
                    score: recent_habit_score,
                    weight: ctx.settings.recent_habit_weight,
                    description: Cow::Borrowed("近期习惯分数"),
                    kind: ScoreDetailKind::Add,
                });
                candidate.detailed_score.push(ScoreDetail {
                    score: temporal_score,
                    weight: ctx.settings.temporal_weight,
                    description: Cow::Borrowed("短期热度分数"),
                    kind: ScoreDetailKind::Add,
                });
                candidate.detailed_score.push(ScoreDetail {
                    score: suppression_factor,
                    weight: 1.0,
                    description: Cow::Borrowed("基础分抑制因子"),
                    kind: ScoreDetailKind::Multiply,
                });
            }
        }
    }
}

use crate::plugin_framework::builtin_registry::ScoreBoosterEntry;
use std::sync::Arc;

pub(crate) fn build_history_booster() -> (Arc<dyn Configurable>, Arc<dyn ScoreBooster>) {
    let booster: Arc<dyn ScoreBooster> = Arc::new(HistoryBooster::new());
    let configurable: Arc<dyn Configurable> = booster.clone();
    (configurable, booster)
}

::inventory::submit! {
    ScoreBoosterEntry {
        component_id: "history-booster",
        priority: 0,
        factory: build_history_booster,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backward_clock_jump_and_invalid_decay_always_produce_finite_temporal_score() {
        let mut inner = HistoryBoosterInner::new();
        inner.record_launch_at("app.exe", 1_700_000_000);

        // 1. 系统时钟大幅回拨（current_time < last_launch_time）：时间差钳位为 0，返回有限最大值 6.0
        let jumped = inner.calculate_temporal_score("app.exe", 1_699_900_000, 10_800);
        assert!(jumped.is_finite() && !jumped.is_nan());
        assert!((jumped - 6.0).abs() < 1e-9);

        // 2. 极端时间戳与非正衰减常数（包括 -1 曾导致分母为 0）：结果仍有限且非 NaN/Inf
        let zero_decay = inner.calculate_temporal_score("app.exe", 1_700_000_010, 0);
        let neg_decay = inner.calculate_temporal_score("app.exe", 1_700_000_010, -1);
        let min_clock = inner.calculate_temporal_score("app.exe", i64::MIN, -100);
        for score in [zero_decay, neg_decay, min_clock] {
            assert!(
                score.is_finite() && score >= 0.0,
                "短期热度分必须有限且非负，实际: {score}"
            );
        }
    }

    #[test]
    fn history_booster_enforces_max_entries_cap_by_evicting_oldest() {
        let mut inner = HistoryBoosterInner::new();
        let total = MAX_HISTORY_ENTRIES + 50;
        for i in 0..total {
            inner.record_launch_at(&format!("app-{i:04}.exe"), 1_000 + i as i64);
        }

        assert_eq!(inner.history_launch_time.len(), MAX_HISTORY_ENTRIES);
        assert_eq!(inner.latest_launch_time.len(), MAX_HISTORY_ENTRIES);

        // 最早的 50 条（时间戳 1000..1050）应全部被淘汰，最新条目必须保留
        for i in 0..50 {
            let key = format!("app-{i:04}.exe");
            assert!(
                !inner.history_launch_time.contains_key(&key),
                "最旧条目 {key} 应已淘汰"
            );
            assert!(!inner.latest_launch_time.contains_key(&key));
            assert!(
                inner
                    .launch_time
                    .iter()
                    .all(|(_, bucket)| !bucket.contains_key(&key)),
                "7 天桶中的淘汰条目 {key} 也应同步清理"
            );
        }
        let newest = format!("app-{:04}.exe", total - 1);
        assert!(inner.history_launch_time.contains_key(&newest));
        assert!(inner.latest_launch_time.contains_key(&newest));
    }
}
