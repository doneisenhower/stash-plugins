//! recs-shim: the Stash plugin backend for recs (DESIGN.md section 9).
//!
//! Stash runs this once per `runPluginOperation` call. It reads the plugin input on
//! stdin, forwards one allowlisted operation to the recs service, and prints
//! `{"output": ...}` or `{"error": "..."}`. It holds no logic of its own: if it ever
//! seems to need some, that logic belongs in the service.
//!
//! It is a fully static binary, so the same file runs on glibc and musl (Alpine)
//! Stash images alike. Service URL: `RECS_URL` if set, else the first argument.

use std::io::{Read, Write};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::{Map, Value, json};

const TIMEOUT: Duration = Duration::from_secs(10);

/// What a browser may ask for. Never a URL or a path: only these names.
#[derive(Debug, PartialEq)]
struct Call {
    op: &'static str,
    method: Method,
    path: String,
    body: Option<Value>,
}

#[derive(Debug, PartialEq, Clone, Copy)]
enum Method {
    Get,
    Post,
}

/// Maps the plugin args to one service call. `args` is `{"op": "...", ...params}`.
fn route(args: &Map<String, Value>) -> Result<Call, String> {
    let op = args.get("op").and_then(Value::as_str).ok_or("missing op")?;
    let mut params = args.clone();
    params.remove("op");
    let body = Some(Value::Object(params));
    let post = |op: &'static str, path: &str| Call {
        op,
        method: Method::Post,
        path: path.into(),
        body: body.clone(),
    };
    Ok(match op {
        "home" => post("home", "/v1/home"),
        "related" => post("related", "/v1/related"),
        "play" => post("play", "/v1/play"),
        "enqueue" => post("enqueue", "/v1/enqueue"),
        "events" => post("events", "/v1/events"),
        "queue" => {
            let id = args
                .get("queue_id")
                .and_then(Value::as_str)
                .ok_or("queue: missing queue_id")?;
            if id.is_empty()
                || id.len() > 64
                || !id.chars().all(|c| c.is_ascii_hexdigit() || c == '-')
            {
                return Err("queue: bad queue_id".into());
            }
            let num =
                |k: &str, default: u64| args.get(k).and_then(Value::as_u64).unwrap_or(default);
            Call {
                op: "queue",
                method: Method::Get,
                path: format!(
                    "/v1/queue/{id}?offset={}&limit={}",
                    num("offset", 0),
                    num("limit", 40).min(200)
                ),
                body: None,
            }
        }
        "less_of" => Call {
            op: "less_of",
            method: Method::Get,
            path: "/v1/less-of".into(),
            body: None,
        },
        "health" => Call {
            op: "health",
            method: Method::Get,
            path: "/readyz".into(),
            body: None,
        },
        other => return Err(format!("unknown op {other:?}")),
    })
}

/// A request ID that is unique enough to follow one call through the logs.
fn request_id() -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    format!("shim-{:x}-{:x}", nanos as u64, std::process::id())
}

fn service_url() -> Option<String> {
    std::env::var("RECS_URL")
        .ok()
        .filter(|u| !u.is_empty())
        .or_else(|| std::env::args().nth(1))
        .map(|u| u.trim_end_matches('/').to_string())
}

/// Turns a service response into the plugin output.
fn output(status: u16, body: &str) -> Value {
    let parsed: Option<Value> = serde_json::from_str(body).ok();
    if (200..300).contains(&status) {
        return json!({ "output": parsed.unwrap_or_else(|| Value::String(body.to_string())) });
    }
    let msg = parsed
        .as_ref()
        .and_then(|v| v.get("error"))
        .and_then(Value::as_str)
        .map(str::to_string)
        .or_else(|| {
            // Plain-text errors (such as a rejected request body) are still worth showing.
            let text = body.trim();
            (parsed.is_none() && !text.is_empty() && !text.starts_with('<'))
                .then(|| text.chars().take(300).collect())
        })
        .unwrap_or_else(|| format!("recs service returned HTTP {status}"));
    json!({ "error": msg })
}

