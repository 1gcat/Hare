//! 面向终端与 GPUI 的单一权威显示文本净化工具。
//!
//! 统一识别并转义控制字符、Unicode Bidi 方向欺骗字符、隐形零宽/BOM 与 Tag 字符，
//! 同时保留复合 Emoji ZWJ (`U+200D`) 与变体选择符。

use std::borrow::Cow;
use std::ops::Range;

/// 判断字符是否属于应被转义的终端控制符、Unicode Bidi 方向欺骗符或隐形伪装字符。
///
/// 覆盖：C0 (`0x00..=0x1F`)、DEL (`0x7F`)、C1 (`0x80..=0x9F`)、
/// Bidi 覆盖/隔离/标记 (`U+061C`, `U+200E..=U+200F`, `U+202A..=U+202E`, `U+2066..=U+2069`)、
/// 零宽/软连字符/BOM (`U+00AD`, `U+180E`, `U+200B..=U+200C`, `U+2060..=U+2064`, `U+FEFF`)、
/// 行/段分隔符 (`U+2028..=U+2029`) 与 Unicode Tag (`U+E0000..=U+E007F`)。
/// 显式保留正常文字、Emoji ZWJ (`U+200D`) 与变体选择符 (`U+FE0E`/`U+FE0F`/`U+E0100..=U+E01EF`)。
///
/// 参数：`c` - 待检测的 Unicode 标量值。
/// 返回：需要转义为可见形式时返回 `true`，否则返回 `false`。
#[inline]
pub fn is_unsafe_display_char(c: char) -> bool {
    matches!(
        c,
        '\u{0000}'..='\u{001F}'
            | '\u{007F}'..='\u{009F}'
            | '\u{061C}'
            | '\u{200E}'..='\u{200F}'
            | '\u{202A}'..='\u{202E}'
            | '\u{2066}'..='\u{2069}'
            | '\u{00AD}'
            | '\u{180E}'
            | '\u{200B}'..='\u{200C}'
            | '\u{2060}'..='\u{2064}'
            | '\u{FEFF}'
            | '\u{2028}'..='\u{2029}'
            | '\u{E0000}'..='\u{E007F}'
    )
}

/// 将单个不安全显示字符以可见转义形式写入缓冲区。
///
/// 参数：`out` - 目标字符串缓冲区；`c` - 已确认命中 [`is_unsafe_display_char`] 的字符。
fn write_escaped_char(out: &mut String, c: char) {
    debug_assert!(is_unsafe_display_char(c));
    match c {
        '\x1b' => out.push_str("\\x1b"),
        '\n' => out.push_str("\\n"),
        '\r' => out.push_str("\\r"),
        '\t' => out.push_str("\\t"),
        _ => {
            use std::fmt::Write;
            let _ = write!(out, "\\u{{{:04X}}}", c as u32);
        }
    }
}

/// 转义字符串中的终端控制字符、Bidi 欺骗字符与隐形字符为可见表示。
///
/// 不含不安全字符时零拷贝返回 `Cow::Borrowed`；命中时将 `\x1b`/`\n`/`\r`/`\t`
/// 转为短转义，其余编码为至少 4 位大写十六进制的 `\u{XXXX}`。
///
/// 参数：`s` - 待转义的原始文本。
/// 返回：安全可显示的文本（可能零拷贝借用输入）。
pub fn escape_terminal_text(s: &str) -> Cow<'_, str> {
    if !s.chars().any(is_unsafe_display_char) {
        return Cow::Borrowed(s);
    }
    let mut out = String::with_capacity(s.len().saturating_add(16));
    for c in s.chars() {
        if is_unsafe_display_char(c) {
            write_escaped_char(&mut out, c);
        } else {
            out.push(c);
        }
    }
    Cow::Owned(out)
}

/// 净化用于 GPUI 等纯文本界面的显示字符串，复用终端转义规则。
///
/// 不含不安全字符时零拷贝返回 `Cow::Borrowed`。
///
/// 参数：`s` - 待净化的原始显示文本。
/// 返回：不含控制/Bidi/隐形欺骗字符的可见文本。
#[inline]
pub fn sanitize_display_text(s: &str) -> Cow<'_, str> {
    escape_terminal_text(s)
}

