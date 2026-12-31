//! 搜索主窗口的 GPUI 渲染（纯墨灰阶 × 朱砂红，统一 G1 圆角外廓与同心 Token 标尺，支持 `appearance-config` 独立配色与背景图）。

use std::ops::Range;

use gpui_kit::component::input::Input;
use gpui_kit::component::progress::Progress;
use gpui_kit::component::spinner::Spinner;
use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::component::{
    ActiveTheme as _, Icon, IconName, Sizable as _, Size, ThemeStyled as _, h_flex, v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, DispatchPhase, ElementId, FontWeight, HighlightStyle, Hsla, ImageSource,
    InteractiveElement, IntoElement, MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent,
    ObjectFit, ParentElement, Pixels, Render, SharedString, StatefulInteractiveElement as _,
    Styled, StyledImage as _, StyledText, TestSupportExt as _, Window, WindowControlArea, canvas,
    div, img, px, relative, uniform_list,
};

use hare_core::core::config::exclusion_settings::ExclusionKind;
use hare_core::state::app_state::AppState;
use hare_core::updater::{
    InstallKind, UpdateFailureStage, UpdateSource, UpdateState, format_byte_size,
};

use crate::builtin_icons::{
    BuiltinCommandIcon, BuiltinIconTone, BuiltinPluginIcon, FILE_SEARCH_SVG, GENERIC_PLUGIN_SVG,
    MINI_GEAR_SVG, tinted_badge_alphas,
};
use crate::corner::{LauncherFrameGeometry, launcher_frame_for_window, launcher_row_radius};
use crate::platform;

use super::Mode;
use super::drag::should_arm_input_slot_drag;
use super::input::format_shortcut_for_display;
use super::metrics::INLINE_UPDATE_STRIP_HEIGHT;
use super::model::{
    ActionInfo, FileSearchIcon, PanelInputMatch, ParamState, PluginSettingsIconBase,
    SYNTAX_FILTER_SVG, SearchItem, SearchItemIcon, actionable_result_count,
    truncate_left_with_highlights,
};
use super::translator::render_translator_panel;
use super::view::{SearchView, tr};

/// 窗口外沿到候选列表行边界的物理间距（1px 外框 + 6px 列表内边距），用于同心圆角派生。
const RESULTS_ROW_OUTER_INSET: Pixels = px(7.0);

/// 搜索栏更新胶囊的向上箭头矢量 SVG（24×24 Lucide `arrow-up` 风格，`currentColor` 自动适配主题）。
const UPDATE_ARROW_UP_SVG: &[u8] = br#"<svg xmlns="http://www.w3.org/2000/svg" width="24" height="24" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2.2" stroke-linecap="round" stroke-linejoin="round"><path d="m5 12 7-7 7 7"/><path d="M12 19V5"/></svg>"#;

/// 搜索栏、底沿进度线与紧凑内联条的版本更新纯展示投影（由后端 `UpdateState` 与会话忽略版本号实时派生）。
///
/// 仅限 `app/src/search/` 渲染与单元测试使用，不持久化且不复制后端状态机权威。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum SearchUpdateBadge {
    /// 检测到可升级的新稳定版（安装版一键就地下载安装，便携/Linux 展开紧凑引导条）。
    Available {
        /// 规范化语义版本号（不含 `v` 前缀，如 `0.2.1`）。
        version: String,
        /// 当前运行形态与清单资产是否支持就地自动下载安装。
        can_auto_install: bool,
        /// 发布页受信任链接。
        release_url: String,
    },
    /// 正在后台流式下载安装包（支持就地取消下载，实时反映进度与字节数）。
    Downloading {
        /// 目标版本号（不含 `v` 前缀）。
        version: String,
        /// 当前实际传输的分发源。
        active_source: UpdateSource,
        /// 已下载字节数。
        downloaded_bytes: u64,
        /// 预期总字节数（可选）。
        total_bytes: Option<u64>,
        /// 已下载百分比（`0..=100`；总字节未知时为 `None`）。
        percent: Option<u8>,
    },
    /// 安装包已就绪并正在等待系统权限确认或交接安装程序（不可取消或忽略）。
    Installing {
        /// 目标版本号（不含 `v` 前缀）。
        version: String,
    },
    /// 下载或启动/完成安装失败，支持在搜索栏下方展开紧凑内联错误条展示原因与就地重试。
    Failed {
        /// 失败阶段（下载失败或安装失败）。
        stage: UpdateFailureStage,
        /// 可读失败原因。
        message: String,
        /// 目标版本号（不含 `v` 前缀）。
        version: String,
        /// 受信任发布页链接（供手动下载，缺失或被净化时为 `None`）。
        release_url: Option<String>,
        /// 是否支持直接就地重新下载并安装。
        can_retry_install: bool,
    },
    /// 刚升级并重启核验成功的绿色一次性反馈态。
    JustUpdated {
        /// 当前已生效的新版本号（不含 `v` 前缀）。
        version: String,
        /// 目标版本发布页链接（可选）。
        release_url: Option<String>,
    },
}

impl SearchUpdateBadge {
    /// 读取当前投影对应的版本号（不含 `v` 前缀）。
    fn version(&self) -> &str {
        match self {
            Self::Available { version, .. }
            | Self::Downloading { version, .. }
            | Self::Installing { version }
            | Self::Failed { version, .. }
            | Self::JustUpdated { version, .. } => version,
        }
    }
}

/// 根据后端 `UpdateState` 单一权威快照、当前发行形态与会话忽略版本号，派生搜索窗应展示的更新提示投影。
///
/// 参数：`state` - 后端 `UpdateManager::snapshot()` 状态快照；`install_kind` - 当前发行形态；
///       `dismissed_version` - 本次会话已忽略的版本号。
/// 返回：需要提示时返回 `Some(SearchUpdateBadge)`，无可用更新或已被同版本忽略时返回 `None`。
fn project_search_update_badge(
    state: &UpdateState,
    install_kind: InstallKind,
    dismissed_version: Option<&str>,
) -> Option<SearchUpdateBadge> {
    match state {
        UpdateState::Idle
        | UpdateState::Checking
        | UpdateState::UpToDate { .. }
        | UpdateState::Failed { release: None, .. } => None,
        UpdateState::Available(release) => {
            if dismissed_version == Some(release.version.as_str()) {
                None
            } else {
                Some(SearchUpdateBadge::Available {
                    version: release.version.clone(),
                    can_auto_install: install_kind.supports_auto_install()
                        && release.installer_asset.is_some(),
                    release_url: release.release_url.clone(),
                })
            }
        }
        UpdateState::Downloading {
            release,
            active_source,
            downloaded_bytes,
            total_bytes,
        } => {
            let percent = total_bytes
                .filter(|&total| total > 0)
                .map(|total| (downloaded_bytes.saturating_mul(100) / total).min(100) as u8);
            Some(SearchUpdateBadge::Downloading {
                version: release.version.clone(),
                active_source: *active_source,
                downloaded_bytes: *downloaded_bytes,
                total_bytes: *total_bytes,
                percent,
            })
        }
        UpdateState::Installing { release } => Some(SearchUpdateBadge::Installing {
            version: release.version.clone(),
        }),
        UpdateState::Failed {
            stage,
            message,
            release: Some(release),
        } => {
            if dismissed_version == Some(release.version.as_str()) {
                None
            } else {
                let release_url =
                    (!release.release_url.is_empty()).then(|| release.release_url.clone());
                let can_retry_install = *stage != UpdateFailureStage::Check
                    && install_kind.supports_auto_install()
                    && release.installer_asset.is_some();
                Some(SearchUpdateBadge::Failed {
                    stage: *stage,
                    message: message.clone(),
                    version: release.version.clone(),
                    release_url,
                    can_retry_install,
                })
            }
        }
        UpdateState::JustUpdated {
            version,
            release_url,
            ..
        } => Some(SearchUpdateBadge::JustUpdated {
            version: version.clone(),
            release_url: release_url.clone(),
        }),
    }
}

/// 计算搜索栏右端与底栏设置入口的更新提示呈现位（两者互斥，保证单一视觉焦点且不干扰输入）。
///
/// 参数：`badge` - 当前更新投影；`mode` - 搜索窗当前模式；`has_exclude` - 是否打开排除面板；
///       `has_status` - 是否正在展示错误状态文本；`query_empty` - 搜索框输入是否为空。
/// 返回：`(是否展示搜索栏胶囊, 是否展示底栏设置提示圆点)`。
fn resolve_update_prompt_slots(
    badge: Option<&SearchUpdateBadge>,
    mode: Mode,
    has_exclude: bool,
    has_status: bool,
    query_empty: bool,
) -> (bool, bool) {
    let Some(badge) = badge else {
        return (false, false);
    };
    if mode != Mode::Search || has_exclude {
        return (false, false);
    }
    if query_empty && !has_status {
        (true, false)
    } else if matches!(badge, SearchUpdateBadge::JustUpdated { .. }) {
        (false, false)
    } else {
        (false, true)
    }
}

/// 判断搜索栏底沿 2px 贯穿进度/错误细线是否应展示（即使用户键入查询词仍持续可见）。
///
/// 参数：`badge` - 当前更新投影；`mode` - 搜索窗模式；`has_exclude` - 是否打开排除面板。
/// 返回：处于 `Downloading` / `Installing` / `Failed` 且在搜索模式非排除态时返回 `true`。
pub(super) fn should_show_update_progress_bar(
    badge: Option<&SearchUpdateBadge>,
    mode: Mode,
    has_exclude: bool,
) -> bool {
    mode == Mode::Search
        && !has_exclude
        && matches!(
            badge,
            Some(
                SearchUpdateBadge::Downloading { .. }
                    | SearchUpdateBadge::Installing { .. }
                    | SearchUpdateBadge::Failed { .. }
            )
        )
}

/// 判断搜索栏下方紧凑内联更新条是否应展开渲染（仅用于失败报错重试与非自动安装形态引导）。
///
/// 参数：`expanded` - 内联条展开标志；`badge` - 当前更新投影；`mode` - 搜索窗模式；
///       `has_exclude` - 是否打开排除面板；`query_empty` - 输入框是否为空。
/// 返回：满足展开条件且处于失败或非自动安装可用态时返回 `true`。
pub(super) fn should_show_inline_update_strip(
    expanded: bool,
    badge: Option<&SearchUpdateBadge>,
    mode: Mode,
    has_exclude: bool,
    query_empty: bool,
) -> bool {
    expanded
        && mode == Mode::Search
        && !has_exclude
        && query_empty
        && matches!(
            badge,
            Some(
                SearchUpdateBadge::Failed { .. }
                    | SearchUpdateBadge::Available {
                        can_auto_install: false,
                        ..
                    }
            )
        )
}

impl Render for SearchView {
    fn render(
        &mut self,
        window: &mut Window,
        cx: &mut gpui_kit::Context<Self>,
    ) -> impl IntoElement {
        let palette = self.palette;
        let immersive = self.mode == Mode::PluginImmersive;
        let collapsed = self.is_collapsed();
        let frame = launcher_frame_for_window(
            window,
            cx,
            self.supports_alpha_compositing,
            self.metrics.corner_radius,
        );
        let row_radius = launcher_row_radius(
            frame.effective_radius,
            RESULTS_ROW_OUTER_INSET,
            cx.theme().radius,
        );

        let update_badge = self.current_update_badge();
        let show_update_strip = should_show_inline_update_strip(
            self.update_strip_expanded,
            update_badge.as_ref(),
            self.mode,
            self.exclude.is_some(),
            self.query.is_empty(),
        );
        let bg_fit = self.metrics.bg_object_fit();
        let bg_opacity = self.metrics.bg_opacity;
        let track_drag_events = self.drag_enabled || self.needs_drag_pointer_tracking();
        let drag_view = cx.weak_entity();

        div()
            .id("search-root")
            .track_focus(&self.focus_handle)
            .relative()
            .flex()
            .flex_col()
            .size_full()
            .overflow_hidden()
            .bg(palette.bg_primary)
            .rounded_tl(frame.outer_radii.top_left)
            .rounded_tr(frame.outer_radii.top_right)
            .rounded_bl(frame.outer_radii.bottom_left)
            .rounded_br(frame.outer_radii.bottom_right)
            .when(frame.draws_own_border, |this| {
                this.border_1().border_color(palette.border)
            })
            .text_color(palette.text_primary)
            .capture_key_down(cx.listener(Self::handle_key))
            .when(track_drag_events, |this| {
                this.child(
                    canvas(
                        |_, _, _| (),
                        move |_bounds, (), window, _| {
                            // 注册无悬停门控的窗口级指针捕获监听，避免 X11 快速拖离 60px 搜索栏或 4px 起手越界时停滞。
                            let move_view = drag_view.clone();
                            window.on_mouse_event(
                                move |event: &MouseMoveEvent, phase, window, cx| {
                                    if phase != DispatchPhase::Capture {
                                        return;
                                    }
                                    let Some(entity) = move_view.upgrade() else {
                                        return;
                                    };
                                    if !entity.read(cx).needs_drag_pointer_tracking() {
                                        return;
                                    }
                                    let stop = entity.update(cx, |this, cx| {
                                        this.handle_drag_mouse_move(event, window, cx)
                                    });
                                    if stop {
                                        cx.stop_propagation();
                                    }
                                },
                            );

                            let up_view = drag_view;
                            window.on_mouse_event(
                                move |event: &MouseUpEvent, phase, window, cx| {
                                    if phase != DispatchPhase::Capture
                                        || event.button != MouseButton::Left
                                    {
                                        return;
                                    }
                                    let Some(entity) = up_view.upgrade() else {
                                        return;
                                    };
                                    if !entity.read(cx).needs_drag_pointer_tracking() {
                                        return;
                                    }
                                    entity.update(cx, |this, cx| {
                                        this.handle_drag_mouse_up(event, window, cx);
                                    });
                                },
                            );
                        },
                    )
                    .absolute()
                    .inset_0()
                    .size_full(),
                )
            })
            .when_some(self.bg_image.clone(), move |this, image| {
                this.child(
                    img(ImageSource::Image(image))
                        .absolute()
                        .inset_0()
                        .rounded_tl(frame.inner_radii.top_left)
                        .rounded_tr(frame.inner_radii.top_right)
                        .rounded_bl(frame.inner_radii.bottom_left)
                        .rounded_br(frame.inner_radii.bottom_right)
                        .object_fit(bg_fit)
                        .opacity(bg_opacity),
                )
            })
            .child(
                v_flex()
                    .relative()
                    .size_full()
                    .min_h_0()
                    .when(immersive, |this| {
                        this.child(self.render_immersive(frame, cx))
                    })
                    .when(!immersive, |this| {
                        this.child(self.render_search_bar(
                            !collapsed || show_update_strip,
                            window,
                            cx,
                        ))
                        .when_some(
                            show_update_strip.then_some(update_badge).flatten(),
                            |this, badge| {
                                this.child(self.render_inline_update_strip(
                                    badge, collapsed, frame, window, cx,
                                ))
                            },
                        )
                        .when(!collapsed, |this| {
                            this.child(self.render_body(frame, row_radius, cx))
                                .child(self.render_footer(frame, window, cx))
                        })
                    }),
            )
    }
}

