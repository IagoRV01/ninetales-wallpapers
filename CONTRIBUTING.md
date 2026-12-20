# Contributing

Use a current stable Rust toolchain (1.82 or newer). On Ubuntu/Mint the GUI also
needs `libfontconfig-dev` and `libxkbcommon-dev` to build.

```bash
cargo test --no-default-features
cargo clippy --release -- -D warnings
cargo build --release
bash -n install.sh install-renderer.sh scripts/build-release.sh
```

`--no-default-features` builds and tests everything except the Slint window.
Tests generate their fixtures in temporary folders. Translation catalogs must
have identical message IDs and preserve named placeholders in all languages;
a unit test enforces this.

To check the interface without a display:

```bash
NW_SCREENSHOT=/tmp/ui.png ./target/release/ninetales-wallpapers-gui
NW_SCREENSHOT=/tmp/settings.png NW_SCREENSHOT_SETTINGS=1 ./target/release/ninetales-wallpapers-gui
```

Screenshots use your own library and may contain personal artwork: keep them
outside the source tree.

To try the supervisor and player without touching an installed setup, point
`XDG_CONFIG_HOME` and `XDG_STATE_HOME` at temporary folders before running
`ninetales-wallpapers daemon` and the other commands.

Do not upload Steam prefixes, registries, Workshop files, proprietary executables,
user configuration, logs containing personal paths, or character artwork.

Describe desktop versions and the backend when reporting playback bugs. Redact
private paths from diagnostics. Separate dependency discovery, renderer startup,
frame readiness and successful desktop presentation in test reports. Passing unit
tests is not evidence of working GPU / compositor integration.

Changes to subprocess management must preserve argv-based execution, private-prefix
cleanup, failover to the static wallpaper and the absence of automatic restart loops.
