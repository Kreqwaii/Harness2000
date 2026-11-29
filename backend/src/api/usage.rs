use axum::{
    body::Body,
    extract::{Path, Request, State},
    http::{header, HeaderMap, StatusCode},
    middleware::Next,
    response::{IntoResponse, Response},
    Json,
};
use serde::Deserialize;

use crate::error::AppError;
use crate::models::GlobalEvent;
use crate::remote::TunnelRequest;
use crate::state::AppState;
use crate::usage_guard::{ClaimUrgentResponse, UsageAccessDecision, UsageGuardStatus};

#[derive(Debug, Deserialize)]
pub struct HeartbeatRequest {
    #[serde(default)]
    pub client_id: String,
    #[serde(default = "default_visible")]
    pub visible: bool,
}

fn default_visible() -> bool {
    true
}

pub async fn get_usage_status(State(state): State<AppState>) -> Json<UsageGuardStatus> {
    Json(state.usage_guard.current_status())
}

pub async fn post_usage_heartbeat(
    State(state): State<AppState>,
    Json(req): Json<HeartbeatRequest>,
) -> Result<Json<UsageGuardStatus>, AppError> {
    let (status, changed) = state
        .usage_guard
        .record_heartbeat(&req.client_id, req.visible)
        .await?;
    if changed {
        state.broadcast_event(GlobalEvent::UsageGuardUpdated {
            status: status.clone(),
        });
    }
    Ok(Json(status))
}

pub async fn post_claim_urgent_alert(
    State(state): State<AppState>,
    Path(alert_id): Path<String>,
) -> Result<Json<ClaimUrgentResponse>, AppError> {
    let (resp, changed) = state.usage_guard.claim_urgent_alert(&alert_id).await?;
    if changed {
        state.broadcast_event(GlobalEvent::UsageGuardUpdated {
            status: resp.status.clone(),
        });
    }
    Ok(Json(resp))
}

pub async fn post_dismiss_urgent_session(
    State(state): State<AppState>,
) -> Result<Json<UsageGuardStatus>, AppError> {
    let (status, changed) = state.usage_guard.dismiss_active_urgent().await?;
    if changed {
        state.broadcast_event(GlobalEvent::UsageGuardUpdated {
            status: status.clone(),
        });
    }
    Ok(Json(status))
}

/// Hard server-side enforcement layer: blocks UI API access with HTTP 423 Locked when daily limit
/// or night curfew is active, and restricts requests to strictly the single urgent chat when
/// unlocked via an urgent push alert. Direct local terminal/API requests (without browser fetch
/// headers) and background agent turns bypass this lock.
pub async fn usage_guard_middleware(
    State(state): State<AppState>,
    req: Request<Body>,
    next: Next,
) -> Response {
    if is_direct_terminal_api_request(&req) {
        return next.run(req).await;
    }

    let method = req.method().clone();
    let path = req.uri().path().to_string();

    match state.usage_guard.check_http_access(&method, &path) {
        UsageAccessDecision::Allowed => next.run(req).await,
        UsageAccessDecision::Locked(status) => (
            StatusCode::LOCKED,
            Json(serde_json::json!({
                "error": "usage_locked",
                "status": status,
            })),
        )
            .into_response(),
        UsageAccessDecision::UrgentRestricted {
            allowed_chat_id,
            status,
        } => (
            StatusCode::LOCKED,
            Json(serde_json::json!({
                "error": "usage_urgent_restricted",
                "allowed_chat_id": allowed_chat_id,
                "status": status,
            })),
        )
            .into_response(),
        UsageAccessDecision::CheckAttachmentOwnership {
            attachment_id,
            allowed_chat_id,
            status,
        } => {
            if state
                .usage_guard
                .attachment_belongs_to_chat(&attachment_id, &allowed_chat_id)
                .await
            {
                next.run(req).await
            } else {
                (
                    StatusCode::LOCKED,
                    Json(serde_json::json!({
                        "error": "usage_urgent_restricted",
                        "allowed_chat_id": allowed_chat_id,
                        "status": status,
                    })),
                )
                    .into_response()
            }
        }
    }
}

fn is_direct_terminal_api_request(req: &Request<Body>) -> bool {
    if req.extensions().get::<TunnelRequest>().is_some() {
        return false;
    }
    let headers = req.headers();
    if headers
        .get("x-harness-api-bypass")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v == "1" || v.eq_ignore_ascii_case("true"))
    {
        return true;
    }
    !has_browser_origin_headers(headers)
}

fn has_browser_origin_headers(headers: &HeaderMap) -> bool {
    headers.contains_key(header::ORIGIN)
        || headers.contains_key(header::REFERER)
        || headers.contains_key("sec-fetch-mode")
        || headers.contains_key("sec-fetch-site")
        || headers.contains_key("sec-fetch-dest")
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{routing::get, Router};
    use sqlx::sqlite::SqlitePoolOptions;
    use tower::ServiceExt;

    use crate::usage_guard::{UsageGuardConfig, UsageGuardManager};

    async fn locked_night_state() -> AppState {
        let pool = SqlitePoolOptions::new()
            .connect("sqlite::memory:")
            .await
            .expect("sqlite memory pool");
        let tmp = std::env::temp_dir().join(format!("h2k-usage-mw-{}", uuid::Uuid::new_v4()));
        let mut state = AppState::new(pool, tmp.join("snaps"), tmp.join("att"), tmp.join("cfg"));
        state.usage_guard = UsageGuardManager::new(
            state.db.clone(),
            UsageGuardConfig {
                enabled: true,
                mock_local_hour: Some(23),
                ..UsageGuardConfig::default()
            },
        );
        state
    }

    fn test_router(state: AppState) -> Router {
        Router::new()
            .route("/api/chats", get(|| async { StatusCode::OK }))
            .layer(axum::middleware::from_fn_with_state(
                state,
                usage_guard_middleware,
            ))
    }

    #[tokio::test]
    async fn browser_request_is_blocked_during_night_curfew() {
        let app = test_router(locked_night_state().await);
        let resp = app
            .oneshot(
                Request::builder()
                    .uri("/api/chats")
                    .header(header::ORIGIN, "http://127.0.0.1:5173")
                    .header("sec-fetch-mode", "cors")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::LOCKED);
    }

    #[tokio::test]
    async fn direct_terminal_api_request_bypasses_night_curfew() {
        let app = test_router(locked_night_state().await);
        let resp = app
            .oneshot(
                Request::builder()
                    .uri("/api/chats")
                    .header(header::USER_AGENT, "Mozilla/5.0 PowerShell/7.4")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn tunnel_request_never_bypasses_night_curfew() {
        let app = test_router(locked_night_state().await);
        let mut req = Request::builder()
            .uri("/api/chats")
            .body(Body::empty())
            .unwrap();
        req.extensions_mut().insert(TunnelRequest {
            client_ip: "203.0.113.10".to_string(),
        });
        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::LOCKED);
    }

    #[tokio::test]
    async fn explicit_bypass_header_allows_local_request() {
        let app = test_router(locked_night_state().await);
        let resp = app
            .oneshot(
                Request::builder()
                    .uri("/api/chats")
                    .header("x-harness-api-bypass", "1")
                    .header(header::REFERER, "http://127.0.0.1:5173/")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
    }
}
