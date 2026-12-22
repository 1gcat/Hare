# 命令行工具 `hare`

Hare 随附命令行工具 `hare`（`hare-cli`），兼具**本机在线查询**与**离线插件开发**两类能力。

## 1. 在线查询与配置命令

前提：Hare 主程序正在运行，且「设置 → 常规设置 → 本机 CLI 服务」处于开启状态（默认开启）。

```text
hare                             # 默认执行 ping，检查主程序是否在运行
hare query chrome                # 搜索项目
hare session                     # 查看当前会话模式
hare plugins list                # 列出已安装的第三方插件
hare plugins info <插件ID>       # 查看插件 manifest 详情
hare plugins logs <插件ID>       # 查看插件日志（可选 --tail N，默认 50，范围 1..=500）
hare config list                 # 列出所有配置组件
hare config schema <组件ID>      # 查看配置组件 Schema（含 contribution 与 actions）
hare config get <组件ID>         # 查看配置组件当前设置 JSON
hare config set <组件ID> '<JSON>' # 以浅合并方式更新指定配置组件（需传入 JSON 对象）
```

## 2. 离线插件开发命令（无需启动 Hare）

以下命令完全在本地离线执行，用于插件开发、CI 门禁校验与打包分发：

```text
hare plugins new <名称或路径> [--kind inline|panel|datasource] [--sdk-path <Hare仓库或crates目录>]  # 生成 3.0 协议最小插件脚手架
hare plugins validate <目录或.zip>                                # 校验 manifest、[permissions]、i18n、[ui] 与压缩包安全规范
hare plugins pack <目录> [-o <输出.zip>] [--build] [--debug]     # 校验并打包标准 .zip（自动跳过 target/ 与 .git/）
```

## 输出格式与错误处理

- 默认输出面向终端阅读的对齐文本与表格。
- 在子命令之前加上全局标志 `-j` / `--json`（例如 `hare -j query chrome`、`hare -j plugins validate ./my-plugin`），将输出合法的格式化 JSON。
- 当服务端返回结构化错误（如查询或配置校验失败）时，`hare` 会保留错误消息与 `Trace ID` 并返回非零退出码；在 `--json` 模式下仍会输出结构化 JSON 错误载荷。

## 注意事项

- Windows 安装版会将 `hare.exe` 安装到 `<安装目录>\bin\hare.exe`，安装时默认勾选将 `bin` 目录加入系统 `PATH`，新开终端即可直接运行 `hare`（卸载时自动清理）；Windows 便携版与 Linux 发行包则在主程序同目录附带 `hare` 可执行文件。
- 本机 CLI HTTP 服务仅监听 `127.0.0.1` 随机端口，连接信息与 Bearer token 写入 `%USERPROFILE%\.hare\cli-token.json`（Windows）、`$HOME/.hare/cli-token.json`（Linux）或 `<exe 同目录>/cli-token.json`（便携版）。
- `hare` 客户端仅访问本机回环地址，自动绕过系统代理。
- 在「设置 → 常规设置 → 本机 CLI 服务」关闭开关后，HTTP 监听端口会即时停止，无需重启主程序；离线子命令（`plugins new/validate/pack`）不受该开关影响。
