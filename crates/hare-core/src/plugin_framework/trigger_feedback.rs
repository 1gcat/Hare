//! 第一候选项触发的隐式正/负反馈内存存储与时间衰减模型。
//!
//! 职责：
//! 1. 维护规则亲和度表 `rule_affinity`（7 天半衰期指数衰减，上限 256 条 LRU 淘汰）；
//! 2. 维护查询级跳过/选用覆盖表 `query_overrides`（`Skipped` / `Preferred`，上限 256 条 LRU 淘汰）；
//! 3. 提供与 `SmartTriggerConfigComponent` 对接的无损运行态快照导入/导出能力。

use crate::utils::get_current_time;
use parking_lot::RwLock;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;

/// 规则亲和度指数时间衰减半衰期（7 天，单位：秒）。
pub const HALF_LIFE_SECS: f64 = 7.0 * 86400.0;

/// 反馈双表各自的 LRU 条目上限（防运行态文件随历史输入无限膨胀）。
pub const MAX_FEEDBACK_ENTRIES: usize = 256;

/// 查询级隐式反馈覆盖类型，用于微调当前精确查询下的第一候选项槽位。
///
/// 由 `TriggerFeedbackStore` 存储并经 `intent_arbiter::arbitrate_results` 消费；
/// 同时随 `TriggerFeedbackSnapshot` 序列化落盘至 `runtime_state.json`。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum QueryOverrideKind {
    /// 跳过负反馈：首位曾展示该插件动态项但用户选择了普通候选，下次同查询将其从 `Top` 降为 `AfterStrong`。
    #[default]
    #[serde(rename = "skipped")]
    Skipped,
    /// 主动选用正反馈：用户选中位于 `AfterStrong` 的该插件项，清除跳过抑制并允许 Tier 2 在同查询升至 `Top`。
    #[serde(rename = "preferred")]
    Preferred,
}

/// 规则亲和度表的持久化快照条目。
///
/// 仅在 `TriggerFeedbackSnapshot` 序列化与反序列化中使用，由 `TriggerFeedbackStore` 读写。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AffinitySnapshotEntry {
    /// 所属插件 ID。
    #[serde(rename = "plugin_id", default)]
    pub plugin_id: String,
    /// 触发规则 ID。
    #[serde(rename = "rule_id", default)]
    pub rule_id: String,
    /// 最近一次更新时衰减累积后的亲和分（非负有限浮点数）。
    #[serde(rename = "score", default)]
    pub score: f64,
    /// 最近一次确认更新的 Unix 秒时间戳。
    #[serde(rename = "last_confirmed_at", default)]
    pub last_confirmed_at: i64,
    /// 同秒内的单调访问序号，用于跨快照保持确定性 LRU 淘汰顺序。
    #[serde(rename = "seq", default)]
    pub seq: u64,
}

/// 查询级覆盖记录的持久化快照条目。
///
/// 仅在 `TriggerFeedbackSnapshot` 序列化与反序列化中使用，由 `TriggerFeedbackStore` 读写。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OverrideSnapshotEntry {
    /// 已归一化查询（trim + lowercase + 折叠连续空格）。
    #[serde(rename = "normalized_query", default)]
    pub normalized_query: String,
    /// 关联插件 ID。
    #[serde(rename = "plugin_id", default)]
    pub plugin_id: String,
    /// 覆盖语义（跳过降位 / 主动选用提权）。
    #[serde(rename = "kind", default)]
    pub kind: QueryOverrideKind,
    /// 最近一次写入的 Unix 秒时间戳。
    #[serde(rename = "updated_at", default)]
    pub updated_at: i64,
    /// 同秒内的单调访问序号，用于跨快照保持确定性 LRU 淘汰顺序。
    #[serde(rename = "seq", default)]
    pub seq: u64,
}

/// `TriggerFeedbackStore` 的可序列化运行态快照。
///
/// 由 `TriggerFeedbackStore::snapshot` 产出、`restore` 消费，
/// 经 `SmartTriggerConfigComponent` 写入与恢复 `runtime_state.json`。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct TriggerFeedbackSnapshot {
    /// 规则亲和度条目列表（上限 256 条）。
    #[serde(rename = "rule_affinity", default)]
    pub rule_affinity: Vec<AffinitySnapshotEntry>,
    /// 查询级跳过/选用覆盖条目列表（上限 256 条）。
    #[serde(rename = "query_overrides", default)]
    pub query_overrides: Vec<OverrideSnapshotEntry>,
}

