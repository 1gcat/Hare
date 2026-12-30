# AGENTS.md — AI 协作指南与工程规范

Hare（野兔）是桌面快捷启动器与文件快搜工具（支持 Windows / Linux，全仓统一 Rust Edition 2024）：`app/` 是基于 `gpui-fast` 后端的原生 GPUI 宿主，`crates/hare-core` 是不依赖 UI 框架的后端核心库。

---

## 架构（Cargo Workspace）

```
app/                      → hare-gpui: GPUI 宿主（gpui-fast 后端：搜索窗、设置窗、托盘、深链接、插件 UI 脚本宿主与外壳窗口适配）
crates/plugin-api/        → hare-plugin-api: traits、数据类型、PlatformServices、PluginHost/PluginHandle（含 host-utils / mock 特性）
crates/plugin-protocol/   → hare-plugin-protocol: JSON-RPC 3.0 协议定义、manifest schema/校验、codec、展示层 Bidi/控制符净化（零 tokio 依赖）
crates/plugin-host/       → hare-plugin-host: 子进程管理、RemotePluginAdapter、双向 RPC 与可靠流式事件通道
crates/plugin-sdk-rust/   → hare-plugin-sdk-rust: 第三方 Rust 插件 SDK（PluginApp::builder / HostProxy）
crates/platform-windows/  → hare-platform-windows: Windows 平台实现 + windows_platform_services()
crates/platform-linux/    → hare-platform-linux: Linux 平台实现 + linux_platform_services()
crates/filesearch-core/   → filesearch-core: OS 无关文件索引、查询/折叠/高亮/拼音引擎、v2 流式快照与线协议
crates/filesearch-local/  → filesearch-local: 无特权本地目录扫描回退引擎（crossbeam-deque + notify）
crates/filesearch-winfs/  → filesearch-winfs: 薄 Win32 NTFS/USN/管道/服务封装层（零工作区依赖、零 serde）
crates/filesearch-daemon/ → filesearch-daemon (hare-fs-daemon): 特权 NTFS 索引守护进程（Windows，mimalloc）
crates/hare-core/         → hare-core: 内核、内置插件、配置、统一模型池、AI 助手、版本更新器、插件框架、CLI HTTP、窗口/宿主端口（无直接 Win32/OS 依赖）
hare-cli/                 → hare-cli (hare): 独立轻量 CLI（零外部 HTTP 依赖 TcpStream：ping / query / session / plugins / config）
xtask/                    → 构建编排（cargo + Inno Setup + Windows 便携 zip，与 plugin-template / examples/plugins/* 均被根 workspace exclude）
```

**依赖方向**:
- `hare-plugin-api ← {hare-plugin-protocol, hare-platform-windows, hare-platform-linux}`
- `hare-plugin-api + hare-plugin-protocol ← {hare-plugin-host, hare-plugin-sdk-rust}`（`plugin-sdk-rust` 禁止依赖 `plugin-host`；`plugin-protocol` 禁止引入 `tokio` 或图像/SVG 编解码依赖）
- `filesearch-*` 独立子域（禁止反向依赖 `hare-*`）：`filesearch-core` 与 `filesearch-winfs` 互不依赖；`filesearch-local → filesearch-core`；`filesearch-daemon → {filesearch-winfs, filesearch-core (Windows)}`
- `hare-core` 依赖 `{hare-plugin-api, hare-plugin-protocol, hare-plugin-host, filesearch-core, filesearch-local}`（Windows 下含 `filesearch-winfs`；生产依赖不含 `platform-windows`/`platform-linux` 及直接 Win32 crate，OS 能力经 `PlatformServices` 端口注入）
- `hare-cli` 依赖 `hare-plugin-protocol`（经本地 HTTP 与 `hare-core` 通信，支持离线 `plugins validate/pack/new`，不依赖 `hare-core`、`hare-plugin-host` 或 `platform-*`）
- `app (hare-gpui) → {gpui-kit, gpui-shell, hare-core, hare-plugin-api, hare-plugin-protocol, platform-windows / platform-linux}`（`app/` **不依赖** `hare-plugin-host`；`gpui-kit`/`gpui-shell` 必须 `default-features = false` 并仅启用 `gpui-fast`，严禁回引入 `gpui-pre`；平台 crate 仅在组合根构造 `PlatformServices`，视图层不直接实例化平台实现；GPUI 窗口级系统适配归 `app/src/platform/`）— 禁止反向依赖。

