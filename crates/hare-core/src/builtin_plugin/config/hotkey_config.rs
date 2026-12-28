use crate::core::config::hotkey_settings::{
    DEFAULT_ACTIVATE_WINDOW_KEY, DEFAULT_COPY_PATH_KEY, DEFAULT_MOVE_DOWN_KEY, DEFAULT_MOVE_UP_KEY,
    DEFAULT_OPEN_FOLDER_KEY, DEFAULT_OPEN_SEARCH_BAR, DEFAULT_RUN_AS_ADMIN_KEY, HOTKEY_CONFIG_ID,
    HotkeySettings, parse_hotkey_string, settings_to_hotkey_config,
};
use crate::core::config::setting_builders::SchemaBuilder;
use crate::sdk::HostApi;
use async_trait::async_trait;
use hare_plugin_api::config::{
    ComponentCore, ComponentType, ConfigError, Configurable, SettingDefinition,
};
use parking_lot::RwLock;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use tracing::{info, warn};

const MOD_CTRL: u8 = 1 << 0;
const MOD_ALT: u8 = 1 << 1;
const MOD_SHIFT: u8 = 1 << 2;
const MOD_META: u8 = 1 << 3;

/// 快捷键配置组件。
///
/// 管理操作系统全局快捷键（`open_search_bar`、`double_click_ctrl`）以及搜索窗局部导航与动作快捷键。
/// 全局热键配置真正变化或尚未开始监听时异步应用到 `HostApi`。
pub struct HotkeyConfigComponent {
    /// 组件身份核心
    core: ComponentCore,
    /// HostApi 引用，用于应用快捷键配置
    host_api: Arc<HostApi>,
    /// 当前配置状态（仅在 `apply_settings` 写入）
    settings: RwLock<HotkeySettings>,
    /// 最近一次已应用的全局热键快照 `(open_search_bar, double_click_ctrl)`；
    /// 用于避免仅修改搜索窗局部快捷键时触发操作系统全局热键反注册/重注册抖动，`None` 表示尚未应用。
    applied_global: Arc<RwLock<Option<(String, bool)>>>,
    /// 全局热键副作用应用单调递增序号：仅最新序号任务真正执行系统热键注册，跳过已过期任务。
    apply_seq: Arc<AtomicU64>,
    /// 串行化异步全局热键配置应用的互斥锁，防止并发配置变更乱序覆盖系统热键。
    apply_lock: Arc<tokio::sync::Mutex<()>>,
}

impl HotkeyConfigComponent {
    /// 创建 HotkeyConfigComponent。
    /// 参数：host_api - HostApi 实例，用于应用快捷键配置。
    pub fn new(host_api: Arc<HostApi>) -> Self {
        Self {
            core: ComponentCore::new(
                HOTKEY_CONFIG_ID.to_string(),
                t_key!("hotkey-config", "name").to_string(),
                t_key!("hotkey-config", "description").to_string(),
                ComponentType::Core,
                40,
            ),
            host_api,
            settings: RwLock::new(HotkeySettings::default()),
            applied_global: Arc::new(RwLock::new(None)),
            apply_seq: Arc::new(AtomicU64::new(0)),
            apply_lock: Arc::new(tokio::sync::Mutex::new(())),
        }
    }
}

/// 归一化小写主键名，消除跨平台与录制器写法差异（如 `return`/`enter`、`esc`/`escape`、`up`/`arrowup`、标点符号与 Shift 折叠字符）。
/// 参数：lower - 已转为 ASCII 小写的主键名。
/// 返回：规范化后的小写主键名。
fn normalize_canonical_main_key(lower: &str) -> String {
    match lower {
        "return" | "enter" => "enter".to_string(),
        "esc" | "escape" => "escape".to_string(),
        "up" | "arrowup" => "arrowup".to_string(),
        "down" | "arrowdown" => "arrowdown".to_string(),
        "left" | "arrowleft" => "arrowleft".to_string(),
        "right" | "arrowright" => "arrowright".to_string(),
        "space" | "spacebar" => "space".to_string(),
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
        _ => lower.to_string(),
    }
}

