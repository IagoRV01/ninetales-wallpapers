//! Discovery and command planning for the optional, experimental Windows backend.

use crate::config::Config;
use crate::library;
use crate::util;
use anyhow::{bail, Result};
use serde::Serialize;
use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

#[derive(Clone, Debug, Default, Serialize)]
pub struct Found {
    pub exe: String,
    pub proton: String,
    pub steam: String,
    pub dependencies: BTreeMap<String, String>,
}

pub fn windows_path(path: &Path) -> String {
    format!("Z:{}", util::resolve(path).to_string_lossy().replace('/', "\\"))
}

fn sorted_glob(dir: &Path, prefix: &str, file: &str) -> Vec<PathBuf> {
    let mut result: Vec<PathBuf> = fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().starts_with(prefix))
        .map(|e| e.path().join(file))
        .collect();
    result.sort();
    result.reverse();
    result
}

pub fn discover(config: &Config, libraries: &[PathBuf]) -> Found {
    let mut executables: Vec<PathBuf> = config.official_exe.iter().map(|p| util::expand_user(p)).collect();
    for engine in library::engine_directories(libraries) {
        executables.push(engine.join("wallpaper64.exe"));
        executables.push(engine.join("distribution/wallpaper64.exe"));
    }
    let mut runners: Vec<PathBuf> = config.proton_path.iter().map(|p| util::expand_user(p)).collect();
    for library in libraries {
        let common = library.join("steamapps/common");
        runners.push(common.join("Proton - Experimental/proton"));
        runners.extend(sorted_glob(&common, "Proton ", "proton"));
        runners.extend(sorted_glob(&library.join("compatibilitytools.d"), "", "proton"));
    }
    let steam = libraries.iter().find(|p| p.join("steam.sh").is_file()).or(libraries.first());
    Found {
        exe: executables.iter().find(|p| p.is_file()).map(|p| util::resolve(p).to_string_lossy().into_owned()).unwrap_or_default(),
        proton: runners.iter().find(|p| util::is_executable(p)).map(|p| util::resolve(p).to_string_lossy().into_owned()).unwrap_or_default(),
        steam: steam.map(|s| s.to_string_lossy().into_owned()).unwrap_or_default(),
        dependencies: ["Xvfb"]
            .iter()
            .map(|n| (n.to_string(), util::which(n).map(|p| p.to_string_lossy().into_owned()).unwrap_or_default()))
            .collect(),
    }
}

pub fn validate(config: &Config, libraries: &[PathBuf]) -> Result<Found> {
    let found = discover(config, libraries);
    let mut missing: Vec<String> = found.dependencies.iter().filter(|(_, p)| p.is_empty()).map(|(n, _)| n.clone()).collect();
    if found.exe.is_empty() {
        missing.push("Wallpaper Engine de Steam (wallpaper64.exe)".into());
    }
    if found.proton.is_empty() {
        missing.push("Proton de Steam".into());
    }
    if !missing.is_empty() {
        bail!("Motor oficial: falta {}. Consulta docs/proton.md.", missing.join(", "));
    }
    Ok(found)
}

