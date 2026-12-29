#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

//! Hare GPUI 搜索窗入口。
//!
//! 复用 `hare-core` 的内核装配，但窗口与输入链路完全走 GPUI：
//! 启动时安装 `GpuiHost`，初始化内核，再打开无边框搜索窗口。

mod builtin_icons;
mod corner;
mod deeplink;
mod host;
mod hotkey;
mod image_cache;
mod platform;
mod search;
mod settings;
mod shell;
mod theme;
mod tray;

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::{Arc, Mutex};

use gpui_kit::base::Root;
use gpui_kit::component::TitleBar;
use gpui_kit::{
    App, AppContext as _, Bounds, QuitMode, Styled as _, Task, TitlebarOptions,
    WindowBackgroundAppearance, WindowBounds, WindowDecorations, WindowKind, WindowOptions, point,
    px, size, transparent_black,
};
use hare_core::core::host::Host as _;
use hare_core::ensure_rustls_ring_provider;
use hare_core::kernel::{self, KernelOptions, KernelPaths};
use hare_core::logging::{LoggingGuard, init_logging};
use hare_core::runtime;
use hare_core::state::app_state::AppState;
#[cfg(target_os = "linux")]
use hare_platform_linux::{
    LinuxPathResolver, LinuxSystemInfoProvider, SingleInstanceStatus, acquire_single_instance,
    exe_dir, linux_platform_services, start_system_theme_monitor,
};
#[cfg(windows)]
use hare_platform_windows::{
    ComGuard, SingleInstanceStatus, WindowsPathResolver, WindowsSystemInfoProvider,
    acquire_single_instance, exe_dir, start_system_theme_monitor, windows_platform_services,
};
use hare_plugin_api::services::AppResourceService;
use hare_plugin_api::services::path::KnownPath;
use hare_plugin_api::services::path::path_resolver::PathResolver;
use hare_plugin_api::services::system::SystemInfoProvider;

use crate::host::{GpuiHost, HostCommand};
use crate::search::{Metrics, SearchView};
use crate::settings::SettingsView;
use crate::shell::PluginUiHost;

const APP_ID: &str = "com.hare.app";

