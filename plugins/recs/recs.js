// recs: the Stash side of the recs recommendation service (services/recs/DESIGN.md §9).
//
// This file only renders and reports. It holds no ranking, validation or queue logic:
// every decision comes from the service, through the plugin backend (recs-shim).
// Mobile first: the reference device is a Pixel 6a with Stash installed as an app.
(function () {
  "use strict";

  const api = window.PluginApi;
  if (!api) return;
  const React = api.React;
  const h = React.createElement;
  const { useState, useEffect, useRef, useCallback } = React;
  const { Nav, Tab } = api.libraries.Bootstrap;
  const { useHistory, useLocation, NavLink } = api.libraries.ReactRouterDOM;

  const PLUGIN_ID = "recs";
  const TAB_KEY = "recs-up-next-panel";
  const PAGE = 20;
  const SEEN_MS = 1000; // a card counts as seen after 1 s at least half visible
  const FLUSH_MS = 5000;
  const UNDO_MS = 5000;
  const debug = () => window.localStorage.getItem("recsDebug") === "1";

  // ------------------------------------------------------------------ backend

  const url = (path) => new URL(path, document.baseURI).toString();

  /** Runs one operation on the recs service through the plugin backend. */
  async function op(name, params) {
    const res = await fetch(url("graphql"), {
      method: "POST",
      credentials: "same-origin",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({
        query: "mutation($id: ID!, $args: Map) { runPluginOperation(plugin_id: $id, args: $args) }",
        variables: { id: PLUGIN_ID, args: Object.assign({ op: name }, params) },
      }),
    });
    const body = await res.json().catch(() => ({}));
    if (body.errors && body.errors.length) throw new Error(body.errors.map((e) => e.message).join("; "));
    const out = body.data && body.data.runPluginOperation;
    if (out && typeof out === "object" && out.error) throw new Error(out.error);
    return out;
  }

  // ------------------------------------------------------------------ events

  // Batched: each call starts a process in the Stash container, so never one per card.
  const pending = [];
  let flushTimer = null;
  function track(event) {
    pending.push(event);
    if (!flushTimer) flushTimer = setTimeout(flush, FLUSH_MS);
  }
  function flush() {
    clearTimeout(flushTimer);
    flushTimer = null;
    if (!pending.length) return Promise.resolve();
    const events = pending.splice(0, pending.length);
    return op("events", { events }).catch((e) => console.warn("recs: events not recorded:", e.message));
  }
  window.addEventListener("pagehide", flush);
  document.addEventListener("visibilitychange", () => {
    if (document.visibilityState === "hidden") flush();
  });

  // One observer for every card: "seen" means at least half visible for a second.
  const seenTimers = new WeakMap();
  const seenDone = new Set();
  const seenObserver = new IntersectionObserver(
    (entries) => {
      for (const e of entries) {
        const { queueId, position } = e.target.dataset;
        const key = `${queueId}:${position}`;
        if (e.isIntersecting && !seenDone.has(key)) {
          seenTimers.set(e.target, setTimeout(() => {
            seenDone.add(key);
            track({ type: "seen", queue_id: queueId, position: Number(position) });
          }, SEEN_MS));
        } else {
          clearTimeout(seenTimers.get(e.target));
        }
      }
    },
    { threshold: 0.5 },
  );

  // ------------------------------------------------------------------ previews

  const touch = window.matchMedia("(hover: none)").matches;
  // On touch screens, the card crossing the middle of the screen plays its preview.
  let centred = null;
  const centreObserver = new IntersectionObserver(
    (entries) => {
      for (const e of entries) {
        if (e.isIntersecting) setCentred(e.target);
        else if (centred === e.target) setCentred(null);
      }
    },
    { rootMargin: "-45% 0px -45% 0px" },
  );
  function setCentred(el) {
    if (centred === el) return;
    if (centred) centred.dispatchEvent(new CustomEvent("recs-preview", { detail: false }));
    centred = el;
    if (el) el.dispatchEvent(new CustomEvent("recs-preview", { detail: true }));
  }

  // On phones Stash moves its navbar to the bottom of the screen: keep Play all above it.
  function placeAboveNavbar() {
    const nav = document.querySelector(".top-nav");
    let covered = 0;
    if (nav) {
      const r = nav.getBoundingClientRect();
      if (r.top > window.innerHeight / 2) covered = Math.max(0, window.innerHeight - r.top);
    }
    document.documentElement.style.setProperty("--recs-bottom", `${Math.round(covered)}px`);
  }
  window.addEventListener("resize", placeAboveNavbar);

  // ------------------------------------------------------------------ UI pieces

  function duration(s) {
    if (s == null) return "";
    s = Math.round(s);
    const hh = Math.floor(s / 3600);
    const mm = Math.floor((s % 3600) / 60);
    const ss = String(s % 60).padStart(2, "0");
    return hh ? `${hh}:${String(mm).padStart(2, "0")}:${ss}` : `${mm}:${ss}`;
  }

  function Card({ item, queueId, onPlay, onDislike, onQueue }) {
    const ref = useRef(null);
    const [preview, setPreview] = useState(false);

    useEffect(() => {
      const el = ref.current;
      seenObserver.observe(el);
      const onPreview = (e) => setPreview(e.detail);
      if (touch) {
        centreObserver.observe(el);
        el.addEventListener("recs-preview", onPreview);
      }
      return () => {
        seenObserver.unobserve(el);
        clearTimeout(seenTimers.get(el));
        if (touch) {
          centreObserver.unobserve(el);
          el.removeEventListener("recs-preview", onPreview);
          if (centred === el) centred = null;
        }
      };
    }, []);

    const progress = item.resume_time && item.duration ? Math.min(100, (item.resume_time / item.duration) * 100) : 0;
    const people = [item.studio, ...(item.performers || [])].filter(Boolean).join(" · ");
    const b = item.breakdown;

    return h("li", {
      className: "recs-card" + (item.is_explore ? " recs-explore" : ""),
      ref,
      "data-queue-id": queueId,
      "data-position": item.position,
    },
      h("button", {
        type: "button",
        className: "recs-card-main",
        onClick: () => onPlay(item.position),
        onMouseEnter: touch ? undefined : () => setPreview(true),
        onMouseLeave: touch ? undefined : () => setPreview(false),
        "aria-label": `Play ${item.title || "scene"} and the scenes after it`,
      },
        h("span", { className: "recs-thumb" },
          h("img", { src: url(`scene/${item.scene_id}/screenshot`), alt: "", loading: "lazy" }),
          preview ? h("video", { src: url(`scene/${item.scene_id}/preview`), autoPlay: true, muted: true, loop: true, playsInline: true }) : null,
          item.duration ? h("span", { className: "recs-duration" }, duration(item.duration)) : null,
          progress ? h("span", { className: "recs-progress", style: { width: `${progress}%` } }) : null),
        h("span", { className: "recs-meta" },
          h("span", { className: "recs-title" }, item.title || `Scene ${item.scene_id}`),
          people ? h("span", { className: "recs-people" }, people) : null,
          item.reasons && item.reasons.length ? h("span", { className: "recs-reasons" }, item.reasons.join(" · ")) : null,
          b ? h("span", { className: "recs-debug" },
            `#${item.position + 1} · score ${b.relevance.toFixed(3)} · ` +
            b.terms.map(([k, v]) => `${k} ${v.toFixed(3)}`).join(" · ") +
            ` · sim ${b.max_sim_to_picked.toFixed(2)}`) : null)),
      onQueue
        ? h("div", { className: "recs-side" },
          h("button", {
            type: "button",
            className: "recs-add",
            onClick: () => onQueue(item),
            "aria-label": "Add to queue",
            title: "Add to queue",
          }, "+"),
          dislikeButton(item, onDislike))
        : dislikeButton(item, onDislike));
  }

  function dislikeButton(item, onDislike) {
    return h("button", {
      type: "button",
      className: "recs-dislike",
      onClick: () => onDislike(item),
      "aria-label": "Not interested",
      title: "Not interested",
    }, "✕");
  }

  // ------------------------------------------------------------------ Stash's own queue

  /**
   * Stash keeps its queue in the scene page URL: `qs=1&qs=2` (a list of scenes) or
   * `qfp=…` (a scene filter, paged). Only a list can take more scenes.
   */
  function stashQueue(location) {
    const params = new URLSearchParams(location.search);
    return {
      ids: params.getAll("qs").map(Number).filter((n) => Number.isInteger(n) && n > 0),
      filter: params.has("qfp"),
    };
  }

  /** The same scene page with a new queue. Everything else in the URL is kept, so
   * playback carries on without reloading. */
  function withQueue(location, ids) {
    const params = new URLSearchParams(location.search);
    params.delete("qs");
    for (const id of ids) params.append("qs", String(id));
    params.set("continue", "true");
    return `${location.pathname}?${params.toString()}`;
  }

  /** Stash reads `continue` only when the page opens; its Queue tab checkbox is the
   * switch after that. Turning it on changes no data, only this page's playback. */
  function ensureContinue() {
    const box = document.getElementById("continue-checkbox");
    if (box && !box.checked) box.click();
  }

  function Toast({ toast }) {
    if (!toast) return null;
    return h("div", { className: "recs-toast", role: "status" },
      h("span", null, toast.text),
      toast.action ? h("button", { type: "button", onClick: toast.action.run }, toast.action.label) : null);
  }

  /** Play, dislike with undo, and the toast: shared by every list of cards. */
  function useActions() {
    const history = useHistory();
    const location = useLocation();
    const [toast, setToast] = useState(null);
    const [starting, setStarting] = useState(false);
    const timer = useRef(null);
    useEffect(() => () => clearTimeout(timer.current), []);

    const show = (t) => {
      clearTimeout(timer.current);
      setToast(t);
      timer.current = setTimeout(() => setToast(null), UNDO_MS);
    };

    const play = async (queueId, position) => {
      if (starting) return;
      setStarting(true);
      try {
        await flush();
        const link = await op("play", { queue_id: queueId, position });
        if (link && link.url) history.push(link.url);
        else show({ text: (link && link.message) || "Nothing to play." });
      } catch (e) {
        show({ text: `Could not start playback: ${e.message}` });
      } finally {
        setStarting(false);
      }
    };

    /** `remove` and `restore` update whichever list the card is in. */
    const dislike = (item, remove, restore) => {
      remove();
      track({ type: "disliked", scene_id: item.scene_id });
      flush();
      show({
        text: "Got it: you won't see this again.",
        action: {
          label: "Undo",
          run: () => {
            restore();
            track({ type: "undisliked", scene_id: item.scene_id });
            flush();
            setToast(null);
          },
        },
      });
    };

    /** Appends queue rows to the Stash queue playing on this page, or starts one with
     * the current scene first. The service checks every scene still exists. */
    const enqueue = async (queueId, items, currentSceneId) => {
      if (!items.length) return;
      const before = location.pathname + location.search;
      const playing = stashQueue(location).ids;
      const current = playing.length ? playing : [Number(currentSceneId)];
      try {
        await flush();
        const res = await op("enqueue", { queue_id: queueId, positions: items.map((i) => i.position), current });
        if (!res || !res.scene_ids || !res.scene_ids.length) {
          show({ text: "None of these scenes exist any more." });
          return;
        }
        history.replace(withQueue(location, res.scene_ids));
        ensureContinue();
        const n = res.added;
        show({
          text: n ? `Added ${n === 1 ? "1 scene" : `${n} scenes`} to the queue` : "Already in the queue",
          action: n ? { label: "Undo", run: () => { history.replace(before); setToast(null); } } : null,
        });
      } catch (e) {
        show({ text: `Could not add to the queue: ${e.message}` });
      }
    };

    return { play, dislike, enqueue, starting, toast: h(Toast, { toast }) };
  }

  const without = (q, item) => Object.assign({}, q, { items: q.items.filter((i) => i.position !== item.position) });
  const withBack = (q, item) => Object.assign({}, q, {
    items: q.items.concat([item]).sort((a, b) => a.position - b.position),
  });

  /** A stored queue from the service, paged in as the list scrolls. */
  function useQueue(load) {
    const [queue, setQueue] = useState(null);
    const [error, setError] = useState(null);
    const [loadingMore, setLoadingMore] = useState(false);

    useEffect(() => {
      let live = true;
      setQueue(null);
      setError(null);
      load().then((q) => live && setQueue(q), (e) => live && setError(e.message));
      return () => {
        live = false;
        flush();
      };
    }, [load]);

    const more = useCallback(() => {
      if (!queue || queue.next_offset == null || loadingMore) return;
      setLoadingMore(true);
      op("queue", { queue_id: queue.queue_id, offset: queue.next_offset, limit: PAGE })
        .then((p) => setQueue((q) => Object.assign({}, q, { items: q.items.concat(p.items), next_offset: p.next_offset })))
        .catch((e) => setError(e.message))
        .finally(() => setLoadingMore(false));
    }, [queue, loadingMore]);

    return { queue, setQueue, error, more, loadingMore };
  }

  /** A vertical list (Up next) or grid (For You) with infinite scroll and Play all. */
  function QueueList({ load, emptyText, grid, extraAction, sceneId }) {
    useEffect(placeAboveNavbar, []);
    const location = useLocation();
    const { queue, setQueue, error, more, loadingMore } = useQueue(load);
    const { play, dislike, enqueue, starting, toast } = useActions();
    // On a scene page, work with Stash's queue: hide what it already holds, and offer
    // to add to it (unless it's a filter queue, which only takes whole pages).
    const stash = sceneId ? stashQueue(location) : null;
    const canQueue = !!stash && !stash.filter;
    const queued = new Set(stash ? stash.ids : []);
    const sentinel = useRef(null);

    useEffect(() => {
      if (!sentinel.current) return undefined;
      const io = new IntersectionObserver((es) => es.some((e) => e.isIntersecting) && more(), { rootMargin: "600px" });
      io.observe(sentinel.current);
      return () => io.disconnect();
    }, [more]);

    if (error && !queue) return h("div", { className: "recs-message recs-error" }, error);
    if (!queue) return h("div", { className: "recs-message" }, "Finding scenes…");
    if (!queue.items.length) return h("div", { className: "recs-message" }, emptyText);

    const onDislike = (item) => dislike(item, () => setQueue((q) => without(q, item)), () => setQueue((q) => withBack(q, item)));
    const visible = queue.items.filter((i) => !queued.has(i.scene_id));
    const hidden = queue.items.length - visible.length;
    const onQueue = canQueue ? (item) => enqueue(queue.queue_id, [item], sceneId) : null;
    return h("div", { className: "recs-queue" },
      hidden ? h("div", { className: "recs-note" }, `${hidden === 1 ? "1 scene is" : `${hidden} scenes are`} already in the queue.`) : null,
      h("ol", { className: "recs-list" + (grid ? " recs-grid" : "") },
        visible.map((item) => h(Card, {
          key: item.position, item, queueId: queue.queue_id,
          onPlay: (pos) => play(queue.queue_id, pos), onDislike, onQueue,
        }))),
      queue.next_offset != null ? h("div", { ref: sentinel, className: "recs-message" }, loadingMore ? "Loading…" : "") : null,
      h("div", { className: "recs-actions" },
        extraAction || null,
        canQueue && visible.length
          ? h("button", {
            type: "button", className: "btn btn-secondary recs-queue-all",
            onClick: () => enqueue(queue.queue_id, visible, sceneId),
            title: "Add these to the queue, after what's playing",
          }, "+ Queue all")
          : null,
        h("button", {
          type: "button", className: "btn btn-primary recs-play-all", disabled: starting,
          onClick: () => play(queue.queue_id, visible.length ? visible[0].position : 0),
          title: "Replace the queue with these",
        }, starting ? "Starting…" : "\u25B6\uFE0E Play all")),
      toast);
  }

  // ------------------------------------------------------------------ scene page: "Up next"

  function UpNext({ scene }) {
    const load = useCallback(
      () => op("related", { scene_id: Number(scene.id), limit: 100, page: PAGE, explain: debug() }),
      [scene.id],
    );
    return h("div", { className: "recs-up-next" },
      h(QueueList, {
        load, sceneId: scene.id,
        emptyText: "Nothing similar yet. Add tags, performers or a studio to this scene and it will find matches.",
      }));
  }

  api.patch.before("ScenePage.Tabs", function (props) {
    const tab = h(Nav.Item, { key: TAB_KEY }, h(Nav.Link, { eventKey: TAB_KEY }, "Up next"));
    return [Object.assign({}, props, { children: [].concat(props.children, tab) })];
  });

  api.patch.before("ScenePage.TabContent", function (props) {
    // mountOnEnter: fetched when the tab is first opened, not with every scene page.
    const pane = h(Tab.Pane, { key: TAB_KEY, eventKey: TAB_KEY, mountOnEnter: true },
      h(UpNext, { key: props.scene && props.scene.id, scene: props.scene }));
    return [Object.assign({}, props, { children: [].concat(props.children, pane) })];
  });

  // ------------------------------------------------------------------ For You page

  const HOME_PATH = "/plugins/recs";
  // Coming back to For You shows the same page until Refresh or 10 minutes pass, so
  // the back button from a scene doesn't reshuffle everything.
  const HOME_TTL_MS = 10 * 60 * 1000;
  let cachedHome = null;

  function loadHome(force) {
    if (!force && cachedHome && Date.now() - cachedHome.at < HOME_TTL_MS) return Promise.resolve(cachedHome.home);
    return op("home", { limit: 200, page: 40, shelf: PAGE, explain: debug() }).then((home) => {
      cachedHome = { at: Date.now(), home };
      return home;
    });
  }

  /** One shelf: a row that scrolls sideways, with snap points. */
  function ShelfRow({ shelf }) {
    const [queue, setQueue] = useState(shelf);
    const { play, dislike, toast } = useActions();
    useEffect(() => setQueue(shelf), [shelf]);
    if (!queue.items.length) return null;
    const onDislike = (item) => dislike(item, () => setQueue((q) => without(q, item)), () => setQueue((q) => withBack(q, item)));
    return h("section", { className: "recs-shelf" },
      h("div", { className: "recs-shelf-head" },
        h("h2", { className: "recs-shelf-title" }, queue.title),
        h("button", { type: "button", className: "btn btn-link recs-shelf-play", onClick: () => play(queue.queue_id, 0) }, "Play all")),
      h("ol", { className: "recs-list recs-row" },
        queue.items.map((item) => h(Card, {
          key: item.position, item, queueId: queue.queue_id,
          onPlay: (pos) => play(queue.queue_id, pos), onDislike,
        }))),
      toast);
  }

  function ForYou() {
    const [home, setHome] = useState(null);
    const [error, setError] = useState(null);
    const [busy, setBusy] = useState(false);

    const fetchHome = useCallback((force) => {
      setBusy(true);
      setError(null);
      return flush()
        .then(() => loadHome(force))
        .then(setHome, (e) => setError(e.message))
        .finally(() => setBusy(false));
    }, []);
    useEffect(() => { fetchHome(false); }, [fetchHome]);

    const refresh = () => {
      window.scrollTo({ top: 0 });
      fetchHome(true);
    };
    // The feed list takes its first page from the home response; the queue key makes
    // it start over after a refresh.
    const loadFeed = useCallback(() => Promise.resolve(home && home.feed), [home]);
    const refreshButton = h("button", {
      type: "button", className: "btn btn-secondary recs-refresh", disabled: busy, onClick: refresh,
      "aria-label": "Refresh recommendations",
    }, busy ? "…" : "↻︎ Refresh");

    let body;
    if (error && !home) body = h("div", { className: "recs-message recs-error" }, error);
    else if (!home) body = h("div", { className: "recs-message" }, "Finding scenes…");
    else {
      body = h(React.Fragment, null,
        home.shelves.map((s) => h(ShelfRow, { key: s.queue_id, shelf: s })),
        h("section", { className: "recs-feed" },
          h("h2", { className: "recs-shelf-title" }, home.feed.title || "For You"),
          h(QueueList, {
            key: home.feed.queue_id, load: loadFeed, grid: true, extraAction: refreshButton,
            emptyText: "Nothing to recommend yet. Play a few scenes and come back.",
          })));
    }
    return h("div", { className: "recs-page" }, body);
  }

  api.register.route(HOME_PATH, ForYou);

  // ------------------------------------------------------------------ navigation

  const { FontAwesomeIcon } = api.libraries.ReactFontAwesome || {};
  const solid = api.libraries.FontAwesomeSolid || {};
  const navIcon = solid.faWandMagicSparkles || solid.faStar;

  /**
   * In the installed app, launching at "/" opens For You instead, once per launch.
   * Stash's own manifest is left alone.
   */
  function LaunchRedirect() {
    const history = useHistory();
    useEffect(() => {
      const standalone = window.matchMedia("(display-mode: standalone)").matches;
      if (!standalone || sessionStorage.getItem("recsLaunched")) return;
      sessionStorage.setItem("recsLaunched", "1");
      if (history.location.pathname === "/") history.replace(HOME_PATH);
    }, []);
    return null;
  }

  api.patch.before("MainNavBar.MenuItems", function (props) {
    const item = h(Nav.Link, {
      key: "recs-for-you", eventKey: HOME_PATH, as: "div", className: "col-4 col-sm-3 col-md-2 col-lg-auto",
    },
      h(NavLink, {
        to: HOME_PATH, activeClassName: "active",
        className: "btn btn-primary minimal p-4 p-xl-2 d-flex d-xl-inline-block flex-column justify-content-between align-items-center",
      },
        FontAwesomeIcon && navIcon ? h(FontAwesomeIcon, { icon: navIcon, className: "fa-icon nav-menu-icon d-block d-xl-inline mb-2 mb-xl-0" }) : null,
        h("span", null, "For You")));
    return [Object.assign({}, props, { children: [h(LaunchRedirect, { key: "recs-launch" }), item].concat(props.children) })];
  });
})();
