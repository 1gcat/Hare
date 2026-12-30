# 架构原则

> 本文件是 code-review skill **Agent 4a（架构结构）与 4b（架构行为）**的核心审查依据。
> 所有原则均从既有代码与 `.agents/RULES.md` 实证提炼（**固化既有**），而非理想化设计。
> 当原则与代码冲突时：原则仍合理 → 改代码（A 类）；原则已过时 → 更新本文件（B 类）。

## P1 职责驱动的代码放置

**规则**：代码该放在哪个 crate / 模块，由它承担的职责决定。每个 crate / 目录有明确的职责边界，跨边界放置即为违规。

### 项目放置约定（实证提炼）

| 代码类别 | 必须放在 | 不可放在 | 依据 |
|---------|---------|---------|------|
| GPUI 窗口、面板、设置视图、外壳平台适配 | `app/src/`（`search/`、`settings/`、`platform/`、`host.rs`、`tray.rs`、`deeplink.rs`、`theme.rs`、`corner.rs`、`image_cache.rs`、`builtin_icons.rs`、`hotkey.rs`） | `crates/hare-core/` | AGENTS.md、`.agents/RULES.md` |
| 插件 UI 脚本宿主（`gpui-shell` + `hare` HostModule） | `app/src/shell.rs` | `crates/hare-core/`、视图层分散实现 | AGENTS.md、`third-party-plugin.md` |
| 平台 API trait 与共享类型 | `crates/plugin-api/src/services/<capability>/`、`platform/services.rs` | `crates/hare-core/`、具体平台 crate | `add-platform-capability.md` |
| OS 平台实现（Windows / Linux） | `crates/platform-windows/`、`crates/platform-linux/`（工厂注入 `PlatformServices`） | `core/`、`builtin_plugin/`、`plugin_framework/`、`utils/` | `add-platform-capability.md` |
| 插件跨进程协议与 Manifest schema | `crates/plugin-protocol/`（Apache-2.0，轻量无 tokio） | `crates/hare-core/`、`crates/plugin-host/` | `third-party-plugin.md` |
| 子进程管理、RemotePluginAdapter、双向 RPC | `crates/plugin-host/`（Apache-2.0） | `crates/plugin-sdk-rust/`、`core/` | `third-party-plugin.md` |
| 第三方插件 Rust SDK | `crates/plugin-sdk-rust/`（Apache-2.0） | 依赖 `plugin-host` 或 `hare-core` | `third-party-plugin.md` |
| 文件搜索子域（OS 无关索引 / 本地回退 / Win32 薄封装 / 特权守护进程） | `crates/filesearch-core/`、`filesearch-local/`、`filesearch-winfs/`、`filesearch-daemon/` | 反向依赖 `hare-*`；或在 `filesearch-winfs` 解析记录载荷 | Cargo.toml、AGENTS.md |
| 配置三层（运行时类型 / 存储 Settings + 转换函数） | 运行时类型：`core/` 或 `plugin-api/src/services/`；存储 Settings + 转换函数：`core/config/`、`core/<domain>/settings.rs` 或 `builtin_plugin/config/` | `plugin_framework/`（框架不含配置 schema 或持久化） | `config-data-flow.md`、AGENTS.md |
| 插件框架类型（`SessionDispatcher`、`PluginManager`、Pipeline、Registry、Inspector） | `crates/hare-core/src/plugin_framework/` | `core/`、`builtin_plugin/` | AGENTS.md |
| 内置插件实现（DataSource/Executor/Optimizer/Injector/SearchEngine/ScoreBooster/Triggerable/Config） | `crates/hare-core/src/builtin_plugin/` | `plugin_framework/`（框架不含具体实现） | AGENTS.md |
| 版本检查与自动更新器（`UpdateManager`、静态 `latest.json` 多源竞速、流式校验下载与 Windows 安装交接） | `crates/hare-core/src/updater/`（运行时通道枚举 `UpdateChannel` 归 `core/update_channel.rs`） | `app/` 视图层直接发更新 HTTP 或拉起安装程序 | AGENTS.md |
| 独立轻量 CLI 工具（HTTP 客户端 + 离线 `validate/pack/new`） | `hare-cli/` | 依赖 `hare-core` 或 `plugin-host` | `third-party-plugin.md` |
| 通用工具函数 | `crates/hare-core/src/utils/` | 业务模块重复造轮子（且 `utils/` 禁止承载平台服务实现） | AGENTS.md |
| 构建编排与安装包 | `xtask/`、`installer/` | 根 workspace 业务 crate | AGENTS.md |

