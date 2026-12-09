#!/usr/bin/env python3
"""stash-exporter: Prometheus metrics for Stash.

Serves /metrics with library statistics, per-tag scene counts, Stash's job
queue, task durations and the latency of Stash's API. Everything comes from
Stash's GraphQL API; nothing is read from disk.

Standard library only. Configured through environment variables; see README.md.
"""

from __future__ import annotations

import json
import math
import os
import re
import signal
import sys
import threading
import time
import urllib.error
import urllib.request
from datetime import datetime, timezone
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from typing import Any, Callable, Dict, Iterable, List, NamedTuple, Optional, Sequence, Set, Tuple

VERSION = "0.1.0"
LATENCY_BUCKETS: Tuple[float, ...] = (0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0)
JOB_DURATION_BUCKETS: Tuple[float, ...] = (1, 5, 15, 60, 300, 900, 1800, 3600, 7200, 14400, 43200)
JOB_STATUSES: Tuple[str, ...] = ("READY", "RUNNING", "FINISHED", "STOPPING", "CANCELLED", "FAILED")
TERMINAL_STATUSES = {"FINISHED", "CANCELLED", "FAILED"}
MAX_JOB_TYPES = 30
MAX_PROBES_PER_POLL = 10  # Stash keeps the last 10 finished jobs (its "graveyard")
CONTENT_TYPE = "text/plain; version=0.0.4; charset=utf-8"

Labels = Tuple[Tuple[str, str], ...]

STATS_QUERY = """query { stats {
  scene_count scenes_size scenes_duration image_count images_size gallery_count
  performer_count studio_count group_count tag_count total_o_count
  total_play_duration total_play_count scenes_played } }"""
VERSION_QUERY = "query { version { version hash } }"
JOBS_QUERY = "query { jobQueue { id status description progress startTime } }"
FIND_JOB_QUERY = ("query($input: FindJobInput!) { findJob(input: $input) "
                  "{ id status description startTime endTime } }")
TAG_QUERY = ("query($tf: TagFilterType) { findTags(tag_filter: $tf, filter: {per_page: 1}) "
             "{ tags { name scene_count(depth: -1) children { name scene_count } } } }")


# --------------------------------------------------------------------------- logging

_debug = os.environ.get("LOG_LEVEL", "info").lower() == "debug"


