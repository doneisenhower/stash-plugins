//! A read-only GraphQL client for Stash that times every request and counts failures.

use std::future::Future;
use std::sync::Once;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use crate::expo::{Counter, Histogram};

pub const LATENCY_BUCKETS: [f64; 11] = [
    0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0,
];
/// Every `request` label value, so error counters start at 0 and `rate()` works from the
/// first error.
pub const REQUESTS: [&str; 7] = [
    "stats", "version", "jobs", "tags", "healthz", "library", "logs",
];

#[derive(Debug, Clone, PartialEq)]
pub struct StashError(pub String);

impl std::fmt::Display for StashError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for StashError {}

impl StashError {
    /// A GraphQL error, as opposed to a network or HTTP failure.
    pub fn is_graphql(&self) -> bool {
        self.0.contains("GraphQL")
    }
}

/// How requests reach Stash: HTTP in production, canned answers in tests.
pub trait Transport: Send + Sync + 'static {
    /// The `data` object of a GraphQL response.
    fn graphql(
        &self,
        request: &str,
        query: &str,
        variables: Value,
    ) -> impl Future<Output = Result<Value, StashError>> + Send;
    /// Whether Stash's `/healthz` answered with a 2xx status.
    fn healthz(&self) -> impl Future<Output = Result<bool, StashError>> + Send;
}

pub struct Client<T> {
    transport: T,
    pub latency: Histogram,
    pub errors: Counter,
}

impl<T: Transport> Client<T> {
    pub fn new(transport: T) -> Self {
        let errors = Counter::new(
            "stash_request_errors_total",
            "Failed requests from the exporter to Stash, by request.",
            &["request"],
        );
        for r in REQUESTS {
            errors.inc(&[("request", r)], 0.0);
        }
        Self {
            transport,
            latency: Histogram::new(
                "stash_request_duration_seconds",
                "Latency of requests from the exporter to Stash, by request.",
                &LATENCY_BUCKETS,
                &["request"],
            ),
            errors,
        }
    }

    fn finish<R>(&self, request: &str, started: Instant, result: &Result<R, StashError>) {
        if result.is_err() {
            self.errors.inc(&[("request", request)], 1.0);
        }
        self.latency
            .observe(&[("request", request)], started.elapsed().as_secs_f64());
    }

    pub async fn gql(
        &self,
        request: &str,
        query: &str,
        variables: Value,
    ) -> Result<Value, StashError> {
        let started = Instant::now();
        let result = self.transport.graphql(request, query, variables).await;
        self.finish(request, started, &result);
        result
    }

    pub async fn healthz(&self) -> bool {
        let started = Instant::now();
        let result = self.transport.healthz().await;
        self.finish("healthz", started, &result);
        match result {
            Ok(ok) => ok,
            Err(e) => {
                tracing::debug!("healthz failed: {e}");
                false
            }
        }
    }
}

/// Installs rustls' ring provider once, before the first HTTP client is built.
pub fn install_crypto() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        // ring lacks the post-quantum key exchange aws-lc has, which doesn't matter for
        // scraping Stash on a home network, and it cross-compiles without CMake.
        #[allow(deprecated)]
        let _ = rustls::crypto::ring::default_provider().install_default();
    });
}

pub struct Http {
    client: reqwest::Client,
    base: String,
    api_key: Option<String>,
}

impl Http {
    pub fn new(base: &str, api_key: Option<String>, timeout: Duration) -> anyhow::Result<Self> {
        install_crypto();
        let client = reqwest::Client::builder()
            .timeout(timeout)
            .user_agent(concat!("stash-exporter/", env!("CARGO_PKG_VERSION")))
            .build()?;
        Ok(Self {
            client,
            base: base.trim_end_matches('/').to_string(),
            api_key,
        })
    }
}

fn reason(request: &str, e: &reqwest::Error) -> StashError {
    let mut msg = e.to_string();
    let mut source = std::error::Error::source(e);
    while let Some(s) = source {
        msg = format!("{msg}: {s}");
        source = s.source();
    }
    StashError(format!("{request}: {msg}"))
}

