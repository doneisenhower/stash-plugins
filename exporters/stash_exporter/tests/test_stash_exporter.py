from __future__ import annotations

import os
import re
import sys
import tempfile
import threading
import time
import unittest
import urllib.error
import urllib.request
from typing import Any, Callable, Dict, List, Optional, Tuple

sys.path.insert(0, os.path.join(os.path.dirname(__file__), ".."))

import stash_exporter as se  # noqa: E402

# One sample line of the text exposition format: name{labels} value
SAMPLE_RE = re.compile(
    r'^[a-zA-Z_:][a-zA-Z0-9_:]*'
    r'(\{([a-zA-Z_][a-zA-Z0-9_]*="([^"\\\n]|\\["\\n])*")(,[a-zA-Z_][a-zA-Z0-9_]*="([^"\\\n]|\\["\\n])*")*\})?'
    r' (-?[0-9.eE+-]+|NaN|[+-]Inf)$'
)


def assert_valid_exposition(tc: unittest.TestCase, text: str) -> None:
    tc.assertTrue(text.endswith("\n"))
    for line in text.rstrip("\n").split("\n"):
        tc.assertTrue(line, "blank line in output")
        if line.startswith("# HELP ") or line.startswith("# TYPE "):
            continue
        tc.assertRegex(line, SAMPLE_RE)


Handler = Callable[[str, Optional[Dict[str, Any]]], Dict[str, Any]]


class FakeStash(se.StashClient):
    """Routes GraphQL calls to canned handlers, through the real timing and error counting."""

    def __init__(self) -> None:
        latency = se.Histogram("stash_request_duration_seconds", "h", se.LATENCY_BUCKETS, ["request"])
        errors = se.Counter("stash_request_errors_total", "h", ["request"])
        super().__init__("http://stash.invalid:9999", None, 1, latency, errors)
        self.handlers: Dict[str, Handler] = {}
        self.calls: List[Tuple[str, Optional[Dict[str, Any]]]] = []
        self.healthy = True

    def gql(self, request: str, query: str, variables: Optional[Dict[str, Any]] = None) -> Dict[str, Any]:
        def call() -> Dict[str, Any]:
            self.calls.append((request, variables))
            for name, h in self.handlers.items():
                if name in query:
                    return h(request, variables)
            raise se.StashError(f"no handler for {request}")
        result: Dict[str, Any] = self._timed(request, call)
        return result

    def healthz(self) -> bool:
        return self._timed("healthz", lambda: self.healthy)  # type: ignore[no-any-return]

    def count(self, request: str) -> int:
        return sum(1 for r, _ in self.calls if r == request)


STATS = {
    "scene_count": 1200, "scenes_size": 3.5e12, "scenes_duration": 864000.5, "image_count": 50,
    "images_size": 1e9, "gallery_count": 3, "performer_count": 40, "studio_count": 12, "group_count": 2,
    "tag_count": 77, "total_o_count": 5, "total_play_duration": 3600.0, "total_play_count": 9,
    "scenes_played": 4,
}


def full_stash() -> FakeStash:
    s = FakeStash()
    s.handlers["stats {"] = lambda r, v: {"stats": STATS}
    s.handlers["version {"] = lambda r, v: {"version": {"version": "v0.32.0", "hash": "abc123"}}

    def tags(r: str, v: Optional[Dict[str, Any]]) -> Dict[str, Any]:
        name = (v or {})["tf"]["name"]["value"]
        if name == "Corrupt":
            return {"findTags": {"tags": [{"name": "Corrupt", "scene_count": 7, "children": [
                {"name": "Corrupt: truncated", "scene_count": 5},
                {"name": "Corrupt: unreadable", "scene_count": 2},
            ]}]}}
        return {"findTags": {"tags": []}}
    s.handlers["findTags"] = tags
    started = time.strftime("%Y-%m-%dT%H:%M:%S", time.gmtime(time.time() - 90)) + ".123456789Z"
    s.handlers["jobQueue"] = lambda r, v: {"jobQueue": [
        {"id": "4", "status": "RUNNING", "description": "Scanning...", "progress": 0.25, "startTime": started},
        {"id": "5", "status": "READY", "description": "Generating...", "progress": None, "startTime": None},
    ]}
    return s


def by_name(metrics: List[se.Metric]) -> Dict[str, se.Metric]:
    return {m.name: m for m in metrics}


