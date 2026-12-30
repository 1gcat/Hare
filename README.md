<a id="top"></a>

<div align="center">

<img src="assets/logo.svg" width="96" height="96" alt="Hare logo" />

<h1>Hare</h1>

<p><strong>A fast, local-first desktop launcher and file finder written in Rust with <a href="https://crates.io/crates/gpui-kit">GPUI</a>.</strong></p>

<p>
  <strong>English</strong> · <a href="README.zh-CN.md">简体中文</a>
</p>

<p>
  <a href="https://github.com/1gcat/Hare/actions/workflows/ci.yml"><img src="https://github.com/1gcat/Hare/actions/workflows/ci.yml/badge.svg" alt="CI" /></a>
  <a href="https://github.com/1gcat/Hare/releases/latest"><img src="https://img.shields.io/github/v/release/1gcat/Hare?style=flat&logo=github&label=Release&color=D94826" alt="Latest Release" /></a>
  <a href="https://github.com/1gcat/Hare/releases"><img src="https://img.shields.io/github/downloads/1gcat/Hare/total?style=flat&logo=github&label=Downloads&color=2EA043" alt="Total Downloads" /></a>
  <a href="https://github.com/1gcat/Hare/stargazers"><img src="https://img.shields.io/github/stars/1gcat/Hare?style=flat&logo=github&label=Stars&color=E3B341" alt="GitHub Stars" /></a>
  <a href="https://github.com/1gcat/Hare/issues"><img src="https://img.shields.io/github/issues/1gcat/Hare?style=flat&logo=github&label=Issues&color=8957E5" alt="GitHub Issues" /></a>
</p>

<p>
  <a href="https://www.rust-lang.org/"><img src="https://img.shields.io/badge/Rust-stable-000000?style=flat&logo=rust&logoColor=white" alt="Rust stable" /></a>
  <a href="https://crates.io/crates/gpui-kit"><img src="https://img.shields.io/badge/UI-gpui--fast-5C4EE5?style=flat" alt="gpui-fast" /></a>
  <a href="#installation"><img src="https://img.shields.io/badge/Platform-Windows%20%7C%20Linux-0078D4?style=flat" alt="Windows and Linux" /></a>
  <a href="LICENSE"><img src="https://img.shields.io/badge/License-MITNC--1.1-D93025?style=flat" alt="License: MITNC-1.1" /></a>
  <a href="LICENSE.txt"><img src="https://img.shields.io/badge/Core-GPL--3.0--only-2563EB?style=flat" alt="Core License: GPL-3.0-only" /></a>
  <a href="crates/plugin-api/LICENSE-APACHE"><img src="https://img.shields.io/badge/Plugin%20SDK-Apache--2.0-0EA5E9?style=flat" alt="Plugin SDK: Apache-2.0" /></a>
</p>

<p>
  <a href="#why-hare">Why Hare</a> ·
  <a href="#built-in-plugins">Built-in Plugins</a> ·
  <a href="#installation">Installation</a> ·
  <a href="#quick-start">Quick Start</a> ·
  <a href="#plugin-ecosystem">Plugins & AI</a> ·
  <a href="#building-from-source">Build</a> ·
  <a href="#star-history">Stars</a> ·
  <a href="#license">License</a>
</p>

<br />

<img src="docs/images/hare-demo.gif" alt="Hare demo" width="840" />

</div>

<br />

