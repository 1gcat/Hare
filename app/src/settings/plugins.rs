//! 插件管理页与第三方插件脚本设置页：列表展示、安装权限确认、日志抽屉、热键冲突提示与启停切换。

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;

use futures::channel::oneshot;
use gpui_kit::base::{Disableable as _, StyledExt as _};
use gpui_kit::component::alert::Alert;
use gpui_kit::component::button::{Button, ButtonVariant, ButtonVariants as _};
use gpui_kit::component::dialog::{DialogAction, DialogClose, DialogFooter};
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::link::Link;
use gpui_kit::component::menu::{ContextMenuExt as _, DropdownMenu as _, PopupMenu, PopupMenuItem};
use gpui_kit::component::notification::Notification;
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::spinner::Spinner;
use gpui_kit::component::switch::Switch;
use gpui_kit::component::tab::{Tab, TabBar};
use gpui_kit::component::tag::Tag;
use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::component::{
    ActiveTheme as _, Icon, IconName, Sizable as _, ThemeStyled as _, WindowExt as _, h_flex,
    v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    Anchor, AnyElement, App, AppContext as _, Context, Entity, Focusable as _, Hsla, Image,
    ImageSource, InteractiveElement as _, IntoElement, ObjectFit, ParentElement, Render,
    ScrollHandle, SharedString, StatefulInteractiveElement as _, Styled, StyledImage as _,
    Subscription, WeakEntity, Window, div, img, rems,
};
use hare_core::core::config::{ConfigManager, SMART_TRIGGER_CONFIG_ID, SmartTriggerSettings};
use hare_core::core::host::Host;
use hare_core::plugin_framework::panel_hotkey::{
    canonicalize_window_hotkey, resolve_hotkey_conflict_winner,
};
use hare_core::plugin_framework::plugin_manager::{
    PackageInspection, PluginManager, PluginManagerError,
};
use hare_core::runtime;
use hare_plugin_api::host::OpenTarget;
use hare_plugin_api::plugin::{MatchRule, PluginInfo, PluginKind, PluginMode, PluginRuntimeState};
use hare_plugin_protocol::PluginPermission;

use crate::builtin_icons::{BuiltinPluginIcon, tinted_badge_alphas};
use crate::corner::border_inner_radius;
use crate::image_cache::BoundedImageRegistry;
use crate::search::decode_icon;
use crate::shell::{PluginUiHost, PluginView, Surface};

use super::assistant::TRASH_SVG;
use super::chrome;
use super::form::PluginComponentScope;
use super::shell::{
    Category, FlushTarget, Page, PendingNavigation, SettingsShell, SettingsSubView,
    SettingsToastTag, SubViewEscapeEffect, SubViewGuardState,
};

/// 插件列表类别筛选维度（与顶部分段页签下标一一对应）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(super) enum PluginKindFilter {
    /// 展示全部插件（内置 + 第三方）。
    #[default]
    All,
    /// 仅展示内置插件。
    Builtin,
    /// 仅展示第三方插件。
    ThirdParty,
}

/// 插件类别筛选分段页签顺序。
const PLUGIN_KIND_FILTERS: [PluginKindFilter; 3] = [
    PluginKindFilter::All,
    PluginKindFilter::Builtin,
    PluginKindFilter::ThirdParty,
];

/// 按插件类别与大小写不敏感关键词判断是否保留在插件管理表中。
///
/// 参数：`plugin` - 插件条目；`kind` - 类别筛选；`query` - 用户输入搜索词；
/// `display_name` - 已本地化显示名；`display_desc` - 已本地化简介。
/// 返回：符合类别与搜索条件返回 `true`。
pub(super) fn matches_plugin_filter(
    plugin: &PluginInfo,
    kind: PluginKindFilter,
    query: &str,
    display_name: &str,
    display_desc: &str,
) -> bool {
    let kind_ok = match kind {
        PluginKindFilter::All => true,
        PluginKindFilter::Builtin => plugin.kind == PluginKind::Builtin,
        PluginKindFilter::ThirdParty => plugin.kind == PluginKind::ThirdParty,
    };
    if !kind_ok {
        return false;
    }
    let needle = query.trim().to_lowercase();
    if needle.is_empty() {
        return true;
    }
    display_name.to_lowercase().contains(&needle)
        || display_desc.to_lowercase().contains(&needle)
        || plugin.plugin_id.to_lowercase().contains(&needle)
}

/// 直接从 `PluginManager` 与 `ConfigManager` 判断插件是否具备可打开的设置入口
/// （第三方 `[ui].settingsEntry` 非空，或任一所属组件 schema 包含至少一个属性）。
///
/// 参数：`plugin` - 插件条目；`manager` - 插件管理器；`config` - 配置管理器。
/// 返回：存在可打开设置页时返回 `true`。
pub(super) fn plugin_has_openable_settings(
    plugin: &PluginInfo,
    manager: &PluginManager,
    config: &ConfigManager,
) -> bool {
    manager.has_openable_settings(plugin, config)
}

/// 插件行操作菜单项描述符，便于纯单元测试校验内置与第三方插件菜单可见项。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PluginRowMenuEntry {
    /// 打开插件设置（仅用于具备设置入口的内置插件右键菜单）。
    Configure,
    /// 打开右侧「日志与诊断」抽屉（仅第三方插件）。
    LogsAndDiag,
    /// 重载插件（仅第三方插件，禁用态置灰）。
    Reload { disabled: bool },
    /// 分隔线。
    Separator,
    /// 卸载插件（仅第三方插件，危险态）。
    Uninstall,
}

/// 按插件类型与设置可用性计算插件行操作菜单的展示条目。
///
/// 参数：
/// - `is_third_party` - 是否为第三方插件；
/// - `has_settings` - 插件是否提供可打开的设置界面；
/// - `reload_disabled` - 插件处于禁用态时是否禁用重载项。
///
/// 返回：按展示顺序排列的菜单项列表；第三方插件固定包含日志与诊断、重载与卸载，
/// 内置插件仅在具备设置入口时返回单个「配置」项，否则返回空列表。
fn plugin_row_menu_entries(
    is_third_party: bool,
    has_settings: bool,
    reload_disabled: bool,
) -> Vec<PluginRowMenuEntry> {
    if is_third_party {
        vec![
            PluginRowMenuEntry::LogsAndDiag,
            PluginRowMenuEntry::Reload {
                disabled: reload_disabled,
            },
            PluginRowMenuEntry::Separator,
            PluginRowMenuEntry::Uninstall,
        ]
    } else if has_settings {
        vec![PluginRowMenuEntry::Configure]
    } else {
        Vec::new()
    }
}

/// 插件行操作菜单（行尾 `⋯` 下拉菜单与行右键菜单共用）的本地化文案集合。
#[derive(Clone)]
struct PluginRowMenuLabels {
    /// 「配置」文案。
    configure: SharedString,
    /// 「日志与诊断…」文案。
    logs_and_diag: SharedString,
    /// 「重载插件」文案。
    reload: SharedString,
    /// 「卸载插件…」文案。
    uninstall: SharedString,
}

/// 组装插件行操作菜单（供第三方行尾 `⋯` 下拉菜单与行右键菜单共用）。
///
/// 参数：
/// - `menu` - 待填充的 `PopupMenu` 构建器；
/// - `view` - 设置窗根视图弱引用，用于派发打开设置、日志抽屉、重载与卸载操作；
/// - `plugin_id` - 目标插件 ID；
/// - `plugin_name` - 目标插件本地化显示名（供卸载确认框展示）；
/// - `entries` - 由 `plugin_row_menu_entries` 产出的待展示菜单项列表；
/// - `labels` - 本地化菜单文案集合。
///
/// 返回：填充完成的 `PopupMenu`。
fn build_plugin_row_menu(
    mut menu: PopupMenu,
    view: WeakEntity<SettingsShell>,
    plugin_id: String,
    plugin_name: String,
    entries: &[PluginRowMenuEntry],
    labels: PluginRowMenuLabels,
) -> PopupMenu {
    for entry in entries {
        match *entry {
            PluginRowMenuEntry::Configure => {
                let config_view = view.clone();
                let config_id = plugin_id.clone();
                menu = menu.item(
                    PopupMenuItem::new(labels.configure.clone())
                        .icon(IconName::Settings)
                        .on_click(move |_, window, cx| {
                            let _ = config_view.update(cx, |this, cx| {
                                if let Some(target) = this
                                    .plugins
                                    .plugins
                                    .iter()
                                    .find(|p| p.plugin_id == config_id)
                                    .cloned()
                                {
                                    this.open_plugin_settings(target, window, cx);
                                }
                            });
                        }),
                );
            }
            PluginRowMenuEntry::LogsAndDiag => {
                let logs_view = view.clone();
                let logs_id = plugin_id.clone();
                menu = menu.item(
                    PopupMenuItem::new(labels.logs_and_diag.clone())
                        .icon(IconName::Info)
                        .on_click(move |_, window, cx| {
                            let _ = logs_view.update(cx, |this, cx| {
                                this.open_plugin_logs_sheet(&logs_id, window, cx);
                            });
                        }),
                );
            }
            PluginRowMenuEntry::Reload { disabled } => {
                let reload_view = view.clone();
                let reload_id = plugin_id.clone();
                menu = menu.item(
                    PopupMenuItem::new(labels.reload.clone())
                        .icon(IconName::RotateCw)
                        .disabled(disabled)
                        .on_click(move |_, window, cx| {
                            let _ = reload_view.update(cx, |this, cx| {
                                this.reload_plugin(reload_id.clone(), window, cx);
                            });
                        }),
                );
            }
            PluginRowMenuEntry::Separator => {
                menu = menu.separator();
            }
            PluginRowMenuEntry::Uninstall => {
                let uninstall_view = view.clone();
                let uninstall_id = plugin_id.clone();
                let uninstall_name = plugin_name.clone();
                menu = menu.item(
                    PopupMenuItem::new(labels.uninstall.clone())
                        .icon(Icon::empty().data(TRASH_SVG))
                        .danger()
                        .on_click(move |_, window, cx| {
                            let _ = uninstall_view.update(cx, |this, cx| {
                                this.confirm_uninstall_plugin(
                                    uninstall_id.clone(),
                                    uninstall_name.clone(),
                                    window,
                                    cx,
                                );
                            });
                        }),
                );
            }
        }
    }

    menu
}

/// 右侧「日志与诊断」`Sheet` 的实时视图实体。
///
/// 通过观察 `SettingsShell` 实时读取 `plugin_logs`、`plugin_logs_loading` 与进程诊断字段
/// （所有异步加载竞争保护统一收口至 `PluginsPage::begin_logs_load` / `finish_logs_load` / `close_logs`）。
pub(super) struct PluginLogsSheetView {
    /// 设置窗根视图弱引用。
    shell: WeakEntity<SettingsShell>,
    /// 观察 `SettingsShell` 变更以驱动异步日志写回与诊断刷新时的即时重绘。
    _shell_subscription: Subscription,
}

impl PluginLogsSheetView {
    /// 构造绑定 `SettingsShell` 变更观察的日志与诊断抽屉视图。
    ///
    /// 参数：`shell_entity` - 设置窗根视图实体；`cx` - 实体上下文。
    /// 返回：初始化完成的 `PluginLogsSheetView`。
    fn new(shell_entity: Entity<SettingsShell>, cx: &mut Context<Self>) -> Self {
        let shell = shell_entity.downgrade();
        let _shell_subscription = cx.observe(&shell_entity, |_, _, cx| cx.notify());
        Self {
            shell,
            _shell_subscription,
        }
    }
}

impl Render for PluginLogsSheetView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let Some(shell_entity) = self.shell.upgrade() else {
            return v_flex().into_any_element();
        };

        let border = cx.theme().border;
        let muted = cx.theme().muted_foreground;
        let fg = cx.theme().foreground;
        let danger = cx.theme().danger;
        let group_box = cx.theme().group_box;
        let secondary = cx.theme().secondary;
        let radius_lg = cx.theme().radius_lg;
        let mono = cx.theme().mono_font_family.clone();

        let (
            plugin_id,
            is_builtin,
            log_text,
            logs_loading,
            state_label,
            pid_text,
            restarts_text,
            last_error,
            diag_title,
            copy_diag_label,
            label_plugin_id,
            label_state,
            label_pid,
            label_restarts,
            label_last_error,
            logs_title,
            loading_label,
            no_logs_label,
        ) = {
            let shell = shell_entity.read(cx);
            let (pid, text) = shell
                .plugin_logs()
                .cloned()
                .unwrap_or_else(|| (String::new(), String::new()));
            let plugin = shell.plugins().iter().find(|p| p.plugin_id == pid);
            let is_builtin = plugin.is_some_and(|p| p.kind == PluginKind::Builtin);
            let state_label = plugin
                .map(|p| {
                    if p.kind == PluginKind::ThirdParty {
                        plugin_state_label(&p.state, shell)
                    } else {
                        shell.tr(if p.enabled {
                            "settings.enabled"
                        } else {
                            "settings.disabled"
                        })
                    }
                })
                .unwrap_or_else(|| shell.tr("settings.thirdPartyPlugins.stateUnknown"));
            let diag = plugin.and_then(|p| p.diagnostics.as_ref());
            let pid_text = if is_builtin {
                String::new()
            } else {
                diag.and_then(|d| d.pid)
                    .map(|v| v.to_string())
                    .unwrap_or_else(|| shell.tr("settings.pluginsPage.pidNone"))
            };
            let restarts_text = diag
                .map(|d| d.restart_count.to_string())
                .unwrap_or_else(|| "0".to_string());
            let last_error = diag.and_then(|d| d.last_error.clone());
            (
                pid,
                is_builtin,
                text,
                shell.plugins.plugin_logs_loading,
                state_label,
                pid_text,
                restarts_text,
                last_error,
                shell.tr("settings.pluginsPage.diagnosticsTitle"),
                shell.tr("settings.pluginsPage.copyDiagnostics"),
                shell.tr("settings.thirdPartyPlugins.fieldPluginId"),
                shell.tr("settings.thirdPartyPlugins.fieldRuntimeState"),
                shell.tr("settings.thirdPartyPlugins.diagPid"),
                shell.tr("settings.thirdPartyPlugins.diagRestarts"),
                shell.tr("settings.thirdPartyPlugins.diagLastError"),
                shell.tr("settings.thirdPartyPlugins.logsTitle"),
                shell.tr("settings.loading"),
                shell.tr("settings.thirdPartyPlugins.noLogs"),
            )
        };

        let mut diag_copy_lines = vec![
            format!("{label_plugin_id}: {plugin_id}"),
            format!("{label_state}: {state_label}"),
        ];
        if !is_builtin {
            diag_copy_lines.push(format!("{label_pid}: {pid_text}"));
        }
        diag_copy_lines.push(format!("{label_restarts}: {restarts_text}"));
        if let Some(err) = &last_error {
            diag_copy_lines.push(format!("{label_last_error}: {err}"));
        }
        let diag_copy_payload = diag_copy_lines.join("\n");
        let copy_shell = self.shell.clone();

        let diag_card = v_flex()
            .flex_shrink_0()
            .gap_2()
            .p_3()
            .bg(group_box)
            .border_1()
            .border_color(border)
            .rounded(radius_lg)
            .child(
                h_flex()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .child(
                        div()
                            .text_xs()
                            .font_semibold()
                            .text_color(fg)
                            .child(diag_title),
                    )
                    .child(
                        Button::new("plugin-diag-copy")
                            .icon(IconName::Copy)
                            .label(copy_diag_label)
                            .outline()
                            .xsmall()
                            .disabled(plugin_id.is_empty())
                            .on_click(move |_, window, cx| {
                                let _ = copy_shell.update(cx, |this, cx| {
                                    this.copy_text_with_toast(
                                        &diag_copy_payload,
                                        "settings.pluginsPage.copyDiagnosticsSuccess",
                                        window,
                                        cx,
                                    );
                                });
                            }),
                    ),
            )
            .child(render_confirm_meta_row(
                &label_plugin_id,
                div()
                    .font_family(mono.clone())
                    .text_xs()
                    .text_color(fg)
                    .child(plugin_id)
                    .into_any_element(),
                muted,
            ))
            .child(render_confirm_meta_row(
                &label_state,
                div()
                    .text_xs()
                    .text_color(fg)
                    .child(state_label)
                    .into_any_element(),
                muted,
            ))
            .when(!is_builtin, |this| {
                this.child(render_confirm_meta_row(
                    &label_pid,
                    div()
                        .font_family(mono.clone())
                        .text_xs()
                        .text_color(fg)
                        .child(pid_text)
                        .into_any_element(),
                    muted,
                ))
            })
            .child(render_confirm_meta_row(
                &label_restarts,
                div()
                    .font_family(mono.clone())
                    .text_xs()
                    .text_color(fg)
                    .child(restarts_text)
                    .into_any_element(),
                muted,
            ))
            .when_some(last_error, |this, err| {
                this.child(
                    v_flex()
                        .gap_0p5()
                        .pt_1()
                        .border_t_1()
                        .border_color(border)
                        .child(div().text_xs().text_color(muted).child(label_last_error))
                        .child(
                            div()
                                .font_family(mono.clone())
                                .text_xs()
                                .text_color(danger)
                                .child(err),
                        ),
                )
            });

        let logs_empty = log_text.trim().is_empty();
        let logs_body = v_flex()
            .flex_1()
            .min_h_0()
            .gap_1p5()
            .child(
                div()
                    .flex_shrink_0()
                    .text_xs()
                    .font_semibold()
                    .text_color(fg)
                    .child(logs_title),
            )
            .child(
                div()
                    .id("plugin-logs-sheet-scroll")
                    .flex_1()
                    .min_h_0()
                    .p_3()
                    .overflow_y_scrollbar()
                    .rounded(radius_lg)
                    .border_1()
                    .border_color(border)
                    .bg(secondary)
                    .font_family(mono)
                    .text_xs()
                    .child(if logs_empty && logs_loading {
                        h_flex()
                            .gap_2()
                            .items_center()
                            .child(Spinner::new().xsmall())
                            .child(div().text_color(muted).child(loading_label))
                            .into_any_element()
                    } else if logs_empty {
                        div()
                            .text_color(muted)
                            .child(no_logs_label)
                            .into_any_element()
                    } else {
                        div().text_color(fg).child(log_text).into_any_element()
                    }),
            );

        v_flex()
            .size_full()
            .min_h_0()
            .gap_3()
            .pb_2()
            .child(diag_card)
            .child(logs_body)
            .into_any_element()
    }
}

