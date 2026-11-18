use axum::{
    extract::{Extension, Request, State},
    http::{header, HeaderMap, StatusCode},
    middleware::Next,
    response::{IntoResponse, Response},
    Json,
};
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::{
    error::AppError,
    remote::{
        PinAuthError, RemoteManager, TunnelRequest, UpdateRemoteSettingsRequest,
    },
    state::AppState,
};

#[derive(Debug, Serialize)]
pub struct RemoteSessionResponse {
    pub is_tunnel: bool,
    pub authenticated: bool,
    pub retry_after_secs: u64,
}

#[derive(Debug, Deserialize)]
pub struct PinAuthRequest {
    pub pin: String,
}

/// `GET /api/remote/session`
pub async fn get_session(
    State(state): State<AppState>,
    tunnel_ext: Option<Extension<TunnelRequest>>,
    headers: HeaderMap,
) -> Json<RemoteSessionResponse> {
    let is_tunnel = tunnel_ext.is_some();
    let authenticated = if !is_tunnel {
        true
    } else {
        state.remote.verify_cookie_headers(&headers)
    };
    let retry_after_secs = match tunnel_ext {
        Some(Extension(t)) => state.remote.retry_after_secs(&t.client_ip),
        None => 0,
    };

    Json(RemoteSessionResponse {
        is_tunnel,
        authenticated,
        retry_after_secs,
    })
}

/// `POST /api/remote/auth`
pub async fn auth_pin(
    State(state): State<AppState>,
    tunnel_ext: Option<Extension<TunnelRequest>>,
    Json(req): Json<PinAuthRequest>,
) -> Response {
    let is_tunnel = tunnel_ext.is_some();
    let client_ip = tunnel_ext
        .as_ref()
        .map(|Extension(t)| t.client_ip.as_str())
        .unwrap_or("127.0.0.1");

    match state
        .remote
        .verify_pin_and_issue_cookie(client_ip, &req.pin, is_tunnel)
    {
        Ok(cookie_value) => (
            StatusCode::OK,
            [(header::SET_COOKIE, cookie_value)],
            Json(json!({ "ok": true, "authenticated": true })),
        )
            .into_response(),
        Err(PinAuthError::InvalidPin { remaining_attempts }) => (
            StatusCode::UNAUTHORIZED,
            Json(json!({
                "error": "Invalid PIN",
                "remaining_attempts": remaining_attempts,
            })),
        )
            .into_response(),
        Err(PinAuthError::RateLimited { retry_after_secs }) => (
            StatusCode::TOO_MANY_REQUESTS,
            [(header::RETRY_AFTER, retry_after_secs.to_string())],
            Json(json!({
                "error": format!("Too many failed attempts. Try again in {retry_after_secs}s"),
                "retry_after_secs": retry_after_secs,
            })),
        )
            .into_response(),
    }
}

/// `POST /api/remote/logout`
pub async fn logout(tunnel_ext: Option<Extension<TunnelRequest>>) -> Response {
    let is_tunnel = tunnel_ext.is_some();
    (
        StatusCode::OK,
        [(header::SET_COOKIE, RemoteManager::logout_cookie(is_tunnel))],
        Json(json!({ "ok": true, "authenticated": false })),
    )
        .into_response()
}

/// `GET /api/remote/settings` (local-only)
pub async fn get_settings(
    State(state): State<AppState>,
    tunnel_ext: Option<Extension<TunnelRequest>>,
) -> Response {
    if tunnel_ext.is_some() {
        return (
            StatusCode::FORBIDDEN,
            Json(json!({ "error": "Remote settings can only be accessed locally" })),
        )
            .into_response();
    }
    Json(state.remote.get_settings_public()).into_response()
}

/// `PUT /api/remote/settings` (local-only)
pub async fn update_settings(
    State(state): State<AppState>,
    tunnel_ext: Option<Extension<TunnelRequest>>,
    Json(payload): Json<UpdateRemoteSettingsRequest>,
) -> Result<Response, AppError> {
    if tunnel_ext.is_some() {
        return Ok((
            StatusCode::FORBIDDEN,
            Json(json!({ "error": "Remote settings can only be modified locally" })),
        )
            .into_response());
    }
    let updated = state.remote.update_settings(payload).await?;
    Ok(Json(updated).into_response())
}

