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
  const { useHistory } = api.libraries.ReactRouterDOM;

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

  function Card({ item, queueId, onPlay, onDislike }) {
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
      h("button", {
        type: "button",
        className: "recs-dislike",
        onClick: () => onDislike(item),
        "aria-label": "Not interested",
        title: "Not interested",
      }, "✕"));
  }

  function Toast({ toast }) {
    if (!toast) return null;
    return h("div", { className: "recs-toast", role: "status" },
      h("span", null, toast.text),
      toast.action ? h("button", { type: "button", onClick: toast.action.run }, toast.action.label) : null);
  }

  /** A stored queue from the service: pages, plays, dislikes and seen events. */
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

  function QueueList({ load, emptyText }) {
    const history = useHistory();
    useEffect(placeAboveNavbar, []);
    const { queue, setQueue, error, more, loadingMore } = useQueue(load);
    const [toast, setToast] = useState(null);
    const [starting, setStarting] = useState(false);
    const sentinel = useRef(null);
    const toastTimer = useRef(null);

    useEffect(() => {
      if (!sentinel.current) return undefined;
      const io = new IntersectionObserver((es) => es.some((e) => e.isIntersecting) && more(), { rootMargin: "600px" });
      io.observe(sentinel.current);
      return () => io.disconnect();
    }, [more]);

    const show = (t) => {
      clearTimeout(toastTimer.current);
      setToast(t);
      toastTimer.current = setTimeout(() => setToast(null), UNDO_MS);
    };

    const play = async (position) => {
      if (!queue || starting) return;
      setStarting(true);
      try {
        await flush();
        const link = await op("play", { queue_id: queue.queue_id, position });
        if (link && link.url) history.push(link.url);
        else show({ text: (link && link.message) || "Nothing to play." });
      } catch (e) {
        show({ text: `Could not start playback: ${e.message}` });
      } finally {
        setStarting(false);
      }
    };

    const dislike = (item) => {
      setQueue((q) => Object.assign({}, q, { items: q.items.filter((i) => i.position !== item.position) }));
      track({ type: "disliked", scene_id: item.scene_id });
      flush();
      show({
        text: "Got it: you won't see this again.",
        action: {
          label: "Undo",
          run: () => {
            setQueue((q) => Object.assign({}, q, {
              items: q.items.concat([item]).sort((a, b) => a.position - b.position),
            }));
            track({ type: "undisliked", scene_id: item.scene_id });
            flush();
            setToast(null);
          },
        },
      });
    };

    if (error && !queue) return h("div", { className: "recs-message recs-error" }, error);
    if (!queue) return h("div", { className: "recs-message" }, "Finding scenes…");
    if (!queue.items.length) return h("div", { className: "recs-message" }, emptyText);

    return h("div", { className: "recs-queue" },
      h("ol", { className: "recs-list" },
        queue.items.map((item) => h(Card, { key: item.position, item, queueId: queue.queue_id, onPlay: play, onDislike: dislike }))),
      queue.next_offset != null ? h("div", { ref: sentinel, className: "recs-message" }, loadingMore ? "Loading…" : "") : null,
      h("div", { className: "recs-actions" },
        h("button", { type: "button", className: "btn btn-primary recs-play-all", disabled: starting, onClick: () => play(0) },
          starting ? "Starting…" : "\u25B6\uFE0E Play all")),
      h(Toast, { toast }));
  }

  // ------------------------------------------------------------------ scene page: "Up next"

  function UpNext({ scene }) {
    const load = useCallback(
      () => op("related", { scene_id: Number(scene.id), limit: 100, page: PAGE, explain: debug() }),
      [scene.id],
    );
    return h("div", { className: "recs-up-next" },
      h(QueueList, { load, emptyText: "Nothing similar yet. Add tags, performers or a studio to this scene and it will find matches." }));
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
})();
