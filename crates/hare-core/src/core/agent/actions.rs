//! AI 助手界面交互指令与待确认控制提案类型。
//!
//! 位于 L2 `core::agent`，不反向依赖 `plugin_framework` 或 `state`：
//! 工具层只负责校验参数并构造强类型提案，经 `AgentStreamEvent::UiAction` 推送给设置窗；
//! 导航类指令立即执行，写入/控制类提案必须经用户弹窗确认后由 `AppState::execute_agent_action_proposal` 执行。

use serde_json::{Map, Value};

/// 发往 AI 助手单轮会话的已安装插件只读摘要。
///
/// 由 `AppState::collect_agent_plugins` 在提问前快照采集，供控制提案工具校验插件 ID 与显示名，
/// 避免 `core::agent` 反向依赖 `PluginManager`。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentPluginSummary {
    /// 插件唯一标识（内置插件为组件/插件 ID，第三方插件为 manifest `plugin.id`）。
    pub plugin_id: String,
    /// 已按当前界面语言翻译的插件显示名。
    pub name: String,
    /// 是否为第三方子进程插件（`false` 表示内置插件）。
    pub is_third_party: bool,
    /// 采集快照时该插件是否处于启用状态。
    pub enabled: bool,
}

/// 单项配置修改预览条目（供设置窗确认弹窗展示「旧值 → 新值」对比）。
///
/// 仅用于 `AgentActionProposal::UpdateSettings` 展示，不作为实际写入载荷。
#[derive(Debug, Clone, PartialEq)]
pub struct AgentSettingChange {
    /// 字段键名（顶层键或点分路径，如 `theme`、`nested.key`）。
    pub field_key: String,
    /// 已按当前语言翻译的字段标签（未知时回退为 `field_key`）。
    pub field_label: String,
    /// 修改前的当前配置值（若此前缺省则为 `Value::Null`）。
    pub old_value: Value,
    /// 建议修改后的目标配置值。
    pub new_value: Value,
}

/// 受控的应用级控制动作（全部经过白名单枚举约束，禁止任意命令执行）。
///
/// 由 `ProposeAppActionTool` 校验并构造，经确认弹窗批准后由 `AppState::execute_agent_action_proposal` 执行。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AgentAppAction {
    /// 启用或停用指定内置/第三方插件（执行后会同步刷新候选缓存）。
    TogglePlugin {
        /// 目标插件 ID。
        plugin_id: String,
        /// 目标插件显示名（用于确认弹窗与状态提示）。
        plugin_name: String,
        /// 是否为第三方插件（决定路由到 `PluginManager` 还是 `AppState::set_builtin_plugin_enabled`）。
        is_third_party: bool,
        /// 目标启用状态。
        enabled: bool,
    },
    /// 启用或停用指定可配置组件（如搜索管道组件）并刷新候选缓存。
    SetComponentEnabled {
        /// 目标组件 ID。
        component_id: String,
        /// 目标组件显示名。
        component_name: String,
        /// 目标启用状态。
        enabled: bool,
    },
    /// 将指定可配置组件的配置重置为 schema 默认值。
    ResetComponentSettings {
        /// 目标组件 ID。
        component_id: String,
        /// 目标组件显示名。
        component_name: String,
    },
    /// 触发搜索引擎重新采集并刷新候选项缓存。
    RefreshCandidates,
    /// 唤起并前置显示主搜索框窗口。
    ShowSearchWindow,
}

/// 需要用户显式弹窗确认后才允许执行的 AI 控制提案。
///
/// 由 `ProposeUpdateSettingsTool` / `ProposeAppActionTool` 产出，
/// 经 `AgentUiAction::RequestActionConfirm` 送达设置窗渲染确认弹窗。
#[derive(Debug, Clone, PartialEq)]
pub enum AgentActionProposal {
    /// 修改单个组件的一项或多项配置字段（写入前已通过 `ConfigManager::validate_settings` 预检）。
    UpdateSettings {
        /// 目标可配置组件 ID。
        component_id: String,
        /// 目标组件显示名。
        component_name: String,
        /// 待合并写入的补丁键值映射（支持顶层键与点分嵌套键）。
        changes: Map<String, Value>,
        /// 供确认弹窗展示的逐字段新旧值对比列表。
        items: Vec<AgentSettingChange>,
        /// 模型给出的修改原因与效果说明。
        reason: String,
    },
    /// 执行一项受控的应用级操作（启停插件/组件、重置默认、刷新索引、唤起搜索窗）。
    AppAction {
        /// 具体待执行的受控动作。
        action: AgentAppAction,
        /// 模型给出的操作原因说明。
        reason: String,
    },
}

