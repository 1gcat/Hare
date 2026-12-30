# Project Review Checklist

> 本文件是所有审查 agent 的共享前置阅读。架构相关锚点的详细定义见 `references/architecture-principles.md`。

## 架构锚点（详见 `architecture-principles.md`）

以下 6 条原则由 Agent 4a（P1/P2/P3 结构）与 4b（P4/P5/P6 行为）主审，其他 agent 发现架构问题也应引用：

1. **P1 职责驱动的代码放置** — 代码该放哪个 crate/模块由职责决定；OS 平台实现归 `platform-windows`/`platform-linux`/`filesearch-winfs`/`app/src/platform/`，不泄漏进 `hare-core`；在整仓 `MITNC-1.1` 基础协议下保持 `Apache-2.0`（SDK 四件套）、`GPL-3.0-only`（宿主）与 `MIT`（NTFS 核心）边界
2. **P2 类型职责边界 = 使用范围** — 类型定义位置编码职责，协议/管道/CLI 边界 DTO 不可向内泄漏；配置运行时类型禁止 derive serde；投影类型须经权威类型唯一薄构造派生（`projection-single-source.md`）
3. **P3 编译期层级与依赖方向** — 高层可用低层，低层不可用高层（workspace 13 个 crate + 独立插件包 + `crates/hare-core/src/` 内部层级，由 `check-deps-direction.sh` 确定性检查）
4. **P4 运行时职责域解耦** — `ConfigManager` / `SessionDispatcher` / `PluginManager` 三大职责域运行时禁止通过互持引用做跨域写调用，应走 `PluginRuntimeEvent` / `ConfigEvent` / 管道 / 回调
5. **P5 通信方式随关系而定** — 跨层=直接调用；同级不同职责域=事件/管道；宿主↔插件=JSON-RPC 3.0；核心↔文件搜索守护进程=硬化命名管道二进制协议；CLI↔核心=本地 HTTP；宿主↔GPUI 视图=直接 Rust 调用 + `Host` 端口；宿主↔插件 UI 脚本=隔离 `gpui-shell` + `hare` `HostModule`
6. **P6 接口复用优先于新增** — 优先复用 `PluginHandle`、`PlatformServices`、`Host`、`ExecutorRegistry`、`CandidatePipeline`、`SearchPipeline`/`CandidateIndex`、`intent_arbiter`（`arbitrate_results`）、`Configurable`/`ConfigAction`、`ModelManager`/`ModelService`、`UpdateManager`、`PluginApp::builder()`、`filesearch-core::proto`

## 核心工程纪律锚点（详见 `.agents/RULES.md` 与 `.agents/rules/`）

7. **GPUI 视图是薄展示层（纯 `gpui-fast` 单后端）**：产生权威数据、裁决路由/会话状态、持久化、调度文件/进程/网络/平台操作 MUST 留在后端库；视图只负责展示、输入收集、防抖/在途提示等非权威时序，并遵守 `gpui-fast-conventions.md`（禁回引入 `gpui-pre`、保留子树显式 `cx.notify()`、稳定领域 `ElementId`、滚动层保护）与 `corner-radius-system.md`（G1 语义标尺与同心内壁圆角）
8. **数据流纪律（KISS + 流程精简）**：每个事实单一写者；每一跳必须购买能力（否则为隧道层）；已落盘声明不搬运（缓存须注明失效点）；派生数据可重算不复制；警惕 8 大反模式（隧道层、双重声明、影子副本、猜测翻译、中途有损表示、补偿同步、兼容夹层、拓扑镜像）
9. **错误处理边界**：程序员错误（内部不变量破坏）直接 `panic!` 或 `debug_assert!`；外部不可控输入在入口边界第一时间兜底，内部链路不重复防御性兜底
10. **并发与运行时纪律**：
    - 同步锁守卫（`parking_lot`/`std::sync`/`DashMap`）不得跨 `.await`（优先以 `cargo clippy` `await_holding_lock` 为准）
    - **分离式加锁 TOCTOU**（clippy 不可检出，必须人工审）：同一逻辑依赖多个字段时须单次加锁统一读取，禁止拆成两次独立加锁（`no-sync-lock-across-await.md`）
    - `crates/hare-core/src/` 与 `app/src/` 禁止直接调用 `tokio::spawn` / `spawn_blocking`，统一走进程级 `runtime::spawn`（工作线程封顶 2..=4，`no-tokio-spawn-in-core.md`）
11. **入口与装配薄层**：`kernel`、CLI HTTP 路由、插件 `host_handler` dispatch 只做装配、权限/配额校验与转发，不堆积业务逻辑；`host/*` 权限门控须通过 `host_api_exposure` 回归审计
12. **跨进程与持久化契约**：插件 JSON-RPC 3.0 与 CLI HTTP 键名显式字段级 `#[serde(rename)]`（camelCase，禁 `rename_all`）；反序列化配置 struct 须有 `#[serde(default)]` 防老配置崩溃；`filesearch-core::proto` 管道连接须 Fail-Closed SID 校验
13. **规则一致性（A / B 区分）**：代码必须与 `.agents/RULES.md` 和 `.agents/rules/` 一致；不一致时明确区分 **A 类**（代码违反规则，需改代码）和 **B 类**（规则已过时，需更新规则）
