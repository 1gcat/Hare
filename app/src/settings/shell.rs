//! 设置窗口外壳协调器：侧栏分类导航、统一标题栏、7 域 `SettingsSubView` 守卫编排与 `Esc`/关窗保护。

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use futures::channel::oneshot;
use gpui_kit::base::{GlobalState, StyledExt as _};
use gpui_kit::component::WindowExt as _;
use gpui_kit::component::button::{Button, ButtonVariant, ButtonVariants as _};
use gpui_kit::component::input::{
    AnyInputState, Escape, Input, InputEvent, InputState, TextareaState,
};
use gpui_kit::component::kbd::Kbd;
use gpui_kit::component::notification::Notification;
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::tab::{Tab, TabBar};
use gpui_kit::component::{
    ActiveTheme as _, Icon, IconName, Sizable as _, ThemeStyled as _, TitleBar, h_flex, v_flex,
    window_corner_radii,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, AnyWindowHandle, App, AppContext as _, Context, Entity, FocusHandle,
    Focusable as _, InteractiveElement as _, IntoElement, KeyDownEvent, ParentElement, Pixels,
    Render, ScrollHandle, SharedString, StatefulInteractiveElement as _, Styled, Subscription,
    Task, Window, div, rems,
};
use hare_core::core::agent::{AgentReference, HELP_AGENT_CONFIG_ID, ManualHit};
use hare_core::core::config::appearance_settings::{
    APPEARANCE_CONFIG_ID, DEFAULT_THEME, THEME_OPTIONS,
};
use hare_core::core::config::models::ComponentInfo;
use hare_core::core::config::{
    ConfigManager, GENERAL_CONFIG_ID, HOTKEY_CONFIG_ID, SMART_TRIGGER_CONFIG_ID,
    WINDOW_BEHAVIOR_CONFIG_ID,
};
use hare_core::core::host::{Host as _, SettingsNavigationTarget};
use hare_core::core::model::MODEL_CONFIG_ID;
use hare_core::runtime;
use hare_core::state::app_state::AppState;
use hare_plugin_api::config::{ComponentType, SettingsContribution};
use hare_plugin_api::plugin::{PluginInfo, PluginKind, PluginRuntimeState};
use serde_json::Value;

use crate::host::{GpuiHost, HostEvent, SettingsCloseDecision};
use crate::image_cache::BoundedImageRegistry;
use crate::shell::{PluginUiHost, Surface};
use crate::theme;

use super::chrome;

use super::about::AboutPage;
use super::appearance_preview;
use super::assistant::AssistantPage;
use super::debug::DebugPage;
use super::form::{
    ComponentForm, PluginComponentScope, RevealTarget, pipeline_type_key, pipeline_type_label_key,
    resolve_reveal_target_field, sort_category_components, sync_window_position_in_buffers,
    value_text,
};
use super::models::ModelsPage;
use super::plugins::PluginsPage;
use super::{CloseSettings, CloseSettingsWindow, FocusSettingsSearch, SETTINGS_KEY_CONTEXT};

/// 「问 AI」提问框输入触发说明书直达检索的防抖延迟（毫秒）。
const ASSISTANT_MANUAL_SEARCH_DEBOUNCE_MS: u64 = 80;
/// 侧栏全局跨页搜索的防抖延迟（毫秒）。
const GLOBAL_SEARCH_DEBOUNCE_MS: u64 = 80;
/// 侧栏全局跨页搜索最大返回条数。
const GLOBAL_SEARCH_LIMIT: usize = 50;
/// 字段定位高光自动消隐延迟（毫秒）。
const REVEAL_FIELD_HIGHLIGHT_MS: u64 = 1500;

/// 侧栏「快捷键」分类使用的 Lucide 24×24 键盘图标 SVG（`gpui-kit-assets` 默认图标集未收录 `keyboard.svg`）。
const KEYBOARD_SVG: &[u8] = br#"<svg xmlns="http://www.w3.org/2000/svg" width="24" height="24" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><path d="M10 8h.01" /><path d="M12 12h.01" /><path d="M14 8h.01" /><path d="M16 12h.01" /><path d="M18 8h.01" /><path d="M6 8h.01" /><path d="M7 16h10" /><path d="M8 12h.01" /><rect width="20" height="16" x="2" y="4" rx="2" /></svg>"#;

/// 单次主题模式异步落盘完成后的串行队列流转指令（仅限 `settings::shell` 内部与单元测试使用）。
#[derive(Debug, PartialEq, Eq)]
enum ThemeSaveFinishAction {
    /// 在途期间仍有更新的目标主题模式排队：立即按序派发合并后的下一条写盘任务。
    DispatchNext {
        /// 排队合并后的最新目标主题模式。
        next_mode: String,
        /// 下一条待派发写盘对应的单调递增序号。
        next_seq: u64,
        /// 前一次已完成写盘若失败则携带错误文本用于提示（不回滚缓存，待最新任务收敛）。
        prior_error: Option<String>,
    },
    /// 队列已清空且最近一次写盘成功且序号匹配最新请求。
    IdleSucceeded {
        /// 本次成功落盘的主题模式。
        mode: String,
    },
    /// 队列已清空且最近一次写盘失败，需从 `ConfigManager` 回滚缓存并弹错提示。
    IdleFailed {
        /// 失败原因文本。
        error: String,
    },
    /// 过时回调（序号落后于最新请求），静默丢弃。
    Stale,
}

/// 侧栏主题快捷切换串行持久化队列（单在途序号 + 最新目标合并槽 + 单调递增序号）。
///
/// 仅限 `SettingsShell` 内部使用，确保快速连续点击主题切换器时严格串行写盘并收敛至最终选中模式。
#[derive(Debug, Default)]
struct ThemeModeSaveQueue {
    /// 当前正在后台 `persist_theme_mode` 执行中的请求序号；`None` 表示当前无在途写盘。
    in_flight_seq: Option<u64>,
    /// 在途期间新到达的目标主题模式合并槽（后写覆写前写）。
    pending_theme_mode: Option<String>,
    /// 单调递增的主题保存序号，用于防止陈旧/乱序回调覆写状态。
    theme_save_seq: u64,
}

impl ThemeModeSaveQueue {
    /// 队列是否忙碌（存在在途落盘或尚有待发合并模式）。
    ///
    /// 返回：存在在途或排队写盘时返回 `true`，空闲返回 `false`。
    fn is_busy(&self) -> bool {
        self.in_flight_seq.is_some() || self.pending_theme_mode.is_some()
    }

    /// 入队目标主题模式；空闲时占槽并返回 `(mode, seq)` 立即派发，忙碌时覆写合并槽并返回 `None`。
    ///
    /// 参数：`mode` - 已规范化的目标主题模式字符串。
    /// 返回：需要立即派发时返回 `Some((mode, seq))`，否则返回 `None`。
    fn enqueue(&mut self, mode: String) -> Option<(String, u64)> {
        self.theme_save_seq = self.theme_save_seq.wrapping_add(1);
        if self.in_flight_seq.is_some() {
            self.pending_theme_mode = Some(mode);
            return None;
        }
        self.in_flight_seq = Some(self.theme_save_seq);
        Some((mode, self.theme_save_seq))
    }

    /// 在途写盘任务结束时推进队列状态，返回串行派发、空闲成功、失败回滚或过时丢弃指令。
    ///
    /// 参数：`seq` - 完成任务分配的序号；`completed_mode` - 完成任务写入的模式；`result` - 后台写盘结果。
    /// 返回：`ThemeSaveFinishAction`。
    fn on_finish(
        &mut self,
        seq: u64,
        completed_mode: String,
        result: Result<(), String>,
    ) -> ThemeSaveFinishAction {
        if self.in_flight_seq != Some(seq) {
            return ThemeSaveFinishAction::Stale;
        }
        if let Some(next_mode) = self.pending_theme_mode.take() {
            let next_seq = self.theme_save_seq;
            self.in_flight_seq = Some(next_seq);
            return ThemeSaveFinishAction::DispatchNext {
                next_mode,
                next_seq,
                prior_error: result.err(),
            };
        }
        self.in_flight_seq = None;
        match result {
            Ok(()) => ThemeSaveFinishAction::IdleSucceeded {
                mode: completed_mode,
            },
            Err(error) => ThemeSaveFinishAction::IdleFailed { error },
        }
    }
}

/// 当前设置页路由（仅限 `settings` 模块内部使用）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(super) enum Page {
    /// 组件设置与搜索管道设置。
    #[default]
    Component,
    /// 模型管理专属工作台。
    Models,
    /// 插件管理。
    Plugins,
    /// 关于。
    About,
    /// AI 助手。
    Assistant,
    /// 调试检查器。
    Debug,
    /// 第三方插件脚本设置页。
    PluginSettings,
}

/// 侧栏分类导航标识（仅限 `settings` 模块内部使用）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Category {
    /// 常规设置。
    Core,
    /// 快捷键设置。
    Hotkeys,
    /// 外观设置。
    Appearance,
    /// 模型管理。
    Models,
    /// 搜索管道。
    Pipeline,
    /// 插件管理页。
    Plugins,
    /// 关于页。
    About,
    /// AI 助手页。
    Assistant,
    /// 调试页。
    Debug,
}

/// 全局跨页搜索命中后的跳转目标（仅限 `settings` 模块内部使用）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum GlobalSearchTarget {
    /// 跳转到指定组件的特定字段并滚动高亮定位。
    Field {
        /// 目标组件 ID。
        component_id: String,
        /// 目标字段键（顶层键或 `父key.子key`）。
        field_key: String,
    },
    /// 跳转到指定可配置组件（例如无字段的管道组件）。
    Component(String),
    /// 跳转到左侧一级静态分类页。
    Category(Category),
    /// 跳转到已安装插件的设置页。
    Plugin(String),
}

/// 全局跨页搜索的单条展示结果（仅限 `settings` 模块内部使用）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct GlobalSearchHit {
    /// 主标题（字段标签、页面名、组件名或插件名）。
    pub(super) title: String,
    /// 次要说明文案（空串表示无说明）。
    pub(super) description: String,
    /// 层级面包屑路径（如 `外观 › 外观设置 › 配色` 或 `插件 › 翻译`）。
    pub(super) breadcrumb: String,
    /// 命中跳转目标。
    pub(super) target: GlobalSearchTarget,
    /// 相关性得分（越大越靠前）。
    pub(super) score: u32,
}

/// 全局跨页搜索的静态顶层页面索引项（仅限 `settings::shell` 内部与单元测试使用）。
#[derive(Debug, Clone)]
pub(super) struct GlobalSearchStaticPage {
    /// 目标分类。
    pub(super) category: Category,
    /// 页面显示标题（已按当前语言翻译）。
    pub(super) title: String,
    /// 页面简介（已按当前语言翻译）。
    pub(super) description: String,
}

/// 全局跨页搜索的无字段组件索引项（仅限 `settings::shell` 内部与单元测试使用）。
#[derive(Debug, Clone)]
pub(super) struct GlobalSearchComponentItem {
    /// 组件 ID。
    pub(super) component_id: String,
    /// 组件显示名（已按当前语言翻译）。
    pub(super) name: String,
    /// 组件说明（已按当前语言翻译）。
    pub(super) description: String,
    /// 层级面包屑。
    pub(super) breadcrumb: String,
}

/// 全局跨页搜索的插件索引项（仅限 `settings::shell` 内部与单元测试使用）。
#[derive(Debug, Clone)]
pub(super) struct GlobalSearchPluginItem {
    /// 插件 ID。
    pub(super) plugin_id: String,
    /// 插件显示名（已按当前语言翻译）。
    pub(super) name: String,
    /// 插件说明（已按当前语言翻译）。
    pub(super) description: String,
}

/// 各个子域向外壳协调器上报的统一守卫状态快照（仅限 `settings` 模块内部使用）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(super) struct SubViewGuardState {
    /// 是否正在录制快捷键（最高优先级，仅取消录制）。
    pub(super) hotkey_recording: bool,
    /// 是否正在子页面内进行行内文本编辑（如「问 AI」会话标题重命名）。
    pub(super) inline_editing: bool,
    /// 当前是否处于需按 `Esc` 退回插件列表的二级子页（脚本设置页或原生 schema 子页）。
    pub(super) in_subpage: bool,
    /// 当前子页面是否存在未持久化修改。
    pub(super) dirty: bool,
    /// 当前可配置组件是否采用 `CommitPolicy::ImmediateAllowed` 即时保存策略。
    pub(super) is_immediate: bool,
    /// 当前表单是否存在尚未修正的非法格式输入（如无效颜色表达式）。
    pub(super) has_invalid_input: bool,
}

/// 子页面响应一次 `Esc` 消解动作后的收尾指令（仅限 `settings` 模块内部使用）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum SubViewEscapeEffect {
    /// 子页面未消费该动作，交由外壳执行下一层兜底（如直接关窗或弹确认框）。
    Unhandled,
    /// 子页面已自行完成局部消解（如取消快捷键录制、收起调色盘或发起异步即时冲刷）。
    Consumed,
    /// 子页面已取消行内重命名态，需把键盘焦点回收至设置窗口根视图以防失焦误提交。
    ConsumedFocusShell,
    /// 子页面已卸载自身二级上下文并请求外壳切回 `Page::Plugins` 插件管理列表。
    ExitToPluginsPage,
}

/// 各个设置子域必须遵循的统一守卫契约（仅限 `settings` 模块内部使用）。
///
/// 通过将未保存修改检测、浮层/IME 状态探测、`Esc` 局部消解、即时保存冲刷及弃稿回滚抽象为统一接口，
/// 防止拆分后的 6 个子域在切页、`Esc` 与关闭设置窗口时遗漏保护。
pub(super) trait SettingsSubView {
    /// 返回子页面当前的守卫状态快照（用于外壳计算分层 `Esc` 与关窗确认）。
    fn guard_state(&self) -> SubViewGuardState;

    /// 判断当前子页面是否存在会阻止切页、重置或重载覆盖的未完成编辑。
    fn has_pending_edits(&self) -> bool;

    /// 判断当前子页面是否持有仍处于打开态的非模态内部弹层（如游离颜色选择器 `Popover`）。
    fn has_open_overlay(&self, cx: &App) -> bool;

    /// 判断当前子页面内部聚焦输入框是否正处于 IME 组合预编辑态。
    fn has_composing_input(&self, window: &Window, cx: &App) -> bool;

    /// 尝试消费来自外壳优先栈的局部 `Esc` 回退动作。
    fn try_handle_escape(
        &mut self,
        window: &mut Window,
        cx: &mut Context<SettingsShell>,
    ) -> SubViewEscapeEffect;

    /// 当当前子页面为脏态且支持即时保存策略时，立即取消防抖并落盘后执行 `target`；否则返回 `false`。
    fn flush_and_close(
        &mut self,
        target: FlushTarget,
        window: &mut Window,
        cx: &mut Context<SettingsShell>,
    ) -> bool;

    /// 放弃当前子页面中的所有未保存草稿并恢复已持久化快照。
    fn discard(&mut self, window: &mut Window, cx: &mut Context<SettingsShell>);
}

/// 设置窗口外壳向 `escape_context_from_guards` 传入的窗口级输入状态（仅限 `settings::shell` 使用）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(super) struct EscapeWindowInputs {
    /// 当前是否存在激活的模态对话框或侧边抽屉（`Dialog` / `AlertDialog` / `Sheet`）。
    pub(super) has_dialog_or_sheet: bool,
    /// 应用全局延迟弹出栈是否仍有激活弹层（涵盖 `Select` / `DropdownMenu` / `Popover`）。
    pub(super) in_deferred_overlay: bool,
    /// 当前聚焦输入框是否处于输入法 IME 组合预编辑态。
    pub(super) ime_composing: bool,
    /// 侧栏筛选输入框当前是否持有焦点。
    pub(super) filter_focused: bool,
    /// 侧栏筛选输入框当前是否包含非空文本。
    pub(super) filter_has_text: bool,
}

/// 设置窗口 `Esc` 分层消解的纯输入快照。
///
/// 仅限 `app/src/settings/shell.rs` 决策函数与单元测试构造使用，不耦合 GPUI 窗口或实体句柄。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(super) struct SettingsEscapeContext {
    /// 是否正在录制快捷键（最高优先级：在无模态弹窗时仅取消录制，不关闭窗口）。
    pub(super) hotkey_recording: bool,
    /// 当前是否存在激活的模态对话框或侧边抽屉（`Dialog` / `AlertDialog` / `Sheet`）。
    pub(super) has_dialog_or_sheet: bool,
    /// 当前是否存在已展开的颜色选择器弹层（`ColorPicker` 使用非失焦自动关闭的 `Popover`）。
    pub(super) has_open_color_picker: bool,
    /// 应用全局延迟弹出栈是否仍有激活弹层（涵盖 `Select` / `DropdownMenu` / `Popover`）。
    pub(super) in_deferred_overlay: bool,
    /// 当前聚焦输入框是否处于输入法 IME 组合预编辑态。
    pub(super) ime_composing: bool,
    /// 是否正在「问 AI」历史栏行内重命名会话标题。
    pub(super) renaming_assistant: bool,
    /// 侧栏筛选输入框当前是否持有焦点。
    pub(super) filter_focused: bool,
    /// 侧栏筛选输入框当前是否包含非空文本。
    pub(super) filter_has_text: bool,
    /// 当前激活的设置页面。
    pub(super) page: Page,
    /// 是否处于从插件管理页进入的原生 schema 设置子页（`plugin_component_scope.is_some()`）。
    pub(super) in_plugin_schema_subpage: bool,
    /// 当前组件设置草稿是否存在尚未落盘的修改。
    pub(super) dirty: bool,
    /// 当前组件是否声明为即时保存策略（`CommitPolicy::ImmediateAllowed`）。
    pub(super) is_immediate: bool,
    /// 当前组件是否存在未修正的非法颜色手工输入。
    pub(super) has_invalid_color: bool,
}

/// 设置窗口 `Esc` 分层消解结果枚举。
///
/// 由 `resolve_settings_escape_action` 产出，由 `SettingsShell::handle_close_settings` 消费执行。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum SettingsEscapeOutcome {
    /// 正在录制快捷键：取消录制并消费 `Esc`。
    ConsumeRecording,
    /// 输入法处于组合预编辑态：仅消费组字取消，不触发清除/回退/关窗。
    ConsumeIme,
    /// 存在框架模态或延迟弹出层（`Dialog` / `Sheet` / `Select` / `DropdownMenu`）：阻塞外层动作，防止穿透关窗。
    BlockOverlay,
    /// 存在焦外仍打开的颜色选择器 `Popover`：先收起调色盘弹层，不关闭设置窗。
    DismissColorPicker,
    /// 正在行内重命名「问 AI」会话标题：取消重命名并恢复原标题。
    CancelAssistantRename,
    /// 侧栏筛选框存在非空文本（无论是否聚焦）：清空搜索并返回当前页。
    ClearFilter,
    /// 处于插件脚本设置页或可安全退出的插件原生 schema 子页：返回插件管理列表。
    ExitPluginSubpage,
    /// `Page::Component` 即时保存组件在防抖窗口内且无非法颜色：立即冲刷保存，待落盘成功后关闭设置窗。
    FlushImmediateAndClose,
    /// 手动保存组件存在未提交修改或存在非法颜色输入：弹出放弃确认弹窗后再关闭或回退子页。
    ConfirmDiscardBeforeClose,
    /// 其余干净态：直接隐藏或关闭设置窗。
    CloseNow,
}

/// 放弃未保存草稿二次确认弹窗确认后的目标流向（仅限 `settings::shell` 内部使用）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DiscardTarget {
    /// 放弃修改后隐藏/关闭设置窗口（`Esc` 主窗口关闭、标题栏关闭按钮、`on_window_should_close`）。
    CloseWindow,
    /// 放弃修改后退出插件原生 schema 子页并返回插件管理列表（子页内按 `Esc`）。
    ExitPluginSubpage,
}

/// 即时保存冲刷请求成功落盘后应当执行的收尾目标（仅限 `settings` 模块内部使用）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum FlushTarget {
    /// 异步保存确认成功后隐藏或关闭设置窗口。
    CloseWindow,
    /// 异步保存确认成功后退出插件原生 schema 设置子页并返回插件列表。
    ExitPluginSubpage,
}

/// 异步即时保存回调结束后的视图流向决策（仅限 `settings` 模块内部使用）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum PostFlushAction {
    /// 保持当前页面/窗口停驻（保存失败、保存期间状态变动或非冲刷保存）。
    StayOpen,
    /// 保存成功且仍满足关闭条件：隐藏/关闭设置窗口。
    HideWindow,
    /// 保存成功且仍处于插件 schema 子页：退出至插件列表。
    ExitPluginSubpage,
}

/// 标题栏关闭按钮或 `Cmd+W` 触发的统一关窗保护决策（仅限 `settings::shell` 使用）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum CloseGuardAction {
    /// 存在待提交手动草稿或非法格式输入：弹出弃稿二次确认对话框。
    ConfirmDiscard,
    /// 即时保存组件存在待落盘修改：取消防抖并等待写盘完成后关闭窗口。
    FlushAndClose,
    /// 当前处于干净态或非可配置页：直接隐藏/关闭设置窗口。
    CloseNow,
}

/// 切页/导航前根据当前子视图守卫状态裁决的阻断类型（决定确认弹窗文案，仅限 `settings::shell` 使用）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum NavigationGuardKind {
    /// 存在尚未保存的配置草稿修改（可能同时包含非法输入）。
    UnsavedChanges,
    /// 草稿本身未偏离已保存值，但输入框中仍残留格式无效的文本（如无效颜色/数字）。
    InvalidInputOnly,
}

/// 导航被未保存更改或非法输入拦截后，待用户弹窗确认丢弃再继续执行的目标（仅限 `settings` 模块使用）。
#[derive(Clone)]
pub(super) enum PendingNavigation {
    /// 切换左侧主分类。
    Category(Category),
    /// 跳转到「问 AI」页并预填且聚焦全局搜索查询词。
    AskAi(String),
    /// 跳转到指定可配置组件（可选单字段过滤）。
    Component {
        component_id: String,
        field: Option<String>,
    },
    /// 切换搜索管道组件类型分组页签。
    PipelineGroup(String),
    /// 打开插件管理页中的插件设置（脚本设置页或原生 schema 子页）。
    PluginSettings(Box<PluginInfo>),
    /// 跳转到插件管理页并按查询词预填插件筛选框。
    PluginsWithFilter(String),
    /// 跳转到插件管理页并高亮滚动定位到指定插件行。
    RevealPlugin(String),
    /// 目标插件已卸载或不存在：切回插件管理页并弹出缺失提示。
    MissingPlugin(String),
    /// 在插件原生 schema 子页内切换所属组件页签。
    PluginScopeComponent(String),
    /// 退出插件原生 schema 子页并返回插件管理列表。
    ClosePluginComponentSettings,
}

/// 设置窗口通知气泡统一去重标记类型（供全设置页各子域配合 `Notification::id1` 共用）。
pub(super) struct SettingsToastTag;

/// 设置窗口外壳协调器视图（对外以 `SettingsView` 导出）。
pub struct SettingsShell {
    /// 内核状态。
    pub(super) state: Arc<AppState>,
    /// 宿主窗口出口。
    pub(super) host: Arc<GpuiHost>,
    /// 当前设置窗口句柄，用于过滤应用级 `observe_keystrokes` 回调。
    window_handle: AnyWindowHandle,
    /// 本设置窗实例在 `GpuiHost` 中绑定的单调令牌（防旧 `Drop` 误清或卸载新窗状态）。
    instance_token: Option<u64>,
    /// 本实例是否已执行过宿主销毁路径或因绑定前取消而放弃所有权（避免 `Drop` 重复释放脚本视图）。
    closed_by_host: bool,
    /// 根视图焦点句柄，用于承载 `SettingsWindow` 上下文并兜底空焦点按键。
    pub(super) focus_handle: FocusHandle,
    /// 记录本次按键循环中 `Escape` Capture 阶段是否命中输入法组合态。
    ime_escape_consumed: bool,
    /// 全部可配置组件元信息缓存。
    pub(super) components: Vec<ComponentInfo>,
    /// 当前侧栏激活分类。
    pub(super) category: Category,
    /// 当前右侧展示页面。
    pub(super) page: Page,
    /// 侧栏全局搜索输入框。
    filter_input: Entity<InputState>,
    /// 侧栏全局搜索关键词。
    pub(super) filter_query: String,
    /// 全局跨页搜索当前结果列表。
    global_search_hits: Vec<GlobalSearchHit>,
    /// 全局跨页搜索键盘高亮下标。
    global_search_selected: usize,
    /// 全局跨页搜索单调递增修订号（用于丢弃过时防抖任务）。
    global_search_revision: u64,
    /// 全局跨页搜索是否处于 80ms 防抖等待中（避免首帧闪烁空态）。
    global_search_pending: bool,
    /// 全局跨页搜索防抖前台任务句柄（覆写或清空时自动取消前序定时器）。
    global_search_task: Option<Task<()>>,
    /// 全局跨页搜索结果列表滚动句柄（用于键盘上下导航滚动跟随）。
    global_search_scroll: ScrollHandle,
    /// 当前缓存的主题模式（`system` / `light` / `dark`），避免 `render_theme_switcher` 每帧反序列化外观配置。
    cached_theme_mode: String,
    /// 侧栏主题快捷切换串行持久化队列（单在途 + 最新目标合并槽 + 单调序号）。
    theme_save_queue: ThemeModeSaveQueue,
    /// 「问 AI」提问框输入触发说明书直达检索的 80ms 防抖前台任务句柄（覆写或清空时自动取消前序定时器）。
    pub(super) assistant_manual_search_task: Option<Task<()>>,
    /// 通用 Schema 表单编辑器与搜索管道主从状态（域 1 & 2）。
    pub(super) form: ComponentForm,
    /// 模型管理专属页状态（域 7）。
    pub(super) models: ModelsPage,
    /// 插件管理与第三方插件脚本设置页状态（域 3）。
    pub(super) plugins: PluginsPage,
    /// 「问 AI」双栏页面子视图状态（域 4）。
    pub(super) assistant: AssistantPage,
    /// 调试检查器子视图状态（域 5）。
    pub(super) debug: DebugPage,
    /// 关于页面子视图状态（域 6）。
    pub(super) about: AboutPage,
    /// 视图级订阅句柄。
    pub(super) subscriptions: Vec<Subscription>,
    /// 宿主事件监听任务。
    _event_task: Task<()>,
}

