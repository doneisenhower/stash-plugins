# recs: a personal recommendation service for Stash

Design and handoff document, 2026-12-21. Written to be the starting context for a Claude Code session.
`recs` is a working name.

**How to read this:** things marked **[verified]** were tested against a real Stash v0.32.1 or read in its source.
**[default]** marks a proposed starting point that is fine to change. Section 13 lists what is still unknown.

---

## 1. Goal

Make a self-hosted Stash library feel like a personal tube site: open a page, see things worth watching, press play, and have it keep going.

One user. No accounts, no scaling story, no polish for other people.

The open question this project answers is: **are the recommendations good enough that I actually use them?** Everything in v1 serves that question.

### v1 includes
- A recommendation service that returns ordered lists of scene IDs
- A thin Stash plugin that shows those lists and plays them as a queue
- Logging of what was shown, seen, clicked and disliked

### v1 excludes
- Any LLM integration
- Visual embeddings and pgvector
- Trained models
- A standalone frontend (see section 12)
- A job queue, Redis, or any separate worker process
- Downloading, scraping, tagging or transcoding media

## 2. Decisions already made

| Decision | Reason |
|---|---|
| Stash plugin first, separate tube site later if ever | Tests recommendation quality cheaply. The service carries over unchanged. |
| Service is separate from Stash, plugin is a thin client | Ranking can change without touching Stash. Other clients can be added later. |
| Postgres, on the existing dedicated database server | Already running and maintained. Leaves pgvector available. |
| No LLM yet | A ranked list is the product. A future LLM would be just another API client. |
| Browser → Stash → plugin backend → service | The service needs no ingress, no CORS and no browser auth. |
| Log impressions from day one | Stash records plays, but not what was offered and ignored. It cannot be backfilled. |
| Mobile is a first-class target | The Pixel 6a, installed from Chrome as an app, must be as good as desktop. Stash already ships a web app manifest (`display: standalone`) and is served over HTTPS, so the installed app is Stash itself, with the plugin's pages inside it. A standalone recs PWA stays in section 12 until the plugin has been used on the phone. |
| The plugin is a shim | All logic, state and dependencies live in the external service, where its lifecycle is managed separately from Stash. The plugin draws UI, batches events and forwards calls. It holds no ranking, validation or queue logic. |
| Rust for both the shim and the service | The shim is a static binary: about 1–2 ms to start per call instead of about 20 ms for Python, and no interpreter needed in the Stash image. The service is a small single-binary image with low memory use. Use established crates for the heavy work instead of hand-rolling it. |

## 3. Architecture

```
Browser (Stash UI + recs.js)
   │  GraphQL: runPluginOperation
   ▼
Stash ──spawns──▶ recs-shim (static Rust binary) ──HTTP──▶ recs service ──▶ Postgres
   ▲                                                         │
   └───────────────── GraphQL (read only) ───────────────────┘
```

- **recs.js** renders pages and tabs, and reports events. It contains no ranking, validation or queue logic.
- **recs-shim** forwards an allowlisted operation to the service and returns the JSON. Nothing else.
- **recs service** is a single Rust process (axum on tokio). It syncs from Stash, keeps the feature matrix in memory, ranks, validates play queues, and stores queues and events.
- **Postgres** holds a small mirror of scene metadata plus everything Stash does not know.

In v1 the service only **reads** from Stash. Stash remains the source of truth for metadata and watch history, and its own player records plays.

## 4. Stash facts that shape the design

Do not rediscover these. Several are traps.

### Queue playback
- **[verified]** The scene page accepts an arbitrary ordered ID list:
  `/scenes/3?qs=3&qs=1&qs=4&qs=2&autoplay=true&continue=true`
  In testing, Stash showed the queue tab and auto-advanced 3 → 1 → 4 → 2 with no plugin code involved.
- **[verified]** `findScenes(ids: [...])` returns scenes in the order requested.
- **[verified]** If **any** ID no longer exists, the whole call fails: `scene with id 9999 not found`. One deleted scene breaks the entire queue.
- **[verified]** Duplicate IDs also fail the whole call: `duplicate id found`.
- **[verified]** An **empty** ID list is treated as no filter and matches the entire library.

So the plugin must validate and dedupe IDs before building a link, and never build one from an empty list. See section 9.

- **[verified]** (v0.32.1 source) The scene page re-reads its queue from the URL whenever the query string changes, keyed to the scene: rewriting `qs` with `history.replace` on the same scene updates the Queue tab and leaves playback running, as long as `t` and `autoplay` are unchanged.
- **[verified]** Auto-advance follows a `continue` flag read from the URL **only when the page opens**. After that the Queue tab's `#continue-checkbox` is the switch.
- **[verified]** A queue started from a scene list is a filter (`qfp`, `qsort`, `qfc`…), paged 40 at a time, not an ID list. It can't take extra IDs without changing its paging.

### Watch activity
- **[verified]** `updated_at` does **not** change when a scene is played, when resume time or play duration is saved, or when the o-counter is incremented. It does change on a `sceneUpdate`, such as setting a rating.
- An incremental sync on `updated_at` alone therefore silently misses all watch history. Activity needs its own sync.
- **[verified]** This filter returns every scene with activity:
  ```json
  {"play_count": {"value": 0, "modifier": "GREATER_THAN"},
   "OR": {"resume_time": {"value": 0, "modifier": "GREATER_THAN"},
          "OR": {"o_counter": {"value": 0, "modifier": "GREATER_THAN"}}}}
  ```
- The schema exposes `play_history` and `o_history` as timestamp lists. `play_duration` is a running total only, so completion cannot be attributed to a single play.
- Stash only records activity if activity tracking is enabled in its settings. Check this first.

### Plugin system
- **[verified]** Client pages must be registered under `/plugins/...` (plural). `/plugin/...` (singular), which the Stash docs suggest, works for in-app navigation but returns a **404 on refresh or direct link**, because the server owns that prefix for plugin assets.
- **[verified]** `runPluginOperation(plugin_id, args: Map)` runs immediately, outside the job queue, passes nested JSON through intact, and returns the backend's `output`.
- **[verified]** It starts a new process per call. Median round trip for a trivial Python backend was about 24 ms on a test machine, most of it interpreter startup. The static Rust shim should cut this sharply: measure it in M3.
- **[verified]** Extra `exec` entries reach the script as arguments, so the service URL can live in the plugin YAML.
- **[verified]** `PluginApi.patch.before` works on `MainNavBar.MenuItems`, `ScenePage.Tabs` and `ScenePage.TabContent`. The scene page patches receive `props.scene`.
- Stash uses React Router v5, so routes take `component`, and React is available as `PluginApi.React`. No build step is needed.
- The plugin API is marked experimental upstream. Keep the plugin small.

