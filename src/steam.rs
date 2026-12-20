//! Steam integration: opening Steam, the launch option and the Steam-owned
//! lifecycle of the official renderer. Setting an AppID or running Proton
//! directly is never described as Steam playtime tracking.

use crate::config::Config;
use crate::library;
use crate::util::{self, signals};
use crate::vdf;
use anyhow::{bail, Context, Result};
use serde::Serialize;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const SESSION_ENV: [&str; 7] = ["WAYLAND_DISPLAY", "HYPRLAND_INSTANCE_SIGNATURE", "XDG_RUNTIME_DIR", "DISPLAY",
                                "DBUS_SESSION_BUS_ADDRESS", "NW_QT_PREFIX", "NW_QUICKSHELL"];

fn request_file() -> PathBuf {
    util::state_dir().join("steam-request.json")
}

fn runtime_file() -> PathBuf {
    util::state_dir().join("steam-bridge.json")
}

pub fn open_steam(section: &str) -> Result<()> {
    let url = match section {
        "workshop" => "steam://openurl/https://steamcommunity.com/app/431960/workshop/",
        "wallpaper-engine" => "steam://rungameid/431960",
        "properties" => "steam://gameproperties/431960",
        "downloads" => "steam://open/downloads",
        _ => bail!("Sección de Steam no válida."),
    };
    let local = util::home().join(".local/bin/steam");
    let launcher = if util::is_executable(&local) {
        local
    } else {
        util::which("steam")
            .or_else(|| Some(PathBuf::from("/usr/games/steam")).filter(|p| p.is_file()))
            .context("No se encuentra Steam. Ábrelo desde tu lanzador de aplicaciones.")?
    };
    let log = util::open_log("steam-launch.log")?;
    use std::os::unix::process::CommandExt;
    Command::new(launcher)
        .arg(url)
        .env_clear()
        .envs(crate::desktop::desktop_environment(None))
        .stdin(Stdio::null())
        .stdout(log.try_clone()?)
        .stderr(log)
        .process_group(0)
        .spawn()?;
    Ok(())
}

pub fn launch_options() -> String {
    let launcher = util::home().join(".local/bin/ninetales-wallpapers");
    format!("{} steam-wrapper -- %command%", shell_quote(&launcher.to_string_lossy()))
}

pub fn shell_quote(text: &str) -> String {
    if !text.is_empty() && text.bytes().all(|b| b.is_ascii_alphanumeric() || b"@%+=:,./-_".contains(&b)) {
        text.to_string()
    } else {
        format!("'{}'", text.replace('\'', "'\"'\"'"))
    }
}

/// The most recent account's local configuration, without exposing account names.
pub fn preferences(libraries: &[PathBuf]) -> Option<PathBuf> {
    for library in libraries {
        let candidates: Vec<PathBuf> = std::fs::read_dir(library.join("userdata"))
            .into_iter()
            .flatten()
            .flatten()
            .map(|e| e.path().join("config/localconfig.vdf"))
            .filter(|p| p.is_file())
            .collect();
        if candidates.len() == 1 {
            return candidates.into_iter().next();
        }
        let Ok(users) = vdf::parse_file(&library.join("config/loginusers.vdf")) else { continue };
        for (account, data) in users.get("users").and_then(vdf::Vdf::map).into_iter().flatten() {
            if data.get("MostRecent").and_then(vdf::Vdf::str) == Some("1") {
                if let Ok(id) = account.parse::<u64>() {
                    let path = library.join("userdata").join((id.wrapping_sub(76561197960265728)).to_string()).join("config/localconfig.vdf");
                    if path.is_file() {
                        return Some(path);
                    }
                }
            }
        }
    }
    None
}

#[derive(Clone, Debug, Serialize)]
pub struct Info {
    pub configured: bool,
    pub launch_options: String,
    pub playtime_minutes: Option<u64>,
}