def log(level: str, msg: str) -> None:
    if level == "debug" and not _debug:
        return
    ts = datetime.now(timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ")
    sys.stderr.write(f"{ts} {level:5} {msg}\n")
    sys.stderr.flush()


# --------------------------------------------------------------------------- exposition format

class Sample(NamedTuple):
    suffix: str  # "", "_bucket", "_sum" or "_count"
    labels: Labels
    value: float


class Metric(NamedTuple):
    name: str
    kind: str  # gauge, counter or histogram
    help: str
    samples: List[Sample]


def escape_label(value: str) -> str:
    return value.replace("\\", "\\\\").replace('"', '\\"').replace("\n", "\\n")


def escape_help(text: str) -> str:
    return text.replace("\\", "\\\\").replace("\n", "\\n")


def fmt_value(v: float) -> str:
    if math.isnan(v):
        return "NaN"
    if math.isinf(v):
        return "+Inf" if v > 0 else "-Inf"
    if float(v).is_integer() and abs(v) < 1e15:
        return str(int(v))
    return repr(float(v))


def render(metrics: Iterable[Metric]) -> str:
    """Prometheus text exposition format 0.0.4, metrics sorted by name."""
    out: List[str] = []
    for m in sorted(metrics, key=lambda m: m.name):
        out.append(f"# HELP {m.name} {escape_help(m.help)}")
        out.append(f"# TYPE {m.name} {m.kind}")
        for s in m.samples:
            labels = ",".join(f'{k}="{escape_label(v)}"' for k, v in s.labels)
            out.append(f"{m.name}{s.suffix}{{{labels}}} {fmt_value(s.value)}" if labels
                       else f"{m.name}{s.suffix} {fmt_value(s.value)}")
    return "\n".join(out) + "\n"


class MetricSet:
    """Collects samples per metric name, in insertion order."""

    def __init__(self) -> None:
        self.metrics: Dict[str, Metric] = {}

    def add(self, name: str, kind: str, help: str, value: float, **labels: str) -> None:
        m = self.metrics.get(name)
        if m is None:
            m = self.metrics[name] = Metric(name, kind, help, [])
        m.samples.append(Sample("", tuple(labels.items()), float(value)))

    def gauge(self, name: str, help: str, value: float, **labels: str) -> None:
        self.add(name, "gauge", help, value, **labels)

    def declare(self, name: str, kind: str, help: str) -> None:
        """Make sure a metric is listed even when it has no samples."""
        if name not in self.metrics:
            self.metrics[name] = Metric(name, kind, help, [])

    def extend(self, metrics: Iterable[Metric]) -> None:
        for m in metrics:
            self.metrics[m.name] = m

    def all(self) -> List[Metric]:
        return list(self.metrics.values())


def _key(label_names: Sequence[str], labels: Dict[str, str]) -> Labels:
    return tuple((n, str(labels.get(n, ""))) for n in label_names)


class Counter:
    def __init__(self, name: str, help: str, label_names: Sequence[str]) -> None:
        self.name, self.help, self.label_names = name, help, tuple(label_names)
        self.values: Dict[Labels, float] = {}
        self.lock = threading.Lock()

    def inc(self, labels: Dict[str, str], amount: float = 1.0) -> None:
        with self.lock:
            k = _key(self.label_names, labels)
            self.values[k] = self.values.get(k, 0.0) + amount

    def get(self, labels: Dict[str, str]) -> float:
        with self.lock:
            return self.values.get(_key(self.label_names, labels), 0.0)

    def metric(self) -> Metric:
        with self.lock:
            samples = [Sample("", k, v) for k, v in sorted(self.values.items())]
        return Metric(self.name, "counter", self.help, samples)


class Histogram:
    def __init__(self, name: str, help: str, buckets: Sequence[float], label_names: Sequence[str]) -> None:
        self.name, self.help, self.label_names = name, help, tuple(label_names)
        self.buckets = tuple(sorted(float(b) for b in buckets))
        self.series: Dict[Labels, Tuple[List[int], List[float]]] = {}  # labels -> (bucket counts, [sum, count])
        self.lock = threading.Lock()

    def observe(self, labels: Dict[str, str], value: float) -> None:
        with self.lock:
            k = _key(self.label_names, labels)
            counts, totals = self.series.setdefault(k, ([0] * len(self.buckets), [0.0, 0.0]))
            for i, b in enumerate(self.buckets):
                if value <= b:
                    counts[i] += 1
            totals[0] += value
            totals[1] += 1

    def count(self, labels: Dict[str, str]) -> int:
        with self.lock:
            s = self.series.get(_key(self.label_names, labels))
            return int(s[1][1]) if s else 0

    def metric(self) -> Metric:
        samples: List[Sample] = []
        with self.lock:
            for k, (counts, (total, n)) in sorted(self.series.items()):
                for b, c in zip(self.buckets, counts):
                    samples.append(Sample("_bucket", k + (("le", fmt_value(b)),), c))
                samples.append(Sample("_bucket", k + (("le", "+Inf"),), n))
                samples.append(Sample("_sum", k, total))
                samples.append(Sample("_count", k, n))
        return Metric(self.name, "histogram", self.help, samples)


# --------------------------------------------------------------------------- Stash client

class StashError(Exception):
    pass


class StashClient:
    """GraphQL client that times every request and counts failures."""

    def __init__(self, url: str, api_key: Optional[str], timeout: float,
                 latency: Histogram, errors: Counter) -> None:
        self.base = url.rstrip("/")
        self.timeout = timeout
        self.latency = latency
        self.errors = errors
        self.headers = {"Content-Type": "application/json", "Accept": "application/json"}
        if api_key:
            self.headers["ApiKey"] = api_key

    def _timed(self, request: str, fn: Callable[[], Any]) -> Any:
        started = time.perf_counter()
        try:
            return fn()
        except Exception:
            self.errors.inc({"request": request})
            raise
        finally:
            self.latency.observe({"request": request}, time.perf_counter() - started)

    def gql(self, request: str, query: str, variables: Optional[Dict[str, Any]] = None) -> Dict[str, Any]:
        def call() -> Dict[str, Any]:
            body = json.dumps({"query": query, "variables": variables or {}}).encode()
            req = urllib.request.Request(self.base + "/graphql", data=body, headers=self.headers)
            try:
                with urllib.request.urlopen(req, timeout=self.timeout) as resp:
                    out: Dict[str, Any] = json.loads(resp.read())
            except urllib.error.HTTPError as e:
                hint = " (check STASH_API_KEY)" if e.code in (401, 403) else ""
                raise StashError(f"{request}: HTTP {e.code}{hint}") from e
            except (urllib.error.URLError, OSError, ValueError) as e:
                raise StashError(f"{request}: {getattr(e, 'reason', e)}") from e
            if out.get("errors"):
                raise StashError(f"{request}: {out['errors'][0].get('message', out['errors'])}")
            data: Dict[str, Any] = out.get("data") or {}
            return data
        result: Dict[str, Any] = self._timed(request, call)
        return result

    def healthz(self) -> bool:
        def call() -> bool:
            req = urllib.request.Request(self.base + "/healthz")
            with urllib.request.urlopen(req, timeout=self.timeout) as resp:
                return 200 <= int(resp.status) < 300
        try:
            ok: bool = self._timed("healthz", call)
            return ok
        except Exception as e:
            log("debug", f"healthz failed: {e}")
            return False


# --------------------------------------------------------------------------- jobs

def parse_time(s: Optional[str]) -> Optional[float]:
    """Parse Stash's RFC 3339 times (nanoseconds, 'Z') into a Unix timestamp."""
    if not s:
        return None
    m = re.match(r"^(\d{4}-\d\d-\d\dT\d\d:\d\d:\d\d)(?:\.(\d+))?(Z|[+-]\d\d:\d\d)?$", s.strip())
    if not m:
        return None
    base, frac, tz = m.groups()
    iso = base + (f".{(frac or '')[:6].ljust(6, '0')}" if frac else "") + ("+00:00" if tz in (None, "Z") else tz)
    try:
        return datetime.fromisoformat(iso).timestamp()
    except ValueError:
        return None


class JobTypes:
    """Turns job descriptions into a bounded set of `type` label values."""

    def __init__(self, limit: int = MAX_JOB_TYPES) -> None:
        self.limit = limit
        self.known: Set[str] = set()
        self.lock = threading.Lock()

    @staticmethod
    def normalize(description: str) -> str:
        d = (description or "").strip()
        m = re.match(r"^Running plugin task:\s*(.+)$", d, re.IGNORECASE)
        if m:
            return "plugin: " + m.group(1).strip().rstrip(".").strip()
        return d.rstrip(". ").strip() or "unknown"

    def name(self, description: str) -> str:
        t = self.normalize(description)
        with self.lock:
            if t in self.known:
                return t
            if len(self.known) >= self.limit:
                return "other"
            self.known.add(t)
            return t


def job_status_label(status: Optional[str]) -> str:
    return (status or "unknown").lower()


class JobTracker:
    """Follows Stash's job queue to record how long each finished job ran.

    A job that leaves the queue is looked up with findJob, which also returns the
    last 10 finished jobs. Job ids are sequential, so ids that appear and finish
    between two polls are found by probing past the highest id seen.
    """

    def __init__(self, client: StashClient, durations: Histogram, finished: Counter,
                 types: Optional[JobTypes] = None) -> None:
        self.client = client
        self.durations = durations
        self.finished = finished
        self.types = types or JobTypes()
        self.seen: Dict[int, Dict[str, Any]] = {}
        self.recorded: Set[int] = set()
        self.max_id: Optional[int] = None
        self.snapshot: List[Dict[str, Any]] = []
        self.snapshot_time = 0.0
        self.lock = threading.Lock()

    def latest(self, max_age: float) -> Optional[List[Dict[str, Any]]]:
        with self.lock:
            if time.time() - self.snapshot_time <= max_age:
                return list(self.snapshot)
            return None

    def _find(self, job_id: int) -> Optional[Dict[str, Any]]:
        try:
            job: Optional[Dict[str, Any]] = self.client.gql("jobs", FIND_JOB_QUERY, {"input": {"id": str(job_id)}}).get("findJob")
            return job
        except StashError as e:
            log("debug", f"findJob {job_id}: {e}")
            return None

    def _record(self, job_id: int, last_seen: Optional[Dict[str, Any]], final: Optional[Dict[str, Any]]) -> None:
        self.recorded.add(job_id)
        if len(self.recorded) > 1000:
            self.recorded = set(sorted(self.recorded)[-500:])
        desc = str((final or last_seen or {}).get("description") or "")
        jtype = self.types.name(desc)
        if final is None:
            self.finished.inc({"type": jtype, "status": "unknown"})
            log("debug", f"job {job_id} ({jtype}) finished; final state no longer available")
            return
        status = job_status_label(final.get("status"))
        self.finished.inc({"type": jtype, "status": status})
        start, end = parse_time(final.get("startTime")), parse_time(final.get("endTime"))
        if start is not None and end is not None and end >= start:
            self.durations.observe({"type": jtype}, end - start)
            log("debug", f"job {job_id} ({jtype}) {status} after {end - start:.1f}s")

    def poll(self) -> None:
        jobs: List[Dict[str, Any]] = self.client.gql("jobs", JOBS_QUERY).get("jobQueue") or []
        current = {int(j["id"]): j for j in jobs if str(j.get("id", "")).isdigit()}

        # Stash restarted: ids start again from 1.
        if self.max_id is not None and any(i < self.max_id and i not in self.seen and i not in self.recorded
                                           for i in current):
            log("info", "Stash's job ids went back; it probably restarted. Resetting job tracking")
            self.seen.clear()
            self.recorded.clear()
            self.max_id = None

        for job_id in sorted(set(self.seen) - set(current)):
            self._record(job_id, self.seen.pop(job_id), self._find(job_id))

        if self.max_id is not None:
            probe, probes = self.max_id + 1, 0
            while probes < MAX_PROBES_PER_POLL:
                if probe in current:
                    probe += 1
                    continue
                probes += 1
                job = self._find(probe)
                if job is None:
                    if not current or probe > max(current):
                        break
                    probe += 1  # a gap below a queued job; keep looking
                    continue
                if str(job.get("status")) in TERMINAL_STATUSES:
                    if probe not in self.recorded:
                        self._record(probe, None, job)
                else:  # queued or running but missed by the snapshot: follow it from now on
                    self.seen[probe] = job
                self.max_id = max(self.max_id, probe)
                probe += 1

        self.seen.update(current)
        if current:
            self.max_id = max([self.max_id or 0, *current])
        with self.lock:
            self.snapshot = list(current.values())
            self.snapshot_time = time.time()

    def run_forever(self, interval: float, stop: threading.Event) -> None:
        while not stop.is_set():
            try:
                self.poll()
            except StashError as e:
                log("debug", f"job poll failed: {e}")
            except Exception as e:  # never let the poller die
                log("error", f"job poll crashed: {e!r}")
            stop.wait(interval)


# --------------------------------------------------------------------------- collection

STAT_GAUGES: Tuple[Tuple[str, str, str], ...] = (
    ("scene_count", "stash_scenes", "Number of scenes."),
    ("scenes_size", "stash_scenes_size_bytes", "Total size of scene files."),
    ("scenes_duration", "stash_scenes_duration_seconds", "Total duration of scenes."),
    ("image_count", "stash_images", "Number of images."),
    ("images_size", "stash_images_size_bytes", "Total size of image files."),
    ("gallery_count", "stash_galleries", "Number of galleries."),
    ("performer_count", "stash_performers", "Number of performers."),
    ("studio_count", "stash_studios", "Number of studios."),
    ("group_count", "stash_groups", "Number of groups."),
    ("tag_count", "stash_tags", "Number of tags."),
    ("total_play_count", "stash_scene_plays", "Total scene play count."),
    ("total_play_duration", "stash_scene_play_duration_seconds", "Total time spent playing scenes."),
    ("scenes_played", "stash_scenes_played", "Number of scenes played at least once."),
    ("total_o_count", "stash_scene_o_counter", "Total O-counter across scenes."),
)


class Exporter:
    def __init__(self, client: StashClient, tag_parents: Sequence[str], tracker: Optional[JobTracker],
                 job_poll_seconds: float, cache_seconds: float) -> None:
        self.client = client
        self.tag_parents = [p for p in tag_parents if p]
        self.tracker = tracker
        self.job_poll_seconds = job_poll_seconds
        self.cache_seconds = cache_seconds
        self.types = tracker.types if tracker else JobTypes()
        self.lock = threading.Lock()
        self.cached: Optional[Tuple[float, str]] = None
        self.collections = 0

    def scrape(self) -> str:
        with self.lock:
            now = time.time()
            if self.cached and self.cache_seconds > 0 and now - self.cached[0] < self.cache_seconds:
                return self.cached[1]
            text = render(self.collect())
            self.cached = (time.time(), text)
            return text

    def _jobs(self) -> List[Dict[str, Any]]:
        if self.tracker and self.job_poll_seconds > 0:
            snap = self.tracker.latest(max_age=3 * self.job_poll_seconds)
            if snap is not None:
                return snap
        jobs: List[Dict[str, Any]] = self.client.gql("jobs", JOBS_QUERY).get("jobQueue") or []
        return jobs

    def collect(self) -> List[Metric]:
        self.collections += 1
        started = time.perf_counter()
        ms = MetricSet()
        up = 1
        try:
            stats = self.client.gql("stats", STATS_QUERY).get("stats") or {}
            version = self.client.gql("version", VERSION_QUERY).get("version") or {}
            for key, name, help in STAT_GAUGES:
                ms.gauge(name, help, float(stats.get(key) or 0))
            ms.gauge("stash_info", "Stash version.", 1,
                     version=str(version.get("version") or ""), hash=str(version.get("hash") or ""))
            self._collect_tags(ms)
            self._collect_jobs(ms)
        except StashError as e:
            up = 0
            log("error", f"collecting from Stash failed: {e}")
        healthy = self.client.healthz()
        ms.gauge("stash_up", "1 if the last collection from Stash's API succeeded.", up)
        ms.gauge("stash_healthz_up", "1 if Stash's /healthz endpoint answered.", 1 if healthy else 0)
        ms.extend([self.client.latency.metric(), self.client.errors.metric()])
        if self.tracker:
            ms.extend([self.tracker.durations.metric(), self.tracker.finished.metric()])
        ms.gauge("stash_exporter_build_info", "Exporter version.", 1, version=VERSION)
        ms.gauge("stash_scrape_duration_seconds", "Time the exporter took to collect from Stash.",
                 time.perf_counter() - started)
        return ms.all()

    def _collect_tags(self, ms: MetricSet) -> None:
        ms.declare("stash_tag_scenes", "gauge", "Scenes per child tag of each configured parent tag.")
        for parent in self.tag_parents:
            tags = self.client.gql("tags", TAG_QUERY, {"tf": {"name": {"value": parent, "modifier": "EQUALS"}}}) \
                .get("findTags", {}).get("tags") or []
            if not tags:
                log("debug", f"parent tag {parent!r} does not exist yet")
                ms.gauge("stash_tag_group_scenes", "Scenes with a configured parent tag or any of its children.",
                         0, parent=parent)
                continue
            tag = tags[0]
            ms.gauge("stash_tag_group_scenes", "Scenes with a configured parent tag or any of its children.",
                     float(tag.get("scene_count") or 0), parent=parent)
            for child in sorted(tag.get("children") or [], key=lambda c: str(c.get("name"))):
                ms.gauge("stash_tag_scenes", "Scenes per child tag of each configured parent tag.",
                         float(child.get("scene_count") or 0), parent=parent, tag=str(child.get("name")))

    def _collect_jobs(self, ms: MetricSet) -> None:
        jobs = self._jobs()
        counts = {s: 0 for s in JOB_STATUSES}
        oldest_running = 0.0
        now = time.time()
        ms.declare("stash_job_progress", "gauge", "Progress (0-1) of running jobs, by job type.")
        for j in jobs:
            status = str(j.get("status") or "")
            if status in counts:
                counts[status] += 1
            if status == "RUNNING":
                start = parse_time(j.get("startTime"))
                if start is not None:
                    oldest_running = max(oldest_running, now - start)
                if j.get("progress") is not None:
                    ms.gauge("stash_job_progress", "Progress (0-1) of running jobs, by job type.",
                             float(j["progress"]), type=self.types.name(str(j.get("description") or "")))
        for status in JOB_STATUSES:
            ms.gauge("stash_jobs", "Jobs in Stash's queue, by status.", counts[status], status=status.lower())
        ms.gauge("stash_job_running_seconds", "How long the oldest running job has been running.", oldest_running)


# --------------------------------------------------------------------------- HTTP server

LANDING = """<!doctype html><html><head><meta charset="utf-8"><title>Stash exporter</title></head>
<body><h1>Stash exporter</h1><p><a href="/metrics">Metrics</a></p></body></html>"""


def make_handler(exporter: Exporter) -> type:
    class Handler(BaseHTTPRequestHandler):
        server_version = f"stash-exporter/{VERSION}"

        def log_message(self, format: str, *args: Any) -> None:
            log("debug", f"{self.address_string()} {format % args}")

        def _send(self, code: int, body: str, ctype: str) -> None:
            data = body.encode()
            self.send_response(code)
            self.send_header("Content-Type", ctype)
            self.send_header("Content-Length", str(len(data)))
            self.end_headers()
            self.wfile.write(data)

        def do_GET(self) -> None:
            path = self.path.split("?", 1)[0]
            if path == "/metrics":
                try:
                    self._send(200, exporter.scrape(), CONTENT_TYPE)
                except Exception as e:  # never return a half-written response
                    log("error", f"scrape failed: {e!r}")
                    self._send(500, f"scrape failed: {e}\n", "text/plain; charset=utf-8")
            elif path == "/healthz":
                self._send(200, "ok\n", "text/plain; charset=utf-8")
            elif path == "/":
                self._send(200, LANDING, "text/html; charset=utf-8")
            else:
                self._send(404, "not found\n", "text/plain; charset=utf-8")

    return Handler


# --------------------------------------------------------------------------- config and main

class Config(NamedTuple):
    stash_url: str
    api_key: Optional[str]
    host: str
    port: int
    tag_parents: List[str]
    cache_seconds: float
    timeout: float
    job_poll_seconds: float


def parse_listen(addr: str) -> Tuple[str, int]:
    """':9877' -> ('', 9877); '0.0.0.0:9877'; '[::]:9877' -> ('::', 9877)."""
    host, sep, port = addr.rpartition(":")
    if not sep or not port.isdigit():
        raise ValueError(f"LISTEN_ADDRESS must look like ':9877' or 'host:9877', got {addr!r}")
    return host.strip("[]"), int(port)


def load_config(env: Dict[str, str]) -> Config:
    def num(key: str, default: float) -> float:
        raw = env.get(key, "").strip()
        if not raw:
            return default
        try:
            v = float(raw)
        except ValueError:
            raise ValueError(f"{key} must be a number, got {raw!r}") from None
        if v < 0:
            raise ValueError(f"{key} must not be negative")
        return v

    api_key = env.get("STASH_API_KEY", "").strip() or None
    key_file = env.get("STASH_API_KEY_FILE", "").strip()
    if key_file:
        with open(key_file, encoding="utf-8") as f:
            api_key = f.read().strip() or None
    host, port = parse_listen(env.get("LISTEN_ADDRESS", ":9877").strip() or ":9877")
    parents = [p.strip() for p in env.get("TAG_PARENTS", "Corrupt").split(",") if p.strip()]
    return Config(
        stash_url=(env.get("STASH_URL", "").strip() or "http://stash:9999"),
        api_key=api_key, host=host, port=port, tag_parents=parents,
        cache_seconds=num("CACHE_SECONDS", 30), timeout=num("TIMEOUT_SECONDS", 10) or 10,
        job_poll_seconds=num("JOB_POLL_SECONDS", 5),
    )


def build(cfg: Config) -> Tuple[Exporter, Optional[JobTracker]]:
    latency = Histogram("stash_request_duration_seconds",
                        "Latency of requests from the exporter to Stash, by request.", LATENCY_BUCKETS, ["request"])
    errors = Counter("stash_request_errors_total", "Failed requests from the exporter to Stash, by request.",
                     ["request"])
    for request in ("stats", "version", "jobs", "tags", "healthz"):
        errors.inc({"request": request}, 0)  # export 0s so rate() works from the first error
    client = StashClient(cfg.stash_url, cfg.api_key, cfg.timeout, latency, errors)
    tracker = None
    if cfg.job_poll_seconds > 0:
        tracker = JobTracker(
            client,
            Histogram("stash_job_duration_seconds", "How long finished Stash jobs ran, by job type.",
                      JOB_DURATION_BUCKETS, ["type"]),
            Counter("stash_jobs_finished_total", "Stash jobs that left the queue, by job type and final status.",
                    ["type", "status"]),
        )
    return Exporter(client, cfg.tag_parents, tracker, cfg.job_poll_seconds, cfg.cache_seconds), tracker


def healthcheck(cfg: Config) -> int:
    """For Docker's HEALTHCHECK: is our own HTTP server answering?"""
    try:
        with urllib.request.urlopen(f"http://127.0.0.1:{cfg.port}/healthz", timeout=5) as resp:
            return 0 if resp.status == 200 else 1
    except Exception:
        return 1


def main(argv: List[str]) -> int:
    try:
        cfg = load_config(dict(os.environ))
    except (ValueError, OSError) as e:
        log("error", f"bad configuration: {e}")
        return 2
    if "--healthcheck" in argv:
        return healthcheck(cfg)

    exporter, tracker = build(cfg)
    stop = threading.Event()
    if tracker:
        threading.Thread(target=tracker.run_forever, args=(cfg.job_poll_seconds, stop), daemon=True).start()
    server = ThreadingHTTPServer((cfg.host, cfg.port), make_handler(exporter))
    server.daemon_threads = True

    def shutdown(signum: int, frame: Any) -> None:
        log("info", "shutting down")
        stop.set()
        threading.Thread(target=server.shutdown, daemon=True).start()

    signal.signal(signal.SIGTERM, shutdown)
    signal.signal(signal.SIGINT, shutdown)
    log("info", f"stash-exporter {VERSION} listening on {cfg.host or '*'}:{cfg.port}, Stash at {cfg.stash_url}"
        f" ({'API key set' if cfg.api_key else 'no API key'}), tag parents: {', '.join(cfg.tag_parents) or 'none'}"
        f", job tracking: {'every ' + str(cfg.job_poll_seconds) + 's' if tracker else 'off'}")
    server.serve_forever()
    server.server_close()
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
