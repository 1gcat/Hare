//! 内置标杆插件（URL/路径/计算器/翻译）与 SessionDispatcher 第一候选项端到端集成测试。

use std::sync::Arc;

use async_trait::async_trait;
use hare_core::builtin_plugin::keyword_optimizer::{
    FirstLetterExtractor, PinyinConverter, SpaceNormalizer, SpaceRemover, SymbolRemover,
    UpperCaseLetterExtractor, VersionNumberRemover,
};
use hare_core::builtin_plugin::search_engine::standard_search_model::StandardSearchModel;
use hare_core::core::i18n::I18nManager;
use hare_core::core::session_state::{InputMatch, PluginIdentity, PluginView, SessionOwner};
use hare_core::plugin_framework::builtin_registry::{InventoryContext, PluginEntry};
use hare_core::plugin_framework::{
    CandidatePipeline, ConfirmOutcome, ConfirmRequest, PluginRegistry, SearchPipeline,
    SessionDispatcher,
};
use hare_core::sdk::HostApi;
use hare_plugin_api::config::{ComponentCore, Configurable, SettingDefinition};
use hare_plugin_api::host::OpenTarget;
use hare_plugin_api::mock::helpers::{mock_platform_services, mock_plugin_handle_recording};
use hare_plugin_api::mock::{StubModelService, StubParameterResolver, StubStorageService};
use hare_plugin_api::services::icon_request::IconRequest;
use hare_plugin_api::services::resource::AppResourceService;
use hare_plugin_api::services::storage::storage_service::StorageService;
use hare_plugin_api::services::theme::{Theme, ThemeProvider};
use hare_plugin_api::services::timer::TokioTimerManager;
use hare_plugin_api::{
    CachedCandidateData, DataSource, ExecutionTarget, HostApiError, KeywordOptimizer,
    PluginContext, Query, QueryResponse, SearchCandidate,
};

/// 测试主题提供器，固定返回浅色主题。
struct StubThemeProvider;

impl ThemeProvider for StubThemeProvider {
    /// 返回固定浅色主题供测试 HostApi 构造。
    fn current_system_theme(&self) -> Result<Theme, HostApiError> {
        Ok(Theme::Light)
    }
}

/// 构建仅含桩组件的 HostApi（测试专用，不触达真实平台能力）。
fn test_host_api() -> Arc<HostApi> {
    let storage: Arc<dyn StorageService> = Arc::new(StubStorageService);
    let mut platform = mock_platform_services();
    platform.theme_provider = Arc::new(StubThemeProvider);
    let api = HostApi::builder("mock_icons".to_string())
        .platform(platform)
        .parameter_resolver(Arc::new(StubParameterResolver))
        .timer_manager(Arc::new(TokioTimerManager::new()))
        .storage_service(storage)
        .app_resource(Arc::new(AppResourceService::new("mock_icons".to_string())))
        .model_service(Arc::new(StubModelService))
        .notify_callback(|_, _| {})
        .hide_window_callback(|| {})
        .show_window_callback(|| {})
        .is_window_visible_callback(|| false)
        .set_window_position_callback(|_, _| {})
        .build()
        .expect("构建测试 HostApi 失败");
    Arc::new(api)
}

