//! 关于页：版本信息、外部链接跳转与日志归档导出。

use std::path::Path;

use futures::channel::oneshot;
use gpui_kit::base::StyledExt as _;
use gpui_kit::component::button::Button;
use gpui_kit::component::link::Link;
use gpui_kit::component::notification::Notification;
use gpui_kit::component::{h_flex, v_flex, ActiveTheme as _, WindowExt as _};
use gpui_kit::{div, rems, AnyElement, App, Context, IntoElement, ParentElement, Styled, Window};
use hare_core::logging::export_log_archive;
use hare_core::runtime;
use hare_plugin_api::host::OpenTarget;

use super::shell::{
    FlushTarget, SettingsShell, SettingsSubView, SettingsToastTag, SubViewEscapeEffect,
    SubViewGuardState,
};

/// 关于页子视图状态（仅限 `settings` 模块内部使用）。
#[derive(Default)]
pub(super) struct AboutPage {
    /// 日志归档导出是否正在进行中。
    pub(super) log_exporting: bool,
}

impl SettingsSubView for AboutPage {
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
    /// 日志导出是否在途。
    pub(super) fn log_exporting(&self) -> bool {
        self.about.log_exporting
    }

    /// 用系统默认程序打开外部链接。
    /// 参数：`url` - 目标 HTTP/HTTPS 链接。
    pub(super) fn open_url(&self, url: &str) {
        let handle = self.state.get_core_handle();
        let url = url.to_string();
        runtime::spawn(async move {
            if let Err(error) = handle.shell_open(OpenTarget::Url(url)).await {
                tracing::warn!("打开链接失败: {error}");
            }
        });
    }

    /// 用系统文件管理器打开指定目录。
    /// 参数：`dir` - 目标目录路径。
    fn open_folder(&self, dir: &Path) {
        let handle = self.state.get_core_handle();
        let folder = dir.to_string_lossy().into_owned();
        runtime::spawn(async move {
            if let Err(error) = handle.shell_open(OpenTarget::Folder(folder)).await {
                tracing::warn!("打开目录失败: {error}");
            }
        });
    }

