//! 文件搜索结果命中高亮区间计算（仅 Phase-2 Top-K 投影阶段调用）。
//!
//! 本模块独立于 `hare-plugin-api`，保持 `filesearch-core` 零宿主 SDK 依赖：
//! - [`ByteSpan`] 表示原始 UTF-8 字符串上的字节半开区间 `[start, end)`；
//! - [`fold_with_source_map`] 复用 [`crate::fold::fold_into`] 并维护折叠字节到原始字符簇字节区间的映射；
//! - [`highlight_pinyin_spans`] 复用 [`crate::pinyin::char_pinyin`]，优先匹配音节边界起始的全拼，再回落任意全拼或首字母；
//! - [`compute_file_hit_highlights`] 将 [`ParsedQuery`] 投影为标题与副标题（严格限定在 `parent_dir` 字节范围内）的高亮区间。

use memchr::memmem;
use nucleo_matcher::{Config, Matcher, Utf32Str};
use unicode_normalization::char::canonical_combining_class;

use crate::fold::fold;
use crate::pinyin::{char_pinyin, contains_cjk, is_pinyin_eligible_term};
use crate::query::engine::build_fuzzy_pattern;
use crate::query::parse::strip_explicit_fuzzy_prefix;
use crate::query::{Expr, Leaf, ParsedQuery, Target};

/// 原始 UTF-8 文本上的高亮字节半开区间 `[start, end)`。
///
/// 独立于 `hare-plugin-api::HighlightSpan`，保持 `filesearch-core` 零宿主 SDK 依赖。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ByteSpan {
    /// 起始 UTF-8 字节偏移（含）。
    pub start: u32,
    /// 结束 UTF-8 字节偏移（不含）。
    pub end: u32,
}

/// 过滤空区间、按起始位置排序并合并重叠或相邻的 [`ByteSpan`]。
///
/// 参数：`spans` - 待归一化的原始高亮区间列表。
/// 返回：严格递增、互不重叠且非空的 [`ByteSpan`] 列表。
pub fn merge_and_normalize_spans(mut spans: Vec<ByteSpan>) -> Vec<ByteSpan> {
    spans.retain(|s| s.start < s.end);
    if spans.len() <= 1 {
        return spans;
    }
    spans.sort_unstable_by_key(|s| (s.start, s.end));
    let mut merged: Vec<ByteSpan> = Vec::with_capacity(spans.len());
    for span in spans {
        if let Some(last) = merged.last_mut()
            && span.start <= last.end
        {
            last.end = last.end.max(span.end);
            continue;
        }
        merged.push(span);
    }
    merged
}

/// 判断字符是否属于 `fold` 需与前导基字符一同折叠的组合变音记号。
fn is_combining_continuation(prev: char, ch: char) -> bool {
    if matches!(prev, '\\' | ':') {
        return false;
    }
    if canonical_combining_class(ch) > 0
        || matches!(
            ch,
            '\u{0300}'..='\u{036F}'
                | '\u{1AB0}'..='\u{1AFF}'
                | '\u{1DC0}'..='\u{1DFF}'
                | '\u{20D0}'..='\u{20FF}'
                | '\u{FE20}'..='\u{FE2F}'
        )
    {
        return true;
    }
    // 朝鲜文组合字母（L+V+T / LV+T）按同一音节簇折叠以对齐 NFC 重组结果。
    let prev_cp = prev as u32;
    let ch_cp = ch as u32;
    let is_l = (0x1100..=0x1112).contains(&prev_cp);
    let is_v = (0x1161..=0x1175).contains(&ch_cp);
    let is_prev_v = (0x1161..=0x1175).contains(&prev_cp);
    let is_lv = (0xAC00..=0xD7A3).contains(&prev_cp) && (prev_cp - 0xAC00).is_multiple_of(28);
    let is_t = (0x11A8..=0x11C2).contains(&ch_cp);
    (is_l && is_v) || ((is_prev_v || is_lv) && is_t)
}

