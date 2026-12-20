# Ninetales Wallpapers

Created and maintained by [IagoRV01](https://github.com/IagoRV01).

A wallpaper library and low-overhead playback supervisor for **Hyprland with
Caelestia**. Browse downloaded Wallpaper Engine projects, local videos, GIFs and
images, choose an output, and restore the last wallpaper when your desktop starts.

**Version 0.7.0-alpha.1 is a prerelease and a complete rewrite in Rust.** The
GTK/Python application, its Qt Quick player and the Python supervisor were
replaced by two native binaries with the same configuration format, Steam launch
option and Caelestia integration. Existing settings are read as they are. This
project is independent of Wallpaper Engine, Valve, Hyprland and Caelestia.

## What changed in the rewrite

| Component | 0.6 (Python / Qt) | 0.7 (Rust) |
| --- | --- | --- |
| Library window | GTK 3 + PyGObject, ~79 MB RSS | Slint, software-rendered (no GPU context), ~46 MB RSS, 0 % CPU when idle |
| Supervisor | Polled every 0.5 s, spawning `hyprctl` three times and `pactl` each tick, ~16 MB | Event-driven (inotify, Hyprland event socket, `pactl subscribe`), ~1.2 MB PSS |
| Image wallpaper | Quickshell / Qt Quick, ~223 MB PSS, GPU rendering | Composed once into shared memory, ~14 MB PSS, no GPU work afterwards |
| GIF wallpaper | Qt AnimatedImage, ~188 MB PSS | Decoded frame by frame in-process, ~4 MB PSS, ~4 % CPU |
| Video wallpaper | Qt Multimedia, ~349 MB PSS, GPU render pass | ffmpeg (VA-API on the integrated GPU) into shared memory, ~300 MB PSS, no render pass |
| Official renderer bridge | Xvfb → ffmpeg x264 encode → FIFO → Qt decode | Xvfb → MIT-SHM copy straight into the Wayland buffers; nothing is encoded |

Measurements were taken on the development laptop (Ryzen 5 3550H, Radeon Vega,
1920×1080, Hyprland) with synthetic media. Videos trade GPU for CPU: decoding
happens on the integrated GPU's video engine, but frames are downloaded to
shared memory (about 50 % of one core at 1080p30). Lower the frame rate in
**Playback** to reduce it. Frames are never upscaled by this application: the
compositor scales small media while compositing, through `wp_viewporter`.

Scene and web projects still use the external
[linux-wallpaperengine](https://github.com/Almamu/linux-wallpaperengine) renderer,
which dominates resource use for those wallpapers. The new **Pause under
windows** option stops it (or any backend) while windows cover every selected
output, which is the largest GPU saving available. It measures the area that
windows of the visible workspaces hide (floating, tiled, pinned and special
workspaces alike, excluding bars) and can require any window, half the screen
or almost all of it. `ninetales-wallpapers doctor` shows the current coverage.

## Features

- Searchable gallery with type filters and counts, lazily loaded thumbnails
  (disk-cached, at most 72 kept in memory) and frames extracted for videos
  without a preview.
- Inspector with a large preview, **Now playing** status and the live memory and
  CPU use of the running wallpaper.
- Quick controls: output, fill / fit / stretch, renderer, frame rate, sound and
  pause policies. Changes apply immediately to the running wallpaper.
- Steam library discovery, including additional drives; Workshop download status
  and automatic library refresh (a cheap directory signature every five seconds,
  a full scan only when something changed).
- Native images, GIFs and videos; scenes and web projects through the separately
  installed linux-wallpaperengine.
- Official `wallpaper64.exe` through Proton and a private virtual display
  (experimental), with Steam-managed launching and cached Steam playtime display.
- Automatic wallpaper-only muting while another application plays audio.
- Pauses for manual control, fullscreen or maximized applications, outputs
  covered by floating or tiled windows, battery use and powered-off displays.
- An optional SDDM welcome theme with a personal profile picture.
- Spanish, English, French and Portuguese interfaces.
- Caelestia keeps its bars and widgets; its static wallpaper remains until the
  new player reports readiness and returns if the supervisor stops responding.

## Requirements

Developed on Linux Mint 22.3 / Ubuntu 24.04, Hyprland 0.56 with Lua
configuration and Caelestia 2.5. Other versions have not been validated.

- A running Hyprland session (`wlr-layer-shell` and `wp_viewporter`).
- The existing Caelestia background and `~/.config/caelestia/hypr-user.lua`.
- `ffmpeg` / `ffprobe` for video wallpapers and video login backgrounds;
  `pactl` (`pulseaudio-utils`) for automatic muting.
- Steam and a legitimate Wallpaper Engine installation for proprietary projects
  and renderer assets. Neither is required for ordinary local media.
- To build: Rust 1.82 or newer ([rustup](https://rustup.rs)) and, on Ubuntu/Mint,
  `libfontconfig-dev` and `libxkbcommon-dev`.

Quickshell, Qt Multimedia, Python and PyGObject are no longer needed by the app.
The interface uses the Rubik and Material Symbols Rounded fonts that Caelestia
installs.

## Install

```bash
git clone https://github.com/IagoRV01/ninetales-wallpapers
cd ninetales-wallpapers
./install.sh
ninetales-wallpapers doctor
ninetales-wallpapers gui
```

`install.sh` builds the release binaries and runs `ninetales-wallpapers install`,
which copies them to `~/.local/bin`, so the source folder can be removed
afterwards. The installer backs up affected files, patches the supported
Caelestia background, adds the application launcher, its icon and
**Super+Alt+W**, and registers startup restoration in the existing Lua user
configuration. It checks Hyprland's configuration and restores both modified
files if that check fails. Reload Caelestia / Hyprland or log out and back in to
activate the integration. Upgrading from 0.6 replaces the Python launcher and
gracefully replaces a running Python supervisor the next time a wallpaper is
applied; the Steam launch option stays the same.

Release archives also contain prebuilt x86_64 binaries: copy them to a folder
and run `./ninetales-wallpapers install` from there.

For native scenes, build the external community renderer with **Settings →
Library → Install scene renderer**, or:

```bash
bash install-renderer.sh
```

The script downloads third-party source, installs build dependencies using
`sudo` (`--no-remove`), applies a tested local geometry patch and compiles with
two jobs by default (`NW_BUILD_JOBS` overrides it). See
[architecture](docs/architecture.md) and [third-party notices](THIRD_PARTY_NOTICES.md).
For the optional official backend, follow [the Proton setup](docs/proton.md).

## Steam Workshop

Open **Workshop** in the app, subscribe to a wallpaper and let Steam finish its
download. Use **Downloads** to resume a paused queue. Completed projects under
`steamapps/workshop/content/431960` appear automatically. Temporary downloads are
never treated as installed projects. Steam manages subscriptions, ownership and
downloads; this app does not use a Steam password or an unofficial API.

Additional folders and files can be added with **Add**. Changing your static
wallpaper in Caelestia returns wallpaper control to Caelestia.

## Settings, Steam playtime and the login screen

The gear button opens **General**, **Playback**, **Login screen**, **Steam**,
**Library**, **Diagnostics** and **About**. Language changes rebuild the window
immediately. Removing a library folder does not delete its files.

**Playback → Mute the wallpaper while other apps play audio** is on by default.
The supervisor reacts to PulseAudio/PipeWire stream changes. Paused, muted,
zero-volume, notification and communication streams do not trigger muting, nor
does RustDesk's permanently open transport. Only the wallpaper's streams are
changed, a one-second delay avoids flicker, and the Sound setting is honoured
again each time playback starts. It never records audio samples.

With **Launch through Steam** enabled for the official backend, the supervisor
asks Steam to launch application 431960 and a one-time launch option runs the
wrapper for the lifetime of the real renderer; see [Steam integration](docs/steam.md).
The interface only displays Steam's cached recorded minutes and never writes a
playtime counter.

In **Settings → Login screen**, choose a profile photo and use the selected
wallpaper for a personal SDDM theme. Images, GIFs and videos can be used (always
silent); scenes and web projects use their preview image. The bundle can be
previewed in SDDM's test mode and is applied with an explicit administrator
installation that backs up the previous theme and prints a rollback command:

```bash
ninetales-wallpapers login-prepare --wallpaper /path/to/media-or-project --avatar /path/to/photo.png
```

## Command line

```bash
ninetales-wallpapers scan
ninetales-wallpapers doctor
ninetales-wallpapers apply /path/to/project --backend native --output eDP-1
ninetales-wallpapers apply /path/to/project --backend proton --fps 24
ninetales-wallpapers pause
ninetales-wallpapers stop
ninetales-wallpapers status
ninetales-wallpapers uninstall
```

Settings live in `$XDG_CONFIG_HOME/ninetales-wallpapers/config.json`, runtime
state and logs in `$XDG_STATE_HOME/ninetales-wallpapers/` and thumbnails in
`$XDG_CACHE_HOME/ninetales-wallpapers/`. `renderer.log` contains player
diagnostics. Configuration includes local paths; review it before sharing. The
Proton prefix is stored separately under `~/.local/share/ninetales-wallpapers/proton/`.

## Desktop repairs on Mint

If Steam cannot open X11 from a Hyprland session, the repair command installs a
user-local Steam launcher that resolves the current session's Xwayland display
and authentication path, verifying the connection with `xdpyinfo` (`x11-utils`)
before using it. It never guesses `:0` or changes X server access control.

```bash
ninetales-wallpapers repair-desktop --steam-only
```

Without `--steam-only` it also builds and verifies Caelestia's private-Qt icon
search-path module; see [integrations/caelestia-icons](integrations/caelestia-icons/README.md).

## Uninstall

```bash
ninetales-wallpapers uninstall
```

This removes the marked Caelestia / Hyprland changes, the launcher, binaries and
desktop entry, keeping wallpapers, settings, logs, the scene renderer and the
Proton prefix. Removed files are backed up.

## Development

```bash
cargo test --no-default-features
cargo clippy --release
NW_SCREENSHOT=/tmp/ui.png ./target/release/ninetales-wallpapers-gui
bash scripts/build-release.sh
```

`NW_SCREENSHOT` renders the interface offscreen without a display
(`NW_SCREENSHOT_SETTINGS=1` opens a settings page). See [CONTRIBUTING.md](CONTRIBUTING.md),
[CHANGELOG.md](CHANGELOG.md) and [release notes](docs/release-notes.md).

## License and credits

Original project code is under the [MIT license](LICENSE). The interface is built
with [Slint](https://slint.dev) under its royalty-free license (attribution in
**Settings → About**). Dependencies and wallpaper content retain their own
licenses; no proprietary renderer or content is redistributed. Pokémon and
Ninetales belong to their respective rights holders. No character artwork is
bundled. See [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md).
