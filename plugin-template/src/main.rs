use std::sync::Arc;

use async_trait::async_trait;
use hare_plugin_api::config::{
    ComponentCore, ComponentType, ConfigError, Configurable, FieldUiMetadata, SchemaNode,
    SettingDefinition, WidgetHint,
};
use hare_plugin_api::services::IconRequest;
use hare_plugin_api::{
    ListItem, Plugin, PluginContext, PluginError, PluginHandle, Query, QueryResponse, ResultAction,
};
use hare_plugin_sdk_rust::{HostError, PluginApp, host};
use parking_lot::RwLock;
use serde_json::{Value, json};

const PLUGIN_ID: &str = "com.example.my-plugin";

struct TemplatePlugin {
    core: ComponentCore,
    prefix: RwLock<String>,
}

impl TemplatePlugin {
    fn new() -> Self {
        Self {
            core: ComponentCore::new(
                PLUGIN_ID.to_string(),
                "My Hare Plugin".to_string(),
                "Minimal Hare 3.0 inline plugin template".to_string(),
                ComponentType::Plugin,
                100,
            ),
            prefix: RwLock::new("Echo".to_string()),
        }
    }
}

#[async_trait]
impl Configurable for TemplatePlugin {
    fn core(&self) -> &ComponentCore {
        &self.core
    }

    fn setting_schema(&self) -> Vec<SettingDefinition> {
        let mut schema = SchemaNode::string();
        schema.default = Some(Value::String("Echo".to_string()));
        vec![SettingDefinition {
            key: "prefix".to_string(),
            schema,
            ui: FieldUiMetadata {
                pointer: "/prefix".to_string(),
                label: format!("plugin.{PLUGIN_ID}.settings.prefix.label"),
                description: format!("plugin.{PLUGIN_ID}.settings.prefix.description"),
                note: None,
                group: None,
                order: 1,
                visible: true,
                read_only: false,
                sensitive: false,
                visible_when: None,
                widget: Some(WidgetHint::Text),
                action: None,
                detail_action: None,
                drop: None,
            },
        }]
    }

    fn get_settings(&self) -> Value {
        json!({ "prefix": self.prefix.read().clone() })
    }

    async fn apply_settings(&self, settings: Value) -> Result<(), ConfigError> {
        if let Some(prefix) = settings.get("prefix").and_then(|v| v.as_str()) {
            *self.prefix.write() = prefix.trim().to_string();
        }
        Ok(())
    }

    async fn shutdown(&self) {
        let _ = host().log("info", "template plugin shutting down").await;
    }
}

#[async_trait]
impl Plugin for TemplatePlugin {
    async fn init(
        &self,
        _ctx: &PluginContext,
        _handle: Option<Arc<PluginHandle>>,
    ) -> Result<(), PluginError> {
        if let Err(err) = host().log("info", "template plugin initialized").await {
            return Err(PluginError::InitFailed(err.to_string()));
        }
        Ok(())
    }

    async fn query(
        &self,
        ctx: &PluginContext,
        query: &Query,
    ) -> Result<QueryResponse, PluginError> {
        let locale = host()
            .get_locale()
            .await
            .unwrap_or_else(|_| ctx.locale.clone());
        let term = query.search_term.trim();
        let title = if term.is_empty() {
            ctx.t_key("greeting")
        } else {
            let prefix = self.prefix.read().clone();
            format!("{prefix}: {term}")
        };
        let item = ListItem {
            id: 1,
            title,
            subtitle: format!("{PLUGIN_ID} ({locale})"),
            icon: IconRequest::Data(String::new()),
            score: 100.0,
            actions: vec![ResultAction {
                id: "notify".to_string(),
                label: ctx.t_key("action.ping"),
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
        };
        Ok(QueryResponse::List {
            results: vec![item],
        })
    }

    async fn execute_action(
        &self,
        _ctx: &PluginContext,
        action_id: &str,
        payload: Value,
    ) -> Result<(), PluginError> {
        if action_id == "notify" {
            let msg = payload
                .as_str()
                .filter(|s| !s.is_empty())
                .unwrap_or("Hello from Hare 3.0 plugin!");
            match host().notify("My Hare Plugin", msg).await {
                Ok(()) => Ok(()),
                Err(HostError::QuotaExceeded(detail)) => {
                    Err(PluginError::ActionFailed(format!("rate limited: {detail}")))
                }
                Err(err) => Err(PluginError::ActionFailed(err.to_string())),
            }
        } else {
            Err(PluginError::ActionFailed(format!(
                "unknown action: {action_id}"
            )))
        }
    }
}

fn main() {
    hare_plugin_sdk_rust::init();
    PluginApp::builder()
        .with_plugin(TemplatePlugin::new())
        .on_shutdown(|| async {
            let _ = host().log("info", "process cleanup complete").await;
        })
        .run();
}

#[cfg(test)]
mod tests {
    use super::*;
    use hare_plugin_sdk_rust::{MockHostProxy, with_host};

    #[tokio::test]
    async fn query_uses_mock_host_and_settings_prefix() {
        let mock = MockHostProxy::new();
        mock.set_locale("zh-Hans");
        let plugin = TemplatePlugin::new();

        with_host(mock.host_proxy(), async {
            plugin
                .apply_settings(json!({ "prefix": "Demo" }))
                .await
                .unwrap();

            let mut ctx = PluginContext::new("trace-template-1");
            ctx.with_plugin_id(PLUGIN_ID.to_string());
            plugin.init(&ctx, None).await.unwrap();

            let resp = plugin
                .query(
                    &ctx,
                    &Query {
                        id: "q1".to_string(),
                        raw_query: "demo hello".to_string(),
                        search_term: "hello".to_string(),
                        confirm: false,
                        is_paste: false,
                    },
                )
                .await
                .unwrap();

            match resp {
                QueryResponse::List { results } => {
                    assert_eq!(results.len(), 1);
                    assert_eq!(results[0].title, "Demo: hello");
                    assert!(results[0].subtitle.contains("zh-Hans"));
                }
                other => panic!("expected QueryResponse::List, got {other:?}"),
            }
        })
        .await;
    }

    #[tokio::test]
    async fn execute_action_handles_host_error_variants() {
        let mock = MockHostProxy::new();
        mock.stub_host_error(
            "host/notify",
            HostError::QuotaExceeded("too many notifications".to_string()),
        );
        let plugin = TemplatePlugin::new();

        with_host(mock.host_proxy(), async {
            let ctx = PluginContext::new("trace-template-2");
            let err = plugin
                .execute_action(&ctx, "notify", Value::String("hi".to_string()))
                .await
                .expect_err("quota error should map to PluginError");
            assert!(err.to_string().contains("rate limited"));
        })
        .await;
    }
}
