# recs

A personal recommendation service for Stash: a Rust service that syncs from Stash and ranks scenes, plus a thin Stash plugin (`plugins/recs`, from M3) that shows the results. The design, build order and status are in [DESIGN.md](DESIGN.md).

## Local development

Needs Rust, Docker, ffmpeg and [just](https://github.com/casey/just).

```
just dev          # Postgres + local Stash with fixture clips, then the service on 127.0.0.1:8000
just status       # sync state, mirror counts, Stash version (from /debug/sync)
just sync full    # run one sync now; add --dry-run to preview
just play 3       # record a play on the local Stash, then `just sync activity`
just seed         # 40,000 synthetic scenes, served without Stash
just check        # fmt, clippy, tests
```

## How good is it?

`recs eval` replays the last 30 days: it rolls the library back to then, ranks as of then, and checks whether what you actually watched afterwards came near the top, against naive baselines. It also shows how often what recs put on screen was tapped and finished. `--set key=value` runs it again with a parameter changed, side by side; `--days` and `-k` change the window and the "top of the list".

```
DATABASE_URL=… recs eval --set related_cowatch_weight=0
```

## Metrics

`GET /metrics` serves Prometheus metrics: sync health, ranking time, and the tap and finish rates of recommendations (counts only, nothing from the library). Import [`grafana-dashboard.json`](grafana-dashboard.json) into Grafana and pick your Prometheus data source. The metrics are listed in [DESIGN.md](DESIGN.md#metrics).

`just dev-real http://127.0.0.1:9998` syncs from a real Stash (read-only, e.g. through `kubectl port-forward`) into the local database.

## Production

[DEPLOY.md](DEPLOY.md) covers creating the `stash-recs` database, running the service next to Stash, and pointing Stash at it.

## Configuration

| Variable | Default | Notes |
|---|---|---|
| `DATABASE_URL` | | Required |
| `STASH_URL` | | Stash root URL, without `/graphql` |
| `STASH_API_KEY` | | Optional |
| `EXCLUDED_TAGS` | | Comma-separated workflow tags; `qbt:*` matches a prefix |
| `RECS_LISTEN` | `0.0.0.0:8000` | |
| `RECS_DEBUG` | `false` | Enables `/debug` routes. Never expose them. |
| `LOG_FORMAT` | `pretty` | `json` in the image |
| `RECS_SYNC_INTERVAL` | `600` | Seconds between metadata and activity syncs |
| `RECS_FULL_SYNC_INTERVAL` | `86400` | Seconds between full syncs |
| `RUST_LOG` | `info` | e.g. `info,recs=debug` |
