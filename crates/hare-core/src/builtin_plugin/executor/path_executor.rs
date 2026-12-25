use async_trait::async_trait;
use hare_plugin_api::config::{ComponentCore, ComponentType, Configurable, SettingDefinition};
use hare_plugin_api::host::{OpenTarget, PluginHandle};
use hare_plugin_api::services::IconRequest;
use hare_plugin_api::{
    ActionExecutor, ExecutionContext, ExecutionError, ExecutionTarget, ResultAction, TargetType,
};
use std::sync::Arc;
use tracing::warn;

use crate::core::action_ids::{ACTION_EXECUTE, ACTION_EXECUTE_ADMIN, ACTION_OPEN_FOLDER};
use crate::core::config::hotkey_settings::DEFAULT_OPEN_FOLDER_KEY;
#[cfg(not(target_os = "macos"))]
use crate::core::config::hotkey_settings::DEFAULT_RUN_AS_ADMIN_KEY;

/// 路径执行器 - 负责通过文件路径启动程序
/// 支持普通启动、管理员启动和打开所在文件夹
pub struct PathExecutor {
    core: ComponentCore,
    plugin_handle: Arc<PluginHandle>,
}

impl PathExecutor {
    pub fn new(plugin_handle: Arc<PluginHandle>) -> Self {
        Self {
            core: ComponentCore::new(
                "path-executor".to_string(),
                "路径执行器".to_string(),
                "使用系统默认程序打开文件或路径".to_string(),
                ComponentType::ActionExecutor,
                0,
            ),
            plugin_handle,
        }
    }

    /// 普通启动程序。
    async fn execute_normal(&self, path: &str) {
        let handle = self.plugin_handle.clone();
        let path = path.to_string();
        if let Err(e) = handle.shell_open(OpenTarget::File(path)).await {
            warn!("启动程序失败: {}", e);
        }
    }

    /// 以管理员权限启动程序
    #[cfg(not(target_os = "macos"))]
    async fn execute_elevation(&self, path: &str) {
        let handle = self.plugin_handle.clone();
        let path = path.to_string();
        if let Err(e) = handle.shell_execute_elevation(&path).await {
            warn!("管理员启动失败: {}", e);
        }
    }

    /// 打开目标文件所在的文件夹
    async fn open_folder(&self, path: &str) -> Result<(), ExecutionError> {
        let handle = self.plugin_handle.clone();
        let path = path.to_string();
        handle
            .shell_open_folder(&path)
            .await
            .map_err(|e| ExecutionError::Failed(format!("打开文件夹失败: {}", e)))
    }
}

#[async_trait]
impl Configurable for PathExecutor {
    fn core(&self) -> &ComponentCore {
        &self.core
    }

    fn setting_schema(&self) -> Vec<SettingDefinition> {
        vec![]
    }
}

impl Default for PathExecutor {
    fn default() -> Self {
        panic!("PathExecutor 必须通过 new(plugin_handle) 创建，不支持 Default");
    }
}

#[async_trait]
impl ActionExecutor for PathExecutor {
    fn supported_target_types(&self) -> Vec<TargetType> {
        vec![TargetType::Path]
    }

    fn supported_actions(&self) -> Vec<ResultAction> {
        let mut actions = vec![
            ResultAction {
                id: ACTION_EXECUTE.to_string(),
                label: "common.open".to_string(),
                icon: IconRequest::Path(String::new()),
                is_default: true,
                shortcut_key: String::new(),
                enters_session: false,
                keep_window_open: false,
            },
            ResultAction {
                id: ACTION_OPEN_FOLDER.to_string(),
                label: "common.openFolder".to_string(),
                icon: IconRequest::Path(String::new()),
                is_default: false,
                shortcut_key: DEFAULT_OPEN_FOLDER_KEY.to_string(),
                enters_session: false,
                keep_window_open: false,
            },
        ];

        #[cfg(not(target_os = "macos"))]
        actions.push(ResultAction {
            id: ACTION_EXECUTE_ADMIN.to_string(),
            label: "common.runAsAdmin".to_string(),
            icon: IconRequest::Path(String::new()),
            is_default: false,
            shortcut_key: DEFAULT_RUN_AS_ADMIN_KEY.to_string(),
            enters_session: false,
            keep_window_open: false,
        });

        actions
    }

    async fn execute(&self, ctx: &ExecutionContext, action_id: &str) -> Result<(), ExecutionError> {
        let path = match &ctx.target {
            ExecutionTarget::Path(p) => p,
            _ => {
                return Err(ExecutionError::Failed(
                    "Invalid target type for PathExecutor".into(),
                ));
            }
        };

        match action_id {
            ACTION_EXECUTE => {
                self.execute_normal(path).await;
                Ok(())
            }
            ACTION_OPEN_FOLDER => self.open_folder(path).await,
            #[cfg(not(target_os = "macos"))]
            ACTION_EXECUTE_ADMIN => {
                self.execute_elevation(path).await;
                Ok(())
            }
            _ => Err(ExecutionError::UnsupportedAction(
                TargetType::Path,
                action_id.to_string(),
            )),
        }
    }
}

use crate::plugin_framework::builtin_registry::{ExecutorEntry, InventoryContext};

pub(crate) fn build_path_executor(
    ctx: &InventoryContext,
) -> (Arc<dyn Configurable>, Arc<dyn ActionExecutor>) {
    let handle = ctx.get_handle("shell-executor");
    let exec: Arc<dyn ActionExecutor> = Arc::new(PathExecutor::new(handle));
    let configurable: Arc<dyn Configurable> = exec.clone();
    (configurable, exec)
}

::inventory::submit! {
    ExecutorEntry {
        component_id: "path-executor",
        handle_key: "shell-executor",
        priority: 0,
        factory: build_path_executor,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hare_plugin_api::mock::helpers::mock_plugin_handle;

    #[test]
    fn path_executor_actions_order_and_default_shortcuts() {
        let exec = PathExecutor::new(mock_plugin_handle());
        let actions = exec.supported_actions();
        let pairs: Vec<(&str, &str)> = actions
            .iter()
            .map(|a| (a.id.as_str(), a.shortcut_key.as_str()))
            .collect();

        #[cfg(not(target_os = "macos"))]
        assert_eq!(
            pairs,
            vec![
                ("execute", ""),
                ("open_folder", "Ctrl+Enter"),
                ("execute_admin", "Alt+Enter"),
            ]
        );
        #[cfg(target_os = "macos")]
        assert_eq!(pairs, vec![("execute", ""), ("open_folder", "Ctrl+Enter")]);
    }
}