**许可证边界**：整仓首要基础协议为 **MITNC-1.1**（`LICENSE`）；在其排他条款下，SDK 四件套（`hare-plugin-api`、`hare-plugin-protocol`、`hare-plugin-host`、`hare-plugin-sdk-rust`）及 `plugin-template/`、`examples/plugins/*` 采用 **Apache-2.0**；宿主主程序与回退索引（`hare-gpui`、`hare-core`、`hare-cli`、`platform-*`、`filesearch-local`、`xtask`）采用 **GPL-3.0-only**（`LICENSE.txt`）；`filesearch-core`/`filesearch-winfs`/`filesearch-daemon` 采用 **MIT**。禁止反向依赖破坏许可证边界。

**检查方式**：LLM 按上表逐条核对变更文件的放置；新增 crate/struct/函数必须归类到对应模块。

## P2 类型的职责边界 = 使用范围

**原则**：一个类型的**定义位置编码了它的职责**，职责决定了**使用范围**。类型不可越出其职责对应的范围被使用。同时遵循 `.agents/RULES.md`「数据流纪律」与 `projection-single-source.md`：只有买到边界能力（脱敏裁剪、semver 隔离、协议版本隔离、入口白名单）时才定义投影/DTO，禁止无意义的隧道层复制。

### 判定方法论

对变更中涉及的**每个**类型（struct / enum / trait），按以下四步判断：

**第一步：确定类型的职责**

- 它定义在哪个 crate / 模块 / 层级？（定义位置 = 职责的编码）
- 它的命名暗示什么职责？（`*Payload` / `*Response` / `*Frame` / `*Dto` 暗示边界类型；`*Manager` / `*Dispatcher` / `*Pipeline` 暗示领域类型；`*Info` / `*Snapshot` 暗示投影类型）
- 它如何被使用？（`#[derive(Serialize)]` 且服务于插件协议 / CLI HTTP / filesearch 管道 = 边界；内部逻辑传递 = 领域）

**第二步：分类**

- **边界类型** — 存在目的是跨越系统边界（插件 JSON-RPC 3.0、CLI HTTP、`filesearch-core::proto` 命名管道、`gpui-shell` `HostModule` 桥接、磁盘配置文件格式）
  - 应定义在：边界层（`crates/plugin-protocol/`、`crates/filesearch-core/src/proto/`、`cli_server/`、`app/src/shell.rs`、配置存储模块）
  - 允许使用：仅在该边界层及直接适配处
  - 禁止：泄漏到无关内部模块（例如协议请求/响应 DTO 被 `core/`、`builtin_plugin/`、`state/` 引用或存入字段）

- **领域类型** — 代表内部业务逻辑与状态
  - 应定义在：领域层（`core/`、`plugin_framework/`）
  - 允许使用：同层或更高层的内部模块
  - 禁止：未经边界转换直接暴露跨进程协议，或携带 `#[derive(Serialize, Deserialize)]` 混充存储类型（配置运行时类型见 `config-data-flow.md`）

- **共享/契约类型** — 跨层复用的基础类型（错误类型、平台契约、`PluginHandle`、`Candidate`、`CliToken` 等）
  - 应定义在：需要它的最低层（`plugin-api`、`utils/`、`core/`）
  - 允许使用：所有更高层
  - 禁止：定义在高层却被低层引用（同时也是 P3 违规）

**第三步：检查实际使用是否越出范围**

- 边界类型出现在内部模块 → **向内泄漏**（违规）
- 领域类型直接跨边界传输未经转换 → **向外泄漏**（违规）
- 投影类型复制权威查询/组装逻辑或做无能力购买的 1:1 字段搬运 → **隧道层 / 影子副本**（违规，见 `projection-single-source.md`）
- 类型定义在高层却用于低层 → **反向依赖**（同时是 P3 违规）

**第四步：错误类型的特殊处理**

