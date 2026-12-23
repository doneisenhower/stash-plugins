//! Follows Stash's job queue to record how long each finished job ran, and when each
//! kind of job last finished successfully.
//!
//! A job that leaves the queue is looked up with `findJob`, which also returns the last
//! 10 finished jobs. Job IDs are sequential, so IDs that appear and finish between two
//! polls are found by probing past the highest ID seen.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use serde_json::{Value, json};
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;

use crate::expo::{Counter, Histogram, Kind, MetricSet};
use crate::stash::{Client, StashError, Transport, list, text};

pub const JOB_DURATION_BUCKETS: [f64; 11] = [
    1.0, 5.0, 15.0, 60.0, 300.0, 900.0, 1800.0, 3600.0, 7200.0, 14400.0, 43200.0,
];
pub const JOB_STATUSES: [&str; 6] = [
    "READY",
    "RUNNING",
    "FINISHED",
    "STOPPING",
    "CANCELLED",
    "FAILED",
];
const TERMINAL: [&str; 3] = ["FINISHED", "CANCELLED", "FAILED"];
const MAX_JOB_TYPES: usize = 30;
/// Stash keeps the last 10 finished jobs (its "graveyard").
const MAX_PROBES_PER_POLL: usize = 10;

pub const JOBS_QUERY: &str = "query { jobQueue { id status description progress startTime } }";
const FIND_JOB_QUERY: &str = "query($input: FindJobInput!) { findJob(input: $input) \
    { id status description startTime endTime } }";

/// Parses Stash's RFC 3339 times (nanoseconds, `Z`) into a Unix timestamp. A time
/// without an offset is taken as UTC.
pub fn parse_time(s: &str) -> Option<f64> {
    let s = s.trim();
    if s.is_empty() {
        return None;
    }
    let has_offset = s.ends_with('Z')
        || s.ends_with('z')
        || s.get(s.len().saturating_sub(6)..)
            .is_some_and(|t| (t.starts_with('+') || t.starts_with('-')) && t.as_bytes()[3] == b':');
    let owned;
    let s = if has_offset {
        s
    } else {
        owned = format!("{s}Z");
        &owned
    };
    let t = OffsetDateTime::parse(s, &Rfc3339).ok()?;
    Some(t.unix_timestamp_nanos() as f64 / 1e9)
}

/// Turns job descriptions into a bounded set of `type` label values.
pub struct JobTypes {
    limit: usize,
    known: Mutex<HashSet<String>>,
}

impl Default for JobTypes {
    fn default() -> Self {
        Self::new(MAX_JOB_TYPES)
    }
}

impl JobTypes {
    pub fn new(limit: usize) -> Self {
        Self {
            limit,
            known: Mutex::default(),
        }
    }

    pub fn normalize(description: &str) -> String {
        let d = description.trim();
        const PLUGIN: &str = "running plugin task:";
        if d.len() >= PLUGIN.len() && d[..PLUGIN.len()].eq_ignore_ascii_case(PLUGIN) {
            let task = d[PLUGIN.len()..].trim().trim_end_matches('.').trim();
            if !task.is_empty() {
                return format!("plugin: {task}");
            }
        }
        let t = d.trim_end_matches(['.', ' ']).trim();
        if t.is_empty() {
            "unknown".into()
        } else {
            t.into()
        }
    }

    pub fn name(&self, description: &str) -> String {
        let t = Self::normalize(description);
        let mut known = self.known.lock().unwrap();
        if known.contains(&t) {
            return t;
        }
        if known.len() >= self.limit {
            return "other".into();
        }
        known.insert(t.clone());
        t
    }
}

fn job_id(j: &Value) -> Option<i64> {
    let id = text(j, "id");
    if !id.is_empty() && id.chars().all(|c| c.is_ascii_digit()) {
        id.parse().ok()
    } else {
        None
    }
}

#[derive(Default)]
struct State {
    seen: HashMap<i64, Value>,
    recorded: HashSet<i64>,
    max_id: Option<i64>,
}