### Media URLs
- **[verified]** Relative URLs work: `/scene/{id}/screenshot`, `/scene/{id}/preview`, `/scene/{id}/stream`.
- Do not store or forward the absolute URLs from `paths`. They contain whatever hostname the *service* used to reach Stash, not the browser's.

## 5. Sync

| Job | When | What |
|---|---|---|
| Full | First start, then nightly | All scenes, paged by `id` (`sort: "id"` is accepted, **[verified]**), 500 per page [default]. Reconciles deletions. |
| Metadata | Every 10 min [default] | `updated_at` newer than the last run, minus a 1 day overlap |
| Activity | Every 10 min [default] | The activity filter above, activity fields only |

Rules:
- **Deletions:** remove scenes missing from a full sync only if every page succeeded and the number fetched matches Stash's reported `count` on both the first and last page. A partial sync must never delete anything.
- **Mass deletion guard:** a full sync also refuses to delete more than 20% of the mirror (or 100 scenes, whichever is more) unless run as `recs sync full --allow-mass-delete`. This protects against `STASH_URL` pointing at the wrong Stash.
- **One Stash per mirror:** the first sync records which Stash the mirror was built from (`mirror_meta`). A sync against any other Stash is refused, so two libraries can never mix in one database.
- **Atomicity:** each job fetches everything first, then applies it in one transaction. `--dry-run` is the same transaction rolled back.
- **Activity reset:** a scene can drop out of the activity filter if its history is cleared. The full sync corrects this.
- **Concurrency:** guard with a Postgres advisory lock so a manual sync and a scheduled one cannot overlap.
- **Failure:** if Stash is down, keep serving from the last good data.
- Rebuild the feature matrix after metadata changes. After an activity-only sync, rebuild only the profile. Swap the new version in atomically.

An empty title falls back to the primary file's basename, as Stash's UI does.

Fields: `id title date created_at updated_at rating100 o_counter play_count play_duration resume_time last_played_at play_history o_history files{duration height basename} studio{id name} performers{id name} tags{id name}`.

## 6. Data model

```sql
CREATE TABLE scene (
  id             integer PRIMARY KEY,          -- Stash scene ID
  title          text,
  date           text,
  duration       real,
  height         integer,
  studio_id      integer,
  created_at     timestamptz NOT NULL,
  updated_at     timestamptz NOT NULL,
  rating100      smallint,
  o_counter      integer NOT NULL DEFAULT 0,
  play_count     integer NOT NULL DEFAULT 0,
  play_duration  real    NOT NULL DEFAULT 0,
  resume_time    real    NOT NULL DEFAULT 0,
  last_played_at timestamptz,
  play_history   timestamptz[] NOT NULL DEFAULT '{}',
  o_history      timestamptz[] NOT NULL DEFAULT '{}'
);

-- kind: tag | performer | studio
CREATE TABLE feature (
  kind text    NOT NULL,
  id   integer NOT NULL,                       -- Stash ID within that kind
  name text    NOT NULL,
  PRIMARY KEY (kind, id)
);

CREATE TABLE scene_feature (
  scene_id   integer NOT NULL REFERENCES scene ON DELETE CASCADE,
  kind       text    NOT NULL,
  feature_id integer NOT NULL,
  PRIMARY KEY (scene_id, kind, feature_id),
  FOREIGN KEY (kind, feature_id) REFERENCES feature
);

CREATE TABLE queue (
  id             uuid PRIMARY KEY,
  surface        text NOT NULL,                -- home | related | continue | because | again
  seed_scene_id  integer,
  ranker_version text NOT NULL,
  params         jsonb NOT NULL DEFAULT '{}',
  created_at     timestamptz NOT NULL DEFAULT now()
);

-- One row per recommended scene. This is also the impression log.
-- scene_id has no foreign key on purpose: history outlives deleted scenes.
CREATE TABLE queue_item (
  queue_id   uuid    NOT NULL REFERENCES queue ON DELETE CASCADE,
  position   integer NOT NULL,
  scene_id   integer NOT NULL,
  score      real    NOT NULL,
  is_explore boolean NOT NULL DEFAULT false,
  reasons    jsonb   NOT NULL DEFAULT '[]',
  seen_at    timestamptz,                      -- actually visible on screen
  clicked_at timestamptz,
  PRIMARY KEY (queue_id, position),
  UNIQUE (queue_id, scene_id)
);
CREATE INDEX ON queue_item (scene_id, seen_at);

CREATE TABLE feedback (
  scene_id   integer PRIMARY KEY,
  value      smallint NOT NULL CHECK (value IN (-1, 1)),
  created_at timestamptz NOT NULL DEFAULT now()
);

CREATE TABLE sync_state (
  job              text PRIMARY KEY,           -- full | metadata | activity
  last_ok_at       timestamptz,                -- start time of the last successful run
  last_started_at  timestamptz,
  last_duration_ms bigint,
  last_stats       jsonb,                      -- shown by /debug/sync
  last_error       text
);
```

Being *served* and being *seen* are different. A queue of 200 may only have its first 30 scrolled into view. Only `seen_at` counts as an impression.

Do not cascade-delete `queue_item` or `feedback` when a scene is deleted.

## 7. Ranking v1 (`content-v1`)

Content-based only. With one user there is nothing to do collaborative filtering on. All constants are [default] and belong in one config object.

### Interface
```rust
pub trait Ranker: Send + Sync {
    fn version(&self) -> &'static str;
    fn home(&self, ctx: &Context, n: usize) -> Vec<Ranked>;
    fn related(&self, ctx: &Context, seed: SceneId, n: usize) -> Vec<Ranked>;
}

pub struct Ranked {
    pub scene_id: SceneId,
    pub score: f32,
    pub reasons: Vec<String>,
    pub is_explore: bool,
    pub breakdown: Option<ScoreBreakdown>,   // filled when ctx.explain is set
}

pub struct Context {
    pub now: OffsetDateTime,   // never read the clock inside ranking
    pub seed: u64,             // never use a global RNG
    pub explain: bool,
    pub params: Params,        // all constants below, overridable per call
    // plus the current snapshot: matrix, profile, history, feedback
}
```
Nothing outside this module may know how ranking works.