/// 将文本按字符簇使用 [`crate::fold::fold_into`] 折叠，并记录每个输出字节对应的原始 UTF-8 字节区间 `(start, end)`。
///
/// 参数：`text` - 待折叠的原始 UTF-8 字符串。
/// 返回：`(folded_bytes, source_map)`，其中 `source_map.len() == folded_bytes.len()`，
///       且所有 `(start, end)` 均落在 `text` 的合法 UTF-8 字符边界上。
pub fn fold_with_source_map(text: &str) -> (Vec<u8>, Vec<(usize, usize)>) {
    if text.is_ascii() {
        let bytes = text.as_bytes();
        let mut folded = Vec::with_capacity(bytes.len());
        let mut map = Vec::with_capacity(bytes.len());
        for (idx, &b) in bytes.iter().enumerate() {
            folded.push(b.to_ascii_lowercase());
            map.push((idx, idx + 1));
        }
        return (folded, map);
    }

    let mut folded = Vec::with_capacity(text.len());
    let mut map = Vec::with_capacity(text.len());
    let mut iter = text.char_indices().peekable();
    while let Some((cluster_start, first_ch)) = iter.next() {
        let mut prev_ch = first_ch;
        let mut cluster_end = cluster_start + first_ch.len_utf8();
        while let Some(&(_, next_ch)) = iter.peek() {
            if is_combining_continuation(prev_ch, next_ch) {
                cluster_end += next_ch.len_utf8();
                prev_ch = next_ch;
                iter.next();
            } else {
                break;
            }
        }
        let before = folded.len();
        crate::fold::fold_into(&text.as_bytes()[cluster_start..cluster_end], &mut folded);
        let added = folded.len() - before;
        map.extend(std::iter::repeat_n((cluster_start, cluster_end), added));
    }
    (folded, map)
}

/// 将原始字节起止偏移安全截断为 `u32` [`ByteSpan`]。
#[inline]
fn to_byte_span(start: usize, end: usize) -> ByteSpan {
    ByteSpan {
        start: start.min(u32::MAX as usize) as u32,
        end: end.min(u32::MAX as usize) as u32,
    }
}

/// 在折叠字节序列及其源映射上查找 `needle` 的全部非重叠匹配区间。
fn find_folded_spans(folded_hay: &[u8], map: &[(usize, usize)], needle: &[u8]) -> Vec<ByteSpan> {
    if needle.is_empty() || folded_hay.len() < needle.len() {
        return Vec::new();
    }
    let finder = memmem::Finder::new(needle);
    let mut spans = Vec::new();
    let mut cursor = 0usize;
    while let Some(rel) = finder.find(&folded_hay[cursor..]) {
        let pos = cursor + rel;
        let end = pos + needle.len();
        let orig_start = map[pos].0;
        let orig_end = map[end - 1].1;
        spans.push(to_byte_span(orig_start, orig_end));
        cursor = end;
    }
    spans
}

/// 在区分大小写模式下查找 `needle` 在 `text` 中的全部非重叠 UTF-8 字符边界匹配区间。
fn find_exact_spans(text: &str, needle: &[u8]) -> Vec<ByteSpan> {
    if needle.is_empty() || text.len() < needle.len() {
        return Vec::new();
    }
    let hay = text.as_bytes();
    let finder = memmem::Finder::new(needle);
    let mut spans = Vec::new();
    let mut cursor = 0usize;
    while let Some(rel) = finder.find(&hay[cursor..]) {
        let pos = cursor + rel;
        let end = pos + needle.len();
        if text.is_char_boundary(pos) && text.is_char_boundary(end) {
            spans.push(to_byte_span(pos, end));
            cursor = end;
        } else {
            cursor = pos + 1;
        }
    }
    spans
}

/// 在拼音缓冲区中按边界过滤条件查找 `needle` 的全部匹配并映射为原始 UTF-8 字节区间。
fn find_pinyin_matches(
    buf: &[u8],
    origin: &[(usize, usize)],
    needle: &[u8],
    accept: impl Fn(usize, usize) -> bool,
) -> Vec<ByteSpan> {
    if needle.is_empty() || buf.len() < needle.len() {
        return Vec::new();
    }
    let finder = memmem::Finder::new(needle);
    let mut spans = Vec::new();
    let mut cursor = 0usize;
    while let Some(rel) = finder.find(&buf[cursor..]) {
        let pos = cursor + rel;
        let end = pos + needle.len();
        if accept(pos, end) {
            spans.push(to_byte_span(origin[pos].0, origin[end - 1].1));
            cursor = end;
        } else {
            cursor = pos + 1;
        }
    }
    spans
}

