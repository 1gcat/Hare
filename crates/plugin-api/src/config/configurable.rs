use crate::config::action::ConfigActionDef;
use crate::config::component_core::ComponentCore;
use crate::config::component_type::ComponentType;
use crate::config::error::ConfigError;
use crate::config::setting_def::{CommitPolicy, SettingDefinition, SettingsContribution};
use async_trait::async_trait;

/// 所有可配置组件都需实现的核心契约。
///
/// 提供组件标识、配置定义、配置读写和配置变更回调能力。
#[async_trait]
pub trait Configurable: Send + Sync {
    /// 返回组件身份核心。
    ///
    /// 实现者只需提供对 `ComponentCore` 的引用，identity 相关方法即可使用默认实现。
    fn core(&self) -> &ComponentCore;

    fn component_id(&self) -> &str {
        self.core().component_id()
    }

    fn component_name(&self) -> &str {
        self.core().component_name()
    }

    fn component_type(&self) -> ComponentType {
        self.core().component_type()
    }

    /// 组件显示排序优先级，数值越小越靠前。
    fn priority(&self) -> u32 {
        self.core().priority()
    }

    /// 组件的功能描述文本，用于设置面板中向用户解释该组件的用途。
    fn component_description(&self) -> &str {
        self.core().component_description()
    }

    /// 返回组件的设置项 schema 定义列表。
    ///
    /// 组件实现者在此方法中通过 `SchemaBuilder` 声明所有配置字段。
    /// 默认返回空列表。
    fn setting_schema(&self) -> Vec<SettingDefinition>;

    /// 返回组件的配置提交策略。
    ///
    /// 内置组件默认允许值变更时立即提交（`CommitPolicy::ImmediateAllowed`）；
    /// 远端进程插件等需要显式暂存确认的组件可覆写为 `CommitPolicy::Staged`。
    /// 参数：无。
    /// 返回：当前组件的 `CommitPolicy`。
    fn commit_policy(&self) -> CommitPolicy {
        CommitPolicy::ImmediateAllowed
    }

    /// 将 `setting_schema()` 的输出编译为 `SettingsContribution`。
    ///
    /// 内含 schema 校验（重复 key、UI pointer 一致性、约束合法性等），
    /// 并将 `self.commit_policy()` 写入贡献元数据。
    /// 参数：无。
    /// 返回：成功返回 `SettingsContribution`，schema 校验失败返回 `ConfigError::ValidationFailed`。
    fn settings_contribution(&self) -> Result<SettingsContribution, ConfigError> {
        SettingsContribution::from_entries(self.setting_schema())
            .map(|c| c.with_commit_policy(self.commit_policy()))
            .map_err(ConfigError::ValidationFailed)
    }

    /// 获取组件当前的配置值（JSON 格式）。
    fn get_settings(&self) -> serde_json::Value {
        serde_json::json!({})
    }

    /// 应用配置到组件。
    /// 使用 &self 签名，组件内部通过 RwLock 等实现可变性。
    /// async：远端插件（RemoteComponent）实现需经 RPC 下发配置到插件进程。
    async fn apply_settings(&self, settings: serde_json::Value) -> Result<(), ConfigError> {
        let _ = settings;
        Ok(())
    }

    /// 校验一组配置值是否合法（不会实际应用）。
    /// async：远端插件实现需经 RPC 委托插件进程补充业务校验。
    async fn validate_settings(&self, settings: &serde_json::Value) -> Result<(), ConfigError> {
        let contribution = self.settings_contribution()?;
        // 组件无 schema 字段时，允许 settings 为 null（等价于空对象）。
        if contribution.properties.is_empty() && settings.is_null() {
            return Ok(());
        }
        contribution
            .validate_values(settings)
            .map_err(ConfigError::ValidationFailed)
    }

    fn get_default_settings(&self) -> serde_json::Value {
        match self.settings_contribution() {
            Ok(c) => c.default_settings(),
            Err(e) => {
                tracing::warn!("获取默认设置失败: {}", e);
                serde_json::Value::Object(serde_json::Map::new())
            }
        }
    }

