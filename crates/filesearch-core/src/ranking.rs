//! 启动器相关性评分、`sort:` 指令探测与跨卷命中排序比较器。
//!
//! 严格维持 6 级匹配分层，确保同一查询下任何路径深度或修改时间都无法跨越分层边界：
//! 1. 精确文件名或精确去扩展名词干（字面命中）
//! 2. 前缀字面命中
//! 3. 词边界字面命中（支持空格、`_`、`-`、`.`、`(`、`[`、`/`、`\` 与驼峰边界 `camelCase`）
//! 4. 普通子串字面命中
//! 5. 拼音命中（`matched_via_pinyin == true`）
//! 6. 按需紧凑模糊子序列命中（`TIER_FUZZY`，严格低于 [`TIER_PINYIN`]）
//!
//! 同层内按路径深度浅者优先，叠加受严格上限约束的 7 天/30 天修改时间近因微调与名称长度微调。

use core::cmp::Ordering;
use std::time::{SystemTime, UNIX_EPOCH};

use memchr::memmem;

use crate::filetime::FILETIME_UNIX_EPOCH;
use crate::fold::fold;
use crate::proto::SearchHit;
use crate::query::engine::sort_extension_with_group;
use crate::query::{UtcClock, parse_query_at};
use crate::types::{SortDir, SortKey, SortSpec};

/// 第 1 层基分：精确文件名或精确词干（字面命中）。
const TIER_EXACT: f64 = 5_000_000.0;
/// 第 2 层基分：前缀字面命中。
const TIER_PREFIX: f64 = 4_000_000.0;
/// 第 3 层基分：词边界字面命中（含分隔符与驼峰边界）。
const TIER_WORD_BOUNDARY: f64 = 3_000_000.0;
/// 第 4 层基分：普通子串字面命中（或纯过滤无文本词查询）。
const TIER_SUBSTRING: f64 = 2_000_000.0;
/// 第 5 层基分：拼音命中（所有分层加成后仍严格低于 [`TIER_SUBSTRING`]）。
pub(crate) const TIER_PINYIN: f64 = 1_000_000.0;
/// 第 6 层基分：按需紧凑模糊子序列命中（所有加成后仍严格低于 [`TIER_PINYIN`]）。
pub(crate) const TIER_FUZZY: f64 = 500_000.0;

/// 模糊命中 `nucleo-matcher` 归一化得分上限，确保叠加深度/近因/长度加成后仍严格低于 [`TIER_PINYIN`]。
const MAX_FUZZY_NUCLEO_BONUS: f64 = 200_000.0;
/// 将 `nucleo-matcher` 原始分线性映射到 `[0, MAX_FUZZY_NUCLEO_BONUS]` 的缩放系数。
const FUZZY_NUCLEO_SCORE_SCALE: f64 = 200.0;
/// 模糊层每浅一层路径的固定加成（上限 `255 * 1_000.0 = 255_000.0`），确保总分严格小于 [`TIER_PINYIN`]。
const FUZZY_DEPTH_BONUS_PER_LEVEL: f64 = 1_000.0;
/// 模糊层条目级附加分理论上限（深度 0 + 最大近因加成：`255 * 1_000.0 + 400.0 = 255_400.0`），供上界剪枝复用。
pub(crate) const MAX_FUZZY_ENTRY_SCORE_BONUS: f64 =
    (MAX_DEPTH_BONUS_LEVELS as f64) * FUZZY_DEPTH_BONUS_PER_LEVEL + MAX_RECENCY_BONUS;

/// 精确全名相对于精确去扩展名词干的同层微调加成。
const EXACT_FULL_NAME_BONUS: f64 = 500.0;
/// 参与深度加成封顶的最大目录层级数（与 `entry_depth` 的 `u8` 上限对齐）。
const MAX_DEPTH_BONUS_LEVELS: u32 = 255;
/// 每浅一层路径的固定加成；远高于 `EXACT_FULL_NAME_BONUS + MAX_RECENCY_BONUS + MAX_LEN_BONUS`，
/// 保证同层内浅路径严格优于深路径。
const DEPTH_BONUS_PER_LEVEL: f64 = 2_000.0;
/// 7 天/30 天时间衰减最大加成（严格小于单层路径深度步长）。
const MAX_RECENCY_BONUS: f64 = 400.0;
/// 条目级附加分理论上限（深度 0 + 最大近因加成：`255 * 2_000.0 + 400.0 = 510_400.0`），供 `NameId` 上界剪枝复用。
pub(crate) const MAX_ENTRY_SCORE_BONUS: f64 =
    (MAX_DEPTH_BONUS_LEVELS as f64) * DEPTH_BONUS_PER_LEVEL + MAX_RECENCY_BONUS;
/// 7 天边界处的近因加成底线（线性过渡至 30 天归零）。
const SEVEN_DAY_FLOOR_BONUS: f64 = 200.0;
/// 短文件名最大加成（仅用于同深度、同近因窗口下的微调）。
const MAX_LEN_BONUS: usize = 64;

/// Windows FILETIME 每天的 100 ns 刻数。
const TICKS_PER_DAY: u64 = 86_400 * 10_000_000;
/// 7 天对应的 100 ns 刻数。
const SEVEN_DAYS_TICKS: u64 = 7 * TICKS_PER_DAY;
/// 30 天对应的 100 ns 刻数。
const THIRTY_DAYS_TICKS: u64 = 30 * TICKS_PER_DAY;

/// 获取当前系统 UTC 时间对应的 Windows FILETIME（100 ns 刻）。
pub(crate) fn current_filetime_u64() -> u64 {
    let ticks = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0u64, |d| {
            u64::try_from(d.as_nanos() / 100).unwrap_or(u64::MAX)
        });
    (FILETIME_UNIX_EPOCH as u64).saturating_add(ticks)
}