### Item vectors
1. Three blocks: tags, performers, studio. Each is binary × IDF, then L2-normalized per scene.
2. Weight the blocks: tags 1.0, performers 1.0, studio 0.5.
3. Concatenate and L2-normalize, so a dot product is cosine similarity.
4. Drop features that appear on more than 50% of scenes, or on only one.
5. Support an excluded-tag list for workflow tags such as "queued", "done" or "needs review". They describe the pipeline, not the content, and would pollute the profile.

### Engagement weight per scene
```
completion = min(1, play_duration / (duration * max(play_count, 1)))
w  = 0.6 * completion
w += 0.5 * min(o_counter, 3)
w += (rating100 - 60) / 40            if rated
w -= 0.3                              if played, completion < 0.05, no o, unrated
w *= 0.5 ** (days_since_last_played / 90)
w  = -1.5                             if disliked (no decay)
```
Guard against missing or zero duration. If a scene is rated but never played, skip the decay.

### Home score
Averaging everything into one profile blurs separate tastes together, so use both a profile and nearest liked scenes:
```
profile = normalize(sum(w_i * v_i))
anchors = top 200 scenes by positive w
score   = 0.5 * cos(v, profile)
        + 0.5 * max over anchors(cos(v, v_a) * w_a / w_max)
        - fatigue
fatigue = 0.05 * min(times seen in 30 days without a click, 6)
```
Dislikes, fatigue and "ever seen" come from recs's own tables and are read **per request**, not baked into the snapshot, so a dislike counts on the very next request instead of after a rebuild.

### Candidate rules
- Exclude disliked scenes, scenes with no file, and anything played in the last 30 days.
- "For You" is unplayed scenes only. Rewatches get their own shelf.
- **VR scenes are left out unless the browser is a headset.** Requests carry `hide_vr`, and the plugin sets it unless the browser is a headset's (Quest, Pico, Wolvic…), a computer has a WebXR headset runtime, or the **Show VR scenes everywhere** setting is on. The one exception is Up next from a VR scene, where VR is the point. A scene is VR when any of these is true (`vr.rs`):
  - a tag has "VR" as a word ("VR", "VR 180", "SLR VR") or says "virtual reality";
  - the file name follows DeoVR / HereSphere conventions (`_180_sbs`, `_LR_180`, `_3dh`, `_mkx200`, `_fisheye190`…). A number alone ("Episode 180") doesn't count;
  - the frame is a VR shape: 2:1 or square, at least 3840 wide.
  The file checks run at sync, and only the yes/no answer (`scene.vr_file`) and the width are stored. File names never reach the database. VR scenes still count towards taste: the performers and tags you like in VR carry over.
- **"Less of this."** After a dislike, the plugin offers the scene's studio, up to two performers and its three most specific tags (highest IDF). Each one picked goes in `less_of`, by name, so it also covers features left out of the matrix. Every scene carrying a marked name loses `less_of_penalty` (0.5) per name, up to two, in the feed, Related and the shelves. It is pushed down, not removed: Related from a scene of that studio still works. Exploration and the cold start leave marked scenes out entirely, Watch again skips them, and More with skips a marked performer. Marks are listed, and can be undone, on For You.

### Selection
1. Take the top 500 by score.
2. Apply MMR down to 200: `0.75 * relevance - 0.25 * max similarity to already picked`. Normalize relevance to 0–1 first.
3. Fill about 15% of positions with exploration, spread through the list. Pick random eligible scenes, favoring those never seen. Mark them `is_explore`.
4. **Cap per anchor.** Group each candidate by its nearest anchor. At most `home_anchor_share` (5%, at least 2) of the feed may come from one group, and at most 4× that from one group enters the MMR pool. **[verified on a real library]** Big series of scenes with identical tags, performer and studio match one favourite at cosine 1.0. Without the cap they filled the whole 500-candidate pool, and one anchor explained almost every pick. With it, picks spread over many anchors and the profile, and the feed is far less repetitive.

### Related score
```
0.8 * cos(v, v_seed) + 0.2 * cos(v, profile) + 0.3 * cowatch(seed, v)
```
Then MMR. Exclude the seed. Allow already-played scenes at a small penalty, since the seed matters more than novelty here. A scene watched together with the seed is a candidate even with no feature in common.

### Watched together (`cowatch.rs`)
Stash's `play_history` gives every play a time. Plays more than 3 hours apart (`cowatch_session_gap_mins`) start a new session. Two different scenes at most 3 steps apart (`cowatch_window`) in one session were watched together, nearer counting more (1 / steps, the best per session). A pair's score is that total over `sqrt(plays_a × plays_b)`, capped at 1, so a scene played all the time doesn't look related to everything. The snapshot keeps the best 50 neighbours per scene and rebuilds whenever play history changes. It is the one signal tags can't give: "these go well together".

### Reasons
Take the top two shared features between the scene and whatever drove its score, such as a performer name, a tag, or "Like <anchor title>". Up next says "Often watched together" first when the pair shared more than one session. Exploration picks say "Something different". Reasons are how bad recommendations get debugged, so they must be true, not decorative.

### Cold start
- No history: home falls back to a mix of recently added and random. It must never be empty.
- A scene with no tags, performers or studio has a zero vector. It can only appear through exploration.

### Performance
Keep a CSR matrix (`sprs`) in memory, with dense vectors in `ndarray`. Wrap the matrix, profile and IDF tables in one immutable snapshot behind `arc-swap`, so a rebuild swaps in atomically while requests keep reading the old one. Score with `rayon` across cores if a benchmark shows it helps.

A Python/SciPy prototype on synthetic data (40,000 scenes, about 13 features each) took roughly 0.12 s to score everything against 200 anchors and 13 ms for MMR on a small two-core machine. Rust should match or beat that. Add a `criterion` benchmark on the same synthetic shape. No index or approximate search is needed.

## 8. Service API

JSON over HTTP, internal only.