impl SettingsShell {
    /// 创建设置窗口视图，装配 7 个设置子域并订阅宿主事件与筛选输入。
    ///
    /// 参数：`state` - 应用内核状态；`host` - GPUI 宿主；`plugin_ui` - 可选脚本宿主；
    /// `window`/`cx` - GPUI 上下文。
    /// 返回：初始化完成的 `SettingsShell`。
    pub fn new(
        state: Arc<AppState>,
        host: Arc<GpuiHost>,
        plugin_ui: Option<Rc<RefCell<PluginUiHost>>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let assistant_input = cx.new(|cx| {
            TextareaState::new(window, cx)
                .placeholder(tr(&state, "settings.assistant.placeholder"))
                .submit_on_enter(true)
                .auto_grow(1, 5)
        });
        let assistant_search_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(tr(&state, "settings.assistant.searchPlaceholder"))
        });
        let filter_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder(tr(&state, "settings.searchPlaceholder"))
        });
        let assistant = AssistantPage::new(
            &state,
            &state.agent_service(),
            assistant_input,
            assistant_search_input,
            window,
            cx,
        );
        let config = state.get_config_manager();
        let components = config.get_all_components();
        let cached_theme_mode = read_theme_mode(&config);
        let selected_component = default_component_id(&config, &components);

        let event_receiver = host.subscribe();
        let event_task = cx.spawn_in(window, async move |this, cx| {
            let mut receiver = event_receiver;
            loop {
                match receiver.recv().await {
                    Ok(event) => {
                        let _ = this.update_in(cx, |this, window, cx| {
                            this.on_host_event(event, window, cx);
                        });
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(skipped)) => {
                        tracing::warn!("设置窗口宿主事件积压，跳过 {skipped} 条，触发完整重同步");
                        let _ = this.update_in(cx, |this, window, cx| {
                            this.resync_after_lag(window, cx);
                        });
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                }
            }
        });

        let form = ComponentForm::new(state.clone());
        let models = ModelsPage::new(state.clone(), window, cx);
        let pending_target = host.take_pending_settings_target();
        let (initial_category, initial_page) = match &pending_target {
            Some(SettingsNavigationTarget::About) => (Category::About, Page::About),
            Some(SettingsNavigationTarget::Assistant) => (Category::Assistant, Page::Assistant),
            Some(SettingsNavigationTarget::PluginSettings(_)) => (Category::Plugins, Page::Plugins),
            None | Some(SettingsNavigationTarget::Default) => (Category::Core, Page::Component),
        };
        let window_handle = window.window_handle();
        let focus_handle = cx.focus_handle();
        let mut view = Self {
            state,
            host,
            window_handle,
            instance_token: None,
            closed_by_host: false,
            focus_handle,
            ime_escape_consumed: false,
            components,
            category: initial_category,
            page: initial_page,
            filter_input,
            filter_query: String::new(),
            global_search_hits: Vec::new(),
            global_search_selected: 0,
            global_search_revision: 0,
            global_search_pending: false,
            global_search_task: None,
            global_search_scroll: ScrollHandle::new(),
            cached_theme_mode,
            theme_save_queue: ThemeModeSaveQueue::default(),
            assistant_manual_search_task: None,
            form,
            models,
            plugins: PluginsPage::new(plugin_ui),
            assistant,
            debug: DebugPage::default(),
            about: AboutPage::default(),
            subscriptions: Vec::new(),
            _event_task: event_task,
        };
        view.refresh_smart_trigger_settings();
        view.init_models_subscriptions(window, cx);
        view.init_plugins_subscriptions(window, cx);
        view.init_assistant_subscriptions(window, cx);
        if view.category == Category::Plugins {
            // 冷启动落到插件分类时预先填充插件列表，确保脚本设置页返回或打开失败回落时列表非空。
            view.reload_plugins(cx);
        }

        let assistant_subscription = cx.subscribe_in(
            &view.assistant.input,
            window,
            |this, input, event, window, cx| match event {
                InputEvent::PressEnter { shift: false, .. } => {
                    this.ask_assistant(window, cx);
                }
                InputEvent::Change => {
                    let value = input.read(cx).value().to_string();
                    let has_text = !value.trim().is_empty();
                    let mut changed = false;
                    if this.assistant.ui.input_has_text != has_text {
                        this.assistant.ui.input_has_text = has_text;
                        changed = true;
                    }
                    if !has_text {
                        this.assistant_manual_search_task = None;
                        if !this.assistant.ui.direct_jump_hits.is_empty() {
                            this.assistant.ui.direct_jump_hits.clear();
                            changed = true;
                        }
                        if changed {
                            cx.notify();
                        }
                        return;
                    }
                    if changed {
                        cx.notify();
                    }
                    let query = value;
                    this.assistant_manual_search_task =
                        Some(cx.spawn_in(window, async move |this, cx| {
                            cx.background_executor()
                                .timer(Duration::from_millis(ASSISTANT_MANUAL_SEARCH_DEBOUNCE_MS))
                                .await;
                            let _ = this.update_in(cx, |this, _window, cx| {
                                let current = this.assistant.input.read(cx).value().to_string();
                                if current != query {
                                    return;
                                }
                                let hits = if current.trim().is_empty() {
                                    Vec::new()
                                } else {
                                    this.state.agent_service().search_manual(&current, 5)
                                };
                                if this.assistant.ui.direct_jump_hits != hits {
                                    this.assistant.ui.direct_jump_hits = hits;
                                    cx.notify();
                                }
                            });
                        }));
                }
                _ => {}
            },
        );
        view.subscriptions.push(assistant_subscription);

        let assistant_search_subscription = cx.subscribe_in(
            &view.assistant.search_input,
            window,
            |this, input, event, _window, cx| {
                if matches!(event, InputEvent::Change) {
                    this.assistant.ui.search_query = input.read(cx).value().to_string();
                    this.assistant
                        .ui
                        .reload_summaries_from_service(&this.state.agent_service());
                    cx.notify();
                }
            },
        );
        view.subscriptions.push(assistant_search_subscription);

        let filter_subscription = cx.subscribe_in(
            &view.filter_input,
            window,
            |this, input, event, window, cx| match event {
                InputEvent::Change => {
                    this.filter_query = input.read(cx).value().to_string();
                    this.global_search_revision = this.global_search_revision.wrapping_add(1);
                    this.global_search_selected = 0;
                    if this.filter_query.trim().is_empty() {
                        this.global_search_task = None;
                        this.global_search_pending = false;
                        this.global_search_hits.clear();
                        cx.notify();
                        return;
                    }
                    let query = this.filter_query.clone();
                    let rev = this.global_search_revision;
                    this.global_search_pending = true;
                    this.global_search_task = Some(cx.spawn_in(window, async move |this, cx| {
                        cx.background_executor()
                            .timer(Duration::from_millis(GLOBAL_SEARCH_DEBOUNCE_MS))
                            .await;
                        let _ = this.update_in(cx, |this, _window, cx| {
                            if this.global_search_revision != rev || this.filter_query != query {
                                return;
                            }
                            this.recompute_global_search_hits(false);
                            cx.notify();
                        });
                    }));
                    cx.notify();
                }
                InputEvent::PressEnter { .. } => {
                    if this.filter_query.trim().is_empty() {
                        return;
                    }
                    if this.global_search_pending {
                        this.recompute_global_search_hits(false);
                    }
                    if let Some(hit) = this
                        .global_search_hits
                        .get(this.global_search_selected)
                        .cloned()
                    {
                        this.jump_to_global_search_hit(hit, window, cx);
                    }
                }
                _ => {}
            },
        );
        view.subscriptions.push(filter_subscription);

        let is_default_start = matches!(
            pending_target,
            None | Some(SettingsNavigationTarget::Default)
        );
        if is_default_start && let Some(component_id) = selected_component {
            let category = view.category_for_component(&component_id);
            view.form.selected_component = Some(component_id);
            view.category = category;
            cx.spawn_in(window, async move |this, cx| {
                cx.background_executor()
                    .timer(Duration::from_millis(80))
                    .await;
                let _ = this.update_in(cx, |this, window, cx| {
                    if this.page == Page::Component && this.form.schema.is_none() {
                        this.load_component(window, cx);
                    }
                });
            })
            .detach();
        }

        view.focus_handle.focus(window, cx);

        match pending_target {
            Some(SettingsNavigationTarget::Assistant) => {
                view.assistant
                    .input
                    .update(cx, |input, cx| input.focus(window, cx));
            }
            Some(SettingsNavigationTarget::PluginSettings(plugin_id)) => {
                // `gpui_kit::open_window` 先执行视图构造再包裹 `base::Root::new` 注册 `WindowState`；
                // 延后到本轮 effect 刷新（`Root::new` 与 `WindowState` 均已就绪）再执行外部插件路由，
                // 避免 `has_active_dialog` / `push_notification` 在根状态就绪前触发 panic。
                let weak = cx.entity().downgrade();
                window.defer(cx, move |window, cx| {
                    let _ = weak.update(cx, |this, cx| {
                        this.navigate_to_external_target(
                            SettingsNavigationTarget::PluginSettings(plugin_id),
                            window,
                            cx,
                        );
                    });
                });
            }
            Some(SettingsNavigationTarget::About)
            | Some(SettingsNavigationTarget::Default)
            | None => {}
        }

        let activation_subscription = cx.observe_window_activation(window, |this, window, cx| {
            if window.is_window_active() && window.focused(cx).is_none() {
                this.focus_handle.focus(window, cx);
            }
        });
        view.subscriptions.push(activation_subscription);

        let focus_lost_subscription = cx.on_focus_lost(window, |this, window, cx| {
            let target = window
                .focus_lost_restore_target(cx)
                .unwrap_or_else(|| this.focus_handle.clone());
            target.focus(window, cx);
        });
        view.subscriptions.push(focus_lost_subscription);

        let keystroke_subscription = cx.observe_keystrokes(|this, event, window, cx| {
            if window.window_handle() != this.window_handle {
                return;
            }
            if should_handle_unfocused_escape(
                event.action.is_some(),
                window.focused(cx).is_some(),
                this.has_active_overlay(window, cx),
                this.form.is_hotkey_recording(),
                &event.keystroke.key,
                event.keystroke.modifiers.modified(),
            ) {
                this.handle_close_settings(&CloseSettings, window, cx);
            }
        });
        view.subscriptions.push(keystroke_subscription);

        let weak_close = cx.entity().downgrade();
        window.on_window_should_close(cx, move |window, cx| {
            let _ = weak_close.update(cx, |this, cx| {
                this.request_close_settings(window, cx);
            });
            false
        });

        view
    }

    /// 绑定当前设置窗在宿主中的唯一实例令牌。
    ///
    /// 参数：`token` - `GpuiHost::attach_settings` 返回的非零实例令牌。
    /// 返回：无。
    pub(crate) fn set_instance_token(&mut self, token: u64) {
        self.instance_token = Some(token);
    }

    /// 标记当前设置窗在完成宿主绑定前已被取消，阻止 `Drop` 误清理后续新窗口的宿主状态或脚本视图。
    ///
    /// 返回：无。
    pub(crate) fn mark_closed_without_attach(&mut self) {
        self.instance_token = None;
        self.closed_by_host = true;
        self.release_plugin_settings_view();
    }

    /// 根视图焦点句柄。
    pub(super) fn focus_handle(&self) -> &FocusHandle {
        &self.focus_handle
    }

    /// 读取当前语言译文。
    /// 参数：`key` - i18n key。
    /// 返回：译文；缺失时回退原文。
    pub(super) fn tr(&self, key: &str) -> String {
        tr(&self.state, key)
    }

    /// 当前右侧展示页。
    pub(super) fn page(&self) -> Page {
        self.page
    }

    /// 当前侧栏选中分类。
    pub(super) fn category(&self) -> Category {
        self.category
    }

    /// 侧栏搜索输入框。
    pub(super) fn filter_input(&self) -> &Entity<InputState> {
        &self.filter_input
    }

    /// 向窗口右上角推送持久化错误通知气泡（不自动隐藏，按 `key` 去重并附带「复制详情」按钮）。
    ///
    /// 参数：`key` - 去重标识；`title` - 错误标题；`detail` - 完整错误详情；
    /// `window`/`cx` - GPUI 窗口与视图上下文。
    /// 返回：无。
    pub(super) fn push_settings_error_toast(
        &self,
        key: impl Into<SharedString>,
        title: &str,
        detail: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let key: SharedString = key.into();
        let view = cx.entity().downgrade();
        let action_label = self.tr("settings.copyDetails");
        let copy_payload = if detail.is_empty() || detail == title {
            title.to_string()
        } else {
            format!("{title}: {detail}")
        };
        let btn_id: SharedString = format!("settings-toast-copy-{key}").into();
        let notification = Notification::error(detail.to_string())
            .title(title.to_string())
            .id1::<SettingsToastTag>(key)
            .autohide(false)
            .action(move |_, _, cx| {
                let view = view.clone();
                let copy_payload = copy_payload.clone();
                Button::new(btn_id.clone())
                    .label(action_label.clone())
                    .outline()
                    .on_click(cx.listener(move |toast, _, window, cx| {
                        let _ = view.update(cx, |shell, cx| {
                            shell.copy_text_with_toast(&copy_payload, "error.copied", window, cx);
                        });
                        toast.dismiss(window, cx);
                    }))
            });
        window.push_notification(notification, cx);
    }

    /// 向窗口右上角推送自动收起的成功通知气泡（按 `key` 去重）。
    ///
    /// 参数：`key` - 去重标识；`title` - 可选短标题；`message` - 正文；`window`/`cx` - GPUI 上下文。
    /// 返回：无。
    pub(super) fn push_settings_success_toast(
        &self,
        key: impl Into<SharedString>,
        title: Option<&str>,
        message: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let mut note = Notification::success(message).id1::<SettingsToastTag>(key.into());
        if let Some(title) = title {
            note = note.title(title.to_string());
        }
        window.push_notification(note, cx);
    }

    /// 向窗口右上角推送自动收起的信息或警告通知气泡（按 `key` 去重）。
    ///
    /// 参数：`key` - 去重标识；`warning` - 为 `true` 时使用警告态，否则使用信息态；
    /// `message` - 提示正文；`window`/`cx` - GPUI 上下文。
    /// 返回：无。
    pub(super) fn push_settings_notice_toast(
        &self,
        key: impl Into<SharedString>,
        warning: bool,
        message: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let note = if warning {
            Notification::warning(message)
        } else {
            Notification::info(message)
        }
        .id1::<SettingsToastTag>(key.into());
        window.push_notification(note, cx);
    }

    /// 当前分类中的可见组件（过滤无配置项的内部核心服务组件，按展示优先级稳定排序）。
    pub(super) fn category_components(&self, category: Category) -> Vec<ComponentInfo> {
        let config = self.state.get_config_manager();
        let mut components: Vec<ComponentInfo> = self
            .components
            .iter()
            .filter(|component| {
                !is_internal_core_component(&config, component)
                    && self.category_for_component(&component.component_id) == category
            })
            .cloned()
            .collect();
        sort_category_components(&mut components);
        components
    }

    /// 按组件 id 列表查找对应的组件信息（保持输入顺序）。
    /// 参数：`ids` - 组件 id 列表。
    /// 返回：在 `ConfigManager` 中已注册的组件信息列表。
    pub(super) fn components_by_ids(&self, ids: &[String]) -> Vec<ComponentInfo> {
        ids.iter()
            .filter_map(|id| {
                self.components
                    .iter()
                    .find(|component| component.component_id == *id)
                    .cloned()
            })
            .collect()
    }

    /// 分类显示名。
    pub(super) fn category_label(&self, category: Category) -> String {
        self.tr(match category {
            Category::Core => "settings.sidebar.general",
            Category::Hotkeys => "settings.sidebar.hotkeys",
            Category::Appearance => "settings.sidebar.appearance",
            Category::Models => "settings.sidebar.models",
            Category::Pipeline => "settings.sidebar.pipeline",
            Category::Plugins => "settings.sidebar.plugins",
            Category::About => "settings.sidebar.about",
            Category::Assistant => "settings.sidebar.assistant",
            Category::Debug => "settings.sidebar.debug",
        })
    }

    /// 按当前激活页签返回对应的只读子域守卫契约。
    fn active_subview(&self) -> &dyn SettingsSubView {
        match self.page {
            Page::Component => &self.form,
            Page::Models => &self.models,
            Page::Plugins | Page::PluginSettings => &self.plugins,
            Page::Assistant => &self.assistant,
            Page::Debug => &self.debug,
            Page::About => &self.about,
        }
    }

    /// 按当前激活页签返回对应的可变子域守卫契约。
    fn active_subview_mut(&mut self) -> &mut dyn SettingsSubView {
        match self.page {
            Page::Component => &mut self.form,
            Page::Models => &mut self.models,
            Page::Plugins | Page::PluginSettings => &mut self.plugins,
            Page::Assistant => &mut self.assistant,
            Page::Debug => &mut self.debug,
            Page::About => &mut self.about,
        }
    }

    /// 拦截输入法组合态下的 `Escape` 动作。
    ///
    /// 在 GPUI `Escape` Capture 阶段（早于 `InputState::escape` 清空 `ime_marked_range` 并调用
    /// `cx.propagate()`）记录组合态标志，并通过 `cx.defer_in` 在本次事件循环结束后自动复位，
    /// 确保本次 `Esc` 只取消 IME 组字，不会泄漏触发外层 `CloseSettings`。
    pub(super) fn capture_input_escape(
        &mut self,
        _: &Escape,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.has_composing_input(window, cx) {
            self.ime_escape_consumed = true;
            cx.defer_in(window, |this, _, _| {
                this.ime_escape_consumed = false;
            });
        }
        cx.propagate();
    }

    /// 响应 `CloseSettings` 动作（绑定 `Esc`），通过 `SettingsSubView` 守卫契约与 6 级优先级栈执行最顶层回退或关闭。
    pub(super) fn handle_close_settings(
        &mut self,
        _: &CloseSettings,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let ime_from_escape = std::mem::take(&mut self.ime_escape_consumed);
        let ime_composing = ime_from_escape || self.has_composing_input(window, cx);
        let active_guard = self.active_subview().guard_state();
        let active_has_open_overlay = self.active_subview().has_open_overlay(cx);
        let window_inputs = EscapeWindowInputs {
            has_dialog_or_sheet: window.has_active_dialog(cx) || window.has_active_sheet(cx),
            in_deferred_overlay: Self::is_in_deferred_overlay(cx),
            ime_composing,
            filter_focused: self.filter_input.focus_handle(cx).is_focused(window),
            filter_has_text: !self.filter_query.is_empty()
                || !self.filter_input.read(cx).value().is_empty(),
        };
        let ctx = escape_context_from_guards(
            self.page,
            active_guard,
            active_has_open_overlay,
            window_inputs,
        );
        match resolve_settings_escape_action(ctx) {
            SettingsEscapeOutcome::ConsumeRecording
            | SettingsEscapeOutcome::DismissColorPicker
            | SettingsEscapeOutcome::CancelAssistantRename
            | SettingsEscapeOutcome::ExitPluginSubpage => {
                let effect = self.active_subview_mut().try_handle_escape(window, cx);
                match effect {
                    SubViewEscapeEffect::ConsumedFocusShell => {
                        self.focus_handle.focus(window, cx);
                    }
                    SubViewEscapeEffect::ExitToPluginsPage => {
                        if self.page == Page::Component {
                            self.exit_plugin_component_subpage_now(window, cx);
                        } else {
                            self.page = Page::Plugins;
                            self.focus_handle.focus(window, cx);
                            cx.notify();
                        }
                    }
                    SubViewEscapeEffect::Consumed | SubViewEscapeEffect::Unhandled => {}
                }
            }
            SettingsEscapeOutcome::ConsumeIme | SettingsEscapeOutcome::BlockOverlay => {}
            SettingsEscapeOutcome::ClearFilter => {
                self.clear_filter_on_escape(window, cx);
            }
            SettingsEscapeOutcome::FlushImmediateAndClose => {
                let _ =
                    self.active_subview_mut()
                        .flush_and_close(FlushTarget::CloseWindow, window, cx);
            }
            SettingsEscapeOutcome::ConfirmDiscardBeforeClose => {
                let target = if self.active_subview().guard_state().in_subpage {
                    DiscardTarget::ExitPluginSubpage
                } else {
                    DiscardTarget::CloseWindow
                };
                self.confirm_discard_and_proceed(target, window, cx);
            }
            SettingsEscapeOutcome::CloseNow => {
                self.host.hide_settings_window();
            }
        }
    }

    /// 响应 `CloseSettingsWindow` 动作（macOS `Cmd+W`），跳过 `Esc` 分层回退，直接进入统一关窗保护。
    pub(super) fn handle_close_settings_window(
        &mut self,
        _: &CloseSettingsWindow,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.request_close_settings(window, cx);
    }

    /// 统一设置窗关闭入口（供 `TitleBar` 关闭按钮与系统 `on_window_should_close` 共用）。
    ///
    /// 若已有活跃弹窗或抽屉则直接跳过，防止重复弹窗；若当前子域存在未保存草稿或非法输入，
    /// 即时保存组件先取消防抖并等待异步保存确认成功后关闭，手动保存组件或非法输入则弹出三端
    /// 一致的 `AlertDialog` 确认是否放弃更改；其余干净态直接隐藏/关闭设置窗。
    pub(super) fn request_close_settings(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if window.has_active_dialog(cx) || window.has_active_sheet(cx) {
            return;
        }
        if self.form.cancel_hotkey_recording() {
            cx.notify();
        }
        self.form.dismiss_open_color_pickers(cx);
        let guard = self.active_subview().guard_state();
        match resolve_close_guard(self.page, guard) {
            CloseGuardAction::ConfirmDiscard => {
                self.confirm_discard_and_proceed(DiscardTarget::CloseWindow, window, cx);
            }
            CloseGuardAction::FlushAndClose => {
                let _ =
                    self.active_subview_mut()
                        .flush_and_close(FlushTarget::CloseWindow, window, cx);
            }
            CloseGuardAction::CloseNow => {
                self.host.hide_settings_window();
            }
        }
    }

    /// 判断应用全局延迟弹出上下文是否处于激活状态（覆盖 `Select` / `DropdownMenu` / `Popover`）。
    fn is_in_deferred_overlay(cx: &App) -> bool {
        cx.has_global::<GlobalState>() && GlobalState::is_in_deferred_context(cx)
    }

    /// 判断当前窗口是否存在活跃浮层（模态弹窗、侧边抽屉、调色盘弹层或 `Select` / `DropdownMenu` 延迟弹层）。
    fn has_active_overlay(&self, window: &mut Window, cx: &mut App) -> bool {
        has_any_active_overlay(
            window.has_active_dialog(cx) || window.has_active_sheet(cx),
            self.active_subview().has_open_overlay(cx) || self.form.has_open_color_picker(cx),
            Self::is_in_deferred_overlay(cx),
        )
    }

    /// 判断当前设置窗内任一聚焦的 `InputState` / `TextareaState` / `EditorState` 是否处于 IME 组合态。
    fn has_composing_input(&self, window: &mut Window, cx: &mut App) -> bool {
        if let Some(focused) = window.focused_input(cx) {
            let composing = match focused {
                AnyInputState::Input(input) => input.read(cx).is_composing(),
                AnyInputState::Textarea(textarea) => textarea.read(cx).is_composing(),
                AnyInputState::Editor(editor) => editor.read(cx).is_composing(),
                AnyInputState::Otp(_) => false,
            };
            if composing {
                return true;
            }
        }
        let filter_composing = self.filter_input.focus_handle(cx).is_focused(window)
            && self.filter_input.read(cx).is_composing();
        filter_composing
            || self.active_subview().has_composing_input(window, cx)
            || self.form.has_composing_input(window, cx)
            || self.assistant.has_composing_input(window, cx)
    }

    /// 响应 `FocusSettingsSearch` 动作（`Ctrl+K`/`Ctrl+F` 或 macOS `Cmd+K`/`Cmd+F`）：聚焦搜索框并全选已有文本。
    pub(super) fn handle_focus_settings_search(
        &mut self,
        _: &FocusSettingsSearch,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.form.is_hotkey_recording() || self.has_active_overlay(window, cx) {
            return;
        }
        let has_text = !self.filter_query.is_empty();
        self.filter_input.update(cx, |state, cx| {
            state.focus(window, cx);
            if has_text {
                state.select_all(window, cx);
            }
        });
    }

    /// 处理全局搜索激活态下的方向键与回车导航，避免在未打开搜索时劫持输入光标移动。
    fn handle_global_search_key(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.filter_query.trim().is_empty()
            || self.form.is_hotkey_recording()
            || self.has_active_overlay(window, cx)
            || self.has_composing_input(window, cx)
            || event.keystroke.modifiers.modified()
        {
            return;
        }
        let search_focused = self.filter_input.focus_handle(cx).is_focused(window);
        let shell_focused = self.focus_handle.is_focused(window);
        if !search_focused && !shell_focused {
            return;
        }
        if self.handle_global_search_nav_key(&event.keystroke.key, shell_focused, window, cx) {
            cx.stop_propagation();
        }
    }

    /// 执行全局搜索方向键与回车导航；防抖等待期间忽略方向键以免操作过期结果，回车则先同步重算再跳转。
    ///
    /// 参数：`key` - 按键名；`shell_focused` - 设置窗根视图是否持焦；`window`/`cx` - GPUI 上下文。
    /// 返回：消费了该按键时返回 `true`，否则返回 `false`。
    fn handle_global_search_nav_key(
        &mut self,
        key: &str,
        shell_focused: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if self.global_search_pending {
            return match key {
                "down" | "up" => true,
                "enter" if shell_focused => {
                    self.recompute_global_search_hits(false);
                    if let Some(hit) = self
                        .global_search_hits
                        .get(self.global_search_selected)
                        .cloned()
                    {
                        self.jump_to_global_search_hit(hit, window, cx);
                    } else {
                        cx.notify();
                    }
                    true
                }
                _ => false,
            };
        }
        if self.global_search_hits.is_empty() {
            return false;
        }
        match key {
            "down" => {
                let last = self.global_search_hits.len().saturating_sub(1);
                if self.global_search_selected < last {
                    self.global_search_selected += 1;
                }
                self.global_search_scroll
                    .scroll_to_item(self.global_search_selected);
                cx.notify();
                true
            }
            "up" => {
                self.global_search_selected = self.global_search_selected.saturating_sub(1);
                self.global_search_scroll
                    .scroll_to_item(self.global_search_selected);
                cx.notify();
                true
            }
            "enter" if shell_focused => {
                if let Some(hit) = self
                    .global_search_hits
                    .get(self.global_search_selected)
                    .cloned()
                {
                    self.jump_to_global_search_hit(hit, window, cx);
                    return true;
                }
                false
            }
            _ => false,
        }
    }

    /// 按 `Esc` 清空侧栏全局搜索框与结果列表，返回当前页面。
    fn clear_filter_on_escape(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.clear_global_search(window, cx);
    }

    /// 清空全局搜索查询、防抖任务与结果缓存。
    fn clear_global_search(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.global_search_revision = self.global_search_revision.wrapping_add(1);
        self.global_search_task = None;
        self.global_search_pending = false;
        self.global_search_hits.clear();
        self.global_search_selected = 0;
        self.filter_query.clear();
        self.filter_input
            .update(cx, |state, cx| state.clean(window, cx));
        cx.notify();
    }

    /// 若当前正处于全局搜索状态，立即重算结果以反映最新配置、插件或语言变化。
    fn refresh_global_search_if_active(&mut self) {
        if !self.filter_query.trim().is_empty() && !self.global_search_pending {
            self.recompute_global_search_hits(true);
        }
    }

    /// 基于后端 `SettingsManual`、静态页面、无字段组件与插件清单重算全局搜索结果。
    ///
    /// 参数：`preserve_selection` - 为 `true` 时保留并钳制当前高亮下标（供同查询被动刷新）；
    /// 为 `false` 时重置高亮下标至 `0`（供新查询防抖落定或同步重算）。
    fn recompute_global_search_hits(&mut self, preserve_selection: bool) {
        let query = self.filter_query.clone();
        self.global_search_pending = false;
        if query.trim().is_empty() {
            self.global_search_hits.clear();
            self.global_search_selected = 0;
            return;
        }
        let manual_hits = self
            .state
            .agent_service()
            .search_manual(&query, GLOBAL_SEARCH_LIMIT);
        let static_pages = vec![
            GlobalSearchStaticPage {
                category: Category::Models,
                title: self.category_label(Category::Models),
                description: self.tr("settings.globalSearch.staticModelsDesc"),
            },
            GlobalSearchStaticPage {
                category: Category::Plugins,
                title: self.category_label(Category::Plugins),
                description: self.tr("settings.globalSearch.staticPluginsDesc"),
            },
            GlobalSearchStaticPage {
                category: Category::Assistant,
                title: self.category_label(Category::Assistant),
                description: self.tr("settings.globalSearch.staticAssistantDesc"),
            },
            GlobalSearchStaticPage {
                category: Category::Debug,
                title: self.category_label(Category::Debug),
                description: self.tr("settings.globalSearch.staticDebugDesc"),
            },
            GlobalSearchStaticPage {
                category: Category::About,
                title: self.category_label(Category::About),
                description: self.tr("settings.globalSearch.staticAboutDesc"),
            },
        ];
        let config = self.state.get_config_manager();
        let plugins_raw = self
            .state
            .get_plugin_manager()
            .list_plugins(config.as_ref(), self.state.get_session_dispatcher());
        let plugins_category_label = self.category_label(Category::Plugins);
        let component_breadcrumb = |component_id: &str, component_name: &str, group: &str| {
            let category = self.category_for_component(component_id);
            let category_label = self.category_label(category);
            let mut parts = vec![category_label.clone()];
            if category == Category::Pipeline
                && let Some(info) = self
                    .components
                    .iter()
                    .find(|item| item.component_id == component_id)
                && let Some(group_key) = pipeline_type_label_key(&info.component_type)
            {
                parts.push(self.tr(group_key));
            } else if category == Category::Plugins
                && let Some(plugin) = plugins_raw.iter().find(|plugin| {
                    plugin.plugin_id == component_id
                        || plugin.component_ids.iter().any(|cid| cid == component_id)
                })
            {
                let plugin_name = self.tr(&plugin.name);
                if !plugin_name.is_empty() && plugin_name != category_label {
                    parts.push(plugin_name);
                }
            }
            if category != Category::Hotkeys
                && !component_name.is_empty()
                && parts.last().map(String::as_str) != Some(component_name)
            {
                parts.push(component_name.to_string());
            }
            if !group.is_empty() && parts.last().map(String::as_str) != Some(group) {
                parts.push(group.to_string());
            }
            parts.join(" › ")
        };
        let zero_field_components: Vec<GlobalSearchComponentItem> = self
            .components
            .iter()
            .filter(|component| {
                !is_internal_core_component(&config, component)
                    && component.component_type != ComponentType::Plugin
                    && !matches!(
                        component.component_id.as_str(),
                        MODEL_CONFIG_ID | HELP_AGENT_CONFIG_ID | SMART_TRIGGER_CONFIG_ID
                    )
                    && config
                        .get_component_schema(&component.component_id)
                        .is_some_and(|schema| schema.contribution.properties.is_empty())
            })
            .map(|component| {
                let name = self.tr(&component.component_name);
                let description = self.tr(&component.component_description);
                let breadcrumb = component_breadcrumb(&component.component_id, &name, "");
                GlobalSearchComponentItem {
                    component_id: component.component_id.clone(),
                    name,
                    description,
                    breadcrumb,
                }
            })
            .collect();
        let plugins: Vec<GlobalSearchPluginItem> = plugins_raw
            .iter()
            .map(|plugin| GlobalSearchPluginItem {
                plugin_id: plugin.plugin_id.clone(),
                name: self.tr(&plugin.name),
                description: self.tr(&plugin.description),
            })
            .collect();
        self.global_search_hits = build_global_search_hits(
            &query,
            manual_hits,
            &static_pages,
            &zero_field_components,
            &plugins,
            self.debug_enabled(),
            &plugins_category_label,
            component_breadcrumb,
        );
        self.global_search_selected = if preserve_selection {
            self.global_search_selected
                .min(self.global_search_hits.len().saturating_sub(1))
        } else {
            0
        };
    }

    /// 跳转到全局搜索命中条目；若底层当前页存在未保存确认弹窗则保留搜索上下文直至用户确认或取消。
    fn jump_to_global_search_hit(
        &mut self,
        hit: GlobalSearchHit,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match hit.target {
            GlobalSearchTarget::Category(category) => {
                self.select_category(category, window, cx);
            }
            GlobalSearchTarget::Component(component_id) => {
                self.reveal_component_field(&component_id, None, window, cx);
            }
            GlobalSearchTarget::Field {
                component_id,
                field_key,
            } => {
                self.reveal_component_field(&component_id, Some(field_key), window, cx);
            }
            GlobalSearchTarget::Plugin(plugin_id) => {
                let config = self.state.get_config_manager();
                let manager = self.state.get_plugin_manager();
                let plugin = manager
                    .list_plugins(config.as_ref(), self.state.get_session_dispatcher())
                    .into_iter()
                    .find(|item| item.plugin_id == plugin_id);
                if let Some(plugin) = plugin {
                    if super::plugins::plugin_has_openable_settings(
                        &plugin,
                        manager.as_ref(),
                        config.as_ref(),
                    ) {
                        self.open_plugin_settings(plugin, window, cx);
                    } else {
                        let display_name = self.tr(&plugin.name);
                        let filter_text = if display_name.trim().is_empty() {
                            plugin.plugin_id.clone()
                        } else {
                            display_name
                        };
                        self.navigate_to_plugins_with_filter(filter_text, window, cx);
                    }
                } else {
                    self.select_category(Category::Plugins, window, cx);
                }
            }
        }
        if !window.has_active_dialog(cx) {
            self.clear_global_search(window, cx);
        }
    }

    /// 从全局搜索空态把查询词移交给「问 AI」页面并聚焦提问输入框。
    ///
    /// 若当前页存在未保存草稿或非法输入，则将查询词携带进 `PendingNavigation::AskAi`，
    /// 待用户确认放弃后再切换并预填聚焦。
    fn ask_ai_from_global_search(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let query = self.filter_query.trim().to_string();
        if self.category != Category::Assistant
            && !self.confirm_navigation_or_run(PendingNavigation::AskAi(query.clone()), window, cx)
        {
            return;
        }
        self.clear_global_search(window, cx);
        if self.category != Category::Assistant {
            self.navigate_to_category_unchecked(Category::Assistant, window, cx);
        }
        if self.category == Category::Assistant {
            self.apply_assistant_handoff_query(query, window, cx);
        }
    }

    /// 将查询词写入「问 AI」提问框并聚焦（供空态移交与放弃未保存更改后的待执行导航共用）。
    fn apply_assistant_handoff_query(
        &mut self,
        query: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.assistant.ui.input_has_text = !query.is_empty();
        self.assistant.input.update(cx, |input, cx| {
            input.set_value(query, window, cx);
            input.focus(window, cx);
        });
        cx.notify();
    }

    /// 弹出三端统一的未保存更改确认对话框，确认后放弃草稿并按目标执行关闭或退出子页。
    fn confirm_discard_and_proceed(
        &mut self,
        target: DiscardTarget,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if window.has_active_dialog(cx) || window.has_active_sheet(cx) {
            return;
        }
        let view = cx.entity().downgrade();
        let title = self.tr("settings.closeConfirm.title");
        let description = self.tr("settings.closeConfirm.body");
        let cancel_text = self.tr("settings.closeConfirm.cancel");
        let ok_text = self.tr("settings.closeConfirm.discard");
        window.open_alert_dialog(cx, move |alert, _, _| {
            let view = view.clone();
            alert
                .confirm()
                .title(title.clone())
                .description(description.clone())
                .cancel_text(cancel_text.clone())
                .ok_text(ok_text.clone())
                .ok_variant(ButtonVariant::Danger)
                .on_ok(move |_, window, cx| {
                    let _ = view.update(cx, |this, cx| {
                        this.discard_and_finish_close(target, window, cx);
                    });
                    true
                })
        });
    }

    /// 重置当前子域脏草稿与输入控件状态，然后执行关闭窗口或退出插件子页。
    fn discard_and_finish_close(
        &mut self,
        target: DiscardTarget,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.active_subview_mut().discard(window, cx);
        match target {
            DiscardTarget::CloseWindow => {
                self.host.hide_settings_window();
            }
            DiscardTarget::ExitPluginSubpage => {
                self.exit_plugin_component_subpage_now(window, cx);
            }
        }
    }

    /// 导航前检查当前子域是否存在未保存修改或非法输入；若被拦截则弹出居中确认弹窗，
    /// 用户确认放弃后自动恢复草稿并继续执行 `pending` 目标导航。
    ///
    /// 参数：`pending` - 确认放弃后继续执行的跳转目标；`window`/`cx` - GPUI 窗口与视图上下文。
    /// 返回：当前可直接跳转时返回 `true`；已弹出确认弹窗拦截时返回 `false`。
    pub(super) fn confirm_navigation_or_run(
        &mut self,
        pending: PendingNavigation,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if !self.active_subview().has_pending_edits() {
            return true;
        }
        let guard = self.active_subview().guard_state();
        if should_flush_immediate_on_navigation(self.page, guard) {
            match self.page {
                Page::Models => {
                    let _ = self.models_flush_connection_edits(None, window, cx);
                }
                Page::Component => {
                    let _ = self.form.flush_immediate_edits(None, window, cx);
                }
                _ => {}
            }
            return true;
        }
        let Some(kind) = resolve_navigation_guard(guard) else {
            return true;
        };
        self.confirm_discard_and_navigate(kind, pending, window, cx);
        false
    }

    /// 弹出居中危险态确认框，确认后放弃当前子域草稿并执行待跳转导航。
    fn confirm_discard_and_navigate(
        &mut self,
        kind: NavigationGuardKind,
        pending: PendingNavigation,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if window.has_active_dialog(cx) || window.has_active_sheet(cx) {
            return;
        }
        let (title_key, body_key) = match kind {
            NavigationGuardKind::UnsavedChanges => {
                ("settings.navConfirm.title", "settings.navConfirm.body")
            }
            NavigationGuardKind::InvalidInputOnly => (
                "settings.navConfirm.invalidTitle",
                "settings.navConfirm.invalidBody",
            ),
        };
        let view = cx.entity().downgrade();
        let title = self.tr(title_key);
        let description = self.tr(body_key);
        let cancel_text = self.tr("settings.cancel");
        let ok_text = self.tr("settings.navConfirm.discard");
        window.open_alert_dialog(cx, move |alert, _, _| {
            let view = view.clone();
            let pending = pending.clone();
            alert
                .confirm()
                .centered()
                .title(title.clone())
                .description(description.clone())
                .cancel_text(cancel_text.clone())
                .ok_text(ok_text.clone())
                .ok_variant(ButtonVariant::Danger)
                .on_ok(move |_, window, cx| {
                    let _ = view.update(cx, |this, cx| {
                        this.active_subview_mut().discard(window, cx);
                        // 防止磁盘已落盘的异常历史值在重载后重新触发非法标记导致无法离开当前页。
                        this.form.invalid_fields.clear();
                        this.execute_pending_navigation(pending.clone(), window, cx);
                    });
                    true
                })
        });
    }

    /// 在放弃当前页未保存草稿后继续完成被拦截的导航目标。
    fn execute_pending_navigation(
        &mut self,
        pending: PendingNavigation,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.clear_global_search(window, cx);
        match pending {
            PendingNavigation::Category(category) => self.select_category(category, window, cx),
            PendingNavigation::AskAi(query) => {
                self.navigate_to_category_unchecked(Category::Assistant, window, cx);
                self.apply_assistant_handoff_query(query, window, cx);
            }
            PendingNavigation::Component {
                component_id,
                field,
            } => self.reveal_component_field(&component_id, field, window, cx),
            PendingNavigation::PipelineGroup(group) => {
                self.set_pipeline_group(&group, window, cx);
            }
            PendingNavigation::PluginSettings(plugin) => {
                self.open_plugin_settings(*plugin, window, cx);
            }
            PendingNavigation::PluginsWithFilter(query) => {
                self.navigate_to_plugins_with_filter(query, window, cx);
            }
            PendingNavigation::RevealPlugin(plugin_id) => {
                self.reveal_plugin_in_plugins_page(&plugin_id, window, cx);
            }
            PendingNavigation::MissingPlugin(plugin_id) => {
                self.navigate_to_missing_plugin(plugin_id, window, cx);
            }
            PendingNavigation::PluginScopeComponent(component_id) => {
                self.select_plugin_scope_component(&component_id, window, cx);
            }
            PendingNavigation::ClosePluginComponentSettings => {
                self.close_plugin_component_settings(window, cx);
            }
        }
    }

    /// 供 AI 助手主动跳转非组件类顶层页面（`"models"` / `"plugins"` / `"about"` / `"debug"`）。
    ///
    /// 参数：`page` - 白名单页面标识；`window`/`cx` - GPUI 上下文。
    /// 返回：无。
    pub(super) fn navigate_to_page_id(
        &mut self,
        page: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let category = match page {
            "models" => Category::Models,
            "plugins" => Category::Plugins,
            "about" => Category::About,
            "debug" if self.state.is_debug_mode() => Category::Debug,
            _ => return,
        };
        self.select_category(category, window, cx);
    }

    /// 跳转到插件管理页并预填插件筛选词（切换类别筛选为 `All`，受未保存更改守卫保护）。
    ///
    /// 参数：`query` - 预填到插件筛选框的文本；`window`/`cx` - GPUI 窗口与视图上下文。
    pub(super) fn navigate_to_plugins_with_filter(
        &mut self,
        query: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.confirm_navigation_or_run(
            PendingNavigation::PluginsWithFilter(query.clone()),
            window,
            cx,
        ) {
            return;
        }
        self.navigate_to_category_unchecked(Category::Plugins, window, cx);
        self.apply_plugin_filter(query, window, cx);
    }

    /// 跳转到插件管理页、清空类别与关键词筛选并滚动高亮定位到指定插件行（与 AI 字段定位高光同款，1500ms 后自动消隐）。
    ///
    /// 参数：`plugin_id` - 目标插件 ID；`window`/`cx` - GPUI 窗口与视图上下文。
    pub(super) fn reveal_plugin_in_plugins_page(
        &mut self,
        plugin_id: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.confirm_navigation_or_run(
            PendingNavigation::RevealPlugin(plugin_id.to_string()),
            window,
            cx,
        ) {
            return;
        }
        self.navigate_to_category_unchecked(Category::Plugins, window, cx);
        self.apply_plugin_filter(String::new(), window, cx);
        self.plugins.revealed_plugin_id = Some(plugin_id.to_string());
        self.plugins.pending_reveal_scroll = true;
        self.plugins.reveal_revision = self.plugins.reveal_revision.wrapping_add(1);
        let rev = self.plugins.reveal_revision;
        cx.spawn_in(window, async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(REVEAL_FIELD_HIGHLIGHT_MS))
                .await;
            let _ = this.update_in(cx, |this, _window, cx| {
                if this.plugins.reveal_revision == rev {
                    this.plugins.revealed_plugin_id = None;
                    this.plugins.pending_reveal_scroll = false;
                    cx.notify();
                }
            });
        })
        .detach();
        cx.notify();
    }

    /// 外部跳转的目标插件不存在或已卸载时，经未保存更改守卫切回插件管理页并推送缺失通知。
    ///
    /// 参数：`plugin_id` - 未命中的插件 ID；`window`/`cx` - GPUI 窗口与视图上下文。
    fn navigate_to_missing_plugin(
        &mut self,
        plugin_id: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.confirm_navigation_or_run(
            PendingNavigation::MissingPlugin(plugin_id.clone()),
            window,
            cx,
        ) {
            return;
        }
        self.navigate_to_category_unchecked(Category::Plugins, window, cx);
        self.push_settings_notice_toast(
            format!("missing-plugin-{plugin_id}"),
            false,
            self.tr("settings.thirdPartyPlugins.pluginNotFound"),
            window,
            cx,
        );
    }

    /// 统一处理来自搜索框、托盘或更新器的外部设置窗跳转目标（受未保存更改守卫保护）。
    ///
    /// 参数：`target` - 外部路由目标；`window`/`cx` - GPUI 窗口与视图上下文。
    pub(super) fn navigate_to_external_target(
        &mut self,
        target: SettingsNavigationTarget,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if target == SettingsNavigationTarget::Default {
            return;
        }
        // 当前页无未保存编辑时先收起可能遮挡目标页的右侧抽屉（如日志/助手设置抽屉），避免旧抽屉覆盖新页面。
        if !self.active_subview().has_pending_edits() && window.has_active_sheet(cx) {
            window.close_sheet(cx);
        }
        match target {
            SettingsNavigationTarget::Default => return,
            SettingsNavigationTarget::About => {
                self.select_category(Category::About, window, cx);
            }
            SettingsNavigationTarget::Assistant => {
                if self.category != Category::Assistant || self.page != Page::Assistant {
                    self.select_category(Category::Assistant, window, cx);
                }
                if self.category == Category::Assistant && self.page == Page::Assistant {
                    self.assistant
                        .input
                        .update(cx, |input, cx| input.focus(window, cx));
                }
            }
            SettingsNavigationTarget::PluginSettings(plugin_id) => {
                let config = self.state.get_config_manager();
                let manager = self.state.get_plugin_manager();
                let plugin = manager.get_plugin_info(
                    &plugin_id,
                    config.as_ref(),
                    self.state.get_session_dispatcher(),
                );
                match plugin {
                    Some(plugin)
                        if manager.can_open_settings_directly(&plugin, config.as_ref()) =>
                    {
                        self.open_plugin_settings(plugin, window, cx);
                    }
                    Some(_) => {
                        self.reveal_plugin_in_plugins_page(&plugin_id, window, cx);
                    }
                    None => {
                        self.navigate_to_missing_plugin(plugin_id, window, cx);
                    }
                }
            }
        }
        // 未被未保存更改弹窗或活跃抽屉拦截时同步清除侧栏全局搜索遮罩，确保目标页或禁用插件高光立即可见。
        if !window.has_active_dialog(cx) && !window.has_active_sheet(cx) {
            self.clear_global_search(window, cx);
        }
    }

    /// 切换左侧分类导航。
    pub(super) fn select_category(
        &mut self,
        category: Category,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if category == self.category && category != Category::Plugins {
            return;
        }
        if !self.confirm_navigation_or_run(PendingNavigation::Category(category), window, cx) {
            return;
        }
        self.navigate_to_category_unchecked(category, window, cx);
    }

    /// 在已通过未保存更改守卫后执行实际的分类切换与子页初始化。
    fn navigate_to_category_unchecked(
        &mut self,
        category: Category,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.release_plugin_settings_view();
        self.form.plugin_component_scope = None;
        self.form.cancel_hotkey_recording();
        self.assistant.renaming = None;
        self.category = category;
        match category {
            Category::Models => {
                self.page = Page::Models;
                self.models_sync_if_idle(window, cx);
            }
            Category::Plugins => {
                self.page = Page::Plugins;
                self.reload_plugins(cx);
            }
            Category::About => {
                self.page = Page::About;
            }
            Category::Assistant => {
                self.page = Page::Assistant;
                self.assistant
                    .ui
                    .reload_from_service(&self.state.agent_service(), false);
                if self.assistant.ui.active.is_some() && self.assistant.ui.follow_bottom {
                    self.scroll_assistant_to_bottom();
                }
            }
            Category::Debug => {
                self.page = Page::Debug;
                self.refresh_inspector(cx);
            }
            _ => {
                self.page = Page::Component;
                if let Some(component) = self.category_components(category).first() {
                    let id = component.component_id.clone();
                    self.form.selected_component = Some(id);
                    self.load_component(window, cx);
                }
            }
        }
        cx.notify();
    }

    /// 选择可配置组件（来自页签、搜索管道或 AI 引用/主动跳转）。
    pub(super) fn select_component(
        &mut self,
        component_id: &str,
        field: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.form.selected_component.as_deref() == Some(component_id)
            && self.page == Page::Component
        {
            if field.is_some() && !self.filter_query.is_empty() {
                self.clear_global_search(window, cx);
            }
            cx.notify();
            return;
        }
        if self.is_internal_core_component_id(component_id) {
            return;
        }
        if component_id == SMART_TRIGGER_CONFIG_ID {
            self.select_category(Category::Plugins, window, cx);
            return;
        }
        let target_category = self.category_for_component(component_id);
        if target_category == Category::Models {
            self.select_category(Category::Models, window, cx);
            return;
        }
        if target_category == Category::Assistant {
            if !self.confirm_navigation_or_run(
                PendingNavigation::Component {
                    component_id: component_id.to_string(),
                    field,
                },
                window,
                cx,
            ) {
                return;
            }
            self.select_category(Category::Assistant, window, cx);
            if self.category == Category::Assistant {
                if !window.has_active_dialog(cx) {
                    self.open_assistant_settings_sheet(window, cx);
                } else {
                    // 若本次跳转由未保存确认弹窗的 on_ok 触发，alert 对话框会在回调返回后关闭；
                    // 延后一帧检查无活动弹窗后再展开「问 AI 设置」抽屉，避免被短暂残留的确认框吞掉。
                    let view = cx.entity().downgrade();
                    window.defer(cx, move |window, cx| {
                        let _ = view.update(cx, |this, cx| {
                            if this.category == Category::Assistant && !window.has_active_dialog(cx)
                            {
                                this.open_assistant_settings_sheet(window, cx);
                            }
                        });
                    });
                }
            }
            return;
        }
        if target_category == Category::Plugins {
            let config = self.state.get_config_manager();
            let owning_plugin = self
                .state
                .get_plugin_manager()
                .list_plugins(config.as_ref(), self.state.get_session_dispatcher())
                .into_iter()
                .find(|plugin| {
                    plugin.plugin_id == component_id
                        || plugin.component_ids.iter().any(|cid| cid == component_id)
                });
            if let Some(plugin) = owning_plugin {
                let has_script_settings = plugin.kind == PluginKind::ThirdParty
                    && self
                        .state
                        .get_plugin_manager()
                        .get_manifest(&plugin.plugin_id)
                        .and_then(|manifest| manifest.ui)
                        .and_then(|ui| ui.settings_entry)
                        .filter(|entry| !entry.trim().is_empty())
                        .is_some();
                if has_script_settings && field.is_none() {
                    self.open_plugin_settings(plugin, window, cx);
                    return;
                }
                if !self.confirm_navigation_or_run(
                    PendingNavigation::Component {
                        component_id: component_id.to_string(),
                        field: field.clone(),
                    },
                    window,
                    cx,
                ) {
                    return;
                }
                if field.is_some() && !self.filter_query.is_empty() {
                    self.clear_global_search(window, cx);
                }
                self.release_plugin_settings_view();
                self.form.cancel_hotkey_recording();
                self.assistant.renaming = None;
                let config = self.state.get_config_manager();
                let mut scoped_ids: Vec<String> = plugin
                    .component_ids
                    .iter()
                    .filter(|id| {
                        config
                            .get_component_schema(id)
                            .is_some_and(|schema| !schema.contribution.properties.is_empty())
                    })
                    .cloned()
                    .collect();
                if !scoped_ids.iter().any(|id| id == component_id) {
                    scoped_ids.push(component_id.to_string());
                }
                self.form.plugin_component_scope = Some(PluginComponentScope {
                    plugin_id: plugin.plugin_id,
                    name: self.tr(&plugin.name),
                    component_ids: scoped_ids,
                });
                self.category = Category::Plugins;
                self.form.selected_component = Some(component_id.to_string());
                self.page = Page::Component;
                self.load_component(window, cx);
                cx.notify();
                return;
            }
        }
        if !self.confirm_navigation_or_run(
            PendingNavigation::Component {
                component_id: component_id.to_string(),
                field: field.clone(),
            },
            window,
            cx,
        ) {
            return;
        }
        if field.is_some() && !self.filter_query.is_empty() {
            self.clear_global_search(window, cx);
        }
        self.release_plugin_settings_view();
        self.form.plugin_component_scope = None;
        self.form.cancel_hotkey_recording();
        self.assistant.renaming = None;
        self.form.selected_component = Some(component_id.to_string());
        self.category = target_category;
        if self.category == Category::Plugins {
            let name = self
                .components
                .iter()
                .find(|component| component.component_id == component_id)
                .map(|component| self.tr(&component.component_name))
                .unwrap_or_else(|| component_id.to_string());
            self.form.plugin_component_scope = Some(PluginComponentScope {
                plugin_id: component_id.to_string(),
                name,
                component_ids: vec![component_id.to_string()],
            });
        }
        if self.category == Category::Pipeline
            && let Some(component) = self
                .components
                .iter()
                .find(|component| component.component_id == component_id)
        {
            self.form.pipeline_group = pipeline_type_key(&component.component_type).to_string();
        }
        self.page = Page::Component;
        self.load_component(window, cx);
        cx.notify();
    }

    /// 跳转到指定组件并原地滚动高亮目标字段；若字段被 `visible_when` 隐藏则定位至其控制项并提示。
    ///
    /// 参数：`component_id` - 目标组件 ID；`field_key` - 可选字段键（顶层键或 `父key.子key`）；
    /// `window`/`cx` - GPUI 窗口与视图上下文。
    pub(super) fn reveal_component_field(
        &mut self,
        component_id: &str,
        field_key: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.select_component(component_id, field_key.clone(), window, cx);
        if self.page != Page::Component
            || self.form.selected_component.as_deref() != Some(component_id)
        {
            return;
        }
        let Some(field_key) = field_key else {
            return;
        };
        if self.form.schema.is_none() {
            self.load_component(window, cx);
        }
        let Some(schema) = self.form.schema.as_ref() else {
            return;
        };
        let target_key = match resolve_reveal_target_field(schema, &self.form.draft, &field_key) {
            Some(RevealTarget::Direct { field_key }) => field_key,
            Some(RevealTarget::Controller {
                field_key,
                hidden_label,
            }) => {
                let label = self.tr(&hidden_label);
                let message = self
                    .tr("settings.fieldHiddenByCondition")
                    .replace("{field}", &label);
                self.push_settings_notice_toast(
                    "field-hidden-by-condition",
                    false,
                    message,
                    window,
                    cx,
                );
                field_key
            }
            None => return,
        };
        if component_id == APPEARANCE_CONFIG_ID {
            appearance_preview::sync_appearance_preview_mode_for_field(
                &mut self.form.appearance_preview_dark,
                &target_key,
            );
            if appearance_preview::is_advanced_typography_field(&target_key) {
                self.form.appearance_advanced_expanded = true;
            }
        }
        self.form.revealed_field = Some(target_key);
        self.form.pending_reveal_scroll = true;
        self.form.reveal_revision = self.form.reveal_revision.wrapping_add(1);
        let rev = self.form.reveal_revision;
        cx.spawn_in(window, async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(REVEAL_FIELD_HIGHLIGHT_MS))
                .await;
            let _ = this.update_in(cx, |this, _window, cx| {
                if this.form.reveal_revision == rev {
                    this.form.revealed_field = None;
                    this.form.pending_reveal_scroll = false;
                    cx.notify();
                }
            });
        })
        .detach();
        cx.notify();
    }

    /// 跳转到助手引用指向的设置位置。
    /// 参数：`reference` - 引用；`window`/`cx` - GPUI 上下文。
    /// 返回：无；空字段 key 时只打开组件。
    pub(super) fn jump_to_reference(
        &mut self,
        reference: &AgentReference,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let field = (!reference.field_key.is_empty()).then(|| reference.field_key.clone());
        self.reveal_component_field(&reference.component_id, field, window, cx);
    }

    /// 复制文本到系统剪贴板并通过成功气泡反馈；写入失败时弹常驻错误通知。
    ///
    /// 参数：`text` - 待复制文本；`success_key` - 成功提示文案 key；`window`/`cx` - GPUI 上下文。
    /// 返回：无。
    pub(super) fn copy_text_with_toast(
        &self,
        text: &str,
        success_key: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.write_clipboard_text_async(text, Some(success_key.to_string()), window, cx);
    }

    /// 静默复制文本到系统剪贴板（供按钮自带行内成功态的控件使用）；仅写入失败时弹常驻错误通知。
    ///
    /// 参数：`text` - 待复制文本；`window`/`cx` - GPUI 上下文。
    /// 返回：无。
    pub(super) fn copy_text_quiet(&self, text: &str, window: &mut Window, cx: &mut Context<Self>) {
        self.write_clipboard_text_async(text, None, window, cx);
    }

    /// 经后台线程池写入系统剪贴板并回传结果，确保错误可观测且不污染标题栏。
    fn write_clipboard_text_async(
        &self,
        text: &str,
        success_key: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let host_api = self.state.get_host_api();
        let text = text.to_string();
        let (sender, receiver) = oneshot::channel();
        runtime::spawn_blocking(move || {
            let result = host_api
                .write_clipboard_text(&text)
                .map_err(|error| error.to_string());
            let _ = sender.send(result);
        });
        cx.spawn_in(window, async move |this, cx| {
            let result = receiver.await;
            let _ = this.update_in(cx, |this, window, cx| match result {
                Ok(Ok(())) => {
                    if let Some(key) = success_key.as_deref() {
                        this.push_settings_success_toast(
                            "clipboard",
                            None,
                            this.tr(key),
                            window,
                            cx,
                        );
                    }
                }
                Ok(Err(error)) => {
                    tracing::warn!(error = %error, "写入系统剪贴板失败");
                    let title = this.tr("settings.assistant.copyFailed");
                    this.push_settings_error_toast("clipboard-err", &title, &error, window, cx);
                }
                Err(_) => {
                    let title = this.tr("settings.assistant.copyFailed");
                    this.push_settings_error_toast("clipboard-err", &title, &title, window, cx);
                }
            });
        })
        .detach();
    }

    /// 读取当前缓存的主题模式（`system` / `light` / `dark`），避免渲染热路径重复反序列化配置。
    pub(super) fn current_theme_mode(&self) -> &str {
        &self.cached_theme_mode
    }

    /// 从侧栏快捷切换器更新主题模式并按序串行落盘，不破坏 `appearance-config` 中其他未保存编辑。
    ///
    /// 快速连点时立即乐观更新缓存并合并覆写待发槽位，确保最终严格收敛至最后一次点击。
    pub(super) fn set_theme_mode(
        &mut self,
        mode: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let normalized = normalize_theme_mode(mode);
        if self.cached_theme_mode == normalized && !self.theme_save_queue.is_busy() {
            return;
        }
        self.cached_theme_mode = normalized.clone();
        if let Some((mode_to_write, seq)) = self.theme_save_queue.enqueue(normalized) {
            self.dispatch_theme_mode_save(mode_to_write, seq, window, cx);
        }
        cx.notify();
    }

    /// 派发单次后台主题模式持久化任务，并在完成后推进串行队列、同步双窗或在失败时回滚缓存。
    ///
    /// 参数：`mode` - 本次写入的规范化主题模式；`seq` - 单调递增保存序号；`window`/`cx` - GPUI 上下文。
    fn dispatch_theme_mode_save(
        &self,
        mode: String,
        seq: u64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let config = self.state.get_config_manager();
        let mode_for_write = mode.clone();
        let (sender, receiver) = oneshot::channel();
        runtime::spawn(async move {
            let result = persist_theme_mode(&config, &mode_for_write).await;
            let _ = sender.send(result);
        });
        cx.spawn_in(window, async move |this, cx| {
            let result = receiver.await;
            let _ = this.update_in(cx, |this, window, cx| {
                let mapped = match result {
                    Ok(inner) => inner,
                    Err(_) => Err(this.tr("settings.saveFailed")),
                };
                match this.theme_save_queue.on_finish(seq, mode, mapped) {
                    ThemeSaveFinishAction::DispatchNext {
                        next_mode,
                        next_seq,
                        prior_error,
                    } => {
                        if let Some(error) = prior_error {
                            let title = this.tr("settings.saveFailed");
                            this.push_settings_error_toast(
                                "theme-save",
                                &title,
                                &error,
                                window,
                                cx,
                            );
                        }
                        this.dispatch_theme_mode_save(next_mode, next_seq, window, cx);
                    }
                    ThemeSaveFinishAction::IdleSucceeded { mode } => {
                        this.cached_theme_mode = mode.clone();
                        let updated_appearance = sync_theme_field_in_buffers(
                            this.form.selected_component.as_deref(),
                            &mut this.form.draft,
                            &mut this.form.saved,
                            &mode,
                        );
                        if let Some(dirty) = updated_appearance {
                            this.form.dirty = dirty;
                        }
                        let is_dark = theme::apply_global_theme(&this.state, &this.host, cx);
                        if updated_appearance.is_some() {
                            this.form.appearance_preview_dark = is_dark;
                        }
                    }
                    ThemeSaveFinishAction::IdleFailed { error } => {
                        this.cached_theme_mode = read_theme_mode(&this.state.get_config_manager());
                        let title = this.tr("settings.saveFailed");
                        this.push_settings_error_toast("theme-save", &title, &error, window, cx);
                    }
                    ThemeSaveFinishAction::Stale => return,
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// 判断指定组件 id 是否为无配置项的内部核心服务组件（无设置页入口）。
    fn is_internal_core_component_id(&self, component_id: &str) -> bool {
        let config = self.state.get_config_manager();
        self.components
            .iter()
            .find(|component| component.component_id == component_id)
            .is_some_and(|component| is_internal_core_component(&config, component))
    }

    /// 按组件 id 归类。
    pub(super) fn category_for_component(&self, component_id: &str) -> Category {
        if component_id == HOTKEY_CONFIG_ID {
            return Category::Hotkeys;
        }
        if matches!(component_id, APPEARANCE_CONFIG_ID | "icon-override-config") {
            return Category::Appearance;
        }
        if component_id == MODEL_CONFIG_ID {
            return Category::Models;
        }
        if component_id == HELP_AGENT_CONFIG_ID {
            return Category::Assistant;
        }
        if component_id == SMART_TRIGGER_CONFIG_ID {
            return Category::Plugins;
        }
        let Some(component) = self
            .components
            .iter()
            .find(|component| component.component_id == component_id)
        else {
            return Category::Core;
        };
        match component.component_type {
            ComponentType::DataSource
            | ComponentType::KeywordOptimizer
            | ComponentType::KeywordInjector
            | ComponentType::SearchEngine
            | ComponentType::ScoreBooster
            | ComponentType::ActionExecutor
            | ComponentType::BiasRule
            | ComponentType::ExclusionRule => Category::Pipeline,
            ComponentType::Core => Category::Core,
            ComponentType::Plugin => Category::Plugins,
        }
    }

    /// 消费宿主事件。
    fn on_host_event(&mut self, event: HostEvent, window: &mut Window, cx: &mut Context<Self>) {
        match event {
            HostEvent::ConfigChanged { component_id, .. } => {
                if component_id == APPEARANCE_CONFIG_ID {
                    let prev_theme_mode = self.cached_theme_mode.clone();
                    if !self.theme_save_queue.is_busy() {
                        self.cached_theme_mode = read_theme_mode(&self.state.get_config_manager());
                    }
                    let is_dark = theme::apply_global_theme(&self.state, &self.host, cx);
                    if self.form.selected_component.as_deref() == Some(APPEARANCE_CONFIG_ID)
                        && self.cached_theme_mode != prev_theme_mode
                    {
                        self.form.appearance_preview_dark = is_dark;
                    }
                    cx.notify();
                }
                if component_id == GENERAL_CONFIG_ID {
                    self.sync_language_placeholders(window, cx);
                    self.refresh_global_search_if_active();
                    cx.notify();
                }
                if matches!(
                    component_id.as_str(),
                    MODEL_CONFIG_ID | HELP_AGENT_CONFIG_ID
                ) {
                    // 模型池或助手配置变更后，原生模型选择器、动态下拉与问 AI 顶栏选模需同步刷新。
                    self.form.data_options.clear();
                    self.form.data_options_attempted.clear();
                    if component_id == MODEL_CONFIG_ID {
                        self.refresh_form_model_pickers(window, cx);
                        self.models_on_external_config_changed(window, cx);
                    }
                    self.assistant_sync_model_picker(window, cx);
                    cx.notify();
                }
                if component_id == SMART_TRIGGER_CONFIG_ID {
                    self.refresh_smart_trigger_settings();
                    cx.notify();
                }
                if self.form.selected_component.as_deref() == Some(component_id.as_str()) {
                    let latest = self.state.get_config_manager().get_settings(&component_id);
                    let contribution = self
                        .form
                        .schema
                        .as_ref()
                        .filter(|schema| schema.component_id == component_id)
                        .map(|schema| &schema.contribution);
                    if should_ignore_self_echo_config_event(
                        self.form.selected_component.as_deref(),
                        &component_id,
                        &self.form.saved,
                        latest.as_ref(),
                        contribution,
                    ) {
                        // 自身即时保存回声：保留当前输入实体与焦点，不重载表单。
                    } else if !self.form.has_pending_edits()
                        && !self.form.is_save_in_flight(&component_id)
                    {
                        self.load_component(window, cx);
                    } else if component_id == WINDOW_BEHAVIOR_CONFIG_ID
                        && let Some(latest) = latest
                        && let Some(dirty) = sync_window_position_in_buffers(
                            self.form.selected_component.as_deref(),
                            &mut self.form.draft,
                            &mut self.form.saved,
                            &latest,
                        )
                    {
                        self.form.dirty = dirty;
                        for key in ["window_position_x", "window_position_y"] {
                            if let (Some(val), Some(input)) =
                                (latest.get(key), self.form.inputs.get(key).cloned())
                            {
                                let text = value_text(val);
                                input.update(cx, |state, cx| {
                                    state.set_value(text, window, cx);
                                });
                            }
                        }
                        cx.notify();
                    }
                }
                if let Some(state) = &self.plugins.plugin_settings
                    && self.plugin_owns_component(&state.plugin_id, &component_id)
                    && let Some(view) = &state.view
                {
                    view.refresh(cx);
                }
                self.components = self.state.get_config_manager().get_all_components();
                self.form.apply_optimistic_enabled(&mut self.components);
            }
            HostEvent::SystemThemeChanged => {
                let is_dark = theme::apply_global_theme(&self.state, &self.host, cx);
                if self.form.selected_component.as_deref() == Some(APPEARANCE_CONFIG_ID)
                    && self
                        .form
                        .draft
                        .get("theme")
                        .and_then(Value::as_str)
                        .is_none_or(|mode| mode == "system")
                {
                    self.form.appearance_preview_dark = is_dark;
                }
                cx.notify();
            }
            HostEvent::ApplySettingsWindowVisibility(true) => {
                window.activate_window();
                if window.focused(cx).is_none() {
                    self.focus_handle.focus(window, cx);
                }
            }
            HostEvent::ApplySettingsWindowVisibility(false) => {
                if self.closed_by_host {
                    return;
                }
                let Some(token) = self.instance_token else {
                    return;
                };
                match self.host.try_begin_close_settings(token) {
                    SettingsCloseDecision::KeepVisible => {
                        tracing::info!(
                            "ApplySettingsWindowVisibility(false): 已被后续 show 取消，改为激活"
                        );
                        window.activate_window();
                    }
                    SettingsCloseDecision::IgnoreStale => {
                        tracing::debug!(
                            token,
                            "ApplySettingsWindowVisibility(false): 忽略过期实例令牌"
                        );
                    }
                    SettingsCloseDecision::Close => {
                        tracing::info!(
                            token,
                            "ApplySettingsWindowVisibility(false): remove_window"
                        );
                        self.closed_by_host = true;
                        self.release_plugin_settings_view();
                        BoundedImageRegistry::release_slots_with_prefix("settings:", cx);
                        window.blur(cx);
                        window.remove_window();
                    }
                }
            }
            HostEvent::ApplyMainWindowVisibility(_)
            | HostEvent::PrepareMainWindowShow { .. }
            | HostEvent::MainWindowShown => {}
            HostEvent::PluginInstalled { plugin_id, .. } => {
                self.components = self.state.get_config_manager().get_all_components();
                self.form.apply_optimistic_enabled(&mut self.components);
                self.reload_active_plugin_settings(&plugin_id, window, cx);
                if self.page == Page::Plugins {
                    self.reload_plugins(cx);
                }
                self.refresh_global_search_if_active();
            }
            HostEvent::PluginUninstalled { plugin_id } => {
                if self
                    .plugins
                    .plugin_settings
                    .as_ref()
                    .is_some_and(|state| state.plugin_id == plugin_id)
                {
                    self.close_plugin_settings(cx);
                }
                if let Some(plugin_ui) = &self.plugins.plugin_ui {
                    plugin_ui.borrow_mut().unload_plugin(&plugin_id);
                }
                if self
                    .form
                    .plugin_component_scope
                    .as_ref()
                    .is_some_and(|scope| scope.plugin_id == plugin_id)
                {
                    self.form.clear_plugin_subpage_state(cx);
                    self.page = Page::Plugins;
                }
                self.components = self.state.get_config_manager().get_all_components();
                self.form.apply_optimistic_enabled(&mut self.components);
                if self.page == Page::Plugins {
                    self.reload_plugins(cx);
                }
                self.refresh_global_search_if_active();
            }
            HostEvent::PluginStateChanged {
                plugin_id,
                state,
                enabled,
            } => {
                if state != PluginRuntimeState::Running || !enabled {
                    if self
                        .plugins
                        .plugin_settings
                        .as_ref()
                        .is_some_and(|active| active.plugin_id == plugin_id)
                    {
                        self.close_plugin_settings(cx);
                        window.push_notification(
                            Notification::warning(
                                self.tr("settings.thirdPartyPlugins.settingsClosedUnavailable"),
                            ),
                            cx,
                        );
                    }
                    if let Some(plugin_ui) = &self.plugins.plugin_ui {
                        plugin_ui.borrow_mut().unload_plugin(&plugin_id);
                    }
                }
                self.components = self.state.get_config_manager().get_all_components();
                self.form.apply_optimistic_enabled(&mut self.components);
                self.reload_plugins(cx);
            }
            HostEvent::PluginToast {
                surface: Surface::Settings,
                plugin_id,
                message,
            } => {
                if self
                    .plugins
                    .plugin_settings
                    .as_ref()
                    .is_some_and(|active| active.plugin_id == plugin_id)
                {
                    window.push_notification(Notification::info(message), cx);
                }
            }
            HostEvent::PluginToast { .. } => {}
            HostEvent::InspectorStateUpdated if self.page == Page::Debug => {
                self.refresh_inspector(cx);
            }
            HostEvent::InspectorStateUpdated => {}
            HostEvent::UpdateStateChanged => {
                cx.notify();
            }
            HostEvent::NavigateSettings(target) => {
                self.host.clear_pending_settings_target_if(&target);
                self.navigate_to_external_target(target, window, cx);
            }
            _ => {}
        }
    }

    /// 宿主广播通道发生 `Lagged` 丢包后执行全量重同步：
    /// 重同步主题、全量刷新组件列表、刷新插件与检查器快照，并在无未保存编辑时重载当前组件草稿。
    /// 参数：`window`/`cx` - GPUI 窗口与视图上下文。
    /// 返回：无。
    fn resync_after_lag(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.theme_save_queue.is_busy() {
            self.cached_theme_mode = read_theme_mode(&self.state.get_config_manager());
        }
        theme::apply_global_theme(&self.state, &self.host, cx);
        self.components = self.state.get_config_manager().get_all_components();
        self.form.apply_optimistic_enabled(&mut self.components);
        self.reload_plugins(cx);
        if let Some(active) = self.plugins.plugin_settings.as_ref() {
            let active_id = active.plugin_id.as_str();
            let still_running = self.plugins.plugins.iter().any(|plugin| {
                plugin.plugin_id == active_id
                    && plugin.enabled
                    && plugin.state == PluginRuntimeState::Running
            });
            if !still_running {
                self.close_plugin_settings(cx);
                window.push_notification(
                    Notification::warning(
                        self.tr("settings.thirdPartyPlugins.settingsClosedUnavailable"),
                    ),
                    cx,
                );
            }
        }
        if let Some(scope) = self.form.plugin_component_scope.as_ref() {
            let plugin_exists = self
                .plugins
                .plugins
                .iter()
                .any(|plugin| plugin.plugin_id == scope.plugin_id);
            if !plugin_exists {
                self.form.clear_plugin_subpage_state(cx);
                self.page = Page::Plugins;
            }
        }
        self.form.data_options.clear();
        self.form.data_options_attempted.clear();
        self.sync_language_placeholders(window, cx);
        self.refresh_form_model_pickers(window, cx);
        self.models_on_external_config_changed(window, cx);
        self.assistant_sync_model_picker(window, cx);
        self.refresh_global_search_if_active();
        let should_reload_form =
            self.form.selected_component.as_deref().is_some_and(|id| {
                !self.form.has_pending_edits() && !self.form.is_save_in_flight(id)
            });
        if should_reload_form {
            self.load_component(window, cx);
        }
        self.refresh_inspector(cx);
        if let Some(target) = self.host.take_pending_settings_target() {
            self.navigate_to_external_target(target, window, cx);
        }
        cx.notify();
    }

    /// 语言切换或事件重同步后，刷新设置窗口全部持久化输入框的占位提示文本。
    ///
    /// 参数：`window`/`cx` - GPUI 窗口与视图上下文。
    /// 返回：无。
    fn sync_language_placeholders(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let filter_ph = self.tr("settings.searchPlaceholder");
        self.filter_input
            .update(cx, |state, cx| state.set_placeholder(filter_ph, window, cx));

        let assistant_ph = self.tr("settings.assistant.placeholder");
        self.assistant.input.update(cx, |state, cx| {
            state.set_placeholder(assistant_ph, window, cx)
        });

        let assistant_search_ph = self.tr("settings.assistant.searchPlaceholder");
        self.assistant.search_input.update(cx, |state, cx| {
            state.set_placeholder(assistant_search_ph, window, cx)
        });

        let plugins_filter_ph = self.tr("settings.pluginsPage.searchPlaceholder");
        if let Some(input) = &self.plugins.filter_input {
            input.update(cx, |state, cx| {
                state.set_placeholder(plugins_filter_ph, window, cx)
            });
        }

        self.models_sync_language_placeholders(window, cx);
        self.form.sync_language_placeholders(window, cx);
    }

    /// 一体化客户端标题栏（纯粹窗口 Chrome：仅承载标题与原生窗口控制区）。
    fn render_titlebar(&self, cx: &mut Context<Self>) -> AnyElement {
        let title = hare_core::kernel::setting_window_title(&self.state);
        TitleBar::new()
            .bg(cx.theme().title_bar)
            .border_b_1()
            .border_color(cx.theme().title_bar_border)
            .on_close_window(cx.listener(|this, _, window, cx| {
                this.request_close_settings(window, cx);
            }))
            .child(
                h_flex().flex_1().min_w_0().items_center().child(
                    div()
                        .flex_shrink_0()
                        .text_xs()
                        .font_semibold()
                        .text_color(cx.theme().foreground)
                        .child(title),
                ),
            )
            .into_any_element()
    }

    /// 左侧分类栏（14rem）：内置清空与快捷键提示的全局搜索框、三组导航与底部三态主题分段切换。
    fn render_sidebar(
        &self,
        bottom_left_radius: Pixels,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let show_shortcut_hint =
            self.filter_query.is_empty() && !self.filter_input.focus_handle(cx).is_focused(window);
        let shortcut_label = if cfg!(target_os = "macos") {
            "⌘K"
        } else {
            "Ctrl+K"
        };
        v_flex()
            .w_56()
            .flex_shrink_0()
            .h_full()
            .rounded_bl(bottom_left_radius)
            .border_r_1()
            .border_color(cx.theme().sidebar_border)
            .bg(cx.theme().sidebar)
            .child(
                div().px_3().pt_3().pb_2().child(
                    Input::new(self.filter_input())
                        .small()
                        .cleanable(true)
                        .prefix(
                            Icon::new(IconName::Search)
                                .small()
                                .text_color(cx.theme().muted_foreground),
                        )
                        .when(show_shortcut_hint, |this| {
                            this.suffix(Kbd::label(shortcut_label))
                        })
                        .w_full(),
                ),
            )
            .child(
                v_flex()
                    .flex_1()
                    .min_h_0()
                    .px_2()
                    .py_1()
                    .overflow_y_scrollbar()
                    .id("settings-sidebar-scroll")
                    .child(self.render_categories(cx)),
            )
            .child(self.render_theme_switcher(cx))
            .into_any_element()
    }

    /// 分类分组列表。
    fn render_categories(&self, cx: &mut Context<Self>) -> AnyElement {
        let mut list = v_flex().gap_0p5();
        list = list.child(self.render_sidebar_group_label("settings.sidebar.groupCore", false, cx));
        for category in [
            Category::Core,
            Category::Hotkeys,
            Category::Appearance,
            Category::Models,
            Category::Pipeline,
        ] {
            list = list.child(self.render_category_item(category, cx));
        }

        list = list.child(self.render_sidebar_group_label(
            "settings.sidebar.groupExtensions",
            true,
            cx,
        ));
        // 扩展分组：当前展示插件管理，插件市场等扩展页直接挂载回此分组。
        list = list.child(self.render_category_item(Category::Plugins, cx));

        list =
            list.child(self.render_sidebar_group_label("settings.sidebar.groupSystem", true, cx));
        list = list.child(self.render_category_item(Category::Assistant, cx));
        if self.debug_enabled() {
            list = list.child(self.render_category_item(Category::Debug, cx));
        }
        list = list.child(self.render_category_item(Category::About, cx));
        list.into_any_element()
    }

    /// 侧栏分组小标。
    fn render_sidebar_group_label(
        &self,
        key: &str,
        spaced: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        div()
            .px_2p5()
            .when(spaced, |this| this.pt_3())
            .when(!spaced, |this| this.pt_1())
            .pb_1()
            .text_xs()
            .font_semibold()
            .text_color(cx.theme().muted_foreground)
            .child(self.tr(key))
            .into_any_element()
    }

    /// 单个分类导航项（纯中性灰选中底，无装饰色条）。
    fn render_category_item(&self, category: Category, cx: &mut Context<Self>) -> AnyElement {
        let selected = self.category() == category;
        let label = self.category_label(category);
        let icon = category_icon(category);
        let show_update_dot =
            category == Category::About && self.state.updater().has_available_update();
        h_flex()
            .id(("settings-category", category as u8 as usize))
            .h_8()
            .px_2p5()
            .gap_2()
            .items_center()
            .rounded(cx.theme().radius)
            .text_sm()
            .when(selected, |this| {
                this.bg(cx.theme().sidebar_accent)
                    .text_color(cx.theme().sidebar_accent_foreground)
                    .font_semibold()
            })
            .when(!selected, |this| {
                this.text_color(cx.theme().muted_foreground).hover(|style| {
                    style
                        .bg(cx.theme().list_hover)
                        .text_color(cx.theme().foreground)
                })
            })
            .on_click(cx.listener(move |this, _, window, cx| {
                this.select_category(category, window, cx);
            }))
            .child(icon.size_4())
            .child(div().min_w_0().truncate().child(label))
            .when(show_update_dot, |this| {
                this.child(
                    div()
                        .ml_auto()
                        .flex_shrink_0()
                        .size_1p5()
                        .rounded_full_style(cx)
                        .bg(cx.theme().primary),
                )
            })
            .into_any_element()
    }

    /// 侧栏底部三态主题快捷切换条（使用标准 `TabBar::segmented`）。
    fn render_theme_switcher(&self, cx: &mut Context<Self>) -> AnyElement {
        let current = self.current_theme_mode();
        const MODE_KEYS: [&str; 3] = ["system", "light", "dark"];
        let labels = [
            self.tr("settings.themeShort.system"),
            self.tr("settings.themeShort.light"),
            self.tr("settings.themeShort.dark"),
        ];
        let selected_ix = MODE_KEYS
            .iter()
            .position(|mode| *mode == current)
            .unwrap_or(0);

        div()
            .p_3()
            .border_t_1()
            .border_color(cx.theme().sidebar_border)
            .child(
                TabBar::new("sidebar-theme-switcher")
                    .segmented()
                    .w_full()
                    .selected_index(selected_ix)
                    .children(labels.into_iter().map(|label| {
                        Tab::new()
                            .flex_1()
                            .aria_label(label.clone())
                            .child(div().text_xs().child(label))
                    }))
                    .on_click(cx.listener(|this, ix: &usize, window, cx| {
                        if let Some(mode) = MODE_KEYS.get(*ix) {
                            this.set_theme_mode(mode, window, cx);
                        }
                    })),
            )
            .into_any_element()
    }

    /// 右侧内容区（含全局跨页搜索视图与底部脏状态吸附操作条）。
    fn render_content(
        &mut self,
        bottom_right_radius: Pixels,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let show_global_search = !self.filter_query.trim().is_empty();
        let pipeline = self.page() == Page::Component && self.category() == Category::Pipeline;
        let full_height_page = show_global_search
            || matches!(
                self.page(),
                Page::Component
                    | Page::Models
                    | Page::Plugins
                    | Page::Assistant
                    | Page::PluginSettings
            );
        let show_dirty_bar = !show_global_search && self.should_show_dirty_bar();

        let scroll_key = match self.page() {
            Page::Component => format!("component-{}", self.selected_component().unwrap_or("none")),
            Page::Models => "models".to_string(),
            Page::Plugins => "plugins".to_string(),
            Page::PluginSettings => "plugin-settings".to_string(),
            Page::About => "about".to_string(),
            Page::Assistant => "assistant".to_string(),
            Page::Debug => "debug".to_string(),
        };
        let page_body = if show_global_search {
            self.render_global_search_results(cx)
        } else {
            match self.page() {
                Page::Component if pipeline => self.render_pipeline(window, cx),
                Page::Component => self.render_component_page(window, cx),
                Page::Models => self.render_models(window, cx),
                Page::Plugins => self.render_plugins(cx),
                Page::PluginSettings => self.render_plugin_settings(cx),
                Page::About => self.render_about(cx),
                Page::Assistant => self.render_assistant(cx),
                Page::Debug => self.render_debug(cx),
            }
        };
        let body_container: AnyElement = if full_height_page {
            v_flex()
                .flex_1()
                .min_w_0()
                .min_h_0()
                .overflow_hidden()
                .child(page_body)
                .into_any_element()
        } else {
            v_flex()
                .flex_1()
                .min_w_0()
                .min_h_0()
                .overflow_y_scrollbar()
                .id(format!("settings-page-scroll-{scroll_key}"))
                .child(page_body)
                .into_any_element()
        };

        v_flex()
            .flex_1()
            .min_w_0()
            .min_h_0()
            .h_full()
            .rounded_br(bottom_right_radius)
            .bg(cx.theme().background)
            .child(body_container)
            .when(show_dirty_bar, |this| {
                this.child(self.render_dirty_bar(bottom_right_radius, cx))
            })
            .into_any_element()
    }

    /// 渲染右侧全局跨页搜索结果视图与零结果「问 AI」移交空态。
    fn render_global_search_results(&self, cx: &mut Context<Self>) -> AnyElement {
        let muted = cx.theme().muted_foreground;
        let list_active = cx.theme().list_active;
        let list_hover = cx.theme().list_hover;
        let radius = cx.theme().radius;
        let title = self.tr("settings.globalSearch.title");
        let trailing = (!self.global_search_pending).then(|| {
            div()
                .text_xs()
                .text_color(muted)
                .child(
                    self.tr("settings.globalSearch.resultCount")
                        .replace("{count}", &self.global_search_hits.len().to_string()),
                )
                .into_any_element()
        });
        let header = chrome::render_page_header(title.into(), None, trailing, cx);

        if !self.global_search_pending && self.global_search_hits.is_empty() {
            let query = self.filter_query.trim().to_string();
            let empty_title = self.tr("settings.globalSearch.emptyTitle");
            let empty_desc = self
                .tr("settings.globalSearch.emptyDesc")
                .replace("{query}", &query);
            return v_flex()
                .size_full()
                .min_h_0()
                .child(header)
                .child(
                    v_flex()
                        .flex_1()
                        .items_center()
                        .justify_center()
                        .px_6()
                        .py_10()
                        .gap_3()
                        .child(Icon::new(IconName::Search).large().text_color(muted))
                        .child(div().text_base().font_semibold().child(empty_title))
                        .child(
                            div()
                                .max_w(rems(28.))
                                .text_sm()
                                .text_color(muted)
                                .child(empty_desc),
                        )
                        .child(
                            h_flex()
                                .pt_2()
                                .gap_2p5()
                                .items_center()
                                .child(
                                    Button::new("global-search-clear")
                                        .label(self.tr("settings.globalSearch.clear"))
                                        .outline()
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            this.clear_global_search(window, cx);
                                        })),
                                )
                                .child(
                                    Button::new("global-search-ask-ai")
                                        .icon(IconName::Bot)
                                        .label(self.tr("settings.globalSearch.askAi"))
                                        .primary()
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            this.ask_ai_from_global_search(window, cx);
                                        })),
                                ),
                        ),
                )
                .into_any_element();
        }

        let selected_ix = self.global_search_selected;
        let rows: Vec<AnyElement> = self
            .global_search_hits
            .iter()
            .enumerate()
            .map(|(index, hit)| {
                let selected = index == selected_ix;
                let hit_for_click = hit.clone();
                let hit_id = global_search_hit_element_id(&self.global_search_hits, index);
                h_flex()
                    .id(hit_id)
                    .flex_shrink_0()
                    .w_full()
                    .max_w(rems(50.))
                    .px_3()
                    .py_2p5()
                    .gap_4()
                    .items_center()
                    .justify_between()
                    .rounded(radius)
                    .when(selected, |this| this.bg(list_active))
                    .when(!selected, |this| {
                        this.hover(move |style| style.bg(list_hover))
                    })
                    .on_click(cx.listener(move |this, _, window, cx| {
                        if this.global_search_pending {
                            return;
                        }
                        this.jump_to_global_search_hit(hit_for_click.clone(), window, cx);
                    }))
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .gap_0p5()
                            .child(
                                div()
                                    .text_sm()
                                    .font_medium()
                                    .truncate()
                                    .child(hit.title.clone()),
                            )
                            .when(!hit.description.is_empty(), |this| {
                                this.child(
                                    div()
                                        .text_xs()
                                        .text_color(muted)
                                        .truncate()
                                        .child(hit.description.clone()),
                                )
                            }),
                    )
                    .child(
                        div()
                            .flex_shrink_0()
                            .text_xs()
                            .text_color(muted)
                            .child(hit.breadcrumb.clone()),
                    )
                    .into_any_element()
            })
            .collect();

        v_flex()
            .size_full()
            .min_h_0()
            .child(header)
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .min_h_0()
                    .px_4()
                    .py_3()
                    .gap_0p5()
                    .id("settings-global-search-scroll")
                    .overflow_y_scroll()
                    .track_scroll(&self.global_search_scroll)
                    .vertical_scrollbar(&self.global_search_scroll)
                    .children(rows),
            )
            .into_any_element()
    }

    /// 底部脏状态吸附操作条：手动保存组件展示应用/丢弃条；即时保存组件仅在存在非法输入时展示恢复上次有效值条。
    fn render_dirty_bar(&self, bottom_right_radius: Pixels, cx: &mut Context<Self>) -> AnyElement {
        let is_immediate_invalid = self.form.is_current_component_immediate();
        let message = self.tr(if is_immediate_invalid {
            "settings.invalidInputBar"
        } else {
            "settings.unsavedIndicator"
        });
        h_flex()
            .flex_shrink_0()
            .px_6()
            .py_3()
            .gap_3()
            .items_center()
            .rounded_br(bottom_right_radius)
            .bg(cx.theme().secondary)
            .border_t_1()
            .border_color(cx.theme().border)
            .child(
                div()
                    .flex_1()
                    .text_sm()
                    .text_color(if is_immediate_invalid {
                        cx.theme().danger
                    } else {
                        cx.theme().muted_foreground
                    })
                    .child(message),
            )
            .when(is_immediate_invalid, |this| {
                this.child(
                    Button::new("settings-restore-last-valid")
                        .label(self.tr("settings.restoreLastValid"))
                        .outline()
                        .on_click(cx.listener(|this, _, window, cx| this.discard(window, cx))),
                )
            })
            .when(!is_immediate_invalid, |this| {
                this.child(
                    Button::new("settings-discard")
                        .label(self.tr("settings.discard"))
                        .outline()
                        .on_click(cx.listener(|this, _, window, cx| this.discard(window, cx))),
                )
                .child(
                    Button::new("settings-save")
                        .label(self.tr("settings.save"))
                        .primary()
                        .on_click(cx.listener(|this, _, window, cx| this.save(window, cx))),
                )
            })
            .into_any_element()
    }
}

