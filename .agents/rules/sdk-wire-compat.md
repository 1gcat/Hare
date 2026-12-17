---
description: host↔plugin 载荷前向兼容契约 — 改 plugin-api 载荷字段/枚举变体/默认能力时必须遵守，避免旧版消费方整表解析失败
condition:
  - 'serde\(other\)'
  - 'capabilities'
  - 'pub enum'
scope: "tool:edit(crates/plugin-api/src/services/**), tool:write(crates/plugin-api/src/services/**), tool:edit(crates/plugin-api/src/plugin/**), tool:write(crates/plugin-api/src/plugin/**), tool:edit(crates/plugin-api/src/config/**), tool:write(crates/plugin-api/src/config/**), tool:edit(crates/hare-core/src/core/model/**), tool:write(crates/hare-core/src/core/model/**), tool:edit(crates/hare-core/src/builtin_plugin/config/**), tool:write(crates/hare-core/src/builtin_plugin/config/**), tool:edit(crates/plugin-protocol/src/**), tool:write(crates/plugin-protocol/src/**)"
---

# host ↔ plugin 载荷前向兼容契约

`crates/plugin-api` 的类型是**已发布 SDK**（第三方插件按版本依赖），同一份 JSON 载荷由宿主与插件双方的
`serde` 读写。给这些类型"顺手加一个变体"或"体贴地放进默认值"，就会让旧插件在 `host/model.list` 这类
RPC 上**整表反序列化失败**——历史上 `ChatCapability::Tools` 正是这样切断 ai-search 的语义增强。

## 强制规则

1. **新增字段**：必须 `#[serde(default)]`（或 `Option`），缺失时回落到安全默认值；**禁止** `deny_unknown_fields`。
2. **"集合/提示型"枚举**（能力清单、相似度等"声明自己支持什么"的值）：必须带 `#[serde(other)]` 兜底变体
   （如 `Unknown` + `#[serde(rename = "unknown")]`），旧消费方遇到未知取值按"未声明该能力"降级而非整表失败。
   注意兜底只对**用该版本编译的消费方**生效，所以**在加新变体之前**就要补上：当前 `ChatCapability` /
   `EmbeddingCapability` 已具备，新增同类枚举照此办理。
3. **禁止把未来新增变体写进默认值**：
   - 3.0 基线已内建 `ChatCapability::Tools` 且 `ChatCapability` / `EmbeddingCapability` / `ModelSimilarity` 均已配备 `#[serde(other)] Unknown` 兜底变体；`crates/hare-core/src/core/model/settings.rs` 的 `default_chat_capabilities()` 默认勾选 `[ChatCapability::Reasoning, ChatCapability::Tools]` 对 3.0 基线合法。
   - **禁止将未来新增的能力变体写入默认值**：后续给能力枚举再加新变体时，不得将其放入 `default_*` 函数、schema `.default(...)` 或 provider 的 `unwrap_or` 回落分支。默认即声明会让"能力闸门"（provider 按能力校验请求）失效，并打断尚未包含该变体的旧消费方；未来新增能力**必须**由用户在模型条目里显式勾选。
4. **分派关键枚举变体**（决定行为的，如 `ModelKind::Chat/Embedding`、`ModelChatRole`）不能靠兜底降级：
   这类新变体属于载荷级 breaking，必须走 `PROTOCOL_VERSION` major（`crates/plugin-protocol/src/lib.rs` 的
   `protocol_version_compatible`）并 tick SDK 版本，再走 `plugin-template/` → 下游同步。
5. **回归测试**：改上述类型时，在 `crates/plugin-api/src/services/model/types.rs` 的 `tests` 中补一条
   "未知取值仍能解析"的断言（照 `unknown_capabilities_are_tolerated` 的形状写）。

## 正反例

- ❌ 未来给 `ChatCapability` 再加新变体（如假设的 `Vision`），同时在尚未升级 SDK/基线前将其写入 `default_chat_capabilities()`：能力闸门失效 + 旧消费方 `host/model.list` 整表失败。
- ✅ 保持 `Unknown`（`#[serde(other)]`）兜底，3.0 基线 `[Reasoning, Tools]` 合法；未来仅新增变体而不提前写进默认勾选清单，新能力由用户在模型条目里显式勾选。