| Endpoint | Purpose |
|---|---|
| `POST /v1/home` | `{limit, page, shelf, explain, hide_vr}` → shelves and the main feed |
| `POST /v1/related` | `{scene_id, limit, page, explain, hide_vr}` → a queue |
| `GET /v1/queue/{id}?offset=&limit=` | Next page of an existing queue |
| `POST /v1/play` | `{queue_id, position}` → `{url}` ready to navigate to, or `{url: null, message}` if nothing is playable |
| `POST /v1/enqueue` | `{queue_id, positions, current, index?, picked?, place?, rest?}` → `{scene_ids, added, dropped, plays_in?}`: the whole Stash queue for the URL, deduped and checked against Stash. `place: "end"` (default) appends; `"next"` inserts after the playing scene (`current[index]`) and the run of `picked` scenes right after it, and reports `plays_in`. `rest: true` adds the rest of the queue instead of `positions`: the rows after the playing scene if it's in that queue, else all of them |
| `POST /v1/events` | Batch of `seen`, `clicked`, `disliked`, `undisliked`, `less_of` and `undo_less_of` (`{kind: "studio" \| "performer" \| "tag", name}`) |
| `GET /v1/less-of` | Everything marked "less of", newest first |
| `GET /metrics` | Prometheus metrics (section 10) |
| `POST /v1/sync` | `{kind: "full" \| "incremental"}`, returns 202 |
| `GET /healthz` | Process is up |
| `GET /readyz` | Database reachable and a matrix is loaded |

`POST /v1/home` response:
```json
{
  "shelves": [
    {"surface": "continue", "title": "Continue watching", "queue_id": "…", "items": []},
    {"surface": "because", "title": "Because you watched …", "queue_id": "…", "items": []},
    {"surface": "new", "title": "New this week", "queue_id": "…", "items": []},
    {"surface": "performer", "title": "More with …", "queue_id": "…", "items": []},
    {"surface": "rated", "title": "Rated highly, never finished", "queue_id": "…", "items": []},
    {"surface": "short", "title": "Quick ones", "queue_id": "…", "items": []},
    {"surface": "again", "title": "Watch again", "queue_id": "…", "items": []}
  ],
  "feed": {"surface": "home", "title": "For You", "queue_id": "…", "total": 200, "next_offset": 40, "items": []}
}
```
Item:
```json
{"position": 0, "scene_id": 123, "title": "…", "duration": 1520.4, "height": 1080,
 "studio": "…", "performers": ["…"], "tags": ["…"], "resume_time": 0, "reasons": ["…"],
 "is_explore": false}
```

- Ranking happens once per queue. Paging reads stored rows, so the list never reshuffles or repeats while scrolling.
- Paging must still drop scenes deleted since the queue was built.
- Empty shelves are omitted.
- "Continue watching": resume time over 30 s and between 5% and 90% of duration, most recent first.
- "New this week": unplayed, added in the last 7 days (`new_days`).
- "More with <performer>": unplayed scenes with the performer behind the most liked scenes (summed anchor weight, at least two liked). The first of the top three with enough scenes wins.
- "Rated highly, never finished": rated 80 or more (4/5), under 85% watched. Best rated first.
- "Quick ones": unplayed, 1–15 minutes (`short_max_secs`).
- These four rank by the For You score (newest first on ties, so they work on a cold start), go through MMR, never repeat Continue watching or each other, and need at least 3 scenes (`shelf_min_items`). Order: Continue, Because, New, More with, Rated, Quick, Watch again.
- "Watch again": high engagement weight, last played over 30 days ago.
- Events are idempotent. The first `seen_at` and `clicked_at` win.

`POST /v1/play` does all queue validation, so the plugin never has to:
1. Take the scenes from `position` onward, at most 50 [default], deduped, in order.
2. Drop IDs missing from the mirror, then confirm the rest against Stash with `findScenes(ids:)`. If that errors on a missing ID, drop the ID named in the message and retry, up to a few times. See section 4 for why.
3. If nothing is left, return `url: null` and a short message. Never build a link from an empty list.
4. Otherwise return `/scenes/{first}?qs=…&autoplay=true&continue=true`, a relative URL.

## 9. Stash plugin

The plugin lives at `plugins/recs/` and is published through this repo's plugin source like the others (section 10).

```
plugins/recs/
  recs.yml       manifest, service URL
  recs-shim.sh   makes sure the binary is executable, then execs it
  bin/recs-shim  x86_64 static binary, built by CI, not committed
  recs.js        UI, no build step
  recs.css
  README.md
```

```yaml
name: Recs
version: 0.1.0
# version-paths: services/recs/crates/recs-shim
# artifacts: bin/recs-shim
exec:
  - /bin/sh
  - "{pluginDir}/recs-shim.sh"
  - "http://recs:8000"   # default; RECS_URL in Stash's environment overrides it
interface: raw
errLog: info
ui:
  javascript: [recs.js]
  css: [recs.css]
```

### recs-shim
- One static binary for `x86_64-unknown-linux-musl` [default: x86_64 only]. The only thing it needs in the Stash image is `/bin/sh` for the wrapper. `recs-shim.sh` runs `chmod +x` on the binary if the bit is missing, then runs `exec "$dir/bin/recs-shim" "$@"`. `build_index.py` stores the executable bit in the zip. **[unverified]** It is not yet known whether Stash's package installer keeps it, which is why the wrapper exists.
- **[verified]** The static-pie binary runs unchanged on the official Alpine (musl) Stash image, on glibc hosts and in `debian:stable-slim`. That covers patched glibc builds of Stash.
- Service URL: `RECS_URL` in the Stash container's environment wins over the manifest argument, so a plugin update never resets it.
- Source: `services/recs/crates/recs-shim/`.
- Dependencies: `ureq` (blocking HTTP, no async runtime), `serde` and `serde_json`. Nothing else. Build with `opt-level = "z"`, LTO and `strip` to keep it small.
- Reads JSON on stdin. Uses `args.op` to pick from a fixed map of operations to method and path. Never accepts a URL or path from the browser.
- 10 s timeout. Prints `{"output": ...}` or `{"error": "short readable message"}`.
- It contains no logic beyond this. If it seems to need any, that logic belongs in the service.

### UI
M3 shipped the "Up next" tab (4). M4 adds the rest. Coming back to For You shows the same page for 10 minutes unless you press Refresh, so going back from a scene doesn't reshuffle it.