    /// 当前应用版本号。
    pub(super) fn version(&self) -> &'static str {
        env!("CARGO_PKG_VERSION")
    }

    /// 选择保存路径并导出当前日志归档。
    /// 参数：`window`/`cx` - GPUI 窗口与视图上下文。
    /// 返回：无；用户取消保存对话框时静默结束。
    pub(super) fn export_logs(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.about.log_exporting {
            return;
        }
        self.about.log_exporting = true;
        cx.notify();
        let (sender, receiver) = oneshot::channel();
        runtime::spawn_blocking(move || {
            let picked = rfd::FileDialog::new()
                .set_file_name("hare-logs.zip")
                .add_filter("zip", &["zip"])
                .save_file();
            let result = picked.map(|path| {
                let result = export_log_archive(&path).map_err(|error| error.to_string());
                (path, result)
            });
            let _ = sender.send(result);
        });
        cx.spawn_in(window, async move |this, cx| {
            let picked = receiver.await.ok().flatten();
            let _ = this.update_in(cx, |this, window, cx| {
                this.about.log_exporting = false;
                match picked {
                    Some((path, Ok(()))) => {
                        let title = this.tr("settings.aboutPage.exportLogsSuccessTitle");
                        let detail = this
                            .tr("settings.aboutPage.exportLogsSuccess")
                            .replace("{path}", &path.display().to_string());
                        let mut note = Notification::success(detail)
                            .title(title)
                            .id1::<SettingsToastTag>("about-export-logs");
                        if let Some(parent) = path.parent().map(Path::to_path_buf) {
                            let view = cx.entity().downgrade();
                            let open_label = this.tr("common.openFolder");
                            note = note.action(move |_, _, cx| {
                                let view = view.clone();
                                let parent = parent.clone();
                                Button::new("about-export-logs-open-folder")
                                    .label(open_label.clone())
                                    .outline()
                                    .on_click(cx.listener(move |toast, _, window, cx| {
                                        let _ = view.update(cx, |shell, _| {
                                            shell.open_folder(&parent);
                                        });
                                        toast.dismiss(window, cx);
                                    }))
                            });
                        }
                        window.push_notification(note, cx);
                    }
                    Some((_, Err(error))) => {
                        let title = this.tr("settings.aboutPage.exportLogsFailedTitle");
                        this.push_settings_error_toast(
                            "about-export-logs-err",
                            &title,
                            &error,
                            window,
                            cx,
                        );
                    }
                    None => {}
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// 关于页：印刷风头部 + 水平细线操作行 + 元数据与外部链接组。
    pub(super) fn render_about(&self, cx: &mut Context<Self>) -> AnyElement {
        let border = cx.theme().border;
        let muted = cx.theme().muted_foreground;
        let mono = cx.theme().mono_font_family.clone();
        let links = [
            ("settings.aboutPage.github", "https://github.com/1gcat/Hare"),
            (
                "settings.aboutPage.issues",
                "https://github.com/1gcat/Hare/issues",
            ),
        ];
        let mut link_row = h_flex().flex_wrap().gap_5().items_center();
        for (label, url) in links {
            link_row = link_row.child(
                Link::new(format!("about-link-{url}"))
                    .text_sm()
                    .on_click(cx.listener(move |this, _, _, _| this.open_url(url)))
                    .child(self.tr(label)),
            );
        }

        v_flex()
            .w_full()
            .max_w(rems(52.))
            .px_6()
            .pt_6()
            .pb_6()
            .gap_5()
            .child(
                v_flex()
                    .pb_4()
                    .border_b_1()
                    .border_color(border)
                    .gap_1()
                    .child(
                        h_flex()
                            .gap_2p5()
                            .items_baseline()
                            .child(div().text_xl().font_semibold().child("Hare"))
                            .child(
                                div()
                                    .font_family(mono)
                                    .text_xs()
                                    .text_color(muted)
                                    .child(format!("v{}", self.version())),
                            ),
                    )
                    .child(
                        div()
                            .text_sm()
                            .text_color(muted)
                            .child(self.tr("settings.aboutPage.tagline")),
                    ),
            )
            // 操作行容器：供日志导出及未来版本检查等行级能力挂载。
            .child(v_flex().w_full().child(self.render_log_row(cx)))
            .child(
                h_flex()
                    .flex_wrap()
                    .gap_6()
                    .text_xs()
                    .text_color(muted)
                    .child(format!(
                        "{}: {}",
                        self.tr("settings.aboutPage.stackLabel"),
                        self.tr("settings.aboutPage.stackValue")
                    ))
                    .child(format!(
                        "{}: {}",
                        self.tr("settings.aboutPage.licenseLabel"),
                        self.tr("settings.aboutPage.licenseValue")
                    ))
                    .child(format!(
                        "{}: {}",
                        self.tr("settings.aboutPage.authorLabel"),
                        self.tr("settings.aboutPage.authorValue")
                    )),
            )
            .child(link_row)
            .child(
                div()
                    .text_xs()
                    .text_color(muted)
                    .child(self.tr("settings.aboutPage.copyright")),
            )
            .into_any_element()
    }

    /// 关于页日志导出水平细线行。
    fn render_log_row(&self, cx: &mut Context<Self>) -> AnyElement {
        h_flex()
            .py_3()
            .gap_3()
            .items_center()
            .border_b_1()
            .border_color(cx.theme().border)
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .gap_1()
                    .child(
                        div()
                            .text_sm()
                            .font_medium()
                            .child(self.tr("settings.aboutPage.logsTitle")),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(cx.theme().muted_foreground)
                            .child(self.tr("settings.aboutPage.exportLogsHint")),
                    ),
            )
            .child(
                Button::new("about-export-logs")
                    .label(self.tr("settings.aboutPage.exportLogs"))
                    .outline()
                    .loading(self.log_exporting())
                    .on_click(cx.listener(|this, _, window, cx| this.export_logs(window, cx))),
            )
            .into_any_element()
    }
}