/// 内存态单条规则亲和度记录。
///
/// 仅限本文件 (`trigger_feedback.rs`) 内使用。
#[derive(Debug, Clone)]
struct AffinityEntry {
    /// 最近一次更新时衰减累积后的亲和分。
    score: f64,
    /// 最近一次确认的 Unix 秒时间戳。
    last_confirmed_at: i64,
    /// 单调访问序号，保证同秒批量写入时的确定性 LRU 淘汰。
    seq: u64,
}

/// 内存态单条查询级覆盖记录。
///
/// 仅限本文件 (`trigger_feedback.rs`) 内使用。
#[derive(Debug, Clone)]
struct OverrideEntry {
    /// 覆盖类型（`Skipped` / `Preferred`）。
    kind: QueryOverrideKind,
    /// 最近一次更新的 Unix 秒时间戳。
    updated_at: i64,
    /// 单调访问序号，保证同秒批量写入时的确定性 LRU 淘汰。
    seq: u64,
}

/// `TriggerFeedbackStore` 的内部可变状态容器。
///
/// 由外层 `RwLock` 同步保护，仅限本文件 (`trigger_feedback.rs`) 内使用。
#[derive(Debug, Default)]
struct FeedbackInner {
    /// `(plugin_id, rule_id) -> 衰减亲和度`（上限 `MAX_FEEDBACK_ENTRIES`）。
    rule_affinity: HashMap<(String, String), AffinityEntry>,
    /// `(normalized_query, plugin_id) -> 查询级覆盖`（上限 `MAX_FEEDBACK_ENTRIES`）。
    query_overrides: HashMap<(String, String), OverrideEntry>,
    /// 全局单调递增写入序号。
    next_seq: u64,
}

impl FeedbackInner {
    /// 分配下一个单调写入序号。
    fn alloc_seq(&mut self) -> u64 {
        let seq = self.next_seq;
        self.next_seq = self.next_seq.saturating_add(1);
        seq
    }

    /// 当 `rule_affinity` 超出上限时，逐条淘汰 `(last_confirmed_at, seq)` 最旧的条目。
    fn evict_affinity_if_needed(&mut self) {
        while self.rule_affinity.len() > MAX_FEEDBACK_ENTRIES {
            let oldest_key = self
                .rule_affinity
                .iter()
                .min_by_key(|(_, entry)| (entry.last_confirmed_at, entry.seq))
                .map(|(key, _)| key.clone());
            match oldest_key {
                Some(key) => {
                    self.rule_affinity.remove(&key);
                }
                None => break,
            }
        }
    }

    /// 当 `query_overrides` 超出上限时，逐条淘汰 `(updated_at, seq)` 最旧的条目。
    fn evict_override_if_needed(&mut self) {
        while self.query_overrides.len() > MAX_FEEDBACK_ENTRIES {
            let oldest_key = self
                .query_overrides
                .iter()
                .min_by_key(|(_, entry)| (entry.updated_at, entry.seq))
                .map(|(key, _)| key.clone());
            match oldest_key {
                Some(key) => {
                    self.query_overrides.remove(&key);
                }
                None => break,
            }
        }
    }
}

/// 按时间差计算 7 天半衰期指数衰减因子。
///
/// 时钟回拨导致 `elapsed_secs < 0` 时钳位为 `0`，返回 `1.0`。
fn decay_factor(elapsed_secs: i64) -> f64 {
    let elapsed = elapsed_secs.max(0) as f64;
    0.5_f64.powf(elapsed / HALF_LIFE_SECS)
}

/// 第一候选项隐式正/负反馈存储。
///
/// 在 `hare-core` 中由 `SmartTriggerConfigComponent` 与 `SessionDispatcher` 共享持有；
/// 所有操作均为纯内存同步无阻塞锁操作（`parking_lot::RwLock`），绝不跨 `.await` 持锁。
#[derive(Debug, Default)]
pub struct TriggerFeedbackStore {
    /// 使用 `RwLock` 保护内部双表与 LRU 序号，支持高频读与低频确认/跳过写入并发。
    inner: RwLock<FeedbackInner>,
}

