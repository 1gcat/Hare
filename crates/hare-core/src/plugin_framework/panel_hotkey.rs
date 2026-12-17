//! 搜索窗内面板热键规范化、资格判定与确定性冲突裁决（单一权威）。
//!
//! 供 `SessionDispatcher`（搜索窗键入热键匹配）与设置页（热键冲突提示徽章）共同调用，
//! 消除跨视图重复裁决与状态偏差。

use hare_plugin_api::plugin::{PluginInfo, PluginKind, PluginMode, PluginRuntimeState};

/// 判断按键组合是否属于搜索输入框核心文本编辑/光标快捷键（绝不允许被插件热键劫持）。
///
/// 参数：`ctrl`/`alt`/`shift`/`meta` - 修饰键状态；`normalized_key` - 规范化小写主键名。
/// 返回：命中核心编辑快捷键时返回 `true`。
fn is_core_input_editing_hotkey(
    ctrl: bool,
    alt: bool,
    shift: bool,
    meta: bool,
    normalized_key: &str,
) -> bool {
    #[cfg(target_os = "macos")]
    let primary = meta && !ctrl && !alt;
    #[cfg(not(target_os = "macos"))]
    let primary = ctrl && !meta && !alt;
    if !primary {
        return false;
    }
    if shift {
        return matches!(normalized_key, "z" | "left" | "right" | "home" | "end");
    }
    matches!(
        normalized_key,
        "a" | "c"
            | "v"
            | "x"
            | "z"
            | "y"
            | "backspace"
            | "delete"
            | "left"
            | "right"
            | "home"
            | "end"
    )
}

/// 判断按键名是否为功能键（`f1`..=`f12`）。
///
/// 参数：`normalized_key` - 规范化小写主键名。
/// 返回：属于 `f1`..=`f12` 时返回 `true`。
fn is_function_key(normalized_key: &str) -> bool {
    normalized_key
        .strip_prefix('f')
        .and_then(|num| num.parse::<u8>().ok())
        .is_some_and(|n| (1..=12).contains(&n))
}

/// 判断组合键是否具备触发搜索窗内 `Panel` 插件快捷键的资格（须含修饰键或为 F1–F12，避免劫持打字）。
///
/// 参数：`ctrl`/`alt`/`shift`/`meta` - 修饰键状态；`normalized_key` - 规范化小写主键名。
/// 返回：允许参与窗内热键匹配时返回 `true`。
fn can_trigger_panel_hotkey(
    ctrl: bool,
    alt: bool,
    _shift: bool,
    meta: bool,
    normalized_key: &str,
) -> bool {
    if is_core_input_editing_hotkey(ctrl, alt, _shift, meta, normalized_key) {
        return false;
    }
    ctrl || alt || meta || is_function_key(normalized_key)
}

/// 归一化按键名，兼容配置里的 `ArrowUp`/`Space`/`Esc`、Shift 符号与标点名称写法。
///
/// 参数：`key` - 按键名或字符。
/// 返回：统一小写规范化按键名。
fn normalize_key(key: &str) -> String {
    let lower = key.to_lowercase();
    match lower.as_str() {
        "arrowup" | "up" => "up".to_string(),
        "arrowdown" | "down" => "down".to_string(),
        "arrowleft" | "left" => "left".to_string(),
        "arrowright" | "right" => "right".to_string(),
        "escape" | "esc" => "escape".to_string(),
        "space" | "spacebar" => "space".to_string(),
        "return" | "enter" => "enter".to_string(),
        "del" | "delete" => "delete".to_string(),
        "ins" | "insert" => "insert".to_string(),
        "pgup" | "pageup" => "pageup".to_string(),
        "pgdn" | "pagedown" => "pagedown".to_string(),
        "!" => "1".to_string(),
        "@" => "2".to_string(),
        "#" => "3".to_string(),
        "$" => "4".to_string(),
        "%" => "5".to_string(),
        "^" => "6".to_string(),
        "&" => "7".to_string(),
        "*" => "8".to_string(),
        "(" => "9".to_string(),
        ")" => "0".to_string(),
        "-" | "_" | "minus" => "minus".to_string(),
        "=" | "+" | "equal" => "equal".to_string(),
        "[" | "{" | "bracketleft" => "bracketleft".to_string(),
        "]" | "}" | "bracketright" => "bracketright".to_string(),
        "\\" | "|" | "backslash" => "backslash".to_string(),
        ";" | ":" | "semicolon" => "semicolon".to_string(),
        "'" | "\"" | "quote" => "quote".to_string(),
        "," | "<" | "comma" => "comma".to_string(),
        "." | ">" | "period" => "period".to_string(),
        "/" | "?" | "slash" => "slash".to_string(),
        "`" | "~" | "backquote" => "backquote".to_string(),
        _ if lower.len() == 4
            && lower.starts_with("key")
            && lower.as_bytes()[3].is_ascii_alphabetic() =>
        {
            lower[3..4].to_string()
        }
        _ if lower.len() == 6
            && lower.starts_with("digit")
            && lower.as_bytes()[5].is_ascii_digit() =>
        {
            lower[5..6].to_string()
        }
        _ => lower,
    }
}

