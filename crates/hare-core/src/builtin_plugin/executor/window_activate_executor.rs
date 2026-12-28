use async_trait::async_trait;
use hare_plugin_api::config::{ComponentCore, ComponentType, Configurable, SettingDefinition};
use hare_plugin_api::host::PluginHandle;
use hare_plugin_api::services::IconRequest;
use hare_plugin_api::{
    ActionExecutor, ExecutionContext, ExecutionError, ExecutionTarget, ResultAction, TargetType,
};
use std::sync::Arc;
use tracing::warn;

use crate::core::action_ids::{ACTION_ACTIVATE_WINDOW, ACTION_EXECUTE};
use crate::core::config::hotkey_settings::DEFAULT_ACTIVATE_WINDOW_KEY;

/// 窗口激活执行器 - 负责唤醒已存在的程序窗口。
/// 通过 PluginHandle 委托给 SDK 层的 WindowManager 实现窗口激活。
pub struct WindowActivateExecutor {
    core: ComponentCore,
    plugin_handle: Arc<PluginHandle>,
}

impl WindowActivateExecutor {
    pub fn new(plugin_handle: Arc<PluginHandle>) -> Self {
        Self {
            core: ComponentCore::new(
                "window-activate-executor".to_string(),
                "窗口唤醒执行器".to_string(),
                "激活或切换到已打开的窗口".to_string(),
                ComponentType::ActionExecutor,
                50,
            ),
            plugin_handle,
        }
    }

    /// 尝试激活已存在的程序窗口。
    /// 根据 ExecutionTarget 类型与当前平台选择激活策略：
    /// - Path(.url): 按标题激活
    /// - Path(Windows .exe/.lnk): 先解析快捷方式再按进程名与 stem 激活
    /// - Path(非 Windows): 跳过 `.lnk` 解析，先按路径进程名/stem 激活，未命中再按候选标题回退
    /// - App: 按标题激活
    async fn try_activate(&self, target: &ExecutionTarget, name: &str) -> bool {
        match target {
            ExecutionTarget::Path(path) => {
                let has_ext = |expected: &str| {
                    std::path::Path::new(path)
                        .extension()
                        .and_then(|e| e.to_str())
                        .is_some_and(|e| e.eq_ignore_ascii_case(expected))
                };
                if has_ext("url") {
                    self.activate_by_title(name).await
                } else {
                    #[cfg(windows)]
                    {
                        let exe_path = if has_ext("exe") {
                            path.clone()
                        } else {
                            self.plugin_handle
                                .resolve_lnk_target(path)
                                .unwrap_or_default()
                        };
                        if exe_path.is_empty() {
                            return false;
                        }
                        self.activate_by_exe(&exe_path).await
                    }
                    #[cfg(not(windows))]
                    {
                        self.activate_non_windows_path(path, name).await
                    }
                }
            }
            ExecutionTarget::App(_) => self.activate_by_title(name).await,
            _ => false,
        }
    }

    /// 非 Windows 平台路径激活策略：不经 `.lnk` 解析，先按程序路径尝试，未命中再按候选标题回退。
    /// 参数：path - 目标可执行或桌面项路径；name - 候选展示标题。
    /// 返回：成功激活窗口返回 `true`，否则返回 `false`。
    #[cfg(any(not(windows), test))]
    async fn activate_non_windows_path(&self, path: &str, name: &str) -> bool {
        if self.activate_by_exe(path).await {
            true
        } else {
            self.activate_by_title(name).await
        }
    }

    /// 直接使用标题来激活窗口。
    async fn activate_by_title(&self, program_name: &str) -> bool {
        let handle = self.plugin_handle.clone();
        let program_name = program_name.to_string();
        match handle.activate_window_by_title(&program_name).await {
            Ok(activated) => activated,
            Err(e) => {
                warn!("按标题激活窗口失败: {}", e);
                false
            }
        }
    }

