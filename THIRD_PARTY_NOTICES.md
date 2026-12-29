# Third-Party Notices

This document provides copyright and license notices for upstream projects and third-party software components bundled with or incorporated into **Hare** (`Hare.exe`, `Hare_*.exe`, `hare-fs-daemon.exe`, `hare.exe` on Windows; `hare-gpui` and `hare` on Linux).

---

## Upstream & Derived Projects

### `ghost-him/ZeroLaunch-rs`

- **Source:** https://github.com/ghost-him/ZeroLaunch-rs
- **License:** GPL-3.0-only (core application), Apache-2.0 (plugin SDK crates)
- **Usage:** Hare is forked and developed from `ZeroLaunch-rs`. The legacy Tauri/WebView shell has been completely removed in favor of a native GPUI desktop host, and the project has been rebranded and continued independently under the same license terms.

### `mustafaahci/goz`

- **Source:** https://github.com/mustafaahci/goz
- **Copyright:** Copyright (c) 2026 Mustafa Ahci
- **License:** MIT License
- **Usage:** `crates/filesearch-core`, `crates/filesearch-winfs`, and `crates/filesearch-daemon` (`hare-fs-daemon.exe`) are ported and adapted from `mustafaahci/goz` (per-crate `LICENSE-MIT` files are also preserved in the source repository).

```text
MIT License

Copyright (c) 2026 Mustafa Ahci

Permission is hereby granted, free of charge, to any person obtaining a copy
of this software and associated documentation files (the "Software"), to deal
in the Software without restriction, including without limitation the rights
to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
copies of the Software, and to permit persons to whom the Software is
furnished to do so, subject to the following conditions:

The above copyright notice and this permission notice shall be included in all
copies or substantial portions of the Software.

THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
SOFTWARE.
```

---

## Core Application & UI Dependencies

| Crate | License | Repository | Attribution / Notes |
|---|---|---|---|
| `gpui-fast` (`0.1`) | `Apache-2.0` | https://github.com/longbridge/gpui-fast | Longbridge — High-performance fork of Zed Industries' GPUI with retained subtrees, incremental layout, and GPU scroll layers |
| `gpui-kit` (`1.2`) / `gpui-shell` (`1.2`) | `Apache-2.0` | https://github.com/longbridge/gpui-kit | Longbridge — GPUI component library and sandboxed plugin UI script runtime |
| `quickjs-jit` (`0.15`) | `MIT` | https://github.com/longbridge/rquickjs | QuickJS JavaScript engine bindings used by `gpui-shell` |
| `tokio` (`1`) / `axum` (`0.8`) | `MIT` | https://github.com/tokio-rs/tokio | Async runtime and local HTTP CLI server (`axum`) |
| `reqwest` (`0.13`) / `rustls` (`0.23`) | `MIT OR Apache-2.0` / `Apache-2.0 OR ISC OR MIT` | https://github.com/seanmonstar/reqwest | Pure-Rust HTTP client and TLS stack (`rustls`) |
| `async-openai` (`0.43`) / `ollama-rs` (`0.3`) | `MIT` | https://github.com/64bit/async-openai | OpenAI-compatible and Ollama (`https://github.com/pepperoni21/ollama-rs`) AI provider clients |
| `tray-icon` (`0.26`) / `muda` (`0.21`) / `global-hotkey` (`0.11`) | `MIT OR Apache-2.0` | https://github.com/tauri-apps/tray-icon | System tray icon, native menu (`muda`), and global hotkey registration |
| `rfd` (`0.18`) | `MIT` | https://github.com/PolyMeilex/rfd | Native file & folder dialogs |
| `resvg` (`0.49`) / `tiny-skia` (`0.12`) | `Apache-2.0 OR MIT` / `BSD-3-Clause` | https://github.com/linebender/resvg | SVG icon rasterization and 2D rendering |
| `arboard` (`3.7`) | `MIT OR Apache-2.0` | https://github.com/1Password/arboard | Cross-platform clipboard integration |
| `notify` (`9`) | `CC0-1.0` | https://github.com/notify-rs/notify | Cross-platform filesystem watcher |
| `zip` (`9`) | `MIT` | https://github.com/zip-rs/zip2 | Plugin package and portable archive compression |
| `serde` (`1`) | `MIT OR Apache-2.0` | https://github.com/serde-rs/serde | Serialization / deserialization framework |
| `windows` (`0.101`) / `uiautomation` (`0.26`) | `MIT OR Apache-2.0` / `Apache-2.0` | https://github.com/microsoft/windows-rs | Win32 API bindings and Windows UI Automation (`https://github.com/leexgone/uiautomation-rs`) |

