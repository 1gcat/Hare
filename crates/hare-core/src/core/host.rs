//! 宿主端口：内核只依赖本 trait，不感知 GPUI 或平台类型。
//!
//! GPUI 宿主实现本 trait；无窗口场景使用 `NoopHost`。

use crate::core::session_state::SessionStateEvent;
use hare_plugin_api::services::window::MonitorInfo;
use hare_plugin_api::{CandidateId, PluginRuntimeState};
use parking_lot::RwLock;
use std::sync::Arc;

/// 外部入口请求打开设置窗口时的目标路由。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SettingsNavigationTarget {
    /// 打开设置窗口（新建落常规页；已打开则激活并保持当前页）。
    Default,
    /// 打开设置窗口并直达「关于」页。
    About,
    /// 打开设置窗口并直达「问 AI」页。
    Assistant,
    /// 打开设置窗口并路由至指定插件（启用且具备配置页时直达配置页；禁用/未运行态跳插件管理页并高亮定位）。
    PluginSettings(String),
}

/// 宿主能力端口：窗口、通知、托盘与前端事件出口。
pub trait Host: Send + Sync {
    /// 隐藏主窗口（含旧前端需要的失焦通知）。
    fn hide_main_window(&self);
    /// 显示并聚焦主窗口（含旧前端需要的显示通知）。
    fn show_main_window(&self);
    /// 主窗口当前是否可见。
    fn is_main_window_visible(&self) -> bool;
    /// 设置主窗口物理坐标。
    fn set_main_window_position(&self, x: i32, y: i32);
    /// 读取主窗口物理坐标；窗口不存在时返回 None。
    fn main_window_position(&self) -> Option<(i32, i32)>;
    /// 收集显示器信息供窗口定位。
    fn monitor_info(&self) -> Vec<MonitorInfo>;
    /// 按目标路由显示并聚焦设置窗口（唯一必需的设置窗口打开入口）。
    fn show_settings_target(&self, target: SettingsNavigationTarget);
    /// 显示并聚焦设置窗口（默认路由至 `SettingsNavigationTarget::Default`）。
    fn show_settings_window(&self) {
        self.show_settings_target(SettingsNavigationTarget::Default);
    }
    /// 隐藏设置窗口。
    fn hide_settings_window(&self);
    /// 更新设置窗口标题。
    fn set_settings_window_title(&self, title: &str);
    /// 发送系统通知。
    fn notify(&self, title: &str, body: &str);
    /// 退出程序。
    fn exit(&self);

    /// 推送会话投影（强类型事件载荷）。
    fn emit_session_state(&self, event: SessionStateEvent);
    /// 通知前端候选缓存已预热完成。
    fn emit_candidates_ready(&self);
    /// 推送配置变更。
    fn emit_config_changed(&self, config_component_id: &str, component_type: &str);
    /// 通知检查器状态变化。
    fn emit_inspector_state_updated(&self);
    /// 推送查询结果图标回填。
    fn emit_icon_updated(&self, candidate_generation: u64, id: CandidateId, icon: &str);
    /// 推送插件安装完成。
    fn emit_plugin_installed(&self, plugin_id: &str, name: &str, version: &str);
    /// 推送插件卸载完成。
    fn emit_plugin_uninstalled(&self, plugin_id: &str);
    /// 推送插件运行态或启用态变化（崩溃、重启、启停、加载失败）。
    fn emit_plugin_state_changed(&self, plugin_id: &str, state: PluginRuntimeState, enabled: bool);
    /// 通知前端版本更新状态发生变化（视图收到后从 `AppState::updater()` 直读最新快照）。
    fn emit_update_state_changed(&self);

    /// 设置托盘图标可见性。
    fn tray_set_visible(&self, visible: bool);
    /// 按当前语言重建托盘菜单。
    fn tray_update_language(&self);
    /// 同步游戏模式菜单勾选状态。
    fn tray_set_game_mode(&self, checked: bool);
    /// 更新托盘菜单的新版本提示（`Some(version)` 显示发现新版本，`None` 恢复为检查更新）。
    fn tray_set_update_available(&self, version: Option<&str>);
}

/// 无窗口宿主：CLI、集成测试与内核初始化阶段使用。
#[derive(Default)]
pub struct NoopHost {
    visible: RwLock<bool>,
}

impl Host for NoopHost {
    fn hide_main_window(&self) {
        *self.visible.write() = false;
    }

    fn show_main_window(&self) {
        *self.visible.write() = true;
    }

    fn is_main_window_visible(&self) -> bool {
        *self.visible.read()
    }

    fn set_main_window_position(&self, _x: i32, _y: i32) {}

    fn main_window_position(&self) -> Option<(i32, i32)> {
        None
    }

    fn monitor_info(&self) -> Vec<MonitorInfo> {
        Vec::new()
    }

    fn show_settings_target(&self, _target: SettingsNavigationTarget) {}

    fn hide_settings_window(&self) {}

    fn set_settings_window_title(&self, _title: &str) {}

    fn notify(&self, _title: &str, _body: &str) {}

    fn exit(&self) {}

    fn emit_session_state(&self, _event: SessionStateEvent) {}
    fn emit_candidates_ready(&self) {}
    fn emit_config_changed(&self, _config_component_id: &str, _component_type: &str) {}
    fn emit_inspector_state_updated(&self) {}
    fn emit_icon_updated(&self, _candidate_generation: u64, _id: CandidateId, _icon: &str) {}
    fn emit_plugin_installed(&self, _plugin_id: &str, _name: &str, _version: &str) {}
    fn emit_plugin_uninstalled(&self, _plugin_id: &str) {}
    fn emit_plugin_state_changed(
        &self,
        _plugin_id: &str,
        _state: PluginRuntimeState,
        _enabled: bool,
    ) {
    }
    fn emit_update_state_changed(&self) {}

    fn tray_set_visible(&self, _visible: bool) {}
    fn tray_update_language(&self) {}
    fn tray_set_game_mode(&self, _checked: bool) {}
    fn tray_set_update_available(&self, _version: Option<&str>) {}
}

/// 当前宿主实现（默认无窗口）。
pub type SharedHost = Arc<dyn Host>;