def value(m: se.Metric, **labels: str) -> float:
    want = tuple(labels.items())
    for s in m.samples:
        if s.suffix == "" and all(item in s.labels for item in want):
            return s.value
    raise AssertionError(f"no sample {labels} in {m.name}: {m.samples}")


class RenderTests(unittest.TestCase):
    def test_gauge_escaping_and_order(self) -> None:
        ms = se.MetricSet()
        ms.gauge("zeta", "last", 1)
        ms.gauge("alpha", 'help with \\ and\nnewline', 2.5, tag='a "quoted"\\name\nx')
        text = se.render(ms.all())
        self.assertEqual(text, (
            "# HELP alpha help with \\\\ and\\nnewline\n"
            "# TYPE alpha gauge\n"
            'alpha{tag="a \\"quoted\\"\\\\name\\nx"} 2.5\n'
            "# HELP zeta last\n"
            "# TYPE zeta gauge\n"
            "zeta 1\n"
        ))
        assert_valid_exposition(self, text)

    def test_values(self) -> None:
        self.assertEqual(se.fmt_value(3.0), "3")
        self.assertEqual(se.fmt_value(0.1), "0.1")
        self.assertEqual(se.fmt_value(3.5e12), "3500000000000")
        self.assertEqual(se.fmt_value(1e20), "1e+20")
        self.assertEqual(se.fmt_value(float("inf")), "+Inf")
        self.assertEqual(se.fmt_value(float("nan")), "NaN")

    def test_declared_metric_without_samples(self) -> None:
        ms = se.MetricSet()
        ms.declare("empty_one", "gauge", "nothing yet")
        self.assertEqual(se.render(ms.all()), "# HELP empty_one nothing yet\n# TYPE empty_one gauge\n")

    def test_histogram(self) -> None:
        h = se.Histogram("lat_seconds", "latency", (0.1, 1.0), ["request"])
        h.observe({"request": "stats"}, 0.05)
        h.observe({"request": "stats"}, 0.5)
        h.observe({"request": "stats"}, 3.0)
        text = se.render([h.metric()])
        self.assertEqual(text, (
            "# HELP lat_seconds latency\n"
            "# TYPE lat_seconds histogram\n"
            'lat_seconds_bucket{request="stats",le="0.1"} 1\n'
            'lat_seconds_bucket{request="stats",le="1"} 2\n'
            'lat_seconds_bucket{request="stats",le="+Inf"} 3\n'
            'lat_seconds_sum{request="stats"} 3.55\n'
            'lat_seconds_count{request="stats"} 3\n'
        ))
        assert_valid_exposition(self, text)

    def test_counter(self) -> None:
        c = se.Counter("errs_total", "errors", ["request"])
        c.inc({"request": "b"})
        c.inc({"request": "a"}, 2)
        self.assertEqual(se.render([c.metric()]).splitlines()[2:], ['errs_total{request="a"} 2', 'errs_total{request="b"} 1'])


class TimeAndTypeTests(unittest.TestCase):
    def test_parse_time(self) -> None:
        self.assertEqual(se.parse_time("1970-01-01T00:01:40Z"), 100.0)
        self.assertAlmostEqual(se.parse_time("1970-01-01T00:01:40.123456789Z") or 0, 100.123456, places=5)
        self.assertEqual(se.parse_time("1970-01-01T01:01:40+01:00"), 100.0)
        self.assertEqual(se.parse_time("1970-01-01T00:01:40"), 100.0)
        self.assertIsNone(se.parse_time(None))
        self.assertIsNone(se.parse_time("yesterday"))

    def test_job_type_normalize(self) -> None:
        self.assertEqual(se.JobTypes.normalize("Scanning..."), "Scanning")
        self.assertEqual(se.JobTypes.normalize("Running plugin task: Check new and changed files"),
                         "plugin: Check new and changed files")
        self.assertEqual(se.JobTypes.normalize(""), "unknown")

    def test_job_type_cap(self) -> None:
        jt = se.JobTypes(limit=2)
        self.assertEqual(jt.name("A..."), "A")
        self.assertEqual(jt.name("B"), "B")
        self.assertEqual(jt.name("C"), "other")
        self.assertEqual(jt.name("A"), "A")


def ts(t: float) -> str:
    return time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime(t))