/// 第三方插件脚本设置页状态（仅限 `settings` 模块内部使用）。
pub(super) struct PluginSettingsState {
    /// 插件 id。
    pub(super) plugin_id: String,
    /// 插件显示名。
    pub(super) name: String,
    /// 脚本视图；加载失败时为 None。
    pub(super) view: Option<PluginView>,
    /// 加载错误文本；正常加载时为 None。
    pub(super) error: Option<String>,
}

/// 插件管理与第三方脚本设置页子视图状态（仅限 `settings` 模块内部使用）。
#[derive(Default)]
pub(super) struct PluginsPage {
    /// 已发现的内置与第三方插件列表。
    pub(super) plugins: Vec<PluginInfo>,
    /// 已解码的插件图标缓存（按 `plugin_id` 索引，随 `reload_plugins` 刷新）。
    pub(super) plugin_icons: HashMap<String, Option<Arc<Image>>>,
    /// 当前具备可打开配置页的插件 ID 集合（由后端 `PluginManager::has_openable_settings` 统一派生，随 `reload_plugins` 刷新）。
    pub(super) plugins_with_openable_settings: HashSet<String>,
    /// 第一候选项智能触发配置缓存（随 `reload_plugins`、`SMART_TRIGGER_CONFIG_ID` 变更与重同步刷新）。
    pub(super) smart_trigger_settings: SmartTriggerSettings,
    /// 当前选中的插件类别筛选条件。
    pub(super) kind_filter: PluginKindFilter,
    /// 当前插件列表筛选查询词。
    pub(super) filter_query: String,
    /// 插件列表筛选输入框实体（在 `SettingsShell::new` 中初始化一次）。
    pub(super) filter_input: Option<Entity<InputState>>,
    /// 当前通过搜索框禁用态跳转定位高亮的插件 ID（1500ms 后自动消隐）。
    pub(super) revealed_plugin_id: Option<String>,
    /// 插件定位高光自动消隐定时器修订号（防止旧定时器误清除新一轮高亮）。
    pub(super) reveal_revision: u64,
    /// 是否需要在下次渲染时将 `revealed_plugin_id` 对应行滚入视口。
    pub(super) pending_reveal_scroll: bool,
    /// 插件管理页滚动容器句柄（用于定位滚动到目标插件行）。
    pub(super) scroll_handle: ScrollHandle,
    /// 当前打开的插件日志抽屉 `(plugin_id, 日志全文)`；未打开时为 `None`。
    pub(super) plugin_logs: Option<(String, String)>,
    /// 单调递增的插件日志加载序号，用于丢弃切换插件或关闭抽屉后迟到的异步回调。
    pub(super) plugin_logs_seq: u64,
    /// 当前插件日志是否正在后台阻塞线程池中加载。
    pub(super) plugin_logs_loading: bool,
    /// 当前活跃的「日志与诊断」`Sheet` 会话令牌；未打开时为 `None`。
    pub(super) plugin_logs_sheet_session: Option<u64>,
    /// 单调递增的「日志与诊断」`Sheet` 会话计数器，用于防止旧 `Sheet::on_close` 误关新会话。
    plugin_logs_sheet_next_session: u64,
    /// 第三方插件脚本设置页状态；未打开脚本设置页时为 `None`。
    pub(super) plugin_settings: Option<PluginSettingsState>,
    /// 插件脚本宿主实例。
    pub(super) plugin_ui: Option<Rc<RefCell<PluginUiHost>>>,
}

/// 尝试打开「日志与诊断」`Sheet` 时的门控裁决结果（仅限 `plugins.rs` 使用）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LogsSheetOpenAction {
    /// 存在活跃模态弹窗或其他非日志 `Sheet`，拒绝打开且不得改动 `plugin_logs`。
    Blocked,
    /// 当前活跃 `Sheet` 已是日志与诊断抽屉，原地切换目标插件并刷新在途加载。
    ReuseOpenSheet,
    /// 当前无活跃弹窗/抽屉，分配新会话令牌并打开右侧 `Sheet`。
    OpenNewSheet(u64),
}

impl PluginsPage {
    /// 创建绑定可选插件脚本宿主的插件子视图状态。
    /// 参数：`plugin_ui` - 插件 UI 脚本宿主。
    /// 返回：初始化完成的 `PluginsPage`。
    pub(super) fn new(plugin_ui: Option<Rc<RefCell<PluginUiHost>>>) -> Self {
        Self {
            plugin_ui,
            ..Self::default()
        }
    }

    /// 发起一次新的异步插件日志读取，递增序号并确保日志抽屉处于打开态。
    ///
    /// 若当前抽屉已展示同一插件日志，则保留现有内容直到新内容返回，避免刷新闪烁。
    ///
    /// 参数：`plugin_id` - 目标插件 ID。
    /// 返回：本次读取专属的单调递增序号 `seq`。
    pub(super) fn begin_logs_load(&mut self, plugin_id: &str) -> u64 {
        self.plugin_logs_seq = self.plugin_logs_seq.wrapping_add(1);
        self.plugin_logs_loading = true;
        if self
            .plugin_logs
            .as_ref()
            .is_none_or(|(current_id, _)| current_id != plugin_id)
        {
            self.plugin_logs = Some((plugin_id.to_string(), String::new()));
        }
        self.plugin_logs_seq
    }

    /// 应用异步插件日志读取结果；若序号已过期或抽屉已关闭则静默丢弃。
    ///
    /// 参数：`seq` - 发起本次读取时分配的序号；`plugin_id` - 目标插件 ID；`text` - 读取结果文本。
    /// 返回：命中最新序号并成功写回抽屉返回 `true`，被丢弃返回 `false`。
    pub(super) fn finish_logs_load(&mut self, seq: u64, plugin_id: String, text: String) -> bool {
        if self.plugin_logs_seq != seq || self.plugin_logs.is_none() {
            return false;
        }
        self.plugin_logs_loading = false;
        self.plugin_logs = Some((plugin_id, text));
        true
    }

    /// 关闭插件日志抽屉、清空会话令牌并递增序号以作废在途异步日志读取任务。
    ///
    /// 返回：关闭前抽屉处于打开态时返回 `true`，否则返回 `false`。
    pub(super) fn close_logs(&mut self) -> bool {
        let was_open = self.plugin_logs.take().is_some();
        self.plugin_logs_loading = false;
        self.plugin_logs_sheet_session = None;
        self.plugin_logs_seq = self.plugin_logs_seq.wrapping_add(1);
        was_open
    }

    /// 结合当前窗口浮层状态裁决是否允许打开或原地复用「日志与诊断」`Sheet`。
    ///
    /// 参数：`has_active_dialog` - 窗口是否存在活跃 `Dialog`/`AlertDialog`；
    /// `has_active_sheet` - 窗口是否存在活跃 `Sheet`。
    /// 返回：对应的 `LogsSheetOpenAction`；仅 `OpenNewSheet(session)` 推进并记录活跃会话令牌。
    fn prepare_logs_sheet_open(
        &mut self,
        has_active_dialog: bool,
        has_active_sheet: bool,
    ) -> LogsSheetOpenAction {
        if has_active_dialog {
            return LogsSheetOpenAction::Blocked;
        }
        if has_active_sheet {
            return if self.plugin_logs_sheet_session.is_some() {
                LogsSheetOpenAction::ReuseOpenSheet
            } else {
                LogsSheetOpenAction::Blocked
            };
        }
        self.plugin_logs_sheet_next_session = self.plugin_logs_sheet_next_session.wrapping_add(1);
        let session = self.plugin_logs_sheet_next_session;
        self.plugin_logs_sheet_session = Some(session);
        LogsSheetOpenAction::OpenNewSheet(session)
    }

    /// 仅当关闭回调携带的会话令牌仍匹配当前活跃日志抽屉时，清空会话并调用 `close_logs`。
    ///
    /// 参数：`session` - 触发关闭回调的 `Sheet` 创建时分配的会话令牌。
    /// 返回：命中当前会话并完成清理返回 `true`，过期回调被忽略返回 `false`。
    fn close_logs_for_session(&mut self, session: u64) -> bool {
        if self.plugin_logs_sheet_session != Some(session) {
            return false;
        }
        self.close_logs();
        true
    }

    /// 释放当前第三方插件脚本设置视图、设置页桥接绑定及 `Surface::Settings` 运行时。
    /// 不影响搜索窗中同插件的 `Surface::Panel` 视图与运行时。
    pub(super) fn release_script_view(&mut self) {
        let prev_plugin = self.plugin_settings.take().map(|state| state.plugin_id);
        if let Some(plugin_ui) = &self.plugin_ui
            && let Ok(mut ui) = plugin_ui.try_borrow_mut()
        {
            if let Some(prev_id) = prev_plugin.or_else(|| ui.bridge().settings_plugin()) {
                ui.unload_surface(&prev_id, Surface::Settings);
            }
            ui.bridge().set_settings_plugin(None);
        }
    }
}

impl SettingsSubView for PluginsPage {
    fn guard_state(&self) -> SubViewGuardState {
        SubViewGuardState {
            in_subpage: self.plugin_settings.is_some(),
            ..SubViewGuardState::default()
        }
    }

    fn has_pending_edits(&self) -> bool {
        false
    }

    fn has_open_overlay(&self, _cx: &App) -> bool {
        false
    }

    fn has_composing_input(&self, window: &Window, cx: &App) -> bool {
        self.filter_input.as_ref().is_some_and(|state| {
            state.focus_handle(cx).is_focused(window) && state.read(cx).is_composing()
        })
    }

    fn try_handle_escape(
        &mut self,
        _window: &mut Window,
        cx: &mut Context<SettingsShell>,
    ) -> SubViewEscapeEffect {
        if self.plugin_settings.is_some() {
            self.release_script_view();
            cx.notify();
            return SubViewEscapeEffect::ExitToPluginsPage;
        }
        SubViewEscapeEffect::Unhandled
    }

    fn flush_and_close(
        &mut self,
        _target: FlushTarget,
        _window: &mut Window,
        _cx: &mut Context<SettingsShell>,
    ) -> bool {
        false
    }

    fn discard(&mut self, _window: &mut Window, _cx: &mut Context<SettingsShell>) {}
}

/// 权限风险等级（用于安装确认对话框的语义着色与文字标签双通道提示）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum PermissionRiskLevel {
    /// 极高风险（如 UAC 管理员提权 `elevation`）。
    Critical,
    /// 高风险（如 `shell`、`model`、`events`）。
    High,
    /// 中风险（如 `clipboard`、`window`、`apps`、`path_external`）。
    Medium,
}

/// 安装确认对话框中单条已申请权限的本地化展示条目（仅限 `plugins.rs` 内部使用）。
#[derive(Debug, Clone)]
pub(super) struct PermissionDisplayItem {
    /// 权限风险等级。
    pub(super) risk: PermissionRiskLevel,
    /// 风险等级本地化标签（如「极高风险」/「高风险」/「中风险」）。
    pub(super) risk_label: String,
    /// 权限本地化名称。
    pub(super) name: String,
    /// 权限用途与影响本地化说明。
    pub(super) description: String,
}

/// 本地安装/覆盖升级确认对话框的预渲染数据模型（已全部完成 i18n 本地化，仅限 `plugins.rs` 使用）。
#[derive(Debug, Clone)]
pub(super) struct InstallConfirmDialogModel {
    /// 插件显示名称。
    pub(super) plugin_name: String,
    /// 插件唯一 ID（反向域名）。
    pub(super) plugin_id: String,
    /// 新包版本号（如 `1.2.0`）。
    pub(super) new_version: String,
    /// 插件简短描述（可为空）。
    pub(super) description: String,
    /// 作者名。
    pub(super) author: String,
    /// 可选项目主页 URL。
    pub(super) homepage: Option<String>,
    /// 声明提供的组件类型本地化名称列表。
    pub(super) components: Vec<String>,
    /// 若为覆盖升级，给出已本地化的版本对比与配置保留提示；新安装为 `None`。
    pub(super) upgrade_hint: Option<String>,
    /// 已去重并按风险从高到低排序的权限展示条目列表。
    pub(super) permissions: Vec<PermissionDisplayItem>,
    /// 若插件声明 `[ui]` 脚本入口，给出本地化提示标题与正文；否则为 `None`。
    pub(super) script_ui_notice: Option<(String, String)>,
    /// 本地化字段标签：插件 ID。
    pub(super) label_plugin_id: String,
    /// 本地化字段标签：作者。
    pub(super) label_author: String,
    /// 本地化字段标签：项目主页。
    pub(super) label_homepage: String,
    /// 本地化字段标签：提供组件。
    pub(super) label_components: String,
    /// 本地化分区标题：申请的宿主权限。
    pub(super) label_permissions_title: String,
    /// 本地化安全提示：未申请高危权限。
    pub(super) label_no_high_risk_permissions: String,
}

/// 插件安装来源类型（仅限 `plugins.rs` 内部使用）。
///
/// 区分本次安装是由 `.zip` 文件选择器还是插件目录选择器发起，供错误诊断弹窗展示对应图标、
/// 精确提示文案以及「重新选择…」按钮重新拉起同类型选择器。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum PluginInstallSourceKind {
    /// 从本地 `.zip` 插件包安装。
    Zip,
    /// 从本地已构建插件目录安装。
    Directory,
}

/// 插件安装失败阶段（仅限 `plugins.rs` 内部使用）。
///
/// 区分预检失败与正式安装/拉起失败，供错误诊断弹窗选择对应标题与通用兜底摘要。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum PluginInstallErrorStage {
    /// 预检阶段失败（尚未修改已安装目录）。
    Inspect,
    /// 安装或覆盖升级执行阶段失败（覆盖升级失败已自动回滚）。
    Install,
}

/// 结构化插件安装错误文案分类结果（仅限 `plugins.rs` 内部与单元测试使用）。
///
/// 由 `classify_install_error` 依据 `PluginManagerError` 枚举变体纯函数产出，避免在 UI 层做字符串启发式解析。
#[derive(Debug, Clone, PartialEq, Eq)]
struct InstallErrorCopyKeys {
    /// 一句话用户摘要的 i18n key。
    summary_key: &'static str,
    /// 可选可操作修复建议的 i18n key；无额外建议时为 `None`。
    hint_key: Option<&'static str>,
    /// 可选占位符替换项 `(占位符名, 替换值)`（如 `("{command}", "./bin/a.exe")` 或 `("{id}", "com.x.y")`）。
    placeholder: Option<(&'static str, String)>,
}

/// 本地插件安装/预检错误诊断弹窗的预渲染数据模型（已全部完成 i18n 本地化，仅限 `plugins.rs` 内部使用）。
#[derive(Debug, Clone)]
struct PluginInstallErrorDialogModel {
    /// 弹窗纯文本标题（同时作为无障碍名称）。
    title: String,
    /// 安装来源类型（决定路径图标与「重新选择…」选择器类型）。
    source_kind: PluginInstallSourceKind,
    /// 用户选择的源 `.zip` 文件或目录路径。
    source_path: String,
    /// 面向用户的一句话故障结论（渲染在 `Alert::error` 内）。
    summary: String,
    /// 可选的可操作修复建议；无额外建议时为 `None`。
    hint: Option<String>,
    /// 原始技术错误详情（展示在可滚动等宽区并支持一键复制）。
    technical_detail: String,
    /// 本地化字段标签：所选路径。
    label_source: String,
    /// 本地化分区标题：技术详情。
    label_details: String,
    /// 本地化操作标签：复制。
    label_copy: String,
    /// 本地化底部按钮：重新选择…。
    label_reselect: String,
    /// 本地化底部按钮：关闭。
    label_close: String,
}

impl SettingsShell {
    /// 初始化插件管理页筛选输入框与事件订阅（仅在 `SettingsShell::new` 调用一次）。
    ///
    /// 参数：`window`/`cx` - GPUI 窗口与 `SettingsShell` 视图上下文。
    pub(super) fn init_plugins_subscriptions(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let placeholder = self.tr("settings.pluginsPage.searchPlaceholder");
        let filter_input = cx.new(|cx| InputState::new(window, cx).placeholder(placeholder));
        let sub = cx.subscribe_in(&filter_input, window, |this, input, event, _, cx| {
            if matches!(event, InputEvent::Change) {
                this.plugins.filter_query = input.read(cx).value().to_string();
                cx.notify();
            }
        });
        self.plugins.filter_input = Some(filter_input);
        self.subscriptions.push(sub);
    }