/// 判断插件是否具备参与搜索窗内 `Panel` 快捷键匹配的资格。
///
/// 参数：`plugin` - 插件信息快照。
/// 返回：仅 `mode == Panel && enabled` 且（内置或第三方处于 `Running` 态）时返回 `true`。
pub fn is_hotkey_eligible_panel_plugin(plugin: &PluginInfo) -> bool {
    plugin.mode == PluginMode::Panel
        && plugin.enabled
        && (plugin.kind == PluginKind::Builtin || plugin.state == PluginRuntimeState::Running)
}

/// 规范化搜索窗内热键规格字符串，用于检测多插件热键冲突及跨大小写/别名等价判定。
///
/// 参数：`spec` - 清单或元数据中声明的热键串（如 `"Ctrl+E"`、`"Shift+Ctrl+E"`、`"control+shift+p"`）。
/// 返回：合法的规范热键串（如 `"ctrl+shift+e"`）；空串、未知修饰键、无修饰键字符或核心编辑快捷键返回 `None`。
pub fn canonicalize_window_hotkey(spec: &str) -> Option<String> {
    let trimmed = spec.trim();
    if trimmed.is_empty() {
        return None;
    }
    let mut parts: Vec<&str> = trimmed.split('+').collect();
    let main = normalize_key(parts.pop()?.trim());
    if main.is_empty() {
        return None;
    }
    #[cfg(not(target_os = "macos"))]
    let mut ctrl = false;
    #[cfg(target_os = "macos")]
    let ctrl = false;
    let mut shift = false;
    let mut alt = false;
    let mut meta = false;
    for modifier in parts {
        match modifier.trim().to_lowercase().as_str() {
            "ctrl" | "control" => {
                #[cfg(target_os = "macos")]
                {
                    meta = true;
                }
                #[cfg(not(target_os = "macos"))]
                {
                    ctrl = true;
                }
            }
            "shift" => shift = true,
            "alt" => alt = true,
            "meta" | "super" | "cmd" | "win" => meta = true,
            _ => return None,
        }
    }
    if !can_trigger_panel_hotkey(ctrl, alt, shift, meta, &main) {
        return None;
    }
    let mut canonical = Vec::with_capacity(5);
    if ctrl {
        canonical.push("ctrl");
    }
    if alt {
        canonical.push("alt");
    }
    if shift {
        canonical.push("shift");
    }
    if meta {
        canonical.push("meta");
    }
    canonical.push(&main);
    Some(canonical.join("+"))
}

/// 在给定插件列表中按 `(Builtin 优先, priority ASC, plugin_id ASC)` 选出匹配目标规范热键的唯一赢家。
///
/// 参数：`plugins` - 插件信息列表；`canonical_hotkey` - 已由 `canonicalize_window_hotkey` 规范化的热键串。
/// 返回：赢家插件信息引用；无符合资格的匹配插件时返回 `None`。
fn select_winning_plugin<'a>(
    plugins: &'a [PluginInfo],
    canonical_hotkey: &str,
) -> Option<&'a PluginInfo> {
    plugins
        .iter()
        .filter(|plugin| is_hotkey_eligible_panel_plugin(plugin))
        .filter(|plugin| {
            plugin
                .hotkey
                .as_deref()
                .and_then(canonicalize_window_hotkey)
                .as_deref()
                == Some(canonical_hotkey)
        })
        .min_by_key(|plugin| {
            (
                plugin.kind != PluginKind::Builtin,
                plugin.priority,
                plugin.plugin_id.as_str(),
            )
        })
}

