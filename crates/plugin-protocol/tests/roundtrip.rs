use hare_plugin_api::KeywordInputSource;
use hare_plugin_protocol::jsonrpc::{Message, Notification, Request, RequestId, Response};
use hare_plugin_protocol::messages::*;
use hare_plugin_protocol::{codes, JsonRpcError, PROTOCOL_VERSION};

#[test]
fn test_initialize_params_roundtrip() {
    let params = InitializeParams {
        host_version: "0.7.0".into(),
        protocol_version: PROTOCOL_VERSION.into(),
        data_dir: "/data/plugin".into(),
        log_dir: "/logs".into(),
        plugin_id: "com.example.test".into(),
        locale: "zh-CN".into(),
    };
    let json = serde_json::to_value(&params).unwrap();
    let round: InitializeParams = serde_json::from_value(json).unwrap();
    assert_eq!(round.host_version, "0.7.0");
    assert_eq!(round.plugin_id, "com.example.test");
}

#[test]
fn test_jsonrpc_request_envelope() {
    let req = Request::with_params(
        42u64,
        "plugin/initialize",
        &serde_json::json!({
            "pluginId": "com.example.test"
        }),
    )
    .unwrap();
    let json = serde_json::to_string(&req).unwrap();
    let msg: Message = serde_json::from_str(&json).unwrap();
    match msg {
        Message::Request(r) => {
            assert_eq!(r.id, RequestId::Number(42));
            assert_eq!(r.method, "plugin/initialize");
        }
        _ => panic!("expected Request"),
    }
}

#[test]
fn test_jsonrpc_response_envelope() {
    let resp = Response::with_result(42u64, &serde_json::json!({"result": "ok"})).unwrap();
    let json = serde_json::to_string(&resp).unwrap();
    let msg: Message = serde_json::from_str(&json).unwrap();
    match msg {
        Message::Response(r) => {
            assert_eq!(r.id, RequestId::Number(42));
            assert!(r.result.is_some());
            assert!(r.error.is_none());
        }
        _ => panic!("expected Response"),
    }
}

#[test]
fn test_jsonrpc_error_response() {
    let resp = Response::err(
        42,
        JsonRpcError::new(codes::METHOD_NOT_FOUND, "unknown method"),
    );
    let json = serde_json::to_string(&resp).unwrap();
    let msg: Message = serde_json::from_str(&json).unwrap();
    match msg {
        Message::Response(r) => {
            assert_eq!(r.id, RequestId::Number(42));
            assert!(r.error.is_some());
            assert_eq!(r.error.as_ref().unwrap().code, codes::METHOD_NOT_FOUND);
        }
        _ => panic!("expected Response"),
    }
}

#[test]
fn test_notification_envelope() {
    let notif = Notification::with_params(
        "host/log",
        &serde_json::json!({
            "level": "info",
            "message": "hello"
        }),
    )
    .unwrap();
    let json = serde_json::to_string(&notif).unwrap();
    let msg: Message = serde_json::from_str(&json).unwrap();
    match msg {
        Message::Notification(n) => {
            assert_eq!(n.method, "host/log");
        }
        _ => panic!("expected Notification"),
    }
}

#[test]
fn test_component_descriptor_roundtrip() {
    let comp = ComponentDescriptor {
        component_id: "com.example.test".into(),
        component_name: "Test".into(),
        component_description: "A test plugin".into(),
        component_type: hare_plugin_api::config::ComponentType::Plugin,
        kind: ComponentKind::Plugin,
        priority: 100,
    };
    let json = serde_json::to_value(&comp).unwrap();
    let round: ComponentDescriptor = serde_json::from_value(json).unwrap();
    assert_eq!(round.component_id, "com.example.test");
    assert_eq!(round.priority, 100);
}
/// 固定全部组件种类变体的序列化键名（跨 RPC 契约，发布后永不改名）。
#[test]
fn test_component_kind_stable_serde_keys() {
    for (kind, expected_type) in [
        (ComponentKind::DataSource, "data_source"),
        (ComponentKind::SearchEngine, "search_engine"),
        (ComponentKind::ScoreBooster, "score_booster"),
        (ComponentKind::KeywordOptimizer, "keyword_optimizer"),
        (ComponentKind::KeywordInjector, "keyword_injector"),
        (ComponentKind::Plugin, "plugin"),
        (
            ComponentKind::ActionExecutor {
                target_types: vec![],
            },
            "action_executor",
        ),
    ] {
        let json = serde_json::to_value(&kind).unwrap();
        assert_eq!(
            json["type"], expected_type,
            "kind 序列化键名漂移: {:?}",
            kind
        );
    }
}

