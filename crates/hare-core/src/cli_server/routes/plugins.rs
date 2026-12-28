use axum::Json;
use axum::extract::{Path, Query, State};
use serde::Deserialize;
use std::sync::Arc;

use crate::runtime;
use crate::state::app_state::AppState;
use hare_plugin_api::plugin::{PluginInfo, PluginKind};
use hare_plugin_protocol::Manifest;

/// 插件日志默认回读行数。
const DEFAULT_LOG_TAIL_LINES: usize = 50;
/// 插件日志最小回读行数。
const MIN_LOG_TAIL_LINES: usize = 1;
/// 插件日志最大回读行数上限。
const MAX_LOG_TAIL_LINES: usize = 500;

/// 日志查询参数（`?tail=N`）。
#[derive(Debug, Deserialize)]
pub struct LogsQuery {
    /// 请求返回的末尾日志行数；缺省 50，服务端钳位至 `1..=500`。
    #[serde(default)]
    pub tail: Option<usize>,
}

/// GET /v1/plugins — 列出所有已安装第三方插件。
///
/// 复用 PluginManager::list_plugins（与设置页插件列表同源同口径），
/// 仅过滤内置条目以保持 CLI 只读查询的既有契约。
pub async fn handle_list(State(state): State<Arc<AppState>>) -> Json<Vec<PluginInfo>> {
    let pm = state.get_plugin_manager();
    let cm = state.get_config_manager();
    let dispatcher = state.get_session_dispatcher();

    let list = pm
        .list_plugins(&cm, dispatcher)
        .into_iter()
        .filter(|i| i.kind != PluginKind::Builtin)
        .collect();
    Json(list)
}

/// GET /v1/plugins/:id/manifest
pub async fn handle_get_manifest(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> Json<Option<Manifest>> {
    let pm = state.get_plugin_manager();
    Json(pm.get_manifest(&id))
}

/// GET /v1/plugins/:id/logs?tail=N
pub async fn handle_get_logs(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    Query(query): Query<LogsQuery>,
) -> Json<serde_json::Value> {
    let pm = state.get_plugin_manager();
    let tail = query
        .tail
        .unwrap_or(DEFAULT_LOG_TAIL_LINES)
        .clamp(MIN_LOG_TAIL_LINES, MAX_LOG_TAIL_LINES);
    let logs = runtime::spawn_blocking(move || pm.get_logs(&id, tail).unwrap_or_default())
        .await
        .unwrap_or_default();
    Json(serde_json::json!({ "logs": logs }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::plugin_framework::plugin_manager::PluginManager;
    use axum::{Router, routing::get};
    use std::collections::HashSet;
    use tokio::net::TcpListener;

    #[test]
    fn cli_logs_endpoint_parses_and_clamps_tail_between_1_and_500() {
        crate::runtime::block_on(async {
            let dir = tempfile::tempdir().expect("tempdir");
            let pm = Arc::new(PluginManager::new());
            pm.init_host_manager(dir.path(), HashSet::new());

            let log_dir = dir.path().join("plugin-logs");
            std::fs::create_dir_all(&log_dir).expect("create log dir");
            let lines: Vec<String> = (1..=600).map(|i| format!("line-{i:03}")).collect();
            std::fs::write(log_dir.join("com.example.logs.log"), lines.join("\n"))
                .expect("write log file");

            let state = Arc::new(AppState::new());
            state.set_plugin_manager(pm);

            let app = Router::new()
                .route("/v1/plugins/{id}/logs", get(handle_get_logs))
                .with_state(state);
            let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
            let addr = listener.local_addr().expect("addr");
            let server = crate::runtime::spawn(async move {
                let _ = axum::serve(listener, app).await;
            });

            let client = reqwest::Client::new();
            let base = format!("http://{addr}");

            // 默认 50 行
            let def: serde_json::Value = client
                .get(format!("{base}/v1/plugins/com.example.logs/logs"))
                .send()
                .await
                .unwrap()
                .json()
                .await
                .unwrap();
            let def_arr = def["logs"].as_array().unwrap();
            assert_eq!(def_arr.len(), 50);
            assert_eq!(def_arr[0].as_str(), Some("line-551"));

            // 显式 tail=10
            let tail_10: serde_json::Value = client
                .get(format!("{base}/v1/plugins/com.example.logs/logs?tail=10"))
                .send()
                .await
                .unwrap()
                .json()
                .await
                .unwrap();
            let arr_10 = tail_10["logs"].as_array().unwrap();
            assert_eq!(arr_10.len(), 10);
            assert_eq!(arr_10[0].as_str(), Some("line-591"));

            // tail=9999 钳位到 500
            let tail_max: serde_json::Value = client
                .get(format!("{base}/v1/plugins/com.example.logs/logs?tail=9999"))
                .send()
                .await
                .unwrap()
                .json()
                .await
                .unwrap();
            let arr_max = tail_max["logs"].as_array().unwrap();
            assert_eq!(arr_max.len(), 500);
            assert_eq!(arr_max[0].as_str(), Some("line-101"));

            // tail=0 钳位到 1
            let tail_min: serde_json::Value = client
                .get(format!("{base}/v1/plugins/com.example.logs/logs?tail=0"))
                .send()
                .await
                .unwrap()
                .json()
                .await
                .unwrap();
            let arr_min = tail_min["logs"].as_array().unwrap();
            assert_eq!(arr_min.len(), 1);
            assert_eq!(arr_min[0].as_str(), Some("line-600"));

            server.abort();
        });
    }
}
