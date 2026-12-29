pub mod cached_candidate;
pub mod info;
pub mod plugin_trait;
pub mod trigger;
pub mod types;

pub use cached_candidate::{CachedCandidateData, CandidateIndex, CandidateIndexEntry};
pub use info::{PluginDiagnostics, PluginInfo, PluginRuntimeState};
pub use plugin_trait::Plugin;
pub use trigger::keyword_trigger_match;
pub use types::{
    ActionExecutor, CandidateArbiterSignals, CandidateId, CandidateMatchOutcome,
    CandidateMatchPreview, CandidateMatchRequest, DataSource, ExecutionContext, ExecutionError,
    ExecutionTarget, HighlightSpan, KeywordInjector, KeywordInputSource, KeywordOptimizer,
    ListItem, MatchRule, MatchTier, PanelInteraction, PanelKeyAction, PanelKeyBinding,
    PanelQueryTrigger, PluginContext, PluginError, PluginKind, PluginMetadata, PluginMode,
    PluginTriggerRef, Query, QueryChannel, QueryResponse, QueryRevisionGate, RefineMode,
    RegistrationError, ResultAction, ScoreBooster, ScoreDetail, ScoreDetailKind, ScoredCandidate,
    SearchCandidate, SearchEngine, TargetType, TriggerAction, TriggerActionBehavior,
};