fn main() {
    ensure_rustls_ring_provider();

    // 在主线程持有 COM STA 守卫至事件循环退出，与 GPUI 的 OleInitialize/OleUninitialize 严格配对。
    #[cfg(windows)]
    let _com_guard = unsafe { ComGuard::init() };

    // 持有日志后台线程守卫至事件循环退出，避免闭包返回时提前关闭非阻塞日志线程。
    let log_guard_slot: Arc<Mutex<Option<LoggingGuard>>> = Arc::new(Mutex::new(None));
    let log_guard_for_run = log_guard_slot.clone();

    // Wayland 隐藏会 remove_window；Explicit 避免双窗都销毁后自动退出。
    gpui_kit::application()
        .with_assets(gpui_kit::assets::Assets)
        .with_quit_mode(QuitMode::Explicit)
        .run(move |cx| {
            gpui_kit::init(cx);
            cx.set_global(image_cache::BoundedImageRegistry::new());
            settings::register_keybindings(cx);

            let state = Arc::new(AppState::new());
            let (command_tx, command_rx) = tokio::sync::mpsc::unbounded_channel();
            let host = Arc::new(GpuiHost::new(
                command_tx,
                cx.foreground_executor().to_send(),
            ));
            state.set_host(host.clone());

            let (kernel_ready_tx, kernel_ready_rx) = tokio::sync::watch::channel(false);
            let state_for_instance = state.clone();
            let status = acquire_single_instance(
                APP_ID,
                Arc::new(move |args, _cwd| {
                    let state = state_for_instance.clone();
                    let mut ready_rx = kernel_ready_rx.clone();
                    let show_settings = args.iter().any(|arg| arg == "--show-settings");
                    runtime::spawn(async move {
                        if ready_rx.wait_for(|&ready| ready).await.is_err() {
                            return;
                        }
                        if show_settings {
                            state.get_host().show_settings_window();
                        } else {
                            // 二次启动默认 toggle：隐藏时唤出，已显示则隐藏。
                            kernel::toggle_search_bar(&state).await;
                        }
                        deeplink::dispatch(&state, &args);
                    });
                }),
            );
            if status == SingleInstanceStatus::Secondary {
                std::process::exit(0);
            }

            #[cfg(windows)]
            let path_resolver = Arc::new(WindowsPathResolver::new());
            #[cfg(target_os = "linux")]
            let path_resolver = Arc::new(LinuxPathResolver::new());
            let log_dir = path_resolver
                .resolve_path(KnownPath::AppLogDir)
                .expect("无法解析日志目录");
            #[cfg(windows)]
            let system_info = WindowsSystemInfoProvider::new();
            #[cfg(target_os = "linux")]
            let system_info = LinuxSystemInfoProvider::new();
            let os_version = system_info.os_version();
            let log_guard = init_logging(&log_dir, None, os_version.as_deref());
            if let Ok(mut slot) = log_guard_for_run.lock() {
                *slot = Some(log_guard);
            }

            if let Ok(exe) = std::env::current_exe()
                && let Err(error) = deeplink::register_protocol(&exe)
            {
                tracing::warn!("注册深链接协议失败: {error}");
            }

            init_kernel(&state, path_resolver);
            let _ = kernel_ready_tx.send(true);
            theme::apply_global_theme(&state, &host, cx);
            let host_for_theme = host.clone();
            if let Err(error) = start_system_theme_monitor(move |_system_theme| {
                host_for_theme.notify_system_theme_changed();
            }) {
                tracing::warn!("启动系统主题监听器失败: {error}");
            }
            host.set_i18n(state.get_i18n_manager());
            let tray_icon = exe_dir()
                .map(|dir| {
                    #[cfg(windows)]
                    {
                        dir.join("icons").join("icon.ico")
                    }
                    #[cfg(target_os = "linux")]
                    {
                        let png = dir.join("icons").join("icon.png");
                        if png.exists() {
                            png
                        } else {
                            dir.join("icons").join("icon.ico")
                        }
                    }
                })
                .unwrap_or_default()
                .to_string_lossy()
                .to_string();
            host.init_tray(tray_icon, state.is_show_tray_icon(), state.get_game_mode());
            deeplink::dispatch(&state, &std::env::args().collect::<Vec<_>>());
            let plugin_ui = match PluginUiHost::new(state.clone(), host.clone(), cx) {
                Ok(host) => Some(Rc::new(RefCell::new(host))),
                Err(error) => {
                    tracing::error!("初始化插件脚本宿主失败: {error}");
                    None
                }
            };

            // 应用级命令循环：Exit / Wayland 重建窗口。必须独立于搜索窗生命周期。
            let state_for_cmd = state.clone();
            let host_for_cmd = host.clone();
            let plugin_ui_for_cmd = plugin_ui.clone();
            cx.spawn(async move |cx| {
                let mut command_rx = command_rx;
                while let Some(command) = command_rx.recv().await {
                    match command {
                        HostCommand::Exit => {
                            let state = state_for_cmd.clone();
                            let host = host_for_cmd.clone();
                            let plugin_ui = plugin_ui_for_cmd.clone();
                            cx.update(|_cx| {
                                if let Some(plugin_ui) = plugin_ui {
                                    plugin_ui.borrow_mut().clear_all();
                                }
                                gpui_shell::clear_exported_modules();
                            });

                            let (cleanup_tx, cleanup_rx) = tokio::sync::oneshot::channel();
                            runtime::spawn(async move {
                                if tokio::time::timeout(
                                    std::time::Duration::from_secs(8),
                                    kernel::do_cleanup_before_exit(state),
                                )
                                .await
                                .is_err()
                                {
                                    tracing::warn!("退出前内核清理超时，继续关闭应用");
                                }
                                let _ = cleanup_tx.send(());
                            });
                            let _ = cleanup_rx.await;

                            let (tray_tx, tray_rx) = tokio::sync::oneshot::channel();
                            runtime::spawn(async move {
                                let _ = tokio::time::timeout(
                                    std::time::Duration::from_secs(3),
                                    runtime::spawn_blocking(move || host.shutdown_tray()),
                                )
                                .await;
                                let _ = tray_tx.send(());
                            });
                            let _ = tray_rx.await;

                            cx.update(|cx| {
                                cx.quit();
                            });
                            break;
                        }
                        HostCommand::OpenMainWindow => {
                            let state = state_for_cmd.clone();
                            let host = host_for_cmd.clone();
                            let plugin_ui = plugin_ui_for_cmd.clone();
                            let task = cx.update(|cx| {
                                if host.is_main_window_alive() {
                                    return None;
                                }
                                Some(open_search_window(cx, state, host, plugin_ui))
                            });
                            if let Some(task) = task {
                                task.await;
                            }
                        }
                        HostCommand::OpenSettingsWindow => {
                            let state = state_for_cmd.clone();
                            let host = host_for_cmd.clone();
                            let plugin_ui = plugin_ui_for_cmd.clone();
                            let task = cx.update(|cx| {
                                if host.is_settings_window_alive() {
                                    return None;
                                }
                                Some(open_settings_window(cx, state, host, plugin_ui))
                            });
                            if let Some(task) = task {
                                task.await;
                            }
                        }
                    }
                }
            })
            .detach();

            // 启动时仅建隐藏搜索窗并用 RawWindowHandle 校准后端；
            // 设置窗按需在首次 show_settings_window 时惰性创建，避免冷启动在 X11 上闪出黑窗。
            // Wayland：attach 后立刻 remove_window（隐藏=销毁）；X11：unmap。
            // 不读 WAYLAND_DISPLAY：与显隐策略一律以原生句柄为准。
            cx.spawn(async move |cx| {
                let search_task = cx.update(|cx| open_search_window(cx, state, host, plugin_ui));
                search_task.await;
            })
            .detach();
        });
}