/// AI 助手在流式会话中向设置窗发出的界面交互指令。
///
/// 仅通过 `AgentStreamEvent::UiAction` 实时传递，不落盘历史；由 `SettingsShell` 消费执行。
#[derive(Debug, Clone, PartialEq)]
pub enum AgentUiAction {
    /// 将设置窗切换到指定组件（可选定位到具体字段）。
    NavigateComponent {
        /// 已通过说明书校验的目标组件 ID。
        component_id: String,
        /// 目标字段键名；`None` 表示查看该组件全部设置项。
        field_key: Option<String>,
    },
    /// 将设置窗切换到非组件类的顶层页面（`"models"` / `"plugins"` / `"about"` / `"debug"`）。
    NavigatePage {
        /// 目标页面标识（白名单：`"models"`、`"plugins"`、`"about"`、`"debug"`）。
        page: String,
    },
    /// 弹出确认对话框，等待用户审批后执行配置修改或控制操作。
    RequestActionConfirm {
        /// 待用户审批的提案载荷。
        proposal: AgentActionProposal,
    },
}

/// 将补丁映射按顶层键或点分路径合并到组件配置 JSON 对象中。
///
/// 优先匹配已有顶层同名键；若键包含 `.` 且非直接顶层键，则沿嵌套对象逐段定位并写入；
/// 中间路径非对象时自动忽略该键并返回已发生实际变更的标记。
/// 参数：`current` - 组件当前配置 JSON（须为 `Value::Object`）；`changes` - 待应用的键值补丁。
/// 返回：至少有一个字段的值发生实际变化时返回 `true`，否则返回 `false`。
pub fn apply_settings_patch(current: &mut Value, changes: &Map<String, Value>) -> bool {
    let Some(root) = current.as_object_mut() else {
        return false;
    };
    let mut changed = false;
    for (key, new_val) in changes {
        if root.contains_key(key) || !key.contains('.') {
            if root.get(key) != Some(new_val) {
                root.insert(key.clone(), new_val.clone());
                changed = true;
            }
            continue;
        }
        let segments: Vec<&str> = key.split('.').collect();
        if set_nested_value(root, &segments, new_val.clone()) {
            changed = true;
        }
    }
    changed
}

/// 从配置 JSON 对象按顶层键或点分路径读取字段当前值。
///
/// 参数：`current` - 组件当前配置 JSON；`key` - 顶层键或点分路径。
/// 返回：命中时返回克隆值，缺失时返回 `Value::Null`。
pub fn read_setting_path(current: &Value, key: &str) -> Value {
    let Some(root) = current.as_object() else {
        return Value::Null;
    };
    if let Some(val) = root.get(key) {
        return val.clone();
    }
    if !key.contains('.') {
        return Value::Null;
    }
    let mut cursor = current;
    for segment in key.split('.') {
        let Some(next) = cursor.as_object().and_then(|map| map.get(segment)) else {
            return Value::Null;
        };
        cursor = next;
    }
    cursor.clone()
}

/// 沿点分路径段向嵌套 JSON 对象写入值（路径全部存在或可自动建对象时写入）。
///
/// 参数：`map` - 当前层 JSON 对象；`segments` - 非空路径段切片；`new_val` - 新值。
/// 返回：写入且值发生变化返回 `true`，路径冲突（遇到非对象中间节点）或值未变返回 `false`。
fn set_nested_value(map: &mut Map<String, Value>, segments: &[&str], new_val: Value) -> bool {
    let Some((first, rest)) = segments.split_first() else {
        return false;
    };
    if rest.is_empty() {
        if map.get(*first) != Some(&new_val) {
            map.insert((*first).to_string(), new_val);
            return true;
        }
        return false;
    }
    let entry = map
        .entry((*first).to_string())
        .or_insert_with(|| Value::Object(Map::new()));
    let Some(child_map) = entry.as_object_mut() else {
        return false;
    };
    set_nested_value(child_map, rest, new_val)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn apply_settings_patch_handles_top_level_and_nested_dot_paths() {
        let mut current = json!({
            "theme": "light",
            "nested": {
                "enabled": false,
                "count": 3
            }
        });
        let patch = json!({
            "theme": "dark",
            "nested.enabled": true
        })
        .as_object()
        .unwrap()
        .clone();

        assert_eq!(read_setting_path(&current, "theme"), json!("light"));
        assert_eq!(read_setting_path(&current, "nested.enabled"), json!(false));

        assert!(apply_settings_patch(&mut current, &patch));
        assert_eq!(current["theme"], json!("dark"));
        assert_eq!(current["nested"]["enabled"], json!(true));
        assert_eq!(current["nested"]["count"], json!(3));

        // 幂等重复应用应返回 false
        assert!(!apply_settings_patch(&mut current, &patch));
    }
}
