//! `file-search` 插件本地 Frecency（频率 + 时间衰减）记忆存储与 `runtime_state` 序列化。
//!
//! 维护最多 1,000 条已触发文件/目录的衰减使用分值，供 `FileSearchPlugin` 在无显式 `sort:`
//! 指令时融合排序，并通过 `Configurable::runtime_state()` / `restore_runtime_state()` 持久化。

use std::collections::HashMap;

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// 默认最大保留的历史访问路径条目上限（Top-1,000 LRU）。
pub const DEFAULT_MAX_FRECENCY_ENTRIES: usize = 1000;

/// 运行态载荷格式版本号。
const RUNTIME_STATE_VERSION: u32 = 1;
/// 指数时间衰减半衰期（7 天，单位秒）。
const FRECENCY_HALF_LIFE_SECS: f64 = 7.0 * 86_400.0;
/// Frecency 融合分渐近上限。
///
/// `filesearch_core::ranking` 相邻字面分层间距为 `1,000,000`，同层内深度/近因/长度最大加成为
/// `510,464`（字面层间最小裕度 `489,536`）；拼音层含精确子层 `200,000` 后最高为 `1,710,464`，
/// 距最低字面子串层 `2,000,000` 的最坏跨层裕度为 `289,536`。取 `250,000.0`（严格小于
/// `289,536`）可确保任意满额 Frecency 加成均永不跨越分层边界。
const MAX_FRECENCY_BOOST: f64 = 250_000.0;
/// 饱和曲线半饱和衰减分值（1 次刚打开的记录可产生 `50,000` 加成，足以克服同层 25 级深度差异）。
const FRECENCY_SATURATION_PIVOT: f64 = 4.0;
/// 持久化与内存累积衰减分的安全有限上界（防止超大持久化浮点相加溢出为 `INFINITY`）。
const MAX_STORED_FRECENCY_SCORE: f64 = 1e12;

/// 单条已打开/定位路径的衰减使用统计。
#[derive(Debug, Clone, Serialize, Deserialize)]
struct FrecencyEntry {
    /// 截至 `last_used_unix_secs` 的累积衰减频率分。
    score: f64,
    /// 最近一次记录打开或定位动作的 Unix 时间戳（秒）。
    last_used_unix_secs: u64,
    /// 累计打开/定位次数（仅用于诊断与同分参考）。
    #[serde(default)]
    count: u64,
}

/// 持久化至 `runtime_state.json` 的版本化运行态载荷。
#[derive(Debug, Clone, Serialize, Deserialize)]
struct RuntimeStatePayload {
    /// 运行态结构版本号。
    version: u32,
    /// 规范化路径键到统计条目的映射表。
    entries: HashMap<String, FrecencyEntry>,
}

/// 基于指数时间衰减与容量封顶的路径使用频率记忆表。
#[derive(Debug, Clone)]
pub struct FrecencyStore {
    /// 允许保留的最大路径条目数。
    max_entries: usize,
    /// 规范化路径键（Windows 下统一斜杠并转小写）到衰减频率统计的映射。
    entries: HashMap<String, FrecencyEntry>,
}

impl Default for FrecencyStore {
    fn default() -> Self {
        Self::new(DEFAULT_MAX_FRECENCY_ENTRIES)
    }
}

impl FrecencyStore {
    /// 创建指定容量上限的空记忆表。
    ///
    /// 参数：`max_entries` 为最大缓存路径条目数（`0` 表示禁用记录）。
    pub fn new(max_entries: usize) -> Self {
        Self {
            max_entries,
            entries: HashMap::new(),
        }
    }

