//! 共享热键归一化与录制裁决辅助模块。
//!
//! 统一供搜索窗（快捷键匹配与面板热键规范化）与设置窗（热键录制）调用，
//! 避免重复维护按键别名、标点名称与 Shift 折叠符号映射表。

use gpui_kit::Keystroke;
use hare_core::plugin_framework::panel_hotkey::canonicalize_window_hotkey;

/// 快捷键录制按键的纯裁决结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum RecordedHotkeyOutcome {
    /// 按下 `Esc` 取消录制。
    Cancel,
    /// 按下 `Backspace` / `Delete` 清空快捷键。
    Clear,
    /// 缺少必需修饰键。
    NeedModifier,
    /// 仅按下修饰键尚未按主键。
    ModifierOnly,
    /// 不支持录制的主键，忽略。
    Ignore,
    /// 录制成功，返回标准快捷键规格串。
    Recorded(String),
}

/// Shift 折叠符号统一映射表：`(折叠符号, 小写规范主键, 录制用 Code/基础键名)`。
const SHIFTED_SYMBOL_ENTRIES: &[(&str, &str, &str)] = &[
    ("!", "1", "1"),
    ("@", "2", "2"),
    ("#", "3", "3"),
    ("$", "4", "4"),
    ("%", "5", "5"),
    ("^", "6", "6"),
    ("&", "7", "7"),
    ("*", "8", "8"),
    ("(", "9", "9"),
    (")", "0", "0"),
    ("_", "minus", "Minus"),
    ("+", "equal", "Equal"),
    ("{", "bracketleft", "BracketLeft"),
    ("}", "bracketright", "BracketRight"),
    ("|", "backslash", "Backslash"),
    (":", "semicolon", "Semicolon"),
    ("\"", "quote", "Quote"),
    ("<", "comma", "Comma"),
    (">", "period", "Period"),
    ("?", "slash", "Slash"),
    ("~", "backquote", "Backquote"),
];

/// 未折叠标点、方向键、控制键与功能键统一映射表：
/// `(小写输入别名, 小写规范主键, 录制用 Code 名称; 取消/清空控制键为 None)`。
const NAMED_KEY_ENTRIES: &[(&str, &str, Option<&str>)] = &[
    ("arrowup", "up", Some("ArrowUp")),
    ("up", "up", Some("ArrowUp")),
    ("arrowdown", "down", Some("ArrowDown")),
    ("down", "down", Some("ArrowDown")),
    ("arrowleft", "left", Some("ArrowLeft")),
    ("left", "left", Some("ArrowLeft")),
    ("arrowright", "right", Some("ArrowRight")),
    ("right", "right", Some("ArrowRight")),
    ("escape", "escape", None),
    ("esc", "escape", None),
    ("backspace", "backspace", None),
    ("del", "delete", None),
    ("delete", "delete", None),
    ("space", "space", Some("Space")),
    ("spacebar", "space", Some("Space")),
    ("tab", "tab", Some("Tab")),
    ("capslock", "capslock", Some("CapsLock")),
    ("return", "enter", Some("Enter")),
    ("enter", "enter", Some("Enter")),
    ("ins", "insert", Some("Insert")),
    ("insert", "insert", Some("Insert")),
    ("home", "home", Some("Home")),
    ("end", "end", Some("End")),
    ("pgup", "pageup", Some("PageUp")),
    ("pageup", "pageup", Some("PageUp")),
    ("pgdn", "pagedown", Some("PageDown")),
    ("pagedown", "pagedown", Some("PageDown")),
    ("-", "minus", Some("Minus")),
    ("minus", "minus", Some("Minus")),
    ("=", "equal", Some("Equal")),
    ("equal", "equal", Some("Equal")),
    ("[", "bracketleft", Some("BracketLeft")),
    ("bracketleft", "bracketleft", Some("BracketLeft")),
    ("]", "bracketright", Some("BracketRight")),
    ("bracketright", "bracketright", Some("BracketRight")),
    ("\\", "backslash", Some("Backslash")),
    ("backslash", "backslash", Some("Backslash")),
    (";", "semicolon", Some("Semicolon")),
    ("semicolon", "semicolon", Some("Semicolon")),
    ("'", "quote", Some("Quote")),
    ("quote", "quote", Some("Quote")),
    (",", "comma", Some("Comma")),
    ("comma", "comma", Some("Comma")),
    (".", "period", Some("Period")),
    ("period", "period", Some("Period")),
    ("/", "slash", Some("Slash")),
    ("slash", "slash", Some("Slash")),
    ("`", "backquote", Some("Backquote")),
    ("backquote", "backquote", Some("Backquote")),
    ("f1", "f1", Some("F1")),
    ("f2", "f2", Some("F2")),
    ("f3", "f3", Some("F3")),
    ("f4", "f4", Some("F4")),
    ("f5", "f5", Some("F5")),
    ("f6", "f6", Some("F6")),
    ("f7", "f7", Some("F7")),
    ("f8", "f8", Some("F8")),
    ("f9", "f9", Some("F9")),
    ("f10", "f10", Some("F10")),
    ("f11", "f11", Some("F11")),
    ("f12", "f12", Some("F12")),
];