- 内部错误留在内部，边界错误留在边界（如 `JsonRpcError` / `HostError` / CLI HTTP 错误响应）
- 转换发生在边界层（通过 `From` impl）
- 内部模块不可依赖跨进程协议或 CLI 边界错误类型

### 既有实例参考（方法论的应用样本）

| 类型 | 职责 | 分类 | 允许范围 | 违规示例 |
|------|------|------|---------|---------|
| 插件 JSON-RPC 请求/响应 | JSON-RPC 3.0 边界 | 边界类型 | `plugin-protocol/` + `plugin-host/` + `plugin-sdk-rust/` | 被 `core/` 直接引用 |
| `filesearch_core::proto::*` | 命名管道线协议 | 边界类型 | `filesearch-core::proto` + `filesearch-daemon` + `file_search/backend.rs` | 泄漏到 `core/` 或 `plugin_framework/` |
| `SessionDispatcherError` | 会话域内部错误 | 领域类型 | 会话域及入口边界转换处 | 泄漏到其他职责域作通用错误 |
| `CliToken` | CLI 鉴权令牌 | 共享类型 | `core/`（L2） | 定义在 `cli_server/`（L5）被 `state/`（L4）引用 = 反向依赖 |
| `PluginInfo` | 插件行投影 | 投影类型 | `plugin_framework` + 展示/CLI 边界 | 在视图层或命令层另写一套拼装逻辑 |

**检查方式**：LLM 按四步方法论对变更中所有类型（含新增）独立判断（P2 无独立脚本，依赖方向部分由 P3 脚本兜底）。

## P3 编译期层级与依赖方向

**规则**：crate 级依赖与 `crates/hare-core/src/` 内部 `use crate::X` 中，被依赖方的层级必须 **≤** 调用方层级，且不得触犯跨子域禁止边。高层可用低层，低层不可用高层。

### Workspace Crate 层级表（由 `check-deps-direction.sh` 确定性检查）

| 层级 | Plugin / Core 主轴 | FileSearch 独立子域（禁止依赖 `hare-*`） | 关键约束 |
|------|--------------------|------------------------------------------|---------|
| L1 | `hare-plugin-api` | `filesearch-core`、`filesearch-winfs` | `filesearch-core` 与 `filesearch-winfs` 互不依赖 |
| L2 | `hare-plugin-protocol`、`hare-platform-windows`、`hare-platform-linux` | `filesearch-local`、`filesearch-daemon` | `plugin-protocol` 禁止引入 `tokio`/图像编解码；`filesearch-local` 仅依赖 `filesearch-core` |
| L3 | `hare-plugin-host`、`hare-plugin-sdk-rust` | — | `plugin-sdk-rust` 禁止依赖 `plugin-host`；`plugin-host` 仅允许在 `dev-dependencies` 引用 `plugin-sdk-rust`（fixture） |
| L4 | `hare-core`、`hare-cli` | — | `hare-core` 生产依赖禁止依赖 `hare-platform-windows`/`hare-platform-linux`/Win32 crate（OS 能力经 `PlatformServices` 注入，仅 `dev-dependencies` 允许）；`hare-cli` 禁止依赖 `hare-core` / `plugin-host` |
| L5 | `hare-gpui`（`app/`） | — | 禁止依赖 `hare-plugin-host`；`gpui-kit`/`gpui-shell` 必须 `default-features = false` 并仅启用 `gpui-fast`（严禁回引入 `gpui-pre`）；仅通过后端库与平台工厂装配，不引入反向依赖 |

> 独立排除包 `plugin-template` 与 `examples/plugins/*` 仅允许依赖公开 SDK（`hare-plugin-api`、`hare-plugin-sdk-rust`），禁止依赖 `hare-plugin-host`、`hare-core`、`hare-gpui`。

### 后端内部模块层级表（`crates/hare-core/src/`，实证提炼）

