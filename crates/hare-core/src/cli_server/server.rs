//! CLI HTTP server — local HTTP API with bearer token auth.

use axum::Router;
use axum::middleware;
use axum::routing::{get, post};
use std::path::Path;
use std::sync::{Arc, LazyLock};
use tokio::net::TcpListener;
use tokio::sync::Mutex;
use tokio::task::JoinHandle;
use tracing::{error, info, warn};

use super::middleware::trace_middleware;
use super::routes;
use crate::core::cli_token::{
    CliToken, generate_token_string, persist_cli_token, remove_cli_token_file,
};
use crate::runtime;
use crate::state::app_state::AppState;

/// 运行中的服务句柄（仅本模块使用）：停用时取消 serve 任务并释放端口。
struct RunningServer {
    /// 监听端口（已落盘到 cli-token.json）。
    port: u16,
    /// serve 任务句柄；abort 并 await 后端口已释放。
    task: JoinHandle<()>,
}

/// 进程内唯一的运行句柄；`None` 表示未监听。
static RUNNING: LazyLock<Mutex<Option<RunningServer>>> = LazyLock::new(|| Mutex::new(None));

/// Auth middleware — validates Bearer token.
async fn auth_middleware(
    axum::extract::State(token): axum::extract::State<String>,
    headers: axum::http::HeaderMap,
    request: axum::extract::Request,
    next: middleware::Next,
) -> Result<axum::response::Response, axum::http::StatusCode> {
    let auth_header = headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "));

    if auth_header == Some(&token) {
        Ok(next.run(request).await)
    } else {
        Err(axum::http::StatusCode::UNAUTHORIZED)
    }
}

/// 按设置启用或停用 CLI HTTP 服务（幂等，启动阶段与设置变更时调用）。
///
/// 启用时绑定端口、落盘 token 并缓存到 `AppState`；停用时中止服务、清除内存 token 并删除 `cli-token.json`。
///
/// 返回：启用时绑定/落盘失败的错误；停用恒成功（删除文件失败仅记告警日志）。
pub async fn apply_enabled(
    state: Arc<AppState>,
    data_dir: &Path,
    enabled: bool,
) -> Result<(), anyhow::Error> {
    let mut slot = RUNNING.lock().await;
    apply_enabled_locked(&mut slot, state, data_dir, enabled).await
}

/// 获取 `RUNNING` 串行锁后再读取最新配置开关并收敛 CLI HTTP 服务启停状态（幂等）。
///
/// 在持锁临界区内调用 `read_enabled` 获取权威目标态，避免并发快速切换配置时
/// 先发出的异步任务晚于后发出的任务获得锁导致最终状态与配置相反。
///
/// 参数：`state` - 应用全局状态；`data_dir` - token 持久化目录；
///       `read_enabled` - 获取锁后实时读取最新目标开关的回调。
/// 返回：启用时绑定或落盘失败的错误；停用恒成功。
pub async fn apply_enabled_with<F>(
    state: Arc<AppState>,
    data_dir: &Path,
    read_enabled: F,
) -> Result<(), anyhow::Error>
where
    F: FnOnce(&AppState) -> bool,
{
    let mut slot = RUNNING.lock().await;
    let enabled = read_enabled(&state);
    apply_enabled_locked(&mut slot, state, data_dir, enabled).await
}