/// 将纯 ASCII 字母拼音查询词映射回 `text` 中的完整汉字 UTF-8 字节区间。
///
/// 匹配优先级：
/// 1. 起止均对齐音节/词元边界的全拼匹配；
/// 2. 起始对齐音节/词元边界的全拼匹配；
/// 3. 任意位置全拼匹配（仍映射回覆盖的完整汉字字符边界）；
/// 4. 拼音首字母匹配。
///
/// 参数：`text` - 待高亮原始字符串；`needle_ascii` - ASCII 英文字母查询词。
/// 返回：已排序并合并重叠的 [`ByteSpan`]；非拼音合法词或无汉字时返回空列表。
pub fn highlight_pinyin_spans(text: &str, needle_ascii: &str) -> Vec<ByteSpan> {
    if needle_ascii.is_empty() || !needle_ascii.is_ascii() {
        return Vec::new();
    }
    let needle: Vec<u8> = needle_ascii
        .bytes()
        .map(|b| b.to_ascii_lowercase())
        .collect();
    if !is_pinyin_eligible_term(&needle) || !contains_cjk(text) {
        return Vec::new();
    }

    let mut full_buf = Vec::with_capacity(text.len() * 2);
    let mut full_origin = Vec::with_capacity(text.len() * 2);
    let mut full_starts = Vec::with_capacity(text.len() * 2);
    let mut full_ends = Vec::with_capacity(text.len() * 2);
    let mut init_buf = Vec::with_capacity(text.len());
    let mut init_origin = Vec::with_capacity(text.len());

    // 与 `crate::pinyin::cjk_to_full_and_initials` 保持完全一致的字符映射与分隔符跳过规则。
    for (byte_idx, ch) in text.char_indices() {
        let span = (byte_idx, byte_idx + ch.len_utf8());
        if let Some(py) = char_pinyin(ch) {
            let py_bytes = py.as_bytes();
            full_buf.extend_from_slice(py_bytes);
            for k in 0..py_bytes.len() {
                full_origin.push(span);
                full_starts.push(k == 0);
                full_ends.push(k + 1 == py_bytes.len());
            }
            if let Some(&first) = py_bytes.first() {
                init_buf.push(first);
                init_origin.push(span);
            }
        } else if ch.is_ascii_alphanumeric() || ch == '.' {
            let lc = ch.to_ascii_lowercase() as u8;
            full_buf.push(lc);
            full_origin.push(span);
            full_starts.push(true);
            full_ends.push(true);
            init_buf.push(lc);
            init_origin.push(span);
        }
    }

    let exact_syllable = find_pinyin_matches(&full_buf, &full_origin, &needle, |s, e| {
        full_starts[s] && full_ends[e - 1]
    });
    if !exact_syllable.is_empty() {
        return merge_and_normalize_spans(exact_syllable);
    }

    let start_aligned =
        find_pinyin_matches(&full_buf, &full_origin, &needle, |s, _| full_starts[s]);
    if !start_aligned.is_empty() {
        return merge_and_normalize_spans(start_aligned);
    }

    let any_full = find_pinyin_matches(&full_buf, &full_origin, &needle, |_, _| true);
    if !any_full.is_empty() {
        return merge_and_normalize_spans(any_full);
    }

    let initials = find_pinyin_matches(&init_buf, &init_origin, &needle, |_, _| true);
    merge_and_normalize_spans(initials)
}

/// 将路径词项中的 `/` 规范化为 `\`（与 [`ParsedQuery::path_terms`] 的存储约定对齐）。
fn normalize_path_separators(bytes: &[u8]) -> Vec<u8> {
    bytes
        .iter()
        .map(|&b| if b == b'/' { b'\\' } else { b })
        .collect()
}

/// 折叠字节序列与对应的原始 UTF-8 字节区间映射表。
type FoldedWithMap = (Vec<u8>, Vec<(usize, usize)>);

/// 单条文件命中高亮计算的惰性折叠缓存（仅限 [`compute_file_hit_highlights`] 内部使用）。
struct HitHighlightContext<'a> {
    /// 原始文件名。
    name: &'a str,
    /// 原始父目录路径（不包含 `" · size · date"` 元信息后缀）。
    parent_dir: &'a str,
    /// 缓存的折叠文件名及其源映射。
    folded_name: Option<FoldedWithMap>,
    /// 缓存的折叠父目录（已将 `/` 统一映射为 `\`）及其源映射。
    folded_parent: Option<FoldedWithMap>,
    /// 收集的标题高亮区间。
    title_spans: Vec<ByteSpan>,
    /// 收集的副标题高亮区间（严格限定在 `0..parent_dir.len()`）。
    subtitle_spans: Vec<ByteSpan>,
}

