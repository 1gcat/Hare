use axum::Extension;
use axum::Json;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::IntoResponse;
use serde::Deserialize;
use std::sync::Arc;

use crate::cli_server::middleware::TraceId;
use crate::plugin_framework::SessionDispatcherError;
use crate::state::app_state::AppState;

#[derive(Debug, Deserialize)]
pub struct QueryRequest {
    #[serde(rename = "rawQuery", default)]
    pub raw_query: String,
}

pub async fn handle(
    State(state): State<Arc<AppState>>,
    Extension(trace_id): Extension<TraceId>,
    Json(req): Json<QueryRequest>,
) -> impl IntoResponse {
    let query = hare_plugin_api::Query {
        id: trace_id.0.clone(),
        raw_query: req.raw_query.clone(),
        search_term: req.raw_query.to_lowercase(),
        confirm: false,
        is_paste: false,
    };

    match state
        .get_session_dispatcher()
        .route_query_cli(&trace_id.0, &query)
        .await
    {
        Ok(routed) => (StatusCode::OK, Json(routed.response)).into_response(),
        Err(e) => {
            tracing::error!(trace_id = %trace_id.0, error = %e, "CLI 查询流程执行失败");
            let (status, code) = map_query_error(&e);
            (
                status,
                Json(serde_json::json!({
                    "ok": false,
                    "code": code,
                    "error": e.to_string(),
                    "traceId": trace_id.0,
                })),
            )
                .into_response()
        }
    }
}

/// 将 `SessionDispatcherError` 映射为 CLI HTTP 状态码与稳定错误码。
fn map_query_error(err: &SessionDispatcherError) -> (StatusCode, &'static str) {
    match err {
        SessionDispatcherError::InvalidPayload(_) => (StatusCode::BAD_REQUEST, "INVALID_PAYLOAD"),
        SessionDispatcherError::CandidateNotFound(_) => {
            (StatusCode::NOT_FOUND, "CANDIDATE_NOT_FOUND")
        }
        SessionDispatcherError::InvalidState(_) => (StatusCode::CONFLICT, "INVALID_STATE"),
        SessionDispatcherError::NotInitialized(_) => {
            (StatusCode::SERVICE_UNAVAILABLE, "NOT_INITIALIZED")
        }
        SessionDispatcherError::PluginError(_) | SessionDispatcherError::ExecutionError(_) => {
            (StatusCode::BAD_GATEWAY, "PLUGIN_ERROR")
        }
        SessionDispatcherError::Internal(_) => {
            (StatusCode::INTERNAL_SERVER_ERROR, "INTERNAL_ERROR")
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli_server::middleware::trace_middleware;
    use async_trait::async_trait;
    use axum::{Router, middleware, routing::post};
    use hare_plugin_api::config::{ComponentCore, ComponentType, Configurable, SettingDefinition};
    use hare_plugin_api::{
        Plugin, PluginContext, PluginError, PluginHandle, PluginKind, PluginMetadata, PluginMode,
        Query, QueryResponse,
    };
    use tokio::net::TcpListener;

    struct FailingPlugin {
        core: ComponentCore,
    }

    #[async_trait]
    impl Configurable for FailingPlugin {
        fn core(&self) -> &ComponentCore {
            &self.core
        }
        fn setting_schema(&self) -> Vec<SettingDefinition> {
            Vec::new()
        }
    }

    #[async_trait]
    impl Plugin for FailingPlugin {
        async fn init(
            &self,
            _ctx: &PluginContext,
            _handle: Option<Arc<PluginHandle>>,
        ) -> Result<(), PluginError> {
            Ok(())
        }
        async fn query(
            &self,
            _ctx: &PluginContext,
            _query: &Query,
        ) -> Result<QueryResponse, PluginError> {
            Err(PluginError::QueryFailed("boom failed".to_string()))
        }
        async fn execute_action(
            &self,
            _ctx: &PluginContext,
            _action_id: &str,
            _payload: serde_json::Value,
        ) -> Result<(), PluginError> {
            Ok(())
        }
    }

    #[test]
    fn cli_query_endpoint_returns_structured_error_json_on_failure() {
        crate::runtime::block_on(async {
            // 注册命中触发词 "boom" 即返回错误的测试插件，验证 /v1/query 透传结构化错误而非吞成 Empty；
            // 先标记候选已就绪避免测试空等 60s 预热超时窗口。
            let state = Arc::new(AppState::new());
            state.get_session_dispatcher().refresh_candidates().await;
            let plugin = Arc::new(FailingPlugin {
                core: ComponentCore::new(
                    "com.example.failing".into(),
                    "Failing".into(),
                    String::new(),
                    ComponentType::Plugin,
                    10,
                ),
            });
            let metadata = Arc::new(PluginMetadata {
                id: "com.example.failing".into(),
                name: "Failing".into(),
                version: "1.0.0".into(),
                description: String::new(),
                author: "tester".into(),
                trigger_keywords: vec!["boom".into()],
                trigger_description: None,
                supported_os: vec!["windows".into(), "linux".into(), "macos".into()],
                priority: 10,
                kind: PluginKind::ThirdParty,
                hotkey: None,
                icon: None,
                mode: PluginMode::Inline,
                match_rules: Vec::new(),
            });
            state
                .get_session_dispatcher()
                .register_plugin(plugin, metadata, true);

            let app = Router::new()
                .route("/v1/query", post(handle))
                .with_state(state)
                .layer(middleware::from_fn(trace_middleware));

            let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
            let addr = listener.local_addr().expect("addr");
            let server = crate::runtime::spawn(async move {
                let _ = axum::serve(listener, app).await;
            });

            let client = reqwest::Client::new();
            let resp = client
                .post(format!("http://{addr}/v1/query"))
                .json(&serde_json::json!({ "rawQuery": "boom test" }))
                .send()
                .await
                .expect("send request");
            let status = resp.status();
            let body: serde_json::Value = resp.json().await.expect("json error body");

            assert!(
                !status.is_success(),
                "查询失败不应返回成功状态码，实际 {status}, body={body}"
            );
            assert_eq!(body.get("ok").and_then(|v| v.as_bool()), Some(false));
            assert_eq!(
                body.get("code").and_then(|v| v.as_str()),
                Some("PLUGIN_ERROR")
            );
            let err_msg = body.get("error").and_then(|v| v.as_str()).unwrap_or("");
            assert!(
                err_msg.contains("boom failed"),
                "结构化错误响应应透传错误细节: {body}"
            );

            server.abort();
        });
    }
}