## 关键文件

| 类别 | 路径 |
|---|---|
| GPUI 入口与构建脚本 | `app/src/main.rs`、`app/build.rs`（嵌入 Win32 图标并同步 `icons/` 与 `locales/`） |
| 搜索窗 | `app/src/search/`（`view.rs`、`metrics.rs`、`drag.rs`、`session.rs`、`input.rs`、`exclude.rs`、`model.rs`、`translator.rs`、`render.rs`） |
| 设置窗 | `app/src/settings/`（`shell.rs`、`chrome.rs`、`form/`、`models/`、`model_picker.rs`、`appearance_preview.rs`、`plugins.rs`、`assistant.rs`、`debug.rs`、`about.rs`、`schema.rs`） |
| 外壳平台窗口适配 | `app/src/platform/`（`windows.rs`、`linux.rs`，处理 Win32 / X11 / Wayland 显隐、置顶与窗口外廓） |
| 主题、圆角与按键辅助 | `app/src/theme.rs`、`app/src/corner.rs`（G1 圆角几何与窗口外廓单一权威）、`app/src/hotkey.rs` |
| 图像缓存与内置矢量图标 | `app/src/image_cache.rs`（`BoundedImageRegistry`）、`app/src/builtin_icons.rs` |
| 插件 UI 脚本宿主 | `app/src/shell.rs`（`gpui-shell` QuickJS + `hare` HostModule，双窗不挂载 `ShellRoot`） |
| GPUI Host 端口 | `app/src/host.rs` |
| 系统托盘 | `app/src/tray.rs`（独立消息循环 + `tray-icon` 原生菜单） |
| 深链接 | `app/src/deeplink.rs`（注册 `hare://` 并写入等待表） |
| 内核装配 | `crates/hare-core/src/kernel.rs` |
| 进程级 Tokio runtime | `crates/hare-core/src/runtime.rs`（封顶 2..=4 工作线程，内核、CLI 与 GPUI 宿主共用） |
| AppState | `crates/hare-core/src/state/app_state.rs` |
| 共享配置与只读端口 | `crates/hare-core/src/core/config/`（`manager.rs`、`reader.rs`、`*_settings.rs`，内置组件即时提交 + 5s 运行态防抖落盘） |
| 跨层共享动作、命令与状态 | `crates/hare-core/src/core/action_ids.rs`、`app_command.rs`、`session_state.rs`、`update_channel.rs` |
| AI 助手 | `crates/hare-core/src/core/agent/` |
| 统一模型池与厂商预设 | `crates/hare-core/src/core/model/`（OpenAI 兼容 / Anthropic / Ollama、14 家厂商套餐预设、流式推理与模型发现） |
| 版本检查与自动更新器 | `crates/hare-core/src/updater/`（`mod.rs`、`manifest.rs`、`download.rs`：CNB/GitHub 多源竞速、流式校验下载、Windows 安装交接） |
| 内置插件与搜索引擎 | `crates/hare-core/src/builtin_plugin/`（含 `standard` / `nucleo` / `launchy` 三搜索引擎与文件搜索/翻译/计算器/命令运行等） |
| SessionDispatcher | `crates/hare-core/src/plugin_framework/session_dispatcher/` |
| 匹配高亮与展示净化 | `crates/hare-core/src/plugin_framework/highlight.rs`、`crates/plugin-protocol/src/display_sanitize.rs` |
| 插件生命周期 | `crates/hare-core/src/plugin_framework/plugin_manager.rs` |
| 插件市场 | `crates/hare-core/src/plugin_market/mod.rs`（预留模块边界） |
| CLI HTTP 服务器 | `crates/hare-core/src/cli_server/server.rs` |
| HostApi + Builder | `crates/hare-core/src/sdk.rs`（进程内唯一 `PluginHost` 实现与能力门面） |
| 内置组件注册表 | `crates/hare-core/src/plugin_framework/builtin_registry.rs` |
| Plugin Inspector | `crates/hare-core/src/plugin_framework/inspector.rs` |
| 界面语言包 | `crates/hare-core/locales/`（`en.json`、`zh-Hans.json`、`zh-Hant.json`） |
| 内置使用手册 | `crates/hare-core/assets/wiki/` |
| 图标资源 | `app/icons/`、`assets/logo.svg`、`utils/icon.svg` |
| 构建与发布 | `xtask/src/main.rs`、`installer/hare.iss`、`.github/workflows/release.yml`、`.github/scripts/` |

