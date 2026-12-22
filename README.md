<p align="left">
  <img src="assets/logo.svg" width="64" height="64" alt="Hare logo">
</p>

# Hare

**English** | [简体中文](README.zh-CN.md)

[![CI](https://github.com/1gcat/Hare/actions/workflows/ci.yml/badge.svg)](https://github.com/1gcat/Hare/actions/workflows/ci.yml)
[![Release](https://img.shields.io/github/v/release/1gcat/Hare?label=release&color=D94826)](https://github.com/1gcat/Hare/releases/latest)
[![License: GPL-3.0-only](https://img.shields.io/badge/license-GPL--3.0--only-blue.svg)](LICENSE.txt)

Fast, native, local-first — a keyboard-driven desktop launcher and instant search tool crafted in Rust with [GPUI](https://crates.io/crates/gpui-kit).

> [!NOTE]
> Hare originated from the [`refactor/gpui-kit`](https://github.com/ghost-him/ZeroLaunch-rs/tree/refactor/gpui-kit) branch of [ghost-him/ZeroLaunch-rs](https://github.com/ghost-him/ZeroLaunch-rs). Building on that branch, Hare has undergone extensive breaking architectural changes — including a redesigned native GPUI experience and platform abstraction, a zero-dependency built-in NTFS/local file search engine, a v3.0 process-isolated plugin platform with default-deny permissions and smart first-candidate triggering, and a unified multi-provider AI model hub. Hare is maintained independently and is not backwards-compatible with upstream configurations or plugins.

<p align="center">
  <img src="docs/images/hare-demo.gif" alt="Hare demo">
</p>

---

## Highlights

- **Native GPUI Desktop Host** — Pure Rust rendering with zero WebView/Electron overhead across the search window, settings center, and plugin UI panels.
- **Fuzzy & Chinese Search** — Combines edit distance, BM25, substring matching, full Pinyin, and initials with dynamic frequency/recency ranking.
- **Unified Launcher** — Search and open desktop apps, Microsoft Store (UWP) apps, browser bookmarks, custom commands, custom URLs, local paths, and files from one bar.
- **Smart-Triggered Built-in Tools & File Search** — Built-in calculator, AI translator, and URL/path detectors work seamlessly via smart first-candidate recognition, alongside keyword-triggered shell command runner (`> `) and file search (`f `). File search runs out of the box via unprivileged directory scanning (`jwalk` + `notify`), with an optional Windows NTFS MFT/USN service (`hare-fs-daemon.exe`) for instant disk-wide metadata indexing (file contents are never read).
- **Unified AI Model Hub** — Manage multiple OpenAI-compatible and Ollama providers with global default Chat/Embedding models shared by the built-in AI assistant, translator, semantic search, and plugins.
- **Process-Isolated Plugins** — Third-party plugins run in isolated subprocesses over JSON-RPC 2.0 (Protocol 3.0) with default-deny permissions and sandboxed `gpui-shell` UI scripts.
- **Local-First Privacy** — Configuration, caches, and search indexes stay strictly on your device with zero telemetry. See [PRIVACY.md](PRIVACY.md).

---

## Platform Support

- ✅ **Windows** (`x64` / `arm64`) — **Supported** (Windows 10 / 11; full feature set including optional NTFS MFT/USN file indexing service)
- 🚧 **Linux** (`x64` / `arm64`) — **Initial support** (X11 / Wayland; unprivileged local directory file search)
- ⏳ **macOS** — **Not yet supported**

---

## Installation

Download the package for your platform from [GitHub Releases](https://github.com/1gcat/Hare/releases/latest):

| Platform | Artifact | Description |
| --- | --- | --- |
| Windows (`x64` / `arm64`) | `Hare-<version>-windows-<arch>-setup.exe` | Inno Setup installer with shortcuts, `hare://` deep link, optional NTFS file search service, and `hare` CLI (`bin\hare.exe`, optionally added to system `PATH`) |
| Windows (`x64` / `arm64`) | `Hare-<version>-windows-<arch>-portable.zip` | Portable archive containing `Hare_<arch>.exe`, `hare-fs-daemon.exe`, and portable `hare.exe` |
| Linux (`x64` / `arm64`) | `Hare-<version>-linux-<arch>.tar.gz` | Standard build with `hare-gpui`, `hare` CLI, icons, and locales |
| Linux (`x64` / `arm64`) | `Hare-<version>-linux-<arch>-portable.tar.gz` | Portable build storing data alongside the binaries |

- **Data Directory**: Standard builds store data in `~/.hare/` (`%USERPROFILE%\.hare\` on Windows); portable builds store data next to the executable.

---

## Quick Usage

### Keyboard Shortcuts

| Shortcut | Action |
| --- | --- |
| <kbd>Alt</kbd>+<kbd>Space</kbd> | Toggle search window (customizable; supports double-tap <kbd>Ctrl</kbd>) |
| <kbd>↑</kbd> <kbd>↓</kbd> / <kbd>Ctrl</kbd>+<kbd>K</kbd> <kbd>Ctrl</kbd>+<kbd>J</kbd> | Move selection |
| <kbd>Enter</kbd> | Execute primary action |
| <kbd>Ctrl</kbd>+<kbd>Enter</kbd> | Open containing folder / reveal file |
| <kbd>Shift</kbd>+<kbd>Enter</kbd> | Activate running window |
| <kbd>Alt</kbd>+<kbd>Enter</kbd> | Run as administrator (Windows / Linux `pkexec`) |
| <kbd>Ctrl</kbd>+<kbd>Shift</kbd>+<kbd>C</kbd> | Copy full path |
| <kbd>Tab</kbd> / <kbd>Shift</kbd>+<kbd>Tab</kbd> | Cycle secondary actions |
| <kbd>Esc</kbd> | Clear input, or hide when empty |

### CLI (`hare`)

`hare` communicates with the running Hare host over a localhost (`127.0.0.1`) HTTP API authenticated via `cli-token.json`, and also provides offline plugin development commands:

```bash
hare                                 # Check whether Hare is running (default: ping)
hare query chrome                    # Search candidates without opening the UI
hare session                         # Inspect current search session state
hare config get general-config       # Read settings of a config component
hare config set general-config '{"is_debug_mode":true}'
hare plugins list                    # List installed third-party plugins
hare plugins logs <id>               # View recent plugin logs
hare -j query chrome                 # Output machine-readable JSON
```

---

## Plugin Development

Hare's third-party plugin platform (Protocol **3.0**) runs plugins in independent child processes communicating over LSP-framed stdio JSON-RPC 2.0. Plugins declare metadata and minimal `[permissions]` in `manifest.toml`, supporting inline results, custom `gpui-shell` UI panels, zero-IPC first-candidate smart triggers (`[[plugin.matchRules]]`), and pipeline extensions (`DataSource`, `ActionExecutor`, `SearchEngine`, `ScoreBooster`, `KeywordOptimizer`, `KeywordInjector`).

- **License Boundary**: All plugin SDK crates (`hare-plugin-api`, `hare-plugin-protocol`, `hare-plugin-host`, `hare-plugin-sdk-rust`) are licensed under **Apache-2.0**. Because third-party plugins run as separate processes over a public wire protocol without linking host `GPL-3.0-only` code, you are free to publish plugins under any open-source or commercial license.

### Scaffold, Validate & Pack

```bash
hare plugins new my-plugin --kind inline   # inline | panel | datasource
hare plugins validate ./my-plugin          # offline manifest, permissions & i18n check
hare plugins pack ./my-plugin --build      # compile release binary and build installable .zip
```

### Plugin Documentation

| Guide | Description |
| --- | --- |
| [hare-plugin-api](crates/plugin-api/README.md) | Core traits, domain types, declarative permissions, smart triggers, and quick-start skeleton |
| [hare-plugin-sdk-rust](crates/plugin-sdk-rust/README.md) | Official Rust SDK: `PluginApp::builder()`, `HostProxy`, `MockHostProxy` parallel tests, and CLI workflow |
| [hare-plugin-protocol](crates/plugin-protocol/README.md) | Protocol 3.0 wire spec: LSP framing, `plugin/*` & `host/*` RPC methods, error codes, and `manifest.toml` schema |
| [plugin-template](plugin-template/README.md) | Standalone minimal compilable 3.0 plugin starter template |
| [inline-smart-demo](examples/plugins/inline-smart-demo/README.md) | Reference inline plugin with `[[plugin.matchRules]]` smart trigger and `HostError` handling |
| [panel-ui-demo](examples/plugins/panel-ui-demo/README.md) | Reference panel plugin with window hotkey and custom `gpui-shell` UI scripts |

---

## Building from Source

### Prerequisites

- **Rust stable** (MSVC toolchain on Windows).
- **Windows installer packaging** (optional): [Inno Setup 6](https://jrsoftware.org/isinfo.php) (`iscc` on `PATH`).
- **Linux**: GTK3, AppIndicator, X11/XCB, Wayland, Fontconfig, and FreeType dev libraries (see [.github/workflows/ci.yml](.github/workflows/ci.yml) for the exact `apt` list).

### Run & Verify

```bash
git clone https://github.com/1gcat/Hare.git
cd Hare

# Enable repository Git hooks (optional, once per clone)
git config core.hooksPath .husky

# Run development build
cargo run -p hare-gpui

# Pre-commit / CI verification
cargo fmt --all -- --check
cargo check --workspace --all-targets --all-features
cargo clippy --workspace --all-targets --all-features -- -D warnings
cargo test --workspace --all-features
cargo test -p hare-core --test host_api_exposure
```

### Workspace Layout

| Path | Responsibility |
| --- | --- |
| `app/` | `hare-gpui`: GPUI search window, settings center, tray, deep links, `gpui-shell` UI host |
| `crates/hare-core/` | `hare-core`: UI-independent kernel, config manager, built-in plugins, AI model hub, CLI HTTP server, locales & wiki |
| `crates/filesearch-{core,local,winfs,daemon}/` | Built-in file search index, local fallback scanner, Win32 NTFS/USN layer, and `hare-fs-daemon` service |
| `crates/plugin-{api,protocol,host,sdk-rust}/` | Apache-2.0 plugin contracts, JSON-RPC 3.0 protocol, subprocess host, and Rust SDK |
| `crates/platform-{windows,linux}/` | OS-specific implementations of `PlatformServices` |
| `hare-cli/` | `hare`: CLI client and offline plugin dev tools |
| `xtask/` | Release build & packaging orchestrator — see [xtask/README.md](xtask/README.md) |

Architecture boundaries and contributor guidelines are documented in [AGENTS.md](AGENTS.md).

---

## Acknowledgments

Hare builds upon the work of the open-source community, with special thanks to:

- **[ZeroLaunch-rs](https://github.com/ghost-him/ZeroLaunch-rs)** (`GPL-3.0-only` / `Apache-2.0`) — Authored by **ghost-him** and contributors; Hare evolved from its `refactor/gpui-kit` branch.
- **[goz](https://github.com/mustafaahci/goz)** (`MIT`, Copyright © 2026 Mustafa Ahci) — Upstream foundation for `crates/filesearch-core`, `crates/filesearch-winfs`, and `crates/filesearch-daemon`.

For full copyright statements and third-party crate attributions, see [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md).

## License

This repository uses clear license boundaries by component:

| Component | License | Notice |
| --- | --- | --- |
| Core application (`app/`, `crates/hare-core/`, `crates/platform-*`, `crates/filesearch-local/`, `hare-cli/`) | **GPL-3.0-only** | [LICENSE.txt](LICENSE.txt) |
| Plugin SDK & protocol (`crates/plugin-api/`, `crates/plugin-protocol/`, `crates/plugin-host/`, `crates/plugin-sdk-rust/`) | **Apache-2.0** | [LICENSE-APACHE](crates/plugin-api/LICENSE-APACHE) |
| NTFS file search core & daemon (`crates/filesearch-core/`, `crates/filesearch-winfs/`, `crates/filesearch-daemon/`) | **MIT** | [LICENSE-MIT](crates/filesearch-core/LICENSE-MIT) |

Third-party plugins communicate with the Hare host as independent OS subprocesses over the documented JSON-RPC 2.0 wire protocol and are not bound by the host's `GPL-3.0-only` license. Privacy practices are documented in [PRIVACY.md](PRIVACY.md).