    /// 返回组件运行态快照（非用户配置：不写入 settings、不下发前端、不参与远端配置同步）。
    ///
    /// 适用于需要在重启后延续统计/状态的**宿主内置组件**（写入独立的运行态文件）。
    /// 默认 None 表示该组件无运行态需要持久化；第三方插件组件（远端进程）不参与
    /// 本通道——它们经 SDK 的 `resource_*` / `cache_*` / `HARE_DATA_DIR` 自行持久化。
    fn runtime_state(&self) -> Option<serde_json::Value> {
        None
    }

    /// 从持久化的运行态恢复组件内部状态。
    ///
    /// 由 ConfigManager 在 `load_from_storage` 内对**当时已注册**的组件调用一次
    /// （内置组件在 Phase A 注册，故恢复先于搜索管道构建）；配置加载之后才注册的
    /// 组件（第三方插件组件）不经过本方法。默认空实现。
    fn restore_runtime_state(&self, state: serde_json::Value) {
        let _ = state;
    }

    fn on_settings_changed(&self) {}

    /// 返回该组件支持的配置动作定义列表。
    /// 配置动作用于在设置面板中提供一键式辅助操作（如自动检测浏览器），
    /// 前端据此渲染操作按钮，用户点击后通过 execute_config_action 执行。
    fn config_actions(&self) -> Vec<ConfigActionDef> {
        Vec::new()
    }

    /// 执行配置动作。
    /// 参数：action - 动作标识符，对应 ConfigActionDef.action。
    ///       params - 前端传递的附加参数（如书签文件路径）。
    /// 返回：动作执行结果（JSON 格式），由前端根据配置项类型解析并填充。
    async fn execute_config_action(
        &self,
        action: &str,
        params: &serde_json::Value,
    ) -> Result<serde_json::Value, String> {
        let _ = params;
        Err(format!("Unknown config action: {}", action))
    }

    /// 返回组件的默认启用状态。
    /// 某些组件可能默认禁用（如实验性功能）。
    /// 实际启用状态由 ConfigManager 管理，用户设置会覆盖此默认值。
    fn default_enabled(&self) -> bool {
        true
    }

    /// 组件启用状态变更通知钩子（插件及组件可按需启停后台任务或释放资源）。
    /// 参数：`enabled` - 最新启用状态（`true` 为启用，`false` 为禁用）。
    /// 返回：无（默认空实现）。
    async fn on_enabled_changed(&self, _enabled: bool) {}

    /// 应用退出前关停钩子（供组件释放资源或持久化运行态）。
    /// 参数：无。
    /// 返回：无（默认空实现；宿主在退出前以有界超时并发调用）。
    async fn shutdown(&self) {}
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::setting_def::CommitPolicy;

    struct DummyBuiltinConfigurable {
        core: ComponentCore,
    }

    impl DummyBuiltinConfigurable {
        fn new() -> Self {
            Self {
                core: ComponentCore::new(
                    "test.builtin".into(),
                    "Test Builtin".into(),
                    String::new(),
                    ComponentType::Core,
                    0,
                ),
            }
        }
    }

    #[async_trait]
    impl Configurable for DummyBuiltinConfigurable {
        fn core(&self) -> &ComponentCore {
            &self.core
        }

        fn setting_schema(&self) -> Vec<SettingDefinition> {
            Vec::new()
        }
    }

    /// 内置 `Configurable` 默认提交策略为 `CommitPolicy::ImmediateAllowed`，并透传至 `settings_contribution()`。
    #[test]
    fn configurable_defaults_to_immediate_allowed_commit_policy() {
        let dummy = DummyBuiltinConfigurable::new();
        assert_eq!(dummy.commit_policy(), CommitPolicy::ImmediateAllowed);
        assert_eq!(
            dummy.settings_contribution().unwrap().commit_policy,
            CommitPolicy::ImmediateAllowed
        );
    }
}
