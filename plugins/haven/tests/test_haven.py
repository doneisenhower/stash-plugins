from __future__ import annotations

import io
import json
import os
import sys
import threading
import unittest
from contextlib import redirect_stderr
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from typing import Any, Dict, List, Optional, Tuple

sys.path.insert(0, os.path.join(os.path.dirname(__file__), ".."))

import haven as hv  # noqa: E402


class FakeStashState:
    def __init__(self, n_scenes: int) -> None:
        self.tags: Dict[str, str] = {}
        self.scene_tags: Dict[str, List[str]] = {str(i): [] for i in range(1, n_scenes + 1)}
        self.settings: Dict[str, Any] = {}
        self.next_id = 1000

    def tag(self, name: str) -> str:
        for tid, n in self.tags.items():
            if n == name:
                return tid
        self.next_id += 1
        self.tags[str(self.next_id)] = name
        return str(self.next_id)

    def names(self, sid: str) -> List[str]:
        return sorted(self.tags[t] for t in self.scene_tags[sid])


class FakeService:
    def __init__(self, token: str) -> None:
        self.token = token
        self.submitted: List[Tuple[List[str], int]] = []
        self.queued: set[str] = set()


def serve(handler_factory: Any) -> Tuple[ThreadingHTTPServer, str]:
    srv = ThreadingHTTPServer(("127.0.0.1", 0), handler_factory)
    threading.Thread(target=srv.serve_forever, daemon=True).start()
    return srv, f"http://127.0.0.1:{srv.server_address[1]}"


def stash_handler(st: FakeStashState) -> Any:
    class H(BaseHTTPRequestHandler):
        def log_message(self, *a: Any) -> None:
            pass

        def do_POST(self) -> None:
            req = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
            q, v = req["query"], req.get("variables") or {}
            data: Any
            if "configuration" in q:
                data = {"configuration": {"plugins": {"haven": st.settings}}}
            elif "findTags" in q:
                name = v["tf"]["name"]["value"]
                tid = next((t for t, n in st.tags.items() if n == name), None)
                data = {"findTags": {"tags": [{"id": tid}] if tid else []}}
            elif "tagCreate" in q:
                data = {"tagCreate": {"id": st.tag(v["i"]["name"])}}
            elif "findScenes" in q:
                f, sf = v["f"], v.get("sf") or {}
                ids = sorted(st.scene_tags, key=int)
                if sf.get("tags"):
                    want = set(sf["tags"]["value"])
                    keep = (lambda s: want & set(st.scene_tags[s])) if sf["tags"]["modifier"] == "INCLUDES" \
                        else (lambda s: not want & set(st.scene_tags[s]))
                    ids = [i for i in ids if keep(i)]
                page, per = int(f["page"]), int(f["per_page"])
                chunk = ids[(page - 1) * per: page * per]
                data = {"findScenes": {"count": len(ids), "scenes": [
                    {"id": i, "tags": [{"id": t} for t in st.scene_tags[i]]} for i in chunk]}}
            elif "bulkSceneUpdate" in q:
                i = v["i"]
                for sid in i["ids"]:
                    cur = st.scene_tags[sid]
                    for t in i["tag_ids"]["ids"]:
                        if i["tag_ids"]["mode"] == "ADD" and t not in cur:
                            cur.append(t)
                        elif i["tag_ids"]["mode"] == "REMOVE" and t in cur:
                            cur.remove(t)
                data = {"bulkSceneUpdate": []}
            else:
                data = None
            body = json.dumps({"data": data}).encode()
            self.send_response(200)
            self.send_header("Content-Type", "application/json")
            self.end_headers()
            self.wfile.write(body)
    return H


def service_handler(svc: FakeService) -> Any:
    class H(BaseHTTPRequestHandler):
        def log_message(self, *a: Any) -> None:
            pass

        def reply(self, code: int, obj: Dict[str, Any]) -> None:
            body = json.dumps(obj).encode()
            self.send_response(code)
            self.send_header("Content-Type", "application/json")
            self.end_headers()
            self.wfile.write(body)

        def authorized(self) -> bool:
            if self.headers.get("Authorization") != f"Bearer {svc.token}":
                self.reply(401, {"error": "unauthorized"})
                return False
            return True

        def do_POST(self) -> None:
            if not self.authorized():
                return
            body = json.loads(self.rfile.read(int(self.headers.get("Content-Length") or 0)) or b"{}")
            if self.path == "/api/jobs":
                ids = [str(i) for i in body["scene_ids"]]
                svc.submitted.append((ids, int(body.get("priority") or 0)))
                new = [i for i in ids if i not in svc.queued]
                svc.queued.update(ids)
                self.reply(200, {"accepted": new, "already_queued": [i for i in ids if i not in new]})
            elif self.path == "/api/jobs/outdated":
                self.reply(200, {"outdated": 3, "queued": 2, "versions": {"model": "vlm", "prompt_version": "v1-x",
                                                                          "fusion_version": "f1"}})

        def do_GET(self) -> None:
            if self.authorized():
                self.reply(200, {"version": "0.1.0", "jobs": {"queued": 4, "done": 9}, "active_scenes": 2,
                                 "decoder": "nvdec", "model_requests_in_flight": 16,
                                 "answers": {"ok": 100, "parse_error": 3}, "versions": {"model": "vlm"}})
    return H