/// 初始化内核（配置、插件、CLI 与热键）。
/// 参数：state - 已安装 Host 的应用状态；path_resolver - 平台路径解析器。
/// 返回：无。
#[cfg(windows)]
fn init_kernel(state: &Arc<AppState>, path_resolver: Arc<WindowsPathResolver>) {
    init_kernel_inner(state, path_resolver, |h, r, a, w| {
        windows_platform_services(h, r, a, w)
    });
}

#[cfg(target_os = "linux")]
fn init_kernel(state: &Arc<AppState>, path_resolver: Arc<LinuxPathResolver>) {
    init_kernel_inner(state, path_resolver, |h, r, a, w| {
        linux_platform_services(h, r, a, w)
    });
}

fn init_kernel_inner<R, F>(state: &Arc<AppState>, path_resolver: Arc<R>, make_platform: F)
where
    R: hare_plugin_api::services::path::PathResolver + 'static,
    F: FnOnce(isize, Arc<R>, String, String) -> hare_plugin_api::platform::PlatformServices,
{
    let app_data_dir = path_resolver
        .resolve_path(KnownPath::AppDataDir)
        .expect("无法解析应用数据目录");
    let icon_cache_dir = path_resolver
        .resolve_path(KnownPath::AppIconCacheDir)
        .expect("无法解析图标缓存目录");
    let config_dir = path_resolver
        .resolve_path(KnownPath::AppConfigDir)
        .expect("无法解析配置目录");
    let resource_dir = exe_dir().expect("无法获取资源目录");
    let app_resource =
        AppResourceService::new(resource_dir.join("icons").to_string_lossy().to_string());
    let default_app_icon = app_resource
        .get_icon_path("tips")
        .unwrap_or_else(|| ".".into());
    let default_web_icon = app_resource
        .get_icon_path("web_pages")
        .unwrap_or_else(|| ".".into());

    // 焦点监控由 GPUI 激活观察者承担，平台工厂的主窗口句柄传 0；
    // 其余平台能力不依赖该句柄。
    let platform = make_platform(0, path_resolver, default_app_icon, default_web_icon);

    runtime::block_on(kernel::init(
        state,
        platform,
        KernelPaths {
            app_data_dir,
            icon_cache_dir,
            config_dir,
            resource_dir,
        },
        KernelOptions::default(),
    ));
}