impl TriggerFeedbackStore {
    /// 创建空的隐式反馈存储。
    pub fn new() -> Self {
        Self {
            inner: RwLock::new(FeedbackInner::default()),
        }
    }

    /// 记录用户主动确认某插件的第一候选项（累积规则亲和，并在必要时清除跳过/记录主动选用）。
    ///
    /// 参数：
    /// - `plugin_id`：确认的插件 ID；
    /// - `rule_id`：命中的触发规则 ID；
    /// - `normalized_query`：已归一化查询串；
    /// - `was_after_strong`：本次确认前该项是否处于 `AfterStrong` 槽位（为 `true` 时记录 `Preferred`）。
    pub fn record_confirm(
        &self,
        plugin_id: &str,
        rule_id: &str,
        normalized_query: &str,
        was_after_strong: bool,
    ) {
        self.record_confirm_at(
            plugin_id,
            rule_id,
            normalized_query,
            was_after_strong,
            get_current_time(),
        );
    }

    /// 使用调用方给定时间戳记录确认反馈（便于单元测试精确验证半衰期衰减与 LRU 淘汰）。
    pub(crate) fn record_confirm_at(
        &self,
        plugin_id: &str,
        rule_id: &str,
        normalized_query: &str,
        was_after_strong: bool,
        now_secs: i64,
    ) {
        let mut inner = self.inner.write();

        if !plugin_id.is_empty() && !rule_id.is_empty() {
            let seq = inner.alloc_seq();
            let key = (plugin_id.to_string(), rule_id.to_string());
            if let Some(entry) = inner.rule_affinity.get_mut(&key) {
                let factor = decay_factor(now_secs - entry.last_confirmed_at);
                entry.score = entry.score * factor + 1.0;
                entry.last_confirmed_at = now_secs;
                entry.seq = seq;
            } else {
                inner.rule_affinity.insert(
                    key,
                    AffinityEntry {
                        score: 1.0,
                        last_confirmed_at: now_secs,
                        seq,
                    },
                );
                inner.evict_affinity_if_needed();
            }
        }

        if !normalized_query.is_empty() && !plugin_id.is_empty() {
            let override_key = (normalized_query.to_string(), plugin_id.to_string());
            if was_after_strong {
                let seq = inner.alloc_seq();
                inner.query_overrides.insert(
                    override_key,
                    OverrideEntry {
                        kind: QueryOverrideKind::Preferred,
                        updated_at: now_secs,
                        seq,
                    },
                );
                inner.evict_override_if_needed();
            } else {
                match inner
                    .query_overrides
                    .get(&override_key)
                    .map(|entry| entry.kind)
                {
                    Some(QueryOverrideKind::Skipped) => {
                        inner.query_overrides.remove(&override_key);
                    }
                    Some(QueryOverrideKind::Preferred) => {
                        let seq = inner.alloc_seq();
                        if let Some(entry) = inner.query_overrides.get_mut(&override_key) {
                            entry.updated_at = now_secs;
                            entry.seq = seq;
                        }
                    }
                    None => {}
                }
            }
        }
    }

    /// 记录用户跳过首位动态插件并确认后方普通搜索候选的负反馈。
    ///
    /// 参数：`normalized_query` 为已归一化查询；`skipped_plugin_id` 为当时排第 1 位的动态插件 ID。
    pub fn record_skip(&self, normalized_query: &str, skipped_plugin_id: &str) {
        self.record_skip_at(normalized_query, skipped_plugin_id, get_current_time());
    }

    /// 使用调用方给定时间戳记录跳过负反馈（供单元测试精确校验 LRU 顺序）。
    pub(crate) fn record_skip_at(
        &self,
        normalized_query: &str,
        skipped_plugin_id: &str,
        now_secs: i64,
    ) {
        if normalized_query.is_empty() || skipped_plugin_id.is_empty() {
            return;
        }
        let mut inner = self.inner.write();
        let seq = inner.alloc_seq();
        inner.query_overrides.insert(
            (normalized_query.to_string(), skipped_plugin_id.to_string()),
            OverrideEntry {
                kind: QueryOverrideKind::Skipped,
                updated_at: now_secs,
                seq,
            },
        );
        inner.evict_override_if_needed();
    }

    /// 读取指定插件规则在当前时刻衰减后的亲和分（未记录过时返回 `0.0`）。
    pub fn affinity_score(&self, plugin_id: &str, rule_id: &str) -> f64 {
        self.affinity_score_at(plugin_id, rule_id, get_current_time())
    }

