//! HTTP API. Internal only: no auth, no Ingress (DESIGN.md sections 8 and 10).

use std::time::Duration;

use axum::extract::{Request, State};
use axum::http::{HeaderName, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::PgPool;
use tower::ServiceBuilder;
use tower_http::request_id::{MakeRequestUuid, PropagateRequestIdLayer, SetRequestIdLayer};
use tower_http::timeout::TimeoutLayer;
use tower_http::trace::TraceLayer;
use tracing::{info_span, warn};

use crate::config::Config;
use crate::stash::Stash;
use crate::sync::{self, Kind, Options, SyncLock};

const REQUEST_ID: HeaderName = HeaderName::from_static("x-request-id");

#[derive(Clone)]
pub struct AppState {
    pub pool: PgPool,
    /// None when running without Stash (`serve --no-sync` on seeded data).
    pub stash: Option<Stash>,
    pub cfg: Config,
    pub store: std::sync::Arc<crate::features::Store>,
}

pub fn router(state: AppState) -> Router {
    let mut app = Router::new()
        .route("/healthz", get(|| async { "ok" }))
        .route("/readyz", get(readyz))
        .route("/v1/sync", post(start_sync));
    if state.cfg.debug {
        app = app
            .route(
                "/debug",
                get(|| async { axum::response::Redirect::permanent("/debug/") }),
            )
            .route("/debug/", get(crate::debug::page))
            .nest("/debug", crate::debug::router());
    }
    app.with_state(state).layer(
        ServiceBuilder::new()
            // The shim sends x-request-id; generate one for anything else.
            .layer(SetRequestIdLayer::new(REQUEST_ID, MakeRequestUuid))
            .layer(TraceLayer::new_for_http().make_span_with(|req: &Request| {
                let id = req
                    .headers()
                    .get(REQUEST_ID)
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or("-");
                info_span!("http", method = %req.method(), path = req.uri().path(), request_id = id)
            }))
            .layer(PropagateRequestIdLayer::new(REQUEST_ID))
            .layer(TimeoutLayer::with_status_code(
                StatusCode::GATEWAY_TIMEOUT,
                Duration::from_secs(30),
            )),
    )
}

/// An error as `{"error": "..."}` with a status code.
pub struct ApiError(pub StatusCode, pub String);

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (self.0, Json(json!({ "error": self.1 }))).into_response()
    }
}

impl From<anyhow::Error> for ApiError {
    fn from(e: anyhow::Error) -> Self {
        warn!(error = %e, "request failed");
        ApiError(StatusCode::INTERNAL_SERVER_ERROR, e.to_string())
    }
}

impl From<sqlx::Error> for ApiError {
    fn from(e: sqlx::Error) -> Self {
        anyhow::Error::from(e).into()
    }
}

async fn readyz(State(s): State<AppState>) -> Result<&'static str, ApiError> {
    sqlx::query("SELECT 1")
        .execute(&s.pool)
        .await
        .map_err(|e| ApiError(StatusCode::SERVICE_UNAVAILABLE, format!("database: {e}")))?;
    if s.store.get().is_none() {
        return Err(ApiError(
            StatusCode::SERVICE_UNAVAILABLE,
            "no snapshot loaded yet".into(),
        ));
    }
    Ok("ready")
}

#[derive(Deserialize)]
struct SyncRequest {
    kind: SyncRequestKind,
}

#[derive(Deserialize, Clone, Copy)]
#[serde(rename_all = "lowercase")]
enum SyncRequestKind {
    Full,
    Incremental,
}

async fn start_sync(
    State(s): State<AppState>,
    Json(req): Json<SyncRequest>,
) -> Result<(StatusCode, Json<Value>), ApiError> {
    let Some(stash) = s.stash.clone() else {
        return Err(ApiError(
            StatusCode::SERVICE_UNAVAILABLE,
            "STASH_URL is not set".into(),
        ));
    };
    let Some(lock) = SyncLock::try_acquire(&s.pool).await? else {
        return Err(ApiError(
            StatusCode::CONFLICT,
            "another sync is running".into(),
        ));
    };
    let kinds: &'static [Kind] = match req.kind {
        SyncRequestKind::Full => &[Kind::Full],
        SyncRequestKind::Incremental => &[Kind::Metadata, Kind::Activity],
    };
    tokio::spawn(async move {
        for &kind in kinds {
            // Errors are logged and recorded in sync_state by run_locked.
            let _ = sync::run_locked(&s.pool, &stash, &s.cfg, kind, Options::default()).await;
        }
        lock.release().await;
    });
    Ok((StatusCode::ACCEPTED, Json(json!({ "accepted": true }))))
}
