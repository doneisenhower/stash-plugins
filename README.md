# stash-plugins

Plugins for [Stash](https://github.com/stashapp/stash), published as a plugin source that Stash can install from and update.

| Plugin | What it does |
|---|---|
| [stash-qbt](plugins/stash_qbt/) | Tags scenes with tracker, category and tags from qBittorrent, and adds the torrent's comment URL |
| [media-health](plugins/media_health/) | Finds corrupt video files and tags them for review. Repairs them with a qBittorrent recheck, or deletes them along with their torrent data |
| [mobile-fullscreen](plugins/mobile_fullscreen/) | Fixes fullscreen in Stash's video player on Android phones: rotate to enter and leave fullscreen, and the fullscreen button no longer traps the screen in landscape |
| [player-gestures](plugins/player_gestures/) | VLC-style touch gestures for the video player: swipe for volume and seeking, double-tap to skip, hold for 2× speed |
| [recs](plugins/recs/) | Personal recommendations: an "Up next" tab on scene pages that plays as a queue. Needs the [recs service](services/recs/) |

## Install

1. In Stash, go to **Settings → Plugins → Available Plugins → Add Source**.
2. Fill in:
   - **Name**: anything, e.g. `stash-plugins`
   - **Source URL**: `https://doneisenhower.github.io/stash-plugins/index.yml`
   - **Local path**: a folder name under your plugins directory, e.g. `stash-plugins`
3. Expand the new source, tick the plugins you want, and click **Install**.

Updates appear in **Settings → Plugins → Installed Plugins**, with **Check for updates**.

The same URL without `index.yml` (https://doneisenhower.github.io/stash-plugins/) is a page listing the plugins.

## Prometheus exporter

[stash-exporter](exporters/stash_exporter/) isn't a plugin. It's a small companion container that serves `/metrics` for Prometheus: library stats and health, corrupt and tracker tag counts, Stash's job queue, task durations, log errors and API latency. It's a single Rust binary and comes with a Grafana dashboard.

```
docker pull ghcr.io/doneisenhower/stash-exporter:latest
```

## Adding a plugin

1. Create `plugins/<plugin_id>/<plugin_id>.yml`, plus whatever files the plugin needs. Stash uses the manifest's file name as the plugin ID, so that file name must be unique across the repo.
2. Put tests in `plugins/<plugin_id>/tests/`. CI runs them on every Python version it covers. Tests are left out of the package Stash installs.
3. Optional manifest comments, following the CommunityScripts conventions:
   - `#pkgignore` leaves the plugin out of the published source.
   - `# requires: other_id` installs another plugin from this source first.

Every push to `main` rebuilds and publishes the source to GitHub Pages. A plugin's version is the manifest's `version:` plus the last commit that changed its folder, so any change there shows up in Stash as an update.

To build it locally:

```
python3 scripts/build_index.py _site
```
