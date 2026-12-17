//! 意图裁决器与三大内置搜索引擎、关键词优化器端到端集成测试。

use std::sync::Arc;

use async_trait::async_trait;
use hare_core::builtin_plugin::keyword_optimizer::{
    FirstLetterExtractor, PinyinConverter, SpaceNormalizer, SpaceRemover, SymbolRemover,
    UpperCaseLetterExtractor, VersionNumberRemover,
};
use hare_core::builtin_plugin::search_engine::launchy_search_model::LaunchySearchModel;
use hare_core::builtin_plugin::search_engine::skim_search_model::SkimSearchModel;
use hare_core::builtin_plugin::search_engine::standard_search_model::StandardSearchModel;
use hare_core::plugin_framework::{
    arbitrate_results, ArbitratedEntry, CandidatePipeline, ResolvedTriggerCandidate,
    SearchConfidence, SearchPipeline, TriggerFeedbackStore,
};
use hare_core::utils::collapse_repeated_spaces;
use hare_plugin_api::config::{ComponentCore, Configurable, SettingDefinition};
use hare_plugin_api::services::IconRequest;
use hare_plugin_api::{
    CachedCandidateData, DataSource, ExecutionTarget, KeywordOptimizer, MatchTier, PluginMode,
    SearchCandidate, SearchEngine, TriggerAction, TriggerActionBehavior,
};

/// 构造静态搜索候选，供端到端语料测试使用。
fn make_static_candidate(
    name: &str,
    target: ExecutionTarget,
    keywords: &[&str],
    bias: f64,
) -> SearchCandidate {
    SearchCandidate {
        id: 0,
        name: name.to_string(),
        icon: IconRequest::Data(String::new()),
        target,
        keywords: keywords.iter().map(|s| s.to_string()).collect(),
        bias,
        trigger_keywords: Vec::new(),
    }
}

/// 构造测试用动态第一候选项触发条目。
fn make_dynamic(
    plugin_id: &str,
    rule_id: &str,
    tier: MatchTier,
    priority: u32,
    mode: PluginMode,
) -> ResolvedTriggerCandidate {
    ResolvedTriggerCandidate {
        plugin_id: plugin_id.to_string(),
        plugin_name: format!("Name {plugin_id}"),
        plugin_mode: mode,
        plugin_priority: priority,
        rule_id: rule_id.to_string(),
        effective_tier: tier,
        title: format!("Trigger {plugin_id}"),
        subtitle: String::new(),
        icon: IconRequest::Data(String::new()),
        actions: vec![TriggerAction {
            id: "enter".to_string(),
            label: "common.open".to_string(),
            icon: None,
            is_default: true,
            shortcut_key: String::new(),
            behavior: TriggerActionBehavior::EnterSession {
                initial_query: None,
                auto_confirm: true,
            },
        }],
    }
}

/// 提取裁决条目在调试断言中的插件 ID 或静态候选 ID。
fn entry_tag(entry: &ArbitratedEntry) -> String {
    match entry {
        ArbitratedEntry::Static(s) => format!("S:{}", s.candidate_id),
        ArbitratedEntry::Dynamic(d) => format!("D:{}", d.plugin_id),
    }
}

/// 测试语料固定数据源桩（仅限 `three_engines_protect_multi_word_app_search` 使用）。
struct CorpusSource {
    /// 预置的应用与书签候选条目。
    items: Vec<SearchCandidate>,
}

#[async_trait]
impl Configurable for CorpusSource {
    fn core(&self) -> &ComponentCore {
        unreachable!("测试语料源不参与 ConfigManager 注册")
    }
    fn setting_schema(&self) -> Vec<SettingDefinition> {
        Vec::new()
    }
}

#[async_trait]
impl DataSource for CorpusSource {
    async fn fetch_candidates(&self) -> CachedCandidateData {
        let mut data = CachedCandidateData::new();
        for item in &self.items {
            data.add_candidate(item.clone());
        }
        data
    }
}