/// Assemble the resource layout an uninstalled Steam distribution expects.
///
/// Running the executable inside `distribution` makes relative resources
/// disappear. Use an exact local copy and resource links; never alter Steam files.
pub fn prepare_application(found: &Found, config: &Config, directory: &Path) -> Result<Found> {
    let source = PathBuf::from(&found.exe);
    let Some(parent) = source.parent() else { return Ok(found.clone()) };
    if parent.file_name().is_none_or(|n| n != "distribution") {
        return Ok(found.clone());
    }
    let engine = parent.parent().unwrap_or(parent);
    if !engine.join("assets/shaders/HLSL/dx11fallback.vert").is_file() {
        bail!("Faltan recursos de Wallpaper Engine. Verifica sus archivos en Steam.");
    }
    fs::create_dir_all(directory)?;
    let name = source.file_name().unwrap_or_default();
    let target = directory.join(name);
    let src_meta = fs::metadata(&source)?;
    let stale = fs::metadata(&target).map_or(true, |m| m.len() != src_meta.len() || m.mtime() != src_meta.mtime() || m.mtime_nsec() != src_meta.mtime_nsec());
    if stale {
        let staged = directory.join(format!(".{}.new", name.to_string_lossy()));
        fs::copy(&source, &staged)?;
        let times = [
            libc::timespec { tv_sec: src_meta.atime(), tv_nsec: src_meta.atime_nsec() },
            libc::timespec { tv_sec: src_meta.mtime(), tv_nsec: src_meta.mtime_nsec() },
        ];
        let c_path = std::ffi::CString::new(staged.to_string_lossy().as_bytes())?;
        unsafe { libc::utimensat(libc::AT_FDCWD, c_path.as_ptr(), times.as_ptr(), 0) };
        fs::rename(&staged, &target)?;
    }
    let mut links: Vec<(&str, PathBuf)> = vec![("bin", parent.join("bin")), ("plugins", parent.join("plugins"))];
    for name in ["assets", "projects", "ui", "locale", "locales"] {
        links.push((name, engine.join(name)));
    }
    for (name, origin) in links {
        if !origin.is_dir() {
            continue;
        }
        let link = directory.join(name);
        let origin = util::resolve(&origin);
        if let Ok(meta) = fs::symlink_metadata(&link) {
            if meta.file_type().is_symlink() {
                if util::resolve(&link) == origin {
                    continue;
                }
                fs::remove_file(&link)?;
            } else {
                bail!("La carpeta del motor contiene un recurso no administrado: {name}");
            }
        }
        std::os::unix::fs::symlink(&origin, &link)?;
    }
    let config_path = directory.join("config.json");
    let mut data = util::read_json(&config_path)
        .filter(|v| v.is_object())
        .or_else(|| util::read_json(&engine.join("config.json")).filter(|v| v.is_object()))
        .unwrap_or_else(|| serde_json::json!({}));
    data["?installdirectory"] = windows_path(directory).into();
    let user = data
        .as_object_mut()
        .unwrap()
        .entry("steamuser")
        .or_insert_with(|| serde_json::json!({}));
    if !user.is_object() {
        *user = serde_json::json!({});
    }
    let general = user.as_object_mut().unwrap().entry("general").or_insert_with(|| serde_json::json!({}));
    if !general.is_object() {
        *general = serde_json::json!({});
    }
    let user = general.as_object_mut().unwrap().entry("user").or_insert_with(|| serde_json::json!({}));
    if !user.is_object() {
        *user = serde_json::json!({});
    }
    let user = user.as_object_mut().unwrap();
    user.insert("fps".into(), config.fps.min(30).into());
    for key in ["playbackfocus", "playbackfullscreen", "playbackmaximized", "playbacksleep"] {
        user.insert(key.into(), "run".into());
    }
    util::atomic_json(&config_path, &data)?;
    Ok(Found { exe: target.to_string_lossy().into_owned(), ..found.clone() })
}

pub fn environment(found: &Found, display: &str, authority: &Path, prefix: &Path) -> HashMap<String, String> {
    let mut env: HashMap<String, String> = std::env::vars().collect();
    for key in ["QT_PLUGIN_PATH", "QML_IMPORT_PATH", "QML2_IMPORT_PATH", "QT_QPA_PLATFORMTHEME", "WAYLAND_DISPLAY",
                "WINEPREFIX", "WINESERVER", "WINELOADER", "LD_PRELOAD"] {
        env.remove(key);
    }
    let values = [
        ("DISPLAY", display.to_string()),
        ("XAUTHORITY", authority.to_string_lossy().into_owned()),
        ("WINEPREFIX", prefix.join("pfx").to_string_lossy().into_owned()),
        ("STEAM_COMPAT_DATA_PATH", prefix.to_string_lossy().into_owned()),
        ("STEAM_COMPAT_CLIENT_INSTALL_PATH", found.steam.clone()),
        ("SteamAppId", "431960".into()),
        ("SteamGameId", "431960".into()),
        ("STEAM_COMPAT_APP_ID", "431960".into()),
        ("PROTON_USE_WINED3D", "1".into()),
        ("LIBGL_ALWAYS_SOFTWARE", "1".into()),
        ("PROTON_NO_ESYNC", "1".into()),
        ("PROTON_NO_FSYNC", "1".into()),
        ("WINEDLLOVERRIDES", "winewayland.drv=d".into()),
        ("WINEDEBUG", "-all".into()),
    ];
    for (key, value) in values {
        env.insert(key.into(), value);
    }
    crate::audio::renderer_environment(&mut env);
    env
}