| 层级 | 模块 | 职责 | 实际内部依赖 |
|------|------|------|-------------|
| L0 | `utils`、`logging`、`runtime` | 通用基础与进程级 Tokio runtime | 零 `use crate::` |
| L1 | `sdk.rs` | `HostApi` 实现 `PluginHost` 契约与平台转发 | → `runtime`（L0） |
| L2 | `core` | 领域核心（`ConfigManager`、`Configurable`、`Host`、`AppCommand`、`agent`、`model`、`i18n`） | → `runtime`、`utils`（L0） |
| L3 | `plugin_framework` | 框架层（`SessionDispatcher`、`PluginManager`、Pipeline、Registry、HostHandler、Inspector） | → `core`、`sdk`、`runtime`、`utils` |
| L3 | `window` | 窗口位置计算与持久化工具（经 `Host` 端口） | → `core`、`sdk`、`utils` |
| L4 | `builtin_plugin` | 内置插件与内置配置组件实现 | → `core`、`plugin_framework`、`sdk`、`runtime`、`logging`、`utils` |
| L4 | `state` | 组合根（聚合所有 manager 实例的 `AppState`） | → `core`、`plugin_framework`、`sdk`、`updater`、`utils` |
| L4 | `updater` | 版本更新器（`UpdateManager`、静态 `latest.json` 与 CNB/GitHub 多源竞速、流式校验下载、Windows 安装交接） | → `core`、`state`（测试另引用 `sdk`、`runtime`） |
| L4 | `plugin_market` | 插件市场（预留模块边界，按设计复用 `PluginManager`） | 当前零依赖 |
| L5 | `cli_server` | 本地 HTTP API 入口层（axum） | → `state` + 下层 |
| L6 | `kernel`、`lib` | 编排层（启动装配、生命周期清理、后台任务） | → 各下层 |

### 层级判定原理与特例

**层级 = 你依赖的最高层模块 + 1。**

- **`state`（L4）作为组合根**，允许引用 L3 的多个模块；但 L3 模块不可反向引用 `state`。
- **`kernel`（L6）作为编排层**，允许引用各层做装配；但被装配的模块不可反向引用 `kernel`。
- **`#[cfg(test)]` 跨层引用**：脚本将生产代码违规报为 `[FAIL]`，将测试内集成验证引用报为 `[WARN]`，避免掩盖生产违规。

### 已知既有状态

当前生产代码**零已知层级违规**（仅 4 处 `#[cfg(test)]` 跨层集成测试告警：`core/agent/mod.rs`、`core/agent/service.rs`、`core/agent/tools/propose_settings.rs`、`core/model/mod.rs`）。若脚本在生产代码报 `[FAIL]`，均应按阻塞级新违规处理。

**检查方式**：`scripts/check-deps-direction.sh` 确定性检查（覆盖 workspace 13 个 crate + 独立插件包 + `crates/hare-core/src/` 内部层级）。

## P4 运行时职责域解耦

**规则**：三个**核心职责域**之间，**类型级 `use` 允许向下**（如 `session_dispatcher` 导入 `ConfigEvent` 类型），但**运行时状态变更/跨域写操作必须走事件通道 / 管道 / 回调**，禁止通过互相持有引用直接写对方状态。

> 注意：P3 管的是**编译期类型依赖方向**；P4 管的是**运行时行为耦合**。两者是不同维度，不可混为一谈。

### 三大核心职责域

| 职责域 | 所在模块 | 职责 | 期望运行时交互方式 |
|--------|---------|------|-------------------|
| **ConfigManager**（配置生命周期） | `core/config` | `strip_transient` → 校验 → 写入 → 持久化（失败回滚）→ `on_settings_changed` → 广播 `ConfigEvent` | 发布 `ConfigEvent`；监听 `PluginRuntimeEvent` |
| **SessionDispatcher**（查询路由） | `plugin_framework/session_dispatcher` | 搜索/插件模式分发、候选缓存、智能触发仲裁、执行路由 | 监听 `ConfigEvent` 重建管道与刷新热路径快照；**不直接改写** `ConfigManager` 状态 |
| **PluginManager**（插件进程生命周期） | `plugin_framework/plugin_manager` | 加载/卸载/安装回滚/禁用启停/崩溃重启第三方插件 | 发布 `PluginRuntimeEvent`（含事务 `PluginLoadAck`）；**不直接改写** `ConfigManager` 状态 |

### 解耦链路（目标模型，见 `plugin-system.md`）