/// 异步打开透明无边框搜索窗口并绑定宿主句柄。
/// 参数：cx - GPUI App；state - 已初始化内核；host - 宿主实现；plugin_ui - 可选插件脚本宿主。
/// 返回：等待窗口打开与宿主绑定完成的 `Task<()>`。
///
/// Wayland：新建 xdg_toplevel 会被合成器显示；隐藏时销毁窗口，唤出时再调用本函数重建。
/// X11：保持窗口存活，用 unmap/map 控制显隐。
fn open_search_window(
    cx: &mut App,
    state: Arc<AppState>,
    host: Arc<GpuiHost>,
    plugin_ui: Option<Rc<RefCell<PluginUiHost>>>,
) -> Task<()> {
    let config = state.get_config_manager();
    let metrics = Metrics::from_config(&config);
    let width = metrics.width;
    let height = metrics.search_bar_height + 2.0;
    let want_visible = host.is_main_window_visible_flag();
    // 后端以 RawWindowHandle 校准后的 host 标志为准（首次启动探测窗尚为 false）。
    // Wayland Client CSD 有 20px 阴影边，外框需外扩，否则内容区会被压成细带。
    let waylandish = host.is_wayland_main();
    let (outer_w, outer_h) = platform::csd_outer_size_hint(waylandish, width, height);
    let options = WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(Bounds {
            origin: point(px(100.), px(120.)),
            size: size(px(outer_w), px(outer_h)),
        })),
        window_min_size: waylandish.then_some(size(px(outer_w), px(outer_h))),
        titlebar: Some(TitlebarOptions {
            title: None,
            appears_transparent: !waylandish,
            traffic_light_position: None,
        }),
        focus: want_visible,
        show: want_visible,
        kind: if waylandish {
            WindowKind::Normal
        } else {
            WindowKind::PopUp
        },
        is_movable: true,
        is_resizable: false,
        is_minimizable: true,
        window_background: if waylandish {
            WindowBackgroundAppearance::Opaque
        } else {
            WindowBackgroundAppearance::Transparent
        },
        window_decorations: Some(WindowDecorations::Client),
        app_id: Some("com.hare.app".into()),
        ..Default::default()
    };

    let state_for_view = state.clone();
    let host_for_view = host.clone();
    let plugin_ui_for_view = plugin_ui.clone();
    // 直接构造透明 Root，覆写 `gpui-component` 默认根表面实心背景色，避免在搜索窗透明圆角外露出四个实心方角。
    let opened = cx.open_window(options, move |window, cx| {
        let view = cx.new(|cx| {
            SearchView::new(
                state_for_view,
                host_for_view,
                plugin_ui_for_view,
                window,
                cx,
            )
        });
        cx.new(|cx| Root::new(view, window, cx).bg(transparent_black()))
    });

    cx.spawn(async move |cx| {
        let Ok(handle) = opened.await else {
            tracing::error!("打开 GPUI 搜索窗口失败");
            return;
        };

        cx.update(|cx| {
            #[cfg(target_os = "linux")]
            let (hwnd, wayland) = {
                let backend = handle
                    .update(cx, |_, window, _| platform::window_backend(window))
                    .ok()
                    .flatten();
                match backend {
                    Some(platform::LinuxWindowBackend::X11 { hwnd }) => (hwnd, false),
                    Some(platform::LinuxWindowBackend::Wayland) => (0, true),
                    None => (0, false),
                }
            };
            #[cfg(not(target_os = "linux"))]
            let (hwnd, wayland) = {
                let hwnd = handle
                    .update(cx, |_, window, _| platform::window_hwnd(window))
                    .ok()
                    .flatten()
                    .unwrap_or(0);
                (hwnd, false)
            };
            let still_want_visible = host.is_main_window_visible_flag();
            tracing::info!(hwnd, wayland, still_want_visible, "绑定搜索窗");
            host.attach(hwnd, wayland);
            if wayland {
                if still_want_visible {
                    let _ = handle.update(cx, |_, window, _| {
                        let (resize_w, resize_h) = platform::csd_outer_size(window, width, height);
                        tracing::info!(
                            resize_w,
                            resize_h,
                            content_w = width,
                            content_h = height,
                            "Wayland 搜索窗外框尺寸（含 CSD 阴影）"
                        );
                        window.resize(size(px(resize_w), px(resize_h)));
                        window.activate_window();
                    });
                    // 延后一拍再发 MainWindowShown，确保视图订阅任务已挂上。
                    let host_shown = host.clone();
                    cx.spawn(async move |_cx| {
                        host_shown.publish_main_window_shown();
                    })
                    .detach();
                } else {
                    // 兼容路径：若仍建了隐藏窗，销毁 surface。
                    tracing::info!("Wayland 隐藏：remove_window 搜索窗");
                    host.mark_main_window_closed();
                    let _ = handle.update(cx, |_, window, _| {
                        window.remove_window();
                    });
                }
            } else {
                // 非 Wayland 窗口经前景队列延后应用初始显隐，避免在 AppCell 借用期内同步重入 WndProc。
                host.finish_initial_main_window_visibility(hwnd, still_want_visible);
            }
        });
    })
}