/// 归一化按键名，兼容配置里的 `ArrowUp`/`Space`/`Esc`、Shift 符号与标点名称写法。
///
/// 参数：`key` - 按键名或字符。
/// 返回：统一小写规范化按键名，与后端 `panel_hotkey::canonicalize_window_hotkey` 一致。
pub(crate) fn normalize_key(key: &str) -> String {
    if let Some((_, canonical, _)) = SHIFTED_SYMBOL_ENTRIES
        .iter()
        .find(|(shifted, _, _)| *shifted == key)
    {
        return (*canonical).to_string();
    }
    let lower = key.to_lowercase();
    if let Some((_, canonical, _)) = NAMED_KEY_ENTRIES
        .iter()
        .find(|(alias, _, _)| *alias == lower.as_str())
    {
        return (*canonical).to_string();
    }
    if lower.len() == 4 && lower.starts_with("key") && lower.as_bytes()[3].is_ascii_alphabetic() {
        return lower[3..4].to_string();
    }
    if lower.len() == 6 && lower.starts_with("digit") && lower.as_bytes()[5].is_ascii_digit() {
        return lower[5..6].to_string();
    }
    lower
}

/// 把 GPUI 按键名转换为后端可识别的快捷键主键。
///
/// 参数：`key` - `KeyDownEvent.keystroke.key`。
/// 返回：字母转大写、数字保留、未折叠 ASCII 标点与命名键转 keyboard_types `Code` 名称；纯修饰键、取消/清空控制键或未识别键返回 `None`。
pub(crate) fn hotkey_main_key(key: &str) -> Option<String> {
    let lower = key.to_lowercase();
    if lower.len() == 1 {
        let byte = lower.as_bytes()[0];
        if byte.is_ascii_alphabetic() {
            return Some(lower.to_ascii_uppercase());
        }
        if byte.is_ascii_digit() {
            return Some(lower);
        }
    }
    NAMED_KEY_ENTRIES
        .iter()
        .find(|(alias, _, _)| *alias == lower.as_str())
        .and_then(|(_, _, code)| code.map(str::to_string))
}

/// 把已被 Shift 折叠的符号映射回后端可识别的按键名。
///
/// 参数：`key` - GPUI 报告的单字符键名（如 `!`、`:`）。
/// 返回：对应基础键或 `Code` 名称；非 Shift 符号返回 `None`。
pub(crate) fn shifted_symbol_key(key: &str) -> Option<&'static str> {
    SHIFTED_SYMBOL_ENTRIES
        .iter()
        .find(|(shifted, _, _)| *shifted == key)
        .map(|(_, _, code)| *code)
}

/// 将单次按键裁决为快捷键录制状态机的输出，统一处理未折叠标点与 Shift 折叠符号。
///
/// 参数：`keystroke` - GPUI 按键载荷；`require_modifier` - 是否要求至少包含一个修饰键。
/// 返回：录制动作或已规范化的组合键字符串。
pub(crate) fn record_hotkey_keystroke(
    keystroke: &Keystroke,
    require_modifier: bool,
) -> RecordedHotkeyOutcome {
    let key = normalize_key(&keystroke.key);
    if key == "escape" {
        return RecordedHotkeyOutcome::Cancel;
    }
    if key == "backspace" || key == "delete" {
        return RecordedHotkeyOutcome::Clear;
    }
    let mut modifiers = keystroke.modifiers;
    let main_key = hotkey_main_key(&keystroke.key).or_else(|| {
        shifted_symbol_key(&keystroke.key).map(|base| {
            modifiers.shift = true;
            base.to_string()
        })
    });
    let Some(main_key) = main_key else {
        let has_modifier =
            modifiers.control || modifiers.alt || modifiers.shift || modifiers.platform;
        return if has_modifier {
            RecordedHotkeyOutcome::ModifierOnly
        } else {
            RecordedHotkeyOutcome::Ignore
        };
    };
    let has_modifier = modifiers.control || modifiers.alt || modifiers.shift || modifiers.platform;
    if require_modifier && !has_modifier {
        return RecordedHotkeyOutcome::NeedModifier;
    }
    let mut parts = Vec::new();
    if modifiers.control {
        parts.push("Ctrl");
    }
    if modifiers.alt {
        parts.push("Alt");
    }
    if modifiers.shift {
        parts.push("Shift");
    }
    if modifiers.platform {
        parts.push("Meta");
    }
    parts.push(&main_key);
    RecordedHotkeyOutcome::Recorded(parts.join("+"))
}

