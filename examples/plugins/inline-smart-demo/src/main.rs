use std::sync::Arc;

use async_trait::async_trait;
use hare_plugin_api::config::{ComponentCore, ComponentType, Configurable, SettingDefinition};
use hare_plugin_api::host::OpenTarget;
use hare_plugin_api::services::IconRequest;
use hare_plugin_api::{
    CandidateMatchOutcome, CandidateMatchPreview, CandidateMatchRequest, ListItem, MatchTier,
    Plugin, PluginContext, PluginError, PluginHandle, Query, QueryResponse, ResultAction,
    TriggerAction, TriggerActionBehavior,
};
use hare_plugin_sdk_rust::{HostError, PluginApp, host};
use serde_json::Value;

const PLUGIN_ID: &str = "com.example.inline-smart-demo";
const DOCS_URL: &str = "https://github.com/1gcat/Hare";

struct InlineSmartDemoPlugin {
    core: ComponentCore,
}

impl InlineSmartDemoPlugin {
    fn new() -> Self {
        Self {
            core: ComponentCore::new(
                PLUGIN_ID.to_string(),
                "Inline Smart Demo".to_string(),
                "Demonstrates matchRules(preview), [permissions], and HostError handling"
                    .to_string(),
                ComponentType::Plugin,
                110,
            ),
        }
    }
}

/// 将 `#RRGGBB` 十六进制颜色字符串解析为 `(r, g, b)`。
fn parse_hex_color(raw: &str) -> Option<(u8, u8, u8)> {
    let hex = raw.trim().strip_prefix('#')?;
    if hex.len() != 6 || !hex.is_ascii() {
        return None;
    }
    let r = u8::from_str_radix(&hex[0..2], 16).ok()?;
    let g = u8::from_str_radix(&hex[2..4], 16).ok()?;
    let b = u8::from_str_radix(&hex[4..6], 16).ok()?;
    Some((r, g, b))
}

/// 将宿主调用错误统一转换为用户可读的插件执行错误，演示 `HostError` 分类匹配。
fn map_host_error(op: &str, err: HostError) -> PluginError {
    match err {
        HostError::PermissionDenied(detail) => {
            PluginError::ActionFailed(format!("{op} requires missing permission: {detail}"))
        }
        HostError::QuotaExceeded(detail) => {
            PluginError::ActionFailed(format!("{op} exceeded host quota: {detail}"))
        }
        HostError::MethodNotFound(method) => {
            PluginError::ActionFailed(format!("{op} unsupported by host: {method}"))
        }
        HostError::Timeout => PluginError::ActionFailed(format!("{op} timed out")),
        other => PluginError::ActionFailed(format!("{op} failed: {other}")),
    }
}

#[async_trait]
impl Configurable for InlineSmartDemoPlugin {
    fn core(&self) -> &ComponentCore {
        &self.core
    }

    fn setting_schema(&self) -> Vec<SettingDefinition> {
        Vec::new()
    }
}

#[async_trait]
impl Plugin for InlineSmartDemoPlugin {
    async fn init(
        &self,
        _ctx: &PluginContext,
        _handle: Option<Arc<PluginHandle>>,
    ) -> Result<(), PluginError> {
        Ok(())
    }

