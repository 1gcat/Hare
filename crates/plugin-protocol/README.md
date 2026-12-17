# hare-plugin-protocol

**English** | [简体中文](README.zh-CN.md)

Authoritative wire definitions, message payloads, error codes, and manifest schema for the Hare third-party plugin **3.0** protocol (JSON-RPC 2.0 over LSP-framed stdio).

## Crate Structure

- **`PROTOCOL_VERSION`** (`lib.rs`): Currently `"3.0"`. During the `plugin/initialize` handshake, host and plugin verify **major version equality**, allowing additive optional fields and methods within the same major version.
- **Message Payloads** (`messages.rs`): Request and response structs for all `plugin/*`, `host/*`, `$/cancelRequest`, and one-way push notifications.
- **Method Constants** (`methods.rs`): `methods::plugin`, `methods::host`, `methods::event`, `methods::notify`, and `methods::cancel`.
- **Manifest Schema** (`manifest.rs`): `manifest.toml` deserialization model, reverse-domain `PLUGIN_ID_RE`, and `[permissions]` (`PluginPermission`) definitions.
- **Validation & Packaging** (`validate.rs` / `package.rs`): Shared structural manifest & plugin-ID validation (`validate_manifest_structure`, `validate_plugin_id`), archive path safety checks, and package size limits.
- **Error Codes** (`error.rs`): Standard JSON-RPC 2.0 codes and Hare extension error codes.
- **Framing & Codec** (`codec.rs` / `jsonrpc.rs`): Bounded header parser `FrameHeaderParser`, `MAX_FRAME_SIZE` (16 MiB), `encode_frame_checked`, and sanitized log summaries.

---

## Transport Framing

```text
Content-Length: 123\r\n
\r\n
{"jsonrpc":"2.0","id":1,"method":"plugin/query","params":{...}}
```

- Default maximum frame size is `MAX_FRAME_SIZE = 16 MiB`; total frame header block size is capped at `MAX_HEADER_SIZE = 512 B` (oversized headers terminate the connection immediately).
- Full-duplex transport: both host and plugin may issue concurrent requests using separate reader/writer tasks to avoid deadlock.
- Standard output (fd 1) carries protocol frames exclusively; logs go to `stderr` (collected into `plugin-logs/<plugin-id>.log`) or via one-way `host/log` notifications.

---

## Handshake & Lifecycle Semantics

1. After spawning the plugin subprocess, the host sends `plugin/initialize` (`protocolVersion`, `hostVersion`, `pluginId`, `dataDir`, `logDir`, `locale`). The plugin returns `InitializeResult` containing **only** `protocolVersion`.
2. The host calls `plugin/get_components` to enumerate implemented components (each identified by `ComponentCore`) and verifies a strict bijection against `[components].provides` in `manifest.toml`. Plugin-level metadata (`name`, `version`, `mode`, `triggerKeywords`, `hotkey`, `matchRules`, `[permissions]`, `[ui]`, `[icon]`) is constructed directly by the host from `manifest.toml`; there is no `plugin/get_metadata` RPC.
3. The host retrieves each component's schema, initial settings, config actions, default enabled state, `plugin/interaction_policy`, and `plugin/keyword_optimizer_info`, then invokes `plugin/init` within a transactional registration barrier.
4. Enable-state changes trigger `plugin/on_enabled_changed`. Before host shutdown or graceful plugin stop, the host sends `plugin/shutdown` (with a host-enforced timeout), closes stdin (EOF), and cleans up any remaining process tree via Windows Job Objects / Unix process groups.

---

## Protocol Method Namespaces

### 1. `plugin/*` (Host -> Plugin Requests, 30 Standard Methods)

| Group | Method Constants | Description |
| --- | --- | --- |
| Handshake & Discovery | `plugin/initialize`, `plugin/get_components` | Protocol major negotiation and component discovery |
| Config & Lifecycle | `plugin/get_settings_schema`, `plugin/get_settings`, `plugin/apply_settings`, `plugin/validate_settings`, `plugin/config_actions`, `plugin/execute_config_action`, `plugin/get_default_enabled`, `plugin/on_enabled_changed`, `plugin/shutdown` | Unified component configuration, enable/disable, and shutdown hooks |
| Core Plugin | `plugin/init`, `plugin/query`, `plugin/execute_action`, `plugin/interaction_policy`, `plugin/match_query`, `plugin/match_candidate` | Session queries, panel interaction policy, and first-candidate refinement (40 ms deadline) |
| DataSource / Executor | `plugin/fetch_candidates`, `plugin/supported_target_types`, `plugin/supported_actions`, `plugin/executor_execute` | Candidate collection and target action execution |
| SearchEngine / ScoreBooster (3.0) | `plugin/sync_candidates`, `plugin/calculate_scores`, `plugin/booster_boost`, `plugin/booster_record` | Syncs lightweight `CandidateIndex` in 2,000-item chunks; hot path sends only `cacheVersion + query` |
| KeywordOptimizer / Injector | `plugin/keyword_optimizer_info`, `plugin/keyword_optimize`, `plugin/keyword_optimize_batch`, `plugin/keyword_inject`, `plugin/keyword_inject_batch` | Term expansion and injection; Protocol 3.0 adds 256-item batch RPCs |

### 2. Request Cancellation (Bidirectional Notification)

- **`$/cancelRequest`** (`methods::cancel::CANCEL_REQUEST`): Payload `CancelRequestParams { id: RequestId }`. Sent on timeout or when a newer search query supersedes an in-flight one so the plugin runtime aborts the corresponding `tokio` task.

### 3. `host/*` (Plugin -> Host Requests, 51 Standard Methods)

