//! 窗口位置工具函数。
//!
//! 从 lib.rs 提取的窗口位置计算、保存、显示器信息收集函数。

use std::sync::Arc;

use tracing::warn;

use crate::core::config::{
    APPEARANCE_CONFIG_ID, AppearanceSettings, ConfigManager, WINDOW_BEHAVIOR_CONFIG_ID,
    WindowBehaviorSettings,
};
use crate::core::host::Host;
use crate::sdk::HostApi;
use hare_plugin_api::services::window::{PositionRequest, WindowPosition};

/// 读取强类型窗口行为配置，缺失或解析失败时回退默认值。
/// 参数：config_manager - 配置管理器。
/// 返回：当前生效的 `WindowBehaviorSettings`。
fn load_window_behavior_settings(config_manager: &ConfigManager) -> WindowBehaviorSettings {
    config_manager
        .get_settings(WINDOW_BEHAVIOR_CONFIG_ID)
        .and_then(
            |value| match serde_json::from_value::<WindowBehaviorSettings>(value) {
                Ok(settings) => Some(settings),
                Err(error) => {
                    warn!(
                        error = %error,
                        "反序列化 window-behavior-config 失败，回退默认值"
                    );
                    None
                }
            },
        )
        .unwrap_or_default()
}

/// 读取强类型外观配置，缺失或解析失败时回退默认值。
/// 参数：config_manager - 配置管理器。
/// 返回：当前生效的 `AppearanceSettings`。
fn load_appearance_settings(config_manager: &ConfigManager) -> AppearanceSettings {
    config_manager
        .get_settings(APPEARANCE_CONFIG_ID)
        .and_then(
            |value| match serde_json::from_value::<AppearanceSettings>(value) {
                Ok(settings) => Some(settings),
                Err(error) => {
                    warn!(error = %error, "反序列化 appearance-config 失败，回退默认值");
                    None
                }
            },
        )
        .unwrap_or_default()
}

/// 准备搜索栏窗口位置：全屏检查 → 读取定位配置 → 计算并设置窗口坐标。
///
/// 返回 `true` 表示定位成功可继续唤醒；
/// 返回 `false` 表示被阻拦（全屏应用且未开启全屏唤醒）。
pub(crate) async fn prepare_window_position(
    config_manager: &Arc<ConfigManager>,
    host_api: &Arc<HostApi>,
    host: &Arc<dyn Host>,
) -> bool {
    let behavior = load_window_behavior_settings(config_manager);
    if !behavior.is_wake_on_fullscreen && host_api.is_foreground_fullscreen() {
        return false;
    }

    let appearance = load_appearance_settings(config_manager);
    let enable_drag = behavior.is_enable_drag_window;
    let follow_mouse = behavior.show_pos_follow_mouse;
    let vertical_ratio = appearance.vertical_position_ratio;
    let window_width = appearance.window_width as i32;

    // 读取拖拽模式保存的位置
    let saved_position =
        if enable_drag && (behavior.window_position_x != 0 || behavior.window_position_y != 0) {
            Some(WindowPosition {
                x: behavior.window_position_x,
                y: behavior.window_position_y,
            })
        } else {
            None
        };

    // 收集显示器信息并计算窗口位置
    let monitors = host.monitor_info();
    let request = PositionRequest {
        enable_drag_window: enable_drag,
        saved_position,
        follow_mouse,
        vertical_position_ratio: vertical_ratio,
        window_width,
        monitors,
    };

    if let Ok(pos) = host_api.compute_window_position(request).await {
        host_api.set_window_position(pos);
    }

    true
}

/// 若拖拽模式已启用且坐标相对持久化值发生实质变化，经 `update_settings_atomic` 原子写入物理坐标。
///
/// 参数：`config_manager` - 配置管理器；`pos` - 搜索窗口物理左上角 `(x, y)`。
/// 返回：无；未启用拖拽或坐标未变化时不写盘，避免广播多余 `ConfigChanged`。
/// async：`ConfigManager::update_settings_atomic` 可能下发远端插件组件（RPC）。
pub async fn save_window_position_value_if_drag(
    config_manager: &Arc<ConfigManager>,
    pos: (i32, i32),
) {
    let res = config_manager
        .update_settings_atomic(WINDOW_BEHAVIOR_CONFIG_ID, |value| {
            let mut settings = match serde_json::from_value::<WindowBehaviorSettings>(value.clone())
            {
                Ok(s) => s,
                Err(error) => {
                    warn!(
                        error = %error,
                        "反序列化 window-behavior-config 失败，跳过拖拽坐标持久化"
                    );
                    return false;
                }
            };
            if !settings.is_enable_drag_window {
                return false;
            }
            if (settings.window_position_x, settings.window_position_y) == pos {
                return false;
            }
            settings.window_position_x = pos.0;
            settings.window_position_y = pos.1;
            match serde_json::to_value(&settings) {
                Ok(serialized) => {
                    *value = serialized;
                    true
                }
                Err(_) => {
                    warn!("[save_window_position] 序列化 WindowBehaviorSettings 失败");
                    false
                }
            }
        })
        .await;
    if let Err(e) = res {
        warn!("[save_window_position] 持久化窗口位置失败: {}", e);
    }
}

/// 若拖拽模式已启用，将当前窗口位置持久化到 ConfigManager。
/// async：`ConfigManager::update_settings_atomic` 可能下发远端插件组件（RPC）。
pub(crate) async fn save_window_position_if_drag(
    config_manager: &Arc<ConfigManager>,
    host: &Arc<dyn Host>,
) {
    if let Some(pos) = host.main_window_position() {
        save_window_position_value_if_drag(config_manager, pos).await;
    }
}
