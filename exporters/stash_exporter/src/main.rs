//! stash-exporter: Prometheus metrics for Stash.
//!
//! Serves /metrics with library statistics and health, per-tag scene counts, Stash's
//! job queue, task durations, Stash's log and the latency of Stash's API. Everything
//! comes from Stash's GraphQL API; nothing is read from disk. Configured through
//! environment variables; see README.md.

mod collect;
mod expo;
mod jobs;
mod library;
mod logs;
mod stash;

use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::extract::State;
use axum::http::{StatusCode, header};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::get;

use crate::collect::{Exporter, Settings, VERSION};
use crate::stash::{Http, Transport};

const CONTENT_TYPE: &str = "text/plain; version=0.0.4; charset=utf-8";
const LANDING: &str = "<!doctype html><html><head><meta charset=\"utf-8\"><title>Stash exporter</title></head>\
    <body><h1>Stash exporter</h1><p><a href=\"/metrics\">Metrics</a></p></body></html>";

#[derive(Debug, Clone, PartialEq)]
pub struct Config {
    pub stash_url: String,
    pub api_key: Option<String>,
    pub host: String,
    pub port: u16,
    pub tag_parents: Vec<String>,
    pub cache_seconds: f64,
    pub timeout: f64,
    pub job_poll_seconds: f64,
    pub library_seconds: f64,
}

/// `:9877` → ("", 9877); `0.0.0.0:9877`; `[::]:9877` → ("::", 9877).
fn parse_listen(addr: &str) -> Result<(String, u16), String> {
    let bad = || format!("LISTEN_ADDRESS must look like ':9877' or 'host:9877', got {addr:?}");
    let (host, port) = addr.rsplit_once(':').ok_or_else(bad)?;
    if port.is_empty() || !port.chars().all(|c| c.is_ascii_digit()) {
        return Err(bad());
    }
    let port = port.parse().map_err(|_| bad())?;
    Ok((host.trim_matches(['[', ']']).to_string(), port))
}

fn load_config(env: &HashMap<String, String>) -> Result<Config, String> {
    let get = |k: &str| env.get(k).map(|v| v.trim()).unwrap_or("");
    let num = |k: &str, default: f64| -> Result<f64, String> {
        let raw = get(k);
        if raw.is_empty() {
            return Ok(default);
        }
        let v: f64 = raw
            .parse()
            .map_err(|_| format!("{k} must be a number, got {raw:?}"))?;
        if v < 0.0 || !v.is_finite() {
            return Err(format!("{k} must not be negative"));
        }
        Ok(v)
    };
    let mut api_key = Some(get("STASH_API_KEY").to_string()).filter(|k| !k.is_empty());
    let key_file = get("STASH_API_KEY_FILE");
    if !key_file.is_empty() {
        let key = std::fs::read_to_string(key_file)
            .map_err(|e| format!("reading STASH_API_KEY_FILE: {e}"))?;
        api_key = Some(key.trim().to_string()).filter(|k| !k.is_empty());
    }
    let listen = match get("LISTEN_ADDRESS") {
        "" => ":9877",
        a => a,
    };
    let (host, port) = parse_listen(listen)?;
    let parents = env.get("TAG_PARENTS").map_or("Corrupt", String::as_str);
    let timeout = num("TIMEOUT_SECONDS", 10.0)?;
    Ok(Config {
        stash_url: match get("STASH_URL") {
            "" => "http://stash:9999".into(),
            u => u.into(),
        },
        api_key,
        host,
        port,
        tag_parents: parents
            .split(',')
            .map(str::trim)
            .filter(|p| !p.is_empty())
            .map(String::from)
            .collect(),
        cache_seconds: num("CACHE_SECONDS", 30.0)?,
        timeout: if timeout == 0.0 { 10.0 } else { timeout },
        job_poll_seconds: num("JOB_POLL_SECONDS", 5.0)?,
        library_seconds: num("LIBRARY_SECONDS", 300.0)?,
    })
}

async fn metrics<T: Transport>(State(exp): State<Arc<Exporter<T>>>) -> Response {
    ([(header::CONTENT_TYPE, CONTENT_TYPE)], exp.scrape().await).into_response()
}