impl SearchView {
    /// 顶部输入区：搜索图标、触发词或锁入插件胶囊、精确垂直居中无框输入框、错误或等宽计数。
    fn render_search_bar(
        &self,
        has_body: bool,
        window: &Window,
        cx: &mut gpui_kit::Context<Self>,
    ) -> AnyElement {
        let palette = self.palette;
        let search_font = self.metrics.search_bar_font_family.clone();
        let font_size = self.metrics.search_bar_font_size;
        let line_height = self.metrics.search_bar_line_height;
        let drag_enabled = self.drag_window_enabled();
        let hit_test_drag = drag_enabled && platform::supports_hit_test_drag(window);
        let non_hit_test_drag = drag_enabled && !hit_test_drag;
        let inline_capsule = (self.mode == Mode::InlineParam)
            .then(|| self.inline.as_ref().map(|s| s.trigger_keyword.clone()))
            .flatten()
            .filter(|s| !s.is_empty())
            .map(|label| (label, false));
        let locked_capsule = (inline_capsule.is_none() && self.mode != Mode::PluginImmersive)
            .then(|| match self.panel_input_match.as_ref() {
                Some(PanelInputMatch::Locked { plugin_name }) => {
                    let label = tr(&self.state, plugin_name);
                    (!label.is_empty()).then_some((label, true))
                }
                _ => None,
            })
            .flatten();
        let active_capsule = inline_capsule.or(locked_capsule);
        let update_badge = self.current_update_badge();
        let (show_update_pill, _) = resolve_update_prompt_slots(
            update_badge.as_ref(),
            self.mode,
            self.exclude.is_some(),
            self.status.is_some(),
            self.query.is_empty(),
        );
        let show_progress_bar = should_show_update_progress_bar(
            update_badge.as_ref(),
            self.mode,
            self.exclude.is_some(),
        );
        let progress_badge = show_progress_bar.then(|| update_badge.clone()).flatten();
        let actionable_count = actionable_result_count(&self.results);
        let count_text = (self.mode == Mode::Search
            && self.exclude.is_none()
            && actionable_count > 0
            && self.status.is_none()
            && !show_update_pill)
            .then(|| actionable_count.to_string());

        let search_input = gpui_kit::Styled::h(
            Input::new(&self.input)
                .appearance(false)
                .cleanable(false)
                .text_size(px(font_size))
                .line_height(px(line_height))
                .text_color(palette.text_primary)
                .px_0()
                .py_0()
                .w_full(),
            px(line_height),
        );

        h_flex()
            .relative()
            .h(px(self.metrics.search_bar_height))
            .flex_shrink_0()
            .px(px(16.0))
            .gap(px(12.0))
            .items_center()
            .when(has_body, |this| {
                this.border_b_1().border_color(palette.border)
            })
            .map(|this| {
                apply_drag_zone(
                    this,
                    drag_enabled,
                    hit_test_drag,
                    non_hit_test_drag,
                    false,
                    cx,
                )
            })
            .child(
                div()
                    .id("search-bar-leading-icon")
                    .flex_shrink_0()
                    .flex()
                    .items_center()
                    .justify_center()
                    .size(px(20.0))
                    .text_color(palette.text_secondary)
                    .map(|this| {
                        apply_drag_zone(
                            this,
                            drag_enabled,
                            hit_test_drag,
                            non_hit_test_drag,
                            true,
                            cx,
                        )
                    })
                    .when(!drag_enabled, |this| {
                        this.on_mouse_down(
                            MouseButton::Left,
                            cx.listener(|this, _, window, cx| {
                                this.focus_input(window, cx);
                            }),
                        )
                    })
                    .child(Icon::new(IconName::Search).size(px(16.0))),
            )
            .when_some(active_capsule, |this, (label, is_locked)| {
                let capsule_radius = cx.theme().radius_tokens().sm;
                this.child(
                    div()
                        .id("search-bar-capsule")
                        .flex_shrink_0()
                        .px(px(7.0))
                        .py(px(3.0))
                        .rounded(capsule_radius)
                        .bg(palette.bg_secondary)
                        .border_1()
                        .border_color(palette.border)
                        .when(!is_locked, |this| this.font_family("Consolas"))
                        .text_size(px(12.0))
                        .text_color(palette.text_primary)
                        .when(hit_test_drag, |this| this.occlude())
                        .when(drag_enabled && !is_locked, |this| this.cursor_default())
                        .when(non_hit_test_drag && !is_locked, |this| {
                            this.on_mouse_down(MouseButton::Left, |_, _, cx| {
                                cx.stop_propagation();
                            })
                        })
                        .when(is_locked, |this| {
                            this.cursor_pointer()
                                .hover(move |style| style.bg(palette.hover_bg))
                                .on_mouse_down(
                                    MouseButton::Left,
                                    cx.listener(|this, _, window, cx| {
                                        this.exit_plugin_panel(window, cx);
                                        if this.drag_enabled {
                                            cx.stop_propagation();
                                        }
                                    }),
                                )
                        })
                        .child(label),
                )
            })
            .child(
                div()
                    .id("search-bar-input-slot")
                    .flex_1()
                    .min_w_0()
                    .h_full()
                    .flex()
                    .items_center()
                    .text_color(palette.text_primary)
                    .when(!search_font.is_empty(), |this| {
                        this.font_family(search_font)
                    })
                    .when(hit_test_drag, |this| this.occlude())
                    .capture_any_mouse_down(cx.listener(
                        |this, event: &MouseDownEvent, window, cx| {
                            if this.drag_enabled
                                && event.button == MouseButton::Left
                                && event.modifiers.alt
                            {
                                this.begin_window_drag(window, cx);
                                cx.stop_propagation();
                            }
                        },
                    ))
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, event: &MouseDownEvent, window, cx| {
                            if should_arm_input_slot_drag(
                                this.drag_enabled,
                                &this.query,
                                event.modifiers.alt,
                            ) {
                                if event.modifiers.alt {
                                    this.begin_window_drag(window, cx);
                                } else {
                                    this.pending_drag_origin = Some((
                                        f32::from(event.position.x),
                                        f32::from(event.position.y),
                                    ));
                                    this.focus_input(window, cx);
                                }
                            } else {
                                this.focus_input(window, cx);
                            }
                            if this.drag_enabled {
                                cx.stop_propagation();
                            }
                        }),
                    )
                    .child(search_input),
            )
            .when_some(self.status.clone(), |this, status| {
                this.child(
                    div()
                        .max_w(px(240.0))
                        .truncate()
                        .text_size(px(12.0))
                        .text_color(palette.danger)
                        .child(status),
                )
            })
            .when(
                self.status.is_none()
                    && self
                        .panel
                        .as_ref()
                        .is_some_and(|panel| panel.panel_type.starts_with("third-party:"))
                    && self.panel_loading(),
                |this| {
                    this.child(
                        div()
                            .id("search-bar-plugin-loading")
                            .flex_shrink_0()
                            .text_color(palette.text_secondary)
                            .child(Spinner::new().small()),
                    )
                },
            )
            .when_some(
                show_update_pill.then_some(update_badge).flatten(),
                |this, badge| {
                    this.child(self.render_search_bar_update_pill(
                        badge,
                        drag_enabled,
                        hit_test_drag,
                        non_hit_test_drag,
                        cx,
                    ))
                },
            )
            .when_some(count_text, |this, count| {
                this.child(
                    div()
                        .id("search-bar-count")
                        .flex_shrink_0()
                        .font_family("Consolas")
                        .text_size(px(11.5))
                        .text_color(palette.text_secondary)
                        .map(|this| {
                            apply_drag_zone(
                                this,
                                drag_enabled,
                                hit_test_drag,
                                non_hit_test_drag,
                                true,
                                cx,
                            )
                        })
                        .child(count),
                )
            })
            .when_some(progress_badge, |this, badge| {
                this.child(self.render_search_bar_progress_line(&badge))
            })
            .into_any_element()
    }

    /// 读取当前后端更新快照并派生搜索窗展示投影（单一权威直读，不复制状态）。
    pub(super) fn current_update_badge(&self) -> Option<SearchUpdateBadge> {
        let updater = self.state.updater();
        let snapshot = updater.snapshot();
        project_search_update_badge(
            &snapshot,
            updater.install_kind(),
            self.dismissed_update_version.as_deref(),
        )
    }

    /// 将后端分发源枚举转换为本地化短名称（供下载悬浮提示使用）。
    fn update_source_label(&self, source: UpdateSource) -> String {
        let key = match source {
            UpdateSource::Github => "settings.aboutPage.updateSourceGithub",
            UpdateSource::Cnb => "settings.aboutPage.updateSourceCnb",
        };
        tr(&self.state, key)
    }

    /// 格式化更新提示的本地化悬浮说明（供搜索栏胶囊与底栏提示圆点共用）。
    fn update_badge_tooltip(&self, badge: &SearchUpdateBadge) -> String {
        match badge {
            SearchUpdateBadge::Available {
                version,
                can_auto_install,
                ..
            } => {
                let key = if *can_auto_install {
                    "updater.searchBadgeInstallTooltip"
                } else {
                    "updater.searchBadgeManualTooltip"
                };
                tr(&self.state, key).replace("{version}", version)
            }
            SearchUpdateBadge::Downloading {
                version,
                active_source,
                downloaded_bytes,
                total_bytes,
                percent,
            } => {
                let progress = match (total_bytes, percent) {
                    (Some(total), Some(pct)) => format!(
                        "{} / {} ({pct}%)",
                        format_byte_size(*downloaded_bytes),
                        format_byte_size(*total)
                    ),
                    _ => format_byte_size(*downloaded_bytes),
                };
                tr(&self.state, "updater.searchBadgeDownloadingTooltip")
                    .replace("{source}", &self.update_source_label(*active_source))
                    .replace("{version}", version)
                    .replace("{progress}", &progress)
            }
            SearchUpdateBadge::Installing { version } => {
                tr(&self.state, "updater.searchBadgeInstallingTooltip")
                    .replace("{version}", version)
            }
            SearchUpdateBadge::Failed { version, .. } => {
                tr(&self.state, "updater.searchBadgeFailedTooltip").replace("{version}", version)
            }
            SearchUpdateBadge::JustUpdated { version, .. } => {
                tr(&self.state, "updater.searchBadgeJustUpdatedTooltip")
                    .replace("{version}", version)
            }
        }
    }

    /// 渲染搜索栏底沿 2px 贯穿进度/错误细线（复用 `gpui_kit::component::progress::Progress`，
    /// 原生支持平滑插值、不定长滑动动画与 `reduce_motion` 降级；用户开始打字搜索时依然持久可见）。
    fn render_search_bar_progress_line(&self, badge: &SearchUpdateBadge) -> AnyElement {
        let palette = self.palette;
        let bar = match badge {
            SearchUpdateBadge::Downloading {
                percent: Some(pct), ..
            } => Progress::new("search-update-progress")
                .with_size(Size::Size(px(2.0)))
                .rounded_none()
                .color(palette.accent)
                .value(*pct as f32),
            SearchUpdateBadge::Downloading { percent: None, .. }
            | SearchUpdateBadge::Installing { .. } => Progress::new("search-update-progress")
                .with_size(Size::Size(px(2.0)))
                .rounded_none()
                .color(palette.accent)
                .loading(true),
            SearchUpdateBadge::Failed { .. } => Progress::new("search-update-progress")
                .with_size(Size::Size(px(2.0)))
                .rounded_none()
                .color(palette.danger)
                .value(100.0),
            SearchUpdateBadge::Available { .. } | SearchUpdateBadge::JustUpdated { .. } => {
                return div().into_any_element();
            }
        };
        div()
            .id("search-bar-update-progress-line")
            .absolute()
            .bottom_0()
            .left_0()
            .right_0()
            .child(bar)
            .into_any_element()
    }

    /// 渲染搜索栏右端 5 态版本更新胶囊：
    /// - `Available`：安装版点击就地下载安装，便携/Linux 版点击展开紧凑引导条；UAC 取消后短时展示温和提示；
    /// - `Downloading`：展示进度洗色、百分比与已下载大小，右侧内置就地「×」取消下载按钮；
    /// - `Installing`：非跳转状态胶囊，提示等待系统权限确认并重启；
    /// - `Failed`：语义红胶囊明确区分「下载失败 / 安装失败」，点击展开/收起错误条；
    /// - `JustUpdated`：重启核验成功后的语义绿胶囊，点击可去关于页，右侧「×」立即收敛。
    fn render_search_bar_update_pill(
        &self,
        badge: SearchUpdateBadge,
        drag_enabled: bool,
        hit_test_drag: bool,
        non_hit_test_drag: bool,
        cx: &mut gpui_kit::Context<Self>,
    ) -> AnyElement {
        let palette = self.palette;
        let mono_font = cx.theme().mono_font_family.clone();
        let (bg_alpha, border_alpha) = tinted_badge_alphas(self.is_dark);
        let hover_bg_alpha = if self.is_dark { 0.27 } else { 0.18 };
        let show_uac_cancelled = self.update_uac_cancelled_notice
            && matches!(badge, SearchUpdateBadge::Available { .. });

        let (base_bg, base_border, divider_color, hover_fill, fg, progress_tone) = match &badge {
            SearchUpdateBadge::Failed { .. } => (
                palette.danger.opacity(bg_alpha),
                palette.danger.opacity(border_alpha),
                palette.danger.opacity(border_alpha * 0.85),
                palette.danger.opacity(hover_bg_alpha),
                palette.danger,
                palette.danger,
            ),
            SearchUpdateBadge::JustUpdated { .. } => (
                palette.success.opacity(bg_alpha),
                palette.success.opacity(border_alpha),
                palette.success.opacity(border_alpha * 0.85),
                palette.success.opacity(hover_bg_alpha),
                palette.success,
                palette.success,
            ),
            SearchUpdateBadge::Available { .. } if show_uac_cancelled => (
                palette.bg_secondary,
                palette.border,
                palette.border,
                palette.hover_bg,
                palette.text_secondary,
                palette.accent,
            ),
            _ => (
                palette.accent.opacity(bg_alpha),
                palette.accent.opacity(border_alpha),
                palette.accent.opacity(border_alpha * 0.85),
                palette.accent.opacity(hover_bg_alpha),
                palette.match_highlight,
                palette.accent,
            ),
        };

        let progress_fraction = match &badge {
            SearchUpdateBadge::Downloading {
                percent: Some(pct), ..
            } => Some((*pct as f32 / 100.0).clamp(0.0, 1.0)),
            _ => None,
        };
        let action_tooltip = self.update_badge_tooltip(&badge);
        let has_trailing_button = !matches!(badge, SearchUpdateBadge::Installing { .. });
        let is_downloading = matches!(badge, SearchUpdateBadge::Downloading { .. });
        let is_just_updated = matches!(badge, SearchUpdateBadge::JustUpdated { .. });
        let trailing_tooltip = if is_downloading {
            tr(&self.state, "updater.searchBadgeCancelTooltip")
        } else {
            tr(&self.state, "updater.searchBadgeDismissTooltip")
        };
        let dismiss_version = badge.version().to_string();

        let action_content = match &badge {
            SearchUpdateBadge::Available { version, .. } if show_uac_cancelled => h_flex()
                .items_center()
                .gap(px(5.0))
                .child(
                    Icon::empty()
                        .data(UPDATE_ARROW_UP_SVG)
                        .size(px(12.0))
                        .text_color(fg),
                )
                .child(
                    div()
                        .text_size(px(11.5))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(fg)
                        .child(tr(&self.state, "updater.searchBadgeUacCancelled")),
                )
                .child(
                    div()
                        .font_family(mono_font)
                        .text_size(px(11.0))
                        .text_color(fg.opacity(0.85))
                        .child(format!("v{version}")),
                )
                .into_any_element(),
            SearchUpdateBadge::Available { version, .. } => h_flex()
                .items_center()
                .gap(px(5.0))
                .child(
                    Icon::empty()
                        .data(UPDATE_ARROW_UP_SVG)
                        .size(px(12.0))
                        .text_color(fg),
                )
                .child(
                    div()
                        .text_size(px(11.5))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(fg)
                        .child(tr(&self.state, "updater.searchBadgeLabel")),
                )
                .child(
                    div()
                        .font_family(mono_font)
                        .text_size(px(11.0))
                        .text_color(fg.opacity(0.88))
                        .child(format!("v{version}")),
                )
                .into_any_element(),
            SearchUpdateBadge::Downloading {
                downloaded_bytes,
                percent,
                ..
            } => {
                let status_text = match percent {
                    Some(pct) => format!("{pct}% · {}", format_byte_size(*downloaded_bytes)),
                    None => format!(
                        "{} · {}",
                        tr(&self.state, "updater.searchBadgeDownloading"),
                        format_byte_size(*downloaded_bytes)
                    ),
                };
                h_flex()
                    .items_center()
                    .gap(px(5.0))
                    .child(Spinner::new().xsmall().color(fg))
                    .child(
                        div()
                            .font_family(mono_font)
                            .text_size(px(11.0))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(fg)
                            .child(status_text),
                    )
                    .into_any_element()
            }
            SearchUpdateBadge::Installing { .. } => h_flex()
                .items_center()
                .gap(px(5.0))
                .child(Spinner::new().xsmall().color(fg))
                .child(
                    div()
                        .text_size(px(11.5))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(fg)
                        .child(tr(&self.state, "updater.searchBadgeInstalling")),
                )
                .into_any_element(),
            SearchUpdateBadge::Failed { stage, .. } => {
                let label_key = match stage {
                    UpdateFailureStage::Install => "updater.searchBadgeInstallFailed",
                    _ => "updater.searchBadgeDownloadFailed",
                };
                h_flex()
                    .items_center()
                    .gap(px(5.0))
                    .child(
                        Icon::new(IconName::TriangleAlert)
                            .size(px(12.0))
                            .text_color(fg),
                    )
                    .child(
                        div()
                            .text_size(px(11.5))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(fg)
                            .child(tr(&self.state, label_key)),
                    )
                    .into_any_element()
            }
            SearchUpdateBadge::JustUpdated { version, .. } => h_flex()
                .items_center()
                .gap(px(5.0))
                .child(Icon::new(IconName::Check).size(px(12.0)).text_color(fg))
                .child(
                    div()
                        .text_size(px(11.5))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(fg)
                        .child(
                            tr(&self.state, "updater.searchBadgeJustUpdated")
                                .replace("{version}", version),
                        ),
                )
                .into_any_element(),
        };

        let progress_wash_alpha = if self.is_dark { 0.16 } else { 0.10 };
        let action_right_pad = if has_trailing_button {
            px(7.5)
        } else {
            px(9.5)
        };
        let action_clickable = matches!(
            badge,
            SearchUpdateBadge::Available { .. }
                | SearchUpdateBadge::Failed { .. }
                | SearchUpdateBadge::JustUpdated { .. }
        );
        let badge_for_click = badge.clone();

        h_flex()
            .id("search-bar-update-pill")
            .relative()
            .flex_shrink_0()
            .h(px(26.0))
            .items_center()
            .overflow_hidden()
            .rounded_full_style(cx)
            .bg(base_bg)
            .border_1()
            .border_color(base_border)
            .when(hit_test_drag, |this| this.occlude())
            .when_some(progress_fraction, |this, fraction| {
                this.child(
                    div()
                        .absolute()
                        .top_0()
                        .bottom_0()
                        .left_0()
                        .w(relative(fraction))
                        .bg(progress_tone.opacity(progress_wash_alpha)),
                )
            })
            .child(
                h_flex()
                    .id("search-bar-update-action")
                    .relative()
                    .h_full()
                    .pl(px(9.0))
                    .pr(action_right_pad)
                    .items_center()
                    .when(action_clickable, |this| {
                        this.hover(move |style| style.bg(hover_fill))
                            .map(|el| {
                                exclude_clickable_from_drag(
                                    el,
                                    drag_enabled,
                                    hit_test_drag,
                                    non_hit_test_drag,
                                )
                            })
                            .on_click(cx.listener(
                                move |this, _, window, cx| match &badge_for_click {
                                    SearchUpdateBadge::Available {
                                        can_auto_install: true,
                                        ..
                                    } => this.start_update_install(window, cx),
                                    SearchUpdateBadge::Available {
                                        can_auto_install: false,
                                        ..
                                    }
                                    | SearchUpdateBadge::Failed { .. } => {
                                        this.toggle_update_strip(window, cx)
                                    }
                                    SearchUpdateBadge::JustUpdated { .. } => {
                                        this.acknowledge_just_updated(true, window, cx)
                                    }
                                    SearchUpdateBadge::Downloading { .. }
                                    | SearchUpdateBadge::Installing { .. } => {}
                                },
                            ))
                    })
                    .when(drag_enabled && !action_clickable, |this| {
                        this.cursor_default()
                    })
                    .when(!action_clickable && non_hit_test_drag, |this| {
                        this.on_mouse_down(MouseButton::Left, |_, _, cx| {
                            cx.stop_propagation();
                        })
                    })
                    .tooltip(move |window, cx| {
                        Tooltip::new(action_tooltip.clone()).build(window, cx)
                    })
                    .child(action_content),
            )
            .when(has_trailing_button, |this| {
                let trailing_id = if is_downloading {
                    "search-bar-update-cancel"
                } else {
                    "search-bar-update-dismiss"
                };
                this.child(
                    div()
                        .relative()
                        .w(px(1.0))
                        .h(px(12.0))
                        .flex_shrink_0()
                        .bg(divider_color),
                )
                .child(
                    div()
                        .id(trailing_id)
                        .relative()
                        .h_full()
                        .pl(px(5.5))
                        .pr(px(7.0))
                        .flex()
                        .items_center()
                        .justify_center()
                        .text_color(fg.opacity(0.68))
                        .hover(move |style| style.bg(hover_fill).text_color(fg))
                        .map(|this| {
                            exclude_clickable_from_drag(
                                this,
                                drag_enabled,
                                hit_test_drag,
                                non_hit_test_drag,
                            )
                        })
                        .tooltip(move |window, cx| {
                            Tooltip::new(trailing_tooltip.clone()).build(window, cx)
                        })
                        .on_click(cx.listener(move |this, _, window, cx| {
                            if is_downloading {
                                this.cancel_update_download(window, cx);
                            } else if is_just_updated {
                                this.acknowledge_just_updated(false, window, cx);
                            } else {
                                this.dismiss_update_prompt(dismiss_version.clone(), window, cx);
                            }
                        }))
                        .child(Icon::new(IconName::Close).size(px(10.5))),
                )
            })
            .into_any_element()
    }

    /// 渲染搜索栏下方紧凑内联更新条（44px 固定高度）：
    /// - `Failed` 态展示失败阶段、可读错误原因、就地「重试」与「手动下载」；
    /// - 非自动安装 `Available` 态（便携版/Linux/缺失资产）展示版本指引、「前往下载」与「更新说明」；
    /// - 当下方无结果列表时显式闭合底两角内壁圆角，避免直角外溢。
    fn render_inline_update_strip(
        &self,
        badge: SearchUpdateBadge,
        is_bottom_edge: bool,
        frame: LauncherFrameGeometry,
        window: &Window,
        cx: &mut gpui_kit::Context<Self>,
    ) -> AnyElement {
        let palette = self.palette;
        let btn_radius = cx.theme().radius;
        let drag_enabled = self.drag_window_enabled();
        let hit_test_drag = drag_enabled && platform::supports_hit_test_drag(window);
        let non_hit_test_drag = drag_enabled && !hit_test_drag;
        let (tint_bg_alpha, tint_border_alpha) = tinted_badge_alphas(self.is_dark);

        let container = h_flex()
            .id("search-inline-update-strip")
            .px(px(16.0))
            .gap(px(10.0))
            .items_center()
            .bg(palette.bg_secondary)
            .when(is_bottom_edge, |this| {
                this.flex_1()
                    .min_h(px(INLINE_UPDATE_STRIP_HEIGHT))
                    .rounded_bl(frame.inner_radii.bottom_left)
                    .rounded_br(frame.inner_radii.bottom_right)
            })
            .when(!is_bottom_edge, |this| {
                this.h(px(INLINE_UPDATE_STRIP_HEIGHT))
                    .flex_shrink_0()
                    .border_b_1()
                    .border_color(palette.border)
            })
            .when(hit_test_drag, |this| this.occlude());

        match badge {
            SearchUpdateBadge::Failed {
                stage,
                message,
                release_url,
                can_retry_install,
                ..
            } => {
                let stage_label = match stage {
                    UpdateFailureStage::Install => {
                        tr(&self.state, "updater.searchBadgeInstallFailed")
                    }
                    _ => tr(&self.state, "updater.searchBadgeDownloadFailed"),
                };
                let summary = if message.trim().is_empty() {
                    stage_label
                } else {
                    format!("{stage_label} · {}", message.trim())
                };
                let summary_tooltip = summary.clone();
                let retry_label = tr(&self.state, "updater.searchStripRetry");
                let manual_label = tr(&self.state, "updater.searchStripManualDownload");

                container
                    .child(
                        Icon::new(IconName::TriangleAlert)
                            .size(px(14.0))
                            .text_color(palette.danger)
                            .flex_shrink_0(),
                    )
                    .child(
                        div()
                            .id("search-update-strip-message")
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_size(px(12.0))
                            .text_color(palette.text_primary)
                            .tooltip(move |window, cx| {
                                Tooltip::new(summary_tooltip.clone()).build(window, cx)
                            })
                            .child(summary),
                    )
                    .child(
                        h_flex()
                            .flex_shrink_0()
                            .items_center()
                            .gap(px(6.0))
                            .child(
                                div()
                                    .id("search-update-strip-retry")
                                    .h(px(26.0))
                                    .px(px(10.0))
                                    .flex()
                                    .items_center()
                                    .rounded(btn_radius)
                                    .bg(palette.danger.opacity(tint_bg_alpha))
                                    .border_1()
                                    .border_color(palette.danger.opacity(tint_border_alpha))
                                    .text_size(px(11.5))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(palette.danger)
                                    .hover(move |style| {
                                        style.bg(palette.danger.opacity(tint_bg_alpha + 0.08))
                                    })
                                    .map(|this| {
                                        exclude_clickable_from_drag(
                                            this,
                                            drag_enabled,
                                            hit_test_drag,
                                            non_hit_test_drag,
                                        )
                                    })
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        this.retry_failed_update(can_retry_install, window, cx);
                                    }))
                                    .child(retry_label),
                            )
                            .when_some(release_url, |this, url| {
                                this.child(
                                    div()
                                        .id("search-update-strip-manual")
                                        .h(px(26.0))
                                        .px(px(9.0))
                                        .flex()
                                        .items_center()
                                        .rounded(btn_radius)
                                        .bg(palette.bg_primary)
                                        .border_1()
                                        .border_color(palette.border)
                                        .text_size(px(11.5))
                                        .text_color(palette.text_secondary)
                                        .hover(move |style| {
                                            style
                                                .bg(palette.hover_bg)
                                                .text_color(palette.text_primary)
                                        })
                                        .map(|this| {
                                            exclude_clickable_from_drag(
                                                this,
                                                drag_enabled,
                                                hit_test_drag,
                                                non_hit_test_drag,
                                            )
                                        })
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            this.open_update_release_url(url.clone(), window, cx);
                                        }))
                                        .child(manual_label),
                                )
                            }),
                    )
                    .into_any_element()
            }
            SearchUpdateBadge::Available {
                version,
                can_auto_install: false,
                release_url,
            } => {
                let install_kind = self.state.updater().install_kind();
                let hint_key = if install_kind.is_portable() {
                    "updater.searchStripPortableHint"
                } else if install_kind == InstallKind::WindowsInstaller {
                    "updater.searchStripAssetMissingHint"
                } else {
                    "updater.searchStripLinuxHint"
                };
                let hint = tr(&self.state, hint_key).replace("{version}", &version);
                let hint_tooltip = hint.clone();
                let open_label = tr(&self.state, "updater.searchStripOpenDownload");
                let notes_label = tr(&self.state, "updater.searchStripReleaseNotes");
                let download_url = (!release_url.is_empty()).then_some(release_url);

                container
                    .child(
                        Icon::empty()
                            .data(UPDATE_ARROW_UP_SVG)
                            .size(px(13.0))
                            .text_color(palette.accent)
                            .flex_shrink_0(),
                    )
                    .child(
                        div()
                            .id("search-update-strip-message")
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_size(px(12.0))
                            .text_color(palette.text_primary)
                            .tooltip(move |window, cx| {
                                Tooltip::new(hint_tooltip.clone()).build(window, cx)
                            })
                            .child(hint),
                    )
                    .child(
                        h_flex()
                            .flex_shrink_0()
                            .items_center()
                            .gap(px(6.0))
                            .when_some(download_url, |this, url| {
                                this.child(
                                    div()
                                        .id("search-update-strip-open-download")
                                        .h(px(26.0))
                                        .px(px(10.0))
                                        .flex()
                                        .items_center()
                                        .rounded(btn_radius)
                                        .bg(palette.accent.opacity(tint_bg_alpha))
                                        .border_1()
                                        .border_color(palette.accent.opacity(tint_border_alpha))
                                        .text_size(px(11.5))
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(palette.match_highlight)
                                        .hover(move |style| {
                                            style.bg(palette.accent.opacity(tint_bg_alpha + 0.08))
                                        })
                                        .map(|this| {
                                            exclude_clickable_from_drag(
                                                this,
                                                drag_enabled,
                                                hit_test_drag,
                                                non_hit_test_drag,
                                            )
                                        })
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            this.open_update_release_url(url.clone(), window, cx);
                                        }))
                                        .child(open_label),
                                )
                            })
                            .child(
                                div()
                                    .id("search-update-strip-release-notes")
                                    .h(px(26.0))
                                    .px(px(9.0))
                                    .flex()
                                    .items_center()
                                    .rounded(btn_radius)
                                    .bg(palette.bg_primary)
                                    .border_1()
                                    .border_color(palette.border)
                                    .text_size(px(11.5))
                                    .text_color(palette.text_secondary)
                                    .hover(move |style| {
                                        style.bg(palette.hover_bg).text_color(palette.text_primary)
                                    })
                                    .map(|this| {
                                        exclude_clickable_from_drag(
                                            this,
                                            drag_enabled,
                                            hit_test_drag,
                                            non_hit_test_drag,
                                        )
                                    })
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.open_settings_about(window, cx);
                                    }))
                                    .child(notes_label),
                            ),
                    )
                    .into_any_element()
            }
            _ => div().into_any_element(),
        }
    }

    /// 主内容区：排除选择器 / 参数面板 / 插件面板 / 行内参数提示 / 结果列表。
    fn render_body(
        &self,
        frame: LauncherFrameGeometry,
        row_radius: Pixels,
        cx: &mut gpui_kit::Context<Self>,
    ) -> AnyElement {
        if let Some(exclude) = &self.exclude {
            return self.render_exclude(exclude, row_radius, cx);
        }
        if let Some(params) = &self.params {
            return self.render_params(params, cx);
        }
        if let Some(panel) = &self.panel {
            return self.render_panel(panel, frame, cx);
        }
        if let Some(inline) = &self.inline
            && self.mode == Mode::InlineParam
        {
            return self.render_inline_hint(inline, cx);
        }
        self.render_results(row_radius, cx)
    }

    /// 行内参数输入提示区。
    fn render_inline_hint(
        &self,
        inline: &super::model::InlineState,
        _cx: &mut gpui_kit::Context<Self>,
    ) -> AnyElement {
        let palette = self.palette;
        let hint = tr(&self.state, "search.paramCountHint")
            .replace("{n}", &inline.user_arg_count.to_string());
        h_flex()
            .flex_1()
            .min_h_0()
            .px(px(16.0))
            .items_center()
            .justify_between()
            .child(
                div()
                    .text_size(px(12.5))
                    .text_color(palette.text_secondary)
                    .child(hint),
            )
            .child(
                div()
                    .font_family("Consolas")
                    .text_size(px(11.5))
                    .text_color(palette.text_secondary)
                    .child("Enter  ·  Esc"),
            )
            .into_any_element()
    }

    /// 渲染候选列表。
    fn render_results(&self, row_radius: Pixels, cx: &mut gpui_kit::Context<Self>) -> AnyElement {
        let palette = self.palette;
        if self.results.is_empty() {
            let message = if self.query.is_empty() {
                tr(&self.state, "search.typeToSearch")
            } else {
                tr(&self.state, "search.noResults")
            };
            return div()
                .flex_1()
                .min_h_0()
                .flex()
                .items_center()
                .justify_center()
                .px(px(16.0))
                .text_size(px(13.0))
                .text_color(palette.text_secondary)
                .child(message)
                .into_any_element();
        }

        uniform_list(
            "results-scroll",
            self.results.len(),
            cx.processor(move |this, range: std::ops::Range<usize>, window, cx| {
                if this.take_deferred_icons_for_range(&range) {
                    cx.defer_in(window, |this, window, cx| {
                        this.flush_lazy_icons(window, cx);
                    });
                }
                let row_stride = px(this.metrics.item_height + 2.0);
                range
                    .filter_map(|index| {
                        this.results.get(index).map(|item| {
                            let show_top_divider = !item.is_actionable()
                                && index > 0
                                && this
                                    .results
                                    .get(index - 1)
                                    .is_some_and(SearchItem::is_actionable);
                            let (row_id, item_id) = search_result_element_ids(&this.results, index);
                            v_flex()
                                .id(row_id)
                                .relative()
                                .w_full()
                                .h(row_stride)
                                .py(px(1.0))
                                .when(show_top_divider, |el| {
                                    el.child(
                                        div()
                                            .absolute()
                                            .top_0()
                                            .left(px(10.0))
                                            .right(px(10.0))
                                            .h(px(1.0))
                                            .bg(this.palette.border),
                                    )
                                })
                                .child(this.render_item(index, item, item_id, row_radius, cx))
                        })
                    })
                    .collect::<Vec<_>>()
            }),
        )
        .flex_1()
        .min_h_0()
        .w_full()
        .p(px(6.0))
        .track_scroll(&self.scroll)
        .into_any_element()
    }

    /// 单条候选：可执行行渲染图标、主对比标题、中性选中底与右侧等宽 `Enter` 提示；
    /// 无动作只读信息行（`!item.is_actionable()`）退居柔和明度、无选中/悬停/点击交互且隐藏 `Enter`。
    fn render_item(
        &self,
        index: usize,
        item: &SearchItem,
        item_id: ElementId,
        row_radius: Pixels,
        cx: &mut gpui_kit::Context<Self>,
    ) -> AnyElement {
        let palette = self.palette;
        let actionable = item.is_actionable();
        let selected = actionable && self.selected == Some(index);
        let icon_size = px(self.metrics.icon_size);
        let item_font = self.metrics.result_item_font_family.clone();
        let mono_font = cx.theme().mono_font_family.clone();
        let show_subtitle = self.metrics.show_subtitle && !item.subtitle.is_empty();
        let is_syntax_row = matches!(
            item.icon,
            Some(SearchItemIcon::FileSearch(FileSearchIcon::Syntax))
        );
        let icon_radius = cx.theme().radius;
        let badge_radius = cx.theme().radius_tokens().sm;

        let icon = match item.icon.clone() {
            Some(SearchItemIcon::Raster(image)) => img(ImageSource::Image(image))
                .size(icon_size)
                .rounded(icon_radius)
                .object_fit(ObjectFit::Contain)
                .into_any_element(),
            Some(SearchItemIcon::BuiltinPlugin(builtin)) => {
                self.render_builtin_plugin_icon(builtin, icon_size, icon_radius)
            }
            Some(SearchItemIcon::BuiltinCommand(cmd)) => {
                self.render_builtin_command_icon(cmd, icon_size, icon_radius)
            }
            Some(SearchItemIcon::PluginSettings(base)) => self.render_plugin_settings_icon(
                item.id,
                base,
                selected,
                icon_size,
                icon_radius,
                cx,
            ),
            Some(SearchItemIcon::FileSearch(kind)) => {
                self.render_file_search_icon(kind, icon_size, icon_radius)
            }
            None => {
                let letter = item.title.chars().next().unwrap_or('?').to_string();
                div()
                    .size(icon_size)
                    .flex()
                    .items_center()
                    .justify_center()
                    .rounded(icon_radius)
                    .bg(palette.bg_secondary)
                    .border_1()
                    .border_color(palette.border)
                    .text_color(palette.text_secondary)
                    .text_size(px((self.metrics.icon_size * 0.44).clamp(11.0, 15.0)))
                    .font_weight(FontWeight::MEDIUM)
                    .child(letter)
                    .into_any_element()
            }
        };

        let source_badge = item
            .source_badge
            .as_ref()
            .filter(|badge| !badge.is_empty())
            .cloned();
        let has_enter_action = selected && item.selected_action(self.selected_action).is_some();
        let selected_action_label = (has_enter_action && item.plugin_trigger.is_some())
            .then(|| {
                item.selected_action(self.selected_action)
                    .map(|action| action.label.as_str())
                    .filter(|label| !label.is_empty())
                    .map(str::to_string)
            })
            .flatten();

        h_flex()
            .id(item_id)
            .w_full()
            .h(px(self.metrics.item_height))
            .px(px(10.0))
            .gap(px(12.0))
            .items_center()
            .rounded(row_radius)
            .when(!item_font.is_empty(), |this| this.font_family(item_font))
            .when(selected, |this| {
                this.bg(palette.hover_bg).text_color(palette.text_primary)
            })
            .when(actionable && !selected, |this| {
                this.text_color(palette.text_primary)
                    .hover(move |style| style.bg(palette.row_hover))
            })
            .when(!actionable, |this| this.text_color(palette.text_readonly))
            .when(actionable, |this| {
                this.on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |this, _, window, cx| {
                        this.confirm_selected_row(index, window, cx);
                    }),
                )
                .on_mouse_down(
                    MouseButton::Right,
                    cx.listener(move |this, _, window, cx| {
                        if this.list_plugin_id.is_none()
                            && this.results.get(index).is_some_and(|item| {
                                item.is_actionable() && item.plugin_trigger.is_none()
                            })
                        {
                            this.selected = Some(index);
                            this.open_exclude(window, cx);
                        }
                    }),
                )
            })
            .child(icon)
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .gap(px(2.0))
                    .child(
                        h_flex()
                            .min_w_0()
                            .items_center()
                            .gap(px(6.0))
                            .child(
                                div()
                                    .min_w_0()
                                    .truncate()
                                    .text_size(px(self.metrics.title_size))
                                    .font_weight(if selected {
                                        FontWeight::MEDIUM
                                    } else {
                                        FontWeight::NORMAL
                                    })
                                    .map(|el| {
                                        if item.title_highlights.is_empty() {
                                            el.child(item.title.clone())
                                        } else {
                                            let weight = if selected {
                                                FontWeight::BOLD
                                            } else {
                                                FontWeight::SEMIBOLD
                                            };
                                            el.child(render_highlighted_text(
                                                item.title.clone(),
                                                &item.title_highlights,
                                                palette.match_highlight,
                                                weight,
                                            ))
                                        }
                                    }),
                            )
                            .when_some(source_badge, |this, badge| {
                                this.child(
                                    div()
                                        .flex_shrink_0()
                                        .px(px(5.0))
                                        .py(px(1.0))
                                        .rounded(badge_radius)
                                        .bg(palette.bg_secondary)
                                        .border_1()
                                        .border_color(palette.border)
                                        .text_size(px(10.5))
                                        .text_color(palette.text_secondary)
                                        .child(badge),
                                )
                            }),
                    )
                    .when(show_subtitle, |this| {
                        let subtitle_size = if is_syntax_row {
                            (self.metrics.subtitle_size - 0.5).max(10.5)
                        } else {
                            self.metrics.subtitle_size
                        };
                        this.child(
                            div()
                                .min_w_0()
                                .truncate()
                                .when(is_syntax_row, |this| this.font_family(mono_font.clone()))
                                .text_size(px(subtitle_size))
                                .text_color(palette.text_secondary)
                                .map(|el| {
                                    if item.subtitle_highlights.is_empty() {
                                        el.child(item.subtitle.clone())
                                    } else {
                                        let reserved = 36.0
                                            + self.metrics.icon_size
                                            + 12.0
                                            + if has_enter_action { 64.0 } else { 0.0 };
                                        let available_width =
                                            (self.metrics.width - reserved).max(120.0);
                                        let max_chars = ((available_width / (subtitle_size * 0.58))
                                            .floor()
                                            as usize)
                                            .max(24);
                                        let subtitle_node =
                                            if matches!(item.target_type.as_str(), "File" | "Path")
                                                && item.subtitle.chars().count() > max_chars
                                            {
                                                let (truncated, shifted) =
                                                    truncate_left_with_highlights(
                                                        &item.subtitle,
                                                        max_chars,
                                                        &item.subtitle_highlights,
                                                    );
                                                render_highlighted_text(
                                                    SharedString::from(truncated),
                                                    &shifted,
                                                    palette.text_primary,
                                                    FontWeight::MEDIUM,
                                                )
                                            } else {
                                                render_highlighted_text(
                                                    item.subtitle.clone(),
                                                    &item.subtitle_highlights,
                                                    palette.text_primary,
                                                    FontWeight::MEDIUM,
                                                )
                                            };
                                        el.child(subtitle_node)
                                    }
                                }),
                        )
                    }),
            )
            .when(has_enter_action, |this| {
                this.child(
                    h_flex()
                        .flex_shrink_0()
                        .items_center()
                        .gap(px(4.0))
                        .text_size(px(11.0))
                        .text_color(palette.text_secondary)
                        .when_some(selected_action_label, |this, label| {
                            this.child(div().child(label))
                                .child(div().font_family(mono_font.clone()).child("·"))
                        })
                        .child(div().font_family(mono_font).child("Enter")),
                )
            })
            .into_any_element()
    }

    /// 渲染主题自适应矢量徽章容器（供内置插件图标与文件搜索语义图标共用，确保圆角与字形比例一致）。
    ///
    /// 参数：`icon_size` - 外框边长；`icon_radius` - 图标底座圆角半径；`bg` - 背景色；`border` - 边框色；`fg` - 图标前景色；`glyph` - 矢量图标元素。
    /// 返回：带圆角底座、细描边与居中矢量字形的 GPUI 元素。
    fn render_vector_badge(
        &self,
        icon_size: Pixels,
        icon_radius: Pixels,
        bg: Hsla,
        border: Hsla,
        fg: Hsla,
        glyph: Icon,
    ) -> AnyElement {
        let glyph_size = px((self.metrics.icon_size * 0.56).clamp(14.0, 22.0));
        div()
            .size(icon_size)
            .flex_shrink_0()
            .flex()
            .items_center()
            .justify_center()
            .rounded(icon_radius)
            .bg(bg)
            .border_1()
            .border_color(border)
            .child(glyph.size(glyph_size).text_color(fg))
            .into_any_element()
    }

    /// 渲染内置插件的主题自适应强调色矢量徽章（随浅/深色主题与自定义 `accent` 实时着色）。
    ///
    /// 参数：`builtin` - 内置插件图标类型；`icon_size` - 当前行图标外框尺寸；`icon_radius` - 图标底座圆角半径。
    /// 返回：带圆角底座、细描边与居中矢量字形的 GPUI 元素。
    fn render_builtin_plugin_icon(
        &self,
        builtin: BuiltinPluginIcon,
        icon_size: Pixels,
        icon_radius: Pixels,
    ) -> AnyElement {
        let palette = self.palette;
        let (tint_bg_alpha, tint_border_alpha) = tinted_badge_alphas(self.is_dark);
        self.render_vector_badge(
            icon_size,
            icon_radius,
            palette.accent.opacity(tint_bg_alpha),
            palette.accent.opacity(tint_border_alpha),
            palette.accent,
            Icon::empty().data(builtin.svg()),
        )
    }

    /// 渲染系统级内置命令的主题自适应双层矢量徽章（常规随主题强调色，`ExitProgram` 用 `danger` 语义红）。
    ///
    /// 参数：`cmd` - 内置命令图标枚举；`icon_size` - 当前行图标外框尺寸；`icon_radius` - 图标底座圆角半径。
    /// 返回：带圆角底座、细描边与居中双层矢量字形的 GPUI 元素。
    fn render_builtin_command_icon(
        &self,
        cmd: BuiltinCommandIcon,
        icon_size: Pixels,
        icon_radius: Pixels,
    ) -> AnyElement {
        let palette = self.palette;
        let (tint_bg_alpha, tint_border_alpha) = tinted_badge_alphas(self.is_dark);
        let tone = match cmd.tone() {
            BuiltinIconTone::Accent => palette.accent,
            BuiltinIconTone::Danger => palette.danger,
        };
        self.render_vector_badge(
            icon_size,
            icon_radius,
            tone.opacity(tint_bg_alpha),
            tone.opacity(tint_border_alpha),
            tone,
            Icon::empty().data(cmd.svg()),
        )
    }

    /// 渲染插件配置入口复合徽章：底层展示插件本体图标（或兜底双层拼图徽章），右下角叠加带行底色切口环的微齿轮角标。
    ///
    /// 参数：`item_id` - 列表项领域 ID（用于角标稳定 `ElementId`）；`base` - 插件底层图标来源；
    /// `selected` - 当前行是否处于选中态（用于计算与行背景融合的切口边框色）；
    /// `icon_size` - 当前行图标外框尺寸；`icon_radius` - 底层图标底座圆角半径；`cx` - GPUI 上下文。
    /// 返回：带右下角微齿轮设置角标的复合图标元素。
    fn render_plugin_settings_icon(
        &self,
        item_id: u64,
        base: PluginSettingsIconBase,
        selected: bool,
        icon_size: Pixels,
        icon_radius: Pixels,
        cx: &gpui_kit::Context<Self>,
    ) -> AnyElement {
        let palette = self.palette;
        let (tint_bg_alpha, tint_border_alpha) = tinted_badge_alphas(self.is_dark);
        let base_el = match base {
            PluginSettingsIconBase::Builtin(builtin) => {
                self.render_builtin_plugin_icon(builtin, icon_size, icon_radius)
            }
            PluginSettingsIconBase::Raster(image) => img(ImageSource::Image(image))
                .size(icon_size)
                .rounded(icon_radius)
                .object_fit(ObjectFit::Contain)
                .into_any_element(),
            PluginSettingsIconBase::GenericPlugin => self.render_vector_badge(
                icon_size,
                icon_radius,
                palette.accent.opacity(tint_bg_alpha),
                palette.accent.opacity(tint_border_alpha),
                palette.accent,
                Icon::empty().data(GENERIC_PLUGIN_SVG),
            ),
        };
        let badge_size = px((self.metrics.icon_size * 0.46).clamp(13.0, 16.0));
        let glyph_size = px((self.metrics.icon_size * 0.28).clamp(8.5, 10.5));
        let cutout_bg = if selected {
            palette.hover_bg
        } else {
            palette.bg_primary
        };
        div()
            .relative()
            .size(icon_size)
            .flex_shrink_0()
            .child(base_el)
            .child(
                div()
                    .id(format!("plugin-settings-badge-{item_id}"))
                    .aria_label("plugin settings")
                    .test_support()
                    .absolute()
                    .right(px(-2.0))
                    .bottom(px(-2.0))
                    .size(badge_size)
                    .flex()
                    .items_center()
                    .justify_center()
                    .rounded_full_style(cx)
                    .bg(palette.bg_secondary)
                    .border_1()
                    .border_color(cutout_bg)
                    .child(
                        Icon::empty()
                            .data(MINI_GEAR_SVG)
                            .size(glyph_size)
                            .text_color(palette.text_primary),
                    ),
            )
            .into_any_element()
    }

    /// 渲染文件搜索非文件行的主题自适应矢量图标徽章（按当前 `SearchPalette` 与明暗模式实时着色）。
    ///
    /// 参数：`kind` - 文件搜索行图标语义类型；`icon_size` - 当前行图标外框尺寸；`icon_radius` - 图标底座圆角半径。
    /// 返回：带圆角底座、细描边与居中矢量字形的 GPUI 元素。
    fn render_file_search_icon(
        &self,
        kind: FileSearchIcon,
        icon_size: Pixels,
        icon_radius: Pixels,
    ) -> AnyElement {
        let palette = self.palette;
        let (tint_bg_alpha, tint_border_alpha) = tinted_badge_alphas(self.is_dark);
        let (bg, border, fg, glyph) = match kind {
            FileSearchIcon::Status => (
                palette.accent.opacity(tint_bg_alpha),
                palette.accent.opacity(tint_border_alpha),
                palette.accent,
                Icon::empty().data(FILE_SEARCH_SVG),
            ),
            FileSearchIcon::Syntax => (
                palette.bg_secondary,
                palette.border,
                palette.text_secondary,
                Icon::empty().data(SYNTAX_FILTER_SVG),
            ),
            FileSearchIcon::Warning => (
                palette.danger.opacity(tint_bg_alpha),
                palette.danger.opacity(tint_border_alpha),
                palette.danger,
                Icon::new(IconName::TriangleAlert),
            ),
        };

        self.render_vector_badge(icon_size, icon_radius, bg, border, fg, glyph)
    }

    /// 参数面板：逐字段输入与提交提示。
    fn render_params(&self, params: &ParamState, cx: &mut gpui_kit::Context<Self>) -> AnyElement {
        let palette = self.palette;
        let field_radius = cx.theme().radius;
        let hint = if params.invalid {
            tr(&self.state, "search.paramIncomplete")
        } else if params.fields.len() > 1 {
            tr(&self.state, "search.paramHintMulti")
        } else {
            tr(&self.state, "search.paramHint")
        };
        div()
            .id(format!("params-scroll-{}", params.candidate_id))
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .px(px(16.0))
            .py(px(12.0))
            .gap(px(10.0))
            .overflow_y_scroll()
            .when(!params.candidate_title.is_empty(), |this| {
                this.child(
                    div()
                        .pb(px(8.0))
                        .border_b_1()
                        .border_color(palette.border)
                        .text_size(px(13.0))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(palette.text_primary)
                        .child(params.candidate_title.clone()),
                )
            })
            .children(params.fields.iter().enumerate().map(|(index, field)| {
                let invalid = index == params.focused && params.invalid;
                v_flex()
                    .gap(px(4.0))
                    .child(
                        div()
                            .text_size(px(12.0))
                            .text_color(palette.text_secondary)
                            .child(field.label.clone()),
                    )
                    .child(
                        div()
                            .h(px(34.0))
                            .rounded(field_radius)
                            .when(invalid, |this| this.border_1().border_color(palette.danger))
                            .child(Input::new(&field.input).w_full()),
                    )
            }))
            .child(
                div()
                    .pt(px(2.0))
                    .text_size(px(11.5))
                    .text_color(if params.invalid {
                        palette.danger
                    } else {
                        palette.text_secondary
                    })
                    .child(hint),
            )
            .into_any_element()
    }

    /// 隐藏方式选择面板。
    fn render_exclude(
        &self,
        exclude: &super::model::ExcludeState,
        row_radius: Pixels,
        cx: &mut gpui_kit::Context<Self>,
    ) -> AnyElement {
        let palette = self.palette;
        let kinds = super::model::available_exclude_kinds(&exclude.options);
        v_flex()
            .flex_1()
            .min_h_0()
            .px(px(16.0))
            .py(px(12.0))
            .gap(px(8.0))
            .child(
                div()
                    .pb(px(8.0))
                    .border_b_1()
                    .border_color(palette.border)
                    .text_size(px(13.5))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(palette.text_primary)
                    .child(format!(
                        "{}: {}",
                        tr(&self.state, "search.hideResult"),
                        exclude.title
                    )),
            )
            .child(
                v_flex()
                    .gap(px(2.0))
                    .children(kinds.into_iter().map(|kind| {
                        let selected = kind == exclude.kind;
                        let label = exclude_kind_label(kind, &self.state);
                        h_flex()
                            .id(format!("exclude-kind-{}", exclusion_key(&kind)))
                            .h(px(34.0))
                            .px(px(10.0))
                            .rounded(row_radius)
                            .items_center()
                            .justify_between()
                            .when(selected, |this| {
                                this.bg(palette.hover_bg)
                                    .text_color(palette.text_primary)
                                    .font_weight(FontWeight::SEMIBOLD)
                            })
                            .when(!selected, |this| {
                                this.text_color(palette.text_secondary)
                                    .hover(move |style| style.bg(palette.row_hover))
                            })
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.set_exclude_kind(kind, window, cx);
                            }))
                            .child(div().text_size(px(13.0)).child(label))
                            .when(selected, |this| {
                                this.child(
                                    div()
                                        .font_family("Consolas")
                                        .text_size(px(11.5))
                                        .text_color(palette.accent)
                                        .child("✓"),
                                )
                            })
                    })),
            )
            .when(exclude.kind == ExclusionKind::Contains, |this| {
                this.child(
                    div()
                        .h(px(34.0))
                        .child(Input::new(&exclude.keyword).w_full()),
                )
            })
            .child(
                h_flex()
                    .pt(px(4.0))
                    .justify_between()
                    .items_center()
                    .gap(px(12.0))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_size(px(11.5))
                            .text_color(palette.text_secondary)
                            .child(tr(&self.state, "search.excludeAdvancedHint")),
                    )
                    .child(
                        div()
                            .flex_shrink_0()
                            .font_family("Consolas")
                            .text_size(px(11.0))
                            .text_color(palette.text_secondary)
                            .child("Enter · Esc"),
                    ),
            )
            .into_any_element()
    }

    /// 插件面板容器：内置 calculator/translator 做克制排版，第三方宿主视图纯净挂载。
    fn render_panel(
        &self,
        panel: &super::model::PanelState,
        frame: LauncherFrameGeometry,
        cx: &mut gpui_kit::Context<Self>,
    ) -> AnyElement {
        let palette = self.palette;
        v_flex()
            .flex_1()
            .min_h_0()
            .when(self.mode == Mode::PluginImmersive, |this| {
                this.child(
                    h_flex()
                        .px(px(16.0))
                        .py(px(10.0))
                        .gap(px(8.0))
                        .items_center()
                        .rounded_tl(frame.inner_radii.top_left)
                        .rounded_tr(frame.inner_radii.top_right)
                        .border_b_1()
                        .border_color(palette.border)
                        .bg(palette.bg_secondary)
                        .child(
                            div()
                                .text_size(px(12.5))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(palette.text_primary)
                                .child(panel.panel_type.clone()),
                        )
                        .when_some(panel.plugin_id.clone(), |this, plugin_id| {
                            this.child(
                                div()
                                    .font_family("Consolas")
                                    .text_size(px(11.0))
                                    .text_color(palette.text_secondary)
                                    .child(plugin_id),
                            )
                        }),
                )
            })
            .child(
                div()
                    .id(format!(
                        "panel-body:{}:{}",
                        panel.plugin_id.as_deref().unwrap_or(""),
                        panel.panel_type
                    ))
                    .flex_1()
                    .min_h_0()
                    .px(px(16.0))
                    .py(px(14.0))
                    .overflow_y_scroll()
                    .child(self.render_panel_data(panel, cx)),
            )
            .when(!panel.actions.is_empty(), |this| {
                this.child(
                    h_flex()
                        .h(px(36.0))
                        .flex_shrink_0()
                        .px(px(14.0))
                        .gap(px(14.0))
                        .items_center()
                        .rounded_bl(frame.inner_radii.bottom_left)
                        .rounded_br(frame.inner_radii.bottom_right)
                        .border_t_1()
                        .border_color(palette.border)
                        .bg(palette.bg_secondary)
                        .children(panel.actions.iter().enumerate().map(|(index, action)| {
                            let selected = index == self.selected_action;
                            let action_id = action.id.clone();
                            h_flex()
                                .id(format!("panel-action-{}", action.id))
                                .gap(px(5.0))
                                .items_center()
                                .text_size(px(12.0))
                                .when(selected, |this| {
                                    this.text_color(palette.text_primary)
                                        .font_weight(FontWeight::SEMIBOLD)
                                })
                                .when(!selected, |this| {
                                    this.text_color(palette.text_secondary)
                                        .hover(move |style| style.text_color(palette.text_primary))
                                })
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.confirm_panel_action(action_id.clone(), window, cx);
                                }))
                                .child(action.label.clone())
                                .when(!action.shortcut_key.is_empty(), |this| {
                                    this.child(
                                        div()
                                            .font_family("Consolas")
                                            .text_size(px(11.0))
                                            .text_color(palette.text_secondary)
                                            .child(format_shortcut_for_display(
                                                &action.shortcut_key,
                                            )),
                                    )
                                })
                        })),
                )
            })
            .into_any_element()
    }

    /// 插件面板正文。
    fn render_panel_data(
        &self,
        panel: &super::model::PanelState,
        cx: &mut gpui_kit::Context<Self>,
    ) -> AnyElement {
        let palette = self.palette;
        if let Some(view) = &self.plugin_view
            && panel.plugin_id.as_deref() == Some(view.plugin_id.as_str())
        {
            return div()
                .size_full()
                .child(view.view.clone())
                .into_any_element();
        }
        if panel.panel_type.starts_with("third-party:") {
            if let Some(error) = &self.plugin_view_error {
                return v_flex()
                    .gap(px(6.0))
                    .child(
                        div()
                            .text_size(px(13.0))
                            .font_weight(FontWeight::MEDIUM)
                            .child(tr(&self.state, "search.pluginPanelLoadFailed")),
                    )
                    .child(
                        div()
                            .text_size(px(12.0))
                            .text_color(palette.danger)
                            .child(error.clone()),
                    )
                    .into_any_element();
            }
            if self.panel_loading() && panel.data.is_null() {
                return h_flex()
                    .size_full()
                    .items_center()
                    .justify_center()
                    .gap(px(8.0))
                    .text_size(px(12.5))
                    .text_color(palette.text_secondary)
                    .child(Spinner::new().small())
                    .child(tr(&self.state, "search.pluginLoading"))
                    .into_any_element();
            }
        }
        if panel.panel_type == "calculator" {
            let expression = panel
                .data
                .get("expression")
                .and_then(|value| value.as_str())
                .unwrap_or_default();
            let result = panel
                .data
                .get("result")
                .and_then(|value| value.as_str())
                .unwrap_or_default();
            let error = panel
                .data
                .get("error")
                .and_then(|value| value.as_str())
                .unwrap_or_default();
            return v_flex()
                .gap(px(8.0))
                .when(!expression.is_empty(), |this| {
                    this.child(
                        div()
                            .font_family("Consolas")
                            .text_size(px(13.0))
                            .text_color(palette.text_secondary)
                            .child(expression.to_string()),
                    )
                })
                .child(
                    div()
                        .font_family("Consolas")
                        .text_size(px(28.0))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(if !error.is_empty() {
                            palette.danger
                        } else {
                            palette.text_primary
                        })
                        .child(if !error.is_empty() {
                            error.to_string()
                        } else if !result.is_empty() {
                            format!("= {result}")
                        } else {
                            expression.to_string()
                        }),
                )
                .into_any_element();
        }
        if panel.panel_type == "translator" {
            return render_translator_panel(
                &panel.data,
                self.panel_loading(),
                palette,
                &self.state,
                cx,
            );
        }
        if panel.data.is_null() {
            return div().into_any_element();
        }
        let text =
            serde_json::to_string_pretty(&panel.data).unwrap_or_else(|_| panel.data.to_string());
        let text = text.chars().take(2000).collect::<String>();
        div()
            .font_family("Consolas")
            .text_size(px(12.0))
            .text_color(palette.text_secondary)
            .child(text)
            .into_any_element()
    }

    /// 沉浸式插件容器：无搜索栏，占满窗口。
    fn render_immersive(
        &self,
        frame: LauncherFrameGeometry,
        cx: &mut gpui_kit::Context<Self>,
    ) -> AnyElement {
        if let Some(panel) = &self.panel {
            return self.render_panel(panel, frame, cx);
        }
        div()
            .flex_1()
            .p_4()
            .text_color(self.palette.text_secondary)
            .child(tr(&self.state, "search.ready"))
            .into_any_element()
    }

    /// 底栏：纯文本动作 + 等宽快捷键提示 + 右侧设置入口（显式贴合窗口底角内壁圆角，避免直角溢角）。
    fn render_footer(
        &self,
        frame: LauncherFrameGeometry,
        window: &Window,
        cx: &mut gpui_kit::Context<Self>,
    ) -> AnyElement {
        if !self.should_show_footer() {
            return div().into_any_element();
        }
        let palette = self.palette;
        let footer_font = self.metrics.footer_font_family.clone();
        let footer_size = px(self.metrics.footer_font_size);
        let drag_enabled = self.drag_window_enabled();
        let hit_test_drag = drag_enabled && platform::supports_hit_test_drag(window);
        let non_hit_test_drag = drag_enabled && !hit_test_drag;
        let actions: Vec<ActionInfo> = self
            .selected_item()
            .map(|item| item.actions.clone())
            .unwrap_or_default();
        let update_badge = self.current_update_badge();
        let (_, show_footer_update_dot) = resolve_update_prompt_slots(
            update_badge.as_ref(),
            self.mode,
            self.exclude.is_some(),
            self.status.is_some(),
            self.query.is_empty(),
        );
        let footer_dot_color = if matches!(update_badge, Some(SearchUpdateBadge::Failed { .. })) {
            palette.danger
        } else {
            palette.accent
        };
        let footer_update_tooltip = show_footer_update_dot
            .then(|| update_badge.as_ref().map(|b| self.update_badge_tooltip(b)))
            .flatten();

        h_flex()
            .h(px(self.metrics.footer_height))
            .flex_shrink_0()
            .px(px(16.0))
            .gap(px(14.0))
            .items_center()
            .rounded_bl(frame.inner_radii.bottom_left)
            .rounded_br(frame.inner_radii.bottom_right)
            .bg(palette.bg_secondary)
            .border_t_1()
            .border_color(palette.border)
            .text_size(footer_size)
            .when(!footer_font.is_empty(), |this| {
                this.font_family(footer_font)
            })
            .map(|this| {
                apply_drag_zone(
                    this,
                    drag_enabled,
                    hit_test_drag,
                    non_hit_test_drag,
                    false,
                    cx,
                )
            })
            .child(
                h_flex()
                    .flex_1()
                    .min_w_0()
                    .gap(px(14.0))
                    .items_center()
                    .children(actions.iter().enumerate().map(|(index, action)| {
                        let selected = index == self.selected_action;
                        let action_id = action.id.clone();
                        let element_id = footer_action_element_id(&actions, index);
                        h_flex()
                            .id(element_id)
                            .gap(px(5.0))
                            .items_center()
                            .map(|this| {
                                exclude_clickable_from_drag(
                                    this,
                                    drag_enabled,
                                    hit_test_drag,
                                    non_hit_test_drag,
                                )
                            })
                            .when(selected, |this| {
                                this.text_color(palette.text_primary)
                                    .font_weight(FontWeight::SEMIBOLD)
                            })
                            .when(!selected, |this| {
                                this.text_color(palette.text_secondary)
                                    .hover(move |style| style.text_color(palette.text_primary))
                            })
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.confirm_with_action(action_id.clone(), window, cx);
                            }))
                            .child(action.label.clone())
                            .when(!action.shortcut_key.is_empty(), |this| {
                                this.child(
                                    div()
                                        .font_family("Consolas")
                                        .text_size(px(11.0))
                                        .text_color(palette.text_secondary)
                                        .child(format_shortcut_for_display(&action.shortcut_key)),
                                )
                            })
                    })),
            )
            .child(
                h_flex()
                    .id("footer-settings")
                    .flex_shrink_0()
                    .gap(px(5.0))
                    .items_center()
                    .map(|this| {
                        exclude_clickable_from_drag(
                            this,
                            drag_enabled,
                            hit_test_drag,
                            non_hit_test_drag,
                        )
                    })
                    .when_some(footer_update_tooltip, |this, tip| {
                        this.tooltip(move |window, cx| Tooltip::new(tip.clone()).build(window, cx))
                    })
                    .text_color(palette.text_secondary)
                    .hover(move |style| style.text_color(palette.text_primary))
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.open_settings(window, cx);
                    }))
                    .when(show_footer_update_dot, |this| {
                        this.child(
                            div()
                                .id("footer-settings-update-dot")
                                .flex_shrink_0()
                                .size_1p5()
                                .rounded_full_style(cx)
                                .bg(footer_dot_color),
                        )
                    })
                    .child(tr(&self.state, "footer.settings"))
                    .child(
                        div()
                            .font_family("Consolas")
                            .text_size(px(11.0))
                            .child("^,"),
                    ),
            )
            .into_any_element()
    }
}

