//! 意图裁决器与三大内置搜索引擎、关键词优化器端到端集成测试。

use std::sync::Arc;

use async_trait::async_trait;
use hare_core::builtin_plugin::keyword_optimizer::{
    FirstLetterExtractor, PinyinConverter, SpaceNormalizer, SpaceRemover, SymbolRemover,
    UpperCaseLetterExtractor, VersionNumberRemover,
};
use hare_core::builtin_plugin::score_booster::history_booster::HistoryBooster;
use hare_core::builtin_plugin::score_booster::query_affinity::QueryAffinityBooster;
use hare_core::builtin_plugin::search_engine::launchy_search_model::LaunchySearchModel;
use hare_core::builtin_plugin::search_engine::skim_search_model::SkimSearchModel;
use hare_core::builtin_plugin::search_engine::standard_search_model::StandardSearchModel;
use hare_core::plugin_framework::{
    ArbitratedEntry, CandidatePipeline, PluginRegistry, ResolvedTriggerCandidate, SearchConfidence,
    SearchPipeline, SessionDispatcher, TriggerFeedbackStore, arbitrate_results,
};
use hare_core::utils::collapse_repeated_spaces;
use hare_plugin_api::config::{ComponentCore, Configurable, SettingDefinition};
use hare_plugin_api::services::IconRequest;
use hare_plugin_api::{
    CachedCandidateData, CandidateArbiterSignals, DataSource, ExecutionTarget, KeywordOptimizer,
    MatchTier, PluginMode, Query, QueryRevisionGate, ScoreBooster, SearchCandidate, SearchEngine,
    TriggerAction, TriggerActionBehavior,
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

            // 专项校验 github.com：GitHub 书签居第 1 位，url-detect (Ambiguous) 紧随其后居第 2 位，
            // translator (Fallback) 位于第 3 位（AfterRelevant）
            if *raw_query == "github.com" {
                assert!(
                    matches!(
                        result.entries.get(1),
                        Some(ArbitratedEntry::Dynamic(d)) if d.plugin_id == "url-detect"
                    ),
                    "[{engine_name}] github.com 第 2 位应为 url-detect (AfterStrong)"
                );
                assert!(
                    matches!(
                        result.entries.get(2),
                        Some(ArbitratedEntry::Dynamic(d)) if d.plugin_id == "translator"
                    ),
                    "[{engine_name}] github.com 第 3 位应为 translator (AfterRelevant)"
                );
            }
        }
    }
}