/// KeywordOptimizer 信息跨 RPC 往返（input_source / priority 为声明字段）。
#[test]
fn test_keyword_optimizer_info_roundtrip() {
    let info = KeywordOptimizerInfo {
        input_source: KeywordInputSource::OptimizerOutput {
            producer_id: "pinyin-converter".to_string(),
        },
        priority: 60,
    };
    let json = serde_json::to_value(&info).unwrap();
    assert_eq!(
        json["inputSource"],
        serde_json::json!({"optimizerOutput": {"producerId": "pinyin-converter"}})
    );
    assert_eq!(json["priority"], 60);
    let round: KeywordOptimizerInfo = serde_json::from_value(json).unwrap();
    assert_eq!(
        round.input_source,
        KeywordInputSource::OptimizerOutput {
            producer_id: "pinyin-converter".to_string(),
        }
    );
    assert_eq!(round.priority, 60);
}

/// 新增 host/* 与 plugin/* 载荷的 JSON 键名固定（跨 RPC 契约，发布后永不改名）。
#[test]
fn test_new_host_payload_serde_keys() {
    use hare_plugin_api::host::{CacheLevel, PluginSdkConfig};
    use hare_plugin_api::services::focus_monitor::FocusEvent;
    use hare_plugin_api::services::hotkey::types::{Hotkey, HotkeyEvent, HotkeyEventFilter};
    use hare_plugin_api::services::installation_monitor::types::{
        InstallationEvent, InstallationEventKind,
    };
    use hare_plugin_api::services::IconRequest;

    let sdk_config = serde_json::to_value(SdkConfigUpdateParams {
        config: PluginSdkConfig {
            icon_cache_level: Some(CacheLevel::SkipMemory),
        },
    })
    .unwrap();
    assert_eq!(
        sdk_config,
        serde_json::json!({"config": {"iconCacheLevel": "skipMemory"}})
    );

    let icon = serde_json::to_value(IconRequestParams {
        request: IconRequest::Path("C:/x/a.exe".into()),
    })
    .unwrap();
    assert_eq!(
        icon,
        serde_json::json!({"request": {"type": "path", "value": "C:/x/a.exe"}})
    );
    assert!(serde_json::from_value::<IconRequestParams>(icon).is_ok());

    let cache_put = serde_json::to_value(CachePutParams {
        domain: "d".into(),
        key: "k".into(),
        bytes_b64: "AA==".into(),
    })
    .unwrap();
    assert_eq!(
        cache_put,
        serde_json::json!({"domain": "d", "key": "k", "bytesB64": "AA=="})
    );
    assert_eq!(
        serde_json::to_value(CacheCleanupParams {
            domain: "d".into(),
            max_entries: 32,
        })
        .unwrap(),
        serde_json::json!({"domain": "d", "maxEntries": 32})
    );

    assert_eq!(
        serde_json::to_value(TimerSetTimeoutParams { delay_ms: 500 }).unwrap(),
        serde_json::json!({"delayMs": 500})
    );
    assert_eq!(
        serde_json::to_value(TimerSetIntervalParams { interval_ms: 1500 }).unwrap(),
        serde_json::json!({"intervalMs": 1500})
    );
    assert_eq!(
        serde_json::to_value(TimerFiredParams { id: 7 }).unwrap(),
        serde_json::json!({"id": 7})
    );

    let subscribe = serde_json::to_value(HotkeySubscribeParams {
        id: "k1".into(),
        filter: HotkeyEventFilter::All,
    })
    .unwrap();
    assert_eq!(
        subscribe,
        serde_json::json!({"id": "k1", "filter": {"kind": "all"}})
    );
    assert!(serde_json::from_value::<HotkeySubscribeParams>(subscribe).is_ok());

    let hotkey_event = serde_json::to_value(HotkeyEventParams {
        id: "k1".into(),
        event: HotkeyEvent::GlobalHotkey(Hotkey::new("Space").with_ctrl()),
    })
    .unwrap();
    assert_eq!(
        hotkey_event,
        serde_json::json!({
            "id": "k1",
            "event": {
                "kind": "globalHotkey",
                "key": "Space",
                "ctrl": true,
                "alt": false,
                "shift": false,
                "meta": false,
            }
        })
    );
    let round: HotkeyEventParams = serde_json::from_value(hotkey_event).unwrap();
    assert_eq!(round.id, "k1");
    assert_eq!(
        round.event,
        HotkeyEvent::GlobalHotkey(Hotkey::new("Space").with_ctrl())
    );

    let installation_event = serde_json::to_value(InstallationEventParams {
        id: "sub-1".into(),
        event: InstallationEvent {
            changed_paths: vec!["C:/start/a.lnk".into()],
            kind: InstallationEventKind::Created,
        },
    })
    .unwrap();
    assert_eq!(
        installation_event,
        serde_json::json!({
            "id": "sub-1",
            "event": {"changedPaths": ["C:/start/a.lnk"], "kind": "created"}
        })
    );
    let round: InstallationEventParams = serde_json::from_value(installation_event).unwrap();
    assert_eq!(round.event.kind, InstallationEventKind::Created);

    assert_eq!(
        serde_json::to_value(FocusEventParams {
            id: "sub-2".into(),
            event: FocusEvent::Lost
        })
        .unwrap(),
        serde_json::json!({"id": "sub-2", "event": "lost"})
    );

    assert_eq!(
        serde_json::to_value(CancelRequestParams {
            id: RequestId::Number(9)
        })
        .unwrap(),
        serde_json::json!({"id": 9})
    );
    let cancel_str: CancelRequestParams =
        serde_json::from_value(serde_json::json!({"id": "req-abc"})).unwrap();
    assert_eq!(cancel_str.id, RequestId::String("req-abc".into()));
}

