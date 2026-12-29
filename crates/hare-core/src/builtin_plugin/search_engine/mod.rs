pub mod launchy_search_model;
pub mod nucleo_search_model;
pub mod standard_search_model;

/// 使用 `filesearch_core::fold` 将字符串折叠为大小写与重音不敏感的 UTF-8 切片（纯小写 ASCII 零拷贝直返）。
///
/// 参数：`text` - 待折叠的原始 UTF-8 字符串；`buf` - 可复用字节缓冲（仅在需要转换时写入）。
/// 返回：折叠后的 UTF-8 字符串切片（生命周期绑定 `text` 或 `buf`）。
pub(super) fn fold_to_str<'a>(text: &'a str, buf: &'a mut Vec<u8>) -> &'a str {
    if text.is_ascii() && !text.bytes().any(|b| b.is_ascii_uppercase()) {
        return text;
    }
    buf.clear();
    filesearch_core::fold::fold_into(text.as_bytes(), buf);
    std::str::from_utf8(buf).expect("valid UTF-8 input must fold to valid UTF-8")
}

/// 使用 `filesearch_core::fold` 将字符串折叠为大小写与重音不敏感的 `String`。
///
/// 参数：`text` - 待折叠的原始 UTF-8 字符串。
/// 返回：折叠后的 `String`。
pub(super) fn fold_owned(text: &str) -> String {
    let folded = filesearch_core::fold::fold(text.as_bytes());
    String::from_utf8(folded).expect("valid UTF-8 input must fold to valid UTF-8")
}
