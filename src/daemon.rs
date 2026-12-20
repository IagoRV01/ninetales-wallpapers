//! Session supervisor: owns one playback backend and its pause/mute policy.
//!
//! Event driven: configuration changes (inotify), Hyprland events (socket2),
//! audio stream changes (`pactl subscribe`) and child output wake the loop.
//! A slow heartbeat covers conditions without events (battery, DPMS).

use crate::audio::{self, Pactl, WallpaperAudio};
use crate::config::Config;
use crate::core::{self, Runtime, VERSION};
use crate::hypr::{self, Monitor};
use crate::library;
use crate::util;
use anyhow::{anyhow, Result};
use smithay_client_toolkit::reexports::calloop::generic::Generic;
use smithay_client_toolkit::reexports::calloop::signals::{Signal, Signals};
use smithay_client_toolkit::reexports::calloop::{EventLoop, Interest, LoopHandle, Mode, PostAction, RegistrationToken};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::ffi::CString;
use std::fs::File;
use std::io::Write;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

const HEARTBEAT: Duration = Duration::from_secs(5);
/// Moving or resizing a floating window emits no Hyprland event: re-check coverage.
const COVER_CHECK: Duration = Duration::from_secs(2);
/// A renderer can map its surface before drawing the scene. Stopping it that
/// early freezes an empty frame, so the first pause waits until it has drawn.
const SETTLE: Duration = Duration::from_secs(4);

fn set_nonblocking(fd: RawFd) {
    unsafe {
        let flags = libc::fcntl(fd, libc::F_GETFL);
        libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK);
    }
}

/// Read what is available; Ok(false) at end of file.
fn drain(fd: RawFd, into: &mut Vec<u8>) -> bool {
    let mut buffer = [0u8; 8192];
    loop {
        let count = unsafe { libc::read(fd, buffer.as_mut_ptr() as *mut libc::c_void, buffer.len()) };
        match count {
            0 => return false,
            n if n > 0 => into.extend_from_slice(&buffer[..n as usize]),
            _ => return std::io::Error::last_os_error().kind() == std::io::ErrorKind::WouldBlock,
        }
    }
}

fn take_lines(buffer: &mut Vec<u8>) -> Vec<String> {
    let mut lines = Vec::new();
    while let Some(end) = buffer.iter().position(|&b| b == b'\n') {
        let line: Vec<u8> = buffer.drain(..=end).collect();
        lines.push(String::from_utf8_lossy(&line[..line.len() - 1]).into_owned());
    }
    lines
}

fn inotify() -> Option<OwnedFd> {
    let fd = unsafe { libc::inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC) };
    (fd >= 0).then(|| unsafe { OwnedFd::from_raw_fd(fd) })
}

fn watch(fd: &OwnedFd, dir: &Path) {
    let _ = std::fs::create_dir_all(dir);
    if let Ok(path) = CString::new(dir.as_os_str().as_encoded_bytes()) {
        unsafe { libc::inotify_add_watch(fd.as_raw_fd(), path.as_ptr(), libc::IN_CLOSE_WRITE | libc::IN_MOVED_TO | libc::IN_CREATE) };
    }
}

pub fn on_battery() -> bool {
    let Ok(entries) = std::fs::read_dir("/sys/class/power_supply") else { return false };
    entries.flatten().any(|e| {
        let read = |n: &str| std::fs::read_to_string(e.path().join(n)).map(|s| s.trim().to_string()).unwrap_or_default();
        read("type") == "Battery" && read("status") == "Discharging"
    })
}

pub struct Facts<'a> {
    pub screens: &'a [Monitor],
    pub active: &'a serde_json::Value,
    /// Share of each monitor's usable area hidden by windows (0–1), by name.
    pub covered: &'a [(String, f64)],
    pub battery: bool,
}