## 后端模块（`crates/hare-core/src/`）

```
kernel.rs           → 内核装配（HostApi/ConfigManager/PluginManager/UpdateManager、后台任务与退出清理）
runtime.rs          → 进程级 Tokio runtime（2..=4 工作线程封顶，统一 spawn / spawn_blocking / block_on）
sdk.rs              → HostApi + HostApiBuilder（impl PluginHost：持有 PlatformServices 与图标缓存/配额/存储/模型/定时器等宿主服务，并 re-export plugin-api 句柄类型）
core/               → ConfigManager, ConfigReader, 共享 *_settings.rs, action_ids.rs, app_command.rs, session_state.rs, update_channel.rs, 统一模型池 model/, 多语言 i18n/, AI 助手 agent/, Host 端口
builtin_plugin/     → 内置组件与插件实现（config / data_source / detector / executor / keyword_injector / keyword_optimizer / score_booster / search_engine / triggerable）
plugin_framework/   → SessionDispatcher (session_dispatcher/), Registry, PluginManager, 触发匹配/裁决/反馈, HostHandler, 候选与搜索管线, 两阶段 Top-K 高亮 highlight.rs, Inspector
plugin_market/      → 插件市场（预留模块边界）
cli_server/         → 本地 HTTP API 服务器（axum + Bearer token + trace_id 中间件）
state/              → AppState（聚合各管理器与运行态的组合根）
updater/            → 版本更新状态机 UpdateManager、静态 latest.json 解析与 CNB/GitHub 多源竞速（manifest.rs）、流式校验下载与 Windows 安装交接（download.rs）
window/             → 窗口位置工具函数（走 Host 端口）
utils/              → 通用工具（访问策略、合并刷新、trace_id、等待表等）
logging.rs          → 日志初始化与轮转
```

`app/` 直接调用后端库；没有 IPC 命令层。窗口、输入、渲染与用户交互归 `app/`，配置、插件、会话、更新、模型服务、持久化与平台调度归后端库。

## 目录结构与文件放置规范