class ShimTests(unittest.TestCase):
    def setUp(self) -> None:
        self.st = FakeStashState(7)
        self.svc = FakeService("tok")
        self.stash_srv, stash_url = serve(stash_handler(self.st))
        self.svc_srv, self.svc_url = serve(service_handler(self.svc))
        port = int(stash_url.rsplit(":", 1)[1])
        self.stash = hv.Stash({"Scheme": "http", "Host": "127.0.0.1", "Port": port})
        self.settings = {"serviceUrl": self.svc_url, "apiToken": "tok"}
        self.old_batch = hv.BATCH
        hv.BATCH = 2  # exercise paging with tiny batches

    def tearDown(self) -> None:
        hv.BATCH = self.old_batch
        for srv in (self.stash_srv, self.svc_srv):
            srv.shutdown()
            srv.server_close()

    def run_mode(self, mode: str, hook: Optional[Dict[str, Any]] = None,
                 settings: Optional[Dict[str, Any]] = None) -> str:
        err = io.StringIO()
        with redirect_stderr(err):
            hv.run(mode, self.stash, settings if settings is not None else self.settings, hook)
        return err.getvalue()

    def test_queue_sends_tagged_scenes_and_swaps_tags(self) -> None:
        q = self.st.tag(hv.TAG_QUEUE)
        for sid in ("2", "3", "5", "7"):
            self.st.scene_tags[sid].append(q)
        out = self.run_mode("queue")
        sent = sorted(i for ids, _ in self.svc.submitted for i in ids)
        self.assertEqual(sent, ["2", "3", "5", "7"])  # all of them, across batches of 2
        self.assertTrue(all(p == 10 for _, p in self.svc.submitted))
        for sid in ("2", "3", "5", "7"):
            self.assertEqual(self.st.names(sid), [hv.TAG_QUEUED])
        self.assertEqual(self.st.names("1"), [])
        self.assertIn("sent 4 scene(s) to Haven: 4 queued, 0 already in the queue", out)

    def test_queue_without_tag(self) -> None:
        self.assertIn("no scenes are tagged Haven_Queue", self.run_mode("queue"))
        self.assertEqual(self.svc.submitted, [])

    def test_backfill_skips_done_and_queued(self) -> None:
        done, queued = self.st.tag(hv.TAG_DONE), self.st.tag(hv.TAG_QUEUED)
        self.st.scene_tags["1"].append(done)
        self.st.scene_tags["4"].append(queued)
        self.run_mode("backfill")
        sent = sorted((i for ids, _ in self.svc.submitted for i in ids), key=int)
        self.assertEqual(sent, ["2", "3", "5", "6", "7"])
        self.assertEqual(len(sent), len(set(sent)))  # nothing sent twice despite the shifting pages
        self.assertEqual(self.st.names("1"), [hv.TAG_DONE])
        # a second backfill finds nothing new to send
        self.svc.submitted.clear()
        self.run_mode("backfill")
        self.assertEqual(self.svc.submitted, [])

    def test_hook(self) -> None:
        self.run_mode("hook", hook={"id": "6"})  # setting off: nothing happens
        self.assertEqual(self.svc.submitted, [])
        self.run_mode("hook", hook={"id": "6"}, settings={**self.settings, "queueNewScenes": True})
        self.assertEqual(self.svc.submitted, [(["6"], 0)])
        self.assertEqual(self.st.names("6"), [hv.TAG_QUEUED])

    def test_status_and_outdated(self) -> None:
        out = self.run_mode("status")
        self.assertIn("queued 4, done 9", out)
        self.assertIn("decoder nvdec", out)
        out = self.run_mode("outdated")
        self.assertIn("3 scene(s) were tagged with an older version; queued 2", out)

    def test_errors_are_clear(self) -> None:
        with self.assertRaisesRegex(hv.ShimError, "set the Haven service URL"):
            self.run_mode("status", settings={})
        with self.assertRaisesRegex(hv.ShimError, "HTTP 401 \\(check the API token"):
            self.run_mode("status", settings={**self.settings, "apiToken": "wrong"})
        with self.assertRaisesRegex(hv.ShimError, "cannot reach the Haven service"):
            self.run_mode("status", settings={**self.settings, "serviceUrl": "http://127.0.0.1:9"})


if __name__ == "__main__":
    unittest.main()
