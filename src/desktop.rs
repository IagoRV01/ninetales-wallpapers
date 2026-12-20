//! Resolve Steam's real Xwayland environment without guessing a display number.
//!
//! Also the standalone user-local Steam launcher (`steam-launch`). It never
//! changes X server access control, reads authentication cookies or selects
//! another user's server. The renderer's private Xvfb environment is separate.

use crate::util;
use std::collections::HashMap;
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

const QT_PRIVATE: [&str; 4] = ["QT_PLUGIN_PATH", "QML_IMPORT_PATH", "QML2_IMPORT_PATH", "QT_QPA_PLATFORMTHEME"];

pub type Env = HashMap<String, String>;

#[derive(Clone, Debug, PartialEq)]
pub struct Server {
    pub display: String,
    pub authority: Option<String>,
    pub score: u8,
}

fn session_pid(env: &Env) -> Option<i32> {
    let runtime = env.get("XDG_RUNTIME_DIR")?;
    let signature = env.get("HYPRLAND_INSTANCE_SIGNATURE")?;
    if signature.contains('/') {
        return None;
    }
    let text = fs::read_to_string(Path::new(runtime).join("hypr").join(signature).join("hyprland.lock")).ok()?;
    text.lines().next()?.trim().parse().ok()
}

fn is_display(arg: &str) -> bool {
    let Some(rest) = arg.strip_prefix(':') else { return false };
    let (number, screen) = rest.split_once('.').unwrap_or((rest, "0"));
    !number.is_empty() && number.bytes().all(|b| b.is_ascii_digit()) && !screen.is_empty() && screen.bytes().all(|b| b.is_ascii_digit())
}

pub fn xwayland_servers(env: &Env, proc_root: &Path, uid: u32) -> Vec<Server> {
    let compositor = session_pid(env);
    let mut servers = Vec::new();
    let Ok(entries) = fs::read_dir(proc_root) else { return servers };
    for entry in entries.flatten() {
        let process = entry.path();
        if !entry.file_name().to_string_lossy().bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        let Ok(meta) = fs::metadata(&process) else { continue };
        if meta.uid() != uid || fs::read_to_string(process.join("comm")).map(|c| c.trim() != "Xwayland").unwrap_or(true) {
            continue;
        }
        let Ok(raw) = fs::read(process.join("cmdline")) else { continue };
        let argv: Vec<String> = raw.split(|&b| b == 0).filter(|a| !a.is_empty()).map(|a| String::from_utf8_lossy(a).into_owned()).collect();
        let Some(display) = argv.iter().skip(1).find(|a| is_display(a)).cloned() else { continue };
        let mut values = HashMap::new();
        if let Ok(environ) = fs::read(process.join("environ")) {
            for item in environ.split(|&b| b == 0) {
                if let Some(eq) = item.iter().position(|&b| b == b'=') {
                    let key = String::from_utf8_lossy(&item[..eq]).into_owned();
                    if key == "WAYLAND_DISPLAY" || key == "HYPRLAND_INSTANCE_SIGNATURE" {
                        values.insert(key, String::from_utf8_lossy(&item[eq + 1..]).into_owned());
                    }
                }
            }
        }
        let parent = fs::read_to_string(process.join("status")).ok().and_then(|s| {
            s.lines().find(|l| l.starts_with("PPid:")).and_then(|l| l.split_whitespace().nth(1)?.parse::<i32>().ok())
        });
        let same = |key: &str| env.get(key).filter(|v| !v.is_empty()).is_some_and(|v| values.get(key) == Some(v));
        let score = if compositor.is_some() && parent == compositor || same("HYPRLAND_INSTANCE_SIGNATURE") {
            3
        } else if same("WAYLAND_DISPLAY") {
            2
        } else {
            // An unscoped server can belong to another login of the same user.
            continue;
        };
        let authority = argv.iter().position(|a| a == "-auth").and_then(|i| argv.get(i + 1)).cloned();
        servers.push(Server { display, authority, score });
    }
    servers.sort_by_key(|s| std::cmp::Reverse(s.score));
    servers
}