impl<'a> HitHighlightContext<'a> {
    fn new(name: &'a str, parent_dir: &'a str) -> Self {
        Self {
            name,
            parent_dir,
            folded_name: None,
            folded_parent: None,
            title_spans: Vec::new(),
            subtitle_spans: Vec::new(),
        }
    }

    fn name_folded(&mut self) -> &FoldedWithMap {
        self.folded_name
            .get_or_insert_with(|| fold_with_source_map(self.name))
    }

    fn parent_folded(&mut self) -> &FoldedWithMap {
        self.folded_parent.get_or_insert_with(|| {
            let (mut folded, map) = fold_with_source_map(self.parent_dir);
            for b in &mut folded {
                if *b == b'/' {
                    *b = b'\\';
                }
            }
            (folded, map)
        })
    }

    fn add_name_term(&mut self, needle: &[u8], case_sensitive: bool, allow_pinyin: bool) {
        if needle.is_empty() || self.name.is_empty() {
            return;
        }
        let lit = if case_sensitive {
            find_exact_spans(self.name, needle)
        } else {
            let folded_needle = fold(needle);
            let (folded, map) = self.name_folded();
            find_folded_spans(folded, map, &folded_needle)
        };
        if !lit.is_empty() {
            self.title_spans.extend(lit);
        } else if allow_pinyin
            && !case_sensitive
            && is_pinyin_eligible_term(needle)
            && let Ok(needle_str) = core::str::from_utf8(needle)
        {
            self.title_spans
                .extend(highlight_pinyin_spans(self.name, needle_str));
        }
    }

    fn add_parent_term(&mut self, needle: &[u8], case_sensitive: bool, parent_name_only: bool) {
        if needle.is_empty() || self.parent_dir.is_empty() {
            return;
        }
        let normalized_needle = normalize_path_separators(needle);
        let base_offset = if parent_name_only {
            self.parent_dir.rfind(['\\', '/']).map_or(0, |pos| pos + 1)
        } else {
            0
        };
        let target = &self.parent_dir[base_offset..];
        let mut hits = if case_sensitive {
            find_exact_spans(&target.replace('/', "\\"), &normalized_needle)
        } else {
            let folded_needle = fold(&normalized_needle);
            if parent_name_only {
                let (mut folded, map) = fold_with_source_map(target);
                for b in &mut folded {
                    if *b == b'/' {
                        *b = b'\\';
                    }
                }
                find_folded_spans(&folded, &map, &folded_needle)
            } else {
                let (folded, map) = self.parent_folded();
                find_folded_spans(folded, map, &folded_needle)
            }
        };
        for span in &mut hits {
            span.start = span.start.saturating_add(base_offset as u32);
            span.end = span.end.saturating_add(base_offset as u32);
        }
        self.subtitle_spans.extend(hits);
    }

    fn add_path_term(&mut self, needle: &[u8], case_sensitive: bool) {
        if needle.is_empty() {
            return;
        }
        let before_sub = self.subtitle_spans.len();
        self.add_parent_term(needle, case_sensitive, false);
        if self.subtitle_spans.len() > before_sub {
            return;
        }

        // 若父目录单独未命中（例如 `path:core\main` 跨分隔符或 `path:main.rs` 落在文件名），
        // 在拼接路径上定位后严格投影回 `0..parent_dir.len()` 与 `0..name.len()`。
        let normalized_needle = normalize_path_separators(needle);
        let parent_len = self.parent_dir.len();
        let (full_path, name_offset) = if parent_len == 0 {
            (self.name.to_string(), 0usize)
        } else {
            let needs_sep = !self.parent_dir.ends_with(['\\', '/']);
            let mut joined =
                String::with_capacity(parent_len + usize::from(needs_sep) + self.name.len());
            joined.push_str(self.parent_dir);
            if needs_sep {
                joined.push('\\');
            }
            joined.push_str(self.name);
            (joined, parent_len + usize::from(needs_sep))
        };
        let full_hits = if case_sensitive {
            find_exact_spans(&full_path.replace('/', "\\"), &normalized_needle)
        } else {
            let folded_needle = fold(&normalized_needle);
            let (mut folded, map) = fold_with_source_map(&full_path);
            for b in &mut folded {
                if *b == b'/' {
                    *b = b'\\';
                }
            }
            find_folded_spans(&folded, &map, &folded_needle)
        };
        for span in full_hits {
            let start = span.start as usize;
            let end = span.end as usize;
            if parent_len > 0 && start < parent_len {
                let sub_end = end.min(parent_len);
                if start < sub_end {
                    self.subtitle_spans.push(to_byte_span(start, sub_end));
                }
            }
            if end > name_offset {
                let title_start = start.saturating_sub(name_offset);
                let title_end = (end - name_offset).min(self.name.len());
                if title_start < title_end {
                    self.title_spans.push(to_byte_span(title_start, title_end));
                }
            }
        }
    }

