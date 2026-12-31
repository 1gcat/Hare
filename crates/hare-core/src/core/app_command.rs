//! 应用级命令枚举与全局命令通道。
//!
//! ## 设计决策：为什么这里使用全局状态（OnceLock）
//!
//! `AppCommand` 是**应用基础设施**级别的概念——它与 `HostApi`、`ConfigManager` 的
//! 生命周期相同，整个进程中只有一个应用事件循环、一个命令消费者 task。
//!
//! 如果采用传统的依赖注入（层层传递 `mpsc::Sender`），会造成"霰弹枪式修改"
//! (Shotgun Surgery)：每新增一个需要发送命令的组件，就必须修改 `PluginManager`、
//! `InventoryContext` 等中间结构体的签名和字段。这些中间人并不消费通道——它们只是
//! "路过" (Tramp Data)，导致构造函数参数膨胀和跨层耦合。
//!
//! 放在 `AppState` 中也非最优解：`AppState` 是一个已有的上帝对象，不应继续膨胀；
//! 且让 `BuiltinCommandExecutor` 依赖 `Arc<AppState>` 比依赖一个只写一次的通信原语
//! 引入了更重的耦合。
//!
//! `OnceLock<Sender>` 是 Rust 标准库（1.70+）的原语，语义精确：设置一次，永不修改。
//! 这与 `tracing::subscriber`、`log::logger` 等 Rust 生态中公认的全局基础设施模式
//! 同属一类——不是可变的全局业务状态，而是写一次的通信基础设施。
//!
//! 若未来有单元测试需求，可以添加 `#[cfg(test)]` 下的 `reset()` 函数（替换为新的
//! channel），或直接使用 `tokio::sync::mpsc::channel` 构造独立的测试通道绕过全局。

use std::sync::OnceLock;
use tokio::sync::mpsc;
use tracing::warn;

/// 插件配置类内置命令的载荷前缀（后接非空 `plugin_id`）。
const OPEN_PLUGIN_SETTINGS_PREFIX: &str = "OpenPluginSettings:";

/// 禁用态插件在搜索结果中的副标题翻译键。
pub const OPEN_PLUGIN_SETTINGS_DISABLED_SUBTITLE_KEY: &str =
    "builtinCommands.openPluginSettings.disabledSubtitle";

/// 未运行/异常态第三方插件在搜索结果中的副标题翻译键。
pub const OPEN_PLUGIN_SETTINGS_UNAVAILABLE_SUBTITLE_KEY: &str =
    "builtinCommands.openPluginSettings.unavailableSubtitle";

/// 跨层共享的内置命令目标枚举（L2 权威协议）：
/// 供 `BuiltinCommandSource`（L4）、`BuiltinCommandExecutor`（L4）、`SessionDispatcher`（L3）
/// 与 GPUI 搜索视图图标解析共用，避免字符串字面量分散或污染公共契约 `crates/plugin-api`。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BuiltinCommandTarget {
    /// 打开 Hare 设置窗口。
    ShowSettings,
    /// 打开设置窗口并直达「问 AI」页。
    AskAi,
    /// 打开设置「关于」页并按需检查更新。
    CheckUpdate,
    /// 刷新全部候选项缓存。
    RefreshDatabase,
    /// 重新注册全局快捷键。
    ReregisterHotkeys,
    /// 切换游戏模式。
    ToggleGameMode,
    /// 退出 Hare 程序。
    ExitProgram,
    /// 打开指定插件的配置页（启用态直达配置页；禁用/未运行态跳插件管理页高亮定位）。
    OpenPluginSettings(String),
}