    /// 返回当前已记录的唯一路径条目数量。
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// 判断记忆表是否为空。
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// 记录一次成功的文件打开或定位动作，在超出容量时淘汰最低衰减分/最旧条目。
    ///
    /// 参数：
    /// - `path`：目标文件或目录完整路径；
    /// - `now_unix_secs`：当前 Unix 时间戳（秒）。
    pub fn record(&mut self, path: &str, now_unix_secs: u64) {
        if self.max_entries == 0 {
            return;
        }
        let key = normalize_path_key(path);
        if key.is_empty() {
            return;
        }

        match self.entries.get_mut(&key) {
            Some(entry) => {
                let dt = now_unix_secs.saturating_sub(entry.last_used_unix_secs);
                let decayed = entry.score * decay_factor(dt);
                entry.score = (decayed + 1.0).min(MAX_STORED_FRECENCY_SCORE);
                entry.last_used_unix_secs = entry.last_used_unix_secs.max(now_unix_secs);
                entry.count = entry.count.saturating_add(1);
            }
            None => {
                self.entries.insert(
                    key,
                    FrecencyEntry {
                        score: 1.0,
                        last_used_unix_secs: now_unix_secs,
                        count: 1,
                    },
                );
            }
        }

        self.evict_excess(now_unix_secs);
    }

    /// 计算给定路径在时刻 `now_unix_secs` 下的衰减加成分数；未记录路径返回 `0.0`。
    ///
    /// 参数：
    /// - `path`：待评分路径（自动按平台规则归一化）；
    /// - `now_unix_secs`：当前 Unix 时间戳（秒）。
    ///
    /// 返回：`[0.0, MAX_FRECENCY_BOOST)` 区间内的单调光滑衰减加成值。
    pub fn boost_for(&self, path: &str, now_unix_secs: u64) -> f64 {
        let key = normalize_path_key(path);
        let Some(entry) = self.entries.get(&key) else {
            return 0.0;
        };
        let dt = now_unix_secs.saturating_sub(entry.last_used_unix_secs);
        let decayed = entry.score * decay_factor(dt);
        if !decayed.is_finite() || decayed <= 0.0 {
            return 0.0;
        }
        MAX_FRECENCY_BOOST * (decayed / (decayed + FRECENCY_SATURATION_PIVOT))
    }

    /// 导出为可写入宿主 `runtime_state.json` 的 JSON 载荷。
    pub fn to_runtime_state(&self) -> Value {
        let payload = RuntimeStatePayload {
            version: RUNTIME_STATE_VERSION,
            entries: self.entries.clone(),
        };
        serde_json::to_value(payload).unwrap_or(Value::Null)
    }

    /// 从宿主 `runtime_state.json` 恢复记忆表；遇到损坏或格式不兼容数据时安全降级为空表。
    ///
    /// 参数：
    /// - `value`：持久化 JSON 对象；
    /// - `max_entries`：恢复后的最大容量上限（超限自动按衰减分/时间淘汰）。
    pub fn from_runtime_state(value: Value, max_entries: usize) -> Self {
        let Ok(payload) = serde_json::from_value::<RuntimeStatePayload>(value) else {
            tracing::warn!("file-search 运行态 JSON 结构无效，已降级为空 Frecency 表");
            return Self::new(max_entries);
        };
        if payload.version != RUNTIME_STATE_VERSION {
            tracing::warn!(
                version = payload.version,
                "file-search 运行态版本不受支持，已降级为空 Frecency 表"
            );
            return Self::new(max_entries);
        }

        let mut store = Self::new(max_entries);
        if max_entries == 0 {
            return store;
        }

        let mut max_ts = 0u64;
        for (raw_key, entry) in payload.entries {
            if !entry.score.is_finite() || entry.score <= 0.0 {
                continue;
            }
            let key = normalize_path_key(&raw_key);
            if key.is_empty() {
                continue;
            }
            let clamped_score = entry.score.min(MAX_STORED_FRECENCY_SCORE);
            let sanitized = FrecencyEntry {
                score: clamped_score,
                last_used_unix_secs: entry.last_used_unix_secs,
                count: entry.count,
            };
            max_ts = max_ts.max(sanitized.last_used_unix_secs);
            store
                .entries
                .entry(key)
                .and_modify(|existing| {
                    let (newer_ts, merged_score) =
                        if sanitized.last_used_unix_secs >= existing.last_used_unix_secs {
                            let dt = sanitized
                                .last_used_unix_secs
                                .saturating_sub(existing.last_used_unix_secs);
                            (
                                sanitized.last_used_unix_secs,
                                sanitized.score + existing.score * decay_factor(dt),
                            )
                        } else {
                            let dt = existing
                                .last_used_unix_secs
                                .saturating_sub(sanitized.last_used_unix_secs);
                            (
                                existing.last_used_unix_secs,
                                existing.score + sanitized.score * decay_factor(dt),
                            )
                        };
                    existing.last_used_unix_secs = newer_ts;
                    existing.score = if merged_score.is_finite() {
                        merged_score.min(MAX_STORED_FRECENCY_SCORE)
                    } else {
                        MAX_STORED_FRECENCY_SCORE
                    };
                    existing.count = existing.count.saturating_add(sanitized.count);
                })
                .or_insert(sanitized);
        }

        store.evict_excess(max_ts);
        store
    }

