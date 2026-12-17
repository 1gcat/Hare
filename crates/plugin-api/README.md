# hare-plugin-api

**English** | [简体中文](README.zh-CN.md)

Core plugin contracts and domain types for the Hare plugin platform — defines plugin and search-pipeline component traits, data types, and the host capability interface (`PluginHandle`).

> **Important Distinction**:
> - **Third-party out-of-process plugins** (most community plugins): Run in an independent subprocess using `hare-plugin-api` + [`hare-plugin-sdk-rust`](../plugin-sdk-rust/README.md). Start the JSON-RPC 2.0 (Protocol 3.0) runtime via `PluginApp::builder()`, call host capabilities through `host()` (`HostProxy`), and receive `None` for the `handle` parameter in `init()`. Start quickly from [`plugin-template/`](../../plugin-template/README.md) or [`examples/plugins/`](../../examples/plugins/).
> - **Built-in in-process components**: Located in `crates/hare-core/src/builtin_plugin/`, compiled into the host binary, auto-registered via `inventory::submit!`, and given `Some(Arc<PluginHandle>)` in `init()`.

---

## Quick Start for Third-Party Plugins (Protocol 3.0)

### `Cargo.toml`

```toml
[package]
name = "my-hare-plugin"
version = "0.1.0"
edition = "2021"
license = "Apache-2.0"

[dependencies]
async-trait = "0.1"
hare-plugin-api = "0.1"
hare-plugin-sdk-rust = "0.1"
serde_json = "1"

[dev-dependencies]
hare-plugin-sdk-rust = { version = "0.1", features = ["mock"] }
tokio = { version = "1", features = ["macros", "rt"] }
```

### Minimal Plugin Skeleton (`PluginApp::builder()`)

Plugin-level metadata (`id`, `name`, `version`, `protocolVersion = "3.0"`, `description`, `author`, `mode`, `triggerKeywords`, `supportedOs`, `priority`, `hotkey`, `[permissions]`, `[[plugin.matchRules]]`, `[ui]`, `[icon]`) is read directly by the host from `manifest.toml` and **is not duplicated in code**. In Rust, supply component-level identity via `ComponentCore`:

```rust
use std::sync::Arc;

use async_trait::async_trait;
use hare_plugin_api::config::{ComponentCore, ComponentType, Configurable, SettingDefinition};
use hare_plugin_api::services::IconRequest;
use hare_plugin_api::{
    ListItem, Plugin, PluginContext, PluginError, PluginHandle, Query, QueryResponse, ResultAction,
};
use hare_plugin_sdk_rust::{host, HostError, PluginApp};
use serde_json::Value;

pub struct EchoPlugin {
    core: ComponentCore,
}

impl EchoPlugin {
    pub fn new() -> Self {
        Self {
            core: ComponentCore::new(
                "com.example.echo".into(),
                "Echo".into(),
                "Echo input".into(),
                ComponentType::Plugin,
                100,
            ),
        }
    }
}

#[async_trait]
impl Configurable for EchoPlugin {
    fn core(&self) -> &ComponentCore {
        &self.core
    }

    fn setting_schema(&self) -> Vec<SettingDefinition> {
        vec![]
    }

    async fn shutdown(&self) {
        let _ = host().log("info", "echo plugin shutting down").await;
    }
}

#[async_trait]
impl Plugin for EchoPlugin {
    async fn init(
        &self,
        _ctx: &PluginContext,
        _handle: Option<Arc<PluginHandle>>,
    ) -> Result<(), PluginError> {
        Ok(())
    }

    async fn query(
        &self,
        ctx: &PluginContext,
        query: &Query,
    ) -> Result<QueryResponse, PluginError> {
        let item = ListItem {
            id: 1,
            title: query.search_term.clone(),
            subtitle: ctx.t_key("subtitle"),
            icon: IconRequest::Data(String::new()),
            score: 100.0,
            actions: vec![ResultAction {
                id: "notify".into(),
                label: ctx.t_key("action.notify"),
                icon: IconRequest::Data(String::new()),
                is_default: true,
                shortcut_key: String::new(),
                enters_session: false,
                keep_window_open: false,
            }],
            target_type: "Plugin".into(),
            user_arg_count: 0,
            has_system_params: false,
            trigger_keywords: vec![],
            source_badge: None,
            plugin_trigger: None,
        };
        Ok(QueryResponse::List { results: vec![item] })
    }

    async fn execute_action(
        &self,
        _ctx: &PluginContext,
        action_id: &str,
        payload: Value,
    ) -> Result<(), PluginError> {
        if action_id == "notify" {
            let msg = payload
                .get("query_text")
                .and_then(Value::as_str)
                .or_else(|| payload.as_str())
                .unwrap_or("Hello!");
            if let Err(err) = host().notify("Echo", msg).await {
                return match err {
                    HostError::PermissionDenied(d) => {
                        Err(PluginError::ActionFailed(format!("missing permission: {d}")))
                    }
                    other => Err(PluginError::ActionFailed(other.to_string())),
                };
            }
        }
        Ok(())
    }
}

fn main() {
    hare_plugin_sdk_rust::init();
    PluginApp::builder()
        .with_plugin(EchoPlugin::new())
        .run();
}
```