#[test]
fn protocol_3_manifest_permissions_and_component_only_defaults() {
    use hare_plugin_api::host::OpenTarget;
    use hare_plugin_api::services::parameter::types::ParameterSnapshot;
    use hare_plugin_api::services::path::KnownPath;
    use hare_plugin_api::PluginMode;
    use hare_plugin_protocol::manifest::{Manifest, PluginPermission};
    use hare_plugin_protocol::methods::{notify, plugin};

    assert_eq!(PROTOCOL_VERSION, "3.0");
    assert_eq!(codes::PERMISSION_DENIED, -32004);
    assert_eq!(codes::QUOTA_EXCEEDED, -32005);
    assert_eq!(codes::REQUEST_CANCELLED, -32006);
    assert_eq!(codes::CACHE_VERSION_MISMATCH, -32007);
    assert_eq!(plugin::SHUTDOWN, "plugin/shutdown");
    assert_eq!(plugin::ON_ENABLED_CHANGED, "plugin/on_enabled_changed");
    assert_eq!(plugin::SYNC_CANDIDATES, "plugin/sync_candidates");
    assert_eq!(
        plugin::KEYWORD_OPTIMIZE_BATCH,
        "plugin/keyword_optimize_batch"
    );
    assert_eq!(plugin::KEYWORD_INJECT_BATCH, "plugin/keyword_inject_batch");
    assert_eq!(notify::POLICY_CHANGED, "host/plugin.policy_changed");

    // 1. 解析含 [permissions] allow = ["model", "shell"] 的 manifest
    let perm_toml = r#"
[plugin]
id = "com.example.perm"
name = "Perm Plugin"
version = "1.0.0"
description = "perm test"
author = "tester"
mode = "inline"
triggerKeywords = ["pm"]
supportedOs = ["windows", "linux"]
priority = 80

[runtime]
command = "./bin/p.exe"

[components]
provides = ["plugin"]

[permissions]
allow = ["model", "shell"]
"#;
    let perm_manifest: Manifest = toml::from_str(perm_toml).expect("含 permissions 应解析成功");
    assert_eq!(
        perm_manifest.permissions.allow,
        vec![PluginPermission::Model, PluginPermission::Shell]
    );

    // 2. 解析 provides = ["data_source"] 且省略 mode/triggerKeywords/priority 的纯组件 manifest → 成功并填充默认值
    let comp_only_toml = r#"
[plugin]
id = "com.example.componly"
name = "Component Only"
version = "1.0.0"
description = "data source only"
author = "tester"
supportedOs = ["windows", "linux"]

[runtime]
command = "./bin/ds.exe"

[components]
provides = ["data_source"]
"#;
    let comp_manifest: Manifest = toml::from_str(comp_only_toml)
        .expect("纯组件清单省略 mode/triggerKeywords/priority 应解析成功");
    assert_eq!(comp_manifest.plugin.effective_mode(), PluginMode::Inline);
    assert!(comp_manifest.plugin.effective_trigger_keywords().is_empty());
    assert_eq!(comp_manifest.plugin.effective_priority(), 100);
    assert!(comp_manifest.permissions.allow.is_empty());

    // 3. 验证 ParameterResolveParams / ShellOpenParams(OpenTarget::Url) / PathResolveParams(KnownPath::UserDesktop) 往返
    let param_req = ParameterResolveParams {
        template: "https://example.com?q={query}".into(),
        user_args: vec!["rust".into()],
        snapshot: Some(ParameterSnapshot::empty()),
    };
    let param_val = serde_json::to_value(&param_req).unwrap();
    assert_eq!(param_val["template"], "https://example.com?q={query}");
    assert_eq!(param_val["userArgs"], serde_json::json!(["rust"]));
    assert!(param_val.get("snapshot").is_some());
    let param_round: ParameterResolveParams = serde_json::from_value(param_val).unwrap();
    assert_eq!(param_round.template, param_req.template);
    assert_eq!(param_round.user_args, param_req.user_args);
    assert!(param_round.snapshot.is_some());

    let shell_req = ShellOpenParams {
        target: OpenTarget::Url("https://hare.dev".into()),
    };
    let shell_val = serde_json::to_value(&shell_req).unwrap();
    let shell_round: ShellOpenParams = serde_json::from_value(shell_val).unwrap();
    assert_eq!(
        shell_round.target,
        OpenTarget::Url("https://hare.dev".into())
    );

    let path_req = PathResolveParams {
        kind: KnownPath::UserDesktop,
    };
    let path_val = serde_json::to_value(&path_req).unwrap();
    let path_round: PathResolveParams = serde_json::from_value(path_val).unwrap();
    assert_eq!(path_round.kind, KnownPath::UserDesktop);

    let upload_req = ResourceUploadParams {
        resource_id: "res-1".into(),
        file_path: "/tmp/a.bin".into(),
        max_size: Some(4096u64),
    };
    let upload_val = serde_json::to_value(&upload_req).unwrap();
    let upload_round: ResourceUploadParams = serde_json::from_value(upload_val).unwrap();
    assert_eq!(upload_round.max_size, Some(4096u64));

    let enabled_req = OnEnabledChangedParams {
        component_id: "comp.a".into(),
        enabled: false,
    };
    let enabled_val = serde_json::to_value(&enabled_req).unwrap();
    assert_eq!(
        enabled_val,
        serde_json::json!({"componentId": "comp.a", "enabled": false})
    );
    let enabled_round: OnEnabledChangedParams = serde_json::from_value(enabled_val).unwrap();
    assert!(!enabled_round.enabled);

    // 4. 验证全部 8 个 PluginPermission 变体的 snake_case 序列化与反序列化
    let all_perms = vec![
        (PluginPermission::Shell, "shell"),
        (PluginPermission::Elevation, "elevation"),
        (PluginPermission::Model, "model"),
        (PluginPermission::Clipboard, "clipboard"),
        (PluginPermission::Window, "window"),
        (PluginPermission::Apps, "apps"),
        (PluginPermission::Events, "events"),
        (PluginPermission::PathExternal, "path_external"),
    ];
    for (perm, expected_key) in all_perms {
        let val = serde_json::to_value(perm).unwrap();
        assert_eq!(val, serde_json::json!(expected_key));
        let back: PluginPermission = serde_json::from_value(val).unwrap();
        assert_eq!(back, perm);
    }

    // 5. 验证 OpenTarget 全变体与 KnownPath 关键变体的 3.0 线格式往返
    for target in [
        OpenTarget::File("C:\\demo.txt".into()),
        OpenTarget::Url("https://hare.dev".into()),
        OpenTarget::Folder("C:\\Temp".into()),
    ] {
        let p = ShellOpenParams {
            target: target.clone(),
        };
        let back: ShellOpenParams =
            serde_json::from_value(serde_json::to_value(&p).unwrap()).unwrap();
        assert_eq!(back.target, target);
    }
    for (kind, expected_wire) in [
        (KnownPath::CommonStartMenu, "commonStartMenu"),
        (KnownPath::UserStartMenu, "userStartMenu"),
        (KnownPath::UserDesktop, "userDesktop"),
        (KnownPath::CommonDesktop, "commonDesktop"),
        (KnownPath::UserAppDataRoaming, "userAppDataRoaming"),
        (KnownPath::UserAppDataLocal, "userAppDataLocal"),
        (KnownPath::UserDocuments, "userDocuments"),
        (KnownPath::UserDownloads, "userDownloads"),
        (KnownPath::UserHome, "userHome"),
        (KnownPath::AppDataDir, "appDataDir"),
        (KnownPath::AppLogDir, "appLogDir"),
        (KnownPath::AppIconCacheDir, "appIconCacheDir"),
        (KnownPath::AppConfigDir, "appConfigDir"),
        (KnownPath::AppCacheDir, "appCacheDir"),
    ] {
        let p = PathResolveParams { kind };
        let json = serde_json::to_value(&p).unwrap();
        assert_eq!(json["kind"], expected_wire);
        let back: PathResolveParams = serde_json::from_value(json).unwrap();
        assert_eq!(back.kind, kind);
    }

    // 6. 验证 3.0 候选缓存版本同步与热路径轻量请求载荷的 JSON 键名与往返
    let sync_req = SyncCandidatesParams {
        version: 12,
        chunk_index: 1,
        total_chunks: 3,
        entries: vec![hare_plugin_api::CandidateIndexEntry {
            id: 7,
            name: "Code".into(),
            target: hare_plugin_api::ExecutionTarget::Path("C:\\Code.exe".into()),
            keywords: vec!["code".into()],
            bias: 1.5,
        }],
    };
    let sync_val = serde_json::to_value(&sync_req).unwrap();
    assert_eq!(sync_val["version"], 12);
    assert_eq!(sync_val["chunkIndex"], 1);
    assert_eq!(sync_val["totalChunks"], 3);
    assert!(sync_val["entries"][0].get("icon").is_none());
    let sync_round: SyncCandidatesParams = serde_json::from_value(sync_val).unwrap();
    assert_eq!(sync_round.version, 12);
    assert_eq!(sync_round.entries[0].id, 7);

    let calc_req = CalculateScoresParams {
        component_id: "com.ext.engine".into(),
        cache_version: 12,
        query: "code".into(),
    };
    let calc_val = serde_json::to_value(&calc_req).unwrap();
    assert_eq!(
        calc_val,
        serde_json::json!({"componentId": "com.ext.engine", "cacheVersion": 12, "query": "code"})
    );
    let calc_round: CalculateScoresParams = serde_json::from_value(calc_val).unwrap();
    assert_eq!(calc_round.cache_version, 12);

    let boost_req = BoosterBoostParams {
        component_id: "com.ext.booster".into(),
        cache_version: 12,
        scored: Vec::new(),
        query: "code".into(),
    };
    let boost_val = serde_json::to_value(&boost_req).unwrap();
    assert_eq!(boost_val["cacheVersion"], 12);
    assert_eq!(boost_val["scored"], serde_json::json!([]));

    let record_req = BoosterRecordParams {
        component_id: "com.ext.booster".into(),
        cache_version: 12,
        candidate_id: 7,
        query: "code".into(),
    };
    let record_val = serde_json::to_value(&record_req).unwrap();
    assert_eq!(
        record_val,
        serde_json::json!({
            "componentId": "com.ext.booster",
            "cacheVersion": 12,
            "candidateId": 7,
            "query": "code"
        })
    );

    // 7. 验证 KeywordOptimizeBatchParams / KeywordInjectBatchParams 键名与往返
    let opt_batch = KeywordOptimizeBatchParams {
        component_id: "com.ext.opt".into(),
        keywords: vec!["alpha".into(), "beta".into()],
    };
    let opt_batch_val = serde_json::to_value(&opt_batch).unwrap();
    assert_eq!(
        opt_batch_val,
        serde_json::json!({
            "componentId": "com.ext.opt",
            "keywords": ["alpha", "beta"]
        })
    );
    let opt_batch_round: KeywordOptimizeBatchParams =
        serde_json::from_value(opt_batch_val).unwrap();
    assert_eq!(opt_batch_round.component_id, "com.ext.opt");
    assert_eq!(opt_batch_round.keywords, vec!["alpha", "beta"]);

    let inj_batch = KeywordInjectBatchParams {
        component_id: "com.ext.inj".into(),
        candidates: vec![hare_plugin_api::SearchCandidate {
            id: 1,
            name: "App".into(),
            icon: hare_plugin_api::services::IconRequest::Path(String::new()),
            target: hare_plugin_api::ExecutionTarget::Path("C:\\App.exe".into()),
            keywords: vec!["app".into()],
            bias: 0.0,
            trigger_keywords: Vec::new(),
        }],
    };
    let inj_batch_val = serde_json::to_value(&inj_batch).unwrap();
    assert_eq!(inj_batch_val["componentId"], "com.ext.inj");
    assert_eq!(inj_batch_val["candidates"][0]["name"], "App");
    let inj_batch_round: KeywordInjectBatchParams = serde_json::from_value(inj_batch_val).unwrap();
    assert_eq!(inj_batch_round.component_id, "com.ext.inj");
    assert_eq!(inj_batch_round.candidates.len(), 1);
    assert_eq!(inj_batch_round.candidates[0].name, "App");
}

