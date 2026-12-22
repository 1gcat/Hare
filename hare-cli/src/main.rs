//! Hare CLI — 通过本地 HTTP API 与 Hare 主进程通信。

mod client;
mod output;
mod plugin_dev;

use anyhow::Result;
use clap::{Parser, Subcommand};
use serde_json::Value;
use std::path::PathBuf;

use client::CliClient;
use output::*;
use plugin_dev::{PackOptions, ScaffoldKind};

#[derive(Parser)]
#[command(name = "hare", version, about = "Hare CLI 工具")]
struct Cli {
    /// 以 JSON 格式输出（默认输出人可读格式）
    #[arg(short = 'j', long = "json")]
    json: bool,

    /// 子命令；不传时默认执行 ping，检查 Hare 主程序是否在运行
    #[command(subcommand)]
    command: Option<Commands>,
}

#[derive(Subcommand)]
enum Commands {
    /// 检查 Hare 主程序是否在运行（成功返回 pong）
    Ping,
    /// 搜索项目
    Query { text: String },
    /// 获取当前会话模式
    Session,
    /// 已安装插件管理
    Plugins {
        #[command(subcommand)]
        sub: PluginCmd,
    },
    /// 配置组件管理
    Config {
        #[command(subcommand)]
        sub: ConfigCmd,
    },
}

#[derive(Subcommand)]
enum PluginCmd {
    /// 列出所有已安装的插件
    List,
    /// 获取插件详细信息
    Info { id: String },
    /// 获取插件日志
    Logs {
        id: String,
        #[arg(long, default_value = "50", help = "显示最后 N 行日志")]
        tail: usize,
    },
    /// 离线校验插件目录或 `.zip` 安装包
    Validate {
        /// 插件源码目录或 `.zip` 包路径
        path: PathBuf,
    },
    /// 离线校验并打包插件目录为 `.zip` 安装包
    Pack {
        /// 插件目录路径
        dir: PathBuf,
        /// 输出 `.zip` 文件路径（默认输出到当前目录 `<plugin_id>-<version>.zip`）
        #[arg(short = 'o', long = "out")]
        out: Option<PathBuf>,
        /// 打包前自动执行 `cargo build`（默认 `--release`）并将产物直接写入包内 `runtime.command` 路径
        #[arg(long)]
        build: bool,
        /// 配合 `--build` 使用 debug 配置编译（默认使用 release）
        #[arg(long, requires = "build")]
        debug: bool,
    },
    /// 离线生成最小可编译 3.0 插件工程脚手架
    New {
        /// 插件名或目标路径
        name: String,
        /// 插件形态模板：inline | panel | datasource
        #[arg(long, value_enum, default_value_t = ScaffoldKind::Inline)]
        kind: ScaffoldKind,
        /// 本地 Hare 仓库根目录或 crates 目录路径（写入 path 依赖以便离线编译）
        #[arg(long = "sdk-path")]
        sdk_path: Option<PathBuf>,
    },
}

#[derive(Subcommand)]
enum ConfigCmd {
    /// 列出所有配置组件
    List,
    /// 获取配置组件的 Schema
    Schema { id: String },
    /// 获取配置组件的当前设置
    Get { id: String },
    /// 更新配置组件设置（JSON；与当前设置浅合并后 PUT）
    Set {
        /// 配置组件 id，如 general-config
        id: String,
        /// 要合并写入的 JSON 对象，例如 '{"is_debug_mode":true}'
        json: String,
    },
}

/// 单次 CLI 执行后的终端输出与退出码。
#[derive(Debug, PartialEq, Eq)]
struct CliRenderResult {
    stdout: Option<String>,
    stderr: Option<String>,
    exit_code: i32,
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    // 未传入子命令时默认执行 Ping（健康检查）
    let command: &Commands = cli.command.as_ref().unwrap_or(&Commands::Ping);

    let rendered = render_cli_outcome(command, cli.json, execute(command))?;
    if let Some(out) = rendered.stdout {
        print!("{out}");
    }
    if let Some(err) = rendered.stderr {
        eprintln!("{err}");
    }
    if rendered.exit_code != 0 {
        std::process::exit(rendered.exit_code);
    }

    Ok(())
}

