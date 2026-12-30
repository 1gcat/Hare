---
description: 第三方插件运行时规范：子进程 JSON-RPC 3.0 架构、权限与配额、Manifest 校验、生命周期、RemoteComponent、CLI 与 gpui-shell 插件 UI
condition: "plugin/initialize|plugin/get_components|RemoteComponent|remote_component|gpui-shell|HostModule|ScriptView|Content-Length|JSON-RPC|PluginHostManager|host_handler|plugin_installer|inspect_package|install_plugin|manifest"
scope:
  - tool:read(crates/plugin-protocol/**)
  - tool:edit(crates/plugin-protocol/**)
  - tool:write(crates/plugin-protocol/**)
  - tool:read(crates/plugin-host/**)
  - tool:edit(crates/plugin-host/**)
  - tool:write(crates/plugin-host/**)
  - tool:read(crates/plugin-sdk-rust/**)
  - tool:edit(crates/plugin-sdk-rust/**)
  - tool:write(crates/plugin-sdk-rust/**)
  - tool:read(crates/hare-core/src/plugin_framework/**)
  - tool:edit(crates/hare-core/src/plugin_framework/**)
  - tool:write(crates/hare-core/src/plugin_framework/**)
  - tool:read(crates/hare-core/src/cli_server/**)
  - tool:edit(crates/hare-core/src/cli_server/**)
  - tool:write(crates/hare-core/src/cli_server/**)
  - tool:read(hare-cli/**)
  - tool:edit(hare-cli/**)
  - tool:write(hare-cli/**)
  - tool:read(crates/plugin-api/src/plugin/**)
  - tool:edit(crates/plugin-api/src/plugin/**)
  - tool:write(crates/plugin-api/src/plugin/**)
  - tool:read(crates/plugin-api/src/host/**)
  - tool:edit(crates/plugin-api/src/host/**)
  - tool:write(crates/plugin-api/src/host/**)
  - tool:read(app/src/shell.rs)
  - tool:edit(app/src/shell.rs)
  - tool:write(app/src/shell.rs)
  - tool:read(app/src/search/**)
  - tool:edit(app/src/search/**)
  - tool:write(app/src/search/**)
  - tool:read(app/src/settings/**)
  - tool:edit(app/src/settings/**)
  - tool:write(app/src/settings/**)
  - tool:read(plugin-template/**)
  - tool:read(examples/plugins/**)
---

# 第三方插件运行时规范（3.0）

## 架构与许可证边界

第三方插件以**独立操作系统子进程 + stdio JSON-RPC 2.0（`PROTOCOL_VERSION = "3.0"`）**运行：
- **许可证边界**：整仓首要基础协议为 **MITNC-1.1**（`LICENSE`）；在其排他条款下，SDK 四件套（`hare-plugin-api`、`hare-plugin-protocol`、`hare-plugin-host`、`hare-plugin-sdk-rust`）及官方向导模板 `plugin-template/`、示例 `examples/plugins/*` 采用 **Apache-2.0**；宿主应用（`hare-gpui` / `crates/hare-core`）采用 **GPL-3.0-only**（`LICENSE.txt`）。独立子进程 + 文档化 JSON-RPC 协议隔离两者的链接与发布边界。
- **宿主侧入口**集中在 `crates/hare-core/src/plugin_framework/`：
  - `plugin_manager.rs` — 第三方插件生命周期管理（加载、禁用跳过/按需启停、覆盖升级回滚、卸载、发现、崩溃恢复、触发 `Inspector::invalidate_cache()`）
  - `host_handler.rs` — 反向 RPC 路由：校验 `[permissions].allow` 权限与配额后分发到 `PluginHandle`
  - `plugin_installer.rs` — 安全安装/暂存/三重 Zip Bomb 限制与 `.backup-*` 事务回滚

## 协议规范（3.0）

- **传输帧**：LSP 风格 `Content-Length: N\r\n\r\n{json}`，UTF-8，实现在 `crates/plugin-protocol/src/codec.rs`（`MAX_FRAME_SIZE = 16 MiB`；`FrameHeaderParser` 强制帧头单行有界、拒绝超长/畸形帧）。
- **并发与取消**：`JsonRpcClient` 与 SDK `runtime.rs` 采用单读/单写任务 + 热路径/常规双并发池，禁止同步锁阻塞读循环；支持双向 `$/cancelRequest` 取消在途任务。
- **握手**：`plugin/initialize`（下发 `protocolVersion`/`pluginId`/`dataDir`/`logDir`/`locale`）只返回 `protocolVersion`（仅比对 major 版本）；组件列表经 `plugin/get_components` 与 `manifest.toml` `[components].provides` 严格双射校验；插件级元数据一律由宿主从 manifest 构造。
- **错误码**：JSON-RPC 2.0 标准码 + Hare 扩展码 `-32000..-32007`（`-32004 PERMISSION_DENIED`、`-32005 QUOTA_EXCEEDED`、`-32006 REQUEST_CANCELLED`、`-32007 CACHE_VERSION_MISMATCH`）与 `-32100..-32104` 模型错误码。
- **3.0 流水线协议优化**：
  - `SearchEngine` / `ScoreBooster` 使用轻量化不可变 `CandidateIndex`（剥离大图标字段），由宿主通过 `plugin/sync_candidates`（每片 2,000 条）预同步，热路径 `calculate_scores` / `booster_*` 仅传 `cacheVersion + query` 并由 `TriggerCircuitBreaker` 提供连续超时熔断保护；缺失版本返回 `-32007` 触发自动补发；远端 `NaN`/非有限分数在宿主演算前过滤。
  - `KeywordOptimizer` / `KeywordInjector` 走 `plugin/keyword_optimize_batch` / `plugin/keyword_inject_batch`（每批 256 条），单个分片失败或超时时降级为空结果列表而不中断其余优化器或候选处理。

## Manifest 校验与安装安全

1. `plugin.id` 符合反向域名正则（`<= 128` 字符），`version` 为合法 SemVer，`supportedOs` 校验合法。
2. `[components].provides` 非空且在允许集合内；**仅当包含 `"plugin"` 时**强制要求 `mode`、`triggerKeywords`、`priority`，纯组件插件可省略（默认为 `inline` / `[]` / `100`）。
3. `runtime.command` 必须是包内相对路径（拒绝绝对路径、`..`、冒号/ADS、Windows 保留名、符号链接），`startupTimeout` 钳位 `1..=30`s，`maxRestart` 钳位 `<= 10`。
4. `[[plugin.matchRules]]` 上限 16 条、`pattern` 正则 ≤ 1 MiB、`maxLength` 钳位 ≤ 4096、`Over.minLength >= 2`、哨兵防滥抢；精判 `plugin/match_candidate` 外层截止 40ms（内层 80ms + `$/cancelRequest`），连续 3 次超时触发熔断冷却。
5. Zip / 安装器与离线 `hare plugins validate` 共享上限：单文件 ≤ 64 MiB、总解压 ≤ 256 MiB、条目数 ≤ 2,000、图标 ≤ 1 MiB、`i18n/*.json` ≤ 64 KiB 且嵌套深度 ≤ 16；安装期仅在弹窗确认后原子迁入，覆盖升级失败从 `.backup-*` 自动回滚。

## 权限模型与配额（Default-Deny）

- **默认拒绝高危权限**：`[permissions].allow` 仅允许 8 个 `PluginPermission` 键：`shell`、`elevation`、`model`、`clipboard`、`window`、`apps`、`events`、`path_external`。`host_handler.rs` 所有 53 个 `host/*` 方法必须显式归类至“24 个高危权限方法（归属 8 类 `PluginPermission`）”或“29 个默认开放基础能力白名单”（含 `host/model.stream_chat` 归 `Model`、`host/model.stream_cancel` 归默认开放白名单，且流式推理经 `PluginEventSink::notify_reliable` 可靠事件通道推送 `plugin/model.stream_chunk`），由 `crates/hare-core/tests/host_api_exposure.rs` 静态回归门禁审计。
- **`icon.override_cache`**：仅内置组件可用，禁止暴露到 `methods::host`。
- **配额限制**：单插件活跃定时器 ≤ 32（最小间隔 ≥ 100ms）、每事件族订阅 ≤ 16、通知令牌桶突发 3 条 / 5 秒回充 1 条、磁盘配额 256 MiB、并发模型调用 ≤ 4。

## 子进程生命周期

- **启动与事务屏障**：`spawn` → 握手 → 组件发现 → `PluginLoaded` 携带确认回执注入 `PM → CM → SD` → `plugin/init`。`init()` 失败/超时标记 `Error`（不进崩溃重启循环）。
- **禁用与唤醒**：配置 `plugins.<id>.enabled = false` 时冷启动直接跳过并呈 `Disabled` 态；运行中停用优雅停机，重开按需拉起；离线卸载同步清理 `component_ids` 配置。
- **健康与进程树清理**：崩溃即先解注册旧组件；指数退避重拉（1s → 2s → 4s → 8s，上限 30s），连续健康运行 5 分钟清零重启计数；Windows Job Object / Unix `setsid` 进程组（子进程退出瞬间级联清理孤儿孙进程组）确保宿主退出/强杀不留孤儿进程。
- **优雅关闭**：发送 `plugin/shutdown`（触发组件 `Configurable::shutdown()` 与 `PluginAppBuilder::on_shutdown` 钩子）→ 关闭 stdin EOF → 超时后 Job/句柄强杀兜底。
- **日志与追踪**：SDK 启动期重定向 fd 1 保护协议帧；`tracing` 写 stderr（宿主收集到 `plugin-logs/<plugin-id>.log`），WARN/ERROR 经有界 256 通道转发为 `host/log`；可通过 `HARE_PLUGIN_LOG` / `RUST_LOG` 控制级别。

## `Configurable` 与 `RemoteComponent`

- `Configurable` 全面异步（`#[async_trait]`）：`apply_settings`、`validate_settings`、`execute_config_action`、`on_enabled_changed`、`shutdown` 统一 `.await` 调用对应 `plugin/*` RPC；`RemoteComponent` 覆写 `commit_policy()` 为 `CommitPolicy::Staged`（内置组件默认 `CommitPolicy::ImmediateAllowed`）。

## SDK 与可测性（`hare-plugin-sdk-rust`）

- 推荐入口：`PluginApp::builder()`，支持只注册单一/多个流水线组件而无需空 `Plugin` 样板。
- `host()` 返回强类型 `HostProxy` 与结构化 `HostError`。
- 测试使用 `features = ["mock"]` 下的 `MockHostProxy` + `with_host` 与无状态 `ctx.t_key(key)`（或 `set_plugin_id_for_test`），支持并行 `#[tokio::test]`。

## CLI 与插件 UI（`gpui-shell`）

- `hare-cli`：HTTP 接口保持常规查询/配置契约，`--tail N` 上限 500；纯离线子命令 `hare plugins validate/pack/new`（`pack --build` 支持先构建再打包）在不启动宿主时独立校验/打包/生成 3.0 脚手架（目录校验与打包跳过根级 `target/` 与 `.git/`）。
- `app/src/shell.rs`：按 `(plugin_id, Surface)` 创建完全隔离的 `ShellRuntime`；双窗**不挂载** `gpui_shell::ShellRoot`（`hare.toast` 经宿主路由至 `gpui-kit` 通知层），关闭设置窗时同步回收插件 UI 脚本运行时；`gpui-shell.json` 禁止非空 `dependencies`；`hare` HostModule 严格按 `Panel`/`Settings` 界面与自身 `plugin_id` 鉴权（资源读取上限 1 MiB，`toast` 上限 512 字符，JSON 整数精度保真）；数据变更须调用 `ScriptView::refresh`。

## Crate 依赖约束

- `plugin-protocol` **只**依赖 `plugin-api` + serde/serde_json/thiserror/toml/semver/regex（**禁止**引入 `tokio` 或图像编解码重量级依赖）
- `plugin-host` 依赖 `plugin-api` + `plugin-protocol`（**禁止**直接依赖 `crates/hare-core`）
- `plugin-sdk-rust` 依赖 `plugin-api` + `plugin-protocol`（**禁止**依赖 `plugin-host`）
- 根 `Cargo.toml` 在 `[workspace.dependencies]` 声明 `hare-plugin-sdk-rust`，且在 `[workspace].exclude` 中排除 `plugin-template` 与各 `examples/plugins/*` 示例工程，确保它们作为独立 Cargo 项目编译验证。