    /// 读取指定插件规则在给定时间戳衰减后的亲和分。
    pub(crate) fn affinity_score_at(&self, plugin_id: &str, rule_id: &str, now_secs: i64) -> f64 {
        let inner = self.inner.read();
        let Some(entry) = inner
            .rule_affinity
            .get(&(plugin_id.to_string(), rule_id.to_string()))
        else {
            return 0.0;
        };
        entry.score * decay_factor(now_secs - entry.last_confirmed_at)
    }

    /// 查询当前归一化输入对指定插件是否存在查询级覆盖（`Skipped` / `Preferred`）。
    pub fn query_override(
        &self,
        normalized_query: &str,
        plugin_id: &str,
    ) -> Option<QueryOverrideKind> {
        let inner = self.inner.read();
        inner
            .query_overrides
            .get(&(normalized_query.to_string(), plugin_id.to_string()))
            .map(|entry| entry.kind)
    }

    /// 移除指定插件的全部隐式反馈记录（规则亲和分与查询级覆盖）。
    ///
    /// 参数：`plugin_id` - 待清理的插件 ID。
    /// 返回：若至少移除了一条记录则返回 `true`，否则返回 `false`。
    pub fn remove_plugin(&self, plugin_id: &str) -> bool {
        let mut inner = self.inner.write();
        let before_affinity = inner.rule_affinity.len();
        let before_override = inner.query_overrides.len();
        inner.rule_affinity.retain(|(pid, _), _| pid != plugin_id);
        inner.query_overrides.retain(|(_, pid), _| pid != plugin_id);
        inner.rule_affinity.len() != before_affinity
            || inner.query_overrides.len() != before_override
    }

    /// 导出可序列化的确定性运行态快照（供写入 `runtime_state.json`）。
    pub fn snapshot(&self) -> TriggerFeedbackSnapshot {
        let inner = self.inner.read();

        let mut rule_affinity: Vec<AffinitySnapshotEntry> = inner
            .rule_affinity
            .iter()
            .map(|((plugin_id, rule_id), entry)| AffinitySnapshotEntry {
                plugin_id: plugin_id.clone(),
                rule_id: rule_id.clone(),
                score: entry.score,
                last_confirmed_at: entry.last_confirmed_at,
                seq: entry.seq,
            })
            .collect();
        rule_affinity.sort_by(|a, b| {
            a.plugin_id
                .cmp(&b.plugin_id)
                .then_with(|| a.rule_id.cmp(&b.rule_id))
        });

        let mut query_overrides: Vec<OverrideSnapshotEntry> = inner
            .query_overrides
            .iter()
            .map(
                |((normalized_query, plugin_id), entry)| OverrideSnapshotEntry {
                    normalized_query: normalized_query.clone(),
                    plugin_id: plugin_id.clone(),
                    kind: entry.kind,
                    updated_at: entry.updated_at,
                    seq: entry.seq,
                },
            )
            .collect();
        query_overrides.sort_by(|a, b| {
            a.normalized_query
                .cmp(&b.normalized_query)
                .then_with(|| a.plugin_id.cmp(&b.plugin_id))
        });

        TriggerFeedbackSnapshot {
            rule_affinity,
            query_overrides,
        }
    }

    /// 从持久化的运行态快照重建内部状态，并重新强制执行双表 256 条 LRU 上限。
    pub fn restore(&self, snapshot: TriggerFeedbackSnapshot) {
        let mut rebuilt = FeedbackInner::default();
        let mut max_seq = 0u64;

        for entry in snapshot.rule_affinity {
            if entry.plugin_id.is_empty()
                || entry.rule_id.is_empty()
                || !entry.score.is_finite()
                || entry.score <= 0.0
            {
                continue;
            }
            max_seq = max_seq.max(entry.seq);
            rebuilt.rule_affinity.insert(
                (entry.plugin_id, entry.rule_id),
                AffinityEntry {
                    score: entry.score,
                    last_confirmed_at: entry.last_confirmed_at,
                    seq: entry.seq,
                },
            );
        }

        for entry in snapshot.query_overrides {
            if entry.normalized_query.is_empty() || entry.plugin_id.is_empty() {
                continue;
            }
            max_seq = max_seq.max(entry.seq);
            rebuilt.query_overrides.insert(
                (entry.normalized_query, entry.plugin_id),
                OverrideEntry {
                    kind: entry.kind,
                    updated_at: entry.updated_at,
                    seq: entry.seq,
                },
            );
        }

        rebuilt.next_seq = max_seq.saturating_add(1);
        rebuilt.evict_affinity_if_needed();
        rebuilt.evict_override_if_needed();
        *self.inner.write() = rebuilt;
    }
}