1. **Nav item** "For You" → `/plugins/recs`
2. **For You page:** a header (greeting, title, refresh), then shelves as horizontal rows, then the feed with infinite scroll. Every section has its actions (Play all) in its own header, so nothing floats over the content except the undo toast.
3. **Card:** screenshot, preview video on hover (or while centred, on touch), duration pill, a progress track for partly watched scenes, title, studio and performers, reasons as chips ("Something different" gets its own colour), and ✕ (plus + on a scene page) beside the words, never over the picture. Dislike removes the card with an undo.
4. **Scene page tab** "Up next": related scenes as compact rows under a "Similar scenes" header with + Queue all and Play all, and a **Then play** switch below it, fetched when the tab is first opened.
5. **Loading:** placeholder cards in the final layout, so nothing jumps when results arrive.

### Playing with Stash's queue
Up next works with whatever Stash queue is playing (section 4):
- Scenes already in the playing queue are hidden from Up next, with a note saying how many.
- **＋** on a card plays it next: the plugin calls `enqueue` with `place: "next"`, the playing scene's index in `qs`, and the scenes queued with ＋ this session (`picked`, kept in `sessionStorage`), so several play in the order tapped. A scene already queued later moves up. **Queue all** appends. With no queue, the current scene goes first. The plugin calls `enqueue` with the `qs` IDs from the URL. The service checks the **whole** merged list against the mirror and Stash, which also clears out stale IDs already queued, so one deleted scene can't break the Queue tab. The plugin then rewrites `qs` with `history.replace`, so playback isn't interrupted, ticks `#continue-checkbox` if it's off, and offers Undo, which restores the previous URL. Queueing counts as a click.
- **Then play** switches what follows the playing scene (and the ＋ scenes after it) between the recs list playback started from and "Similar to this": `enqueue` with `rest: true, place: "next"`. The list it replaces stays after the new one, so switching back moves it up again. Which list feeds the queue, and the one before it, are kept in `sessionStorage` with the `qs` IDs they produced; a feed counts as current while any of those IDs are still queued. A switch is not a click.
- Filter queues (`qfp`) can't take IDs, so adding is hidden there.
- Tapping a card or **Play all** still replaces the queue, starting from that card.

### Playing
Clicking a card plays that scene and the ones after it. "Play all" starts at position 0. In both cases the plugin calls the `play` operation with the queue ID and position, then navigates to the returned `url`, or shows the returned message as a toast if `url` is null. All validation happens in the service (section 8).

**[verified]** Stash v0.32 navigates to the queue URL and plays it. A queue holding a scene deleted since it was built plays the rest: the service drops IDs missing from the mirror, then confirms the rest with a `findScenes(ids:)` read, dropping the IDs Stash names as missing and retrying.

### Events
- `seen`: card at least 50% visible for 1 second, using IntersectionObserver.
- `less_of` / `undo_less_of`: from the dislike toast's choice chips, and the "Showing less of" list on For You. Picking one also drops the cached For You page, so the next visit reflects it.
- Batch and flush every 5 s, on navigation, and before playing. Each call starts a process in the Stash container, so never send one per card.

Use Stash's existing Bootstrap theme variables. Render titles as text, never as HTML.

### Mobile and the installed app
The reference device is a **Pixel 6a** in Chrome: a 412 × 915 CSS pixel viewport at a device pixel ratio of 2.625, installed with Chrome's "Install app" from Stash's own manifest. **[verified]** Stash v0.32.1 serves `manifest.json` with `display: standalone` and `start_url: /`; installing needs HTTPS, which this Stash already has.
- **Opens to For You.** When `matchMedia("(display-mode: standalone)")` matches and the app launches at `/`, `recs.js` navigates to `/plugins/recs`. Stash's manifest is not touched.
- **Mobile-first layout.** Design for 412 px first. Shelves scroll sideways with snap points and the next card peeking in. The feed is one big card per row on phones (two columns were too dense), two from 560 px, then as many 290 px columns as fit. Respect `env(safe-area-inset-*)`.
- **Touch, not hover.** Tap targets are at least 48 × 48 px. Hover previews become a muted preview that plays while a card is centred in view on touch devices. Dislike is a visible button with an undo toast, not a gesture-only action.
- **No floating bars.** An earlier version pinned Play all and Refresh to the bottom of the screen for thumb reach, but the bar covered cards and headings. Actions now sit in section headers.
- **Inputs** use 16 px text so mobile browsers do not zoom on focus.
- **Stash's bottom navbar.** On phones Stash moves its navbar to the bottom. `recs.js` measures it and keeps toasts above it. Cards switch between rows and a grid by the pane's width (a container query), because on desktop the tab lives in a narrow sidebar.
- **Fullscreen.** Stash's player has rotate-to-fullscreen bugs on Android (rotating back doesn't exit, the button locks landscape, and handlers stack up as a queue plays). They're fixed by a separate UI-only plugin, `plugins/mobile_fullscreen/`, because they aren't specific to recs.
- **Playback** uses Stash's own player and queue (`/scenes/{id}?qs=…&autoplay=true&continue=true`). Check how Stash's scene page and queue behave on the phone in M3. If Stash's UI is what gets in the way, that is the trigger for the standalone PWA in section 12.
- The `/debug` page is responsive too, with results first on a phone.

## 10. Repository and deployment

recs lives in this repo (`stash-plugins`), following its existing conventions: plugins under `plugins/`, and companion containers in their own top-level folder, as `exporters/stash_exporter` is.

```
stash-plugins/
  plugins/recs/                the shim plugin (section 9)
  services/recs/
    CLAUDE.md
    DESIGN.md                  this file
    Cargo.toml                 workspace
    Cargo.lock
    justfile                   local dev commands
    compose.yaml               local Postgres and Stash
    crates/
      recs/                    service and CLI, one binary
        src/
          main.rs              subcommands: serve | sync | explain | scene | profile | queue | diff | replay | eval | dev
          config.rs            settings from environment
          db.rs                pool, migrations
          stash.rs             GraphQL client
          sync.rs              jobs and scheduler
          features.rs          vectors, engagement weights
          ranker/mod.rs        Ranker trait, Context, ScoreBreakdown
          ranker/content_v1.rs
          api.rs
          play.rs              queue validation, URL building
          debug.rs             /debug routes and page
          dev.rs               seed, snapshot export and import
          eval.rs              offline evaluation
        benches/
        tests/
      recs-shim/               plugin backend, ureq + serde_json only
    migrations/0001_init.sql
    dev/                       fixture clips script, Stash config for compose
    deploy/example/            generic k3s manifests, no cluster specifics
    Dockerfile
    README.md
  .github/workflows/recs.yml
```

