# haven

The Stash side of [Haven](https://github.com/doneisenhower/haven), a VLM tagging service that runs on the GPU host. This plugin only hands scenes to the service and shows its status. The service decodes the videos, asks the model, and writes markers and scene tags back to Stash itself. No ML dependencies run in Stash.

## Setup

1. Install **haven** from this plugin source.
2. In its settings, set:
   - the **Haven service URL**, as Stash reaches it, e.g. `http://haven:8080`;
   - the **API token**: the service's `HAVEN_API_TOKEN`.

## Tasks

| Task | What it does |
|---|---|
| **Send scenes tagged Haven_Queue** | Bulk-tag the scenes you want with `Haven_Queue`, then run this. It sends them at high priority and swaps `Haven_Queue` for `Haven_Queued`. |
| **Send all scenes not yet done** | Backfill: sends every scene without `Haven_Done` or `Haven_Queued`. It's safe to run again; already sent scenes are skipped. |
| **Re-run outdated scenes** | Asks the service to queue scenes tagged with an older model, prompt or fusion version. |
| **Show service status** | Logs the queue by state, the decoder, the requests in flight, and the answer parse rate. |

With **Queue new scenes automatically** on, a hook sends each newly scanned scene as well.

## Status tags

`Haven_Queue` (yours) → `Haven_Queued` (set by this plugin) → `Haven_Done` or `Haven_Failed` (set by the service).

The service also tags every marker it creates with `Haven`. It only ever replaces its own markers and tags, never ones you added or edited.

## Tests

From this folder: `python3 -m unittest discover tests`. The tests run against a fake Stash and a fake Haven service.