    fn visit_expr(&mut self, expr: &Expr, allow_pinyin: bool) {
        match expr {
            Expr::True | Expr::False | Expr::Not(_) => {}
            Expr::And(items) | Expr::Or(items) => {
                for item in items {
                    self.visit_expr(item, allow_pinyin);
                }
            }
            Expr::Leaf(Leaf::Text {
                target,
                needle,
                case,
                diacritics: false,
                ..
            }) => match target {
                Target::Name => self.add_name_term(needle, *case, allow_pinyin),
                Target::Stem => self.add_name_term(needle, *case, false),
                Target::Location => self.add_parent_term(needle, *case, false),
                Target::ParentName => self.add_parent_term(needle, *case, true),
                Target::FullPath => self.add_path_term(needle, *case),
                Target::Extension => {}
            },
            Expr::Leaf(_) => {}
        }
    }
}

/// 从纯文本 [`ParsedQuery`] 提取可用于模糊高亮兜底的查询词（必要时剥离合法 `~<alnum>` 前缀）。
///
/// 入参：`parsed` 为已解析查询。
/// 返回：符合纯文本且有效字符数不少于 2 的模糊查询词；否则返回 `None`。
fn fuzzy_highlight_term(parsed: &ParsedQuery) -> Option<String> {
    if !parsed.is_plain_text_query() {
        return None;
    }
    let mut joined = String::new();
    for (i, term) in parsed.name_terms.iter().enumerate() {
        let s = core::str::from_utf8(term).ok()?;
        if i > 0 {
            joined.push(' ');
        }
        joined.push_str(s);
    }
    let trimmed = joined.trim();
    let candidate = if trimmed.starts_with('~') {
        strip_explicit_fuzzy_prefix(trimmed)?
    } else {
        trimmed
    };
    (candidate.chars().count() >= 2).then(|| candidate.to_string())
}

/// 使用 `nucleo_matcher::Pattern::indices` 计算模糊子序列高亮的 UTF-8 字节区间。
///
/// 入参：`name` 为原始文件名，`term` 为待匹配模糊词，`match_case` 为是否区分大小写。
/// 返回：已按起始偏移升序并合并相邻/重叠的 [`ByteSpan`] 列表。
fn highlight_fuzzy_spans(name: &str, term: &str, match_case: bool) -> Vec<ByteSpan> {
    if name.is_empty() || term.is_empty() {
        return Vec::new();
    }
    let (pattern, _) = build_fuzzy_pattern(term, match_case);
    if pattern.atoms.is_empty() {
        return Vec::new();
    }
    let mut matcher = Matcher::new(Config::DEFAULT.match_paths());
    let mut char_buf = Vec::new();
    let haystack = Utf32Str::new(name, &mut char_buf);
    let mut indices = Vec::new();
    if pattern
        .indices(haystack, &mut matcher, &mut indices)
        .is_none()
        || indices.is_empty()
    {
        return Vec::new();
    }
    indices.sort_unstable();
    indices.dedup();
    let char_bounds: Vec<(usize, usize)> = name
        .char_indices()
        .map(|(start, ch)| (start, start + ch.len_utf8()))
        .collect();
    let spans = indices
        .into_iter()
        .filter_map(|idx| {
            let &(start, end) = char_bounds.get(idx as usize)?;
            Some(to_byte_span(start, end))
        })
        .collect();
    merge_and_normalize_spans(spans)
}