This file moves to `services/recs/DESIGN.md` when the folder is created.

### Fitting the repo's publishing
- `scripts/build_index.py` zips only files tracked by git, and versions a plugin by the last commit that touched its folder. Both break for the shim, whose binaries are built in CI and whose source lives outside `plugins/recs/`. Extend the script with two manifest comments, in the same style as `#pkgignore` and `# requires:`:
  - `# artifacts: <paths>`: untracked files to include. A missing one skips the plugin with a warning, so `ci.yml`'s index check runs without building the shim. Pages passes `--require-artifacts`, which makes it a failure.
  - `# version-paths: <paths>`: extra folders whose commits also count toward the plugin's version.
- `pages.yml` builds the shim into `plugins/recs/bin/` before running `build_index.py`, in a `rust:1-alpine` container (the same as `just shim`), so the binary is static. `plugins/recs/.gitignore` ignores `bin/`.
- A new `recs.yml` workflow, path-filtered to `services/recs/**` and `plugins/recs/**`, runs `cargo fmt --check`, `cargo clippy -- -D warnings` and `cargo test` against a Postgres service container. The image builds for linux/amd64 alongside the tests. On `main`, a push job waits for both, then pushes to `ghcr.io/<owner>/stash-recs` from the warm layer cache.
- The existing `ci.yml` needs no change: there are no Python files under `plugins/recs/`.
- Add recs to the root README's plugin table, with a note that it needs the service running.
- This repo and its Pages site are public. Only generic example manifests live here. Cluster-specific manifests and SOPS secrets stay in the infrastructure repo.

Stack [default], using established crates for the heavy work:

| Concern | Crate |
|---|---|
| HTTP server | `axum`, `tokio`, `tower-http` (timeouts, tracing) |
| Postgres | `sqlx` with plain SQL and `sqlx::migrate!`. No ORM. |
| Stash GraphQL | `reqwest` + `serde`, with queries as plain strings |
| Sparse and dense maths | `sprs` (CSR), `ndarray`; `rayon` if a benchmark shows it helps |
| Snapshot swap | `arc-swap` |
| Config, CLI | `clap` (with env support) |
| Logging | `tracing`, `tracing-subscriber` (JSON) |
| Misc | `uuid`, `rand`, `time`, `anyhow`, `thiserror` |
| Tests, benchmarks | `cargo test`, `criterion` |