/// 构造双通道高亮文本元素（颜色 + 字重抬升），要求区间已过 `SearchItem::from_list_item` 净化。
///
/// 参数：`text` - 已净化显示文本；`highlights` - 升序不重叠且落在 UTF-8 字符边界的字节区间；
///       `color` - 匹配前景色；`font_weight` - 匹配字重。
/// 返回：可直接挂载到截断容器内的 `StyledText` 元素。
fn render_highlighted_text(
    text: SharedString,
    highlights: &[Range<usize>],
    color: Hsla,
    font_weight: FontWeight,
) -> AnyElement {
    StyledText::new(text)
        .with_highlights(highlights.iter().cloned().map(move |range| {
            (
                range,
                HighlightStyle {
                    color: Some(color),
                    font_weight: Some(font_weight),
                    ..Default::default()
                },
            )
        }))
        .into_any_element()
}

/// 为静态拖动热区附加抓手光标与平台拖窗绑定（Windows 用 `WindowControlArea::Drag`，Linux 用左键拖动）。
/// 参数：element - 目标元素；drag_enabled - 是否启用拖窗；hit_test_drag - 是否走 OS hit-test 拖动；
///       non_hit_test_drag - 是否走指针按下拖动；stop_propagation - 非 hit-test 平台下是否阻止冒泡到父容器。
/// 返回：配置后的元素。
fn apply_drag_zone<E: InteractiveElement + Styled>(
    mut element: E,
    drag_enabled: bool,
    hit_test_drag: bool,
    non_hit_test_drag: bool,
    stop_propagation: bool,
    cx: &mut gpui_kit::Context<SearchView>,
) -> E {
    if !drag_enabled {
        return element;
    }
    element = element.cursor_grab();
    if hit_test_drag {
        element = element.window_control_area(WindowControlArea::Drag);
    } else if non_hit_test_drag {
        element = element.on_mouse_down(
            MouseButton::Left,
            cx.listener(move |this, _, window, cx| {
                this.begin_window_drag(window, cx);
                if stop_propagation {
                    cx.stop_propagation();
                }
            }),
        );
    }
    element
}

