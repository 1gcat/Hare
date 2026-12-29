//! HTTP 客户端，与 Hare 主进程的 CLI HTTP 服务通信。

use anyhow::{Context, Result};
use serde_json::Value;

/// 服务端返回的非 2xx 结构化 JSON 错误响应（如 `{ "ok": false, "code": ..., "error": ..., "traceId": ... }`）。
#[derive(Debug)]
pub struct StructuredHttpError {
    /// HTTP 状态码。
    pub status: u16,
    /// 服务端返回的 JSON 错误载荷。
    pub payload: Value,
}

impl std::fmt::Display for StructuredHttpError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if let Some(err) = self.payload.get("error").and_then(|v| v.as_str()) {
            write!(f, "HTTP {}：{}", self.status, err)
        } else {
            write!(f, "HTTP {}：{}", self.status, self.payload)
        }
    }
}

impl std::error::Error for StructuredHttpError {}

/// 连接失败时的提示文案：提醒用户保持 Hare 主程序运行。
pub const CONNECTION_HINT: &str = "\
无法连接到 Hare 主程序。

Hare 主程序当前未在运行。请先启动 Hare 并保持其运行，然后再执行本命令。";

/// 判断错误是否属于「无法连接 Hare 主进程」类：
/// token 文件缺失（主程序从未启动/数据目录被清理）或网络层连接失败，
/// 两者都说明主程序当前未在运行。
pub fn is_connection_error(err: &anyhow::Error) -> bool {
    err.chain().any(|cause| {
        cause.downcast_ref::<reqwest::Error>().is_some()
            || cause.downcast_ref::<std::io::Error>().is_some()
    })
}

/// 幂等安装进程级 `rustls` 默认 `ring` 后端，满足 `reqwest::blocking::Client` 构建要求。
///
/// 参数：无。
/// 返回：无。重复调用时静默忽略已安装错误。
fn ensure_rustls_ring_provider() {
    // 统一选用纯 Rust ring 后端以避免引入 aws-lc-sys（CMake/NASM），此处忽略 rustls 对无后量子支持的弃用提示。
    #[allow(deprecated)]
    let _ = rustls::crypto::ring::default_provider().install_default();
}

/// 连接到 Hare 主进程 HTTP 服务的客户端。
///
/// 仅在 hare-cli 的 main.rs 中使用：加载 cli-token.json
/// 得到连接信息，再向主进程 CLI HTTP 服务发送带 Bearer 鉴权的请求。
pub struct CliClient {
    /// CLI HTTP 服务监听地址（默认 127.0.0.1）。
    host: String,
    /// CLI HTTP 服务端口（默认 51429，实际以 cli-token.json 为准）。
    port: u16,
    /// Bearer 鉴权 token，由主进程启动时生成并写入 cli-token.json。
    token: String,
    /// 底层 blocking HTTP 客户端。
    inner: reqwest::blocking::Client,
}

impl CliClient {
    /// 从 cli-token.json 加载连接信息并初始化客户端。
    pub fn load() -> Result<Self> {
        let app_data = dirs_data()?;
        let token_path = app_data.join("cli-token.json");
        let content = std::fs::read_to_string(&token_path).with_context(|| {
            format!(
                "无法读取 CLI token 文件 {:?}。Hare 是否正在运行？",
                token_path
            )
        })?;
        let token_data: Value = serde_json::from_str(&content)?;
        ensure_rustls_ring_provider();
        Ok(Self {
            host: token_data["host"]
                .as_str()
                .unwrap_or("127.0.0.1")
                .to_string(),
            port: token_data["port"].as_u64().unwrap_or(51429) as u16,
            token: token_data["token"].as_str().unwrap_or("").to_string(),
            inner: reqwest::blocking::Client::builder()
                // 只访问本机 loopback，禁用系统/环境代理，避免代理拦截本地请求
                .no_proxy()
                .build()
                .context("无法初始化 HTTP 客户端")?,
        })
    }

    /// 按显式主机、端口与鉴权 token 构造客户端（用于离线隔离测试）。
    #[cfg(test)]
    pub(crate) fn new_with_endpoint(
        host: impl Into<String>,
        port: u16,
        token: impl Into<String>,
    ) -> Result<Self> {
        ensure_rustls_ring_provider();
        Ok(Self {
            host: host.into(),
            port,
            token: token.into(),
            inner: reqwest::blocking::Client::builder()
                .no_proxy()
                .build()
                .context("无法初始化 HTTP 客户端")?,
        })
    }

    /// 健康检查：GET /v1/ping，主程序在线时返回 `{"pong": true}`。
    pub fn ping(&self) -> Result<Value> {
        self.get("/v1/ping")
    }