impl Render for SettingsShell {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let win_radii = window_corner_radii(window, cx);
        div()
            .id("settings-root")
            .key_context(SETTINGS_KEY_CONTEXT)
            .track_focus(self.focus_handle())
            .flex()
            .flex_col()
            .size_full()
            .rounded_tl(win_radii.top_left)
            .rounded_tr(win_radii.top_right)
            .rounded_bl(win_radii.bottom_left)
            .rounded_br(win_radii.bottom_right)
            .bg(cx.theme().background)
            .text_color(cx.theme().foreground)
            .capture_key_down(cx.listener(Self::handle_hotkey_key))
            .capture_key_down(cx.listener(Self::handle_global_search_key))
            .capture_action(cx.listener(Self::capture_input_escape))
            .on_action(cx.listener(Self::handle_focus_settings_search))
            .on_action(cx.listener(Self::handle_close_settings))
            .on_action(cx.listener(Self::handle_close_settings_window))
            .child(self.render_titlebar(cx))
            .child(
                h_flex()
                    .flex_1()
                    .min_h_0()
                    .items_stretch()
                    .child(self.render_sidebar(win_radii.bottom_left, window, cx))
                    .child(self.render_content(win_radii.bottom_right, window, cx)),
            )
    }
}

impl Drop for SettingsShell {
    fn drop(&mut self) {
        if let Some(token) = self.instance_token
            && self.host.mark_settings_window_closed_if_token(token)
            && !self.closed_by_host
        {
            self.plugins.release_script_view();
        }
    }
}