    async fn match_candidate(
        &self,
        ctx: &PluginContext,
        req: &CandidateMatchRequest,
    ) -> CandidateMatchOutcome {
        match req.rule_id.as_str() {
            "hex-color" => {
                let Some((r, g, b)) = parse_hex_color(&req.raw_query) else {
                    return CandidateMatchOutcome::Rejected;
                };
                let rgb = format!("rgb({r}, {g}, {b})");
                CandidateMatchOutcome::Matched(CandidateMatchPreview {
                    title: rgb.clone(),
                    subtitle: format!("{} -> {rgb}", req.raw_query.trim()),
                    icon: None,
                    tier_override: None,
                    actions: vec![
                        TriggerAction {
                            id: format!("copy-rgb:{rgb}"),
                            label: ctx.t_key("action.copyRgb"),
                            icon: None,
                            is_default: true,
                            shortcut_key: String::new(),
                            behavior: TriggerActionBehavior::Direct { hide_window: true },
                        },
                        TriggerAction {
                            id: "inspect-color".to_string(),
                            label: ctx.t_key("action.inspectColor"),
                            icon: None,
                            is_default: false,
                            shortcut_key: "Ctrl+Enter".to_string(),
                            behavior: TriggerActionBehavior::EnterSession {
                                initial_query: Some(req.raw_query.trim().to_string()),
                                auto_confirm: true,
                            },
                        },
                    ],
                })
            }
            "doc-lookup" => {
                let trimmed = req.raw_query.trim();
                let url = if trimmed.eq_ignore_ascii_case("rustdocs") {
                    "https://docs.rs/"
                } else {
                    DOCS_URL
                };
                CandidateMatchOutcome::Matched(CandidateMatchPreview {
                    title: format!("Open {url}"),
                    subtitle: ctx.t_key("rule.docLookupDesc"),
                    icon: None,
                    // 关键词规则仅允许保持或降级层级，禁止越权提级。
                    tier_override: Some(MatchTier::Ambiguous),
                    actions: vec![TriggerAction {
                        id: format!("open-url:{url}"),
                        label: ctx.t_key("action.openDocs"),
                        icon: None,
                        is_default: true,
                        shortcut_key: String::new(),
                        behavior: TriggerActionBehavior::Direct { hide_window: true },
                    }],
                })
            }
            _ => CandidateMatchOutcome::Rejected,
        }
    }

    async fn query(
        &self,
        ctx: &PluginContext,
        query: &Query,
    ) -> Result<QueryResponse, PluginError> {
        let term = query.search_term.trim();
        let mut results = Vec::new();

        if let Some((r, g, b)) = parse_hex_color(term) {
            let rgb = format!("rgb({r}, {g}, {b})");
            results.push(ListItem {
                id: 1,
                title: rgb.clone(),
                subtitle: format!("Hex {} | R={r} G={g} B={b}", term.to_ascii_uppercase()),
                icon: IconRequest::Data(String::new()),
                score: 100.0,
                actions: vec![ResultAction {
                    id: format!("copy-rgb:{rgb}"),
                    label: ctx.t_key("action.copyRgb"),
                    icon: IconRequest::Data(String::new()),
                    is_default: true,
                    shortcut_key: String::new(),
                    enters_session: false,
                    keep_window_open: false,
                }],
                target_type: "Plugin".to_string(),
                user_arg_count: 0,
                has_system_params: false,
                trigger_keywords: Vec::new(),
                source_badge: None,
                plugin_trigger: None,
                title_highlights: Vec::new(),
                subtitle_highlights: Vec::new(),
            });
        } else {
            let display = if term.is_empty() {
                "Hello Hare 3.0!".to_string()
            } else {
                term.to_ascii_uppercase()
            };
            results.push(ListItem {
                id: 1,
                title: display.clone(),
                subtitle: format!("Uppercase copy helper ({PLUGIN_ID})"),
                icon: IconRequest::Data(String::new()),
                score: 95.0,
                actions: vec![
                    ResultAction {
                        id: format!("copy-text:{display}"),
                        label: ctx.t_key("action.copyText"),
                        icon: IconRequest::Data(String::new()),
                        is_default: true,
                        shortcut_key: String::new(),
                        enters_session: false,
                        keep_window_open: false,
                    },
                    ResultAction {
                        id: format!("open-url:{DOCS_URL}"),
                        label: ctx.t_key("action.openDocs"),
                        icon: IconRequest::Data(String::new()),
                        is_default: false,
                        shortcut_key: "Ctrl+Enter".to_string(),
                        enters_session: false,
                        keep_window_open: false,
                    },
                ],
                target_type: "Plugin".to_string(),
                user_arg_count: 0,
                has_system_params: false,
                trigger_keywords: Vec::new(),
                source_badge: None,
                plugin_trigger: None,
                title_highlights: Vec::new(),
                subtitle_highlights: Vec::new(),
            });
        }

        Ok(QueryResponse::List { results })
    }