/// 在已持有 `RUNNING` 锁的前提下执行启停收敛（含经 `spawn_blocking` 异步删除 token 文件）。
/// 参数：`slot` - `RUNNING` 互斥锁守卫；`state` - 应用全局状态；`data_dir` - 数据目录；`enabled` - 目标状态。
/// 返回：成功返回 `Ok(())`；启用时绑定或落盘失败返回错误。
async fn apply_enabled_locked(
    slot: &mut Option<RunningServer>,
    state: Arc<AppState>,
    data_dir: &Path,
    enabled: bool,
) -> Result<(), anyhow::Error> {
    if enabled {
        if slot.is_none() {
            *slot = Some(start(state, data_dir).await?);
        }
    } else {
        if let Some(server) = slot.take() {
            // 取消任务即释放监听器，返回时端口已关闭。
            server.task.abort();
            let _ = server.task.await;
            info!("CLI HTTP 服务器已停止（原端口 {}）", server.port);
        }
        state.clear_cli_token();
        let dir = data_dir.to_path_buf();
        match runtime::spawn_blocking(move || remove_cli_token_file(&dir)).await {
            Ok(Ok(())) => {}
            Ok(Err(e)) => warn!("删除 CLI token 文件失败: {e}"),
            Err(e) => warn!("删除 CLI token 文件后台任务异常中止: {e}"),
        }
    }
    Ok(())
}

