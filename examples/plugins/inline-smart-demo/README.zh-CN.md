# Inline Smart Demo (`com.example.inline-smart-demo`)

[English](README.md) | **简体中文**

官方参考示例，演示 Hare 3.0 行内插件的核心特性：

- **`[[plugin.matchRules]]` + `refine = "preview"`**：在 `manifest.toml` 中声明十六进制颜色正则规则（`#RRGGBB`）与文档关键词规则，并在 `Plugin::match_candidate` 返回动态 RGB 预览与双动作（`Direct` 直拷贝 + `EnterSession` 展开详情）。
- **`[permissions]` 最小权限声明**：声明 `allow = ["clipboard", "shell"]` 分别用于剪贴板写入与浏览器打开链接。
- **`HostError` 结构化匹配**：区分 `HostError::PermissionDenied`、`HostError::QuotaExceeded`、`HostError::MethodNotFound` 与 `HostError::Timeout`。
- **并行单元测试**：使用 `hare-plugin-sdk-rust` 的 `mock` feature（`MockHostProxy` + `with_host`），无需启动宿主即可并行测试 `match_candidate` 与宿主权限/限流错误处理。

## 本地验证

```bash
cargo test --manifest-path examples/plugins/inline-smart-demo/Cargo.toml
cargo run -p hare-cli -- plugins validate examples/plugins/inline-smart-demo
```

一键编译并打包为可直接安装的 `.zip` 插件包（自动执行 `cargo build --release` 并将可执行产物注入 `bin/inline-smart-demo.exe`）：

```bash
cargo run -p hare-cli -- plugins pack examples/plugins/inline-smart-demo --build
```

## 相关文档

- [hare-plugin-api](../../../crates/plugin-api/README.zh-CN.md)
- [hare-plugin-sdk-rust](../../../crates/plugin-sdk-rust/README.zh-CN.md)
- [plugin-template](../../../plugin-template/README.zh-CN.md)

## License

Apache-2.0（第三方插件作为独立子进程运行，与 GPL-3.0-only 宿主通过 JSON-RPC 2.0 协议通信边界解耦）。