class TrackerTests(unittest.TestCase):
    def setUp(self) -> None:
        self.stash = FakeStash()
        self.queue: List[Dict[str, Any]] = []
        self.done: Dict[str, Dict[str, Any]] = {}  # id -> final job (Stash's graveyard)
        self.stash.handlers["jobQueue"] = lambda r, v: {"jobQueue": list(self.queue)}
        self.stash.handlers["findJob"] = lambda r, v: {"findJob": self.done.get((v or {})["input"]["id"])}
        self.durations = se.Histogram("d", "d", se.JOB_DURATION_BUCKETS, ["type"])
        self.finished = se.Counter("f", "f", ["type", "status"])
        self.tracker = se.JobTracker(self.stash, self.durations, self.finished)

    def job(self, jid: int, status: str, desc: str = "Scanning...", start: float = 1000.0) -> Dict[str, Any]:
        return {"id": str(jid), "status": status, "description": desc, "progress": 0.5, "startTime": ts(start)}

    def finish(self, jid: int, status: str, desc: str = "Scanning...", start: float = 1000.0,
               end: Optional[float] = 1120.0) -> None:
        j = self.job(jid, status, desc, start)
        j["endTime"] = ts(end) if end is not None else None
        self.done[str(jid)] = j

    def test_job_seen_running_then_finished(self) -> None:
        self.queue = [self.job(1, "RUNNING")]
        self.tracker.poll()
        self.queue = []
        self.finish(1, "FINISHED")
        self.tracker.poll()
        self.assertEqual(self.finished.get({"type": "Scanning", "status": "finished"}), 1)
        self.assertEqual(self.durations.count({"type": "Scanning"}), 1)
        self.assertIn('d_sum{type="Scanning"} 120', se.render([self.durations.metric()]))

    def test_failed_cancelled_and_lost(self) -> None:
        self.queue = [self.job(1, "RUNNING", "Identifying..."), self.job(2, "READY", "Auto tagging..."),
                      self.job(3, "READY", "Cleaning...")]
        self.tracker.poll()
        self.queue = []
        self.finish(1, "FAILED", "Identifying...")
        self.finish(2, "CANCELLED", "Auto tagging...", end=None)  # cancelled before it started
        # job 3 is gone from the graveyard: findJob returns nothing
        self.tracker.poll()
        self.assertEqual(self.finished.get({"type": "Identifying", "status": "failed"}), 1)
        self.assertEqual(self.finished.get({"type": "Auto tagging", "status": "cancelled"}), 1)
        self.assertEqual(self.finished.get({"type": "Cleaning", "status": "unknown"}), 1)
        self.assertEqual(self.durations.count({"type": "Identifying"}), 1)
        self.assertEqual(self.durations.count({"type": "Auto tagging"}), 0)

    def test_jobs_that_start_and_finish_between_polls(self) -> None:
        self.queue = [self.job(3, "RUNNING")]
        self.tracker.poll()
        self.queue = []
        self.finish(3, "FINISHED")
        self.finish(4, "FINISHED", "Running plugin task: Sync all scenes", 2000, 2030)  # never seen queued
        self.tracker.poll()
        self.assertEqual(self.finished.get({"type": "plugin: Sync all scenes", "status": "finished"}), 1)
        self.assertEqual(self.tracker.max_id, 4)
        # Nothing new: one probe for id 5, no double counting.
        calls = len(self.stash.calls)
        self.tracker.poll()
        self.assertEqual(len(self.stash.calls) - calls, 2)  # jobQueue + findJob(5)
        self.assertEqual(self.finished.get({"type": "Scanning", "status": "finished"}), 1)

    def test_gap_below_a_queued_job(self) -> None:
        self.queue = [self.job(1, "RUNNING")]
        self.tracker.poll()
        self.finish(1, "FINISHED")
        self.finish(2, "FINISHED", "Generating...")
        self.finish(3, "FAILED", "Cleaning...")
        self.queue = [self.job(4, "RUNNING", "Exporting...")]
        self.tracker.poll()
        self.assertEqual(self.finished.get({"type": "Generating", "status": "finished"}), 1)
        self.assertEqual(self.finished.get({"type": "Cleaning", "status": "failed"}), 1)
        self.assertEqual(self.tracker.max_id, 4)
        self.assertIn(4, self.tracker.seen)

    def test_probe_finds_running_job_missed_by_snapshot(self) -> None:
        self.queue = [self.job(1, "RUNNING")]
        self.tracker.poll()
        self.queue = []
        self.finish(1, "FINISHED")
        self.done["2"] = self.job(2, "RUNNING", "Generating...")  # race: running, but not in our snapshot
        self.tracker.poll()
        self.assertIn(2, self.tracker.seen)
        self.finish(2, "FINISHED", "Generating...")
        self.tracker.poll()
        self.assertEqual(self.finished.get({"type": "Generating", "status": "finished"}), 1)

    def test_stash_restart_resets_ids(self) -> None:
        self.queue = [self.job(10, "RUNNING")]
        self.tracker.poll()
        self.queue = []
        self.finish(10, "FINISHED")
        self.tracker.poll()
        self.queue = [self.job(1, "RUNNING", "Generating...")]  # Stash restarted, ids from 1
        self.tracker.poll()
        self.assertEqual(self.tracker.max_id, 1)
        self.queue = []
        self.finish(1, "FINISHED", "Generating...")
        self.tracker.poll()
        self.assertEqual(self.finished.get({"type": "Generating", "status": "finished"}), 1)

    def test_snapshot_age(self) -> None:
        self.assertIsNone(self.tracker.latest(max_age=5))
        self.queue = [self.job(1, "RUNNING")]
        self.tracker.poll()
        snap = self.tracker.latest(max_age=5)
        self.assertEqual([j["id"] for j in snap or []], ["1"])