    /// 激活 .exe 程序的窗口，传入绝对路径。
    /// 先按进程名查找，未找到则按文件名（不含扩展名）按标题查找。
    async fn activate_by_exe(&self, path: &str) -> bool {
        let abs_path = std::path::Path::new(path);
        let program_name = match abs_path.file_name() {
            Some(name) => match name.to_str() {
                Some(s) => s.to_string(),
                None => return false,
            },
            None => return false,
        };
        let program_stem = match abs_path.file_stem() {
            Some(stem) => match stem.to_str() {
                Some(s) => s.to_string(),
                None => return false,
            },
            None => return false,
        };

        let handle = self.plugin_handle.clone();

        // 先按进程名查找窗口
        let activated = match handle.activate_window_by_process(&program_name).await {
            Ok(result) => result,
            Err(e) => {
                warn!("按进程名激活窗口失败: {}", e);
                false
            }
        };

        if activated {
            return true;
        }

        // 未找到则按文件主名按标题查找
        let handle2 = self.plugin_handle.clone();
        match handle2.activate_window_by_title(&program_stem).await {
            Ok(result) => result,
            Err(e) => {
                warn!("按标题激活窗口失败: {}", e);
                false
            }
        }
    }
}

#[async_trait]
impl Configurable for WindowActivateExecutor {
    fn core(&self) -> &ComponentCore {
        &self.core
    }

    fn setting_schema(&self) -> Vec<SettingDefinition> {
        vec![]
    }
}

#[async_trait]
impl ActionExecutor for WindowActivateExecutor {
    fn supported_target_types(&self) -> Vec<TargetType> {
        vec![TargetType::Path, TargetType::App]
    }

    fn supported_actions(&self) -> Vec<ResultAction> {
        vec![ResultAction {
            id: ACTION_ACTIVATE_WINDOW.to_string(),
            label: "common.activateWindow".to_string(),
            icon: IconRequest::Path(String::new()),
            is_default: false,
            shortcut_key: DEFAULT_ACTIVATE_WINDOW_KEY.to_string(),
            enters_session: false,
            keep_window_open: false,
        }]
    }

    async fn execute(&self, ctx: &ExecutionContext, action_id: &str) -> Result<(), ExecutionError> {
        match action_id {
            ACTION_ACTIVATE_WINDOW => {
                if self.try_activate(&ctx.target, &ctx.display_name).await {
                    Ok(())
                } else {
                    Err(ExecutionError::ActivationFailed {
                        fallback_action: ACTION_EXECUTE.to_string(),
                    })
                }
            }
            _ => Err(ExecutionError::UnsupportedAction(
                ctx.target.target_type(),
                action_id.to_string(),
            )),
        }
    }
}

use crate::plugin_framework::builtin_registry::{ExecutorEntry, InventoryContext};

pub(crate) fn build_window_activate_executor(
    ctx: &InventoryContext,
) -> (Arc<dyn Configurable>, Arc<dyn ActionExecutor>) {
    let handle = ctx.get_handle("window-activator");
    let exec: Arc<dyn ActionExecutor> = Arc::new(WindowActivateExecutor::new(handle));
    let configurable: Arc<dyn Configurable> = exec.clone();
    (configurable, exec)
}

