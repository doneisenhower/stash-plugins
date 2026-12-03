#!/usr/bin/env python3
"""haven: Stash-side shim for the Haven VLM tagging service.

No ML here. It sends scenes to the service, marks them Haven_Queued, and shows
the service's status. The service does everything else and writes the markers
and tags back itself. Standard library only.
"""

from __future__ import annotations

import json
import sys
import urllib.error
import urllib.request
from typing import Any, Dict, Iterator, List, Optional, Tuple

PLUGIN_IDS: Tuple[str, ...] = ("haven",)
TAG_QUEUE = "Haven_Queue"  # you put this on scenes you want processed
TAG_QUEUED = "Haven_Queued"  # set here once the service accepted the scene
TAG_DONE = "Haven_Done"  # set by the service
BATCH = 500


def _log(level: str, msg: str) -> None:
    sys.stderr.write(f"\x01{level}\x02{msg}\n")
    sys.stderr.flush()


def log_info(msg: str) -> None:
    _log("i", msg)


def log_warn(msg: str) -> None:
    _log("w", msg)


def log_error(msg: str) -> None:
    _log("e", msg)


def log_progress(f: float) -> None:
    _log("p", f"{max(0.0, min(1.0, f)):.3f}")


class ShimError(Exception):
    pass


class Stash:
    def __init__(self, conn: Dict[str, Any]) -> None:
        host = conn.get("Host") or "localhost"
        if host in ("0.0.0.0", "::", ""):
            host = "localhost"
        self.url = f"{conn.get('Scheme') or 'http'}://{host}:{conn.get('Port') or 9999}/graphql"
        self.headers = {"Content-Type": "application/json"}
        cookie = conn.get("SessionCookie") or {}
        if cookie.get("Name") and cookie.get("Value"):
            self.headers["Cookie"] = f"{cookie['Name']}={cookie['Value']}"
        if conn.get("ApiKey"):
            self.headers["ApiKey"] = str(conn["ApiKey"])

    def gql(self, query: str, variables: Optional[Dict[str, Any]] = None) -> Dict[str, Any]:
        body = json.dumps({"query": query, "variables": variables or {}}).encode()
        req = urllib.request.Request(self.url, data=body, headers=self.headers)
        with urllib.request.urlopen(req, timeout=60) as resp:
            out: Dict[str, Any] = json.loads(resp.read())
        if out.get("errors"):
            raise ShimError(f"Stash GraphQL error: {out['errors'][0].get('message')}")
        data: Dict[str, Any] = out["data"]
        return data

    def settings(self) -> Dict[str, Any]:
        plugins: Dict[str, Any] = self.gql("query { configuration { plugins } }")["configuration"].get("plugins") or {}
        for pid in PLUGIN_IDS:
            if pid in plugins:
                found: Dict[str, Any] = plugins[pid] or {}
                return found
        return {}

    def tag_id(self, name: str, create: bool = False) -> Optional[str]:
        q = "query($tf: TagFilterType) { findTags(tag_filter: $tf, filter: {per_page: 1}) { tags { id } } }"
        tags = self.gql(q, {"tf": {"name": {"value": name, "modifier": "EQUALS"}}})["findTags"]["tags"]
        if tags:
            return str(tags[0]["id"])
        if not create:
            return None
        return str(self.gql("mutation($i: TagCreateInput!) { tagCreate(input: $i) { id } }",
                            {"i": {"name": name}})["tagCreate"]["id"])

    def scene_ids(self, include: Optional[str] = None, exclude: Tuple[str, ...] = ()) -> Iterator[Tuple[List[str], int]]:
        """Yield (batch of scene ids, total) for scenes with tag `include`, or without any `exclude` tag.

        The caller re-tags each batch (removing Haven_Queue or adding Haven_Queued) before asking for
        the next, which takes those scenes out of the filter, so this always reads the first page.
        It stops when a page brings nothing new, so a batch that failed to re-tag can't loop forever.
        """
        q = ("query($f: FindFilterType, $sf: SceneFilterType) { findScenes(filter: $f, scene_filter: $sf) "
             "{ count scenes { id tags { id } } } }")
        sf: Dict[str, Any] = {}
        if include:
            sf["tags"] = {"value": [include], "modifier": "INCLUDES"}
        elif exclude:
            sf["tags"] = {"value": list(exclude), "modifier": "EXCLUDES"}
        total: Optional[int] = None
        seen: set[str] = set()
        while True:
            res = self.gql(q, {"f": {"page": 1, "per_page": BATCH, "sort": "id", "direction": "ASC"}, "sf": sf})
            res = res["findScenes"]
            if total is None:
                total = int(res["count"])
            ids = [str(sc["id"]) for sc in res["scenes"]
                   if str(sc["id"]) not in seen and not ({str(t["id"]) for t in sc.get("tags") or []} & set(exclude))]
            if not ids:
                return
            seen.update(ids)
            yield ids, total

    def retag(self, ids: List[str], add: List[str], remove: List[str]) -> None:
        q = "mutation($i: BulkSceneUpdateInput!) { bulkSceneUpdate(input: $i) { id } }"
        if add:
            self.gql(q, {"i": {"ids": ids, "tag_ids": {"ids": add, "mode": "ADD"}}})
        if remove:
            self.gql(q, {"i": {"ids": ids, "tag_ids": {"ids": remove, "mode": "REMOVE"}}})


