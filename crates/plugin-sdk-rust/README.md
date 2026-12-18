# hare-plugin-sdk-rust

**English** | [简体中文](README.zh-CN.md)

Official Rust SDK for Hare third-party plugins (Protocol **3.0**, `PROTOCOL_VERSION = "3.0"`), providing LSP-framed async stdio transport, dual-pool concurrent dispatch, panic isolation, bounded tracing/logging, strongly typed `HostProxy`, and parallel unit testing via `MockHostProxy`.

> Complete compilable projects are available in [`plugin-template/`](../../plugin-template/README.md), [`examples/plugins/inline-smart-demo/`](../../examples/plugins/inline-smart-demo/README.md), and [`examples/plugins/panel-ui-demo/`](../../examples/plugins/panel-ui-demo/README.md).

---

## Quick Start (`PluginApp::builder()`)

### 1. Interactive or Pure Pipeline Entrypoint

```rust
use hare_plugin_sdk_rust::{host, PluginApp};

fn main() {
    // Pre-populate plugin ID from HARE_PLUGIN_ID so t_key() works during construction
    hare_plugin_sdk_rust::init();

    PluginApp::builder()
        .with_plugin(MyPlugin::new())
        // Or register pipeline components directly without an empty Plugin stub:
        // .with_data_source(MyDataSource::new())
        // .with_search_engine(MyEngine::new())
        .worker_threads(2)
        .max_concurrency(16)
        .on_shutdown(|| async {
            let _ = host().log("info", "shutting down cleanly").await;
        })
        .run();
}
```

> Single-`Plugin` projects may also use the shorthand `hare_plugin_sdk_rust::run(MyPlugin::new())` or `PluginApp::new(MyPlugin::new()).run()`.

### 2. SDK Runtime Guarantees

- **Dual-Pool Concurrent Dispatch**: `read_task` is the sole stdin reader and `write_task` is the sole raw stdout writer. Incoming requests run concurrently on `tokio::spawn` across separate hot-path and general-path pools (16 concurrent tasks each by default) and support active cancellation via `$/cancelRequest`.
- **Stdout Protection**: Process-level fd 1 is redirected at startup so accidental `println!` calls from dependencies never corrupt JSON-RPC frames. All plugin logs go to `stderr` (collected by the host into `plugin-logs/<plugin-id>.log`).
- **Panic Isolation & Self-Recovery**: Individual handler panics are caught and returned as structured `INTERNAL_ERROR` responses. Reaching 3+ panics within 5 seconds flushes pending error frames and exits cleanly so the host can restart the process with backoff.
- **Bounded Logging & Tracing**: Built-in `tracing-subscriber` honors `HARE_PLUGIN_LOG` / `RUST_LOG` (default `info`) and forwards only `WARN` / `ERROR` records to `host/log` over a bounded channel (capacity `256`, dropping on full via `try_send` to avoid backpressure). Inbound requests automatically attach a `trace_id` span.
- **Candidate Index Cache (3.0)**: `plugin/sync_candidates` reassembles chunked candidate syncs into an immutable `Arc<CandidateIndex>`, keeping hot-path `plugin/calculate_scores` and `booster_*` calls free of icon serialization overhead and returning `CACHE_VERSION_MISMATCH (-32007)` when stale so the host resyncs automatically.

---

## Strongly Typed `HostProxy` & `HostError`

Call `hare_plugin_sdk_rust::host()` to retrieve the `Arc<HostProxy>` for the active runtime (or inside a `with_host` unit-test scope). All 51 `host/*` methods return structured `Result<T, HostError>` (except the fire-and-forget `log_no_wait`):

```rust
pub enum HostError {
    Rpc { code: i32, message: String },
    PermissionDenied(String), // -32004: missing permission in manifest [permissions].allow
    QuotaExceeded(String),    // -32005: exceeded timer / subscription / notify / disk / model quota
    MethodNotFound(String),   // -32601: host does not support this method
    Timeout,
    TransportClosed,
    Encode(String),
    Decode(String),
}
```

### Method Groups & Required Permissions