::inventory::submit! {
    ExecutorEntry {
        component_id: "window-activate-executor",
        handle_key: "window-activator",
        priority: 50,
        factory: build_window_activate_executor,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sdk::HostApi;
    use hare_plugin_api::host::{HostApiError, PluginSdkConfig};
    use hare_plugin_api::mock::helpers::mock_platform_services;
    use hare_plugin_api::mock::{StubModelService, StubParameterResolver, StubStorageService};
    use hare_plugin_api::services::resource::AppResourceService;
    use hare_plugin_api::services::shell::lnk_resolver::LnkResolver;
    use hare_plugin_api::services::timer::TokioTimerManager;
    use hare_plugin_api::services::window::WindowManager;
    use parking_lot::Mutex;

    /// 断言非 Windows 路径不会触发 LnkResolver 的桩。
    struct PanicLnkResolver;

    impl LnkResolver for PanicLnkResolver {
        fn resolve_lnk_target(&self, _lnk_path: &str) -> Option<String> {
            panic!("非 Windows 激活路径不得调用 resolve_lnk_target");
        }
    }

    /// 记录型 WindowManager 桩，用于验证按进程名、stem 与标题回退的调用序列。
    struct RecordingWindowManager {
        calls: Mutex<Vec<(&'static str, String)>>,
        process_succeeds: bool,
    }

    #[async_trait]
    impl WindowManager for RecordingWindowManager {
        async fn activate_window_by_process(
            &self,
            process_name: &str,
        ) -> Result<bool, HostApiError> {
            self.calls
                .lock()
                .push(("process", process_name.to_string()));
            Ok(self.process_succeeds)
        }

        async fn activate_window_by_title(&self, title: &str) -> Result<bool, HostApiError> {
            self.calls.lock().push(("title", title.to_string()));
            Ok(false)
        }

        async fn activate_window_by_pid(&self, _pid: u32) -> Result<bool, HostApiError> {
            Ok(false)
        }

        fn is_foreground_fullscreen(&self) -> bool {
            false
        }
    }

    #[tokio::test]
    async fn window_activate_non_windows_uses_path_directly_without_lnk() {
        let make_exec = |process_succeeds: bool| {
            let wm = Arc::new(RecordingWindowManager {
                calls: Mutex::new(Vec::new()),
                process_succeeds,
            });
            let mut platform = mock_platform_services();
            platform.window_manager = wm.clone();
            platform.lnk_resolver = Arc::new(PanicLnkResolver);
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
            let handle = host_api.register("window-activator", PluginSdkConfig::default());
            (WindowActivateExecutor::new(handle), host_api, wm)
        };

        // 1. 按 exe 激活失败时回退到按候选标题激活，且不调用 resolve_lnk_target
        let (exec, host_api, wm) = make_exec(false);
        let activated = exec
            .activate_non_windows_path("/usr/bin/firefox", "Mozilla Firefox")
            .await;
        assert!(!activated);
        assert_eq!(
            *wm.calls.lock(),
            vec![
                ("process", "firefox".to_string()),
                ("title", "firefox".to_string()),
                ("title", "Mozilla Firefox".to_string()),
            ]
        );
        host_api.unregister("window-activator");

        // 2. 按 exe 激活成功时直接返回 true，不触发二次标题回退
        let (exec, host_api, wm) = make_exec(true);
        let activated = exec
            .activate_non_windows_path("/usr/bin/firefox", "Mozilla Firefox")
            .await;
        assert!(activated);
        assert_eq!(*wm.calls.lock(), vec![("process", "firefox".to_string())]);
        host_api.unregister("window-activator");
    }

    #[tokio::test]
    async fn try_activate_matches_url_and_exe_extensions_case_insensitively() {
        let make_exec = |process_succeeds: bool| {
            let wm = Arc::new(RecordingWindowManager {
                calls: Mutex::new(Vec::new()),
                process_succeeds,
            });
            let mut platform = mock_platform_services();
            platform.window_manager = wm.clone();
            platform.lnk_resolver = Arc::new(PanicLnkResolver);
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
            let handle = host_api.register("window-activator", PluginSdkConfig::default());
            (WindowActivateExecutor::new(handle), host_api, wm)
        };

        // 大写 .URL 快捷方式按标题激活，绝不触发 LnkResolver
        let (exec, host_api, wm) = make_exec(false);
        let _ = exec
            .try_activate(
                &ExecutionTarget::Path("C:/Desktop/SteamGame.URL".to_string()),
                "Steam Game",
            )
            .await;
        assert_eq!(*wm.calls.lock(), vec![("title", "Steam Game".to_string())]);
        host_api.unregister("window-activator");

        // 大写 .EXE 路径直接按进程名激活，绝不误入 resolve_lnk_target
        let (exec, host_api, wm) = make_exec(true);
        let activated = exec
            .try_activate(
                &ExecutionTarget::Path("C:/Program Files/App/TOOL.EXE".to_string()),
                "Tool",
            )
            .await;
        assert!(activated);
        assert_eq!(*wm.calls.lock(), vec![("process", "TOOL.EXE".to_string())]);
        host_api.unregister("window-activator");
    }
}
