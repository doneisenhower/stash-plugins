//! /debug routes, mounted only when RECS_DEBUG is set (DESIGN.md section 10).
//! Never expose these outside the cluster: they show library contents and history.

use std::sync::Arc;

use axum::extract::{Path, RawQuery, State};
use axum::http::{StatusCode, header};
use axum::response::IntoResponse;
use axum::routing::get;
use axum::{Json, Router};
use serde_json::{Value, json};
use time::OffsetDateTime;

use crate::api::{ApiError, AppState};
use crate::features::Snapshot;
use crate::inspect;
use crate::ranker::{Params, RankError};
use crate::sync;

const PAGE: &str = include_str!("debug.html");

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/sync", get(sync_status))
        .route("/config", get(config))
        .route("/snapshot", get(snapshot))
        .route("/explain/related/{id}", get(explain_related))
        .route("/explain/home", get(explain_home))
        .route("/scene/{id}", get(scene))
}

/// Served at /debug/ (trailing slash), so the page's relative fetches resolve under it.
pub async fn page() -> impl IntoResponse {
    ([(header::CONTENT_TYPE, "text/html; charset=utf-8")], PAGE)
}

/// Query string: `n=20&k=10&hide_vr=1&set=key=value&set=...`.
struct Query {
    n: usize,
    k: usize,
    hide_vr: bool,
    set: Vec<String>,
}

fn parse_query(raw: Option<String>) -> Result<Query, ApiError> {
    let mut q = Query {
        n: 20,
        k: 10,
        hide_vr: false,
        set: Vec::new(),
    };
    for (key, val) in url::form_urlencoded::parse(raw.unwrap_or_default().as_bytes()) {
        let bad = || ApiError(StatusCode::BAD_REQUEST, format!("bad {key}: {val}"));
        match key.as_ref() {
            "n" => q.n = val.parse().map_err(|_| bad())?,
            "k" => q.k = val.parse().map_err(|_| bad())?,
            "hide_vr" => q.hide_vr = matches!(val.as_ref(), "1" | "true" | "on"),
            "set" if !val.is_empty() => q.set.push(val.into_owned()),
            _ => {}
        }
    }
    q.n = q.n.min(500);
    Ok(q)
}

/// The live snapshot, or a one-off rebuild if the overrides change item vectors.
async fn snapshot_for(s: &AppState, set: &[String]) -> Result<(Arc<Snapshot>, Params), ApiError> {
    let params = s
        .store
        .params()
        .with_overrides(set)
        .map_err(|e| ApiError(StatusCode::BAD_REQUEST, e.to_string()))?;
    let live = s.store.get().ok_or_else(|| {
        ApiError(
            StatusCode::SERVICE_UNAVAILABLE,
            "no snapshot loaded yet".into(),
        )
    })?;
    if !params.features_differ(&live.params) {
        return Ok((live, params));
    }
    let snap = Snapshot::load(&s.pool, &params, s.store.excluded_tags()).await?;
    Ok((Arc::new(snap), params))
}

fn rank_error(e: RankError) -> ApiError {
    match e {
        RankError::UnknownScene(_) => ApiError(StatusCode::NOT_FOUND, e.to_string()),
        RankError::NoFeatures(_) => ApiError(StatusCode::UNPROCESSABLE_ENTITY, e.to_string()),
    }
}

async fn explain_related(
    State(s): State<AppState>,
    Path(id): Path<i32>,
    RawQuery(raw): RawQuery,
) -> Result<Json<Value>, ApiError> {
    let q = parse_query(raw)?;
    let (snap, params) = snapshot_for(&s, &q.set).await?;
    let activity =
        crate::queues::load_activity(&s.pool, &params, time::OffsetDateTime::now_utc()).await?;
    let report =
        inspect::related(&snap, &params, &activity, id, q.n, q.hide_vr).map_err(rank_error)?;
    Ok(Json(
        serde_json::to_value(report).map_err(anyhow::Error::from)?,
    ))
}

async fn explain_home(
    State(s): State<AppState>,
    RawQuery(raw): RawQuery,
) -> Result<Json<Value>, ApiError> {
    let q = parse_query(raw)?;
    let (snap, params) = snapshot_for(&s, &q.set).await?;
    let activity =
        crate::queues::load_activity(&s.pool, &params, time::OffsetDateTime::now_utc()).await?;
    let report = inspect::home(&snap, &params, &activity, q.n, q.k, q.hide_vr);
    Ok(Json(
        serde_json::to_value(report).map_err(anyhow::Error::from)?,
    ))
}