fn router<T: Transport>(exp: Arc<Exporter<T>>) -> Router {
    Router::new()
        .route("/metrics", get(metrics::<T>))
        .route(
            "/healthz",
            get(|| async {
                (
                    [(header::CONTENT_TYPE, "text/plain; charset=utf-8")],
                    "ok\n",
                )
            }),
        )
        .route("/", get(|| async { Html(LANDING) }))
        .fallback(|| async {
            (
                StatusCode::NOT_FOUND,
                [(header::CONTENT_TYPE, "text/plain; charset=utf-8")],
                "not found\n",
            )
        })
        .with_state(exp)
}

/// For Docker's HEALTHCHECK: is our own HTTP server answering? No HTTP client needed,
/// and the image has no shell or curl.
fn healthcheck(port: u16) -> i32 {
    let check = || -> std::io::Result<bool> {
        let addr = SocketAddr::from(([127, 0, 0, 1], port));
        let mut s = TcpStream::connect_timeout(&addr, Duration::from_secs(5))?;
        s.set_read_timeout(Some(Duration::from_secs(5)))?;
        s.write_all(b"GET /healthz HTTP/1.0\r\nHost: localhost\r\n\r\n")?;
        let mut buf = [0u8; 32];
        let n = s.read(&mut buf)?;
        let line = String::from_utf8_lossy(&buf[..n]);
        Ok(line.starts_with("HTTP/1.") && line.get(9..12) == Some("200"))
    };
    if check().unwrap_or(false) { 0 } else { 1 }
}

fn bind_addr(cfg: &Config) -> String {
    let host = if cfg.host.is_empty() {
        "0.0.0.0"
    } else {
        &cfg.host
    };
    if host.contains(':') {
        format!("[{host}]:{}", cfg.port)
    } else {
        format!("{host}:{}", cfg.port)
    }
}

async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    let term = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut s) => {
                s.recv().await;
            }
            Err(_) => std::future::pending().await,
        }
    };
    tokio::select! { () = ctrl_c => {}, () = term => {} }
    tracing::info!("shutting down");
}

fn main() -> std::process::ExitCode {
    let level = match std::env::var("LOG_LEVEL")
        .unwrap_or_default()
        .to_lowercase()
        .as_str()
    {
        "debug" => "debug",
        _ => "info",
    };
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::new(format!(
            "stash_exporter={level},warn"
        )))
        .with_target(false)
        .with_writer(std::io::stderr)
        .init();

    let env: HashMap<String, String> = std::env::vars().collect();
    let cfg = match load_config(&env) {
        Ok(c) => c,
        Err(e) => {
            tracing::error!("bad configuration: {e}");
            return std::process::ExitCode::from(2);
        }
    };
    if std::env::args().any(|a| a == "--healthcheck") {
        return std::process::ExitCode::from(healthcheck(cfg.port) as u8);
    }

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("tokio runtime");
    match runtime.block_on(run(cfg)) {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(e) => {
            tracing::error!("{e:#}");
            std::process::ExitCode::FAILURE
        }
    }
}

