# Hare 3.0 Plugin Template (`plugin-template`)

**English** | [简体中文](README.zh-CN.md)

Minimal compilable Hare **3.0** plugin starter project for third-party community authors, demonstrating:

- Standalone Cargo package configuration outside the main workspace with an `Apache-2.0` license boundary
- `PROTOCOL_VERSION = "3.0"` `manifest.toml` with minimal permissions (`[permissions] allow = []`)
- `PluginApp::builder()` entrypoint with `Configurable::shutdown()` / `on_shutdown` cleanup hooks
- `i18n/{zh-Hans,en}.json` localization packs and stateless `PluginContext::t_key()`
- Parallel unit tests powered by `MockHostProxy` + `with_host(...)` with no global mutable state

## Directory Layout

```text
plugin-template/
├── Cargo.toml           # Standalone plugin crate (Apache-2.0)
├── manifest.toml        # Protocol 3.0 manifest (metadata, runtime, components, permissions)
├── src/main.rs          # Plugin + Configurable implementation + MockHostProxy tests
└── i18n/
    ├── zh-Hans.json     # Simplified Chinese strings
    └── en.json          # English strings
```

## Local Build & Test

```bash
# Run parallel unit tests (via MockHostProxy, no running Hare host required)
cargo test --manifest-path plugin-template/Cargo.toml

# Build the release plugin binary and place it under ./bin/
cargo build --manifest-path plugin-template/Cargo.toml --release
mkdir -p plugin-template/bin
cp plugin-template/target/release/my-hare-plugin.exe plugin-template/bin/my-hare-plugin.exe
```

## Offline Validation & Packaging (from Repository Root)

```bash
# Validate manifest.toml, permissions, path safety, and i18n offline
cargo run -p hare-cli -- plugins validate plugin-template

# Build release binary and package into an installable .zip (excludes source files automatically)
cargo run -p hare-cli -- plugins pack plugin-template --build -o my-hare-plugin-0.1.0.zip
```

> You can also scaffold a fresh 3.0 plugin directly with `cargo run -p hare-cli -- plugins new <name> --kind inline|panel|datasource`.

## Related Documentation

- [hare-plugin-api](../crates/plugin-api/README.md)
- [hare-plugin-sdk-rust](../crates/plugin-sdk-rust/README.md)
- [hare-plugin-protocol](../crates/plugin-protocol/README.md)

## License Boundary

- **Hare Host (`hare-gpui` / `hare-core`)** is licensed under **`GPL-3.0-only`**.
- **Plugin SDK Crates (`hare-plugin-api`, `hare-plugin-protocol`, `hare-plugin-host`, `hare-plugin-sdk-rust`)** are licensed under **`Apache-2.0`**.
- Third-party plugins run as **independent subprocesses** communicating solely over stdio JSON-RPC 2.0 without linking host internals, so community plugins may be distributed under `Apache-2.0` or any compatible license.
