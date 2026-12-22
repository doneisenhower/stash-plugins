#!/usr/bin/env python3
"""Test data for the throwaway compose Stash. Local development only.

recs itself never writes to Stash. This script is separate from it, and only
exists to give the disposable local Stash something to sync: it scans the
clips, creates tags, performers and studios, assigns them, and records plays,
as a person using Stash would. It refuses any Stash that is not on localhost.

Usage:
  dev/stash_fixture.py setup [--url URL] [--seed N]
  dev/stash_fixture.py play SCENE_ID [--o] [--url URL]
"""

from __future__ import annotations

import argparse
import json
import random
import sys
import time
import urllib.parse
import urllib.request
from datetime import datetime, timedelta, timezone
from typing import Any, Dict, List, Optional

TAGS = ["outdoor", "indoor", "beach", "city", "night", "day", "rain", "snow", "forest", "desert",
        "queued"]  # "queued" is a workflow tag, for EXCLUDED_TAGS
PERFORMERS = ["Ada", "Bea", "Cal", "Dov", "Eli", "Fay"]
STUDIOS = ["North Studio", "South Studio", "East Studio"]


class Stash:
    def __init__(self, url: str) -> None:
        host = urllib.parse.urlparse(url).hostname
        if host not in ("localhost", "127.0.0.1", "::1"):
            sys.exit(f"refusing to write to Stash at {host!r}: this script only touches a local Stash")
        self.endpoint = url.rstrip("/") + "/graphql"

    def gql(self, query: str, variables: Optional[Dict[str, Any]] = None) -> Any:
        body = json.dumps({"query": query, "variables": variables or {}}).encode()
        req = urllib.request.Request(self.endpoint, body, {"Content-Type": "application/json"})
        with urllib.request.urlopen(req, timeout=60) as resp:
            out = json.load(resp)
        if out.get("errors"):
            raise RuntimeError("; ".join(e["message"] for e in out["errors"]))
        return out["data"]


def now_iso(dt: datetime) -> str:
    return dt.astimezone(timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ")


def wait_for_job(stash: Stash, job_id: str) -> None:
    for _ in range(600):
        job = stash.gql("query($id: ID!) { findJob(input: {id: $id}) { status error } }",
                        {"id": job_id})["findJob"]
        if job is None or job["status"] == "FINISHED":
            return
        if job["status"] in ("FAILED", "CANCELLED"):
            sys.exit(f"Stash job {job_id} {job['status']}: {job.get('error') or ''}")
        time.sleep(0.5)
    sys.exit(f"Stash job {job_id} did not finish in 5 minutes")


def ensure(stash: Stash, entity: str, names: List[str]) -> List[str]:
    """Finds or creates each name for entity (Tag, Performer, Studio); returns IDs."""
    field = entity.lower() + "s"
    found = stash.gql(f"{{ find{entity}s(filter: {{per_page: -1}}) {{ {field} {{ id name }} }} }}")
    existing = {n["name"]: n["id"] for n in found[f"find{entity}s"][field]}
    ids = []
    for name in names:
        if name not in existing:
            created = stash.gql(
                f"mutation($input: {entity}CreateInput!) {{ {entity.lower()}Create(input: $input) {{ id }} }}",
                {"input": {"name": name}})
            existing[name] = created[f"{entity.lower()}Create"]["id"]
        ids.append(existing[name])
    return ids


def add_activity(stash: Stash, scene_id: str, times: List[datetime], with_o: bool,
                 play_duration: float) -> None:
    ts = [now_iso(t) for t in times]
    stash.gql("mutation($id: ID!, $t: [Timestamp!]) { sceneAddPlay(id: $id, times: $t) { count } }",
              {"id": scene_id, "t": ts})
    stash.gql("mutation($id: ID!, $d: Float) { sceneSaveActivity(id: $id, playDuration: $d) }",
              {"id": scene_id, "d": play_duration})
    if with_o:
        stash.gql("mutation($id: ID!, $t: [Timestamp!]) { sceneAddO(id: $id, times: $t) { count } }",
                  {"id": scene_id, "t": ts[-1:]})


def setup(stash: Stash, seed: int) -> None:
    print("scanning clips (with covers and previews)")
    job = stash.gql("mutation { metadataScan(input: {scanGenerateCovers: true, "
                    "scanGeneratePreviews: true}) }")["metadataScan"]
    wait_for_job(stash, job)
    # A rescan skips known files, so generate explicitly. Existing files are kept.
    print("generating covers and previews")
    job = stash.gql("mutation { metadataGenerate(input: {covers: true, previews: true}) }")["metadataGenerate"]
    wait_for_job(stash, job)

    tags = ensure(stash, "Tag", TAGS)
    performers = ensure(stash, "Performer", PERFORMERS)
    studios = ensure(stash, "Studio", STUDIOS)

    scenes = stash.gql("""{ findScenes(filter: {per_page: -1, sort: "id", direction: ASC}) {
        scenes { id play_count o_counter resume_time files { duration } } } }""")["findScenes"]["scenes"]
    if not scenes:
        sys.exit("Stash found no scenes: run `just clips` and check the compose volume")

    rng = random.Random(seed)
    now = datetime.now(timezone.utc)
    for i, s in enumerate(scenes):
        # The first scene stays bare, to exercise the zero-vector path.
        if i == 0:
            t: List[str] = []
            p: List[str] = []
            studio: Optional[str] = None
        else:
            t = rng.sample(tags, rng.randrange(2, 5))
            p = rng.sample(performers, rng.randrange(0, 3))
            studio = rng.choice(studios)
        stash.gql("mutation($input: SceneUpdateInput!) { sceneUpdate(input: $input) { id } }",
                  {"input": {"id": s["id"], "tag_ids": t, "performer_ids": p, "studio_id": studio}})
        has_activity = (s["play_count"] or 0) > 0 or (s["o_counter"] or 0) > 0 or (s["resume_time"] or 0) > 0
        if not has_activity and i % 2 == 1:
            times = [now - timedelta(days=rng.randrange(1, 120)) for _ in range(rng.randrange(1, 4))]
            duration = (s["files"][0]["duration"] if s["files"] else None) or 10.0
            add_activity(stash, s["id"], sorted(times), rng.random() < 0.3, duration * 0.6)
    print(f"fixture ready: {len(scenes)} scenes")


def main() -> None:
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--url", default="http://127.0.0.1:9999")
    sub = ap.add_subparsers(dest="cmd", required=True)
    s = sub.add_parser("setup", help="scan, tag and add activity")
    s.add_argument("--seed", type=int, default=1)
    p = sub.add_parser("play", help="record a play, as Stash's player would")
    p.add_argument("scene_id")
    p.add_argument("--o", action="store_true", help="also add an o-count")
    args = ap.parse_args()

    stash = Stash(args.url)
    if args.cmd == "setup":
        setup(stash, args.seed)
    else:
        add_activity(stash, args.scene_id, [datetime.now(timezone.utc)], args.o, 5.0)
        print(f"recorded a play on scene {args.scene_id}")


if __name__ == "__main__":
    main()