/// 端到端标杆集成测试：同时注册真实 `UrlDetectPlugin`、`PathDetectPlugin`、`CalculatorPlugin`、
/// `TranslatorPlugin` + `StandardSearchModel` + 示例应用/书签，验证 8 大标杆查询与确认执行行为。
#[tokio::test]
async fn builtin_flagship_plugins_first_candidate_end_to_end() {
    struct FlagshipCorpusDataSource;

    #[async_trait]
    impl Configurable for FlagshipCorpusDataSource {
        fn core(&self) -> &ComponentCore {
            unreachable!("测试语料源不参与 ConfigManager 注册")
        }

        fn setting_schema(&self) -> Vec<SettingDefinition> {
            Vec::new()
        }
    }

    #[async_trait]
    impl DataSource for FlagshipCorpusDataSource {
        async fn fetch_candidates(&self) -> CachedCandidateData {
            let mut data = CachedCandidateData::new();
            data.add_candidate(SearchCandidate {
                id: 0,
                name: "Visual Studio Code".to_string(),
                icon: IconRequest::Data(String::new()),
                target: ExecutionTarget::Path(
                    "C:\\Program Files\\Microsoft VS Code\\Code.exe".to_string(),
                ),
                keywords: vec![
                    "Visual Studio Code".to_string(),
                    "vscode".to_string(),
                    "code".to_string(),
                ],
                bias: 0.0,
                trigger_keywords: Vec::new(),
            });
            data.add_candidate(SearchCandidate {
                id: 0,
                name: "GitHub".to_string(),
                icon: IconRequest::Data(String::new()),
                target: ExecutionTarget::Url("https://github.com".to_string()),
                keywords: vec!["GitHub".to_string(), "github.com".to_string()],
                bias: 0.0,
                trigger_keywords: Vec::new(),
            });
            data.add_candidate(SearchCandidate {
                id: 0,
                name: "Google Chrome".to_string(),
                icon: IconRequest::Data(String::new()),
                target: ExecutionTarget::Path(
                    "C:\\Program Files\\Google\\Chrome\\chrome.exe".to_string(),
                ),
                keywords: vec!["Google Chrome".to_string(), "chrome".to_string()],
                bias: 0.0,
                trigger_keywords: Vec::new(),
            });
            data
        }
    }

    let mut candidate_pipeline = CandidatePipeline::new();
    candidate_pipeline.add_source(Arc::new(FlagshipCorpusDataSource));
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
        candidate_pipeline.add_keyword_optimizer(optimizer);
    }

    let dispatcher = SessionDispatcher::new(Arc::new(PluginRegistry::new()));
    dispatcher.set_host_api(test_host_api());
    dispatcher.set_candidate_pipeline(candidate_pipeline);
    dispatcher.set_search_pipeline(SearchPipeline::new(
        Arc::new(StandardSearchModel::new()),
        Vec::new(),
        10,
    ));
    dispatcher.refresh_candidates().await;

    let (handle, shell, clipboard) = mock_plugin_handle_recording();
    let init_ctx = PluginContext::new("flagship-init");
    let i18n_manager =
        I18nManager::load(std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("locales"));
    let inventory_ctx = InventoryContext::new(
        test_host_api(),
        Arc::new(SessionDispatcher::new(Arc::new(PluginRegistry::new()))),
        i18n_manager,
    );
    let flagship_ids = ["url-detect", "path-detect", "calculator", "translator"];
    let mut registered = 0usize;
    for entry in inventory::iter::<PluginEntry> {
        if flagship_ids.contains(&entry.component_id) {
            let spec = (entry.factory)(&inventory_ctx);
            spec.plugin
                .init(&init_ctx, Some(handle.clone()))
                .await
                .expect("flagship plugin init ok");
            dispatcher.register_builtin_plugin(
                spec.plugin,
                Arc::new(spec.metadata),
                true,
                spec.panel_policy,
            );
            registered += 1;
        }
    }
    assert_eq!(registered, 4, "4 个内置标杆插件都必须成功注册");

    // 1. 算式 "1+2*3" → calculator 置顶且 Direct 复制写入剪贴板 "7"
    let r_calc = dispatcher
        .route_query_ui(
            "fg-1",
            &Query {
                id: "fg-1".to_string(),
                raw_query: "1+2*3".to_string(),
                search_term: "1+2*3".to_string(),
                confirm: false,
                is_paste: false,
            },
        )
        .await
        .unwrap();
    assert_eq!(r_calc.plugin_id, None);
    match &r_calc.response {
        QueryResponse::List { results: items } => {
            assert_eq!(
                items[0]
                    .plugin_trigger
                    .as_ref()
                    .map(|t| (t.plugin_id.as_str(), t.rule_id.as_str())),
                Some(("calculator", "expr"))
            );
            assert_eq!(items[0].title, "= 7");
        }
        other => panic!("1+2*3 应返回 List，实际: {other:?}"),
    }
    let c_calc = dispatcher
        .route_confirm(
            "fg-1c",
            ConfirmRequest::PluginTrigger {
                plugin_id: "calculator".to_string(),
                rule_id: "expr".to_string(),
                action_id: "copy_result".to_string(),
                raw_query: "1+2*3".to_string(),
                generation: r_calc.generation,
            },
        )
        .await
        .expect("calculator Direct 复制应成功");
    assert_eq!(c_calc.outcome, ConfirmOutcome::Executed);
    assert_eq!(clipboard.writes.lock().as_slice(), &["7".to_string()]);

    // 2. 带 scheme 网址 "https://github.com" → url-detect 置顶且 Direct 打开 URL
    let r_url = dispatcher
        .route_query_ui(
            "fg-2",
            &Query {
                id: "fg-2".to_string(),
                raw_query: "https://github.com".to_string(),
                search_term: "https://github.com".to_string(),
                confirm: false,
                is_paste: false,
            },
        )
        .await
        .unwrap();
    assert_eq!(r_url.plugin_id, None);
    match &r_url.response {
        QueryResponse::List { results: items } => {
            assert_eq!(
                items[0]
                    .plugin_trigger
                    .as_ref()
                    .map(|t| (t.plugin_id.as_str(), t.rule_id.as_str())),
                Some(("url-detect", "url"))
            );
            assert_eq!(items[0].subtitle, "https://github.com");
        }
        other => panic!("https://github.com 应返回 List，实际: {other:?}"),
    }
    dispatcher
        .route_confirm(
            "fg-2c",
            ConfirmRequest::PluginTrigger {
                plugin_id: "url-detect".to_string(),
                rule_id: "url".to_string(),
                action_id: "execute".to_string(),
                raw_query: "https://github.com".to_string(),
                generation: r_url.generation,
            },
        )
        .await
        .expect("url-detect Direct 打开应成功");
    assert!(
        matches!(
            shell.opens.lock().last(),
            Some(OpenTarget::Url(u)) if u == "https://github.com"
        ),
        "应通过 shell_open 打开 https://github.com"
    );

    // 3. 本地路径 "C:\Program Files" → path-detect 置顶且支持 execute / open_folder
    let r_path = dispatcher
        .route_query_ui(
            "fg-3",
            &Query {
                id: "fg-3".to_string(),
                raw_query: "C:\\Program Files".to_string(),
                search_term: "C:\\Program Files".to_string(),
                confirm: false,
                is_paste: false,
            },
        )
        .await
        .unwrap();
    assert_eq!(r_path.plugin_id, None);
    match &r_path.response {
        QueryResponse::List { results: items } => {
            assert_eq!(
                items[0]
                    .plugin_trigger
                    .as_ref()
                    .map(|t| (t.plugin_id.as_str(), t.rule_id.as_str())),
                Some(("path-detect", "path"))
            );
            assert_eq!(items[0].subtitle, "C:\\Program Files");
            assert_eq!(items[0].actions.len(), 2);
            assert_eq!(items[0].actions[0].id, "execute");
            assert_eq!(items[0].actions[1].id, "open_folder");
        }
        other => panic!("C:\\Program Files 应返回 List，实际: {other:?}"),
    }
    dispatcher
        .route_confirm(
            "fg-3c",
            ConfirmRequest::PluginTrigger {
                plugin_id: "path-detect".to_string(),
                rule_id: "path".to_string(),
                action_id: "execute".to_string(),
                raw_query: "C:\\Program Files".to_string(),
                generation: r_path.generation,
            },
        )
        .await
        .expect("path-detect Direct 打开应成功");
    assert!(
        matches!(
            shell.opens.lock().last(),
            Some(OpenTarget::File(p)) if p == "C:\\Program Files"
        ),
        "应通过 shell_open 打开 C:\\Program Files"
    );

    // 4. 泛英文短语 "how to parse json" → 默认搜索 Miss，translator Over 置顶，确认后锁入会话
    let r_tr = dispatcher
        .route_query_ui(
            "fg-4",
            &Query {
                id: "fg-4".to_string(),
                raw_query: "how to parse json".to_string(),
                search_term: "how to parse json".to_string(),
                confirm: false,
                is_paste: false,
            },
        )
        .await
        .unwrap();
    assert_eq!(r_tr.plugin_id, None);
    match &r_tr.response {
        QueryResponse::List { results: items } => {
            assert_eq!(
                items[0]
                    .plugin_trigger
                    .as_ref()
                    .map(|t| (t.plugin_id.as_str(), t.rule_id.as_str())),
                Some(("translator", "translate"))
            );
        }
        other => panic!("how to parse json 应返回 List，实际: {other:?}"),
    }
    let c_tr = dispatcher
        .route_confirm(
            "fg-4c",
            ConfirmRequest::PluginTrigger {
                plugin_id: "translator".to_string(),
                rule_id: "translate".to_string(),
                action_id: "enter_session".to_string(),
                raw_query: "how to parse json".to_string(),
                generation: r_tr.generation,
            },
        )
        .await
        .expect("translator EnterSession 应成功");
    assert!(matches!(
        c_tr.outcome,
        ConfirmOutcome::EnteredPluginSession {
            ref plugin_id,
            dispatch_initial_query: true,
            ref initial_input,
            auto_confirm: true,
            ..
        } if plugin_id == "translator" && initial_input == "how to parse json"
    ));
    assert!(
        matches!(
            dispatcher.current_session().owner,
            SessionOwner::Plugin(PluginIdentity {
                ref plugin_id,
                view: PluginView::Panel,
                input_match: Some(InputMatch::Locked { .. }),
            }) if plugin_id == "translator" && dispatcher.is_plugin_enabled(plugin_id)
        ),
        "确认后应处于 translator 的行内胶囊锁入会话"
    );
    dispatcher.reset_session(true);

    // 5. 多词应用名 "visual studio code" → Strong 命中 Visual Studio Code 稳居首位，
    // translator (Fallback) 排在强匹配后第 2 位（不抢占首位也不再彻底隐藏）
    let r_vsc = dispatcher
        .route_query_ui(
            "fg-5",
            &Query {
                id: "fg-5".to_string(),
                raw_query: "visual studio code".to_string(),
                search_term: "visual studio code".to_string(),
                confirm: false,
                is_paste: false,
            },
        )
        .await
        .unwrap();
    assert_eq!(r_vsc.plugin_id, None);
    match &r_vsc.response {
        QueryResponse::List { results: items } => {
            assert!(items[0].plugin_trigger.is_none());
            assert_eq!(items[0].title, "Visual Studio Code");
            assert_eq!(
                items
                    .get(1)
                    .and_then(|item| item.plugin_trigger.as_ref())
                    .map(|t| (t.plugin_id.as_str(), t.rule_id.as_str())),
                Some(("translator", "translate")),
                "Strong 命中应用时应用稳居首位，translator 兜底应紧随强匹配后居第 2 位"
            );
        }
        other => panic!("visual studio code 应返回 List，实际: {other:?}"),
    }

    // 6. 显式短指令 "fy hello" → 保持直接进入翻译插件行内面板
    let r_fy = dispatcher
        .route_query_ui(
            "fg-6",
            &Query {
                id: "fg-6".to_string(),
                raw_query: "fy hello".to_string(),
                search_term: "fy hello".to_string(),
                confirm: false,
                is_paste: false,
            },
        )
        .await
        .unwrap();
    assert_eq!(r_fy.plugin_id.as_deref(), Some("translator"));
    assert!(matches!(
        r_fy.response,
        QueryResponse::CustomPanel { ref panel_type, .. } if panel_type == "translator"
    ));
    dispatcher.reset_session(true);

    // 7. 显式短指令 "= 1+1" → 保持直接进入计算器行内面板并产出结果 "2"
    let r_eq = dispatcher
        .route_query_ui(
            "fg-7",
            &Query {
                id: "fg-7".to_string(),
                raw_query: "= 1+1".to_string(),
                search_term: "= 1+1".to_string(),
                confirm: false,
                is_paste: false,
            },
        )
        .await
        .unwrap();
    assert_eq!(r_eq.plugin_id.as_deref(), Some("calculator"));
    match &r_eq.response {
        QueryResponse::CustomPanel {
            panel_type, data, ..
        } => {
            assert_eq!(panel_type, "calculator");
            assert_eq!(data["result"], "2");
        }
        other => panic!("= 1+1 应返回 calculator CustomPanel，实际: {other:?}"),
    }
    dispatcher.reset_session(true);

    // 8. 裸域名 "github.com" → GitHub 书签 Strong 居第 1 位，url-detect (Ambiguous) 居第 2 位，translator (Fallback) 居第 3 位
    let r_bare = dispatcher
        .route_query_ui(
            "fg-8",
            &Query {
                id: "fg-8".to_string(),
                raw_query: "github.com".to_string(),
                search_term: "github.com".to_string(),
                confirm: false,
                is_paste: false,
            },
        )
        .await
        .unwrap();
    assert_eq!(r_bare.plugin_id, None);
    match &r_bare.response {
        QueryResponse::List { results: items } => {
            assert!(items[0].plugin_trigger.is_none());
            assert_eq!(items[0].title, "GitHub");
            assert_eq!(
                items
                    .get(1)
                    .and_then(|item| item.plugin_trigger.as_ref())
                    .map(|t| (t.plugin_id.as_str(), t.rule_id.as_str())),
                Some(("url-detect", "url")),
                "github.com 裸域名经 tier_override 降为 Ambiguous 后应紧随 GitHub 书签居第 2 位"
            );
            assert_eq!(
                items
                    .get(2)
                    .and_then(|item| item.plugin_trigger.as_ref())
                    .map(|t| (t.plugin_id.as_str(), t.rule_id.as_str())),
                Some(("translator", "translate")),
                "github.com 下 translator 兜底应位于 url-detect 之后居第 3 位"
            );
        }
        other => panic!("github.com 应返回 List，实际: {other:?}"),
    }
}