pub fn pause_reason(config: &Config, outputs: &[String], facts: &Facts) -> &'static str {
    if config.manual_paused {
        return "Pausado por ti";
    }
    if config.pause_battery && facts.battery {
        return "Pausado para ahorrar batería";
    }
    let selected: Vec<&Monitor> = facts.screens.iter().filter(|s| outputs.contains(&s.name)).collect();
    if !selected.is_empty() && selected.iter().all(|s| !s.dpms) {
        return "Pantalla apagada";
    }
    if config.pause_fullscreen && facts.active.get("fullscreen").and_then(|f| f.as_i64()).unwrap_or(0) >= 1 {
        let monitor = facts.active.get("monitor").and_then(|m| m.as_i64());
        if selected.iter().any(|s| Some(s.id) == monitor) {
            return "Aplicación maximizada o a pantalla completa";
        }
    }
    let hidden = |monitor: &Monitor| {
        let share = facts.covered.iter().find(|(name, _)| name == &monitor.name).map_or(0.0, |(_, share)| *share);
        if config.covered_threshold == 0 { share > 0.0 } else { share * 100.0 >= config.covered_threshold as f64 - 1e-6 }
    };
    if config.pause_covered && !selected.is_empty() && selected.iter().all(|s| hidden(s)) {
        return "Ventanas cubriendo el fondo";
    }
    ""
}

struct Playback {
    child: Child,
    token: Option<RegistrationToken>,
    official: bool,
    started: Instant,
    output: Vec<u8>,
    log: File,
}

pub struct Daemon {
    handle: LoopHandle<'static, Daemon>,
    playback: Option<Playback>,
    launch_source: String,
    paused: bool,
    ready: BTreeSet<String>,
    ready_at: Option<Instant>,
    current: Option<String>,
    outputs: Vec<String>,
    title: String,
    startup_wallpaper: String,
    state: (String, String, bool),
    session: String,
    audio: WallpaperAudio,
    audio_dirty: bool,
    config: Config,
    config_dirty: bool,
    hypr_dirty: bool,
    child_dirty: bool,
    child_error: Option<String>,
    running: bool,
    last_publish: Option<Instant>,
    published: Option<Runtime>,
}

fn caelestia_wallpaper() -> String {
    std::fs::read_to_string(util::home().join(".local/state/caelestia/wallpaper/path.txt")).map(|s| s.trim().to_string()).unwrap_or_default()
}

impl Daemon {
    fn set_state(&mut self, status: &str, detail: impl Into<String>, active: bool) {
        self.state = (status.into(), detail.into(), active);
    }

    fn runtime(&self) -> Runtime {
        Runtime {
            status: self.state.0.clone(),
            detail: self.state.1.clone(),
            active: self.state.2,
            heartbeat: util::now_ms(),
            ready_outputs: self.ready.iter().cloned().collect(),
            output: self.config.output.clone(),
            title: self.title.clone(),
            paused: self.paused,
            pid: std::process::id() as i32,
            renderer_pid: self.playback.as_ref().map_or(0, |p| p.child.id() as i32),
            session: self.session.clone(),
            version: VERSION.into(),
            launch_source: self.launch_source.clone(),
            auto_muted: self.audio.auto_muted,
            audio_error: self.audio.error.clone(),
        }
    }

    /// Write runtime.json when something changed, or as a heartbeat.
    fn publish(&mut self, force: bool) {
        let runtime = self.runtime();
        let changed = self.published.as_ref().is_none_or(|p| Runtime { heartbeat: 0.0, ..p.clone() } != Runtime { heartbeat: 0.0, ..runtime.clone() });
        let due = self.last_publish.is_none_or(|t| t.elapsed() >= HEARTBEAT);
        if (force || changed || due)
            && util::atomic_json(&util::status_file(), &runtime).is_ok() {
                self.last_publish = Some(Instant::now());
                self.published = Some(runtime);
            }
    }

    fn stop_child(&mut self) {
        if let Some(mut playback) = self.playback.take() {
            if let Some(token) = playback.token.take() {
                self.handle.remove(token);
            }
            let pid = playback.child.id() as i32;
            if matches!(playback.child.try_wait(), Ok(None)) {
                unsafe {
                    if self.paused {
                        libc::killpg(pid, libc::SIGCONT);
                    }
                    if playback.official {
                        libc::kill(pid, libc::SIGTERM);
                    } else {
                        libc::killpg(pid, libc::SIGTERM);
                    }
                }
                let limit = Duration::from_secs(if playback.official { 15 } else { 4 });
                let until = Instant::now() + limit;
                while Instant::now() < until && matches!(playback.child.try_wait(), Ok(None)) {
                    std::thread::sleep(Duration::from_millis(25));
                }
                if matches!(playback.child.try_wait(), Ok(None)) {
                    unsafe { libc::killpg(pid, libc::SIGKILL) };
                    let _ = playback.child.wait();
                }
            }
        }
        self.paused = false;
        self.ready.clear();
        self.ready_at = None;
        self.state.2 = false;
        self.publish(true);
    }