/// 将 GPUI 按键事件转换为后端 `panel_hotkey` 可裁决的规范化热键串。
///
/// 参数：`keystroke` - GPUI 按键载荷。
/// 返回：可参与窗口内面板热键匹配的规范串；无效主键、未带修饰键非功能键或核心编辑键返回 `None`。
pub(crate) fn keystroke_to_canonical_hotkey(keystroke: &Keystroke) -> Option<String> {
    let mods = keystroke.modifiers;
    #[cfg(target_os = "macos")]
    if mods.control {
        return None;
    }
    let raw_key = if !keystroke.key.trim().is_empty() {
        keystroke.key.as_str()
    } else {
        keystroke.key_char.as_deref()?
    };
    let main = normalize_key(raw_key.trim());
    if main.is_empty() {
        return None;
    }
    let mut parts = Vec::with_capacity(5);
    if mods.control {
        parts.push("ctrl");
    }
    if mods.alt {
        parts.push("alt");
    }
    if mods.shift {
        parts.push("shift");
    }
    if mods.platform {
        parts.push("meta");
    }
    parts.push(&main);
    canonicalize_window_hotkey(&parts.join("+"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui_kit::Modifiers;

    #[test]
    fn shared_hotkey_normalization_matches_backend_canonical_format() {
        let ctrl = Modifiers {
            control: true,
            ..Default::default()
        };
        let alt = Modifiers {
            alt: true,
            ..Default::default()
        };
        let ctrl_shift = Modifiers {
            control: true,
            shift: true,
            ..Default::default()
        };

        // 字母键：大小写及录制产物均与后端 canonicalize_window_hotkey 一致
        let ctrl_e = Keystroke {
            modifiers: ctrl,
            key: "e".to_string(),
            key_char: None,
        };
        assert_eq!(
            keystroke_to_canonical_hotkey(&ctrl_e),
            canonicalize_window_hotkey("Ctrl+E")
        );
        assert_eq!(
            keystroke_to_canonical_hotkey(&ctrl_e).as_deref(),
            Some("ctrl+e")
        );
        assert_eq!(
            record_hotkey_keystroke(&ctrl_e, true),
            RecordedHotkeyOutcome::Recorded("Ctrl+E".to_string())
        );

        // 功能键 F1–F12：单键规范化及录制输出均与后端一致
        for n in 1..=12 {
            let key_upper = format!("F{n}");
            let ks = Keystroke {
                modifiers: Modifiers::none(),
                key: key_upper.clone(),
                key_char: None,
            };
            assert_eq!(
                keystroke_to_canonical_hotkey(&ks),
                canonicalize_window_hotkey(&key_upper),
                "F{n} 规范化应与后端一致"
            );
            assert_eq!(
                record_hotkey_keystroke(&ks, false),
                RecordedHotkeyOutcome::Recorded(key_upper.clone())
            );
            assert_eq!(
                canonicalize_window_hotkey(&key_upper).as_deref(),
                Some(format!("f{n}").as_str())
            );
        }

        // 方向键：Up/ArrowUp 等价归一
        for (gpui_key, recorded_name, backend_spec) in [
            ("ArrowUp", "ArrowUp", "Ctrl+ArrowUp"),
            ("up", "ArrowUp", "Ctrl+Up"),
            ("ArrowDown", "ArrowDown", "Ctrl+ArrowDown"),
            ("down", "ArrowDown", "Ctrl+Down"),
            ("ArrowLeft", "ArrowLeft", "Ctrl+ArrowLeft"),
            ("left", "ArrowLeft", "Ctrl+Left"),
            ("ArrowRight", "ArrowRight", "Ctrl+ArrowRight"),
            ("right", "ArrowRight", "Ctrl+Right"),
        ] {
            let ks = Keystroke {
                modifiers: ctrl,
                key: gpui_key.to_string(),
                key_char: None,
            };
            assert_eq!(
                keystroke_to_canonical_hotkey(&ks),
                canonicalize_window_hotkey(backend_spec),
                "方向键 {gpui_key} 应与后端一致"
            );
            assert_eq!(
                record_hotkey_keystroke(&ks, true),
                RecordedHotkeyOutcome::Recorded(format!("Ctrl+{recorded_name}"))
            );
        }

        // 空格 / 回车 / 退格
        let alt_space = Keystroke {
            modifiers: alt,
            key: "Space".to_string(),
            key_char: Some(" ".to_string()),
        };
        assert_eq!(
            keystroke_to_canonical_hotkey(&alt_space),
            canonicalize_window_hotkey("Alt+Space")
        );
        assert_eq!(
            record_hotkey_keystroke(&alt_space, true),
            RecordedHotkeyOutcome::Recorded("Alt+Space".to_string())
        );

        let ctrl_enter = Keystroke {
            modifiers: ctrl,
            key: "Return".to_string(),
            key_char: None,
        };
        assert_eq!(
            keystroke_to_canonical_hotkey(&ctrl_enter),
            canonicalize_window_hotkey("Ctrl+Enter")
        );
        assert_eq!(
            record_hotkey_keystroke(&ctrl_enter, true),
            RecordedHotkeyOutcome::Recorded("Ctrl+Enter".to_string())
        );

        // 退格键：Alt+Backspace 与后端对齐；Ctrl+Backspace 属核心编辑键双方均拦截；录制器中 Backspace 清空
        let alt_backspace = Keystroke {
            modifiers: alt,
            key: "Backspace".to_string(),
            key_char: None,
        };
        assert_eq!(
            keystroke_to_canonical_hotkey(&alt_backspace),
            canonicalize_window_hotkey("Alt+Backspace")
        );
        let ctrl_backspace = Keystroke {
            modifiers: ctrl,
            key: "Backspace".to_string(),
            key_char: None,
        };
        assert_eq!(
            keystroke_to_canonical_hotkey(&ctrl_backspace),
            canonicalize_window_hotkey("Ctrl+Backspace")
        );
        assert_eq!(keystroke_to_canonical_hotkey(&ctrl_backspace), None);
        assert_eq!(
            record_hotkey_keystroke(&alt_backspace, true),
            RecordedHotkeyOutcome::Clear
        );

        // Shift+数字 / 符号还原：与后端 canonicalize_window_hotkey 完全一致
        for (shifted, recorded_base, canonical_spec) in [
            ("!", "1", "Ctrl+Shift+1"),
            ("@", "2", "Ctrl+Shift+2"),
            ("#", "3", "Ctrl+Shift+3"),
            ("$", "4", "Ctrl+Shift+4"),
            ("%", "5", "Ctrl+Shift+5"),
            ("^", "6", "Ctrl+Shift+6"),
            ("&", "7", "Ctrl+Shift+7"),
            ("*", "8", "Ctrl+Shift+8"),
            ("(", "9", "Ctrl+Shift+9"),
            (")", "0", "Ctrl+Shift+0"),
            ("_", "Minus", "Ctrl+Shift+Minus"),
            ("+", "Equal", "Ctrl+Shift+Equal"),
            ("{", "BracketLeft", "Ctrl+Shift+BracketLeft"),
            ("}", "BracketRight", "Ctrl+Shift+BracketRight"),
            ("|", "Backslash", "Ctrl+Shift+Backslash"),
            (":", "Semicolon", "Ctrl+Shift+Semicolon"),
            ("\"", "Quote", "Ctrl+Shift+Quote"),
            ("<", "Comma", "Ctrl+Shift+Comma"),
            (">", "Period", "Ctrl+Shift+Period"),
            ("?", "Slash", "Ctrl+Shift+Slash"),
            ("~", "Backquote", "Ctrl+Shift+Backquote"),
        ] {
            let ks_with_shift = Keystroke {
                modifiers: ctrl_shift,
                key: shifted.to_string(),
                key_char: Some(shifted.to_string()),
            };
            assert_eq!(
                keystroke_to_canonical_hotkey(&ks_with_shift),
                canonicalize_window_hotkey(canonical_spec),
                "shifted {shifted:?} 规范化应与 {canonical_spec} 一致"
            );
            assert_eq!(
                record_hotkey_keystroke(&ks_with_shift, true),
                RecordedHotkeyOutcome::Recorded(format!("Ctrl+Shift+{recorded_base}"))
            );

            // 平台已将 Shift 折叠进字符而未置位 modifiers.shift 时，录制器仍应还原 Shift
            let ks_folded = Keystroke {
                modifiers: ctrl,
                key: shifted.to_string(),
                key_char: Some(shifted.to_string()),
            };
            if let RecordedHotkeyOutcome::Recorded(spec) = record_hotkey_keystroke(&ks_folded, true)
            {
                assert_eq!(spec, format!("Ctrl+Shift+{recorded_base}"));
                assert_eq!(
                    canonicalize_window_hotkey(&spec),
                    canonicalize_window_hotkey(canonical_spec)
                );
            } else {
                panic!("folded {shifted:?} 应成功还原为 Shift 组合键");
            }
        }
    }
}