/// Middleware enforcing PIN session authentication and blocking local-only endpoints for tunnelled requests.
pub async fn tunnel_auth_middleware(
    State(state): State<AppState>,
    req: Request,
    next: Next,
) -> Response {
    if req.extensions().get::<TunnelRequest>().is_none() {
        return next.run(req).await;
    }

    let path = req.uri().path();
    if path == "/api/open-rules-folder"
        || path == "/api/projects/pick-folder"
        || path == "/api/remote/settings"
        || path.starts_with("/api/remote/settings/")
    {
        return (
            StatusCode::FORBIDDEN,
            Json(json!({ "error": "This endpoint is disabled over remote tunnel" })),
        )
            .into_response();
    }

    if path == "/api/health"
        || path == "/api/remote/session"
        || path == "/api/remote/auth"
        || path == "/api/remote/logout"
        || (!path.starts_with("/api/") && path != "/api")
    {
        return next.run(req).await;
    }

    if !state.remote.verify_cookie_headers(req.headers()) {
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({ "error": "Remote authentication required" })),
        )
            .into_response();
    }

    next.run(req).await
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use axum::{
        body::Body,
        http::{header, Method, Request, StatusCode},
    };
    use http_body_util::BodyExt;
    use sqlx::sqlite::SqlitePoolOptions;
    use tower::ServiceExt;

    use super::*;
    use crate::api::{router, router_with_dist};
    use crate::remote::{RemoteManager, TunnelRequest, DEFAULT_PIN};

    async fn test_state() -> AppState {
        let pool = SqlitePoolOptions::new()
            .connect("sqlite::memory:")
            .await
            .expect("in-memory sqlite");
        sqlx::migrate!("./migrations")
            .run(&pool)
            .await
            .expect("migrations");
        let base = std::env::temp_dir().join(format!("h2k_api_remote_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&base).expect("create temp dir");
        let remote = Arc::new(
            RemoteManager::init(&pool, &base)
                .await
                .expect("init remote manager"),
        );
        AppState::new(
            pool,
            base.join("snaps"),
            base.join("attach"),
            base.clone(),
        )
        .with_remote(remote)
    }

    fn tunnel_request(method: Method, uri: &str, body: Body) -> Request<Body> {
        let mut req = Request::builder()
            .method(method)
            .uri(uri)
            .body(body)
            .expect("build request");
        req.extensions_mut().insert(TunnelRequest {
            client_ip: "198.51.100.42".to_string(),
        });
        req
    }

    #[tokio::test]
    async fn local_requests_bypass_pin_and_can_manage_settings() {
        let state = test_state().await;
        let app = router(state);

        let session_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/remote/session")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(session_res.status(), StatusCode::OK);
        let body = session_res.into_body().collect().await.unwrap().to_bytes();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(json["is_tunnel"], false);
        assert_eq!(json["authenticated"], true);

        let settings_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/remote/settings")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(settings_res.status(), StatusCode::OK);

        let update_res = app
            .oneshot(
                Request::builder()
                    .method(Method::PUT)
                    .uri("/api/remote/settings")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        r#"{"enabled":true,"url":"https://worker.example.dev","pin":"7391"}"#,
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(update_res.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn tunnel_requests_enforce_pin_cookie_and_block_local_only_routes() {
        let state = test_state().await;
        let dist_dir =
            std::env::temp_dir().join(format!("h2k_dist_test_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dist_dir).unwrap();
        std::fs::write(dist_dir.join("index.html"), "<html>ok</html>").unwrap();

        let app = router_with_dist(state, dist_dir.clone());

        // Static SPA route passes without auth cookie.
        let spa_res = app
            .clone()
            .oneshot(tunnel_request(Method::GET, "/", Body::empty()))
            .await
            .unwrap();
        assert_eq!(spa_res.status(), StatusCode::OK);

        // /api/health passes without auth cookie.
        let health_res = app
            .clone()
            .oneshot(tunnel_request(Method::GET, "/api/health", Body::empty()))
            .await
            .unwrap();
        assert_eq!(health_res.status(), StatusCode::OK);

        // Local-only endpoints are forbidden (403) even before auth or with auth.
        for blocked in [
            (Method::POST, "/api/open-rules-folder"),
            (Method::POST, "/api/projects/pick-folder"),
            (Method::GET, "/api/remote/settings"),
            (Method::PUT, "/api/remote/settings"),
        ] {
            let res = app
                .clone()
                .oneshot(tunnel_request(blocked.0, blocked.1, Body::empty()))
                .await
                .unwrap();
            assert_eq!(res.status(), StatusCode::FORBIDDEN, "path {}", blocked.1);
        }

        // Protected API route fails with 401 without cookie.
        let unauth_res = app
            .clone()
            .oneshot(tunnel_request(Method::GET, "/api/chats", Body::empty()))
            .await
            .unwrap();
        assert_eq!(unauth_res.status(), StatusCode::UNAUTHORIZED);

        // Wrong PIN returns 401.
        let bad_auth = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/api/remote/auth")
                    .header(header::CONTENT_TYPE, "application/json")
                    .extension(TunnelRequest {
                        client_ip: "198.51.100.42".to_string(),
                    })
                    .body(Body::from(r#"{"pin":"0000"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(bad_auth.status(), StatusCode::UNAUTHORIZED);

        // Valid PIN sets Secure HttpOnly cookie.
        let ok_auth = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/api/remote/auth")
                    .header(header::CONTENT_TYPE, "application/json")
                    .extension(TunnelRequest {
                        client_ip: "198.51.100.42".to_string(),
                    })
                    .body(Body::from(format!(r#"{{"pin":"{DEFAULT_PIN}"}}"#)))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(ok_auth.status(), StatusCode::OK);
        let set_cookie = ok_auth
            .headers()
            .get(header::SET_COOKIE)
            .unwrap()
            .to_str()
            .unwrap()
            .to_string();
        assert!(set_cookie.contains("Secure"));
        let cookie_pair = set_cookie.split(';').next().unwrap().to_string();

        // Protected API route succeeds with valid cookie.
        let authed_chats = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::GET)
                    .uri("/api/chats")
                    .header(header::COOKIE, &cookie_pair)
                    .extension(TunnelRequest {
                        client_ip: "198.51.100.42".to_string(),
                    })
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(authed_chats.status(), StatusCode::OK);

        // Logout clears cookie.
        let logout_res = app
            .oneshot(tunnel_request(Method::POST, "/api/remote/logout", Body::empty()))
            .await
            .unwrap();
        assert_eq!(logout_res.status(), StatusCode::OK);
        let cleared = logout_res
            .headers()
            .get(header::SET_COOKIE)
            .unwrap()
            .to_str()
            .unwrap();
        assert!(cleared.contains("Max-Age=0"));

        let _ = std::fs::remove_dir_all(&dist_dir);
    }
}

