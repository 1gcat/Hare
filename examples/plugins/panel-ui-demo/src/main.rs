use std::sync::Arc;

use async_trait::async_trait;
use hare_plugin_api::config::{
    ComponentCore, ComponentType, ConfigActionDef, ConfigError, Configurable, FieldUiMetadata,
    SchemaKind, SchemaNode, SettingDefinition, WidgetHint,
};
use hare_plugin_api::services::IconRequest;
use hare_plugin_api::{
    PanelInteraction, PanelKeyAction, PanelKeyBinding, PanelQueryTrigger, Plugin, PluginContext,
    PluginError, PluginHandle, Query, QueryResponse, ResultAction,
};
use hare_plugin_sdk_rust::{host, PluginApp};
use parking_lot::RwLock;
use serde_json::{json, Value};

const PLUGIN_ID: &str = "com.example.panel-ui-demo";
const CACHE_DOMAIN: &str = "notes";
const CACHE_KEY: &str = "items";
const DEFAULT_NOTES: &[&str] = &["Welcome to Hare 3.0 Panel UI", "Press Esc to exit"];

#[derive(Clone)]
struct DemoSettings {
    max_items: usize,
    compact_mode: bool,
}

impl Default for DemoSettings {
    fn default() -> Self {
        Self {
            max_items: 8,
            compact_mode: false,
        }
    }
}

struct PanelUiDemoPlugin {
    core: ComponentCore,
    settings: RwLock<DemoSettings>,
}

impl PanelUiDemoPlugin {
    fn new() -> Self {
        Self {
            core: ComponentCore::new(
                PLUGIN_ID.to_string(),
                "Panel UI Demo".to_string(),
                "Demonstrates Panel mode, window-local hotkey, and gpui-shell UI".to_string(),
                ComponentType::Plugin,
                120,
            ),
            settings: RwLock::new(DemoSettings::default()),
        }
    }

    async fn load_notes(&self) -> Vec<String> {
        if let Ok(Some(bytes)) = host().cache_get(CACHE_DOMAIN, CACHE_KEY).await {
            if let Ok(list) = serde_json::from_slice::<Vec<String>>(&bytes) {
                return list;
            }
        }
        DEFAULT_NOTES.iter().map(|s| (*s).to_string()).collect()
    }

    async fn save_notes(&self, notes: &[String]) -> Result<(), PluginError> {
        let bytes = serde_json::to_vec(notes)
            .map_err(|err| PluginError::ActionFailed(format!("serialize notes failed: {err}")))?;
        host()
            .cache_put(CACHE_DOMAIN, CACHE_KEY, &bytes)
            .await
            .map_err(|err| PluginError::ActionFailed(format!("cache_put failed: {err}")))
    }
}

#[async_trait]
impl Configurable for PanelUiDemoPlugin {
    fn core(&self) -> &ComponentCore {
        &self.core
    }

    fn setting_schema(&self) -> Vec<SettingDefinition> {
        let max_schema = SchemaNode {
            kind: SchemaKind::Integer {
                minimum: Some(1),
                maximum: Some(50),
                multiple_of: None,
            },
            default: Some(json!(8)),
            nullable: false,
        };

        let mut compact_schema = SchemaNode::boolean();
        compact_schema.default = Some(json!(false));

        vec![
            SettingDefinition {
                key: "maxItems".to_string(),
                schema: max_schema,
                ui: FieldUiMetadata {
                    pointer: "/maxItems".to_string(),
                    label: format!("plugin.{PLUGIN_ID}.settings.maxItems.label"),
                    description: format!("plugin.{PLUGIN_ID}.settings.maxItems.description"),
                    note: None,
                    group: None,
                    order: 1,
                    visible: true,
                    read_only: false,
                    sensitive: false,
                    visible_when: None,
                    widget: Some(WidgetHint::Number),
                    action: None,
                    detail_action: None,
                    drop: None,
                },
            },
            SettingDefinition {
                key: "compactMode".to_string(),
                schema: compact_schema,
                ui: FieldUiMetadata {
                    pointer: "/compactMode".to_string(),
                    label: format!("plugin.{PLUGIN_ID}.settings.compactMode.label"),
                    description: format!("plugin.{PLUGIN_ID}.settings.compactMode.description"),
                    note: None,
                    group: None,
                    order: 2,
                    visible: true,
                    read_only: false,
                    sensitive: false,
                    visible_when: None,
                    widget: Some(WidgetHint::Toggle),
                    action: None,
                    detail_action: None,
                    drop: None,
                },
            },
        ]
    }

    fn get_settings(&self) -> Value {
        let guard = self.settings.read();
        json!({
            "maxItems": guard.max_items,
            "compactMode": guard.compact_mode,
        })
    }

    async fn apply_settings(&self, settings: Value) -> Result<(), ConfigError> {
        let mut guard = self.settings.write();
        if let Some(max_items) = settings.get("maxItems").and_then(|v| v.as_u64()) {
            guard.max_items = (max_items as usize).clamp(1, 50);
        }
        if let Some(compact) = settings.get("compactMode").and_then(|v| v.as_bool()) {
            guard.compact_mode = compact;
        }
        Ok(())
    }

    fn config_actions(&self) -> Vec<ConfigActionDef> {
        vec![ConfigActionDef {
            action: "reset-notes".to_string(),
            label: format!("plugin.{PLUGIN_ID}.settings.resetAction"),
            description: "Clear cached demo notes".to_string(),
        }]
    }

