//! Counts new entries in Stash's log buffer by level.
//!
//! Stash keeps a short buffer of recent log entries and serves it over GraphQL. Each
//! poll counts the entries newer than the newest one seen before. Only the time and
//! level are read, never the message.

use std::sync::Arc;

use serde_json::json;
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;

use crate::expo::Counter;
use crate::stash::{Client, StashError, Transport, list, text};

const LOGS_QUERY: &str = "query { logs { time level } }";
pub const LEVELS: [&str; 6] = ["trace", "debug", "info", "progress", "warning", "error"];

pub struct LogTracker<T> {
    client: Arc<Client<T>>,
    pub entries: Counter,
    /// The newest entry seen, in Unix nanoseconds. None until the first poll: what is
    /// already in the buffer at startup isn't counted.
    newest: tokio::sync::Mutex<Option<i128>>,
}

fn nanos(s: &str) -> Option<i128> {
    OffsetDateTime::parse(s.trim(), &Rfc3339)
        .ok()
        .map(OffsetDateTime::unix_timestamp_nanos)
}

impl<T: Transport> LogTracker<T> {
    pub fn new(client: Arc<Client<T>>) -> Self {
        let entries = Counter::new(
            "stash_log_entries_total",
            "Entries written to Stash's log since the exporter started, by level.",
            &["level"],
        );
        for l in LEVELS {
            entries.inc(&[("level", l)], 0.0);
        }
        Self {
            client,
            entries,
            newest: tokio::sync::Mutex::default(),
        }
    }

    pub async fn poll(&self) -> Result<(), StashError> {
        let data = self.client.gql("logs", LOGS_QUERY, json!({})).await?;
        let entries: Vec<(i128, String)> = list(&data, "logs")
            .iter()
            .filter_map(|e| Some((nanos(&text(e, "time"))?, text(e, "level").to_lowercase())))
            .collect();
        let mut newest = self.newest.lock().await;
        let max = entries.iter().map(|(t, _)| *t).max();
        if let Some(seen) = *newest {
            for (t, level) in &entries {
                if *t > seen && !level.is_empty() {
                    self.entries.inc(&[("level", level)], 1.0);
                }
            }
            *newest = Some(max.map_or(seen, |m| m.max(seen)));
        } else {
            // First poll: start from what's there, or from now if the buffer is empty.
            *newest = Some(max.unwrap_or_else(|| OffsetDateTime::now_utc().unix_timestamp_nanos()));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use serde_json::Value;

    use super::*;
    use crate::stash::fake::Fake;

    #[tokio::test]
    async fn counts_only_new_entries_by_level() {
        let fake = Fake::new();
        let buffer: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(vec![
            json!({"time": "2026-01-01T00:00:01.5Z", "level": "Error"}),
            json!({"time": "2026-01-01T00:00:02Z", "level": "Info"}),
        ]));
        let b = buffer.clone();
        fake.on("logs", move |_, _| {
            Ok(json!({ "logs": b.lock().unwrap().clone() }))
        });
        let logs = LogTracker::new(Arc::new(Client::new(fake)));

        logs.poll().await.unwrap();
        assert_eq!(
            logs.entries.get(&[("level", "error")]),
            0.0,
            "the backlog isn't counted"
        );

        // Stash lists the newest first; two new entries arrive.
        buffer.lock().unwrap().splice(
            0..0,
            [
                json!({"time": "2026-01-01T00:00:03.000000001Z", "level": "Warning"}),
                json!({"time": "2026-01-01T00:00:02.5Z", "level": "Error"}),
            ],
        );
        logs.poll().await.unwrap();
        assert_eq!(logs.entries.get(&[("level", "warning")]), 1.0);
        assert_eq!(logs.entries.get(&[("level", "error")]), 1.0);
        assert_eq!(logs.entries.get(&[("level", "info")]), 0.0);

        // Nothing new: nothing counted twice.
        logs.poll().await.unwrap();
        assert_eq!(logs.entries.get(&[("level", "error")]), 1.0);
    }
}