/// 过滤非法高亮字节区间（越界、空/逆序或未落在 UTF-8 字符边界），并排序合并重叠或相邻区间。
///
/// 参数：`s` - 高亮区间所索引的原始字符串；`spans` - 待归一化的字节区间列表。
/// 返回：按起始偏移升序排列、互不重叠且互不相邻的合法区间。
fn normalize_spans(s: &str, spans: &[Range<usize>]) -> Vec<Range<usize>> {
    let mut valid: Vec<Range<usize>> = spans
        .iter()
        .filter(|r| {
            r.start < r.end
                && r.end <= s.len()
                && s.is_char_boundary(r.start)
                && s.is_char_boundary(r.end)
        })
        .cloned()
        .collect();
    if valid.len() <= 1 {
        return valid;
    }
    valid.sort_unstable_by_key(|r| (r.start, r.end));
    let mut merged: Vec<Range<usize>> = Vec::with_capacity(valid.len());
    for range in valid {
        if let Some(last) = merged.last_mut()
            && range.start <= last.end
        {
            last.end = last.end.max(range.end);
        } else {
            merged.push(range);
        }
    }
    merged
}

/// 将单段已完成范围计算的高亮区间推入结果列表并校验字符边界不变量。
///
/// 参数：`remapped` - 输出区间列表；`out` - 已生成的净化文本；`start` - 起始字节偏移。
fn flush_span(remapped: &mut Vec<Range<usize>>, out: &str, start: usize) {
    let end = out.len();
    if start < end {
        debug_assert!(end <= out.len() && out.is_char_boundary(start) && out.is_char_boundary(end));
        remapped.push(start..end);
    }
}

/// 净化显示文本并将高亮字节区间线性重映射到净化后字符串。
///
/// 先过滤越界、逆序或落在多字节字符内部的脏区间，并排序合并重叠/相邻区间；
/// 若不含不安全字符则零拷贝返回输入。若存在不安全字符，则在单趟构建净化串时
/// 将区间按被转义字符拆开，避免 `\u{XXXX}` 转义字面量本身被高亮，且保证输出
/// 所有区间均满足 `0 <= start < end <= out.len()` 并落在合法 UTF-8 字符边界。
///
/// 参数：`s` - 原始显示文本；`spans` - 针对 `s` 的字节偏移高亮区间切片。
/// 返回：`(净化后文本, 重映射后的合法高亮区间)`。
pub fn sanitize_display_text_with_spans<'a>(
    s: &'a str,
    spans: &[Range<usize>],
) -> (Cow<'a, str>, Vec<Range<usize>>) {
    let normalized = normalize_spans(s, spans);
    if !s.chars().any(is_unsafe_display_char) {
        return (Cow::Borrowed(s), normalized);
    }

    let mut out = String::with_capacity(s.len().saturating_add(16));
    let mut remapped = Vec::with_capacity(normalized.len());
    let mut span_idx = 0usize;
    let mut active_start: Option<usize> = None;

    for (byte_start, c) in s.char_indices() {
        while span_idx < normalized.len() && byte_start >= normalized[span_idx].end {
            if let Some(start) = active_start.take() {
                flush_span(&mut remapped, &out, start);
            }
            span_idx += 1;
        }

        if is_unsafe_display_char(c) {
            // 转义字面量自身不纳入高亮，先闭合此前连续安全字符区间。
            if let Some(start) = active_start.take() {
                flush_span(&mut remapped, &out, start);
            }
            write_escaped_char(&mut out, c);
        } else {
            let in_span = span_idx < normalized.len()
                && byte_start >= normalized[span_idx].start
                && byte_start < normalized[span_idx].end;
            if in_span && active_start.is_none() {
                active_start = Some(out.len());
            }
            out.push(c);
        }
    }

    if let Some(start) = active_start.take() {
        flush_span(&mut remapped, &out, start);
    }

    (Cow::Owned(out), remapped)
}

#[cfg(test)]
mod tests {
    use std::borrow::Cow;

    use super::*;

