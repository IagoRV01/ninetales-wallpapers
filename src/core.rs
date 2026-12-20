//! Application-level operations shared by the CLI and the GUI.

use crate::config::Config;
use crate::library::{self, Wallpaper};
use crate::util;
use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

pub const VERSION: &str = env!("CARGO_PKG_VERSION");

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct Runtime {
    pub status: String,
    pub active: bool,
    pub detail: String,
    pub heartbeat: f64,
    pub ready_outputs: Vec<String>,
    pub output: String,
    pub title: String,
    pub paused: bool,
    pub pid: i32,
    pub renderer_pid: i32,
    pub session: String,
    pub version: String,
    pub launch_source: String,
    pub auto_muted: bool,
    pub audio_error: String,
}

impl Runtime {
    pub fn stopped() -> Runtime {
        Runtime {
            status: "detenido".into(),
            detail: "El gestor de fondos no está en ejecución.".into(),
            ..Default::default()
        }
    }
}

pub fn status() -> Runtime {
    let state: Runtime = util::read_json(&util::status_file())
        .and_then(|v| serde_json::from_value(v).ok())
        .unwrap_or_default();
    if util::now_ms() - state.heartbeat > 15_000.0 {
        return Runtime::stopped();
    }
    state
}

/// The CLI binary that hosts the daemon, player and Steam wrapper.
pub fn cli_binary() -> PathBuf {
    let current = std::env::current_exe().unwrap_or_else(|_| util::home().join(".local/bin/ninetales-wallpapers"));
    if current.file_name().is_some_and(|n| n == "ninetales-wallpapers") {
        return current;
    }
    let sibling = current.with_file_name("ninetales-wallpapers");
    if util::is_executable(&sibling) {
        sibling
    } else {
        util::home().join(".local/bin/ninetales-wallpapers")
    }
}

pub fn renderer_path() -> Option<PathBuf> {
    let local = util::home().join(".local/bin/linux-wallpaperengine");
    if util::is_executable(&local) {
        return Some(local);
    }
    util::which("linux-wallpaperengine")
}

pub fn ffmpeg() -> Option<PathBuf> {
    util::which("ffmpeg")
}

pub fn scene_command(wall: &Wallpaper, config: &Config, outputs: &[String], assets: Option<&Path>, binary: Option<&Path>) -> Result<Vec<String>> {
    let binary = binary.map(Path::to_path_buf).or_else(renderer_path).context("Falta el motor de escenas. Pulsa «Instalar motor de escenas».")?;
    let Some(assets) = assets else {
        bail!("Instala Wallpaper Engine desde Steam para disponer de sus recursos (assets).");
    };
    config.validate_playback()?;
    // The supervisor owns automatic muting for every backend; the renderer's own
    // detector also counts paused/muted foreign streams and fullscreen windows.
    let mut command = vec![
        binary.to_string_lossy().into_owned(), "--assets-dir".into(), assets.to_string_lossy().into_owned(),
        "--fps".into(), config.fps.to_string(), "--layer".into(), "background".into(),
        "--no-fullscreen-pause".into(), "--noautomute".into(),
    ];
    if config.muted {
        command.push("--silent".into());
    } else {
        // SDL uses 0..128: 128 is unity gain, matching the native player.
        command.extend(["--volume".into(), "128".into()]);
    }
    if outputs.is_empty() {
        bail!("No hay monitores Wayland disponibles.");
    }
    for output in outputs {
        command.extend(["--screen-root".into(), output.clone(), "--bg".into(), wall.path.clone(), "--scaling".into(), config.scaling.clone()]);
    }
    Ok(command)
}

