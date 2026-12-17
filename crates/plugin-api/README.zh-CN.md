# hare-plugin-api

[English](README.md) | **简体中文**

Hare 插件平台核心契约与领域类型库 —— 定义插件 / 搜索流水线组件 trait、数据结构与宿主能力接口（`PluginHandle`）。

> **重要区分**：
> - **第三方进程外插件**（绝大多数社区插件）：运行在独立子进程中，通过 `hare-plugin-api` + [`hare-plugin-sdk-rust`](../plugin-sdk-rust/README.zh-CN.md) 使用 `PluginApp::builder()` 启动 JSON-RPC 2.0（3.0 协议）运行时，经 `host()`（`HostProxy`）调用宿主能力，`init()` 收到的 `handle` 参数为 `None`。可直接从 [`plugin-template/`](../../plugin-template/README.zh-CN.md) 或 [`examples/plugins/`](../../examples/plugins/) 开始。
> - **内置进程内组件**：位于 `crates/hare-core/src/builtin_plugin/`，随主程序编译，通过 `inventory::submit!` 注册，并在 `init()` 中直接持有 `Some(Arc<PluginHandle>)`。

---

## 第三方插件快速上手（3.0）

### `Cargo.toml`

```toml
[package]
name = "my-hare-plugin"
version = "0.1.0"
edition = "2021"
license = "Apache-2.0"

[dependencies]
async-trait = "0.1"
hare-plugin-api = "0.1"
hare-plugin-sdk-rust = "0.1"
serde_json = "1"

[dev-dependencies]
hare-plugin-sdk-rust = { version = "0.1", features = ["mock"] }
tokio = { version = "1", features = ["macros", "rt"] }
```

### 最小插件骨架（`PluginApp::builder()`）

插件级元数据（`id`、`name`、`version`、`protocolVersion = "3.0"`、`description`、`author`、`mode`、`triggerKeywords`、`supportedOs`、`priority`、`hotkey`、`[permissions]`、`[[plugin.matchRules]]`、`[ui]`、`[icon]`）由宿主从 `manifest.toml` 直接读取，**不在代码中重复声明**。代码侧通过 `ComponentCore` 提供组件级身份即可：

```rust
use std::sync::Arc;

use async_trait::async_trait;
use hare_plugin_api::config::{ComponentCore, ComponentType, Configurable, SettingDefinition};
use hare_plugin_api::services::IconRequest;
use hare_plugin_api::{
    ListItem, Plugin, PluginContext, PluginError, PluginHandle, Query, QueryResponse, ResultAction,
};
use hare_plugin_sdk_rust::{host, HostError, PluginApp};
use serde_json::Value;

pub struct EchoPlugin {
    core: ComponentCore,
}

impl EchoPlugin {
    pub fn new() -> Self {
        Self {
            core: ComponentCore::new(
                "com.example.echo".into(),
                "Echo".into(),
                "回显输入".into(),
                ComponentType::Plugin,
                100,
            ),
        }
    }
}

#[async_trait]
impl Configurable for EchoPlugin {
    fn core(&self) -> &ComponentCore {
        &self.core
    }

    fn setting_schema(&self) -> Vec<SettingDefinition> {
        vec![]
    }

    async fn shutdown(&self) {
        let _ = host().log("info", "echo plugin shutting down").await;
    }
}

#[async_trait]
impl Plugin for EchoPlugin {
    async fn init(
        &self,
        _ctx: &PluginContext,
        _handle: Option<Arc<PluginHandle>>,
    ) -> Result<(), PluginError> {
        Ok(())
    }

    async fn query(
        &self,
        ctx: &PluginContext,
        query: &Query,
    ) -> Result<QueryResponse, PluginError> {
        let item = ListItem {
            id: 1,
            title: query.search_term.clone(),
            subtitle: ctx.t_key("subtitle"),
            icon: IconRequest::Data(String::new()),
            score: 100.0,
            actions: vec![ResultAction {
                id: "notify".into(),
                label: ctx.t_key("action.notify"),
                icon: IconRequest::Data(String::new()),
                is_default: true,
                shortcut_key: String::new(),
                enters_session: false,
                keep_window_open: false,
            }],
            target_type: "Plugin".into(),
            user_arg_count: 0,
            has_system_params: false,
            trigger_keywords: vec![],
            source_badge: None,
            plugin_trigger: None,
        };
        Ok(QueryResponse::List { results: vec![item] })
    }

    async fn execute_action(
        &self,
        _ctx: &PluginContext,
        action_id: &str,
        payload: Value,
    ) -> Result<(), PluginError> {
        if action_id == "notify" {
            let msg = payload
                .get("query_text")
                .and_then(Value::as_str)
                .or_else(|| payload.as_str())
                .unwrap_or("Hello!");
            if let Err(err) = host().notify("Echo", msg).await {
                return match err {
                    HostError::PermissionDenied(d) => {
                        Err(PluginError::ActionFailed(format!("missing permission: {d}")))
                    }
                    other => Err(PluginError::ActionFailed(other.to_string())),
                };
            }
        }
        Ok(())
    }
}

fn main() {
    hare_plugin_sdk_rust::init();
    PluginApp::builder()
        .with_plugin(EchoPlugin::new())
        .run();
}
```

