//! HTTP API. Internal only: no auth, no Ingress (DESIGN.md sections 8 and 10).

use std::time::Duration;

use axum::extract::{Path, Query, Request, State};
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
        .route("/v1/sync", post(start_sync))
        .route("/v1/home", post(home))
        .route("/v1/related", post(related))
        .route("/v1/queue/{id}", get(queue_page))
        .route("/v1/play", post(play))
        .route("/v1/enqueue", post(enqueue))
        .route("/v1/events", post(events))
        .route("/v1/less-of", get(less_of))
        .route("/metrics", get(crate::metrics::handler));
    if state.cfg.debug {
        app = app
            .route(
                "/debug",
                get(|| async { axum::response::Redirect::permanent("/debug/") }),
            )
            .route("/debug/", get(crate::debug::page))
            .nest("/debug", crate::debug::router());
    }
    app.with_state(state).route_layer(axum::middleware::from_fn(crate::metrics::track)).layer(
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

fn snapshot(s: &AppState) -> Result<std::sync::Arc<crate::features::Snapshot>, ApiError> {
    s.store.get().ok_or_else(|| {
        ApiError(
            StatusCode::SERVICE_UNAVAILABLE,
            "recs is still loading its data; try again shortly".into(),
        )
    })
}

fn queue_error(e: crate::queues::QueueError) -> ApiError {
    use crate::queues::QueueError;
    use crate::ranker::RankError;
    match e {
        QueueError::NotFound(_) => ApiError(StatusCode::NOT_FOUND, e.to_string()),
        QueueError::Rank(RankError::UnknownScene(_)) => {
            ApiError(StatusCode::NOT_FOUND, e.to_string())
        }
        QueueError::Rank(RankError::NoFeatures(_)) => {
            ApiError(StatusCode::UNPROCESSABLE_ENTITY, e.to_string())
        }
        QueueError::Other(e) => e.into(),
    }
}

#[derive(Deserialize)]
struct RelatedRequest {
    scene_id: i32,
    #[serde(default = "default_queue_len")]
    limit: usize,
    #[serde(default = "default_page")]
    page: usize,
    #[serde(default)]
    explain: bool,
    /// Leave VR scenes out (the plugin asks unless the browser is a headset).
    #[serde(default)]
    hide_vr: bool,
}

fn default_queue_len() -> usize {
    100
}

fn default_page() -> usize {
    20
}

async fn related(
    State(s): State<AppState>,
    Json(req): Json<RelatedRequest>,
) -> Result<Json<Value>, ApiError> {
    let snap = snapshot(&s)?;
    let page = crate::queues::create_related(
        &s.pool,
        &snap,
        s.store.params(),
        req.scene_id,
        req.limit.clamp(1, 500),
        req.page.clamp(1, 200),
        crate::queues::RankOptions {
            explain: req.explain,
            hide_vr: req.hide_vr,
        },
    )
    .await
    .map_err(queue_error)?;
    Ok(Json(
        serde_json::to_value(page).map_err(anyhow::Error::from)?,
    ))
}

#[derive(Deserialize)]
struct HomeRequest {
    /// Scenes ranked into the For You feed.
    #[serde(default = "default_feed_len")]
    limit: usize,
    /// Feed items returned now; the rest come through `queue`.
    #[serde(default = "default_feed_page")]
    page: usize,
    #[serde(default = "default_page")]
    shelf: usize,
    #[serde(default)]
    explain: bool,
    #[serde(default)]
    hide_vr: bool,
}

fn default_feed_len() -> usize {
    200
}

fn default_feed_page() -> usize {
    40
}

async fn home(
    State(s): State<AppState>,
    Json(req): Json<HomeRequest>,
) -> Result<Json<Value>, ApiError> {
    let snap = snapshot(&s)?;
    let home = crate::queues::create_home(
        &s.pool,
        &snap,
        s.store.params(),
        req.limit.clamp(1, 500),
        req.page.clamp(1, 200),
        req.shelf.clamp(1, 50),
        crate::queues::RankOptions {
            explain: req.explain,
            hide_vr: req.hide_vr,
        },
    )
    .await
    .map_err(queue_error)?;
    Ok(Json(
        serde_json::to_value(home).map_err(anyhow::Error::from)?,
    ))
}

#[derive(Deserialize)]
struct PageQuery {
    #[serde(default)]
    offset: i32,
    #[serde(default = "default_page")]
    limit: usize,
}

async fn queue_page(
    State(s): State<AppState>,
    Path(id): Path<uuid::Uuid>,
    Query(q): Query<PageQuery>,
) -> Result<Json<Value>, ApiError> {
    let snap = snapshot(&s)?;
    let page = crate::queues::read_page(&s.pool, &snap, id, q.offset, q.limit.clamp(1, 200))
        .await
        .map_err(queue_error)?;
    Ok(Json(
        serde_json::to_value(page).map_err(anyhow::Error::from)?,
    ))
}

#[derive(Deserialize)]
struct PlayRequest {
    queue_id: uuid::Uuid,
    #[serde(default)]
    position: i32,
}

async fn play(
    State(s): State<AppState>,
    Json(req): Json<PlayRequest>,
) -> Result<Json<Value>, ApiError> {
    let snap = snapshot(&s)?;
    let link = crate::queues::play(&s.pool, &snap, s.stash.as_ref(), req.queue_id, req.position)
        .await
        .map_err(queue_error)?;
    Ok(Json(
        serde_json::to_value(link).map_err(anyhow::Error::from)?,
    ))
}

#[derive(Deserialize)]
struct EnqueueRequest {
    queue_id: uuid::Uuid,
    #[serde(default)]
    positions: Vec<i32>,
    /// Add the rest of the queue instead of `positions` (switching what plays next).
    #[serde(default)]
    rest: bool,
    /// The Stash queue the browser is playing, from its `qs` parameters.
    #[serde(default)]
    current: Vec<i32>,
    /// Index of the playing scene in `current`.
    #[serde(default)]
    index: Option<usize>,
    /// Scenes queued by hand this session.
    #[serde(default)]
    picked: Vec<i32>,
    #[serde(default)]
    place: crate::queues::Place,
}

async fn enqueue(
    State(s): State<AppState>,
    Json(req): Json<EnqueueRequest>,
) -> Result<Json<Value>, ApiError> {
    if req.positions.len() > crate::queues::QUEUE_URL_LIMIT
        || req.current.len() > 1000
        || req.picked.len() > 1000
    {
        return Err(ApiError(
            StatusCode::PAYLOAD_TOO_LARGE,
            "too many scenes".into(),
        ));
    }
    let snap = snapshot(&s)?;
    let out = crate::queues::enqueue(
        &s.pool,
        &snap,
        s.stash.as_ref(),
        req.queue_id,
        if req.rest {
            crate::queues::Pick::Rest
        } else {
            crate::queues::Pick::Positions(&req.positions)
        },
        &crate::queues::Playing {
            current: &req.current,
            index: req.index,
            picked: &req.picked,
            place: req.place,
        },
    )
    .await
    .map_err(queue_error)?;
    Ok(Json(
        serde_json::to_value(out).map_err(anyhow::Error::from)?,
    ))
}

#[derive(Deserialize)]
struct EventsRequest {
    events: Vec<crate::queues::Event>,
}

async fn events(
    State(s): State<AppState>,
    Json(req): Json<EventsRequest>,
) -> Result<Json<Value>, ApiError> {
    if req.events.len() > crate::queues::MAX_EVENTS {
        return Err(ApiError(
            StatusCode::PAYLOAD_TOO_LARGE,
            format!("at most {} events per batch", crate::queues::MAX_EVENTS),
        ));
    }
    let n = crate::queues::record_events(&s.pool, &req.events).await?;
    for e in &req.events {
        crate::metrics::METRICS.event(e.kind());
    }
    Ok(Json(json!({ "accepted": n })))
}

/// Everything marked "less of", newest first, so it can be listed and undone.
async fn less_of(State(s): State<AppState>) -> Result<Json<Value>, ApiError> {
    let items = crate::queues::load_less_of(&s.pool).await?;
    Ok(Json(json!({ "items": items })))
}
