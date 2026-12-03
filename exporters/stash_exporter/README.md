# stash-exporter

A Prometheus exporter for [Stash](https://github.com/stashapp/stash). It reads Stash's GraphQL API and serves `/metrics`:

- **Library:** scenes, size, duration, images, galleries, performers, studios, groups, tags and play counts.
- **Tags:** scene counts for the child tags of chosen parent tags, such as media-health's `Corrupt` reasons or stash-qbt's `Tracker` tags.
- **Jobs:** the queue by status, the running job's progress and age, and how long each kind of task took to finish.
- **Stash API performance:** latency histograms per request, and error counts.

It runs as its own container, because Stash plugins can't add HTTP endpoints to Stash. It only uses the Python standard library.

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
| `JOB_POLL_SECONDS` | `5` | How often to check Stash's job queue for task durations; `0` turns that off |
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
| `stash_request_duration_seconds{request}` | histogram | Latency of the exporter's requests to Stash: `stats`, `version`, `jobs`, `tags`, `healthz` |
| `stash_request_errors_total{request}` | counter | Failed requests |
| `stash_scrape_duration_seconds` | gauge | Time one collection took |
| `stash_exporter_build_info{version}` | gauge | The exporter's version |

Some notes:
- **If Stash is unreachable**, or the API key is wrong, `/metrics` still answers with `stash_up 0`, and the log says why.
- **Task durations** are recorded for jobs that finish while the exporter is running. A background thread checks Stash's job queue every few seconds. Stash keeps its last 10 finished jobs available, so jobs that start and end between two checks are counted too. Counters and histograms start from zero when the exporter restarts, which `rate()` and `increase()` handle.
- **The `stats` request** aggregates over the whole library, so its latency follows your database's speed. The other requests are cheap.
- **Per-tracker counts** need stash-qbt's **Group under parent tags** setting, so tracker tags sit under a `Tracker` parent tag. Then add `Tracker` to `TAG_PARENTS`.

## Grafana dashboard

Import [`grafana-dashboard.json`](grafana-dashboard.json) (Dashboards → New → Import) and pick your Prometheus data source. It has these rows:
- an overview;
- library growth;
- corrupt scenes by reason;
- jobs: the queue, the running job's progress, the oldest running job, average duration by type, and jobs finished per day;
- Stash API latency: p50 and p95 per request, plus errors;
- the Stash container's CPU, memory and disk I/O;
- a table of the other tag groups.

The **container row** uses cAdvisor metrics, so it shows "No data" unless Prometheus scrapes cAdvisor. Set the dashboard's `container` variable to your Stash container's name. A minimal cAdvisor service:

```yaml
  cadvisor:
    image: gcr.io/cadvisor/cadvisor:latest
    restart: unless-stopped
    privileged: true
    volumes:
      - /:/rootfs:ro
      - /var/run:/var/run:ro
      - /sys:/sys:ro
      - /var/lib/docker/:/var/lib/docker:ro
```

Then scrape it, for example with the target `cadvisor:8080`.

## Run without Docker

```sh
STASH_URL=http://localhost:9999 STASH_API_KEY=... python3 stash_exporter.py
curl -s localhost:9877/metrics
```

It needs Python 3.8 or newer.

## Tests

From this folder: `python3 -m unittest discover tests`. The tests cover:
- the exposition format, checked line by line;
- collection against a fake Stash;
- the job tracker, including jobs that finish between checks and a Stash restart;
- request timing;
- the HTTP server and its cache;
- configuration.