class CollectTests(unittest.TestCase):
    def exporter(self, stash: FakeStash, parents: Tuple[str, ...] = ("Corrupt", "Tracker")) -> se.Exporter:
        return se.Exporter(stash, parents, tracker=None, job_poll_seconds=0, cache_seconds=0)

    def test_full_collection(self) -> None:
        stash = full_stash()
        metrics = by_name(self.exporter(stash).collect())
        self.assertEqual(value(metrics["stash_up"]), 1)
        self.assertEqual(value(metrics["stash_healthz_up"]), 1)
        self.assertEqual(value(metrics["stash_scenes"]), 1200)
        self.assertEqual(value(metrics["stash_scenes_size_bytes"]), 3.5e12)
        self.assertEqual(value(metrics["stash_info"], version="v0.32.0", hash="abc123"), 1)
        self.assertEqual(value(metrics["stash_tag_group_scenes"], parent="Corrupt"), 7)
        self.assertEqual(value(metrics["stash_tag_scenes"], parent="Corrupt", tag="Corrupt: truncated"), 5)
        self.assertEqual(value(metrics["stash_tag_group_scenes"], parent="Tracker"), 0)  # missing parent
        self.assertEqual(value(metrics["stash_jobs"], status="running"), 1)
        self.assertEqual(value(metrics["stash_jobs"], status="ready"), 1)
        self.assertEqual(value(metrics["stash_jobs"], status="failed"), 0)
        self.assertAlmostEqual(value(metrics["stash_job_running_seconds"]), 90, delta=5)
        self.assertEqual(value(metrics["stash_job_progress"], type="Scanning"), 0.25)
        lat = metrics["stash_request_duration_seconds"]
        counts = {dict(s.labels)["request"]: s.value for s in lat.samples if s.suffix == "_count"}
        self.assertEqual(counts, {"stats": 1, "version": 1, "tags": 2, "jobs": 1, "healthz": 1})
        assert_valid_exposition(self, se.render(metrics.values()))

    def test_stash_down(self) -> None:
        stash = FakeStash()  # no handlers: every query fails
        stash.healthy = False
        metrics = by_name(self.exporter(stash).collect())
        self.assertEqual(value(metrics["stash_up"]), 0)
        self.assertEqual(value(metrics["stash_healthz_up"]), 0)
        self.assertNotIn("stash_scenes", metrics)
        self.assertEqual(value(metrics["stash_request_errors_total"], request="stats"), 1)
        assert_valid_exposition(self, se.render(metrics.values()))

    def test_slow_request_lands_in_higher_bucket(self) -> None:
        stash = full_stash()
        def slow_stats(r: str, v: Optional[Dict[str, Any]]) -> Dict[str, Any]:
            time.sleep(0.06)
            return {"stats": STATS}
        stash.handlers["stats {"] = slow_stats
        metrics = by_name(self.exporter(stash).collect())
        buckets = {dict(s.labels)["le"]: s.value for s in metrics["stash_request_duration_seconds"].samples
                   if s.suffix == "_bucket" and dict(s.labels)["request"] == "stats"}
        self.assertEqual(buckets["0.05"], 0)
        self.assertEqual(buckets["0.1"], 1)

    def test_uses_tracker_snapshot_for_jobs(self) -> None:
        stash = full_stash()
        tracker = se.JobTracker(stash, se.Histogram("stash_job_duration_seconds", "d", (1,), ["type"]),
                                se.Counter("stash_jobs_finished_total", "f", ["type", "status"]))
        tracker.poll()
        exp = se.Exporter(stash, ("Corrupt",), tracker, job_poll_seconds=5, cache_seconds=0)
        before = stash.count("jobs")
        metrics = by_name(exp.collect())
        self.assertEqual(stash.count("jobs"), before)  # no extra jobQueue request
        self.assertIn("stash_job_duration_seconds", metrics)
        self.assertIn("stash_jobs_finished_total", metrics)