/// 按 `--json` / 人类可读模式格式化命令结果；服务端返回结构化错误 JSON 时保留输出并标记非零退出码。
fn render_cli_outcome(
    command: &Commands,
    json: bool,
    outcome: Result<Value>,
) -> Result<CliRenderResult> {
    match outcome {
        Ok(value) => Ok(CliRenderResult {
            stdout: Some(format_command_output(command, json, &value)?),
            stderr: None,
            exit_code: 0,
        }),
        // 连接失败：给出「请启动主程序」的友好提示，而不是直接抛出报错
        Err(err) if client::is_connection_error(&err) => Ok(CliRenderResult {
            stdout: None,
            stderr: Some(format!("{}\n\n详细信息：{}", client::CONNECTION_HINT, err)),
            exit_code: 1,
        }),
        Err(err) => {
            if let Some(http_err) = err.downcast_ref::<client::StructuredHttpError>() {
                return Ok(CliRenderResult {
                    stdout: Some(format_command_output(command, json, &http_err.payload)?),
                    stderr: None,
                    exit_code: 1,
                });
            }
            Err(err)
        }
    }
}

/// 将成功结果或结构化错误 JSON 格式化为 `--json` 文本或人类可读输出。
fn format_command_output(command: &Commands, json: bool, value: &Value) -> Result<String> {
    if json {
        Ok(format!("{}\n", serde_json::to_string_pretty(value)?))
    } else {
        Ok(format_human(command, value))
    }
}

/// 加载客户端并执行命令，返回 JSON 结果；离线开发子命令不连接宿主 HTTP API。
fn execute(command: &Commands) -> Result<Value> {
    if let Some(offline) = try_execute_offline(command)? {
        return Ok(offline);
    }
    let client = CliClient::load()?;
    dispatch(command, &client)
}

/// 本地离线执行无需连接 Hare 主进程的开发子命令。
///
/// 参数：`command` - 解析后的 CLI 命令。
/// 返回：若为离线子命令则返回 `Ok(Some(json))`；否则返回 `Ok(None)` 交由 HTTP 路径处理。
fn try_execute_offline(command: &Commands) -> Result<Option<Value>> {
    let cwd = std::env::current_dir()?;
    try_execute_offline_with_base(command, &cwd)
}

/// 在指定基准目录下离线执行开发子命令（便于命令行层直接做隔离单元测试）。
///
/// 参数：`command` - 解析后的 CLI 命令；`base_dir` - 相对 `new` 输出与相对路径基准目录。
/// 返回：若为离线子命令则返回 `Ok(Some(json))`；否则返回 `Ok(None)`。
fn try_execute_offline_with_base(
    command: &Commands,
    base_dir: &std::path::Path,
) -> Result<Option<Value>> {
    match command {
        Commands::Plugins { sub } => match sub {
            PluginCmd::Validate { path } => {
                let target = if path.is_absolute() {
                    path.clone()
                } else {
                    base_dir.join(path)
                };
                let report = plugin_dev::validate_package(&target)?;
                Ok(Some(serde_json::to_value(report)?))
            }
            PluginCmd::Pack {
                dir,
                out,
                build,
                debug,
            } => {
                let target_dir = if dir.is_absolute() {
                    dir.clone()
                } else {
                    base_dir.join(dir)
                };
                let target_out = out.as_ref().map(|p| {
                    if p.is_absolute() {
                        p.clone()
                    } else {
                        base_dir.join(p)
                    }
                });
                let report = plugin_dev::pack_package_with_options(
                    &target_dir,
                    target_out.as_deref(),
                    PackOptions {
                        build: *build,
                        debug: *debug,
                    },
                )?;
                Ok(Some(serde_json::to_value(report)?))
            }
            PluginCmd::New {
                name,
                kind,
                sdk_path,
            } => {
                let resolved_sdk_path = sdk_path.as_ref().map(|p| {
                    if p.is_absolute() {
                        p.clone()
                    } else {
                        base_dir.join(p)
                    }
                });
                let report =
                    plugin_dev::scaffold_new(name, *kind, base_dir, resolved_sdk_path.as_deref())?;
                Ok(Some(serde_json::to_value(report)?))
            }
            PluginCmd::List | PluginCmd::Info { .. } | PluginCmd::Logs { .. } => Ok(None),
        },
        _ => Ok(None),
    }
}

/// 根据 CLI 命令调用 HTTP 接口，返回 JSON 响应。
fn dispatch(command: &Commands, client: &CliClient) -> Result<Value> {
    match command {
        Commands::Ping => client.ping(),
        Commands::Query { text } => {
            client.post("/v1/query", serde_json::json!({ "rawQuery": text }))
        }
        Commands::Session => client.get("/v1/session/mode"),
        Commands::Plugins { sub } => dispatch_plugins(sub, client),
        Commands::Config { sub } => dispatch_config(sub, client),
    }
}

fn dispatch_plugins(sub: &PluginCmd, client: &CliClient) -> Result<Value> {
    match sub {
        PluginCmd::List => client.get("/v1/plugins"),
        PluginCmd::Info { id } => client.get(&format!("/v1/plugins/{}/manifest", id)),
        PluginCmd::Logs { id, tail } => {
            client.get(&format!("/v1/plugins/{}/logs?tail={}", id, tail))
        }
        PluginCmd::Validate { .. } | PluginCmd::Pack { .. } | PluginCmd::New { .. } => {
            unreachable!("offline plugin commands must be handled before HTTP dispatch")
        }
    }
}