impl BuiltinCommandTarget {
    /// 解析 `ExecutionTarget::BuiltinCommand(payload)` 中的载荷字符串。
    ///
    /// 参数：`payload` - 原始内置命令载荷字符串。
    /// 返回：合法命令返回 `Some(BuiltinCommandTarget)`；未知命令或插件 ID 为空白返回 `None`。
    pub fn parse(payload: &str) -> Option<Self> {
        match payload {
            "ShowSettings" => Some(Self::ShowSettings),
            "AskAi" => Some(Self::AskAi),
            "CheckUpdate" => Some(Self::CheckUpdate),
            "RefreshDatabase" => Some(Self::RefreshDatabase),
            "ReregisterHotkeys" => Some(Self::ReregisterHotkeys),
            "ToggleGameMode" => Some(Self::ToggleGameMode),
            "ExitProgram" => Some(Self::ExitProgram),
            _ => payload
                .strip_prefix(OPEN_PLUGIN_SETTINGS_PREFIX)
                .map(str::trim)
                .filter(|id| !id.is_empty())
                .map(|id| Self::OpenPluginSettings(id.to_string())),
        }
    }

    /// 序列化为存入 `ExecutionTarget::BuiltinCommand` 的权威载荷字符串。
    ///
    /// 返回：稳定的命令载荷字符串。
    pub fn to_payload(&self) -> String {
        match self {
            Self::ShowSettings => "ShowSettings".to_string(),
            Self::AskAi => "AskAi".to_string(),
            Self::CheckUpdate => "CheckUpdate".to_string(),
            Self::RefreshDatabase => "RefreshDatabase".to_string(),
            Self::ReregisterHotkeys => "ReregisterHotkeys".to_string(),
            Self::ToggleGameMode => "ToggleGameMode".to_string(),
            Self::ExitProgram => "ExitProgram".to_string(),
            Self::OpenPluginSettings(plugin_id) => {
                format!("{OPEN_PLUGIN_SETTINGS_PREFIX}{plugin_id}")
            }
        }
    }

    /// 返回对应的三语标题翻译键。
    pub fn title_key(&self) -> &'static str {
        match self {
            Self::ShowSettings => "builtinCommands.showSettings.title",
            Self::AskAi => "builtinCommands.askAi.title",
            Self::CheckUpdate => "builtinCommands.checkUpdate.title",
            Self::RefreshDatabase => "builtinCommands.refreshDatabase.title",
            Self::ReregisterHotkeys => "builtinCommands.reregisterHotkeys.title",
            Self::ToggleGameMode => "builtinCommands.toggleGameMode.title",
            Self::ExitProgram => "builtinCommands.exitProgram.title",
            Self::OpenPluginSettings(_) => "builtinCommands.openPluginSettings.title",
        }
    }

    /// 返回对应的三语副标题翻译键（`OpenPluginSettings` 启用态使用本键，禁用态使用
    /// [`OPEN_PLUGIN_SETTINGS_DISABLED_SUBTITLE_KEY`]）。
    pub fn subtitle_key(&self) -> &'static str {
        match self {
            Self::ShowSettings => "builtinCommands.showSettings.subtitle",
            Self::AskAi => "builtinCommands.askAi.subtitle",
            Self::CheckUpdate => "builtinCommands.checkUpdate.subtitle",
            Self::RefreshDatabase => "builtinCommands.refreshDatabase.subtitle",
            Self::ReregisterHotkeys => "builtinCommands.reregisterHotkeys.subtitle",
            Self::ToggleGameMode => "builtinCommands.toggleGameMode.subtitle",
            Self::ExitProgram => "builtinCommands.exitProgram.subtitle",
            Self::OpenPluginSettings(_) => "builtinCommands.openPluginSettings.subtitle",
        }
    }
}