```
Hare/
├── app/                                ← GPUI 宿主（gpui-fast）
│   ├── src/main.rs                     ← 应用启动、窗口、内核接线
│   ├── src/platform/                   ← Win32 / Linux (X11 & Wayland) 外壳窗口适配
│   ├── src/search/                     ← 搜索窗
│   ├── src/settings/                   ← 设置、模型池管理、插件管理、AI 助手、关于、调试检查器
│   ├── src/shell.rs                    ← gpui-shell 脚本宿主
│   ├── src/theme.rs                    ← 双层响应式主题（gpui-kit Theme + 搜索窗 SearchPalette）
│   ├── src/corner.rs                   ← 全局 G1 圆角几何与窗口外廓单一权威
│   ├── src/image_cache.rs              ← 有界 GPUI 图像资产回收注册表
│   ├── src/builtin_icons.rs            ← 内置插件主题自适应矢量图标
│   └── icons/                          ← 运行时图标资源
├── crates/
│   ├── filesearch-core/                ← OS 无关文件索引、查询/折叠/高亮引擎与线协议
│   ├── filesearch-local/               ← 本地目录回退扫描器（crossbeam-deque + notify）
│   ├── filesearch-winfs/               ← Win32 NTFS/USN/管道/服务薄封装
│   ├── filesearch-daemon/              ← 特权 NTFS 索引守护进程（hare-fs-daemon）
│   ├── plugin-api/                     ← traits、数据类型、PlatformServices、HostApi/PluginHandle 契约
│   ├── plugin-protocol/                ← JSON-RPC 3.0、manifest schema/校验、codec、展示净化
│   ├── plugin-host/                    ← 子进程、双向 RPC 与可靠流式事件通道
│   ├── plugin-sdk-rust/                ← Rust 插件 SDK
│   ├── platform-windows/               ← Windows 平台实现（windows_platform_services）
│   ├── platform-linux/                 ← Linux 平台实现（linux_platform_services）
│   └── hare-core/                      ← 后端核心库 + locales/ + assets/wiki/
├── examples/plugins/                   ← 独立第三方插件示例（被根 workspace exclude）
├── hare-cli/                           ← 独立轻量 CLI（hare）
├── installer/hare.iss                  ← Inno Setup 安装包脚本
├── plugin-template/                    ← 独立 3.0 插件模板（被根 workspace exclude）
├── xtask/                              ← Windows 构建编排（被根 workspace exclude）
└── .github/                            ← CI、双平台 Release、CNB 镜像补传与 manifest 生成脚本
```

### 新文件放置决策树

```
新增一个功能 →
├─ 需要 OS 平台服务 API？
│  └─ 是 → crates/plugin-api/src/services/ 定义 trait → platform-windows/ & platform-linux/ 实现 → PlatformServices 装配 → HostApi/PluginHandle 暴露
├─ 是跨层共享配置、运行时纯值类型或内置动作 ID？
│  └─ 是 → crates/hare-core/src/core/config/（或同域 core/<domain>/settings.rs）、core/ 或 core/action_ids.rs
├─ 是系统级配置组件（Configurable）？
│  └─ 是 → crates/hare-core/src/builtin_plugin/config/
├─ 是新的数据源/执行器/搜索引擎/触发插件/优化器？
│  └─ 是 → crates/hare-core/src/builtin_plugin/ 对应子目录
├─ 是窗口、面板、设置页、输入交互或外壳窗口平台适配？
│  └─ 是 → app/src/ 对应视图或 app/src/platform/
├─ 是插件 UI 脚本能力？
│  └─ 是 → app/src/shell.rs + hare HostModule
├─ 是构建/打包/发布逻辑？
│  └─ 是 → xtask/、installer/ 或 .github/workflows/ & .github/scripts/
└─ 其他
   └─ 放 crates/hare-core/src/utils/
```

### 内置插件与插件框架

- 每个内置插件实现 `Configurable`（配置）+ 对应领域 trait（`DataSource`、`ActionExecutor` 等），**必须**通过 `PluginHandle` 访问平台能力。
- 新增内置组件在 `builtin_plugin/` 对应目录添加 `.rs`（在目录 `mod.rs` 声明）+ `inventory::submit!` 即自动注册，无需修改 `lib.rs` 或注册表。
- `SessionDispatcher` 是运行时中枢；`plugin_manager.rs` 是第三方插件生命周期唯一入口。
- 禁止在 `plugin_framework/` 定义配置 schema 或持久化逻辑（属于 `core/`）。
- 模型接入统一走 `core/model/` 纯模型池（无全局默认模型），任意组件通过 `WidgetHint::Model` 自主选模；新增界面文案写 `crates/hare-core/locales/*.json`，插件文案由插件包提供。