/// 依据启动器相关性模型对单条 [`SearchHit`] 进行打分（分数越高越靠前）。
///
/// 参数：
/// - `hit`：待评估的命中条目；
/// - `query_terms`：查询词文本切片（内部统一做大小写/变音折叠后匹配，并保留原始文件名用于驼峰边界识别）；
/// - `now_ft`：当前 UTC FILETIME（100 ns 刻），用于计算 7 天/30 天修改时间近因微调。
///
/// 返回：非负综合相关性分值；严格保证 5 层分级不越界，同层内浅路径优于深路径。
pub fn score_launcher_hit(hit: &SearchHit, query_terms: &[&str], now_ft: u64) -> f64 {
    let raw_name = hit.name.as_bytes();
    let folded_name = fold(raw_name);
    let folded_terms: Vec<Vec<u8>> = query_terms
        .iter()
        .map(|t| fold(t.as_bytes()))
        .filter(|t| !t.is_empty())
        .collect();
    let term_refs: Vec<&[u8]> = folded_terms.iter().map(Vec::as_slice).collect();
    let term_finders: Vec<memmem::Finder<'_>> =
        term_refs.iter().map(|&t| memmem::Finder::new(t)).collect();
    let joined = join_folded_terms(&term_refs);
    let depth = path_depth(&hit.path);

    score_launcher_entry(&ScoreInput {
        raw_name,
        match_hay: &folded_name,
        is_dir: hit.is_dir,
        depth,
        modified_ft: hit.modified_ft,
        matched_via_pinyin: hit.matched_via_pinyin,
        pinyin_subtier: 0,
        term_finders: &term_finders,
        joined_term: joined.as_deref(),
        wildcard_finder: None,
        now_ft,
    })
}

/// 使用 `filesearch-core` 原生查询词法器判断原始查询是否包含显式 `sort:` 指令。
///
/// 参数：`raw_query` 为原始查询串。
/// 返回：仅当顶层语法中包含合法 `sort:` 指令时返回 `true`（引号内文本或无效指令均返回 `false`）。
pub fn has_explicit_sort_directive(raw_query: &str) -> bool {
    parse_query_at(raw_query, false, &UtcClock)
        .map(|parsed| parsed.explicit_sort.is_some())
        .unwrap_or(false)
}

/// 比较可选数值字段并在升序/降序翻转后始终将 `None`（未知值）置于末尾。
///
/// 入参：`a`、`b` 为待比较的可选值，`dir` 为目标排序方向。
/// 返回：未执行降序翻转前的基序 [`Ordering`]；对全域极值（含 `i64::MIN`、`u64::MAX`）完全无 panic 且与 `None` 零碰撞。
#[inline]
fn cmp_opt_unknown_last<T: Ord>(a: Option<T>, b: Option<T>, dir: SortDir) -> Ordering {
    match (a, b) {
        (Some(va), Some(vb)) => va.cmp(&vb),
        (Some(_), None) => {
            if dir == SortDir::Asc {
                Ordering::Less
            } else {
                Ordering::Greater
            }
        }
        (None, Some(_)) => {
            if dir == SortDir::Asc {
                Ordering::Greater
            } else {
                Ordering::Less
            }
        }
        (None, None) => Ordering::Equal,
    }
}

/// 在多卷或融合后存在同分时，对 [`SearchHit`] 执行确定性启动器相关性比较。
///
/// 排序规则：`match_score` 降序 → 文件名字节长度升序 → 折叠文件名升序 → 折叠完整路径升序。
pub fn compare_relevance_hits(a: &SearchHit, b: &SearchHit) -> Ordering {
    b.match_score
        .cmp(&a.match_score)
        .then_with(|| a.name.len().cmp(&b.name.len()))
        .then_with(|| fold(a.name.as_bytes()).cmp(&fold(b.name.as_bytes())))
        .then_with(|| fold(a.path.as_bytes()).cmp(&fold(b.path.as_bytes())))
}

/// 在多卷归并场景下依据显式 [`SortSpec`] 比较两条 [`SearchHit`]。
///
/// 由 `IndexStore` 与 `filesearch-daemon` 共同复用，消除跨 crate 重复比较逻辑。
pub fn compare_explicit_hits(a: &SearchHit, b: &SearchHit, sort: SortSpec) -> Ordering {
    let base = match sort.key {
        SortKey::Size => cmp_opt_unknown_last(a.size, b.size, sort.dir)
            .then_with(|| fold(a.name.as_bytes()).cmp(&fold(b.name.as_bytes())))
            .then_with(|| fold(a.path.as_bytes()).cmp(&fold(b.path.as_bytes()))),
        SortKey::DateModified => cmp_opt_unknown_last(a.modified_ft, b.modified_ft, sort.dir)
            .then_with(|| fold(a.name.as_bytes()).cmp(&fold(b.name.as_bytes())))
            .then_with(|| fold(a.path.as_bytes()).cmp(&fold(b.path.as_bytes()))),
        SortKey::Path => {
            fn parent_of(p: &str) -> &str {
                p.rsplit_once(['\\', '/']).map_or("", |(dir, _)| dir)
            }
            fold(parent_of(&a.path).as_bytes())
                .cmp(&fold(parent_of(&b.path).as_bytes()))
                .then_with(|| fold(a.name.as_bytes()).cmp(&fold(b.name.as_bytes())))
                .then_with(|| fold(a.path.as_bytes()).cmp(&fold(b.path.as_bytes())))
        }
        SortKey::Extension => {
            let fa = fold(a.name.as_bytes());
            let fb = fold(b.name.as_bytes());
            let (ga, ea) = sort_extension_with_group(&fa, a.is_dir);
            let (gb, eb) = sort_extension_with_group(&fb, b.is_dir);
            ga.cmp(&gb)
                .then_with(|| ea.cmp(eb))
                .then_with(|| fa.cmp(&fb))
                .then_with(|| fold(a.path.as_bytes()).cmp(&fold(b.path.as_bytes())))
        }
        SortKey::Name
        | SortKey::DateCreated
        | SortKey::DateAccessed
        | SortKey::Attributes
        | SortKey::DateRecentlyChanged => fold(a.name.as_bytes())
            .cmp(&fold(b.name.as_bytes()))
            .then_with(|| fold(a.path.as_bytes()).cmp(&fold(b.path.as_bytes()))),
    };
    if sort.dir == SortDir::Desc {
        base.reverse()
    } else {
        base
    }
}

