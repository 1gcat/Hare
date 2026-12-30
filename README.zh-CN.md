<a id="top"></a>

<div align="center">

<img src="assets/logo.svg" width="96" height="96" alt="Hare logo" />

<h1>Hare（野兔）</h1>

<p><strong>用 Rust 与 <a href="https://crates.io/crates/gpui-kit">GPUI</a> 写的本地桌面启动器与文件快搜工具。</strong></p>

<p>
  <a href="README.md">English</a> · <strong>简体中文</strong>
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
  <a href="#下载安装"><img src="https://img.shields.io/badge/Platform-Windows%20%7C%20Linux-0078D4?style=flat" alt="支持平台 Windows 与 Linux" /></a>
  <a href="LICENSE"><img src="https://img.shields.io/badge/License-MITNC--1.1-D93025?style=flat" alt="License: MITNC-1.1" /></a>
  <a href="LICENSE.txt"><img src="https://img.shields.io/badge/Core-GPL--3.0--only-2563EB?style=flat" alt="核心协议: GPL-3.0-only" /></a>
  <a href="crates/plugin-api/LICENSE-APACHE"><img src="https://img.shields.io/badge/Plugin%20SDK-Apache--2.0-0EA5E9?style=flat" alt="插件 SDK: Apache-2.0" /></a>
</p>

<p>
  <a href="#项目特点">项目特点</a> ·
  <a href="#内置插件">内置插件</a> ·
  <a href="#下载安装">下载安装</a> ·
  <a href="#快速上手">快速上手</a> ·
  <a href="#插件生态与统一-ai-模型池">插件与 AI</a> ·
  <a href="#源码构建">源码构建</a> ·
  <a href="#star-趋势">Star 趋势</a> ·
  <a href="#许可证">许可证</a>
</p>

<br />

<img src="docs/images/hare-demo-zh.gif" alt="Hare 演示" width="840" />

</div>

<br />

