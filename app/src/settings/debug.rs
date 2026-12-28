//! 调试检查器页：Plugin Inspector 状态刷新与表格渲染。

use gpui_kit::base::StyledExt as _;
use gpui_kit::component::button::Button;
use gpui_kit::component::spinner::Spinner;
use gpui_kit::component::tag::Tag;
use gpui_kit::component::{ActiveTheme as _, Sizable as _, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{AnyElement, App, Context, IntoElement, ParentElement, Styled, Window, div, rems};
use hare_core::plugin_framework::inspector::InspectorState;
use hare_plugin_api::plugin::PluginKind;

use crate::corner::border_inner_radius;

use super::chrome;
use super::plugins::{plugin_state_label, plugin_state_tag};
use super::shell::{
    FlushTarget, SettingsShell, SettingsSubView, SubViewEscapeEffect, SubViewGuardState,
};

/// 调试检查器子页面状态（仅限 `settings` 模块内部使用）。
#[derive(Default)]
pub(super) struct DebugPage {
    /// 最近一次拉取的 Plugin Inspector 状态快照；未刷新或调试模式关闭时为 `None`。
    pub(super) inspector: Option<InspectorState>,
}

impl SettingsSubView for DebugPage {
    fn guard_state(&self) -> SubViewGuardState {
        SubViewGuardState::default()
    }

    fn has_pending_edits(&self) -> bool {
        false
    }

    fn has_open_overlay(&self, _cx: &App) -> bool {
        false
    }

    fn has_composing_input(&self, _window: &Window, _cx: &App) -> bool {
        false
    }

    fn try_handle_escape(
        &mut self,
        _window: &mut Window,
        _cx: &mut Context<SettingsShell>,
    ) -> SubViewEscapeEffect {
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

impl SettingsShell {
    /// 调试检查器快照引用。
    pub(super) fn inspector(&self) -> Option<&InspectorState> {
        self.debug.inspector.as_ref()
    }

    /// 判断调试检查器页面是否启用。
    pub(super) fn debug_enabled(&self) -> bool {
        self.state.is_debug_mode()
    }

    /// 刷新检查器快照（同时关联插件列表补齐来源、运行态、PID 与重启次数）。
    pub(super) fn refresh_inspector(&mut self, cx: &mut Context<Self>) {
        if !self.state.is_debug_mode() {
            self.debug.inspector = None;
            cx.notify();
            return;
        }
        let Some(inspector) = self.state.get_inspector() else {
            self.debug.inspector = None;
            cx.notify();
            return;
        };
        let config = self.state.get_config_manager();
        let plugins = self
            .state
            .get_plugin_manager()
            .list_plugins(&config, self.state.get_session_dispatcher());
        self.debug.inspector = Some(inspector.snapshot_with_plugins(&config, &plugins));
        cx.notify();
    }

    /// 调试检查器页：紧凑等宽细线表格（数值列右对齐）。
    pub(super) fn render_debug(&self, cx: &mut Context<Self>) -> AnyElement {
        let border = cx.theme().border;
        let muted = cx.theme().muted_foreground;
        let secondary = cx.theme().secondary;
        let radius_lg = cx.theme().radius_lg;
        let mono = cx.theme().mono_font_family.clone();

        let refresh_btn = Button::new("inspector-refresh")
            .label(self.tr("inspector.refresh"))
            .outline()
            .on_click(cx.listener(|this, _, _, cx| this.refresh_inspector(cx)))
            .into_any_element();
        let header = chrome::render_page_header(
            self.tr("inspector.title").into(),
            None,
            Some(refresh_btn),
            cx,
        );
        let mut page = v_flex().w_full().px_6().pt_4().pb_6().gap_4();

        if !self.debug_enabled() {
            return v_flex()
                .w_full()
                .child(header)
                .child(
                    page.child(
                        div()
                            .text_sm()
                            .text_color(muted)
                            .child(self.tr("inspector.disabledTag")),
                    ),
                )
                .into_any_element();
        }
        let Some(inspector) = self.inspector() else {
            return v_flex()
                .w_full()
                .child(header)
                .child(
                    page.child(
                        h_flex()
                            .gap_2()
                            .items_center()
                            .child(Spinner::new().small())
                            .child(
                                div()
                                    .text_sm()
                                    .text_color(muted)
                                    .child(self.tr("settings.loading")),
                            ),
                    ),
                )
                .into_any_element();
        };

        let mut plugins = inspector.registered_plugins.clone();
        plugins.sort_by(|a, b| a.component_id.cmp(&b.component_id));
        let header_radius = border_inner_radius(radius_lg);
        let mut plugin_table = v_flex()
            .border_1()
            .border_color(border)
            .rounded(radius_lg)
            .overflow_hidden()
            .child(
                h_flex()
                    .h_8()
                    .px_3()
                    .gap_2()
                    .items_center()
                    .rounded_tl(header_radius)
                    .rounded_tr(header_radius)
                    .bg(secondary)
                    .border_b_1()
                    .border_color(border)
                    .text_xs()
                    .font_semibold()
                    .text_color(muted)
                    .child(div().flex_1().min_w_0().child(self.tr("inspector.colId")))
                    .child(
                        div()
                            .w(rems(5.))
                            .flex_shrink_0()
                            .child(self.tr("inspector.colKind")),
                    )
                    .child(
                        div()
                            .w(rems(8.))
                            .flex_shrink_0()
                            .child(self.tr("inspector.colType")),
                    )
                    .child(
                        div()
                            .w(rems(5.5))
                            .flex_shrink_0()
                            .child(self.tr("inspector.colState")),
                    )
                    .child(
                        div()
                            .w(rems(4.5))
                            .flex_shrink_0()
                            .text_right()
                            .child(self.tr("inspector.colPid")),
                    )
                    .child(
                        div()
                            .w(rems(4.))
                            .flex_shrink_0()
                            .text_right()
                            .child(self.tr("inspector.colRestarts")),
                    ),
            );

        let total_plugins = plugins.len();
        for (idx, plugin) in plugins.iter().enumerate() {
            let is_third_party = plugin.kind == PluginKind::ThirdParty;
            let kind_label = self.tr(if is_third_party {
                "inspector.kindThirdParty"
            } else {
                "inspector.kindBuiltin"
            });
            let state_text = if is_third_party {
                plugin_state_label(&plugin.state, self)
            } else {
                self.tr(if plugin.enabled {
                    "inspector.enabled"
                } else {
                    "inspector.disabled"
                })
            };
            let state_tag =
                plugin_state_tag(is_third_party, &plugin.state, plugin.enabled, state_text);
            let pid_text = plugin
                .pid
                .map(|p| p.to_string())
                .unwrap_or_else(|| "—".to_string());
            let restart_text = if is_third_party {
                plugin.restart_count.to_string()
            } else {
                "—".to_string()
            };

            plugin_table = plugin_table.child(
                h_flex()
                    .min_h_8()
                    .px_3()
                    .gap_2()
                    .items_center()
                    .when(idx + 1 < total_plugins, |this| {
                        this.border_b_1().border_color(border)
                    })
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .font_family(mono.clone())
                            .text_xs()
                            .child(plugin.component_id.clone()),
                    )
                    .child(
                        div()
                            .w(rems(5.))
                            .flex_shrink_0()
                            .truncate()
                            .text_xs()
                            .text_color(muted)
                            .child(kind_label),
                    )
                    .child(
                        div()
                            .w(rems(8.))
                            .flex_shrink_0()
                            .truncate()
                            .font_family(mono.clone())
                            .text_xs()
                            .text_color(muted)
                            .child(plugin.component_type.clone()),
                    )
                    .child(div().w(rems(5.5)).flex_shrink_0().child(state_tag))
                    .child(
                        div()
                            .w(rems(4.5))
                            .flex_shrink_0()
                            .text_right()
                            .font_family(mono.clone())
                            .text_xs()
                            .text_color(muted)
                            .child(pid_text),
                    )
                    .child(
                        div()
                            .w(rems(4.))
                            .flex_shrink_0()
                            .text_right()
                            .font_family(mono.clone())
                            .text_xs()
                            .text_color(muted)
                            .child(restart_text),
                    ),
            );
        }

        page = page
            .child(
                div().text_xs().font_semibold().text_color(muted).child(
                    self.tr("inspector.pluginsTitle")
                        .replace("{count}", &inspector.registered_plugins.len().to_string()),
                ),
            )
            .child(plugin_table)
            .child(
                div()
                    .pt_2()
                    .text_xs()
                    .font_semibold()
                    .text_color(muted)
                    .child(
                        self.tr("inspector.queriesTitle")
                            .replace("{count}", &inspector.recent_queries.len().to_string())
                            .replace("{total}", &inspector.total_queries_logged.to_string()),
                    ),
            );

        if inspector.recent_queries.is_empty() {
            page = page.child(
                div()
                    .text_sm()
                    .text_color(muted)
                    .child(self.tr("inspector.emptyQueries")),
            );
        } else {
            let mut query_table = v_flex()
                .border_1()
                .border_color(border)
                .rounded(radius_lg)
                .overflow_hidden()
                .child(
                    h_flex()
                        .h_8()
                        .px_3()
                        .gap_2()
                        .items_center()
                        .rounded_tl(header_radius)
                        .rounded_tr(header_radius)
                        .bg(secondary)
                        .border_b_1()
                        .border_color(border)
                        .text_xs()
                        .font_semibold()
                        .text_color(muted)
                        .child(
                            div()
                                .w(rems(7.))
                                .flex_shrink_0()
                                .child(self.tr("inspector.time")),
                        )
                        .child(div().flex_1().min_w_0().child(self.tr("inspector.query")))
                        .child(
                            div()
                                .w(rems(9.))
                                .flex_shrink_0()
                                .child(self.tr("inspector.owner")),
                        )
                        .child(
                            div()
                                .w(rems(5.5))
                                .flex_shrink_0()
                                .child(self.tr("inspector.mode")),
                        )
                        .child(
                            div()
                                .w(rems(4.5))
                                .flex_shrink_0()
                                .child(self.tr("inspector.confidence")),
                        )
                        .child(
                            div()
                                .w(rems(4.5))
                                .flex_shrink_0()
                                .text_right()
                                .child(self.tr("inspector.durationMs")),
                        )
                        .child(
                            div()
                                .w(rems(3.5))
                                .flex_shrink_0()
                                .text_right()
                                .child(self.tr("inspector.resultCount")),
                        ),
                );

            let recent: Vec<_> = inspector.recent_queries.iter().rev().take(80).collect();
            let total_q = recent.len();
            let trace_label = self.tr("inspector.traceId");
            let triggers_label = self.tr("inspector.triggers");
            for (idx, query) in recent.into_iter().enumerate() {
                let confidence = query
                    .search_confidence
                    .as_deref()
                    .unwrap_or("—")
                    .to_string();
                let triggers = if query.matched_triggers.is_empty() {
                    "—".to_string()
                } else {
                    query.matched_triggers.join(", ")
                };
                query_table = query_table.child(
                    v_flex()
                        .px_3()
                        .py_1p5()
                        .gap_1()
                        .when(idx + 1 < total_q, |this| {
                            this.border_b_1().border_color(border)
                        })
                        .font_family(mono.clone())
                        .text_xs()
                        .child(
                            h_flex()
                                .gap_2()
                                .items_center()
                                .child(
                                    div()
                                        .w(rems(7.))
                                        .flex_shrink_0()
                                        .truncate()
                                        .text_color(muted)
                                        .child(query.timestamp.clone()),
                                )
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .truncate()
                                        .child(query.raw_query.clone()),
                                )
                                .child(
                                    div()
                                        .w(rems(9.))
                                        .flex_shrink_0()
                                        .truncate()
                                        .text_color(muted)
                                        .child(query.owner_id.clone()),
                                )
                                .child(div().w(rems(5.5)).flex_shrink_0().child(
                                    Tag::secondary().outline().small().child(query.mode.clone()),
                                ))
                                .child(
                                    div()
                                        .w(rems(4.5))
                                        .flex_shrink_0()
                                        .truncate()
                                        .text_color(muted)
                                        .child(confidence),
                                )
                                .child(
                                    div()
                                        .w(rems(4.5))
                                        .flex_shrink_0()
                                        .text_right()
                                        .text_color(muted)
                                        .child(format!("{} ms", query.duration_ms)),
                                )
                                .child(
                                    div()
                                        .w(rems(3.5))
                                        .flex_shrink_0()
                                        .text_right()
                                        .text_color(muted)
                                        .child(query.result_count.to_string()),
                                ),
                        )
                        .child(
                            div()
                                .pl(rems(7.))
                                .truncate()
                                .text_color(muted)
                                .child(format!(
                                    "{trace_label}: {} · {triggers_label}: {triggers}",
                                    query.trace_id
                                )),
                        ),
                );
            }
            page = page.child(query_table);
        }
        v_flex()
            .w_full()
            .child(header)
            .child(page)
            .into_any_element()
    }
}