    /// 切换插件管理表类别筛选条件。
    ///
    /// 参数：`filter` - 目标类别筛选；`cx` - GPUI 视图上下文。
    fn set_plugin_kind_filter(&mut self, filter: PluginKindFilter, cx: &mut Context<Self>) {
        if self.plugins.kind_filter != filter {
            self.plugins.kind_filter = filter;
            cx.notify();
        }
    }

    /// 重置插件类别筛选为 `All` 并预填筛选词（同步 `filter_input` 与 `filter_query`）。
    ///
    /// 参数：`query` - 预填到筛选框的文本；`window`/`cx` - GPUI 窗口与视图上下文。
    pub(super) fn apply_plugin_filter(
        &mut self,
        query: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.plugins.kind_filter = PluginKindFilter::All;
        self.plugins.filter_query = query.clone();
        if let Some(input) = self.plugins.filter_input.clone() {
            input.update(cx, |state, cx| state.set_value(query, window, cx));
        }
        cx.notify();
    }

    /// 插件列表。
    pub(super) fn plugins(&self) -> &[PluginInfo] {
        &self.plugins.plugins
    }

    /// 读取已缓存的插件解码图标。
    pub(super) fn plugin_icon(&self, plugin_id: &str) -> Option<Arc<Image>> {
        self.plugins
            .plugin_icons
            .get(plugin_id)
            .and_then(|cached| cached.as_ref().cloned())
    }

    /// 插件日志。
    pub(super) fn plugin_logs(&self) -> Option<&(String, String)> {
        self.plugins.plugin_logs.as_ref()
    }

    /// 第三方插件脚本设置页。
    pub(super) fn plugin_settings(&self) -> Option<&PluginSettingsState> {
        self.plugins.plugin_settings.as_ref()
    }

    /// 向窗口右上角推送持久化插件错误通知气泡（不自动隐藏，按 `key` 去重并附带上下文操作按钮）。
    ///
    /// 参数：`key` - 去重标识；`title` - 错误标题；`detail` - 完整错误原因；
    /// `log_plugin_id` - 若传入第三方插件 ID，操作按钮提供「查看日志」直达日志抽屉，否则委托统一错误通知提供「复制详情」；
    /// `window`/`cx` - GPUI 上下文。
    fn push_plugin_error_toast(
        &self,
        key: impl Into<SharedString>,
        title: &str,
        detail: &str,
        log_plugin_id: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(plugin_id) = log_plugin_id else {
            self.push_settings_error_toast(key, title, detail, window, cx);
            return;
        };
        let key: SharedString = key.into();
        let view = cx.entity().downgrade();
        let action_label = self.tr("settings.thirdPartyPlugins.errorActionViewLogs");
        let btn_id: SharedString = format!("plugin-toast-logs-{key}").into();
        let notification = Notification::error(detail.to_string())
            .title(title.to_string())
            .id1::<SettingsToastTag>(key)
            .autohide(false)
            .action(move |_, _, cx| {
                let view = view.clone();
                let plugin_id = plugin_id.clone();
                Button::new(btn_id.clone())
                    .label(action_label.clone())
                    .outline()
                    .on_click(cx.listener(move |toast, _, window, cx| {
                        let _ = view.update(cx, |shell, cx| {
                            shell.open_plugin_logs_sheet(&plugin_id, window, cx);
                        });
                        toast.dismiss(window, cx);
                    }))
            });
        window.push_notification(notification, cx);
    }

    /// 判断插件当前是否提供可打开的设置入口（读取 `reload_plugins` 由后端 `PluginManager::has_openable_settings` 派生的缓存集合）。
    /// 参数：plugin - 插件条目（内置或第三方）。
    /// 返回：可打开任意设置界面时返回 true。
    pub(super) fn plugin_has_settings(&self, plugin: &PluginInfo) -> bool {
        self.plugins
            .plugins_with_openable_settings
            .contains(&plugin.plugin_id)
    }

    /// 打开插件设置页：第三方有 `[ui].settingsEntry` 时加载 `gpui-shell` 脚本设置页，
    /// 否则（内置可配置插件或无脚本第三方插件）进入该插件专属的原生 schema 设置页。
    /// 参数：plugin - 插件条目；window/cx - GPUI 上下文。
    /// 返回：无。
    pub(super) fn open_plugin_settings(
        &mut self,
        plugin: PluginInfo,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let plugin_id = plugin.plugin_id.clone();
        let is_third_party = plugin.kind == PluginKind::ThirdParty;
        let has_entry = is_third_party
            && self
                .state
                .get_plugin_manager()
                .get_manifest(&plugin_id)
                .and_then(|manifest| manifest.ui)
                .and_then(|ui| ui.settings_entry)
                .filter(|entry| !entry.trim().is_empty())
                .is_some();
        if !has_entry {
            let config = self.state.get_config_manager();
            let configurable: Vec<String> = plugin
                .component_ids
                .iter()
                .filter(|id| {
                    config
                        .get_component_schema(id)
                        .is_some_and(|schema| !schema.contribution.properties.is_empty())
                })
                .cloned()
                .collect();
            let scoped_ids = if !configurable.is_empty() {
                configurable
            } else {
                plugin.component_ids.clone()
            };
            let Some(first_component) = scoped_ids.first().cloned() else {
                self.push_settings_notice_toast(
                    format!("no-settings-{plugin_id}"),
                    false,
                    self.tr("settings.thirdPartyPlugins.noSettings"),
                    window,
                    cx,
                );
                return;
            };
            if !self.confirm_navigation_or_run(
                PendingNavigation::PluginSettings(Box::new(plugin.clone())),
                window,
                cx,
            ) {
                return;
            }
            self.release_plugin_settings_view();
            self.form.cancel_hotkey_recording();
            self.form.plugin_component_scope = Some(PluginComponentScope {
                plugin_id,
                name: self.tr(&plugin.name),
                component_ids: scoped_ids,
            });
            self.category = Category::Plugins;
            self.page = Page::Component;
            self.form.selected_component = Some(first_component);
            self.load_component(window, cx);
            if is_third_party {
                self.push_settings_notice_toast(
                    "schema-fallback",
                    false,
                    format!(
                        "{}: {}",
                        self.tr("settings.thirdPartyPlugins.schemaFallback"),
                        self.tr(&plugin.name)
                    ),
                    window,
                    cx,
                );
            }
            cx.notify();
            return;
        }
        let Some(plugin_ui) = self.plugins.plugin_ui.clone() else {
            self.push_plugin_error_toast(
                "shell-unavailable",
                &self.tr("settings.thirdPartyPlugins.settingsLoadFailed"),
                &self.tr("settings.thirdPartyPlugins.shellUnavailable"),
                None,
                window,
                cx,
            );
            return;
        };
        if !self.confirm_navigation_or_run(
            PendingNavigation::PluginSettings(Box::new(plugin.clone())),
            window,
            cx,
        ) {
            return;
        }
        self.release_plugin_settings_view();
        self.form.plugin_component_scope = None;
        plugin_ui
            .borrow()
            .bridge()
            .set_settings_plugin(Some(&plugin_id));
        let mut error = None;
        let loaded = plugin_ui
            .borrow_mut()
            .load_view(&plugin_id, Surface::Settings, window, cx);
        let selected = match loaded {
            Ok(view) => Some(PluginView {
                plugin_id: plugin_id.clone(),
                view,
            }),
            Err(load_error) => {
                error = Some(load_error);
                None
            }
        };
        self.plugins.plugin_settings = Some(PluginSettingsState {
            plugin_id,
            name: self.tr(&plugin.name),
            view: selected,
            error,
        });
        self.category = Category::Plugins;
        self.page = Page::PluginSettings;
        cx.notify();
    }

    /// 在插件原生 schema 设置页内切换同一插件下的不同组件，保持插件上下文不变。
    /// 参数：component_id - 目标组件 id；window/cx - GPUI 上下文。
    /// 返回：无；存在未保存修改且未确认时保持原组件。
    pub(super) fn select_plugin_scope_component(
        &mut self,
        component_id: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.form.selected_component.as_deref() == Some(component_id)
            && self.page == Page::Component
        {
            return;
        }
        if !self.confirm_navigation_or_run(
            PendingNavigation::PluginScopeComponent(component_id.to_string()),
            window,
            cx,
        ) {
            return;
        }
        self.form.cancel_hotkey_recording();
        self.assistant.renaming = None;
        self.form.selected_component = Some(component_id.to_string());
        self.category = Category::Plugins;
        self.page = Page::Component;
        self.load_component(window, cx);
    }

    /// 关闭插件原生 schema 设置页并返回插件管理列表。
    /// 参数：`window`/`cx` - GPUI 上下文。
    /// 返回：无；存在未保存修改或非法输入时弹出确认框。
    pub(super) fn close_plugin_component_settings(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.confirm_navigation_or_run(
            PendingNavigation::ClosePluginComponentSettings,
            window,
            cx,
        ) {
            return;
        }
        self.reset_plugin_component_subpage_state(cx);
    }

    /// 释放当前第三方插件脚本设置视图、设置页桥接绑定及 `Surface::Settings` 运行时。
    pub(super) fn release_plugin_settings_view(&mut self) {
        self.plugins.release_script_view();
    }

    /// 关闭插件脚本设置页并返回插件管理列表（同步刷新插件投影，防止冷启动直达返回时列表为空）。
    pub(super) fn close_plugin_settings(&mut self, cx: &mut Context<Self>) {
        self.release_plugin_settings_view();
        self.page = Page::Plugins;
        self.reload_plugins(cx);
    }

    /// 重载当前正打开的第三方插件脚本设置页（用于插件重载/覆盖安装后刷新视图）。
    /// 参数：plugin_id - 已重新加载的插件 id；window/cx - GPUI 上下文。
    /// 返回：无。
    pub(super) fn reload_active_plugin_settings(
        &mut self,
        plugin_id: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(current_name) = self
            .plugins
            .plugin_settings
            .as_ref()
            .filter(|state| state.plugin_id == plugin_id)
            .map(|state| state.name.clone())
        else {
            return;
        };
        let Some(plugin_ui) = self.plugins.plugin_ui.clone() else {
            return;
        };
        self.plugins.plugin_settings = None;
        {
            let mut ui = plugin_ui.borrow_mut();
            ui.unload_surface(plugin_id, Surface::Settings);
            ui.bridge().set_settings_plugin(Some(plugin_id));
        }
        let loaded = plugin_ui
            .borrow_mut()
            .load_view(plugin_id, Surface::Settings, window, cx);
        let (view, error) = match loaded {
            Ok(view) => (
                Some(PluginView {
                    plugin_id: plugin_id.to_string(),
                    view,
                }),
                None,
            ),
            Err(load_error) => (None, Some(load_error)),
        };
        self.plugins.plugin_settings = Some(PluginSettingsState {
            plugin_id: plugin_id.to_string(),
            name: current_name,
            view,
            error,
        });
        cx.notify();
    }

    /// 判断指定组件是否归属给定插件（用于决定配置变更时是否刷新脚本设置视图）。
    /// 参数：plugin_id - 插件 id；component_id - 变更的组件 id。
    /// 返回：归属该插件时返回 true。
    pub(super) fn plugin_owns_component(&self, plugin_id: &str, component_id: &str) -> bool {
        if plugin_id == component_id {
            return true;
        }
        let manager = self.state.get_plugin_manager();
        let config = self.state.get_config_manager();
        let dispatcher = self.state.get_session_dispatcher();
        manager
            .list_plugins(&config, dispatcher)
            .into_iter()
            .find(|plugin| plugin.plugin_id == plugin_id)
            .is_some_and(|plugin| plugin.component_ids.iter().any(|id| id == component_id))
    }

    /// 刷新插件页缓存的 `SmartTriggerSettings`（响应 `SMART_TRIGGER_CONFIG_ID` 变更、切换与重同步）。
    pub(super) fn refresh_smart_trigger_settings(&mut self) {
        let config = self.state.get_config_manager();
        self.plugins.smart_trigger_settings = load_smart_trigger_settings(&config);
    }

    /// 刷新插件列表，同时刷新解码图标、可打开配置页集合与智能触发缓存避免每帧重复计算。
    pub(super) fn reload_plugins(&mut self, cx: &mut Context<Self>) {
        let manager = self.state.get_plugin_manager();
        let config = self.state.get_config_manager();
        let dispatcher = self.state.get_session_dispatcher();
        self.plugins.plugins = manager.list_plugins(&config, dispatcher);
        let mut icons = HashMap::with_capacity(self.plugins.plugins.len());
        let mut with_openable_settings = HashSet::new();
        for plugin in &self.plugins.plugins {
            let decoded = plugin.icon.as_deref().and_then(decode_icon);
            icons.insert(plugin.plugin_id.clone(), decoded);
            if manager.has_openable_settings(plugin, config.as_ref()) {
                with_openable_settings.insert(plugin.plugin_id.clone());
            }
        }
        for (plugin_id, maybe_img) in &icons {
            let slot = format!("settings:plugin:{plugin_id}");
            if let Some(img) = maybe_img {
                BoundedImageRegistry::retain_slot(slot, Arc::clone(img), cx);
            } else {
                BoundedImageRegistry::release_slot(&slot, cx);
            }
        }
        for old_id in self.plugins.plugin_icons.keys() {
            if !icons.contains_key(old_id) {
                BoundedImageRegistry::release_slot(&format!("settings:plugin:{old_id}"), cx);
            }
        }
        self.plugins.plugin_icons = icons;
        self.plugins.plugins_with_openable_settings = with_openable_settings;
        self.plugins.smart_trigger_settings = load_smart_trigger_settings(&config);
        cx.notify();
    }

    /// 从本地 `.zip` 插件包安装：使用原生文件选择器并过滤 `.zip`，规避 Windows/Linux 下混合文件+目录选项退化为纯目录选择器的问题。
    ///
    /// 参数：`window`/`cx` - GPUI 窗口与视图上下文。
    /// 返回：无；用户取消选择时静默返回。
    pub(super) fn pick_plugin_zip(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let title = self.tr("settings.thirdPartyPlugins.installPackageBtn");
        let zip_filter = self.tr("settings.thirdPartyPlugins.zipFilterLabel");
        let (sender, receiver) = oneshot::channel();
        runtime::spawn_blocking(move || {
            let picked = rfd::FileDialog::new()
                .set_title(title)
                .add_filter(zip_filter, &["zip"])
                .pick_file();
            let _ = sender.send(picked);
        });
        cx.spawn_in(window, async move |this, cx| {
            let Some(selected) = receiver.await.ok().flatten() else {
                return;
            };
            let _ = this.update_in(cx, |this, window, cx| {
                this.inspect_plugin_package(selected, PluginInstallSourceKind::Zip, window, cx);
            });
        })
        .detach();
    }

    /// 从本地已构建插件目录安装：显式打开原生目录选择器并先执行包预检，再弹出权限与覆盖升级确认框。
    ///
    /// 参数：`window`/`cx` - GPUI 窗口与视图上下文。
    /// 返回：无；用户取消选择时静默返回。
    pub(super) fn pick_plugin_dir(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let title = self.tr("settings.thirdPartyPlugins.installDirBtn");
        let (sender, receiver) = oneshot::channel();
        runtime::spawn_blocking(move || {
            let picked = rfd::FileDialog::new().set_title(title).pick_folder();
            let _ = sender.send(picked);
        });
        cx.spawn_in(window, async move |this, cx| {
            let Some(selected) = receiver.await.ok().flatten() else {
                return;
            };
            let _ = this.update_in(cx, |this, window, cx| {
                this.inspect_plugin_package(
                    selected,
                    PluginInstallSourceKind::Directory,
                    window,
                    cx,
                );
            });
        })
        .detach();
    }