| Group | `HostProxy` Methods | Required `[permissions]` |
| --- | --- | --- |
| **Logging & Notifications** | `log`, `log_no_wait`, `notify`, `notify_policy_changed` | None (basic) |
| **Icons, Theme & Locale** | `get_icon(&IconRequest) -> Vec<u8>`, `extract_icon`, `refresh_icon`, `app_icon_path`, `get_theme() -> Theme`, `get_system_theme() -> Theme`, `get_locale` | None (basic) |
| **Capabilities, SDK Config & Params** | `capabilities`, `update_sdk_config`, `count_user_parameters`, `has_system_parameters` | None (basic) |
| **Plugin-Scoped Storage & Cache** | `resource_{upload,put,get,delete,list}`, `cache_{put,get,delete,cleanup}` | None (plugin-isolated, 256 MiB quota) |
| **Timers** | `set_timeout`, `set_interval`, `cancel_timer`, `cancel_all_timers` | None (max 32 timers, min interval 100 ms) |
| **App Paths** | `resolve_path(KnownPath::App*)` | None (basic) |
| **Shell Operations** | `shell_open(OpenTarget)`, `shell_open_folder`, `shell_execute_command` | `shell` |
| **Admin Elevation** | `shell_execute_elevation` | `elevation` |
| **Host AI Models** | `model_list`, `model_info`, `model_chat`, `model_stream_chat`, `model_embedding`, `model_similarity` | `model` |
| **Clipboard & Param Expansion** | `set_clipboard_text`, `resolve_parameters`, `resolve_parameters_with_snapshot` | `clipboard` |
| **Window Control** | `activate_window_by_{process,pid,title}` | `window` |
| **Applications** | `enumerate_apps() -> Vec<AppInfo>`, `launch_app` | `apps` |
| **Event Subscriptions** | `subscribe_{hotkey,installation,focus}` (`unsubscribe_*` requires no permission) | `events` |
| **External User Paths** | `resolve_path` (non-`App*`), `resolve_lnk_target`, `localized_names_from_dir` | `path_external` |

> `icon.override_cache` is reserved for built-in host components and is not part of the third-party protocol.

### Timers & Event Subscriptions

```rust
use std::time::Duration;
use hare_plugin_api::services::hotkey::types::HotkeyEventFilter;
use hare_plugin_sdk_rust::host;

let host = host();
let timer_id = host
    .set_timeout(Duration::from_secs(5), |id| {
        tracing::info!("timer {id} fired");
    })
    .await?;
host.cancel_timer(timer_id).await?;

host.subscribe_hotkey("keys", HotkeyEventFilter::All, |event| {
    tracing::info!("hotkey: {event:?}");
})
.await?;
```

Event and timer callbacks should return promptly; offload heavy work via `tokio::spawn`.

---

## Parallel Unit Testing (`mock` feature + `MockHostProxy`)

Enable `hare-plugin-sdk-rust = { version = "0.1", features = ["mock"] }` in `[dev-dependencies]` to run `#[tokio::test]` cases **fully in parallel** (task-local isolation via `tokio::task_local!`, with no global lock contention):

```rust
#[cfg(test)]
mod tests {
    use hare_plugin_api::PluginContext;
    use hare_plugin_sdk_rust::{with_host, HostError, MockHostProxy};

    #[tokio::test]
    async fn handles_permission_denied() {
        let mock = MockHostProxy::new();
        mock.set_locale("en");
        mock.stub_host_error(
            "host/clipboard.set_text",
            HostError::PermissionDenied("clipboard not granted".into()),
        );

        with_host(mock.host_proxy(), async {
            let mut ctx = PluginContext::new("trace-test");
            ctx.with_plugin_id("com.example.demo".into());
            assert_eq!(ctx.t_key("hello"), "plugin.com.example.demo.hello");

            let err = hare_plugin_sdk_rust::host()
                .set_clipboard_text("hi")
                .await
                .unwrap_err();
            assert!(matches!(err, HostError::PermissionDenied(_)));
        })
        .await;
    }
}
```

- Common stubbing helpers: `set_locale`, `set_theme`, `set_apps`, `set_icon`, `set_models`, `set_resolved_path`, `stub_result`, `stub_error`, `stub_host_error`, `on_request`, `recorded_calls`, `calls_for`.
- Prefer stateless `ctx.t_key("key")` for i18n keys; when no `PluginContext` is available (e.g., during construction), use `set_plugin_id_for_test("com.example.demo")` (thread-local) with `t_key("key")`.

---

## Offline CLI Workflow

Use the bundled `hare` CLI to scaffold, validate, and package plugins offline:

```bash
hare plugins new my-plugin --kind inline   # inline | panel | datasource
hare plugins validate ./my-plugin          # checks manifest.toml, [permissions], i18n, [ui], path safety
hare plugins pack ./my-plugin --build      # builds release binary, skips target/ and .git/, outputs .zip
```

---

## License & Boundary

- This crate (`hare-plugin-sdk-rust`) along with [`hare-plugin-api`](../plugin-api/README.md), [`hare-plugin-protocol`](../plugin-protocol/README.md), and `hare-plugin-host` is licensed under **Apache-2.0**.
- The Hare host application (`hare-gpui` / `hare-core`) is licensed under **GPL-3.0-only**; third-party plugins communicate over JSON-RPC 2.0 as independent child processes and do not form a combined derivative binary.