fn dispatch_config(sub: &ConfigCmd, client: &CliClient) -> Result<Value> {
    match sub {
        ConfigCmd::List => client.get("/v1/config/components"),
        ConfigCmd::Schema { id } => client.get(&format!("/v1/config/{}/schema", id)),
        ConfigCmd::Get { id } => client.get(&format!("/v1/config/{}/settings", id)),
        ConfigCmd::Set { id, json } => {
            let patch: Value = serde_json::from_str(json)
                .map_err(|e| anyhow::anyhow!("settings JSON 无效: {e}"))?;
            let Value::Object(patch_obj) = patch else {
                anyhow::bail!("settings JSON 必须是对象，例如 {{\"is_debug_mode\":true}}");
            };
            let current = client.get(&format!("/v1/config/{}/settings", id))?;
            let mut merged = match current {
                Value::Object(obj) => obj,
                _ => serde_json::Map::new(),
            };
            for (k, v) in patch_obj {
                merged.insert(k, v);
            }
            client.put(
                &format!("/v1/config/{}/settings", id),
                Value::Object(merged),
            )
        }
    }
}

/// 根据命令类型选择对应的格式化函数。
fn format_human(cmd: &Commands, value: &Value) -> String {
    match cmd {
        Commands::Ping => format_ping(value),
        Commands::Query { .. } => format_query(value),
        Commands::Session => format_session(value),
        Commands::Plugins { sub } => match sub {
            PluginCmd::List => format_plugins_list(value),
            PluginCmd::Info { .. } => format_plugin_info(value),
            PluginCmd::Logs { .. } => format_plugin_logs(value),
            PluginCmd::Validate { .. } => format_plugin_validate(value),
            PluginCmd::Pack { .. } => format_plugin_pack(value),
            PluginCmd::New { .. } => format_plugin_new(value),
        },
        Commands::Config { sub } => match sub {
            ConfigCmd::List => format_config_list(value),
            ConfigCmd::Schema { .. } => format_config_schema(value),
            ConfigCmd::Get { .. } => format_config_get(value),
            ConfigCmd::Set { .. } => format_config_set(value),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cli_parses_and_executes_offline_plugin_subcommands_without_host() {
        let temp = tempfile::tempdir().expect("tempdir");

        let cli_new =
            Cli::try_parse_from(["hare", "plugins", "new", "demo-panel", "--kind", "panel"])
                .expect("parse new");
        let new_val = try_execute_offline_with_base(cli_new.command.as_ref().unwrap(), temp.path())
            .expect("execute new")
            .expect("new must be offline");
        assert_eq!(new_val["pluginId"], "com.example.demo-panel");
        assert!(format_human(cli_new.command.as_ref().unwrap(), &new_val).contains("demo-panel"));

        let cli_val = Cli::try_parse_from(["hare", "plugins", "validate", "demo-panel"])
            .expect("parse validate dir");
        let val_res = try_execute_offline_with_base(cli_val.command.as_ref().unwrap(), temp.path())
            .expect("execute validate dir")
            .expect("validate must be offline");
        assert_eq!(val_res["valid"], true);

        let cli_pack = Cli::try_parse_from([
            "hare",
            "plugins",
            "pack",
            "demo-panel",
            "-o",
            "dist/demo-panel.zip",
        ])
        .expect("parse pack");
        // 未编译放入 bin/ 可执行文件前 pack 必须阻断
        assert!(
            try_execute_offline_with_base(cli_pack.command.as_ref().unwrap(), temp.path()).is_err(),
            "missing runtime.command must block pack"
        );
        let bin_dir = temp.path().join("demo-panel").join("bin");
        std::fs::create_dir_all(&bin_dir).expect("create bin dir");
        std::fs::write(bin_dir.join("demo-panel.exe"), b"stub-bin").expect("write stub bin");

        let pack_res =
            try_execute_offline_with_base(cli_pack.command.as_ref().unwrap(), temp.path())
                .expect("execute pack")
                .expect("pack must be offline");
        assert!(temp.path().join("dist/demo-panel.zip").is_file());
        assert!(format_human(cli_pack.command.as_ref().unwrap(), &pack_res).contains("demo-panel"));

        let cli_val_zip =
            Cli::try_parse_from(["hare", "plugins", "validate", "dist/demo-panel.zip"])
                .expect("parse validate zip");
        let val_zip =
            try_execute_offline_with_base(cli_val_zip.command.as_ref().unwrap(), temp.path())
                .expect("execute validate zip")
                .expect("validate zip must be offline");
        assert_eq!(val_zip["sourceType"], "zip");
        assert_eq!(val_zip["valid"], true);

        let cli_logs =
            Cli::try_parse_from(["hare", "plugins", "logs", "com.example.p", "--tail", "100"])
                .expect("parse logs");
        assert!(matches!(
            cli_logs.command,
            Some(Commands::Plugins {
                sub: PluginCmd::Logs { tail: 100, .. }
            })
        ));

        let cli_pack_build = Cli::try_parse_from([
            "hare",
            "plugins",
            "pack",
            "demo-panel",
            "--build",
            "--debug",
        ])
        .expect("parse pack --build --debug");
        assert!(matches!(
            cli_pack_build.command,
            Some(Commands::Plugins {
                sub: PluginCmd::Pack {
                    build: true,
                    debug: true,
                    ..
                }
            })
        ));
        assert!(
            Cli::try_parse_from(["hare", "plugins", "pack", "demo-panel", "--debug"]).is_err(),
            "--debug without --build must be rejected by clap"
        );
    }

    #[test]
    fn cli_supports_version_flags_and_sdk_path_option() {
        for flag in ["--version", "-V"] {
            let err = match Cli::try_parse_from(["hare", flag]) {
                Ok(_) => panic!("{flag} should trigger DisplayVersion"),
                Err(err) => err,
            };
            assert_eq!(err.kind(), clap::error::ErrorKind::DisplayVersion);
            let output = err.to_string();
            assert!(
                output.contains(env!("CARGO_PKG_VERSION")),
                "version output must contain crate version: {output}"
            );
        }

        let cli_new =
            Cli::try_parse_from(["hare", "plugins", "new", "demo", "--sdk-path", "../Hare"])
                .expect("parse plugins new --sdk-path");
        assert!(matches!(
            cli_new.command,
            Some(Commands::Plugins {
                sub: PluginCmd::New {
                    sdk_path: Some(_),
                    ..
                }
            })
        ));
    }

    #[test]
    fn cli_renders_non_2xx_structured_error_json_for_human_and_json_modes() {
        use std::io::{Read, Write};
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").expect("bind test server");
        let port = listener.local_addr().expect("local addr").port();

        let server = std::thread::spawn(move || {
            let responses = [
                (
                    "502 Bad Gateway",
                    "application/json",
                    r#"{"ok":false,"code":"PLUGIN_ERROR","error":"boom failed","traceId":"trace-42"}"#,
                ),
                (
                    "502 Bad Gateway",
                    "application/json",
                    r#"{"ok":false,"code":"PLUGIN_ERROR","error":"boom failed","traceId":"trace-42"}"#,
                ),
                ("500 Internal Server Error", "text/plain", "plain failure"),
            ];
            for (status, content_type, body) in responses {
                let (mut stream, _) = listener.accept().expect("accept");
                let mut req_buf = [0u8; 4096];
                let _ = stream.read(&mut req_buf);
                let resp = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len(),
                );
                stream.write_all(resp.as_bytes()).expect("write response");
            }
        });

        let client = CliClient::new_with_endpoint("127.0.0.1", port, "test-token").expect("client");
        let cmd = Commands::Query {
            text: "boom".to_string(),
        };

        // 1) 默认人可读模式：透传格式化错误文本并标记非零退出码
        let human = render_cli_outcome(&cmd, false, dispatch(&cmd, &client))
            .expect("structured error must render in human mode");
        assert_eq!(human.exit_code, 1);
        let human_out = human.stdout.expect("human stdout");
        assert!(human_out.contains("查询失败：boom failed"), "{human_out}");
        assert!(human_out.contains("错误码：PLUGIN_ERROR"), "{human_out}");
        assert!(human_out.contains("Trace ID：trace-42"), "{human_out}");

        // 2) --json 模式：输出合法 JSON 并标记非零退出码
        let json_mode = render_cli_outcome(&cmd, true, dispatch(&cmd, &client))
            .expect("structured error must render in json mode");
        assert_eq!(json_mode.exit_code, 1);
        let json_out = json_mode.stdout.expect("json stdout");
        let parsed: Value = serde_json::from_str(&json_out).expect("stdout must be valid JSON");
        assert_eq!(parsed["ok"], false);
        assert_eq!(parsed["code"], "PLUGIN_ERROR");
        assert_eq!(parsed["error"], "boom failed");
        assert_eq!(parsed["traceId"], "trace-42");

        // 3) 非结构化纯文本 500：仍按普通 Err 返回
        let plain_err = render_cli_outcome(&cmd, false, dispatch(&cmd, &client))
            .expect_err("non-json 500 should remain regular error");
        assert!(plain_err.to_string().contains("HTTP 500：plain failure"));

        server.join().expect("server thread");
    }
}