/// 将快捷键规格字符串规范化为 `(修饰键位掩码, 小写主键)`，用于格式验证与重复检测。
/// 参数：spec - 快捷键组合串（如 `"Shift+Ctrl+C"`）。
/// 返回：解析成功返回 `Some((mods, main_key))`；空串、含空片段、未知/重复修饰键或非法主键返回 `None`。
fn canonical_hotkey(spec: &str) -> Option<(u8, String)> {
    let trimmed = spec.trim();
    if trimmed.is_empty() {
        return None;
    }
    let parts: Vec<&str> = trimmed.split('+').map(str::trim).collect();
    if parts.is_empty() || parts.iter().any(|part| part.is_empty()) {
        return None;
    }

    let (mods_slice, main_slice) = parts.split_at(parts.len() - 1);
    let raw_main = main_slice[0];
    if raw_main.chars().any(char::is_whitespace) {
        return None;
    }

    let mut mods: u8 = 0;
    for part in mods_slice {
        let bit = match part.to_ascii_lowercase().as_str() {
            "ctrl" | "control" => MOD_CTRL,
            "alt" => MOD_ALT,
            "shift" => MOD_SHIFT,
            "meta" | "win" | "super" | "cmd" => MOD_META,
            _ => return None,
        };
        if mods & bit != 0 {
            return None;
        }
        mods |= bit;
    }

    let lower_main = raw_main.to_ascii_lowercase();
    if matches!(
        lower_main.as_str(),
        "ctrl" | "control" | "alt" | "shift" | "meta" | "win" | "super" | "cmd"
    ) {
        return None;
    }

    Some((mods, normalize_canonical_main_key(&lower_main)))
}

/// 校验单个搜索窗局部快捷键字段（允许空串禁用；非空须包含修饰键且避开保留按键）。
/// 参数：field - 字段名；value - 快捷键字符串；is_nav - 是否为上下导航键（额外禁止 `Enter`）。
/// 返回：空串返回 `Ok(None)`，合法组合返回规范化结果 `Ok(Some((mods, main)))`，非法返回 `ValidationFailed`。
fn validate_single_local_hotkey(
    field: &str,
    value: &str,
    is_nav: bool,
) -> Result<Option<(u8, String)>, ConfigError> {
    if value.is_empty() {
        return Ok(None);
    }
    let (mods, main) = canonical_hotkey(value).ok_or_else(|| {
        ConfigError::ValidationFailed(format!("{field} 快捷键格式无效: '{value}'"))
    })?;
    if mods == 0 {
        return Err(ConfigError::ValidationFailed(format!(
            "{field} 必须包含至少一个修饰键（Ctrl/Alt/Shift/Meta）"
        )));
    }
    let reserved_main = matches!(
        main.as_str(),
        "escape"
            | "tab"
            | "space"
            | "backspace"
            | "arrowup"
            | "arrowdown"
            | "arrowleft"
            | "arrowright"
            | "home"
            | "end"
    ) || (is_nav && main == "enter");
    if reserved_main {
        return Err(ConfigError::ValidationFailed(format!(
            "{field} 不能绑定内置保留按键 '{value}'"
        )));
    }
    let only_primary_mod =
        (mods & (MOD_CTRL | MOD_META) != 0) && (mods & (MOD_SHIFT | MOD_ALT) == 0);
    if only_primary_mod
        && (main == "comma"
            || matches!(
                main.as_str(),
                "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9"
            ))
    {
        return Err(ConfigError::ValidationFailed(format!(
            "{field} 与搜索窗内置保留快捷键 '{value}' 冲突"
        )));
    }
    Ok(Some((mods, main)))
}