    fn start(&mut self, screens: &[Monitor]) -> Result<()> {
        self.stop_child();
        let config = self.config.clone();
        let selection = config.selection.as_ref().ok_or_else(|| anyhow!("Selecciona un fondo."))?;
        let wall = library::wallpaper_from_path(Path::new(&selection.path))?;
        self.outputs = screens.iter().filter(|s| config.output == "*" || s.name == config.output).map(|s| s.name.clone()).collect();
        if self.outputs.is_empty() {
            return Err(anyhow!("El monitor seleccionado no está conectado."));
        }
        self.title = wall.title.clone();
        let official = config.backend == "proton";
        self.launch_source = if official && config.steam_tracking { "steam" } else if official { "proton" } else { "native" }.into();
        let libraries = library::steam_libraries();
        let mut env: HashMap<String, String> = std::env::vars().collect();
        let cli = core::cli_binary().to_string_lossy().into_owned();
        let command: Vec<String> = if official {
            crate::proton::validate(&config, &libraries)?;
            if config.steam_tracking {
                crate::steam::validate(&config, &libraries)?;
                vec![cli, "steam-supervise".into()]
            } else {
                vec![cli, "bridge".into()]
            }
        } else if wall.is_project() {
            // Caelestia's private Qt plugins do not belong to this renderer.
            for key in ["QT_PLUGIN_PATH", "QML_IMPORT_PATH", "QML2_IMPORT_PATH", "QT_QPA_PLATFORMTHEME"] {
                env.remove(key);
            }
            core::scene_command(&wall, &config, &self.outputs, library::find_assets(&config, &libraries).as_deref(), None)?
        } else {
            core::validate_native(&wall)?;
            vec![cli, "player".into()]
        };
        audio::renderer_environment(&mut env);
        let log = util::open_log("renderer.log")?;
        let mut child = Command::new(&command[0])
            .args(&command[1..])
            .env_clear()
            .envs(&env)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(log.try_clone()?)
            .current_dir(util::home())
            .process_group(0)
            .spawn()
            .map_err(|e| anyhow!("{}: {e}", command[0]))?;
        let stdout = child.stdout.take().unwrap();
        set_nonblocking(stdout.as_raw_fd());
        let token = self
            .handle
            .insert_source(Generic::new(stdout, Interest::READ, Mode::Level), |_, fd, daemon: &mut Daemon| {
                let open = daemon.child_output(fd.as_raw_fd());
                Ok(if open { PostAction::Continue } else { PostAction::Remove })
            })
            .map_err(|e| anyhow!("{e}"))?;
        self.audio.begin_playback();
        self.audio_dirty = true;
        self.playback = Some(Playback { child, token: Some(token), official, started: Instant::now(), output: Vec::new(), log });
        self.set_state("cargando", format!("Preparando {}…", wall.title), false);
        self.startup_wallpaper = caelestia_wallpaper();
        self.publish(true);
        Ok(())
    }

    /// Called from the child's pipe source: record events, never remove sources here.
    fn child_output(&mut self, fd: RawFd) -> bool {
        let Some(playback) = self.playback.as_mut() else { return false };
        let open = drain(fd, &mut playback.output);
        for line in take_lines(&mut playback.output) {
            let _ = writeln!(playback.log, "{line}");
            if let Some((_, output)) = line.split_once("NW_READY:") {
                let output = output.trim().to_string();
                if self.outputs.contains(&output) {
                    self.ready.insert(output);
                    self.child_dirty = true;
                }
            } else if let Some((_, error)) = line.split_once("NW_ERROR:") {
                self.child_error = Some(error.trim().to_string());
            }
        }
        if !open || self.child_error.is_some() {
            playback.token = None;
            self.child_dirty = true;
            return false;
        }
        true
    }