---

## Rust Crates Introduced for Built-In File Search

| Crate | License | Repository | Attribution / Notes |
|---|---|---|---|
| `zerocopy` (`0.8`) | `BSD-2-Clause OR Apache-2.0 OR MIT` | https://github.com/google/zerocopy | Zero-copy NTFS/USN binary structure parsing |
| `memchr` (`2.8`) | `Unlicense OR MIT` | https://github.com/BurntSushi/memchr | Andrew Gallant, bluss — SIMD byte-slice search |
| `hashbrown` (`0.17`) | `MIT OR Apache-2.0` | https://github.com/rust-lang/hashbrown | Amanieu d'Antras — Raw-table index storage |
| `rustc-hash` (`2`) | `Apache-2.0 OR MIT` | https://github.com/rust-lang/rustc-hash | The Rust Project Developers — `FxHashMap` / `FxHashSet` |
| `smallvec` (`2`) | `MIT` | https://github.com/smallvec/smallvec | The SmallVec & Servo Project Developers — Inline small vectors |
| `unicode-normalization` (`0.1`) | `(MIT OR Apache-2.0) AND Unicode-3.0` | https://github.com/unicode-rs/unicode-normalization | kwantam, Manish Goregaokar — Unicode NFC/NFD folding (`diacritics:`) |
| `regex-syntax` (`0.8`) | `MIT OR Apache-2.0` | https://github.com/rust-lang/regex | The Rust Project Developers, Andrew Gallant — Regex AST literal extraction |
| `zstd` (`0.14`) | `MIT` | https://github.com/gyscos/zstd-rs | Alexandre Bury — Rust bindings for Zstandard (`BSD-3-Clause` / `GPL-2.0` dual-licensed C library) |
| `windows-sys` (`0.101`) | `MIT OR Apache-2.0` | https://github.com/microsoft/windows-rs | Microsoft — Win32 NTFS/USN, Security DACL, Known Folders, and Shell FFI bindings |
| `windows-service` (`0.8`) | `MIT OR Apache-2.0` | https://github.com/mullvad/windows-service-rs | Mullvad VPN — Windows Service Control Manager integration |
| `mimalloc` (`3.7`) / `libmimalloc-sys` (`3.7`) | `MIT` | https://github.com/microsoft/mimalloc | Microsoft Research — Official Rust bindings and global allocator for Microsoft `mimalloc` |
| `clap` (`4`) | `MIT OR Apache-2.0` | https://github.com/clap-rs/clap | Command-line argument parsing (`hare-fs-daemon.exe` / `hare-cli` / `xtask`) |
| `bincode-next` (`3`) | `MIT OR Apache-2.0` | https://github.com/Apich-Organization/bincode | Compact binary framing and snapshot serialization |
| `jwalk` (`0.9`) | `MIT` | https://github.com/Byron/jwalk | Jesse Grosjean, Sebastian Thiel — Parallel directory tree walker (`filesearch-local`) |

---

For full license texts of individual crates, please refer to the upstream repositories listed above, the repository-wide `LICENSE` (`MITNC-1.1`), and `LICENSE.txt` (`GPL-3.0-only` for Hare's core application).