impl Transport for Http {
    async fn graphql(
        &self,
        request: &str,
        query: &str,
        variables: Value,
    ) -> Result<Value, StashError> {
        let mut req = self
            .client
            .post(format!("{}/graphql", self.base))
            .header("Accept", "application/json")
            .json(&json!({ "query": query, "variables": variables }));
        if let Some(key) = &self.api_key {
            req = req.header("ApiKey", key);
        }
        let resp = req.send().await.map_err(|e| reason(request, &e))?;
        let status = resp.status();
        if !status.is_success() {
            let hint = if status.as_u16() == 401 || status.as_u16() == 403 {
                " (check STASH_API_KEY)"
            } else {
                ""
            };
            return Err(StashError(format!(
                "{request}: HTTP {}{hint}",
                status.as_u16()
            )));
        }
        let out: Value = resp.json().await.map_err(|e| reason(request, &e))?;
        if let Some(errors) = out
            .get("errors")
            .and_then(Value::as_array)
            .filter(|e| !e.is_empty())
        {
            let first = errors[0]
                .get("message")
                .and_then(Value::as_str)
                .map_or_else(|| errors[0].to_string(), str::to_string);
            return Err(StashError(format!("{request}: GraphQL error: {first}")));
        }
        Ok(match out.get("data") {
            Some(Value::Object(m)) => Value::Object(m.clone()),
            _ => json!({}),
        })
    }

    async fn healthz(&self) -> Result<bool, StashError> {
        let resp = self
            .client
            .get(format!("{}/healthz", self.base))
            .send()
            .await
            .map_err(|e| reason("healthz", &e))?;
        Ok(resp.status().is_success())
    }
}

/// Reads `data.<field>` as a list, or nothing.
pub fn list(data: &Value, field: &str) -> Vec<Value> {
    data.get(field)
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default()
}

/// Reads a number that Stash may send as a JSON number or not at all.
pub fn num(v: Option<&Value>) -> f64 {
    v.and_then(Value::as_f64).unwrap_or(0.0)
}

/// Reads a string field, or "".
pub fn text(v: &Value, field: &str) -> String {
    match v.get(field) {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Number(n)) => n.to_string(),
        _ => String::new(),
    }
}

#[cfg(test)]
pub mod fake {
    //! A Stash that answers from handlers chosen by a substring of the query, through
    //! the real client's timing and error counting.

    use std::sync::{Arc, Mutex};

    use super::*;

    type Handler = Arc<dyn Fn(&str, &Value) -> Result<Value, StashError> + Send + Sync>;

    #[derive(Default, Clone)]
    pub struct Fake {
        pub handlers: Arc<Mutex<Vec<(String, Handler)>>>,
        pub calls: Arc<Mutex<Vec<(String, Value)>>>,
        pub healthy: Arc<Mutex<bool>>,
        pub delay: Arc<Mutex<Option<(String, Duration)>>>,
    }

    impl Fake {
        pub fn new() -> Self {
            let f = Self::default();
            *f.healthy.lock().unwrap() = true;
            f
        }

        pub fn on(
            &self,
            needle: &str,
            h: impl Fn(&str, &Value) -> Result<Value, StashError> + Send + Sync + 'static,
        ) {
            let mut hs = self.handlers.lock().unwrap();
            hs.retain(|(n, _)| n != needle);
            hs.push((needle.to_string(), Arc::new(h)));
        }

        pub fn count(&self, request: &str) -> usize {
            self.calls
                .lock()
                .unwrap()
                .iter()
                .filter(|(r, _)| r == request)
                .count()
        }

        pub fn total_calls(&self) -> usize {
            self.calls.lock().unwrap().len()
        }
    }

    impl Transport for Fake {
        async fn graphql(
            &self,
            request: &str,
            query: &str,
            variables: Value,
        ) -> Result<Value, StashError> {
            self.calls
                .lock()
                .unwrap()
                .push((request.to_string(), variables.clone()));
            let delay = self.delay.lock().unwrap().clone();
            if let Some((r, d)) = delay
                && r == request
            {
                tokio::time::sleep(d).await;
            }
            let handler = self
                .handlers
                .lock()
                .unwrap()
                .iter()
                .find(|(n, _)| query.contains(n.as_str()))
                .map(|(_, h)| h.clone());
            match handler {
                Some(h) => h(query, &variables),
                None => Err(StashError(format!("no handler for {request}"))),
            }
        }

        async fn healthz(&self) -> Result<bool, StashError> {
            Ok(*self.healthy.lock().unwrap())
        }
    }
}