/// ExecutionContext 显式 camelCase 线键与缺失字段默认值前向兼容测试。
#[test]
fn execution_context_roundtrips_camel_case_and_defaults_missing_fields() {
    use hare_plugin_api::services::parameter::types::ParameterSnapshot;
    use hare_plugin_api::{ExecutionContext, ExecutionTarget};

    let mut snapshot = ParameterSnapshot::empty();
    snapshot.insert("clipboard".into(), "hello".into());
    let params = ExecutorExecuteParams {
        component_id: "com.example.exec".into(),
        execution_ctx: ExecutionContext {
            target: ExecutionTarget::Path("/tmp/a".into()),
            display_name: "Alpha".into(),
            user_args: vec!["--flag".into()],
            parameter_snapshot: snapshot.clone(),
            locale: "zh-Hans".into(),
        },
        action_id: "open".into(),
    };
    let json = serde_json::to_value(&params).unwrap();
    let ctx_obj = json["executionCtx"].as_object().unwrap();
    assert!(ctx_obj.contains_key("target"));
    assert!(ctx_obj.contains_key("displayName"));
    assert!(ctx_obj.contains_key("userArgs"));
    assert!(ctx_obj.contains_key("parameterSnapshot"));
    assert!(ctx_obj.contains_key("locale"));
    assert!(!ctx_obj.contains_key("display_name"));
    assert!(!ctx_obj.contains_key("user_args"));
    assert!(!ctx_obj.contains_key("parameter_snapshot"));

    let round: ExecutorExecuteParams = serde_json::from_value(json).unwrap();
    assert_eq!(
        round.execution_ctx.target,
        ExecutionTarget::Path("/tmp/a".into())
    );
    assert_eq!(round.execution_ctx.display_name, "Alpha");
    assert_eq!(round.execution_ctx.user_args, vec!["--flag"]);
    assert_eq!(round.execution_ctx.parameter_snapshot, snapshot);
    assert_eq!(round.execution_ctx.locale, "zh-Hans");

    let minimal: ExecutionContext =
        serde_json::from_value(serde_json::json!({"target": {"path": "/tmp/a"}})).unwrap();
    assert_eq!(minimal.target, ExecutionTarget::Path("/tmp/a".into()));
    assert_eq!(minimal.display_name, "");
    assert!(minimal.user_args.is_empty());
    assert_eq!(minimal.parameter_snapshot, ParameterSnapshot::empty());
    assert_eq!(minimal.locale, "");

    let empty: ExecutionContext = serde_json::from_value(serde_json::json!({})).unwrap();
    assert_eq!(empty.target, ExecutionTarget::Path(String::new()));
    assert_eq!(empty.display_name, "");
    assert!(empty.user_args.is_empty());
    assert_eq!(empty.parameter_snapshot, ParameterSnapshot::empty());
    assert_eq!(empty.locale, "");
}