/// 校验搜索窗 6 项局部快捷键的合法性、相互唯一性及与 `open_search_bar` 的冲突边界。
///
/// 对补齐默认值后的 6 项局部快捷键执行单项合法性与两两非空规范化判重；
/// 仅对 JSON 中显式出现的局部键检查与非空 `open_search_bar` 的撞键，
/// 避免缺少 6 个新键的存量配置因默认撞键在启动加载期被静默重置全局热键。
/// 参数：settings - 待校验的 `hotkey-config` JSON 值。
/// 返回：全部校验通过返回 `Ok(())`，否则返回 `ConfigError::ValidationFailed`。
pub(crate) fn validate_local_hotkeys(settings: &serde_json::Value) -> Result<(), ConfigError> {
    let Some(obj) = settings.as_object() else {
        return Err(ConfigError::ValidationFailed(
            "快捷键配置根节点必须是 JSON 对象".to_string(),
        ));
    };
    let parsed: HotkeySettings = serde_json::from_value(settings.clone())
        .map_err(|e| ConfigError::ValidationFailed(format!("快捷键配置字段格式无效: {e}")))?;

    let local_entries: [(&str, &str, bool); 6] = [
        ("move_up_key", &parsed.move_up_key, true),
        ("move_down_key", &parsed.move_down_key, true),
        ("open_folder_key", &parsed.open_folder_key, false),
        ("activate_window_key", &parsed.activate_window_key, false),
        ("run_as_admin_key", &parsed.run_as_admin_key, false),
        ("copy_path_key", &parsed.copy_path_key, false),
    ];

    let global_canonical = if parsed.open_search_bar.trim().is_empty() {
        None
    } else {
        canonical_hotkey(&parsed.open_search_bar)
    };

    let mut seen: Vec<(&str, (u8, String))> = Vec::with_capacity(local_entries.len());
    for (field, value, is_nav) in local_entries {
        let Some(canonical) = validate_single_local_hotkey(field, value, is_nav)? else {
            continue;
        };
        if let Some((prev_field, _)) = seen.iter().find(|(_, prev)| *prev == canonical) {
            return Err(ConfigError::ValidationFailed(format!(
                "快捷键 '{}' 同时绑定了 '{}' 与 '{}'，请设置不同组合",
                value, prev_field, field
            )));
        }
        if obj.contains_key(field) && global_canonical.as_ref() == Some(&canonical) {
            return Err(ConfigError::ValidationFailed(format!(
                "'{}' 的快捷键 '{}' 与打开搜索栏全局快捷键冲突",
                field, value
            )));
        }
        seen.push((field, canonical));
    }

    Ok(())
}

#[async_trait]
impl Configurable for HotkeyConfigComponent {
    fn core(&self) -> &ComponentCore {
        &self.core
    }

    fn setting_schema(&self) -> Vec<SettingDefinition> {
        vec![
            SchemaBuilder::hotkey(
                "open_search_bar",
                t_key!("hotkey-config", "fields.open_search_bar.label"),
                t_key!("hotkey-config", "fields.open_search_bar.desc"),
            )
            .note(t_key!("hotkey-config", "fields.open_search_bar.note"))
            .group(t_key!("hotkey-config", "groups.globalHotkeys"))
            .order(0)
            .require_modifier()
            .default(DEFAULT_OPEN_SEARCH_BAR)
            .build(),
            SchemaBuilder::boolean(
                "double_click_ctrl",
                t_key!("hotkey-config", "fields.double_click_ctrl.label"),
                t_key!("hotkey-config", "fields.double_click_ctrl.desc"),
            )
            .note(t_key!("hotkey-config", "fields.double_click_ctrl.note"))
            .group(t_key!("hotkey-config", "groups.globalHotkeys"))
            .order(2)
            .default(false)
            .build(),
            SchemaBuilder::hotkey(
                "move_up_key",
                t_key!("hotkey-config", "fields.move_up_key.label"),
                t_key!("hotkey-config", "fields.move_up_key.desc"),
            )
            .group(t_key!("hotkey-config", "groups.navigationHotkeys"))
            .order(10)
            .require_modifier()
            .default(DEFAULT_MOVE_UP_KEY)
            .build(),
            SchemaBuilder::hotkey(
                "move_down_key",
                t_key!("hotkey-config", "fields.move_down_key.label"),
                t_key!("hotkey-config", "fields.move_down_key.desc"),
            )
            .group(t_key!("hotkey-config", "groups.navigationHotkeys"))
            .order(11)
            .require_modifier()
            .default(DEFAULT_MOVE_DOWN_KEY)
            .build(),
            SchemaBuilder::hotkey(
                "open_folder_key",
                t_key!("hotkey-config", "fields.open_folder_key.label"),
                t_key!("hotkey-config", "fields.open_folder_key.desc"),
            )
            .note(t_key!("hotkey-config", "fields.open_folder_key.note"))
            .group(t_key!("hotkey-config", "groups.actionHotkeys"))
            .order(20)
            .require_modifier()
            .default(DEFAULT_OPEN_FOLDER_KEY)
            .build(),
            SchemaBuilder::hotkey(
                "activate_window_key",
                t_key!("hotkey-config", "fields.activate_window_key.label"),
                t_key!("hotkey-config", "fields.activate_window_key.desc"),
            )
            .note(t_key!("hotkey-config", "fields.activate_window_key.note"))
            .group(t_key!("hotkey-config", "groups.actionHotkeys"))
            .order(21)
            .require_modifier()
            .default(DEFAULT_ACTIVATE_WINDOW_KEY)
            .build(),
            SchemaBuilder::hotkey(
                "run_as_admin_key",
                t_key!("hotkey-config", "fields.run_as_admin_key.label"),
                t_key!("hotkey-config", "fields.run_as_admin_key.desc"),
            )
            .note(t_key!("hotkey-config", "fields.run_as_admin_key.note"))
            .group(t_key!("hotkey-config", "groups.actionHotkeys"))
            .order(22)
            .require_modifier()
            .default(DEFAULT_RUN_AS_ADMIN_KEY)
            .build(),
            SchemaBuilder::hotkey(
                "copy_path_key",
                t_key!("hotkey-config", "fields.copy_path_key.label"),
                t_key!("hotkey-config", "fields.copy_path_key.desc"),
            )
            .note(t_key!("hotkey-config", "fields.copy_path_key.note"))
            .group(t_key!("hotkey-config", "groups.actionHotkeys"))
            .order(23)
            .require_modifier()
            .default(DEFAULT_COPY_PATH_KEY)
            .build(),
        ]
    }