    /// 当条目数超出 `max_entries` 时，按参考时刻 `now_unix_secs` 淘汰最低衰减分/最旧条目。
    ///
    /// 单条溢出（常规 `record()` 路径）执行 $O(N)$ 线性扫描；
    /// 批量溢出（例如超限持久化运行态恢复）执行一次 $O(N \log N)$ 排序并一次性裁剪全部多余键。
    fn evict_excess(&mut self, now_unix_secs: u64) {
        let len = self.entries.len();
        if len <= self.max_entries {
            return;
        }
        if self.max_entries == 0 {
            self.entries.clear();
            return;
        }
        if len == self.max_entries + 1 {
            let victim = self
                .entries
                .iter()
                .min_by(|(ka, ea), (kb, eb)| {
                    decayed_score(ea, now_unix_secs)
                        .total_cmp(&decayed_score(eb, now_unix_secs))
                        .then_with(|| ea.last_used_unix_secs.cmp(&eb.last_used_unix_secs))
                        .then_with(|| ka.cmp(kb))
                })
                .map(|(k, _)| k.clone());
            if let Some(key) = victim {
                self.entries.remove(&key);
            }
            return;
        }

        let excess = len - self.max_entries;
        let mut ranked: Vec<(f64, u64, String)> = self
            .entries
            .iter()
            .map(|(k, e)| {
                (
                    decayed_score(e, now_unix_secs),
                    e.last_used_unix_secs,
                    k.clone(),
                )
            })
            .collect();
        ranked.sort_unstable_by(|a, b| {
            a.0.total_cmp(&b.0)
                .then_with(|| a.1.cmp(&b.1))
                .then_with(|| a.2.cmp(&b.2))
        });
        for (_, _, key) in ranked.into_iter().take(excess) {
            self.entries.remove(&key);
        }
    }
}

/// 计算单条记录在参考时刻 `now_unix_secs` 下的衰减原始分值。
#[inline]
fn decayed_score(entry: &FrecencyEntry, now_unix_secs: u64) -> f64 {
    entry.score * decay_factor(now_unix_secs.saturating_sub(entry.last_used_unix_secs))
}

/// 按 7 天半衰期计算经过 `dt_secs` 秒后的指数衰减因子。
#[inline]
fn decay_factor(dt_secs: u64) -> f64 {
    if dt_secs == 0 {
        1.0
    } else {
        (-std::f64::consts::LN_2 * (dt_secs as f64) / FRECENCY_HALF_LIFE_SECS).exp()
    }
}