> Pure pipeline component plugins (providing only `data_source` / `action_executor` / `search_engine` / `score_booster` / `keyword_optimizer` / `keyword_injector` without an interactive `plugin`) can launch directly via `PluginApp::builder().with_data_source(...).run()` without an empty `Plugin` stub, and may omit `mode`, `triggerKeywords`, and `priority` in `manifest.toml`.

### Parallel Unit Testing (`MockHostProxy`)

```rust
#[cfg(test)]
mod tests {
    use super::*;
    use hare_plugin_sdk_rust::{with_host, MockHostProxy};

    #[tokio::test]
    async fn echo_returns_input() {
        let mock = MockHostProxy::new();
        let plugin = EchoPlugin::new();

        with_host(mock.host_proxy(), async {
            let mut ctx = PluginContext::new("trace-1");
            ctx.with_plugin_id("com.example.echo".into());
            plugin.init(&ctx, None).await.unwrap();

            let q = Query {
                id: "q1".into(),
                raw_query: "echo hello".into(),
                search_term: "hello".into(),
                confirm: false,
                is_paste: false,
            };
            let resp = plugin.query(&ctx, &q).await.unwrap();
            match resp {
                QueryResponse::List { results } => assert_eq!(results[0].title, "hello"),
                other => panic!("expected List, got {other:?}"),
            }
        })
        .await;
    }
}
```

---

## Core Traits & Types

| Type | Description |
| --- | --- |
| `Plugin` | Core interactive plugin contract: `init()`, `query()`, `execute_action()`, `interaction_policy()`, `match_candidate()`, `match_query()` |
| `Configurable` | Shared configuration contract across all 7 component kinds: `core()`, `setting_schema()`, async `apply_settings()`, `validate_settings()`, `config_actions()`, `execute_config_action()`, `on_enabled_changed()`, `shutdown()` |
| `ComponentCore` | Component-level identity (`component_id`, `component_name`, `component_description`, `component_type`, `priority`) |
| `DataSource` / `ActionExecutor` | Candidate providers and generic target action executors |
| `SearchEngine` / `ScoreBooster` | Protocol 3.0 operates on lightweight lossless `&CandidateIndex` (`sync_candidates(&CandidateIndex)`), stripping large icon payloads from the hot path |
| `KeywordOptimizer` / `KeywordInjector` | Query expansion and candidate-context keyword injection, both supporting `*_batch` RPCs (256 items/batch) |
| `PluginMetadata` | Plugin-level metadata constructed by the host from `manifest.toml` |
| `PluginHandle` | Platform capability handle for built-in in-process components (third-party plugins call `hare_plugin_sdk_rust::host()` over `host/*` RPCs) |
| `PluginContext` | Query/action context (`trace_id`, `locale`, `plugin_id`) providing stateless `ctx.t_key(key)` |
| `Query` / `QueryResponse` | Search input and 4-variant response (`List`, `CustomPanel`, `Empty`, `InlineParam`) |
| `MatchRule` / `CandidateMatchOutcome` | Declarative first-candidate smart-trigger rules and tri-state refinement (`Matched`, `Rejected`, `Unavailable`) |
| `PluginError` | Unified plugin-layer error enum |

---

## Declarative Permission Model (3.0 `[permissions]`)

Hare enforces a **default-deny** model for privileged capabilities. When `[permissions]` is omitted or empty, plugins can only call basic capabilities: logging, desktop notifications, plugin-scoped cache & resources, icon reads, theme/locale queries, app path constants, `parameter.count_user` / `has_system`, and timers.

The following **8 privileged permission scopes** must be explicitly listed in `[permissions].allow` in `manifest.toml`. Users review them at install time; unauthorized calls return JSON-RPC `-32004 (PERMISSION_DENIED)` (mapped to `HostError::PermissionDenied`):