pub fn info(libraries: &[PathBuf]) -> Info {
    let mut options = String::new();
    let mut minutes = None;
    if let Some(data) = preferences(libraries).and_then(|p| vdf::parse_file(&p).ok()) {
        let app = ["UserLocalConfigStore", "Software", "Valve", "Steam", "apps", "431960"]
            .iter()
            .try_fold(&data, |node, key| node.get_ci(key));
        if let Some(app) = app {
            options = app.get("LaunchOptions").and_then(vdf::Vdf::str).unwrap_or_default().to_string();
            minutes = app.get("Playtime").or_else(|| app.get("playtime")).and_then(vdf::Vdf::str).and_then(|m| m.parse::<i64>().ok()).map(|m| m.max(0) as u64);
        }
    }
    let expected = launch_options();
    Info { configured: options.trim() == expected, launch_options: expected, playtime_minutes: minutes }
}

pub fn validate(config: &Config, libraries: &[PathBuf]) -> Result<()> {
    crate::proton::validate(config, libraries)?;
    if !info(libraries).configured {
        bail!("Configura primero el inicio desde Steam en Ajustes → Steam.");
    }
    Ok(())
}

fn bridge_signal(state: &Value, signal: i32) -> bool {
    let pid = state.get("pid").and_then(Value::as_i64).unwrap_or(0) as i32;
    util::is_our_process(pid, "steam-wrapper") && util::send_signal(pid, signal)
}

/// Daemon child for "Official · Steam": ask Steam to launch the wrapper and relay its state.
pub fn supervise() -> Result<()> {
    signals::install_all();
    let config = Config::load();
    let libraries = library::steam_libraries();
    validate(&config, &libraries)?;
    let request_id = util::random_hex(24);
    let environment: serde_json::Map<String, Value> =
        SESSION_ENV.iter().filter_map(|k| Some((k.to_string(), Value::String(std::env::var(k).ok()?)))).collect();
    util::atomic_json(&request_file(), &json!({"id": request_id, "created": util::now_secs(), "environment": environment}))?;
    open_steam("wallpaper-engine")?;
    let result = relay(&request_id);
    // Invalidate the request before stopping its wrapper; a delayed launch must not run it.
    if util::read_json(&request_file()).and_then(|r| r.get("id").cloned()) == Some(json!(request_id)) {
        let _ = std::fs::remove_file(request_file());
    }
    let state = util::read_json(&runtime_file()).unwrap_or(Value::Null);
    if state.get("request_id") == Some(&json!(request_id)) {
        bridge_signal(&state, libc::SIGTERM);
        let until = Instant::now() + Duration::from_secs(12);
        while Instant::now() < until {
            let current = util::read_json(&runtime_file()).unwrap_or(Value::Null);
            if current.get("request_id") != Some(&json!(request_id)) || current.get("stopped") == Some(&json!(true)) {
                break;
            }
            std::thread::sleep(Duration::from_millis(200));
        }
    }
    result
}

fn relay(request_id: &str) -> Result<()> {
    let mut ready = std::collections::BTreeSet::new();
    let started = Instant::now();
    let mut connected = false;
    let mut pending_pause = None;
    while !signals::terminating() {
        if let Some(pause) = signals::take_pause() {
            pending_pause = Some(pause);
        }
        let state = util::read_json(&runtime_file()).unwrap_or(Value::Null);
        if state.get("request_id").and_then(Value::as_str) == Some(request_id) {
            connected = true;
            if util::now_secs() - state.get("heartbeat").and_then(Value::as_f64).unwrap_or(0.0) > 10.0 {
                bail!("La sesión de Wallpaper Engine en Steam dejó de responder.");
            }
            if let Some(error) = state.get("error").and_then(Value::as_str).filter(|e| !e.is_empty()) {
                bail!("{error}");
            }
            if state.get("stopped") == Some(&json!(true)) {
                bail!("Wallpaper Engine se cerró desde Steam.");
            }
            for output in state.get("ready_outputs").and_then(Value::as_array).into_iter().flatten() {
                if let Some(output) = output.as_str() {
                    if ready.insert(output.to_string()) {
                        println!("NW_READY:{output}");
                    }
                }
            }
            if let Some(pause) = pending_pause.take() {
                bridge_signal(&state, if pause { libc::SIGUSR1 } else { libc::SIGUSR2 });
            }
        }
        if !connected && started.elapsed() > Duration::from_secs(100) {
            bail!("Steam no inició la integración. Detén Wallpaper Engine en Steam, revisa sus opciones de lanzamiento y vuelve a aplicar.");
        }
        signals::sleep(0.5);
    }
    Ok(())
}

