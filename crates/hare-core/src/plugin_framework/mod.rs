pub mod builtin_registry;
mod candidate_filter;
mod candidate_pipeline;
pub mod circuit_breaker;
pub mod component_registry;
mod executor_registry;
pub mod highlight;
pub mod host_handler;
pub mod inspector;
pub(crate) mod intent_arbiter;
pub mod panel_hotkey;
pub mod plugin_info;
pub(crate) mod plugin_installer;
pub mod plugin_manager;
pub mod plugin_wake_executor;
pub mod registry;
mod search_pipeline;
pub mod session_dispatcher;
pub mod trigger_feedback;
pub(crate) mod trigger_matcher;

// 类型 re-export（消除冗余 types.rs shim，所有使用者直接从 hare_plugin_api 导入）
pub use hare_plugin_api::config::{ComponentType, ConfigError, PathMode, SettingDefinition};
pub use hare_plugin_api::{
    ActionExecutor, ExecutionContext, ExecutionError, ExecutionTarget, ListItem, Plugin,
    PluginContext, PluginError, PluginMetadata, Query, RegistrationError, ResultAction, TargetType,
};

pub use candidate_pipeline::CandidatePipeline;
pub use executor_registry::ExecutorRegistry;
pub use intent_arbiter::{
    ArbitratedEntry, ArbitratedList, SearchConfidence, arbitrate_results,
    arbitrate_results_with_signals,
};
pub use plugin_manager::PluginManagerError;
pub use registry::PluginRegistry;
pub use search_pipeline::*;
pub use trigger_matcher::ResolvedTriggerCandidate;

// 会话调度与状态（Dispatcher 直接内嵌默认搜索与插件逻辑，无流程抽象层）
pub use crate::core::session_state::*;
pub use session_dispatcher::{
    CandidateExcludeOptions, ConfirmError, ConfirmOutcome, ConfirmRequest, RoutedConfirm,
    RoutedQuery, SessionDispatcher, SessionDispatcherError,
    build_exclusion_settings_with_candidate,
};
pub use trigger_feedback::{QueryOverrideKind, TriggerFeedbackSnapshot, TriggerFeedbackStore};
