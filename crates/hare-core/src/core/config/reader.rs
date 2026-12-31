use std::sync::Arc;

use hare_plugin_api::config::{ComponentType, Configurable};

use crate::core::config::ConfigManager;

/// 配置只读端口：供 `PluginManager` 与 `SessionDispatcher` 读取配置快照与已注册组件，
/// 隔离配置写入权限，避免同级职责域持 `Arc<ConfigManager>` 直接改写配置。
pub trait ConfigReader: Send + Sync {
    /// 获取指定组件的当前配置值。
    ///
    /// 参数：`component_id` - 目标组件 ID。
    /// 返回：组件已注册时返回其当前配置 JSON；未注册返回 `None`。
    fn get_settings(&self, component_id: &str) -> Option<serde_json::Value>;

    /// 查询组件是否启用（优先读取持久化状态，未记录则回退组件 `default_enabled()`）。
    ///
    /// 参数：`component_id` - 目标组件 ID。
    /// 返回：`true` 表示启用，`false` 表示禁用。
    fn is_enabled(&self, component_id: &str) -> bool;

    /// 查询持久化配置中记录的第三方插件启用状态（未记录时默认返回 `true`）。
    ///
    /// 参数：`plugin_id` - 第三方插件 ID。
    /// 返回：`true` 表示允许加载启用，`false` 表示已持久化禁用。
    fn is_plugin_persisted_enabled(&self, plugin_id: &str) -> bool;

    /// 按组件类型查找所有已注册组件。
    ///
    /// 参数：`component_type` - 目标组件类别。
    /// 返回：匹配该类型的可配置组件句柄列表。
    fn get_by_type(&self, component_type: ComponentType) -> Vec<Arc<dyn Configurable>>;

    /// 按 `component_id` 查找已注册的可配置组件。
    ///
    /// 参数：`component_id` - 目标组件 ID。
    /// 返回：找到则返回组件句柄，否则返回 `None`。
    fn find_configurable(&self, component_id: &str) -> Option<Arc<dyn Configurable>>;

    /// 查询指定组件是否至少声明了一个可配置 schema 字段。
    ///
    /// 参数：`component_id` - 目标组件 ID。
    /// 返回：组件已注册且存在非空 schema 属性时返回 `true`，否则返回 `false`。
    fn has_configurable_fields(&self, component_id: &str) -> bool;
}

/// 运行态刷新回调：由装配层注入，触发配置中心将各组件运行态快照落盘或调度防抖落盘。
///
/// 通过函数句柄解耦 `SessionDispatcher`（常规写入走防抖合并）/ `PluginManager`（卸载清理走立即刷盘）
/// 与 `ConfigManager` 的直接持有关系。
pub type RuntimeStateFlusher = Arc<dyn Fn() + Send + Sync>;

impl ConfigReader for ConfigManager {
    fn get_settings(&self, component_id: &str) -> Option<serde_json::Value> {
        ConfigManager::get_settings(self, component_id)
    }

    fn is_enabled(&self, component_id: &str) -> bool {
        ConfigManager::is_enabled(self, component_id)
    }

    fn is_plugin_persisted_enabled(&self, plugin_id: &str) -> bool {
        ConfigManager::is_plugin_persisted_enabled(self, plugin_id)
    }

    fn get_by_type(&self, component_type: ComponentType) -> Vec<Arc<dyn Configurable>> {
        ConfigManager::get_by_type(self, component_type)
    }

    fn find_configurable(&self, component_id: &str) -> Option<Arc<dyn Configurable>> {
        ConfigManager::find_configurable(self, component_id)
    }

    fn has_configurable_fields(&self, component_id: &str) -> bool {
        ConfigManager::get_component_schema(self, component_id)
            .is_some_and(|schema| !schema.contribution.properties.is_empty())
    }
}

impl<T: ConfigReader + ?Sized> ConfigReader for Arc<T> {
    fn get_settings(&self, component_id: &str) -> Option<serde_json::Value> {
        (**self).get_settings(component_id)
    }

    fn is_enabled(&self, component_id: &str) -> bool {
        (**self).is_enabled(component_id)
    }

    fn is_plugin_persisted_enabled(&self, plugin_id: &str) -> bool {
        (**self).is_plugin_persisted_enabled(plugin_id)
    }

    fn get_by_type(&self, component_type: ComponentType) -> Vec<Arc<dyn Configurable>> {
        (**self).get_by_type(component_type)
    }

    fn find_configurable(&self, component_id: &str) -> Option<Arc<dyn Configurable>> {
        (**self).find_configurable(component_id)
    }

    fn has_configurable_fields(&self, component_id: &str) -> bool {
        (**self).has_configurable_fields(component_id)
    }
}