class HttpTests(unittest.TestCase):
    server: Any
    stash: FakeStash
    base: str

    @classmethod
    def setUpClass(cls) -> None:
        from http.server import ThreadingHTTPServer
        cls.stash = full_stash()
        exp = se.Exporter(cls.stash, ("Corrupt",), tracker=None, job_poll_seconds=0, cache_seconds=60)
        cls.server = ThreadingHTTPServer(("127.0.0.1", 0), se.make_handler(exp))
        threading.Thread(target=cls.server.serve_forever, daemon=True).start()
        cls.base = f"http://127.0.0.1:{cls.server.server_address[1]}"

    @classmethod
    def tearDownClass(cls) -> None:
        cls.server.shutdown()
        cls.server.server_close()

    def get(self, path: str) -> Tuple[int, str, str]:
        try:
            with urllib.request.urlopen(self.base + path, timeout=5) as r:
                return r.status, r.headers.get("Content-Type", ""), r.read().decode()
        except urllib.error.HTTPError as e:
            with e:
                return e.code, e.headers.get("Content-Type", ""), e.read().decode()

    def test_metrics_and_cache(self) -> None:
        code, ctype, body = self.get("/metrics")
        self.assertEqual(code, 200)
        self.assertTrue(ctype.startswith("text/plain; version=0.0.4"))
        self.assertIn("stash_scenes 1200\n", body)
        assert_valid_exposition(self, body)
        stats_calls = self.stash.count("stats")
        self.assertEqual(self.get("/metrics")[2], body)  # served from cache
        self.assertEqual(self.stash.count("stats"), stats_calls)

    def test_other_routes(self) -> None:
        self.assertEqual(self.get("/healthz")[0], 200)
        self.assertEqual(self.get("/")[0], 200)
        self.assertEqual(self.get("/nope")[0], 404)


class ConfigTests(unittest.TestCase):
    def test_defaults(self) -> None:
        cfg = se.load_config({})
        self.assertEqual(cfg, se.Config("http://stash:9999", None, "", 9877, ["Corrupt"], 30, 10, 5))

    def test_values_and_key_file(self) -> None:
        with tempfile.NamedTemporaryFile("w", delete=False) as f:
            f.write("secret-key\n")
        try:
            cfg = se.load_config({
                "STASH_URL": "http://10.0.0.5:9999/", "STASH_API_KEY": "ignored", "STASH_API_KEY_FILE": f.name,
                "LISTEN_ADDRESS": "[::]:9100", "TAG_PARENTS": " Corrupt , Tracker,,", "CACHE_SECONDS": "0",
                "JOB_POLL_SECONDS": "2.5",
            })
        finally:
            os.unlink(f.name)
        self.assertEqual((cfg.api_key, cfg.host, cfg.port, cfg.tag_parents, cfg.cache_seconds, cfg.job_poll_seconds),
                         ("secret-key", "::", 9100, ["Corrupt", "Tracker"], 0, 2.5))

    def test_build_initialises_error_counters(self) -> None:
        exporter, tracker = se.build(se.load_config({"JOB_POLL_SECONDS": "0"}))
        self.assertIsNone(tracker)
        text = se.render([exporter.client.errors.metric()])
        self.assertIn('stash_request_errors_total{request="stats"} 0', text)
        self.assertIn('stash_request_errors_total{request="healthz"} 0', text)

    def test_bad_values(self) -> None:
        for env in ({"LISTEN_ADDRESS": "9877"}, {"CACHE_SECONDS": "soon"}, {"JOB_POLL_SECONDS": "-1"}):
            with self.subTest(env=env), self.assertRaises(ValueError):
                se.load_config(env)


if __name__ == "__main__":
    unittest.main()
