<a id="top"></a>

<div align="center">

<img src="assets/logo.svg" width="96" height="96" alt="Hare logo" />

<h1>Hare（野兔）</h1>

<p><strong>轻快、原生、本地优先 — 基于 Rust 与 <a href="https://crates.io/crates/gpui-kit">GPUI</a> 打造的键盘启动器与即时检索工具。</strong></p>

<p>
  <a href="README.md">English</a> · <strong>简体中文</strong>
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
  <a href="#平台支持"><img src="https://img.shields.io/badge/Platform-Windows%20%7C%20Linux-0078D4?style=flat" alt="支持平台 Windows 与 Linux" /></a>
  <a href="LICENSE"><img src="https://img.shields.io/badge/License-MITNC--1.1-D93025?style=flat" alt="License: MITNC-1.1" /></a>
  <a href="LICENSE.txt"><img src="https://img.shields.io/badge/Core-GPL--3.0--only-2563EB?style=flat" alt="核心协议: GPL-3.0-only" /></a>
  <a href="crates/plugin-api/LICENSE-APACHE"><img src="https://img.shields.io/badge/Plugin%20SDK-Apache--2.0-0EA5E9?style=flat" alt="插件 SDK: Apache-2.0" /></a>
</p>

<p>
  <a href="#核心特性">核心特性</a> ·
  <a href="#平台支持">平台支持</a> ·
  <a href="#下载安装">下载安装</a> ·
  <a href="#快速上手">快速上手</a> ·
  <a href="#插件生态">插件生态</a> ·
  <a href="#源码构建">源码构建</a> ·
  <a href="#star-趋势">Star 趋势</a> ·
  <a href="#许可证">许可证</a>
</p>

<br />

<img src="docs/images/hare-demo-zh.gif" alt="Hare 演示" width="840" />

</div>

<br />

