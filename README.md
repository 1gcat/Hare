<a id="top"></a>

<div align="center">

<img src="assets/logo.svg" width="96" height="96" alt="Hare logo" />

<h1>Hare</h1>

<p><strong>Fast, native, local-first — a keyboard-driven desktop launcher and instant search tool crafted in Rust with <a href="https://crates.io/crates/gpui-kit">GPUI</a>.</strong></p>

<p>
  <strong>English</strong> · <a href="README.zh-CN.md">简体中文</a>
</p>

<p>
  <a href="https://github.com/1gcat/Hare/actions/workflows/ci.yml"><img src="https://github.com/1gcat/Hare/actions/workflows/ci.yml/badge.svg" alt="CI" /></a>
  <a href="https://github.com/1gcat/Hare/releases/latest"><img src="https://img.shields.io/github/v/release/1gcat/Hare?style=flat&logo=github&label=Release&color=D94826" alt="Latest Release" /></a>
  <a href="https://github.com/1gcat/Hare/releases"><img src="https://img.shields.io/github/downloads/1gcat/Hare/total?style=flat&logo=github&label=Downloads&color=2EA043" alt="Total Downloads" /></a>
  <a href="https://github.com/1gcat/Hare/stargazers"><img src="https://img.shields.io/github/stars/1gcat/Hare?style=flat&logo=github&label=Stars&color=E3B341" alt="GitHub Stars" /></a>
  <a href="https://github.com/1gcat/Hare/issues"><img src="https://img.shields.io/github/issues/1gcat/Hare?style=flat&logo=github&label=Issues&color=8957E5" alt="GitHub Issues" /></a>
  <a href="https://github.com/1gcat/Hare/commits/main"><img src="https://img.shields.io/github/last-commit/1gcat/Hare?style=flat&logo=git&label=Last%20Commit&color=6E7681" alt="Last Commit" /></a>
</p>

<p>
  <a href="https://www.rust-lang.org/"><img src="https://img.shields.io/badge/Rust-stable-000000?style=flat&logo=rust&logoColor=white" alt="Rust stable" /></a>
  <a href="https://crates.io/crates/gpui-kit"><img src="https://img.shields.io/badge/UI-GPUI%20(gpui--kit)-5C4EE5?style=flat" alt="GPUI" /></a>
  <a href="#platform-support"><img src="https://img.shields.io/badge/Platform-Windows%20%7C%20Linux-0078D4?style=flat" alt="Platform Windows and Linux" /></a>
  <a href="LICENSE"><img src="https://img.shields.io/badge/License-MITNC--1.1-D93025?style=flat" alt="License: MITNC-1.1" /></a>
  <a href="LICENSE.txt"><img src="https://img.shields.io/badge/Core-GPL--3.0--only-2563EB?style=flat" alt="Core License: GPL-3.0-only" /></a>
  <a href="crates/plugin-api/LICENSE-APACHE"><img src="https://img.shields.io/badge/Plugin%20SDK-Apache--2.0-0EA5E9?style=flat" alt="Plugin SDK: Apache-2.0" /></a>
</p>

<p>
  <a href="#features">Features</a> ·
  <a href="#platform-support">Platform Support</a> ·
  <a href="#installation">Installation</a> ·
  <a href="#quick-start">Quick Start</a> ·
  <a href="#plugin-ecosystem">Plugin Ecosystem</a> ·
  <a href="#building-from-source">Build from Source</a> ·
  <a href="#star-history">Star History</a> ·
  <a href="#license">License</a>
</p>

<br />

<img src="docs/images/hare-demo.gif" alt="Hare demo" width="840" />

</div>

<br />