/// 应用级命令枚举，供内置命令执行器和托盘菜单使用。
///
/// 通过全局 mpsc channel 从 BuiltinCommandExecutor / TrayManager
/// 发送到 kernel.rs 中 spawn 的消费者 task。
#[derive(Debug, Clone)]
pub enum AppCommand {
    /// 切换搜索栏显示/隐藏（与全局快捷键唤醒同一入口）
    ToggleSearchBar,
    /// 打开设置窗口
    ShowSettings,
    /// 打开设置窗口并直达「问 AI」页
    ShowAssistant,
    /// 打开设置窗口并路由至指定插件（启用态直达配置页，禁用/未运行态跳插件管理页高亮定位）
    ShowPluginSettings(String),
    /// 打开设置「关于」页并按需检查版本更新
    CheckForUpdates,
    /// 刷新所有候选项缓存
    RefreshCandidates,
    /// 重新注册全局快捷键
    ReregisterHotkeys,
    /// 切换游戏模式
    ToggleGameMode,
    /// 退出程序
    ExitProgram,
}

/// AppCommand 的 tokio mpsc 发送端类型别名。
pub type CommandSender = mpsc::Sender<AppCommand>;

/// 全局命令发送端。由 `kernel.rs` 在启动时通过 `init_command_channel` 设置一次。
static SENDER: OnceLock<CommandSender> = OnceLock::new();

/// 初始化全局命令通道。
///
/// **必须**在应用启动早期（创建任何可能调用 `send` 的组件之前）调用。
/// 重复调用时静默忽略后续调用（`OnceLock::set` 保证只写入一次）。
///
/// # Panics
///
/// 仅在 `OnceLock` 已被设置时再次调用会静默失败（不会 panic），
/// 但生产代码不应依赖此行为——应在唯一的位置调用一次。
pub fn init_command_channel(sender: CommandSender) {
    if SENDER.set(sender).is_err() {
        warn!("AppCommand 全局通道已被初始化，忽略重复调用");
    }
}

/// 发送应用级命令到消费者 task。
///
/// 使用 `try_send`（非阻塞）：生产者（TrayManager 的同步回调、BuiltinCommandExecutor
/// 的 async execute）都不会因通道满而被阻塞。消费者 task 处理速度远快于人工操作频率，
/// buffer 容量 32 在实践中足够。若通道满，记 warn 日志并丢弃（不 panic）。
///
/// # 通道未初始化时
///
/// 若 `init_command_channel` 未被调用（通常是启动顺序错误），记 error 日志并静默丢弃。
pub fn send(cmd: AppCommand) {
    match SENDER.get() {
        Some(sender) => {
            if let Err(e) = sender.try_send(cmd) {
                warn!("发送 AppCommand 失败: {}", e);
            }
        }
        None => {
            tracing::error!(
                "AppCommand 通道未初始化，命令 {:?} 被丢弃。请确保 kernel.rs 中调用了 init_command_channel",
                cmd
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::BuiltinCommandTarget;

    #[test]
    fn builtin_command_target_roundtrips_all_variants_and_rejects_empty_plugin_id() {
        let cases = [
            (BuiltinCommandTarget::ShowSettings, "ShowSettings"),
            (BuiltinCommandTarget::AskAi, "AskAi"),
            (BuiltinCommandTarget::CheckUpdate, "CheckUpdate"),
            (BuiltinCommandTarget::RefreshDatabase, "RefreshDatabase"),
            (BuiltinCommandTarget::ReregisterHotkeys, "ReregisterHotkeys"),
            (BuiltinCommandTarget::ToggleGameMode, "ToggleGameMode"),
            (BuiltinCommandTarget::ExitProgram, "ExitProgram"),
            (
                BuiltinCommandTarget::OpenPluginSettings("file-search".to_string()),
                "OpenPluginSettings:file-search",
            ),
        ];

        for (target, expected_payload) in cases {
            assert_eq!(target.to_payload(), expected_payload);
            assert_eq!(BuiltinCommandTarget::parse(expected_payload), Some(target));
        }

        assert_eq!(BuiltinCommandTarget::parse("OpenPluginSettings:"), None);
        assert_eq!(BuiltinCommandTarget::parse("OpenPluginSettings:   "), None);
        assert_eq!(BuiltinCommandTarget::parse("UnknownCommand"), None);
    }
}