async fn scene(
    State(s): State<AppState>,
    Path(id): Path<i32>,
    RawQuery(raw): RawQuery,
) -> Result<Json<Value>, ApiError> {
    let q = parse_query(raw)?;
    let (snap, _) = snapshot_for(&s, &q.set).await?;
    let report = inspect::scene(&snap, id, q.k).map_err(rank_error)?;
    Ok(Json(
        serde_json::to_value(report).map_err(anyhow::Error::from)?,
    ))
}

async fn snapshot(State(s): State<AppState>) -> Result<Json<Value>, ApiError> {
    let snap = s.store.get().ok_or_else(|| {
        ApiError(
            StatusCode::SERVICE_UNAVAILABLE,
            "no snapshot loaded yet".into(),
        )
    })?;
    let mut v = serde_json::to_value(inspect::snapshot(&snap)).map_err(anyhow::Error::from)?;
    // The browser's view of Stash, for thumbnails.
    v["stash_public_url"] = json!(s.cfg.stash_public_url.as_ref().or(s.cfg.stash_url.as_ref()));
    // A few scene IDs to start exploring from: the most-watched with features.
    let mut start: Vec<_> = snap
        .scenes
        .iter()
        .enumerate()
        .filter(|(i, sc)| snap.row(*i).nnz() > 0 && sc.has_file())
        .map(|(_, sc)| (sc.play_count + sc.o_counter, sc.id))
        .collect();
    start.sort_by(|a, b| b.cmp(a));
    v["suggested_seeds"] = json!(start.iter().take(10).map(|x| x.1).collect::<Vec<_>>());
    Ok(Json(v))
}

#[derive(sqlx::FromRow)]
struct JobRow {
    job: String,
    last_ok_at: Option<OffsetDateTime>,
    last_started_at: Option<OffsetDateTime>,
    last_duration_ms: Option<i64>,
    last_stats: Option<Value>,
    last_error: Option<String>,
}

async fn sync_status(State(s): State<AppState>) -> Result<Json<Value>, ApiError> {
    let rows: Vec<JobRow> = sqlx::query_as(
        "SELECT job, last_ok_at, last_started_at, last_duration_ms, last_stats, last_error
         FROM sync_state ORDER BY job",
    )
    .fetch_all(&s.pool)
    .await?;
    let scenes: i64 = sqlx::query_scalar("SELECT count(*) FROM scene")
        .fetch_one(&s.pool)
        .await?;
    let with_activity: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM scene WHERE play_count > 0 OR resume_time > 0 OR o_counter > 0",
    )
    .fetch_one(&s.pool)
    .await?;
    let features: Vec<(String, i64)> =
        sqlx::query_as("SELECT kind, count(*) FROM feature GROUP BY kind ORDER BY kind")
            .fetch_all(&s.pool)
            .await?;
    let ts = |t: Option<OffsetDateTime>| {
        t.and_then(|t| {
            t.format(&time::format_description::well_known::Rfc3339)
                .ok()
        })
    };
    let jobs: Vec<Value> = rows
        .into_iter()
        .map(|r| {
            json!({
                "job": r.job,
                "last_ok_at": ts(r.last_ok_at),
                "last_started_at": ts(r.last_started_at),
                "last_duration_ms": r.last_duration_ms,
                "last_stats": r.last_stats,
                "last_error": r.last_error,
            })
        })
        .collect();
    let stash_version = match &s.stash {
        Some(st) => st.version().await.map_err(|e| e.to_string()),
        None => Err("STASH_URL is not set".to_string()),
    };
    Ok(Json(json!({
        "running": sync::is_running(&s.pool).await?,
        "jobs": jobs,
        "mirror": {
            "scenes": scenes,
            "scenes_with_activity": with_activity,
            "features": features.into_iter().collect::<std::collections::BTreeMap<_, _>>(),
        },
        "stash": {
            "endpoint": s.stash.as_ref().map(|st| st.endpoint().as_str()),
            "version": stash_version.as_ref().ok(),
            "error": stash_version.as_ref().err(),
        },
    })))
}

async fn config(State(s): State<AppState>) -> Json<Value> {
    let mut v = serde_json::to_value(&s.cfg).unwrap_or_default();
    // Secrets are #[serde(skip)]ped; say whether they are set.
    v["database_url"] = json!(if s.cfg.database_url.is_some() {
        "<set>"
    } else {
        "<unset>"
    });
    v["stash_api_key"] = json!(if s.cfg.stash_api_key.is_some() {
        "<set>"
    } else {
        "<unset>"
    });
    Json(v)
}
