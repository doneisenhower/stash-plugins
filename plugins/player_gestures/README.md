# player-gestures

VLC-style touch gestures for Stash's video player (tested against Stash v0.32). Made for phones, and especially for Stash installed as an app.

## Gestures

| Gesture | Does |
|---|---|
| Swipe **up or down** | Volume. With **Volume boost** on, it goes up to 200% for quiet videos. |
| Swipe **left or right** | Seek. Shows where you'll land while you drag, and jumps there when you let go. A swipe across the whole player covers 90 s. |
| **Double-tap** the right or left third | Forward or back 10 s. Keep tapping anywhere on that half to add 10 s more each time, or tap the other half to turn back. |
| **Double-tap** the middle | Play or pause |
| **Press and hold** | Plays at 2× while you hold |

Two more, off unless you turn them on in settings:

| Gesture | Does |
|---|---|
| Swipe up or down on the **left** half (**Brightness swipe**) | Brightness instead of volume: dims the picture, or brightens it up to 150% |
| **Pinch** out or in (**Pinch to zoom**) | Zoom to fill the screen (crops the edges) or fit the whole picture |

A small readout near the top shows what each gesture is doing, clear of Stash's buttons. Vertical swipes work in fullscreen, except those starting right at the top or bottom edge, which are left to the phone's status bar and home bar. On the player in the page, dragging up or down still scrolls the page (there's a setting to change that). A single tap still shows or hides the controls, and every button, slider and menu works as before. That includes Stash's big ⟲10 / play / ⟳10 buttons when the controls are showing.

Brightness and zoom carry over from scene to scene until you reload the page. Brightness is an overlay on the picture: it doesn't change the phone's screen brightness, and it doesn't touch Stash's own **Filters** tab.

Mouse and keyboard are untouched: the plugin only responds to touch.

## Settings

In **Settings → Plugins → Player Gestures**:

| Setting | Default |
|---|---|
| Double-tap skip (seconds) | 10 |
| Swipe seek range (seconds): how far a swipe across the whole player seeks | 90 |
| Hold speed (1 turns it off) | 2 |
| Volume boost: let the volume swipe go up to 200% | off |
| Vertical swipes outside fullscreen | off |
| Brightness swipe | off |
| Pinch to zoom | off |
| Disable vibration (a short buzz on skips, hold and passing 100% volume) | off |

## Install

From this repo's plugin source (see the [repo README](../../README.md)), install **Player Gestures**. Reload Stash on the phone afterwards. If you installed Stash as an app, close it fully and reopen it.

It works alongside [mobile-fullscreen](../mobile_fullscreen/), which handles rotation.

## Notes

- Web pages can't change the phone's own volume. The volume swipe sets the player's volume, which plays at a share of the phone's volume. If 100% is still too quiet, raise the phone's volume or turn on **Volume boost**.
- Volume boost sends the audio through the Web Audio API the first time you go past 100%, and that stays in place until you reload the page.
- Android's back gesture (a swipe in from the screen's edge) takes priority over the player, and cancels any gesture it interrupts.

## How it works

Stash configures videojs-mobile-ui with its touch controls turned off, so nothing else handles these gestures. The plugin listens for touches on the player and leaves anything you can press to Stash. The first tap of a double-tap reaches video.js as usual and shows the controls. The plugin then claims the second tap, even when it lands on one of Stash's big buttons that the first tap revealed. It prevents that second tap's default, so the browser doesn't turn it into a click or into video.js's double-click fullscreen. Then it hides the controls again.

Tests: `python3 -m unittest discover -s tests -t tests` runs the gesture scenarios, and a wiring check with real touch events, in headless Chrome. You can also open `tests/harness.html` in a browser.