/// 预计算启动器相关性排序键（Schwartzian 变换），仅限本文件内 [`sort_merged_relevance_hits`] 使用。
struct RelevanceSortKey {
    /// 命中相关性总分（降序优先）。
    match_score: u32,
    /// 原始文件名字节长度（同分短名优先）。
    name_len: usize,
    /// 仅计算一次的大小写/变音折叠文件名。
    folded_name: Vec<u8>,
    /// 仅计算一次的大小写/变音折叠完整路径。
    folded_path: Vec<u8>,
}

/// 预计算显式排序键（Schwartzian 变换），仅限本文件内 [`sort_merged_explicit_hits_inner`] 使用。
struct ExplicitSortKey {
    /// 是否为目录（用于扩展名排序分组）。
    is_dir: bool,
    /// 文件大小（`SortKey::Size` 使用）。
    size: Option<u64>,
    /// 修改时间 FILETIME（`SortKey::DateModified` 使用）。
    modified_ft: Option<i64>,
    /// 扩展列预编码排序键（`DateCreated`/`DateAccessed`/`Attributes`/`DateRecentlyChanged` 使用）。
    ext_key: Option<u64>,
    /// 仅计算一次的折叠父目录路径（仅 `SortKey::Path` 填充）。
    folded_parent: Vec<u8>,
    /// 仅计算一次的折叠文件名。
    folded_name: Vec<u8>,
    /// 仅计算一次的折叠完整路径。
    folded_path: Vec<u8>,
}

/// 按索引置换表 `order`（`order[new_pos] = old_pos`）将切片 `items` 原地重排（时间复杂度 $O(N)$，零额外拷贝）。
///
/// 入参：`items` 为待重排切片，`order` 为长度与 `items` 相等的合法置换数组（调用后内容被归位）。
fn apply_permutation_in_place<T>(items: &mut [T], order: &mut [usize]) {
    debug_assert_eq!(items.len(), order.len());
    for i in 0..items.len() {
        let mut cur = i;
        let mut next = order[cur];
        while next != i {
            items.swap(cur, next);
            order[cur] = cur;
            cur = next;
            next = order[cur];
        }
        order[cur] = cur;
    }
}

/// 预先计算折叠名称与路径后对多卷归并的 [`SearchHit`] 执行启动器相关性排序（总折叠开销 $O(N)$）。
///
/// 入参：`hits` 为待排序的跨卷命中切片；排序结果与 [`compare_relevance_hits`] 严格一致。
pub fn sort_merged_relevance_hits(hits: &mut [SearchHit]) {
    if hits.len() <= 1 {
        return;
    }
    let keys: Vec<RelevanceSortKey> = hits
        .iter()
        .map(|h| RelevanceSortKey {
            match_score: h.match_score,
            name_len: h.name.len(),
            folded_name: fold(h.name.as_bytes()),
            folded_path: fold(h.path.as_bytes()),
        })
        .collect();
    let mut order: Vec<usize> = (0..hits.len()).collect();
    order.sort_unstable_by(|&ai, &bi| {
        let a = &keys[ai];
        let b = &keys[bi];
        b.match_score
            .cmp(&a.match_score)
            .then_with(|| a.name_len.cmp(&b.name_len))
            .then_with(|| a.folded_name.cmp(&b.folded_name))
            .then_with(|| a.folded_path.cmp(&b.folded_path))
    });
    apply_permutation_in_place(hits, &mut order);
}

/// 预先计算折叠名称与路径后对多卷归并的 [`SearchHit`] 执行显式 [`SortSpec`] 排序（总折叠开销 $O(N)$）。
///
/// 入参：`hits` 为待排序命中切片，`sort` 为显式排序规则；排序结果与 [`compare_explicit_hits`] 严格一致。
pub fn sort_merged_explicit_hits(hits: &mut [SearchHit], sort: SortSpec) {
    sort_merged_explicit_hits_inner(hits, None, sort);
}

/// 使用预构建扩展列排序键对多卷归并的 [`SearchHit`] 执行显式排序，保留扩展列的跨卷精确顺序。
///
/// 入参：
/// - `hits`：跨卷归并的命中向量；
/// - `sort_keys`：与 `hits` 一一对应的扩展列数值键切片（由 `QueryOutput::sort_keys` 产生；当 `sort.key`
///   为 `DateCreated`/`DateAccessed`/`Attributes`/`DateRecentlyChanged` 且长度匹配时启用，否则退化为常规字段比较）；
/// - `sort`：显式排序规则。
pub fn sort_merged_explicit_hits_with_keys(
    hits: &mut Vec<SearchHit>,
    sort_keys: &[u64],
    sort: SortSpec,
) {
    let use_keys = sort_keys.len() == hits.len()
        && matches!(
            sort.key,
            SortKey::DateCreated
                | SortKey::DateAccessed
                | SortKey::Attributes
                | SortKey::DateRecentlyChanged
        );
    sort_merged_explicit_hits_inner(hits.as_mut_slice(), use_keys.then_some(sort_keys), sort);
}

