//! 宿主搜索候选项 Phase-2 Top-K 标题高亮辅助模块。
//!
//! 复用 [`filesearch_core::highlight`] 的折叠源映射与中文拼音反查能力，
//! 供内置搜索引擎（`StandardSearchModel`、`LaunchySearchModel` 及后续 `NucleoSearchModel`）
//! 在 Top-K 投影阶段统一产出合法 UTF-8 字节边界的 [`HighlightSpan`]。

use filesearch_core::fold::fold;
use filesearch_core::highlight::{
    ByteSpan, fold_with_source_map, highlight_pinyin_spans, merge_and_normalize_spans,
};
use hare_plugin_api::HighlightSpan;

/// 有界子序列匹配允许的相邻命中字符最大间距（防止无意义跨长串零碎高亮）。
const MAX_SUBSEQ_GAP: usize = 12;

/// 将 `filesearch_core::highlight::ByteSpan` 切片转换为 SDK 契约的 [`HighlightSpan`] 列表。
fn to_highlight_spans(spans: Vec<ByteSpan>) -> Vec<HighlightSpan> {
    spans
        .into_iter()
        .map(|s| HighlightSpan {
            start: s.start,
            end: s.end,
        })
        .collect()
}

/// 在折叠字节序列中查找 `needle` 的全部非重叠匹配区间。
fn find_all_folded(folded_hay: &[u8], map: &[(usize, usize)], needle: &[u8]) -> Vec<ByteSpan> {
    if needle.is_empty() || folded_hay.len() < needle.len() {
        return Vec::new();
    }
    let mut out = Vec::new();
    let mut cursor = 0usize;
    while cursor + needle.len() <= folded_hay.len() {
        let Some(rel) = folded_hay[cursor..]
            .windows(needle.len())
            .position(|window| window == needle)
        else {
            break;
        };
        let pos = cursor + rel;
        let end = pos + needle.len();
        out.push(ByteSpan {
            start: map[pos].0.min(u32::MAX as usize) as u32,
            end: map[end - 1].1.min(u32::MAX as usize) as u32,
        });
        cursor = end;
    }
    out
}

/// 判断折叠文本中字节位置 `pos` 的前一个字符是否为词边界分隔符。
fn is_folded_word_boundary(folded: &[u8], pos: usize) -> bool {
    if pos == 0 {
        return true;
    }
    let prev = folded[pos - 1];
    prev.is_ascii_whitespace() || matches!(prev, b'_' | b'-' | b'.' | b'/' | b'\\' | b'(' | b'[')
}

/// 在折叠字符视图上执行有界有序子序列匹配（优先对齐词边界，超跨度直接拒绝）。
fn match_bounded_subsequence(
    folded_bytes: &[u8],
    map: &[(usize, usize)],
    trimmed_query: &str,
) -> Vec<ByteSpan> {
    let query_compact: String = trimmed_query
        .chars()
        .filter(|c| !c.is_whitespace())
        .collect();
    if query_compact.chars().count() < 2 {
        return Vec::new();
    }
    let folded_query_bytes = fold(query_compact.as_bytes());
    let Ok(folded_query_str) = core::str::from_utf8(&folded_query_bytes) else {
        return Vec::new();
    };
    let Ok(folded_title_str) = core::str::from_utf8(folded_bytes) else {
        return Vec::new();
    };
    let q_chars: Vec<char> = folded_query_str.chars().collect();
    if q_chars.len() < 2 {
        return Vec::new();
    }
    let hay_chars: Vec<(usize, usize, char)> = folded_title_str
        .char_indices()
        .map(|(byte_start, ch)| (byte_start, byte_start + ch.len_utf8(), ch))
        .collect();
    if hay_chars.len() < q_chars.len() {
        return Vec::new();
    }

    let mut matched_char_positions = Vec::with_capacity(q_chars.len());
    let mut cursor = 0usize;
    for q_ch in &q_chars {
        let mut boundary_hit = None;
        let mut fallback_hit = None;
        for (idx, &(b_start, _b_end, h_ch)) in hay_chars.iter().enumerate().skip(cursor) {
            if h_ch != *q_ch {
                continue;
            }
            if is_folded_word_boundary(folded_bytes, b_start) {
                boundary_hit = Some(idx);
                break;
            }
            if fallback_hit.is_none() {
                fallback_hit = Some(idx);
            }
        }
        let Some(chosen) = boundary_hit.or(fallback_hit) else {
            return Vec::new();
        };
        if let Some(&prev) = matched_char_positions.last()
            && chosen - prev > MAX_SUBSEQ_GAP
        {
            return Vec::new();
        }
        matched_char_positions.push(chosen);
        cursor = chosen + 1;
    }

    let first = matched_char_positions[0];
    let last = *matched_char_positions.last().unwrap_or(&first);
    let max_total_span = q_chars.len().saturating_mul(6).saturating_add(12);
    if last - first + 1 > max_total_span {
        return Vec::new();
    }

    matched_char_positions
        .into_iter()
        .map(|idx| {
            let (b_start, b_end, _) = hay_chars[idx];
            ByteSpan {
                start: map[b_start].0.min(u32::MAX as usize) as u32,
                end: map[b_end - 1].1.min(u32::MAX as usize) as u32,
            }
        })
        .collect()
}