/// Native tools must not load Steam runtime or Wine library overrides.
pub fn native_environment(env: &HashMap<String, String>) -> HashMap<String, String> {
    let mut clean = env.clone();
    for key in ["LD_PRELOAD", "LD_LIBRARY_PATH", "QT_PLUGIN_PATH", "QML_IMPORT_PATH", "QML2_IMPORT_PATH"] {
        clean.remove(key);
    }
    clean
}

pub fn engine_cwd(found: &Found) -> PathBuf {
    let directory = Path::new(&found.exe).parent().map(Path::to_path_buf).unwrap_or_default();
    if directory.file_name().is_some_and(|n| n == "distribution") {
        directory.parent().map(Path::to_path_buf).unwrap_or(directory)
    } else {
        directory
    }
}

/// argv is never passed through a shell; Workshop paths are data.
pub fn command(found: &Found, args: &[&str]) -> Vec<String> {
    let mut argv = vec![found.proton.clone(), "run".into(), found.exe.clone()];
    argv.extend(args.iter().map(|s| s.to_string()));
    argv
}

/// Controls address the existing Wine instance; `runinprefix` avoids a second
/// game-launch bootstrap whose lifetime would match the running renderer.
pub fn control_command(found: &Found, args: &[&str]) -> Vec<String> {
    let mut argv = vec![found.proton.clone(), "runinprefix".into(), found.exe.clone(), "-control".into()];
    argv.extend(args.iter().map(|s| s.to_string()));
    argv
}

pub fn open_command(found: &Found, wall: &library::Wallpaper, title: &str, width: u32, height: u32) -> Vec<String> {
    let path = Path::new(&wall.path);
    let source = if path.is_dir() { path.join("project.json") } else { path.to_path_buf() };
    let (w, h) = (width.to_string(), height.to_string());
    control_command(found, &["openWallpaper", "-file", &windows_path(&source), "-playInWindow", title,
                             "-width", &w, "-height", &h, "-x", "0", "-y", "0", "-borderless"])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_control_commands_without_shell() {
        let found = Found { exe: "/e/wallpaper64.exe".into(), proton: "/p/proton".into(), ..Default::default() };
        let wall = library::Wallpaper { path: "/w/a b; rm -rf ~".into(), ..Default::default() };
        let argv = open_command(&found, &wall, "T", 1920, 1080);
        assert_eq!(&argv[..4], &["/p/proton", "runinprefix", "/e/wallpaper64.exe", "-control"]);
        assert!(argv.contains(&"Z:\\w\\a b; rm -rf ~".to_string()));
        assert_eq!(command(&found, &["-silent"])[1], "run");
    }

    #[test]
    fn environment_isolates_wine() {
        let found = Found { steam: "/s".into(), ..Default::default() };
        let env = environment(&found, ":7", Path::new("/tmp/a"), Path::new("/pfx"));
        assert_eq!(env["DISPLAY"], ":7");
        assert_eq!(env["WINEPREFIX"], "/pfx/pfx");
        assert!(!env.contains_key("WAYLAND_DISPLAY"));
        assert!(env["PIPEWIRE_PROPS"].contains(util::APP_ID));
    }
}