/// [`sort_merged_explicit_hits`] 与 [`sort_merged_explicit_hits_with_keys`] 的共享实现（$O(N)$ 预计算键 + 原地置换）。
fn sort_merged_explicit_hits_inner(
    hits: &mut [SearchHit],
    sort_keys: Option<&[u64]>,
    sort: SortSpec,
) {
    if hits.len() <= 1 {
        return;
    }
    let need_parent = sort.key == SortKey::Path;
    let keys: Vec<ExplicitSortKey> = hits
        .iter()
        .enumerate()
        .map(|(i, h)| {
            let folded_parent = if need_parent {
                let parent = h.path.rsplit_once(['\\', '/']).map_or("", |(dir, _)| dir);
                fold(parent.as_bytes())
            } else {
                Vec::new()
            };
            ExplicitSortKey {
                is_dir: h.is_dir,
                size: h.size,
                modified_ft: h.modified_ft,
                ext_key: sort_keys.map(|ks| ks[i]),
                folded_parent,
                folded_name: fold(h.name.as_bytes()),
                folded_path: fold(h.path.as_bytes()),
            }
        })
        .collect();

    let mut order: Vec<usize> = (0..hits.len()).collect();
    order.sort_unstable_by(|&ai, &bi| {
        let a = &keys[ai];
        let b = &keys[bi];
        let base = match sort.key {
            SortKey::Size => cmp_opt_unknown_last(a.size, b.size, sort.dir)
                .then_with(|| a.folded_name.cmp(&b.folded_name))
                .then_with(|| a.folded_path.cmp(&b.folded_path)),
            SortKey::DateModified => cmp_opt_unknown_last(a.modified_ft, b.modified_ft, sort.dir)
                .then_with(|| a.folded_name.cmp(&b.folded_name))
                .then_with(|| a.folded_path.cmp(&b.folded_path)),
            SortKey::Path => a
                .folded_parent
                .cmp(&b.folded_parent)
                .then_with(|| a.folded_name.cmp(&b.folded_name))
                .then_with(|| a.folded_path.cmp(&b.folded_path)),
            SortKey::Extension => {
                let (ga, ea) = sort_extension_with_group(&a.folded_name, a.is_dir);
                let (gb, eb) = sort_extension_with_group(&b.folded_name, b.is_dir);
                ga.cmp(&gb)
                    .then_with(|| ea.cmp(eb))
                    .then_with(|| a.folded_name.cmp(&b.folded_name))
                    .then_with(|| a.folded_path.cmp(&b.folded_path))
            }
            SortKey::DateCreated
            | SortKey::DateAccessed
            | SortKey::Attributes
            | SortKey::DateRecentlyChanged => match (a.ext_key, b.ext_key) {
                (Some(ka), Some(kb)) => ka
                    .cmp(&kb)
                    .then_with(|| a.folded_name.cmp(&b.folded_name))
                    .then_with(|| a.folded_path.cmp(&b.folded_path)),
                _ => a
                    .folded_name
                    .cmp(&b.folded_name)
                    .then_with(|| a.folded_path.cmp(&b.folded_path)),
            },
            SortKey::Name => a
                .folded_name
                .cmp(&b.folded_name)
                .then_with(|| a.folded_path.cmp(&b.folded_path)),
        };
        if sort.dir == SortDir::Desc {
            base.reverse()
        } else {
            base
        }
    });
    apply_permutation_in_place(hits, &mut order);
}

/// 仅依赖文件名与查询词的相关性基分输入视图（不含深度与修改时间），供查询执行器按唯一 `NameId` 缓存复用。
pub(crate) struct NameBaseScoreInput<'a> {
    /// 原始未折叠文件名字节（用于驼峰边界判定）。
    pub(crate) raw_name: &'a [u8],
    /// 供匹配的名称切片（非大小写敏感时为折叠名称，大小写敏感时为原名）。
    pub(crate) match_hay: &'a [u8],
    /// 是否为目录。
    pub(crate) is_dir: bool,
    /// 是否仅经拼音侧表命中。
    pub(crate) matched_via_pinyin: bool,
    /// 拼音子层（`2` 精确拼音、`1` 前缀拼音、`0` 普通拼音或无侧表信息）。
    pub(crate) pinyin_subtier: u8,
    /// 预构建的查询词子串查找器切片。
    pub(crate) term_finders: &'a [memmem::Finder<'a>],
    /// 以空格连接的多词完整目标串。
    pub(crate) joined_term: Option<&'a [u8]>,
    /// 无普通名称词时来自通配符的最长字面提示查找器。
    pub(crate) wildcard_finder: Option<&'a memmem::Finder<'a>>,
}

/// 供 [`score_launcher_entry`] 消费的零分配评分输入参数视图。
pub(crate) struct ScoreInput<'a> {
    /// 原始未折叠文件名字节（用于驼峰边界判定）。
    pub(crate) raw_name: &'a [u8],
    /// 供匹配的名称切片（非大小写敏感时为折叠名称，大小写敏感时为原名）。
    pub(crate) match_hay: &'a [u8],
    /// 是否为目录。
    pub(crate) is_dir: bool,
    /// 相对卷根的目录深度（根直属子项为 `0`）。
    pub(crate) depth: u32,
    /// 最近修改时间（Windows FILETIME）。
    pub(crate) modified_ft: Option<i64>,
    /// 是否仅经拼音侧表命中。
    pub(crate) matched_via_pinyin: bool,
    /// 拼音子层（`2` 精确拼音、`1` 前缀拼音、`0` 普通拼音或无侧表信息）。
    pub(crate) pinyin_subtier: u8,
    /// 预构建的查询词子串查找器切片。
    pub(crate) term_finders: &'a [memmem::Finder<'a>],
    /// 以空格连接的多词完整目标串。
    pub(crate) joined_term: Option<&'a [u8]>,
    /// 无普通名称词时来自通配符的最长字面提示查找器。
    pub(crate) wildcard_finder: Option<&'a memmem::Finder<'a>>,
    /// 当前 UTC FILETIME（100 ns 刻）。
    pub(crate) now_ft: u64,
}

