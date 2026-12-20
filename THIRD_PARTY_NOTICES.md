# Third-party notices

The MIT license covers original Ninetales Wallpapers code, not its dependencies
or wallpaper content. Dependencies are installed separately and retain their own
licenses. Consult their upstream license files for exact terms.

- [linux-wallpaperengine](https://github.com/Almamu/linux-wallpaperengine): external
  community renderer (GPL-3.0 project). The installer fetches upstream source and
  dependencies separately. No renderer binary or vendored source is included here.
- [Wallpaper Engine](https://www.wallpaperengine.io/): proprietary Windows / Android
  software. Users must obtain their own legitimate installation and content.
- [Proton](https://github.com/ValveSoftware/Proton), Wine and their bundled components:
  installed through Steam / compatibility tools, not bundled by this project.
- [Slint](https://slint.dev): the interface toolkit, used under the Slint
  Royalty-free Desktop, Mobile, and Web Applications License; its attribution is
  shown in Settings → About. Release binaries statically include Slint and other
  Rust crates (see `Cargo.lock`), each under its own license, predominantly MIT /
  Apache-2.0.
- [FFmpeg](https://ffmpeg.org/), Xvfb / X.Org, PulseAudio / PipeWire tools,
  Hyprland, Caelestia, the Rubik font and Material Symbols are independent
  projects. Their programs, fonts and licenses are supplied by the user's
  installation and are not bundled.
- The optional SDDM theme runs in SDDM's Qt 5 QML environment and the optional
  Caelestia icon module builds against the user's Qt; Qt is not bundled.
- Community wallpaper content retains its authors' rights and is not included.
- A personal installation can reuse a local Ninetales sprite sourced from
  [PMDCollab SpriteCollab](https://github.com/PMDCollab/SpriteCollab). No sprite is
  included in the repository or release archives; installations without it use a
  standard desktop icon. Pokémon / Ninetales names and characters belong to their
  respective rights holders. This project is not affiliated with those holders.
