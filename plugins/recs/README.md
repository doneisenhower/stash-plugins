# recs

Personal recommendations inside Stash:

- **For You**, in Stash's navbar: shelves (Continue watching, Because you watched…, New this week, More with your favourite performer, Rated highly but never finished, Quick ones, Watch again; each only when it has enough to show) above a feed of unplayed scenes picked from what you've enjoyed. About 15% of the feed is deliberately "something different". If you installed Stash as an app, it opens here.
- **Up next**, a tab on every scene page, with scenes like the one you're watching. It works with Stash's own queue: **＋** makes a scene play next (tap several and they play in the order you tapped), **Queue all** adds them all to the end, and scenes already queued are hidden. **Then play** switches what follows the current scene between the list you started from (a For You shelf, say) and "Similar to this"; the list it replaces carries on after the new one, and scenes you added with **＋** stay in front. Tapping a card or **Play all** starts a new queue from there.

Every card says why it's there ("Like …", "With …", "Tagged …", "Often watched together"), and **✕** removes it, with an undo. The undo bar also offers **less of** the scene's studio, performers or most specific tags: pick any, and scenes with them sink everywhere. For You lists what you've marked ("Showing less of …"), where a tap takes it back.

**VR scenes** are left out on phones and computers, and shown in a VR headset's browser (Quest, Pico, Wolvic…) or on a computer with a headset connected. Up next from a VR scene still shows VR. A scene counts as VR if it has a VR tag ("VR", "VR 180", "Virtual Reality"…), its file is named the DeoVR/HereSphere way (`_180_sbs`, `_3dh`, `_mkx200`…), or its picture is 2:1 or square at 4K and up. To see VR everywhere, turn on **Settings → Plugins → Recs → Show VR scenes everywhere**.

The plugin is a thin shim. The [recs service](../../services/recs/) does the work: it mirrors your library, ranks scenes and remembers what you've seen. The service only ever reads from Stash.

Built mobile first: it's tested at Pixel 6a size with Stash installed as an app. On phones the For You feed shows one big card per row. Cards play a muted preview when they cross the middle of the screen, buttons are at least 44 px, and nothing floats over the content except the undo toast.

## Install

1. Run the recs service where Stash can reach it (see [services/recs/README.md](../../services/recs/README.md)).
2. Install **Recs** from this repo's plugin source.
3. If the service isn't at `http://recs:8000`, set `RECS_URL` in the Stash container's environment, for example `RECS_URL=http://recs.media.svc:8000`. This overrides the URL in `recs.yml`, so plugin updates don't reset it.
4. Reload plugins, then open any scene and pick **Up next**.

For Android, also install **Mobile Fullscreen** from the same source, which fixes Stash's rotate-to-fullscreen bugs.

## How it fits together

```
recs.js (in Stash's UI)
  → Stash GraphQL runPluginOperation(plugin_id: "recs")
    → recs-shim.sh → bin/recs-shim (one process per call; a static binary)
      → HTTP to the recs service (RECS_URL)
```

- `bin/recs-shim` is a static x86_64 binary (about 1 MB), so it runs on the official Alpine image and on glibc builds alike. It forwards only a fixed set of operations (`home`, `related`, `queue`, `play`, `enqueue`, `events`, `health`) and never touches Stash.
- Adding to Stash's queue only rewrites the page URL (`?qs=…`) and ticks the Queue tab's Continue box. It changes no Stash data. The service checks every queued scene still exists first, because Stash refuses a whole queue if one scene is missing.
- `recs.js` only renders and reports. Ranking, queues and validation all happen in the service. Seen events are batched (one call per 5 s at most), because each call starts a process.
- The `runPluginOperation` call is how plugin UIs reach their backends. It is a GraphQL mutation by name, but it changes no Stash data.

## Debugging

- In the browser console, `localStorage.recsDebug = "1"`, then reload: cards show their rank, score and score terms.
- `RECS_SHIM_DEBUG=1` in Stash's environment logs request and response bodies to Stash's log. Without it the shim logs one line per call: the op, status and time.
- From a checkout: `just shim-call related '{"scene_id": 2}'` in `services/recs` pipes one call through the shim exactly as Stash does.

## Building

`bin/` is a build output and isn't in git. `just shim` in `services/recs` builds it in Docker. The published package is built by `.github/workflows/pages.yml`, and its manifest's `# artifacts:` line tells `scripts/build_index.py` to include it.