    /// 在阻塞线程池中预检待安装插件包（读取 manifest、校验可执行文件、权限声明与是否已安装同 ID 版本）。
    ///
    /// 参数：`path` - 用户选择的 `.zip` 或本地目录路径；`source_kind` - 来源类型；`window`/`cx` - GPUI 上下文。
    fn inspect_plugin_package(
        &mut self,
        path: PathBuf,
        source_kind: PluginInstallSourceKind,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let manager = self.state.get_plugin_manager();
        let inspect_path = path.clone();
        let (sender, receiver) = oneshot::channel();
        runtime::spawn(async move {
            let res = runtime::spawn_blocking(move || manager.inspect_package(&inspect_path))
                .await
                .map_err(|e| PluginManagerError::Internal(e.to_string()))
                .and_then(|inner| inner);
            let _ = sender.send(res);
        });
        cx.spawn_in(window, async move |this, cx| {
            let result = receiver.await;
            let _ = this.update_in(cx, |this, window, cx| match result {
                Ok(Ok(inspection)) => {
                    this.open_install_confirm_dialog(path, source_kind, inspection, window, cx);
                }
                Ok(Err(error)) => {
                    tracing::warn!(path = %path.display(), error = %error, "插件包预检失败");
                    this.open_install_error_dialog(
                        PluginInstallErrorStage::Inspect,
                        source_kind,
                        &path,
                        &error,
                        window,
                        cx,
                    );
                }
                Err(_) => {
                    let fallback = PluginManagerError::Internal(
                        this.tr("settings.thirdPartyPlugins.inspectFailed"),
                    );
                    this.open_install_error_dialog(
                        PluginInstallErrorStage::Inspect,
                        source_kind,
                        &path,
                        &fallback,
                        window,
                        cx,
                    );
                }
            });
        })
        .detach();
    }

    /// 构造结构化安装/预检错误诊断弹窗展示模型（全部文案完成本地化）。
    fn build_install_error_dialog_model(
        &self,
        stage: PluginInstallErrorStage,
        source_kind: PluginInstallSourceKind,
        path: &Path,
        error: &PluginManagerError,
    ) -> PluginInstallErrorDialogModel {
        let title = self.tr(match stage {
            PluginInstallErrorStage::Inspect => {
                "settings.thirdPartyPlugins.errorDialogInspectTitle"
            }
            PluginInstallErrorStage::Install => {
                "settings.thirdPartyPlugins.errorDialogInstallTitle"
            }
        });
        let keys = classify_install_error(stage, source_kind, error);
        let apply_placeholder = |text: String| -> String {
            match &keys.placeholder {
                Some((token, val)) => text.replace(token, val),
                None => text,
            }
        };
        let summary = apply_placeholder(self.tr(keys.summary_key));
        let hint = keys.hint_key.map(|k| apply_placeholder(self.tr(k)));

        PluginInstallErrorDialogModel {
            title,
            source_kind,
            source_path: path.display().to_string(),
            summary,
            hint,
            technical_detail: error.to_string(),
            label_source: self.tr("settings.thirdPartyPlugins.errorFieldSource"),
            label_details: self.tr("settings.thirdPartyPlugins.errorFieldDetails"),
            label_copy: self.tr("error.copy"),
            label_reselect: self.tr("settings.thirdPartyPlugins.errorActionReselect"),
            label_close: self.tr("settings.thirdPartyPlugins.errorActionClose"),
        }
    }

    /// 弹出居中插件安装/预检错误诊断弹窗；若当前已有其他活跃弹窗/抽屉则降级为持久化错误通知气泡，避免吞错。
    fn open_install_error_dialog(
        &self,
        stage: PluginInstallErrorStage,
        source_kind: PluginInstallSourceKind,
        path: &Path,
        error: &PluginManagerError,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let model = self.build_install_error_dialog_model(stage, source_kind, path, error);
        if window.has_active_dialog(cx) || window.has_active_sheet(cx) {
            let detail = format!("{} ({})", model.summary, model.technical_detail);
            self.push_plugin_error_toast(
                "plugin-install-error",
                &model.title,
                &detail,
                None,
                window,
                cx,
            );
            return;
        }

        let view = cx.entity().downgrade();
        window.open_dialog(cx, move |dialog, window, cx| {
            let body_view = view.clone();
            let reselect_view = view.clone();
            let source_kind = model.source_kind;
            let reselect_label = model.label_reselect.clone();
            let close_label = model.label_close.clone();
            dialog
                .width(window.rem_size() * 32.)
                .centered()
                .title(model.title.clone())
                .child(render_install_error_body(&model, body_view, cx))
                .footer(
                    DialogFooter::new()
                        .gap_2()
                        .child(
                            Button::new("plugin-install-error-reselect")
                                .label(reselect_label)
                                .outline()
                                .on_click(move |_, window, cx| {
                                    window.close_dialog(cx);
                                    let _ =
                                        reselect_view.update(cx, |this, cx| match source_kind {
                                            PluginInstallSourceKind::Zip => {
                                                this.pick_plugin_zip(window, cx);
                                            }
                                            PluginInstallSourceKind::Directory => {
                                                this.pick_plugin_dir(window, cx);
                                            }
                                        });
                                }),
                        )
                        .child(
                            DialogClose::new()
                                .trigger(|button| button.label(close_label).primary()),
                        ),
                )
        });
    }

    /// 弹出插件安装/覆盖升级确认对话框，展示元信息、逐项权限风险、`[ui]` 脚本提示及版本对比。
    ///
    /// 参数：`path` - 待安装源路径；`source_kind` - 来源类型；`inspection` - `inspect_package` 预检结果；`window`/`cx` - GPUI 上下文。
    fn open_install_confirm_dialog(
        &mut self,
        path: PathBuf,
        source_kind: PluginInstallSourceKind,
        inspection: PackageInspection,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if window.has_active_dialog(cx) || window.has_active_sheet(cx) {
            return;
        }

        let manifest = &inspection.manifest;
        let overwrite = inspection.installed_version.is_some();
        let new_ver = manifest.plugin.version.clone();

        let title = if overwrite {
            self.tr("settings.thirdPartyPlugins.upgradeDialogTitle")
        } else {
            self.tr("settings.thirdPartyPlugins.installDialogTitle")
        };
        let confirm_text = if let Some(old_ver) = &inspection.installed_version {
            self.tr("settings.thirdPartyPlugins.upgradeConfirmAction")
                .replace("{old}", &format!("v{old_ver}"))
                .replace("{new}", &format!("v{new_ver}"))
        } else {
            self.tr("settings.thirdPartyPlugins.installConfirmPositive")
        };
        let cancel_text = self.tr("settings.thirdPartyPlugins.installConfirmNegative");

        let upgrade_hint = inspection.installed_version.as_ref().map(|old_ver| {
            self.tr("settings.thirdPartyPlugins.upgradeVersionHint")
                .replace("{old}", &format!("v{old_ver}"))
                .replace("{new}", &format!("v{new_ver}"))
        });

        let mut seen_perms = HashSet::new();
        let mut permissions: Vec<PermissionDisplayItem> = manifest
            .permissions
            .allow
            .iter()
            .copied()
            .filter(|perm| seen_perms.insert(*perm))
            .map(|perm| self.permission_display_item(perm))
            .collect();
        permissions.sort_by_key(|item| item.risk);
        let has_critical = permissions
            .iter()
            .any(|item| item.risk == PermissionRiskLevel::Critical);
        let confirm_variant = if has_critical {
            ButtonVariant::Danger
        } else {
            ButtonVariant::Primary
        };

        let components: Vec<String> = manifest
            .components
            .provides
            .iter()
            .map(|kind| self.provided_component_label(kind))
            .collect();

        let script_ui_notice = manifest.ui.as_ref().and_then(|ui| {
            let mut entries = Vec::new();
            if ui.panel_entry.is_some() {
                entries.push(self.tr("settings.thirdPartyPlugins.scriptUiPanelLabel"));
            }
            if ui.settings_entry.is_some() {
                entries.push(self.tr("settings.thirdPartyPlugins.scriptUiSettingsLabel"));
            }
            if entries.is_empty() {
                None
            } else {
                let notice_title = self.tr("settings.thirdPartyPlugins.scriptUiNoticeTitle");
                let notice_body = self
                    .tr("settings.thirdPartyPlugins.scriptUiNoticeBody")
                    .replace("{entries}", &entries.join(" / "));
                Some((notice_title, notice_body))
            }
        });

        let model = InstallConfirmDialogModel {
            plugin_name: manifest.plugin.name.clone(),
            plugin_id: manifest.plugin.id.clone(),
            new_version: new_ver,
            description: manifest.plugin.description.clone(),
            author: manifest.plugin.author.clone(),
            homepage: manifest.plugin.homepage.clone(),
            components,
            upgrade_hint,
            permissions,
            script_ui_notice,
            label_plugin_id: self.tr("settings.thirdPartyPlugins.fieldPluginId"),
            label_author: self.tr("settings.thirdPartyPlugins.fieldAuthor"),
            label_homepage: self.tr("settings.thirdPartyPlugins.fieldHomepage"),
            label_components: self.tr("settings.thirdPartyPlugins.fieldComponents"),
            label_permissions_title: self.tr("settings.thirdPartyPlugins.permissionsTitle"),
            label_no_high_risk_permissions: self
                .tr("settings.thirdPartyPlugins.noHighRiskPermissions"),
        };

        let view = cx.entity().downgrade();
        window.open_dialog(cx, move |dialog, window, cx| {
            let body_view = view.clone();
            let ok_view = view.clone();
            let install_path = path.clone();
            let cancel_label = cancel_text.clone();
            let ok_label = confirm_text.clone();
            dialog
                .width(window.rem_size() * 34.)
                .centered()
                .overlay_closable(false)
                .title(title.clone())
                .child(render_install_confirm_body(&model, body_view, cx))
                .footer(
                    DialogFooter::new()
                        .gap_2()
                        .child(
                            DialogClose::new()
                                .trigger(|button| button.label(cancel_label).outline()),
                        )
                        .child(
                            DialogAction::new().child(
                                Button::new("plugin-install-confirm-ok")
                                    .label(ok_label)
                                    .with_variant(confirm_variant),
                            ),
                        ),
                )
                .on_ok(move |_, window, cx| {
                    let _ = ok_view.update(cx, |this, cx| {
                        this.install_plugin(
                            install_path.clone(),
                            source_kind,
                            overwrite,
                            window,
                            cx,
                        );
                    });
                    true
                })
        });
    }

    /// 将 `PluginPermission` 映射为带风险等级与本地化文案的确认框展示项。
    fn permission_display_item(&self, perm: PluginPermission) -> PermissionDisplayItem {
        let (risk, name_key, desc_key) = match perm {
            PluginPermission::Elevation => (
                PermissionRiskLevel::Critical,
                "settings.thirdPartyPlugins.permissionElevationName",
                "settings.thirdPartyPlugins.permissionElevationDesc",
            ),
            PluginPermission::Shell => (
                PermissionRiskLevel::High,
                "settings.thirdPartyPlugins.permissionShellName",
                "settings.thirdPartyPlugins.permissionShellDesc",
            ),
            PluginPermission::Model => (
                PermissionRiskLevel::High,
                "settings.thirdPartyPlugins.permissionModelName",
                "settings.thirdPartyPlugins.permissionModelDesc",
            ),
            PluginPermission::Events => (
                PermissionRiskLevel::High,
                "settings.thirdPartyPlugins.permissionEventsName",
                "settings.thirdPartyPlugins.permissionEventsDesc",
            ),
            PluginPermission::Clipboard => (
                PermissionRiskLevel::Medium,
                "settings.thirdPartyPlugins.permissionClipboardName",
                "settings.thirdPartyPlugins.permissionClipboardDesc",
            ),
            PluginPermission::Window => (
                PermissionRiskLevel::Medium,
                "settings.thirdPartyPlugins.permissionWindowName",
                "settings.thirdPartyPlugins.permissionWindowDesc",
            ),
            PluginPermission::Apps => (
                PermissionRiskLevel::Medium,
                "settings.thirdPartyPlugins.permissionAppsName",
                "settings.thirdPartyPlugins.permissionAppsDesc",
            ),
            PluginPermission::PathExternal => (
                PermissionRiskLevel::Medium,
                "settings.thirdPartyPlugins.permissionPathExternalName",
                "settings.thirdPartyPlugins.permissionPathExternalDesc",
            ),
        };
        let risk_label = self.tr(match risk {
            PermissionRiskLevel::Critical => "settings.thirdPartyPlugins.riskCritical",
            PermissionRiskLevel::High => "settings.thirdPartyPlugins.riskHigh",
            PermissionRiskLevel::Medium => "settings.thirdPartyPlugins.riskMedium",
        });
        PermissionDisplayItem {
            risk,
            risk_label,
            name: self.tr(name_key),
            description: self.tr(desc_key),
        }
    }

    /// 将 manifest `[components].provides` 键映射为本地化组件名称。
    fn provided_component_label(&self, kind: &str) -> String {
        match kind {
            "plugin" => self.tr("settings.thirdPartyPlugins.componentPlugin"),
            "data_source" => self.tr("settings.thirdPartyPlugins.componentDataSource"),
            "action_executor" => self.tr("settings.thirdPartyPlugins.componentActionExecutor"),
            "search_engine" => self.tr("settings.thirdPartyPlugins.componentSearchEngine"),
            "score_booster" => self.tr("settings.thirdPartyPlugins.componentScoreBooster"),
            "keyword_optimizer" => self.tr("settings.thirdPartyPlugins.componentKeywordOptimizer"),
            "keyword_injector" => self.tr("settings.thirdPartyPlugins.componentKeywordInjector"),
            other => other.to_string(),
        }
    }

    /// 执行本地插件安装或覆盖升级：成功弹自动收起成功通知，失败弹结构化错误诊断弹窗。
    fn install_plugin(
        &mut self,
        path: PathBuf,
        source_kind: PluginInstallSourceKind,
        overwrite: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let manager = self.state.get_plugin_manager();
        let host: Arc<dyn Host> = self.host.clone();
        let install_path = path.clone();
        let (sender, receiver) = oneshot::channel();
        runtime::spawn(async move {
            let _ = sender.send(manager.install(&install_path, overwrite, host).await);
        });
        cx.spawn_in(window, async move |this, cx| {
            let result = receiver.await;
            let _ = this.update_in(cx, |this, window, cx| {
                match result {
                    Ok(Ok(info)) => {
                        let title = this.tr("settings.thirdPartyPlugins.installSuccess");
                        let detail = format!("{} v{}", this.tr(&info.name), info.version);
                        this.push_settings_success_toast(
                            format!("install-ok-{}", info.plugin_id),
                            Some(&title),
                            detail,
                            window,
                            cx,
                        );
                    }
                    Ok(Err(error)) => {
                        tracing::warn!(path = %path.display(), error = %error, "安装第三方插件失败");
                        this.open_install_error_dialog(
                            PluginInstallErrorStage::Install,
                            source_kind,
                            &path,
                            &error,
                            window,
                            cx,
                        );
                    }
                    Err(_) => {
                        let fallback = PluginManagerError::Internal(
                            this.tr("settings.thirdPartyPlugins.installFailed"),
                        );
                        this.open_install_error_dialog(
                            PluginInstallErrorStage::Install,
                            source_kind,
                            &path,
                            &fallback,
                            window,
                            cx,
                        );
                    }
                }
                this.reload_plugins(cx);
            });
        })
        .detach();
    }

    /// 切换插件启用状态：结果通过通知气泡反馈，失败时保留持久化错误通知并附带日志/复制入口。
    pub(super) fn toggle_plugin(
        &mut self,
        plugin: PluginInfo,
        enabled: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let state = self.state.clone();
        let plugin_manager = self.state.get_plugin_manager();
        let dispatcher = self.state.get_session_dispatcher().clone();
        let host: Arc<dyn Host> = self.host.clone();
        let plugin_id = plugin.plugin_id.clone();
        let feedback_plugin_id = plugin.plugin_id.clone();
        let is_third_party = plugin.kind == PluginKind::ThirdParty;
        let (sender, receiver) = oneshot::channel();
        runtime::spawn(async move {
            let result = if is_third_party {
                let res = plugin_manager
                    .set_third_party_enabled(&plugin_id, enabled, host)
                    .await
                    .map_err(|error| error.to_string());
                if res.is_ok() {
                    dispatcher.refresh_candidates().await;
                }
                res
            } else {
                state
                    .set_builtin_plugin_enabled(&plugin_id, enabled)
                    .await
                    .map_err(|error| error.to_string())
            };
            let _ = sender.send(result);
        });
        cx.spawn_in(window, async move |this, cx| {
            let result = receiver.await;
            let _ = this.update_in(cx, |this, window, cx| {
                match result {
                    Ok(Ok(())) => {
                        this.push_settings_success_toast(
                            format!("toggle-ok-{feedback_plugin_id}"),
                            None,
                            this.tr(if enabled {
                                "settings.thirdPartyPlugins.toggleEnabledSuccess"
                            } else {
                                "settings.thirdPartyPlugins.toggleDisabledSuccess"
                            }),
                            window,
                            cx,
                        );
                    }
                    Ok(Err(error)) => {
                        this.push_plugin_error_toast(
                            format!("toggle-err-{feedback_plugin_id}"),
                            &this.tr("settings.thirdPartyPlugins.toggleFailed"),
                            &error,
                            is_third_party.then_some(feedback_plugin_id),
                            window,
                            cx,
                        );
                    }
                    Err(_) => {
                        let msg = this.tr("settings.thirdPartyPlugins.toggleFailed");
                        this.push_plugin_error_toast(
                            format!("toggle-err-{feedback_plugin_id}"),
                            &msg,
                            &msg,
                            is_third_party.then_some(feedback_plugin_id),
                            window,
                            cx,
                        );
                    }
                }
                this.reload_plugins(cx);
            });
        })
        .detach();
    }