/// 规范化路径键（裁剪空白；Windows 下统一反斜杠并转小写实现大小写不敏感合并）。
fn normalize_path_key(path: &str) -> String {
    let trimmed = path.trim();
    #[cfg(windows)]
    {
        trimmed.replace('/', "\\").to_lowercase()
    }
    #[cfg(not(windows))]
    {
        trimmed.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn frecency_store_boosts_opened_path_caps_at_1000_and_roundtrips_runtime_state() {
        let mut store = FrecencyStore::new(1000);
        for i in 0..1050 {
            store.record(&format!(r"C:\tmp\f{i}.txt"), 1_700_000_000 + i as u64);
        }
        assert_eq!(store.len(), 1000);
        let json = store.to_runtime_state();
        let restored = FrecencyStore::from_runtime_state(json, 1000);
        assert!(restored.boost_for(r"C:\tmp\f1049.txt", 1_700_001_100) > 0.0);
        assert_eq!(restored.boost_for(r"C:\tmp\f0.txt", 1_700_001_100), 0.0);
    }

    #[test]
    fn frecency_store_decays_over_time_normalizes_keys_and_degrades_corrupt_state() {
        let mut store = FrecencyStore::new(100);
        #[cfg(windows)]
        let (recorded_path, queried_path) = (r"C:/Work/Report.PDF", r"c:\work\report.pdf");
        #[cfg(not(windows))]
        let (recorded_path, queried_path) = ("  /work/Report.PDF  ", "/work/Report.PDF");

        store.record(recorded_path, 1_700_000_000);
        let immediate = store.boost_for(queried_path, 1_700_000_000);
        let after_7_days = store.boost_for(queried_path, 1_700_000_000 + 7 * 86_400);
        let after_30_days = store.boost_for(queried_path, 1_700_000_000 + 30 * 86_400);
        assert!(immediate > after_7_days);
        assert!(after_7_days > after_30_days);
        assert!(after_30_days > 0.0);

        // 畸形与版本不匹配 JSON 必须安全降级为空表。
        let malformed = FrecencyStore::from_runtime_state(json!({ "garbage": true }), 1000);
        assert!(malformed.is_empty());
        let wrong_ver =
            FrecencyStore::from_runtime_state(json!({ "version": 999, "entries": {} }), 1000);
        assert!(wrong_ver.is_empty());
    }

    #[test]
    fn max_frecency_boost_never_crosses_ranking_tier_boundaries() {
        use filesearch_core::proto::SearchHit;
        use filesearch_core::ranking::score_launcher_hit;

        let now_ft = 133_900_000_000_000_000u64;
        // 深度 0、刚修改、极短名称的拼音精确命中（含引擎内部精确拼音子层 +200_000 上界）。
        let pinyin_depth0_hit = SearchHit {
            path: r"C:\中".to_string(),
            name: "中".to_string(),
            is_dir: false,
            size: Some(1),
            modified_ft: Some(now_ft as i64),
            match_score: 0,
            matched_via_pinyin: true,
        };
        let pinyin_exact_max =
            score_launcher_hit(&pinyin_depth0_hit, &["zhong"], now_ft) + 200_000.0;

        // 极深路径（> 255 层）、无近期修改时间、超长名称的字面子串命中。
        let deep_prefix = format!(
            r"C:\{}\",
            (0..260)
                .map(|i| format!("d{i}"))
                .collect::<Vec<_>>()
                .join("\\")
        );
        let deep_sub_name = format!(
            "prefix_{}_zhong_{}_suffix.bin",
            "a".repeat(40),
            "b".repeat(40)
        );
        let deep_substring_hit = SearchHit {
            path: format!("{deep_prefix}{deep_sub_name}"),
            name: deep_sub_name,
            is_dir: false,
            size: Some(1),
            modified_ft: None,
            match_score: 0,
            matched_via_pinyin: false,
        };
        let deep_substring_score = score_launcher_hit(&deep_substring_hit, &["zhong"], now_ft);
        assert!(
            pinyin_exact_max + MAX_FRECENCY_BOOST < deep_substring_score,
            "pinyin exact max ({pinyin_exact_max}) + MAX_FRECENCY_BOOST ({MAX_FRECENCY_BOOST}) must stay strictly below deep literal substring ({deep_substring_score})"
        );

        // 深度 0、刚修改的前缀字面命中叠加满额 Frecency 后，仍必须严格低于极深精确命中。
        let prefix_depth0_hit = SearchHit {
            path: r"C:\ab.txt".to_string(),
            name: "ab.txt".to_string(),
            is_dir: false,
            size: Some(1),
            modified_ft: Some(now_ft as i64),
            match_score: 0,
            matched_via_pinyin: false,
        };
        let prefix_depth0_score = score_launcher_hit(&prefix_depth0_hit, &["a"], now_ft);
        let deep_exact_hit = SearchHit {
            path: format!("{deep_prefix}a.txt"),
            name: "a.txt".to_string(),
            is_dir: false,
            size: Some(1),
            modified_ft: None,
            match_score: 0,
            matched_via_pinyin: false,
        };
        let deep_exact_score = score_launcher_hit(&deep_exact_hit, &["a"], now_ft);
        assert!(
            prefix_depth0_score + MAX_FRECENCY_BOOST < deep_exact_score,
            "depth-0 prefix ({prefix_depth0_score}) + MAX_FRECENCY_BOOST ({MAX_FRECENCY_BOOST}) must stay strictly below deep exact ({deep_exact_score})"
        );
    }

    #[test]
    fn runtime_state_merges_duplicate_keys_with_decay_guards_infinity_and_evicts_oversized_batch() {
        let t_old = 1_700_000_000u64;
        let t_new = t_old + 7 * 86_400; // 恰好经过一个半衰期（7 天）

        // (a) 归一化键碰撞时，较旧条目必须按 (newer_ts - older_ts) 衰减后再与新条目累加。
        #[cfg(windows)]
        let (dup_a, dup_b, dup_query) =
            (r"C:/Work/Dup.txt", r"c:\work\dup.txt", r"C:\Work\Dup.txt");
        #[cfg(not(windows))]
        let (dup_a, dup_b, dup_query) = ("  /work/Dup.txt  ", "/work/Dup.txt", "/work/Dup.txt");

        let dup_json = json!({
            "version": 1,
            "entries": {
                dup_a: { "score": 10.0, "last_used_unix_secs": t_old, "count": 5 },
                dup_b: { "score": 2.0, "last_used_unix_secs": t_new, "count": 2 }
            }
        });
        let merged = FrecencyStore::from_runtime_state(dup_json, 100);
        assert_eq!(merged.len(), 1);
        let merged_boost = merged.boost_for(dup_query, t_new);
        let expected_score = 2.0 + 10.0 * 0.5;
        let expected_boost =
            MAX_FRECENCY_BOOST * (expected_score / (expected_score + FRECENCY_SATURATION_PIVOT));
        assert!(
            (merged_boost - expected_boost).abs() < 1e-6,
            "merged boost ({merged_boost}) should equal decayed sum boost ({expected_boost})"
        );

        // (b) 两个 1e308 超大有限浮点碰撞时不得溢出为 INFINITY，也不得破坏 boost_for 与淘汰排序。
        #[cfg(windows)]
        let (huge_a, huge_b, huge_query) = (r"C:/Huge/A.txt", r"c:\huge\a.txt", r"C:\Huge\A.txt");
        #[cfg(not(windows))]
        let (huge_a, huge_b, huge_query) = ("  /huge/A.txt  ", "/huge/A.txt", "/huge/A.txt");

        let huge_json = json!({
            "version": 1,
            "entries": {
                huge_a: { "score": 1e308, "last_used_unix_secs": t_new, "count": 1 },
                huge_b: { "score": 1e308, "last_used_unix_secs": t_new, "count": 1 },
                r"C:\Huge\Normal.txt": { "score": 5.0, "last_used_unix_secs": t_new, "count": 1 }
            }
        });
        let huge_store = FrecencyStore::from_runtime_state(huge_json, 1);
        assert_eq!(huge_store.len(), 1);
        let huge_boost = huge_store.boost_for(huge_query, t_new);
        assert!(huge_boost.is_finite() && huge_boost > 0.0 && huge_boost <= MAX_FRECENCY_BOOST);
        assert!(
            huge_store
                .entries
                .values()
                .all(|e| e.score.is_finite() && e.score <= MAX_STORED_FRECENCY_SCORE)
        );

        // (c) 超大持久化条目集（2,500 条）一次性按衰减分批量裁剪至 max_entries 且保留最高分。
        let mut big_entries = serde_json::Map::new();
        for i in 0..2_500usize {
            big_entries.insert(
                format!(r"C:\bulk\file_{i:04}.txt"),
                json!({
                    "score": (i + 1) as f64,
                    "last_used_unix_secs": t_new,
                    "count": 1
                }),
            );
        }
        let capped = FrecencyStore::from_runtime_state(
            json!({ "version": 1, "entries": big_entries }),
            1000,
        );
        assert_eq!(capped.len(), 1000);
        assert!(capped.boost_for(r"C:\bulk\file_2499.txt", t_new) > 0.0);
        assert!(capped.boost_for(r"C:\bulk\file_1500.txt", t_new) > 0.0);
        assert_eq!(capped.boost_for(r"C:\bulk\file_1499.txt", t_new), 0.0);
        assert_eq!(capped.boost_for(r"C:\bulk\file_0000.txt", t_new), 0.0);
    }
}