/// 侧栏分类图标。
fn category_icon(category: Category) -> Icon {
    match category {
        Category::Core => Icon::new(IconName::Settings),
        Category::Hotkeys => Icon::empty().data(KEYBOARD_SVG),
        Category::Appearance => Icon::new(IconName::Palette),
        Category::Models => Icon::new(IconName::Cpu),
        Category::Pipeline => Icon::new(IconName::Search),
        Category::Plugins => Icon::new(IconName::LayoutDashboard),
        Category::About => Icon::new(IconName::Info),
        Category::Assistant => Icon::new(IconName::Bot),
        Category::Debug => Icon::new(IconName::Inspector),
    }
}

/// 由 `SettingsSubView` 守卫状态、激活弹层与窗口级状态组合构造纯 `SettingsEscapeContext` 快照。
///
/// 参数：
/// - `page` - 当前页面路由；
/// - `active_guard` - 当前激活子视图上报的守卫状态；
/// - `active_has_open_overlay` - 当前激活子视图是否持有展开弹层；
/// - `window` - 窗口级弹窗、延迟栈、IME 与侧栏筛选状态。
pub(super) fn escape_context_from_guards(
    page: Page,
    active_guard: SubViewGuardState,
    active_has_open_overlay: bool,
    window: EscapeWindowInputs,
) -> SettingsEscapeContext {
    SettingsEscapeContext {
        hotkey_recording: active_guard.hotkey_recording,
        has_dialog_or_sheet: window.has_dialog_or_sheet,
        has_open_color_picker: active_has_open_overlay,
        in_deferred_overlay: window.in_deferred_overlay,
        ime_composing: window.ime_composing,
        renaming_assistant: active_guard.inline_editing,
        filter_focused: window.filter_focused,
        filter_has_text: window.filter_has_text,
        page,
        in_plugin_schema_subpage: active_guard.in_subpage,
        dirty: active_guard.dirty,
        is_immediate: active_guard.is_immediate,
        has_invalid_color: active_guard.has_invalid_input,
    }
}

/// 结合子视图守卫状态裁决标题栏关闭按钮 / `Cmd+W` 的关窗动作。
///
/// 参数：`page` - 当前设置页；`guard` - 当前激活子视图守卫快照。
/// 返回：对应的 `CloseGuardAction`。
pub(super) fn resolve_close_guard(page: Page, guard: SubViewGuardState) -> CloseGuardAction {
    if matches!(page, Page::Component | Page::Models) {
        if guard.has_invalid_input || (guard.dirty && !guard.is_immediate) {
            return CloseGuardAction::ConfirmDiscard;
        }
        if guard.dirty && guard.is_immediate {
            return CloseGuardAction::FlushAndClose;
        }
    }
    CloseGuardAction::CloseNow
}

/// 判断切页导航时是否应直接即时冲刷并放行跳转（不弹丢弃确认框）。
///
/// 覆盖 `Page::Models` 与 `Page::Component` 的即时保存脏态且无非法输入场景。
pub(super) fn should_flush_immediate_on_navigation(page: Page, guard: SubViewGuardState) -> bool {
    matches!(page, Page::Models | Page::Component)
        && guard.dirty
        && guard.is_immediate
        && !guard.has_invalid_input
}

/// 判断收到的 `HostEvent::ConfigChanged` 是否为当前组件自身即时保存的回声事件。
///
/// 参数：`selected_component` - 当前表单选中组件 ID；`event_component` - 事件携带的组件 ID；
/// `saved` - 当前表单已确认落盘的配置快照；`latest_from_config` - `ConfigManager` 最新快照；
/// `contribution` - 当前组件的 schema 契约（用于复用唯一权威 `strip_transient`）。
/// 返回：仅当组件匹配且剔除瞬态字段后的最新快照等于 `saved` 时返回 `true`，提示跳过重载以保护输入焦点。
pub(super) fn should_ignore_self_echo_config_event(
    selected_component: Option<&str>,
    event_component: &str,
    saved: &Value,
    latest_from_config: Option<&Value>,
    contribution: Option<&SettingsContribution>,
) -> bool {
    if selected_component != Some(event_component) {
        return false;
    }
    let (Some(latest), Some(contribution)) = (latest_from_config, contribution) else {
        return false;
    };
    contribution.strip_transient(latest.clone()) == *saved
}

/// 基于子视图守卫快照裁决切页/导航是否需要弹窗确认丢弃（允许直接跳转时返回 `None`）。
///
/// 参数：`guard` - 当前激活子视图守卫快照。
/// 返回：存在未保存草稿返回 `Some(UnsavedChanges)`；仅存在非法格式输入返回 `Some(InvalidInputOnly)`；干净态返回 `None`。
pub(super) fn resolve_navigation_guard(guard: SubViewGuardState) -> Option<NavigationGuardKind> {
    if guard.dirty {
        Some(NavigationGuardKind::UnsavedChanges)
    } else if guard.has_invalid_input {
        Some(NavigationGuardKind::InvalidInputOnly)
    } else {
        None
    }
}

/// 统一判断当前是否存在任意激活浮层（模态对话框/抽屉、调色盘弹层或 `Select` / `DropdownMenu` 延迟弹层）。
pub(super) fn has_any_active_overlay(
    has_dialog_or_sheet: bool,
    has_open_color_picker: bool,
    in_deferred_overlay: bool,
) -> bool {
    has_dialog_or_sheet || has_open_color_picker || in_deferred_overlay
}

/// 根据异步即时保存回调的落盘结果与视图当前状态，裁决是否继续隐藏设置窗或退出插件子页。
///
/// 参数：
/// - `save_succeeded`：`apply_settings` 是否返回 `Ok(())`；
/// - `same_component`：视图是否仍停留在同一设置组件与组件页；
/// - `revision_matches`：异步等待期间是否未发生新编辑或新冲刷（`immediate_revision` 一致）；
/// - `clean_after_save`：更新 `saved` 后草稿是否已干净且无非法颜色；
/// - `in_plugin_schema_subpage`：是否处于插件原生 schema 子页上下文；
/// - `target`：本次保存是否由关窗/退出子页冲刷发起。
pub(super) fn resolve_post_flush_action(
    save_succeeded: bool,
    same_component: bool,
    revision_matches: bool,
    clean_after_save: bool,
    in_plugin_schema_subpage: bool,
    target: Option<FlushTarget>,
) -> PostFlushAction {
    let Some(target) = target else {
        return PostFlushAction::StayOpen;
    };
    if !save_succeeded || !same_component || !revision_matches || !clean_after_save {
        return PostFlushAction::StayOpen;
    }
    match target {
        FlushTarget::CloseWindow => PostFlushAction::HideWindow,
        FlushTarget::ExitPluginSubpage if in_plugin_schema_subpage => {
            PostFlushAction::ExitPluginSubpage
        }
        FlushTarget::ExitPluginSubpage => PostFlushAction::StayOpen,
    }
}