async fn run(cfg: Config) -> anyhow::Result<()> {
    let transport = Http::new(
        &cfg.stash_url,
        cfg.api_key.clone(),
        Duration::from_secs_f64(cfg.timeout),
    )?;
    let exp = Arc::new(Exporter::new(
        transport,
        Settings {
            tag_parents: cfg.tag_parents.clone(),
            cache_seconds: cfg.cache_seconds,
            job_poll_seconds: cfg.job_poll_seconds,
            library_seconds: cfg.library_seconds,
        },
    ));
    if exp.tracker.is_some() {
        let poller = exp.clone();
        let every = Duration::from_secs_f64(cfg.job_poll_seconds);
        tokio::spawn(async move {
            loop {
                poller.poll().await;
                tokio::time::sleep(every).await;
            }
        });
    }
    let listener = tokio::net::TcpListener::bind(bind_addr(&cfg)).await?;
    tracing::info!(
        "stash-exporter {VERSION} listening on {}, Stash at {} ({}), tag parents: {}, job tracking: {}, library counts: every {}s",
        listener.local_addr()?,
        cfg.stash_url,
        if cfg.api_key.is_some() {
            "API key set"
        } else {
            "no API key"
        },
        if cfg.tag_parents.is_empty() {
            "none".into()
        } else {
            cfg.tag_parents.join(", ")
        },
        if exp.tracker.is_some() {
            format!("every {}s", cfg.job_poll_seconds)
        } else {
            "off".into()
        },
        cfg.library_seconds,
    );
    axum::serve(listener, router(exp))
        .with_graceful_shutdown(shutdown_signal())
        .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::collect::tests::full_stash;
    use crate::expo::tests::assert_valid_exposition;

    fn env(pairs: &[(&str, &str)]) -> HashMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    #[test]
    fn config_defaults() {
        let cfg = load_config(&env(&[])).unwrap();
        assert_eq!(
            cfg,
            Config {
                stash_url: "http://stash:9999".into(),
                api_key: None,
                host: String::new(),
                port: 9877,
                tag_parents: vec!["Corrupt".into()],
                cache_seconds: 30.0,
                timeout: 10.0,
                job_poll_seconds: 5.0,
                library_seconds: 300.0,
            }
        );
    }

    #[test]
    fn config_values_and_key_file() {
        let path = std::env::temp_dir().join(format!("stash-exporter-key-{}", std::process::id()));
        std::fs::write(&path, "secret-key\n").unwrap();
        let cfg = load_config(&env(&[
            ("STASH_URL", "http://stash.example:9999/"),
            ("STASH_API_KEY", "ignored"),
            ("STASH_API_KEY_FILE", path.to_str().unwrap()),
            ("LISTEN_ADDRESS", "[::]:9100"),
            ("TAG_PARENTS", " Corrupt , Tracker,,"),
            ("CACHE_SECONDS", "0"),
            ("JOB_POLL_SECONDS", "2.5"),
            ("LIBRARY_SECONDS", "60"),
        ]))
        .unwrap();
        std::fs::remove_file(&path).unwrap();
        assert_eq!(cfg.api_key.as_deref(), Some("secret-key"));
        assert_eq!((cfg.host.as_str(), cfg.port), ("::", 9100));
        assert_eq!(cfg.tag_parents, ["Corrupt", "Tracker"]);
        assert_eq!(
            (cfg.cache_seconds, cfg.job_poll_seconds, cfg.library_seconds),
            (0.0, 2.5, 60.0)
        );
        assert_eq!(bind_addr(&cfg), "[::]:9100");
    }

    #[test]
    fn config_rejects_bad_values() {
        for pairs in [
            [("LISTEN_ADDRESS", "9877")],
            [("CACHE_SECONDS", "soon")],
            [("JOB_POLL_SECONDS", "-1")],
        ] {
            assert!(load_config(&env(&pairs)).is_err(), "{pairs:?}");
        }
    }

    #[tokio::test]
    async fn http_routes_and_healthcheck() {
        let exp = Arc::new(Exporter::new(
            full_stash(),
            Settings {
                tag_parents: vec!["Corrupt".into()],
                cache_seconds: 60.0,
                job_poll_seconds: 0.0,
                library_seconds: 300.0,
            },
        ));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move { axum::serve(listener, router(exp)).await });
        crate::stash::install_crypto();
        let http = reqwest::Client::new();
        let get = |path: &str| {
            let http = http.clone();
            let url = format!("http://127.0.0.1:{port}{path}");
            async move { http.get(url).send().await.unwrap() }
        };
        let r = get("/metrics").await;
        assert_eq!(r.status(), 200);
        assert!(
            r.headers()[header::CONTENT_TYPE]
                .to_str()
                .unwrap()
                .starts_with("text/plain; version=0.0.4")
        );
        let body = r.text().await.unwrap();
        assert!(body.contains("stash_scenes 1200\n"));
        assert_valid_exposition(&body);
        assert_eq!(get("/healthz").await.status(), 200);
        assert_eq!(get("/").await.status(), 200);
        assert_eq!(get("/nope").await.status(), 404);
        let code = tokio::task::spawn_blocking(move || healthcheck(port))
            .await
            .unwrap();
        assert_eq!(code, 0);
        assert_eq!(healthcheck(1), 1, "nothing listens on port 1");
    }
}