> [!NOTE]
> Hare originated from the [`refactor/gpui-kit`](https://github.com/ghost-him/ZeroLaunch-rs/tree/refactor/gpui-kit) branch of [ghost-him/ZeroLaunch-rs](https://github.com/ghost-him/ZeroLaunch-rs). Building on that branch, Hare has undergone extensive breaking architectural changes — including a redesigned native GPUI experience and platform abstraction, a zero-dependency built-in NTFS/local file search engine, a v3.0 process-isolated plugin platform with default-deny permissions and smart first-candidate triggering, and a unified multi-provider AI model hub. Hare is maintained independently and is not backwards-compatible with upstream configurations or plugins.

---

## Features

- **Native GPUI Desktop Host** — Pure Rust GPU-accelerated rendering with zero WebView/Electron overhead across the search window, settings center, and plugin UI panels.
- **Fuzzy & Chinese Pinyin Search** — Combines edit distance, BM25, substring matching, full Pinyin, and initials with dynamic frequency and recency ranking.
- **Unified Instant Launcher** — Search and launch desktop apps, Microsoft Store (UWP) apps, browser bookmarks, custom commands, custom URLs, local paths, and files from a single bar.
- **Smart-Triggered Tools & Built-In File Search** — Built-in calculator, AI translator, and URL/path detectors activate seamlessly via first-candidate smart recognition, alongside keyword-triggered shell command execution (`> `) and file search (`f `). File search works out of the box via unprivileged local directory scanning (`jwalk` + `notify`), with an optional Windows NTFS MFT/USN service (`hare-fs-daemon.exe`) for instant disk-wide metadata indexing (file contents are never read).
- **Unified AI Model Hub** — Manage multiple OpenAI-compatible and Ollama providers with global default Chat/Embedding models shared across the built-in AI assistant, translator, semantic search, and plugins.
- **Process-Isolated Plugin Platform** — Third-party plugins run in isolated OS subprocesses over JSON-RPC 2.0 (Protocol **3.0**) with default-deny declarative permissions and sandboxed `gpui-shell` UI panels.
- **Local-First Privacy** — Configuration, caches, and indexes stay strictly on your device with zero telemetry. See [PRIVACY.md](PRIVACY.md).

---

## Platform Support

| Platform | Architecture | Status | Details |
| :--- | :--- | :--- | :--- |
| **Windows** | `x64`, `arm64` | ✅ Supported | Windows 10 / 11; full feature set including optional NTFS MFT/USN file indexing service (`hare-fs-daemon.exe`) |
| **Linux** | `x64`, `arm64` | 🚧 Initial Support | X11 / Wayland; unprivileged local directory file search (`jwalk` + `notify`) |
| **macOS** | — | ⏳ Not Yet Supported | Not yet supported |

---

## Installation

Download the latest release package for your platform from [GitHub Releases](https://github.com/1gcat/Hare/releases/latest):

| Platform | Artifact | Description |
| :--- | :--- | :--- |
| Windows (`x64` / `arm64`) | `Hare-<version>-windows-<arch>-setup.exe` | Inno Setup installer with shortcuts, `hare://` deep link, optional NTFS file search service, and `hare` CLI (`bin\hare.exe`, optionally added to system `PATH`) |
| Windows (`x64` / `arm64`) | `Hare-<version>-windows-<arch>-portable.zip` | Portable archive containing `Hare_<arch>.exe`, `hare-fs-daemon.exe`, and portable `hare.exe` |
| Linux (`x64` / `arm64`) | `Hare-<version>-linux-<arch>.tar.gz` | Standard build with `hare-gpui`, `hare` CLI, icons, and locales |
| Linux (`x64` / `arm64`) | `Hare-<version>-linux-<arch>-portable.tar.gz` | Portable build storing data alongside the binaries |

> [!TIP]
> **Data Directory**: Standard builds store user data in `~/.hare/` (`%USERPROFILE%\.hare\` on Windows); portable builds store all data next to the executable.

---

## Quick Start

### Keyboard Shortcuts

| Shortcut | Action |
| :--- | :--- |
| <kbd>Alt</kbd> + <kbd>Space</kbd> | Toggle search window (customizable; supports double-tap <kbd>Ctrl</kbd>) |
| <kbd>↑</kbd> <kbd>↓</kbd> / <kbd>Ctrl</kbd> + <kbd>K</kbd> <kbd>Ctrl</kbd> + <kbd>J</kbd> | Move selection |
| <kbd>Enter</kbd> | Execute primary action |
| <kbd>Ctrl</kbd> + <kbd>Enter</kbd> | Open containing folder / reveal file |
| <kbd>Shift</kbd> + <kbd>Enter</kbd> | Activate running window |
| <kbd>Alt</kbd> + <kbd>Enter</kbd> | Run as administrator (Windows / Linux `pkexec`) |
| <kbd>Ctrl</kbd> + <kbd>Shift</kbd> + <kbd>C</kbd> | Copy full path |
| <kbd>Tab</kbd> / <kbd>Shift</kbd> + <kbd>Tab</kbd> | Cycle secondary actions |
| <kbd>Esc</kbd> | Clear input, or hide when empty |

### CLI (`hare`)

`hare` talks to the running Hare host over a localhost (`127.0.0.1`) HTTP API authenticated via `cli-token.json`, and includes offline plugin development commands:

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

## Plugin Ecosystem

Hare's third-party plugin platform (Protocol **3.0**) runs plugins in independent child processes communicating over LSP-framed stdio JSON-RPC 2.0. Plugins declare metadata and minimal `[permissions]` in `manifest.toml`, supporting inline results, custom `gpui-shell` UI panels, zero-IPC first-candidate smart triggers (`[[plugin.matchRules]]`), and pipeline extensions (`DataSource`, `ActionExecutor`, `SearchEngine`, `ScoreBooster`, `KeywordOptimizer`, `KeywordInjector`).

### Scaffold, Validate & Pack

```bash
hare plugins new my-plugin --kind inline   # inline | panel | datasource
hare plugins validate ./my-plugin          # offline manifest, permissions & i18n check
hare plugins pack ./my-plugin --build      # compile release binary and build installable .zip
```

### Plugin Documentation

| Guide | Description |
| :--- | :--- |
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
- **Linux**: GTK3, AppIndicator, X11/XCB, Wayland, Fontconfig, and FreeType development libraries (see [.github/workflows/ci.yml](.github/workflows/ci.yml) for the exact `apt` list).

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

<details>
<summary><strong>Workspace Architecture</strong> (click to expand)</summary>

<br />

| Path | Responsibility |
| :--- | :--- |
| `app/` | `hare-gpui`: GPUI search window, settings center, tray, deep links, `gpui-shell` UI host |
| `crates/hare-core/` | `hare-core`: UI-independent kernel, config manager, built-in plugins, AI model hub, CLI HTTP server, locales & wiki |
| `crates/filesearch-{core,local,winfs,daemon}/` | Built-in file search index, local fallback scanner, Win32 NTFS/USN layer, and `hare-fs-daemon` service |
| `crates/plugin-{api,protocol,host,sdk-rust}/` | Plugin contracts, JSON-RPC 3.0 protocol, subprocess host, and Rust SDK |
| `crates/platform-{windows,linux}/` | OS-specific implementations of `PlatformServices` |
| `hare-cli/` | `hare`: CLI client and offline plugin dev tools |
| `xtask/` | Release build & packaging orchestrator — see [xtask/README.md](xtask/README.md) |

Architecture boundaries and contributor guidelines are documented in [AGENTS.md](AGENTS.md).

</details>

---

## Star History

<div align="center">

<a href="https://www.star-history.com/#1gcat/Hare&Date">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="https://api.star-history.com/svg?repos=1gcat/Hare&type=Date&theme=dark" />
    <source media="(prefers-color-scheme: light)" srcset="https://api.star-history.com/svg?repos=1gcat/Hare&type=Date" />
    <img alt="Star History Chart" src="https://api.star-history.com/svg?repos=1gcat/Hare&type=Date" />
  </picture>
</a>

</div>

---

## Acknowledgments

Hare builds upon the work of the open-source community, with special thanks to:

- **[ZeroLaunch-rs](https://github.com/ghost-him/ZeroLaunch-rs)** (`GPL-3.0-only` / `Apache-2.0`) — Authored by **ghost-him** and contributors; Hare evolved from its `refactor/gpui-kit` branch.
- **[goz](https://github.com/mustafaahci/goz)** (`MIT`, Copyright © 2026 Mustafa Ahci) — Upstream foundation for `crates/filesearch-core`, `crates/filesearch-winfs`, and `crates/filesearch-daemon`.

For full copyright statements and third-party crate attributions, see [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md).

---

## License

> [!IMPORTANT]
> **Repository-Wide Protection ([`MITNC-1.1`](LICENSE))**: The entire Hare repository — including every file, source line, documentation page, prompt, asset, configuration, and metadata — is governed first and foremost by the **[MIT + No Capture License (`MITNC-1.1`)](LICENSE)** (`LicenseRef-MITNC-1.1`, derived from [the-shop/mitnc](https://github.com/the-shop/mitnc)). **No license, permission, or right of any kind is granted to any Excluded Party** — any AI lab or controlled group that trains general-purpose or foundation AI models on publicly available third-party works while imposing asymmetric research restrictions or asymmetric VIP frontier gating (subject to the safe harbors, independent-user inference carve-out, and 30-day verifiable cure path in [`LICENSE`](LICENSE)).

Subject to the repository-wide `MITNC-1.1` exclusion above, components additionally follow their respective license boundaries and preserved upstream notices:

| Scope | License | Notice |
| :--- | :--- | :--- |
| **Entire Repository (Primary Baseline)** | **MITNC-1.1** (`LicenseRef-MITNC-1.1`) | [LICENSE](LICENSE) |
| Core Application (`app/`, `crates/hare-core/`, `crates/platform-*`, `crates/filesearch-local/`, `hare-cli/`, `xtask/`) | **GPL-3.0-only** | [LICENSE.txt](LICENSE.txt) |
| Plugin SDK & Protocol (`crates/plugin-api/`, `crates/plugin-protocol/`, `crates/plugin-host/`, `crates/plugin-sdk-rust/`) | **Apache-2.0** | [LICENSE-APACHE](crates/plugin-api/LICENSE-APACHE) |
| NTFS File Search Core & Daemon (`crates/filesearch-core/`, `crates/filesearch-winfs/`, `crates/filesearch-daemon/`) | **MIT** | [LICENSE-MIT](crates/filesearch-core/LICENSE-MIT) |

- **Plugin License Boundary**: Third-party plugins communicate with the Hare host as independent OS subprocesses over the documented JSON-RPC 2.0 wire protocol without linking host `GPL-3.0-only` code, so non-Excluded developers may distribute their own plugins under any license they choose.
- **Privacy**: Local-first data handling commitments are documented in [PRIVACY.md](PRIVACY.md).

<div align="right">

[↑ Back to top](#top)

</div>
