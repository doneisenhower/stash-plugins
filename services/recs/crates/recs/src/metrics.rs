//! Prometheus metrics at `GET /metrics` (DESIGN.md section 10). Counts and timings
//! only: never titles, scene IDs or anything else from the library.

use std::sync::LazyLock;
use std::sync::atomic::AtomicU64;
use std::time::Duration;

use axum::extract::{MatchedPath, Request};
use axum::http::header::CONTENT_TYPE;
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use prometheus_client::encoding::text::encode;
use prometheus_client::metrics::counter::Counter;
use prometheus_client::metrics::family::Family;
use prometheus_client::metrics::gauge::Gauge;
use prometheus_client::metrics::histogram::Histogram;
use prometheus_client::registry::Registry;
use sqlx::PgPool;
use time::OffsetDateTime;
use tracing::warn;

type Labels = Vec<(&'static str, String)>;
type Histograms = Family<Labels, Histogram, fn() -> Histogram>;
type FloatGauge = Gauge<f64, AtomicU64>;

/// How often the engagement gauges are recomputed from Postgres.
const ENGAGEMENT_EVERY: Duration = Duration::from_secs(300);

pub struct Metrics {
    registry: Registry,
    http_requests: Family<Labels, Counter>,
    http_duration: Histograms,
    rank_duration: Histograms,
    served: Family<Labels, Counter>,
    events: Family<Labels, Counter>,
    sync_runs: Family<Labels, Counter>,
    sync_duration: Histograms,
    sync_last_success: Family<Labels, FloatGauge>,
    snapshot_scenes: Gauge,
    snapshot_features: Gauge,
    snapshot_build_seconds: FloatGauge,
    snapshot_built: FloatGauge,
    engagement: Family<Labels, Gauge>,
    less_of: Gauge,
    disliked: Gauge,
}

fn latency() -> Histogram {
    Histogram::new([
        0.001, 0.0025, 0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 10.0,
    ])
}

fn sync_latency() -> Histogram {
    Histogram::new([0.1, 0.5, 1.0, 5.0, 15.0, 60.0, 300.0, 900.0, 3600.0])
}

impl Metrics {
    fn new() -> Self {
        let mut r = Registry::with_prefix("recs");
        let m = Self {
            http_requests: Family::default(),
            http_duration: Family::new_with_constructor(latency),
            rank_duration: Family::new_with_constructor(latency),
            served: Family::default(),
            events: Family::default(),
            sync_runs: Family::default(),
            sync_duration: Family::new_with_constructor(sync_latency),
            sync_last_success: Family::default(),
            snapshot_scenes: Gauge::default(),
            snapshot_features: Gauge::default(),
            snapshot_build_seconds: FloatGauge::default(),
            snapshot_built: FloatGauge::default(),
            engagement: Family::default(),
            less_of: Gauge::default(),
            disliked: Gauge::default(),
            registry: Registry::default(),
        };
        r.register(
            "http_requests",
            "HTTP requests by route and status",
            m.http_requests.clone(),
        );
        r.register(
            "http_request_duration_seconds",
            "HTTP request time by route",
            m.http_duration.clone(),
        );
        r.register(
            "rank_duration_seconds",
            "Time spent ranking, by surface",
            m.rank_duration.clone(),
        );
        r.register(
            "recommendations_served",
            "Scenes recommended, by surface",
            m.served.clone(),
        );
        r.register(
            "events",
            "Events from the plugin, by type",
            m.events.clone(),
        );
        r.register(
            "sync_runs",
            "Sync jobs by kind and result",
            m.sync_runs.clone(),
        );
        r.register(
            "sync_duration_seconds",
            "Sync job time, by kind",
            m.sync_duration.clone(),
        );
        r.register(
            "sync_last_success_timestamp_seconds",
            "When each sync job last succeeded",
            m.sync_last_success.clone(),
        );
        r.register(
            "snapshot_scenes",
            "Scenes in the ranking snapshot",
            m.snapshot_scenes.clone(),
        );
        r.register(
            "snapshot_features",
            "Features (matrix columns) in the snapshot",
            m.snapshot_features.clone(),
        );
        r.register(
            "snapshot_build_seconds",
            "Time the last snapshot took to build",
            m.snapshot_build_seconds.clone(),
        );
        r.register(
            "snapshot_built_timestamp_seconds",
            "When the snapshot was last rebuilt",
            m.snapshot_built.clone(),
        );
        r.register(
            "engagement_7d",
            "Recommended scenes over the last 7 days by surface and outcome: seen; clicked \
             (any tap, Queue all included); seen_clicked (tapped after being seen: the tap \
             rate is this over seen); finished (tapped, then played for at least 80% of its \
             length in total)",
            m.engagement.clone(),
        );
        r.register(
            "less_of_marked",
            "Studios, performers and tags marked less of",
            m.less_of.clone(),
        );
        r.register(
            "disliked_scenes",
            "Scenes marked not interested",
            m.disliked.clone(),
        );
        Self { registry: r, ..m }
    }

    pub fn ranked(&self, surface: &str, took: Duration, items: usize) {
        let l = vec![("surface", surface.to_string())];
        self.rank_duration
            .get_or_create(&l)
            .observe(took.as_secs_f64());
        self.served.get_or_create(&l).inc_by(items as u64);
    }

    pub fn event(&self, kind: &'static str) {
        self.events
            .get_or_create(&vec![("type", kind.to_string())])
            .inc();
    }

    pub fn sync(&self, kind: &'static str, ok: bool, took: Duration) {
        let result = if ok { "ok" } else { "error" };
        self.sync_runs
            .get_or_create(&vec![
                ("kind", kind.to_string()),
                ("result", result.to_string()),
            ])
            .inc();
        let l = vec![("kind", kind.to_string())];
        self.sync_duration
            .get_or_create(&l)
            .observe(took.as_secs_f64());
        if ok {
            self.sync_last_success.get_or_create(&l).set(now_secs());
        }
    }

    pub fn snapshot(&self, scenes: usize, features: usize, build: Duration) {
        self.snapshot_scenes.set(scenes as i64);
        self.snapshot_features.set(features as i64);
        self.snapshot_build_seconds.set(build.as_secs_f64());
        self.snapshot_built.set(now_secs());
    }

    pub fn render(&self) -> String {
        let mut out = String::new();
        encode(&mut out, &self.registry).expect("writing to a String");
        out
    }

    async fn refresh_engagement(&self, pool: &PgPool) -> anyhow::Result<()> {
        let rows: Vec<(String, i64, i64, i64, i64)> = sqlx::query_as(
            "SELECT q.surface,
                    count(*) FILTER (WHERE i.seen_at IS NOT NULL),
                    count(*) FILTER (WHERE i.clicked_at IS NOT NULL),
                    count(*) FILTER (WHERE i.clicked_at IS NOT NULL AND i.seen_at IS NOT NULL),
                    count(*) FILTER (WHERE i.clicked_at IS NOT NULL AND s.duration > 0
                                       AND s.play_duration >= 0.8 * s.duration)
             FROM queue q
             JOIN queue_item i ON i.queue_id = q.id
             LEFT JOIN scene s ON s.id = i.scene_id
             WHERE q.created_at >= now() - interval '7 days'
             GROUP BY q.surface",
        )
        .fetch_all(pool)
        .await?;
        self.engagement.clear();
        for (surface, seen, clicked, seen_clicked, finished) in rows {
            for (outcome, n) in [
                ("seen", seen),
                ("clicked", clicked),
                ("seen_clicked", seen_clicked),
                ("finished", finished),
            ] {
                self.engagement
                    .get_or_create(&vec![
                        ("surface", surface.clone()),
                        ("outcome", outcome.into()),
                    ])
                    .set(n);
            }
        }
        let (less_of, disliked): (i64, i64) = sqlx::query_as(
            "SELECT (SELECT count(*) FROM less_of), (SELECT count(*) FROM feedback WHERE value = -1)",
        )
        .fetch_one(pool)
        .await?;
        self.less_of.set(less_of);
        self.disliked.set(disliked);
        Ok(())
    }
}

fn now_secs() -> f64 {
    OffsetDateTime::now_utc().unix_timestamp_nanos() as f64 / 1e9
}

pub static METRICS: LazyLock<Metrics> = LazyLock::new(Metrics::new);

/// Recomputes the engagement gauges every few minutes, so a scrape never queries Postgres.
pub async fn engagement_loop(pool: PgPool) {
    let mut tick = tokio::time::interval(ENGAGEMENT_EVERY);
    loop {
        tick.tick().await;
        if let Err(e) = METRICS.refresh_engagement(&pool).await {
            warn!(error = %e, "engagement metrics failed");
        }
    }
}

/// Counts and times every request by its route pattern, never the raw path.
pub async fn track(req: Request, next: Next) -> Response {
    let route = req
        .extensions()
        .get::<MatchedPath>()
        .map_or_else(|| "unmatched".to_string(), |p| p.as_str().to_string());
    let started = std::time::Instant::now();
    let res = next.run(req).await;
    let m = &*METRICS;
    m.http_requests
        .get_or_create(&vec![
            ("route", route.clone()),
            ("status", res.status().as_u16().to_string()),
        ])
        .inc();
    m.http_duration
        .get_or_create(&vec![("route", route)])
        .observe(started.elapsed().as_secs_f64());
    res
}

pub async fn handler() -> impl IntoResponse {
    (
        [(
            CONTENT_TYPE,
            "application/openmetrics-text; version=1.0.0; charset=utf-8",
        )],
        METRICS.render(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_without_library_data() {
        let m = Metrics::new();
        m.ranked("home", Duration::from_millis(12), 200);
        m.event("seen");
        m.sync("activity", true, Duration::from_secs(2));
        m.snapshot(10, 5, Duration::from_millis(40));
        let out = m.render();
        assert!(
            out.contains("recs_recommendations_served_total{surface=\"home\"} 200"),
            "{out}"
        );
        assert!(out.contains("recs_events_total{type=\"seen\"} 1"), "{out}");
        assert!(
            out.contains("recs_sync_runs_total{kind=\"activity\",result=\"ok\"} 1"),
            "{out}"
        );
        assert!(out.contains("recs_snapshot_scenes 10"), "{out}");
        assert!(out.contains("recs_rank_duration_seconds_bucket"), "{out}");
        assert!(out.ends_with("# EOF\n"));
    }
}