/// 在给定插件列表中，按确定性规则解析命中指定热键的搜索窗内 `Panel` 插件 ID。
///
/// 规则：仅启用态 `Panel` 插件（第三方须 `Running`）参与；多个插件声明相同热键时，
/// 按 `(PluginKind::Builtin 优先, priority ASC, plugin_id ASC)` 确定性选出唯一赢家，与加载顺序无关。
/// 参数：`plugins` - 当前插件列表；`hotkey` - 热键规格或规范化热键串。
/// 返回：赢家插件 ID；无匹配、格式非法或按键被核心编辑键屏蔽时返回 `None`。
pub fn resolve_window_local_panel_hotkey(plugins: &[PluginInfo], hotkey: &str) -> Option<String> {
    let target_key = canonicalize_window_hotkey(hotkey)?;
    select_winning_plugin(plugins, &target_key).map(|plugin| plugin.plugin_id.clone())
}

/// 检测指定 `Panel` 插件声明的搜索窗内热键是否被更高优先级的启用态 `Panel` 插件遮蔽。
///
/// 参数：`plugins` - 全部插件列表；`target` - 待检查的目标插件。
/// 返回：若存在更高优先级赢家且非自身，返回该赢家插件信息；否则返回 `None`。
pub fn resolve_hotkey_conflict_winner<'a>(
    plugins: &'a [PluginInfo],
    target: &PluginInfo,
) -> Option<&'a PluginInfo> {
    if !is_hotkey_eligible_panel_plugin(target) {
        return None;
    }
    let target_key = target
        .hotkey
        .as_deref()
        .and_then(canonicalize_window_hotkey)?;
    let winner = select_winning_plugin(plugins, &target_key)?;
    (winner.plugin_id != target.plugin_id).then_some(winner)
}

#[cfg(test)]
mod tests {
    use super::{
        canonicalize_window_hotkey, resolve_hotkey_conflict_winner,
        resolve_window_local_panel_hotkey,
    };
    use hare_plugin_api::plugin::{
        PluginInfo, PluginKind, PluginMetadata, PluginMode, PluginRuntimeState,
    };

    /// 构造热键裁决单测使用的最小 `PluginInfo` 条目。
    fn make_plugin(
        id: &str,
        kind: PluginKind,
        mode: PluginMode,
        priority: u32,
        hotkey: Option<&str>,
        state: PluginRuntimeState,
        enabled: bool,
    ) -> PluginInfo {
        let meta = PluginMetadata {
            id: id.to_string(),
            name: id.to_string(),
            version: "1.0.0".to_string(),
            description: String::new(),
            author: "test".to_string(),
            kind,
            mode,
            hotkey: hotkey.map(str::to_string),
            trigger_keywords: Vec::new(),
            trigger_description: None,
            supported_os: vec!["windows".to_string()],
            priority,
            icon: None,
            match_rules: Vec::new(),
        };
        PluginInfo::from_metadata(&meta, state, vec![id.to_string()], enabled)
    }