/// 分层计算候选项标题在查询词下的高亮区间（UTF-8 字节半开区间）。
///
/// 匹配优先级：
/// 1. 完整查询词折叠子串匹配；
/// 2. 空白分词后的折叠子串匹配（多词时未字面命中的词项允许回落拼音反查）；
/// 3. 单查询词中文拼音对齐（全拼优先音节边界，其次首字母）；
/// 4. 有界有序子序列匹配（优先对齐词边界，拒绝超跨度零碎命中）。
///
/// 参数：`title` - 候选项原始展示标题；`query` - 用户输入或归一化后的查询词。
/// 返回：已按起始偏移升序、合并重叠并保证落在 `title` UTF-8 字符边界上的 [`HighlightSpan`] 列表。
pub fn highlight_folded_or_pinyin(title: &str, query: &str) -> Vec<HighlightSpan> {
    let trimmed = query.trim();
    if title.is_empty() || trimmed.is_empty() {
        return Vec::new();
    }
    let (folded_title, map) = fold_with_source_map(title);
    let folded_query = fold(trimmed.as_bytes());
    if folded_query.is_empty() {
        return Vec::new();
    }

    // 第 1 层：完整折叠子串匹配。
    let full = find_all_folded(&folded_title, &map, &folded_query);
    if !full.is_empty() {
        return to_highlight_spans(merge_and_normalize_spans(full));
    }

    // 第 2 层：多词空白分词折叠子串（未字面命中的词项回落中文拼音）。
    let tokens: Vec<&str> = trimmed.split_whitespace().collect();
    if tokens.len() > 1 {
        let mut token_spans = Vec::new();
        for token in tokens {
            let folded_tok = fold(token.as_bytes());
            let lit = find_all_folded(&folded_title, &map, &folded_tok);
            if !lit.is_empty() {
                token_spans.extend(lit);
            } else {
                token_spans.extend(highlight_pinyin_spans(title, token));
            }
        }
        if !token_spans.is_empty() {
            return to_highlight_spans(merge_and_normalize_spans(token_spans));
        }
    }

    // 第 3 层：单查询词中文拼音对齐。
    let pinyin = highlight_pinyin_spans(title, trimmed);
    if !pinyin.is_empty() {
        return to_highlight_spans(pinyin);
    }

    // 第 4 层：有界有序子序列匹配。
    let subseq = match_bounded_subsequence(&folded_title, &map, trimmed);
    to_highlight_spans(merge_and_normalize_spans(subseq))
}

/// 将 Unicode 标量字符下标列表转换为排序并合并后的 UTF-8 字节 [`HighlightSpan`] 列表。
///
/// 供 `NucleoSearchModel` 等返回字符索引的搜索引擎在 Phase-2 投影阶段直接复用。
/// 参数：`text` - 原始展示字符串；`char_indices` - 命中的 Unicode 标量字符下标（0 起，允许乱序/重复/越界）。
/// 返回：合法 UTF-8 字节边界上的已排序、互不重叠 [`HighlightSpan`] 列表。
pub fn indices_to_highlight_spans(text: &str, char_indices: &[u32]) -> Vec<HighlightSpan> {
    if text.is_empty() || char_indices.is_empty() {
        return Vec::new();
    }
    let mut sorted = char_indices.to_vec();
    sorted.sort_unstable();
    sorted.dedup();

    let mut spans = Vec::with_capacity(sorted.len());
    let mut next_pos = 0usize;
    for (char_pos, (byte_start, ch)) in text.char_indices().enumerate() {
        while next_pos < sorted.len() && (sorted[next_pos] as usize) < char_pos {
            next_pos += 1;
        }
        if next_pos >= sorted.len() {
            break;
        }
        if sorted[next_pos] as usize == char_pos {
            let byte_end = byte_start + ch.len_utf8();
            spans.push(ByteSpan {
                start: byte_start.min(u32::MAX as usize) as u32,
                end: byte_end.min(u32::MAX as usize) as u32,
            });
            next_pos += 1;
        }
    }
    to_highlight_spans(merge_and_normalize_spans(spans))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn slice_spans<'a>(text: &'a str, spans: &[HighlightSpan]) -> Vec<&'a str> {
        spans
            .iter()
            .map(|s| &text[s.start as usize..s.end as usize])
            .collect()
    }

    #[test]
    fn highlight_folded_or_pinyin_covers_all_priority_layers() {
        assert_eq!(
            slice_spans(
                "Café_Straße",
                &highlight_folded_or_pinyin("Café_Straße", "cafe")
            ),
            vec!["Café"]
        );
        assert_eq!(
            slice_spans(
                "Visual Studio Code",
                &highlight_folded_or_pinyin("Visual Studio Code", "vi code")
            ),
            vec!["Vi", "Code"]
        );
        assert_eq!(
            slice_spans(
                "2026文档报告",
                &highlight_folded_or_pinyin("2026文档报告", "文档 bg")
            ),
            vec!["文档报告"]
        );
        assert_eq!(
            slice_spans(
                "2026文档_报告",
                &highlight_folded_or_pinyin("2026文档_报告", "文档 bg")
            ),
            vec!["文档", "报告"]
        );
        assert_eq!(
            slice_spans("微信", &highlight_folded_or_pinyin("微信", "wx")),
            vec!["微信"]
        );
        assert_eq!(
            slice_spans(
                "Visual Studio Code",
                &highlight_folded_or_pinyin("Visual Studio Code", "vsc")
            ),
            vec!["V", "S", "C"]
        );
        assert!(highlight_folded_or_pinyin("Visual Studio Code", "zzz").is_empty());
        let far = format!("a{}b", "x".repeat(50));
        assert!(highlight_folded_or_pinyin(&far, "ab").is_empty());
    }

    #[test]
    fn indices_to_highlight_spans_merges_utf8_and_ignores_oob() {
        let text = "微a信b";
        let spans = indices_to_highlight_spans(text, &[2, 0, 1, 2, 99]);
        assert_eq!(slice_spans(text, &spans), vec!["微a信"]);
        assert!(indices_to_highlight_spans(text, &[]).is_empty());
        assert!(indices_to_highlight_spans("", &[0, 1]).is_empty());
    }
}