## 编码设计规范

- **优雅与精简优先**：优先扩展现有抽象；在引入新模块、trait 或兼容层之前，先确认现有架构确实无法容纳需求。
- **不要过度设计**：小功能用最小实现；只有现有架构确实无法容纳需求时才扩展。
- **禁止为历史遗留加兼容层**：不为旧契约做 shim、别名、过渡字段；契约不匹配时直接修正。
- **注释只解释当前代码的作用**：描述行为、参数、返回、流程，不记录历史变更或备选方案。
- **单一权威**：每个事实只存在一次；派生值由消费方计算，不复制第二份。

---

## 实现完成后的 Cargo 全量校验（必须遵守）

### 适用范围
- 凡修改任意 Rust 源码（`.rs`）、`Cargo.toml`、`Cargo.lock`、`build.rs` 或被编译期嵌入的资源文件（如 `locales/`、`assets/wiki/`），在交付前 **MUST** 完成下方校验流程。
- 若本次任务仅修改纯文档（如 `.md`）且未影响编译或测试，可跳过 Cargo 校验，但需在最终回复中明确说明“未涉及代码改动，已跳过 Cargo 校验”。

### 标准校验流程（在仓库根目录执行）

开发过程中可使用 `cargo check -p <crate>` 或 `cargo test -p <crate>` 快速迭代，但在**最后一次代码改动完成后**，**MUST** 按顺序执行以下全量校验，确保与 CI（`.github/workflows/ci.yml`）和 pre-commit 钩子（`.husky/pre-commit`）一致：

1. **代码格式化（`rustfmt`）**
   ```bash
   cargo fmt --all
   cargo fmt --all -- --check
   ```
   确保所有 workspace crate 的格式完全符合统一规范，无未格式化差异。

2. **全量编译与类型检查（`cargo check`）**
   ```bash
   cargo check --workspace --all-targets --all-features
   ```
   覆盖全部 workspace 成员、所有目标（lib / bin / tests / examples / benches）及全部 feature 组合，避免跨 crate 破坏编译。

3. **静态分析与 Lint（`cargo clippy`）**
   ```bash
   cargo clippy --workspace --all-targets --all-features -- -D warnings
   ```
   强制**零错误、零警告**（`-D warnings`）。

4. **全量测试（`cargo test`）**
   ```bash
   cargo test --workspace --all-features
   ```
   运行所有单元测试、集成测试与文档测试（doctest），确保无回归（Linux 无头环境需使用 `xvfb-run -a cargo test --workspace --all-features`）。

### 专项场景补充校验

根据实际改动范围，命中以下场景时同步执行对应命令：

- **改动 `xtask/` 或 `installer/` 时**（`xtask` 被 root `Cargo.toml` 的 `workspace.exclude` 排除，根 workspace 命令不会覆盖它）：
  ```bash
  cargo fmt --manifest-path xtask/Cargo.toml -- --check
  cargo check --manifest-path xtask/Cargo.toml --all-targets
  cargo clippy --manifest-path xtask/Cargo.toml --all-targets -- -D warnings
  cargo test --manifest-path xtask/Cargo.toml
  ```
- **改动 `plugin-template/`、`examples/plugins/*` 或插件 SDK/协议时**（同样被 root `Cargo.toml` 排除，与 CI 保持一致）：
  ```bash
  for pkg in plugin-template examples/plugins/inline-smart-demo examples/plugins/panel-ui-demo; do
    cargo fmt --manifest-path "$pkg/Cargo.toml" -- --check
    cargo clippy --manifest-path "$pkg/Cargo.toml" --all-targets -- -D warnings
    cargo test --manifest-path "$pkg/Cargo.toml"
    cargo run -p hare-cli -- plugins validate "$pkg"
  done
  ```
