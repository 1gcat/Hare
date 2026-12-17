//! 窗口行为配置（`window-behavior-config`）的强类型存储结构与组件 ID。
//!
//! 属于 L2 `core/config/`：供 L3（`SessionDispatcher` 主页/唤醒策略、`window` 定位与拖拽坐标持久化）、
//! L4（`WindowBehaviorConfigComponent`）与宿主视图共同引用，消除跨层反向依赖。

use serde::{Deserialize, Serialize};

/// 窗口行为配置组件 ID —— 组件注册与配置消费方共用的唯一来源。
pub const WINDOW_BEHAVIOR_CONFIG_ID: &str = "window-behavior-config";

/// 窗口行为设置的强类型配置结构。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WindowBehaviorSettings {
    /// ESC 键行为：启用后直接隐藏窗口，不再先清空输入内容（read-at-use，前端 matchesKey 消费）。
    #[serde(rename = "is_esc_hide_window_priority", default)]
    pub is_esc_hide_window_priority: bool,
    /// 空格键确认：启用后空格等同回车直接启动选中项（read-at-use，前端 matchesKey 消费）。
    #[serde(rename = "space_is_enter", default)]
    pub space_is_enter: bool,
    /// 全屏时允许弹出：启用后前台程序全屏时仍可弹出搜索栏（read-at-use）。
    #[serde(rename = "is_wake_on_fullscreen", default)]
    pub is_wake_on_fullscreen: bool,
    /// 激活失败降级：启用后窗口激活失败时自动启动程序新实例（read-at-use）。
    #[serde(rename = "launch_new_on_failure", default = "default_true")]
    pub launch_new_on_failure: bool,
    /// 回车优先唤醒：启用后默认动作先尝试唤醒已运行实例，未找到窗口再启动新实例
    /// （read-at-use，宿主确认管道消费）。
    #[serde(rename = "wake_existing_first", default)]
    pub wake_existing_first: bool,
    /// 空查询常驻结果框：启用后空查询（唤出窗口/清空输入）显示按历史启动排序的常用候选项
    /// （read-at-use，前端消费：空查询时发真实 IPC 加载主页）。
    #[serde(rename = "is_show_home_on_empty_query", default)]
    pub is_show_home_on_empty_query: bool,
    /// 启用窗口拖动并记忆位置（read-at-use）。
    #[serde(rename = "is_enable_drag_window", default)]
    pub is_enable_drag_window: bool,
    /// 跟随鼠标显示器：唤醒时定位到鼠标所在显示器；优先级低于「启用窗口拖动」（read-at-use）。
    #[serde(rename = "show_pos_follow_mouse", default = "default_true")]
    pub show_pos_follow_mouse: bool,
    /// 窗口水平位置（上次拖动后的 X 坐标，仅启用拖动时更新；read-at-use）。
    #[serde(rename = "window_position_x", default)]
    pub window_position_x: i32,
    /// 窗口垂直位置（上次拖动后的 Y 坐标，仅启用拖动时更新；read-at-use）。
    #[serde(rename = "window_position_y", default)]
    pub window_position_y: i32,
}

impl Default for WindowBehaviorSettings {
    fn default() -> Self {
        Self {
            is_esc_hide_window_priority: false,
            space_is_enter: false,
            is_wake_on_fullscreen: false,
            launch_new_on_failure: true,
            wake_existing_first: false,
            is_show_home_on_empty_query: false,
            is_enable_drag_window: false,
            show_pos_follow_mouse: true,
            window_position_x: 0,
            window_position_y: 0,
        }
    }
}

/// 返回布尔项默认值 `true`。
fn default_true() -> bool {
    true
}
