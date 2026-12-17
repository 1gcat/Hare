# hare-plugin-protocol

[English](README.md) | **简体中文**

Hare 第三方插件 **3.0** 协议（JSON-RPC 2.0 over LSP-framed stdio）的权威定义、消息体与 Manifest Schema。

## Crate 组成

- **`PROTOCOL_VERSION`** (`lib.rs`)：当前为 `"3.0"`；宿主与插件在 `plugin/initialize` 握手时仅校验 **major 版本一致**，同 major 内允许通过新增可选字段与方法向前演进。
- **消息载荷** (`messages.rs`)：全部 `plugin/*`、`host/*`、`$/cancelRequest` 与单向事件推送的参数/响应结构体。
- **方法常量** (`methods.rs`)：`methods::plugin`、`methods::host`、`methods::event`、`methods::notify`、`methods::cancel`。
- **Manifest Schema** (`manifest.rs`)：`manifest.toml` 反序列化模型、反向域名 `PLUGIN_ID_RE` 与 `[permissions]` (`PluginPermission`) 定义。
- **校验与打包约束** (`validate.rs` / `package.rs`)：共享的清单结构与插件 ID 校验（`validate_manifest_structure`、`validate_plugin_id`）、归档路径安全校验与包体大小上限常量。
- **错误码** (`error.rs`)：JSON-RPC 2.0 标准错误码与 Hare 扩展错误码。
- **编码与帧传输** (`codec.rs` / `jsonrpc.rs`)：有界帧头解析器 `FrameHeaderParser`、`MAX_FRAME_SIZE`（16 MiB）、`encode_frame_checked` 与日志脱敏摘要。

---

## 传输帧格式

```text
Content-Length: 123\r\n
\r\n
{"jsonrpc":"2.0","id":1,"method":"plugin/query","params":{...}}
```

- 默认单帧最大字节 `MAX_FRAME_SIZE = 16 MiB`；帧头累计总长度上限为 `MAX_HEADER_SIZE = 512 B`（超出立即判定为畸形帧并断开）。
- 通信为全双工：宿主与插件均可并发发起请求，并用独立读/写任务避免同步阻塞死锁。
- 插件进程标准输出（fd 1）仅承载协议帧；日志写入 `stderr`（宿主采集至 `plugin-logs/<plugin-id>.log`）或通过 `host/log` 单向 Notification 上报。

---

## 握手与生命周期语义

1. 宿主启动插件子进程后发送 `plugin/initialize`（下发 `protocolVersion`、`hostVersion`、`pluginId`、`dataDir`、`logDir`、`locale`）。插件返回的 `InitializeResult` **仅含** `protocolVersion`。
2. 宿主随后调用 `plugin/get_components` 拉取插件进程实现的组件列表（每个组件对应一份 `ComponentCore` 身份），并校验与 `manifest.toml` 的 `[components].provides` 严格双射匹配。插件级元数据（`name`、`version`、`mode`、`triggerKeywords`、`hotkey`、`matchRules`、`[permissions]`、`[ui]`、`[icon]`）全部由宿主直接从 `manifest.toml` 构造，协议不存在 `plugin/get_metadata`。
3. 宿主依次拉取各组件的 schema / 初始配置 / 配置动作 / 默认启用状态 / `plugin/interaction_policy` / `plugin/keyword_optimizer_info`，全部就绪并注册完毕后在事务屏障内调用 `plugin/init`。
4. 组件启用状态变化时发送 `plugin/on_enabled_changed`；宿主退出或插件优雅关闭前发送 `plugin/shutdown`（超时期限由宿主控制，随后关闭 stdin EOF 并在需要时通过 Job Object / 进程组清理残余进程树）。

---

## 协议方法命名空间

### 1. `plugin/*`（宿主 → 插件请求，30 个标准方法）