/// 将可点击按钮显式排除出父容器拖窗热区（Windows 阻断 hit-test，Linux 阻断左键按下冒泡）。
/// 参数：element - 可点击子控件；drag_enabled/hit_test_drag/non_hit_test_drag - 当前拖动模式标志。
/// 返回：配置后的元素。
fn exclude_clickable_from_drag<E: InteractiveElement + Styled>(
    mut element: E,
    drag_enabled: bool,
    hit_test_drag: bool,
    non_hit_test_drag: bool,
) -> E {
    if !drag_enabled {
        return element;
    }
    element = element.cursor_pointer();
    if hit_test_drag {
        element = element.occlude();
    } else if non_hit_test_drag {
        element = element.on_mouse_down(MouseButton::Left, |_, _, cx| {
            cx.stop_propagation();
        });
    }
    element
}

/// 隐藏方式的可读标签。
fn exclude_kind_label(kind: ExclusionKind, state: &AppState) -> String {
    let key = match kind {
        ExclusionKind::Exact => "search.excludeExactLabel",
        ExclusionKind::PathPrefix => "search.excludeFolderLabel",
        ExclusionKind::Contains => "search.excludeKeywordLabel",
    };
    tr(state, key)
}

/// 为搜索结果行派生稳定的外层列表行与内层交互容器 `ElementId`。
///
/// 唯一 `item.id` 走零分配 `NamedInteger` 变体，使 `gpui-fast` 的 `uniform_list`
/// 增量布局在头插/重排时直接复用既有布局节点；若第三方插件或只读行出现重复 `item.id`，
/// 第 2 次及以后出现项降级为 `Name` 变体并附加序号消歧，确保与唯一项零碰撞。
/// 参数：`items` - 当前搜索结果切片；`index` - 目标条目下标（须小于 `items.len()`）。
/// 返回：`(row_id, item_id)` 元组，分别用于外层行容器与内层交互容器。
fn search_result_element_ids(items: &[SearchItem], index: usize) -> (ElementId, ElementId) {
    let id = items[index].id;
    let dup = items[..index].iter().filter(|other| other.id == id).count();
    if dup == 0 {
        (
            ElementId::from(("result-row", id)),
            ElementId::from(("result", id)),
        )
    } else {
        (
            ElementId::from(SharedString::from(format!("result-row-{id}-{dup}"))),
            ElementId::from(SharedString::from(format!("result-{id}-{dup}"))),
        )
    }
}