/// 构造经真实 `CandidatePipeline` + 全部 7 个内置 `KeywordOptimizer` 优化后的测试语料缓存。
async fn build_real_corpus_cache() -> CachedCandidateData {
    let mut pipeline = CandidatePipeline::new();
    pipeline.add_source(Arc::new(CorpusSource {
        items: vec![
            make_static_candidate(
                "Visual Studio Code",
                ExecutionTarget::Path("C:\\Program Files\\Microsoft VS Code\\Code.exe".into()),
                &[],
                0.0,
            ),
            make_static_candidate(
                "Google Chrome",
                ExecutionTarget::Path("C:\\Program Files\\Google\\Chrome\\chrome.exe".into()),
                &["chrome"],
                0.0,
            ),
            make_static_candidate(
                "Firefox",
                ExecutionTarget::Path("C:\\Program Files\\Mozilla Firefox\\firefox.exe".into()),
                &[],
                0.0,
            ),
            make_static_candidate(
                "360安全卫士",
                ExecutionTarget::Path("C:\\Program Files\\360\\360Safe\\360Safe.exe".into()),
                &[],
                0.0,
            ),
            make_static_candidate(
                "7-Zip",
                ExecutionTarget::Path("C:\\Program Files\\7-Zip\\7zFM.exe".into()),
                &[],
                0.0,
            ),
            make_static_candidate(
                "命令提示符",
                ExecutionTarget::Path("C:\\Windows\\System32\\cmd.exe".into()),
                // 对齐 ProgramSource 对本地化快捷方式的真实做法：保留原始文件名 stem "cmd"
                &["cmd"],
                0.0,
            ),
            make_static_candidate(
                "JSON Viewer",
                ExecutionTarget::Path("C:\\Tools\\JsonViewer.exe".into()),
                &[],
                0.0,
            ),
            make_static_candidate(
                "GitHub",
                ExecutionTarget::Url("https://github.com".into()),
                &["github.com"],
                0.0,
            ),
        ],
    }));

    let optimizers: Vec<Arc<dyn KeywordOptimizer>> = vec![
        Arc::new(VersionNumberRemover::new()),
        Arc::new(SpaceNormalizer::new()),
        Arc::new(PinyinConverter::new()),
        Arc::new(UpperCaseLetterExtractor::new()),
        Arc::new(FirstLetterExtractor::new()),
        Arc::new(SpaceRemover::new()),
        Arc::new(SymbolRemover::new()),
    ];
    for optimizer in optimizers {
        pipeline.add_keyword_optimizer(optimizer);
    }
    pipeline.collect().await
}

/// 按查询模拟首期 4 个标杆插件真实应产出的动态第一候选项（聚焦裁决与置信判定本身）。
fn simulated_dynamic_triggers(raw_query: &str) -> Vec<ResolvedTriggerCandidate> {
    let trimmed = raw_query.trim();
    let mut triggers = Vec::new();
    if trimmed == "1+2*3" {
        triggers.push(make_dynamic(
            "calculator",
            "expr",
            MatchTier::Strict,
            10,
            PluginMode::Inline,
        ));
    }
    if trimmed.starts_with("https://") {
        triggers.push(make_dynamic(
            "url-detect",
            "url",
            MatchTier::Strict,
            20,
            PluginMode::Inline,
        ));
    } else if trimmed == "github.com" {
        triggers.push(make_dynamic(
            "url-detect",
            "url",
            MatchTier::Ambiguous,
            20,
            PluginMode::Inline,
        ));
    }
    if trimmed.starts_with("C:\\") {
        triggers.push(make_dynamic(
            "path-detect",
            "path",
            MatchTier::Strict,
            30,
            PluginMode::Inline,
        ));
    }
    // translator 的 Over 规则：min_length >= 2，排除纯数学表达式符号集
    let math_only = trimmed
        .chars()
        .all(|c| c.is_ascii_digit() || c.is_whitespace() || "+-*/%^().".contains(c));
    if trimmed.chars().count() >= 2 && !math_only {
        triggers.push(make_dynamic(
            "translator",
            "translate",
            MatchTier::Fallback,
            40,
            PluginMode::Inline,
        ));
    }
    triggers
}