    /// 读取指定插件的第一候选项智能触发是否启用（直接读取 `PluginsPage` 缓存，避免每帧反序列化配置）。
    /// 参数：`plugin_id` - 插件 ID。
    /// 返回：`true` 表示允许该插件参与第一候选项智能触发，`false` 表示已禁用。
    pub(super) fn is_plugin_smart_trigger_enabled(&self, plugin_id: &str) -> bool {
        self.plugins
            .smart_trigger_settings
            .is_plugin_enabled(plugin_id)
    }

    /// 切换指定插件的第一候选项智能触发开关，经 `AppState::set_plugin_smart_trigger_enabled` 原子持久化并触发热同步。
    /// 参数：plugin_id - 插件 ID；enabled - 目标启用状态；window/cx - GPUI 上下文。
    /// 返回：无；写入结果通过通知气泡反馈并刷新视图。
    pub(super) fn toggle_plugin_smart_trigger(
        &mut self,
        plugin_id: String,
        enabled: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let state = self.state.clone();
        let feedback_id = plugin_id.clone();
        let (sender, receiver) = oneshot::channel();
        runtime::spawn(async move {
            let result = state
                .set_plugin_smart_trigger_enabled(&plugin_id, enabled)
                .await
                .map_err(|error| error.to_string());
            let _ = sender.send(result);
        });
        cx.spawn_in(window, async move |this, cx| {
            let result = receiver.await;
            let _ = this.update_in(cx, |this, window, cx| {
                match result {
                    Ok(Ok(())) => {
                        this.push_settings_success_toast(
                            format!("smart-ok-{feedback_id}"),
                            None,
                            this.tr(if enabled {
                                "settings.thirdPartyPlugins.smartTriggerEnabled"
                            } else {
                                "settings.thirdPartyPlugins.smartTriggerDisabled"
                            }),
                            window,
                            cx,
                        );
                    }
                    Ok(Err(error)) => {
                        this.push_plugin_error_toast(
                            format!("smart-err-{feedback_id}"),
                            &this.tr("settings.thirdPartyPlugins.smartTriggerToggleFailed"),
                            &error,
                            None,
                            window,
                            cx,
                        );
                    }
                    Err(_) => {
                        let msg = this.tr("settings.thirdPartyPlugins.smartTriggerToggleFailed");
                        this.push_plugin_error_toast(
                            format!("smart-err-{feedback_id}"),
                            &msg,
                            &msg,
                            None,
                            window,
                            cx,
                        );
                    }
                }
                this.refresh_smart_trigger_settings();
                cx.notify();
            });
        })
        .detach();
    }

    /// 重载第三方插件：失败时弹出持久化错误通知气泡并附带「查看日志」快捷按钮。
    pub(super) fn reload_plugin(
        &mut self,
        plugin_id: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let manager = self.state.get_plugin_manager();
        let host: Arc<dyn Host> = self.host.clone();
        let feedback_id = plugin_id.clone();
        let (sender, receiver) = oneshot::channel();
        runtime::spawn(async move {
            let _ = sender.send(
                manager
                    .reload(&plugin_id, host)
                    .await
                    .map_err(|error| error.to_string()),
            );
        });
        cx.spawn_in(window, async move |this, cx| {
            let result = receiver.await;
            let _ = this.update_in(cx, |this, window, cx| {
                match result {
                    Ok(Ok(())) => {
                        this.push_settings_success_toast(
                            format!("reload-ok-{feedback_id}"),
                            None,
                            this.tr("settings.thirdPartyPlugins.reloadSuccess"),
                            window,
                            cx,
                        );
                    }
                    Ok(Err(error)) => {
                        this.push_plugin_error_toast(
                            format!("reload-err-{feedback_id}"),
                            &this.tr("settings.thirdPartyPlugins.reloadFailed"),
                            &error,
                            Some(feedback_id),
                            window,
                            cx,
                        );
                    }
                    Err(_) => {
                        let msg = this.tr("settings.thirdPartyPlugins.reloadFailed");
                        this.push_plugin_error_toast(
                            format!("reload-err-{feedback_id}"),
                            &msg,
                            &msg,
                            Some(feedback_id),
                            window,
                            cx,
                        );
                    }
                }
                this.reload_plugins(cx);
            });
        })
        .detach();
    }