```
PluginManager ──PluginRuntimeEvent──▶ ConfigManager ──ConfigEvent──▶ SessionDispatcher
   (发布)                              (监听+同步注册)               (监听+重建管道)
```

三个域**两两不直接执行跨域写调用**。`CandidatePipeline` / `SearchPipeline` 是动态生成的管道对象，不算独立职责域。

### 允许 vs 禁止

| 场景 | 判定 |
|------|------|
| `session_dispatcher/`（如 `session_dispatcher/pipeline.rs`）内 `use crate::core::config::ConfigEvent`（导入事件类型） | ✅ 允许（类型级向下） |
| `session_dispatcher/`（如 `session_dispatcher/pipeline.rs`）内 `config_manager.apply_settings(...)` / `set_enabled(...)` / `unregister(...)` | ❌ 禁止（运行时直连改写职责域） |
| `plugin_framework/plugin_manager.rs` 持有 `Arc<ConfigManager>` 字段并直接写配置/注销组件 | ❌ 禁止（违背 `plugin-system.md` 双通道解耦契约；若仅需只读查询应经只读快照接口或由上层传入） |
| `cli_server/routes/` 或 `kernel.rs` 内同时编排 `config_manager` / `plugin_manager` / `session_dispatcher` | ✅ 允许（入口/编排层协调，不是职责域互调） |

**检查方式**：LLM 结合 grep（`config_manager` / `session_dispatcher` / `plugin_manager` 在彼此模块内的字段持有与方法调用）审查运行时调用语义，区分「入口编排」与「职责域直连」。

## P5 通信方式随关系而定

**规则**：模块间的关系决定允许的通信方式，不可错用。

| 关系 | 允许的通信方式 | 禁止 |
|------|--------------|------|
| 跨层（高 → 低） | 直接方法调用、类型导入 | — |
| 同职责域内（如 `core/config` 内部子模块） | 直接调用 | — |
| 同级不同职责域（`ConfigManager` ↔ `SessionDispatcher` ↔ `PluginManager`） | 事件通道（`PluginRuntimeEvent` / `ConfigEvent`）、管道、回调 | 直接互持引用做跨域写调用（见 P4） |
| 跨进程：宿主 ↔ 第三方插件 | stdio JSON-RPC 2.0（`PROTOCOL_VERSION = "3.0"`，`plugin-protocol` 定义） | 直接函数调用、共享内存、未审计的旁路协议 |
| 跨进程：`hare-core` ↔ `hare-fs-daemon` | 硬化命名管道二进制帧协议（`filesearch-core::proto`） | 绕过 Fail-Closed SID 校验或直接解析裸 Win32 字节 |
| 跨进程：`hare-cli` ↔ `hare-core` | 本地 HTTP API（`cli_server`，携带 `CliToken` 与 `x-trace-id`） | CLI 直接链接 `hare-core` 或读内部文件绕过鉴权 |
| 同进程：GPUI 宿主 ↔ 后端库 | Rust 类型直接调用 + `Host` 端口（事件广播） | 复制 DTO、另建序列化层、视图层直接操作平台/文件/进程 |
| 同进程：GPUI 宿主 ↔ 插件 UI 脚本（`gpui-shell`） | 按 `(plugin_id, Surface)` 隔离的 `ShellRuntime` + 受控 `hare` `HostModule` | 暴露未鉴权宿主能力、挂载冲突的 `ShellRoot` |

**检查方式**：LLM 按关系表判断变更中引入的调用方式是否匹配关系类型。

## P6 接口复用优先于新增

**规则**：新功能应优先由一批设计良好的**既有接口组合**完成，而非每个功能新增一个并行接口。新增抽象必须有充分理由，且遵守 `.agents/RULES.md`「数据流纪律（每一跳必须购买能力、单一写者、声明即传输、派生不复制）」。

### 既有核心抽象（必须优先沿用）

