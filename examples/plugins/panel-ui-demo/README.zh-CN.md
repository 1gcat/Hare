# Panel UI Demo (`com.example.panel-ui-demo`)

[English](README.md) | **简体中文**

官方参考示例，演示 Hare 3.0 面板插件（`mode = "panel"`）与 `gpui-shell` 自定义界面扩展：

- **面板形态与窗内热键**：在 `manifest.toml` 中声明 `mode = "panel"`、`triggerKeywords = ["uidemo"]` 与 `hotkey = "Ctrl+Shift+D"`（仅在 Hare 搜索窗获得焦点时生效，不占用系统级全局热键）。
- **`gpui-shell` 自定义面板与设置页**：
  - `ui/panel.js`：读取 `hare.session()`，通过 `hare.query(...)`、`hare.confirmAction("save-note", { text })` 与 `hare.hide()` 驱动便签面板；使用 `hare.toast(...)` 发出轻提示。
  - `ui/settings.js`：通过 `hare.settings()`、`hare.settingsSet(...)` 与 `hare.settingsAction(...)` 读写插件设置并触发 `reset-notes` 配置动作。
  - `gpui-shell.json`：`dependencies` 为空对象 `{}`（宿主安全策略禁止插件拉取外部脚本依赖）。
- **零高危权限运行**：`[permissions] allow = []`，所有缓存读写与日志仅使用默认开放的基础能力。
- **并行单元测试**：使用 `MockHostProxy` + `with_host` 验证 `CustomPanel` 数据、缓存持久化、配置动作及 `Escape -> GoBack` 面板按键契约。

## 本地验证

```bash
cargo test --manifest-path examples/plugins/panel-ui-demo/Cargo.toml
cargo run -p hare-cli -- plugins validate examples/plugins/panel-ui-demo
```

一键编译并打包为可直接安装的 `.zip` 插件包（自动执行 `cargo build --release` 并将可执行产物注入 `bin/panel-ui-demo.exe`）：

```bash
cargo run -p hare-cli -- plugins pack examples/plugins/panel-ui-demo --build
```

## 相关文档

- [hare-plugin-api](../../../crates/plugin-api/README.zh-CN.md)
- [hare-plugin-sdk-rust](../../../crates/plugin-sdk-rust/README.zh-CN.md)
- [plugin-template](../../../plugin-template/README.zh-CN.md)

## License

Apache-2.0（第三方插件作为独立子进程运行，与 GPL-3.0-only 宿主通过 JSON-RPC 2.0 协议通信边界解耦）。