    #[test]
    fn panel_hotkey_arbitration_is_deterministic_across_order_and_conflicts() {
        // 大小写、修饰键别名与重排应规范化为同一格式
        assert_eq!(
            canonicalize_window_hotkey("Ctrl+E").as_deref(),
            Some("ctrl+e")
        );
        assert_eq!(
            canonicalize_window_hotkey("Shift+Ctrl+E").as_deref(),
            Some("ctrl+shift+e")
        );
        assert_eq!(
            canonicalize_window_hotkey("control+SHIFT+e").as_deref(),
            Some("ctrl+shift+e")
        );
        assert_eq!(
            canonicalize_window_hotkey("Alt+Control+Shift+f4").as_deref(),
            Some("ctrl+alt+shift+f4")
        );
        assert_eq!(canonicalize_window_hotkey("F4").as_deref(), Some("f4"));
        assert_eq!(canonicalize_window_hotkey("e"), None);
        assert_eq!(canonicalize_window_hotkey("Ctrl+A"), None);
        assert_eq!(canonicalize_window_hotkey(""), None);

        // 1. 内置与第三方 Panel 同报热键（含大小写/修饰键重排，且第三方 priority 更小并排在前面）→ 内置胜出
        let builtin_vs_tp = vec![
            make_plugin(
                "com.example.alpha",
                PluginKind::ThirdParty,
                PluginMode::Panel,
                1,
                Some("Shift+Ctrl+E"),
                PluginRuntimeState::Running,
                true,
            ),
            make_plugin(
                "builtin-panel",
                PluginKind::Builtin,
                PluginMode::Panel,
                100,
                Some("ctrl+shift+e"),
                PluginRuntimeState::Running,
                true,
            ),
        ];
        assert_eq!(
            resolve_window_local_panel_hotkey(&builtin_vs_tp, "Shift+Ctrl+E").as_deref(),
            Some("builtin-panel")
        );
        assert_eq!(
            resolve_window_local_panel_hotkey(&builtin_vs_tp, "ctrl+shift+e").as_deref(),
            Some("builtin-panel")
        );
        assert_eq!(
            resolve_hotkey_conflict_winner(&builtin_vs_tp, &builtin_vs_tp[0])
                .map(|p| p.plugin_id.as_str()),
            Some("builtin-panel")
        );
        assert!(resolve_hotkey_conflict_winner(&builtin_vs_tp, &builtin_vs_tp[1]).is_none());

        // 2. 同类按 (priority ASC, plugin_id ASC) 确定性裁决，与切片顺序无关
        let tp_order_a = vec![
            make_plugin(
                "com.example.z",
                PluginKind::ThirdParty,
                PluginMode::Panel,
                50,
                Some("Ctrl+E"),
                PluginRuntimeState::Running,
                true,
            ),
            make_plugin(
                "com.example.a",
                PluginKind::ThirdParty,
                PluginMode::Panel,
                50,
                Some("control+e"),
                PluginRuntimeState::Running,
                true,
            ),
        ];
        let mut tp_order_b = tp_order_a.clone();
        tp_order_b.reverse();
        assert_eq!(
            resolve_window_local_panel_hotkey(&tp_order_a, "Ctrl+E").as_deref(),
            Some("com.example.a")
        );
        assert_eq!(
            resolve_window_local_panel_hotkey(&tp_order_b, "ctrl+e").as_deref(),
            Some("com.example.a")
        );

        let tp_priority = vec![
            make_plugin(
                "com.example.a",
                PluginKind::ThirdParty,
                PluginMode::Panel,
                80,
                Some("Ctrl+E"),
                PluginRuntimeState::Running,
                true,
            ),
            make_plugin(
                "com.example.z",
                PluginKind::ThirdParty,
                PluginMode::Panel,
                20,
                Some("Ctrl+E"),
                PluginRuntimeState::Running,
                true,
            ),
        ];
        assert_eq!(
            resolve_window_local_panel_hotkey(&tp_priority, "Ctrl+E").as_deref(),
            Some("com.example.z")
        );

        // 3. Inline、disabled、非 Running 第三方插件以及核心编辑键全部排除
        let ignored = vec![
            make_plugin(
                "com.example.inline",
                PluginKind::ThirdParty,
                PluginMode::Inline,
                1,
                Some("Ctrl+E"),
                PluginRuntimeState::Running,
                true,
            ),
            make_plugin(
                "com.example.disabled",
                PluginKind::ThirdParty,
                PluginMode::Panel,
                1,
                Some("Ctrl+E"),
                PluginRuntimeState::Running,
                false,
            ),
            make_plugin(
                "com.example.crashed",
                PluginKind::ThirdParty,
                PluginMode::Panel,
                1,
                Some("Ctrl+E"),
                PluginRuntimeState::Crashed,
                true,
            ),
            make_plugin(
                "builtin-disabled",
                PluginKind::Builtin,
                PluginMode::Panel,
                1,
                Some("Ctrl+E"),
                PluginRuntimeState::Running,
                false,
            ),
        ];
        assert_eq!(resolve_window_local_panel_hotkey(&ignored, "Ctrl+E"), None);
        assert!(resolve_hotkey_conflict_winner(&ignored, &ignored[0]).is_none());

        let core_edit = vec![make_plugin(
            "com.example.hijack",
            PluginKind::ThirdParty,
            PluginMode::Panel,
            1,
            Some("Ctrl+A"),
            PluginRuntimeState::Running,
            true,
        )];
        assert_eq!(
            resolve_window_local_panel_hotkey(&core_edit, "Ctrl+A"),
            None
        );
    }
}