#[cfg(test)]
mod tests {
    use super::{
        QueryOverrideKind, TriggerFeedbackSnapshot, TriggerFeedbackStore, HALF_LIFE_SECS,
        MAX_FEEDBACK_ENTRIES,
    };

    /// 验证 7 天半衰期指数衰减、两表 256 条 LRU 上限淘汰及 snapshot/restore 往返一致性。
    #[test]
    fn feedback_decays_and_evicts_at_256_cap() {
        let store = TriggerFeedbackStore::new();
        let base_ts = 1_700_000_000i64;
        let seven_days = HALF_LIFE_SECS as i64;

        // 1. 7 天半衰期指数衰减与衰减后累加
        store.record_confirm_at("com.ex.calc", "expr", "1+2", false, base_ts);
        let at_zero = store.affinity_score_at("com.ex.calc", "expr", base_ts);
        assert!(
            (at_zero - 1.0).abs() < 1e-9,
            "初始确认应计为 1.0: {at_zero}"
        );

        let after_one_half_life =
            store.affinity_score_at("com.ex.calc", "expr", base_ts + seven_days);
        assert!(
            (after_one_half_life - 0.5).abs() < 1e-9,
            "经过 7 天应衰减为 0.5: {after_one_half_life}"
        );

        let after_two_half_lives =
            store.affinity_score_at("com.ex.calc", "expr", base_ts + seven_days * 2);
        assert!(
            (after_two_half_lives - 0.25).abs() < 1e-9,
            "经过 14 天应衰减为 0.25: {after_two_half_lives}"
        );

        store.record_confirm_at("com.ex.calc", "expr", "1+2", false, base_ts + seven_days);
        let accumulated = store.affinity_score_at("com.ex.calc", "expr", base_ts + seven_days);
        assert!(
            (accumulated - 1.5).abs() < 1e-9,
            "7 天后再次确认应衰减累加为 1.5: {accumulated}"
        );

        // 2. rule_affinity 表超 256 条时按 LRU 淘汰最旧条目
        let cap_store = TriggerFeedbackStore::new();
        for i in 0..MAX_FEEDBACK_ENTRIES {
            let pid = format!("plugin-{i:03}");
            cap_store.record_confirm_at(&pid, "rule", "q", false, base_ts);
        }
        // 刷新 plugin-000 的最近使用时间，使其不应被下一批淘汰
        cap_store.record_confirm_at("plugin-000", "rule", "q", false, base_ts);
        // 再插入 2 条新记录：应淘汰最早未刷新的 plugin-001 和 plugin-002
        cap_store.record_confirm_at("plugin-extra-1", "rule", "q", false, base_ts);
        cap_store.record_confirm_at("plugin-extra-2", "rule", "q", false, base_ts);

        assert!(
            cap_store.affinity_score_at("plugin-000", "rule", base_ts) > 1.5,
            "被重新确认刷新的 plugin-000 不应被 LRU 淘汰"
        );
        assert_eq!(
            cap_store.affinity_score_at("plugin-001", "rule", base_ts),
            0.0,
            "最旧未访问的 plugin-001 应被淘汰"
        );
        assert_eq!(
            cap_store.affinity_score_at("plugin-002", "rule", base_ts),
            0.0,
            "次旧未访问的 plugin-002 应被淘汰"
        );
        assert!(
            cap_store.affinity_score_at("plugin-003", "rule", base_ts) > 0.0,
            "plugin-003 应保留在 256 上限内"
        );
        assert!(
            cap_store.affinity_score_at("plugin-extra-2", "rule", base_ts) > 0.0,
            "新插入条目应存在"
        );

        // 3. query_overrides 表超 256 条时同样按 LRU 淘汰最旧条目
        for i in 0..MAX_FEEDBACK_ENTRIES {
            let q = format!("query-{i:03}");
            cap_store.record_skip_at(&q, "plugin-skip", base_ts);
        }
        // 刷新 query-000
        cap_store.record_skip_at("query-000", "plugin-skip", base_ts);
        // 插入 1 条新覆盖项：应淘汰 query-001
        cap_store.record_skip_at("query-extra", "plugin-skip", base_ts);

        assert_eq!(
            cap_store.query_override("query-000", "plugin-skip"),
            Some(QueryOverrideKind::Skipped),
            "被刷新的 query-000 应保留"
        );
        assert_eq!(
            cap_store.query_override("query-001", "plugin-skip"),
            None,
            "最旧未刷新的 query-001 应被淘汰"
        );
        assert_eq!(
            cap_store.query_override("query-002", "plugin-skip"),
            Some(QueryOverrideKind::Skipped),
            "query-002 应保留"
        );
        assert_eq!(
            cap_store.query_override("query-extra", "plugin-skip"),
            Some(QueryOverrideKind::Skipped),
            "新插入的 query-extra 应保留"
        );

        // 4. snapshot / restore JSON 往返一致且继续维持 256 上限
        let snap = cap_store.snapshot();
        assert_eq!(snap.rule_affinity.len(), MAX_FEEDBACK_ENTRIES);
        assert_eq!(snap.query_overrides.len(), MAX_FEEDBACK_ENTRIES);

        let json_val = serde_json::to_value(&snap).expect("快照应可无损序列化为 JSON");
        let parsed: TriggerFeedbackSnapshot =
            serde_json::from_value(json_val).expect("快照 JSON 应可无损反序列化");

        let restored = TriggerFeedbackStore::new();
        restored.restore(parsed);
        assert!(
            (restored.affinity_score_at("plugin-000", "rule", base_ts)
                - cap_store.affinity_score_at("plugin-000", "rule", base_ts))
            .abs()
                < 1e-9
        );
        assert_eq!(
            restored.query_override("query-000", "plugin-skip"),
            Some(QueryOverrideKind::Skipped)
        );
        assert_eq!(restored.query_override("query-001", "plugin-skip"), None);

        // 恢复后再插入新条目，仍淘汰当前最旧条目而非刚恢复的新近条目
        restored.record_skip_at("query-after-restore", "plugin-skip", base_ts);
        assert_eq!(
            restored.query_override("query-002", "plugin-skip"),
            None,
            "恢复后再次插入应继续准确淘汰最旧的 query-002"
        );
        assert_eq!(
            restored.query_override("query-after-restore", "plugin-skip"),
            Some(QueryOverrideKind::Skipped)
        );
    }