class Service:
    def __init__(self, url: Optional[str], token: Optional[str]) -> None:
        if not url:
            raise ShimError("set the Haven service URL in the plugin settings (e.g. http://haven:8080)")
        self.base = url.rstrip("/")
        self.headers = {"Content-Type": "application/json", "Accept": "application/json"}
        if token:
            self.headers["Authorization"] = f"Bearer {token}"

    def call(self, method: str, path: str, body: Optional[Dict[str, Any]] = None) -> Dict[str, Any]:
        data = json.dumps(body).encode() if body is not None else None
        req = urllib.request.Request(self.base + path, data=data, headers=self.headers, method=method)
        try:
            with urllib.request.urlopen(req, timeout=60) as resp:
                out: Dict[str, Any] = json.loads(resp.read() or b"{}")
                return out
        except urllib.error.HTTPError as e:
            hint = " (check the API token setting)" if e.code == 401 else ""
            raise ShimError(f"Haven service {method} {path}: HTTP {e.code}{hint}") from e
        except (urllib.error.URLError, OSError) as e:
            raise ShimError(f"cannot reach the Haven service at {self.base}: {getattr(e, 'reason', e)}") from e

    def submit(self, scene_ids: List[str], kind: str = "tag", priority: int = 0) -> Dict[str, Any]:
        return self.call("POST", "/api/jobs", {"scene_ids": scene_ids, "kind": kind, "priority": priority})


def send(stash: Stash, service: Service, include: Optional[str], exclude: Tuple[str, ...], priority: int,
         remove_tag: Optional[str] = None) -> Tuple[int, int]:
    queued_tag = stash.tag_id(TAG_QUEUED, create=True)
    assert queued_tag is not None
    accepted = already = 0
    for ids, total in stash.scene_ids(include, exclude):
        res = service.submit(ids, priority=priority)
        accepted += len(res.get("accepted") or [])
        already += len(res.get("already_queued") or [])
        stash.retag(ids, [queued_tag], [remove_tag] if remove_tag else [])
        log_progress((accepted + already) / max(total, 1))
    return accepted, already


def run(mode: str, stash: Stash, settings: Dict[str, Any], hook: Optional[Dict[str, Any]]) -> None:
    if mode == "hook":
        if not settings.get("queueNewScenes") or not hook or not hook.get("id"):
            return
    service = Service(settings.get("serviceUrl"), settings.get("apiToken"))

    if mode == "hook":
        assert hook is not None
        sid = str(hook["id"])
        res = service.submit([sid])
        queued_tag = stash.tag_id(TAG_QUEUED, create=True)
        if queued_tag:
            stash.retag([sid], [queued_tag], [])
        log_info(f"scene {sid} sent to Haven" + ("" if res.get("accepted") else " (already queued)"))
    elif mode == "queue":
        queue_tag = stash.tag_id(TAG_QUEUE)
        if not queue_tag:
            log_info(f"no scenes are tagged {TAG_QUEUE}; tag the scenes you want processed, then run this again")
            return
        accepted, already = send(stash, service, queue_tag, (), priority=10, remove_tag=queue_tag)
        log_info(f"sent {accepted + already} scene(s) to Haven: {accepted} queued, {already} already in the queue")
    elif mode == "backfill":
        exclude = tuple(t for t in (stash.tag_id(TAG_DONE), stash.tag_id(TAG_QUEUED)) if t)
        accepted, already = send(stash, service, None, exclude, priority=0)
        log_info(f"backfill: sent {accepted + already} scene(s) to Haven ({accepted} new). Progress shows as "
                 f"{TAG_QUEUED} -> {TAG_DONE} on each scene, and in 'Show service status'")
    elif mode == "outdated":
        res = service.call("POST", "/api/jobs/outdated", {})
        v = res.get("versions") or {}
        log_info(f"{res.get('outdated', 0)} scene(s) were tagged with an older version; queued {res.get('queued', 0)}. "
                 f"Current: model {v.get('model')}, prompt {v.get('prompt_version')}, fusion {v.get('fusion_version')}")
    elif mode == "status":
        st = service.call("GET", "/api/status")
        jobs = st.get("jobs") or {}
        order = ["queued", "decoding", "inferring", "fusing", "writing", "done", "failed"]
        counts = ", ".join(f"{k} {jobs[k]}" for k in order if jobs.get(k))
        v = st.get("versions") or {}
        log_info(f"Haven {st.get('version')}: {counts or 'no jobs yet'}; {st.get('active_scenes', 0)} scene(s) in "
                 f"progress, decoder {st.get('decoder')}, {st.get('model_requests_in_flight', 0):.0f} model "
                 f"request(s) in flight")
        ans = st.get("answers") or {}
        log_info(f"answers since start: {ans.get('ok', 0):.0f} parsed, {ans.get('parse_error', 0):.0f} unparsable; "
                 f"model {v.get('model')}, prompt {v.get('prompt_version')}, fusion {v.get('fusion_version')}")
    else:
        raise ShimError(f"unknown mode {mode!r}")


def main() -> int:
    raw = sys.stdin.read()
    plugin_input: Dict[str, Any] = json.loads(raw) if raw.strip() else {}
    args: Dict[str, Any] = plugin_input.get("args") or {}
    hook = args.get("hookContext")
    mode = str(args.get("mode") or ("hook" if hook else "status"))
    stash = Stash(plugin_input.get("server_connection") or {})
    try:
        run(mode, stash, stash.settings(), hook)
    except ShimError as e:
        log_error(str(e))
        return 1
    print(json.dumps({"output": "ok"}))
    return 0


if __name__ == "__main__":
    sys.exit(main())