pub struct JobTracker<T> {
    client: Arc<Client<T>>,
    pub types: Arc<JobTypes>,
    pub durations: Histogram,
    pub finished: Counter,
    /// End time of the last successful run, per job type.
    last_success: Mutex<BTreeMap<String, f64>>,
    state: tokio::sync::Mutex<State>,
    snapshot: Mutex<Option<(Instant, Vec<Value>)>>,
}

impl<T: Transport> JobTracker<T> {
    pub fn new(client: Arc<Client<T>>, types: Arc<JobTypes>) -> Self {
        Self {
            client,
            types,
            durations: Histogram::new(
                "stash_job_duration_seconds",
                "How long finished Stash jobs ran, by job type.",
                &JOB_DURATION_BUCKETS,
                &["type"],
            ),
            finished: Counter::new(
                "stash_jobs_finished_total",
                "Stash jobs that left the queue, by job type and final status.",
                &["type", "status"],
            ),
            last_success: Mutex::default(),
            state: tokio::sync::Mutex::default(),
            snapshot: Mutex::default(),
        }
    }

    /// The queue from the last poll, if it is no older than `max_age` seconds.
    pub fn latest(&self, max_age: f64) -> Option<Vec<Value>> {
        let snap = self.snapshot.lock().unwrap();
        snap.as_ref()
            .filter(|(at, _)| at.elapsed().as_secs_f64() <= max_age)
            .map(|(_, jobs)| jobs.clone())
    }

    #[cfg(test)]
    pub async fn max_id(&self) -> Option<i64> {
        self.state.lock().await.max_id
    }

    #[cfg(test)]
    pub async fn is_followed(&self, id: i64) -> bool {
        self.state.lock().await.seen.contains_key(&id)
    }

    /// Adds the duration histogram, the finished counter and the last-success times.
    pub fn export(&self, ms: &mut MetricSet) {
        ms.extend([self.durations.metric(), self.finished.metric()]);
        let name = "stash_job_last_success_timestamp_seconds";
        let help = "When a job of each type last finished successfully (Unix time), \
                    for jobs seen since the exporter started.";
        ms.declare(name, Kind::Gauge, help);
        for (t, ts) in self.last_success.lock().unwrap().iter() {
            ms.gauge(name, help, *ts, &[("type", t)]);
        }
    }

    async fn find(&self, id: i64) -> Option<Value> {
        let vars = json!({ "input": { "id": id.to_string() } });
        match self.client.gql("jobs", FIND_JOB_QUERY, vars).await {
            Ok(data) => data.get("findJob").filter(|j| !j.is_null()).cloned(),
            Err(e) => {
                tracing::debug!("findJob {id}: {e}");
                None
            }
        }
    }

    fn record(&self, state: &mut State, id: i64, last_seen: Option<&Value>, fin: Option<&Value>) {
        state.recorded.insert(id);
        if state.recorded.len() > 1000 {
            let mut ids: Vec<i64> = state.recorded.iter().copied().collect();
            ids.sort_unstable();
            state.recorded = ids[ids.len() - 500..].iter().copied().collect();
        }
        let desc = fin
            .or(last_seen)
            .map(|j| text(j, "description"))
            .unwrap_or_default();
        let jtype = self.types.name(&desc);
        let Some(fin) = fin else {
            self.finished
                .inc(&[("type", &jtype), ("status", "unknown")], 1.0);
            tracing::debug!("job {id} ({jtype}) finished; final state no longer available");
            return;
        };
        let status = match text(fin, "status") {
            s if s.is_empty() => "unknown".to_string(),
            s => s.to_lowercase(),
        };
        self.finished
            .inc(&[("type", &jtype), ("status", &status)], 1.0);
        let start = parse_time(&text(fin, "startTime"));
        let end = parse_time(&text(fin, "endTime"));
        if let (Some(start), Some(end)) = (start, end)
            && end >= start
        {
            self.durations.observe(&[("type", &jtype)], end - start);
            tracing::debug!("job {id} ({jtype}) {status} after {:.1}s", end - start);
        }
        if status == "finished"
            && let Some(end) = end
        {
            let mut last = self.last_success.lock().unwrap();
            let slot = last.entry(jtype).or_insert(end);
            *slot = slot.max(end);
        }
    }