> [!NOTE]
> Hare 脱胎于 [ghost-him/ZeroLaunch-rs](https://github.com/ghost-him/ZeroLaunch-rs) 的 [`refactor/gpui-kit`](https://github.com/ghost-him/ZeroLaunch-rs/tree/refactor/gpui-kit) 分支。在此基础上，Hare 进行了大量破坏性架构重构与独立演进——涵盖原生 GPUI 交互与平台抽象重构、零外部依赖的内置 NTFS / 本地文件搜索引擎、具备默认拒绝权限与第一候选项智能触发的 3.0 插件平台，以及统一的多提供商 AI 模型管理中心。因此，Hare 作为独立分支持续演进，与上游的配置格式、插件协议及发行渠道均不再兼容。

---

## 核心特性

- **原生 GPUI 桌面宿主** — 纯 Rust GPU 加速渲染，无 WebView / Electron 进程开销，搜索窗、设置中心与插件面板均由 GPUI 驱动。
- **模糊与中文拼音检索** — 结合编辑距离、BM25、子串匹配、全拼与首字母缩写，并按使用频率与近期习惯动态排序。
- **统一快捷入口** — 在同一输入框检索并打开桌面应用、微软商店（UWP）应用、浏览器书签、自定义命令、自定义网址、本机路径与文件。
- **智能触发工具与内置文件搜索** — 内置计算器、AI 翻译与网址/路径检测默认支持第一候选项智能识别、随输即用，并配合短指令驱动的命令执行（`> `）与文件搜索（`f `）。文件搜索默认以无特权目录扫描（`jwalk` + `notify`）开箱即用；Windows 下可选安装 NTFS MFT/USN 服务（`hare-fs-daemon.exe`）实现全盘文件名与路径毫秒级索引（绝不读取文件内容）。
- **统一 AI 模型管理** — 支持多实例 OpenAI 兼容与 Ollama 提供商及全局默认对话/向量模型，供内置 AI 助手（「问 AI」）、翻译、语义搜索与第三方插件共享复用。
- **进程隔离插件平台** — 第三方插件以独立子进程通过 JSON-RPC 2.0（**3.0 协议**）通信，具备默认拒绝声明式权限模型与 `gpui-shell` 隔离界面运行时。
- **本地优先与隐私保护** — 配置、缓存与索引全部留存本机，无遥测与数据上传，详见 [PRIVACY.md](PRIVACY.md)。

---

## 平台支持

| 平台 | 架构 | 支持状态 | 说明 |
| :--- | :--- | :--- | :--- |
| **Windows** | `x64`、`arm64` | ✅ 已适配 | Windows 10 / 11；完整功能，支持可选 NTFS MFT/USN 文件索引服务（`hare-fs-daemon.exe`） |
| **Linux** | `x64`、`arm64` | 🚧 初步适配 | X11 / Wayland；支持无特权本地目录文件搜索（`jwalk` + `notify`） |
| **macOS** | — | ⏳ 暂未适配 | 暂未适配 |

---

## 下载安装

从 [GitHub Releases](https://github.com/1gcat/Hare/releases/latest) 下载对应平台与架构的最新发行包：

| 平台 | 发行包 | 说明 |
| :--- | :--- | :--- |
| Windows (`x64` / `arm64`) | `Hare-<版本>-windows-<架构>-setup.exe` | Inno Setup 安装包，含快捷方式、`hare://` 深链接注册、可选 NTFS 文件搜索服务及 `hare` CLI（`bin\hare.exe`，可选自动加入系统 `PATH`） |
| Windows (`x64` / `arm64`) | `Hare-<版本>-windows-<架构>-portable.zip` | 便携包，内含 `Hare_<架构>.exe`、`hare-fs-daemon.exe` 与便携版 `hare.exe` |
| Linux (`x64` / `arm64`) | `Hare-<版本>-linux-<架构>.tar.gz` | 标准版压缩包，含 `hare-gpui`、`hare` CLI、图标与语言包 |
| Linux (`x64` / `arm64`) | `Hare-<版本>-linux-<架构>-portable.tar.gz` | 便携版压缩包，数据保存在程序同目录 |

> [!TIP]
> **数据目录**：标准版写入 `~/.hare/`（Windows 为 `%USERPROFILE%\.hare\`），便携版写入可执行文件所在目录。

---

## 快速上手

### 常用快捷键

| 按键 | 行为 |
| :--- | :--- |
| <kbd>Alt</kbd> + <kbd>Space</kbd> | 唤出或收起搜索窗（可在设置中修改，支持双击 <kbd>Ctrl</kbd>） |
| <kbd>↑</kbd> <kbd>↓</kbd> / <kbd>Ctrl</kbd> + <kbd>K</kbd> <kbd>Ctrl</kbd> + <kbd>J</kbd> | 切换选中项 |
| <kbd>Enter</kbd> | 执行默认动作 |
| <kbd>Ctrl</kbd> + <kbd>Enter</kbd> | 打开所在文件夹 / 定位文件 |
| <kbd>Shift</kbd> + <kbd>Enter</kbd> | 唤醒已运行窗口 |
| <kbd>Alt</kbd> + <kbd>Enter</kbd> | 以管理员权限运行（Windows / Linux `pkexec`） |
| <kbd>Ctrl</kbd> + <kbd>Shift</kbd> + <kbd>C</kbd> | 复制完整路径 |
| <kbd>Tab</kbd> / <kbd>Shift</kbd> + <kbd>Tab</kbd> | 切换次级动作 |
| <kbd>Esc</kbd> | 清空输入；输入框为空时隐藏窗口 |

### 命令行客户端（`hare`）

`hare` 通过本机 `127.0.0.1` HTTP 接口（鉴权令牌位于数据目录 `cli-token.json`）与运行中的主程序通信，并内置离线插件开发工具：

```bash
hare                                 # 检查主程序是否在运行（默认 ping）
hare query chrome                    # 检索候选项
hare session                         # 查看当前搜索会话状态
hare config get general-config       # 读取指定配置组件当前值
hare config set general-config '{"is_debug_mode":true}'
hare plugins list                    # 列出已安装的第三方插件
hare plugins logs <id>               # 查看插件最近日志
hare -j query chrome                 # 以 JSON 格式输出
```

---

## 插件生态

Hare 第三方插件平台（**3.0 协议**）采用独立子进程隔离架构，通过 LSP 帧 stdio JSON-RPC 2.0 与宿主通信。插件在 `manifest.toml` 中声明元数据与最小 `[permissions]`，支持行内结果、自定义 `gpui-shell` 面板界面、零 IPC 第一候选项智能触发（`[[plugin.matchRules]]`）以及完整搜索流水线扩展（`DataSource`、`ActionExecutor`、`SearchEngine`、`ScoreBooster`、`KeywordOptimizer`、`KeywordInjector`）。

### 脚手架、校验与打包

```bash
hare plugins new my-plugin --kind inline   # 生成 3.0 脚手架（inline | panel | datasource）
hare plugins validate ./my-plugin          # 离线校验 manifest.toml、权限、路径安全与 i18n
hare plugins pack ./my-plugin --build      # 自动编译 Release 产物并打包为可安装 .zip
```

### 插件开发文档

| 文档 | 内容 |
| :--- | :--- |
| [hare-plugin-api](crates/plugin-api/README.zh-CN.md) | 核心 trait、领域类型、声明式权限模型、智能触发与最小插件骨架 |
| [hare-plugin-sdk-rust](crates/plugin-sdk-rust/README.zh-CN.md) | 官方 Rust SDK：`PluginApp::builder()`、`HostProxy`、`MockHostProxy` 并行单测与 CLI 工作流 |
| [hare-plugin-protocol](crates/plugin-protocol/README.zh-CN.md) | 3.0 协议规范：LSP 帧格式、`plugin/*` 与 `host/*` 方法、错误码与 `manifest.toml` Schema |
| [plugin-template](plugin-template/README.zh-CN.md) | 独立可编译的 3.0 最小插件工程模板 |
| [inline-smart-demo](examples/plugins/inline-smart-demo/README.zh-CN.md) | 行内插件参考示例：演示 `[[plugin.matchRules]]` 智能触发与 `HostError` 匹配 |
| [panel-ui-demo](examples/plugins/panel-ui-demo/README.zh-CN.md) | 面板插件参考示例：演示窗内热键与 `gpui-shell` 自定义面板/设置页脚本 |

---

## 源码构建

### 环境要求

- **Rust stable**（Windows 使用 MSVC 工具链）。
- **Windows 安装包打包**（可选）：[Inno Setup 6](https://jrsoftware.org/isinfo.php)（`iscc` 需位于 `PATH`）。
- **Linux**：GTK3、AppIndicator、X11/XCB、Wayland、Fontconfig 与 FreeType 开发库（完整 `apt` 清单见 [.github/workflows/ci.yml](.github/workflows/ci.yml)）。

### 运行与提交前校验

```bash
git clone https://github.com/1gcat/Hare.git
cd Hare

# 启用仓库内置 Git 钩子（可选，首次克隆后执行一次）
git config core.hooksPath .husky

# 运行开发版
cargo run -p hare-gpui

# 工作区全量校验（xtask 与独立插件示例校验见 AGENTS.md / ci.yml）
cargo fmt --all -- --check
cargo check --workspace --all-targets --all-features
cargo clippy --workspace --all-targets --all-features -- -D warnings
cargo test --workspace --all-features
cargo test -p hare-core --test host_api_exposure
```

<details>
<summary><strong>工作区结构</strong>（点击展开）</summary>

<br />

| 路径 | 职责 |
| :--- | :--- |
| `app/` | `hare-gpui`：GPUI 搜索窗、设置中心、托盘、深链接、`gpui-shell` 插件宿主 |
| `crates/hare-core/` | `hare-core`：不依赖 UI 框架的后端内核、配置管理、内置插件、AI 模型中心、CLI HTTP 服务、语言包与手册 |
| `crates/filesearch-{core,local,winfs,daemon}/` | 内置文件搜索索引、本地目录扫描回退、Win32 NTFS/USN 薄封装与 `hare-fs-daemon` 守护进程 |
| `crates/plugin-{api,protocol,host,sdk-rust}/` | 插件契约、JSON-RPC 3.0 协议、子进程宿主与 Rust SDK |
| `crates/platform-{windows,linux}/` | `PlatformServices` 的 Windows / Linux 平台实现 |
| `hare-cli/` | `hare`：命令行客户端与离线插件开发工具 |
| `xtask/` | 发行版编译与打包编排工具，详见 [xtask/README.md](xtask/README.md) |

架构边界与开发规范见 [AGENTS.md](AGENTS.md)。

</details>

---

## Star 趋势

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

## 致谢与引用

Hare 的实现得益于开源社区的诸多优秀项目，谨此特别致谢：

- **[ZeroLaunch-rs](https://github.com/ghost-him/ZeroLaunch-rs)**（`GPL-3.0-only` / `Apache-2.0`）— 感谢原作者 **ghost-him** 及社区贡献者，Hare 演进自其 `refactor/gpui-kit` 分支。
- **[goz](https://github.com/mustafaahci/goz)**（`MIT`，Copyright © 2026 Mustafa Ahci）— `crates/filesearch-core`、`crates/filesearch-winfs` 与 `crates/filesearch-daemon` 移植并改造自该项目。

完整的上游版权声明与第三方开源依赖归属详见 [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md)。

---

## 许可证

> [!IMPORTANT]
> **整仓基础保护（[`MITNC-1.1`](LICENSE)）**：本仓库的全部内容——包括任意源代码、文档、文案、提示词、资源、配置与元数据——均**首先受 [MIT + No Capture License (`MITNC-1.1`)](LICENSE) 保护**（`LicenseRef-MITNC-1.1`，源自 [the-shop/mitnc](https://github.com/the-shop/mitnc)）。**本仓库不向任何受排除方（Excluded Party）授予任何许可或权利**——即基于公开第三方作品训练通用/基础 AI 模型、并对公众实施不对称科研限制或不对称 VIP 前沿模型门禁的受控集团及其关联方、代表其行事的人员与相关服务/爬虫/管线（包含 [`LICENSE`](LICENSE) 中明示的安全港条款、独立用户临时推理例外及 30 天公开可验证整改恢复机制）。

在遵循上述整仓 `MITNC-1.1` 排他条款的前提下，各组件按边界细分适用对应许可证并完整保留上游版权声明：

| 组件范围 | 许可证 | 协议文件 |
| :--- | :--- | :--- |
| **整个仓库（首要基础协议）** | **MITNC-1.1** (`LicenseRef-MITNC-1.1`) | [LICENSE](LICENSE) |
| 宿主主程序（`app/`、`crates/hare-core/`、`crates/platform-*`、`crates/filesearch-local/`、`hare-cli/`、`xtask/`） | **GPL-3.0-only** | [LICENSE.txt](LICENSE.txt) |
| 插件 SDK 与协议（`crates/plugin-api/`、`crates/plugin-protocol/`、`crates/plugin-host/`、`crates/plugin-sdk-rust/`） | **Apache-2.0** | [LICENSE-APACHE](crates/plugin-api/LICENSE-APACHE) |
| NTFS 文件搜索核心与守护进程（`crates/filesearch-core/`、`crates/filesearch-winfs/`、`crates/filesearch-daemon/`） | **MIT** | [LICENSE-MIT](crates/filesearch-core/LICENSE-MIT) |

- **插件许可证边界**：第三方插件作为独立操作系统子进程通过公开文档化的 JSON-RPC 2.0 协议与宿主通信，不链接宿主 `GPL-3.0-only` 代码，非受排除方开发者可按需为自己的插件选择开源或商业许可。
- **隐私政策**：本地优先与隐私保护承诺详见 [PRIVACY.md](PRIVACY.md)。

<div align="right">

[↑ 返回顶部](#top)

</div>