/// 异步打开设置窗口并绑定宿主句柄。
/// 参数：cx - GPUI App；state - 已初始化内核；host - 宿主实现；plugin_ui - 可选插件脚本宿主。
/// 返回：等待窗口打开与宿主绑定完成的 `Task<()>`；初始隐藏，由 Host 或搜索窗快捷键唤出。
/// Wayland 下隐藏会销毁，再打开时重建。
fn open_settings_window(
    cx: &mut App,
    state: Arc<AppState>,
    host: Arc<GpuiHost>,
    plugin_ui: Option<Rc<RefCell<PluginUiHost>>>,
) -> Task<()> {
    let window_title = kernel::setting_window_title(&state);
    host.set_settings_window_title(&window_title);
    let logical_width = 1150.0;
    let logical_height = 650.0;
    let want_visible = host.is_settings_window_visible_flag();
    let monitor = host
        .main_window_monitor()
        .or_else(platform::cursor_monitor_info)
        .or_else(platform::primary_monitor_info);
    let scale = monitor
        .as_ref()
        .map(|monitor| monitor.scale_factor as f32)
        .unwrap_or(1.0)
        .max(1.0);
    let (window_x, window_y) = monitor
        .as_ref()
        .map(|monitor| {
            let monitor_x = monitor.x as f32 / scale;
            let monitor_y = monitor.y as f32 / scale;
            let monitor_width = monitor.width as f32 / scale;
            let monitor_height = monitor.height as f32 / scale;
            (
                monitor_x + (monitor_width - logical_width).max(0.0) / 2.0,
                monitor_y + (monitor_height - logical_height).max(0.0) / 2.0,
            )
        })
        .unwrap_or((80.0, 60.0));
    let origin = point(px(window_x), px(window_y));
    let waylandish = host.is_wayland_settings() || host.is_wayland_main();
    let (outer_w, outer_h) =
        platform::csd_outer_size_hint(waylandish, logical_width, logical_height);
    let (min_w, min_h) = platform::csd_outer_size_hint(waylandish, 920.0, 580.0);
    // 建窗时即写入 titlebar.title 与 app_id，确保 X11/Wayland 首帧即带正确 WM_NAME 而非 "Unnamed Window"。
    let mut titlebar = TitleBar::title_bar_options();
    titlebar.title = Some(window_title.into());
    let options = WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(Bounds {
            origin,
            size: size(px(outer_w), px(outer_h)),
        })),
        window_min_size: Some(size(px(min_w), px(min_h))),
        titlebar: Some(titlebar),
        app_id: Some(APP_ID.into()),
        focus: want_visible,
        show: want_visible,
        kind: WindowKind::Normal,
        is_movable: true,
        is_resizable: true,
        is_minimizable: true,
        window_decorations: Some(WindowDecorations::Client),
        ..TitleBar::window_options()
    };

    let state_for_view = state;
    let host_for_view = host.clone();
    let plugin_ui_for_view = plugin_ui;
    let opened = gpui_kit::open_window(options, cx, move |window, cx| {
        cx.new(|cx| {
            SettingsView::new(
                state_for_view,
                host_for_view,
                plugin_ui_for_view,
                window,
                cx,
            )
        })
    });

    cx.spawn(async move |cx| {
        let Ok((handle, view)) = opened.await else {
            tracing::error!("打开 GPUI 设置窗口失败");
            return;
        };
        cx.update(|cx| {
            let _ = handle.update(cx, |_, window, _| {
                let (rw, rh) = platform::csd_outer_size(window, logical_width, logical_height);
                window.resize(size(px(rw), px(rh)));
            });
            #[cfg(target_os = "linux")]
            let (hwnd, wayland) = {
                let backend = handle
                    .update(cx, |_, window, _| platform::window_backend(window))
                    .ok()
                    .flatten();
                match backend {
                    Some(platform::LinuxWindowBackend::X11 { hwnd }) => (hwnd, false),
                    Some(platform::LinuxWindowBackend::Wayland) => (0, true),
                    None => (0, false),
                }
            };
            #[cfg(not(target_os = "linux"))]
            let (hwnd, wayland) = {
                let hwnd = handle
                    .update(cx, |_, window, _| platform::window_hwnd(window))
                    .ok()
                    .flatten()
                    .unwrap_or(0);
                (hwnd, false)
            };
            match host.attach_settings(hwnd, wayland) {
                None => {
                    tracing::info!(
                        hwnd,
                        wayland,
                        "设置窗绑定前已被隐藏：remove_window 销毁设置窗"
                    );
                    view.update(cx, |shell, _| {
                        shell.mark_closed_without_attach();
                    });
                    let _ = handle.update(cx, |_, window, _| {
                        window.remove_window();
                    });
                }
                Some(token) => {
                    tracing::info!(hwnd, wayland, token, "打开设置窗完成");
                    view.update(cx, |shell, _| {
                        shell.set_instance_token(token);
                    });
                    if wayland {
                        let _ = handle.update(cx, |_, window, _| {
                            window.activate_window();
                        });
                    } else {
                        host.finish_initial_settings_window_visibility(hwnd, true);
                    }
                }
            }
        });
    })
}