| 分组 | 方法常量 | 说明 |
| --- | --- | --- |
| 握手与发现 | `plugin/initialize`、`plugin/get_components` | 协议 major 协商与组件发现 |
| 配置与生命周期 | `plugin/get_settings_schema`、`plugin/get_settings`、`plugin/apply_settings`、`plugin/validate_settings`、`plugin/config_actions`、`plugin/execute_config_action`、`plugin/get_default_enabled`、`plugin/on_enabled_changed`、`plugin/shutdown` | 全组件统一配置与启停/关停钩子 |
| Plugin 主能力 | `plugin/init`、`plugin/query`、`plugin/execute_action`、`plugin/interaction_policy`、`plugin/match_query`、`plugin/match_candidate` | 会话查询、面板交互策略与第一候选项精判（40ms 截止） |
| DataSource / Executor | `plugin/fetch_candidates`、`plugin/supported_target_types`、`plugin/supported_actions`、`plugin/executor_execute` | 候选采集与通用目标执行 |
| SearchEngine / ScoreBooster (3.0) | `plugin/sync_candidates`、`plugin/calculate_scores`、`plugin/booster_boost`、`plugin/booster_record` | 按 `2,000` 条分片同步轻量 `CandidateIndex`，热路径仅传 `cacheVersion + query` |
| KeywordOptimizer / Injector | `plugin/keyword_optimizer_info`、`plugin/keyword_optimize`、`plugin/keyword_optimize_batch`、`plugin/keyword_inject`、`plugin/keyword_inject_batch` | 词条优化与注入；3.0 新增 256 条/批的批量 RPC |

### 2. 请求取消（双向 Notification）

- **`$/cancelRequest`**（`methods::cancel::CANCEL_REQUEST`）：参数 `CancelRequestParams { id: RequestId }`。超时或前端新查询覆盖旧查询时下发，插件运行时会中止对应的在途 `tokio` 任务。

### 3. `host/*`（插件 → 宿主反向请求，51 个标准方法）

按风险模型划分为两大类（宿主 `host_handler.rs` 穷尽审计覆盖）：

- **默认开放基础能力（29 个方法）**：
  - 日志/通知：`host/log`（Notification/Request）、`host/notify`（受令牌桶限流：突发 3 条，每 5 秒回充 1 条）
  - 图标：`host/icon.get`、`host/icon.extract`、`host/icon.refresh`（**不包含**内置专用的 `override_icon_cache`）、`host/app.icon_path`
  - 宿主状态与参数辅助：`host/i18n.get_locale`、`host/theme.get`、`host/theme.get_system`、`host/platform.capabilities`、`host/sdk_config.update`、`host/parameter.count_user`、`host/parameter.has_system`
  - 插件隔离存储：`host/resource.{upload,put,get,delete,list}`（强制 `plugin_id` 命名空间与 256 MiB 磁盘配额）、`host/cache.{put,get,delete,cleanup}`（防 `..`/盘符穿越）
  - 定时器：`host/timer.{set_timeout,set_interval,cancel,cancel_all}`（单插件上限 32 个，最小间隔 100ms）
  - 退订操作：`host/{hotkey,installation,focus}.unsubscribe`
- **8 类高危权限能力（22 个方法，需在 `[permissions].allow` 显式声明，否则返回 `-32004`）**：
  - `shell`：`host/shell.open`、`host/shell.open_folder`、`host/shell.execute_command`
  - `elevation`：`host/shell.execute_elevation`
  - `model`：`host/model.list`、`host/model.defaults`、`host/model.chat`、`host/model.embedding`、`host/model.similarity`（并发上限 4）
  - `clipboard`：`host/clipboard.set_text`、`host/parameter.resolve`
  - `window`：`host/window.activate_by_process`、`host/window.activate_by_pid`、`host/window.activate_by_title`
  - `apps`：`host/app.enumerate`、`host/app.launch`
  - `events`：`host/hotkey.subscribe`、`host/installation.subscribe`、`host/focus.subscribe`（每族上限 16）
  - `path_external`：`host/path.resolve`（非 `App*` 用户目录；`KnownPath::App*` 应用目录豁免）、`host/path.resolve_lnk`、`host/path.localized_names`

