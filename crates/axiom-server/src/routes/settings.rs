use crate::error::AppResult;
use crate::middleware::auth::AuthUser;
use crate::state::AppState;
use axum::extract::{Path, State};
use axum::routing::{delete, get};
use axum::{Json, Router};
use axiom_shared::prompts::all_default_prompts;
use serde_json::{json, Value};

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/", get(get_settings).put(put_settings))
        .route("/prompts/defaults", get(get_prompt_defaults))
        .route("/prompts/{key}", delete(reset_prompt_handler))
}

async fn get_settings(user: AuthUser, State(state): State<AppState>) -> AppResult<Json<Value>> {
    let settings = state.settings.get_user_settings_json(&user.id).await?;
    Ok(Json(settings))
}

async fn put_settings(
    user: AuthUser,
    State(state): State<AppState>,
    Json(patch): Json<Value>,
) -> AppResult<Json<Value>> {
    let updated = state.settings.update_user_settings(&user.id, patch).await?;
    state
        .audit
        .record(
            Some(&user.id),
            "SETTINGS_UPDATED",
            "settings",
            Some(&user.id),
            json!({}),
        )
        .await;
    state.sla.notify_wake();
    Ok(Json(updated))
}

async fn get_prompt_defaults(_user: AuthUser) -> Json<Value> {
    Json(json!(all_default_prompts()))
}

async fn reset_prompt_handler(
    user: AuthUser,
    State(state): State<AppState>,
    Path(key): Path<String>,
) -> AppResult<Json<Value>> {
    let default_val = state.settings.reset_prompt(&user.id, &key).await?;
    state
        .audit
        .record(
            Some(&user.id),
            "PROMPT_RESET",
            "settings",
            Some(&key),
            json!({ "key": key }),
        )
        .await;
    Ok(Json(json!({ "key": key, "value": default_val })))
}