> 纯组件插件（只提供 `data_source` / `action_executor` / `search_engine` / `score_booster` / `keyword_optimizer` / `keyword_injector` 而不提供交互式 `plugin`）可通过 `PluginApp::builder().with_data_source(...).run()` 直接启动，无需空 `Plugin` 样板，清单也可省略 `mode` / `triggerKeywords` / `priority`。

### 并行单元测试（使用 `MockHostProxy`）

```rust
#[cfg(test)]
mod tests {
    use super::*;
    use hare_plugin_sdk_rust::{with_host, MockHostProxy};

    #[tokio::test]
    async fn echo_returns_input() {
        let mock = MockHostProxy::new();
        let plugin = EchoPlugin::new();

        with_host(mock.host_proxy(), async {
            let mut ctx = PluginContext::new("trace-1");
            ctx.with_plugin_id("com.example.echo".into());
            plugin.init(&ctx, None).await.unwrap();

            let q = Query {
                id: "q1".into(),
                raw_query: "echo hello".into(),
                search_term: "hello".into(),
                confirm: false,
                is_paste: false,
            };
            let resp = plugin.query(&ctx, &q).await.unwrap();
            match resp {
                QueryResponse::List { results } => assert_eq!(results[0].title, "hello"),
                other => panic!("expected List, got {other:?}"),
            }
        })
        .await;
    }
}
```

---

## 核心 Trait 与类型概览

| 类型 | 说明 |
| --- | --- |
| `Plugin` | 核心插件契约：`init()` + `query()` + `execute_action()` + `interaction_policy()` + `match_candidate()` + `match_query()` |
| `Configurable` | 全部 7 类组件共享的配置契约：`core()`、`setting_schema()`、async `apply_settings()`、`validate_settings()`、`config_actions()`、`execute_config_action()`、`on_enabled_changed()`、`shutdown()` |
| `ComponentCore` | 组件级身份标识（`component_id`、`component_name`、`component_description`、`component_type`、`priority`） |
| `DataSource` / `ActionExecutor` | 候选数据源与目标动作执行器 |
| `SearchEngine` / `ScoreBooster` | 3.0 统一切至无损轻量 `&CandidateIndex`（含 `sync_candidates(&CandidateIndex)`，彻底剥离大图标字节） |
| `KeywordOptimizer` / `KeywordInjector` | 搜索词扩展与基于候选上下文注入关键词，均带 `*_batch` 批量入口（每批 256 条） |
| `PluginMetadata` | 宿主从 `manifest.toml` 构造的插件级元数据 |
| `PluginHandle` | 内置进程内插件持有的平台能力句柄（第三方进程外插件通过 `hare_plugin_sdk_rust::host()` 访问对应 `host/*` RPC） |
| `PluginContext` | 查询/动作上下文（含 `trace_id`、`locale`、`plugin_id`，提供无全局状态的 `ctx.t_key(key)`） |
| `Query` / `QueryResponse` | 查询输入与四态响应（`List` / `CustomPanel` / `Empty` / `InlineParam`） |
| `MatchRule` / `CandidateMatchOutcome` | 声明式第一候选项规则与三态精判返回（`Matched` / `Rejected` / `Unavailable`） |
| `PluginError` | 插件层统一错误类型 |

---

## 声明式权限模型（3.0 `[permissions]`）

Hare 对第三方插件采用**默认拒绝（Default-Deny）**高危能力模型：未声明 `[permissions]` 或为空时仅开放日志、通知、本地缓存、自身目录资源、图标读取、主题、语言、应用自身路径常量（`KnownPath::App*`）、`parameter.count_user` / `has_system`、定时器等基础能力。

以下 **8 类高危能力** 必须在 `manifest.toml` 的 `[permissions].allow` 中显式声明，安装时向用户风险提示，未声明时宿主返回 JSON-RPC `-32004 (PERMISSION_DENIED)`（SDK 映射为 `HostError::PermissionDenied`）：