/// 计算仅依赖文件名本身的相关性基分（5 级匹配分层基分 + 短文件名长度微调）。
///
/// 入参：`input` 为名称级评分输入视图（复用预构建的 `memmem::Finder`）。
/// 返回：不含深度加成与修改时间近因微调的名称级基础分。
pub(crate) fn score_launcher_name_base(input: &NameBaseScoreInput<'_>) -> f64 {
    let raw_name = input.raw_name;
    let match_hay = input.match_hay;
    let is_dir = input.is_dir;
    let matched_via_pinyin = input.matched_via_pinyin;
    let pinyin_subtier = input.pinyin_subtier;
    let term_finders = input.term_finders;
    let joined_term = input.joined_term;
    let wildcard_finder = input.wildcard_finder;
    let stem = stem_before_dot(match_hay, is_dir);

    let tier_score = if matched_via_pinyin {
        // 拼音命中内部子层（0 / 100k / 200k）与同层深度/近因加成之和 <= 711k，
        // 总分始终 < 1.72M，严格低于任何字面命中（>= 2.0M）。
        let subtier_bonus = match pinyin_subtier {
            2 => 200_000.0,
            1 => 100_000.0,
            _ => 0.0,
        };
        TIER_PINYIN + subtier_bonus
    } else if !term_finders.is_empty() {
        let first_needle = term_finders[0].needle();
        let exact_target = joined_term.unwrap_or(first_needle);
        if match_hay == exact_target {
            TIER_EXACT + EXACT_FULL_NAME_BONUS
        } else if stem == exact_target {
            TIER_EXACT
        } else if !first_needle.is_empty()
            && match_hay.starts_with(first_needle)
            && term_finders[1..]
                .iter()
                .all(|f| f.needle().is_empty() || f.find(match_hay).is_some())
        {
            TIER_PREFIX
        } else if term_finders
            .iter()
            .all(|f| f.needle().is_empty() || is_word_boundary_hit(raw_name, match_hay, f))
        {
            TIER_WORD_BOUNDARY
        } else {
            TIER_SUBSTRING
        }
    } else if let Some(finder) = wildcard_finder {
        let hint = finder.needle();
        if match_hay == hint {
            TIER_EXACT + EXACT_FULL_NAME_BONUS
        } else if stem == hint {
            TIER_EXACT
        } else if match_hay.starts_with(hint) {
            TIER_PREFIX
        } else if is_word_boundary_hit(raw_name, match_hay, finder) {
            TIER_WORD_BOUNDARY
        } else {
            TIER_SUBSTRING
        }
    } else {
        TIER_SUBSTRING
    };

    let len_bonus = MAX_LEN_BONUS.saturating_sub(match_hay.len().min(MAX_LEN_BONUS)) as f64;
    tier_score + len_bonus
}

/// 结合名称级基分与条目路径深度、修改时间近因微调，汇总最终启动器相关性分值。
///
/// 入参：`name_base` 为 [`score_launcher_name_base`] 的返回值，`depth` 为目录深度，`modified_ft` 与 `now_ft` 为 FILETIME。
/// 返回：最终非负综合相关性分值。
#[inline]
pub(crate) fn finish_launcher_score(
    name_base: f64,
    depth: u32,
    modified_ft: Option<i64>,
    now_ft: u64,
) -> f64 {
    let clamped_depth = depth.min(MAX_DEPTH_BONUS_LEVELS);
    let depth_bonus = f64::from(MAX_DEPTH_BONUS_LEVELS - clamped_depth) * DEPTH_BONUS_PER_LEVEL;
    let recency_bonus = compute_recency_bonus(modified_ft, now_ft);
    name_base + depth_bonus + recency_bonus
}

/// 计算模糊子序列命中的名称级基分（`TIER_FUZZY + 归一化 nucleo 加成 + 短名微调`）。
///
/// 入参：`nucleo_score` 为 `nucleo-matcher` 返回的原始匹配分，`match_hay_len` 为折叠文件名字节长度。
/// 返回：落在 `[TIER_FUZZY, TIER_FUZZY + MAX_FUZZY_NUCLEO_BONUS + MAX_LEN_BONUS]` 内的名称级基分。
#[inline]
pub(crate) fn score_fuzzy_name_base(nucleo_score: u32, match_hay_len: usize) -> f64 {
    let normalized_bonus =
        (f64::from(nucleo_score) * FUZZY_NUCLEO_SCORE_SCALE).min(MAX_FUZZY_NUCLEO_BONUS);
    let len_bonus = MAX_LEN_BONUS.saturating_sub(match_hay_len.min(MAX_LEN_BONUS)) as f64;
    TIER_FUZZY + normalized_bonus + len_bonus
}

/// 结合模糊名称级基分与条目深度、修改时间近因微调，输出严格落在 `[TIER_FUZZY, TIER_PINYIN)` 的最终分值。
///
/// 入参：`name_base` 为 [`score_fuzzy_name_base`] 返回值，`depth` 为目录深度，`modified_ft` 与 `now_ft` 为 FILETIME。
/// 返回：严格低于 [`TIER_PINYIN`] 的最终模糊相关性分值。
#[inline]
pub(crate) fn finish_fuzzy_score(
    name_base: f64,
    depth: u32,
    modified_ft: Option<i64>,
    now_ft: u64,
) -> f64 {
    let clamped_depth = depth.min(MAX_DEPTH_BONUS_LEVELS);
    let depth_bonus =
        f64::from(MAX_DEPTH_BONUS_LEVELS - clamped_depth) * FUZZY_DEPTH_BONUS_PER_LEVEL;
    let recency_bonus = compute_recency_bonus(modified_ft, now_ft);
    name_base + depth_bonus + recency_bonus
}

/// 零分配内部核心评分函数，供 [`score_launcher_hit`] 与查询执行器热路径共同调用。
pub(crate) fn score_launcher_entry(input: &ScoreInput<'_>) -> f64 {
    let name_base = score_launcher_name_base(&NameBaseScoreInput {
        raw_name: input.raw_name,
        match_hay: input.match_hay,
        is_dir: input.is_dir,
        matched_via_pinyin: input.matched_via_pinyin,
        pinyin_subtier: input.pinyin_subtier,
        term_finders: input.term_finders,
        joined_term: input.joined_term,
        wildcard_finder: input.wildcard_finder,
    });
    finish_launcher_score(name_base, input.depth, input.modified_ft, input.now_ft)
}

/// 返回去除文件扩展名（最后一个 `.` 之后，且点号不在首位）的切片。
#[inline]
pub(crate) fn stem_before_dot(hay: &[u8], is_dir: bool) -> &[u8] {
    if is_dir {
        return hay;
    }
    match hay.iter().rposition(|&b| b == b'.') {
        Some(dot) if dot > 0 => &hay[..dot],
        _ => hay,
    }
}

