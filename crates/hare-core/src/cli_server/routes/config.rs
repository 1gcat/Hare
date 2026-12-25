use axum::Json;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::IntoResponse;
use hare_plugin_api::config::ConfigError;
use std::sync::Arc;

use crate::state::app_state::AppState;

pub async fn list_components(State(state): State<Arc<AppState>>) -> Json<serde_json::Value> {
    let cm = state.get_config_manager();
    let components = cm.get_all_components();
    Json(serde_json::to_value(components).unwrap_or_default())
}

pub async fn get_schema(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> Json<serde_json::Value> {
    let cm = state.get_config_manager();
    let schema = cm.get_component_schema(&id);
    Json(serde_json::to_value(schema).unwrap_or_default())
}

pub async fn get_settings(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> Json<serde_json::Value> {
    let cm = state.get_config_manager();
    let settings = cm.get_settings(&id).unwrap_or(serde_json::Value::Null);
    Json(settings)
}

pub async fn get_actions(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> Json<serde_json::Value> {
    let cm = state.get_config_manager();
    let actions = cm.get_config_actions(&id);
    Json(serde_json::to_value(actions).unwrap_or_default())
}

/// 写入配置组件设置：校验 → 应用 → 持久化（与 GUI 设置页同一条 `apply_settings` 路径）。
///
/// 请求体为完整 settings JSON（可先 GET 再改字段）。非法值返回 400，未知组件 404。
pub async fn set_settings(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    Json(settings): Json<serde_json::Value>,
) -> impl IntoResponse {
    let cm = state.get_config_manager();
    match cm.apply_settings(&id, settings).await {
        Ok(()) => (
            StatusCode::OK,
            Json(serde_json::json!({ "ok": true, "id": id })),
        )
            .into_response(),
        Err(ConfigError::NotFound(msg)) => (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({ "ok": false, "error": msg })),
        )
            .into_response(),
        Err(ConfigError::ValidationFailed(msg)) => (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "ok": false, "error": msg })),
        )
            .into_response(),
        Err(ConfigError::InvalidValue { key, message }) => (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({
                "ok": false,
                "error": format!("Invalid setting value for key '{key}': {message}")
            })),
        )
            .into_response(),
        Err(err) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({ "ok": false, "error": err.to_string() })),
        )
            .into_response(),
    }
}