- **改动 `app/Cargo.toml` 或 GPUI 依赖时**：
  ```bash
  cargo tree -p hare-gpui -i gpui
  ```
  确认输出为空，防止 `gpui-pre` 被回引入破坏纯 `gpui-fast` 单后端约束。
- **改动宿主能力或插件协议时**（涉及 `PluginHandle`、`HostApi`、`crates/plugin-api`、`crates/plugin-protocol`、`crates/plugin-host`、`crates/plugin-sdk-rust`）：
  ```bash
  cargo test -p hare-core --test host_api_exposure
  ```
  验证宿主能力暴露与权限归属审计与 CI 保持一致。
- **改动待发布 crate 的清单或打包文件列表时**（`hare-plugin-api`、`hare-plugin-protocol`、`hare-plugin-host`、`hare-plugin-sdk-rust`）：
  ```bash
  cargo package -p hare-plugin-api --allow-dirty --no-verify
  ```
- **改动搜索引擎排序或文件索引热路径时（按需基准验证）**：
  ```bash
  cargo bench -p hare-core --bench search_ranking_eval
  cargo bench -p filesearch-core --bench million_files
  ```
- **启用本地 Git 钩子**（首次克隆后执行一次，含 `pre-commit` 与 `commit-msg` commitlint）：`git config core.hooksPath .husky`

### 开发运行与打包命令

```bash
# 开发运行
cargo run -p hare-gpui

# Windows 安装包 / 便携包（需要 Inno Setup 6 的 iscc；支持 --arch x64 | arm64 | all）
cargo run --manifest-path xtask/Cargo.toml -- build-installer --arch x64
cargo run --manifest-path xtask/Cargo.toml -- build-portable --arch x64
cargo run --manifest-path xtask/Cargo.toml -- build-all --arch x64

# Linux 标准版 / 便携版二进制构建（便携版通过 portable feature 将数据目录解析到程序同目录）
cargo build -p hare-gpui -p hare-cli --release
cargo build -p hare-gpui -p hare-cli --release --features portable
```

### 执行与汇报纪律

- **禁止过期验证**：每次校验完成后如再次修改了代码，**MUST** 重新执行完整校验；禁止引用修改前的成功输出作为最终证明。
- **禁止绕过校验**：**MUST NOT** 通过随意添加 `#[allow(...)]`、`#[ignore]`、注释断言或删除既有测试来消除告警或掩盖失败。若某处确实需要抑制特定 Clippy 规则，必须限定在最小作用域并附带中文注释说明原因。
- **如实汇报结果**：交付回复中应简明列出本次实际运行的校验命令与通过情况；若因环境缺失或外部依赖导致某项无法执行/失败，**MUST** 原样报告失败命令与关键错误信息，绝不声称“校验已通过”。

---

## 从哪里开始

- **AI 约束规则** → `.agents/RULES.md`（常驻）+ `.agents/rules/`（条件触发规则，涵盖 `gpui-fast`、圆角系统、模型服务、配置三层、第三方插件等）
- **可复用操作技能** → `.agents/skills/`（`code-review`、`bump-version`、`gpui-kit`、`gpui-kit-design-guides`、`plugin-real-verify`、`summarize-changes` 等）
- **第三方插件开发** → `crates/plugin-api/README.md`（[中文](crates/plugin-api/README.zh-CN.md)）、`crates/plugin-protocol/README.md`、`crates/plugin-sdk-rust/README.md`、`plugin-template/`、`examples/plugins/`
- **构建与发布** → `xtask/README.md`、`installer/hare.iss`、`.github/workflows/release.yml`、`.github/workflows/sync-cnb.yml`

## CodeGraph

仓库根存在 `.codegraph/` 时，定位或理解代码优先用 CodeGraph：MCP `codegraph_explore`，或 shell `codegraph explore "<symbols or question>"` / `codegraph node <symbol-or-file>`。不要先用 grep/read 重建它已索引的信息。
