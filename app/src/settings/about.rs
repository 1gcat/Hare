//! 关于页：版本信息、软件更新检查/升级、外部链接跳转与日志归档导出。

use std::path::Path;

use futures::channel::oneshot;
use gpui_kit::base::{Disableable as _, StyledExt as _};
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::link::Link;
use gpui_kit::component::notification::Notification;
use gpui_kit::component::progress::Progress;
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::tab::{Tab, TabBar};
use gpui_kit::component::tag::Tag;
use gpui_kit::component::text::{TextView, TextViewStyle};
use gpui_kit::component::{ActiveTheme as _, Sizable as _, WindowExt as _, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, App, ClickEvent, Context, InteractiveElement as _, IntoElement, MouseButton,
    ParentElement, SharedString, Styled, TestSupportExt as _, Window, div, rems,
};
use hare_core::logging::export_log_archive;
use hare_core::runtime;
use hare_core::updater::{
    CheckTrigger, InstallKind, UpdateChannel, UpdateFailureStage, UpdateSource, UpdateState,
    format_byte_size,
};
use hare_plugin_api::host::OpenTarget;

use super::chrome;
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

    /// 触发一次手动版本检查（交由后端 `UpdateManager` 异步执行）。
    fn check_updates(&self) {
        self.state
            .updater()
            .check_for_updates(&self.state, CheckTrigger::Manual);
    }

    /// 触发 Windows 安装版的自动下载、校验、安装与重启流程。
    fn start_update_install(&self) {
        self.state.updater().download_and_install(&self.state);
    }

    /// 取消当前正在进行的安装包下载。
    fn cancel_update_download(&self) {
        self.state.updater().cancel_download();
    }

    /// 将分发源枚举格式化为本地化短标签（用于关于页来源标识）。
    ///
    /// 参数：`source` - 命中的分发源（GitHub 或 CNB）。
    /// 返回：本地化来源名称文本。
    fn update_source_label(&self, source: UpdateSource) -> String {
        let key = match source {
            UpdateSource::Github => "settings.aboutPage.updateSourceGithub",
            UpdateSource::Cnb => "settings.aboutPage.updateSourceCnb",
        };
        self.tr(key)
    }

    /// 切换软件更新通道：原子落盘至 `general-config`，取消旧通道在途检查并立即按新通道重新检查。
    ///
    /// 参数：`channel` - 目标通道；`window`/`cx` - GPUI 窗口与视图上下文。
    /// 返回：无；持久化失败时弹出错误通知。
    fn select_update_channel(
        &mut self,
        channel: UpdateChannel,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.state.update_channel() == channel
            || self.state.updater().is_transfer_or_install_active()
        {
            return;
        }
        let state = self.state.clone();
        let (tx, rx) = oneshot::channel();
        runtime::spawn(async move {
            let result = state
                .set_update_channel(channel)
                .await
                .map_err(|e| e.to_string());
            if result.is_ok() && state.update_channel() == channel {
                let updater = state.updater();
                updater.on_channel_changed(&state, channel);
                updater.check_for_updates(&state, CheckTrigger::Manual);
            }
            let _ = tx.send(result);
        });
        cx.spawn_in(window, async move |this, cx| {
            let outcome = rx.await.ok();
            let _ = this.update_in(cx, |this, window, cx| {
                if let Some(Err(error)) = outcome {
                    let title = this.tr("settings.aboutPage.updateChannelTitle");
                    this.push_settings_error_toast(
                        "about-update-channel-err",
                        &title,
                        &error,
                        window,
                        cx,
                    );
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// 当前运行形态对应的本地化标签。
    fn edition_label(&self) -> String {
        let key = match self.state.updater().install_kind() {
            InstallKind::WindowsInstaller => "settings.aboutPage.editionInstaller",
            InstallKind::WindowsPortable | InstallKind::LinuxPortable => {
                "settings.aboutPage.editionPortable"
            }
            InstallKind::LinuxStandard => "settings.aboutPage.editionStandard",
        };
        self.tr(key)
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

        let header =
            chrome::render_page_header(self.tr("settings.sidebar.about").into(), None, None, cx);
        let body = v_flex()
            .w_full()
            .max_w(rems(50.))
            .px_6()
            .pt_5()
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
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(muted)
                                    .child(self.edition_label()),
                            ),
                    )
                    .child(
                        div()
                            .text_sm()
                            .text_color(muted)
                            .child(self.tr("settings.aboutPage.tagline")),
                    ),
            )
            // 操作行容器：软件更新、更新通道与日志导出共享统一水平细线结构。
            .child(
                v_flex()
                    .w_full()
                    .child(self.render_update_row(cx))
                    .child(self.render_update_channel_row(cx))
                    .child(self.render_log_row(cx)),
            )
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
            );

        v_flex()
            .w_full()
            .child(header)
            .child(body)
            .into_any_element()
    }

    /// 关于页软件更新水平细线行（覆盖全部状态与安装版/便携版/Linux 差异化操作）。
    fn render_update_row(&self, cx: &mut Context<Self>) -> AnyElement {
        let border = cx.theme().border;
        let muted = cx.theme().muted_foreground;
        let danger = cx.theme().danger;
        let mono = cx.theme().mono_font_family.clone();
        let updater = self.state.updater();
        let install_kind = updater.install_kind();
        let snapshot = updater.snapshot();

        match snapshot {
            UpdateState::Idle
            | UpdateState::Checking
            | UpdateState::UpToDate { .. }
            | UpdateState::JustUpdated { .. } => {
                let is_checking = matches!(snapshot, UpdateState::Checking);
                let matched_source = match snapshot {
                    UpdateState::UpToDate { source, .. } => Some(source),
                    _ => None,
                };
                let just_updated_url = match &snapshot {
                    UpdateState::JustUpdated { release_url, .. } => release_url.clone(),
                    _ => None,
                };
                let hint = match &snapshot {
                    UpdateState::Checking => self.tr("settings.aboutPage.updateChecking"),
                    UpdateState::UpToDate { .. } => self
                        .tr("settings.aboutPage.updateUpToDate")
                        .replace("{version}", self.version()),
                    UpdateState::JustUpdated { version, .. } => self
                        .tr("settings.aboutPage.updateJustUpdated")
                        .replace("{version}", version),
                    _ => self.tr("settings.aboutPage.updateIdleHint"),
                };
                h_flex()
                    .py_3()
                    .gap_3()
                    .items_center()
                    .border_b_1()
                    .border_color(border)
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .gap_1()
                            .child(
                                h_flex()
                                    .gap_2()
                                    .items_center()
                                    .child(
                                        div()
                                            .text_sm()
                                            .font_medium()
                                            .child(self.tr("settings.aboutPage.updateTitle")),
                                    )
                                    .when_some(matched_source, |this, source| {
                                        let label = self
                                            .tr("settings.aboutPage.updateSourceTag")
                                            .replace("{source}", &self.update_source_label(source));
                                        this.child(Tag::secondary().small().child(label))
                                    }),
                            )
                            .child(div().text_xs().text_color(muted).child(hint))
                            .when_some(just_updated_url, |this, url| {
                                this.child(
                                    Link::new("about-just-updated-release-link")
                                        .text_xs()
                                        .on_click(cx.listener(move |this, _, _, _| {
                                            this.open_url(&url);
                                        }))
                                        .child(
                                            self.tr("settings.aboutPage.updateViewReleaseNotes"),
                                        ),
                                )
                            }),
                    )
                    .child(
                        Button::new("about-check-update")
                            .label(self.tr("settings.aboutPage.updateCheck"))
                            .outline()
                            .loading(is_checking)
                            .disabled(is_checking)
                            .on_click(cx.listener(|this, _, _, _| this.check_updates())),
                    )
                    .into_any_element()
            }
            UpdateState::Available(release) => {
                let can_auto_install =
                    install_kind.supports_auto_install() && release.installer_asset.is_some();
                let guidance = if can_auto_install {
                    self.tr("settings.aboutPage.updateInstallerHint")
                } else if install_kind.is_portable() {
                    self.tr("settings.aboutPage.updatePortableHint")
                } else if install_kind == InstallKind::WindowsInstaller {
                    self.tr("settings.aboutPage.updateInstallerAssetMissingHint")
                } else {
                    self.tr("settings.aboutPage.updateLinuxHint")
                };
                let release_url_for_btn = release.release_url.clone();
                let release_url_for_link = release.release_url.clone();
                let notes = release.notes.clone();
                let notes_id: SharedString =
                    format!("about-update-release-notes-{}", release.version).into();
                let notes_link_handle = self.state.get_core_handle();

                let primary_action = if can_auto_install {
                    Button::new("about-update-install")
                        .label(self.tr("settings.aboutPage.updateDownloadAndInstall"))
                        .primary()
                        .on_click(cx.listener(|this, _, _, _| this.start_update_install()))
                } else {
                    Button::new("about-update-open-download")
                        .label(self.tr("settings.aboutPage.updateOpenDownload"))
                        .primary()
                        .on_click(cx.listener(move |this, _, _, _| {
                            this.open_url(&release_url_for_btn);
                        }))
                };

                v_flex()
                    .py_3()
                    .gap_3()
                    .border_b_1()
                    .border_color(border)
                    .child(
                        h_flex()
                            .gap_3()
                            .items_start()
                            .child(
                                v_flex()
                                    .flex_1()
                                    .min_w_0()
                                    .gap_1()
                                    .child(
                                        h_flex()
                                            .gap_2()
                                            .items_center()
                                            .child(
                                                div().text_sm().font_medium().child(
                                                    self.tr("settings.aboutPage.updateTitle"),
                                                ),
                                            )
                                            .child(
                                                Tag::secondary()
                                                    .small()
                                                    .child(format!("v{}", release.version)),
                                            )
                                            .child(
                                                Tag::secondary().small().child(
                                                    self.tr("settings.aboutPage.updateSourceTag")
                                                        .replace(
                                                            "{source}",
                                                            &self.update_source_label(
                                                                release.source,
                                                            ),
                                                        ),
                                                ),
                                            ),
                                    )
                                    .child(div().text_xs().text_color(muted).child(guidance)),
                            )
                            .child(primary_action),
                    )
                    .when(!notes.is_empty(), |this| {
                        let notes_style = TextViewStyle::default().paragraph_gap(rems(0.5));
                        let handle = notes_link_handle.clone();
                        this.child(
                            div()
                                .w_full()
                                .max_h(rems(14.))
                                .rounded(cx.theme().radius)
                                .border_1()
                                .border_color(border)
                                .bg(cx.theme().secondary)
                                .overflow_y_scrollbar()
                                .child(
                                    div()
                                        .id("about-update-release-notes-box")
                                        .w_full()
                                        .child(
                                            TextView::markdown(notes_id, notes)
                                                .style(notes_style)
                                                .w_full()
                                                .p_3()
                                                .text_xs()
                                                .link(|link, _| {
                                                    parse_safe_release_note_url(link.url.as_ref())
                                                        .map(|safe_url| link.clone().url(safe_url))
                                                })
                                                .on_link_click(move |url, event, _, _| {
                                                    if !should_open_release_note_link_click(event) {
                                                        return;
                                                    }
                                                    let Some(target) =
                                                        parse_safe_release_note_url(url.as_ref())
                                                    else {
                                                        tracing::warn!(
                                                            url = %url,
                                                            "忽略更新说明中的非 HTTP(S) 链接"
                                                        );
                                                        return;
                                                    };
                                                    let handle = handle.clone();
                                                    runtime::spawn(async move {
                                                        if let Err(error) = handle
                                                            .shell_open(OpenTarget::Url(target))
                                                            .await
                                                        {
                                                            tracing::warn!(
                                                                "打开更新说明链接失败: {error}"
                                                            );
                                                        }
                                                    });
                                                }),
                                        )
                                        .test_support(),
                                ),
                        )
                    })
                    .child(
                        h_flex()
                            .gap_3()
                            .items_center()
                            .child(
                                Link::new("about-update-release-link")
                                    .text_xs()
                                    .on_click(cx.listener(move |this, _, _, _| {
                                        this.open_url(&release_url_for_link);
                                    }))
                                    .child(self.tr("settings.aboutPage.updateViewReleaseNotes")),
                            )
                            .child(
                                Button::new("about-update-recheck")
                                    .label(self.tr("settings.aboutPage.updateRecheck"))
                                    .ghost()
                                    .small()
                                    .on_click(cx.listener(|this, _, _, _| this.check_updates())),
                            ),
                    )
                    .into_any_element()
            }
            UpdateState::Downloading {
                release,
                active_source,
                downloaded_bytes,
                total_bytes,
            } => {
                let title = self
                    .tr("settings.aboutPage.updateDownloadingTitle")
                    .replace("{version}", &release.version);
                let source_tag = self
                    .tr("settings.aboutPage.updateSourceTag")
                    .replace("{source}", &self.update_source_label(active_source));
                let (progress_text, progress_bar) = match total_bytes {
                    Some(total) if total > 0 => {
                        let pct =
                            ((downloaded_bytes as f64 / total as f64) * 100.0).clamp(0.0, 100.0);
                        let label = format!(
                            "{} / {} ({:.0}%)",
                            format_byte_size(downloaded_bytes),
                            format_byte_size(total),
                            pct
                        );
                        let bar = Progress::new("about-update-progress")
                            .value(pct as f32)
                            .small();
                        (label, bar)
                    }
                    _ => {
                        let label = self
                            .tr("settings.aboutPage.updateDownloadedOnly")
                            .replace("{downloaded}", &format_byte_size(downloaded_bytes));
                        let bar = Progress::new("about-update-progress").loading(true).small();
                        (label, bar)
                    }
                };

                h_flex()
                    .py_3()
                    .gap_3()
                    .items_center()
                    .border_b_1()
                    .border_color(border)
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .gap_2()
                            .child(
                                h_flex()
                                    .justify_between()
                                    .gap_2()
                                    .items_center()
                                    .child(
                                        h_flex()
                                            .gap_2()
                                            .items_center()
                                            .child(div().text_sm().font_medium().child(title))
                                            .child(Tag::secondary().small().child(source_tag)),
                                    )
                                    .child(
                                        div()
                                            .font_family(mono)
                                            .text_xs()
                                            .text_color(muted)
                                            .child(progress_text),
                                    ),
                            )
                            .child(progress_bar),
                    )
                    .child(
                        Button::new("about-update-cancel")
                            .label(self.tr("common.cancel"))
                            .outline()
                            .on_click(cx.listener(|this, _, _, _| this.cancel_update_download())),
                    )
                    .into_any_element()
            }
            UpdateState::Installing { release } => {
                let title = self
                    .tr("settings.aboutPage.updateInstallingTitle")
                    .replace("{version}", &release.version);
                h_flex()
                    .py_3()
                    .gap_3()
                    .items_center()
                    .border_b_1()
                    .border_color(border)
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .gap_1()
                            .child(div().text_sm().font_medium().child(title))
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(muted)
                                    .child(self.tr("settings.aboutPage.updateInstallingHint")),
                            ),
                    )
                    .child(
                        Button::new("about-update-installing")
                            .label(self.tr("settings.aboutPage.updateInstallingButton"))
                            .primary()
                            .loading(true)
                            .disabled(true),
                    )
                    .into_any_element()
            }
            UpdateState::Failed {
                stage,
                message,
                release,
            } => {
                let title_key = match stage {
                    UpdateFailureStage::Check => "settings.aboutPage.updateCheckFailedTitle",
                    UpdateFailureStage::Download => "settings.aboutPage.updateDownloadFailedTitle",
                    UpdateFailureStage::Install => "settings.aboutPage.updateInstallFailedTitle",
                };
                let retry_can_install = stage != UpdateFailureStage::Check
                    && install_kind.supports_auto_install()
                    && release
                        .as_ref()
                        .and_then(|r| r.installer_asset.as_ref())
                        .is_some();
                let manual_url = release
                    .as_ref()
                    .map(|r| r.release_url.clone())
                    .filter(|url| !url.is_empty());

                h_flex()
                    .py_3()
                    .gap_3()
                    .items_start()
                    .border_b_1()
                    .border_color(border)
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .gap_1()
                            .child(div().text_sm().font_medium().child(self.tr(title_key)))
                            .child(div().text_xs().text_color(danger).child(message))
                            .when_some(manual_url, |this, url| {
                                this.child(
                                    Link::new("about-update-failed-manual")
                                        .text_xs()
                                        .on_click(cx.listener(move |this, _, _, _| {
                                            this.open_url(&url);
                                        }))
                                        .child(self.tr("settings.aboutPage.updateManualDownload")),
                                )
                            }),
                    )
                    .child(
                        Button::new("about-update-retry")
                            .label(self.tr("settings.aboutPage.updateRetry"))
                            .outline()
                            .on_click(cx.listener(move |this, _, _, _| {
                                if retry_can_install {
                                    this.start_update_install();
                                } else {
                                    this.check_updates();
                                }
                            })),
                    )
                    .into_any_element()
            }
        }
    }

    /// 关于页更新通道水平细线行（分段切换「自动择优 / CNB / GitHub」，下载或安装中禁用）。
    fn render_update_channel_row(&self, cx: &mut Context<Self>) -> AnyElement {
        let channels = UpdateChannel::all();
        let current = self.state.update_channel();
        let selected_ix = channels
            .iter()
            .position(|channel| *channel == current)
            .unwrap_or(0);
        let locked = self.state.updater().is_transfer_or_install_active();
        let labels = [
            self.tr("settings.aboutPage.updateChannelAuto"),
            self.tr("settings.aboutPage.updateChannelCnb"),
            self.tr("settings.aboutPage.updateChannelGithub"),
        ];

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
                            .child(self.tr("settings.aboutPage.updateChannelTitle")),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(cx.theme().muted_foreground)
                            .child(self.tr("settings.aboutPage.updateChannelHint")),
                    ),
            )
            .child(
                TabBar::new("about-update-channel")
                    .segmented()
                    .small()
                    .selected_index(selected_ix)
                    .children(
                        labels
                            .into_iter()
                            .map(|label| Tab::new().label(label).disabled(locked)),
                    )
                    .on_click(cx.listener(move |this, ix: &usize, window, cx| {
                        if locked {
                            return;
                        }
                        if let Some(&channel) = channels.get(*ix) {
                            this.select_update_channel(channel, window, cx);
                        }
                    })),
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

/// 解析并校验更新说明 Markdown 内嵌链接是否允许通过系统浏览器打开。
/// 参数：`url` - Markdown 链接目标地址。
/// 返回：仅当 URL 合法且协议为 `http` 或 `https` 时返回规范化后的 URL 字符串，否则返回 `None`。
fn parse_safe_release_note_url(url: &str) -> Option<String> {
    let parsed = url::Url::parse(url.trim()).ok()?;
    (matches!(parsed.scheme(), "http" | "https")
        && parsed.host_str().is_some_and(|host| !host.is_empty()))
    .then(|| parsed.into())
}

/// 判断 Markdown 链接的点击事件是否应触发外部浏览器打开（与 `TextView` 默认交互一致，忽略右键等辅助按键）。
/// 参数：`event` - GPUI 链接点击事件。
/// 返回：左键/中键点击、键盘触发或非长按触控时返回 `true`，其余返回 `false`。
fn should_open_release_note_link_click(event: &ClickEvent) -> bool {
    match event {
        ClickEvent::Mouse(click) => {
            matches!(click.up.button, MouseButton::Left | MouseButton::Middle)
        }
        ClickEvent::Keyboard(_) => true,
        ClickEvent::Touch(click) => !click.long_press,
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU64, Ordering};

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
    };
    use hare_plugin_api::services::resource::AppResourceService;
    use hare_plugin_api::services::timer::TokioTimerManager;

    use crate::host::GpuiHost;
    use crate::settings::shell::{Category, Page, SettingsShell};

    fn make_test_state_with_shell(
        cx: &mut gpui_kit::TestAppContext,
        updater: Arc<UpdateManager>,
        shell: Option<Arc<StubShellExecutor>>,
    ) -> (Arc<AppState>, Arc<GpuiHost>, PathBuf) {
        static SEQ: AtomicU64 = AtomicU64::new(1);
        let dir = std::env::temp_dir().join(format!(
            "hare-about-settings-test-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create temp dir");

        let state = Arc::new(AppState::new());
        let mut platform = mock_platform_services();
        if let Some(shell) = shell {
            platform.shell_executor = shell;
        }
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
        state.set_host_api(host_api);
        state.set_core_handle(core_handle);
        let locales_dir =
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../crates/hare-core/locales");
        state.set_i18n_manager(I18nManager::load(locales_dir));
        state.set_agent_history_store(Arc::new(AgentHistoryStore::in_memory()));
        state.set_plugin_manager(Arc::new(PluginManager::new()));
        state.set_config_manager(Arc::new(ConfigManager::new(dir.clone())));
        state.set_updater(updater);

        let (command_tx, _command_rx) = tokio::sync::mpsc::unbounded_channel();
        let host = Arc::new(GpuiHost::new(
            command_tx,
            cx.foreground_executor().to_send(),
        ));
        state.set_host(host.clone());
        (state, host, dir)
    }

    fn make_test_state(
        cx: &mut gpui_kit::TestAppContext,
        updater: Arc<UpdateManager>,
    ) -> (Arc<AppState>, Arc<GpuiHost>, PathBuf) {
        make_test_state_with_shell(cx, updater, None)
    }

    #[gpui_kit::test]
    async fn settings_shell_cold_opens_to_about_when_pending_settings_about_is_set(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        cx.executor().allow_parking();
        let updater = Arc::new(UpdateManager::with_initial_state(
            InstallKind::WindowsInstaller,
            UpdateState::Idle,
        ));
        let (state, host, dir) = make_test_state(cx, updater);
        host.show_settings_target(hare_core::core::host::SettingsNavigationTarget::About);

        let state_for_init = state.clone();
        let host_for_init = host.clone();
        cx.update(move |cx| {
            gpui_kit::init(cx);
            crate::settings::register_keybindings(cx);
            crate::theme::apply_global_theme(&state_for_init, &host_for_init, cx);
        });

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
                move |window, cx| cx.new(|cx| SettingsShell::new(state, host, None, window, cx)),
            )
        });
        let (_window, view) = open_task.await.expect("open settings window");
        cx.update(|cx| {
            let shell = view.read(cx);
            assert_eq!(shell.category(), Category::About);
            assert_eq!(shell.page(), Page::About);
        });
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn parse_safe_release_note_url_allows_and_normalizes_only_http_and_https() {
        assert_eq!(
            super::parse_safe_release_note_url("https://github.com/1gcat/Hare/releases/tag/v0.2.0")
                .as_deref(),
            Some("https://github.com/1gcat/Hare/releases/tag/v0.2.0")
        );
        assert_eq!(
            super::parse_safe_release_note_url("  http://example.com/notes  ").as_deref(),
            Some("http://example.com/notes")
        );
        assert_eq!(
            super::parse_safe_release_note_url("ht\ttp://example.com/notes\n").as_deref(),
            Some("http://example.com/notes")
        );
        assert_eq!(
            super::parse_safe_release_note_url("file:///C:/Windows/System32/calc.exe"),
            None
        );
        assert_eq!(
            super::parse_safe_release_note_url("javascript:alert(1)"),
            None
        );
        assert_eq!(
            super::parse_safe_release_note_url("mailto:test@example.com"),
            None
        );
        assert_eq!(super::parse_safe_release_note_url("http://"), None);
        assert_eq!(super::parse_safe_release_note_url("not a url"), None);
        assert_eq!(super::parse_safe_release_note_url("   "), None);
    }

    #[test]
    fn should_open_release_note_link_click_ignores_right_click_navigate_and_long_press() {
        use gpui_kit::{
            ClickEvent, KeyboardClickEvent, MouseButton, MouseClickEvent, MouseDownEvent,
            MouseUpEvent, NavigationDirection, TouchClickEvent,
        };

        let mouse_click = |button: MouseButton| {
            ClickEvent::Mouse(MouseClickEvent {
                down: MouseDownEvent {
                    button,
                    ..Default::default()
                },
                up: MouseUpEvent {
                    button,
                    ..Default::default()
                },
            })
        };

        assert!(super::should_open_release_note_link_click(&mouse_click(
            MouseButton::Left
        )));
        assert!(super::should_open_release_note_link_click(&mouse_click(
            MouseButton::Middle
        )));
        assert!(!super::should_open_release_note_link_click(&mouse_click(
            MouseButton::Right
        )));
        assert!(!super::should_open_release_note_link_click(&mouse_click(
            MouseButton::Navigate(NavigationDirection::Back)
        )));
        assert!(super::should_open_release_note_link_click(
            &ClickEvent::Keyboard(KeyboardClickEvent::default())
        ));
        assert!(super::should_open_release_note_link_click(
            &ClickEvent::Touch(TouchClickEvent {
                long_press: false,
                ..Default::default()
            })
        ));
        assert!(!super::should_open_release_note_link_click(
            &ClickEvent::Touch(TouchClickEvent {
                long_press: true,
                ..Default::default()
            })
        ));
    }

    #[gpui_kit::test]
    async fn about_page_release_note_links_ignore_right_click_normalize_urls_and_block_unsafe_schemes(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        use gpui_kit::test::{ClickOptions, TestWindowExt as _};
        use gpui_kit::{MouseButton, point};

        cx.executor().allow_parking();

        // 1. 合法链接含首尾空格：右键忽略，左键打开规范化后的无空白 URL。
        let shell = Arc::new(StubShellExecutor::default());
        let safe_release = ReleaseInfo {
            version: "0.2.1".to_string(),
            tag_name: "v0.2.1".to_string(),
            source: UpdateSource::Github,
            release_url: "https://github.com/1gcat/Hare/releases/tag/v0.2.1".to_string(),
            published_at: Some("2026-12-28T08:00:00Z".to_string()),
            notes: r#"<a href="  https://example.com/notes  ">ReleaseNotesLink</a>"#.to_string(),
            installer_asset: None,
        };
        let updater = Arc::new(UpdateManager::with_initial_state(
            InstallKind::WindowsInstaller,
            UpdateState::Available(safe_release),
        ));
        let (state, host, dir) = make_test_state_with_shell(cx, updater, Some(shell.clone()));
        host.show_settings_target(hare_core::core::host::SettingsNavigationTarget::About);

        let state_for_init = state.clone();
        let host_for_init = host.clone();
        cx.update(move |cx| {
            gpui_kit::init(cx);
            crate::settings::register_keybindings(cx);
            crate::theme::apply_global_theme(&state_for_init, &host_for_init, cx);
        });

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
                move |window, cx| cx.new(|cx| SettingsShell::new(state, host, None, window, cx)),
            )
        });
        let (window, _view) = open_task.await.expect("open settings window");
        let link_offset = point(px(28.), px(20.));

        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            window.click_with_options(
                "about-update-release-notes-box",
                ClickOptions::new()
                    .with_offset(link_offset)
                    .with_button(MouseButton::Right),
                cx,
            );
        })
        .expect("right-click safe release note link");

        std::thread::sleep(std::time::Duration::from_millis(60));
        assert!(
            shell.opens.lock().is_empty(),
            "右键点击更新说明链接不应触发 shell_open"
        );

        cx.update_window(window, |_, window, cx| {
            window.click_at("about-update-release-notes-box", link_offset, cx);
        })
        .expect("left-click safe release note link");

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while shell.opens.lock().is_empty() && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert_eq!(
            shell.opens.lock().as_slice(),
            &[OpenTarget::Url("https://example.com/notes".to_string())],
            "左键点击应以规范化 URL 调用 shell_open"
        );
        let _ = std::fs::remove_dir_all(&dir);

        // 2. 非 HTTP(S) 链接在渲染期降级为纯文本且点击不触发 shell_open。
        let unsafe_shell = Arc::new(StubShellExecutor::default());
        let unsafe_release = ReleaseInfo {
            version: "0.2.2".to_string(),
            tag_name: "v0.2.2".to_string(),
            source: UpdateSource::Github,
            release_url: "https://github.com/1gcat/Hare/releases/tag/v0.2.2".to_string(),
            published_at: Some("2026-12-28T08:00:00Z".to_string()),
            notes: "[BlockedLink](javascript:alert(1))".to_string(),
            installer_asset: None,
        };
        let unsafe_updater = Arc::new(UpdateManager::with_initial_state(
            InstallKind::WindowsInstaller,
            UpdateState::Available(unsafe_release),
        ));
        let (unsafe_state, unsafe_host, unsafe_dir) =
            make_test_state_with_shell(cx, unsafe_updater, Some(unsafe_shell.clone()));
        unsafe_host.show_settings_target(hare_core::core::host::SettingsNavigationTarget::About);

        let unsafe_open = cx.update(|cx| {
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
                    cx.new(|cx| SettingsShell::new(unsafe_state, unsafe_host, None, window, cx))
                },
            )
        });
        let (unsafe_window, _view) = unsafe_open.await.expect("open unsafe release window");
        cx.update_window(unsafe_window, |_, window, cx| {
            window.render_frame(cx);
            window.click_at("about-update-release-notes-box", link_offset, cx);
        })
        .expect("click blocked release note link");

        std::thread::sleep(std::time::Duration::from_millis(60));
        assert!(
            unsafe_shell.opens.lock().is_empty(),
            "非 HTTP(S) 链接不应触发 shell_open"
        );
        let _ = std::fs::remove_dir_all(&unsafe_dir);
    }

    #[gpui_kit::test]
    async fn about_page_renders_markdown_release_notes_in_light_and_dark_themes(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        use gpui_kit::component::{Theme, ThemeMode};
        use gpui_kit::test::TestWindowExt as _;

        cx.executor().allow_parking();
        let release = ReleaseInfo {
            version: "0.2.0".to_string(),
            tag_name: "v0.2.0".to_string(),
            source: UpdateSource::Cnb,
            release_url: "https://cnb.cool/0o00o0/Hare/-/releases/tag/v0.2.0".to_string(),
            published_at: Some("2026-12-23T08:00:00Z".to_string()),
            notes: "## 更新记录\n\n### 新功能\n- 渲染 `Markdown` 更新说明 (`1a2b3c4`)\n\n**Full Changelog**: https://github.com/1gcat/Hare/compare/v0.1.5...v0.2.0"
                .to_string(),
            installer_asset: None,
        };
        let updater = Arc::new(UpdateManager::with_initial_state(
            InstallKind::WindowsInstaller,
            UpdateState::Available(release),
        ));
        let (state, host, dir) = make_test_state(cx, updater);
        host.show_settings_target(hare_core::core::host::SettingsNavigationTarget::About);

        let state_for_init = state.clone();
        let host_for_init = host.clone();
        cx.update(move |cx| {
            gpui_kit::init(cx);
            crate::settings::register_keybindings(cx);
            crate::theme::apply_global_theme(&state_for_init, &host_for_init, cx);
        });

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
                move |window, cx| cx.new(|cx| SettingsShell::new(state, host, None, window, cx)),
            )
        });
        let (window, _view) = open_task.await.expect("open settings window");
        cx.update_window(window, |_, window, cx| {
            Theme::change(ThemeMode::Light, Some(window), cx);
            window.render_frame(cx);
            Theme::change(ThemeMode::Dark, Some(window), cx);
            window.render_frame(cx);
        })
        .expect("render markdown release notes in both light and dark themes");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[gpui_kit::test]
    async fn about_page_renders_update_states_for_installer_portable_downloading_and_failed(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        cx.executor().allow_parking();

        let installer_release = ReleaseInfo {
            version: "0.2.0".to_string(),
            tag_name: "v0.2.0".to_string(),
            source: UpdateSource::Cnb,
            release_url: "https://cnb.cool/0o00o0/Hare/-/releases/tag/v0.2.0".to_string(),
            published_at: Some("2026-12-23T08:00:00Z".to_string()),
            notes: "## 更新记录\n- 自动检查更新".to_string(),
            installer_asset: Some(InstallerAsset {
                name: "Hare-0.2.0-windows-x64-setup.exe".to_string(),
                download_urls: vec![
                    DownloadMirror {
                        source: UpdateSource::Cnb,
                        url: "https://cnb.cool/0o00o0/Hare/-/releases/download/v0.2.0/Hare-0.2.0-windows-x64-setup.exe".to_string(),
                    },
                    DownloadMirror {
                        source: UpdateSource::Github,
                        url: "https://github.com/1gcat/Hare/releases/download/v0.2.0/Hare-0.2.0-windows-x64-setup.exe".to_string(),
                    },
                ],
                size: 20 * 1024 * 1024,
                sha256: "a".repeat(64),
            }),
        };
        let portable_release = ReleaseInfo {
            installer_asset: None,
            ..installer_release.clone()
        };

        let cases = [
            (InstallKind::WindowsInstaller, UpdateState::Idle),
            (InstallKind::WindowsInstaller, UpdateState::Checking),
            (
                InstallKind::WindowsInstaller,
                UpdateState::UpToDate {
                    checked_at_ms: 1,
                    source: UpdateSource::Cnb,
                },
            ),
            (
                InstallKind::WindowsInstaller,
                UpdateState::Available(installer_release.clone()),
            ),
            (
                InstallKind::WindowsInstaller,
                UpdateState::Available(portable_release.clone()),
            ),
            (
                InstallKind::WindowsPortable,
                UpdateState::Available(portable_release.clone()),
            ),
            (
                InstallKind::LinuxStandard,
                UpdateState::Available(portable_release.clone()),
            ),
            (
                InstallKind::WindowsInstaller,
                UpdateState::Downloading {
                    release: installer_release.clone(),
                    active_source: UpdateSource::Github,
                    downloaded_bytes: 10 * 1024 * 1024,
                    total_bytes: Some(20 * 1024 * 1024),
                },
            ),
            (
                InstallKind::WindowsInstaller,
                UpdateState::Installing {
                    release: installer_release.clone(),
                },
            ),
            (
                InstallKind::WindowsInstaller,
                UpdateState::Failed {
                    stage: UpdateFailureStage::Download,
                    message: "network timeout".to_string(),
                    release: Some(installer_release),
                },
            ),
            (
                InstallKind::WindowsInstaller,
                UpdateState::JustUpdated {
                    from_version: "0.2.0".to_string(),
                    version: "0.2.1".to_string(),
                    release_url: Some(
                        "https://github.com/1gcat/Hare/releases/tag/v0.2.1".to_string(),
                    ),
                },
            ),
            (
                InstallKind::WindowsInstaller,
                UpdateState::JustUpdated {
                    from_version: "0.2.0".to_string(),
                    version: "0.2.1".to_string(),
                    release_url: None,
                },
            ),
        ];

        for (kind, update_state) in cases {
            let updater = Arc::new(UpdateManager::with_initial_state(kind, update_state));
            let (state, host, dir) = make_test_state(cx, updater);
            host.show_settings_target(hare_core::core::host::SettingsNavigationTarget::About);

            let state_for_init = state.clone();
            let host_for_init = host.clone();
            cx.update(move |cx| {
                gpui_kit::init(cx);
                crate::settings::register_keybindings(cx);
                crate::theme::apply_global_theme(&state_for_init, &host_for_init, cx);
            });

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
                        cx.new(|cx| SettingsShell::new(state, host, None, window, cx))
                    },
                )
            });
            let (window, view) = open_task.await.expect("open settings window");
            cx.update(|cx| {
                let _ = window.update(cx, |_, window, cx| {
                    view.update(cx, |shell, cx| {
                        let _ = shell.render_update_row(cx);
                        let _ = shell.render_about(cx);
                        let _ = window;
                    });
                });
            });
            let _ = std::fs::remove_dir_all(&dir);
        }
    }
}