/// 根据当前设置页表面状态按 6 级优先级栈裁决 `Esc` 应触发的唯一动作。
///
/// 优先级从高到低依次为：
/// 1. 快捷键录制中（无模态弹窗覆盖时）→ `ConsumeRecording`
/// 2. 输入法 IME 预编辑态 → `ConsumeIme`；活跃框架浮层（模态框/抽屉、`ColorPicker`、`Select` / `DropdownMenu`）→ 阻塞或先收起游离调色盘
/// 3. 「问 AI」行内重命名中 → `CancelAssistantRename`
/// 4. 侧栏全局搜索框有文本（无论是否聚焦）→ `ClearFilter`
/// 5. 插件脚本子页 / 插件原生 schema 子页（干净或即时保存直接退回，手动保存脏态/非法颜色触发保护）
/// 6. `Page::Component` / `Page::Models` 即时保存脏态（无非法颜色）→ `FlushImmediateAndClose`；手动保存脏态或非法颜色 → `ConfirmDiscardBeforeClose`；其余干净态 → `CloseNow`。
///
/// 参数：`ctx` - 当前设置的纯状态快照。
/// 返回：应当执行的唯一 `SettingsEscapeOutcome`。
pub(super) fn resolve_settings_escape_action(ctx: SettingsEscapeContext) -> SettingsEscapeOutcome {
    if ctx.hotkey_recording && !ctx.has_dialog_or_sheet {
        return SettingsEscapeOutcome::ConsumeRecording;
    }
    if ctx.ime_composing {
        return SettingsEscapeOutcome::ConsumeIme;
    }
    if ctx.has_dialog_or_sheet {
        return SettingsEscapeOutcome::BlockOverlay;
    }
    if ctx.has_open_color_picker {
        return SettingsEscapeOutcome::DismissColorPicker;
    }
    if ctx.in_deferred_overlay {
        return SettingsEscapeOutcome::BlockOverlay;
    }
    if ctx.renaming_assistant {
        return SettingsEscapeOutcome::CancelAssistantRename;
    }
    if ctx.filter_has_text {
        return SettingsEscapeOutcome::ClearFilter;
    }
    if ctx.page == Page::PluginSettings {
        return SettingsEscapeOutcome::ExitPluginSubpage;
    }
    if ctx.page == Page::Component && ctx.in_plugin_schema_subpage {
        if ctx.has_invalid_color || (ctx.dirty && !ctx.is_immediate) {
            return SettingsEscapeOutcome::ConfirmDiscardBeforeClose;
        }
        return SettingsEscapeOutcome::ExitPluginSubpage;
    }
    if matches!(ctx.page, Page::Component | Page::Models) {
        if ctx.has_invalid_color || (ctx.dirty && !ctx.is_immediate) {
            return SettingsEscapeOutcome::ConfirmDiscardBeforeClose;
        }
        if ctx.dirty && ctx.is_immediate {
            return SettingsEscapeOutcome::FlushImmediateAndClose;
        }
    }
    SettingsEscapeOutcome::CloseNow
}

/// 判断应用级 `observe_keystrokes` 兜底监听器是否应当处理本次无焦点 `Esc` 按键。
///
/// 仅当按键未触发任何已绑定 Action、窗口内无任何聚焦元素、无活跃模态浮层（Dialog/Sheet/调色盘）、
/// 未处于快捷键录制中、无任何修饰键且按键为 `escape`（忽略大小写）时返回 `true`。
pub(super) fn should_handle_unfocused_escape(
    event_has_action: bool,
    focused: bool,
    has_overlay: bool,
    is_recording: bool,
    key: &str,
    has_modifiers: bool,
) -> bool {
    !event_has_action
        && !focused
        && !has_overlay
        && !is_recording
        && !has_modifiers
        && key.eq_ignore_ascii_case("escape")
}

/// 判断核心组件是否为无任何可配置项的纯内部服务组件（如 `candidate-registry-config`）。
///
/// 核心组件没有启用开关；当其 schema 不含任何配置字段时，用户无任何可操作项，
/// 不在设置页页签与 AI 说明书导航中展示（后端仍保持注册以响应跨组件 `ConfigAction`）。
/// 参数：`config` - 配置管理器；`component` - 待判定的组件元信息。
/// 返回：属于纯内部核心服务组件返回 `true`，否则返回 `false`。
pub(super) fn is_internal_core_component(
    config: &ConfigManager,
    component: &ComponentInfo,
) -> bool {
    component.component_type == ComponentType::Core
        && config
            .get_component_schema(&component.component_id)
            .is_some_and(|schema| schema.contribution.properties.is_empty())
}

/// 取默认组件。
/// 参数：`config` - 配置管理器；`components` - 全部组件。
/// 返回：排除专属页组件与内部核心服务组件后，优先 `general-config`，其次第一个核心组件，最后第一个可见组件。
fn default_component_id(config: &ConfigManager, components: &[ComponentInfo]) -> Option<String> {
    let is_excluded = |component: &&ComponentInfo| {
        matches!(
            component.component_id.as_str(),
            MODEL_CONFIG_ID | HELP_AGENT_CONFIG_ID | SMART_TRIGGER_CONFIG_ID
        ) || is_internal_core_component(config, component)
    };
    components
        .iter()
        .filter(|component| !is_excluded(component))
        .find(|component| component.component_id == GENERAL_CONFIG_ID)
        .or_else(|| {
            components
                .iter()
                .filter(|component| !is_excluded(component))
                .find(|component| component.component_type == ComponentType::Core)
        })
        .or_else(|| components.iter().find(|component| !is_excluded(component)))
        .map(|component| component.component_id.clone())
}

/// 读取后端译文（供同模块子视图在不持有外壳借用时安全查译文）。
/// 参数：`state` - 应用状态；`key` - i18n key。
/// 返回：当前语言译文。
pub(super) fn tr(state: &AppState, key: &str) -> String {
    let i18n = state.get_i18n_manager();
    i18n.t(&i18n.current_language(), key)
}

/// 将主题模式字符串规范化为后端 `THEME_OPTIONS` 中的合法枚举值，非法值回退 `DEFAULT_THEME`。
/// 参数：`mode` - 待规范化的主题模式字符串。
/// 返回：合法的 `"system"` / `"light"` / `"dark"` 字符串。
fn normalize_theme_mode(mode: &str) -> String {
    if THEME_OPTIONS.contains(&mode) {
        mode.to_string()
    } else {
        DEFAULT_THEME.to_string()
    }
}

/// 从配置管理器读取强类型外观配置中的当前主题模式，缺失或非法值安全回退 `DEFAULT_THEME`。
/// 参数：`config` - 配置管理器。
/// 返回：规范化后的主题模式字符串。
pub(super) fn read_theme_mode(config: &ConfigManager) -> String {
    let settings = theme::load_appearance_settings(config);
    normalize_theme_mode(&settings.theme)
}

/// 经 `update_settings_atomic` 原子更新 `appearance-config` 中的 `theme` 字段，保留其余配置不变。
/// 参数：`config` - 配置管理器；`mode` - 目标主题模式字符串。
/// 返回：成功返回 `Ok(())`；序列化或持久化失败返回错误文本。
pub(super) async fn persist_theme_mode(config: &ConfigManager, mode: &str) -> Result<(), String> {
    let normalized = normalize_theme_mode(mode);
    config
        .update_settings_atomic(APPEARANCE_CONFIG_ID, move |value| {
            let parsed = theme::try_parse_appearance_settings(value.clone());
            let parsed_ok = parsed.is_some();
            let mut settings = parsed.unwrap_or_default();
            if parsed_ok && settings.theme == normalized {
                return false;
            }
            settings.theme = normalized;
            match serde_json::to_value(&settings) {
                Ok(serialized) => {
                    *value = serialized;
                    true
                }
                Err(error) => {
                    tracing::warn!(error = %error, "序列化 AppearanceSettings 失败");
                    false
                }
            }
        })
        .await
        .map(|_| ())
        .map_err(|e| e.to_string())
}

/// 在侧栏快捷切换主题时同步 `appearance-config` 的 `draft`/`saved`，
/// 不覆盖用户在表单里对其他字段的未保存修改，且不触碰无关组件的脏状态。
/// 返回：当前正在编辑 `appearance-config` 时返回 `Some(draft != saved)`；其他组件返回 `None`。
pub(super) fn sync_theme_field_in_buffers(
    selected_component: Option<&str>,
    draft: &mut Value,
    saved: &mut Value,
    mode: &str,
) -> Option<bool> {
    if selected_component != Some(APPEARANCE_CONFIG_ID) {
        return None;
    }
    if let Some(map) = draft.as_object_mut() {
        map.insert("theme".to_string(), Value::String(mode.to_string()));
    }
    if let Some(map) = saved.as_object_mut() {
        map.insert("theme".to_string(), Value::String(mode.to_string()));
    }
    Some(draft != saved)
}

/// 计算静态页面、无字段组件或插件条目的查询匹配得分。
///
/// 参数：`needle` - 已去空白并转小写的查询词；`title` - 显示标题；`description` - 说明文案；`id` - 可选标识。
/// 返回：命中时返回正得分（标题精确 > ID 精确 > 标题前缀 > 标题包含 > ID 包含 > 说明包含），否则返回 `None`。
fn match_entry_score(needle: &str, title: &str, description: &str, id: &str) -> Option<u32> {
    let title_lower = title.to_lowercase();
    if title_lower == needle {
        return Some(95);
    }
    if !id.is_empty() && id.to_lowercase() == needle {
        return Some(90);
    }
    if title_lower.starts_with(needle) {
        return Some(80);
    }
    if title_lower.contains(needle) {
        return Some(60);
    }
    if !id.is_empty() && id.to_lowercase().contains(needle) {
        return Some(55);
    }
    if description.to_lowercase().contains(needle) {
        return Some(35);
    }
    None
}

/// 聚合说明书字段命中、静态页面、无字段组件与插件列表，生成全局跨页搜索结果。
///
/// 排除已有独立工作台的原始配置字段（`MODEL_CONFIG_ID`、`HELP_AGENT_CONFIG_ID`、`SMART_TRIGGER_CONFIG_ID`），
/// 并仅在 `debug_enabled` 为 `true` 时纳入调试页。
///
/// 参数：`query` - 搜索词；`manual_hits` - 后端 `SettingsManual` 检索结果（唯一字段索引权威）；
/// `static_pages` - 静态一级页面列表；`zero_field_components` - 无配置字段但仍可启停的组件列表；
/// `plugins` - 插件列表；`debug_enabled` - 是否开启调试模式；`plugins_category_label` - 插件分类标题；
/// `component_breadcrumb` - 根据 `(component_id, component_name, group)` 生成层级面包屑的回调。
/// 返回：按相关性降序排列的 `GlobalSearchHit` 列表（空查询返回空列表）。
// 仅此处保持纯函数参数扁平，避免为单次聚合引入一次性上下文包装结构。
#[allow(clippy::too_many_arguments)]
pub(super) fn build_global_search_hits(
    query: &str,
    manual_hits: Vec<ManualHit>,
    static_pages: &[GlobalSearchStaticPage],
    zero_field_components: &[GlobalSearchComponentItem],
    plugins: &[GlobalSearchPluginItem],
    debug_enabled: bool,
    plugins_category_label: &str,
    component_breadcrumb: impl Fn(&str, &str, &str) -> String,
) -> Vec<GlobalSearchHit> {
    let needle = query.trim().to_lowercase();
    if needle.is_empty() {
        return Vec::new();
    }
    let mut results = Vec::new();
    for hit in manual_hits {
        if matches!(
            hit.component_id.as_str(),
            MODEL_CONFIG_ID | HELP_AGENT_CONFIG_ID | SMART_TRIGGER_CONFIG_ID
        ) {
            continue;
        }
        let title = if hit.label.is_empty() {
            hit.field_key.clone()
        } else {
            hit.label
        };
        let breadcrumb = component_breadcrumb(&hit.component_id, &hit.component_name, &hit.group);
        results.push(GlobalSearchHit {
            title,
            description: hit.description,
            breadcrumb,
            target: GlobalSearchTarget::Field {
                component_id: hit.component_id,
                field_key: hit.field_key,
            },
            score: hit.score,
        });
    }
    for page in static_pages {
        if page.category == Category::Debug && !debug_enabled {
            continue;
        }
        if let Some(score) = match_entry_score(&needle, &page.title, &page.description, "") {
            results.push(GlobalSearchHit {
                title: page.title.clone(),
                description: page.description.clone(),
                breadcrumb: page.title.clone(),
                target: GlobalSearchTarget::Category(page.category),
                score,
            });
        }
    }
    for component in zero_field_components {
        if matches!(
            component.component_id.as_str(),
            MODEL_CONFIG_ID | HELP_AGENT_CONFIG_ID | SMART_TRIGGER_CONFIG_ID
        ) {
            continue;
        }
        if let Some(score) = match_entry_score(
            &needle,
            &component.name,
            &component.description,
            &component.component_id,
        ) {
            results.push(GlobalSearchHit {
                title: component.name.clone(),
                description: component.description.clone(),
                breadcrumb: component.breadcrumb.clone(),
                target: GlobalSearchTarget::Component(component.component_id.clone()),
                score,
            });
        }
    }
    for plugin in plugins {
        if let Some(score) = match_entry_score(
            &needle,
            &plugin.name,
            &plugin.description,
            &plugin.plugin_id,
        ) {
            results.push(GlobalSearchHit {
                title: plugin.name.clone(),
                description: plugin.description.clone(),
                breadcrumb: format!("{plugins_category_label} › {}", plugin.name),
                target: GlobalSearchTarget::Plugin(plugin.plugin_id.clone()),
                score,
            });
        }
    }
    results.sort_by(|a, b| {
        b.score
            .cmp(&a.score)
            .then_with(|| a.title.cmp(&b.title))
            .then_with(|| a.breadcrumb.cmp(&b.breadcrumb))
    });
    results.truncate(GLOBAL_SEARCH_LIMIT);
    results
}