/// 在 127.0.0.1:0 启动服务并返回可停止的运行句柄。
async fn start(state: Arc<AppState>, data_dir: &Path) -> Result<RunningServer, anyhow::Error> {
    let token = generate_token_string();
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let port = listener.local_addr()?.port();

    let cli_token = CliToken {
        host: "127.0.0.1".to_string(),
        port,
        token: token.clone(),
        started_at: chrono::Utc::now().to_rfc3339(),
    };
    let cli_token_for_disk = cli_token.clone();
    let dir = data_dir.to_path_buf();
    runtime::spawn_blocking(move || persist_cli_token(&cli_token_for_disk, &dir))
        .await
        .map_err(|e| anyhow::anyhow!("写入 CLI token 后台任务异常中止: {e}"))??;

    // Cache the token in AppState so the `cli_get_info` IPC command can serve it.
    state.set_cli_token(cli_token);

    let app_state = state.clone();

    let app = Router::new()
        // Health check
        .route("/v1/ping", get(routes::ping::handle))
        // Search & Session
        .route("/v1/query", post(routes::query::handle))
        .route("/v1/session/mode", get(routes::session::get_mode))
        .route(
            "/v1/candidates/count",
            get(routes::session::get_candidates_count),
        )
        // Config — read only
        .route(
            "/v1/config/components",
            get(routes::config::list_components),
        )
        .route("/v1/config/{id}/schema", get(routes::config::get_schema))
        .route(
            "/v1/config/{id}/settings",
            get(routes::config::get_settings).put(routes::config::set_settings),
        )
        .route("/v1/config/{id}/actions", get(routes::config::get_actions))
        // Plugin Management — read only
        .route("/v1/plugins", get(routes::plugins::handle_list))
        .route(
            "/v1/plugins/{id}/manifest",
            get(routes::plugins::handle_get_manifest),
        )
        .route(
            "/v1/plugins/{id}/logs",
            get(routes::plugins::handle_get_logs),
        )
        .with_state(app_state)
        .layer(middleware::from_fn_with_state(
            token.clone(),
            auth_middleware,
        ))
        .layer(middleware::from_fn(trace_middleware));

    info!("CLI HTTP server listening on 127.0.0.1:{}", port);

    let task = runtime::spawn(async move {
        // serve 只在 accept 异常或被停用时退出；失败仅记日志，避免静默杀掉任务。
        if let Err(e) = axum::serve(listener, app).await {
            error!("CLI HTTP server exited with error: {e}");
        }
    });

    Ok(RunningServer { port, task })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 串行化共享进程级单例 `RUNNING` 的单元测试，避免并行测试互相干扰。
    static TEST_LOCK: parking_lot::Mutex<()> = parking_lot::Mutex::new(());

    /// 启停开关：启用后落盘 token 并监听；停用后端口释放；可重复启停。
    ///
    /// 单测试串行覆盖（运行句柄是进程级单例），在进程级 runtime 内执行以贴合生产链路。
    #[test]
    fn apply_enabled_starts_and_stops_listening() {
        let _guard = TEST_LOCK.lock();
        crate::runtime::block_on(async {
            let dir = tempfile::tempdir().unwrap();
            let state = Arc::new(AppState::new());

            apply_enabled(state.clone(), dir.path(), true)
                .await
                .unwrap();
            let port = state.get_cli_token().expect("启用后应缓存连接信息").port;
            assert!(dir.path().join("cli-token.json").exists());
            assert!(probe(port), "启用后端口 {port} 未监听");

            apply_enabled(state.clone(), dir.path(), false)
                .await
                .unwrap();
            assert!(!probe(port), "停用后端口 {port} 仍在监听");

            apply_enabled(state.clone(), dir.path(), true)
                .await
                .unwrap();
            let reopened = state
                .get_cli_token()
                .expect("重新启用后应缓存连接信息")
                .port;
            assert!(probe(reopened), "重新启用后端口 {reopened} 未监听");
            apply_enabled(state, dir.path(), false).await.unwrap();
        });
    }

    /// 停用 CLI 服务时必须同步清除内存中的 token 缓存并删除磁盘上的 `cli-token.json`。
    #[test]
    fn apply_enabled_false_clears_memory_token_and_removes_disk_file() {
        let _guard = TEST_LOCK.lock();
        crate::runtime::block_on(async {
            let dir = tempfile::tempdir().unwrap();
            let state = Arc::new(AppState::new());

            apply_enabled(state.clone(), dir.path(), true)
                .await
                .unwrap();
            assert!(state.get_cli_token().is_some());
            assert!(dir.path().join("cli-token.json").exists());

            apply_enabled(state.clone(), dir.path(), false)
                .await
                .unwrap();
            assert!(state.get_cli_token().is_none(), "停用后内存 token 应被清除");
            assert!(
                !dir.path().join("cli-token.json").exists(),
                "停用后 cli-token.json 应被删除"
            );

            // 即使服务未运行，停用也应幂等清理残留的 cli-token.json
            std::fs::write(dir.path().join("cli-token.json"), b"{}").unwrap();
            apply_enabled(state.clone(), dir.path(), false)
                .await
                .unwrap();
            assert!(state.get_cli_token().is_none());
            assert!(!dir.path().join("cli-token.json").exists());
        });
    }

    /// 回归测试 [M-07]：`apply_enabled_with` 在持锁后实时读取权威开关，并发切换时最终必收敛到权威值。
    #[test]
    fn apply_enabled_with_converges_to_authoritative_flag_under_concurrent_toggles() {
        use std::sync::atomic::{AtomicBool, Ordering};

        let _guard = TEST_LOCK.lock();
        runtime::block_on(async {
            let dir = tempfile::tempdir().unwrap();
            let state = Arc::new(AppState::new());
            let desired = Arc::new(AtomicBool::new(true));

            // 连续模拟 true -> false -> true -> false 并发提交，最终权威值为 false
            let mut tasks = Vec::new();
            for next in [true, false, true, false] {
                desired.store(next, Ordering::SeqCst);
                let state = state.clone();
                let dir_path = dir.path().to_path_buf();
                let flag = desired.clone();
                tasks.push(runtime::spawn(async move {
                    apply_enabled_with(state, &dir_path, move |_| flag.load(Ordering::SeqCst)).await
                }));
            }
            for task in tasks {
                task.await.unwrap().unwrap();
            }

            assert!(
                state.get_cli_token().is_none(),
                "最终权威开关为 false，服务必须处于停止态且无残留内存 token"
            );
            assert!(!dir.path().join("cli-token.json").exists());
        });
    }

    /// 同步探测端口是否在监听（async connect 在 block_on 下不可用）。
    fn probe(port: u16) -> bool {
        std::net::TcpStream::connect_timeout(
            &format!("127.0.0.1:{port}").parse().unwrap(),
            std::time::Duration::from_millis(500),
        )
        .is_ok()
    }
}
