# 插件开发 SDK

Hare 为第三方插件提供公开的 Rust SDK 套件（`hare-plugin-api`、`hare-plugin-protocol`、`hare-plugin-sdk-rust`，均以 **Apache-2.0** 许可证发布），通过与 **GPL-3.0-only** 主程序的独立子进程 + stdio JSON-RPC 2.0 协议边界解耦。插件级元数据只在 `manifest.toml` 中声明一次，宿主直接解析清单构造元数据。

## 打包、安装与离线 CLI

- 插件包为标准 `.zip` 归档：`manifest.toml` 位于包根，可执行文件放于 `bin/`，多语言文件放于 `i18n/`（`zh-Hans.json`、`zh-Hant.json`、`en.json`，单文件 `<= 64 KiB`、嵌套深度 `<= 16`），可选 `gpui-shell` 界面脚本放于 `ui/`（存在 `gpui-shell.json` 时 `dependencies` 必须为空对象）。
- 使用随仓工具链离线生成、校验与打包：
  - `hare plugins new <name> [--kind inline|panel|datasource]`
  - `hare plugins validate <目录或.zip>`
  - `hare plugins pack <目录> [-o <输出.zip>] [--build] [--debug]`
- 安装入口在「设置 → 插件」，提供 **「安装插件包…」**（`.zip`）与 **「从目录安装…」**（含 `manifest.toml` 的目录）两个按钮；安装前弹出风险权限确认框，同 ID 覆盖安装失败时自动从备份回滚。
- `[plugin]` 声明 `id`（反向域名）、`name`、`version`、`protocolVersion = "3.0"`、`description`、`author`、`supportedOs` 等。当 `[components].provides` 包含 `"plugin"` 时，`mode`、`triggerKeywords`、`priority` 必填；纯流水线组件插件可省略这三项。
- `[permissions]` 通过 `allow = [...]` 显式申请高危权限（`shell`、`elevation`、`model`、`clipboard`、`window`、`apps`、`events`、`path_external`）；默认全部拒绝，未授权调用返回 `PERMISSION_DENIED (-32004)`。

## 3.0 运行时与核心能力

- 当前使用 **3.0** 协议（`PROTOCOL_VERSION = "3.0"`），握手比对主版本号，支持双向 `$/cancelRequest` 取消在途任务、Windows Job Object / Unix 进程组残余清理、进程崩溃指数退避重启及 5 分钟健康窗口重置计数。
- 推荐使用 `PluginApp::builder()` 启动插件（支持纯组件插件与 `.on_shutdown(...)`），组件本身实现异步 `Configurable`（含 `apply_settings`、`validate_settings`、`execute_config_action`、`on_enabled_changed`、`shutdown`）。
- 进程内通过 `hare_plugin_sdk_rust::host()` 获取强类型 `HostProxy`（统一返回 `Result<T, HostError>`），WARN/ERROR 日志经 `tracing` 有界通道转发 `host/log`（遵循 `HARE_PLUGIN_LOG` / `RUST_LOG`）。`mock` feature 下提供 `MockHostProxy` + `with_host` 与 `ctx.t_key(...)` 支持并行单元测试。
- **远端流水线 3.0 性能优化**：`SearchEngine` / `ScoreBooster` 通过 `plugin/sync_candidates` 分片同步轻量不可变 `CandidateIndex`（剥离大图标字节），热路径仅传版本与查询；`KeywordOptimizer` / `KeywordInjector` 支持每批 256 条的批量 RPC。
- **零 IPC 智能触发**：声明 `triggerKeywords` 由宿主本地完成短指令匹配；声明 `[[plugin.matchRules]]` 由宿主预编译粗筛，并按需以 **40ms** 截止线调用 `Plugin::match_candidate`（连续 3 次超时触发熔断）。
- 参考仓库独立工程模板 `plugin-template/` 与示例 `examples/plugins/inline-smart-demo/`、`examples/plugins/panel-ui-demo/`。