/// 为设置窗全局跨页搜索结果行派生基于 `GlobalSearchTarget` 的稳定元素标识。
///
/// 四类跳转目标各带固定语义前缀避免跨变体冲突；同一结果集中出现重复目标时，
/// 在固定前缀后附加 `#{dup}`（如 `global-search-hit#1:...`）以防与含 `#1` 的键碰撞。
/// 参数：`hits` - 当前全局搜索命中切片；`index` - 目标命中下标（须小于 `hits.len()`）。
/// 返回：唯一稳定的 `SharedString` 元素标识。
fn global_search_hit_element_id(hits: &[GlobalSearchHit], index: usize) -> SharedString {
    let target = &hits[index].target;
    let dup = hits[..index]
        .iter()
        .filter(|other| other.target == *target)
        .count();
    let prefix = if dup == 0 {
        "global-search-hit".to_string()
    } else {
        format!("global-search-hit#{dup}")
    };
    match target {
        GlobalSearchTarget::Field {
            component_id,
            field_key,
        } => format!("{prefix}:field:{component_id}:{field_key}").into(),
        GlobalSearchTarget::Component(id) => format!("{prefix}:component:{id}").into(),
        GlobalSearchTarget::Category(category) => format!("{prefix}:category:{category:?}").into(),
        GlobalSearchTarget::Plugin(id) => format!("{prefix}:plugin:{id}").into(),
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use hare_core::builtin_plugin::config::appearance_config::AppearanceConfigComponent;
    use hare_core::core::agent::{HELP_AGENT_CONFIG_ID, ManualHit};
    use hare_core::core::config::appearance_settings::{
        APPEARANCE_CONFIG_ID, AppearanceSettings, DEFAULT_THEME,
    };
    use hare_core::core::config::{ConfigManager, SMART_TRIGGER_CONFIG_ID};
    use hare_core::core::model::MODEL_CONFIG_ID;
    use hare_core::sdk::HostApi;
    use hare_plugin_api::mock::helpers::mock_platform_services;
    use hare_plugin_api::mock::{StubModelService, StubParameterResolver, StubStorageService};
    use hare_plugin_api::services::resource::AppResourceService;
    use hare_plugin_api::services::timer::TokioTimerManager;
    use serde_json::json;

    use super::{
        Category, CloseGuardAction, EscapeWindowInputs, FlushTarget, GlobalSearchComponentItem,
        GlobalSearchPluginItem, GlobalSearchStaticPage, GlobalSearchTarget, NavigationGuardKind,
        Page, PostFlushAction, SettingsEscapeContext, SettingsEscapeOutcome, SettingsSubView,
        SubViewGuardState, build_global_search_hits, escape_context_from_guards,
        has_any_active_overlay, persist_theme_mode, read_theme_mode, resolve_close_guard,
        resolve_navigation_guard, resolve_post_flush_action, resolve_settings_escape_action,
        should_handle_unfocused_escape, sync_theme_field_in_buffers,
    };
    use crate::settings::about::AboutPage;
    use crate::settings::debug::DebugPage;
    use crate::settings::plugins::{PluginSettingsState, PluginsPage};

    #[test]
    fn sync_theme_field_preserves_unsaved_edits_and_keeps_clean_state_clean() {
        let mut draft = json!({ "theme": "system", "window_width": 800.0 });
        let mut saved = draft.clone();
        let dirty =
            sync_theme_field_in_buffers(Some("appearance-config"), &mut draft, &mut saved, "dark");
        assert_eq!(dirty, Some(false));
        assert_eq!(draft["theme"], "dark");
        assert_eq!(saved["theme"], "dark");

        draft["window_width"] = json!(900.0);
        let dirty =
            sync_theme_field_in_buffers(Some("appearance-config"), &mut draft, &mut saved, "light");
        assert_eq!(dirty, Some(true));
        assert_eq!(draft["theme"], "light");
        assert_eq!(saved["theme"], "light");
        assert_eq!(draft["window_width"], 900.0);

        let mut other_draft = json!({ "hotkey": "Alt+Space", "transient_preview": "unsaved" });
        let mut other_saved = json!({ "hotkey": "Alt+Space" });
        let dirty = sync_theme_field_in_buffers(
            Some("icon-override-config"),
            &mut other_draft,
            &mut other_saved,
            "dark",
        );
        assert_eq!(dirty, None);
        assert!(other_draft.get("theme").is_none());
    }

    #[test]
    fn typed_theme_mode_read_and_atomic_persist_preserve_other_appearance_fields() {
        let dir = std::env::temp_dir().join("hare-settings-theme-mode-test");
        let _ = std::fs::remove_dir_all(&dir);
        let cm = ConfigManager::new(dir.clone());
        let host_api = Arc::new(
            HostApi::builder("mock_icons".to_string())
                .platform(mock_platform_services())
                .parameter_resolver(Arc::new(StubParameterResolver))
                .timer_manager(Arc::new(TokioTimerManager::new()))
                .storage_service(Arc::new(StubStorageService))
                .app_resource(Arc::new(AppResourceService::new("mock_icons".to_string())))
                .model_service(Arc::new(StubModelService))
                .notify_callback(|_, _| {})
                .hide_window_callback(|| {})
                .show_window_callback(|| {})
                .is_window_visible_callback(|| false)
                .set_window_position_callback(|_, _| {})
                .build()
                .expect("构建测试 HostApi 失败"),
        );

        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async {
            cm.register(Arc::new(AppearanceConfigComponent::new(host_api)))
                .await
                .unwrap();

            // 默认模式与非默认宽度先写入一次
            let initial = AppearanceSettings {
                window_width: 820.0,
                theme: DEFAULT_THEME.to_string(),
                ..Default::default()
            };
            cm.apply_settings(
                APPEARANCE_CONFIG_ID,
                serde_json::to_value(&initial).unwrap(),
            )
            .await
            .unwrap();
            assert_eq!(read_theme_mode(&cm), DEFAULT_THEME);

            persist_theme_mode(&cm, "dark").await.unwrap();
            assert_eq!(read_theme_mode(&cm), "dark");

            let updated: AppearanceSettings =
                serde_json::from_value(cm.get_settings(APPEARANCE_CONFIG_ID).unwrap()).unwrap();
            assert_eq!(updated.theme, "dark");
            assert_eq!(updated.window_width, 820.0);

            // 非法主题模式自动规范化回退 DEFAULT_THEME
            persist_theme_mode(&cm, "neon").await.unwrap();
            assert_eq!(read_theme_mode(&cm), DEFAULT_THEME);
        });
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn escape_decision_respects_layered_priority_and_commit_policy() {
        // 1. 录制中优先级最高 -> ConsumeRecording（压过非模态弹层、IME、重命名、筛选框与脏态）
        assert_eq!(
            resolve_settings_escape_action(SettingsEscapeContext {
                hotkey_recording: true,
                has_dialog_or_sheet: false,
                has_open_color_picker: true,
                in_deferred_overlay: true,
                ime_composing: true,
                renaming_assistant: true,
                filter_focused: true,
                filter_has_text: true,
                page: Page::Component,
                in_plugin_schema_subpage: true,
                dirty: true,
                is_immediate: false,
                has_invalid_color: true,
            }),
            SettingsEscapeOutcome::ConsumeRecording
        );

        // 2. IME 组合态 -> ConsumeIme（即使调色盘/重命名/筛选框打开也不提前关闭）
        assert_eq!(
            resolve_settings_escape_action(SettingsEscapeContext {
                has_open_color_picker: true,
                in_deferred_overlay: true,
                ime_composing: true,
                renaming_assistant: true,
                filter_focused: true,
                filter_has_text: true,
                page: Page::Component,
                dirty: true,
                ..Default::default()
            }),
            SettingsEscapeOutcome::ConsumeIme
        );

        // 2b. 框架浮层保护：Dialog/Sheet 阻塞所有下层操作；焦点游离的 ColorPicker 先收起弹层；
        //     Select/DropdownMenu 等延迟弹层阻塞关窗或底层回退
        assert_eq!(
            resolve_settings_escape_action(SettingsEscapeContext {
                hotkey_recording: true,
                has_dialog_or_sheet: true,
                has_open_color_picker: true,
                in_deferred_overlay: true,
                page: Page::Component,
                dirty: true,
                ..Default::default()
            }),
            SettingsEscapeOutcome::BlockOverlay
        );
        assert_eq!(
            resolve_settings_escape_action(SettingsEscapeContext {
                has_open_color_picker: true,
                in_deferred_overlay: true,
                page: Page::Component,
                dirty: true,
                ..Default::default()
            }),
            SettingsEscapeOutcome::DismissColorPicker
        );
        assert_eq!(
            resolve_settings_escape_action(SettingsEscapeContext {
                has_open_color_picker: false,
                in_deferred_overlay: true,
                page: Page::Component,
                dirty: true,
                ..Default::default()
            }),
            SettingsEscapeOutcome::BlockOverlay
        );

        // 3. AI 行内重命名中 -> CancelAssistantRename
        assert_eq!(
            resolve_settings_escape_action(SettingsEscapeContext {
                renaming_assistant: true,
                filter_focused: true,
                filter_has_text: true,
                page: Page::Assistant,
                ..Default::default()
            }),
            SettingsEscapeOutcome::CancelAssistantRename
        );

        // 4. 筛选框有文本 -> ClearFilter（无论是否聚焦）；聚焦但为空跳过此层
        assert_eq!(
            resolve_settings_escape_action(SettingsEscapeContext {
                filter_focused: true,
                filter_has_text: true,
                page: Page::Component,
                dirty: true,
                ..Default::default()
            }),
            SettingsEscapeOutcome::ClearFilter
        );
        assert_eq!(
            resolve_settings_escape_action(SettingsEscapeContext {
                filter_focused: false,
                filter_has_text: true,
                page: Page::About,
                ..Default::default()
            }),
            SettingsEscapeOutcome::ClearFilter
        );
        assert_eq!(
            resolve_settings_escape_action(SettingsEscapeContext {
                filter_focused: true,
                filter_has_text: false,
                page: Page::About,
                ..Default::default()
            }),
            SettingsEscapeOutcome::CloseNow
        );

        // 5. 插件脚本子页 / 插件 schema 子页
        assert_eq!(
            resolve_settings_escape_action(SettingsEscapeContext {
                page: Page::PluginSettings,
                ..Default::default()
            }),
            SettingsEscapeOutcome::ExitPluginSubpage
        );
        assert_eq!(
            resolve_settings_escape_action(SettingsEscapeContext {
                page: Page::Component,
                in_plugin_schema_subpage: true,
                dirty: false,
                ..Default::default()
            }),
            SettingsEscapeOutcome::ExitPluginSubpage
        );
        assert_eq!(
            resolve_settings_escape_action(SettingsEscapeContext {
                page: Page::Component,
                in_plugin_schema_subpage: true,
                dirty: true,
                is_immediate: true,
                has_invalid_color: false,
                ..Default::default()
            }),
            SettingsEscapeOutcome::ExitPluginSubpage
        );
        assert_eq!(
            resolve_settings_escape_action(SettingsEscapeContext {
                page: Page::Component,
                in_plugin_schema_subpage: true,
                dirty: true,
                is_immediate: false,
                has_invalid_color: false,
                ..Default::default()
            }),
            SettingsEscapeOutcome::ConfirmDiscardBeforeClose
        );
        assert_eq!(
            resolve_settings_escape_action(SettingsEscapeContext {
                page: Page::Component,
                in_plugin_schema_subpage: true,
                dirty: true,
                is_immediate: true,
                has_invalid_color: true,
                ..Default::default()
            }),
            SettingsEscapeOutcome::ConfirmDiscardBeforeClose
        );

        // 7. Page::Component + dirty + immediate（且无非法颜色）-> FlushImmediateAndClose
        assert_eq!(
            resolve_settings_escape_action(SettingsEscapeContext {
                page: Page::Component,
                dirty: true,
                is_immediate: true,
                has_invalid_color: false,
                ..Default::default()
            }),
            SettingsEscapeOutcome::FlushImmediateAndClose
        );

        // 8. Page::Component + dirty + staged，或存在非法颜色（即使为 immediate / dirty=false）-> ConfirmDiscardBeforeClose
        assert_eq!(
            resolve_settings_escape_action(SettingsEscapeContext {
                page: Page::Component,
                dirty: true,
                is_immediate: false,
                has_invalid_color: false,
                ..Default::default()
            }),
            SettingsEscapeOutcome::ConfirmDiscardBeforeClose
        );
        assert_eq!(
            resolve_settings_escape_action(SettingsEscapeContext {
                page: Page::Component,
                dirty: true,
                is_immediate: true,
                has_invalid_color: true,
                ..Default::default()
            }),
            SettingsEscapeOutcome::ConfirmDiscardBeforeClose
        );
        assert_eq!(
            resolve_settings_escape_action(SettingsEscapeContext {
                page: Page::Component,
                dirty: false,
                is_immediate: false,
                has_invalid_color: true,
                ..Default::default()
            }),
            SettingsEscapeOutcome::ConfirmDiscardBeforeClose
        );

        // 9. 其余干净态 -> CloseNow
        for page in [
            Page::Component,
            Page::Models,
            Page::Plugins,
            Page::About,
            Page::Assistant,
            Page::Debug,
        ] {
            assert_eq!(
                resolve_settings_escape_action(SettingsEscapeContext {
                    page,
                    ..Default::default()
                }),
                SettingsEscapeOutcome::CloseNow
            );
        }
    }

    #[test]
    fn unfocused_escape_guard_skips_when_overlay_or_recording_active() {
        assert!(should_handle_unfocused_escape(
            false, false, false, false, "escape", false
        ));
        assert!(should_handle_unfocused_escape(
            false, false, false, false, "Escape", false
        ));
        assert!(!should_handle_unfocused_escape(
            true, false, false, false, "escape", false
        ));
        assert!(!should_handle_unfocused_escape(
            false, true, false, false, "escape", false
        ));
        assert!(!should_handle_unfocused_escape(
            false, false, true, false, "escape", false
        ));
        assert!(!should_handle_unfocused_escape(
            false, false, false, true, "escape", false
        ));
        assert!(!should_handle_unfocused_escape(
            false, false, false, false, "enter", false
        ));
        assert!(!should_handle_unfocused_escape(
            false, false, false, false, "escape", true
        ));
    }

    #[test]
    fn overlay_guard_covers_dialog_sheet_color_picker_and_deferred_popovers() {
        assert!(!has_any_active_overlay(false, false, false));
        assert!(has_any_active_overlay(true, false, false));
        assert!(has_any_active_overlay(false, true, false));
        assert!(has_any_active_overlay(false, false, true));

        // Select / DropdownMenu / ColorPicker / Dialog 任一打开时，无焦点 Esc 都不得越层关窗
        for has_overlay in [
            has_any_active_overlay(true, false, false),
            has_any_active_overlay(false, true, false),
            has_any_active_overlay(false, false, true),
        ] {
            assert!(!should_handle_unfocused_escape(
                false,
                false,
                has_overlay,
                false,
                "escape",
                false
            ));
        }
    }

    #[test]
    fn post_flush_action_waits_for_success_and_stays_open_on_error_or_stale_state() {
        // 即时保存成功且仍处于同一干净组件时，按目标隐藏窗口或退出插件子页
        assert_eq!(
            resolve_post_flush_action(
                true,
                true,
                true,
                true,
                false,
                Some(FlushTarget::CloseWindow)
            ),
            PostFlushAction::HideWindow
        );
        assert_eq!(
            resolve_post_flush_action(
                true,
                true,
                true,
                true,
                true,
                Some(FlushTarget::ExitPluginSubpage)
            ),
            PostFlushAction::ExitPluginSubpage
        );

        // 后端保存失败：必须停留在当前页面/窗口以便展示错误并保留脏草稿
        assert_eq!(
            resolve_post_flush_action(
                false,
                true,
                true,
                false,
                false,
                Some(FlushTarget::CloseWindow)
            ),
            PostFlushAction::StayOpen
        );
        assert_eq!(
            resolve_post_flush_action(
                false,
                true,
                true,
                false,
                true,
                Some(FlushTarget::ExitPluginSubpage)
            ),
            PostFlushAction::StayOpen
        );

        // 保存期间用户切换组件、再次编辑或防抖序号变更：取消自动关闭/退出，防止吞掉新编辑
        assert_eq!(
            resolve_post_flush_action(
                true,
                false,
                true,
                true,
                false,
                Some(FlushTarget::CloseWindow)
            ),
            PostFlushAction::StayOpen
        );
        assert_eq!(
            resolve_post_flush_action(
                true,
                true,
                false,
                true,
                false,
                Some(FlushTarget::CloseWindow)
            ),
            PostFlushAction::StayOpen
        );
        assert_eq!(
            resolve_post_flush_action(
                true,
                true,
                true,
                false,
                false,
                Some(FlushTarget::CloseWindow)
            ),
            PostFlushAction::StayOpen
        );
        assert_eq!(
            resolve_post_flush_action(
                true,
                true,
                true,
                true,
                false,
                Some(FlushTarget::ExitPluginSubpage)
            ),
            PostFlushAction::StayOpen
        );

        // 普通手动保存 / 180ms 自动防抖保存不触发关窗或退出
        assert_eq!(
            resolve_post_flush_action(true, true, true, true, false, None),
            PostFlushAction::StayOpen
        );
    }

    /// 覆盖全部 6 个子域（`form` 组件表单、`form` 搜索管道、`plugins`、`assistant`、`debug`、`about`）在
    /// `SettingsSubView` 守卫契约下的 `Esc` 分层消解、导航阻断与统一关窗保护行为。
    #[test]
    fn settings_shell_escape_guard_matches_all_subview_states() {
        let clean_window = EscapeWindowInputs::default();

        // 1. Subdomain: Schema Form (`Page::Component`)
        let form_clean = SubViewGuardState::default();
        assert_eq!(resolve_navigation_guard(form_clean), None);
        assert_eq!(
            resolve_close_guard(Page::Component, form_clean),
            CloseGuardAction::CloseNow
        );
        assert_eq!(
            resolve_settings_escape_action(escape_context_from_guards(
                Page::Component,
                form_clean,
                false,
                clean_window
            )),
            SettingsEscapeOutcome::CloseNow
        );

        let form_recording = SubViewGuardState {
            hotkey_recording: true,
            dirty: true,
            ..Default::default()
        };
        assert_eq!(
            resolve_settings_escape_action(escape_context_from_guards(
                Page::Component,
                form_recording,
                true,
                EscapeWindowInputs {
                    ime_composing: true,
                    filter_focused: true,
                    filter_has_text: true,
                    ..Default::default()
                }
            )),
            SettingsEscapeOutcome::ConsumeRecording
        );

        let form_staged_dirty = SubViewGuardState {
            dirty: true,
            is_immediate: false,
            ..Default::default()
        };
        assert_eq!(
            resolve_navigation_guard(form_staged_dirty),
            Some(NavigationGuardKind::UnsavedChanges)
        );
        assert_eq!(
            resolve_close_guard(Page::Component, form_staged_dirty),
            CloseGuardAction::ConfirmDiscard
        );
        assert_eq!(
            resolve_settings_escape_action(escape_context_from_guards(
                Page::Component,
                form_staged_dirty,
                false,
                clean_window
            )),
            SettingsEscapeOutcome::ConfirmDiscardBeforeClose
        );

        let form_invalid_color = SubViewGuardState {
            dirty: false,
            is_immediate: true,
            has_invalid_input: true,
            ..Default::default()
        };
        assert_eq!(
            resolve_navigation_guard(form_invalid_color),
            Some(NavigationGuardKind::InvalidInputOnly)
        );
        assert_eq!(
            resolve_close_guard(Page::Component, form_invalid_color),
            CloseGuardAction::ConfirmDiscard
        );
        assert_eq!(
            resolve_settings_escape_action(escape_context_from_guards(
                Page::Component,
                form_invalid_color,
                true,
                clean_window
            )),
            SettingsEscapeOutcome::DismissColorPicker
        );

        // 2. Subdomain: Search Pipeline (`Page::Component` + `Category::Pipeline`)
        let pipeline_immediate_dirty = SubViewGuardState {
            dirty: true,
            is_immediate: true,
            ..Default::default()
        };
        assert_eq!(
            resolve_navigation_guard(pipeline_immediate_dirty),
            Some(NavigationGuardKind::UnsavedChanges)
        );
        assert_eq!(
            resolve_close_guard(Page::Component, pipeline_immediate_dirty),
            CloseGuardAction::FlushAndClose
        );
        assert_eq!(
            resolve_settings_escape_action(escape_context_from_guards(
                Page::Component,
                pipeline_immediate_dirty,
                false,
                clean_window
            )),
            SettingsEscapeOutcome::FlushImmediateAndClose
        );

        // 3. Subdomain: Plugins (`PluginsPage`: 列表 / 日志抽屉 / 脚本设置子页 / 原生 schema 子页)
        let mut plugins_page = PluginsPage::default();
        assert!(!plugins_page.has_pending_edits());
        assert_eq!(
            resolve_close_guard(Page::Plugins, plugins_page.guard_state()),
            CloseGuardAction::CloseNow
        );
        assert_eq!(
            resolve_settings_escape_action(escape_context_from_guards(
                Page::Plugins,
                plugins_page.guard_state(),
                false,
                clean_window
            )),
            SettingsEscapeOutcome::CloseNow
        );

        plugins_page.plugin_logs = Some(("demo-plugin".to_string(), "log line".to_string()));
        assert_eq!(
            resolve_settings_escape_action(escape_context_from_guards(
                Page::Plugins,
                plugins_page.guard_state(),
                false,
                EscapeWindowInputs {
                    has_dialog_or_sheet: true,
                    ..Default::default()
                }
            )),
            SettingsEscapeOutcome::BlockOverlay
        );

        plugins_page.plugin_logs = None;
        plugins_page.plugin_settings = Some(PluginSettingsState {
            plugin_id: "demo-plugin".to_string(),
            name: "Demo".to_string(),
            view: None,
            error: None,
        });
        assert_eq!(
            resolve_close_guard(Page::PluginSettings, plugins_page.guard_state()),
            CloseGuardAction::CloseNow
        );
        assert_eq!(
            resolve_settings_escape_action(escape_context_from_guards(
                Page::PluginSettings,
                plugins_page.guard_state(),
                false,
                clean_window
            )),
            SettingsEscapeOutcome::ExitPluginSubpage
        );

        // 4. Subdomain: Assistant (`Page::Assistant`, 含行内重命名及 IME 保护)
        let assistant_clean = SubViewGuardState::default();
        assert_eq!(
            resolve_close_guard(Page::Assistant, assistant_clean),
            CloseGuardAction::CloseNow
        );
        assert_eq!(
            resolve_settings_escape_action(escape_context_from_guards(
                Page::Assistant,
                assistant_clean,
                false,
                clean_window
            )),
            SettingsEscapeOutcome::CloseNow
        );

        let assistant_renaming = SubViewGuardState {
            inline_editing: true,
            ..Default::default()
        };
        assert_eq!(
            resolve_settings_escape_action(escape_context_from_guards(
                Page::Assistant,
                assistant_renaming,
                false,
                clean_window
            )),
            SettingsEscapeOutcome::CancelAssistantRename
        );
        assert_eq!(
            resolve_settings_escape_action(escape_context_from_guards(
                Page::Assistant,
                assistant_renaming,
                false,
                EscapeWindowInputs {
                    ime_composing: true,
                    ..Default::default()
                }
            )),
            SettingsEscapeOutcome::ConsumeIme
        );

        // 5. Subdomain: Debug (`DebugPage`)
        let debug_page = DebugPage::default();
        assert!(!debug_page.has_pending_edits());
        assert_eq!(resolve_navigation_guard(debug_page.guard_state()), None);
        assert_eq!(
            resolve_close_guard(Page::Debug, debug_page.guard_state()),
            CloseGuardAction::CloseNow
        );
        assert_eq!(
            resolve_settings_escape_action(escape_context_from_guards(
                Page::Debug,
                debug_page.guard_state(),
                false,
                EscapeWindowInputs {
                    filter_focused: true,
                    filter_has_text: true,
                    ..Default::default()
                }
            )),
            SettingsEscapeOutcome::ClearFilter
        );

        // 6. Subdomain: About (`AboutPage`)
        let about_page = AboutPage::default();
        assert!(!about_page.has_pending_edits());
        assert_eq!(
            resolve_close_guard(Page::About, about_page.guard_state()),
            CloseGuardAction::CloseNow
        );
        assert_eq!(
            resolve_settings_escape_action(escape_context_from_guards(
                Page::About,
                about_page.guard_state(),
                false,
                EscapeWindowInputs {
                    has_dialog_or_sheet: true,
                    ..Default::default()
                }
            )),
            SettingsEscapeOutcome::BlockOverlay
        );
        assert_eq!(
            resolve_settings_escape_action(escape_context_from_guards(
                Page::About,
                about_page.guard_state(),
                false,
                clean_window
            )),
            SettingsEscapeOutcome::CloseNow
        );

        // 7. 插件日志与诊断由框架右侧 `Sheet` 承载，打开态（`has_dialog_or_sheet = true`）下
        //    各页面统一裁决为 `BlockOverlay`。
        plugins_page.plugin_settings = None;
        plugins_page.plugin_logs = Some(("demo-plugin".to_string(), "residual log".to_string()));
        let sheet_open_window = EscapeWindowInputs {
            has_dialog_or_sheet: true,
            ..Default::default()
        };
        for (page, guard) in [
            (Page::About, about_page.guard_state()),
            (Page::Debug, debug_page.guard_state()),
            (Page::Assistant, assistant_clean),
            (Page::Component, form_clean),
        ] {
            assert_eq!(
                resolve_settings_escape_action(escape_context_from_guards(
                    page,
                    guard,
                    false,
                    sheet_open_window
                )),
                SettingsEscapeOutcome::BlockOverlay,
                "page {page:?} should block outer escape when plugin logs Sheet is open"
            );
        }
        assert_eq!(
            resolve_settings_escape_action(escape_context_from_guards(
                Page::Component,
                form_recording,
                false,
                clean_window
            )),
            SettingsEscapeOutcome::ConsumeRecording
        );
        assert_eq!(
            resolve_settings_escape_action(escape_context_from_guards(
                Page::Component,
                form_clean,
                true,
                clean_window
            )),
            SettingsEscapeOutcome::DismissColorPicker
        );
    }

    #[test]
    fn resolve_close_guard_flushes_dirty_models_page() {
        let dirty_models = SubViewGuardState {
            dirty: true,
            is_immediate: true,
            ..Default::default()
        };
        assert_eq!(
            resolve_close_guard(Page::Models, dirty_models),
            CloseGuardAction::FlushAndClose
        );
        assert_eq!(
            resolve_close_guard(Page::Models, SubViewGuardState::default()),
            CloseGuardAction::CloseNow
        );
        assert!(super::should_flush_immediate_on_navigation(
            Page::Models,
            dirty_models
        ));
        assert!(super::should_flush_immediate_on_navigation(
            Page::Component,
            dirty_models
        ));
    }

    #[test]
    fn resolve_settings_escape_action_flushes_dirty_models_page_and_blocks_overlays() {
        let clean_window = EscapeWindowInputs::default();
        let dirty_models = SubViewGuardState {
            dirty: true,
            is_immediate: true,
            ..Default::default()
        };

        // 对话框打开时优先阻塞，防止穿透关闭模型页或对话框
        assert_eq!(
            resolve_settings_escape_action(escape_context_from_guards(
                Page::Models,
                dirty_models,
                false,
                EscapeWindowInputs {
                    has_dialog_or_sheet: true,
                    ..Default::default()
                },
            )),
            SettingsEscapeOutcome::BlockOverlay
        );

        // 存在未落盘防抖连接输入时即时冲刷并关窗
        assert_eq!(
            resolve_settings_escape_action(escape_context_from_guards(
                Page::Models,
                dirty_models,
                false,
                clean_window,
            )),
            SettingsEscapeOutcome::FlushImmediateAndClose
        );

        // 干净态直接关窗
        assert_eq!(
            resolve_settings_escape_action(escape_context_from_guards(
                Page::Models,
                SubViewGuardState::default(),
                false,
                clean_window,
            )),
            SettingsEscapeOutcome::CloseNow
        );
    }

    #[test]
    fn theme_mode_save_queue_serializes_rapid_clicks_and_rejects_stale_callbacks() {
        use super::{ThemeModeSaveQueue, ThemeSaveFinishAction};

        let mut queue = ThemeModeSaveQueue::default();
        assert!(!queue.is_busy());

        // 连续快速点击 light -> dark -> system：仅首次派发，后续合并覆写为 system
        let (first_mode, seq1) = queue
            .enqueue("light".to_string())
            .expect("first theme save should dispatch immediately");
        assert_eq!(first_mode, "light");
        assert_eq!(seq1, 1);
        assert!(queue.is_busy());

        assert!(queue.enqueue("dark".to_string()).is_none());
        assert!(queue.enqueue("system".to_string()).is_none());

        // 首次完成报错但存在排队项：携带 prior_error 并立即串行派发合并后的 system (seq=3)
        assert_eq!(
            queue.on_finish(seq1, "light".to_string(), Err("disk busy".to_string())),
            ThemeSaveFinishAction::DispatchNext {
                next_mode: "system".to_string(),
                next_seq: 3,
                prior_error: Some("disk busy".to_string()),
            }
        );
        assert!(queue.is_busy());

        // 过时序号回调被安全忽略且不破坏仍在途的 seq=3
        assert_eq!(
            queue.on_finish(seq1, "light".to_string(), Ok(())),
            ThemeSaveFinishAction::Stale
        );
        assert!(queue.is_busy());

        // 最新在途序号 (seq=3) 正常收敛
        assert_eq!(
            queue.on_finish(3, "system".to_string(), Ok(())),
            ThemeSaveFinishAction::IdleSucceeded {
                mode: "system".to_string(),
            }
        );
        assert!(!queue.is_busy());

        // 失败且无排队项 -> IdleFailed 触发回滚
        let (_, seq4) = queue
            .enqueue("light".to_string())
            .expect("queue idle before error test");
        assert_eq!(
            queue.on_finish(seq4, "light".to_string(), Err("io error".to_string())),
            ThemeSaveFinishAction::IdleFailed {
                error: "io error".to_string(),
            }
        );
        assert!(!queue.is_busy());
    }

    #[test]
    fn self_echo_config_changed_does_not_reload_or_drop_focus() {
        use hare_plugin_api::config::{
            EffectActionBinding, FieldAction, FieldUiMetadata, SchemaNode, SettingDefinition,
            SettingsContribution,
        };

        use super::should_ignore_self_echo_config_event;

        let contrib = SettingsContribution::from_entries(vec![
            SettingDefinition {
                key: "theme".to_string(),
                schema: SchemaNode::string(),
                ui: FieldUiMetadata {
                    pointer: "/theme".into(),
                    label: "Theme".into(),
                    description: String::new(),
                    note: None,
                    group: None,
                    order: 0,
                    visible: true,
                    read_only: false,
                    sensitive: false,
                    visible_when: None,
                    widget: None,
                    action: None,
                    detail_action: None,
                    drop: None,
                },
            },
            SettingDefinition {
                key: "preview_only".to_string(),
                schema: SchemaNode::string(),
                ui: FieldUiMetadata {
                    pointer: "/preview_only".into(),
                    label: "Preview".into(),
                    description: String::new(),
                    note: None,
                    group: None,
                    order: 1,
                    visible: true,
                    read_only: false,
                    sensitive: false,
                    visible_when: None,
                    widget: None,
                    action: Some(FieldAction::Effect(EffectActionBinding {
                        action: "preview".into(),
                        component: None,
                        field_mapping: Vec::new(),
                        transient: true,
                    })),
                    detail_action: None,
                    drop: None,
                },
            },
        ])
        .expect("build contribution");

        let saved = json!({ "theme": "dark" });
        let echo_latest = json!({ "theme": "dark", "preview_only": "temp" });
        let diverged_latest = json!({ "theme": "light", "preview_only": "temp" });

        assert!(should_ignore_self_echo_config_event(
            Some("appearance-config"),
            "appearance-config",
            &saved,
            Some(&echo_latest),
            Some(&contrib),
        ));
        assert!(!should_ignore_self_echo_config_event(
            Some("appearance-config"),
            "appearance-config",
            &saved,
            Some(&diverged_latest),
            Some(&contrib),
        ));
        assert!(!should_ignore_self_echo_config_event(
            Some("general-config"),
            "appearance-config",
            &saved,
            Some(&echo_latest),
            Some(&contrib),
        ));
        assert!(!should_ignore_self_echo_config_event(
            Some("appearance-config"),
            "appearance-config",
            &saved,
            None,
            Some(&contrib),
        ));
        assert!(!should_ignore_self_echo_config_event(
            Some("appearance-config"),
            "appearance-config",
            &saved,
            Some(&echo_latest),
            None,
        ));
    }

    #[test]
    fn should_flush_immediate_on_navigation_covers_immediate_component_page() {
        let immediate_dirty = SubViewGuardState {
            dirty: true,
            is_immediate: true,
            has_invalid_input: false,
            ..Default::default()
        };
        let immediate_invalid = SubViewGuardState {
            dirty: true,
            is_immediate: true,
            has_invalid_input: true,
            ..Default::default()
        };
        let staged_dirty = SubViewGuardState {
            dirty: true,
            is_immediate: false,
            has_invalid_input: false,
            ..Default::default()
        };

        assert!(super::should_flush_immediate_on_navigation(
            Page::Component,
            immediate_dirty
        ));
        assert!(super::should_flush_immediate_on_navigation(
            Page::Models,
            immediate_dirty
        ));
        assert!(!super::should_flush_immediate_on_navigation(
            Page::Component,
            immediate_invalid
        ));
        assert!(!super::should_flush_immediate_on_navigation(
            Page::Component,
            staged_dirty
        ));
        assert!(!super::should_flush_immediate_on_navigation(
            Page::Plugins,
            immediate_dirty
        ));
    }

    #[gpui_kit::test]
    async fn hotkey_config_routes_to_top_level_hotkeys_category(cx: &mut gpui_kit::TestAppContext) {
        use std::path::PathBuf;
        use std::sync::atomic::{AtomicU64, Ordering};

        use gpui_kit::test::TestWindowExt as _;
        use gpui_kit::{AppContext as _, Bounds, Point, WindowBounds, WindowOptions, px, size};
        use hare_core::builtin_plugin::config::general_config::GeneralConfigComponent;
        use hare_core::builtin_plugin::config::hotkey_config::HotkeyConfigComponent;
        use hare_core::builtin_plugin::config::window_behavior_config::WindowBehaviorConfigComponent;
        use hare_core::core::agent::AgentHistoryStore;
        use hare_core::core::config::{
            GENERAL_CONFIG_ID, HOTKEY_CONFIG_ID, WINDOW_BEHAVIOR_CONFIG_ID,
        };
        use hare_core::core::i18n::I18nManager;
        use hare_core::plugin_framework::plugin_manager::PluginManager;
        use hare_core::runtime;
        use hare_core::state::app_state::AppState;
        use hare_plugin_api::host::PluginHandle;

        use super::Category;

        static SEQ: AtomicU64 = AtomicU64::new(1);
        let dir = std::env::temp_dir().join(format!(
            "hare-settings-hotkeys-cat-test-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create temp dir");

        cx.executor().allow_parking();

        let state = Arc::new(AppState::new());
        let platform = mock_platform_services();
        let caps = platform.capabilities.clone();
        let host_api = Arc::new(
            HostApi::builder("mock_icons".to_string())
                .platform(platform)
                .parameter_resolver(Arc::new(StubParameterResolver))
                .timer_manager(Arc::new(TokioTimerManager::new()))
                .storage_service(Arc::new(StubStorageService))
                .app_resource(Arc::new(AppResourceService::new("mock_icons".to_string())))
                .model_service(Arc::new(StubModelService))
                .notify_callback(|_, _| {})
                .hide_window_callback(|| {})
                .show_window_callback(|| {})
                .is_window_visible_callback(|| false)
                .set_window_position_callback(|_, _| {})
                .build()
                .expect("build host api"),
        );
        let core_handle = Arc::new(PluginHandle::new(
            "__test-core__".to_string(),
            Default::default(),
            caps,
            host_api.clone(),
        ));
        state.set_host_api(host_api.clone());
        state.set_core_handle(core_handle);
        let locales_dir =
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../crates/hare-core/locales");
        let i18n = I18nManager::load(locales_dir);
        i18n.set_language("zh-Hans");
        state.set_i18n_manager(i18n);
        state.set_agent_history_store(Arc::new(AgentHistoryStore::in_memory()));

        let cm = Arc::new(ConfigManager::new(dir.clone()));
        runtime::block_on(async {
            cm.register(Arc::new(GeneralConfigComponent::new(host_api.clone())))
                .await
                .expect("register general-config");
            cm.register(Arc::new(WindowBehaviorConfigComponent::new()))
                .await
                .expect("register window-behavior-config");
            cm.register(Arc::new(HotkeyConfigComponent::new(host_api)))
                .await
                .expect("register hotkey-config");
        });
        state.set_plugin_manager(Arc::new(PluginManager::new()));
        state.set_config_manager(cm);

        let (command_tx, _command_rx) = tokio::sync::mpsc::unbounded_channel();
        let host = Arc::new(crate::host::GpuiHost::new(
            command_tx,
            cx.foreground_executor().to_send(),
        ));
        state.set_host(host.clone());

        let state_for_init = state.clone();
        let host_for_init = host.clone();
        cx.update(move |cx| {
            gpui_kit::init(cx);
            crate::settings::register_keybindings(cx);
            crate::theme::apply_global_theme(&state_for_init, &host_for_init, cx);
        });

        let state_for_win = state.clone();
        let host_for_win = host;
        let open_task = cx.update(|cx| {
            let bounds = Bounds {
                origin: Point::default(),
                size: size(px(960.), px(640.)),
            };
            gpui_kit::open_window(
                WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(bounds)),
                    ..Default::default()
                },
                cx,
                move |window, cx| {
                    cx.new(|cx| {
                        super::SettingsShell::new(state_for_win, host_for_win, None, window, cx)
                    })
                },
            )
        });
        let (window, view) = cx
            .foreground_executor()
            .block_test(open_task)
            .expect("open settings window");

        cx.update_window(window, |_, window, cx| {
            let shell = view.read(cx);
            assert_eq!(
                shell.category_for_component(HOTKEY_CONFIG_ID),
                Category::Hotkeys
            );
            assert_eq!(
                shell.category_for_component(GENERAL_CONFIG_ID),
                Category::Core
            );
            assert_eq!(
                shell.category_for_component(WINDOW_BEHAVIOR_CONFIG_ID),
                Category::Core
            );

            let core_ids: Vec<String> = shell
                .category_components(Category::Core)
                .into_iter()
                .map(|c| c.component_id)
                .collect();
            assert!(!core_ids.iter().any(|id| id == HOTKEY_CONFIG_ID));
            assert!(core_ids.iter().any(|id| id == GENERAL_CONFIG_ID));
            assert!(core_ids.iter().any(|id| id == WINDOW_BEHAVIOR_CONFIG_ID));

            let hotkey_ids: Vec<String> = shell
                .category_components(Category::Hotkeys)
                .into_iter()
                .map(|c| c.component_id)
                .collect();
            assert_eq!(hotkey_ids, vec![HOTKEY_CONFIG_ID.to_string()]);

            view.update(cx, |shell, cx| {
                shell.select_category(Category::Hotkeys, window, cx);
            });
            window.render_frame(cx);
            let shell = view.read(cx);
            assert_eq!(shell.category(), Category::Hotkeys);
            assert_eq!(shell.page(), Page::Component);
            assert_eq!(shell.selected_component(), Some(HOTKEY_CONFIG_ID));
        })
        .expect("verify hotkey category routing");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn global_search_merges_manual_hits_static_pages_zero_field_components_and_plugins_and_excludes_dedicated_raw_fields()
     {
        let manual_hits = vec![
            ManualHit {
                component_id: APPEARANCE_CONFIG_ID.to_string(),
                component_name: "外观".to_string(),
                field_key: "theme".to_string(),
                label: "调试配色".to_string(),
                group: "配色".to_string(),
                description: "切换界面主题".to_string(),
                score: 50,
            },
            ManualHit {
                component_id: MODEL_CONFIG_ID.to_string(),
                component_name: "模型".to_string(),
                field_key: "providers".to_string(),
                label: "调试模型字段".to_string(),
                group: String::new(),
                description: "原始模型配置".to_string(),
                score: 100,
            },
            ManualHit {
                component_id: HELP_AGENT_CONFIG_ID.to_string(),
                component_name: "问 AI".to_string(),
                field_key: "chat_model".to_string(),
                label: "调试助手字段".to_string(),
                group: String::new(),
                description: "原始助手配置".to_string(),
                score: 95,
            },
            ManualHit {
                component_id: SMART_TRIGGER_CONFIG_ID.to_string(),
                component_name: "智能触发".to_string(),
                field_key: "enabled".to_string(),
                label: "调试触发字段".to_string(),
                group: String::new(),
                description: "原始触发配置".to_string(),
                score: 90,
            },
        ];
        let static_pages = vec![
            GlobalSearchStaticPage {
                category: Category::Models,
                title: "模型".to_string(),
                description: "管理模型与密钥".to_string(),
            },
            GlobalSearchStaticPage {
                category: Category::Plugins,
                title: "插件".to_string(),
                description: "管理扩展插件".to_string(),
            },
            GlobalSearchStaticPage {
                category: Category::Assistant,
                title: "问 AI".to_string(),
                description: "提问助手".to_string(),
            },
            GlobalSearchStaticPage {
                category: Category::About,
                title: "关于".to_string(),
                description: "版本与日志".to_string(),
            },
            GlobalSearchStaticPage {
                category: Category::Debug,
                title: "调试".to_string(),
                description: "检查检索管道诊断".to_string(),
            },
        ];
        let zero_field_components = vec![GlobalSearchComponentItem {
            component_id: "path-executor".to_string(),
            name: "路径执行器".to_string(),
            description: "用于调试的管道执行器".to_string(),
            breadcrumb: "搜索管道 › 执行器".to_string(),
        }];
        let plugins = vec![GlobalSearchPluginItem {
            plugin_id: "demo-translate".to_string(),
            name: "翻译".to_string(),
            description: "快捷调试翻译工具".to_string(),
        }];

        let hits_without_debug = build_global_search_hits(
            "调试",
            manual_hits.clone(),
            &static_pages,
            &zero_field_components,
            &plugins,
            false,
            "插件",
            |_cid, cname, group| {
                if group.is_empty() {
                    format!("外观 › {cname}")
                } else {
                    format!("外观 › {cname} › {group}")
                }
            },
        );
        assert!(hits_without_debug.iter().any(|hit| matches!(
            &hit.target,
            GlobalSearchTarget::Field { component_id, field_key }
                if component_id == APPEARANCE_CONFIG_ID && field_key == "theme"
        )));
        assert!(!hits_without_debug.iter().any(|hit| matches!(
            &hit.target,
            GlobalSearchTarget::Field { component_id, .. }
                if component_id == MODEL_CONFIG_ID
                    || component_id == HELP_AGENT_CONFIG_ID
                    || component_id == SMART_TRIGGER_CONFIG_ID
        )));
        assert!(
            !hits_without_debug
                .iter()
                .any(|hit| matches!(&hit.target, GlobalSearchTarget::Category(Category::Debug)))
        );
        assert!(hits_without_debug.iter().any(|hit| matches!(
            &hit.target,
            GlobalSearchTarget::Component(cid) if cid == "path-executor"
        )));
        assert!(hits_without_debug.iter().any(|hit| matches!(
            &hit.target,
            GlobalSearchTarget::Plugin(pid) if pid == "demo-translate"
        )));

        let hits_with_debug = build_global_search_hits(
            "调试",
            manual_hits,
            &static_pages,
            &zero_field_components,
            &plugins,
            true,
            "插件",
            |_cid, cname, group| format!("{cname} › {group}"),
        );
        assert!(
            hits_with_debug
                .iter()
                .any(|hit| matches!(&hit.target, GlobalSearchTarget::Category(Category::Debug)))
        );

        let hits_by_plugin_id = build_global_search_hits(
            "demo-trans",
            Vec::new(),
            &static_pages,
            &zero_field_components,
            &plugins,
            false,
            "插件",
            |_cid, cname, _| cname.to_string(),
        );
        assert_eq!(hits_by_plugin_id.len(), 1);
        assert_eq!(
            hits_by_plugin_id[0].target,
            GlobalSearchTarget::Plugin("demo-translate".to_string())
        );

        let static_models = build_global_search_hits(
            "密钥",
            Vec::new(),
            &static_pages,
            &zero_field_components,
            &plugins,
            false,
            "插件",
            |_cid, cname, _| cname.to_string(),
        );
        assert_eq!(static_models.len(), 1);
        assert_eq!(
            static_models[0].target,
            GlobalSearchTarget::Category(Category::Models)
        );
    }

    #[gpui_kit::test]
    async fn global_search_pending_ignores_arrows_resets_selection_and_recomputes_on_enter(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        use std::path::PathBuf;
        use std::sync::atomic::{AtomicU64, Ordering};

        use gpui_kit::{AppContext as _, Bounds, Point, WindowBounds, WindowOptions, px, size};
        use hare_core::builtin_plugin::config::general_config::GeneralConfigComponent;
        use hare_core::builtin_plugin::config::hotkey_config::HotkeyConfigComponent;
        use hare_core::builtin_plugin::config::window_behavior_config::WindowBehaviorConfigComponent;
        use hare_core::core::agent::AgentHistoryStore;
        use hare_core::core::config::ConfigManager;
        use hare_core::core::i18n::I18nManager;
        use hare_core::plugin_framework::plugin_manager::PluginManager;
        use hare_core::runtime;
        use hare_core::state::app_state::AppState;
        use hare_plugin_api::host::PluginHandle;

        static SEQ: AtomicU64 = AtomicU64::new(1);
        let dir = std::env::temp_dir().join(format!(
            "hare-settings-search-pending-test-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create temp config dir");

        cx.executor().allow_parking();

        let state = Arc::new(AppState::new());
        let platform = mock_platform_services();
        let caps = platform.capabilities.clone();
        let host_api = Arc::new(
            HostApi::builder("mock_icons".to_string())
                .platform(platform)
                .parameter_resolver(Arc::new(StubParameterResolver))
                .timer_manager(Arc::new(TokioTimerManager::new()))
                .storage_service(Arc::new(StubStorageService))
                .app_resource(Arc::new(AppResourceService::new("mock_icons".to_string())))
                .model_service(Arc::new(StubModelService))
                .notify_callback(|_, _| {})
                .hide_window_callback(|| {})
                .show_window_callback(|| {})
                .is_window_visible_callback(|| false)
                .set_window_position_callback(|_, _| {})
                .build()
                .expect("build host api"),
        );
        let core_handle = Arc::new(PluginHandle::new(
            "__test-core__".to_string(),
            Default::default(),
            caps,
            host_api.clone(),
        ));
        state.set_host_api(host_api.clone());
        state.set_core_handle(core_handle);
        let locales_dir =
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../crates/hare-core/locales");
        let i18n = I18nManager::load(locales_dir);
        i18n.set_language("zh-Hans");
        state.set_i18n_manager(i18n);
        state.set_agent_history_store(Arc::new(AgentHistoryStore::in_memory()));

        let cm = Arc::new(ConfigManager::new(dir.clone()));
        runtime::block_on(async {
            cm.register(Arc::new(GeneralConfigComponent::new(host_api.clone())))
                .await
                .expect("register general-config");
            cm.register(Arc::new(WindowBehaviorConfigComponent::new()))
                .await
                .expect("register window-behavior-config");
            cm.register(Arc::new(HotkeyConfigComponent::new(host_api)))
                .await
                .expect("register hotkey-config");
        });
        let pm = Arc::new(PluginManager::new());
        pm.init_host_manager(&dir, std::collections::HashSet::new());
        state.set_plugin_manager(pm);
        state.set_config_manager(cm);

        let (command_tx, _command_rx) = tokio::sync::mpsc::unbounded_channel();
        let host = Arc::new(crate::host::GpuiHost::new(
            command_tx,
            cx.foreground_executor().to_send(),
        ));
        state.set_host(host.clone());

        let state_for_init = state.clone();
        let host_for_init = host.clone();
        cx.update(move |cx| {
            gpui_kit::init(cx);
            crate::settings::register_keybindings(cx);
            crate::theme::apply_global_theme(&state_for_init, &host_for_init, cx);
        });

        let state_for_win = state.clone();
        let host_for_win = host;
        let open_task = cx.update(|cx| {
            let bounds = Bounds {
                origin: Point::default(),
                size: size(px(960.), px(640.)),
            };
            gpui_kit::open_window(
                WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(bounds)),
                    ..Default::default()
                },
                cx,
                move |window, cx| {
                    cx.new(|cx| {
                        super::SettingsShell::new(state_for_win, host_for_win, None, window, cx)
                    })
                },
            )
        });
        let (window, view) = cx
            .foreground_executor()
            .block_test(open_task)
            .expect("open settings window");

        cx.update_window(window, |_, window, cx| {
            let stale_hits = vec![
                super::GlobalSearchHit {
                    title: "旧结果 0".to_string(),
                    description: String::new(),
                    breadcrumb: "关于".to_string(),
                    target: GlobalSearchTarget::Category(Category::About),
                    score: 90,
                },
                super::GlobalSearchHit {
                    title: "旧结果 1".to_string(),
                    description: String::new(),
                    breadcrumb: "插件".to_string(),
                    target: GlobalSearchTarget::Category(Category::Plugins),
                    score: 80,
                },
            ];

            // 1. 防抖等待期间忽略方向键；新查询重算时重置选中下标为 0。
            view.update(cx, |shell, cx| {
                shell.filter_query = "管理".to_string();
                shell.global_search_pending = true;
                shell.global_search_hits = stale_hits.clone();
                shell.global_search_selected = 1;
                assert!(shell.handle_global_search_nav_key("up", true, window, cx));
                assert_eq!(shell.global_search_selected, 1);
                assert!(shell.handle_global_search_nav_key("down", true, window, cx));
                assert_eq!(shell.global_search_selected, 1);
                shell.recompute_global_search_hits(false);
                assert!(!shell.global_search_pending);
                assert!(shell.global_search_hits.len() >= 2);
                assert_eq!(shell.global_search_selected, 0);
            });

            // 2. 被动刷新同查询时保留选中下标（若结果数量允许）。
            view.update(cx, |shell, _cx| {
                shell.filter_query = "管理".to_string();
                shell.global_search_hits = stale_hits.clone();
                shell.global_search_selected = 1;
                shell.recompute_global_search_hits(true);
                assert!(shell.global_search_hits.len() >= 2);
                assert_eq!(shell.global_search_selected, 1);
            });

            // 3. 防抖等待期间按回车先同步重算新查询并跳转，而不是误跳旧结果。
            view.update(cx, |shell, cx| {
                shell.filter_query = "模型".to_string();
                shell.global_search_pending = true;
                shell.global_search_hits = stale_hits;
                shell.global_search_selected = 1;
                assert!(shell.handle_global_search_nav_key("enter", true, window, cx));
                assert!(!shell.global_search_pending);
                assert_eq!(shell.category(), Category::Models);
                assert!(shell.filter_query.is_empty());
            });
        })
        .expect("verify global search pending race handling");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[gpui_kit::test]
    async fn ask_ai_from_global_search_preserves_query_after_discard_confirmation(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        use std::path::PathBuf;
        use std::sync::atomic::{AtomicU64, Ordering};

        use gpui_kit::component::WindowExt as _;
        use gpui_kit::{AppContext as _, Bounds, Point, WindowBounds, WindowOptions, px, size};
        use hare_core::builtin_plugin::config::general_config::GeneralConfigComponent;
        use hare_core::core::agent::AgentHistoryStore;
        use hare_core::core::config::ConfigManager;
        use hare_core::core::i18n::I18nManager;
        use hare_core::plugin_framework::plugin_manager::PluginManager;
        use hare_core::runtime;
        use hare_core::state::app_state::AppState;
        use hare_plugin_api::host::PluginHandle;

        static SEQ: AtomicU64 = AtomicU64::new(1);
        let dir = std::env::temp_dir().join(format!(
            "hare-settings-ask-ai-handoff-test-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create temp config dir");

        cx.executor().allow_parking();

        let state = Arc::new(AppState::new());
        let platform = mock_platform_services();
        let caps = platform.capabilities.clone();
        let host_api = Arc::new(
            HostApi::builder("mock_icons".to_string())
                .platform(platform)
                .parameter_resolver(Arc::new(StubParameterResolver))
                .timer_manager(Arc::new(TokioTimerManager::new()))
                .storage_service(Arc::new(StubStorageService))
                .app_resource(Arc::new(AppResourceService::new("mock_icons".to_string())))
                .model_service(Arc::new(StubModelService))
                .notify_callback(|_, _| {})
                .hide_window_callback(|| {})
                .show_window_callback(|| {})
                .is_window_visible_callback(|| false)
                .set_window_position_callback(|_, _| {})
                .build()
                .expect("build host api"),
        );
        let core_handle = Arc::new(PluginHandle::new(
            "__test-core__".to_string(),
            Default::default(),
            caps,
            host_api.clone(),
        ));
        state.set_host_api(host_api.clone());
        state.set_core_handle(core_handle);
        let locales_dir =
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../crates/hare-core/locales");
        let i18n = I18nManager::load(locales_dir);
        i18n.set_language("zh-Hans");
        state.set_i18n_manager(i18n);
        state.set_agent_history_store(Arc::new(AgentHistoryStore::in_memory()));

        let cm = Arc::new(ConfigManager::new(dir.clone()));
        runtime::block_on(async {
            cm.register(Arc::new(GeneralConfigComponent::new(host_api)))
                .await
                .expect("register general-config");
        });
        let pm = Arc::new(PluginManager::new());
        pm.init_host_manager(&dir, std::collections::HashSet::new());
        state.set_plugin_manager(pm);
        state.set_config_manager(cm);

        let (command_tx, _command_rx) = tokio::sync::mpsc::unbounded_channel();
        let host = Arc::new(crate::host::GpuiHost::new(
            command_tx,
            cx.foreground_executor().to_send(),
        ));
        state.set_host(host.clone());

        let state_for_init = state.clone();
        let host_for_init = host.clone();
        cx.update(move |cx| {
            gpui_kit::init(cx);
            crate::settings::register_keybindings(cx);
            crate::theme::apply_global_theme(&state_for_init, &host_for_init, cx);
        });

        let state_for_win = state.clone();
        let host_for_win = host;
        let open_task = cx.update(|cx| {
            let bounds = Bounds {
                origin: Point::default(),
                size: size(px(960.), px(640.)),
            };
            gpui_kit::open_window(
                WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(bounds)),
                    ..Default::default()
                },
                cx,
                move |window, cx| {
                    cx.new(|cx| {
                        super::SettingsShell::new(state_for_win, host_for_win, None, window, cx)
                    })
                },
            )
        });
        let (window, view) = cx
            .foreground_executor()
            .block_test(open_task)
            .expect("open settings window");

        cx.update_window(window, |_, window, cx| {
            // 模拟手动保存/非法输入页面被未保存更改确认框拦截。
            view.update(cx, |shell, cx| {
                shell.page = Page::Component;
                shell.category = Category::Core;
                shell.form.dirty = true;
                shell.form.schema = None;
                shell.filter_query = "找不到这个设置".to_string();
                shell.ask_ai_from_global_search(window, cx);
                assert!(window.has_active_dialog(cx));
                assert_eq!(shell.category(), Category::Core);
                assert_eq!(shell.filter_query, "找不到这个设置");
            });

            // 模拟用户在确认弹窗点击「放弃并跳转」，执行 PendingNavigation::AskAi。
            view.update(cx, |shell, cx| {
                shell.form.dirty = false;
                shell.execute_pending_navigation(
                    super::PendingNavigation::AskAi("找不到这个设置".to_string()),
                    window,
                    cx,
                );
                assert_eq!(shell.category(), Category::Assistant);
                assert!(shell.filter_query.is_empty());
                assert!(shell.assistant.ui.input_has_text);
                assert_eq!(shell.assistant.input.read(cx).value(), "找不到这个设置");
            });
        })
        .expect("verify ask AI handoff across discard confirmation");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[gpui_kit::test]
    async fn reveal_component_field_syncs_appearance_preview_dark_mode(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        use std::path::PathBuf;
        use std::sync::atomic::{AtomicU64, Ordering};

        use gpui_kit::{AppContext as _, Bounds, Point, WindowBounds, WindowOptions, px, size};
        use hare_core::builtin_plugin::config::appearance_config::AppearanceConfigComponent;
        use hare_core::core::agent::AgentHistoryStore;
        use hare_core::core::config::APPEARANCE_CONFIG_ID;
        use hare_core::core::i18n::I18nManager;
        use hare_core::plugin_framework::plugin_manager::PluginManager;
        use hare_core::runtime;
        use hare_core::state::app_state::AppState;
        use hare_plugin_api::host::PluginHandle;

        static SEQ: AtomicU64 = AtomicU64::new(1);
        let dir = std::env::temp_dir().join(format!(
            "hare-appearance-preview-reveal-test-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create temp dir");

        cx.executor().allow_parking();

        let state = Arc::new(AppState::new());
        let platform = mock_platform_services();
        let caps = platform.capabilities.clone();
        let host_api = Arc::new(
            HostApi::builder("mock_icons".to_string())
                .platform(platform)
                .parameter_resolver(Arc::new(StubParameterResolver))
                .timer_manager(Arc::new(TokioTimerManager::new()))
                .storage_service(Arc::new(StubStorageService))
                .app_resource(Arc::new(AppResourceService::new("mock_icons".to_string())))
                .model_service(Arc::new(StubModelService))
                .notify_callback(|_, _| {})
                .hide_window_callback(|| {})
                .show_window_callback(|| {})
                .is_window_visible_callback(|| false)
                .set_window_position_callback(|_, _| {})
                .build()
                .expect("build host api"),
        );
        let core_handle = Arc::new(PluginHandle::new(
            "__test-core__".to_string(),
            Default::default(),
            caps,
            host_api.clone(),
        ));
        state.set_host_api(host_api.clone());
        state.set_core_handle(core_handle);
        let locales_dir =
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../crates/hare-core/locales");
        let i18n = I18nManager::load(locales_dir);
        i18n.set_language("zh-Hans");
        state.set_i18n_manager(i18n);
        state.set_agent_history_store(Arc::new(AgentHistoryStore::in_memory()));

        let cm = Arc::new(ConfigManager::new(dir.clone()));
        runtime::block_on(async {
            cm.register(Arc::new(AppearanceConfigComponent::new(host_api)))
                .await
                .expect("register appearance-config");
        });
        state.set_plugin_manager(Arc::new(PluginManager::new()));
        state.set_config_manager(cm);

        let (command_tx, _command_rx) = tokio::sync::mpsc::unbounded_channel();
        let host = Arc::new(crate::host::GpuiHost::new(
            command_tx,
            cx.foreground_executor().to_send(),
        ));
        state.set_host(host.clone());

        let state_for_init = state.clone();
        let host_for_init = host.clone();
        cx.update(move |cx| {
            gpui_kit::init(cx);
            crate::settings::register_keybindings(cx);
            crate::theme::apply_global_theme(&state_for_init, &host_for_init, cx);
        });

        let state_for_win = state.clone();
        let host_for_win = host;
        let open_task = cx.update(|cx| {
            let bounds = Bounds {
                origin: Point::default(),
                size: size(px(960.), px(680.)),
            };
            gpui_kit::open_window(
                WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(bounds)),
                    ..Default::default()
                },
                cx,
                move |window, cx| {
                    cx.new(|cx| {
                        super::SettingsShell::new(state_for_win, host_for_win, None, window, cx)
                    })
                },
            )
        });
        let (window, view) = cx
            .foreground_executor()
            .block_test(open_task)
            .expect("open settings window");

        cx.update_window(window, |_, window, cx| {
            view.update(cx, |shell, cx| {
                shell.reveal_component_field(
                    APPEARANCE_CONFIG_ID,
                    Some("dark_bg_primary".to_string()),
                    window,
                    cx,
                );
                assert!(shell.form.appearance_preview_dark);
                assert_eq!(
                    shell.form.revealed_field.as_deref(),
                    Some("dark_bg_primary")
                );

                // 同组件跳转非配色字段保持当前预览模式不变。
                shell.reveal_component_field(
                    APPEARANCE_CONFIG_ID,
                    Some("window_width".to_string()),
                    window,
                    cx,
                );
                assert!(shell.form.appearance_preview_dark);

                // 跳转浅色配色字段切回浅色预览。
                shell.reveal_component_field(
                    APPEARANCE_CONFIG_ID,
                    Some("bg_primary".to_string()),
                    window,
                    cx,
                );
                assert!(!shell.form.appearance_preview_dark);
                assert!(!shell.form.appearance_advanced_expanded);

                // 跳转到底部细粒度尺寸/字体字段时应自动展开折叠区。
                shell.reveal_component_field(
                    APPEARANCE_CONFIG_ID,
                    Some("search_bar_height".to_string()),
                    window,
                    cx,
                );
                assert!(shell.form.appearance_advanced_expanded);
                assert_eq!(
                    shell.form.revealed_field.as_deref(),
                    Some("search_bar_height")
                );
            });
        })
        .expect("verify appearance preview mode sync on reveal_component_field");

        // 校验首屏 eager load 之后，80ms 启动延迟定时器不会重复触发 load_component 重建输入实体。
        let initial_input_id = cx
            .update_window(window, |_, _, cx| {
                view.read(cx)
                    .form
                    .inputs
                    .get("bg_primary")
                    .expect("bg_primary input loaded")
                    .entity_id()
            })
            .expect("capture input entity id");
        cx.background_executor
            .advance_clock(std::time::Duration::from_millis(120));
        cx.executor().run_until_parked();
        cx.update_window(window, |_, _, cx| {
            let shell = view.read(cx);
            assert_eq!(
                shell
                    .form
                    .inputs
                    .get("bg_primary")
                    .expect("bg_primary input still present")
                    .entity_id(),
                initial_input_id,
                "80ms 延迟启动定时器不得在 schema 已加载后重复重建输入实体"
            );
            assert_eq!(
                shell.form.revealed_field.as_deref(),
                Some("search_bar_height")
            );
            assert!(shell.form.appearance_advanced_expanded);
        })
        .expect("verify deferred timer skips duplicate load_component");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[gpui_kit::test]
    async fn switching_theme_field_to_system_uses_real_system_theme(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        use std::path::PathBuf;
        use std::sync::atomic::{AtomicU64, Ordering};

        use gpui_kit::component::{Theme, ThemeMode};
        use gpui_kit::{AppContext as _, Bounds, Point, WindowBounds, WindowOptions, px, size};
        use hare_core::builtin_plugin::config::appearance_config::AppearanceConfigComponent;
        use hare_core::core::agent::AgentHistoryStore;
        use hare_core::core::config::APPEARANCE_CONFIG_ID;
        use hare_core::core::i18n::I18nManager;
        use hare_core::plugin_framework::plugin_manager::PluginManager;
        use hare_core::runtime;
        use hare_core::sdk::HostApiError;
        use hare_core::state::app_state::AppState;
        use hare_plugin_api::host::PluginHandle;
        use hare_plugin_api::services::theme::{Theme as ApiTheme, ThemeProvider};

        /// 固定返回指定系统主题的测试桩。
        struct FixedThemeProvider {
            /// 预设系统主题。
            theme: ApiTheme,
        }

        impl ThemeProvider for FixedThemeProvider {
            fn current_system_theme(&self) -> Result<ApiTheme, HostApiError> {
                Ok(self.theme)
            }
        }

        static SEQ: AtomicU64 = AtomicU64::new(1);
        for (system_theme, forced_mode, expected_forced_dark, expected_system_dark) in [
            (ApiTheme::Light, "dark", true, false),
            (ApiTheme::Dark, "light", false, true),
        ] {
            let dir = std::env::temp_dir().join(format!(
                "hare-appearance-theme-system-test-{}-{}",
                std::process::id(),
                SEQ.fetch_add(1, Ordering::Relaxed)
            ));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).expect("create temp dir");

            cx.executor().allow_parking();

            let state = Arc::new(AppState::new());
            let mut platform = mock_platform_services();
            platform.theme_provider = Arc::new(FixedThemeProvider {
                theme: system_theme,
            });
            let caps = platform.capabilities.clone();
            let host_api = Arc::new(
                HostApi::builder("mock_icons".to_string())
                    .platform(platform)
                    .parameter_resolver(Arc::new(StubParameterResolver))
                    .timer_manager(Arc::new(TokioTimerManager::new()))
                    .storage_service(Arc::new(StubStorageService))
                    .app_resource(Arc::new(AppResourceService::new("mock_icons".to_string())))
                    .model_service(Arc::new(StubModelService))
                    .notify_callback(|_, _| {})
                    .hide_window_callback(|| {})
                    .show_window_callback(|| {})
                    .is_window_visible_callback(|| false)
                    .set_window_position_callback(|_, _| {})
                    .build()
                    .expect("build host api"),
            );
            let core_handle = Arc::new(PluginHandle::new(
                "__test-core__".to_string(),
                Default::default(),
                caps,
                host_api.clone(),
            ));
            state.set_host_api(host_api.clone());
            state.set_core_handle(core_handle);
            let locales_dir =
                PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../crates/hare-core/locales");
            let i18n = I18nManager::load(locales_dir);
            i18n.set_language("zh-Hans");
            state.set_i18n_manager(i18n);
            state.set_agent_history_store(Arc::new(AgentHistoryStore::in_memory()));

            let cm = Arc::new(ConfigManager::new(dir.clone()));
            runtime::block_on(async {
                cm.register(Arc::new(AppearanceConfigComponent::new(host_api)))
                    .await
                    .expect("register appearance-config");
            });
            state.set_plugin_manager(Arc::new(PluginManager::new()));
            state.set_config_manager(cm);

            let (command_tx, _command_rx) = tokio::sync::mpsc::unbounded_channel();
            let host = Arc::new(crate::host::GpuiHost::new(
                command_tx,
                cx.foreground_executor().to_send(),
            ));
            state.set_host(host.clone());

            let state_for_init = state.clone();
            let host_for_init = host.clone();
            cx.update(move |cx| {
                gpui_kit::init(cx);
                crate::settings::register_keybindings(cx);
                crate::theme::apply_global_theme(&state_for_init, &host_for_init, cx);
            });

            let state_for_win = state.clone();
            let host_for_win = host;
            let open_task = cx.update(|cx| {
                let bounds = Bounds {
                    origin: Point::default(),
                    size: size(px(960.), px(680.)),
                };
                gpui_kit::open_window(
                    WindowOptions {
                        window_bounds: Some(WindowBounds::Windowed(bounds)),
                        ..Default::default()
                    },
                    cx,
                    move |window, cx| {
                        cx.new(|cx| {
                            super::SettingsShell::new(state_for_win, host_for_win, None, window, cx)
                        })
                    },
                )
            });
            let (window, view) = cx
                .foreground_executor()
                .block_test(open_task)
                .expect("open settings window");

            cx.update_window(window, |_, window, cx| {
                // 先强制将全局主题设为与真实系统主题相反的一侧，模拟切换前残留的旧主题态。
                Theme::change(
                    if expected_forced_dark {
                        ThemeMode::Dark
                    } else {
                        ThemeMode::Light
                    },
                    None,
                    cx,
                );
                view.update(cx, |shell, cx| {
                    shell.reveal_component_field(APPEARANCE_CONFIG_ID, None, window, cx);
                    shell.load_component(window, cx);
                    shell.set_value(
                        &[super::super::schema::Segment::Key("theme".to_string())],
                        serde_json::Value::String(forced_mode.to_string()),
                        window,
                        cx,
                    );
                    assert_eq!(shell.form.appearance_preview_dark, expected_forced_dark);

                    // 切回 "system" 时必须立即读取真实系统主题，而非停留在刚才强制的主题模式。
                    shell.set_value(
                        &[super::super::schema::Segment::Key("theme".to_string())],
                        serde_json::Value::String("system".to_string()),
                        window,
                        cx,
                    );
                    assert_eq!(shell.form.appearance_preview_dark, expected_system_dark);
                });
            })
            .expect("verify theme=system resolves real system theme");

            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    #[gpui_kit::test]
    async fn global_search_zero_settings_plugin_routes_to_filtered_plugins_page(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        use std::cell::RefCell;
        use std::path::PathBuf;
        use std::rc::Rc;
        use std::sync::atomic::{AtomicU64, Ordering};

        use gpui_kit::component::{Root, WindowExt as _};
        use gpui_kit::test::TestWindowExt as _;
        use gpui_kit::{AppContext as _, Bounds, Point, WindowBounds, WindowOptions, px, size};
        use hare_core::builtin_plugin::config::general_config::GeneralConfigComponent;
        use hare_core::builtin_plugin::triggerable::calculator_plugin::{
            CALCULATOR_PLUGIN_ID, CalculatorPlugin,
        };
        use hare_core::core::agent::AgentHistoryStore;
        use hare_core::core::i18n::I18nManager;
        use hare_core::plugin_framework::plugin_manager::PluginManager;
        use hare_core::runtime;
        use hare_core::state::app_state::AppState;
        use hare_plugin_api::host::PluginHandle;
        use hare_plugin_api::plugin::{PluginKind, PluginMetadata, PluginMode};

        use super::super::plugins::PluginKindFilter;
        use super::{GlobalSearchHit, GlobalSearchTarget};

        static SEQ: AtomicU64 = AtomicU64::new(1);
        let dir = std::env::temp_dir().join(format!(
            "hare-global-search-plugin-zero-settings-test-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create temp dir");
        cx.executor().allow_parking();

        let state = Arc::new(AppState::new());
        let platform = mock_platform_services();
        let caps = platform.capabilities.clone();
        let host_api = Arc::new(
            HostApi::builder("mock_icons".to_string())
                .platform(platform)
                .parameter_resolver(Arc::new(StubParameterResolver))
                .timer_manager(Arc::new(TokioTimerManager::new()))
                .storage_service(Arc::new(StubStorageService))
                .app_resource(Arc::new(AppResourceService::new("mock_icons".to_string())))
                .model_service(Arc::new(StubModelService))
                .notify_callback(|_, _| {})
                .hide_window_callback(|| {})
                .show_window_callback(|| {})
                .is_window_visible_callback(|| false)
                .set_window_position_callback(|_, _| {})
                .build()
                .expect("build host api"),
        );
        state.set_core_handle(Arc::new(PluginHandle::new(
            "__test-core__".to_string(),
            Default::default(),
            caps,
            host_api.clone(),
        )));
        state.set_host_api(host_api.clone());
        let locales_dir =
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../crates/hare-core/locales");
        let i18n = I18nManager::load(locales_dir);
        i18n.set_language("zh-Hans");
        state.set_i18n_manager(i18n);
        state.set_agent_history_store(Arc::new(AgentHistoryStore::in_memory()));

        let calc = Arc::new(CalculatorPlugin::new());
        let cm = Arc::new(ConfigManager::new(dir.clone()));
        runtime::block_on(async {
            cm.register(Arc::new(GeneralConfigComponent::new(host_api)))
                .await
                .expect("register general-config");
            cm.register(calc.clone())
                .await
                .expect("register calculator");
        });
        state.get_session_dispatcher().plugin_registry().register(
            calc,
            Arc::new(PluginMetadata {
                id: CALCULATOR_PLUGIN_ID.to_string(),
                name: "plugins.calculator.name".to_string(),
                version: String::new(),
                description: "plugins.calculator.description".to_string(),
                author: String::new(),
                trigger_keywords: vec!["=".to_string()],
                trigger_description: None,
                supported_os: vec!["windows".to_string(), "linux".to_string()],
                priority: 100,
                kind: PluginKind::Builtin,
                hotkey: None,
                icon: None,
                mode: PluginMode::Inline,
                match_rules: Vec::new(),
            }),
        );
        let pm = Arc::new(PluginManager::new());
        pm.init_host_manager(&dir, std::collections::HashSet::new());
        state.set_plugin_manager(pm);
        state.set_config_manager(cm);

        let (command_tx, _command_rx) = tokio::sync::mpsc::unbounded_channel();
        let host = Arc::new(crate::host::GpuiHost::new(
            command_tx,
            cx.foreground_executor().to_send(),
        ));
        state.set_host(host.clone());

        let state_init = state.clone();
        let host_init = host.clone();
        cx.update(move |cx| {
            gpui_kit::init(cx);
            cx.set_reduce_motion(true);
            crate::settings::register_keybindings(cx);
            crate::theme::apply_global_theme(&state_init, &host_init, cx);
        });

        let shell_slot: Rc<RefCell<Option<gpui_kit::Entity<super::SettingsShell>>>> =
            Rc::new(RefCell::new(None));
        let shell_capture = shell_slot.clone();
        let open_task = cx.update(|cx| {
            gpui_kit::open_window(
                WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(Bounds {
                        origin: Point::default(),
                        size: size(px(960.), px(680.)),
                    })),
                    ..Default::default()
                },
                cx,
                move |window, cx| {
                    let shell = cx.new(|cx| {
                        super::SettingsShell::new(state.clone(), host.clone(), None, window, cx)
                    });
                    *shell_capture.borrow_mut() = Some(shell.clone());
                    cx.new(|cx| Root::new(shell, window, cx))
                },
            )
        });
        let (window, _root) = cx
            .foreground_executor()
            .block_test(open_task)
            .expect("open settings window");
        let view = shell_slot.borrow().clone().expect("captured shell view");

        cx.update_window(window, |_, window, cx| {
            // (a) 干净状态下从未访问过插件页缓存，仍应直接路由到插件管理页并预填显示名、切至 All。
            let expected_name = view.update(cx, |shell, cx| {
                let expected = shell.tr("plugins.calculator.name");
                shell.plugins.kind_filter = PluginKindFilter::ThirdParty;
                shell.filter_query = "计算".to_string();
                shell.jump_to_global_search_hit(
                    GlobalSearchHit {
                        title: expected.clone(),
                        description: String::new(),
                        breadcrumb: String::new(),
                        target: GlobalSearchTarget::Plugin(CALCULATOR_PLUGIN_ID.to_string()),
                        score: 0,
                    },
                    window,
                    cx,
                );
                assert_eq!(shell.category(), Category::Plugins);
                assert_eq!(shell.page(), Page::Plugins);
                assert_eq!(shell.plugins.kind_filter, PluginKindFilter::All);
                assert_eq!(shell.plugins.filter_query, expected);
                assert_eq!(
                    shell
                        .plugins
                        .filter_input
                        .as_ref()
                        .expect("plugin filter input")
                        .read(cx)
                        .value()
                        .as_ref(),
                    expected.as_str()
                );
                assert!(shell.filter_query.is_empty());
                expected
            });
            window.render_frame(cx);
            assert!(
                window
                    .try_find(format!("plugin-more-{CALCULATOR_PLUGIN_ID}"))
                    .is_none(),
                "built-in plugin row must not render third-party more button"
            );

            // (b) 离开脏态手动保存页时应先弹出丢弃确认框，不清空全局搜索上下文。
            view.update(cx, |shell, cx| {
                shell.page = Page::Component;
                shell.category = Category::Core;
                shell.form.dirty = true;
                shell.form.schema = None;
                shell.filter_query = "计算".to_string();
                shell.jump_to_global_search_hit(
                    GlobalSearchHit {
                        title: expected_name,
                        description: String::new(),
                        breadcrumb: String::new(),
                        target: GlobalSearchTarget::Plugin(CALCULATOR_PLUGIN_ID.to_string()),
                        score: 0,
                    },
                    window,
                    cx,
                );
                assert!(window.has_active_dialog(cx));
                assert_eq!(shell.category(), Category::Core);
                assert_eq!(shell.filter_query, "计算");
            });
        })
        .expect("verify zero-settings plugin global search routing");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[gpui_kit::test]
    async fn focus_settings_search_ignores_active_sheet_and_color_picker_overlay(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        use std::cell::RefCell;
        use std::path::PathBuf;
        use std::rc::Rc;
        use std::sync::atomic::{AtomicU64, Ordering};

        use gpui_kit::component::color_picker::ColorPickerState;
        use gpui_kit::component::{Root, WindowExt as _};
        use gpui_kit::{
            AppContext as _, Bounds, Focusable as _, Point, WindowBounds, WindowOptions, px, size,
        };
        use hare_core::core::agent::AgentHistoryStore;
        use hare_core::core::i18n::I18nManager;
        use hare_core::plugin_framework::plugin_manager::PluginManager;
        use hare_core::state::app_state::AppState;
        use hare_plugin_api::host::PluginHandle;

        use super::FocusSettingsSearch;

        static SEQ: AtomicU64 = AtomicU64::new(1);
        let dir = std::env::temp_dir().join(format!(
            "hare-focus-search-overlay-test-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create temp dir");
        cx.executor().allow_parking();

        let state = Arc::new(AppState::new());
        let platform = mock_platform_services();
        let caps = platform.capabilities.clone();
        let host_api = Arc::new(
            HostApi::builder("mock_icons".to_string())
                .platform(platform)
                .parameter_resolver(Arc::new(StubParameterResolver))
                .timer_manager(Arc::new(TokioTimerManager::new()))
                .storage_service(Arc::new(StubStorageService))
                .app_resource(Arc::new(AppResourceService::new("mock_icons".to_string())))
                .model_service(Arc::new(StubModelService))
                .notify_callback(|_, _| {})
                .hide_window_callback(|| {})
                .show_window_callback(|| {})
                .is_window_visible_callback(|| false)
                .set_window_position_callback(|_, _| {})
                .build()
                .expect("build host api"),
        );
        state.set_core_handle(Arc::new(PluginHandle::new(
            "__test-core__".to_string(),
            Default::default(),
            caps,
            host_api.clone(),
        )));
        state.set_host_api(host_api);
        let locales_dir =
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../crates/hare-core/locales");
        let i18n = I18nManager::load(locales_dir);
        i18n.set_language("zh-Hans");
        state.set_i18n_manager(i18n);
        state.set_agent_history_store(Arc::new(AgentHistoryStore::in_memory()));
        state.set_plugin_manager(Arc::new(PluginManager::new()));
        state.set_config_manager(Arc::new(ConfigManager::new(dir.clone())));

        let (command_tx, _command_rx) = tokio::sync::mpsc::unbounded_channel();
        let host = Arc::new(crate::host::GpuiHost::new(
            command_tx,
            cx.foreground_executor().to_send(),
        ));
        state.set_host(host.clone());

        let state_init = state.clone();
        let host_init = host.clone();
        cx.update(move |cx| {
            gpui_kit::init(cx);
            cx.set_reduce_motion(true);
            crate::settings::register_keybindings(cx);
            crate::theme::apply_global_theme(&state_init, &host_init, cx);
        });

        let shell_slot: Rc<RefCell<Option<gpui_kit::Entity<super::SettingsShell>>>> =
            Rc::new(RefCell::new(None));
        let shell_capture = shell_slot.clone();
        let open_task = cx.update(|cx| {
            gpui_kit::open_window(
                WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(Bounds {
                        origin: Point::default(),
                        size: size(px(960.), px(680.)),
                    })),
                    ..Default::default()
                },
                cx,
                move |window, cx| {
                    let shell = cx.new(|cx| {
                        super::SettingsShell::new(state.clone(), host.clone(), None, window, cx)
                    });
                    *shell_capture.borrow_mut() = Some(shell.clone());
                    cx.new(|cx| Root::new(shell, window, cx))
                },
            )
        });
        let (window, _root) = cx
            .foreground_executor()
            .block_test(open_task)
            .expect("open settings window");
        let view = shell_slot.borrow().clone().expect("captured shell view");

        cx.update_window(window, |_, window, cx| {
            view.update(cx, |shell, cx| {
                // 无浮层时正常聚焦全局搜索框。
                shell.handle_focus_settings_search(&FocusSettingsSearch, window, cx);
                assert!(shell.filter_input.focus_handle(cx).is_focused(window));

                // 展开非模态 ColorPicker 弹层时不得抢走焦点。
                shell.focus_handle.focus(window, cx);
                let picker = cx.new(|cx| ColorPickerState::new(window, cx));
                picker.update(cx, |state, cx| state.set_open(true, cx));
                shell
                    .form
                    .color_pickers
                    .insert("accent".to_string(), picker.clone());
                shell.handle_focus_settings_search(&FocusSettingsSearch, window, cx);
                assert!(!shell.filter_input.focus_handle(cx).is_focused(window));
                picker.update(cx, |state, cx| state.set_open(false, cx));
                shell.form.color_pickers.clear();

                // 打开侧边 Sheet 时不得抢走焦点。
                shell.focus_handle.focus(window, cx);
                window.open_sheet(cx, |sheet, _, _| sheet.title("Test Sheet"));
                assert!(window.has_active_sheet(cx));
                shell.handle_focus_settings_search(&FocusSettingsSearch, window, cx);
                assert!(!shell.filter_input.focus_handle(cx).is_focused(window));
            });
        })
        .expect("verify focus settings search respects active overlays");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[gpui_kit::test]
    async fn sync_language_placeholders_refreshes_plugins_filter_input(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        use std::cell::RefCell;
        use std::path::PathBuf;
        use std::rc::Rc;
        use std::sync::atomic::{AtomicU64, Ordering};

        use gpui_kit::component::Root;
        use gpui_kit::test::TestWindowExt as _;
        use gpui_kit::{AppContext as _, Bounds, Point, WindowBounds, WindowOptions, px, size};
        use hare_core::builtin_plugin::triggerable::calculator_plugin::{
            CALCULATOR_PLUGIN_ID, CalculatorPlugin,
        };
        use hare_core::core::agent::AgentHistoryStore;
        use hare_core::core::i18n::I18nManager;
        use hare_core::plugin_framework::plugin_manager::PluginManager;
        use hare_core::state::app_state::AppState;
        use hare_plugin_api::host::PluginHandle;
        use hare_plugin_api::plugin::{PluginKind, PluginMetadata, PluginMode};

        static SEQ: AtomicU64 = AtomicU64::new(1);
        let dir = std::env::temp_dir().join(format!(
            "hare-sync-lang-plugins-placeholder-test-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create temp dir");
        cx.executor().allow_parking();

        let state = Arc::new(AppState::new());
        let platform = mock_platform_services();
        let caps = platform.capabilities.clone();
        let host_api = Arc::new(
            HostApi::builder("mock_icons".to_string())
                .platform(platform)
                .parameter_resolver(Arc::new(StubParameterResolver))
                .timer_manager(Arc::new(TokioTimerManager::new()))
                .storage_service(Arc::new(StubStorageService))
                .app_resource(Arc::new(AppResourceService::new("mock_icons".to_string())))
                .model_service(Arc::new(StubModelService))
                .notify_callback(|_, _| {})
                .hide_window_callback(|| {})
                .show_window_callback(|| {})
                .is_window_visible_callback(|| false)
                .set_window_position_callback(|_, _| {})
                .build()
                .expect("build host api"),
        );
        state.set_core_handle(Arc::new(PluginHandle::new(
            "__test-core__".to_string(),
            Default::default(),
            caps,
            host_api.clone(),
        )));
        state.set_host_api(host_api);
        let locales_dir =
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../crates/hare-core/locales");
        let i18n = I18nManager::load(locales_dir);
        i18n.set_language("zh-Hans");
        state.set_i18n_manager(i18n.clone());
        state.set_agent_history_store(Arc::new(AgentHistoryStore::in_memory()));

        // 注册一个插件以确保插件页渲染筛选输入框（空插件列表会跳过筛选条）。
        state.get_session_dispatcher().plugin_registry().register(
            Arc::new(CalculatorPlugin::new()),
            Arc::new(PluginMetadata {
                id: CALCULATOR_PLUGIN_ID.to_string(),
                name: "plugins.calculator.name".to_string(),
                version: String::new(),
                description: "plugins.calculator.description".to_string(),
                author: String::new(),
                trigger_keywords: vec!["=".to_string()],
                trigger_description: None,
                supported_os: vec!["windows".to_string(), "linux".to_string()],
                priority: 100,
                kind: PluginKind::Builtin,
                hotkey: None,
                icon: None,
                mode: PluginMode::Inline,
                match_rules: Vec::new(),
            }),
        );
        let pm = Arc::new(PluginManager::new());
        pm.init_host_manager(&dir, std::collections::HashSet::new());
        state.set_plugin_manager(pm);
        state.set_config_manager(Arc::new(ConfigManager::new(dir.clone())));

        let (command_tx, _command_rx) = tokio::sync::mpsc::unbounded_channel();
        let host = Arc::new(crate::host::GpuiHost::new(
            command_tx,
            cx.foreground_executor().to_send(),
        ));
        state.set_host(host.clone());

        let state_init = state.clone();
        let host_init = host.clone();
        cx.update(move |cx| {
            gpui_kit::init(cx);
            cx.set_reduce_motion(true);
            crate::settings::register_keybindings(cx);
            crate::theme::apply_global_theme(&state_init, &host_init, cx);
        });

        let shell_slot: Rc<RefCell<Option<gpui_kit::Entity<super::SettingsShell>>>> =
            Rc::new(RefCell::new(None));
        let shell_capture = shell_slot.clone();
        let open_task = cx.update(|cx| {
            gpui_kit::open_window(
                WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(Bounds {
                        origin: Point::default(),
                        size: size(px(960.), px(680.)),
                    })),
                    ..Default::default()
                },
                cx,
                move |window, cx| {
                    let shell = cx.new(|cx| {
                        super::SettingsShell::new(state.clone(), host.clone(), None, window, cx)
                    });
                    *shell_capture.borrow_mut() = Some(shell.clone());
                    cx.new(|cx| Root::new(shell, window, cx))
                },
            )
        });
        let (window, _root) = cx
            .foreground_executor()
            .block_test(open_task)
            .expect("open settings window");
        let view = shell_slot.borrow().clone().expect("captured shell view");

        cx.update_window(window, |_, window, cx| {
            let zh_ph = view.read(cx).tr("settings.pluginsPage.searchPlaceholder");
            view.update(cx, |shell, cx| {
                shell.select_category(Category::Plugins, window, cx);
            });
            window.render_frame(cx);
            assert_eq!(
                window.find("plugin-filter-input").placeholder(),
                Some(zh_ph.as_str())
            );

            i18n.set_language("en");
            let en_ph = view.read(cx).tr("settings.pluginsPage.searchPlaceholder");
            assert_ne!(zh_ph, en_ph);
            view.update(cx, |shell, cx| {
                shell.sync_language_placeholders(window, cx);
            });
            window.render_frame(cx);
            assert_eq!(
                window.find("plugin-filter-input").placeholder(),
                Some(en_ph.as_str())
            );
        })
        .expect("verify sync_language_placeholders refreshes plugins filter input");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn global_search_hit_element_id_uses_target_domain_and_disambiguates_duplicates() {
        use std::collections::HashSet;

        use gpui_kit::SharedString;

        use super::{GlobalSearchHit, GlobalSearchTarget, global_search_hit_element_id};

        let make_hit = |target: GlobalSearchTarget| GlobalSearchHit {
            title: "Hit".to_string(),
            description: String::new(),
            breadcrumb: String::new(),
            target,
            score: 100,
        };

        // 覆盖 4 类变体并验证同名字符串在不同变体下前缀严格隔离。
        let hits = vec![
            make_hit(GlobalSearchTarget::Field {
                component_id: "foo".to_string(),
                field_key: String::new(),
            }),
            make_hit(GlobalSearchTarget::Field {
                component_id: "appearance-config".to_string(),
                field_key: "theme".to_string(),
            }),
            make_hit(GlobalSearchTarget::Component("foo".to_string())),
            make_hit(GlobalSearchTarget::Category(Category::Appearance)),
            make_hit(GlobalSearchTarget::Plugin("foo".to_string())),
        ];
        let ids: Vec<SharedString> = (0..hits.len())
            .map(|idx| global_search_hit_element_id(&hits, idx))
            .collect();
        assert_eq!(
            ids,
            vec![
                SharedString::from("global-search-hit:field:foo:"),
                SharedString::from("global-search-hit:field:appearance-config:theme"),
                SharedString::from("global-search-hit:component:foo"),
                SharedString::from("global-search-hit:category:Appearance"),
                SharedString::from("global-search-hit:plugin:foo"),
            ]
        );
        assert_eq!(ids.iter().cloned().collect::<HashSet<_>>().len(), 5);

        // 头插新命中后既有条目的 ID 保持稳定不变。
        let mut prepended = vec![make_hit(GlobalSearchTarget::Category(Category::About))];
        prepended.extend(hits.clone());
        assert_eq!(global_search_hit_element_id(&prepended, 2), ids[1]);

        // 重复目标通过前缀序号消歧，且不与含 `#1` 的合法键冲突。
        let dup_hits = vec![
            make_hit(GlobalSearchTarget::Plugin("bar".to_string())),
            make_hit(GlobalSearchTarget::Plugin("bar".to_string())),
            make_hit(GlobalSearchTarget::Plugin("bar#1".to_string())),
        ];
        let dup_ids: Vec<SharedString> = (0..dup_hits.len())
            .map(|idx| global_search_hit_element_id(&dup_hits, idx))
            .collect();
        assert_eq!(
            dup_ids,
            vec![
                SharedString::from("global-search-hit:plugin:bar"),
                SharedString::from("global-search-hit#1:plugin:bar"),
                SharedString::from("global-search-hit:plugin:bar#1"),
            ]
        );
        assert_eq!(dup_ids.iter().cloned().collect::<HashSet<_>>().len(), 3);
    }

    #[gpui_kit::test]
    async fn external_settings_navigation_routes_assistant_enabled_plugin_and_disabled_plugin_reveal(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        use std::cell::RefCell;
        use std::rc::Rc;

        use gpui_kit::component::{Root, WindowExt as _};
        use gpui_kit::test::TestWindowExt as _;
        use gpui_kit::{
            AppContext as _, Bounds, Focusable as _, Point, WindowBounds, WindowOptions, px, size,
        };
        use hare_core::builtin_plugin::triggerable::cmd_run_plugin::{
            CMD_RUN_PLUGIN_ID, CmdRunPlugin,
        };
        use hare_core::core::agent::AgentHistoryStore;
        use hare_core::core::config::ConfigManager;
        use hare_core::core::host::{Host as _, SettingsNavigationTarget};
        use hare_core::core::i18n::I18nManager;
        use hare_core::plugin_framework::plugin_manager::PluginManager;
        use hare_core::sdk::HostApi;
        use hare_core::state::app_state::AppState;
        use hare_plugin_api::config::Configurable;
        use hare_plugin_api::mock::helpers::mock_platform_services;
        use hare_plugin_api::mock::{
            StubModelService, StubParameterResolver, StubStorageService, StubThemeProvider,
        };
        use hare_plugin_api::services::resource::AppResourceService;
        use hare_plugin_api::services::timer::TokioTimerManager;
        use hare_plugin_api::{PluginKind, PluginMetadata, PluginMode};

        use super::super::plugins::PluginKindFilter;

        let dir = std::env::temp_dir().join(format!(
            "hare-external-nav-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();

        let state = Arc::new(AppState::new());
        let mut platform = mock_platform_services();
        platform.theme_provider = Arc::new(StubThemeProvider);
        let host_api = Arc::new(
            HostApi::builder("mock_icons".to_string())
                .platform(platform)
                .parameter_resolver(Arc::new(StubParameterResolver))
                .timer_manager(Arc::new(TokioTimerManager::new()))
                .storage_service(Arc::new(StubStorageService))
                .app_resource(Arc::new(AppResourceService::new("mock_icons".to_string())))
                .model_service(Arc::new(StubModelService))
                .notify_callback(|_, _| {})
                .hide_window_callback(|| {})
                .show_window_callback(|| {})
                .is_window_visible_callback(|| false)
                .set_window_position_callback(|_, _| {})
                .build()
                .expect("build host api"),
        );
        let core_handle = host_api.register("core", Default::default());
        state.set_host_api(host_api);
        state.set_core_handle(core_handle);
        state.set_agent_history_store(Arc::new(AgentHistoryStore::in_memory()));
        let locales = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../crates/hare-core/locales");
        let i18n = I18nManager::load(locales);
        i18n.set_language("zh-Hans");
        state.set_i18n_manager(i18n);

        let cm = Arc::new(ConfigManager::new(dir.join("config")));
        let cmd_run = Arc::new(CmdRunPlugin::new());
        let configurable: Arc<dyn Configurable> = cmd_run.clone();
        hare_core::runtime::block_on(async {
            cm.register(configurable).await.unwrap();
        });
        state.get_session_dispatcher().plugin_registry().register(
            cmd_run,
            Arc::new(PluginMetadata {
                id: CMD_RUN_PLUGIN_ID.to_string(),
                name: "plugins.cmd-run.name".to_string(),
                version: "1.0.0".to_string(),
                description: "plugins.cmd-run.description".to_string(),
                author: "Hare".to_string(),
                trigger_keywords: vec![">".to_string()],
                trigger_description: None,
                supported_os: vec!["windows".to_string(), "linux".to_string()],
                priority: 30,
                kind: PluginKind::Builtin,
                hotkey: None,
                icon: None,
                mode: PluginMode::Inline,
                match_rules: Vec::new(),
            }),
        );
        let pm = Arc::new(PluginManager::new());
        pm.init_host_manager(&dir, std::collections::HashSet::new());
        state.set_plugin_manager(pm);
        state.set_config_manager(cm.clone());

        let (command_tx, _command_rx) = tokio::sync::mpsc::unbounded_channel();
        let host = Arc::new(crate::host::GpuiHost::new(
            command_tx,
            cx.foreground_executor().to_send(),
        ));
        state.set_host(host.clone());

        // 冷启动预设外部跳转目标为 Assistant。
        host.show_settings_target(SettingsNavigationTarget::Assistant);

        let state_init = state.clone();
        let host_init = host.clone();
        cx.update(move |cx| {
            gpui_kit::init(cx);
            cx.set_reduce_motion(true);
            crate::settings::register_keybindings(cx);
            crate::theme::apply_global_theme(&state_init, &host_init, cx);
        });

        let shell_slot: Rc<RefCell<Option<gpui_kit::Entity<super::SettingsShell>>>> =
            Rc::new(RefCell::new(None));
        let shell_capture = shell_slot.clone();
        let open_task = cx.update(|cx| {
            gpui_kit::open_window(
                WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(Bounds {
                        origin: Point::default(),
                        size: size(px(960.), px(680.)),
                    })),
                    ..Default::default()
                },
                cx,
                move |window, cx| {
                    let shell = cx.new(|cx| {
                        super::SettingsShell::new(state.clone(), host.clone(), None, window, cx)
                    });
                    *shell_capture.borrow_mut() = Some(shell.clone());
                    cx.new(|cx| Root::new(shell, window, cx))
                },
            )
        });
        let (window, _root) = cx
            .foreground_executor()
            .block_test(open_task)
            .expect("open settings window");
        let view = shell_slot.borrow().clone().expect("captured shell view");

        cx.update_window(window, |_, window, cx| {
            // 1. 冷启动 Assistant 目标：落在问 AI 页并聚焦提问输入框。
            view.read_with(cx, |shell, cx| {
                assert_eq!(shell.category(), Category::Assistant);
                assert_eq!(shell.page(), Page::Assistant);
                assert!(
                    shell
                        .assistant
                        .input
                        .read(cx)
                        .focus_handle(cx)
                        .is_focused(window),
                    "冷启动进入问 AI 页后应聚焦提问输入框"
                );
            });

            // 2. 启用态可配置插件：直达插件原生 schema 配置页。
            view.update(cx, |shell, cx| {
                shell.navigate_to_external_target(
                    SettingsNavigationTarget::PluginSettings(CMD_RUN_PLUGIN_ID.to_string()),
                    window,
                    cx,
                );
                assert_eq!(shell.category(), Category::Plugins);
                assert_eq!(shell.page(), Page::Component);
                assert_eq!(
                    shell
                        .form
                        .plugin_component_scope
                        .as_ref()
                        .map(|s| s.plugin_id.as_str()),
                    Some(CMD_RUN_PLUGIN_ID)
                );
            });

            // 3. 禁用态插件（即使插件页先前被筛选为第三方+旧查询词）：跳插件管理页、清筛选并高亮滚动定位。
            cm.set_enabled(CMD_RUN_PLUGIN_ID, false).unwrap();
            view.update(cx, |shell, cx| {
                shell.plugins.kind_filter = PluginKindFilter::ThirdParty;
                shell.plugins.filter_query = "unrelated".to_string();
                if let Some(input) = shell.plugins.filter_input.clone() {
                    input.update(cx, |s, cx| s.set_value("unrelated", window, cx));
                }
                shell.navigate_to_external_target(
                    SettingsNavigationTarget::PluginSettings(CMD_RUN_PLUGIN_ID.to_string()),
                    window,
                    cx,
                );
                assert_eq!(shell.category(), Category::Plugins);
                assert_eq!(shell.page(), Page::Plugins);
                assert_eq!(shell.plugins.kind_filter, PluginKindFilter::All);
                assert!(shell.plugins.filter_query.is_empty());
                assert_eq!(
                    shell.plugins.revealed_plugin_id.as_deref(),
                    Some(CMD_RUN_PLUGIN_ID)
                );
                assert!(shell.plugins.pending_reveal_scroll);
            });
            window.render_frame(cx);
            view.read_with(cx, |shell, _| {
                assert!(
                    !shell.plugins.pending_reveal_scroll,
                    "渲染帧后 pending_reveal_scroll 应已执行滚入视口并复位"
                );
            });

            // 4. 侧栏全局搜索打开时收到外部导航（问 AI / 禁用插件定位 / 关于），必须自动清掉全局搜索遮罩。
            view.update(cx, |shell, cx| {
                shell.filter_query = "外观".to_string();
                shell
                    .filter_input
                    .update(cx, |input, cx| input.set_value("外观", window, cx));
                shell.navigate_to_external_target(SettingsNavigationTarget::Assistant, window, cx);
                assert_eq!(shell.category(), Category::Assistant);
                assert_eq!(shell.page(), Page::Assistant);
                assert!(
                    shell.filter_query.is_empty(),
                    "外部导航到问 AI 后必须清空设置窗全局搜索，避免搜索结果遮罩挡住目标页"
                );

                shell.filter_query = "主题".to_string();
                shell
                    .filter_input
                    .update(cx, |input, cx| input.set_value("主题", window, cx));
                shell.navigate_to_external_target(
                    SettingsNavigationTarget::PluginSettings(CMD_RUN_PLUGIN_ID.to_string()),
                    window,
                    cx,
                );
                assert_eq!(shell.category(), Category::Plugins);
                assert_eq!(shell.page(), Page::Plugins);
                assert!(
                    shell.filter_query.is_empty(),
                    "外部导航到禁用插件高亮定位后必须清空设置窗全局搜索"
                );
            });

            // 5. 脏态手动保存页收到外部跳转（包括已卸载插件）时，应弹出未保存确认对话框且不得提前推送找不到插件的 toast。
            let notes_before_dirty = window.notifications(cx).len();
            view.update(cx, |shell, cx| {
                shell.page = Page::Component;
                shell.category = Category::Core;
                shell.form.dirty = true;
                shell.form.schema = None;
                shell.navigate_to_external_target(
                    SettingsNavigationTarget::PluginSettings("com.ext.uninstalled".to_string()),
                    window,
                    cx,
                );
                assert!(window.has_active_dialog(cx));
                assert_eq!(shell.category(), Category::Core);
            });
            assert_eq!(
                window.notifications(cx).len(),
                notes_before_dirty,
                "未保存确认弹窗拦截导航时不得提前推送缺失插件通知"
            );

            // 6. 干净态跳转到已卸载/不存在插件时，切换至插件管理页并推送专属 pluginNotFound 通知（区别于 noSettings）。
            window.close_dialog(cx);
            let notes_before_missing = window.notifications(cx).len();
            view.update(cx, |shell, cx| {
                shell.form.dirty = false;
                shell.filter_query = "旧搜索".to_string();
                let not_found_text = shell.tr("settings.thirdPartyPlugins.pluginNotFound");
                let no_settings_text = shell.tr("settings.thirdPartyPlugins.noSettings");
                assert_ne!(
                    not_found_text, "settings.thirdPartyPlugins.pluginNotFound",
                    "pluginNotFound 翻译键必须在语言包中存在"
                );
                assert_ne!(
                    not_found_text, no_settings_text,
                    "缺失插件提示文案应与无配置项提示区分"
                );
                shell.navigate_to_external_target(
                    SettingsNavigationTarget::PluginSettings("com.ext.uninstalled".to_string()),
                    window,
                    cx,
                );
                assert_eq!(shell.category(), Category::Plugins);
                assert_eq!(shell.page(), Page::Plugins);
                assert!(shell.filter_query.is_empty());
            });
            assert_eq!(
                window.notifications(cx).len(),
                notes_before_missing + 1,
                "跳转到不存在的插件后应推送一条提示通知"
            );
        })
        .expect("verify external settings navigation");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[gpui_kit::test]
    async fn cold_start_plugin_settings_external_navigation_does_not_panic_before_root_mounts(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        use gpui_kit::component::WindowExt as _;
        use gpui_kit::{AppContext as _, Bounds, Point, WindowBounds, WindowOptions, px, size};
        use hare_core::builtin_plugin::triggerable::cmd_run_plugin::{
            CMD_RUN_PLUGIN_ID, CmdRunPlugin,
        };
        use hare_core::core::agent::AgentHistoryStore;
        use hare_core::core::config::ConfigManager;
        use hare_core::core::host::{Host as _, SettingsNavigationTarget};
        use hare_core::core::i18n::I18nManager;
        use hare_core::plugin_framework::plugin_manager::PluginManager;
        use hare_core::sdk::HostApi;
        use hare_core::state::app_state::AppState;
        use hare_plugin_api::config::Configurable;
        use hare_plugin_api::mock::helpers::mock_platform_services;
        use hare_plugin_api::mock::{
            StubModelService, StubParameterResolver, StubStorageService, StubThemeProvider,
        };
        use hare_plugin_api::services::resource::AppResourceService;
        use hare_plugin_api::services::timer::TokioTimerManager;
        use hare_plugin_api::{PluginKind, PluginMetadata, PluginMode};

        let dir = std::env::temp_dir().join(format!(
            "hare-cold-start-plugin-nav-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();

        let state = Arc::new(AppState::new());
        let mut platform = mock_platform_services();
        platform.theme_provider = Arc::new(StubThemeProvider);
        let host_api = Arc::new(
            HostApi::builder("mock_icons".to_string())
                .platform(platform)
                .parameter_resolver(Arc::new(StubParameterResolver))
                .timer_manager(Arc::new(TokioTimerManager::new()))
                .storage_service(Arc::new(StubStorageService))
                .app_resource(Arc::new(AppResourceService::new("mock_icons".to_string())))
                .model_service(Arc::new(StubModelService))
                .notify_callback(|_, _| {})
                .hide_window_callback(|| {})
                .show_window_callback(|| {})
                .is_window_visible_callback(|| false)
                .set_window_position_callback(|_, _| {})
                .build()
                .expect("build test HostApi"),
        );
        let core_handle = host_api.register("core", Default::default());
        state.set_host_api(host_api);
        state.set_core_handle(core_handle);
        state.set_agent_history_store(Arc::new(AgentHistoryStore::in_memory()));
        let locales = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../crates/hare-core/locales");
        let i18n = I18nManager::load(locales);
        i18n.set_language("zh-Hans");
        state.set_i18n_manager(i18n);

        let cm = Arc::new(ConfigManager::new(dir.join("config")));
        let cmd_run = Arc::new(CmdRunPlugin::new());
        let configurable: Arc<dyn Configurable> = cmd_run.clone();
        hare_core::runtime::block_on(async {
            cm.register(configurable).await.unwrap();
        });
        state.get_session_dispatcher().plugin_registry().register(
            cmd_run,
            Arc::new(PluginMetadata {
                id: CMD_RUN_PLUGIN_ID.to_string(),
                name: "plugins.cmd-run.name".to_string(),
                version: "1.0.0".to_string(),
                description: "plugins.cmd-run.description".to_string(),
                author: "Hare".to_string(),
                trigger_keywords: vec![">".to_string()],
                trigger_description: None,
                supported_os: vec!["windows".to_string(), "linux".to_string()],
                priority: 30,
                kind: PluginKind::Builtin,
                hotkey: None,
                icon: None,
                mode: PluginMode::Inline,
                match_rules: Vec::new(),
            }),
        );
        let pm = Arc::new(PluginManager::new());
        pm.init_host_manager(&dir, std::collections::HashSet::new());
        state.set_plugin_manager(pm);
        state.set_config_manager(cm.clone());

        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let host = Arc::new(crate::host::GpuiHost::new(
            tx,
            cx.foreground_executor().to_send(),
        ));
        state.set_host(host.clone());
        let state_init = state.clone();
        let host_init = host.clone();
        cx.update(move |cx| {
            gpui_kit::init(cx);
            cx.set_reduce_motion(true);
            crate::settings::register_keybindings(cx);
            crate::theme::apply_global_theme(&state_init, &host_init, cx);
        });

        let open_with_target = |cx: &mut gpui_kit::TestAppContext,
                                target: SettingsNavigationTarget| {
            host.show_settings_target(target);
            let state_c = state.clone();
            let host_c = host.clone();
            let open_task = cx.update(|cx| {
                // 与生产入口 app/src/main.rs:531 完全一致：直接返回 SettingsShell，由 gpui_kit::open_window 包装 base::Root。
                gpui_kit::open_window(
                    WindowOptions {
                        window_bounds: Some(WindowBounds::Windowed(Bounds {
                            origin: Point::default(),
                            size: size(px(960.), px(680.)),
                        })),
                        ..Default::default()
                    },
                    cx,
                    move |window, cx| {
                        cx.new(|cx| super::SettingsShell::new(state_c, host_c, None, window, cx))
                    },
                )
            });
            cx.foreground_executor()
                .block_test(open_task)
                .expect("cold-start open settings window with PluginSettings must not panic")
        };

        // 1. 冷启动直达启用态可配置插件：不得在 Root 挂载前读 WindowState 触发 panic，
        //    同时插件管理列表已预加载，避免返回插件管理页后展示空列表。
        let (win_enabled, view_enabled) = open_with_target(
            cx,
            SettingsNavigationTarget::PluginSettings(CMD_RUN_PLUGIN_ID.to_string()),
        );
        cx.update_window(win_enabled, |_, window, cx| {
            view_enabled.read_with(cx, |shell, _| {
                assert_eq!(shell.category(), Category::Plugins);
                assert_eq!(shell.page(), Page::Component);
                assert!(
                    !shell.plugins().is_empty(),
                    "冷启动直达插件配置时应同步预加载插件列表"
                );
                assert_eq!(
                    shell
                        .form
                        .plugin_component_scope
                        .as_ref()
                        .map(|s| s.plugin_id.as_str()),
                    Some(CMD_RUN_PLUGIN_ID)
                );
            });
            // 模拟从脚本设置页返回插件列表：close_plugin_settings 应确保插件列表非空。
            view_enabled.update(cx, |shell, cx| {
                shell.plugins.plugins.clear();
                shell.close_plugin_settings(cx);
                assert_eq!(shell.page(), Page::Plugins);
                assert!(
                    !shell.plugins().is_empty(),
                    "close_plugin_settings 返回插件管理页后必须刷新插件列表"
                );
            });
            // 模拟干净页打开 Sheet 时收到外部导航：应先收起旧 Sheet 再跳转目标页。
            window.open_sheet(cx, |sheet, _, _| sheet.title("temp"));
            assert!(window.has_active_sheet(cx));
            view_enabled.update(cx, |shell, cx| {
                shell.navigate_to_external_target(SettingsNavigationTarget::About, window, cx);
                assert_eq!(shell.category(), Category::About);
                assert_eq!(shell.page(), Page::About);
            });
            assert!(
                !window.has_active_sheet(cx),
                "干净页收到外部导航时应自动收起旧 Sheet，避免覆盖新目标页"
            );
            // 模拟脏页叠加活跃 Sheet 时收到外部导航：不得误清全局搜索。
            window.open_sheet(cx, |sheet, _, _| sheet.title("blocking-sheet"));
            view_enabled.update(cx, |shell, cx| {
                shell.page = Page::Component;
                shell.category = Category::Core;
                shell.form.dirty = true;
                shell.form.schema = None;
                shell.filter_query = "外观".to_string();
                shell.navigate_to_external_target(SettingsNavigationTarget::Assistant, window, cx);
                assert_eq!(shell.category(), Category::Core);
                assert_eq!(
                    shell.filter_query, "外观",
                    "活跃 Sheet 阻止导航时不得误清全局搜索"
                );
                shell.form.dirty = false;
            });
            window.close_sheet(cx);
            // 模拟 broadcast 丢包后的重同步：应补消费残留的 pending_settings_target。
            host.show_settings_target(SettingsNavigationTarget::Assistant);
            view_enabled.update(cx, |shell, cx| {
                shell.resync_after_lag(window, cx);
                assert_eq!(shell.category(), Category::Assistant);
                assert_eq!(shell.page(), Page::Assistant);
            });
            window.remove_window();
        })
        .expect("verify enabled cold start");

        // 2. 冷启动禁用态插件：不得 panic，且落地插件管理页并激活高光与滚入标记。
        cm.set_enabled(CMD_RUN_PLUGIN_ID, false).unwrap();
        let (win_disabled, view_disabled) = open_with_target(
            cx,
            SettingsNavigationTarget::PluginSettings(CMD_RUN_PLUGIN_ID.to_string()),
        );
        cx.update_window(win_disabled, |_, window, cx| {
            view_disabled.read_with(cx, |shell, _| {
                assert_eq!(shell.category(), Category::Plugins);
                assert_eq!(shell.page(), Page::Plugins);
                assert_eq!(
                    shell.plugins.revealed_plugin_id.as_deref(),
                    Some(CMD_RUN_PLUGIN_ID)
                );
            });
            window.remove_window();
        })
        .expect("verify disabled cold start");

        // 3. 冷启动已卸载/不存在插件：推送 pluginNotFound 通知时不得因 WindowState 缺失 panic。
        let (win_missing, view_missing) = open_with_target(
            cx,
            SettingsNavigationTarget::PluginSettings("com.ext.uninstalled".to_string()),
        );
        cx.update_window(win_missing, |_, window, cx| {
            view_missing.read_with(cx, |shell, _| {
                assert_eq!(shell.category(), Category::Plugins);
                assert_eq!(shell.page(), Page::Plugins);
            });
            assert_eq!(window.notifications(cx).len(), 1);
            window.remove_window();
        })
        .expect("verify missing plugin cold start");

        let _ = std::fs::remove_dir_all(&dir);
    }
}
