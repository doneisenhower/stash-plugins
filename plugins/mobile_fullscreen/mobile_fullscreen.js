// mobile-fullscreen: fixes fullscreen and rotation in Stash's video player on Android.
//
// Stash configures videojs-mobile-ui with lockOnRotate, exitOnRotate and (for
// landscape videos) lockToLandscapeOnEnter all on. Together they break:
//   1. Rotating to landscape enters fullscreen and locks landscape, so rotating back
//      never exits: the locked screen ignores the turn, and the plugin skips its exit
//      while it holds the lock.
//   2. The fullscreen button locks landscape the same way, with no way to rotate out.
//   3. Stash calls mobileUi() again on every scene change without disposing the
//      player, so handlers pile up during queue playback and fight over the lock.
//
// This plugin takes over instead: rotate to landscape enters fullscreen (without a
// lock), rotate to portrait exits. The fullscreen button still turns a landscape video
// sideways, but the lock is released as soon as the phone is physically sideways, so
// rotating back exits. If the phone's auto-rotate is off, it keeps the lock for the
// session and the exit button or back gesture works as usual. Stash's own setting
// "Disable mobile media auto rotate" turns the button's landscape lock off.
//
// It only acts on Android, where Stash enables videojs-mobile-ui. Desktop is untouched.
(function () {
  "use strict";

  const LANDSCAPE = "landscape";
  const PORTRAIT = "portrait";
  // Gravity (m/s²) needed on one axis, and how dominant it must be, to call the
  // phone's physical orientation.
  const GRAVITY_MIN = 6;
  const DOMINANCE = 1.5;
  // After releasing the lock, a fall back to portrait this soon while the phone is
  // still sideways means the phone's auto-rotate is off.
  const AUTO_ROTATE_OFF_WINDOW_MS = 1500;

  /**
   * The decision logic, free of browser globals so it can be tested.
   * env: {
   *   orientationType(): string,      // screen.orientation.type
   *   lock(o): Promise, unlock(),     // our access to the real orientation lock
   *   player(): Player | null,        // video.js player API subset
   *   lockOnButton(): boolean,        // false if Stash's auto-rotate setting is disabled
   *   watchMotion(on: boolean),       // start or stop motion events
   *   now(): number,
   * }
   */
  function createController(env) {
    const s = {
      locked: false,
      physical: null,
      unlockedAt: -Infinity,
      autoRotateOff: false,
    };

    const screenLandscape = () => env.orientationType().startsWith(LANDSCAPE);
    const videoLandscape = (p) => {
      const w = p.videoWidth();
      const h = p.videoHeight();
      return !w || !h || w > h; // unknown dimensions: assume landscape
    };

    function lock() {
      return env
        .lock(LANDSCAPE)
        .then(() => {
          s.locked = true;
        })
        .catch(() => {});
    }

    function release() {
      if (!s.locked) return;
      s.locked = false;
      env.unlock();
    }

    function onOrientationChange() {
      const p = env.player();
      if (!p) return;
      if (screenLandscape()) {
        // Rotate to enter. Like Stash, only while playing.
        if (!p.isFullscreen() && !p.paused()) p.requestFullscreen();
        return;
      }
      if (!p.isFullscreen() || s.locked) return;
      if (s.physical === LANDSCAPE && env.now() - s.unlockedAt < AUTO_ROTATE_OFF_WINDOW_MS) {
        // The screen fell back to portrait although the phone is sideways: the
        // phone's auto-rotate is off. Keep landscape for the rest of the session.
        s.autoRotateOff = true;
        lock();
        return;
      }
      // Rotate to exit.
      p.exitFullscreen();
    }

    function onFullscreenChange() {
      const p = env.player();
      if (p && p.isFullscreen()) {
        env.watchMotion(true);
        // Fullscreen button pressed in portrait: turn a landscape video sideways.
        if (!screenLandscape() && env.lockOnButton() && videoLandscape(p)) return lock();
      } else {
        env.watchMotion(false);
        release();
      }
      return Promise.resolve();
    }

    /** Gravity along the device's x and y axes (DeviceMotionEvent.accelerationIncludingGravity). */
    function onMotion(x, y) {
      const ax = Math.abs(x);
      const ay = Math.abs(y);
      if (ax > GRAVITY_MIN && ax > ay * DOMINANCE) s.physical = LANDSCAPE;
      else if (ay > GRAVITY_MIN && ay > ax * DOMINANCE) s.physical = PORTRAIT;
      // Once the phone is really sideways, let the screen follow the sensor again so
      // that turning back to portrait exits.
      if (s.locked && !s.autoRotateOff && s.physical === LANDSCAPE) {
        release();
        s.unlockedAt = env.now();
      }
    }

    return { onOrientationChange, onFullscreenChange, onMotion, state: s };
  }

  // Exposed for tests/harness.html.
  window.mobileFullscreen = { createController };

  // ------------------------------------------------------------------ wiring

  const so = window.screen && window.screen.orientation;
  const android = /Android/i.test(navigator.userAgent);
  if (!so || !android || window.mobileFullscreenDisabled) return;

  // Neutralise videojs-mobile-ui. It assigns screen.orientation.onchange and calls
  // lock()/unlock() directly; only this plugin's calls get through from now on.
  const proto = Object.getPrototypeOf(so);
  const onchange = Object.getOwnPropertyDescriptor(proto, "onchange");
  if (onchange && onchange.set) onchange.set.call(so, null);
  Object.defineProperty(so, "onchange", { configurable: true, get: () => null, set: () => {} });
  const realLock = proto.lock;
  const realUnlock = proto.unlock;
  let ours = false;
  so.lock = function (o) {
    if (!ours) return Promise.reject(new DOMException("orientation is handled by mobile-fullscreen", "AbortError"));
    return realLock.call(so, o);
  };
  so.unlock = function () {
    if (ours) realUnlock.call(so);
  };

  // Stash's "Disable mobile media auto rotate" setting, read once.
  let lockOnButton = true;
  fetch(new URL("graphql", document.baseURI), {
    method: "POST",
    headers: { "Content-Type": "application/json" },
    credentials: "same-origin",
    body: JSON.stringify({ query: "{ configuration { interface { disableMobileMediaAutoRotateEnabled } } }" }),
  })
    .then((r) => r.json())
    .then((d) => {
      lockOnButton = !(d && d.data && d.data.configuration.interface.disableMobileMediaAutoRotateEnabled);
    })
    .catch(() => {});

  const onMotionEvent = (e) => {
    const g = e.accelerationIncludingGravity;
    if (g && g.x != null && g.y != null) ctl.onMotion(g.x, g.y);
  };
  let watching = false;

  const ctl = createController({
    orientationType: () => so.type,
    lock: (o) => {
      ours = true;
      try {
        return so.lock(o);
      } finally {
        ours = false;
      }
    },
    unlock: () => {
      ours = true;
      try {
        so.unlock();
      } finally {
        ours = false;
      }
    },
    // video.js attaches the player to its root element.
    player: () => {
      const el = document.querySelector(".video-js");
      return el && el.player && !el.player.isDisposed() ? el.player : null;
    },
    lockOnButton: () => lockOnButton,
    watchMotion: (on) => {
      if (on === watching) return;
      watching = on;
      if (on) window.addEventListener("devicemotion", onMotionEvent);
      else window.removeEventListener("devicemotion", onMotionEvent);
    },
    now: () => performance.now(),
  });

  so.addEventListener("change", ctl.onOrientationChange);
  document.addEventListener("fullscreenchange", ctl.onFullscreenChange);
})();