| 抽象 | 位置 | 用途 |
|------|------|------|
| `PluginHandle` / `PluginHost` | `crates/plugin-api/src/host/` | 内置插件访问宿主能力的统一三层入口（经 `HostApi` 转发 `PlatformServices`） |
| `PlatformServices` | `crates/plugin-api/src/platform/` | OS 平台服务的统一端口（Windows / Linux 工厂装配） |
| `Host` trait | `crates/hare-core/src/core/host.rs` | 内核面向 UI 外壳的唯一窗口/托盘/事件端口（`GpuiHost` / `NoopHost`） |
| `ExecutorRegistry` | `plugin_framework/executor_registry.rs` | 按 `(TargetType, action_id)` 路由执行器 |
| `CandidatePipeline` | `plugin_framework/candidate_pipeline.rs` | 候选采集 + 关键词优化/注入链 |
| `SearchPipeline` / `CandidateIndex` | `plugin_framework/search_pipeline.rs`、`plugin-api` | 版本化不可变候选索引 + 搜索引擎 + ScoreBooster 链 |
| `intent_arbiter`（`arbitrate_results`）/ `trigger_matcher`（`resolve_trigger_candidates`） | `plugin_framework/` | 通用搜索与声明式智能触发（`match_rules`）仲裁 |
| `Configurable` / `ConfigAction` | `crates/plugin-api/src/config/`、`core/config/` | 异步配置生命周期（`strip_transient` → validate → apply → persist（失败回滚）→ `on_settings_changed` → 广播 `ConfigEvent`）、提交策略 `CommitPolicy`（内置默认 `ImmediateAllowed`、远端 `Staged`）与配置前测试动作 |
| `ModelManager` / `ModelService` | `core/model/`、`crates/plugin-api/src/services/model/` | 统一纯模型池与多协议（OpenAI 兼容 / Anthropic / Ollama）路由、流式推理与远端模型发现 |
| `UpdateManager` | `crates/hare-core/src/updater/` | 版本检查与自动更新状态机（静态 `latest.json` 多源竞速、流式校验下载与安装交接） |
| `inventory::submit!` / `builtin_registry` | `builtin_plugin/`、`plugin_framework/builtin_registry.rs` | 8 类内置组件编译期自动注册 |
| `PluginApp::builder()` / `HostProxy` | `crates/plugin-sdk-rust` | 3.0 第三方插件（含纯组件插件）统一装配与强类型宿主调用 |
| `filesearch-core::proto` / `QueryEngine` | `crates/filesearch-core` | 文件搜索索引查询引擎与守护进程二进制线协议契约 |
| 事件通道（`PluginRuntimeEvent` / `ConfigEvent`） | `core/config/event.rs` | 职责域解耦 |

### 违规信号

- 新增与 `ExecutorRegistry`、`CandidatePipeline`、`SearchPipeline`、`PlatformServices`、`Host` 平行的机制
- 新增 trait 仅有一个实现者且无明确扩展计划
- 绕过 `PluginHandle` / `PlatformServices` 在 `hare-core` 中直接调 Win32 / OS API
- 引入 `.agents/RULES.md` 所列 8 大反模式之一：**隧道层、双重声明、影子副本、猜测翻译、中途有损表示、补偿同步、兼容夹层、拓扑镜像**

**检查方式**：LLM 判断变更是否新增了与上表平行的抽象，或引入了无能力购买的中间层。

## 审查优先级

当多个原则同时触发时，按以下优先级报告。P1/P2/P3 由 Agent 4a 主审，P4/P5/P6 由 Agent 4b 主审：

1. **P3 编译期层级与跨子域依赖违规**（反向依赖 / 禁止边）— 阻塞，脚本确定性（4a）
2. **P2 类型职责边界违规**（向内泄漏 / 向外泄漏 / 错误类型越界 / 无能力投影隧道层）— 阻塞，LLM 方法论判断（4a）
3. **P4 运行时职责域直连**（跨域写状态）— 阻塞，LLM + grep 语义复核（4b）
4. **P1 代码放置错误**（含平台代码泄漏到核心库、视图层承载业务逻辑）— 高，LLM（4a）
5. **P6 绕过既有抽象** — 高，LLM（4b）
6. **P5 通信方式错配** — 中，LLM（4b）

P3 由 `scripts/check-deps-direction.sh` 确定性覆盖；P1、P2、P4、P5、P6 由 LLM 按方法论独立判断。P3 脚本结论优先于 LLM 判断——LLM 不得静默覆盖脚本的违规报告，若经源码核实认为脚本误判，必须保留脚本输出并明确说明复核过程。