/// 判断预构建查找器 `finder` 是否在词边界（索引 0、常见分隔符之后、或驼峰边界）处命中 `match_hay`。
fn is_word_boundary_hit(raw_name: &[u8], match_hay: &[u8], finder: &memmem::Finder<'_>) -> bool {
    if finder.needle().is_empty() {
        return true;
    }
    let can_check_camel = raw_name.len() == match_hay.len();
    let mut at = 0usize;
    while let Some(rel) = match_hay.get(at..).and_then(|rest| finder.find(rest)) {
        let pos = at + rel;
        if pos == 0
            || matches!(
                match_hay[pos - 1],
                b' ' | b'_' | b'-' | b'.' | b'(' | b'[' | b'/' | b'\\'
            )
        {
            return true;
        }
        if can_check_camel && is_camel_boundary(raw_name, pos) {
            return true;
        }
        at = pos + 1;
    }
    false
}

/// 判断原始文件名中下标 `pos`（`pos > 0`）是否位于 ASCII 驼峰词首边界。
#[inline]
fn is_camel_boundary(raw_name: &[u8], pos: usize) -> bool {
    let prev = raw_name[pos - 1];
    let cur = raw_name[pos];
    (prev.is_ascii_lowercase() && cur.is_ascii_uppercase())
        || (prev.is_ascii_uppercase()
            && cur.is_ascii_uppercase()
            && raw_name.get(pos + 1).is_some_and(u8::is_ascii_lowercase))
}

/// 计算 7 天 / 30 天修改时间衰减加成（封顶 [`MAX_RECENCY_BONUS`]）。
#[inline]
fn compute_recency_bonus(modified_ft: Option<i64>, now_ft: u64) -> f64 {
    let Some(ft) = modified_ft else {
        return 0.0;
    };
    if ft <= 0 || now_ft == 0 {
        return 0.0;
    }
    let age = now_ft.saturating_sub(ft as u64);
    if age <= SEVEN_DAYS_TICKS {
        let ratio = 1.0 - (age as f64) / (SEVEN_DAYS_TICKS as f64);
        SEVEN_DAY_FLOOR_BONUS + (MAX_RECENCY_BONUS - SEVEN_DAY_FLOOR_BONUS) * ratio
    } else if age <= THIRTY_DAYS_TICKS {
        let span = (THIRTY_DAYS_TICKS - SEVEN_DAYS_TICKS) as f64;
        let ratio = 1.0 - ((age - SEVEN_DAYS_TICKS) as f64) / span;
        SEVEN_DAY_FLOOR_BONUS * ratio
    } else {
        0.0
    }
}

/// 从完整展示路径推算目录深度（卷根直属条目为 `0`，每多一层父目录加 `1`）。
fn path_depth(path: &str) -> u32 {
    let Some((parent, _)) = path.rsplit_once(['\\', '/']) else {
        return 0;
    };
    let trimmed = parent.trim_start_matches(['\\', '/']);
    let bytes = trimmed.as_bytes();
    let without_drive = if bytes.len() >= 2 && bytes[1] == b':' && bytes[0].is_ascii_alphabetic() {
        &trimmed[2..]
    } else {
        trimmed
    };
    without_drive
        .split(['\\', '/'])
        .filter(|seg| !seg.is_empty())
        .count()
        .min(MAX_DEPTH_BONUS_LEVELS as usize) as u32
}