    fn get_settings(&self) -> serde_json::Value {
        serde_json::to_value(self.settings.read().clone()).unwrap_or_default()
    }

    async fn apply_settings(&self, settings: serde_json::Value) -> Result<(), ConfigError> {
        let parsed: HotkeySettings = serde_json::from_value(settings).unwrap_or_else(|e| {
            warn!(
                "failed to parse settings for {}, using defaults: {e}",
                self.component_id()
            );
            Default::default()
        });
        *self.settings.write() = parsed;
        Ok(())
    }

    async fn validate_settings(&self, settings: &serde_json::Value) -> Result<(), ConfigError> {
        validate_local_hotkeys(settings)?;

        let Some(hotkey_str) = settings.get("open_search_bar").and_then(|v| v.as_str()) else {
            return Ok(());
        };
        if hotkey_str.is_empty() {
            return Ok(());
        }
        let hotkey = parse_hotkey_string(hotkey_str).ok_or_else(|| {
            ConfigError::ValidationFailed(format!("快捷键格式无效: '{}'", hotkey_str))
        })?;
        self.host_api
            .validate_hotkey(&hotkey)
            .await
            .map_err(|e| ConfigError::ValidationFailed(format!("快捷键不可用: {e}")))
    }

    fn on_settings_changed(&self) {
        let settings = self.settings.read().clone();
        let global_snapshot = (settings.open_search_bar.clone(), settings.double_click_ctrl);
        let needs_apply = {
            let applied = self.applied_global.read();
            applied.as_ref() != Some(&global_snapshot) || !self.host_api.is_hotkey_listening()
        };
        if !needs_apply {
            return;
        }

        let seq = self.apply_seq.fetch_add(1, Ordering::AcqRel) + 1;
        let hotkey_config = settings_to_hotkey_config(&settings);
        let double_ctrl = hotkey_config.double_ctrl_enabled;

        info!(
            "快捷键配置变更，应用新配置: {} 个快捷键, 双击Ctrl={}",
            hotkey_config.hotkeys.len(),
            double_ctrl
        );

        // 串行化异步应用快捷键配置到 HostApi，并跳过已被更新序号取代的过期任务
        let host_api = self.host_api.clone();
        let applied_global = Arc::clone(&self.applied_global);
        let apply_seq = Arc::clone(&self.apply_seq);
        let apply_lock = Arc::clone(&self.apply_lock);
        crate::runtime::spawn(async move {
            let _guard = apply_lock.lock().await;
            if apply_seq.load(Ordering::Acquire) != seq {
                return;
            }
            if applied_global.read().as_ref() == Some(&global_snapshot)
                && host_api.is_hotkey_listening()
            {
                return;
            }

            if let Err(e) = host_api.apply_hotkey_config(&hotkey_config).await {
                warn!("应用快捷键配置失败: {}", e);
                let mut guard = applied_global.write();
                if guard.as_ref() == Some(&global_snapshot) {
                    *guard = None;
                }
            } else {
                *applied_global.write() = Some(global_snapshot);
                info!("快捷键配置已成功应用");

                // 首次应用时启动监听
                if !host_api.is_hotkey_listening()
                    && let Err(e) = host_api.init_hotkey_listening().await
                {
                    warn!("启动快捷键监听失败: {}", e);
                }
            }
        });
    }

