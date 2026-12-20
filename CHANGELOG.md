# Changelog

## 0.7.0-alpha.1 — 2026-12-20

Complete rewrite in Rust. Configuration, runtime state, the Steam launch option
and the Caelestia integration remain compatible with 0.6.

- New interface built with Slint and rendered in software (no GPU context):
  type filters with counts, virtualised grid with lazily loaded, disk-cached
  thumbnails (frames extracted for videos without a preview), an inspector with
  a large preview, live memory/CPU of the running wallpaper, quick controls that
  apply immediately, a reorganised settings panel and non-blocking notifications.
- Event-driven supervisor: inotify, Hyprland's event socket and `pactl subscribe`
  replace 0.5-second polling and three `hyprctl` processes per tick.
- Native Wayland player replaces Quickshell / Qt Multimedia: images are composed
  once into shared memory, GIFs are decoded in-process, videos use ffmpeg with
  VA-API on the integrated GPU, and the compositor scales via `wp_viewporter`.
- The official-renderer bridge copies its private Xvfb screen with MIT-SHM into
  the Wayland buffers, removing the x264 encode/decode and the `xauth`,
  `xwininfo` and `ffmpeg` dependencies of that path.
- New pause option for outputs covered by windows. Coverage is measured by area,
  so floating layouts work too (any window, half the screen or almost all of it).
- The first pause waits until the renderer has drawn: stopping the scene renderer
  as soon as it mapped its surface froze an empty frame (also affected 0.6).
- Per-user installer, uninstaller and desktop repairs are subcommands; the
  binaries are self-contained, so the source folder is no longer needed.
- Includes the unreleased 0.6.0a2/a3 fixes: the scene renderer's own automute is
  disabled and audible scenes use unity gain; RustDesk and communication streams
  no longer trigger automatic muting; Sound is honoured when playback starts;
  maximized windows count for the fullscreen pause; animated GIF covers decode.
- Python, PyGObject, GTK, Quickshell and Qt Multimedia are no longer required.

## 0.6.0a1 — 2026-10-27

- Mute wallpaper playback while another application has audible audio streams;
  restore it after playback pauses/stops without restarting the renderer.
- Add an enabled-by-default playback setting and visible automatic-mute status.
- Add an optional SDDM glass welcome theme, personal circular avatar, clock,
  session selector and silent image/GIF/video backgrounds. Scenes use previews.
- Prepare and preview login bundles from Settings or `login-prepare`; install
  explicitly with administrator privileges, backups and rollback.
- Cover audio ownership/restoration, export integrity, profile/media preparation
  and real SDDM theme loading with isolated tests.

## 0.5.3a1 — 2026-10-24

- Fix packaged executable resource lookup with a private application layout that
  keeps the installed executable beside links to its assets, binaries and projects.
- Fix short control commands using Proton `runinprefix`, instead of waiting on a
  second game-launch bootstrap; keep private display credentials alive through shutdown.
- Verify the private X11 connection and report immediate Proton startup failures.
- Capture the dedicated virtual viewport and reject black wallpaper output even
  when a Windows error dialog is visible elsewhere on that viewport.
- Save private renderer diagnostics and isolate native capture from Steam runtime libraries.
- Validate the official Snowpoint City - Eevee scene in a live desktop session;
  Steam tracked the running application and its cached recorded time increased.

## 0.5.2a1 — 2026-10-24

- Preserve Steam's original launch command when Play is pressed without a pending
  companion request, instead of exiting with an error. Preserve argv and exit status.
- Clarify that native playback does not use the official executable or record Steam
  playtime; show the actual launch source and synchronize externally changed settings.
- Record official renderer startup output and early wrapper errors in local logs.
- Accept harmless whitespace around a saved Steam launch option.

## 0.5.1a1 — 2026-10-24

- Resolve Steam's X11 display from the current Hyprland session's Xwayland process,
  verifying the connection before replacing inherited display / authentication values.
- Preserve failed-probe environments and ignore other users, other sessions and Xvfb.
- Repair the user-local Steam launcher and next-login activation environment.
- Add a scoped QML extension for private Qt icon search paths; verify icon decoding
  before installing it. No global preload or application icon replacement is used.

## 0.5.0a1 — 2026-10-24

- Add Steam-owned official-renderer sessions using a documented launch-option
  wrapper pattern; read cached Steam playtime without modifying it.
- Add startup playback and an installed default project for first official launch.
- Add a five-page settings window for language, playback, Steam, folders and diagnostics.
- Translate the interface into Spanish, English, French and Portuguese (143 messages).
- Add Steam lifecycle and translation tests, an optional private-display GUI check,
  and a GitHub CLI installation / browser-authentication helper.
- Keep direct Proton and native playback available. Steam-owned official rendering,
  account-side playtime updates and the GUI smoke test remain unverified in the
  restricted development session; this is still a prerelease.

## 0.4.0a1 — 2026-10-24

- Add an experimental official-renderer option using the installed Windows
  executable and Proton, alongside the native backend.
- Add a private-display capture bridge, separate prefix, output streams,
  startup checks and coordinated pause / cleanup.
- Replace stale supervisors on upgrade and support custom Qt / Quickshell paths.
- Prepare English documentation, tests, source archives and GitHub release tools.
- Official renderer playback remains unverified end to end; this is a prerelease.

## 0.3.0 — 2026-10-24

- Observe Workshop queues and completed projects; refresh the library automatically.
- Add a Steam Downloads action and paused-download guidance.
- Improve contrast in the primary playback action.

## 0.2.0 — 2026-10-24

- Simplify the GTK gallery and playback controls.
- Correct declared-model geometry in the external native scene renderer.
- Keep static wallpaper visible until the replacement layer is ready.

## 0.1.0 — 2026-10-24

- Initial personal-desktop integration: native media playback, community scene
  renderer, Steam library discovery, output controls and Caelestia startup.
