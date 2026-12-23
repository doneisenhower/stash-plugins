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
  const LESS_OF_MS = 10000; // the dislike toast stays longer when it offers choices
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

  // ------------------------------------------------------------------ settings and VR

  /** This plugin's settings from Stash, read once. */
  let settingsOnce = null;
  function settings() {
    if (!settingsOnce) {
      settingsOnce = fetch(url("graphql"), {
        method: "POST",
        credentials: "same-origin",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ query: `{ configuration { plugins(include: ["${PLUGIN_ID}"]) } }` }),
      })
        .then((r) => r.json())
        .then((d) => (d && d.data && d.data.configuration.plugins && d.data.configuration.plugins[PLUGIN_ID]) || {})
        .catch(() => ({}));
    }
    return settingsOnce;
  }

  // Headset browsers. Phones and computers get VR scenes left out, unless the
  // "Show VR scenes everywhere" setting is on.
  const VR_BROWSER = /OculusBrowser|Quest|Pico|Wolvic|Firefox Reality|Vive|VRBrowser/i;
  let hideVrOnce = null;
  function hideVr() {
    if (!hideVrOnce) {
      hideVrOnce = (async () => {
        const st = await settings();
        if (st.showVrEverywhere === true || VR_BROWSER.test(navigator.userAgent)) return false;
        // A computer with a headset runtime (PC VR) counts as a headset; phones never do.
        const phone = /Android|iPhone|iPad|Mobile/i.test(navigator.userAgent);
        if (!phone && navigator.xr && navigator.xr.isSessionSupported) {
          try {
            if (await navigator.xr.isSessionSupported("immersive-vr")) return false;
          } catch (e) { /* no WebXR: not a headset */ }
        }
        return true;
      })();
    }
    return hideVrOnce;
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
  // On touch screens, the card nearest the middle of the screen plays its preview.
  // The observer only narrows the field to cards near the middle; which one plays is
  // decided by where they actually are. Shelf rows show the next card peeking in from
  // the side, and the observer can't tell a card in full view from one barely showing.
  const PREVIEW_SETTLE_MS = 150; // don't start previews for cards flying past
  const PEEK_MAX = 0.6; // a card less visible than this across is only peeking in
  const candidates = new Set();
  let centred = null;
  let pickFrame = 0;
  let settleTimer = null;
  const centreObserver = new IntersectionObserver(
    (entries) => {
      for (const e of entries) {
        if (e.isIntersecting) candidates.add(e.target);
        else candidates.delete(e.target);
      }
      schedulePick();
    },
    { rootMargin: "-30% 0px -30% 0px" },
  );
  // Swiping a shelf sideways, or scrolling with two cards near the middle, changes the
  // pick without crossing the observer's lines.
  document.addEventListener("scroll", () => {
    if (candidates.size) schedulePick();
  }, { capture: true, passive: true });

  function schedulePick() {
    if (!pickFrame) pickFrame = requestAnimationFrame(pick);
  }

  /** The candidate nearest the middle of the visible screen, skipping peeking cards. */
  function pick() {
    pickFrame = 0;
    const covered = parseFloat(getComputedStyle(document.documentElement).getPropertyValue("--recs-bottom")) || 0;
    const midY = (window.innerHeight - covered) / 2;
    const midX = window.innerWidth / 2;
    let best = null;
    let bestScore = Infinity;
    for (const el of candidates) {
      if (!el.isConnected) {
        candidates.delete(el);
        continue;
      }
      const r = el.getBoundingClientRect();
      if (!r.width || !r.height) continue;
      const row = el.closest(".recs-row");
      const clip = row ? row.getBoundingClientRect() : { left: 0, right: window.innerWidth };
      const left = Math.max(r.left, clip.left, 0);
      const right = Math.min(r.right, clip.right, window.innerWidth);
      if ((right - left) / r.width < PEEK_MAX) continue;
      // Up and down first; across only settles a row with several cards in full view.
      const score = Math.abs((r.top + r.bottom) / 2 - midY) + Math.abs((left + right) / 2 - midX) / 1000;
      if (score < bestScore) {
        bestScore = score;
        best = el;
      }
    }
    clearTimeout(settleTimer);
    if (best === centred) return;
    if (centred) setPreviewing(centred, false); // stop at once
    centred = null;
    if (best) settleTimer = setTimeout(() => {
      centred = best;
      setPreviewing(best, true);
    }, PREVIEW_SETTLE_MS);
  }

  function setPreviewing(el, on) {
    el.dispatchEvent(new CustomEvent("recs-preview", { detail: on }));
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

  function ordinal(n) {
    const tens = n % 100;
    const suffix = tens >= 11 && tens <= 13 ? "th" : ["th", "st", "nd", "rd"][n % 10] || "th";
    return `${n}${suffix}`;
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
          candidates.delete(el);
          el.removeEventListener("recs-preview", onPreview);
          if (centred === el) centred = null;
          schedulePick();
        }
      };
    }, []);

    const progress = item.resume_time && item.duration ? Math.min(100, (item.resume_time / item.duration) * 100) : 0;
    const people = [item.studio, ...(item.performers || [])].filter(Boolean).join(" · ");
    const b = item.breakdown;
    const play = () => onPlay(item.position);
    const hover = touch ? {} : { onMouseEnter: () => setPreview(true), onMouseLeave: () => setPreview(false) };

    return h("li", {
      className: "recs-card" + (item.is_explore ? " recs-explore" : "") + (preview ? " recs-previewing" : ""),
      ref,
      "data-queue-id": queueId,
      "data-position": item.position,
    },
      h("button", Object.assign({
        type: "button",
        className: "recs-thumb",
        onClick: play,
        "aria-label": `Play ${item.title || "scene"} and the scenes after it`,
      }, hover),
        h("img", { src: url(`scene/${item.scene_id}/screenshot`), alt: "", loading: "lazy" }),
        preview ? h("video", { src: url(`scene/${item.scene_id}/preview`), autoPlay: true, muted: true, loop: true, playsInline: true }) : null,
        item.duration ? h("span", { className: "recs-duration" }, duration(item.duration)) : null,
        progress ? h("span", { className: "recs-progress" }, h("span", { style: { width: `${progress}%` } })) : null),
      h("div", { className: "recs-body" },
        // The same action as the thumbnail, for a bigger target; screen readers use the thumbnail's.
        h("button", Object.assign({ type: "button", className: "recs-meta", onClick: play, tabIndex: -1, "aria-hidden": "true" }, hover),
          h("span", { className: "recs-title" }, item.title || `Scene ${item.scene_id}`),
          people ? h("span", { className: "recs-people" }, people) : null,
          item.reasons && item.reasons.length
            ? h("span", { className: "recs-reasons" }, item.reasons.slice(0, 2).map((r, k) => h("span", { key: k, className: "recs-chip" }, r)))
            : null,
          b ? h("span", { className: "recs-debug" },
            `#${item.position + 1} · score ${b.relevance.toFixed(3)} · ` +
            b.terms.map(([k, v]) => `${k} ${v.toFixed(3)}`).join(" · ") +
            ` · sim ${b.max_sim_to_picked.toFixed(2)}`) : null),
        h("div", { className: "recs-card-actions" },
          onQueue ? h("button", {
            type: "button", className: "recs-icon-btn recs-add", onClick: () => onQueue(item),
            "aria-label": "Play next", title: "Play next",
          }, "+") : null,
          h("button", {
            type: "button", className: "recs-icon-btn recs-dislike", onClick: () => onDislike(item),
            "aria-label": "Not interested", title: "Not interested",
          }, "✕"))));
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

  /** Where the playing scene is in Stash's queue, for `enqueue`: the queue (or the scene
   * alone, to start one) and the scene's index in it. */
  function playingIn(location, sceneId) {
    const ids = stashQueue(location).ids;
    const id = Number(sceneId);
    if (!ids.length) return { current: [id], index: 0 };
    const i = ids.indexOf(id);
    return { current: ids, index: i >= 0 ? i : null };
  }

  const fromSession = (key, fallback) => {
    try {
      return JSON.parse(sessionStorage.getItem(key)) || fallback;
    } catch (e) {
      return fallback;
    }
  };
  const toSession = (key, value) => sessionStorage.setItem(key, JSON.stringify(value));

  // Scenes queued with ＋ this session. The service lines each new one up behind those
  // still waiting right after the playing scene, so they play in the order queued.
  const PICKED_KEY = "recsPicked";
  const picked = () => fromSession(PICKED_KEY, []);
  const setPicked = (ids) => toSession(PICKED_KEY, ids.slice(-200));

  // Which recs list feeds the queue after the playing scene ("active"), and the one it
  // replaced ("other"), so Up next can switch between them. Each is
  // {key, queueId, label, ids}; `ids` is the Stash queue it was put in.
  const FEEDS_KEY = "recsFeeds";
  const feeds = () => fromSession(FEEDS_KEY, { active: null, other: null });
  const setFeeds = (f) => toSession(FEEDS_KEY, f);
  /** A feed belongs to the queue playing now if any of its scenes are still in it. */
  const feedLive = (feed, ids) => !!feed && Array.isArray(feed.ids) && feed.ids.some((id) => ids.includes(id));

  /** Stash reads `continue` only when the page opens; its Queue tab checkbox is the
   * switch after that. Turning it on changes no data, only this page's playback. */
  function ensureContinue() {
    const box = document.getElementById("continue-checkbox");
    if (box && !box.checked) box.click();
  }

  // ------------------------------------------------------------------ "less of this"

  const LESS_OF_LABEL = { studio: (n) => `From ${n}`, performer: (n) => `With ${n}`, tag: (n) => n };
  const lessOfKey = (c) => `${c.kind}:${c.name}`;

  /** What a dislike can also push down: the studio, two performers, three specific tags. */
  function lessOfChoices(item) {
    const out = [];
    if (item.studio) out.push({ kind: "studio", name: item.studio });
    (item.performers || []).slice(0, 2).forEach((name) => out.push({ kind: "performer", name }));
    (item.tags || []).slice(0, 3).forEach((name) => out.push({ kind: "tag", name }));
    return out;
  }

  /** Marks or unmarks one choice. For You is rebuilt on the next visit. */
  function setLessOf(choice, on) {
    track({ type: on ? "less_of" : "undo_less_of", kind: choice.kind, name: choice.name });
    cachedHome = null;
    return flush();
  }

  function Toast({ toast }) {
    if (!toast) return null;
    const chips = toast.chips || [];
    return h("div", { className: "recs-toast" + (chips.length ? " recs-toast-choices" : ""), role: "status" },
      h("div", { className: "recs-toast-row" },
        h("span", null, toast.text),
        toast.action ? h("button", { type: "button", onClick: toast.action.run }, toast.action.label) : null),
      chips.length ? h("div", { className: "recs-toast-chips" },
        chips.map((c) => {
          const on = toast.picked.has(lessOfKey(c));
          return h("button", {
            key: lessOfKey(c), type: "button", className: "recs-choice", "aria-pressed": on ? "true" : "false",
            onClick: () => toast.toggle(c),
          }, (on ? "✓ " : "") + LESS_OF_LABEL[c.kind](c.name));
        })) : null);
  }

  /** Play, dislike with undo, and the toast: shared by every list of cards. */
  function useActions() {
    const history = useHistory();
    const location = useLocation();
    const [toast, setToast] = useState(null);
    const [starting, setStarting] = useState(false);
    const timer = useRef(null);
    useEffect(() => () => clearTimeout(timer.current), []);

    const show = (t, ms) => {
      clearTimeout(timer.current);
      setToast(t);
      timer.current = setTimeout(() => setToast(null), ms || UNDO_MS);
    };

    /** `feed` ({key, label}) names the list, so Up next can offer to switch back to it. */
    const play = async (queueId, position, feed) => {
      if (starting) return;
      setStarting(true);
      try {
        await flush();
        const link = await op("play", { queue_id: queueId, position });
        if (link && link.url) {
          if (feed) {
            const ids = new URL(link.url, document.baseURI).searchParams.getAll("qs").map(Number);
            setFeeds({ active: Object.assign({}, feed, { queueId, ids }), other: null });
          }
          history.push(link.url);
        } else show({ text: (link && link.message) || "Nothing to play." });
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
      const chips = lessOfChoices(item);
      const picked = new Set();
      const t = {
        text: chips.length ? "Hidden. Show less of:" : "Got it: you won't see this again.",
        chips,
        picked,
        toggle: (c) => {
          const on = !picked.has(lessOfKey(c));
          if (on) picked.add(lessOfKey(c));
          else picked.delete(lessOfKey(c));
          setLessOf(c, on);
          show(Object.assign({}, t), LESS_OF_MS); // re-render, and keep it up
        },
        action: {
          label: "Undo",
          run: () => {
            restore();
            track({ type: "undisliked", scene_id: item.scene_id });
            chips.filter((c) => picked.has(lessOfKey(c))).forEach((c) => setLessOf(c, false));
            flush();
            setToast(null);
          },
        },
      };
      show(t, chips.length ? LESS_OF_MS : UNDO_MS);
    };

    /** Adds queue rows to the Stash queue playing on this page, or starts one with the
     * current scene first. `next`: they play next, after anything else queued that way;
     * otherwise at the end. The service places them and checks every scene still exists. */
    const enqueue = async (queueId, items, currentSceneId, next) => {
      if (!items.length) return;
      const before = location.pathname + location.search;
      const pickedBefore = picked();
      const where = playingIn(location, currentSceneId);
      try {
        await flush();
        const res = await op("enqueue", Object.assign({
          queue_id: queueId, positions: items.map((i) => i.position),
          picked: pickedBefore, place: next ? "next" : "end",
        }, where));
        if (!res || !res.scene_ids || !res.scene_ids.length) {
          show({ text: "None of these scenes exist any more." });
          return;
        }
        history.replace(withQueue(location, res.scene_ids));
        ensureContinue();
        const undo = { label: "Undo", run: () => { history.replace(before); setPicked(pickedBefore); setToast(null); } };
        if (next) {
          const ids = items.map((i) => i.scene_id);
          setPicked(pickedBefore.filter((id) => !ids.includes(id)).concat(ids));
          const n = res.plays_in;
          show({
            text: n === 1 ? "Playing next" : n ? `Plays ${ordinal(n)} in the queue` : "Already in the queue",
            action: n ? undo : null,
          });
          return;
        }
        const n = res.added;
        show({
          text: n ? `Added ${n === 1 ? "1 scene" : `${n} scenes`} to the end of the queue` : "Already in the queue",
          action: n ? undo : null,
        });
      } catch (e) {
        show({ text: `Could not add to the queue: ${e.message}` });
      }
    };

    /** Makes `target` ({key, queueId, label}) what plays after the current scene and
     * anything queued with ＋. The list that was there carries on after it. */
    const switchTo = async (target, currentSceneId) => {
      const before = location.pathname + location.search;
      const feedsBefore = feeds();
      const where = playingIn(location, currentSceneId);
      try {
        await flush();
        const res = await op("enqueue", Object.assign({
          queue_id: target.queueId, rest: true, picked: picked(), place: "next",
        }, where));
        if (!res || !res.scene_ids || !res.scene_ids.length) {
          show({ text: "None of these scenes exist any more." });
          return;
        }
        const was = [feedsBefore.active, feedsBefore.other]
          .find((f) => feedLive(f, where.current) && f.key !== target.key) || null;
        setFeeds({ active: Object.assign({}, target, { ids: res.scene_ids }), other: was });
        history.replace(withQueue(location, res.scene_ids));
        ensureContinue();
        show({
          text: `Up next: ${target.label}`,
          action: { label: "Undo", run: () => { history.replace(before); setFeeds(feedsBefore); setToast(null); } },
        });
      } catch (e) {
        show({ text: `Could not change what plays next: ${e.message}` });
      }
    };

    return { play, dislike, enqueue, switchTo, starting, toast: h(Toast, { toast }) };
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

  /** A list (Up next) or grid (For You) with infinite scroll, under a header with its actions. */
  /** `feedLabel` names this list if it ends up feeding the queue ("Similar to X"). */
  function QueueList({ load, emptyText, grid, title, sceneId, feedLabel }) {
    useEffect(placeAboveNavbar, []);
    const location = useLocation();
    const { queue, setQueue, error, more, loadingMore } = useQueue(load);
    const { play, dislike, enqueue, switchTo, starting, toast } = useActions();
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

    const head = (actions, note) => h("div", { className: "recs-section-head" },
      h("div", { className: "recs-section-titles" },
        title ? h("h2", { className: "recs-section-title" }, title) : null,
        note ? h("div", { className: "recs-section-note" }, note) : null),
      actions ? h("div", { className: "recs-section-actions" }, actions) : null);

    if (error && !queue) return h("div", null, head(), h("div", { className: "recs-message recs-error" }, error));
    if (!queue) return h("div", null, head(), h(Skeleton, { grid }));
    if (!queue.items.length) return h("div", null, head(), h("div", { className: "recs-message" }, emptyText));

    const onDislike = (item) => dislike(item, () => setQueue((q) => without(q, item)), () => setQueue((q) => withBack(q, item)));
    const feed = { key: sceneId ? `similar:${sceneId}` : `q:${queue.queue_id}`, label: feedLabel || title || "Recommendations" };
    const onPlay = (pos) => play(queue.queue_id, pos, feed);

    // On a scene page: which list plays after this scene, this one or the one before.
    let then = null;
    let feeding = false;
    if (canQueue) {
      const f = feeds();
      const mine = Object.assign({ queueId: queue.queue_id }, feed);
      feeding = feedLive(f.active, stash.ids) && f.active.key === mine.key;
      const other = [f.active, f.other].find((x) => feedLive(x, stash.ids) && x.key !== mine.key) || null;
      const option = (target, on, label, fixed) => h("button", {
        type: "button", className: "recs-seg-btn" + (fixed ? " recs-seg-fixed" : ""), "aria-pressed": on ? "true" : "false",
        onClick: on ? undefined : () => switchTo(target, sceneId), title: target.label,
      }, label);
      then = h("div", { className: "recs-then" },
        h("span", { className: "recs-then-label" }, "Then play"),
        h("div", { className: "recs-seg", role: "group", "aria-label": "What plays after this scene" },
          other ? option(other, other === f.active, other.label) : null,
          option(mine, feeding, "Similar to this", true)));
    }

    // Scenes already queued are hidden, unless this list is what the queue is playing:
    // then ＋ still moves one up to play next.
    const visible = feeding ? queue.items : queue.items.filter((i) => !queued.has(i.scene_id));
    const hidden = queue.items.length - visible.length;
    const onQueue = canQueue ? (item) => enqueue(queue.queue_id, [item], sceneId, true) : null;
    const actions = h(React.Fragment, null,
      canQueue && visible.length
        ? h("button", {
          type: "button", className: "recs-pill recs-queue-all",
          onClick: () => enqueue(queue.queue_id, visible, sceneId, false),
          title: "Add these to the end of the queue",
        }, "+ Queue all")
        : null,
      h("button", {
        type: "button", className: "recs-pill recs-pill-primary recs-play-all", disabled: starting,
        onClick: () => onPlay(visible.length ? visible[0].position : 0),
        title: canQueue ? "Replace the queue with these" : "Play these in order",
      }, starting ? "Starting…" : "▶︎ Play all"));
    const note = hidden ? `${hidden === 1 ? "1 scene is" : `${hidden} scenes are`} already in the queue` : null;
    return h("div", { className: "recs-queue" },
      head(actions, note),
      then,
      h("ol", { className: "recs-list" + (grid ? " recs-grid" : "") },
        visible.map((item) => h(Card, {
          key: item.position, item, queueId: queue.queue_id,
          onPlay, onDislike, onQueue,
        }))),
      queue.next_offset != null ? h("div", { ref: sentinel, className: "recs-message" }, loadingMore ? "Loading…" : "") : null,
      toast);
  }

  /** Placeholder cards while the first page loads, so the layout doesn't jump. */
  function Skeleton({ grid, row }) {
    const n = row ? 3 : grid ? 4 : 5;
    return h("ol", { className: "recs-list recs-skeleton" + (grid ? " recs-grid" : "") + (row ? " recs-row" : ""), "aria-hidden": "true" },
      Array.from({ length: n }, (_, k) => h("li", { key: k, className: "recs-card" },
        h("span", { className: "recs-thumb" }),
        h("div", { className: "recs-body" }, h("span", { className: "recs-meta" },
          h("span", { className: "recs-bar recs-bar-wide" }), h("span", { className: "recs-bar" }))))));
  }

  // ------------------------------------------------------------------ scene page: "Up next"

  /** What Stash shows for a scene: its title, or else its file name. */
  function sceneName(scene) {
    const path = scene.files && scene.files[0] && scene.files[0].path;
    return scene.title || (path ? path.split(/[\\/]/).pop() : `scene ${scene.id}`);
  }

  function UpNext({ scene }) {
    const load = useCallback(
      () => hideVr().then((hide) => op("related", { scene_id: Number(scene.id), limit: 100, page: PAGE, explain: debug(), hide_vr: hide })),
      [scene.id],
    );
    return h("div", { className: "recs-up-next" },
      h(QueueList, {
        load, sceneId: scene.id, title: "Similar scenes",
        feedLabel: `Similar to ${sceneName(scene)}`,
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
    return hideVr()
      .then((hide) => op("home", { limit: 200, page: 24, shelf: 12, explain: debug(), hide_vr: hide }))
      .then((home) => {
        cachedHome = { at: Date.now(), home };
        return home;
      });
  }

  /** "Because you watched X" and "More with X": a small kicker line, then X. */
  function shelfTitle(shelf) {
    const m = /^(Because you watched|More with) (.+)$/.exec(shelf.title);
    if (!m || (shelf.surface !== "because" && shelf.surface !== "performer")) {
      return h("h2", { className: "recs-section-title" }, shelf.title);
    }
    return h("h2", { className: "recs-section-title" },
      h("span", { className: "recs-kicker" }, m[1]), m[2]);
  }

  /** "Showing less of N": what was marked, each with a way to take it back. */
  function LessOfList({ reloadKey, onChange }) {
    const [items, setItems] = useState([]);
    useEffect(() => {
      let live = true;
      op("less_of").then((r) => live && setItems((r && r.items) || []), () => {});
      return () => { live = false; };
    }, [reloadKey]);
    if (!items.length) return null;
    const remove = (c) => {
      setItems((xs) => xs.filter((x) => lessOfKey(x) !== lessOfKey(c)));
      setLessOf(c, false).then(onChange);
    };
    return h("details", { className: "recs-less-of" },
      h("summary", null, `Showing less of ${items.length === 1 ? "1 thing" : `${items.length} things`}`),
      h("div", { className: "recs-toast-chips" },
        items.map((c) => h("button", {
          key: lessOfKey(c), type: "button", className: "recs-choice", "aria-pressed": "true",
          "aria-label": `Stop showing less: ${LESS_OF_LABEL[c.kind](c.name)}`, onClick: () => remove(c),
        }, LESS_OF_LABEL[c.kind](c.name), h("span", { className: "recs-choice-x", "aria-hidden": "true" }, " ✕")))));
  }

  /** One shelf: a row that scrolls sideways, with snap points. */
  function ShelfRow({ shelf }) {
    const [queue, setQueue] = useState(shelf);
    const { play, dislike, toast } = useActions();
    useEffect(() => setQueue(shelf), [shelf]);
    if (!queue.items.length) return null;
    const onDislike = (item) => dislike(item, () => setQueue((q) => without(q, item)), () => setQueue((q) => withBack(q, item)));
    const feed = { key: `q:${queue.queue_id}`, label: `For You · ${queue.title}` };
    const onPlay = (pos) => play(queue.queue_id, pos, feed);
    return h("section", { className: `recs-shelf recs-shelf-${queue.surface}` },
      h("div", { className: "recs-section-head" },
        h("div", { className: "recs-section-titles" }, shelfTitle(queue)),
        h("div", { className: "recs-section-actions" },
          h("button", { type: "button", className: "recs-pill", onClick: () => onPlay(0) }, "▶︎ Play all"))),
      h("ol", { className: "recs-list recs-row" },
        queue.items.map((item) => h(Card, {
          key: item.position, item, queueId: queue.queue_id,
          onPlay, onDislike,
        }))),
      toast);
  }

  function greeting() {
    const hr = new Date().getHours();
    return hr < 5 ? "Up late?" : hr < 12 ? "Good morning" : hr < 18 ? "Good afternoon" : "Good evening";
  }

  function ForYou() {
    useEffect(placeAboveNavbar, []);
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
      window.scrollTo({ top: 0, behavior: "smooth" });
      fetchHome(true);
    };
    // The feed list takes its first page from the home response; the queue key makes
    // it start over after a refresh.
    const loadFeed = useCallback(() => Promise.resolve(home && home.feed), [home]);

    const header = h("header", { className: "recs-page-head" },
      h("div", null,
        h("div", { className: "recs-kicker" }, greeting()),
        h("h1", { className: "recs-page-title" }, "For You")),
      h("button", {
        type: "button", className: "recs-icon-btn recs-refresh" + (busy ? " recs-spin" : ""), disabled: busy, onClick: refresh,
        "aria-label": "Refresh recommendations", title: "New picks",
      }, "↻︎"));

    const lessOf = h(LessOfList, { reloadKey: home, onChange: () => fetchHome(true) });

    let body;
    if (error && !home) body = h("div", { className: "recs-message recs-error" }, error);
    else if (!home) {
      body = h(React.Fragment, null,
        h("section", { className: "recs-shelf" }, h(Skeleton, { row: true })),
        h("section", { className: "recs-feed" }, h(Skeleton, { grid: true })));
    } else {
      body = h(React.Fragment, null,
        home.shelves.map((s) => h(ShelfRow, { key: s.queue_id, shelf: s })),
        h("section", { className: "recs-feed" },
          h(QueueList, {
            key: home.feed.queue_id, load: loadFeed, grid: true,
            title: home.shelves.length ? "More for you" : "Picked for you",
            feedLabel: `For You · ${home.shelves.length ? "More for you" : "Picked for you"}`,
            emptyText: "Nothing to recommend yet. Play a few scenes and come back.",
          })));
    }
    return h("div", { className: "recs-page" }, header, lessOf, body);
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