The service image is a multi-stage build of a musl binary. Dependencies compile in their own layer from the manifests alone, so CI's layer cache skips them until `Cargo.lock` changes, and a commit costs only recs's own compile and fat-LTO link (about 1½ minutes). The final image is `scratch` with the binary, the CA bundle for HTTPS to Stash, and user 65532 (distroless's `nonroot`): about 4.7 MB compressed. There's no time zone data, since recs works in UTC. Thin LTO would link in about a quarter of the time, but makes the binary about 30% bigger.

### Local development and debugging

Every part must run and be inspectable on a workstation, without the cluster. Debugging is a feature of v1, not an afterthought: if a recommendation looks wrong, it should take one command to see why.

**Environment** (`just` [default], with `compose.yaml`)
- `just dev` starts:
  - Postgres
  - a headless Stash (the official image) with a few ffmpeg-generated clips and `plugins/recs` mounted as its plugin folder
  - the service on the host under `cargo watch`, so it rebuilds on save

  Edits to `recs.js` need only a browser refresh.
- `just dev-real <url>` uses its own local database, `recs_real`, and points `STASH_URL` at the real Stash (through `kubectl port-forward`), which is read-only anyway. This gives real tags and real history without touching the cluster's recs database.
- `just seed` runs `recs dev seed --scenes 40000 --seed 1`. It generates a synthetic library with tags, performers, studios and activity, for ranking work with no Stash at all.
- `just reset` drops and re-migrates the local database. `just shim <op> '<json>'` (M3) pipes a request through a locally built `recs-shim` exactly as Stash would.
- `just fixture` scans the clips into the local Stash, creates tags (including a workflow tag), performers and studios, assigns them, leaves one scene bare, and records plays on some scenes. `just play <id>` records one more play, as Stash's player would, to check that the activity sync catches it. They run `dev/stash_fixture.py`, a standalone dev script that is not part of recs and refuses any URL that is not localhost. The recs binary itself never writes to Stash: its GraphQL client refuses any mutation or subscription.

**Inspecting ranking from the CLI.** Every command accepts `--json`, `--now` and `--seed`.
- `recs explain home` and `recs explain related <id>` print one row per item (`--hide-vr` ranks as for a phone; `/debug/explain/…?hide_vr=1` likewise):
  - each score term: profile cosine, the best anchor and its contribution, fatigue, MMR penalty
  - the explore flag
  - the final position and the reasons
- `recs scene <id>` shows the scene's features with IDF and block weights, its engagement weight broken down term by term, and its 10 nearest neighbours.
- `recs profile` shows the top profile features and the top anchors with their weights.
- `recs queue <id>` shows a stored queue with seen and clicked per item.
- `recs diff --set mmr_lambda=0.6` ranks with and without a config override and prints both lists side by side with overlap@k. Use it for tuning without editing config.
- `recs replay <queue_id>` rebuilds a stored queue from the current data, using its stored `now` and seed, and reports what changed.
- `recs sync <full|metadata|activity> --dry-run` prints what a sync would insert, update and delete, as JSON.

**Explanations come from the ranker itself.** `Ranked` carries an optional `ScoreBreakdown`, filled in when `Context.explain` is set. Explanations are never recomputed separately, so they always match the real score.

**Reproducibility**
- Ranking never reads the clock or a global RNG. `Context` carries `now` and an RNG seed, and both are stored in `queue.params`, so any queue can be replayed exactly. This also makes decay, fatigue and exploration testable.
- `recs dev snapshot export` and `recs dev snapshot import` dump and load the mirror, queues, events and feedback, to reproduce a production problem locally. Snapshots contain viewing history. Write them to a gitignored path and never upload them or use them in CI.

**Debug HTTP surface**, enabled by `RECS_DEBUG=true` (on in `just dev`, off in the cluster by default):
- `/debug/explain/home`, `/debug/explain/related/{id}`, `/debug/scene/{id}`, `/debug/profile`
- `/debug/sync`: recent runs, durations, counts and errors
- `/debug/config`: the effective config, with secrets redacted
- `/debug`: one static HTML page, embedded with `include_str!` and needing no build step, that renders the above as tables with thumbnails from Stash. It belongs to the service, not the plugin.
- To use it in the cluster, set the variable and use `kubectl port-forward`. There is still no Ingress.

**Plugin debug overlay.** When `localStorage.recsDebug = "1"`, `recs.js` requests `explain: true` and shows each card's score breakdown and queue position. It only displays what the service returns.

**Logs, traces and profiling**
- `tracing` throughout. `RUST_LOG` sets levels, and `LOG_FORMAT=pretty|json` [default: pretty locally, json in the cluster] sets the format.
- The shim generates a request ID and sends it as `x-request-id`. The service attaches it to every span, so one click can be followed from Stash's log to the service's log. The shim writes one stderr line per call (op, status, milliseconds), which Stash records in its log. Full bodies are logged only with `RECS_SHIM_DEBUG=1`.
- Spans with timings for each sync page, each matrix rebuild, and each ranking stage: scoring, top-k, MMR, exploration.
- `tokio-console` support behind a `console` cargo feature. CPU profiling with `cargo flamegraph` on the criterion benchmarks.
- Titles and history may appear in CLI output and at debug level locally. The rule against logging them above debug level still applies.

### Configuration
| Variable | Notes |
|---|---|
| `DATABASE_URL` | Secret |
| `STASH_URL` | In-cluster GraphQL URL. This Stash listens on port **80**, not 9999. |
| `STASH_API_KEY` | Optional. Stash currently has no login. |
| `EXCLUDED_TAGS` | Comma-separated. A trailing `*` matches a prefix, e.g. `qbt:*,Corrupt` for the stash-qbt and media-health tags. |

### Metrics
`GET /metrics` serves Prometheus metrics, always on: counts and timings only, never titles, scene IDs or anything else from the library (`metrics.rs`). Engagement gauges are recomputed from Postgres every 5 minutes, so a scrape never queries the database.

| Metric | Labels | What |
|---|---|---|
| `recs_http_requests_total`, `recs_http_request_duration_seconds` | `route` (the pattern, never the raw path), `status` | API traffic |
| `recs_rank_duration_seconds`, `recs_recommendations_served_total` | `surface` | Ranking time and output |
| `recs_events_total` | `type` | Events from the plugin |
| `recs_sync_runs_total`, `recs_sync_duration_seconds`, `recs_sync_last_success_timestamp_seconds` | `kind`, `result` | Sync health (`kind`, since `job` belongs to Prometheus) |
| `recs_snapshot_scenes`, `recs_snapshot_features`, `recs_snapshot_build_seconds`, `recs_snapshot_built_timestamp_seconds` | | The ranking snapshot |
| `recs_engagement_7d` | `surface`, `outcome` = `seen`, `clicked`, `seen_clicked`, `finished` | The last 7 days of recommendations. Tap rate is `seen_clicked / seen` |
| `recs_disliked_scenes`, `recs_less_of_marked` | | Feedback so far |

[`grafana-dashboard.json`](grafana-dashboard.json) has rows for health (scrape, sync and snapshot age), engagement (tap rate and finished share by surface, cards seen and feedback per day) and performance (ranking and request time, errors, sync and build time). Every query was checked against a real Prometheus.

### Kubernetes
- One Deployment, **one replica**, `strategy: Recreate`. The matrix and scheduler live in the process.
- ClusterIP Service only. **No Ingress.** The API has no auth and exposes library contents and viewing history. Add a NetworkPolicy that admits only the Stash pod, plus Prometheus on port 8000 for `/metrics` (a NetworkPolicy works per port, not per path, so Prometheus could reach the API too: scrape from inside the cluster only).
- Set `enableServiceLinks: false`, so Kubernetes does not inject `RECS_*` variables that could collide with settings.
- Stateless apart from Postgres, so no PVC.
- Requests around 200m CPU and 256Mi memory [default]. Lower them after measuring. No GPU.
- Secrets through the existing SOPS setup. Never commit plaintext.
- Image built by GitHub Actions and pulled from `ghcr.io/<owner>/stash-recs`, like stash-exporter.
- The k3s cluster is due to be rebuilt with a new pod CIDR. Use DNS names everywhere and hardcode no cluster IPs.

### Postgres
- Dedicated role and database on db01. The role owns only its own database.
- `pg_hba.conf` must allow whatever source address pods present: node IPs if traffic is masqueraded, pod IPs if not. This may change with the cluster rebuild.
- Include this database in backups. The impression log and dislikes exist nowhere else.

## 11. Build order

Each milestone ends in something usable. Do not start one until the previous "done when" passes.

**M0: Prove the environment**
Confirm activity tracking is on in Stash, count how many scenes have activity, and check that a pod can reach both Stash and db01.
*Done when:* the numbers are known. If fewer than about 50 scenes have activity, expect weak personalization at first and lean on Related.

**M1: Local environment and sync**
`just dev` and `just seed`, migrations, GraphQL client, all three sync jobs, `recs sync --dry-run`, `/debug/sync`.
*Done when:* `just dev` works from a clean checkout, scene counts match Stash, playing a scene shows up within 10 minutes, and killing a full sync midway deletes nothing.

**M2: Related**
Feature matrix, `related`, `recs explain related`, `recs scene`, and the `/debug` page.
*Done when:* results for 10 familiar scenes look sensible by eye. This needs no watch history, so it is the best early check of tag quality.

**M3: Plugin, end to end**
`recs-shim` and its packaging (the `build_index.py` changes, `pages.yml`), "Up next" tab, the `play` operation, events, request IDs, the debug overlay.
*Done when:* the plugin installs from the published source, it works well in the installed Stash app on the Pixel 6a (checked at 412 × 915 in headless Chrome, then on the phone), pressing play runs through several scenes unattended, a deleted scene in the list does not break it, and the shim's round-trip time through `runPluginOperation` has been measured.
*Status:* checked locally against the compose Stash (v0.32.1). Verified: the tab at 412 × 915, 900 and 1400 px in headless Chrome; dislike and undo; Play all opening Stash's queue; a queue with deleted scenes playing the rest; a round trip through `runPluginOperation` of about 3 ms for `health` and about 25 ms for `related`. Still open: installing from the published source, the real phone, and unattended playback through several scenes.

**M4: Home** (built; see status below)
Engagement weights, home ranking, shelves, For You page, dislikes, fatigue.
*Done when:* it is the page I open first.
*Status:* built and checked against a throwaway local Stash (v0.32.1). Verified:
- Engagement weights, profile plus anchors, fatigue and dislikes read per request, the anchor cap, exploration, and the cold start.
- All three shelves: Continue watching, Because you watched, Watch again.
- `POST /v1/home`, `recs explain home` and `/debug/explain/home`.
- The For You page at 412 × 915 and 1400 px: shelves scroll sideways with snap points, the feed is a two-column grid on phones, Refresh, back keeps the same page for 10 minutes, the nav item, and the launch redirect (tested with `display-mode` faked, since headless Chrome can't emulate it).
- Up next working with Stash's queue, including auto-advance into added scenes.
- Home ranks a large real library in tens of milliseconds.

Still open: whether it becomes the page you open first, on the phone.

**M5: Evaluate and tune**
*Done when:* `content-v1` beats the baselines below, or it is clear why not.

### Evaluation
**[built: `recs eval`]** `recs eval [--days 30] [-k 10] [--set key=value]… [--json]` replays the recent past (`eval.rs`):
- **Roll back.** The library is rolled back to a cutoff `--days` ago. Plays after it are forgotten (play counts, watch time and last played are recomputed from `play_history`), scenes first played after it become unwatched, scenes added after it don't exist yet, and co-watching is rebuilt from earlier plays only.
- **For You.** Rank the feed as of the cutoff. Of the scenes first played after it, report the share in the top k, the share anywhere in the 200, and the mean reciprocal rank. Baselines: newest first, and the expected share for a random order.
- **Up next.** For every pair of different scenes played back to back after the cutoff (both existing before it), rank Related for the first and report where the second landed: top k, anywhere, mean reciprocal rank, against random.
- **What recs showed.** From the impression log, per surface: cards seen, tapped, tap rate (taps on seen cards over seen cards), and how many taps were finished (played for at least 80% of the length in total). Plus tap rate by position.
- **Tuning.** `--set` runs the replay again with overrides, shown in a second column next to the defaults, e.g. `--set related_cowatch_weight=0` to see what co-watching adds.
- **Leaks, all small:** o-counts and ratings have no usable history, so scenes played on both sides of the cutoff keep today's. Dislikes and "less of" are today's.
- Past plays reflect how scenes were found before, so offline numbers undersell good new suggestions. The impression numbers, and the tap rate on the dashboard, are the live check.

### Tests worth having
- Interrupted sync deletes nothing
- Activity changes arrive even though `updated_at` did not move
- Zero or missing duration, untagged scenes, empty history
- Home never contains disliked or recently played scenes, or duplicates
- Paging a queue is stable and has no repeats
- `recs-shim` rejects unknown operations and handles the service being down
- `play` drops deleted and duplicate scenes and never returns a link for an empty list

For integration tests, the official `stash-linux` release binary runs headless with a small `config.yml` and a few ffmpeg-generated clips.

## 12. Later, in rough order

1. **Better tags.** The planned standalone VLM tagger will probably improve results more than a better algorithm. Tag output should be versioned, because a tagger change shifts every vector and the taste profile with it.
2. **Visual embeddings** in pgvector, computed from existing sprites or covers on the GPU, added as another block in the item vector.
3. **Learned ranker** (logistic regression or LightGBM) once there are a few thousand seen cards with outcomes.
4. **Marker-level recommendations** that start playback at a timestamp (`&t=` in the scene URL).
5. **Standalone tube frontend** (deferred by decision, 2026-12-21: plugin in the installed Stash app first), a mobile-first PWA using the same API, with Stash as media backend. Build it if the recommendations are good and Stash's UI is the thing in the way. It adds finer signals such as seeks and quit points, and it must write plays and resume times back to Stash. It would replace most of the reason for Marrow, the earlier full Stash rewrite.
6. **Local LLM client** that turns "something short, like X" into an API call. It stays local, because it would see viewing history.

## 13. Open questions

- What are the Stash Service name and db01's DNS name?
- Can the cluster pull from `ghcr.io`? (It does for stash-exporter, if that is deployed there.)
- ~~Is there enough play history to personalize?~~ **Answered:** yes. Check your own library with `just dev-real` and `/debug/snapshot`.
- ~~What share of scenes have no tags, performers or studio?~~ **Answered:** expect a few percent once workflow tags are excluded. Those scenes can only appear through exploration until they are tagged, so the planned VLM tagger (section 12) matters for them. `/debug/snapshot` shows the count.
- ~~Which existing tags are workflow tags that belong in `EXCLUDED_TAGS`?~~ **Answered:** `qbt:*` (stash-qbt's tracker and category tags) and `Corrupt` (media-health). Recheck as new workflow tags appear.
- Does Stash's package installer keep the executable bit from the zip? See section 9.
- ~~Which Stash version does this need?~~ **Answered:** v0.32. Everything marked verified was tested on the local compose Stash (v0.32.1).

## 14. Notes for Claude Code

- Start with M0. Ask for the unknowns in section 13 instead of inventing values.
- Work one milestone at a time and stop at its "done when".
- Prefer the smallest thing that works. If a change adds a new service, dependency or process, justify it first.
- Keep the plugin a shim. Logic goes in the service. `recs-shim` depends on `ureq`, `serde` and `serde_json` only.
- Use well-established crates for the heavy work (maths, HTTP, SQL) rather than hand-rolling it.
- Do not add auth, multi-user support, an LLM or embeddings in v1.
- Stash is read-only, everywhere in recs, including dev commands. The GraphQL client refuses mutations; do not work around it. Any future write needs an explicit decision. The plugin UI calling `runPluginOperation` is not an exception: it is a mutation by name, but only starts the shim and changes no Stash data.
- Never log titles or viewing history above debug level.
- Every new ranking or sync feature ships with a way to inspect it: a `recs` subcommand or `/debug` route, and a breakdown field if it affects scores. Keep `just dev` working.
- Follow the repo's conventions. Read the root README and `scripts/build_index.py` before touching packaging.
- Bump `ranker_version` whenever ranking behavior changes, or logged results stop being comparable.
- If something here contradicts what the running Stash does, trust Stash and update this file.