fn run(input: &str, debug: bool) -> Value {
    let started = Instant::now();
    let rid = request_id();
    let plugin_input: Value = match serde_json::from_str(input) {
        Ok(v) => v,
        Err(e) => return json!({ "error": format!("bad plugin input: {e}") }),
    };
    let args = plugin_input
        .get("args")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let call = match route(&args) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("recs-shim rejected: {e}");
            return json!({ "error": e });
        }
    };
    let Some(base) = service_url() else {
        return json!({ "error": "recs service URL is not configured" });
    };
    let url = format!("{base}{}", call.path);
    if debug {
        eprintln!(
            "recs-shim {rid} -> {:?} {url} {}",
            call.method,
            call.body.as_ref().map(Value::to_string).unwrap_or_default()
        );
    }

    let agent: ureq::Agent = ureq::Agent::config_builder()
        .timeout_global(Some(TIMEOUT))
        .http_status_as_error(false)
        .build()
        .into();
    let result = match call.method {
        Method::Get => agent.get(&url).header("x-request-id", &rid).call(),
        Method::Post => agent
            .post(&url)
            .header("x-request-id", &rid)
            .header("content-type", "application/json")
            .send(call.body.unwrap_or(Value::Null).to_string()),
    };
    let ms = started.elapsed().as_millis();
    match result {
        Ok(mut resp) => {
            let status = resp.status().as_u16();
            let body = resp.body_mut().read_to_string().unwrap_or_default();
            // One line per call; Stash records it in its log.
            eprintln!(
                "recs-shim op={} status={status} ms={ms} request_id={rid}",
                call.op
            );
            if debug {
                eprintln!("recs-shim {rid} <- {body}");
            }
            output(status, &body)
        }
        Err(e) => {
            eprintln!(
                "recs-shim op={} error=\"{e}\" ms={ms} request_id={rid}",
                call.op
            );
            json!({ "error": format!("recs service unreachable: {e}") })
        }
    }
}

fn main() {
    let mut input = String::new();
    let out = match std::io::stdin().read_to_string(&mut input) {
        Ok(_) => run(
            &input,
            std::env::var_os("RECS_SHIM_DEBUG").is_some_and(|v| v == "1"),
        ),
        Err(e) => json!({ "error": format!("reading stdin: {e}") }),
    };
    let mut stdout = std::io::stdout().lock();
    let _ = writeln!(stdout, "{out}");
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(v: Value) -> Map<String, Value> {
        v.as_object().unwrap().clone()
    }

    #[test]
    fn routes_allowlisted_ops_and_strips_op() {
        let c = route(&args(json!({"op": "related", "scene_id": 3, "limit": 50}))).unwrap();
        assert_eq!((c.method, c.path.as_str()), (Method::Post, "/v1/related"));
        assert_eq!(c.body, Some(json!({"scene_id": 3, "limit": 50})));
        for (op, path) in [
            ("home", "/v1/home"),
            ("play", "/v1/play"),
            ("enqueue", "/v1/enqueue"),
        ] {
            let c = route(&args(json!({"op": op}))).unwrap();
            assert_eq!((c.method, c.path.as_str()), (Method::Post, path));
        }
        let c = route(&args(json!({"op": "less_of"}))).unwrap();
        assert_eq!((c.method, c.path.as_str()), (Method::Get, "/v1/less-of"));
        assert_eq!(
            route(&args(json!({"op": "events", "events": []})))
                .unwrap()
                .path,
            "/v1/events"
        );
        assert_eq!(
            route(&args(json!({"op": "health"}))).unwrap().method,
            Method::Get
        );
    }

    #[test]
    fn rejects_unknown_ops_and_paths() {
        assert!(route(&args(json!({"op": "../v1/sync"}))).is_err());
        assert!(route(&args(json!({"op": "sync"}))).is_err());
        assert!(route(&args(json!({"scene_id": 1}))).is_err());
        assert!(
            route(&args(
                json!({"op": "queue", "queue_id": "../../debug/config"})
            ))
            .is_err()
        );
        assert!(route(&args(json!({"op": "queue", "queue_id": "a?x=1"}))).is_err());
    }

    #[test]
    fn queue_builds_a_bounded_path() {
        let id = "0b9e7c2a-2f3c-4d55-9a0e-1c2b3d4e5f60";
        let c = route(&args(
            json!({"op": "queue", "queue_id": id, "offset": 40, "limit": 5000}),
        ))
        .unwrap();
        assert_eq!(c.path, format!("/v1/queue/{id}?offset=40&limit=200"));
        assert_eq!(c.body, None);
    }

    #[test]
    fn maps_service_responses() {
        assert_eq!(output(200, r#"{"a":1}"#), json!({"output": {"a": 1}}));
        assert_eq!(output(200, "ready"), json!({"output": "ready"}));
        assert_eq!(
            output(404, r#"{"error":"scene 9 is not in the mirror"}"#),
            json!({"error": "scene 9 is not in the mirror"})
        );
        assert_eq!(
            output(502, "<html>"),
            json!({"error": "recs service returned HTTP 502"})
        );
        assert_eq!(
            output(422, "Failed to deserialize the JSON body"),
            json!({"error": "Failed to deserialize the JSON body"})
        );
        assert_eq!(
            output(500, ""),
            json!({"error": "recs service returned HTTP 500"})
        );
    }

    #[test]
    fn bad_input_is_an_error_not_a_crash() {
        assert!(run("not json", false).get("error").is_some());
        assert!(
            run(r#"{"args": {"op": "nope"}}"#, false)
                .get("error")
                .is_some()
        );
    }
}