    pub async fn poll(&self) -> Result<(), StashError> {
        let data = self.client.gql("jobs", JOBS_QUERY, json!({})).await?;
        let jobs = list(&data, "jobQueue");
        let current: HashMap<i64, Value> = jobs
            .iter()
            .filter_map(|j| job_id(j).map(|id| (id, j.clone())))
            .collect();
        let mut st = self.state.lock().await;

        // Stash restarted: IDs start again from 1.
        if let Some(max) = st.max_id
            && current
                .keys()
                .any(|i| *i < max && !st.seen.contains_key(i) && !st.recorded.contains(i))
        {
            tracing::info!(
                "Stash's job IDs went back; it probably restarted. Resetting job tracking"
            );
            st.seen.clear();
            st.recorded.clear();
            st.max_id = None;
        }

        let mut gone: Vec<i64> = st
            .seen
            .keys()
            .filter(|i| !current.contains_key(i))
            .copied()
            .collect();
        gone.sort_unstable();
        for id in gone {
            let last = st.seen.remove(&id);
            let fin = self.find(id).await;
            self.record(&mut st, id, last.as_ref(), fin.as_ref());
        }

        if let Some(max) = st.max_id {
            let highest_queued = current.keys().max().copied();
            let (mut probe, mut probes) = (max + 1, 0);
            let mut new_max = max;
            while probes < MAX_PROBES_PER_POLL {
                if current.contains_key(&probe) {
                    probe += 1;
                    continue;
                }
                probes += 1;
                let Some(job) = self.find(probe).await else {
                    if highest_queued.is_none_or(|h| probe > h) {
                        break;
                    }
                    probe += 1; // a gap below a queued job; keep looking
                    continue;
                };
                if TERMINAL.contains(&text(&job, "status").as_str()) {
                    if !st.recorded.contains(&probe) {
                        self.record(&mut st, probe, None, Some(&job));
                    }
                } else {
                    // Queued or running but missed by the snapshot: follow it from now on.
                    st.seen.insert(probe, job);
                }
                new_max = new_max.max(probe);
                probe += 1;
            }
            st.max_id = Some(new_max);
        }

        for (id, j) in &current {
            st.seen.insert(*id, j.clone());
        }
        if let Some(h) = current.keys().max() {
            st.max_id = Some(st.max_id.unwrap_or(0).max(*h));
        }
        *self.snapshot.lock().unwrap() = Some((Instant::now(), jobs));
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::expo::render;
    use crate::stash::fake::Fake;

    fn ts(t: i64) -> String {
        OffsetDateTime::from_unix_timestamp(t)
            .unwrap()
            .format(&Rfc3339)
            .unwrap()
    }

    #[test]
    fn parses_stash_times() {
        assert_eq!(parse_time("1970-01-01T00:01:40Z"), Some(100.0));
        let t = parse_time("1970-01-01T00:01:40.123456789Z").unwrap();
        assert!((t - 100.123456).abs() < 1e-5);
        assert_eq!(parse_time("1970-01-01T01:01:40+01:00"), Some(100.0));
        assert_eq!(parse_time("1970-01-01T00:01:40"), Some(100.0));
        assert_eq!(parse_time(""), None);
        assert_eq!(parse_time("yesterday"), None);
    }

    #[test]
    fn normalizes_job_types() {
        assert_eq!(JobTypes::normalize("Scanning..."), "Scanning");
        assert_eq!(
            JobTypes::normalize("Running plugin task: Check new and changed files"),
            "plugin: Check new and changed files"
        );
        assert_eq!(JobTypes::normalize(""), "unknown");
    }

    #[test]
    fn caps_job_types() {
        let jt = JobTypes::new(2);
        assert_eq!(jt.name("A..."), "A");
        assert_eq!(jt.name("B"), "B");
        assert_eq!(jt.name("C"), "other");
        assert_eq!(jt.name("A"), "A");
    }

    /// A fake Stash with a job queue and a graveyard of finished jobs.
    struct World {
        fake: Fake,
        queue: Arc<Mutex<Vec<Value>>>,
        done: Arc<Mutex<HashMap<String, Value>>>,
        tracker: JobTracker<Fake>,
    }

    fn job(id: i64, status: &str, desc: &str, start: i64) -> Value {
        json!({"id": id.to_string(), "status": status, "description": desc,
               "progress": 0.5, "startTime": ts(start)})
    }

    impl World {
        fn new() -> Self {
            let fake = Fake::new();
            let queue: Arc<Mutex<Vec<Value>>> = Arc::default();
            let done: Arc<Mutex<HashMap<String, Value>>> = Arc::default();
            let q = queue.clone();
            fake.on("jobQueue", move |_, _| {
                Ok(json!({ "jobQueue": q.lock().unwrap().clone() }))
            });
            let d = done.clone();
            fake.on("findJob", move |_, v| {
                let id = v["input"]["id"].as_str().unwrap().to_string();
                Ok(json!({ "findJob": d.lock().unwrap().get(&id).cloned() }))
            });
            let client = Arc::new(Client::new(fake.clone()));
            let tracker = JobTracker::new(client, Arc::default());
            Self {
                fake,
                queue,
                done,
                tracker,
            }
        }

        fn queue(&self, jobs: Vec<Value>) {
            *self.queue.lock().unwrap() = jobs;
        }

        fn finish(&self, id: i64, status: &str, desc: &str, start: i64, end: Option<i64>) {
            let mut j = job(id, status, desc, start);
            j["endTime"] = end.map_or(Value::Null, |e| Value::String(ts(e)));
            self.done.lock().unwrap().insert(id.to_string(), j);
        }

        fn finished(&self, t: &str, status: &str) -> f64 {
            self.tracker
                .finished
                .get(&[("type", t), ("status", status)])
        }
    }

    #[tokio::test]
    async fn job_seen_running_then_finished() {
        let w = World::new();
        w.queue(vec![job(1, "RUNNING", "Scanning...", 1000)]);
        w.tracker.poll().await.unwrap();
        w.queue(vec![]);
        w.finish(1, "FINISHED", "Scanning...", 1000, Some(1120));
        w.tracker.poll().await.unwrap();
        assert_eq!(w.finished("Scanning", "finished"), 1.0);
        assert_eq!(w.tracker.durations.count(&[("type", "Scanning")]), 1);
        let text = render([&w.tracker.durations.metric()]);
        assert!(text.contains("stash_job_duration_seconds_sum{type=\"Scanning\"} 120"));
        let mut ms = MetricSet::default();
        w.tracker.export(&mut ms);
        let last = ms.get("stash_job_last_success_timestamp_seconds").unwrap();
        assert_eq!(last.value(&[("type", "Scanning")]), Some(1120.0));
    }

    #[tokio::test]
    async fn failed_cancelled_and_lost() {
        let w = World::new();
        w.queue(vec![
            job(1, "RUNNING", "Identifying...", 1000),
            job(2, "READY", "Auto tagging...", 1000),
            job(3, "READY", "Cleaning...", 1000),
        ]);
        w.tracker.poll().await.unwrap();
        w.queue(vec![]);
        w.finish(1, "FAILED", "Identifying...", 1000, Some(1120));
        w.finish(2, "CANCELLED", "Auto tagging...", 1000, None); // cancelled before it started
        // Job 3 is gone from the graveyard: findJob returns nothing.
        w.tracker.poll().await.unwrap();
        assert_eq!(w.finished("Identifying", "failed"), 1.0);
        assert_eq!(w.finished("Auto tagging", "cancelled"), 1.0);
        assert_eq!(w.finished("Cleaning", "unknown"), 1.0);
        assert_eq!(w.tracker.durations.count(&[("type", "Identifying")]), 1);
        assert_eq!(w.tracker.durations.count(&[("type", "Auto tagging")]), 0);
        let mut ms = MetricSet::default();
        w.tracker.export(&mut ms);
        let last = ms.get("stash_job_last_success_timestamp_seconds").unwrap();
        assert!(last.samples.is_empty(), "only successes count");
    }

    #[tokio::test]
    async fn jobs_that_start_and_finish_between_polls() {
        let w = World::new();
        w.queue(vec![job(3, "RUNNING", "Scanning...", 1000)]);
        w.tracker.poll().await.unwrap();
        w.queue(vec![]);
        w.finish(3, "FINISHED", "Scanning...", 1000, Some(1120));
        // Never seen queued.
        w.finish(
            4,
            "FINISHED",
            "Running plugin task: Sync all scenes",
            2000,
            Some(2030),
        );
        w.tracker.poll().await.unwrap();
        assert_eq!(w.finished("plugin: Sync all scenes", "finished"), 1.0);
        assert_eq!(w.tracker.max_id().await, Some(4));
        // Nothing new: one probe for ID 5, no double counting.
        let calls = w.fake.total_calls();
        w.tracker.poll().await.unwrap();
        assert_eq!(w.fake.total_calls() - calls, 2, "jobQueue + findJob(5)");
        assert_eq!(w.finished("Scanning", "finished"), 1.0);
    }

    #[tokio::test]
    async fn gap_below_a_queued_job() {
        let w = World::new();
        w.queue(vec![job(1, "RUNNING", "Scanning...", 1000)]);
        w.tracker.poll().await.unwrap();
        w.finish(1, "FINISHED", "Scanning...", 1000, Some(1120));
        w.finish(2, "FINISHED", "Generating...", 1000, Some(1120));
        w.finish(3, "FAILED", "Cleaning...", 1000, Some(1120));
        w.queue(vec![job(4, "RUNNING", "Exporting...", 1000)]);
        w.tracker.poll().await.unwrap();
        assert_eq!(w.finished("Generating", "finished"), 1.0);
        assert_eq!(w.finished("Cleaning", "failed"), 1.0);
        assert_eq!(w.tracker.max_id().await, Some(4));
        assert!(w.tracker.is_followed(4).await);
    }

    #[tokio::test]
    async fn probe_finds_running_job_missed_by_snapshot() {
        let w = World::new();
        w.queue(vec![job(1, "RUNNING", "Scanning...", 1000)]);
        w.tracker.poll().await.unwrap();
        w.queue(vec![]);
        w.finish(1, "FINISHED", "Scanning...", 1000, Some(1120));
        // A race: running, but not in our snapshot.
        w.done
            .lock()
            .unwrap()
            .insert("2".into(), job(2, "RUNNING", "Generating...", 1000));
        w.tracker.poll().await.unwrap();
        assert!(w.tracker.is_followed(2).await);
        w.finish(2, "FINISHED", "Generating...", 1000, Some(1120));
        w.tracker.poll().await.unwrap();
        assert_eq!(w.finished("Generating", "finished"), 1.0);
    }

    #[tokio::test]
    async fn stash_restart_resets_ids() {
        let w = World::new();
        w.queue(vec![job(10, "RUNNING", "Scanning...", 1000)]);
        w.tracker.poll().await.unwrap();
        w.queue(vec![]);
        w.finish(10, "FINISHED", "Scanning...", 1000, Some(1120));
        w.tracker.poll().await.unwrap();
        // Stash restarted: IDs from 1.
        w.queue(vec![job(1, "RUNNING", "Generating...", 1000)]);
        w.tracker.poll().await.unwrap();
        assert_eq!(w.tracker.max_id().await, Some(1));
        w.queue(vec![]);
        w.finish(1, "FINISHED", "Generating...", 1000, Some(1120));
        w.tracker.poll().await.unwrap();
        assert_eq!(w.finished("Generating", "finished"), 1.0);
    }

    #[tokio::test]
    async fn snapshot_age() {
        let w = World::new();
        assert!(w.tracker.latest(5.0).is_none());
        w.queue(vec![job(1, "RUNNING", "Scanning...", 1000)]);
        w.tracker.poll().await.unwrap();
        let ids: Vec<String> = w
            .tracker
            .latest(5.0)
            .unwrap()
            .iter()
            .map(|j| text(j, "id"))
            .collect();
        assert_eq!(ids, ["1"]);
    }
}