/// 为底栏候选动作按钮派生基于 `action.id` 的稳定元素标识。
///
/// 重复 `action.id` 时将序号附加在固定前缀上（`footer-action#{dup}:`），
/// 避免与本身包含 `#1` 的合法 `action.id` 发生碰撞。
/// 参数：`actions` - 底栏动作切片；`index` - 目标动作下标（须小于 `actions.len()`）。
/// 返回：唯一稳定的 `SharedString` 元素标识。
fn footer_action_element_id(actions: &[ActionInfo], index: usize) -> SharedString {
    let action_id = actions[index].id.as_str();
    let dup = actions[..index]
        .iter()
        .filter(|other| other.id == action_id)
        .count();
    if dup == 0 {
        format!("footer-action:{action_id}").into()
    } else {
        format!("footer-action#{dup}:{action_id}").into()
    }
}

/// 隐藏方式用于稳定元素 ID 的键。
fn exclusion_key(kind: &ExclusionKind) -> &'static str {
    match kind {
        ExclusionKind::Exact => "exact",
        ExclusionKind::PathPrefix => "path-prefix",
        ExclusionKind::Contains => "contains",
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use gpui_kit::{ElementId, SharedString};

    use super::{
        SearchUpdateBadge, UPDATE_ARROW_UP_SVG, footer_action_element_id,
        project_search_update_badge, resolve_update_prompt_slots, search_result_element_ids,
        should_show_inline_update_strip, should_show_update_progress_bar,
    };
    use crate::search::model::{ActionInfo, Mode, SearchItem};

    /// 构造仅携带指定领域 `id` 的最小 `SearchItem` 测试夹具。
    fn make_item(id: u64) -> SearchItem {
        SearchItem {
            id,
            title: format!("Item {id}").into(),
            subtitle: SharedString::default(),
            title_highlights: Vec::new(),
            subtitle_highlights: Vec::new(),
            icon: None,
            actions: Vec::new(),
            target_type: String::new(),
            user_arg_count: 0,
            source_badge: None,
            plugin_trigger: None,
        }
    }

    /// 构造仅携带指定动作 `id` 的最小 `ActionInfo` 测试夹具。
    fn make_action(id: &str) -> ActionInfo {
        ActionInfo {
            id: id.to_string(),
            label: id.to_string(),
            is_default: false,
            shortcut_key: String::new(),
            enters_session: false,
            keep_window_open: false,
        }
    }

    #[test]
    fn search_result_element_ids_stay_stable_across_prepend_and_reorder() {
        let before = vec![make_item(101), make_item(202)];
        let (row_202_before, item_202_before) = search_result_element_ids(&before, 1);

        let reordered = vec![make_item(303), make_item(202), make_item(101)];
        let (row_202_after, item_202_after) = search_result_element_ids(&reordered, 1);

        assert_eq!(row_202_after, row_202_before);
        assert_eq!(item_202_after, item_202_before);
        assert_eq!(row_202_after, ElementId::from(("result-row", 202_u64)));
        assert_eq!(item_202_after, ElementId::from(("result", 202_u64)));
    }

    #[test]
    fn search_result_element_ids_disambiguate_duplicate_ids_without_collision() {
        let items = vec![make_item(0), make_item(0), make_item(0), make_item(1)];
        let pairs: Vec<_> = (0..items.len())
            .map(|idx| search_result_element_ids(&items, idx))
            .collect();

        let row_ids: HashSet<_> = pairs.iter().map(|(row, _)| row.clone()).collect();
        let item_ids: HashSet<_> = pairs.iter().map(|(_, item)| item.clone()).collect();
        assert_eq!(row_ids.len(), 4);
        assert_eq!(item_ids.len(), 4);

        assert_eq!(pairs[0].0, ElementId::from(("result-row", 0_u64)));
        assert_eq!(pairs[0].1, ElementId::from(("result", 0_u64)));
        assert_eq!(
            pairs[1].0,
            ElementId::from(SharedString::from("result-row-0-1"))
        );
        assert_eq!(
            pairs[1].1,
            ElementId::from(SharedString::from("result-0-1"))
        );
        assert_eq!(
            pairs[2].0,
            ElementId::from(SharedString::from("result-row-0-2"))
        );
        assert_eq!(
            pairs[2].1,
            ElementId::from(SharedString::from("result-0-2"))
        );
    }

    #[test]
    fn footer_action_element_id_tracks_action_id_and_disambiguates_duplicates() {
        let before = vec![make_action("open"), make_action("reveal")];
        let reveal_before = footer_action_element_id(&before, 1);
        assert_eq!(reveal_before, SharedString::from("footer-action:reveal"));

        let prepended = vec![
            make_action("copy"),
            make_action("open"),
            make_action("reveal"),
        ];
        assert_eq!(footer_action_element_id(&prepended, 2), reveal_before);

        let dup_and_adversarial =
            vec![make_action("run"), make_action("run"), make_action("run#1")];
        let ids: Vec<_> = (0..dup_and_adversarial.len())
            .map(|idx| footer_action_element_id(&dup_and_adversarial, idx))
            .collect();
        assert_eq!(
            ids,
            vec![
                SharedString::from("footer-action:run"),
                SharedString::from("footer-action#1:run"),
                SharedString::from("footer-action:run#1"),
            ]
        );
        assert_eq!(ids.iter().cloned().collect::<HashSet<_>>().len(), 3);
    }

    #[gpui_kit::test]
    async fn highlighted_result_row_renders_without_panic_and_reuses_layout_nodes(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        use std::path::PathBuf;
        use std::sync::Arc;
        use std::sync::atomic::{AtomicU64, Ordering};

        use gpui_kit::test::TestWindowExt as _;
        use gpui_kit::{AppContext as _, Bounds, Point, WindowBounds, WindowOptions, px, size};
        use hare_core::core::agent::AgentHistoryStore;
        use hare_core::core::config::ConfigManager;
        use hare_core::core::i18n::I18nManager;
        use hare_core::plugin_framework::plugin_manager::PluginManager;
        use hare_core::sdk::HostApi;
        use hare_core::state::app_state::AppState;
        use hare_plugin_api::HighlightSpan;
        use hare_plugin_api::host::PluginHandle;
        use hare_plugin_api::mock::helpers::mock_platform_services;
        use hare_plugin_api::mock::{
            StubModelService, StubParameterResolver, StubStorageService, StubThemeProvider,
        };
        use hare_plugin_api::plugin::{ListItem, ResultAction};
        use hare_plugin_api::services::IconRequest;
        use hare_plugin_api::services::resource::AppResourceService;
        use hare_plugin_api::services::storage::storage_service::StorageService;
        use hare_plugin_api::services::timer::TokioTimerManager;

        use crate::host::GpuiHost;
        use crate::search::view::SearchView;
        use crate::theme::apply_global_theme;

        static SEQ: AtomicU64 = AtomicU64::new(1);
        let dir = std::env::temp_dir().join(format!(
            "hare-highlight-render-test-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create temp dir");

        let state = Arc::new(AppState::new());
        let mut platform = mock_platform_services();
        platform.theme_provider = Arc::new(StubThemeProvider);
        let caps = platform.capabilities.clone();
        let host_api = Arc::new(
            HostApi::builder("mock_icons".to_string())
                .platform(platform)
                .parameter_resolver(Arc::new(StubParameterResolver))
                .timer_manager(Arc::new(TokioTimerManager::new()))
                .storage_service(Arc::new(StubStorageService) as Arc<dyn StorageService>)
                .app_resource(Arc::new(AppResourceService::new("mock_icons".to_string())))
                .model_service(Arc::new(StubModelService))
                .notify_callback(|_, _| {})
                .hide_window_callback(|| {})
                .show_window_callback(|| {})
                .is_window_visible_callback(|| false)
                .set_window_position_callback(|_, _| {})
                .build()
                .expect("build HostApi"),
        );
        let core_handle = Arc::new(PluginHandle::new(
            "__test-core__".to_string(),
            Default::default(),
            caps,
            host_api.clone(),
        ));
        state.set_host_api(host_api);
        state.set_core_handle(core_handle);
        let locales_dir =
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../crates/hare-core/locales");
        state.set_i18n_manager(I18nManager::load(locales_dir));
        state.set_agent_history_store(Arc::new(AgentHistoryStore::in_memory()));
        state.set_plugin_manager(Arc::new(PluginManager::new()));
        state.set_config_manager(Arc::new(ConfigManager::new(dir.clone())));

        cx.executor().allow_parking();
        let (command_tx, _command_rx) = tokio::sync::mpsc::unbounded_channel();
        let host = Arc::new(GpuiHost::new(
            command_tx,
            cx.foreground_executor().to_send(),
        ));
        state.set_host(host.clone());

        let state_init = state.clone();
        let host_init = host.clone();
        cx.update(move |cx| {
            gpui_kit::init(cx);
            cx.set_reduce_motion(true);
            apply_global_theme(&state_init, &host_init, cx);
        });

        let open_task = cx.update(|cx| {
            gpui_kit::open_window(
                WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(Bounds {
                        origin: Point::default(),
                        size: size(px(680.), px(420.)),
                    })),
                    ..Default::default()
                },
                cx,
                move |window, cx| {
                    cx.new(|cx| SearchView::new(state.clone(), host.clone(), None, window, cx))
                },
            )
        });
        let (window, view) = open_task.await.expect("open search window");

        let make_list_item = |id: u64,
                              title: &str,
                              subtitle: &str,
                              title_hl: Vec<HighlightSpan>,
                              subtitle_hl: Vec<HighlightSpan>| {
            SearchItem::from_list_item(
                ListItem {
                    id,
                    title: title.to_string(),
                    subtitle: subtitle.to_string(),
                    icon: IconRequest::Data(String::new()),
                    score: 1.0,
                    actions: vec![ResultAction {
                        id: "open".to_string(),
                        label: "打开".to_string(),
                        icon: IconRequest::Data(String::new()),
                        is_default: true,
                        shortcut_key: String::new(),
                        enters_session: false,
                        keep_window_open: false,
                    }],
                    target_type: "File".to_string(),
                    user_arg_count: 0,
                    has_system_params: false,
                    trigger_keywords: Vec::new(),
                    source_badge: None,
                    plugin_trigger: None,
                    title_highlights: title_hl,
                    subtitle_highlights: subtitle_hl,
                },
                None,
            )
        };

        let bidi_title = "report\u{202E}fdp.exe";
        let bidi_exe_start = bidi_title.find("exe").expect("exe start") as u32;
        let long_path = "C:\\Users\\alice\\very\\deep\\nested\\development\\workspace\\repositories\\opensource\\hare\\src\\main.rs";
        let long_src_start = long_path.find("src").expect("src start") as u32;
        let long_main_start = long_path.find("main").expect("main start") as u32;
        let cjk_title = "项目搜索报告.md";
        let cjk_hl_start = cjk_title.find("搜索").expect("cjk start") as u32;
        let cjk_hl_end = cjk_hl_start + "搜索".len() as u32;

        cx.update_window(window, |_, window, cx| {
            view.update(cx, |search, cx| {
                search.query = "main".into();
                search.results = vec![
                    make_list_item(
                        1,
                        "main.rs",
                        long_path,
                        vec![HighlightSpan { start: 0, end: 4 }],
                        vec![
                            HighlightSpan {
                                start: long_src_start,
                                end: long_src_start + 3,
                            },
                            HighlightSpan {
                                start: long_main_start,
                                end: long_main_start + 4,
                            },
                        ],
                    ),
                    make_list_item(
                        2,
                        cjk_title,
                        "C:\\Docs\\项目搜索报告.md",
                        vec![HighlightSpan {
                            start: cjk_hl_start,
                            end: cjk_hl_end,
                        }],
                        Vec::new(),
                    ),
                    make_list_item(
                        3,
                        bidi_title,
                        "C:\\Downloads\\report\u{202E}fdp.exe",
                        vec![
                            HighlightSpan { start: 0, end: 6 },
                            HighlightSpan {
                                start: bidi_exe_start,
                                end: bidi_title.len() as u32,
                            },
                            HighlightSpan {
                                start: 999,
                                end: 1010,
                            },
                            HighlightSpan { start: 7, end: 8 },
                        ],
                        Vec::new(),
                    ),
                    make_list_item(4, "plain.txt", "C:\\plain.txt", Vec::new(), Vec::new()),
                ];
                search.selected = Some(0);
                cx.notify();
            });
            window.render_frame(cx);
            window.reset_layout_stats();

            // 第二帧切换选中项触发重绘，确认高亮行与普通行均无 panic 且复用布局节点。
            view.update(cx, |search, cx| {
                search.selected = Some(1);
                cx.notify();
            });
            window.render_frame(cx);

            let stats = window.layout_stats();
            assert!(
                stats.frames >= 1,
                "高亮结果列表重绘应至少完成 1 帧布局，实际 stats = {stats:?}"
            );
            assert!(
                stats.nodes_reused > 0,
                "高亮结果行跨帧渲染应复用布局节点，实际 stats = {stats:?}"
            );
        })
        .expect("render highlighted result rows without panic");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn project_search_update_badge_covers_all_states_and_session_dismissal() {
        use hare_core::updater::{
            DownloadMirror, InstallKind, InstallerAsset, ReleaseInfo, UpdateFailureStage,
            UpdateSource, UpdateState,
        };

        let sample_release = |version: &str, with_asset: bool| ReleaseInfo {
            version: version.to_string(),
            tag_name: format!("v{version}"),
            source: UpdateSource::Cnb,
            release_url: format!("https://cnb.cool/0o00o0/Hare/-/releases/tag/v{version}"),
            published_at: None,
            notes: String::new(),
            installer_asset: with_asset.then(|| InstallerAsset {
                name: format!("Hare-{version}-windows-x64-setup.exe"),
                download_urls: vec![DownloadMirror {
                    source: UpdateSource::Cnb,
                    url: format!(
                        "https://cnb.cool/0o00o0/Hare/-/releases/download/v{version}/setup.exe"
                    ),
                }],
                size: 1024,
                sha256: "a".repeat(64),
            }),
        };

        assert_eq!(
            project_search_update_badge(&UpdateState::Idle, InstallKind::WindowsInstaller, None),
            None
        );
        assert_eq!(
            project_search_update_badge(
                &UpdateState::Checking,
                InstallKind::WindowsInstaller,
                None
            ),
            None
        );
        assert_eq!(
            project_search_update_badge(
                &UpdateState::UpToDate {
                    checked_at_ms: 1,
                    source: UpdateSource::Cnb,
                },
                InstallKind::WindowsInstaller,
                None,
            ),
            None
        );
        assert_eq!(
            project_search_update_badge(
                &UpdateState::Failed {
                    stage: UpdateFailureStage::Check,
                    message: "err".to_string(),
                    release: None,
                },
                InstallKind::WindowsInstaller,
                None,
            ),
            None
        );

        let avail_auto = UpdateState::Available(sample_release("0.2.1", true));
        assert_eq!(
            project_search_update_badge(&avail_auto, InstallKind::WindowsInstaller, None),
            Some(SearchUpdateBadge::Available {
                version: "0.2.1".to_string(),
                can_auto_install: true,
                release_url: "https://cnb.cool/0o00o0/Hare/-/releases/tag/v0.2.1".to_string(),
            })
        );
        assert_eq!(
            project_search_update_badge(&avail_auto, InstallKind::WindowsPortable, None),
            Some(SearchUpdateBadge::Available {
                version: "0.2.1".to_string(),
                can_auto_install: false,
                release_url: "https://cnb.cool/0o00o0/Hare/-/releases/tag/v0.2.1".to_string(),
            })
        );
        assert_eq!(
            project_search_update_badge(&avail_auto, InstallKind::WindowsInstaller, Some("0.2.1")),
            None,
            "同版本忽略后应隐藏提示"
        );
        assert_eq!(
            project_search_update_badge(
                &UpdateState::Available(sample_release("0.2.2", true)),
                InstallKind::WindowsInstaller,
                Some("0.2.1")
            ),
            Some(SearchUpdateBadge::Available {
                version: "0.2.2".to_string(),
                can_auto_install: true,
                release_url: "https://cnb.cool/0o00o0/Hare/-/releases/tag/v0.2.2".to_string(),
            }),
            "更高版本到达时应自动重新提示"
        );

        let downloading = UpdateState::Downloading {
            release: sample_release("0.2.1", true),
            active_source: UpdateSource::Cnb,
            downloaded_bytes: 64,
            total_bytes: Some(100),
        };
        assert_eq!(
            project_search_update_badge(&downloading, InstallKind::WindowsInstaller, Some("0.2.1")),
            Some(SearchUpdateBadge::Downloading {
                version: "0.2.1".to_string(),
                active_source: UpdateSource::Cnb,
                downloaded_bytes: 64,
                total_bytes: Some(100),
                percent: Some(64),
            }),
            "活跃下载态不受旧版本忽略标记屏蔽"
        );

        let downloading_unknown = UpdateState::Downloading {
            release: sample_release("0.2.1", true),
            active_source: UpdateSource::Github,
            downloaded_bytes: 512,
            total_bytes: None,
        };
        assert_eq!(
            project_search_update_badge(&downloading_unknown, InstallKind::WindowsInstaller, None),
            Some(SearchUpdateBadge::Downloading {
                version: "0.2.1".to_string(),
                active_source: UpdateSource::Github,
                downloaded_bytes: 512,
                total_bytes: None,
                percent: None,
            })
        );

        let installing = UpdateState::Installing {
            release: sample_release("0.2.1", true),
        };
        assert_eq!(
            project_search_update_badge(&installing, InstallKind::WindowsInstaller, Some("0.2.1")),
            Some(SearchUpdateBadge::Installing {
                version: "0.2.1".to_string()
            })
        );

        let failed_download = UpdateState::Failed {
            stage: UpdateFailureStage::Download,
            message: "timeout".to_string(),
            release: Some(sample_release("0.2.1", true)),
        };
        assert_eq!(
            project_search_update_badge(&failed_download, InstallKind::WindowsInstaller, None),
            Some(SearchUpdateBadge::Failed {
                stage: UpdateFailureStage::Download,
                message: "timeout".to_string(),
                version: "0.2.1".to_string(),
                release_url: Some("https://cnb.cool/0o00o0/Hare/-/releases/tag/v0.2.1".to_string()),
                can_retry_install: true,
            })
        );
        assert_eq!(
            project_search_update_badge(
                &failed_download,
                InstallKind::WindowsInstaller,
                Some("0.2.1")
            ),
            None
        );

        let just_updated = UpdateState::JustUpdated {
            from_version: "0.2.0".to_string(),
            version: "0.2.1".to_string(),
            release_url: Some("https://github.com/1gcat/Hare/releases/tag/v0.2.1".to_string()),
        };
        assert_eq!(
            project_search_update_badge(&just_updated, InstallKind::WindowsInstaller, None),
            Some(SearchUpdateBadge::JustUpdated {
                version: "0.2.1".to_string(),
                release_url: Some("https://github.com/1gcat/Hare/releases/tag/v0.2.1".to_string()),
            })
        );

        let svg = std::str::from_utf8(UPDATE_ARROW_UP_SVG).expect("SVG 须为合法 UTF-8");
        assert!(svg.contains("currentColor") && !svg.contains('#'));
    }

    #[test]
    fn resolve_update_prompt_slots_hands_off_cleanly_between_search_bar_and_footer() {
        use hare_core::updater::{UpdateFailureStage, UpdateSource};

        let avail = SearchUpdateBadge::Available {
            version: "0.2.1".to_string(),
            can_auto_install: true,
            release_url: String::new(),
        };
        let manual_avail = SearchUpdateBadge::Available {
            version: "0.2.1".to_string(),
            can_auto_install: false,
            release_url: "https://github.com/1gcat/Hare/releases/tag/v0.2.1".to_string(),
        };
        let downloading = SearchUpdateBadge::Downloading {
            version: "0.2.1".to_string(),
            active_source: UpdateSource::Cnb,
            downloaded_bytes: 50,
            total_bytes: Some(100),
            percent: Some(50),
        };
        let failed = SearchUpdateBadge::Failed {
            stage: UpdateFailureStage::Download,
            message: "err".to_string(),
            version: "0.2.1".to_string(),
            release_url: None,
            can_retry_install: true,
        };
        let just_updated = SearchUpdateBadge::JustUpdated {
            version: "0.2.1".to_string(),
            release_url: None,
        };

        assert_eq!(
            resolve_update_prompt_slots(None, Mode::Search, false, false, true),
            (false, false)
        );
        assert_eq!(
            resolve_update_prompt_slots(Some(&avail), Mode::Search, false, false, true),
            (true, false),
            "空输入且无错误时由搜索栏胶囊承担单一视觉焦点"
        );
        assert_eq!(
            resolve_update_prompt_slots(Some(&avail), Mode::Search, false, false, false),
            (false, true),
            "开始输入后搜索栏胶囊退让，由底栏设置圆点承接余光提示"
        );
        assert_eq!(
            resolve_update_prompt_slots(Some(&just_updated), Mode::Search, false, false, false),
            (false, false),
            "刚更新完成态打字时不应点亮底栏待更新圆点"
        );
        assert_eq!(
            resolve_update_prompt_slots(Some(&avail), Mode::Search, false, true, true),
            (false, true),
            "存在错误状态文本时搜索栏优先让位给错误提示，底栏圆点兜底"
        );
        assert_eq!(
            resolve_update_prompt_slots(Some(&avail), Mode::Search, true, false, true),
            (false, false)
        );
        assert_eq!(
            resolve_update_prompt_slots(Some(&avail), Mode::PluginPanel, false, false, true),
            (false, false)
        );

        // 2px 进度线在 Downloading / Installing / Failed 态即使打字也保持可见
        assert!(should_show_update_progress_bar(
            Some(&downloading),
            Mode::Search,
            false
        ));
        assert!(should_show_update_progress_bar(
            Some(&failed),
            Mode::Search,
            false
        ));
        assert!(!should_show_update_progress_bar(
            Some(&avail),
            Mode::Search,
            false
        ));
        assert!(!should_show_update_progress_bar(
            Some(&just_updated),
            Mode::Search,
            false
        ));

        // 紧凑内联条仅在空输入且处于 Failed 或非自动安装 Available 时展示
        assert!(should_show_inline_update_strip(
            true,
            Some(&failed),
            Mode::Search,
            false,
            true
        ));
        assert!(should_show_inline_update_strip(
            true,
            Some(&manual_avail),
            Mode::Search,
            false,
            true
        ));
        assert!(!should_show_inline_update_strip(
            true,
            Some(&avail),
            Mode::Search,
            false,
            true
        ));
        assert!(!should_show_inline_update_strip(
            true,
            Some(&failed),
            Mode::Search,
            false,
            false
        ));
    }

    #[gpui_kit::test]
    async fn update_prompt_renders_across_states_dismisses_and_opens_about(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        use std::path::PathBuf;
        use std::sync::Arc;
        use std::sync::atomic::{AtomicU64, Ordering};

        use gpui_kit::test::TestWindowExt as _;
        use gpui_kit::{AppContext as _, Bounds, Point, WindowBounds, WindowOptions, px, size};
        use hare_core::core::agent::AgentHistoryStore;
        use hare_core::core::config::ConfigManager;
        use hare_core::core::host::Host as _;
        use hare_core::core::i18n::I18nManager;
        use hare_core::plugin_framework::plugin_manager::PluginManager;
        use hare_core::sdk::HostApi;
        use hare_core::state::app_state::AppState;
        use hare_core::updater::{
            DownloadMirror, InstallKind, InstallerAsset, ReleaseInfo, UpdateFailureStage,
            UpdateManager, UpdateSource, UpdateState,
        };
        use hare_plugin_api::host::{OpenTarget, PluginHandle};
        use hare_plugin_api::mock::helpers::mock_platform_services;
        use hare_plugin_api::mock::{
            StubModelService, StubParameterResolver, StubShellExecutor, StubStorageService,
            StubThemeProvider,
        };
        use hare_plugin_api::services::resource::AppResourceService;
        use hare_plugin_api::services::storage::storage_service::StorageService;
        use hare_plugin_api::services::timer::TokioTimerManager;

        use crate::host::{GpuiHost, HostEvent};
        use crate::search::metrics::INLINE_UPDATE_STRIP_HEIGHT;
        use crate::search::view::SearchView;
        use crate::theme::apply_global_theme;

        static SEQ: AtomicU64 = AtomicU64::new(1);
        let dir = std::env::temp_dir().join(format!(
            "hare-search-update-pill-test-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create temp dir");
        let isolated_update_dir = dir.join("updates");

        let make_release = |version: &str, with_asset: bool| ReleaseInfo {
            version: version.to_string(),
            tag_name: format!("v{version}"),
            source: UpdateSource::Cnb,
            release_url: format!("https://cnb.cool/0o00o0/Hare/-/releases/tag/v{version}"),
            published_at: None,
            notes: "## 更新记录\n- 优化体验".to_string(),
            installer_asset: with_asset.then(|| InstallerAsset {
                name: format!("Hare-{version}-windows-x64-setup.exe"),
                download_urls: vec![DownloadMirror {
                    source: UpdateSource::Cnb,
                    // 仅指向本地无效回环端口，杜绝单测发起外网连接
                    url: "https://127.0.0.1:1/setup.exe".to_string(),
                }],
                size: 1024,
                sha256: "a".repeat(64),
            }),
        };

        let state = Arc::new(AppState::new());
        let shell = Arc::new(StubShellExecutor::default());
        let mut platform = mock_platform_services();
        platform.shell_executor = shell.clone();
        platform.theme_provider = Arc::new(StubThemeProvider);
        let caps = platform.capabilities.clone();
        let host_api = Arc::new(
            HostApi::builder("mock_icons".to_string())
                .platform(platform)
                .parameter_resolver(Arc::new(StubParameterResolver))
                .timer_manager(Arc::new(TokioTimerManager::new()))
                .storage_service(Arc::new(StubStorageService) as Arc<dyn StorageService>)
                .app_resource(Arc::new(AppResourceService::new("mock_icons".to_string())))
                .model_service(Arc::new(StubModelService))
                .notify_callback(|_, _| {})
                .hide_window_callback(|| {})
                .show_window_callback(|| {})
                .is_window_visible_callback(|| false)
                .set_window_position_callback(|_, _| {})
                .build()
                .expect("build HostApi"),
        );
        let core_handle = Arc::new(PluginHandle::new(
            "__test-core__".to_string(),
            Default::default(),
            caps,
            host_api.clone(),
        ));
        state.set_host_api(host_api);
        state.set_core_handle(core_handle);
        let locales_dir =
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../crates/hare-core/locales");
        state.set_i18n_manager(I18nManager::load(locales_dir));
        state.set_agent_history_store(Arc::new(AgentHistoryStore::in_memory()));
        state.set_plugin_manager(Arc::new(PluginManager::new()));
        state.set_config_manager(Arc::new(ConfigManager::new(dir.clone())));
        state.set_updater(Arc::new(UpdateManager::with_initial_state_in_dir(
            InstallKind::WindowsInstaller,
            UpdateState::Available(make_release("0.2.1", true)),
            isolated_update_dir.clone(),
        )));

        cx.executor().allow_parking();
        let (command_tx, _command_rx) = tokio::sync::mpsc::unbounded_channel();
        let host = Arc::new(GpuiHost::new(
            command_tx,
            cx.foreground_executor().to_send(),
        ));
        state.set_host(host.clone());

        let state_init = state.clone();
        let host_init = host.clone();
        cx.update(move |cx| {
            gpui_kit::init(cx);
            cx.set_reduce_motion(true);
            apply_global_theme(&state_init, &host_init, cx);
        });

        let state_for_window = state.clone();
        let host_for_window = host.clone();
        let open_task = cx.update(|cx| {
            gpui_kit::open_window(
                WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(Bounds {
                        origin: Point::default(),
                        size: size(px(680.), px(420.)),
                    })),
                    ..Default::default()
                },
                cx,
                move |window, cx| {
                    cx.new(|cx| {
                        SearchView::new(state_for_window, host_for_window, None, window, cx)
                    })
                },
            )
        });
        let (window, view) = open_task.await.expect("open search window");

        cx.update_window(window, |_, window, cx| {
            // 1. 折叠单栏态 + Windows 安装版 Available 渲染，点击就地开下且不跳关于页
            window.render_frame(cx);
            assert_eq!(
                view.read(cx).current_update_badge(),
                Some(SearchUpdateBadge::Available {
                    version: "0.2.1".to_string(),
                    can_auto_install: true,
                    release_url: "https://cnb.cool/0o00o0/Hare/-/releases/tag/v0.2.1".to_string(),
                })
            );
            view.update(cx, |search, cx| {
                search.start_update_install(window, cx);
            });
            assert!(
                host.take_pending_settings_target().is_none(),
                "安装版点击搜索栏更新胶囊应就地开始下载，不得跳去设置关于页"
            );
            assert!(
                matches!(state.updater().snapshot(), UpdateState::Downloading { .. }),
                "就地触发更新后后端状态应立即进入 Downloading"
            );
            view.update(cx, |search, cx| {
                search.cancel_update_download(window, cx);
            });

            // 2. 便携版 Available：点击切换展开紧凑引导条（验证窗口高度增长），Escape 优先收起条且不隐藏窗口
            state.set_updater(Arc::new(UpdateManager::with_initial_state_in_dir(
                InstallKind::WindowsPortable,
                UpdateState::Available(make_release("0.2.1", false)),
                isolated_update_dir.clone(),
            )));
            view.update(cx, |search, cx| {
                search.on_host_event(HostEvent::UpdateStateChanged, window, cx);
            });
            let base_height = view
                .read(cx)
                .last_requested_height()
                .expect("初始折叠态应已记录下发窗口高度");
            host.show_main_window();
            view.update(cx, |search, cx| {
                search.toggle_update_strip(window, cx);
            });
            window.render_frame(cx);
            assert!(view.read(cx).is_inline_update_strip_visible());
            let expanded_height = view
                .read(cx)
                .last_requested_height()
                .expect("展开内联条后应已记录下发窗口高度");
            assert!(
                (expanded_height - (base_height + INLINE_UPDATE_STRIP_HEIGHT)).abs() < 0.5,
                "展开内联条后窗口高度应增加 {INLINE_UPDATE_STRIP_HEIGHT}px，实际 {base_height} -> {expanded_height}"
            );
            view.update(cx, |search, cx| {
                search.handle_key(
                    &gpui_kit::KeyDownEvent {
                        keystroke: gpui_kit::Keystroke::parse("escape").unwrap(),
                        is_held: false,
                        prefer_character_input: false,
                    },
                    window,
                    cx,
                );
            });
            assert!(
                !view.read(cx).is_inline_update_strip_visible(),
                "Escape 应优先收起已展开的内联更新条"
            );
            assert!(
                host.is_main_window_visible_flag(),
                "Escape 收起内联更新条时不得顺带隐藏搜索窗"
            );
            let restored_height = view
                .read(cx)
                .last_requested_height()
                .expect("收起内联条后应已记录下发窗口高度");
            assert!(
                (restored_height - base_height).abs() < 0.5,
                "收起内联条后窗口高度应恢复原值，实际 {restored_height} vs {base_height}"
            );

            // 便携版打开外部下载页应收起内联条并经 core_handle 调用外部打开
            view.update(cx, |search, cx| {
                search.toggle_update_strip(window, cx);
                search.open_update_release_url(
                    "https://cnb.cool/0o00o0/Hare/-/releases/tag/v0.2.1".to_string(),
                    window,
                    cx,
                );
            });
            assert!(!view.read(cx).is_inline_update_strip_visible());

            // 3. 展开主页态 + Downloading（含 2px 进度线）渲染
            state.set_updater(Arc::new(UpdateManager::with_initial_state_in_dir(
                InstallKind::WindowsInstaller,
                UpdateState::Downloading {
                    release: make_release("0.2.1", true),
                    active_source: UpdateSource::Cnb,
                    downloaded_bytes: 640,
                    total_bytes: Some(1000),
                },
                isolated_update_dir.clone(),
            )));
            view.update(cx, |search, cx| {
                search.home_enabled = true;
                search.on_host_event(HostEvent::UpdateStateChanged, window, cx);
            });
            window.render_frame(cx);

            // 4. Installing → Available 触发 UAC 取消短暂提示
            state.set_updater(Arc::new(UpdateManager::with_initial_state_in_dir(
                InstallKind::WindowsInstaller,
                UpdateState::Installing {
                    release: make_release("0.2.1", true),
                },
                isolated_update_dir.clone(),
            )));
            view.update(cx, |search, cx| {
                search.on_host_event(HostEvent::UpdateStateChanged, window, cx);
            });
            window.render_frame(cx);

            state.set_updater(Arc::new(UpdateManager::with_initial_state_in_dir(
                InstallKind::WindowsInstaller,
                UpdateState::Available(make_release("0.2.1", true)),
                isolated_update_dir.clone(),
            )));
            view.update(cx, |search, cx| {
                search.on_host_event(HostEvent::UpdateStateChanged, window, cx);
            });
            assert!(
                view.read(cx).update_uac_cancelled_notice,
                "Installing 回退到 Available 时应显示 UAC 取消短时提示"
            );
            window.render_frame(cx);

            // 5. Failed(Download) 到达自动展开内联错误条；经真实输入变更收起条且 2px 红线仍保底可见
            state.set_updater(Arc::new(UpdateManager::with_initial_state_in_dir(
                InstallKind::WindowsInstaller,
                UpdateState::Failed {
                    stage: UpdateFailureStage::Download,
                    message: "network error".to_string(),
                    release: Some(make_release("0.2.1", true)),
                },
                isolated_update_dir.clone(),
            )));
            view.update(cx, |search, cx| {
                search.home_enabled = false;
                search.on_host_event(HostEvent::UpdateStateChanged, window, cx);
            });
            assert!(
                view.read(cx).is_inline_update_strip_visible(),
                "首次进入下载失败态时应自动展开紧凑错误条"
            );
            window.render_frame(cx);

            let input_entity = view.read(cx).input.clone();
            input_entity.update(cx, |input_state, cx| {
                input_state.set_value("hare", window, cx);
            });
            view.update(cx, |search, cx| {
                search.on_input_changed(&input_entity, window, cx);
            });
            assert!(
                !view.read(cx).update_strip_expanded,
                "开始键入查询词时 on_input_changed 应自动收起 update_strip_expanded"
            );
            assert!(!view.read(cx).is_inline_update_strip_visible());
            assert!(should_show_update_progress_bar(
                view.read(cx).current_update_badge().as_ref(),
                view.read(cx).mode,
                false,
            ));
            window.render_frame(cx);

            // 清空输入并重新展开，验证失焦隐藏自动收起内联条且恢复折叠高度
            input_entity.update(cx, |input_state, cx| {
                input_state.set_value("", window, cx);
            });
            view.update(cx, |search, cx| {
                search.query.clear();
                search.results.clear();
                search.active = true;
                search.toggle_update_strip(window, cx);
            });
            assert!(view.read(cx).is_inline_update_strip_visible());
            host.disarm_deactivate_guard();
            view.update(cx, |search, cx| {
                search.on_deactivated(window, cx);
            });
            assert!(
                !view.read(cx).update_strip_expanded,
                "窗口失焦隐藏时必须同步收起已展开的内联更新条"
            );
            let deactivated_height = view
                .read(cx)
                .last_requested_height()
                .expect("失焦收起后应已记录下发窗口高度");
            assert!(
                (deactivated_height - base_height).abs() < 0.5,
                "失焦收起内联条后窗口高度应恢复折叠基准，实际 {deactivated_height} vs {base_height}"
            );

            // 6. 重试路径：有资产时就地进入 Downloading；无资产（如上次安装未完成）打开关于页并立即重新检查
            view.update(cx, |search, cx| {
                search.retry_failed_update(true, window, cx);
            });
            assert!(
                host.take_pending_settings_target().is_none(),
                "持有安装包资产的重试应就地下载，不跳去关于页"
            );
            assert!(matches!(
                state.updater().snapshot(),
                UpdateState::Downloading { .. }
            ));
            view.update(cx, |search, cx| {
                search.cancel_update_download(window, cx);
            });

            state.set_updater(Arc::new(UpdateManager::with_initial_state_in_dir(
                InstallKind::WindowsInstaller,
                UpdateState::Failed {
                    stage: UpdateFailureStage::Install,
                    message: "install incomplete".to_string(),
                    release: Some(make_release("0.2.1", false)),
                },
                isolated_update_dir.clone(),
            )));
            view.update(cx, |search, cx| {
                search.on_host_event(HostEvent::UpdateStateChanged, window, cx);
                search.retry_failed_update(false, window, cx);
            });
            assert_eq!(
                host.take_pending_settings_target(),
                Some(hare_core::core::host::SettingsNavigationTarget::About),
                "无安装包资产的失败重试应打开关于页"
            );
            assert!(
                matches!(
                    state.updater().snapshot(),
                    UpdateState::Checking
                        | UpdateState::Failed {
                            stage: UpdateFailureStage::Check,
                            release: None,
                            ..
                        }
                ),
                "无安装包资产的失败重试应立即发起手动检查，不能滞留在旧 Install 失败态"
            );

            // 7. 会话级忽略 0.2.1 后胶囊隐藏；升至 0.2.2 时自动重新出现
            state.set_updater(Arc::new(UpdateManager::with_initial_state_in_dir(
                InstallKind::WindowsInstaller,
                UpdateState::Available(make_release("0.2.1", true)),
                isolated_update_dir.clone(),
            )));
            view.update(cx, |search, cx| {
                search.query.clear();
                search.dismiss_update_prompt("0.2.1".to_string(), window, cx);
            });
            window.render_frame(cx);
            assert_eq!(view.read(cx).current_update_badge(), None);

            state.set_updater(Arc::new(UpdateManager::with_initial_state_in_dir(
                InstallKind::WindowsInstaller,
                UpdateState::Available(make_release("0.2.2", true)),
                isolated_update_dir.clone(),
            )));
            view.update(cx, |search, cx| {
                search.on_host_event(HostEvent::UpdateStateChanged, window, cx);
            });
            window.render_frame(cx);
            assert_eq!(
                view.read(cx).current_update_badge(),
                Some(SearchUpdateBadge::Available {
                    version: "0.2.2".to_string(),
                    can_auto_install: true,
                    release_url: "https://cnb.cool/0o00o0/Hare/-/releases/tag/v0.2.2".to_string(),
                })
            );

            // 8. JustUpdated 态在窗口未激活时不提前倒计时，经真实显示事件激活后启动自动收敛，确认后立即回到 Idle
            state.set_updater(Arc::new(UpdateManager::with_initial_state_in_dir(
                InstallKind::WindowsInstaller,
                UpdateState::JustUpdated {
                    from_version: "0.2.1".to_string(),
                    version: "0.2.2".to_string(),
                    release_url: Some(
                        "https://cnb.cool/0o00o0/Hare/-/releases/tag/v0.2.2".to_string(),
                    ),
                },
                isolated_update_dir,
            )));
            view.update(cx, |search, cx| {
                search.active = false;
                search.on_host_event(HostEvent::UpdateStateChanged, window, cx);
            });
            assert!(
                view.read(cx).just_updated_ack_task.is_none(),
                "后台隐藏态不得提前启动 JustUpdated 自动收敛倒计时"
            );
            window.render_frame(cx);

            host.attach(0, true);
            host.show_main_window();
            view.update(cx, |search, cx| {
                search.on_host_event(HostEvent::ApplyMainWindowVisibility(true), window, cx);
            });
            assert!(
                view.read(cx).just_updated_ack_task.is_some(),
                "经真实显示事件激活后应启动 JustUpdated 自动收敛倒计时"
            );
            view.update(cx, |search, cx| {
                search.acknowledge_just_updated(true, window, cx);
            });
            assert_eq!(state.updater().snapshot(), UpdateState::Idle);
            assert_eq!(
                host.take_pending_settings_target(),
                Some(hare_core::core::host::SettingsNavigationTarget::About),
                "点击成功胶囊确认并跳转关于页应置位直达标志"
            );
        })
        .expect("render and verify search update prompt lifecycle");

        for _ in 0..40 {
            if !shell.opens.lock().is_empty() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert!(
            shell.opens.lock().iter().any(|target| matches!(
                target,
                OpenTarget::Url(url) if url == "https://cnb.cool/0o00o0/Hare/-/releases/tag/v0.2.1"
            )),
            "点击内联条前往下载应经 core_handle 打开受信任发布页链接"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[gpui_kit::test]
    async fn search_view_renders_builtin_command_and_plugin_settings_badges_in_light_and_dark(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        use std::path::PathBuf;
        use std::sync::Arc;

        use gpui_kit::test::TestWindowExt as _;
        use gpui_kit::{AppContext as _, Bounds, Point, WindowBounds, WindowOptions, px, size};
        use hare_core::core::agent::AgentHistoryStore;
        use hare_core::core::config::ConfigManager;
        use hare_core::core::config::appearance_settings::AppearanceSettings;
        use hare_core::core::i18n::I18nManager;
        use hare_core::plugin_framework::plugin_manager::PluginManager;
        use hare_core::sdk::HostApi;
        use hare_core::state::app_state::AppState;
        use hare_plugin_api::host::PluginHandle;
        use hare_plugin_api::mock::helpers::mock_platform_services;
        use hare_plugin_api::mock::{
            StubModelService, StubParameterResolver, StubStorageService, StubThemeProvider,
        };
        use hare_plugin_api::services::resource::AppResourceService;
        use hare_plugin_api::services::timer::TokioTimerManager;

        use crate::builtin_icons::{BuiltinCommandIcon, BuiltinPluginIcon};
        use crate::host::GpuiHost;
        use crate::search::model::{PluginSettingsIconBase, SearchItemIcon};
        use crate::search::view::SearchView;
        use crate::theme::{SearchPalette, apply_global_theme};

        let dir = std::env::temp_dir().join(format!(
            "hare-search-builtin-icons-test-{}-{}",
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
                .expect("build HostApi"),
        );
        let core_handle = Arc::new(PluginHandle::new(
            "__test-core__".to_string(),
            Default::default(),
            caps,
            host_api.clone(),
        ));
        state.set_host_api(host_api);
        state.set_core_handle(core_handle);
        let locales_dir =
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../crates/hare-core/locales");
        state.set_i18n_manager(I18nManager::load(locales_dir));
        state.set_agent_history_store(Arc::new(AgentHistoryStore::in_memory()));
        state.set_plugin_manager(Arc::new(PluginManager::new()));
        state.set_config_manager(Arc::new(ConfigManager::new(dir.clone())));

        cx.executor().allow_parking();
        let (command_tx, _command_rx) = tokio::sync::mpsc::unbounded_channel();
        let host = Arc::new(GpuiHost::new(
            command_tx,
            cx.foreground_executor().to_send(),
        ));
        state.set_host(host.clone());

        let state_init = state.clone();
        let host_init = host.clone();
        cx.update(move |cx| {
            gpui_kit::init(cx);
            cx.set_reduce_motion(true);
            apply_global_theme(&state_init, &host_init, cx);
        });

        let open_task = cx.update(|cx| {
            gpui_kit::open_window(
                WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(Bounds {
                        origin: Point::default(),
                        size: size(px(680.), px(420.)),
                    })),
                    ..Default::default()
                },
                cx,
                move |window, cx| cx.new(|cx| SearchView::new(state, host, None, window, cx)),
            )
        });
        let (window, view) = open_task.await.expect("open search window");

        let make_row = |id: u64, title: &str, icon: SearchItemIcon| SearchItem {
            id,
            title: title.to_string().into(),
            subtitle: "说明".into(),
            title_highlights: Vec::new(),
            subtitle_highlights: Vec::new(),
            icon: Some(icon),
            actions: vec![make_action("execute")],
            target_type: "BuiltinCommand".to_string(),
            user_arg_count: 0,
            source_badge: None,
            plugin_trigger: None,
        };

        cx.update_window(window, |_, window, cx| {
            view.update(cx, |search, cx| {
                search.query = "设置".to_string();
                search.results = vec![
                    make_row(
                        101,
                        "打开设置",
                        SearchItemIcon::BuiltinCommand(BuiltinCommandIcon::ShowSettings),
                    ),
                    make_row(
                        102,
                        "问 AI",
                        SearchItemIcon::BuiltinCommand(BuiltinCommandIcon::AskAi),
                    ),
                    make_row(
                        103,
                        "退出程序",
                        SearchItemIcon::BuiltinCommand(BuiltinCommandIcon::ExitProgram),
                    ),
                    make_row(
                        104,
                        "打开「文件搜索」插件配置",
                        SearchItemIcon::PluginSettings(PluginSettingsIconBase::Builtin(
                            BuiltinPluginIcon::FileSearch,
                        )),
                    ),
                    make_row(
                        105,
                        "打开「第三方」插件配置",
                        SearchItemIcon::PluginSettings(PluginSettingsIconBase::GenericPlugin),
                    ),
                ];
                search.selected = Some(3);
                search.is_dark = false;
                search.palette =
                    SearchPalette::from_settings(&AppearanceSettings::default(), false);
                search.resize(window);
                cx.notify();
            });
            window.render_frame(cx);
            let badge_104 = window.find("plugin-settings-badge-104");
            assert!(badge_104.bounds().size.width > px(0.0));
            let badge_105 = window.find("plugin-settings-badge-105");
            assert!(badge_105.bounds().size.width > px(0.0));

            window.reset_layout_stats();
            view.update(cx, |search, cx| {
                search.is_dark = true;
                search.palette = SearchPalette::from_settings(&AppearanceSettings::default(), true);
                cx.notify();
            });
            window.render_frame(cx);
            assert!(
                window.try_find("plugin-settings-badge-104").is_some(),
                "深色模式内置插件配置行应继续渲染右下角微齿轮角标"
            );
            assert!(
                window.layout_stats().nodes_reused > 0,
                "切换深色模式重绘内置命令与复合角标行应复用布局节点"
            );
        })
        .expect("render builtin command and plugin settings badges");

        let _ = std::fs::remove_dir_all(&dir);
    }
}