    /// 弹出危险确认弹窗确认卸载指定第三方插件（明确指出对象与不可撤销后果）。
    pub(super) fn confirm_uninstall_plugin(
        &mut self,
        plugin_id: String,
        plugin_name: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if window.has_active_dialog(cx) || window.has_active_sheet(cx) {
            return;
        }
        let view = cx.entity().downgrade();
        let title = self
            .tr("settings.thirdPartyPlugins.uninstallConfirmDialogTitle")
            .replace("{name}", &plugin_name);
        let description = self
            .tr("settings.thirdPartyPlugins.uninstallConfirmContent")
            .replace("{name}", &plugin_name);
        let cancel_text = self.tr("settings.cancel");
        let ok_text = self.tr("settings.thirdPartyPlugins.uninstall");
        window.open_alert_dialog(cx, move |alert, _, _| {
            let view = view.clone();
            let plugin_id = plugin_id.clone();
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
                        this.execute_uninstall_plugin(plugin_id.clone(), window, cx);
                    });
                    true
                })
        });
    }

    /// 执行第三方插件卸载并通过通知气泡反馈结果。
    fn execute_uninstall_plugin(
        &mut self,
        plugin_id: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let manager = self.state.get_plugin_manager();
        let host: Arc<dyn Host> = self.host.clone();
        let feedback_id = plugin_id.clone();
        let (sender, receiver) = oneshot::channel();
        runtime::spawn(async move {
            let _ = sender.send(
                manager
                    .uninstall(&plugin_id, host)
                    .await
                    .map_err(|error| error.to_string()),
            );
        });
        cx.spawn_in(window, async move |this, cx| {
            let result = receiver.await;
            let _ = this.update_in(cx, |this, window, cx| {
                match result {
                    Ok(Ok(())) => {
                        this.push_settings_success_toast(
                            format!("uninstall-ok-{feedback_id}"),
                            None,
                            this.tr("settings.thirdPartyPlugins.uninstallSuccess"),
                            window,
                            cx,
                        );
                    }
                    Ok(Err(error)) => {
                        this.push_plugin_error_toast(
                            format!("uninstall-err-{feedback_id}"),
                            &this.tr("settings.thirdPartyPlugins.uninstallFailed"),
                            &error,
                            None,
                            window,
                            cx,
                        );
                    }
                    Err(_) => {
                        let msg = this.tr("settings.thirdPartyPlugins.uninstallFailed");
                        this.push_plugin_error_toast(
                            format!("uninstall-err-{feedback_id}"),
                            &msg,
                            &msg,
                            None,
                            window,
                            cx,
                        );
                    }
                }
                this.reload_plugins(cx);
            });
        })
        .detach();
    }

    /// 在阻塞线程池异步读取插件日志，通过单调递增 `plugin_logs_seq` 防止陈旧结果覆盖新选择或已关闭抽屉。
    ///
    /// 参数：`plugin_id` - 目标插件 ID；`cx` - GPUI 视图上下文。
    pub(super) fn show_plugin_logs(&mut self, plugin_id: &str, cx: &mut Context<Self>) {
        let seq = self.plugins.begin_logs_load(plugin_id);
        let manager = self.state.get_plugin_manager();
        let pid = plugin_id.to_string();
        let pid_for_bg = pid.clone();
        let (sender, receiver) = oneshot::channel();
        runtime::spawn_blocking(move || {
            let result = manager
                .get_logs(&pid_for_bg, 80)
                .map(|lines| lines.join("\n"))
                .map_err(|error| error.to_string());
            let _ = sender.send(result);
        });
        cx.spawn(async move |this, cx| {
            let result = receiver.await;
            let _ = this.update(cx, |this, cx| {
                let text = match result {
                    Ok(Ok(content)) => content,
                    Ok(Err(error)) => error,
                    Err(_) => this.tr("settings.thirdPartyPlugins.openLogFileFailed"),
                };
                if this.plugins.finish_logs_load(seq, pid, text) {
                    cx.notify();
                }
            });
        })
        .detach();
        cx.notify();
    }

    /// 在阻塞线程池解析日志文件路径并用系统默认程序打开；日志文件尚未生成或不可访问时通过告警气泡提示。
    ///
    /// 参数：`plugin_id` - 目标插件 ID；`window`/`cx` - GPUI 窗口与视图上下文。
    pub(super) fn open_plugin_log_file(
        &mut self,
        plugin_id: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let manager = self.state.get_plugin_manager();
        let handle = self.state.get_core_handle();
        let pid = plugin_id.to_string();
        let toast_id = format!("log-file-{plugin_id}");
        let (sender, receiver) = oneshot::channel();
        runtime::spawn(async move {
            let resolved = runtime::spawn_blocking(move || manager.log_file_path(&pid))
                .await
                .ok()
                .and_then(Result::ok);
            match resolved {
                Some(path) => {
                    let target_path = normalize_open_log_path(&path);
                    if let Err(error) = handle.shell_open(OpenTarget::File(target_path)).await {
                        tracing::warn!("打开插件日志文件失败: {error}");
                    }
                    let _ = sender.send(true);
                }
                None => {
                    let _ = sender.send(false);
                }
            }
        });
        cx.spawn_in(window, async move |this, cx| {
            let opened = receiver.await.unwrap_or(false);
            if !opened {
                let _ = this.update_in(cx, |this, window, cx| {
                    this.push_settings_notice_toast(
                        toast_id,
                        true,
                        this.tr("settings.thirdPartyPlugins.openLogFileFailed"),
                        window,
                        cx,
                    );
                });
            }
        })
        .detach();
    }

    /// 仅当关闭回调所属的 `Sheet` 会话仍为当前活跃会话时关闭日志抽屉并递增序号。
    fn close_plugin_logs_for_session(&mut self, session: u64, cx: &mut Context<Self>) {
        if self.plugins.close_logs_for_session(session) {
            cx.notify();
        }
    }

    /// 打开右侧「日志与诊断」`Sheet` 并触发目标插件日志的异步加载。
    ///
    /// 若窗口已有模态对话框或其他非日志 `Sheet`，直接返回避免覆盖用户当前编辑上下文；
    /// 若当前活跃 `Sheet` 已是日志与诊断抽屉，则原地切换目标插件并刷新标题与内容。
    ///
    /// 参数：`plugin_id` - 目标插件 ID；`window`/`cx` - GPUI 窗口与 `SettingsShell` 视图上下文。
    pub(super) fn open_plugin_logs_sheet(
        &mut self,
        plugin_id: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let session = match self
            .plugins
            .prepare_logs_sheet_open(window.has_active_dialog(cx), window.has_active_sheet(cx))
        {
            LogsSheetOpenAction::Blocked => return,
            LogsSheetOpenAction::ReuseOpenSheet => {
                self.show_plugin_logs(plugin_id, cx);
                return;
            }
            LogsSheetOpenAction::OpenNewSheet(session) => session,
        };

        self.show_plugin_logs(plugin_id, cx);
        let shell_entity = cx.entity();
        let sheet_view = cx.new(|cx| PluginLogsSheetView::new(shell_entity.clone(), cx));
        let close_shell = shell_entity.downgrade();
        let footer_shell = shell_entity.downgrade();
        let title_shell = shell_entity.downgrade();
        let copy_label = self.tr("settings.thirdPartyPlugins.copyLogs");
        let refresh_label = self.tr("settings.thirdPartyPlugins.refreshLogs");
        let open_file_label = self.tr("settings.thirdPartyPlugins.openLogFile");

        window.open_sheet(cx, move |sheet, _, cx| {
            let body = sheet_view.clone();
            let close_shell = close_shell.clone();
            let (title, log_plugin_id, log_copy_text, logs_loading) = title_shell
                .upgrade()
                .map(|entity| {
                    let guard = entity.read(cx);
                    let Some((pid, text)) = guard.plugin_logs().cloned() else {
                        return (String::new(), String::new(), String::new(), false);
                    };
                    let plugin_name = guard
                        .plugins()
                        .iter()
                        .find(|p| p.plugin_id == pid)
                        .map(|p| guard.tr(&p.name))
                        .unwrap_or_else(|| pid.clone());
                    let title = guard
                        .tr("settings.pluginsPage.logsSheetTitle")
                        .replace("{name}", &plugin_name);
                    (title, pid, text, guard.plugins.plugin_logs_loading)
                })
                .unwrap_or_default();
            let has_plugin_id = !log_plugin_id.is_empty();
            let logs_empty = log_copy_text.trim().is_empty();
            let copy_shell = footer_shell.clone();
            let refresh_shell = footer_shell.clone();
            let open_shell = footer_shell.clone();
            let refresh_pid = log_plugin_id.clone();
            let open_pid = log_plugin_id;

            let footer = h_flex()
                .w_full()
                .items_center()
                .justify_between()
                .gap_2()
                .child(
                    h_flex()
                        .items_center()
                        .gap_2()
                        .child(
                            Button::new("plugin-logs-sheet-copy")
                                .icon(IconName::Copy)
                                .label(copy_label.clone())
                                .outline()
                                .small()
                                .disabled(!has_plugin_id || logs_empty || logs_loading)
                                .on_click(move |_, window, cx| {
                                    let _ = copy_shell.update(cx, |this, cx| {
                                        this.copy_text_with_toast(
                                            &log_copy_text,
                                            "settings.thirdPartyPlugins.copyLogsSuccess",
                                            window,
                                            cx,
                                        );
                                    });
                                }),
                        )
                        .child(
                            Button::new("plugin-logs-sheet-refresh")
                                .icon(IconName::RotateCw)
                                .label(refresh_label.clone())
                                .outline()
                                .small()
                                .disabled(!has_plugin_id)
                                .loading(logs_loading)
                                .on_click(move |_, _, cx| {
                                    if refresh_pid.is_empty() {
                                        return;
                                    }
                                    let _ = refresh_shell.update(cx, |this, cx| {
                                        this.show_plugin_logs(&refresh_pid, cx);
                                    });
                                }),
                        ),
                )
                .child(
                    Button::new("plugin-logs-sheet-open-file")
                        .icon(IconName::ExternalLink)
                        .label(open_file_label.clone())
                        .outline()
                        .small()
                        .disabled(!has_plugin_id)
                        .on_click(move |_, window, cx| {
                            if open_pid.is_empty() {
                                return;
                            }
                            let _ = open_shell.update(cx, |this, cx| {
                                this.open_plugin_log_file(&open_pid, window, cx);
                            });
                        }),
                );

            sheet
                .title(title)
                .size(rems(32.))
                .child(body)
                .footer(footer)
                .on_close(move |_, _, cx| {
                    let _ = close_shell.update(cx, |this, cx| {
                        this.close_plugin_logs_for_session(session, cx);
                    });
                })
        });
    }

    /// 插件管理页：固定顶栏 + 独立滚动列表容器（支持与 AI 定位同款的插件行高光与滚动定位）。
    pub(super) fn render_plugins(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let border = cx.theme().border;
        let muted = cx.theme().muted_foreground;
        let danger_fg = cx.theme().danger;
        let warning_fg = cx.theme().warning;
        let secondary = cx.theme().secondary;
        let radius = cx.theme().radius;
        let radius_lg = cx.theme().radius_lg;

        let install_menu_view = cx.entity().downgrade();
        let install_zip_label = self.tr("settings.pluginsPage.installZipItem");
        let install_dir_label = self.tr("settings.pluginsPage.installDirItem");
        let refresh_label: SharedString = self.tr("settings.refresh").into();
        let header_actions = h_flex()
            .items_center()
            .gap_2()
            .child(
                Button::new("settings-plugin-install-menu")
                    .label(self.tr("settings.pluginsPage.installMenu"))
                    .outline()
                    .small()
                    .dropdown_menu_with_anchor(Anchor::TopRight, move |menu, _, _| {
                        let zip_view = install_menu_view.clone();
                        let dir_view = install_menu_view.clone();
                        menu.item(
                            PopupMenuItem::new(install_zip_label.clone())
                                .icon(IconName::File)
                                .on_click(move |_, window, cx| {
                                    let _ = zip_view.update(cx, |this, cx| {
                                        this.pick_plugin_zip(window, cx);
                                    });
                                }),
                        )
                        .item(
                            PopupMenuItem::new(install_dir_label.clone())
                                .icon(IconName::Folder)
                                .on_click(move |_, window, cx| {
                                    let _ = dir_view.update(cx, |this, cx| {
                                        this.pick_plugin_dir(window, cx);
                                    });
                                }),
                        )
                    }),
            )
            .child(
                Button::new("settings-plugin-refresh")
                    .icon(IconName::RotateCw)
                    .ghost()
                    .small()
                    .accessibility_label(refresh_label.clone())
                    .tooltip(refresh_label)
                    .on_click(cx.listener(|this, _, _, cx| this.reload_plugins(cx))),
            )
            .into_any_element();
        let header = chrome::render_page_header(
            self.tr("settings.thirdPartyPlugins.title").into(),
            None,
            Some(header_actions),
            cx,
        );

        if self.plugins().is_empty() {
            self.plugins.pending_reveal_scroll = false;
            return v_flex()
                .size_full()
                .min_h_0()
                .child(header)
                .child(
                    v_flex()
                        .flex_1()
                        .min_h_0()
                        .w_full()
                        .px_6()
                        .pt_4()
                        .pb_6()
                        .child(
                            div()
                                .py_6()
                                .text_sm()
                                .text_color(muted)
                                .child(self.tr("settings.thirdPartyPlugins.empty")),
                        ),
                )
                .into_any_element();
        }

        let selected_filter_ix = PLUGIN_KIND_FILTERS
            .iter()
            .position(|kind| *kind == self.plugins.kind_filter)
            .unwrap_or(0);
        let search_placeholder: SharedString =
            self.tr("settings.pluginsPage.searchPlaceholder").into();
        let filter_bar = h_flex()
            .w_full()
            .items_center()
            .justify_between()
            .gap_3()
            .child(
                TabBar::new("plugin-kind-filter")
                    .segmented()
                    .xsmall()
                    .selected_index(selected_filter_ix)
                    .children([
                        Tab::new().label(self.tr("settings.pluginsPage.filterAll")),
                        Tab::new().label(self.tr("settings.pluginsPage.filterBuiltin")),
                        Tab::new().label(self.tr("settings.pluginsPage.filterThirdParty")),
                    ])
                    .on_click(cx.listener(|this, ix: &usize, _, cx| {
                        if let Some(filter) = PLUGIN_KIND_FILTERS.get(*ix) {
                            this.set_plugin_kind_filter(*filter, cx);
                        }
                    })),
            )
            .when_some(self.plugins.filter_input.as_ref(), |this, input| {
                this.child(
                    Input::new(input)
                        .id("plugin-filter-input")
                        .aria_label(search_placeholder)
                        .small()
                        .cleanable(true)
                        .w(rems(14.))
                        .prefix(Icon::new(IconName::Search).xsmall().text_color(muted)),
                )
            });

        let all_plugins = self.plugins();
        let query = self.plugins.filter_query.as_str();
        let kind_filter = self.plugins.kind_filter;
        let filtered: Vec<(&PluginInfo, String, String)> =
            all_plugins
                .iter()
                .filter_map(|plugin| {
                    let name = self.tr(&plugin.name);
                    let description = self.tr(&plugin.description);
                    matches_plugin_filter(plugin, kind_filter, query, &name, &description)
                        .then_some((plugin, name, description))
                })
                .collect();

        if filtered.is_empty() {
            self.plugins.pending_reveal_scroll = false;
            return v_flex()
                .size_full()
                .min_h_0()
                .child(header)
                .child(
                    v_flex()
                        .flex_1()
                        .min_h_0()
                        .w_full()
                        .px_6()
                        .pt_4()
                        .pb_6()
                        .gap_4()
                        .child(filter_bar)
                        .child(
                            div()
                                .py_6()
                                .text_sm()
                                .text_color(muted)
                                .child(self.tr("settings.pluginsPage.emptyFiltered")),
                        ),
                )
                .into_any_element();
        }

        let header_radius = border_inner_radius(radius_lg);
        let mut scroll_children: Vec<AnyElement> = Vec::with_capacity(filtered.len() + 2);
        scroll_children.push(
            div()
                .w_full()
                .px_6()
                .pt_4()
                .pb_4()
                .child(filter_bar)
                .into_any_element(),
        );
        let table_header = h_flex()
            .h_9()
            .px_3()
            .gap_3()
            .items_center()
            .rounded_t(radius_lg)
            .border_t_1()
            .border_x_1()
            .border_b_1()
            .border_color(border)
            .bg(secondary)
            .text_xs()
            .font_semibold()
            .text_color(muted)
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .child(self.tr("settings.pluginsPage.colPlugin")),
            )
            .child(
                div()
                    .w(rems(5.))
                    .flex_shrink_0()
                    .truncate()
                    .child(self.tr("settings.thirdPartyPlugins.colSmartTrigger")),
            )
            .child(
                div()
                    .w_12()
                    .flex_shrink_0()
                    .truncate()
                    .child(self.tr("settings.thirdPartyPlugins.colEnabled")),
            )
            .child(
                div()
                    .w(rems(7.5))
                    .flex_shrink_0()
                    .text_right()
                    .truncate()
                    .child(self.tr("settings.thirdPartyPlugins.colActions")),
            );
        scroll_children.push(div().w_full().px_6().child(table_header).into_any_element());

        let config_label = self.tr("settings.thirdPartyPlugins.config");
        let menu_labels = PluginRowMenuLabels {
            configure: config_label.clone().into(),
            logs_and_diag: self.tr("settings.pluginsPage.logsAndDiag").into(),
            reload: self.tr("settings.pluginsPage.reloadPlugin").into(),
            uninstall: self.tr("settings.pluginsPage.uninstallPlugin").into(),
        };
        let more_label: SharedString = self.tr("settings.pluginsPage.moreActions").into();
        let conflict_badge_label = self.tr("settings.pluginsPage.hotkeyConflictBadge");
        let shell_weak = cx.entity().downgrade();
        let total = filtered.len();
        let revealed_id = self.plugins.revealed_plugin_id.as_deref();
        let mut reveal_scroll_index: Option<usize> = None;

        for (idx, (plugin, name, description)) in filtered.into_iter().enumerate() {
            let id = plugin.plugin_id.as_str();
            let is_third_party = plugin.kind == PluginKind::ThirdParty;
            let cached_icon = self.plugin_icon(id);
            let author = if is_third_party {
                plugin.author.clone()
            } else {
                self.tr("settings.thirdPartyPlugins.builtin")
            };
            let mut meta_parts = Vec::new();
            if !plugin.version.is_empty() {
                meta_parts.push(format!("v{}", plugin.version));
            }
            if !author.trim().is_empty() {
                meta_parts.push(author);
            }
            let meta_line = if description.is_empty() {
                meta_parts.join(" · ")
            } else if meta_parts.is_empty() {
                description
            } else {
                format!("{} · {description}", meta_parts.join(" · "))
            };
            let state_text = if is_third_party {
                plugin_state_label(&plugin.state, self)
            } else {
                self.tr("settings.disabled")
            };
            let status_badge =
                scarce_plugin_state_tag(is_third_party, &plugin.state, plugin.enabled, state_text);
            let diag_last_error = plugin
                .diagnostics
                .as_ref()
                .and_then(|d| d.last_error.as_deref());
            let hotkey_conflict = (plugin.mode == PluginMode::Panel)
                .then(|| {
                    plugin
                        .hotkey
                        .as_deref()
                        .map(str::trim)
                        .filter(|spec| !spec.is_empty())
                        .and_then(|spec| {
                            canonicalize_window_hotkey(spec).and_then(|_| {
                                resolve_hotkey_conflict_winner(all_plugins, plugin).map(|winner| {
                                    self.tr("settings.thirdPartyPlugins.hotkeyConflictHint")
                                        .replace("{winner}", &self.tr(&winner.name))
                                })
                            })
                        })
                })
                .flatten();

            let has_match_rules = !plugin.match_rules.is_empty();
            let smart_trigger_summary = if has_match_rules {
                let mut labels: Vec<String> = Vec::new();
                for rule in &plugin.match_rules {
                    let raw_label = match rule {
                        MatchRule::Regex { label, .. }
                        | MatchRule::Keyword { label, .. }
                        | MatchRule::Over { label, .. } => label.as_str(),
                    };
                    let translated = self.tr(raw_label);
                    let trimmed = translated.trim();
                    if !trimmed.is_empty() && !labels.iter().any(|existing| existing == trimmed) {
                        labels.push(trimmed.to_string());
                    }
                }
                (!labels.is_empty()).then(|| {
                    format!(
                        "{}: {}",
                        self.tr("settings.thirdPartyPlugins.smartTriggerRulesPrefix"),
                        labels.join(" · ")
                    )
                })
            } else {
                None
            };
            let smart_trigger_enabled = self.is_plugin_smart_trigger_enabled(id);
            let smart_trigger_label = format!(
                "{} {}",
                name,
                self.tr("settings.thirdPartyPlugins.colSmartTrigger")
            );
            let reload_disabled = plugin.state == PluginRuntimeState::Disabled;

            let has_settings = self.plugin_has_settings(plugin);
            let ctx_view = shell_weak.clone();
            let ctx_id = id.to_string();
            let ctx_name = name.clone();
            let ctx_labels = menu_labels.clone();

            let mut actions = h_flex()
                .w(rems(7.5))
                .flex_shrink_0()
                .gap_1()
                .items_center()
                .justify_end();
            if has_settings {
                actions = actions.child(
                    Button::new(format!("plugin-settings-{id}"))
                        .label(config_label.clone())
                        .outline()
                        .small()
                        .compact()
                        .on_click(cx.listener({
                            let plugin_id = id.to_string();
                            move |this, _, window, cx| {
                                if let Some(target) = this
                                    .plugins
                                    .plugins
                                    .iter()
                                    .find(|p| p.plugin_id == plugin_id)
                                    .cloned()
                                {
                                    this.open_plugin_settings(target, window, cx);
                                }
                            }
                        })),
                );
            }
            if is_third_party {
                let dropdown_view = shell_weak.clone();
                let dropdown_id = id.to_string();
                let dropdown_name = name.clone();
                let dropdown_labels = menu_labels.clone();
                let dropdown_entries = plugin_row_menu_entries(true, false, reload_disabled);
                actions = actions.child(
                    Button::new(format!("plugin-more-{id}"))
                        .icon(IconName::Ellipsis)
                        .ghost()
                        .small()
                        .accessibility_label(more_label.clone())
                        .tooltip(more_label.clone())
                        .dropdown_menu_with_anchor(Anchor::TopRight, move |menu, _, _| {
                            build_plugin_row_menu(
                                menu,
                                dropdown_view.clone(),
                                dropdown_id.clone(),
                                dropdown_name.clone(),
                                &dropdown_entries,
                                dropdown_labels.clone(),
                            )
                        }),
                );
            }

            let builtin_icon = cached_icon
                .is_none()
                .then(|| BuiltinPluginIcon::from_plugin_id(id))
                .flatten();
            let primary = cx.theme().primary;
            let is_dark = cx.theme().is_dark();
            let (icon_bg, icon_border) = if builtin_icon.is_some() {
                let (bg_alpha, border_alpha) = tinted_badge_alphas(is_dark);
                (primary.opacity(bg_alpha), primary.opacity(border_alpha))
            } else {
                (secondary, border)
            };
            let icon_box = h_flex()
                .w_8()
                .h_8()
                .flex_shrink_0()
                .items_center()
                .justify_center()
                .rounded(radius)
                .bg(icon_bg)
                .border_1()
                .border_color(icon_border)
                .child(match cached_icon {
                    Some(image) => img(ImageSource::Image(image))
                        .w_5()
                        .h_5()
                        .object_fit(ObjectFit::Contain)
                        .into_any_element(),
                    None => match builtin_icon {
                        Some(builtin) => Icon::empty()
                            .data(builtin.svg())
                            .size_4()
                            .text_color(primary)
                            .into_any_element(),
                        None => Icon::new(IconName::LayoutDashboard)
                            .small()
                            .text_color(muted)
                            .into_any_element(),
                    },
                });

            let has_conflict = hotkey_conflict.is_some();
            let is_last = idx + 1 == total;
            let is_revealed = revealed_id == Some(id);
            let reveal_bg = primary.opacity(0.10);
            if is_revealed {
                reveal_scroll_index = Some(scroll_children.len());
            }
            let row = h_flex()
                .id(format!("plugin-row-{id}"))
                .min_h_12()
                .px_3()
                .py_2()
                .gap_3()
                .items_center()
                .border_l_2()
                .border_color(if is_revealed {
                    primary
                } else {
                    gpui_kit::transparent_black()
                })
                .when(is_revealed, |this| {
                    this.bg(reveal_bg).when(is_last, |this| {
                        this.rounded_bl(header_radius).rounded_br(header_radius)
                    })
                })
                .child(
                    h_flex()
                        .flex_1()
                        .min_w_0()
                        .gap_2p5()
                        .items_center()
                        .child(icon_box)
                        .child(
                            v_flex()
                                .flex_1()
                                .min_w_0()
                                .gap_0p5()
                                .child(
                                    h_flex()
                                        .min_w_0()
                                        .gap_1p5()
                                        .items_center()
                                        .child(
                                            div()
                                                .truncate()
                                                .text_sm()
                                                .font_medium()
                                                .child(name.clone()),
                                        )
                                        .when_some(status_badge, |this, tag| this.child(tag))
                                        .when(has_conflict, |this| {
                                            this.child(
                                                Tag::warning()
                                                    .outline()
                                                    .small()
                                                    .child(conflict_badge_label.clone()),
                                            )
                                        }),
                                )
                                .when(!meta_line.is_empty(), |this| {
                                    this.child(
                                        div()
                                            .truncate()
                                            .text_xs()
                                            .text_color(muted)
                                            .child(meta_line),
                                    )
                                })
                                .when_some(hotkey_conflict, |this, hint| {
                                    this.child(
                                        div()
                                            .truncate()
                                            .text_xs()
                                            .text_color(warning_fg)
                                            .child(hint),
                                    )
                                })
                                .when_some(diag_last_error, |this, err| {
                                    this.child(
                                        div().truncate().text_xs().text_color(danger_fg).child(
                                            format!(
                                                "{}: {err}",
                                                self.tr("settings.thirdPartyPlugins.diagLastError")
                                            ),
                                        ),
                                    )
                                }),
                        ),
                )
                .child(
                    div()
                        .id(format!("plugin-smart-trigger-cell-{id}"))
                        .w(rems(5.))
                        .flex_shrink_0()
                        .when_some(smart_trigger_summary, |this, tip| {
                            this.tooltip(move |window, cx| {
                                Tooltip::new(tip.clone()).build(window, cx)
                            })
                        })
                        .child(if has_match_rules {
                            Switch::new(format!("plugin-smart-trigger-{id}"))
                                .checked(smart_trigger_enabled)
                                .small()
                                .accessibility_label(smart_trigger_label)
                                .on_change(cx.listener({
                                    let plugin_id = id.to_string();
                                    move |this, checked, window, cx| {
                                        this.toggle_plugin_smart_trigger(
                                            plugin_id.clone(),
                                            *checked,
                                            window,
                                            cx,
                                        );
                                    }
                                }))
                                .into_any_element()
                        } else {
                            div()
                                .text_xs()
                                .text_color(muted)
                                .child("—")
                                .into_any_element()
                        }),
                )
                .child(
                    div().w_12().flex_shrink_0().child(
                        Switch::new(format!("plugin-enabled-{id}"))
                            .checked(plugin.enabled)
                            .small()
                            .accessibility_label(name)
                            .on_change(cx.listener({
                                let plugin_id = id.to_string();
                                move |this, checked, window, cx| {
                                    if let Some(target) = this
                                        .plugins
                                        .plugins
                                        .iter()
                                        .find(|p| p.plugin_id == plugin_id)
                                        .cloned()
                                    {
                                        this.toggle_plugin(target, *checked, window, cx);
                                    }
                                }
                            })),
                    ),
                )
                .child(actions);
            let ctx_entries =
                plugin_row_menu_entries(is_third_party, has_settings, reload_disabled);
            let row = if !ctx_entries.is_empty() {
                row.context_menu(move |menu, _, _| {
                    build_plugin_row_menu(
                        menu,
                        ctx_view.clone(),
                        ctx_id.clone(),
                        ctx_name.clone(),
                        &ctx_entries,
                        ctx_labels.clone(),
                    )
                })
                .into_any_element()
            } else {
                row.into_any_element()
            };

            let row_frame = div()
                .w_full()
                .border_x_1()
                .border_color(border)
                .when(!is_last && !is_revealed, |this| this.border_b_1())
                .when(is_last, |this| {
                    this.border_b_1().rounded_b(radius_lg).overflow_hidden()
                })
                .child(row);
            scroll_children.push(
                div()
                    .w_full()
                    .px_6()
                    .when(is_last, |this| this.pb_6())
                    .child(row_frame)
                    .into_any_element(),
            );
        }

        if self.plugins.pending_reveal_scroll {
            if let Some(ix) = reveal_scroll_index {
                self.plugins.scroll_handle.scroll_to_item(ix);
            }
            self.plugins.pending_reveal_scroll = false;
        }

        v_flex()
            .size_full()
            .min_h_0()
            .child(header)
            .child(
                v_flex()
                    .id("settings-plugins-scroll")
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .overflow_y_scroll()
                    .track_scroll(&self.plugins.scroll_handle)
                    .vertical_scrollbar(&self.plugins.scroll_handle)
                    .children(scroll_children),
            )
            .into_any_element()
    }

    /// 第三方插件脚本设置页。
    pub(super) fn render_plugin_settings(&self, cx: &mut Context<Self>) -> AnyElement {
        let muted = cx.theme().muted_foreground;
        let fg = cx.theme().foreground;
        let mono = cx.theme().mono_font_family.clone();
        let Some(state) = self.plugin_settings() else {
            return div()
                .p_6()
                .text_sm()
                .text_color(muted)
                .child(self.tr("settings.thirdPartyPlugins.noSettings"))
                .into_any_element();
        };
        let back_btn = Button::new("plugin-settings-back")
            .icon(IconName::ArrowLeft)
            .tooltip(self.tr("common.back"))
            .outline()
            .small()
            .on_click(cx.listener(|this, _, _, cx| this.close_plugin_settings(cx)))
            .into_any_element();
        let title_content = h_flex()
            .min_w_0()
            .items_baseline()
            .gap_2p5()
            .child(
                div()
                    .min_w_0()
                    .truncate()
                    .text_lg()
                    .font_semibold()
                    .text_color(fg)
                    .child(state.name.clone()),
            )
            .child(
                div()
                    .flex_shrink_0()
                    .font_family(mono)
                    .text_xs()
                    .text_color(muted)
                    .child(state.plugin_id.clone()),
            )
            .into_any_element();
        let header = chrome::render_page_header_with(
            Some(back_btn),
            title_content,
            None,
            None,
            None,
            true,
            cx,
        );

        if let Some(view) = &state.view {
            return v_flex()
                .size_full()
                .min_h_0()
                .child(header)
                .child(
                    div()
                        .flex_1()
                        .min_h_0()
                        .p_5()
                        .overflow_y_scrollbar()
                        .child(view.view.clone()),
                )
                .into_any_element();
        }

        let err_detail = state
            .error
            .clone()
            .unwrap_or_else(|| self.tr("settings.thirdPartyPlugins.settingsLoadFailed"));
        let copy_err = err_detail.clone();
        v_flex()
            .size_full()
            .min_h_0()
            .child(header)
            .child(
                v_flex()
                    .px_6()
                    .py_5()
                    .gap_3()
                    .max_w(rems(42.))
                    .child(
                        Alert::error("plugin-settings-load-error", err_detail)
                            .title(self.tr("settings.thirdPartyPlugins.settingsLoadFailed")),
                    )
                    .child(
                        h_flex()
                            .gap_2()
                            .child(
                                Button::new("plugin-settings-copy-error")
                                    .icon(IconName::Copy)
                                    .label(
                                        self.tr(
                                            "settings.thirdPartyPlugins.errorActionCopyDetails",
                                        ),
                                    )
                                    .outline()
                                    .small()
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        this.copy_text_with_toast(
                                            &copy_err,
                                            "error.copied",
                                            window,
                                            cx,
                                        );
                                    })),
                            )
                            .child(
                                Button::new("plugin-settings-error-back")
                                    .label(
                                        self.tr(
                                            "settings.thirdPartyPlugins.errorActionBackToPlugins",
                                        ),
                                    )
                                    .outline()
                                    .small()
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.close_plugin_settings(cx);
                                    })),
                            ),
                    ),
            )
            .into_any_element()
    }
}