    async fn execute_config_action(&self, action: &str, _params: &Value) -> Result<Value, String> {
        if action == "reset-notes" {
            host()
                .cache_delete(CACHE_DOMAIN, CACHE_KEY)
                .await
                .map_err(|err| err.to_string())?;
            return Ok(json!({ "cleared": true }));
        }
        Err(format!("unknown config action: {action}"))
    }
}

#[async_trait]
impl Plugin for PanelUiDemoPlugin {
    async fn init(
        &self,
        _ctx: &PluginContext,
        _handle: Option<Arc<PluginHandle>>,
    ) -> Result<(), PluginError> {
        let _ = host().log("info", "panel-ui-demo initialized").await;
        Ok(())
    }

    fn interaction_policy(&self) -> PanelInteraction {
        PanelInteraction {
            query_trigger: PanelQueryTrigger::OnInput,
            query_debounce_ms: 80,
            bindings: vec![PanelKeyBinding {
                key: "Escape".to_string(),
                action: PanelKeyAction::GoBack,
            }],
        }
    }

    async fn query(
        &self,
        _ctx: &PluginContext,
        query: &Query,
    ) -> Result<QueryResponse, PluginError> {
        let (max_items, compact_mode) = {
            let guard = self.settings.read();
            (guard.max_items, guard.compact_mode)
        };
        let filter = query.search_term.trim().to_ascii_lowercase();
        let notes: Vec<String> = self
            .load_notes()
            .await
            .into_iter()
            .filter(|note| filter.is_empty() || note.to_ascii_lowercase().contains(&filter))
            .take(max_items)
            .collect();

        Ok(QueryResponse::CustomPanel {
            panel_type: "panel-ui-demo".to_string(),
            data: json!({
                "notes": notes,
                "compactMode": compact_mode,
                "query": query.search_term,
            }),
            actions: vec![ResultAction {
                id: "save-note".to_string(),
                label: "Save Note".to_string(),
                icon: IconRequest::Data(String::new()),
                is_default: true,
                shortcut_key: "Enter".to_string(),
                enters_session: false,
                keep_window_open: true,
            }],
            keep_search_bar: false,
        })
    }

    async fn execute_action(
        &self,
        _ctx: &PluginContext,
        action_id: &str,
        payload: Value,
    ) -> Result<(), PluginError> {
        if action_id == "save-note" {
            let text = payload
                .get("text")
                .and_then(|v| v.as_str())
                .or_else(|| payload.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| {
                    PluginError::ActionFailed("note text cannot be empty".to_string())
                })?;
            let mut notes = self.load_notes().await;
            notes.insert(0, text.to_string());
            self.save_notes(&notes).await?;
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
        .with_plugin(PanelUiDemoPlugin::new())
        .on_shutdown(|| async {
            let _ = host().log("info", "panel-ui-demo shutting down").await;
        })
        .run();
}

#[cfg(test)]
mod tests {
    use super::*;
    use hare_plugin_sdk_rust::{with_host, MockHostProxy};

    #[tokio::test]
    async fn panel_query_and_save_note_persist_via_mock_cache() {
        let mock = MockHostProxy::new();
        let plugin = PanelUiDemoPlugin::new();
        let mut ctx = PluginContext::new("trace-panel-1");
        ctx.with_plugin_id(PLUGIN_ID.to_string());

        with_host(mock.host_proxy(), async {
            plugin
                .apply_settings(json!({ "maxItems": 3, "compactMode": true }))
                .await
                .expect("apply settings");

            plugin
                .execute_action(&ctx, "save-note", json!({ "text": "Try Ctrl+Shift+D" }))
                .await
                .expect("save-note should store in cache");

            let resp = plugin
                .query(
                    &ctx,
                    &Query {
                        id: "q1".to_string(),
                        raw_query: "ctrl".to_string(),
                        search_term: "ctrl".to_string(),
                        confirm: false,
                        is_paste: false,
                    },
                )
                .await
                .expect("query panel");

            match resp {
                QueryResponse::CustomPanel {
                    panel_type,
                    data,
                    keep_search_bar,
                    ..
                } => {
                    assert_eq!(panel_type, "panel-ui-demo");
                    assert!(!keep_search_bar);
                    assert_eq!(data["compactMode"], json!(true));
                    assert_eq!(data["notes"], json!(["Try Ctrl+Shift+D"]));
                }
                other => panic!("expected CustomPanel, got {other:?}"),
            }

            let cleared = plugin
                .execute_config_action("reset-notes", &json!({}))
                .await
                .expect("reset-notes config action");
            assert_eq!(cleared["cleared"], json!(true));
        })
        .await;

        assert_eq!(mock.calls_for("host/cache.put").len(), 1);
        assert_eq!(mock.calls_for("host/cache.delete").len(), 1);
    }

    #[test]
    fn interaction_policy_declares_escape_go_back_and_ui_scripts_exist() {
        let plugin = PanelUiDemoPlugin::new();
        let interaction = plugin.interaction_policy();
        assert_eq!(interaction.bindings.len(), 1);
        assert_eq!(interaction.bindings[0].key, "Escape");
        assert_eq!(interaction.bindings[0].action, PanelKeyAction::GoBack);

        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        assert!(root.join("ui/panel.js").is_file());
        assert!(root.join("ui/settings.js").is_file());
        assert!(root.join("gpui-shell.json").is_file());
    }
}
