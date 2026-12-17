//! 插件市场的预留模块边界。
//!
//! 接入点：
//! - 插件包预检与安装：复用 `plugin_framework::plugin_manager::PluginManager::inspect_package`
//!   与 `PluginManager::install`，本地安装与市场安装共享同一安全边界与校验流程；
//! - 界面入口：挂载到设置窗侧栏「扩展」分组（与 `Category::Plugins` 同组）。