/// 三大内置引擎（Standard / Launchy / Skim）端到端回归：验证 `Fallback`（translator）在强/弱命中场景
/// 排在头部连续相关静态候选之后、弱子串与无关凑数项之前，并遵守 `Strong<=4` / `Weak<=2` 首屏深度上限。
#[tokio::test]
async fn three_engines_place_fallback_after_leading_relevant_hits() {
    let mut pipeline = CandidatePipeline::new();
    pipeline.add_source(Arc::new(CorpusSource {
        items: vec![
            make_static_candidate(
                "Hare",
                ExecutionTarget::Path("C:\\Apps\\Hare\\hare.exe".into()),
                &[],
                0.0,
            ),
            make_static_candidate(
                "Hare Docs",
                ExecutionTarget::Path("C:\\Apps\\Hare\\docs.exe".into()),
                &[],
                0.0,
            ),
            make_static_candidate(
                "ShareX",
                ExecutionTarget::Path("C:\\Apps\\ShareX\\ShareX.exe".into()),
                &[],
                0.0,
            ),
            make_static_candidate(
                "Harness",
                ExecutionTarget::Path("C:\\Apps\\Harness\\harness.exe".into()),
                &[],
                0.0,
            ),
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
                "Notepad",
                ExecutionTarget::Path("C:\\Windows\\notepad.exe".into()),
                &[],
                0.0,
            ),
            make_static_candidate(
                "GitHub",
                ExecutionTarget::Url("https://github.com".into()),
                &["github.com"],
                0.0,
            ),
            make_static_candidate(
                "Windows Terminal",
                ExecutionTarget::Path("C:\\Windows\\wt.exe".into()),
                &[],
                0.0,
            ),
            make_static_candidate(
                "Windows Security",
                ExecutionTarget::Path("C:\\Windows\\sec.exe".into()),
                &[],
                0.0,
            ),
            make_static_candidate(
                "Windows PowerShell",
                ExecutionTarget::Path("C:\\Windows\\powershell.exe".into()),
                &[],
                0.0,
            ),
            make_static_candidate(
                "Windows Tools",
                ExecutionTarget::Path("C:\\Windows\\tools.exe".into()),
                &[],
                0.0,
            ),
            make_static_candidate(
                "Windows Backup",
                ExecutionTarget::Path("C:\\Windows\\backup.exe".into()),
                &[],
                0.0,
            ),
            make_static_candidate(
                "Windows Media Player",
                ExecutionTarget::Path("C:\\Windows\\wmplayer.exe".into()),
                &[],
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
    let cached = pipeline.collect().await;
    let index = cached.to_index();
    let feedback = TriggerFeedbackStore::new();

    let engines: [(&str, Arc<dyn SearchEngine>); 3] = [
        ("standard", Arc::new(StandardSearchModel::new())),
        ("launchy", Arc::new(LaunchySearchModel::new())),
        ("skim", Arc::new(SkimSearchModel::new())),
    ];

    let entry_label = |entry: &ArbitratedEntry| -> String {
        match entry {
            ArbitratedEntry::Static(s) => cached
                .get_candidate(s.candidate_id)
                .map(|c| c.name.clone())
                .unwrap_or_default(),
            ArbitratedEntry::Dynamic(d) => format!("D:{}", d.plugin_id),
        }
    };

    for (engine_name, engine) in &engines {
        let search_pipeline = SearchPipeline::new(Arc::clone(engine), Vec::new(), 10);

        // 1. "Hare"：Hare 稳居首位，头部非 Miss 范围内的强匹配（Hare Docs）不落到 translator 之后，
        // 模糊/无关项（Harness / Google Chrome）均排在 translator 之后
        let hare_scored = search_pipeline.search(&index, "hare").await;
        let hare_res = arbitrate_results(
            "Hare",
            false,
            hare_scored,
            &cached,
            simulated_dynamic_triggers("Hare"),
            &feedback,
            10,
        );
        let hare_labels: Vec<String> = hare_res.entries.iter().map(entry_label).collect();
        assert_eq!(
            hare_res.confidence,
            SearchConfidence::Strong,
            "[{engine_name}] Hare 应为 Strong"
        );
        assert_eq!(
            hare_labels[0], "Hare",
            "[{engine_name}] Hare 应稳居首位: {hare_labels:?}"
        );
        let translator_pos = hare_labels
            .iter()
            .position(|l| l == "D:translator")
            .unwrap_or_else(|| panic!("[{engine_name}] 应包含 translator 候选项: {hare_labels:?}"));
        let hare_docs_pos = hare_labels
            .iter()
            .position(|l| l == "Hare Docs")
            .unwrap_or_else(|| panic!("[{engine_name}] 应包含 Hare Docs: {hare_labels:?}"));
        assert!(
            hare_docs_pos < translator_pos && translator_pos <= 4,
            "[{engine_name}] Hare Docs 应排在 translator 之前且 translator 留在首屏: {hare_labels:?}"
        );
        for noise_name in ["Harness", "Google Chrome"] {
            if let Some(pos) = hare_labels.iter().position(|l| l == noise_name) {
                assert!(
                    pos > translator_pos,
                    "[{engine_name}] 非强匹配/凑数项 {noise_name} 应排在 translator 之后: {hare_labels:?}"
                );
            }
        }
        // 当引擎本身将 Hare Docs 排在 ShareX 之前（如 Launchy / Skim）时，弱子串 ShareX 也排在 translator 之后
        if let Some(sharex_pos) = hare_labels.iter().position(|l| l == "ShareX")
            && hare_docs_pos < sharex_pos
        {
            assert!(
                sharex_pos > translator_pos,
                "[{engine_name}] 尾部弱子串 ShareX 应排在 translator 之后: {hare_labels:?}"
            );
        }

        // 2. "studio code"（非粘贴）：Visual Studio Code（Weak）居第 1 位，translator 紧随居第 2 位（不沉底）
        let weak_scored = search_pipeline.search(&index, "studio code").await;
        let weak_res = arbitrate_results(
            "studio code",
            false,
            weak_scored,
            &cached,
            simulated_dynamic_triggers("studio code"),
            &feedback,
            10,
        );
        let weak_labels: Vec<String> = weak_res.entries.iter().map(entry_label).collect();
        assert_eq!(weak_res.confidence, SearchConfidence::Weak);
        assert_eq!(
            weak_labels[0], "Visual Studio Code",
            "[{engine_name}] studio code 首位应为 Visual Studio Code: {weak_labels:?}"
        );
        assert_eq!(
            weak_labels[1], "D:translator",
            "[{engine_name}] Weak 下 translator 应紧随 Visual Studio Code 居第 2 位: {weak_labels:?}"
        );

        // 3. "github.com"：GitHub(Strong) -> url-detect(Ambiguous) -> translator(Fallback)
        let gh_scored = search_pipeline.search(&index, "github.com").await;
        let gh_res = arbitrate_results(
            "github.com",
            false,
            gh_scored,
            &cached,
            simulated_dynamic_triggers("github.com"),
            &feedback,
            10,
        );
        let gh_labels: Vec<String> = gh_res.entries.iter().map(entry_label).collect();
        assert_eq!(gh_res.confidence, SearchConfidence::Strong);
        assert_eq!(
            &gh_labels[0..3],
            &["GitHub", "D:url-detect", "D:translator"],
            "[{engine_name}] github.com 顺序应为 GitHub -> url-detect -> translator: {gh_labels:?}"
        );

        // 4. "windows"（6 条 Strong 前缀）：最多前置 4 条，translator 落在第 5 位（首屏可见）
        let win_scored = search_pipeline.search(&index, "windows").await;
        let win_res = arbitrate_results(
            "windows",
            false,
            win_scored,
            &cached,
            simulated_dynamic_triggers("windows"),
            &feedback,
            10,
        );
        let win_labels: Vec<String> = win_res.entries.iter().map(entry_label).collect();
        assert_eq!(win_res.confidence, SearchConfidence::Strong);
        assert!(
            win_labels[0..4].iter().all(|l| l.starts_with("Windows ")),
            "[{engine_name}] 前 4 位应均为 Windows 强匹配应用: {win_labels:?}"
        );
        assert_eq!(
            win_labels[4], "D:translator",
            "[{engine_name}] 强匹配超 4 条时 translator 应固定落在第 5 位（首屏可见）: {win_labels:?}"
        );

        // 5. "visual studio code"（长粘贴 is_paste=true）：Strong 首位不被抢占，translator 排第 2 位
        let vsc_scored = search_pipeline.search(&index, "visual studio code").await;
        let vsc_res = arbitrate_results(
            "visual studio code",
            true,
            vsc_scored,
            &cached,
            simulated_dynamic_triggers("visual studio code"),
            &feedback,
            10,
        );
        let vsc_labels: Vec<String> = vsc_res.entries.iter().map(entry_label).collect();
        assert_eq!(vsc_res.confidence, SearchConfidence::Strong);
        assert_eq!(
            &vsc_labels[0..2],
            &["Visual Studio Code", "D:translator"],
            "[{engine_name}] Strong 长粘贴不抢首位，translator 排第 2 位: {vsc_labels:?}"
        );
    }
}

/// 三大真实内置搜索引擎 × 真实 `HistoryBooster` + `QueryAffinityBooster` 快路径等价性与协作取消验证：
/// 1. 精确命中、弱子串、高偏置无匹配、正向亲和命中与空查询下，`calculate_scores_fast` + `boost_fast`
///    产出零 `detailed_score` 分配、与 `calculate_scores` + `boost` 数值分数一致，且信号语义对齐；
/// 2. 通过 `SessionDispatcher::route_query_ui` 端到端验证 `search_confidence` 与全量 `arbitrate_results` 完全一致；
/// 3. 超过 256 条候选时，过期 `QueryRevisionGate` 在引擎与增强器快路径立即返回 `None` / `false`。
#[tokio::test]
async fn real_builtin_engines_and_boosters_fast_path_matches_full_path_and_cancels() {
    let mut cache = CachedCandidateData::new();
    cache.add_candidate(make_static_candidate(
        "Visual Studio Code",
        ExecutionTarget::Path("C:\\vscode.exe".into()),
        &["visual studio code", "vsc"],
        0.0,
    ));
    cache.add_candidate(make_static_candidate(
        "Google Chrome",
        ExecutionTarget::Path("C:\\chrome.exe".into()),
        &["google chrome", "chrome"],
        0.0,
    ));
    cache.add_candidate(make_static_candidate(
        "High Bias Unrelated",
        ExecutionTarget::Path("C:\\bias-only.exe".into()),
        &["abc"],
        500.0,
    ));
    let index = cache.to_index();

    let history = Arc::new(HistoryBooster::new());
    let affinity = Arc::new(QueryAffinityBooster::new());
    // 给 vscode 记录历史启动与对 "studio code" 及 "zzzzzz" 的查询亲和，覆盖有效匹配 + 亲和与无匹配 + 亲和两态
    history.record(1, &index, "studio code").await;
    history.record(3, &index, "zzzzzz").await;
    affinity.record(1, &index, "studio code").await;
    affinity.record(3, &index, "zzzzzz").await;

    let engines: Vec<(&str, Arc<dyn SearchEngine>)> = vec![
        ("standard", Arc::new(StandardSearchModel::new())),
        ("launchy", Arc::new(LaunchySearchModel::new())),
        ("skim", Arc::new(SkimSearchModel::new())),
    ];
    let queries = ["vsc", "studio code", "zzzzzz", ""];

    for (engine_name, engine) in &engines {
        for raw_query in queries {
            let norm = collapse_repeated_spaces(&raw_query.to_lowercase());

            // 完整路径（带 ScoreDetail）
            let mut full_scored = engine.calculate_scores(&index, &norm).await;
            history.boost(&mut full_scored, &index, &norm).await;
            affinity.boost(&mut full_scored, &index, &norm).await;

            // 快路径（零 ScoreDetail + CandidateArbiterSignals）
            let (mut fast_scored, mut fast_signals) = engine
                .calculate_scores_fast(&index, &norm, None)
                .await
                .expect("未取消时快路径应返回 Some");
            assert!(
                history
                    .boost_fast(&mut fast_scored, &mut fast_signals, &index, &norm, None)
                    .await
            );
            assert!(
                affinity
                    .boost_fast(&mut fast_scored, &mut fast_signals, &index, &norm, None)
                    .await
            );

            assert_eq!(fast_scored.len(), full_scored.len());
            assert_eq!(fast_signals.len(), full_scored.len());
            for ((fast_c, fast_sig), full_c) in fast_scored
                .iter()
                .zip(fast_signals.iter())
                .zip(full_scored.iter())
            {
                assert_eq!(fast_c.candidate_id, full_c.candidate_id);
                assert!(
                    fast_c.detailed_score.is_empty(),
                    "[{engine_name}] query={raw_query:?} 快路径不得分配 detailed_score"
                );
                assert!(
                    (fast_c.score - full_c.score).abs() < 1e-9,
                    "[{engine_name}] query={raw_query:?} id={} 快路径分数 {} != 全量分数 {}",
                    fast_c.candidate_id,
                    fast_c.score,
                    full_c.score
                );
                let full_has_affinity = full_c
                    .detailed_score
                    .iter()
                    .any(|d| d.description == "查询亲和分数" && d.score > 0.0);
                assert_eq!(
                    fast_sig.has_positive_query_affinity, full_has_affinity,
                    "[{engine_name}] query={raw_query:?} id={} 亲和信号不一致",
                    fast_c.candidate_id
                );
                let full_no_match = full_c
                    .detailed_score
                    .iter()
                    .any(|d| d.description == "固定偏移(无匹配)");
                if full_no_match {
                    assert!(
                        !fast_sig.has_valid_engine_match,
                        "[{engine_name}] query={raw_query:?} id={} 固定偏移(无匹配)必须映射 has_valid_engine_match=false",
                        fast_c.candidate_id
                    );
                }
            }

            // 通过 SessionDispatcher::route_query_ui 验证热路径 search_confidence 与全量 arbitrate_results 完全一致
            if !raw_query.is_empty() {
                let boosters: Vec<Arc<dyn ScoreBooster>> = vec![history.clone(), affinity.clone()];
                let pipeline = SearchPipeline::new(Arc::clone(engine), boosters, 10);
                let all_sorted = pipeline.search(&index, &norm).await;
                let expected_conf = arbitrate_results(
                    raw_query,
                    false,
                    all_sorted,
                    &cache,
                    Vec::new(),
                    &TriggerFeedbackStore::new(),
                    10,
                )
                .confidence;

                let dispatcher = SessionDispatcher::new(Arc::new(PluginRegistry::new()));
                dispatcher.set_search_pipeline(pipeline);
                dispatcher.set_cached_candidates(cache.clone());
                let routed = dispatcher
                    .route_query_ui(
                        "trace-parity",
                        &Query {
                            id: "trace-parity".into(),
                            raw_query: raw_query.to_string(),
                            search_term: norm.clone(),
                            confirm: false,
                            is_paste: false,
                        },
                    )
                    .await
                    .expect("route_query_ui 应成功");
                let expected_str = match expected_conf {
                    SearchConfidence::Strong => "strong",
                    SearchConfidence::Weak => "weak",
                    SearchConfidence::Miss => "miss",
                };
                assert_eq!(
                    routed.search_confidence,
                    Some(expected_str),
                    "[{engine_name}] query={raw_query:?} UI 快路径置信度与全量路径不一致"
                );
            }
        }
    }

    // 过期门控在 >256 条候选场景下立即中止引擎与增强器
    let mut large_cache = CachedCandidateData::new();
    for i in 0..300usize {
        large_cache.add_candidate(make_static_candidate(
            &format!("Bulk App {i}"),
            ExecutionTarget::Path(format!("C:\\bulk-{i}.exe")),
            &[&format!("bulk app {i}")],
            0.0,
        ));
    }
    let large_index = large_cache.to_index();
    let latest = Arc::new(std::sync::atomic::AtomicU64::new(10));
    let stale_gate = QueryRevisionGate::new(9, latest);
    for (engine_name, engine) in &engines {
        assert!(
            engine
                .calculate_scores_fast(&large_index, "bulk", Some(&stale_gate))
                .await
                .is_none(),
            "[{engine_name}] 过期 gate 必须返回 None"
        );
    }
    let mut dummy_scored = Vec::new();
    let mut dummy_signals: Vec<CandidateArbiterSignals> = Vec::new();
    assert!(
        !history
            .boost_fast(
                &mut dummy_scored,
                &mut dummy_signals,
                &large_index,
                "bulk",
                Some(&stale_gate)
            )
            .await
    );
    assert!(
        !affinity
            .boost_fast(
                &mut dummy_scored,
                &mut dummy_signals,
                &large_index,
                "bulk",
                Some(&stale_gate)
            )
            .await
    );
}