    fn default_enabled(&self) -> bool {
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::config::hotkey_settings::{ActionHotkeys, settings_to_action_hotkeys};
    use hare_plugin_api::services::hotkey::types::Hotkey;

    #[test]
    fn local_hotkey_validation_matrix_and_canonical_dedup() {
        // 合法默认集 & 空串禁用放行
        assert!(
            validate_local_hotkeys(&serde_json::json!({
                "open_search_bar": "Alt+Space",
                "move_up_key": "Ctrl+K",
                "move_down_key": "",
                "open_folder_key": "Ctrl+Enter",
                "activate_window_key": "Shift+Enter",
                "run_as_admin_key": "Alt+Enter",
                "copy_path_key": "Ctrl+Shift+1"
            }))
            .is_ok()
        );

        // 无修饰单键拒绝
        assert!(validate_local_hotkeys(&serde_json::json!({"open_folder_key": "F"})).is_err());
        // move_up_key 禁止 Enter；动作键允许 Modifier+Enter
        assert!(validate_local_hotkeys(&serde_json::json!({"move_up_key": "Ctrl+Enter"})).is_err());
        // 禁止保留键（Escape / Tab / Ctrl+, / 纯 Ctrl+1）
        for bad in ["Ctrl+Escape", "Ctrl+Tab", "Ctrl+,", "Ctrl+1", "Meta+9"] {
            assert!(
                validate_local_hotkeys(&serde_json::json!({"copy_path_key": bad})).is_err(),
                "{bad}"
            );
        }
        // 修饰键乱序 + 大小写判重（Shift+Ctrl+c == Ctrl+Shift+C）
        assert!(
            validate_local_hotkeys(&serde_json::json!({
                "open_folder_key": "shift+ctrl+c",
                "copy_path_key": "Ctrl+Shift+C"
            }))
            .is_err()
        );
        // 显式传入的局部键与 open_search_bar 撞键拒绝
        assert!(
            validate_local_hotkeys(&serde_json::json!({
                "open_search_bar": "Alt+Space",
                "copy_path_key": "alt+space"
            }))
            .is_err()
        );

        // 其余保留键与别名全覆盖
        for bad in [
            "Ctrl+Space",
            "Alt+Spacebar",
            "Ctrl+Backspace",
            "Ctrl+Up",
            "Ctrl+ArrowUp",
            "Ctrl+ArrowDown",
            "Ctrl+ArrowLeft",
            "Ctrl+ArrowRight",
            "Ctrl+Home",
            "Ctrl+End",
            "Meta+,",
            "Ctrl+Comma",
            "Ctrl+Esc",
            "Ctrl+2",
            "Meta+5",
        ] {
            assert!(
                validate_local_hotkeys(&serde_json::json!({"copy_path_key": bad})).is_err(),
                "{bad} must be rejected"
            );
        }
        assert!(
            validate_local_hotkeys(&serde_json::json!({"move_down_key": "Alt+Return"})).is_err()
        );
        assert!(
            validate_local_hotkeys(&serde_json::json!({"copy_path_key": "Ctrl+Alt+1"})).is_ok()
        );
        assert!(validate_local_hotkeys(&serde_json::json!({"open_folder_key": "Ctrl+"})).is_err());
        assert!(validate_local_hotkeys(&serde_json::json!({"open_folder_key": 123})).is_err());

        // 标点与 Shift 折叠符号的跨写法规范化、保留拦截及判重
        assert!(
            validate_local_hotkeys(&serde_json::json!({
                "open_folder_key": "Ctrl+Alt+Comma",
                "activate_window_key": "Ctrl+Shift+Slash",
                "copy_path_key": "Ctrl+Shift+1"
            }))
            .is_ok()
        );
        // Ctrl+Comma / Ctrl+, / Meta+Comma 与 Ctrl+1 / Ctrl+! 均属保留键，必须拦截
        for reserved in ["Ctrl+Comma", "Ctrl+,", "Meta+Comma", "Ctrl+1", "Ctrl+!"] {
            assert!(
                validate_local_hotkeys(&serde_json::json!({"copy_path_key": reserved})).is_err(),
                "{reserved} must be rejected"
            );
        }
        // 等价标点与 Shift 字符判重
        for (a, b) in [
            ("Ctrl+Alt+,", "Ctrl+Alt+Comma"),
            ("Ctrl+Shift+/", "Ctrl+Shift+Slash"),
            ("Ctrl+Shift+?", "Ctrl+Shift+Slash"),
            ("Ctrl+Shift+1", "Ctrl+Shift+!"),
            ("Ctrl+Alt+-", "Ctrl+Alt+Minus"),
            ("Ctrl+Alt+=", "Ctrl+Alt+Equal"),
            ("Ctrl+Alt+.", "Ctrl+Alt+Period"),
            ("Ctrl+Alt+;", "Ctrl+Alt+Semicolon"),
            ("Ctrl+Alt+'", "Ctrl+Alt+Quote"),
            ("Ctrl+Alt+[", "Ctrl+Alt+BracketLeft"),
            ("Ctrl+Alt+]", "Ctrl+Alt+BracketRight"),
            ("Ctrl+Alt+\\", "Ctrl+Alt+Backslash"),
            ("Ctrl+Alt+`", "Ctrl+Alt+Backquote"),
        ] {
            assert!(
                validate_local_hotkeys(&serde_json::json!({
                    "open_folder_key": a,
                    "copy_path_key": b
                }))
                .is_err(),
                "{a} and {b} must collide"
            );
        }

        // settings_to_hotkey_config 仅包含全局热键，不把局部快捷键注册为系统热键
        let cfg = settings_to_hotkey_config(&HotkeySettings::default());
        assert_eq!(cfg.hotkeys.len(), 1);
    }

    #[test]
    fn legacy_hotkey_json_with_colliding_global_key_loads_without_wiping_open_search_bar() {
        // 旧版 hare_config.json 不含 6 个新键，且原 open_search_bar 恰好等于默认 move_up_key ("Ctrl+K")
        let legacy = serde_json::json!({
            "open_search_bar": "Ctrl+K",
            "double_click_ctrl": true
        });
        assert!(validate_local_hotkeys(&legacy).is_ok());
        let parsed: HotkeySettings = serde_json::from_value(legacy).unwrap();
        assert_eq!(parsed.open_search_bar, "Ctrl+K");
        assert_eq!(parsed.move_up_key, DEFAULT_MOVE_UP_KEY);
        assert_eq!(parsed.move_down_key, DEFAULT_MOVE_DOWN_KEY);
        assert_eq!(parsed.open_folder_key, DEFAULT_OPEN_FOLDER_KEY);
        assert_eq!(parsed.activate_window_key, DEFAULT_ACTIVATE_WINDOW_KEY);
        assert_eq!(parsed.run_as_admin_key, DEFAULT_RUN_AS_ADMIN_KEY);
        assert_eq!(parsed.copy_path_key, DEFAULT_COPY_PATH_KEY);

        let action_hotkeys = settings_to_action_hotkeys(&parsed);
        assert_eq!(action_hotkeys, ActionHotkeys::default());
    }

    /// 构造测试用 `HostApi` 实例（基于传入桩平台服务集合）。
    fn build_test_host_api(platform: hare_plugin_api::platform::PlatformServices) -> Arc<HostApi> {
        Arc::new(
            HostApi::builder("mock_icons".to_string())
                .platform(platform)
                .parameter_resolver(Arc::new(hare_plugin_api::mock::StubParameterResolver))
                .timer_manager(Arc::new(
                    hare_plugin_api::services::timer::TokioTimerManager::new(),
                ))
                .storage_service(Arc::new(hare_plugin_api::mock::StubStorageService))
                .app_resource(Arc::new(
                    hare_plugin_api::services::resource::AppResourceService::new(
                        "mock_icons".to_string(),
                    ),
                ))
                .model_service(Arc::new(hare_plugin_api::mock::StubModelService))
                .notify_callback(|_, _| {})
                .hide_window_callback(|| {})
                .show_window_callback(|| {})
                .is_window_visible_callback(|| false)
                .set_window_position_callback(|_, _| {})
                .build()
                .expect("build HostApi"),
        )
    }

    #[test]
    fn hotkey_config_schema_groups_orders_and_defaults() {
        let mut platform = hare_plugin_api::mock::helpers::mock_platform_services();
        platform.theme_provider = Arc::new(hare_plugin_api::mock::StubThemeProvider);
        let comp = HotkeyConfigComponent::new(build_test_host_api(platform));
        let defs = comp.setting_schema();
        assert_eq!(defs.len(), 8);

        let actual: Vec<(&str, &str, u32)> = defs
            .iter()
            .map(|d| {
                (
                    d.key.as_str(),
                    d.ui.group.as_deref().unwrap_or(""),
                    d.ui.order,
                )
            })
            .collect();
        assert_eq!(
            actual,
            vec![
                (
                    "open_search_bar",
                    t_key!("hotkey-config", "groups.globalHotkeys"),
                    0
                ),
                (
                    "double_click_ctrl",
                    t_key!("hotkey-config", "groups.globalHotkeys"),
                    2
                ),
                (
                    "move_up_key",
                    t_key!("hotkey-config", "groups.navigationHotkeys"),
                    10
                ),
                (
                    "move_down_key",
                    t_key!("hotkey-config", "groups.navigationHotkeys"),
                    11
                ),
                (
                    "open_folder_key",
                    t_key!("hotkey-config", "groups.actionHotkeys"),
                    20
                ),
                (
                    "activate_window_key",
                    t_key!("hotkey-config", "groups.actionHotkeys"),
                    21
                ),
                (
                    "run_as_admin_key",
                    t_key!("hotkey-config", "groups.actionHotkeys"),
                    22
                ),
                (
                    "copy_path_key",
                    t_key!("hotkey-config", "groups.actionHotkeys"),
                    23
                ),
            ]
        );
        for def in defs.iter().filter(|d| d.key != "double_click_ctrl") {
            assert!(
                matches!(
                    def.ui.widget,
                    Some(hare_plugin_api::config::WidgetHint::Hotkey {
                        require_modifier: true
                    })
                ),
                "{} must require modifier",
                def.key
            );
        }
        assert_eq!(
            defs[0].schema.default,
            Some(serde_json::json!(DEFAULT_OPEN_SEARCH_BAR))
        );
        assert_eq!(
            defs[2].schema.default,
            Some(serde_json::json!(DEFAULT_MOVE_UP_KEY))
        );
        assert_eq!(
            defs[3].schema.default,
            Some(serde_json::json!(DEFAULT_MOVE_DOWN_KEY))
        );
        assert_eq!(
            defs[4].schema.default,
            Some(serde_json::json!(DEFAULT_OPEN_FOLDER_KEY))
        );
        assert_eq!(
            defs[5].schema.default,
            Some(serde_json::json!(DEFAULT_ACTIVATE_WINDOW_KEY))
        );
        assert_eq!(
            defs[6].schema.default,
            Some(serde_json::json!(DEFAULT_RUN_AS_ADMIN_KEY))
        );
        assert_eq!(
            defs[7].schema.default,
            Some(serde_json::json!(DEFAULT_COPY_PATH_KEY))
        );
    }

    #[test]
    fn on_settings_changed_skips_global_reapply_when_only_local_hotkeys_change() {
        use hare_plugin_api::host::HostApiError;
        use hare_plugin_api::services::hotkey::HotkeyManager;
        use hare_plugin_api::services::hotkey::types::{HotkeyCallback, HotkeyEventFilter};
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

        /// 记录全局热键替换与监听启动次数的桩。
        struct RecordingHotkeyManager {
            replace_calls: AtomicUsize,
            listening: AtomicBool,
            applied_notify: Arc<tokio::sync::Notify>,
        }

        #[async_trait]
        impl HotkeyManager for RecordingHotkeyManager {
            async fn register_hotkey(&self, _hotkey: &Hotkey) -> Result<(), HostApiError> {
                Ok(())
            }
            async fn unregister_hotkey(&self, _hotkey: &Hotkey) -> Result<(), HostApiError> {
                Ok(())
            }
            async fn unregister_all(&self) -> Result<(), HostApiError> {
                Ok(())
            }
            async fn replace_all_hotkeys(&self, _hotkeys: &[Hotkey]) -> Result<(), HostApiError> {
                self.replace_calls.fetch_add(1, Ordering::SeqCst);
                self.applied_notify.notify_waiters();
                Ok(())
            }
            async fn set_double_ctrl_enabled(&self, _enabled: bool) -> Result<(), HostApiError> {
                Ok(())
            }
            async fn start_listening(&self) -> Result<(), HostApiError> {
                self.listening.store(true, Ordering::SeqCst);
                self.applied_notify.notify_waiters();
                Ok(())
            }
            async fn stop_listening(&self) -> Result<(), HostApiError> {
                self.listening.store(false, Ordering::SeqCst);
                Ok(())
            }
            fn is_listening(&self) -> bool {
                self.listening.load(Ordering::SeqCst)
            }
            fn register_callback(
                &self,
                _id: &str,
                _filter: HotkeyEventFilter,
                _callback: HotkeyCallback,
            ) {
            }
            fn unregister_callback(&self, _id: &str) {}
        }

        crate::runtime::block_on(async {
            let notify = Arc::new(tokio::sync::Notify::new());
            let hm = Arc::new(RecordingHotkeyManager {
                replace_calls: AtomicUsize::new(0),
                listening: AtomicBool::new(false),
                applied_notify: notify.clone(),
            });
            let mut platform = hare_plugin_api::mock::helpers::mock_platform_services();
            platform.hotkey_manager = hm.clone();
            let comp = HotkeyConfigComponent::new(build_test_host_api(platform));

            // 校验路径：非法局部键先被 validate_local_hotkeys 拦截，合法局部键与全局键放行
            assert!(
                comp.validate_settings(&serde_json::json!({
                    "open_search_bar": "Alt+Space",
                    "open_folder_key": "F"
                }))
                .await
                .is_err()
            );
            assert!(
                comp.validate_settings(&serde_json::json!({
                    "open_search_bar": "Alt+Space",
                    "open_folder_key": "Ctrl+Enter"
                }))
                .await
                .is_ok()
            );

            // 1. 首次应用：应调用 apply_hotkey_config 并启动监听
            comp.apply_settings(serde_json::json!({ "open_search_bar": "Alt+Space" }))
                .await
                .unwrap();
            comp.on_settings_changed();
            tokio::time::timeout(std::time::Duration::from_secs(2), async {
                while !hm.is_listening() || hm.replace_calls.load(Ordering::SeqCst) < 1 {
                    notify.notified().await;
                }
            })
            .await
            .expect("initial hotkey apply timed out");
            assert_eq!(hm.replace_calls.load(Ordering::SeqCst), 1);

            // 2. 仅修改局部快捷键：全局快照未变且正在监听，不得触发全局重注册
            comp.apply_settings(serde_json::json!({
                "open_search_bar": "Alt+Space",
                "copy_path_key": "Ctrl+Alt+C",
                "move_up_key": "Ctrl+P"
            }))
            .await
            .unwrap();
            comp.on_settings_changed();
            tokio::task::yield_now().await;
            assert_eq!(hm.replace_calls.load(Ordering::SeqCst), 1);

            // 3. 修改全局快捷键：应触发重注册
            comp.apply_settings(serde_json::json!({
                "open_search_bar": "Ctrl+Alt+Space",
                "copy_path_key": "Ctrl+Alt+C"
            }))
            .await
            .unwrap();
            comp.on_settings_changed();
            tokio::time::timeout(std::time::Duration::from_secs(2), async {
                while hm.replace_calls.load(Ordering::SeqCst) < 2 {
                    notify.notified().await;
                }
            })
            .await
            .expect("second hotkey apply timed out");
            assert_eq!(hm.replace_calls.load(Ordering::SeqCst), 2);
        });
    }
}

use crate::plugin_framework::builtin_registry::{ConfigEntry, InventoryContext};

fn build_hotkey_config(ctx: &InventoryContext) -> std::sync::Arc<dyn Configurable> {
    std::sync::Arc::new(HotkeyConfigComponent::new(ctx.host_api().clone()))
}

::inventory::submit! {
    ConfigEntry {
        component_id: HOTKEY_CONFIG_ID,
        priority: 10,
        factory: build_hotkey_config,
    }
}