    fn evaluate(&mut self, periodic: bool) {
        if !util::session_alive() {
            self.running = false;
            return;
        }
        if self.config_dirty || periodic {
            self.config = Config::load();
            self.config_dirty = false;
        }
        let screens = if self.config.selection.is_some() { hypr::monitors() } else { Vec::new() };
        let outputs: Vec<&str> = screens.iter().filter(|s| self.config.output == "*" || s.name == self.config.output).map(|s| s.name.as_str()).collect();
        let signature = format!("{}{:?}", self.config.playback_signature(), outputs);
        if self.current.as_ref() != Some(&signature) {
            self.current = Some(signature);
            if self.config.selection.is_some() {
                if let Err(error) = self.start(&screens) {
                    self.stop_child();
                    self.set_state("error", error.to_string(), false);
                }
            } else {
                self.stop_child();
                self.set_state("espera", "Fondo de Caelestia activo.", false);
            }
        }
        if let Some(error) = self.child_error.take() {
            self.stop_child();
            self.set_state("error", error, false);
        }
        if self.playback.is_some() {
            self.supervise(&screens);
        }
        self.publish(false);
    }

    fn supervise(&mut self, screens: &[Monitor]) {
        let Some(playback) = self.playback.as_mut() else { return };
        let pid = playback.child.id() as i32;
        if let Ok(Some(status)) = playback.child.try_wait() {
            let code = status.code().map(|c| c.to_string()).unwrap_or_else(|| "señal".into());
            self.stop_child();
            self.set_state("error", format!("El reproductor terminó ({code}). Se conserva el fondo de Caelestia. Consulta renderer.log."), false);
            return;
        }
        let (official, started) = (playback.official, playback.started);
        if self.ready.is_empty() {
            // Hyprland lists a layer only once a surface has been presented.
            let tree = util::process_tree(pid);
            if let Some(layers) = hypr::json("layers") {
                for output in hypr::layer_outputs(&layers, &tree) {
                    if self.outputs.contains(&output) {
                        self.ready.insert(output);
                    }
                }
            }
            if self.ready.is_empty() && started.elapsed() > Duration::from_secs(if official { 240 } else { 60 }) {
                self.stop_child();
                self.set_state("error", "El reproductor no presentó un fondo a tiempo. Consulta renderer.log.", false);
                return;
            }
        }
        let active = hypr::json("activewindow").unwrap_or(serde_json::Value::Null);
        let covered: Vec<(String, f64)> = match self.config.pause_covered.then(|| hypr::json("clients")).flatten() {
            Some(clients) => screens.iter().filter(|s| self.outputs.contains(&s.name)).map(|s| (s.name.clone(), hypr::coverage(s, &clients))).collect(),
            None => Vec::new(),
        };
        let battery = self.config.pause_battery && on_battery();
        let facts = Facts { screens, active: &active, covered: &covered, battery };
        let reason = pause_reason(&self.config, &self.outputs, &facts);
        if !self.ready.is_empty() && self.ready_at.is_none() {
            self.ready_at = Some(Instant::now());
        }
        // Resuming is always immediate; pausing waits until the renderer has drawn.
        if !self.ready.is_empty() && reason.is_empty() == self.paused && (self.paused || self.settled()) {
            let pause = !reason.is_empty();
            let sent = unsafe {
                if official {
                    libc::kill(pid, if pause { libc::SIGUSR1 } else { libc::SIGUSR2 }) == 0
                } else {
                    libc::killpg(pid, if pause { libc::SIGSTOP } else { libc::SIGCONT }) == 0
                }
            };
            if sent {
                self.paused = pause;
            }
        }
        let status = if self.paused { "pausado" } else if self.ready.is_empty() { "cargando" } else { "activo" };
        let detail = if reason.is_empty() || !self.paused { self.title.clone() } else { reason.to_string() };
        self.set_state(status, detail, !self.ready.is_empty());
        if self.audio_dirty || self.audio.next_deadline().is_some() {
            let roots: HashSet<i32> = HashSet::from([pid]);
            self.audio.poll(&self.config, &roots, &mut Pactl, Instant::now());
            self.audio_dirty = false;
        }
        // Choosing a static wallpaper in Caelestia returns control to the shell.
        if caelestia_wallpaper() != self.startup_wallpaper {
            let _ = Config::update(|c| c.selection = None);
            self.config_dirty = true;
        }
    }