pub fn display_works(env: &Env) -> bool {
    let (Some(probe), Some(display)) = (util::which("xdpyinfo"), env.get("DISPLAY")) else { return false };
    let Ok(mut child) = Command::new(probe)
        .args(["-display", display])
        .env_clear()
        .envs(env)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    else {
        return false;
    };
    for _ in 0..40 {
        if let Ok(Some(status)) = child.try_wait() {
            return status.success();
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    let _ = child.kill();
    let _ = child.wait();
    false
}

pub fn desktop_environment(environ: Option<Env>) -> Env {
    let env = environ.unwrap_or_else(|| std::env::vars().collect());
    let servers = if env.contains_key("WAYLAND_DISPLAY") || env.contains_key("HYPRLAND_INSTANCE_SIGNATURE") {
        xwayland_servers(&env, Path::new("/proc"), unsafe { libc::getuid() })
    } else {
        vec![]
    };
    resolve_environment(env, &servers, &display_works)
}

pub fn resolve_environment(mut env: Env, servers: &[Server], probe: &dyn Fn(&Env) -> bool) -> Env {
    for key in QT_PRIVATE {
        env.remove(key);
    }
    if !env.contains_key("WAYLAND_DISPLAY") && !env.contains_key("HYPRLAND_INSTANCE_SIGNATURE") {
        return env;
    }
    // Prefer the compositor's own server over a stale inherited DISPLAY. Try only
    // authentication paths supplied by that server or session.
    for server in servers {
        let mut authorities: Vec<Option<String>> = match &server.authority {
            Some(a) => vec![Some(a.clone())],
            None => vec![env.get("XAUTHORITY").cloned(), None],
        };
        authorities.dedup();
        for authority in authorities {
            let mut candidate = env.clone();
            candidate.insert("DISPLAY".into(), server.display.clone());
            match authority {
                Some(a) => candidate.insert("XAUTHORITY".into(), a),
                None => candidate.remove("XAUTHORITY"),
            };
            if probe(&candidate) {
                return candidate;
            }
        }
    }
    // A working inherited display, or a failed probe, keeps the original values.
    env
}

/// Standalone Steam launcher used by `~/.local/bin/steam` on Hyprland.
pub fn steam_launch(args: Vec<String>) -> i32 {
    use std::os::unix::process::CommandExt;
    let original: Env = std::env::vars().collect();
    let servers = if original.contains_key("WAYLAND_DISPLAY") || original.contains_key("HYPRLAND_INSTANCE_SIGNATURE") {
        xwayland_servers(&original, Path::new("/proc"), unsafe { libc::getuid() })
    } else {
        vec![]
    };
    let env = resolve_environment(original.clone(), &servers, &display_works);
    // Diagnostics contain session routing only, never cookies or credentials.
    let state = env.get("XDG_STATE_HOME").map(PathBuf::from).unwrap_or_else(|| util::home().join(".local/state"));
    let _ = util::atomic_json(&state.join("steam-mint/last-launch.json"), &serde_json::json!({
        "time": util::now_secs(), "display": env.get("DISPLAY").cloned().unwrap_or_default(),
        "inherited_display": original.get("DISPLAY").cloned().unwrap_or_default(),
        "session_xwayland_displays": servers.iter().map(|s| s.display.clone()).collect::<Vec<_>>(),
        "wayland_display": env.get("WAYLAND_DISPLAY").cloned().unwrap_or_default(),
        "xauthority_configured": env.contains_key("XAUTHORITY"),
        "session": env.get("HYPRLAND_INSTANCE_SIGNATURE").cloned().unwrap_or_default(),
    }));
    for candidate in ["/usr/bin/steam", "/usr/games/steam"] {
        if util::is_executable(Path::new(candidate)) {
            let error = Command::new(candidate).args(&args).env_clear().envs(&env).exec();
            eprintln!("{candidate}: {error}");
            return 1;
        }
    }
    let client = util::home().join(".local/share/Steam/steam.sh");
    if client.is_file() {
        let error = Command::new("/usr/bin/bash").arg(client).args(&args).env_clear().envs(&env).exec();
        eprintln!("steam.sh: {error}");
        return 1;
    }
    eprintln!("Steam is not installed. Install the Steam client first.");
    1
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env(pairs: &[(&str, &str)]) -> Env {
        pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()
    }

    #[test]
    fn prefers_session_server_and_its_authority() {
        let base = env(&[("WAYLAND_DISPLAY", "wayland-1"), ("DISPLAY", ":9"), ("QT_PLUGIN_PATH", "/x")]);
        let servers = vec![Server { display: ":1".into(), authority: Some("/run/a".into()), score: 3 }];
        let result = resolve_environment(base, &servers, &|e| e["DISPLAY"] == ":1");
        assert_eq!(result["DISPLAY"], ":1");
        assert_eq!(result["XAUTHORITY"], "/run/a");
        assert!(!result.contains_key("QT_PLUGIN_PATH"));
    }

    #[test]
    fn failed_probes_keep_inherited_values() {
        let base = env(&[("WAYLAND_DISPLAY", "wayland-1"), ("DISPLAY", ":9"), ("XAUTHORITY", "/x")]);
        let servers = vec![Server { display: ":1".into(), authority: None, score: 2 }];
        let result = resolve_environment(base, &servers, &|_| false);
        assert_eq!((result["DISPLAY"].as_str(), result["XAUTHORITY"].as_str()), (":9", "/x"));
    }

    #[test]
    fn recognises_display_arguments() {
        assert!(is_display(":0"));
        assert!(is_display(":12.0"));
        assert!(!is_display(":a"));
        assert!(!is_display("0"));
    }
}
