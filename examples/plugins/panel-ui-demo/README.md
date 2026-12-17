# Panel UI Demo (`com.example.panel-ui-demo`)

**English** | [简体中文](README.zh-CN.md)

Official reference example demonstrating a Hare 3.0 panel plugin (`mode = "panel"`) with custom `gpui-shell` UI scripts:

- **Panel Mode & Window Hotkey**: Declares `mode = "panel"`, `triggerKeywords = ["uidemo"]`, and `hotkey = "Ctrl+Shift+D"` in `manifest.toml` (active only while the Hare search window is focused; does not grab a global OS hotkey).
- **Custom `gpui-shell` Panel & Settings UI**:
  - `ui/panel.js`: Reads `hare.session()`, drives a quick-notes panel via `hare.query(...)`, `hare.confirmAction("save-note", { text })`, and `hare.hide()`, and shows feedback with `hare.toast(...)`.
  - `ui/settings.js`: Reads/writes plugin settings via `hare.settings()` / `hare.settingsSet(...)` and invokes the `reset-notes` config action via `hare.settingsAction(...)`.
  - `gpui-shell.json`: Declares an empty `dependencies` object `{}` (host security policy forbids external script dependencies).
- **Zero Privileged Permissions**: `[permissions] allow = []` — all cache and log operations rely solely on default basic capabilities.
- **Parallel Unit Tests**: Uses `MockHostProxy` + `with_host` to verify `CustomPanel` payloads, cache persistence, config actions, and the `Escape -> GoBack` keyboard contract.

## Local Verification

```bash
cargo test --manifest-path examples/plugins/panel-ui-demo/Cargo.toml
cargo run -p hare-cli -- plugins validate examples/plugins/panel-ui-demo
```

Build and package into an installable `.zip` archive in one step (runs `cargo build --release` and places the binary at `bin/panel-ui-demo.exe`):

```bash
cargo run -p hare-cli -- plugins pack examples/plugins/panel-ui-demo --build
```

## Related Documentation

- [hare-plugin-api](../../../crates/plugin-api/README.md)
- [hare-plugin-sdk-rust](../../../crates/plugin-sdk-rust/README.md)
- [plugin-template](../../../plugin-template/README.md)

## License

Apache-2.0 (third-party plugins run as independent subprocesses decoupled from the GPL-3.0-only host across the JSON-RPC 2.0 protocol boundary).
