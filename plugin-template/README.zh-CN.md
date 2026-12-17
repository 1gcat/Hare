# Hare 3.0 插件开发模板 (`plugin-template`)

[English](README.md) | **简体中文**

面向第三方社区插件作者的最小可编译 Hare **3.0** 插件工程模板，展示：

- 独立于主工作区的 Cargo 工程配置与 `Apache-2.0` 许可证边界
- `PROTOCOL_VERSION = "3.0"` `manifest.toml`（最小权限 `[permissions] allow = []`）
- `PluginApp::builder()` 启动入口与 `Configurable::shutdown()` / `on_shutdown` 清理钩子
- `i18n/{zh-Hans,en}.json` 本地化语言包与 `PluginContext::t_key()`
- 基于 `MockHostProxy` + `with_host(...)` 的无全局状态并行单元测试

## 目录结构

```text
plugin-template/
├── Cargo.toml           # 独立插件工程（Apache-2.0）
├── manifest.toml        # 3.0 清单（元数据、运行时、组件声明、权限白名单）
├── src/main.rs          # Plugin + Configurable + MockHostProxy 单测
└── i18n/
    ├── zh-Hans.json     # 简体中文文案
    └── en.json          # 英文文案
```

## 本地构建与测试

```bash
# 运行并行单元测试（使用 MockHostProxy，无需启动 Hare 主程序）
cargo test --manifest-path plugin-template/Cargo.toml

# 编译 Release 插件可执行文件并放入 ./bin/
cargo build --manifest-path plugin-template/Cargo.toml --release
mkdir -p plugin-template/bin
cp plugin-template/target/release/my-hare-plugin.exe plugin-template/bin/my-hare-plugin.exe
```

## 离线校验与打包（从仓库根目录执行）

```bash
# 离线校验 manifest.toml、权限、路径安全与 i18n
cargo run -p hare-cli -- plugins validate plugin-template

# 一键编译并打包为标准 .zip 安装包（自动注入 ./bin/ 可执行产物并排除源码文件）
cargo run -p hare-cli -- plugins pack plugin-template --build -o my-hare-plugin-0.1.0.zip
```

> 也可直接使用 `cargo run -p hare-cli -- plugins new <name> --kind inline|panel|datasource` 快速生成同款 3.0 脚手架。

## 相关文档

- [hare-plugin-api](../crates/plugin-api/README.zh-CN.md)
- [hare-plugin-sdk-rust](../crates/plugin-sdk-rust/README.zh-CN.md)
- [hare-plugin-protocol](../crates/plugin-protocol/README.zh-CN.md)

## 许可证边界说明

- **Hare 主程序（`hare-gpui` / `hare-core`）** 采用 **`GPL-3.0-only`** 协议。
- **插件 SDK 四件套（`hare-plugin-api`、`hare-plugin-protocol`、`hare-plugin-host`、`hare-plugin-sdk-rust`）** 采用 **`Apache-2.0`** 协议。
- 第三方插件作为**独立子进程**运行，仅通过标准输入输出 JSON-RPC 2.0 线协议与宿主通信，不链接主程序内部源码；社区插件可按 `Apache-2.0` 或兼容许可证独立分发。
