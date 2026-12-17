//! 跨层共享的内置动作 ID 常量。
//!
//! 从 `builtin_plugin/executor/` 与 `builtin_plugin/triggerable/file_search/` 下沉至宿主内部 L2 `core/`：
//! 供 L3（`SessionDispatcher` 确认路由与快捷键投影）与 L4（`builtin_plugin` 执行器、检测器、`file-search`）
//! 共同引用，消除 L3 → L4 反向依赖，同时严格避免进入公共契约 `crates/plugin-api`。

/// 内置执行器与路径检测器共用的默认动作 ID（打开/执行）。
pub const ACTION_EXECUTE: &str = "execute";

/// 窗口唤醒动作 ID —— 由 `window-activate-executor` 处理，确认路由改写与快捷键投影消费。
pub const ACTION_ACTIVATE_WINDOW: &str = "activate_window";

/// 以管理员身份运行动作 ID —— 由 `path-executor` 处理，供 `SessionDispatcher` 快捷键投影消费。
pub const ACTION_EXECUTE_ADMIN: &str = "execute_admin";

/// 内置执行器与路径检测器共用的动作 ID（打开所在文件夹）。
pub const ACTION_OPEN_FOLDER: &str = "open_folder";

/// `file-search` 插件动作 ID：在文件资源管理器中打开所在文件夹并选中目标。
pub const ACTION_FILE_SEARCH_REVEAL: &str = "reveal";

/// `file-search` 插件动作 ID：以管理员身份运行可执行条目。
pub const ACTION_FILE_SEARCH_RUN_AS_ADMIN: &str = "run_as_admin";

/// `file-search` 插件动作 ID：复制完整路径到剪贴板。
pub const ACTION_FILE_SEARCH_COPY_PATH: &str = "copy_path";