/// 从 `ConfigManager` 读取并反序列化强类型 `SmartTriggerSettings`；缺失或格式异常时回退默认全启用态。
///
/// 参数：`config` - 配置管理器。
/// 返回：解析后的 `SmartTriggerSettings`。
fn load_smart_trigger_settings(config: &ConfigManager) -> SmartTriggerSettings {
    config
        .get_settings(SMART_TRIGGER_CONFIG_ID)
        .and_then(|value| serde_json::from_value::<SmartTriggerSettings>(value).ok())
        .unwrap_or_default()
}

/// 将 `canonicalize()` 产出的 Windows 扩展前缀路径（`\\?\` / `\\?\UNC\`）还原为标准打开路径。
///
/// 参数：`path` - 经目录边界校验后的日志文件路径。
/// 返回：适合传入 `shell_open(OpenTarget::File(..))` 的路径字符串。
fn normalize_open_log_path(path: &Path) -> String {
    let raw = path.to_string_lossy();
    if let Some(unc) = raw.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{unc}")
    } else if let Some(local) = raw.strip_prefix(r"\\?\") {
        local.to_string()
    } else {
        raw.into_owned()
    }
}

/// 按插件运行态构造语义色状态徽章（`Crashed`/`Error` 用 `danger`，`Starting` 用 `warning`）。
pub(super) fn plugin_state_tag(
    is_third_party: bool,
    state: &PluginRuntimeState,
    enabled: bool,
    label: String,
) -> Tag {
    if !is_third_party {
        return if enabled {
            Tag::success().outline().small().child(label)
        } else {
            Tag::secondary().outline().small().child(label)
        };
    }
    match state {
        PluginRuntimeState::Crashed | PluginRuntimeState::Error => {
            Tag::danger().small().child(label)
        }
        PluginRuntimeState::Starting => Tag::warning().small().child(label),
        PluginRuntimeState::Running => Tag::success().outline().small().child(label),
        PluginRuntimeState::Stopped
        | PluginRuntimeState::Disabled
        | PluginRuntimeState::Unknown => Tag::secondary().outline().small().child(label),
    }
}

/// 仅在异常或需要关注的状态下构造语义色状态徽章（健康运行/启用态返回 `None`，保持徽章稀缺）。
///
/// 参数：`is_third_party` - 是否为第三方插件；`state` - 运行状态；`enabled` - 启用态；`label` - 本地化标签。
/// 返回：需要提示时返回 `Some(Tag)`，健康态返回 `None`。
fn scarce_plugin_state_tag(
    is_third_party: bool,
    state: &PluginRuntimeState,
    enabled: bool,
    label: String,
) -> Option<Tag> {
    if !is_third_party {
        return (!enabled).then(|| plugin_state_tag(false, state, false, label));
    }
    match state {
        PluginRuntimeState::Running => None,
        _ => Some(plugin_state_tag(true, state, enabled, label)),
    }
}

/// 插件运行状态的本地化文案。
pub(super) fn plugin_state_label(state: &PluginRuntimeState, view: &SettingsShell) -> String {
    view.tr(match state {
        PluginRuntimeState::Starting => "settings.thirdPartyPlugins.stateStarting",
        PluginRuntimeState::Running => "settings.thirdPartyPlugins.stateRunning",
        PluginRuntimeState::Stopped => "settings.thirdPartyPlugins.stateStopped",
        PluginRuntimeState::Crashed => "settings.thirdPartyPlugins.stateCrashed",
        PluginRuntimeState::Disabled => "settings.thirdPartyPlugins.stateDisabled",
        PluginRuntimeState::Error => "settings.thirdPartyPlugins.stateError",
        PluginRuntimeState::Unknown => "settings.thirdPartyPlugins.stateUnknown",
    })
}

/// 渲染本地插件安装/覆盖升级确认对话框正文（元信息、升级提示、权限风险清单与脚本 UI 提示）。
///
/// 参数：`model` - 本地化后的预检展示模型；`view` - `SettingsShell` 弱引用（供安全打开外部主页链接）；
/// `cx` - GPUI 应用上下文（读取语义主题 token）。
/// 返回：可直接挂载为 `Dialog` 子节点的结构化元素。
pub(super) fn render_install_confirm_body(
    model: &InstallConfirmDialogModel,
    view: WeakEntity<SettingsShell>,
    cx: &App,
) -> AnyElement {
    let border = cx.theme().border;
    let muted = cx.theme().muted_foreground;
    let fg = cx.theme().foreground;
    let secondary = cx.theme().secondary;
    let danger = cx.theme().danger;
    let warning = cx.theme().warning;
    let info = cx.theme().info;
    let radius = cx.theme().radius;
    let radius_lg = cx.theme().radius_lg;
    let mono = cx.theme().mono_font_family.clone();

    let mut meta_rows = v_flex()
        .gap_1p5()
        .p_3()
        .rounded(radius_lg)
        .bg(secondary)
        .border_1()
        .border_color(border)
        .child(
            h_flex()
                .gap_2()
                .items_baseline()
                .child(
                    div()
                        .text_sm()
                        .font_semibold()
                        .text_color(fg)
                        .child(model.plugin_name.clone()),
                )
                .child(
                    div()
                        .font_family(mono.clone())
                        .text_xs()
                        .text_color(muted)
                        .child(format!("v{}", model.new_version)),
                ),
        )
        .when(!model.description.is_empty(), |this| {
            this.child(
                div()
                    .text_xs()
                    .text_color(muted)
                    .child(model.description.clone()),
            )
        })
        .child(render_confirm_meta_row(
            &model.label_plugin_id,
            div()
                .font_family(mono.clone())
                .text_xs()
                .text_color(fg)
                .child(model.plugin_id.clone())
                .into_any_element(),
            muted,
        ))
        .when(!model.author.is_empty(), |this| {
            this.child(render_confirm_meta_row(
                &model.label_author,
                div()
                    .text_xs()
                    .text_color(fg)
                    .child(model.author.clone())
                    .into_any_element(),
                muted,
            ))
        })
        .when(!model.components.is_empty(), |this| {
            this.child(render_confirm_meta_row(
                &model.label_components,
                div()
                    .text_xs()
                    .text_color(fg)
                    .child(model.components.join(" · "))
                    .into_any_element(),
                muted,
            ))
        });

    if let Some(homepage) = model.homepage.as_ref().filter(|u| !u.trim().is_empty()) {
        let trimmed = homepage.trim().to_string();
        let is_http = trimmed.starts_with("https://") || trimmed.starts_with("http://");
        let value_el = if is_http {
            let link_url = trimmed.clone();
            let view = view.clone();
            Link::new("plugin-install-confirm-homepage")
                .text_xs()
                .on_click(move |_, _, cx| {
                    let _ = view.update(cx, |this, _| this.open_url(&link_url));
                })
                .child(trimmed)
                .into_any_element()
        } else {
            div()
                .font_family(mono.clone())
                .text_xs()
                .text_color(muted)
                .child(trimmed)
                .into_any_element()
        };
        meta_rows = meta_rows.child(render_confirm_meta_row(
            &model.label_homepage,
            value_el,
            muted,
        ));
    }

    let mut body = v_flex().w_full().gap_3().child(meta_rows);

    if let Some(upgrade_hint) = &model.upgrade_hint {
        body = body.child(
            div()
                .px_3()
                .py_2()
                .rounded(radius)
                .border_1()
                .border_color(info)
                .text_xs()
                .text_color(fg)
                .child(upgrade_hint.clone()),
        );
    }

    let mut perm_section = v_flex().gap_2().child(
        div()
            .text_xs()
            .font_semibold()
            .text_color(fg)
            .child(model.label_permissions_title.clone()),
    );

    if model.permissions.is_empty() {
        perm_section = perm_section.child(
            div()
                .px_3()
                .py_2()
                .rounded(radius)
                .border_1()
                .border_color(border)
                .bg(secondary)
                .text_xs()
                .text_color(muted)
                .child(model.label_no_high_risk_permissions.clone()),
        );
    } else {
        let mut perm_list = v_flex().max_h_48().overflow_y_scrollbar().gap_1p5();
        for item in &model.permissions {
            let accent = match item.risk {
                PermissionRiskLevel::Critical => danger,
                PermissionRiskLevel::High => warning,
                PermissionRiskLevel::Medium => info,
            };
            let row_border = if item.risk == PermissionRiskLevel::Critical {
                danger
            } else {
                border
            };
            perm_list = perm_list.child(
                v_flex()
                    .gap_0p5()
                    .px_3()
                    .py_2()
                    .rounded(radius)
                    .border_1()
                    .border_color(row_border)
                    .child(
                        h_flex()
                            .gap_2()
                            .items_center()
                            .justify_between()
                            .child(
                                h_flex()
                                    .flex_1()
                                    .min_w_0()
                                    .gap_1p5()
                                    .items_center()
                                    .child(
                                        div()
                                            .size_1p5()
                                            .flex_shrink_0()
                                            .rounded_full_style(cx)
                                            .bg(accent),
                                    )
                                    .child(
                                        div()
                                            .text_xs()
                                            .font_medium()
                                            .text_color(fg)
                                            .child(item.name.clone()),
                                    ),
                            )
                            .child(
                                div()
                                    .flex_shrink_0()
                                    .text_xs()
                                    .font_semibold()
                                    .text_color(accent)
                                    .child(item.risk_label.clone()),
                            ),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(muted)
                            .child(item.description.clone()),
                    ),
            );
        }
        perm_section = perm_section.child(perm_list);
    }

    body = body.child(perm_section);

    if let Some((notice_title, notice_body)) = &model.script_ui_notice {
        body = body.child(
            v_flex()
                .gap_0p5()
                .px_3()
                .py_2()
                .rounded(radius)
                .border_1()
                .border_color(warning)
                .child(
                    div()
                        .text_xs()
                        .font_semibold()
                        .text_color(warning)
                        .child(notice_title.clone()),
                )
                .child(div().text_xs().text_color(muted).child(notice_body.clone())),
        );
    }

    body.into_any_element()
}

/// 根据结构化 `PluginManagerError` 变体直接映射用户可读摘要与修复建议文案 key（无字符串启发式匹配）。
///
/// 参数：`stage` - 失败阶段（预检或安装）；`source_kind` - 来源类型（zip 或目录）；`error` - 后端结构化错误。
/// 返回：`InstallErrorCopyKeys`。
fn classify_install_error(
    stage: PluginInstallErrorStage,
    source_kind: PluginInstallSourceKind,
    error: &PluginManagerError,
) -> InstallErrorCopyKeys {
    match error {
        PluginManagerError::MissingManifest(_) => match source_kind {
            PluginInstallSourceKind::Directory => InstallErrorCopyKeys {
                summary_key: "settings.thirdPartyPlugins.errorSummaryMissingManifestDir",
                hint_key: Some("settings.thirdPartyPlugins.errorHintMissingManifestDir"),
                placeholder: None,
            },
            PluginInstallSourceKind::Zip => InstallErrorCopyKeys {
                summary_key: "settings.thirdPartyPlugins.errorSummaryMissingManifestZip",
                hint_key: Some("settings.thirdPartyPlugins.errorHintMissingManifestZip"),
                placeholder: None,
            },
        },
        PluginManagerError::MissingExecutable { command } => InstallErrorCopyKeys {
            summary_key: "settings.thirdPartyPlugins.errorSummaryMissingExecutable",
            hint_key: Some("settings.thirdPartyPlugins.errorHintMissingExecutable"),
            placeholder: Some(("{command}", command.clone())),
        },
        PluginManagerError::FileNotFound(_) => InstallErrorCopyKeys {
            summary_key: "settings.thirdPartyPlugins.errorSummaryFileNotFound",
            hint_key: None,
            placeholder: None,
        },
        PluginManagerError::UnsupportedFormat(_) => InstallErrorCopyKeys {
            summary_key: "settings.thirdPartyPlugins.errorSummaryUnsupportedFormat",
            hint_key: Some("settings.thirdPartyPlugins.errorHintUnsupportedFormat"),
            placeholder: None,
        },
        PluginManagerError::AlreadyInstalled(id) => InstallErrorCopyKeys {
            summary_key: "settings.thirdPartyPlugins.errorSummaryAlreadyInstalled",
            hint_key: None,
            placeholder: Some(("{id}", id.clone())),
        },
        PluginManagerError::ComponentIdCollision(id) => InstallErrorCopyKeys {
            summary_key: "settings.thirdPartyPlugins.errorSummaryCollision",
            hint_key: None,
            placeholder: Some(("{id}", id.clone())),
        },
        PluginManagerError::InvalidPackage(_) => InstallErrorCopyKeys {
            summary_key: "settings.thirdPartyPlugins.errorSummaryInvalidPackage",
            hint_key: None,
            placeholder: None,
        },
        PluginManagerError::PluginNotFound(_) | PluginManagerError::Internal(_) => {
            InstallErrorCopyKeys {
                summary_key: match stage {
                    PluginInstallErrorStage::Inspect => {
                        "settings.thirdPartyPlugins.errorSummaryInspectGeneric"
                    }
                    PluginInstallErrorStage::Install => {
                        "settings.thirdPartyPlugins.errorSummaryInstallGeneric"
                    }
                },
                hint_key: None,
                placeholder: None,
            }
        }
    }
}