    fn settled(&self) -> bool {
        self.ready_at.is_some_and(|t| t.elapsed() >= SETTLE)
    }

    fn settling(&self) -> bool {
        self.playback.is_some() && self.ready_at.is_some_and(|t| t.elapsed() < SETTLE + Duration::from_millis(100))
    }

    fn next_wakeup(&self) -> Duration {
        let mut wait = HEARTBEAT;
        if let Some(ready) = self.ready_at.filter(|_| self.settling()) {
            wait = wait.min((ready + SETTLE).saturating_duration_since(Instant::now()) + Duration::from_millis(50));
        }
        if self.playback.is_some() && self.ready.is_empty() {
            wait = Duration::from_secs(1);
        }
        if self.playback.is_some() && self.config.pause_covered {
            wait = wait.min(COVER_CHECK);
        }
        if let Some(deadline) = self.audio.next_deadline() {
            wait = wait.min(deadline.saturating_duration_since(Instant::now()) + Duration::from_millis(20));
        }
        wait
    }
}

pub fn run() -> Result<()> {
    std::fs::create_dir_all(util::state_dir())?;
    let lock = File::create(util::state_dir().join("daemon.lock"))?;
    if unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        return Ok(());
    }
    let mut event_loop: EventLoop<'static, Daemon> = EventLoop::try_new()?;
    let handle = event_loop.handle();
    let signals = Signals::new(&[Signal::SIGTERM, Signal::SIGINT, Signal::SIGHUP])?;
    handle.insert_source(signals, |_, _, daemon: &mut Daemon| daemon.running = false).map_err(|e| anyhow!("{e}"))?;

    if let Some(fd) = inotify() {
        watch(&fd, &util::config_dir());
        let caelestia = util::home().join(".local/state/caelestia/wallpaper");
        if caelestia.is_dir() {
            watch(&fd, &caelestia);
        }
        handle
            .insert_source(Generic::new(fd, Interest::READ, Mode::Level), |_, fd, daemon: &mut Daemon| {
                let mut events = Vec::new();
                drain(fd.as_raw_fd(), &mut events);
                daemon.config_dirty = true;
                Ok(PostAction::Continue)
            })
            .map_err(|e| anyhow!("{e}"))?;
    }
    if let Some(stream) = hypr::events() {
        stream.set_nonblocking(true)?;
        let mut pending = Vec::new();
        handle
            .insert_source(Generic::new(stream, Interest::READ, Mode::Level), move |_, fd, daemon: &mut Daemon| {
                let open = drain(fd.as_raw_fd(), &mut pending);
                for line in take_lines(&mut pending) {
                    if hypr::relevant_event(line.split(">>").next().unwrap_or("")) {
                        daemon.hypr_dirty = true;
                    }
                }
                if !open {
                    // The compositor closed its socket: the session has ended.
                    daemon.running = false;
                    return Ok(PostAction::Remove);
                }
                Ok(PostAction::Continue)
            })
            .map_err(|e| anyhow!("{e}"))?;
    }
    let mut subscription = audio::subscribe();
    if let Some(stdout) = subscription.as_mut().and_then(|c| c.stdout.take()) {
        set_nonblocking(stdout.as_raw_fd());
        let mut pending = Vec::new();
        handle
            .insert_source(Generic::new(stdout, Interest::READ, Mode::Level), move |_, fd, daemon: &mut Daemon| {
                let open = drain(fd.as_raw_fd(), &mut pending);
                if take_lines(&mut pending).iter().any(|l| audio::is_stream_event(l)) {
                    daemon.audio_dirty = true;
                }
                Ok(if open { PostAction::Continue } else { PostAction::Remove })
            })
            .map_err(|e| anyhow!("{e}"))?;
    }

    let mut daemon = Daemon {
        handle,
        playback: None,
        launch_source: "native".into(),
        paused: false,
        ready: BTreeSet::new(),
        ready_at: None,
        current: None,
        outputs: Vec::new(),
        title: String::new(),
        startup_wallpaper: caelestia_wallpaper(),
        state: ("espera".into(), "Selecciona un fondo.".into(), false),
        session: std::env::var("HYPRLAND_INSTANCE_SIGNATURE").unwrap_or_default(),
        audio: WallpaperAudio::default(),
        audio_dirty: false,
        config: Config::load(),
        config_dirty: true,
        hypr_dirty: false,
        child_dirty: false,
        child_error: None,
        running: true,
        last_publish: None,
        published: None,
    };
    let mut last_periodic = Instant::now();
    let mut last_cover = Instant::now();
    daemon.evaluate(true);
    while daemon.running {
        event_loop.dispatch(Some(daemon.next_wakeup()), &mut daemon)?;
        let periodic = last_periodic.elapsed() >= HEARTBEAT;
        if periodic {
            last_periodic = Instant::now();
        }
        if daemon.playback.is_some() && daemon.config.pause_covered && last_cover.elapsed() >= COVER_CHECK {
            last_cover = Instant::now();
            daemon.hypr_dirty = true;
        }
        let deadline = daemon.audio.next_deadline().is_some_and(|d| Instant::now() >= d);
        let loading = daemon.playback.is_some() && (daemon.ready.is_empty() || daemon.settling());
        if periodic || deadline || loading || daemon.config_dirty || daemon.hypr_dirty || daemon.audio_dirty || daemon.child_dirty {
            daemon.hypr_dirty = false;
            daemon.child_dirty = false;
            daemon.evaluate(periodic);
        }
    }
    daemon.stop_child();
    daemon.set_state("detenido", "Gestor detenido; fondo de Caelestia restaurado.", false);
    daemon.publish(true);
    if let Some(mut child) = subscription {
        let _ = child.kill();
        let _ = child.wait();
    }
    drop(lock);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn monitor(id: i64, name: &str, workspace: i64, dpms: bool) -> Monitor {
        Monitor { id, name: name.into(), width: 1920, height: 1080, scale: 1.0, dpms, workspace, special: 0, x: 0.0, y: 0.0,
                  transform: 0, reserved: [0.0; 4] }
    }

    #[test]
    fn pause_reasons_follow_priority() {
        let mut config = Config::default();
        let screens = [monitor(0, "eDP-1", 1, true), monitor(1, "HDMI-A-1", 2, true)];
        let outputs = vec!["eDP-1".to_string()];
        let active = json!({"fullscreen": 1, "monitor": 0});
        let covered = [("eDP-1".to_string(), 0.4)];
        let facts = Facts { screens: &screens, active: &active, covered: &covered, battery: true };
        assert_eq!(pause_reason(&config, &outputs, &facts), "Aplicación maximizada o a pantalla completa");
        config.pause_battery = true;
        assert_eq!(pause_reason(&config, &outputs, &facts), "Pausado para ahorrar batería");
        config.manual_paused = true;
        assert_eq!(pause_reason(&config, &outputs, &facts), "Pausado por ti");

        let config = Config { pause_fullscreen: false, pause_covered: true, ..Config::default() };
        assert_eq!(pause_reason(&config, &outputs, &facts), "Ventanas cubriendo el fondo");
        let half = Config { covered_threshold: 50, ..config.clone() };
        assert_eq!(pause_reason(&half, &outputs, &facts), "", "40 % does not reach half");
        let other = json!({"fullscreen": 2, "monitor": 1});
        let elsewhere = [("HDMI-A-1".to_string(), 1.0)];
        let facts = Facts { screens: &screens, active: &other, covered: &elsewhere, battery: false };
        assert_eq!(pause_reason(&Config::default(), &outputs, &facts), "");
    }

    #[test]
    fn display_off_pauses_only_when_all_selected_are_off() {
        let screens = [monitor(0, "eDP-1", 1, false), monitor(1, "HDMI-A-1", 2, true)];
        let active = json!({});
        let facts = Facts { screens: &screens, active: &active, covered: &[], battery: false };
        assert_eq!(pause_reason(&Config::default(), &["eDP-1".into()], &facts), "Pantalla apagada");
        assert_eq!(pause_reason(&Config::default(), &["eDP-1".into(), "HDMI-A-1".into()], &facts), "");
    }

    #[test]
    fn splits_complete_lines() {
        let mut buffer = b"NW_READY:eDP-1\npartial".to_vec();
        assert_eq!(take_lines(&mut buffer), vec!["NW_READY:eDP-1".to_string()]);
        assert_eq!(buffer, b"partial");
    }
}
