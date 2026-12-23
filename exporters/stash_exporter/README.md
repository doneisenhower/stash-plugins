# stash-exporter

A Prometheus exporter for [Stash](https://github.com/stashapp/stash). It reads Stash's GraphQL API and serves `/metrics`:

- **Library:** scenes, size, duration, images, galleries, performers, studios, groups, tags and play counts.
- **Tags:** scene counts for the child tags of chosen parent tags, such as media-health's `Corrupt` reasons or stash-qbt's `Tracker` tags.
- **Library health:** scenes missing a cover, phash, studio, performers, tags, title or date; unorganized scenes; phash duplicates.
- **Library shape:** scene counts and sizes by resolution and by video codec.
- **Activity:** scenes added and played in the last day, week and month.
- **Jobs:** the queue by status, the running job's progress and age, how long each kind of task took to finish, and when each last succeeded.
- **Stash's log:** entries by level, so error spikes show up.
- **Stash API performance:** latency histograms per request, and error counts.

It runs as its own container, because Stash plugins can't add HTTP endpoints to Stash. It's a single static Rust binary in an image of under 5 MB, and idles at a few MB of memory.

## Run it

```yaml
services:
  stash-exporter:
    image: ghcr.io/doneisenhower/stash-exporter:latest
    restart: unless-stopped
    environment:
      STASH_URL: http://stash:9999          # Stash as this container sees it
      STASH_API_KEY: ${STASH_API_KEY}        # Stash: Settings → Security → API Key
      TAG_PARENTS: Corrupt                   # add e.g. ",Tracker" for scenes per tracker
    ports:
      - "9877:9877"                          # or leave out and scrape over the Docker network
```

If Stash has no username or password set, leave out the API key.

Prometheus scrape config:

```yaml
scrape_configs:
  - job_name: stash
    static_configs:
      - targets: ["stash-exporter:9877"]
```

The exporter caches each collection for `CACHE_SECONDS` (30 s by default), so a scrape interval of 30 s or longer is plenty.

## Configuration

| Variable | Default | |
|---|---|---|
| `STASH_URL` | `http://stash:9999` | Base URL of Stash |
| `STASH_API_KEY` | | Sent as the `ApiKey` header |
| `STASH_API_KEY_FILE` | | Read the key from a file instead, e.g. a Docker secret |
| `LISTEN_ADDRESS` | `:9877` | `host:port` to serve on |
| `TAG_PARENTS` | `Corrupt` | Comma-separated parent tags; their child tags get scene counts |
| `CACHE_SECONDS` | `30` | Reuse a collection for scrapes within this window; `0` turns caching off |
| `TIMEOUT_SECONDS` | `10` | Timeout for each request to Stash |
| `JOB_POLL_SECONDS` | `5` | How often to check Stash's job queue (for task durations) and its log; `0` turns that off, and the log is then read at each scrape |
| `LIBRARY_SECONDS` | `300` | How often to refresh the library health, resolution, codec and activity counts |
| `LOG_LEVEL` | `info` | `debug` also logs every scrape and finished job |

## Metrics

| Metric | Type | |
|---|---|---|
| `stash_up` | gauge | 1 if the last collection from Stash's API succeeded |
| `stash_healthz_up` | gauge | 1 if Stash's `/healthz` answered |
| `stash_info{version,hash}` | gauge | Stash's version |
| `stash_scenes`, `stash_scenes_size_bytes`, `stash_scenes_duration_seconds` | gauge | |
| `stash_images`, `stash_images_size_bytes`, `stash_galleries`, `stash_performers`, `stash_studios`, `stash_groups`, `stash_tags` | gauge | |
| `stash_scene_plays`, `stash_scene_play_duration_seconds`, `stash_scenes_played`, `stash_scene_o_counter` | gauge | |
| `stash_tag_scenes{parent,tag}` | gauge | Scenes per child tag of each parent in `TAG_PARENTS` |
| `stash_tag_group_scenes{parent}` | gauge | Scenes with the parent tag or any of its children |
| `stash_jobs{status}` | gauge | Jobs in Stash's queue: ready, running, stopping, … |
| `stash_job_progress{type}` | gauge | Progress (0–1) of the running job |
| `stash_job_running_seconds` | gauge | How long the current job has been running |
| `stash_job_duration_seconds{type}` | histogram | Run time of finished jobs, by type (`Scanning`, `Generating`, `plugin: <task name>`, …) |
| `stash_jobs_finished_total{type,status}` | counter | Jobs that left the queue: finished, failed, cancelled or unknown |
| `stash_job_last_success_timestamp_seconds{type}` | gauge | When a job of that type last finished successfully (Unix time) |
| `stash_scenes_missing{what}` | gauge | Scenes without a `cover`, `phash`, `studio`, `performers`, `tags`, `title` or `date` |
| `stash_scenes_unorganized` | gauge | Scenes not marked organized |
| `stash_scenes_duplicated` | gauge | Scenes with an exact phash duplicate |
| `stash_scenes_by_resolution{resolution}`, `stash_scenes_by_resolution_size_bytes{resolution}` | gauge | Scenes and their size per resolution: `144p` … `1080p`, `1440p`, `4k` … `8k`, `huge` |
| `stash_scenes_by_codec{codec}`, `stash_scenes_by_codec_size_bytes{codec}` | gauge | Scenes and their size per video codec: `h264`, `hevc`, `av1`, `vp9`, …, and `other` |
| `stash_scenes_added_recently{window}`, `stash_scenes_played_recently{window}` | gauge | Scenes added, and scenes played, in the last `1d`, `7d` or `30d` |
| `stash_log_entries_total{level}` | counter | Entries in Stash's log: trace, debug, info, progress, warning, error |
| `stash_request_duration_seconds{request}` | histogram | Latency of the exporter's requests to Stash: `stats`, `version`, `jobs`, `tags`, `healthz`, `library`, `logs` |
| `stash_request_errors_total{request}` | counter | Failed requests |
| `stash_scrape_duration_seconds` | gauge | Time one collection took |
| `stash_exporter_build_info{version}` | gauge | The exporter's version |

Some notes:
- **If Stash is unreachable**, or the API key is wrong, `/metrics` still answers with `stash_up 0`, and the log says why.
- **Task durations** are recorded for jobs that finish while the exporter is running. A background task checks Stash's job queue every few seconds. Stash keeps its last 10 finished jobs available, so jobs that start and end between two checks are counted too. Counters and histograms start from zero when the exporter restarts, which `rate()` and `increase()` handle. The same goes for `stash_job_last_success_timestamp_seconds`, which only knows jobs seen since startup: query it with `max_over_time(…[30d])`, as the dashboard does.
- **Library counts** cost one batched query, which Stash answers from its database in milliseconds, but the exporter only refreshes them every `LIBRARY_SECONDS`. They don't affect `stash_up`: if that query fails, the last counts stay.
- **Log counts** start at the exporter's start and only count new entries. Stash keeps a limited buffer of recent entries, so set `JOB_POLL_SECONDS` short enough that a burst doesn't overflow it between checks; the default is fine.
- **The `stats` request** aggregates over the whole library, so its latency follows your database's speed. The other requests are cheap.
- **Per-tracker counts** need stash-qbt's **Group under parent tags** setting, so tracker tags sit under a `Tracker` parent tag. Then add `Tracker` to `TAG_PARENTS`.

## Grafana dashboard

Import [`grafana-dashboard.json`](grafana-dashboard.json) (Dashboards → New → Import) and pick your Prometheus data source. It has these rows:
- **Status:** Stash up, its version, time since the last scan and generate, jobs waiting, and errors in Stash's log today;
- **Library:** totals, growth, space by resolution and scenes by codec;
- **Health:** corrupt, unorganized, duplicate and untagged scenes, scenes missing a phash, cover or other metadata, corrupt scenes by reason, and the other tag groups;
- **Activity:** scenes added, plays and watch time per day;
- **Jobs:** the queue, what's running, time since each kind of job last succeeded, typical run times and jobs per day;
- **Stash responsiveness:** latency of the library stats query, warnings and errors in Stash's log, and failed requests.

## Upgrading from 0.1 (Python)

Every 0.1 series keeps its name, labels and meaning, so history carries over. The image keeps port 9877, the same environment variables and user ID 10001, so a key file mounted for 0.1 stays readable. The image has no shell; its healthcheck is `stash-exporter --healthcheck`. It's built for amd64 only.

## Run without Docker

```sh
cargo build --release
STASH_URL=http://localhost:9999 STASH_API_KEY=... ./target/release/stash-exporter
curl -s localhost:9877/metrics
```

## Tests

From this folder: `cargo test`. The tests cover:
- the exposition format, checked line by line;
- collection against a fake Stash, including Stash being down and the library cache;
- the job tracker, including jobs that finish between checks and a Stash restart;
- the library queries, and their fallback to one query per count if Stash rejects the batch;
- log counting;
- request timing;
- the HTTP server, its cache and the healthcheck;
- configuration.
