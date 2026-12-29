//! Hare plugin JSON-RPC protocol definitions.
//!
//! The transport layer uses LSP-style framed stdio JSON-RPC 2.0.
//! This crate defines all message bodies, method name constants,
//! manifest schema, and error codes.

pub mod codec;
pub mod display_sanitize;
pub mod error;
pub mod jsonrpc;
pub mod manifest;
pub mod messages;
pub mod methods;
pub mod package;
pub mod validate;

pub use error::*;
pub use jsonrpc::*;
pub use manifest::*;
pub use messages::*;
pub use methods::*;
pub use serde_json::value::RawValue;

/// 协议版本：宿主与插件在 `plugin/initialize` 握手时各自声明，宿主只比较 major
/// （`protocol_version_compatible`）——major 不同即拒绝加载。
/// 载荷级 breaking change 必须提升 major；仅新增可选字段/方法不提升。
pub const PROTOCOL_VERSION: &str = "3.0";

/// 从协议版本串解析数字 major 段（支持 `MAJOR.MINOR` 与完整 SemVer，如 `"3.0"`、`"3.1"`、`"3.0.1"`）。
///
/// 参数：`version` - 待解析的协议版本字符串。
/// 返回：解析成功返回 `Some(major)`；格式非法或含前导零等异常情况返回 `None`。
fn parse_protocol_major(version: &str) -> Option<u64> {
    if let Ok(parsed) = semver::Version::parse(version) {
        return Some(parsed.major);
    }
    let mut parts = version.split('.');
    let major_str = parts.next()?;
    let minor_str = parts.next()?;
    if parts.next().is_some() {
        return None;
    }
    let is_valid_num = |s: &str| {
        !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()) && (s == "0" || !s.starts_with('0'))
    };
    if !is_valid_num(major_str) || !is_valid_num(minor_str) {
        return None;
    }
    major_str.parse::<u64>().ok()
}

/// 判定插件协议版本与宿主是否兼容：major 段相同即兼容（semver 兼容语义）。
///
/// 宿主驱动模型下 minor 差异双向兼容——宿主只调用自己知道的方法，
/// 新增方法对旧插件可选且宿主容错 `METHOD_NOT_FOUND`；major 不同视为
/// 破坏性载荷变更。无法解析的版本声明视为不兼容（安全默认）。
///
/// 参数：`plugin_protocol` - 插件声明的协议版本串；`host_protocol` - 宿主协议版本串。
/// 返回：双方均解析为合法版本且 major 相等时返回 `true`，否则返回 `false`。
pub fn protocol_version_compatible(plugin_protocol: &str, host_protocol: &str) -> bool {
    match (
        parse_protocol_major(plugin_protocol),
        parse_protocol_major(host_protocol),
    ) {
        (Some(p), Some(h)) => p == h,
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::protocol_version_compatible;

    /// major 相同（含 minor 差异）视为兼容：宿主驱动模型下双向安全。
    #[test]
    fn same_major_is_compatible() {
        assert!(protocol_version_compatible("3.0", "3.0"));
        assert!(protocol_version_compatible("3.1", "3.0"));
        assert!(protocol_version_compatible("3.2", "3.0"));
        assert!(protocol_version_compatible("3.0", "3.1"));
        assert!(protocol_version_compatible("3.0.1", "3.0"));
    }

    /// major 不同 = 破坏性变更，拒绝。
    #[test]
    fn different_major_is_incompatible() {
        assert!(!protocol_version_compatible("2.0", "3.0"));
        assert!(!protocol_version_compatible("3.0", "2.0"));
        assert!(!protocol_version_compatible("4.0", "3.0"));
    }

    /// 无法解析的版本声明（非数字、空串、缺段、前导零）视为不兼容（安全默认）。
    #[test]
    fn unparseable_version_is_incompatible() {
        assert!(!protocol_version_compatible("dev", "1.0"));
        assert!(!protocol_version_compatible("", "1.0"));
        assert!(!protocol_version_compatible("1.0", ""));
        assert!(!protocol_version_compatible("3", "3.0"));
        assert!(!protocol_version_compatible("3.abc", "3.0"));
        assert!(!protocol_version_compatible("03.0", "3.0"));
    }
}