/// Start (or upgrade) the session supervisor. Returns once a matching one runs.
pub fn ensure_daemon() -> Result<()> {
    let session = std::env::var("HYPRLAND_INSTANCE_SIGNATURE").unwrap_or_default();
    if session.is_empty() || std::env::var_os("WAYLAND_DISPLAY").is_none() {
        bail!("Abre el gestor dentro de tu sesión de Hyprland.");
    }
    let mut stopping = false;
    let mut finished = false;
    for _ in 0..36 {
        let current = status();
        if current.status == "detenido" {
            finished = true;
            break;
        }
        if current.session == session {
            if current.version == VERSION {
                return Ok(());
            }
            // Replace a previous release (including the Python supervisor) gracefully.
            if !stopping {
                if !util::is_our_process(current.pid, "daemon") {
                    if util::own_process_args(current.pid).is_none() {
                        finished = true;
                        break;
                    }
                    bail!("El PID anterior no pertenece al gestor de fondos.");
                }
                util::send_signal(current.pid, libc::SIGTERM);
                stopping = true;
            }
        }
        // A supervisor from an earlier session gets time to close its players.
        std::thread::sleep(Duration::from_millis(500));
    }
    if !finished {
        bail!("El gestor de la sesión anterior todavía se está cerrando. Prueba de nuevo en unos segundos.");
    }
    spawn_detached(&cli_binary(), &["daemon"], "daemon.log")
}

pub fn spawn_detached(program: &Path, args: &[&str], log: &str) -> Result<()> {
    use std::os::unix::process::CommandExt;
    let out = util::open_log(log)?;
    let err = out.try_clone()?;
    Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(out)
        .stderr(err)
        .current_dir(util::home())
        .process_group(0)
        .spawn()
        .with_context(|| format!("{}", program.display()))?;
    Ok(())
}

/// Validate a wallpaper against the chosen backend, select it and start playback.
pub fn apply(path: &Path, change: impl FnOnce(&mut Config)) -> Result<Wallpaper> {
    let wall = library::wallpaper_from_path(path)?;
    let mut config = Config::load();
    change(&mut config);
    config.validate_playback()?;
    let libraries = library::steam_libraries();
    if config.backend == "proton" {
        crate::proton::validate(&config, &libraries)?;
        if config.steam_tracking {
            crate::steam::validate(&config, &libraries)?;
        }
    } else if wall.is_project() {
        scene_command(&wall, &config, &["comprobacion".into()], library::find_assets(&config, &libraries).as_deref(), None)?;
    } else {
        validate_native(&wall)?;
    }
    config.selection = Some(wall.clone());
    config.manual_paused = false;
    config.generation = util::now_ns();
    config.save()?;
    ensure_daemon()?;
    Ok(wall)
}

pub fn validate_native(wall: &Wallpaper) -> Result<()> {
    if wall.kind == "video" && ffmpeg().is_none() {
        bail!("Se necesita ffmpeg para reproducir vídeos.");
    }
    Ok(())
}

pub fn stop() -> Result<()> {
    Config::update(|c| {
        c.selection = None;
        c.manual_paused = false;
    })?;
    ensure_daemon()
}

pub fn toggle_pause() -> Result<bool> {
    let config = Config::update(|c| c.manual_paused = !c.manual_paused)?;
    if config.selection.is_some() {
        ensure_daemon()?;
    }
    Ok(config.manual_paused)
}

pub fn open_uri(uri: &str) -> Result<()> {
    let opener = util::which("xdg-open").or_else(|| util::which("gio")).context("xdg-open")?;
    let mut command = Command::new(&opener);
    if opener.ends_with("gio") {
        command.arg("open");
    }
    command.arg(uri).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
    use std::os::unix::process::CommandExt;
    command.process_group(0).spawn()?;
    Ok(())
}

/// Open a terminal running `argv` for actions that need the user's password.
pub fn terminal(title: &str, argv: &[&str], hold: bool) -> Result<()> {
    use std::os::unix::process::CommandExt;
    let env = crate::desktop::desktop_environment(None);
    let (program, mut args): (PathBuf, Vec<String>) = if let Some(kitty) = util::which("kitty") {
        let mut a = vec!["--title".to_string(), title.to_string()];
        if hold {
            a.insert(0, "--hold".into());
        }
        (kitty, a)
    } else if let Some(foot) = util::which("foot") {
        let mut a = vec!["--title".to_string(), title.to_string()];
        if hold {
            a.insert(0, "--hold".into());
        }
        (foot, a)
    } else {
        bail!("No se encontró un terminal (kitty o foot).");
    };
    args.extend(argv.iter().map(|s| s.to_string()));
    Command::new(program).args(args).env_clear().envs(env).process_group(0).spawn()?;
    Ok(())
}