/// Review Focus #1：三大真实内置搜索引擎（Standard / Launchy / Skim）+ 真实 CandidatePipeline 语料回归验证。
#[tokio::test]
async fn three_engines_protect_multi_word_app_search() {
    let cached = build_real_corpus_cache().await;
    let feedback = TriggerFeedbackStore::new();

    let engines: [(&str, Arc<dyn SearchEngine>); 3] = [
        ("standard", Arc::new(StandardSearchModel::new())),
        ("launchy", Arc::new(LaunchySearchModel::new())),
        ("skim", Arc::new(SkimSearchModel::new())),
    ];

    // (raw_query, 期望置信度, 期望第1位是动态插件 ID 或 None 表示普通应用第1位, 期望首位应用名称子串(Static时))
    let cases: [(&str, SearchConfidence, Option<&str>, Option<&str>); 13] = [
        ("c", SearchConfidence::Strong, None, None),
        ("f", SearchConfidence::Strong, None, Some("Firefox")),
        (
            "vsc",
            SearchConfidence::Strong,
            None,
            Some("Visual Studio Code"),
        ),
        ("cmd", SearchConfidence::Strong, None, Some("命令提示符")),
        ("360", SearchConfidence::Strong, None, Some("360安全卫士")),
        ("7-zip", SearchConfidence::Strong, None, Some("7-Zip")),
        (
            "visual studio code",
            SearchConfidence::Strong,
            None,
            Some("Visual Studio Code"),
        ),
        (
            "studio code",
            SearchConfidence::Weak,
            None,
            Some("Visual Studio Code"),
        ),
        (
            "how to parse json",
            SearchConfidence::Miss,
            Some("translator"),
            None,
        ),
        ("1+2*3", SearchConfidence::Miss, Some("calculator"), None),
        (
            "https://example.com",
            SearchConfidence::Miss,
            Some("url-detect"),
            None,
        ),
        ("github.com", SearchConfidence::Strong, None, Some("GitHub")),
        (
            "C:\\Program Files",
            SearchConfidence::Miss,
            Some("path-detect"),
            None,
        ),
    ];

    let index = cached.to_index();
    for (engine_name, engine) in &engines {
        let pipeline = SearchPipeline::new(Arc::clone(engine), Vec::new(), 10);
        for (raw_query, expected_conf, expected_dyn_top, expected_static_name) in &cases {
            let normalized = collapse_repeated_spaces(&raw_query.to_lowercase());
            let scored = pipeline.search(&index, &normalized).await;
            let triggers = simulated_dynamic_triggers(raw_query);
            let result =
                arbitrate_results(raw_query, false, scored, &cached, triggers, &feedback, 10);

            assert_eq!(
                result.confidence, *expected_conf,
                "[{engine_name}] query={raw_query:?} 置信度不符"
            );
            assert_eq!(
                result.top_dynamic_plugin_id.as_deref(),
                *expected_dyn_top,
                "[{engine_name}] query={raw_query:?} 首位动态插件归属不符: {:?}",
                result.entries.first().map(entry_tag)
            );

            let first = result
                .entries
                .first()
                .unwrap_or_else(|| panic!("[{engine_name}] query={raw_query:?} 结果不应为空"));
            match (expected_dyn_top, first) {
                (Some(pid), ArbitratedEntry::Dynamic(d)) => {
                    assert_eq!(
                        d.plugin_id, *pid,
                        "[{engine_name}] query={raw_query:?} 首位插件应为 {pid}"
                    );
                }
                (None, ArbitratedEntry::Static(s)) => {
                    if let Some(name) = expected_static_name {
                        let cand = cached.get_candidate(s.candidate_id).unwrap();
                        assert_eq!(
                            cand.name, *name,
                            "[{engine_name}] query={raw_query:?} 首位普通应用应为 {name}, 实际为 {}",
                            cand.name
                        );
                    }
                }
                other => panic!(
                    "[{engine_name}] query={raw_query:?} 首位形态与预期不一致: {:?}",
                    other.0
                ),
            }

            // 专项校验 github.com：GitHub 书签居第 1 位，url-detect (Ambiguous) 紧随其后居第 2 位
            if *raw_query == "github.com" {
                assert!(
                    matches!(
                        result.entries.get(1),
                        Some(ArbitratedEntry::Dynamic(d)) if d.plugin_id == "url-detect"
                    ),
                    "[{engine_name}] github.com 第 2 位应为 url-detect (AfterStrong)"
                );
            }
        }
    }
}