Divided into two risk tiers (exhaustively audited in host `host_handler.rs` and `host_api_exposure`):

- **Default Basic Capabilities (29 methods)**:
  - Logging & Notifications: `host/log` (Notification/Request), `host/notify` (token-bucket rate-limited: burst 3, refills 1 every 5 s)
  - Icons: `host/icon.get`, `host/icon.extract`, `host/icon.refresh` (**excludes** built-in-only `override_icon_cache`), `host/app.icon_path`
  - Host State & Parameter Inspection: `host/i18n.get_locale`, `host/theme.get`, `host/theme.get_system`, `host/platform.capabilities`, `host/sdk_config.update`, `host/parameter.count_user`, `host/parameter.has_system`
  - Plugin-Isolated Storage: `host/resource.{upload,put,get,delete,list}` (enforced `plugin_id` namespace & 256 MiB quota), `host/cache.{put,get,delete,cleanup}` (blocks `..` and drive-letter traversal)
  - Timers: `host/timer.{set_timeout,set_interval,cancel,cancel_all}` (max 32 per plugin, min interval 100 ms)
  - Unsubscribe Operations: `host/{hotkey,installation,focus}.unsubscribe`
- **8 Privileged Scopes (22 methods — must be declared in `[permissions].allow`, otherwise `-32004`)**:
  - `shell`: `host/shell.open`, `host/shell.open_folder`, `host/shell.execute_command`
  - `elevation`: `host/shell.execute_elevation`
  - `model`: `host/model.list`, `host/model.defaults`, `host/model.chat`, `host/model.embedding`, `host/model.similarity` (concurrency limit 4)
  - `clipboard`: `host/clipboard.set_text`, `host/parameter.resolve`
  - `window`: `host/window.activate_by_process`, `host/window.activate_by_pid`, `host/window.activate_by_title`
  - `apps`: `host/app.enumerate`, `host/app.launch`
  - `events`: `host/hotkey.subscribe`, `host/installation.subscribe`, `host/focus.subscribe` (max 16 per family)
  - `path_external`: `host/path.resolve` (non-`App*` user directories; `KnownPath::App*` is exempt), `host/path.resolve_lnk`, `host/path.localized_names`

### 4. One-Way Push Notifications

- Host -> Plugin: `plugin/timer.fired`, `plugin/hotkey.event`, `plugin/installation.event`, `plugin/focus.event`
- Lifecycle / Policy: `plugin/ready`, `plugin/crashed`, `host/plugin.policy_changed`

---

## Error Codes (`error::codes`)

| Code | Constant | Meaning |
| --- | --- | --- |
| `-32700` | `PARSE_ERROR` | JSON parsing failed |
| `-32600` | `INVALID_REQUEST` | Malformed JSON-RPC request |
| `-32601` | `METHOD_NOT_FOUND` | Method not found |
| `-32602` | `INVALID_PARAMS` | Invalid parameter format or type |
| `-32603` | `INTERNAL_ERROR` | Unclassified internal error (including caught handler panics) |
| `-32000` | `PLUGIN_ERROR` | Plugin business logic error |
| `-32001` | `PLUGIN_CRASHED` | Plugin process exited or transport closed |
| `-32002` | `TIMEOUT_ERROR` | RPC timed out |
| `-32003` | `UNSUPPORTED_COMPONENT` | Unknown component kind |
| `-32004` | `PERMISSION_DENIED` | Privileged capability missing from `[permissions].allow` |
| `-32005` | `QUOTA_EXCEEDED` | Exceeded timer, subscription, notification, disk, or model concurrency quota |
| `-32006` | `REQUEST_CANCELLED` | Request cancelled via `$/cancelRequest` |
| `-32007` | `CACHE_VERSION_MISMATCH` | `CandidateIndex` cache not synced or stale (host resyncs and retries) |
| `-32100..-32104` | `MODEL_*` | Model not found, provider unreachable, invalid request, unsupported operation, or transport failure |

---

## Core `manifest.toml` Fields

- `[plugin]`: Required `id` (reverse-domain, `<= 128` chars), `name`, `version` (SemVer), `description`, `author`, `supportedOs` (`windows` / `linux` / `macos`). Optional `protocolVersion` (recommended `"3.0"`), `hotkey`, `triggerDescription`, `homepage`, `license`, `[[plugin.matchRules]]` (up to 16 rules).
  - When `[components].provides` includes `"plugin"`, `mode`, `triggerKeywords`, and `priority` are required; pipeline-only plugins may omit them (defaults: `inline` / `[]` / `100`).
- `[runtime]`: `command` (relative path, rejects `..` and drive letters), `args`, `startupTimeout` (clamped `1..=30` s), `autoRestart`, `maxRestart` (clamped `<= 10`).
- `[components]`: `provides` (at least one of `plugin`, `data_source`, `action_executor`, `search_engine`, `score_booster`, `keyword_optimizer`, `keyword_injector`).
- `[permissions]`: Optional `allow = [...]`; omitted defaults to denying all 8 privileged scopes.
- `[ui]`: Optional `panelEntry`, `settingsEntry` (must stay inside the plugin directory).
- `[icon]`: Optional `path` (`png` / `svg` / `ico` / `jpg` / `jpeg` / `webp` / `gif`, `<= 1 MiB`).

---

## License & Boundary

- This crate is licensed under **Apache-2.0**, matching [`hare-plugin-api`](../plugin-api/README.md), `hare-plugin-host`, and [`hare-plugin-sdk-rust`](../plugin-sdk-rust/README.md).
- The Hare host application (`hare-gpui` / `hare-core`) is licensed under **GPL-3.0-only**; third-party plugins communicate as independent child processes across this protocol boundary.