### 4. 单向推送通知

- 宿主 → 插件：`plugin/timer.fired`、`plugin/hotkey.event`、`plugin/installation.event`、`plugin/focus.event`
- 插件/本地生命周期：`plugin/ready`、`plugin/crashed`、`host/plugin.policy_changed`

---

## 错误码表（`error::codes`）

| 错误码 | 常量 | 含义 |
| --- | --- | --- |
| `-32700` | `PARSE_ERROR` | JSON 解析失败 |
| `-32600` | `INVALID_REQUEST` | 非法 JSON-RPC 请求 |
| `-32601` | `METHOD_NOT_FOUND` | 方法不存在 |
| `-32602` | `INVALID_PARAMS` | 参数格式或类型错误 |
| `-32603` | `INTERNAL_ERROR` | 未归类内部异常（含 handler panic 隔离） |
| `-32000` | `PLUGIN_ERROR` | 插件业务返回错误 |
| `-32001` | `PLUGIN_CRASHED` | 插件进程退出或连接关闭 |
| `-32002` | `TIMEOUT_ERROR` | RPC 超时 |
| `-32003` | `UNSUPPORTED_COMPONENT` | 未知组件类型 |
| `-32004` | `PERMISSION_DENIED` | 未声明 `[permissions].allow` 所需高危权限 |
| `-32005` | `QUOTA_EXCEEDED` | 超出定时器/订阅/通知/磁盘/模型并发配额 |
| `-32006` | `REQUEST_CANCELLED` | 请求已被 `$/cancelRequest` 取消 |
| `-32007` | `CACHE_VERSION_MISMATCH` | `CandidateIndex` 缓存版本未同步或已过期（宿主补推重发） |
| `-32100..-32104` | `MODEL_*` | 模型不存在、提供方不可达、请求非法、不支持操作、传输失败 |

---

## `manifest.toml` 核心字段

- `[plugin]`：必填 `id`（反向域名 `<= 128` 字符）、`name`、`version`（SemVer）、`description`、`author`、`supportedOs`（已知值 `windows`/`linux`/`macos`）；可选 `protocolVersion`（推荐 `"3.0"`）、`hotkey`、`triggerDescription`、`homepage`、`license`、`[[plugin.matchRules]]`（最多 16 条）。
  - 当 `[components].provides` 包含 `"plugin"` 时，`mode`、`triggerKeywords`、`priority` 必填；仅提供流水线组件时可省略（默认 `inline` / `[]` / `100`）。
- `[runtime]`：`command`（相对路径，禁止 `..` 与盘符）、`args`、`startupTimeout`（钳位 `1..=30`s）、`autoRestart`、`maxRestart`（钳位 `<= 10`）。
- `[components]`：`provides`（至少一项，取值 `plugin`、`data_source`、`action_executor`、`search_engine`、`score_booster`、`keyword_optimizer`、`keyword_injector`）。
- `[permissions]`：可选，`allow = [...]`，缺失默认拒绝全部 8 类高危权限。
- `[ui]`：可选 `panelEntry`、`settingsEntry`（必须位于插件目录内）。
- `[icon]`：可选 `path`（`png`/`svg`/`ico`/`jpg`/`jpeg`/`webp`/`gif`，`<= 1 MiB`）。

---

## License & 授权边界

- 本 crate 采用 **Apache-2.0** 许可证，与 [`hare-plugin-api`](../plugin-api/README.zh-CN.md)、`hare-plugin-host`、[`hare-plugin-sdk-rust`](../plugin-sdk-rust/README.zh-CN.md) 一致。
- Hare 宿主主程序（`hare-gpui` / `hare-core`）采用 **GPL-3.0-only**；第三方插件作为独立子进程经本协议与宿主通信，二者在许可证边界上保持清晰隔离。
