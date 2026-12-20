# Architecture

Two binaries are built from one Rust crate:

- `ninetales-wallpapers`: command line, session supervisor (`daemon`), native
  Wayland player (`player`), official-renderer bridge (`bridge`,
  `steam-supervise`), Steam launch option (`steam-wrapper`), standalone Steam
  launcher (`steam-launch`) and the per-user installer.
- `ninetales-wallpapers-gui`: the library window. It never links into the
  supervisor or player, so those long-running processes stay small.

Every subprocess uses an argument vector, never a shell. Configuration
(`config.json`) and runtime state (`runtime.json`) keep the 0.6 JSON format, so
upgrades, Caelestia's patched background and the Steam launch option keep working.

## Modules

`library.rs` discovers Steam libraries (`vdf.rs` reads KeyValues as data),
Workshop and bundled projects and local media. Metadata paths must stay within
the project directory, including through symlinks. `library_signature` hashes
directory listings and modification times without parsing any JSON; the GUI
rescans only when it changes. `workshop_status` reads Steam's manifests and the
tail of its Workshop log; partial downloads are never wallpapers.

`config.rs` parses tolerantly: a malformed field falls back to its default
without discarding the others, and unknown keys are preserved.

`daemon.rs` holds a user-state lock and supervises one backend. It sleeps in a
calloop event loop woken by inotify (configuration and Caelestia's wallpaper
path), Hyprland's event socket (window, workspace, fullscreen and monitor
events), `pactl subscribe` (audio stream changes) and the child's output. A
five-second heartbeat covers conditions without events (battery, DPMS) and
refreshes `runtime.json`, which is otherwise written only when its content
changes. Hyprland is queried over its request socket (`hypr.rs`) instead of
spawning `hyprctl`. Playback-relevant configuration changes restart the child;
pause changes do not. A failed player is not restarted in a loop. A previous
release's supervisor, including the Python one, is replaced gracefully the next
time a wallpaper is applied.

Pause reasons, in priority order: manual, battery, all selected displays off,
a maximized or fullscreen window on a selected output, and (optional) windows
covering every selected output. Coverage is the share of the output's usable
area (minus reserved bar space) hidden by the union of window rectangles on its
active and special workspaces plus pinned windows; a fullscreen window counts as
full coverage. Floating windows can move without emitting events, so coverage is
also re-checked every two seconds while the option is enabled. Native
backends are stopped with SIGSTOP on their process group; the official bridge
receives SIGUSR1/SIGUSR2 and uses the renderer's pause/play control. The first
pause waits until the renderer has been presenting for four seconds: the scene
renderer maps its surface before drawing, and stopping it then would freeze an
empty frame. Resuming is always immediate.

`audio.rs` identifies the wallpaper's PulseAudio/PipeWire streams by an
application ID set in the renderer's environment and by verified process
ancestry. Only those streams are muted while another stream is audible
(notification, communication, muted, corked, zero-volume and RustDesk transport
streams excepted), with a one-second release delay. It restores only streams it
changed, matching client, PID and object serial, preserves manual mutes and
honours the Sound setting once per new playback even if the server restored an
earlier automatic mute.

## Native player

`player.rs` creates one `wlr-layer-shell` background surface per selected output
(namespace `ninetales-wallpaper`, empty input region, no exclusive zone) and
feeds it XRGB8888 buffers from `memfd` shared memory. `frames.rs` computes a
layout that never upscales: the buffer is at most the output's pixel size and
`wp_viewporter` lets the compositor scale and crop it while compositing.

- Images are decoded and composed once; the decoded image is then dropped and
  the process idles until it is stopped.
- GIFs are decoded frame by frame in a worker thread (no frame cache) and paced
  by their own delays, capped by the configured frame rate.
- Videos are decoded by ffmpeg. The integrated GPU's render node is chosen for
  VA-API (a discrete GPU is not woken); VPP scales and converts to BGRX on the
  GPU and a single download goes through a pipe into a free buffer slot. If the
  hardware path produces no frame, software decoding is used instead. Frame rate
  is capped by the configuration.
- `--x11 DISPLAY` mirrors the bridge's private Xvfb screen: MIT-SHM 1.2 attaches
  the same memfd that backs the Wayland buffers, so `ShmGetImage` writes where the
  compositor reads. X DAMAGE skips unchanged frames.

Each stream has three slots tracked through `wl_buffer.release`; outputs with the
same size share one stream. Readiness (`NW_READY:<output>`) is printed after the
compositor's first frame callback.

## Official renderer

`proton.rs` discovers the Windows renderer and Proton and builds commands.
`bridge.rs` seeds a private prefix (copying DOS drive links as links), starts
Xvfb with a private cookie, launches the renderer, opens the selected project in
a uniquely named borderless window found through x11rb, rejects black output,
then starts the player in X11 mode. `steam.rs` requests a genuine Steam launch,
correlates the wrapper's acknowledgement with a random short-lived request ID
and relays readiness, pause and shutdown. Without a pending request the wrapper
executes Steam's original command unchanged.

## Interface

The GUI uses Slint with its software renderer: no GL/Vulkan context is created.
The grid is a virtualised list of rows; only visible rows are built.
Thumbnails are decoded on a worker thread (most recent requests first), cached
on disk as 320×180 PNGs and kept in a 72-entry in-memory LRU. Videos without a
preview get a frame extracted by ffmpeg. Long operations (apply, stop, login
bundles, file dialogs through xdg-desktop-portal) run on threads and report back
to the UI thread. The window polls `runtime.json` once per second and the
renderer's process tree every two seconds for the memory/CPU readout. Strings
come from the four JSON catalogs in `locales/`, keyed by Spanish message IDs.

## Login screen

`login.rs` prepares private, self-contained SDDM bundles: images and GIFs are
copied, videos receive an ffmpeg poster, scenes export their preview, and the
profile picture is decoded and cropped to a transparent circular PNG. The theme
QML and its installer are embedded in the binary. `integrations/sddm/install.py`
runs as root only through the explicit `sudo sh …/install.sh`, verifies the
bundle manifest, backs up the previous theme and provides rollback.

## Community renderer geometry patch

Some scene models declare full-resolution dimensions while the first sampled
texture is a lower-resolution effect mask. `patch-renderer.py` (used by
`install-renderer.sh`, both embedded and written to
`~/.local/share/ninetales-wallpapers/tools/` at install time) prioritizes
explicit object dimensions, then declared model dimensions, then texture
dimensions. Restart playback to load a rebuilt library.

## Boundaries

The project does not authenticate to Steam, bypass ownership, scrape Workshop or
redistribute renderer assets. It does not replace the display manager or login
session, or change OS package sources. The SDDM theme is activated only by its
separate administrator installer; it and the renderer build helper can install
distribution packages.