> [!NOTE]
> Hare 起步于 [ghost-him/ZeroLaunch-rs](https://github.com/ghost-him/ZeroLaunch-rs) 的 [`refactor/gpui-kit`](https://github.com/ghost-him/ZeroLaunch-rs/tree/refactor/gpui-kit) 分支，后续已按独立架构持续重写演进，与上游在配置格式、插件协议与发行包上均不兼容。

## 项目特点

- **原生高效（`gpui-fast` + Rust）**：纯 Rust 编写，基于 `gpui-fast` 增量布局与 GPU 渲染，没有 WebView 或 Electron 进程包袱。热键秒开，输入热路径避免逐条堆分配并支持协作取消，快敲不卡顿。
- **极小资源占用**：有界图像与图标缓存、封顶的线程池、双向流式 v2 索引快照，以及文件搜索守护进程里的 `mimalloc` + OS 整页混合分配器共同压低内存峰值。设置窗关掉即销毁显存与插件脚本运行时，后台空闲时几乎不轮询唤醒 CPU。
- **多维检索能力**：同一搜索框统一搜桌面应用、微软商店（UWP）应用、浏览器书签、自定义命令/网址与内置操作。支持中文全拼与首字母、英文缩写、容错拼写、变音折叠，并带两阶段 Top-K 命中字符高亮。内置三套可切换检索引擎（默认编辑距离 + BM25 标准引擎，另含 `nucleo-matcher` 与 Launchy），叠加历史频率与查询亲和度动态排序。
- **内置高速文件检索**：不用另装 Everything，输入 `f ` 直接搜文件。默认跨平台免提权目录索引（`crossbeam-deque` 并行遍历 + `notify` 实时监听 + `globset` 排除）；Windows 可选安装 NTFS MFT/USN 守护服务（`hare-fs-daemon.exe`）实现全盘毫秒级检索，底层结合 Aho-Corasick 单趟多针扫描与跨线程 WAND 剪枝，支持 Everything 风格语法（`ext:`、`path:`、`regex:`、`file:`、`folder:`、`size:`、`dm:`、`attrib:`）、拼音匹配与零命中 / `~` 前缀紧凑模糊兜底。只索引元数据，不读文件内容。
- **本地优先与隐私可控**：配置、缓存、日志和索引全留在本机，没有遥测、广告或云同步。搜索界面与 CLI 统一过滤 Unicode Bidi 欺骗字符。只有在你主动调用在线 AI 模型、拉取书签图标或检查更新时才发外网请求，详见 [PRIVACY.md](PRIVACY.md)。
- **强扩展性与统一 AI 调度**：第三方插件走 3.0 协议子进程隔离与默认拒绝权限模型，可写行内结果、零 IPC 智能触发、`gpui-shell` 独立面板或直接接入搜索流水线；宿主自带统一 AI 模型池，供内置功能与插件共用。

## 内置插件

Hare 的插件支持**智能触发**、**短指令**与**独立快捷键**多种唤醒方式。日常不用背命令前缀，直接输入算式、网址、路径或待译词句，智能触发（⚡）会自动识别并给出对应候选项；搜全盘文件或跑命令这类专项操作，用短指令（⌨️）加空格直达。

| 插件 | 触发方式 | 作用 |
| :--- | :--- | :--- |
| **计算器** (`calculator`) | ⚡ 直接输算式 / `= <算式>` | 实时出结果，回车复制；`=` 或 `Ctrl+Enter` 进计算面板 |
| **翻译** (`translator`) | ⚡ 直接输词句 / `fy` `tr` `翻译` + 空格 | 调用模型池翻译，支持 `@语言码` 指定语种与词典排版 |
| **网址检测** (`url-detect`) | ⚡ 直接输网址或域名 | 识别完整网址和裸域名，回车用默认浏览器打开 |
| **路径检测** (`path-detect`) | ⚡ 直接输本机路径 | 支持盘符、`~`、`%VAR%` 与 `$VAR`，回车打开或 `Ctrl+Enter` 定位目录 |
| **文件搜索** (`file-search`) | ⌨️ `f <关键词>` | Everything 风格过滤、拼音与 `~` 模糊匹配；默认免提权目录索引，Windows 可选 NTFS 全盘服务 |
| **cmd 运行** (`cmd-run`) | ⌨️ `> <命令>` | Windows 下在可见控制台执行命令，可设跑完自动关窗 |

搜索核心本身也是组件化的：6 个数据源、3 个检索引擎（标准 / Nucleo / Launchy）、7 个内容处理器（拼音、首字母、符号与版本号清理等）和 2 个评分增强器，都可以在 **设置 → 搜索管道** 里单独开关和调参。

## 下载安装

到 [GitHub Releases](https://github.com/1gcat/Hare/releases/latest) 按系统架构下载最新版。**Windows 日常使用优先推荐安装版**：一步配齐快捷方式、`hare://` 深链接、`hare` CLI（可选加入 `PATH`）与可选的 NTFS 全盘搜索服务，后续覆盖升级也更省心；便携版适合免安装或 U 盘随身使用。

| 平台 | 架构 | 状态 | 发行包 |
| :--- | :--- | :--- | :--- |
| **Windows 10 / 11** | `x64`、`arm64` | ✅ 已支持 | ⭐ **推荐安装版**：`Hare-<版本>-windows-<架构>-setup.exe`（含 `hare://` 深链接、`hare` CLI 与可选 NTFS 服务）<br>便携版：`Hare-<版本>-windows-<架构>-portable.zip`（解压即用） |
| **Linux (X11 / Wayland)** | `x64`、`arm64` | 🚧 初步支持 | ⭐ **推荐标准版**：`Hare-<版本>-linux-<架构>.tar.gz`<br>便携版：`Hare-<版本>-linux-<架构>-portable.tar.gz`（数据随程序目录保存） |
| **macOS** | — | ⏳ 暂未适配 | 暂未适配 |

> [!TIP]
> 标准版数据存在 `~/.hare/`（Windows 为 `%USERPROFILE%\.hare\`），便携版数据直接保存在程序所在目录。

## 快速上手

### 常用快捷键

| 按键 | 行为 |
| :--- | :--- |
| <kbd>Alt</kbd> + <kbd>Space</kbd> | 呼出或收起搜索窗（可改键，支持双击 <kbd>Ctrl</kbd>） |
| <kbd>↑</kbd> <kbd>↓</kbd> / <kbd>Ctrl</kbd> + <kbd>K</kbd> <kbd>Ctrl</kbd> + <kbd>J</kbd> | 切换选中项 |
| <kbd>Enter</kbd> | 执行主动作 |
| <kbd>Ctrl</kbd> + <kbd>Enter</kbd> | 打开所在文件夹并定位文件 |
| <kbd>Shift</kbd> + <kbd>Enter</kbd> | 唤醒已运行窗口 |
| <kbd>Alt</kbd> + <kbd>Enter</kbd> | 管理员权限运行（UAC / `pkexec`） |
| <kbd>Ctrl</kbd> + <kbd>Shift</kbd> + <kbd>C</kbd> | 复制完整路径 |
| <kbd>Tab</kbd> / <kbd>Shift</kbd> + <kbd>Tab</kbd> | 切换次级动作 |
| <kbd>Esc</kbd> | 清空输入；输入框为空时隐藏窗口 |

### 命令行工具（`hare`）

`hare` 内置零依赖本机 HTTP/1.1 客户端，凭 `cli-token.json` 访问 `127.0.0.1` 与运行中的主程序通信，同时也自带离线插件开发命令：

```bash
hare                                 # 检查主程序是否在运行（默认 ping）
hare query chrome                    # 终端直接查候选项
hare session                         # 查看当前搜索会话状态
hare config get general-config       # 读取指定组件配置
hare plugins list                    # 列出已安装的第三方插件
hare plugins logs <id>               # 查看插件日志
hare -j query chrome                 # JSON 格式输出
```

## 插件生态与统一 AI 模型池

第三方插件（**3.0 协议**）运行在独立操作系统子进程中，经 LSP 帧 stdio JSON-RPC 2.0 与宿主通信。插件在 `manifest.toml` 声明元数据与最小 `[permissions]`，8 类高危权限默认拒绝并在安装时逐项公示确认。除行内结果、零 IPC 第一候选项智能触发（`[[plugin.matchRules]]`）与 `gpui-shell` QuickJS 自定义面板外，插件还能直接扩展整条搜索流水线（`DataSource`、`ActionExecutor`、`SearchEngine`、`ScoreBooster`、`KeywordOptimizer`、`KeywordInjector`）。

### 统一 AI 模型管理与调度

Hare 内置纯模型池，支持 **OpenAI 兼容**、**Anthropic 原生**与 **Ollama 原生**三种协议，预置 14 家主流厂商与多套餐端点，也支持自定义多实例。模型池不强绑全局默认模型，「问 AI」、内置翻译和每个第三方插件都按需从池里选自己要用的对话或向量模型。

对插件开发者来说，只要在清单里申请 `model` 权限，就不用再自己管 API Key、适配各家协议或写 HTTP 重试：设置页直接挂宿主原生模型选择器（`WidgetHint::Model`），运行时经 `host/model.list`、`host/model.info`、`host/model.chat`、`host/model.stream_chat`（支持流式推送与取消）、`host/model.embedding` 与 `host/model.similarity` 调起推理，并发配额由宿主统一管控。

### 脚手架、校验与打包

```bash
hare plugins new my-plugin --kind inline   # inline | panel | datasource
hare plugins validate ./my-plugin          # 离线检查 manifest、权限与多语言
hare plugins pack ./my-plugin --build      # Release 编译并打出可安装 .zip
```

### 插件开发文档

| 文档 | 内容 |
| :--- | :--- |
| [hare-plugin-api](crates/plugin-api/README.zh-CN.md) | 核心 trait、领域类型、权限模型、智能触发与最小骨架 |
| [hare-plugin-sdk-rust](crates/plugin-sdk-rust/README.zh-CN.md) | Rust SDK：`PluginApp::builder()`、`HostProxy`、`MockHostProxy` 单测 |
| [hare-plugin-protocol](crates/plugin-protocol/README.zh-CN.md) | 3.0 协议规范、`plugin/*` 与 `host/*` RPC 方法、`manifest.toml` Schema |
| [plugin-template](plugin-template/README.zh-CN.md) | 独立可编译的 3.0 最小插件模板 |
| [inline-smart-demo](examples/plugins/inline-smart-demo/README.zh-CN.md) | 带 `[[plugin.matchRules]]` 智能触发的行内插件示例 |
| [panel-ui-demo](examples/plugins/panel-ui-demo/README.zh-CN.md) | 带热键与 `gpui-shell` 自定义界面的面板插件示例 |

## 源码构建

需要 **Rust stable**（Windows 用 MSVC 工具链）。Linux 需安装 GTK3、AppIndicator、X11/XCB、Wayland、Fontconfig 与 FreeType 开发库（完整 `apt` 清单见 [.github/workflows/ci.yml](.github/workflows/ci.yml)）。如需打 Windows 安装包，另需 [Inno Setup 6](https://jrsoftware.org/isinfo.php)（`iscc` 位于 `PATH`）。

```bash
git clone https://github.com/1gcat/Hare.git
cd Hare

cargo run -p hare-gpui

# 全量校验（与 CI 一致）
cargo fmt --all -- --check
cargo check --workspace --all-targets --all-features
cargo clippy --workspace --all-targets --all-features -- -D warnings
cargo test --workspace --all-features
cargo test -p hare-core --test host_api_exposure
```

<details>
<summary><strong>工作区结构</strong></summary>

<br />

| 路径 | 职责 |
| :--- | :--- |
| `app/` | `hare-gpui`：`gpui-fast` 搜索窗、设置中心、托盘、深链接、`gpui-shell` 脚本宿主 |
| `crates/hare-core/` | 不依赖 UI 的后端内核、配置管理、内置插件、AI 模型池、CLI HTTP 服务、语言包与手册 |
| `crates/filesearch-{core,local,winfs,daemon}/` | 文件索引引擎、`crossbeam-deque` 本地回退、Win32 NTFS/USN 薄封装与 `hare-fs-daemon` 服务 |
| `crates/plugin-{api,protocol,host,sdk-rust}/` | 插件契约、JSON-RPC 3.0 协议、子进程宿主与 Rust SDK |
| `crates/platform-{windows,linux}/` | `PlatformServices` 的 Windows / Linux 平台实现 |
| `hare-cli/` | `hare` 命令行工具与离线插件开发命令 |
| `xtask/` | 发行版构建与打包编排（[xtask/README.md](xtask/README.md)） |

架构边界与开发规范见 [AGENTS.md](AGENTS.md)。

</details>

## Star 趋势

<p align="center">
  <a href="https://www.star-history.com/#1gcat/Hare&Date">
    <picture>
      <source media="(prefers-color-scheme: dark)" srcset="https://api.star-history.com/svg?repos=1gcat/Hare&type=Date&theme=dark">
      <source media="(prefers-color-scheme: light)" srcset="https://api.star-history.com/svg?repos=1gcat/Hare&type=Date">
      <img alt="Star History Chart" src="https://api.star-history.com/svg?repos=1gcat/Hare&type=Date">
    </picture>
  </a>
</p>

## 致谢

- **[ZeroLaunch-rs](https://github.com/ghost-him/ZeroLaunch-rs)**（`GPL-3.0-only` / `Apache-2.0`）：原作者 **ghost-him** 及贡献者，Hare 演进自其 `refactor/gpui-kit` 分支。
- **[goz](https://github.com/mustafaahci/goz)**（`MIT`，Copyright © 2026 Mustafa Ahci）：`crates/filesearch-core`、`crates/filesearch-winfs` 与 `crates/filesearch-daemon` 的上游基础。

完整的第三方开源归属见 [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md)。

## 许可证

> [!IMPORTANT]
> **整仓基础保护（[`MITNC-1.1`](LICENSE)）**：本仓库的全部内容均**首先受 [MIT + No Capture License (`MITNC-1.1`)](LICENSE) 保护**（`LicenseRef-MITNC-1.1`，源自 [the-shop/mitnc](https://github.com/the-shop/mitnc)）。**本仓库不向任何受排除方（Excluded Party）授予任何许可或权利**：即基于公开第三方作品训练通用/基础 AI 模型、并对公众实施不对称科研限制或不对称 VIP 前沿模型门禁的受控集团及其关联方、代表其行事的人员与相关服务/爬虫/管线（包含 [`LICENSE`](LICENSE) 中明示的安全港条款、独立用户临时推理例外及 30 天公开可验证整改恢复机制）。

在遵循上述 `MITNC-1.1` 排他条款的前提下，各组件继续保留原有许可证边界：

| 组件范围 | 许可证 | 协议文件 |
| :--- | :--- | :--- |
| **整个仓库（首要基础协议）** | **MITNC-1.1** (`LicenseRef-MITNC-1.1`) | [LICENSE](LICENSE) |
| 宿主主程序（`app/`、`crates/hare-core/`、`crates/platform-*`、`crates/filesearch-local/`、`hare-cli/`、`xtask/`） | **GPL-3.0-only** | [LICENSE.txt](LICENSE.txt) |
| 插件 SDK 与协议（`crates/plugin-api/`、`crates/plugin-protocol/`、`crates/plugin-host/`、`crates/plugin-sdk-rust/`） | **Apache-2.0** | [LICENSE-APACHE](crates/plugin-api/LICENSE-APACHE) |
| NTFS 文件搜索核心与守护进程（`crates/filesearch-core/`、`crates/filesearch-winfs/`、`crates/filesearch-daemon/`） | **MIT** | [LICENSE-MIT](crates/filesearch-core/LICENSE-MIT) |

第三方插件作为独立操作系统子进程通过 JSON-RPC 2.0 与宿主通信，不链接宿主 `GPL-3.0-only` 代码，非受排除方开发者可按需为插件选择开源或商业许可。隐私承诺见 [PRIVACY.md](PRIVACY.md)。

<div align="right">

[↑ 返回顶部](#top)

</div>
