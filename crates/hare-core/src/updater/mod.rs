//! 版本更新检查的预留模块边界。
//!
//! 接入点：
//! - 后台检查任务：挂载在 `kernel::init` 的 `KernelOptions::start_background_tasks` 分支；
//! - 应用状态与端口：按需扩展 `AppState`、`core::app_command::AppCommand` 与 `core::host::Host`；
//! - 界面入口：设置窗「关于」页操作行容器与系统托盘菜单。