/// PluginContext 与 Query 保留既有 snake_case 线键并在缺省字段时回落默认值。
#[test]
fn plugin_context_and_query_preserve_wire_keys_and_default_missing_fields() {
    use hare_plugin_api::{PluginContext, Query, QueryChannel};

    let mut ctx = PluginContext::new("trace-9");
    ctx.with_query("q-1".into());
    ctx.with_plugin_id("com.example.p".into());
    ctx.query_channel = QueryChannel::Cli;
    ctx.locale = "en".into();

    let ctx_json = serde_json::to_value(&ctx).unwrap();
    let ctx_obj = ctx_json.as_object().unwrap();
    assert_eq!(ctx_obj.get("trace_id"), Some(&serde_json::json!("trace-9")));
    assert_eq!(ctx_obj.get("query_id"), Some(&serde_json::json!("q-1")));
    assert_eq!(
        ctx_obj.get("plugin_id"),
        Some(&serde_json::json!("com.example.p"))
    );
    assert_eq!(
        ctx_obj.get("query_channel"),
        Some(&serde_json::json!("cli"))
    );
    assert_eq!(ctx_obj.get("locale"), Some(&serde_json::json!("en")));

    let empty_ctx: PluginContext = serde_json::from_value(serde_json::json!({})).unwrap();
    assert_eq!(empty_ctx.trace_id, "");
    assert_eq!(empty_ctx.query_id, None);
    assert_eq!(empty_ctx.plugin_id, None);
    assert_eq!(empty_ctx.query_channel, QueryChannel::Ui);
    assert_eq!(empty_ctx.locale, "");

    let query = Query {
        id: "id-1".into(),
        raw_query: "hi there".into(),
        search_term: "there".into(),
        confirm: true,
        is_paste: false,
    };
    let q_json = serde_json::to_value(&query).unwrap();
    let q_obj = q_json.as_object().unwrap();
    assert_eq!(q_obj.get("id"), Some(&serde_json::json!("id-1")));
    assert_eq!(q_obj.get("raw_query"), Some(&serde_json::json!("hi there")));
    assert_eq!(q_obj.get("search_term"), Some(&serde_json::json!("there")));
    assert_eq!(q_obj.get("confirm"), Some(&serde_json::json!(true)));
    assert_eq!(q_obj.get("isPaste"), Some(&serde_json::json!(false)));

    let empty_query: Query = serde_json::from_value(serde_json::json!({})).unwrap();
    assert_eq!(empty_query.id, "");
    assert_eq!(empty_query.raw_query, "");
    assert_eq!(empty_query.search_term, "");
    assert!(!empty_query.confirm);
    assert!(!empty_query.is_paste);
}

