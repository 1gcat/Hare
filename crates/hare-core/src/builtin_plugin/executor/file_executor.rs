use async_trait::async_trait;
use hare_plugin_api::config::{ComponentCore, ComponentType, Configurable, SettingDefinition};
use hare_plugin_api::host::{OpenTarget, PluginHandle};
use hare_plugin_api::services::IconRequest;
use hare_plugin_api::{
    ActionExecutor, ExecutionContext, ExecutionError, ExecutionTarget, ResultAction, TargetType,
};
use std::sync::Arc;

use crate::core::action_ids::{ACTION_EXECUTE, ACTION_OPEN_FOLDER};
use crate::core::config::hotkey_settings::DEFAULT_OPEN_FOLDER_KEY;

/// 文件执行器 - 负责使用系统默认方式打开文件
/// 支持打开文件和打开所在文件夹
pub struct FileExecutor {
    core: ComponentCore,
    plugin_handle: Arc<PluginHandle>,
}

impl FileExecutor {
    pub fn new(plugin_handle: Arc<PluginHandle>) -> Self {
        Self {
            core: ComponentCore::new(
                "file-executor".to_string(),
                "文件执行器".to_string(),
                "使用系统默认程序打开文件或目录".to_string(),
                ComponentType::ActionExecutor,
                10,
            ),
            plugin_handle,
        }
    }

    /// 使用系统默认程序打开文件
    async fn execute_file(&self, file_name: &str) -> Result<(), ExecutionError> {
        let handle = self.plugin_handle.clone();
        let file_name = file_name.to_string();
        handle
            .shell_open(OpenTarget::File(file_name))
            .await
            .map_err(|e| ExecutionError::Failed(format!("启动文件失败: {}", e)))
    }

    /// 打开目标文件所在的文件夹
    async fn open_folder(&self, file_name: &str) -> Result<(), ExecutionError> {
        let handle = self.plugin_handle.clone();
        let file_name = file_name.to_string();
        handle
            .shell_open_folder(&file_name)
            .await
            .map_err(|e| ExecutionError::Failed(format!("打开文件夹失败: {}", e)))
    }
}

#[async_trait]
impl Configurable for FileExecutor {
    fn core(&self) -> &ComponentCore {
        &self.core
    }

    fn setting_schema(&self) -> Vec<SettingDefinition> {
        vec![]
    }
}

impl Default for FileExecutor {
    fn default() -> Self {
        panic!("FileExecutor 必须通过 new(plugin_handle) 创建，不支持 Default");
    }
}

#[async_trait]
impl ActionExecutor for FileExecutor {
    fn supported_target_types(&self) -> Vec<TargetType> {
        vec![TargetType::File]
    }

    fn supported_actions(&self) -> Vec<ResultAction> {
        vec![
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
        ]
    }

    async fn execute(&self, ctx: &ExecutionContext, action_id: &str) -> Result<(), ExecutionError> {
        let file_name = match &ctx.target {
            ExecutionTarget::File(f) => f,
            _ => {
                return Err(ExecutionError::Failed(
                    "Invalid target type for FileExecutor".into(),
                ));
            }
        };

        match action_id {
            ACTION_EXECUTE => self.execute_file(file_name).await,
            ACTION_OPEN_FOLDER => self.open_folder(file_name).await,
            _ => Err(ExecutionError::UnsupportedAction(
                TargetType::File,
                action_id.to_string(),
            )),
        }
    }
}

use crate::plugin_framework::builtin_registry::{ExecutorEntry, InventoryContext};

pub(crate) fn build_file_executor(
    ctx: &InventoryContext,
) -> (Arc<dyn Configurable>, Arc<dyn ActionExecutor>) {
    let handle = ctx.get_handle("shell-executor");
    let exec: Arc<dyn ActionExecutor> = Arc::new(FileExecutor::new(handle));
    let configurable: Arc<dyn Configurable> = exec.clone();
    (configurable, exec)
}

::inventory::submit! {
    ExecutorEntry {
        component_id: "file-executor",
        handle_key: "shell-executor",
        priority: 10,
        factory: build_file_executor,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hare_plugin_api::mock::helpers::mock_plugin_handle;

    #[test]
    fn file_executor_open_folder_binds_ctrl_enter() {
        let exec = FileExecutor::new(mock_plugin_handle());
        let actions = exec.supported_actions();
        let open_folder = actions
            .iter()
            .find(|a| a.id == "open_folder")
            .expect("open_folder action must exist");
        assert_eq!(open_folder.shortcut_key, "Ctrl+Enter");
    }
}