/// 渲染本地插件安装/预检错误诊断对话框正文（语义错误摘要、所选路径、修复建议与可复制技术详情）。
///
/// 参数：`model` - 已本地化的错误展示模型；`view` - `SettingsShell` 弱引用（供复制按钮调用剪贴板与成功提示）；
/// `cx` - GPUI 应用上下文（读取主题语义 token）。
/// 返回：可直接挂载为 `Dialog` 子节点的结构化元素。
fn render_install_error_body(
    model: &PluginInstallErrorDialogModel,
    view: WeakEntity<SettingsShell>,
    cx: &App,
) -> AnyElement {
    let border = cx.theme().border;
    let fg = cx.theme().foreground;
    let muted = cx.theme().muted_foreground;
    let secondary = cx.theme().secondary;
    let radius = cx.theme().radius;
    let mono = cx.theme().mono_font_family.clone();

    let source_icon = match model.source_kind {
        PluginInstallSourceKind::Zip => IconName::File,
        PluginInstallSourceKind::Directory => IconName::Folder,
    };
    let copy_payload = format!(
        "{}\n{}: {}\n{}: {}",
        model.summary,
        model.label_source,
        model.source_path,
        model.label_details,
        model.technical_detail
    );

    let mut body = v_flex()
        .w_full()
        .gap_3()
        .child(Alert::error(
            "plugin-install-error-summary",
            model.summary.clone(),
        ))
        .child(
            v_flex()
                .gap_1()
                .child(
                    div()
                        .text_xs()
                        .font_semibold()
                        .text_color(muted)
                        .child(model.label_source.clone()),
                )
                .child(
                    h_flex()
                        .gap_2()
                        .items_start()
                        .px_3()
                        .py_2()
                        .rounded(radius)
                        .bg(secondary)
                        .border_1()
                        .border_color(border)
                        .child(
                            Icon::new(source_icon)
                                .small()
                                .text_color(muted)
                                .mt_0p5()
                                .flex_shrink_0(),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .font_family(mono.clone())
                                .text_xs()
                                .text_color(fg)
                                .child(model.source_path.clone()),
                        ),
                ),
        );

    if let Some(hint) = &model.hint {
        body = body.child(
            div()
                .px_3()
                .py_2()
                .rounded(radius)
                .border_1()
                .border_color(border)
                .text_xs()
                .text_color(fg)
                .child(hint.clone()),
        );
    }

    body.child(
        v_flex()
            .gap_1p5()
            .p_3()
            .rounded(radius)
            .bg(secondary)
            .border_1()
            .border_color(border)
            .child(
                h_flex()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .child(
                        div()
                            .text_xs()
                            .font_semibold()
                            .text_color(muted)
                            .child(model.label_details.clone()),
                    )
                    .child(
                        Button::new("plugin-install-error-copy")
                            .icon(IconName::Copy)
                            .label(model.label_copy.clone())
                            .outline()
                            .xsmall()
                            .on_click(move |_, window, cx| {
                                let _ = view.update(cx, |this, cx| {
                                    this.copy_text_with_toast(
                                        &copy_payload,
                                        "error.copied",
                                        window,
                                        cx,
                                    );
                                });
                            }),
                    ),
            )
            .child(
                div()
                    .id("plugin-install-error-detail-scroll")
                    .max_h(rems(7.))
                    .overflow_y_scrollbar()
                    .font_family(mono)
                    .text_xs()
                    .text_color(muted)
                    .child(model.technical_detail.clone()),
            ),
    )
    .into_any_element()
}

/// 渲染安装确认对话框内单行键值对元信息。
fn render_confirm_meta_row(label: &str, value: AnyElement, muted: Hsla) -> AnyElement {
    h_flex()
        .gap_2()
        .items_baseline()
        .child(
            div()
                .w_20()
                .flex_shrink_0()
                .text_xs()
                .text_color(muted)
                .child(label.to_string()),
        )
        .child(div().flex_1().min_w_0().child(value))
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classify_install_error_maps_structured_variants_without_string_heuristics() {
        let missing_dir = classify_install_error(
            PluginInstallErrorStage::Inspect,
            PluginInstallSourceKind::Directory,
            &PluginManagerError::MissingManifest("source directory".into()),
        );
        assert_eq!(
            missing_dir.summary_key,
            "settings.thirdPartyPlugins.errorSummaryMissingManifestDir"
        );
        assert_eq!(
            missing_dir.hint_key,
            Some("settings.thirdPartyPlugins.errorHintMissingManifestDir")
        );

        let missing_zip = classify_install_error(
            PluginInstallErrorStage::Inspect,
            PluginInstallSourceKind::Zip,
            &PluginManagerError::MissingManifest("zip: a.zip".into()),
        );
        assert_eq!(
            missing_zip.summary_key,
            "settings.thirdPartyPlugins.errorSummaryMissingManifestZip"
        );
        assert_eq!(
            missing_zip.hint_key,
            Some("settings.thirdPartyPlugins.errorHintMissingManifestZip")
        );

        let missing_exe = classify_install_error(
            PluginInstallErrorStage::Inspect,
            PluginInstallSourceKind::Zip,
            &PluginManagerError::MissingExecutable {
                command: "./bin/panel-ui-demo.exe".into(),
            },
        );
        assert_eq!(
            missing_exe.summary_key,
            "settings.thirdPartyPlugins.errorSummaryMissingExecutable"
        );
        assert_eq!(
            missing_exe.hint_key,
            Some("settings.thirdPartyPlugins.errorHintMissingExecutable")
        );
        assert_eq!(
            missing_exe.placeholder,
            Some(("{command}", "./bin/panel-ui-demo.exe".into()))
        );

        let collision = classify_install_error(
            PluginInstallErrorStage::Install,
            PluginInstallSourceKind::Zip,
            &PluginManagerError::ComponentIdCollision("dup-comp".into()),
        );
        assert_eq!(
            collision.summary_key,
            "settings.thirdPartyPlugins.errorSummaryCollision"
        );
        assert_eq!(collision.placeholder, Some(("{id}", "dup-comp".into())));

        let invalid = classify_install_error(
            PluginInstallErrorStage::Inspect,
            PluginInstallSourceKind::Zip,
            &PluginManagerError::InvalidPackage("bad toml".into()),
        );
        assert_eq!(
            invalid.summary_key,
            "settings.thirdPartyPlugins.errorSummaryInvalidPackage"
        );

        let internal_install = classify_install_error(
            PluginInstallErrorStage::Install,
            PluginInstallSourceKind::Directory,
            &PluginManagerError::Internal("boom".into()),
        );
        assert_eq!(
            internal_install.summary_key,
            "settings.thirdPartyPlugins.errorSummaryInstallGeneric"
        );
    }

    #[test]
    fn plugin_logs_seq_drops_stale_loads_after_switch_or_close() {
        let mut page = PluginsPage::default();

        // 1. 打开插件 A 日志，随后立即切换到插件 B：A 的迟到回调必须被丢弃
        let seq_a = page.begin_logs_load("com.example.a");
        assert!(page.plugin_logs_loading);
        assert_eq!(
            page.plugin_logs,
            Some(("com.example.a".to_string(), String::new()))
        );

        let seq_b = page.begin_logs_load("com.example.b");
        assert_ne!(seq_a, seq_b);
        assert!(!page.finish_logs_load(seq_a, "com.example.a".into(), "stale A".into()));
        assert_eq!(
            page.plugin_logs,
            Some(("com.example.b".to_string(), String::new()))
        );
        assert!(page.plugin_logs_loading);

        assert!(page.finish_logs_load(seq_b, "com.example.b".into(), "fresh B".into()));
        assert!(!page.plugin_logs_loading);
        assert_eq!(
            page.plugin_logs,
            Some(("com.example.b".to_string(), "fresh B".to_string()))
        );

        // 2. 刷新同一插件 B 时保留当前内容直到新内容返回；关闭抽屉后迟到回调不得重新弹开抽屉
        let seq_b2 = page.begin_logs_load("com.example.b");
        assert_eq!(
            page.plugin_logs,
            Some(("com.example.b".to_string(), "fresh B".to_string()))
        );
        assert!(page.close_logs());
        assert!(page.plugin_logs.is_none());
        assert!(!page.plugin_logs_loading);
        assert!(!page.finish_logs_load(seq_b2, "com.example.b".into(), "late B".into()));
        assert!(page.plugin_logs.is_none());
    }

    #[test]
    fn normalize_open_log_path_strips_windows_extended_prefixes() {
        assert_eq!(
            normalize_open_log_path(Path::new(r"\\?\C:\Users\demo\logs\a.log")),
            r"C:\Users\demo\logs\a.log"
        );
        assert_eq!(
            normalize_open_log_path(Path::new(r"\\?\UNC\server\share\a.log")),
            r"\\server\share\a.log"
        );
        assert_eq!(
            normalize_open_log_path(Path::new("/var/log/hare/a.log")),
            "/var/log/hare/a.log"
        );
    }

    #[test]
    fn smart_trigger_settings_cache_reflects_disabled_plugins() {
        let mut page = PluginsPage::default();
        assert!(page.smart_trigger_settings.is_plugin_enabled("translator"));

        page.smart_trigger_settings
            .set_plugin_enabled("translator", false);
        assert!(!page.smart_trigger_settings.is_plugin_enabled("translator"));
        assert!(page.smart_trigger_settings.is_plugin_enabled("calculator"));

        // load_smart_trigger_settings 在未注册组件时回退默认全启用
        let dir = std::env::temp_dir().join(format!(
            "hare-plugins-smart-trigger-cache-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let cm = ConfigManager::new(dir.clone());
        let loaded = load_smart_trigger_settings(&cm);
        assert!(loaded.is_plugin_enabled("translator"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn make_test_plugin(id: &str, kind: PluginKind) -> PluginInfo {
        PluginInfo {
            plugin_id: id.to_string(),
            name: id.to_string(),
            version: "1.0.0".to_string(),
            description: String::new(),
            author: "Hare".to_string(),
            state: PluginRuntimeState::Running,
            enabled: true,
            kind,
            priority: 100,
            component_ids: Vec::new(),
            hotkey: None,
            icon: None,
            mode: PluginMode::Inline,
            match_rules: Vec::new(),
            diagnostics: None,
        }
    }

    #[test]
    fn plugin_logs_sheet_discards_stale_load_and_respects_escape_priority() {
        use super::super::shell::{
            EscapeWindowInputs, SettingsEscapeOutcome, escape_context_from_guards,
            resolve_settings_escape_action,
        };

        let mut page = PluginsPage::default();
        let seq_a = page.begin_logs_load("plugin-a");
        let seq_b = page.begin_logs_load("plugin-b");
        assert!(!page.finish_logs_load(seq_a, "plugin-a".into(), "stale A".into()));
        assert_eq!(
            page.plugin_logs,
            Some(("plugin-b".to_string(), String::new()))
        );
        assert!(page.finish_logs_load(seq_b, "plugin-b".into(), "fresh B".into()));
        assert_eq!(
            page.plugin_logs,
            Some(("plugin-b".to_string(), "fresh B".to_string()))
        );

        let guard = page.guard_state();
        assert_eq!(
            resolve_settings_escape_action(escape_context_from_guards(
                Page::Plugins,
                guard,
                false,
                EscapeWindowInputs {
                    has_dialog_or_sheet: true,
                    ..Default::default()
                },
            )),
            SettingsEscapeOutcome::BlockOverlay
        );
    }

    #[test]
    fn plugin_logs_sheet_guards_overlays_reentry_and_stale_close() {
        let mut page = PluginsPage::default();

        // (a) 存在无关活跃对话框或非日志 Sheet 时一律阻塞，不改动 plugin_logs 与会话令牌
        assert_eq!(
            page.prepare_logs_sheet_open(true, false),
            LogsSheetOpenAction::Blocked
        );
        assert_eq!(
            page.prepare_logs_sheet_open(false, true),
            LogsSheetOpenAction::Blocked
        );
        assert!(page.plugin_logs_sheet_session.is_none());
        assert!(page.plugin_logs.is_none());

        // 首次打开：分配 session_1 并启动 plugin-a 加载
        let session_1 = match page.prepare_logs_sheet_open(false, false) {
            LogsSheetOpenAction::OpenNewSheet(s) => s,
            other => panic!("expected OpenNewSheet, got {other:?}"),
        };
        let seq_a = page.begin_logs_load("plugin-a");
        assert_eq!(page.plugin_logs_sheet_session, Some(session_1));

        // 对话框覆盖在日志 Sheet 上方时也必须阻塞
        assert_eq!(
            page.prepare_logs_sheet_open(true, true),
            LogsSheetOpenAction::Blocked
        );

        // (b) 日志 Sheet 已打开时重入 plugin-b：原地复用并推进加载序号，丢弃 stale plugin-a
        assert_eq!(
            page.prepare_logs_sheet_open(false, true),
            LogsSheetOpenAction::ReuseOpenSheet
        );
        assert_eq!(page.plugin_logs_sheet_session, Some(session_1));
        let seq_b = page.begin_logs_load("plugin-b");
        assert!(!page.finish_logs_load(seq_a, "plugin-a".into(), "stale A".into()));
        assert_eq!(
            page.plugin_logs,
            Some(("plugin-b".to_string(), String::new()))
        );
        assert!(page.finish_logs_load(seq_b, "plugin-b".into(), "fresh B".into()));
        assert_eq!(
            page.plugin_logs,
            Some(("plugin-b".to_string(), "fresh B".to_string()))
        );

        // 模拟前一次 Sheet 未经 on_close 被外部关闭后重开新会话：旧 session_1 的迟到 on_close 必须被忽略
        let session_2 = match page.prepare_logs_sheet_open(false, false) {
            LogsSheetOpenAction::OpenNewSheet(s) => s,
            other => panic!("expected OpenNewSheet for session_2, got {other:?}"),
        };
        assert_ne!(session_1, session_2);
        let seq_c = page.begin_logs_load("plugin-c");
        assert!(!page.close_logs_for_session(session_1));
        assert_eq!(page.plugin_logs_sheet_session, Some(session_2));
        assert_eq!(
            page.plugin_logs,
            Some(("plugin-c".to_string(), String::new()))
        );
        assert!(page.plugin_logs_loading);

        // 命中当前会话的关闭回调清理状态，并丢弃在途读取
        assert!(page.close_logs_for_session(session_2));
        assert!(page.plugin_logs_sheet_session.is_none());
        assert!(page.plugin_logs.is_none());
        assert!(!page.plugin_logs_loading);
        assert!(!page.finish_logs_load(seq_c, "plugin-c".into(), "late C".into()));
        assert!(page.plugin_logs.is_none());
    }

    #[test]
    fn plugin_filter_matches_all_builtin_and_third_party() {
        let builtin = make_test_plugin("hare.translator", PluginKind::Builtin);
        let third_party = make_test_plugin("com.example.clip", PluginKind::ThirdParty);

        // 类别过滤
        assert!(matches_plugin_filter(
            &builtin,
            PluginKindFilter::All,
            "",
            "翻译",
            "快速翻译"
        ));
        assert!(matches_plugin_filter(
            &builtin,
            PluginKindFilter::Builtin,
            "",
            "翻译",
            "快速翻译"
        ));
        assert!(!matches_plugin_filter(
            &builtin,
            PluginKindFilter::ThirdParty,
            "",
            "翻译",
            "快速翻译"
        ));
        assert!(!matches_plugin_filter(
            &third_party,
            PluginKindFilter::Builtin,
            "",
            "Clipboard Pro",
            "Manage clipboard history"
        ));
        assert!(matches_plugin_filter(
            &third_party,
            PluginKindFilter::ThirdParty,
            "",
            "Clipboard Pro",
            "Manage clipboard history"
        ));

        // 大小写不敏感匹配：显示名、描述、plugin_id
        assert!(matches_plugin_filter(
            &third_party,
            PluginKindFilter::All,
            "CLIPBOARD",
            "Clipboard Pro",
            "History tool"
        ));
        assert!(matches_plugin_filter(
            &third_party,
            PluginKindFilter::ThirdParty,
            "HISTORY",
            "Clipboard Pro",
            "Manage clipboard history"
        ));
        assert!(matches_plugin_filter(
            &builtin,
            PluginKindFilter::Builtin,
            "HARE.TRANS",
            "翻译",
            "快速翻译"
        ));
        assert!(!matches_plugin_filter(
            &builtin,
            PluginKindFilter::Builtin,
            "nonexistent",
            "翻译",
            "快速翻译"
        ));
    }

    #[test]
    fn plugin_row_menu_entries_restrict_diagnostics_and_lifecycle_to_third_party() {
        use super::{PluginRowMenuEntry, plugin_row_menu_entries};

        // 内置插件无设置时无任何行菜单项（也不展示日志/诊断、重载、卸载）。
        assert!(plugin_row_menu_entries(false, false, false).is_empty());
        assert!(plugin_row_menu_entries(false, false, true).is_empty());

        // 内置插件有设置时右键菜单仅包含单个「配置」项。
        assert_eq!(
            plugin_row_menu_entries(false, true, false),
            vec![PluginRowMenuEntry::Configure]
        );

        // 第三方插件保留日志与诊断、重载（按禁用态置灰）与卸载，不包含重复的「配置」项。
        assert_eq!(
            plugin_row_menu_entries(true, true, false),
            vec![
                PluginRowMenuEntry::LogsAndDiag,
                PluginRowMenuEntry::Reload { disabled: false },
                PluginRowMenuEntry::Separator,
                PluginRowMenuEntry::Uninstall,
            ]
        );
        assert_eq!(
            plugin_row_menu_entries(true, false, true),
            vec![
                PluginRowMenuEntry::LogsAndDiag,
                PluginRowMenuEntry::Reload { disabled: true },
                PluginRowMenuEntry::Separator,
                PluginRowMenuEntry::Uninstall,
            ]
        );
    }
}
