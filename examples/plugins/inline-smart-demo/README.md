# Inline Smart Demo (`com.example.inline-smart-demo`)

**English** | [简体中文](README.zh-CN.md)

Official reference example demonstrating core features of a Hare 3.0 inline plugin:

- **`[[plugin.matchRules]]` + `refine = "preview"`**: Declares a hex color regex rule (`#RRGGBB`) and a documentation keyword rule in `manifest.toml`, returning a dynamic RGB preview and dual actions (`Direct` copy + `EnterSession` details) from `Plugin::match_candidate`.
- **Minimal `[permissions]`**: Declares `allow = ["clipboard", "shell"]` strictly for clipboard copy and opening URLs in the browser.
- **Structured `HostError` Matching**: Distinguishes `HostError::PermissionDenied`, `HostError::QuotaExceeded`, `HostError::MethodNotFound`, and `HostError::Timeout`.
- **Parallel Unit Tests**: Uses `hare-plugin-sdk-rust`'s `mock` feature (`MockHostProxy` + `with_host`) to test `match_candidate` and permission/quota error handling in parallel without launching the Hare host.

## Local Verification

```bash
cargo test --manifest-path examples/plugins/inline-smart-demo/Cargo.toml
cargo run -p hare-cli -- plugins validate examples/plugins/inline-smart-demo
```

Build and package into an installable `.zip` archive in one step (runs `cargo build --release` and places the binary at `bin/inline-smart-demo.exe`):

```bash
cargo run -p hare-cli -- plugins pack examples/plugins/inline-smart-demo --build
```

## Related Documentation

- [hare-plugin-api](../../../crates/plugin-api/README.md)
- [hare-plugin-sdk-rust](../../../crates/plugin-sdk-rust/README.md)
- [plugin-template](../../../plugin-template/README.md)

## License

Apache-2.0 (third-party plugins run as independent subprocesses decoupled from the GPL-3.0-only host across the JSON-RPC 2.0 protocol boundary).