    async fn execute_action(
        &self,
        _ctx: &PluginContext,
        action_id: &str,
        payload: Value,
    ) -> Result<(), PluginError> {
        if let Some(text) = action_id
            .strip_prefix("copy-rgb:")
            .or_else(|| action_id.strip_prefix("copy-text:"))
        {
            let value = payload.as_str().filter(|s| !s.is_empty()).unwrap_or(text);
            host()
                .set_clipboard_text(value)
                .await
                .map_err(|err| map_host_error("clipboard.set_text", err))?;
            return Ok(());
        }

        if let Some(url) = action_id.strip_prefix("open-url:") {
            host()
                .shell_open(OpenTarget::Url(url.to_string()))
                .await
                .map_err(|err| map_host_error("shell.open", err))?;
            return Ok(());
        }

        Err(PluginError::ActionFailed(format!(
            "unknown action: {action_id}"
        )))
    }
}

fn main() {
    hare_plugin_sdk_rust::init();
    PluginApp::builder()
        .with_plugin(InlineSmartDemoPlugin::new())
        .run();
}

#[cfg(test)]
mod tests {
    use super::*;
    use hare_plugin_sdk_rust::{MockHostProxy, with_host};

    #[tokio::test]
    async fn match_candidate_handles_hex_color_and_rejects_invalid() {
        let plugin = InlineSmartDemoPlugin::new();
        let mut ctx = PluginContext::new("trace-color");
        ctx.with_plugin_id(PLUGIN_ID.to_string());

        let valid_req = CandidateMatchRequest {
            rule_id: "hex-color".to_string(),
            raw_query: "#1a2b3c".to_string(),
            is_paste: false,
        };
        match plugin.match_candidate(&ctx, &valid_req).await {
            CandidateMatchOutcome::Matched(preview) => {
                assert_eq!(preview.title, "rgb(26, 43, 60)");
                assert_eq!(preview.actions.len(), 2);
                assert_eq!(preview.actions[0].id, "copy-rgb:rgb(26, 43, 60)");
                assert!(preview.actions[0].is_default);
            }
            other => panic!("expected Matched preview, got {other:?}"),
        }

        let bad_req = CandidateMatchRequest {
            rule_id: "hex-color".to_string(),
            raw_query: "not-a-color".to_string(),
            is_paste: false,
        };
        assert_eq!(
            plugin.match_candidate(&ctx, &bad_req).await,
            CandidateMatchOutcome::Rejected
        );
    }

    #[tokio::test]
    async fn execute_action_writes_clipboard_and_opens_url_via_mock_host() {
        let mock = MockHostProxy::new();
        let plugin = InlineSmartDemoPlugin::new();
        let mut ctx = PluginContext::new("trace-action");
        ctx.with_plugin_id(PLUGIN_ID.to_string());

        with_host(mock.host_proxy(), async {
            plugin
                .execute_action(&ctx, "copy-rgb:rgb(10, 20, 30)", Value::Null)
                .await
                .expect("copy should succeed");
            plugin
                .execute_action(&ctx, "open-url:https://docs.rs/", Value::Null)
                .await
                .expect("open-url should succeed");
        })
        .await;

        assert_eq!(mock.calls_for("host/clipboard.set_text").len(), 1);
        assert_eq!(mock.calls_for("host/shell.open").len(), 1);
    }

    #[tokio::test]
    async fn execute_action_matches_permission_denied_and_quota_exceeded() {
        let mock = MockHostProxy::new();
        mock.stub_host_error(
            "host/clipboard.set_text",
            HostError::PermissionDenied("clipboard permission missing".to_string()),
        );
        mock.stub_host_error(
            "host/shell.open",
            HostError::QuotaExceeded("shell quota exceeded".to_string()),
        );

        let plugin = InlineSmartDemoPlugin::new();
        let ctx = PluginContext::new("trace-errors");

        with_host(mock.host_proxy(), async {
            let clip_err = plugin
                .execute_action(&ctx, "copy-text:abc", Value::Null)
                .await
                .expect_err("permission denied must surface as PluginError");
            assert!(
                clip_err.to_string().contains("missing permission"),
                "unexpected error: {clip_err}"
            );

            let shell_err = plugin
                .execute_action(&ctx, "open-url:https://docs.rs/", Value::Null)
                .await
                .expect_err("quota exceeded must surface as PluginError");
            assert!(
                shell_err.to_string().contains("exceeded host quota"),
                "unexpected error: {shell_err}"
            );
        })
        .await;
    }
}