> [!NOTE]
> Hare started from the [`refactor/gpui-kit`](https://github.com/ghost-him/ZeroLaunch-rs/tree/refactor/gpui-kit) branch of [ghost-him/ZeroLaunch-rs](https://github.com/ghost-him/ZeroLaunch-rs) and has since diverged independently. Configs, plugins, and release builds are not compatible with upstream.

## Why Hare

- **Native speed (`gpui-fast` + Rust)**: Pure Rust GPU-accelerated UI with incremental layout and zero WebView or Electron overhead. Search hot paths avoid per-hit heap allocations and support cooperative cancellation while typing.
- **Minimal resource footprint**: Bounded image and icon caches, capped thread pools, streaming v2 index snapshots, and a hybrid `mimalloc` + OS-page allocator in the file search daemon keep RAM flat. Closing the settings window destroys its GPU surface and plugin JS runtimes immediately, and background polling stays near zero when idle.
- **Multi-engine fuzzy & Pinyin search**: Launch desktop apps, Microsoft Store (UWP) apps, browser bookmarks, custom commands, URLs, and system actions from one bar. Handles full Chinese Pinyin, initials, camel-case abbreviations, typos, diacritic folding, and Top-K match highlighting. Switch between the default BM25 + edit-distance engine, `nucleo-matcher`, or Launchy scoring, ranked with your usage history and query affinity.
- **Built-in fast file search**: Works out of the box with no external tools like Everything. Defaults to an unprivileged cross-platform directory index (`crossbeam-deque` parallel walker, `notify` watcher, `globset` excludes). On Windows, an optional NTFS MFT/USN service (`hare-fs-daemon.exe`) indexes fixed drives in milliseconds with single-pass Aho-Corasick multi-pattern scans, cross-thread WAND pruning, Everything-style filters (`ext:`, `path:`, `regex:`, `file:`, `folder:`, `size:`, `dm:`, `attrib:`), Pinyin matching, and `~` compact fuzzy fallback. Only metadata is indexed; file contents are never read.
- **Local-first privacy**: Configs, caches, indexes, and logs stay on disk with zero telemetry or cloud sync. Both UI and CLI sanitize Unicode Bidi spoofing characters. Network calls happen only when you query a remote AI model, fetch website favicons, or check for updates. See [PRIVACY.md](PRIVACY.md).
- **Extensible platform with shared AI**: Process-isolated v3.0 plugins run over JSON-RPC 2.0 with default-deny permissions, custom `gpui-shell` UI panels, zero-IPC smart triggers, and a shared host AI model pool.

## Built-in Plugins

Plugins in Hare can wake up in several ways: **smart triggers**, **short keywords**, or **dedicated hotkeys**. Most of the time you don't need to memorize prefixes. Just type a math expression, URL, local path, or phrase and smart trigger (⚡) recognizes it on the spot. Focused tools like disk-wide file search and shell commands stay one short keyword (⌨️) away.

| Plugin | Trigger | What it does |
| :--- | :--- | :--- |
| **Calculator** (`calculator`) | ⚡ Type an expression / `= <expr>` | Evaluates math live (`Enter` copies result; `=` or `Ctrl+Enter` opens the panel) |
| **Translator** (`translator`) | ⚡ Type any text / `fy` `tr` `翻译` + space | Translates via Hare's AI model pool with `@lang` targets and dictionary layout |
| **URL Detection** (`url-detect`) | ⚡ Type a URL or domain | Recognizes full URLs and bare domains; `Enter` opens in your default browser |
| **Path Detection** (`path-detect`) | ⚡ Type a local path | Expands drive paths, `~`, `%VAR%`, and `$VAR`; `Enter` opens, `Ctrl+Enter` reveals folder |
| **File Search** (`file-search`) | ⌨️ `f <query>` | Everything-style filters, Pinyin matching, and `~` fuzzy fallback; local index by default, optional NTFS service on Windows |
| **Run in cmd** (`cmd-run`) | ⌨️ `> <command>` | Runs a command in a visible Windows console window (auto-close configurable) |

The core search pipeline is modular too: 6 data sources, 3 search engines (Standard, Nucleo, Launchy), 7 keyword optimizers (Pinyin, initials, case/symbol/version cleanup), and 2 score boosters can each be toggled or tuned under **Settings → Search Pipeline**.

## Installation

Grab the latest build for your architecture from [GitHub Releases](https://github.com/1gcat/Hare/releases/latest). **The installer is recommended on Windows** for daily use: it sets up shortcuts, the `hare://` deep link, the `hare` CLI (`PATH` optional), and the optional NTFS indexing service cleanly. Use the portable build only if you need a self-contained folder.

| Platform | Arch | Status | Packages |
| :--- | :--- | :--- | :--- |
| **Windows 10 / 11** | `x64`, `arm64` | ✅ Supported | ⭐ **Recommended**: `Hare-<ver>-windows-<arch>-setup.exe` (installer, `hare://` deep link, `hare` CLI, optional NTFS service)<br>Portable: `Hare-<ver>-windows-<arch>-portable.zip` (self-contained archive) |
| **Linux (X11 / Wayland)** | `x64`, `arm64` | 🚧 Initial | ⭐ **Recommended**: `Hare-<ver>-linux-<arch>.tar.gz` (standard build)<br>Portable: `Hare-<ver>-linux-<arch>-portable.tar.gz` (data beside binary) |
| **macOS** | — | ⏳ Not yet | Not supported yet |

> [!TIP]
> Standard builds store user data in `~/.hare/` (`%USERPROFILE%\.hare\` on Windows). Portable builds keep all data beside the executable.

## Quick Start

### Shortcuts

| Shortcut | Action |
| :--- | :--- |
| <kbd>Alt</kbd> + <kbd>Space</kbd> | Toggle search window (customizable; supports double-tap <kbd>Ctrl</kbd>) |
| <kbd>↑</kbd> <kbd>↓</kbd> / <kbd>Ctrl</kbd> + <kbd>K</kbd> <kbd>Ctrl</kbd> + <kbd>J</kbd> | Move selection |
| <kbd>Enter</kbd> | Run primary action |
| <kbd>Ctrl</kbd> + <kbd>Enter</kbd> | Reveal in folder |
| <kbd>Shift</kbd> + <kbd>Enter</kbd> | Focus running window |
| <kbd>Alt</kbd> + <kbd>Enter</kbd> | Run as administrator (UAC / `pkexec`) |
| <kbd>Ctrl</kbd> + <kbd>Shift</kbd> + <kbd>C</kbd> | Copy full path |
| <kbd>Tab</kbd> / <kbd>Shift</kbd> + <kbd>Tab</kbd> | Cycle secondary actions |
| <kbd>Esc</kbd> | Clear input, or hide when empty |

### CLI (`hare`)

`hare` talks to the running host over localhost (`127.0.0.1`) using a zero-dependency HTTP/1.1 client authenticated via `cli-token.json`, and doubles as an offline plugin dev tool:

```bash
hare                                 # Ping running host
hare query chrome                    # Search candidates from terminal
hare session                         # Show current search session state
hare config get general-config       # Inspect a component's config
hare plugins list                    # List installed third-party plugins
hare plugins logs <id>               # Tail plugin logs
hare -j query chrome                 # JSON output
```

## Plugin Ecosystem

Third-party plugins (Protocol **3.0**) run as isolated child processes over LSP-framed stdio JSON-RPC 2.0. Each plugin declares metadata and minimal `[permissions]` in `manifest.toml` (8 sensitive permissions are default-deny and audited at install time). Plugins can contribute inline results, custom `gpui-shell` QuickJS panels, zero-IPC first-candidate smart triggers (`[[plugin.matchRules]]`), or any stage of the search pipeline (`DataSource`, `ActionExecutor`, `SearchEngine`, `ScoreBooster`, `KeywordOptimizer`, `KeywordInjector`).

### Unified AI Model Pool & Dispatch

Hare includes a shared **AI Model Pool** supporting **OpenAI-compatible**, **Anthropic native**, and **Ollama native** protocols, with 14 built-in vendor and subscription plan presets plus custom endpoints. There are no rigid global defaults: every built-in feature ("Ask AI", Translator) and third-party plugin picks the exact chat or embedding model it needs.

For plugin authors, declaring `model` permission eliminates boilerplate. Plugins never store API keys, bundle vendor SDKs, or build retry logic: they render a native model picker (`WidgetHint::Model`) in settings and call the host through `host/model.list`, `host/model.info`, `host/model.chat`, `host/model.stream_chat` (with cancelable streaming), `host/model.embedding`, and `host/model.similarity`, all governed by host concurrency quotas.

### Scaffold, Validate & Pack

```bash
hare plugins new my-plugin --kind inline   # inline | panel | datasource
hare plugins validate ./my-plugin          # offline manifest, permission & i18n check
hare plugins pack ./my-plugin --build      # release build + installable .zip
```

### Plugin Docs

| Guide | Covers |
| :--- | :--- |
| [hare-plugin-api](crates/plugin-api/README.md) | Core traits, domain types, permissions, smart triggers, quick-start skeleton |
| [hare-plugin-sdk-rust](crates/plugin-sdk-rust/README.md) | Rust SDK: `PluginApp::builder()`, `HostProxy`, `MockHostProxy` tests |
| [hare-plugin-protocol](crates/plugin-protocol/README.md) | Protocol 3.0 wire spec, `plugin/*` & `host/*` RPC methods, `manifest.toml` schema |
| [plugin-template](plugin-template/README.md) | Minimal compilable 3.0 starter project |
| [inline-smart-demo](examples/plugins/inline-smart-demo/README.md) | Inline plugin with `[[plugin.matchRules]]` smart trigger |
| [panel-ui-demo](examples/plugins/panel-ui-demo/README.md) | Panel plugin with hotkey and `gpui-shell` UI scripts |

## Building from Source

Requires **Rust stable** (MSVC on Windows). Linux needs GTK3, AppIndicator, X11/XCB, Wayland, Fontconfig, and FreeType dev packages (see [.github/workflows/ci.yml](.github/workflows/ci.yml)). Optional Windows installer builds require [Inno Setup 6](https://jrsoftware.org/isinfo.php) (`iscc` on `PATH`).

```bash
git clone https://github.com/1gcat/Hare.git
cd Hare

cargo run -p hare-gpui

# Full workspace check (matches CI)
cargo fmt --all -- --check
cargo check --workspace --all-targets --all-features
cargo clippy --workspace --all-targets --all-features -- -D warnings
cargo test --workspace --all-features
cargo test -p hare-core --test host_api_exposure
```

<details>
<summary><strong>Workspace Layout</strong></summary>

<br />

| Path | Responsibility |
| :--- | :--- |
| `app/` | `hare-gpui`: `gpui-fast` search window, settings center, tray, deep links, `gpui-shell` host |
| `crates/hare-core/` | UI-independent kernel, config manager, built-in plugins, AI model pool, CLI HTTP server, locales & wiki |
| `crates/filesearch-{core,local,winfs,daemon}/` | File index engine, `crossbeam-deque` local fallback, Win32 NTFS/USN layer, `hare-fs-daemon` service |
| `crates/plugin-{api,protocol,host,sdk-rust}/` | Plugin traits, JSON-RPC 3.0 protocol, subprocess host, Rust SDK |
| `crates/platform-{windows,linux}/` | OS implementations of `PlatformServices` |
| `hare-cli/` | `hare` CLI client and offline plugin dev tools |
| `xtask/` | Release build & packaging orchestrator ([xtask/README.md](xtask/README.md)) |

Architecture boundaries and contributor conventions live in [AGENTS.md](AGENTS.md).

</details>

## Star History

<p align="center">
  <a href="https://www.star-history.com/#1gcat/Hare&Date">
    <picture>
      <source media="(prefers-color-scheme: dark)" srcset="https://api.star-history.com/svg?repos=1gcat/Hare&type=Date&theme=dark">
      <source media="(prefers-color-scheme: light)" srcset="https://api.star-history.com/svg?repos=1gcat/Hare&type=Date">
      <img alt="Star History Chart" src="https://api.star-history.com/svg?repos=1gcat/Hare&type=Date">
    </picture>
  </a>
</p>

## Acknowledgments

- **[ZeroLaunch-rs](https://github.com/ghost-him/ZeroLaunch-rs)** (`GPL-3.0-only` / `Apache-2.0`) by **ghost-him** and contributors. Hare grew out of its `refactor/gpui-kit` branch.
- **[goz](https://github.com/mustafaahci/goz)** (`MIT`, Copyright © 2026 Mustafa Ahci). Upstream foundation for `crates/filesearch-core`, `crates/filesearch-winfs`, and `crates/filesearch-daemon`.

Full third-party notices live in [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md).

## License

> [!IMPORTANT]
> **Repository-Wide Protection ([`MITNC-1.1`](LICENSE))**: Every file in this repository is governed first and foremost by the **[MIT + No Capture License (`MITNC-1.1`)](LICENSE)** (`LicenseRef-MITNC-1.1`, derived from [the-shop/mitnc](https://github.com/the-shop/mitnc)). **No license, permission, or right of any kind is granted to any Excluded Party**: any AI lab or controlled group that trains general-purpose or foundation AI models on publicly available third-party works while imposing asymmetric research restrictions or asymmetric VIP frontier gating (subject to the safe harbors, independent-user inference carve-out, and 30-day verifiable cure path in [`LICENSE`](LICENSE)).

Subject to the `MITNC-1.1` exclusion above, components keep their respective license boundaries:

| Scope | License | Notice |
| :--- | :--- | :--- |
| **Entire Repository (Primary Baseline)** | **MITNC-1.1** (`LicenseRef-MITNC-1.1`) | [LICENSE](LICENSE) |
| Core Application (`app/`, `crates/hare-core/`, `crates/platform-*`, `crates/filesearch-local/`, `hare-cli/`, `xtask/`) | **GPL-3.0-only** | [LICENSE.txt](LICENSE.txt) |
| Plugin SDK & Protocol (`crates/plugin-api/`, `crates/plugin-protocol/`, `crates/plugin-host/`, `crates/plugin-sdk-rust/`) | **Apache-2.0** | [LICENSE-APACHE](crates/plugin-api/LICENSE-APACHE) |
| NTFS File Search Core & Daemon (`crates/filesearch-core/`, `crates/filesearch-winfs/`, `crates/filesearch-daemon/`) | **MIT** | [LICENSE-MIT](crates/filesearch-core/LICENSE-MIT) |

Third-party plugins run as separate OS subprocesses over JSON-RPC 2.0 without linking host `GPL-3.0-only` code, so non-Excluded developers may license their plugins however they wish. Privacy commitments are documented in [PRIVACY.md](PRIVACY.md).

<div align="right">

[↑ Back to top](#top)

</div>