/// 用单空格拼接多个已折叠查询词，供完整文件名/词干精确比对使用。
fn join_folded_terms(terms: &[&[u8]]) -> Option<Vec<u8>> {
    match terms.len() {
        0 => None,
        1 => Some(terms[0].to_vec()),
        _ => {
            let total: usize = terms.iter().map(|t| t.len()).sum::<usize>() + terms.len() - 1;
            let mut out = Vec::with_capacity(total);
            for (i, t) in terms.iter().enumerate() {
                if i > 0 {
                    out.push(b' ');
                }
                out.extend_from_slice(t);
            }
            Some(out)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn launcher_relevance_orders_exact_above_prefix_above_substring_above_pinyin_and_prefers_shallow_paths()
     {
        let now_ft = 133_800_000_000_000_000u64;
        let hit_exact_shallow = SearchHit {
            path: r"C:\report.pdf".into(),
            name: "report.pdf".into(),
            is_dir: false,
            size: Some(1024),
            modified_ft: Some(now_ft as i64),
            match_score: 0,
            matched_via_pinyin: false,
        };
        let hit_exact_deep = SearchHit {
            path: r"C:\a\b\c\report.pdf".into(),
            name: "report.pdf".into(),
            is_dir: false,
            size: Some(1024),
            modified_ft: Some(now_ft as i64),
            match_score: 0,
            matched_via_pinyin: false,
        };
        let hit_prefix = SearchHit {
            path: r"C:\report_2026.pdf".into(),
            name: "report_2026.pdf".into(),
            is_dir: false,
            size: Some(1024),
            modified_ft: Some(now_ft as i64),
            match_score: 0,
            matched_via_pinyin: false,
        };
        let hit_substring = SearchHit {
            path: r"C:\annual_report.pdf".into(),
            name: "annual_report.pdf".into(),
            is_dir: false,
            size: Some(1024),
            modified_ft: Some(now_ft as i64),
            match_score: 0,
            matched_via_pinyin: false,
        };
        let hit_pinyin = SearchHit {
            path: r"C:\报告.pdf".into(),
            name: "报告.pdf".into(),
            is_dir: false,
            size: Some(1024),
            modified_ft: Some(now_ft as i64),
            match_score: 0,
            matched_via_pinyin: true,
        };

        let s1 = score_launcher_hit(&hit_exact_shallow, &["report"], now_ft);
        let s2 = score_launcher_hit(&hit_exact_deep, &["report"], now_ft);
        let s3 = score_launcher_hit(&hit_prefix, &["report"], now_ft);
        let s4 = score_launcher_hit(&hit_substring, &["report"], now_ft);
        let s5 = score_launcher_hit(&hit_pinyin, &["report"], now_ft);

        assert!(
            s1 > s2,
            "exact shallow ({s1}) must exceed exact deep ({s2})"
        );
        assert!(s2 > s3, "exact deep ({s2}) must exceed prefix ({s3})");
        assert!(s3 > s4, "prefix ({s3}) must exceed substring ({s4})");
        assert!(s4 > s5, "substring ({s4}) must exceed pinyin ({s5})");
    }

    #[test]
    fn launcher_relevance_enforces_strict_tier_separation_and_camelcase_and_recency() {
        let now_ft = 133_800_000_000_000_000u64;
        // 即便精确匹配位于 40 层深目录且修改时间远早于 30 天，仍必须高于根目录今日修改的前缀匹配。
        let deep_old_exact = SearchHit {
            path: format!(r"C:\{}\report.pdf", vec!["d"; 40].join(r"\")),
            name: "report.pdf".into(),
            is_dir: false,
            size: Some(10),
            modified_ft: Some((now_ft - 90 * TICKS_PER_DAY) as i64),
            match_score: 0,
            matched_via_pinyin: false,
        };
        let root_fresh_prefix = SearchHit {
            path: r"C:\report_today.pdf".into(),
            name: "report_today.pdf".into(),
            is_dir: false,
            size: Some(10),
            modified_ft: Some(now_ft as i64),
            match_score: 0,
            matched_via_pinyin: false,
        };
        let root_fresh_camel = SearchHit {
            path: r"C:\annualReport.pdf".into(),
            name: "annualReport.pdf".into(),
            is_dir: false,
            size: Some(10),
            modified_ft: Some(now_ft as i64),
            match_score: 0,
            matched_via_pinyin: false,
        };
        let root_fresh_substr = SearchHit {
            path: r"C:\xreportx.pdf".into(),
            name: "xreportx.pdf".into(),
            is_dir: false,
            size: Some(10),
            modified_ft: Some(now_ft as i64),
            match_score: 0,
            matched_via_pinyin: false,
        };

        let s_exact = score_launcher_hit(&deep_old_exact, &["report"], now_ft);
        let s_prefix = score_launcher_hit(&root_fresh_prefix, &["report"], now_ft);
        let s_camel = score_launcher_hit(&root_fresh_camel, &["report"], now_ft);
        let s_substr = score_launcher_hit(&root_fresh_substr, &["report"], now_ft);

        assert!(s_exact > s_prefix, "{s_exact} > {s_prefix}");
        assert!(s_prefix > s_camel, "{s_prefix} > {s_camel}");
        assert!(s_camel > s_substr, "{s_camel} > {s_substr}");

        // 同层同深度时：3 天内修改 > 15 天内修改 > 60 天前修改。
        let mk_same_depth = |name: &str, age_days: u64| SearchHit {
            path: format!(r"C:\Docs\{name}"),
            name: name.into(),
            is_dir: false,
            size: Some(100),
            modified_ft: Some((now_ft - age_days * TICKS_PER_DAY) as i64),
            match_score: 0,
            matched_via_pinyin: false,
        };
        let recent_3d = score_launcher_hit(&mk_same_depth("report_a.pdf", 3), &["report"], now_ft);
        let recent_15d =
            score_launcher_hit(&mk_same_depth("report_b.pdf", 15), &["report"], now_ft);
        let old_60d = score_launcher_hit(&mk_same_depth("report_c.pdf", 60), &["report"], now_ft);
        assert!(recent_3d > recent_15d, "{recent_3d} > {recent_15d}");
        assert!(recent_15d > old_60d, "{recent_15d} > {old_60d}");
    }

    #[test]
    fn explicit_sort_directive_uses_parser_not_naive_string_split() {
        assert!(has_explicit_sort_directive("sort:size report"));
        assert!(has_explicit_sort_directive("report sort:dm-asc dm:today"));
        assert!(!has_explicit_sort_directive("report"));
        assert!(!has_explicit_sort_directive(r#""sort:size" report"#));
        assert!(!has_explicit_sort_directive("sort:unknown_key report"));
    }

    #[test]
    fn explicit_hit_sorts_handle_extreme_i64_min_and_u64_max_without_panic_or_collision() {
        let mk = |name: &str, size: Option<u64>, modified_ft: Option<i64>| SearchHit {
            path: format!(r"C:\{name}"),
            name: name.into(),
            is_dir: false,
            size,
            modified_ft,
            match_score: 0,
            matched_via_pinyin: false,
        };

        let size_sample = vec![
            mk("none.bin", None, None),
            mk("max.bin", Some(u64::MAX), None),
            mk("zero.bin", Some(0), None),
            mk("max_minus_1.bin", Some(u64::MAX - 1), None),
        ];
        for (dir, want) in [
            (
                SortDir::Asc,
                vec!["zero.bin", "max_minus_1.bin", "max.bin", "none.bin"],
            ),
            (
                SortDir::Desc,
                vec!["max.bin", "max_minus_1.bin", "zero.bin", "none.bin"],
            ),
        ] {
            let spec = SortSpec {
                key: SortKey::Size,
                dir,
            };
            let mut a = size_sample.clone();
            a.sort_by(|x, y| compare_explicit_hits(x, y, spec));
            let mut b = size_sample.clone();
            sort_merged_explicit_hits(&mut b, spec);
            assert_eq!(a, b);
            let names: Vec<&str> = b.iter().map(|h| h.name.as_str()).collect();
            assert_eq!(names, want, "size {dir:?}");
        }

        let date_sample = vec![
            mk("none.txt", None, None),
            mk("min.txt", None, Some(i64::MIN)),
            mk("max.txt", None, Some(i64::MAX)),
            mk("min_plus_1.txt", None, Some(i64::MIN + 1)),
            mk("zero.txt", None, Some(0)),
        ];
        for (dir, want) in [
            (
                SortDir::Asc,
                vec![
                    "min.txt",
                    "min_plus_1.txt",
                    "zero.txt",
                    "max.txt",
                    "none.txt",
                ],
            ),
            (
                SortDir::Desc,
                vec![
                    "max.txt",
                    "zero.txt",
                    "min_plus_1.txt",
                    "min.txt",
                    "none.txt",
                ],
            ),
        ] {
            let spec = SortSpec {
                key: SortKey::DateModified,
                dir,
            };
            let mut a = date_sample.clone();
            a.sort_by(|x, y| compare_explicit_hits(x, y, spec));
            let mut b = date_sample.clone();
            sort_merged_explicit_hits(&mut b, spec);
            assert_eq!(a, b);
            let names: Vec<&str> = b.iter().map(|h| h.name.as_str()).collect();
            assert_eq!(names, want, "date {dir:?}");
        }
    }

    #[test]
    fn schwartzian_merged_sorts_match_reference_comparators_and_preserve_extended_keys() {
        use crate::query::engine::mtime_key;

        let sample = vec![
            SearchHit {
                path: r"D:\Work\Beta.TXT".into(),
                name: "Beta.TXT".into(),
                is_dir: false,
                size: Some(200),
                modified_ft: Some(100),
                match_score: 3_000_000,
                matched_via_pinyin: false,
            },
            SearchHit {
                path: r"C:\Apps\alpha".into(),
                name: "alpha".into(),
                is_dir: true,
                size: None,
                modified_ft: Some(500),
                match_score: 4_000_000,
                matched_via_pinyin: false,
            },
            SearchHit {
                path: r"C:\Apps\alpha.rs".into(),
                name: "alpha.rs".into(),
                is_dir: false,
                size: Some(50),
                modified_ft: None,
                match_score: 4_000_000,
                matched_via_pinyin: false,
            },
            SearchHit {
                path: r"C:\Docs\café.md".into(),
                name: "café.md".into(),
                is_dir: false,
                size: Some(200),
                modified_ft: Some(100),
                match_score: 3_000_000,
                matched_via_pinyin: false,
            },
            SearchHit {
                path: r"D:\Work\noext".into(),
                name: "noext".into(),
                is_dir: false,
                size: Some(10),
                modified_ft: Some(300),
                match_score: 2_000_000,
                matched_via_pinyin: false,
            },
        ];

        let mut rel_ref = sample.clone();
        rel_ref.sort_by(compare_relevance_hits);
        let mut rel_fast = sample.clone();
        sort_merged_relevance_hits(&mut rel_fast);
        assert_eq!(rel_fast, rel_ref);

        for key in [
            SortKey::Name,
            SortKey::Path,
            SortKey::Size,
            SortKey::DateModified,
            SortKey::Extension,
        ] {
            for dir in [SortDir::Asc, SortDir::Desc] {
                let spec = SortSpec { key, dir };
                let mut exp_ref = sample.clone();
                exp_ref.sort_by(|a, b| compare_explicit_hits(a, b, spec));
                let mut exp_fast = sample.clone();
                sort_merged_explicit_hits(&mut exp_fast, spec);
                assert_eq!(exp_fast, exp_ref, "{key:?} {dir:?}");
            }
        }

        // 扩展列（如 DateCreated）：验证借助 sort_keys 跨卷排序严格按创建时间排序且未知置尾。
        for (dir, want) in [
            (
                SortDir::Asc,
                vec!["oldest.txt", "middle.txt", "newest.txt", "unknown.txt"],
            ),
            (
                SortDir::Desc,
                vec!["newest.txt", "middle.txt", "oldest.txt", "unknown.txt"],
            ),
        ] {
            let mut ext_hits = vec![
                SearchHit {
                    path: r"D:\unknown.txt".into(),
                    name: "unknown.txt".into(),
                    is_dir: false,
                    size: None,
                    modified_ft: None,
                    match_score: 0,
                    matched_via_pinyin: false,
                },
                SearchHit {
                    path: r"C:\newest.txt".into(),
                    name: "newest.txt".into(),
                    is_dir: false,
                    size: None,
                    modified_ft: None,
                    match_score: 0,
                    matched_via_pinyin: false,
                },
                SearchHit {
                    path: r"D:\oldest.txt".into(),
                    name: "oldest.txt".into(),
                    is_dir: false,
                    size: None,
                    modified_ft: None,
                    match_score: 0,
                    matched_via_pinyin: false,
                },
                SearchHit {
                    path: r"C:\middle.txt".into(),
                    name: "middle.txt".into(),
                    is_dir: false,
                    size: None,
                    modified_ft: None,
                    match_score: 0,
                    matched_via_pinyin: false,
                },
            ];
            let ext_keys = vec![
                mtime_key(None, dir),
                mtime_key(Some(300), dir),
                mtime_key(Some(100), dir),
                mtime_key(Some(200), dir),
            ];
            sort_merged_explicit_hits_with_keys(
                &mut ext_hits,
                &ext_keys,
                SortSpec {
                    key: SortKey::DateCreated,
                    dir,
                },
            );
            let names: Vec<&str> = ext_hits.iter().map(|h| h.name.as_str()).collect();
            assert_eq!(names, want, "DateCreated {dir:?}");
        }
    }

    #[test]
    fn fuzzy_tier_stays_strictly_below_pinyin_even_at_max_bonuses() {
        let now_ft = 133_800_000_000_000_000u64;
        let max_base = score_fuzzy_name_base(u32::MAX, 1);
        let max_score = finish_fuzzy_score(max_base, 0, Some(now_ft as i64), now_ft);
        let min_base = score_fuzzy_name_base(0, 1024);
        let min_score = finish_fuzzy_score(min_base, u32::MAX, None, now_ft);

        assert!(min_score >= TIER_FUZZY, "min {min_score} < {TIER_FUZZY}");
        assert!(max_score < TIER_PINYIN, "max {max_score} >= {TIER_PINYIN}");
        assert!(
            max_base + MAX_FUZZY_ENTRY_SCORE_BONUS >= max_score,
            "upper bound must dominate finished score"
        );
    }
}
