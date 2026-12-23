// player-gestures: VLC-style touch gestures for Stash's video player.
//
//   Swipe up/down                        volume (optionally boosted to 200%)
//   Swipe up/down on the left half       brightness instead, if turned on in settings
//   Swipe left/right                     seek, previewed while you drag, applied on release
//   Double-tap the right/left third      forward/back N seconds; keep tapping to add more,
//                                        or tap the other half to turn back
//   Double-tap the middle                play/pause
//   Press and hold                       play faster (2×) while held
//   Pinch out / in                       zoom to fill / fit, if turned on in settings
//
// Touch only: mouse and keyboard behave exactly as before. A single tap still shows or
// hides Stash's controls. Stash turns videojs-mobile-ui's own touch controls off, so
// nothing else is listening for these.
(function () {
  "use strict";

  const DEFAULTS = {
    seekSeconds: 10,
    swipeSeekSeconds: 90, // a full-width horizontal swipe
    longPressSpeed: 2, // 1 turns hold-to-speed-up off
    volumeBoost: false, // allow up to 200%
    swipeOutsideFullscreen: false, // volume/brightness swipes on the in-page player too
    haptics: true,
    brightnessSwipe: false, // left half swipes brightness instead of volume
    pinchZoom: false,
  };
  const SLOP_PX = 12; // movement before a touch counts as a swipe
  const TAP_MS = 350; // gap between the taps of a double-tap
  const TAP_NEAR = 0.12; // a second tap this close (fraction of the width) counts even across a zone line
  const TAP_NEAR_MIN_PX = 48;
  const STREAK_MS = 1000; // after a double-tap seek, more taps keep adding
  const HUD_MS = 900;
  const EDGE = 0.04; // vertical swipes starting this close to the top or bottom are the system's
  const EDGE_MIN_PX = 24;
  const LONG_PRESS_MS = 500;
  const VERTICAL_RANGE = 0.6; // fraction of the height that sweeps 0→100%
  const SIDE_ZONE = 0.35; // left and right thirds (roughly) seek; the middle toggles play
  const BRIGHTNESS_MIN = 0.1;
  const BRIGHTNESS_MAX = 1.5;
  const PINCH_IN = 0.8;
  const PINCH_OUT = 1.25;

  const clamp = (v, lo, hi) => Math.min(hi, Math.max(lo, v));

  function clock(secs) {
    const s = Math.max(0, Math.round(secs));
    const h = Math.floor(s / 3600);
    const m = Math.floor((s % 3600) / 60);
    const ss = String(s % 60).padStart(2, "0");
    return h ? `${h}:${String(m).padStart(2, "0")}:${ss}` : `${m}:${ss}`;
  }

  /** Settings from Stash, with 0, empty or nonsense meaning "use the default". */
  function readSettings(raw) {
    const r = raw || {};
    const num = (v, d, lo, hi) => (typeof v === "number" && v > 0 ? clamp(v, lo, hi) : d);
    return {
      seekSeconds: num(r.seekSeconds, DEFAULTS.seekSeconds, 1, 600),
      swipeSeekSeconds: num(r.swipeSeekSeconds, DEFAULTS.swipeSeekSeconds, 5, 3600),
      longPressSpeed: num(r.longPressSpeed, DEFAULTS.longPressSpeed, 1, 4),
      volumeBoost: r.volumeBoost === true,
      swipeOutsideFullscreen: r.swipeOutsideFullscreen === true,
      haptics: r.disableHaptics !== true,
      brightnessSwipe: r.brightnessSwipe === true,
      pinchZoom: r.pinchZoom === true,
    };
  }

  /**
   * The gesture logic, free of browser globals so it can be tested.
   * Touches are {id, x, y} in CSS pixels relative to the player's top-left.
   * env: {
   *   player(): video.js Player subset (currentTime, duration, volume, muted, paused,
   *             play, pause, playbackRate, isFullscreen, userActive),
   *   size(): {width, height},
   *   settings(): see readSettings,
   *   brightness(level), boost(gain), fit("contain"|"cover"),
   *   hud(msg | null), vibrate(ms), now(),
   *   setTimeout(fn, ms), clearTimeout(id),
   * }
   * Each handler returns true if it consumed the event (the wiring then stops it
   * reaching video.js and prevents the browser default).
   */
  function createGestures(env) {
    const s = {
      mode: null, // null | "pending" | "volume" | "brightness" | "seek" | "speed" | "pinch" | "ignored"
      start: null, // {x, y, t}
      startValue: 0,
      seekTo: null,
      pinchStart: 0,
      pinchDone: false,
      pressTimer: null,
      restoreRate: 1,
      lastTap: null, // {t, zone}
      streak: null, // {zone, until, total}
      brightness: 1,
      gain: 1,
      fit: "contain",
      hideTimer: null,
    };

    const st = () => env.settings();
    const buzz = (ms) => {
      if (st().haptics) env.vibrate(ms);
    };
    const show = (msg, sticky) => {
      if (s.hideTimer != null) env.clearTimeout(s.hideTimer);
      s.hideTimer = null;
      env.hud(msg);
      if (!sticky) s.hideTimer = env.setTimeout(() => env.hud(null), HUD_MS);
    };
    const hide = () => show(null);
    const zoneOf = (x) => {
      const w = env.size().width;
      if (x < w * SIDE_ZONE) return "left";
      if (x > w * (1 - SIDE_ZONE)) return "right";
      return "middle";
    };
    // The side a streak tap seeks: during a streak, anywhere on a half counts.
    const halfOf = (x) => (x < env.size().width / 2 ? "left" : "right");
    const inStreak = (now) => !!s.streak && now < s.streak.until;
    // Whether a tap at x, now, would be the second of a double-tap: the same zone as
    // the first, or close enough to it that a finger drifting over a zone line still counts.
    const secondTap = (x, now) => {
      const last = s.lastTap;
      if (!last || now - last.t >= TAP_MS) return false;
      const near = Math.max(TAP_NEAR_MIN_PX, env.size().width * TAP_NEAR);
      return zoneOf(x) === last.zone || Math.abs(x - last.x) <= near;
    };
    const cancelPress = () => {
      if (s.pressTimer != null) env.clearTimeout(s.pressTimer);
      s.pressTimer = null;
    };
    const distance = (a, b) => Math.hypot(a.x - b.x, a.y - b.y);

    // Volume as one level: 0..1 is the element's volume, above 1 is boost gain.
    function volumeLevel(p) {
      if (p.muted()) return 0;
      return p.volume() * (p.volume() >= 0.999 ? s.gain : 1);
    }
    function setVolumeLevel(p, level) {
      const max = st().volumeBoost ? 2 : 1;
      const v = clamp(level, 0, max);
      const crossed = (s.gain > 1) !== (v > 1);
      p.muted(v === 0);
      p.volume(Math.min(v, 1));
      const gain = Math.max(v, 1);
      if (gain !== s.gain) {
        s.gain = gain;
        env.boost(gain);
      }
      if (crossed) buzz(10);
      return v;
    }

    function startLongPress() {
      const speed = st().longPressSpeed;
      if (speed <= 1) return;
      s.pressTimer = env.setTimeout(() => {
        s.pressTimer = null;
        const p = env.player();
        if (!p || p.paused() || s.mode !== "pending") return;
        s.mode = "speed";
        s.restoreRate = p.playbackRate();
        p.playbackRate(speed);
        p.userActive(false);
        buzz(15);
        show({ kind: "speed", text: `${speed}× ▶▶` }, true);
      }, LONG_PRESS_MS);
    }

    function endSpeed() {
      const p = env.player();
      if (p) p.playbackRate(s.restoreRate);
      hide();
    }

    function onStart(touches) {
      const p = env.player();
      if (!p) return false;
      if (touches.length >= 2) {
        // A second finger cancels whatever was starting, and is a pinch if that's on.
        cancelPress();
        if (s.mode === "speed") endSpeed();
        if (!st().pinchZoom) {
          s.mode = "ignored";
          s.lastTap = null;
          return false;
        }
        s.mode = "pinch";
        s.pinchStart = distance(touches[0], touches[1]) || 1;
        s.pinchDone = false;
        return true;
      }
      // A new first finger always starts afresh, even if an earlier end went missing.
      cancelPress();
      if (s.mode === "speed") endSpeed();
      s.seekTo = null;
      s.mode = "pending";
      s.start = { x: touches[0].x, y: touches[0].y, t: env.now() };
      startLongPress();
      return false; // let video.js see the start of a possible tap
    }

    function onMove(touches) {
      const p = env.player();
      if (!p || !s.mode || s.mode === "ignored") return false;
      if (s.mode === "pinch") {
        if (touches.length < 2 || s.pinchDone) return true;
        const ratio = distance(touches[0], touches[1]) / s.pinchStart;
        const fit = ratio > PINCH_OUT ? "cover" : ratio < PINCH_IN ? "contain" : null;
        if (fit) {
          s.pinchDone = true;
          if (fit !== s.fit) {
            s.fit = fit;
            env.fit(fit);
            buzz(10);
          }
          show({ kind: "fit", text: fit === "cover" ? "Zoom to fill" : "Fit to screen" });
        }
        return true;
      }
      if (s.mode === "speed") return true;
      const t = touches[0];
      const dx = t.x - s.start.x;
      const dy = t.y - s.start.y;
      const { width, height } = env.size();
      if (s.mode === "pending") {
        if (Math.hypot(dx, dy) < SLOP_PX) return false;
        cancelPress();
        s.lastTap = null;
        if (Math.abs(dx) > Math.abs(dy)) {
          if (!(p.duration() > 0)) {
            s.mode = "ignored";
            return false;
          }
          s.mode = "seek";
          s.startValue = p.currentTime();
        } else {
          if (!p.isFullscreen() && !st().swipeOutsideFullscreen) {
            s.mode = "ignored"; // let the page scroll
            return false;
          }
          const edge = Math.max(EDGE_MIN_PX, height * EDGE);
          if (s.start.y < edge || s.start.y > height - edge) {
            s.mode = "ignored"; // pulling down the status bar or up the home bar
            return false;
          }
          if (!st().brightnessSwipe || s.start.x >= width / 2) {
            s.mode = "volume";
            s.startValue = volumeLevel(p);
          } else {
            s.mode = "brightness";
            s.startValue = s.brightness;
          }
        }
        p.userActive(false); // controls out of the way while swiping, like VLC
      }
      if (s.mode === "seek") {
        const dur = p.duration();
        const delta = (dx / width) * st().swipeSeekSeconds;
        s.seekTo = clamp(s.startValue + delta, 0, dur);
        const d = s.seekTo - s.startValue;
        show({
          kind: "seek",
          text: `${d < 0 ? "−" : "+"}${clock(Math.abs(d))}`,
          detail: `${clock(s.seekTo)} / ${clock(dur)}`,
          level: s.seekTo / dur,
        }, true);
      } else if (s.mode === "volume") {
        const v = setVolumeLevel(p, s.startValue - dy / (height * VERTICAL_RANGE));
        show({ kind: "volume", text: `${Math.round(v * 100)}%`, level: v, max: st().volumeBoost ? 2 : 1 }, true);
      } else if (s.mode === "brightness") {
        s.brightness = clamp(s.startValue - dy / (height * VERTICAL_RANGE), BRIGHTNESS_MIN, BRIGHTNESS_MAX);
        env.brightness(s.brightness);
        show({ kind: "brightness", text: `${Math.round(s.brightness * 100)}%`, level: s.brightness, max: BRIGHTNESS_MAX }, true);
      }
      return true;
    }

    function tap(x) {
      const p = env.player();
      const now = env.now();
      // While a seek streak runs, every tap seeks: more on the same half, and the
      // other half turns it around.
      if (inStreak(now)) {
        const side = halfOf(x);
        if (side !== s.streak.zone) s.streak = { zone: side, until: 0, total: 0 };
        seekBy(p, side, now);
        return true;
      }
      if (!secondTap(x, now)) {
        s.lastTap = { t: now, x, zone: zoneOf(x) };
        s.streak = null;
        return false; // a single tap: video.js shows or hides the controls
      }
      const zone = s.lastTap.zone;
      const seekZone = zone !== "middle";
      s.lastTap = null;
      // Undo the first tap's toggle of the controls.
      p.userActive(false);
      if (seekZone) {
        s.streak = { zone, until: 0, total: 0 };
        seekBy(p, zone, now);
      } else {
        if (p.paused()) p.play();
        else p.pause();
        buzz(10);
        show({ kind: p.paused() ? "pause" : "play", text: p.paused() ? "❚❚" : "▶" });
      }
      return true;
    }

    function seekBy(p, zone, now) {
      const step = st().seekSeconds * (zone === "left" ? -1 : 1);
      const before = p.currentTime();
      const dur = p.duration() > 0 ? p.duration() : Infinity;
      const after = clamp(before + step, 0, dur);
      p.currentTime(after);
      s.streak.total += after - before;
      s.streak.until = now + STREAK_MS;
      buzz(10);
      const total = Math.round(s.streak.total);
      show({ kind: zone === "left" ? "back" : "forward", text: `${total < 0 ? "−" : "+"}${Math.abs(total)}s` });
    }

    function onEnd(touches, ended) {
      const p = env.player();
      const mode = s.mode;
      if (!p || !mode) return false;
      if (mode === "pinch") {
        if (touches.length === 0) s.mode = null;
        return true;
      }
      if (touches.length > 0) return mode !== "pending" && mode !== "ignored";
      cancelPress();
      s.mode = null;
      switch (mode) {
        case "speed":
          endSpeed();
          return true;
        case "seek":
          if (s.seekTo != null) p.currentTime(s.seekTo);
          s.seekTo = null;
          hide();
          return true;
        case "volume":
        case "brightness":
          hide();
          return true;
        case "pending":
          return tap(ended.x);
        default:
          return false;
      }
    }

    /** The system took the touch (for example Android's back gesture). */
    function onCancel() {
      cancelPress();
      if (s.mode === "speed") endSpeed();
      else if (s.mode && s.mode !== "pending" && s.mode !== "ignored") hide();
      s.mode = null;
      s.seekTo = null;
      s.lastTap = null;
    }

    /** Whether a tap now at x would be the second of a double-tap or continue a skip streak. */
    function wantsTap(x) {
      const now = env.now();
      return inStreak(now) || secondTap(x, now);
    }

    /** Something else (Stash's slider, a key) changed the volume below 100%. */
    function onVolumeChange() {
      const p = env.player();
      if (p && s.gain > 1 && (p.muted() || p.volume() < 0.999)) {
        s.gain = 1;
        env.boost(1);
      }
    }

    return { onStart, onMove, onEnd, onCancel, onVolumeChange, wantsTap, state: s };
  }

  // Exposed for tests/harness.html.
  window.playerGestures = { createGestures, readSettings, DEFAULTS };
  if (window.playerGesturesDisabled) return;

  // ------------------------------------------------------------------ wiring

  const PLUGIN_ID = "player_gestures";
  let settings = readSettings(null);
  fetch(new URL("graphql", document.baseURI), {
    method: "POST",
    headers: { "Content-Type": "application/json" },
    credentials: "same-origin",
    body: JSON.stringify({ query: `{ configuration { plugins(include: ["${PLUGIN_ID}"]) } }` }),
  })
    .then((r) => r.json())
    .then((d) => {
      const all = d && d.data && d.data.configuration && d.data.configuration.plugins;
      settings = readSettings(all && all[PLUGIN_ID]);
      document.documentElement.classList.toggle("pg-swipe-anywhere", settings.swipeOutsideFullscreen);
    })
    .catch(() => {});

  // Touches on the picture are gestures. Anything you can press keeps working as
  // before: the control bar, menus, dialogs, and Stash's big ⟲10 / play / ⟳10 buttons
  // (only the buttons: the space between them is picture).
  const INTERACTIVE = "button, a, input, select, textarea, [role=button], [role=slider], " +
    ".vjs-control-bar, .vjs-control, .vjs-menu, .vjs-big-play-button, .vjs-modal-dialog:not(.vjs-hidden)";
  const surface = (target, root) => {
    if (!(target instanceof Element) || !root.contains(target)) return false;
    const hit = target.closest(INTERACTIVE);
    return !hit || !root.contains(hit);
  };

  // One brightness, zoom and boost for the session, carried from scene to scene.
  const shared = { brightness: 1, fit: "contain" };
  const audio = { ctx: null, gains: new WeakMap() };

  function boostGain(video, gain) {
    let g = audio.gains.get(video);
    if (!g) {
      if (gain <= 1) return;
      try {
        audio.ctx = audio.ctx || new AudioContext();
        g = audio.ctx.createGain();
        audio.ctx.createMediaElementSource(video).connect(g).connect(audio.ctx.destination);
        audio.gains.set(video, g);
      } catch (e) {
        return; // no Web Audio: stay at 100%
      }
    }
    if (audio.ctx.state === "suspended") audio.ctx.resume().catch(() => {});
    g.gain.value = gain;
  }

  function attach(root) {
    const player = () => (root.player && !root.player.isDisposed() ? root.player : null);
    const video = () => root.querySelector("video.vjs-tech") || root.querySelector("video");

    const dim = document.createElement("div");
    dim.className = "pg-layer pg-dim";
    const bright = document.createElement("div");
    bright.className = "pg-layer pg-bright";
    const hud = document.createElement("div");
    hud.className = "pg-hud";
    hud.setAttribute("aria-live", "polite");
    // Right after the video, so they sit under the controls.
    const place = () => {
      const v = video();
      const anchor = v && v.parentNode === root ? v : root.firstChild;
      root.insertBefore(hud, anchor ? anchor.nextSibling : null);
      root.insertBefore(bright, hud);
      root.insertBefore(dim, bright);
    };
    place();

    const applyBrightness = (level) => {
      shared.brightness = level;
      dim.style.opacity = level < 1 ? String(1 - level) : "0";
      bright.style.backdropFilter = level > 1 ? `brightness(${level})` : "";
      bright.style.display = level > 1 ? "block" : "none";
    };
    const applyFit = (fit) => {
      shared.fit = fit;
      const v = video();
      if (v) v.style.objectFit = fit === "cover" ? "cover" : "";
    };

    const ctl = createGestures({
      player,
      size: () => {
        const r = root.getBoundingClientRect();
        return { width: r.width || 1, height: r.height || 1 };
      },
      settings: () => settings,
      brightness: applyBrightness,
      boost: (gain) => {
        const v = video();
        if (v) boostGain(v, gain);
      },
      fit: applyFit,
      hud: (msg) => renderHud(hud, msg),
      vibrate: (ms) => {
        if (navigator.vibrate) navigator.vibrate(ms);
      },
      now: () => performance.now(),
      setTimeout: (fn, ms) => window.setTimeout(fn, ms),
      clearTimeout: (id) => window.clearTimeout(id),
    });
    ctl.state.brightness = shared.brightness;
    ctl.state.fit = shared.fit;
    applyBrightness(shared.brightness);
    applyFit(shared.fit);

    const rel = (t) => {
      const r = root.getBoundingClientRect();
      return { id: t.identifier, x: t.clientX - r.left, y: t.clientY - r.top };
    };
    const list = (tl) => Array.from(tl, rel);
    let active = false; // this touch sequence started on a gesture surface
    const consume = (e) => {
      e.stopPropagation();
      if (e.cancelable) e.preventDefault();
    };

    // Video.js components (Stash's big buttons among them) report "user active" every
    // 250 ms from a touchstart until they see its touchend or touchcancel. When a
    // touchstart reached them and we swallow its touchend, they would keep the controls
    // up for good; a touchcancel lets them stop.
    let startTarget = null;
    const release = () => {
      const t = startTarget;
      startTarget = null;
      if (t && t.isConnected) t.dispatchEvent(new Event("touchcancel", { bubbles: true }));
    };

    root.addEventListener("touchstart", (e) => {
      if (e.touches.length === 1) {
        startTarget = null;
        // The first tap of a double-tap shows the controls, which makes Stash's big
        // ⟲10 / play / ⟳10 buttons pressable right where the second tap lands. A tap that
        // completes a double-tap (or continues a skip streak) is ours even there.
        const ours = ctl.wantsTap(rel(e.touches[0]).x);
        active = surface(e.target, root) ||
          (ours && e.target instanceof Element && !!e.target.closest(".vjs-big-button-group"));
        if (active && ours) {
          // Keep it from video.js altogether: it will never see this touch's end.
          ctl.onStart(list(e.touches));
          e.stopPropagation();
          return;
        }
      }
      if (!active) return;
      if (ctl.onStart(list(e.touches))) consume(e);
      else if (e.touches.length === 1) startTarget = e.target;
    }, { capture: true, passive: false });
    root.addEventListener("touchmove", (e) => {
      if (active && ctl.onMove(list(e.touches))) consume(e);
    }, { capture: true, passive: false });
    root.addEventListener("touchend", (e) => {
      if (!active) return;
      const done = e.changedTouches[0] ? rel(e.changedTouches[0]) : { x: 0, y: 0 };
      const swallowed = ctl.onEnd(list(e.touches), done);
      if (swallowed) consume(e);
      if (e.touches.length === 0) {
        active = false;
        if (swallowed) release();
        startTarget = null;
      }
    }, { capture: true, passive: false });
    root.addEventListener("touchcancel", () => {
      if (active) ctl.onCancel();
      active = false;
      startTarget = null;
    }, { capture: true });

    // Stash reuses the player from scene to scene; reapply zoom to a new source and
    // keep the layers in place if video.js rebuilds its children.
    const p = player();
    if (p) {
      p.on("loadedmetadata", () => {
        if (!root.contains(hud)) place();
        applyFit(shared.fit);
      });
      p.on("volumechange", ctl.onVolumeChange);
    }
  }

  function renderHud(el, msg) {
    if (!msg) {
      el.classList.remove("pg-show");
      return;
    }
    el.className = `pg-hud pg-show pg-${msg.kind}`;
    el.replaceChildren();
    const text = document.createElement("div");
    text.className = "pg-text";
    text.textContent = msg.text;
    el.appendChild(text);
    if (msg.detail) {
      const d = document.createElement("div");
      d.className = "pg-detail";
      d.textContent = msg.detail;
      el.appendChild(d);
    }
    if (msg.level != null) {
      const bar = document.createElement("div");
      bar.className = "pg-bar";
      const fill = document.createElement("div");
      fill.className = "pg-fill";
      fill.style.width = `${clamp(msg.level / (msg.max || 1), 0, 1) * 100}%`;
      if (msg.max > 1) {
        // Mark where 100% is.
        const mark = document.createElement("div");
        mark.className = "pg-mark";
        mark.style.left = `${100 / msg.max}%`;
        bar.appendChild(mark);
      }
      bar.appendChild(fill);
      el.appendChild(bar);
    }
  }

  // Players come and go with the page; attach to each one once.
  const seen = new WeakSet();
  let queued = false;
  const scan = () => {
    queued = false;
    for (const el of document.querySelectorAll(".video-js")) {
      if (seen.has(el) || !el.player) continue;
      seen.add(el);
      attach(el);
    }
  };
  new MutationObserver(() => {
    if (!queued) {
      queued = true;
      requestAnimationFrame(scan);
    }
  }).observe(document.documentElement, { childList: true, subtree: true });
  scan();
})();