| Permission Key | Covered Methods |
| --- | --- |
| `shell` | `host/shell.open`, `host/shell.open_folder`, `host/shell.execute_command` |
| `elevation` | `host/shell.execute_elevation` (UAC elevated execution, high risk) |
| `model` | `host/model.list`, `defaults`, `chat`, `embedding`, `similarity` (max 4 concurrent calls per plugin) |
| `clipboard` | `host/clipboard.set_text`, `host/parameter.resolve` |
| `window` | `host/window.activate_by_process`, `activate_by_pid`, `activate_by_title` |
| `apps` | `host/app.enumerate`, `host/app.launch` |
| `events` | `host/hotkey.subscribe`, `host/focus.subscribe`, `host/installation.subscribe` |
| `path_external` | External user directory resolution, `resolve_lnk`, `localized_names` |

> `icon.override_cache` is reserved for built-in host components and is not exposed to third-party `host/*` RPCs.

---

## Trigger Routing & First-Candidate Smart Triggers

Hare splits plugin invocation into two complementary, non-blocking paths:

### 1. Declarative First-Candidate Rules (`[[plugin.matchRules]]`) & `match_candidate`

```toml
[[plugin.matchRules]]
kind = "regex"            # "regex" | "keyword" | "over"
id = "expr"
label = "plugin.com.example.calc.rule.expr"
pattern = "^[0-9+\\-*/().\\s^%]+$"
ambiguous = false
minLength = 3
maxLength = 2048          # host clamps <= 4096; max 16 rules per plugin
refine = "required"       # "none" | "preview" | "required"
```

- **Pre-compilation & Guardrails**: Compiled regex size is capped at 1 MiB, `Strict` rules are validated against sentinel probes to prevent broad hijacking, and `Over` rules enforce `minLength >= 2` in the `Fallback` tier.
- **Concurrent Refinement & Circuit Breaker**: When `refine` is `preview` or `required`, the host calls `plugin/match_candidate` concurrently with a **40 ms** deadline (sending `$/cancelRequest` on timeout). Three consecutive timeouts trip a cooldown circuit breaker that degrades/skips calls until recovery.
- **Per-Plugin Toggle**: Users can toggle smart triggers per plugin in **Settings -> Plugins** without affecting explicit trigger keywords or window hotkeys.

### 2. Trigger Keywords & Window Hotkeys

- **Trigger Keywords (Zero-IPC `locate_plugin`)**: For `mode = "inline"` plugins with non-empty `triggerKeywords`, the host routes matches in-process (built-in plugins win ties, followed by ascending `priority` and lexicographical `plugin_id`).
- **Custom Match Fallback**: `plugin/match_query` is only invoked when both `triggerKeywords` and `matchRules` are empty.
- **Window Hotkey**: `mode = "panel"` plugins may declare `hotkey = "Ctrl+Shift+D"`, active only while the Hare search window has focus (does not register a global OS hotkey).

---

## Localization (`i18n/`) & Offline CLI Tooling

- Provide `i18n/zh-Hans.json`, `zh-Hant.json`, and `en.json` under the plugin root (`<= 64 KiB` per file, nesting depth `<= 16`, object and string leaves only).
- Prefer stateless `ctx.t_key("greeting")` (safe for parallel unit tests), or call `hare_plugin_sdk_rust::t_key("greeting")` after runtime initialization — both produce `"plugin.<pluginId>.greeting"`.
- Scaffold, validate, and package offline with the `hare` CLI:
  ```bash
  hare plugins new my-plugin --kind inline
  hare plugins validate ./my-plugin
  hare plugins pack ./my-plugin --build
  ```

---

## Built-in Component Integration (Host Maintainers Only)

1. Verify dependencies in `crates/hare-core/Cargo.toml` (compiled into the host, no subprocess).
2. Add the implementation under `crates/hare-core/src/builtin_plugin/` and register it with `inventory::submit!`.

---

## License & Boundary

- This crate (`hare-plugin-api`) along with [`hare-plugin-protocol`](../plugin-protocol/README.md), `hare-plugin-host`, and [`hare-plugin-sdk-rust`](../plugin-sdk-rust/README.md) is licensed under **Apache License 2.0 (`Apache-2.0`)**.
- The Hare host application (`hare-gpui` / `hare-core`) is licensed under **GNU General Public License v3.0 only (`GPL-3.0-only`)**.
- **Process & Protocol Boundary**: Third-party plugins run as independent OS subprocesses communicating solely over the documented LSP-framed stdio JSON-RPC 2.0 (`3.0`) wire protocol without linking host `GPL-3.0-only` code. Plugin authors may choose any compliant open-source or commercial license.