#[test]
fn model_stream_protocol_payloads_roundtrip() {
    use hare_plugin_api::services::model::{
        ModelChatMessage, ModelChatRequest, ModelChatRole, ModelStreamChunk, ModelThinkingBlock,
    };
    use hare_plugin_protocol::methods::{event, host};
    use hare_plugin_protocol::{
        ModelInfoParams, ModelStreamCancelParams, ModelStreamChatParams, ModelStreamChunkEvent,
    };

    assert_eq!(host::MODEL_INFO, "host/model.info");
    assert_eq!(host::MODEL_STREAM_CHAT, "host/model.stream_chat");
    assert_eq!(host::MODEL_STREAM_CANCEL, "host/model.stream_cancel");
    assert_eq!(event::MODEL_STREAM_CHUNK, "plugin/model.stream_chunk");

    let info_val = serde_json::to_value(ModelInfoParams {
        model_id: "anthropic/claude-sonnet-5-5".into(),
    })
    .unwrap();
    assert_eq!(
        info_val,
        serde_json::json!({ "modelId": "anthropic/claude-sonnet-5-5" })
    );

    let params = ModelStreamChatParams {
        stream_id: "s-1".into(),
        request: ModelChatRequest {
            model_id: "anthropic/claude-sonnet-5-5".into(),
            messages: vec![ModelChatMessage::text(ModelChatRole::User, "hi")],
            temperature: None,
            max_tokens: None,
            reasoning_effort: Some("medium".into()),
            tools: Vec::new(),
            session_id: Some("conv-1".into()),
        },
    };
    let raw = serde_json::to_value(&params).unwrap();
    assert_eq!(raw["streamId"], "s-1");
    assert_eq!(raw["modelId"], "anthropic/claude-sonnet-5-5");
    assert_eq!(raw["sessionId"], "conv-1");
    let decoded_params: ModelStreamChatParams = serde_json::from_value(raw).unwrap();
    assert_eq!(decoded_params.stream_id, "s-1");
    assert_eq!(
        decoded_params.request.model_id,
        "anthropic/claude-sonnet-5-5"
    );
    assert_eq!(decoded_params.request.session_id.as_deref(), Some("conv-1"));

    let cancel_val = serde_json::to_value(ModelStreamCancelParams {
        stream_id: "s-1".into(),
    })
    .unwrap();
    assert_eq!(cancel_val, serde_json::json!({ "streamId": "s-1" }));

    let ev = ModelStreamChunkEvent {
        stream_id: "s-1".into(),
        chunk: ModelStreamChunk::ThinkingBlocks(vec![ModelThinkingBlock::Thinking {
            thinking: "plan".into(),
            signature: "sig".into(),
        }]),
    };
    let ev_raw = serde_json::to_value(&ev).unwrap();
    assert_eq!(ev_raw["streamId"], "s-1");
    assert_eq!(ev_raw["chunk"]["type"], "thinkingBlocks");
    let decoded_ev: ModelStreamChunkEvent = serde_json::from_value(ev_raw).unwrap();
    assert_eq!(decoded_ev.stream_id, "s-1");
    assert_eq!(PROTOCOL_VERSION, "3.0");
}
