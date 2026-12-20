# Ninetales Wallpapers 0.7.0-alpha.1

A complete rewrite in Rust with a new interface and much lower memory and GPU
use. Your settings, selected wallpaper, Steam launch option and Caelestia
integration carry over unchanged.

## New in this version

- A redesigned library window: filters with counts, a fast virtualised grid,
  a large preview, live memory/CPU of the running wallpaper and quick controls
  that apply immediately. It renders on the CPU and idles at 0 % CPU.
- About 46 MB for the window (previously ~79 MB) and about 1.2 MB for the
  supervisor (previously ~16 MB), which now waits for events instead of polling.
- Images and GIFs no longer start Qt: ~14 MB and ~4 MB instead of ~223 MB and
  ~188 MB, with no GPU rendering. Videos use hardware decoding on the integrated
  GPU without a render pass.
- **Pause under windows** stops the wallpaper while windows cover your outputs.
  Coverage is measured by area, so it works with floating layouts too; choose
  any window, half the screen or almost all of it. The paused frame stays visible.
- The official-renderer bridge no longer encodes and decodes video.
- Binaries are installed to `~/.local/bin`; the source folder can be removed.

## Installation and updating

Build and install with `./install.sh` (Rust 1.82+, `libfontconfig-dev`,
`libxkbcommon-dev`), or copy the prebuilt binaries from the release archive and
run `./ninetales-wallpapers install`. A running 0.6 supervisor is replaced the
next time you apply a wallpaper.

## Known limits

- Video wallpapers use more CPU than before (frames are downloaded from the GPU,
  about half a core at 1080p30); lower the frame rate to reduce it.
- The rewritten official-renderer bridge has not yet been verified in a live
  Steam session.