    #[test]
    fn escapes_bidi_zero_width_and_tags_while_preserving_emoji_zwj() {
        let spoof = "report\u{202E}fdp.exe";
        assert_eq!(escape_terminal_text(spoof), "report\\u{202E}fdp.exe");
        assert_eq!(
            sanitize_display_text("a\u{200E}b\u{2066}c\u{200B}d\u{FEFF}e\u{E0001}f"),
            "a\\u{200E}b\\u{2066}c\\u{200B}d\\u{FEFF}e\\u{E0001}f"
        );
        // 正常文本零拷贝 + 保留复合 Emoji (U+200D) 与变体选择符 (U+FE0F)
        let emoji = "家庭👨\u{200D}👩\u{200D}👧\u{200D}👦❤\u{FE0F}.png";
        assert!(matches!(sanitize_display_text(emoji), Cow::Borrowed(_)));
    }

    #[test]
    fn sanitize_with_spans_remaps_after_bidi_and_drops_dirty_spans() {
        let raw = "report\u{202E}fdp.exe";
        let exe_start = raw.find("exe").unwrap();
        let dirty = [
            0..6,
            exe_start..raw.len(),
            999..1005,                  // 越界
            7..8,                       // 落在 U+202E 多字节内部
            Range { start: 4, end: 2 }, // 逆序
        ];
        let (clean, remapped) = sanitize_display_text_with_spans(raw, &dirty);
        assert_eq!(clean, "report\\u{202E}fdp.exe");
        assert_eq!(remapped.len(), 2);
        assert_eq!(&clean[remapped[0].clone()], "report");
        assert_eq!(&clean[remapped[1].clone()], "exe");
        for r in &remapped {
            assert!(clean.is_char_boundary(r.start) && clean.is_char_boundary(r.end));
        }
    }

    #[test]
    fn sanitize_with_spans_splits_around_unsafe_char_and_borrows_clean_text() {
        let raw = "a\u{202E}\u{200E}b";
        let (clean, remapped) =
            sanitize_display_text_with_spans(raw, std::slice::from_ref(&(0..raw.len())));
        assert_eq!(clean, "a\\u{202E}\\u{200E}b");
        assert_eq!(remapped.len(), 2);
        assert_eq!(&clean[remapped[0].clone()], "a");
        assert_eq!(&clean[remapped[1].clone()], "b");

        let only_unsafe = "a\u{202E}b";
        let (_, unsafe_spans) =
            sanitize_display_text_with_spans(only_unsafe, std::slice::from_ref(&(1..4)));
        assert!(unsafe_spans.is_empty());

        let (borrowed, merged) = sanitize_display_text_with_spans("abcdef", &[2..4, 0..2, 3..5]);
        assert!(matches!(borrowed, Cow::Borrowed("abcdef")));
        assert_eq!(merged, vec![0..5]);
    }

    #[test]
    fn classifies_full_unsafe_ranges_and_preserves_variation_selectors() {
        for c in [
            '\u{0000}',
            '\u{001F}',
            '\u{007F}',
            '\u{0085}',
            '\u{009F}',
            '\u{00AD}',
            '\u{061C}',
            '\u{180E}',
            '\u{200B}',
            '\u{200C}',
            '\u{200E}',
            '\u{200F}',
            '\u{2028}',
            '\u{2029}',
            '\u{202A}',
            '\u{202E}',
            '\u{2060}',
            '\u{2064}',
            '\u{2066}',
            '\u{2069}',
            '\u{FEFF}',
            '\u{E0000}',
            '\u{E007F}',
        ] {
            assert!(
                is_unsafe_display_char(c),
                "expected unsafe: U+{:04X}",
                c as u32
            );
        }
        for c in [
            'A',
            '中',
            '\u{200D}',
            '\u{FE0E}',
            '\u{FE0F}',
            '\u{E0100}',
            '\u{E01EF}',
        ] {
            assert!(
                !is_unsafe_display_char(c),
                "expected safe: U+{:04X}",
                c as u32
            );
        }
        assert_eq!(escape_terminal_text("\x1b\n\r\t"), "\\x1b\\n\\r\\t");
    }
}