/// Steam launch option entry point: `ninetales-wallpapers steam-wrapper -- %command%`.
pub fn wrapper(command: Vec<String>) -> Result<i32> {
    let result = run_wrapper(command);
    if let Err(error) = &result {
        let _ = util::atomic_json(&util::state_dir().join("steam-wrapper-error.json"),
                                  &json!({"time": util::now_secs(), "error": error.to_string()}));
    }
    result
}

fn run_wrapper(command: Vec<String>) -> Result<i32> {
    if command.is_empty() || std::env::var("SteamAppId").as_deref() != Ok("431960") {
        bail!("Abre Wallpaper Engine desde Steam con las opciones indicadas en Ajustes.");
    }
    let request = util::read_json(&request_file()).unwrap_or(Value::Null);
    let id = request.get("id").and_then(Value::as_str).unwrap_or("").to_string();
    let age = util::now_secs() - request.get("created").and_then(Value::as_f64).unwrap_or(0.0);
    if id.is_empty() || !(0.0..180.0).contains(&age) {
        // Ordinary Play in Steam keeps its behaviour: run the genuine command unchanged.
        use std::os::unix::process::CommandExt;
        let error = Command::new(&command[0]).args(&command[1..]).exec();
        bail!("{}: {error}", command[0]);
    }
    if let Some(environment) = request.get("environment").and_then(Value::as_object) {
        for key in SESSION_ENV {
            if let Some(value) = environment.get(key).and_then(Value::as_str) {
                std::env::set_var(key, value);
            }
        }
    }
    std::env::set_var("NW_STEAM_BRIDGE", "1");
    if !util::session_alive() {
        bail!("La solicitud no pertenece a una sesión activa de Hyprland.");
    }
    signals::install_all();
    let state = Arc::new(Mutex::new(json!({"request_id": id, "pid": std::process::id(), "ready_outputs": [],
                                          "stopped": false, "error": "", "launch_source": "steam"})));
    let finished = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let publisher = {
        let (state, finished) = (state.clone(), finished.clone());
        std::thread::spawn(move || {
            while !finished.load(std::sync::atomic::Ordering::SeqCst) {
                let mut snapshot = state.lock().unwrap().clone();
                snapshot["heartbeat"] = util::now_secs().into();
                let _ = util::atomic_json(&runtime_file(), &snapshot);
                for _ in 0..10 {
                    if finished.load(std::sync::atomic::Ordering::SeqCst) {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(100));
                }
            }
        })
    };
    let log = util::open_log("official-renderer.log")?;
    let ready_state = state.clone();
    let outcome = crate::bridge::Bridge::new(log).run(&mut |output: &str| {
        let mut state = ready_state.lock().unwrap();
        let list = state["ready_outputs"].as_array_mut().unwrap();
        if !list.iter().any(|o| o == output) {
            list.push(output.into());
        }
    });
    if let Err(error) = &outcome {
        state.lock().unwrap()["error"] = error.to_string().into();
    }
    finished.store(true, std::sync::atomic::Ordering::SeqCst);
    let _ = publisher.join();
    let mut snapshot = state.lock().unwrap().clone();
    snapshot["stopped"] = true.into();
    snapshot["heartbeat"] = util::now_secs().into();
    util::atomic_json(&runtime_file(), &snapshot)?;
    outcome.map(|_| 0)
}

pub fn launcher_path() -> PathBuf {
    Path::new(&util::home()).join(".local/bin/ninetales-wallpapers")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quotes_launch_option_paths() {
        assert_eq!(shell_quote("/home/u/.local/bin/x"), "/home/u/.local/bin/x");
        assert_eq!(shell_quote("/home/a b/x"), "'/home/a b/x'");
        assert_eq!(shell_quote("it's"), "'it'\"'\"'s'");
        assert!(launch_options().ends_with(" steam-wrapper -- %command%"));
    }
}
