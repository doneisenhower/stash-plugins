# mobile-fullscreen

Fixes fullscreen in Stash's video player on Android phones (tested against Stash v0.32). There's nothing to configure.

## What it fixes

Stash's player turns the screen and enters fullscreen as you rotate the phone, but three bugs make it painful:

1. **Rotating back doesn't exit.** Rotating to landscape enters fullscreen and locks the screen in landscape, so turning the phone upright again does nothing. You're left looking at a sideways picture, hunting for the small exit button.
2. **The fullscreen button traps you in landscape.** Tapping it turns a landscape video sideways and locks it there.
3. **It gets worse as a queue plays.** Each new scene adds another copy of the rotation handlers, and they fight over the screen lock.

With this plugin installed:

- Rotating to landscape while a video plays enters fullscreen. Rotating back to portrait exits.
- The fullscreen button still turns a landscape video sideways. Once you turn the phone sideways too, rotating back upright exits.
- If your phone's auto-rotate is off, the button keeps the video in landscape until you exit with the button or the back gesture, so the picture never flips on you.
- Every scene in a queue behaves the same as the first.
- Stash's **Settings → Interface → Scene Player → Disable mobile media auto rotate** still stops the button from turning the screen.

It only does anything on Android, where Stash's rotation handling runs. Desktop browsers and iPhones are untouched.

## Install

From this repo's plugin source (see the [repo README](../../README.md)), install **Mobile Fullscreen**. Reload Stash on the phone afterwards. If you installed Stash as an app, close and reopen it.

## How it works

Stash configures [videojs-mobile-ui](https://github.com/mister-ben/videojs-mobile-ui) with `lockOnRotate`, `exitOnRotate` and `lockToLandscapeOnEnter`. Once the screen is locked to landscape it ignores the phone turning upright, and the exit handler deliberately skips exiting while it holds the lock. So "exit on rotate" never fires.

This plugin stops videojs-mobile-ui's direct orientation calls and handles rotation itself. It only locks landscape when the fullscreen button is pressed. It releases that lock as soon as the phone's motion sensor shows the phone is really sideways, so the screen follows the phone again and turning it upright exits. It runs one set of handlers for the whole page, so a queue can't stack them up.

Tests: `python3 -m unittest discover -s tests -t tests` runs the scenarios in headless Chrome. You can also open `tests/harness.html` in a browser.