    /// 验证跳过设置 `Skipped` 降位，再次从 `AfterStrong` 主动选用该插件后清除 `Skipped` 并记录 `Preferred`。
    #[test]
    fn skip_sets_demotion_and_reselect_clears_to_preferred() {
        let store = TriggerFeedbackStore::new();
        let now = 1_700_000_000i64;

        store.record_skip_at("github.com", "url-detect", now);
        assert_eq!(
            store.query_override("github.com", "url-detect"),
            Some(QueryOverrideKind::Skipped)
        );

        // 用户从 AfterStrong 位置主动确认该插件：清 Skipped 并置 Preferred，同时累积规则亲和
        store.record_confirm_at("url-detect", "url", "github.com", true, now + 10);
        assert_eq!(
            store.query_override("github.com", "url-detect"),
            Some(QueryOverrideKind::Preferred)
        );
        assert!(
            (store.affinity_score_at("url-detect", "url", now + 10) - 1.0).abs() < 1e-9,
            "主动选用同时应计入规则亲和"
        );

        // 后续已成为 Top 项时确认（was_after_strong = false）不得抹除 Preferred 记忆
        store.record_confirm_at("url-detect", "url", "github.com", false, now + 20);
        assert_eq!(
            store.query_override("github.com", "url-detect"),
            Some(QueryOverrideKind::Preferred)
        );

        // 若某查询此前仅处于 Skipped 且在非 AfterStrong 位置被主动确认，应清除 Skipped
        store.record_skip_at("other", "calc", now);
        assert_eq!(
            store.query_override("other", "calc"),
            Some(QueryOverrideKind::Skipped)
        );
        store.record_confirm_at("calc", "expr", "other", false, now + 30);
        assert_eq!(store.query_override("other", "calc"), None);
    }
}