    /// 发送 GET 请求并解析 JSON 响应。
    pub fn get(&self, path: &str) -> Result<Value> {
        let url = format!("http://{}:{}{}", self.host, self.port, path);
        let resp = self
            .inner
            .get(&url)
            .header("Authorization", format!("Bearer {}", self.token))
            .send()?;
        parse_response(resp)
    }

    /// 发送 PUT 请求并解析 JSON 响应。
    pub fn put(&self, path: &str, body: Value) -> Result<Value> {
        let url = format!("http://{}:{}{}", self.host, self.port, path);
        let resp = self
            .inner
            .put(&url)
            .header("Authorization", format!("Bearer {}", self.token))
            .header("Content-Type", "application/json")
            .json(&body)
            .send()?;
        parse_response(resp)
    }
    /// 发送 POST 请求并解析 JSON 响应。
    pub fn post(&self, path: &str, body: Value) -> Result<Value> {
        let url = format!("http://{}:{}{}", self.host, self.port, path);
        let resp = self
            .inner
            .post(&url)
            .header("Authorization", format!("Bearer {}", self.token))
            .header("Content-Type", "application/json")
            .json(&body)
            .send()?;
        parse_response(resp)
    }
}

/// 检查 HTTP 状态码并解析 JSON 响应体；非成功状态码若返回包含 `"ok": false` 或非空 `"error"` 的
/// JSON 对象，则返回 `StructuredHttpError` 供调用方按 `--json` / 人类可读格式渲染并退出非零；
/// 否则给出包含状态码与响应体的明确报错。
fn parse_response(resp: reqwest::blocking::Response) -> Result<Value> {
    let status = resp.status();
    let text = resp.text()?;
    if !status.is_success() {
        if let Ok(parsed) = serde_json::from_str::<Value>(&text)
            && is_structured_error_json(&parsed)
        {
            return Err(anyhow::Error::new(StructuredHttpError {
                status: status.as_u16(),
                payload: parsed,
            }));
        }
        anyhow::bail!("HTTP {}：{}", status.as_u16(), text.trim());
    }
    serde_json::from_str(&text).context("响应不是有效 JSON")
}

/// 判断非 2xx 响应体是否为结构化错误 JSON 对象（含 `"ok": false` 或非空 `"error"` 字段）。
fn is_structured_error_json(value: &Value) -> bool {
    matches!(
        value,
        Value::Object(map)
            if map.get("ok").and_then(|v| v.as_bool()) == Some(false)
                || map.get("error").is_some_and(|v| !v.is_null())
    )
}

/// 解析用户 Home 目录。
///
/// Windows 上与 `dirs::home_dir()` 一样使用用户配置目录，不优先 `$HOME`：
/// Git Bash 等环境会设置 `$HOME`，若优先它，CLI 会找错 `.hare`。
/// 这里用 `%USERPROFILE%`，通常就是该配置目录。
/// Unix 上使用非空的 `$HOME`。
#[cfg(not(feature = "portable"))]
fn home_dir() -> Option<std::path::PathBuf> {
    #[cfg(windows)]
    {
        std::env::var_os("USERPROFILE")
            .filter(|value| !value.is_empty())
            .or_else(|| std::env::var_os("HOME").filter(|value| !value.is_empty()))
            .map(std::path::PathBuf::from)
    }
    #[cfg(not(windows))]
    {
        std::env::var_os("HOME")
            .filter(|value| !value.is_empty())
            .map(std::path::PathBuf::from)
    }
}

/// 解析 Hare 应用数据目录。
///
/// - 标准模式：`$HOME/.hare`（与 platform path_resolver 一致）
/// - 便携模式（`feature = "portable"`）：可执行文件所在目录
fn dirs_data() -> Result<std::path::PathBuf> {
    #[cfg(feature = "portable")]
    {
        let exe = std::env::current_exe().context("无法获取当前可执行文件路径")?;
        let dir = exe
            .parent()
            .map(|p| p.to_path_buf())
            .context("可执行文件路径没有父目录")?;
        Ok(dir)
    }
    #[cfg(not(feature = "portable"))]
    {
        let home = home_dir().context("无法获取用户 Home 目录")?;
        Ok(home.join(".hare"))
    }
}

#[cfg(test)]
mod dirs_data_tests {
    use super::dirs_data;

    #[test]
    #[cfg(feature = "portable")]
    fn dirs_data_portable_is_exe_dir() {
        let got = dirs_data().expect("portable dirs_data");
        let exe_dir = std::env::current_exe()
            .unwrap()
            .parent()
            .unwrap()
            .to_path_buf();
        assert_eq!(got, exe_dir);
    }

    #[test]
    #[cfg(not(feature = "portable"))]
    fn dirs_data_standard_is_home_dot_hare() {
        let got = dirs_data().expect("standard dirs_data");
        let expected = super::home_dir().unwrap().join(".hare");
        assert_eq!(got, expected);
    }
}