| 权限键 | 覆盖范围 |
| --- | --- |
| `shell` | `host/shell.open`、`host/shell.open_folder`、`host/shell.execute_command` |
| `elevation` | `host/shell.execute_elevation`（UAC 提权执行，极高风险） |
| `model` | `host/model.list`、`defaults`、`chat`、`embedding`、`similarity`（单插件并发上限 4） |
| `clipboard` | `host/clipboard.set_text`、`host/parameter.resolve` |
| `window` | `host/window.activate_by_process`、`activate_by_pid`、`activate_by_title` |
| `apps` | `host/app.enumerate`、`host/app.launch` |
| `events` | `host/hotkey.subscribe`、`host/focus.subscribe`、`host/installation.subscribe` |
| `path_external` | 外部用户目录解析、`resolve_lnk`、`localized_names` |

> `icon.override_cache` 为宿主内置组件专用能力，未向第三方协议 `host/*` 暴露。

---

## 触发路由与第一候选项智能触发

Hare 将插件唤起拆为两条互补且热路径零阻塞的链路：

### 1. 声明式第一候选项规则（`[[plugin.matchRules]]`）与 `match_candidate`

```toml
[[plugin.matchRules]]
kind = "regex"            # "regex" | "keyword" | "over"
id = "expr"
label = "plugin.com.example.calc.rule.expr"
pattern = "^[0-9+\\-*/().\\s^%]+$"
ambiguous = false
minLength = 3
maxLength = 2048          # 宿主钳位 <= 4096；单插件规则数 <= 16
refine = "required"       # "none" | "preview" | "required"
```

- **预编译与护栏**：正则编译体积上限 1 MiB，`Strict` 申请经哨兵词表防滥抢，`Over` 规则 `minLength` 强制 `>= 2` 并固定归为 `Fallback`。
- **并发精判与熔断**：`refine` 为 `preview` 或 `required` 时，宿主以 **40ms** 截止线并发调用 `plugin/match_candidate`（内部发送 `$/cancelRequest` 取消超时请求）。连续 3 次超时触发熔断器冷却，冷却期内第 4 次起直接降级/跳过。
- **独立开关**：用户可在「设置 → 插件」中单独开关支持智能触发的插件（不影响短指令与窗内快捷键）。

### 2. 短指令与窗内热键

- **关键词短指令（零 IPC `locate_plugin`）**：`mode = "inline"` 且 `triggerKeywords` 非空的插件，宿主在进程内直接完成匹配（同词冲突时内置优先，其次按 `priority` 升序、`plugin_id` 字典序裁决）。
- **自定义判定兼容**：仅当 `triggerKeywords` 与 `matchRules` 均为空时才回退调用 `plugin/match_query`。
- **窗内热键**：`mode = "panel"` 插件可声明 `hotkey = "Ctrl+Shift+D"`，仅在 Hare 搜索窗获得焦点时触发（不注册 OS 全局热键）。

---

## 国际化（`i18n/`）与开发工具链

- 插件目录下提供 `i18n/zh-Hans.json`、`zh-Hant.json`、`en.json`（单文件 `<= 64 KiB`、嵌套深度 `<= 16`、仅允许对象与字符串叶子）。
- 优先使用 `ctx.t_key("greeting")`（无全局状态、支持并行单测），亦可在已初始化后调用 `hare_plugin_sdk_rust::t_key("greeting")`，均生成 `"plugin.<pluginId>.greeting"`。
- 离线校验、脚手架与打包：
  ```bash
  hare plugins new my-plugin --kind inline
  hare plugins validate ./my-plugin
  hare plugins pack ./my-plugin --build
  ```

---

## 内置组件集成（仅限维护主程序仓库）

1. 在 `crates/hare-core/Cargo.toml` 确认依赖（主程序内实现，无需第三方子进程）。
2. 在 `crates/hare-core/src/builtin_plugin/` 对应目录添加实现，并用 `inventory::submit!` 注册。

---

## License & 授权边界

- 本 crate（`hare-plugin-api`）与 [`hare-plugin-protocol`](../plugin-protocol/README.zh-CN.md)、`hare-plugin-host`、[`hare-plugin-sdk-rust`](../plugin-sdk-rust/README.zh-CN.md) 均采用 **Apache License 2.0 (`Apache-2.0`)** 授权。
- Hare 宿主主程序（`hare-gpui` / `hare-core`）采用 **GNU General Public License v3.0 only (`GPL-3.0-only`)** 授权。
- **进程与协议边界**：第三方插件作为独立操作系统子进程运行，仅通过公开文档化的 LSP 帧 stdio JSON-RPC 2.0（`3.0` 协议）与宿主通信，不链接宿主 `GPL-3.0-only` 代码；插件开发者可自由选择合规开源或商业许可证发布自己的插件子进程。