/// 根据已解析的文件查询词为单条命中计算 `(标题高亮区间, 副标题高亮区间)`。
///
/// 副标题高亮严格限定在 `0..parent_dir.len()` 内，绝不会误匹配 `" · size · date"` 元信息后缀；
/// 当字面与拼音高亮均为空且查询符合纯文本或 `~<alnum>` 模糊语法时，回落 `nucleo_matcher::Pattern::indices`；
/// 仅应在最终截断后的 Top-K 命中上调用，严禁放入索引扫描热循环。
///
/// 参数：
/// - `parsed`：已解析的 [`ParsedQuery`]；
/// - `enable_pinyin`：是否启用中文拼音高亮回落；
/// - `name`：命中条目的展示文件名；
/// - `parent_dir`：命中条目的纯父目录前缀（与副标题开头字节严格一致）；
/// - `matched_via_pinyin`：核心引擎是否标记本条由拼音侧表命中。
///
/// 返回：`(title_spans, subtitle_spans)`，均已按起始偏移升序并合并重叠区间。
pub fn compute_file_hit_highlights(
    parsed: &ParsedQuery,
    enable_pinyin: bool,
    name: &str,
    parent_dir: &str,
    matched_via_pinyin: bool,
) -> (Vec<ByteSpan>, Vec<ByteSpan>) {
    let allow_pinyin = enable_pinyin || matched_via_pinyin;
    let mut ctx = HitHighlightContext::new(name, parent_dir);
    for needle in &parsed.name_terms {
        ctx.add_name_term(needle, parsed.match_case, allow_pinyin);
    }
    for needle in &parsed.path_terms {
        ctx.add_path_term(needle, parsed.match_case);
    }
    if let Some(expr) = &parsed.expr {
        ctx.visit_expr(expr, allow_pinyin);
    }

    let mut title_spans = merge_and_normalize_spans(ctx.title_spans);
    let mut subtitle_spans = merge_and_normalize_spans(ctx.subtitle_spans);
    if title_spans.is_empty()
        && subtitle_spans.is_empty()
        && !matched_via_pinyin
        && let Some(fuzzy_term) = fuzzy_highlight_term(parsed)
    {
        title_spans = highlight_fuzzy_spans(name, &fuzzy_term, parsed.match_case);
    }
    title_spans.retain(|s| {
        let start = s.start as usize;
        let end = s.end as usize;
        end <= name.len() && name.is_char_boundary(start) && name.is_char_boundary(end)
    });
    subtitle_spans.retain(|s| {
        let start = s.start as usize;
        let end = s.end as usize;
        end <= parent_dir.len()
            && parent_dir.is_char_boundary(start)
            && parent_dir.is_char_boundary(end)
    });
    (title_spans, subtitle_spans)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::query::{UtcClock, parse_query_at};

    fn slice_span(text: &str, span: ByteSpan) -> &str {
        &text[span.start as usize..span.end as usize]
    }

    #[test]
    fn folded_highlight_maps_accents_and_eszett_to_valid_utf8_boundaries() {
        let text = "Café_Straße.txt";
        let (folded, map) = fold_with_source_map(text);
        assert_eq!(folded, crate::fold::fold(text.as_bytes()));
        assert_eq!(folded.len(), map.len());

        let parsed_cafe = parse_query_at("cafe", false, &UtcClock).unwrap();
        let (title_spans, sub_spans) =
            compute_file_hit_highlights(&parsed_cafe, false, text, "", false);
        assert_eq!(title_spans.len(), 1);
        assert_eq!(slice_span(text, title_spans[0]), "Café");
        assert!(sub_spans.is_empty());

        let parsed_strasse = parse_query_at("strasse", false, &UtcClock).unwrap();
        let (title_spans, _) = compute_file_hit_highlights(&parsed_strasse, false, text, "", false);
        assert_eq!(title_spans.len(), 1);
        assert_eq!(slice_span(text, title_spans[0]), "Straße");

        let nfd = "Cafe\u{0301}_report.txt";
        let (nfd_folded, nfd_map) = fold_with_source_map(nfd);
        assert_eq!(nfd_folded, crate::fold::fold(nfd.as_bytes()));
        assert_eq!(nfd_folded.len(), nfd_map.len());
        let (nfd_spans, _) = compute_file_hit_highlights(&parsed_cafe, false, nfd, "", false);
        assert_eq!(nfd_spans.len(), 1);
        assert_eq!(slice_span(nfd, nfd_spans[0]), "Cafe\u{0301}");
    }

    #[test]
    fn pinyin_highlight_maps_full_and_initials_preferring_syllable_boundaries() {
        let report = "2026年度报告_0001.pdf";
        let spans = highlight_pinyin_spans(report, "baogao");
        assert_eq!(spans.len(), 1);
        assert_eq!(slice_span(report, spans[0]), "报告");

        let wechat = "微信";
        let spans = highlight_pinyin_spans(wechat, "wx");
        assert_eq!(spans.len(), 1);
        assert_eq!(slice_span(wechat, spans[0]), "微信");

        // "安全管理" 含 "an"（音节边界 "安"）和 "quan" 内部 "an"：必须仅高亮音节边界 "安"。
        let sec = "安全管理";
        let an_spans = highlight_pinyin_spans(sec, "an");
        assert_eq!(an_spans.len(), 1);
        assert_eq!(slice_span(sec, an_spans[0]), "安");

        // "安全管昂" 同时存在跨音节 "全管"(quan+guan 中的 ang) 与音节对齐 "昂"：优先 "昂"。
        let sec_ang = "安全管昂";
        let ang_pref_spans = highlight_pinyin_spans(sec_ang, "ang");
        assert_eq!(ang_pref_spans.len(), 1);
        assert_eq!(slice_span(sec_ang, ang_pref_spans[0]), "昂");

        // "安全管理" 无音节对齐 "ang"，退回完整汉字 UTF-8 区间 "全管"，不切断多字节字符。
        let ang_fallback_spans = highlight_pinyin_spans(sec, "ang");
        assert_eq!(ang_fallback_spans.len(), 1);
        assert!(sec.is_char_boundary(ang_fallback_spans[0].start as usize));
        assert!(sec.is_char_boundary(ang_fallback_spans[0].end as usize));
        assert_eq!(slice_span(sec, ang_fallback_spans[0]), "全管");
    }

    #[test]
    fn file_hit_highlights_scopes_path_terms_strictly_to_parent_dir() {
        let name = "main.rs";
        let parent_dir = r"C:\dev\core";
        let subtitle = r"C:\dev\core · 1.2 KB · 2026-12-29";
        let parsed = parse_query_at("path:core main", false, &UtcClock).unwrap();
        let (title_spans, sub_spans) =
            compute_file_hit_highlights(&parsed, true, name, parent_dir, false);
        assert_eq!(title_spans.len(), 1);
        assert_eq!(slice_span(name, title_spans[0]), "main");
        assert_eq!(sub_spans.len(), 1);
        assert!(sub_spans[0].end as usize <= parent_dir.len());
        assert_eq!(slice_span(subtitle, sub_spans[0]), "core");

        let parsed_meta = parse_query_at("path:kb", false, &UtcClock).unwrap();
        let (title_meta, sub_meta) =
            compute_file_hit_highlights(&parsed_meta, true, name, parent_dir, false);
        assert!(title_meta.is_empty());
        assert!(sub_meta.is_empty());
    }

    #[test]
    fn matched_via_pinyin_highlights_even_when_enable_pinyin_is_false() {
        let parsed = parse_query_at("wx", false, &UtcClock).unwrap();
        let (title_spans, sub_spans) =
            compute_file_hit_highlights(&parsed, false, "微信", "", true);
        assert_eq!(title_spans.len(), 1);
        assert_eq!(slice_span("微信", title_spans[0]), "微信");
        assert!(sub_spans.is_empty());
    }

    #[test]
    fn root_level_path_term_highlights_without_duplicate_separator() {
        let parsed_win = parse_query_at(r"path:C:\main", false, &UtcClock).unwrap();
        let (win_title, win_sub) =
            compute_file_hit_highlights(&parsed_win, false, "main.rs", r"C:\", false);
        assert_eq!(win_title.len(), 1);
        assert_eq!(slice_span("main.rs", win_title[0]), "main");
        assert_eq!(win_sub.len(), 1);
        assert_eq!(slice_span(r"C:\", win_sub[0]), r"C:\");

        let parsed_unix = parse_query_at("path:/main", false, &UtcClock).unwrap();
        let (unix_title, unix_sub) =
            compute_file_hit_highlights(&parsed_unix, false, "main.rs", "/", false);
        assert_eq!(unix_title.len(), 1);
        assert_eq!(slice_span("main.rs", unix_title[0]), "main");
        assert_eq!(unix_sub.len(), 1);
        assert_eq!(slice_span("/", unix_sub[0]), "/");
    }

    #[test]
    fn fuzzy_fallback_highlights_tilde_and_zero_literal_queries_safely() {
        let parsed_tilde = parse_query_at("~fcrs", false, &UtcClock).unwrap();
        let (tilde_title, tilde_sub) =
            compute_file_hit_highlights(&parsed_tilde, false, "filesearch_core.rs", "", false);
        assert!(!tilde_title.is_empty());
        assert!(tilde_sub.is_empty());
        let covered: String = tilde_title
            .iter()
            .map(|&s| slice_span("filesearch_core.rs", s))
            .collect();
        assert_eq!(covered, "fcrs");

        // 多字节 UTF-8 前缀后的模糊高亮必须落在合法字符边界。
        let cjk_name = "报告_filesearch_core.rs";
        let (cjk_title, _) = compute_file_hit_highlights(&parsed_tilde, false, cjk_name, "", false);
        let cjk_covered: String = cjk_title.iter().map(|&s| slice_span(cjk_name, s)).collect();
        assert_eq!(cjk_covered, "fcrs");

        // Office 临时文件保持字面匹配；未字面命中时也不误剥离 `~`。
        let parsed_office = parse_query_at("~$report.docx", false, &UtcClock).unwrap();
        let (office_hit, _) =
            compute_file_hit_highlights(&parsed_office, false, "~$report.docx", "", false);
        assert_eq!(office_hit.len(), 1);
        assert_eq!(slice_span("~$report.docx", office_hit[0]), "~$report.docx");
        let (office_miss, _) =
            compute_file_hit_highlights(&parsed_office, false, "report.docx", "", false);
        assert!(office_miss.is_empty());

        // 含过滤指令的查询绝不回落模糊高亮。
        let parsed_ext = parse_query_at("ext:pdf fcrs", false, &UtcClock).unwrap();
        let (ext_title, ext_sub) =
            compute_file_hit_highlights(&parsed_ext, false, "filesearch_core.rs", "", false);
        assert!(ext_title.is_empty());
        assert!(ext_sub.is_empty());
    }

    #[test]
    fn fuzzy_highlight_respects_match_case_and_treats_metacharacters_literally() {
        for raw in ["FCRS", "~FCRS"] {
            let insensitive = parse_query_at(raw, false, &UtcClock).unwrap();
            let (title_ci, _) =
                compute_file_hit_highlights(&insensitive, false, "filesearch_core.rs", "", false);
            let covered_ci: String = title_ci
                .iter()
                .map(|&s| slice_span("filesearch_core.rs", s))
                .collect();
            assert_eq!(covered_ci, "fcrs", "raw={raw}");

            let sensitive = parse_query_at(raw, true, &UtcClock).unwrap();
            let (title_cs_miss, _) =
                compute_file_hit_highlights(&sensitive, false, "filesearch_core.rs", "", false);
            assert!(title_cs_miss.is_empty(), "raw={raw}");
            let (title_cs_hit, _) =
                compute_file_hit_highlights(&sensitive, false, "FileSearch_Core.RS", "", false);
            let covered_cs: String = title_cs_hit
                .iter()
                .map(|&s| slice_span("FileSearch_Core.RS", s))
                .collect();
            assert_eq!(covered_cs, "FCRS", "raw={raw}");
        }

        for (raw, miss_name, hit_name, want) in [
            ("a$", "beta", "a$note.txt", "a$"),
            ("~a$", "alpha.txt", "a$note.txt", "a$"),
            ("^a", "alpha.txt", "^abc.txt", "^a"),
            ("'a", "alpha.txt", "'arc.txt", "'a"),
        ] {
            let parsed = parse_query_at(raw, false, &UtcClock).unwrap();
            let (miss_spans, _) = compute_file_hit_highlights(&parsed, false, miss_name, "", false);
            assert!(
                miss_spans.is_empty(),
                "query {raw:?} must not highlight {miss_name:?}, got {miss_spans:?}"
            );
            let (hit_spans, _) = compute_file_hit_highlights(&parsed, false, hit_name, "", false);
            let covered: String = hit_spans.iter().map(|&s| slice_span(hit_name, s)).collect();
            assert_eq!(covered, want, "raw={raw} hit_name={hit_name}");
        }
    }
}
