//! Library discovery: Steam libraries, Workshop projects and local media.

use crate::config::Config;
use crate::util::{self, home, lower_extension};
use crate::vdf;
use anyhow::{anyhow, bail, Result};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};

pub const VIDEO_EXTENSIONS: [&str; 6] = ["mp4", "webm", "mkv", "mov", "m4v", "avi"];
pub const IMAGE_EXTENSIONS: [&str; 5] = ["png", "jpg", "jpeg", "webp", "bmp"];
pub const APP_ID: &str = "431960";

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct Wallpaper {
    pub path: String,
    pub title: String,
    pub kind: String,
    pub media: String,
    pub preview: String,
    pub workshop_id: String,
    pub media_uri: String,
}

impl Wallpaper {
    fn new(path: &Path, title: String, kind: &str, media: Option<&Path>, preview: Option<&Path>, workshop: String) -> Self {
        Wallpaper {
            path: path.to_string_lossy().into_owned(),
            title,
            kind: kind.into(),
            media: media.map(|m| m.to_string_lossy().into_owned()).unwrap_or_default(),
            preview: preview.map(|p| p.to_string_lossy().into_owned()).unwrap_or_default(),
            workshop_id: workshop,
            media_uri: media.map(util::file_uri).unwrap_or_default(),
        }
    }

    pub fn source(&self) -> &'static str {
        if !self.workshop_id.is_empty() {
            "workshop"
        } else if self.path.contains("/defaultprojects/") {
            "bundled"
        } else {
            "local"
        }
    }

    pub fn is_project(&self) -> bool {
        matches!(self.kind.as_str(), "scene" | "web")
    }
}

pub fn is_media(path: &Path) -> bool {
    let ext = lower_extension(path);
    VIDEO_EXTENSIONS.contains(&ext.as_str()) || IMAGE_EXTENSIONS.contains(&ext.as_str()) || ext == "gif"
}

/// Metadata paths must stay inside the project, including through symlinks.
pub fn project_file(root: &Path, name: &str) -> Result<PathBuf> {
    let root = util::resolve(root);
    let path = util::resolve(&root.join(name));
    if !path.starts_with(&root) {
        bail!("El proyecto apunta fuera de su carpeta: {name}");
    }
    Ok(path)
}

pub fn wallpaper_from_path(path: &Path) -> Result<Wallpaper> {
    let mut path = util::resolve(path);
    if path.is_file() && path.file_name().is_some_and(|n| n == "project.json") {
        path = path.parent().map(Path::to_path_buf).unwrap_or(path);
    }
    if path.is_dir() {
        let project: serde_json::Value = util::read_json(&path.join("project.json"))
            .filter(|v| v.is_object())
            .ok_or_else(|| anyhow!("No contiene un project.json de Wallpaper Engine."))?;
        let text = |key: &str| match project.get(key) {
            Some(serde_json::Value::String(s)) => s.clone(),
            Some(serde_json::Value::Null) | None => String::new(),
            Some(other) => other.to_string(),
        };
        let file = text("file");
        let mut kind = text("type").to_lowercase();
        // Old Wallpaper Engine samples can omit their type.
        if kind.is_empty() {
            let ext = lower_extension(Path::new(&file));
            kind = match ext.as_str() {
                "json" => "scene",
                "html" | "htm" => "web",
                e if VIDEO_EXTENSIONS.contains(&e) => "video",
                _ => "",
            }
            .into();
        }
        if !matches!(kind.as_str(), "video" | "scene" | "web") {
            bail!("Tipo de proyecto no compatible: {kind}");
        }
        let media = project_file(&path, &file)?;
        if kind == "video" && !media.is_file() {
            bail!("Falta el vídeo del proyecto.");
        }
        let preview_name = match text("preview") {
            p if p.is_empty() => "preview.jpg".to_string(),
            p => p,
        };
        let preview = project_file(&path, &preview_name)?;
        let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        let title = match text("title") {
            t if t.trim().is_empty() => name.clone(),
            t => t,
        };
        let workshop = if !name.is_empty() && name.bytes().all(|b| b.is_ascii_digit()) { name } else { String::new() };
        return Ok(Wallpaper::new(
            &path,
            title,
            &kind,
            (kind == "video").then_some(media.as_path()),
            preview.is_file().then_some(preview.as_path()),
            workshop,
        ));
    }
    if !path.is_file() {
        bail!("El archivo no existe.");
    }
    let ext = lower_extension(&path);
    let kind = if VIDEO_EXTENSIONS.contains(&ext.as_str()) {
        "video"
    } else if ext == "gif" {
        "gif"
    } else if IMAGE_EXTENSIONS.contains(&ext.as_str()) {
        "image"
    } else {
        bail!("Elige un proyecto de Wallpaper Engine, vídeo, GIF o imagen.");
    };
    let title = path.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
    Ok(Wallpaper::new(&path, title, kind, Some(&path), (kind != "video").then_some(path.as_path()), String::new()))
}

pub fn steam_libraries() -> Vec<PathBuf> {
    steam_libraries_in(home())
}

pub fn steam_libraries_in(home: &Path) -> Vec<PathBuf> {
    let candidates = [
        ".local/share/Steam",
        ".steam/steam",
        ".var/app/com.valvesoftware.Steam/.local/share/Steam",
        ".var/app/com.valvesoftware.Steam/data/Steam",
        "snap/steam/common/.local/share/Steam",
    ];
    let mut result = BTreeSet::new();
    for candidate in candidates {
        let root = home.join(candidate);
        if !root.is_dir() {
            continue;
        }
        result.insert(util::resolve(&root));
        let Ok(data) = vdf::parse_file(&root.join("steamapps/libraryfolders.vdf")) else { continue };
        let Some(folders) = data.get("libraryfolders").and_then(vdf::Vdf::map) else { continue };
        for (key, value) in folders {
            if !key.bytes().all(|b| b.is_ascii_digit()) {
                continue;
            }
            let path = match value {
                vdf::Vdf::Map(_) => value.get("path").and_then(vdf::Vdf::str),
                vdf::Vdf::Str(s) => Some(s.as_str()),
            };
            if let Some(path) = path.filter(|p| !p.is_empty()) {
                let library = util::expand_user(path);
                if library.is_dir() {
                    result.insert(util::resolve(&library));
                }
            }
        }
    }
    result.into_iter().collect()
}

pub fn engine_directories(libraries: &[PathBuf]) -> Vec<PathBuf> {
    let mut result = BTreeSet::new();
    for library in libraries {
        let mut dirs = vec!["wallpaper_engine".to_string(), "Wallpaper Engine".to_string()];
        if let Ok(manifest) = vdf::parse_file(&library.join(format!("steamapps/appmanifest_{APP_ID}.acf"))) {
            if let Some(installed) = manifest.path(&["AppState", "installdir"]).and_then(vdf::Vdf::str) {
                if !installed.is_empty() && !installed.contains('/') {
                    dirs.insert(0, installed.to_string());
                }
            }
        }
        for dir in dirs {
            let root = library.join("steamapps/common").join(dir);
            if root.is_dir() {
                result.insert(util::resolve(&root));
            }
        }
    }
    result.into_iter().collect()
}

pub fn find_assets(config: &Config, libraries: &[PathBuf]) -> Option<PathBuf> {
    if let Some(configured) = config.assets_dir.as_deref().map(util::expand_user) {
        if configured.is_dir() {
            return Some(util::resolve(&configured));
        }
    }
    engine_directories(libraries).into_iter().map(|e| e.join("assets")).find(|a| a.is_dir()).map(|a| util::resolve(&a))
}

fn project_children(folder: &Path, into: &mut Vec<PathBuf>) {
    if let Ok(entries) = fs::read_dir(folder) {
        for entry in entries.flatten() {
            let project = entry.path().join("project.json");
            if project.is_file() {
                into.push(project);
            }
        }
    }
}

/// Project folders and media files, without parsing any metadata.
pub fn candidate_paths(config: &Config, libraries: &[PathBuf]) -> Vec<PathBuf> {
    let mut paths = Vec::new();
    for library in libraries {
        project_children(&library.join("steamapps/workshop/content").join(APP_ID), &mut paths);
    }
    for engine in engine_directories(libraries) {
        for group in ["defaultprojects", "myprojects"] {
            project_children(&engine.join("projects").join(group), &mut paths);
        }
    }
    let mut folders = vec![home().join("Pictures/Wallpapers")];
    folders.extend(config.library_paths.iter().map(|p| util::expand_user(p)));
    for folder in folders {
        if !folder.is_dir() {
            continue;
        }
        if folder.join("project.json").is_file() {
            paths.push(folder);
            continue;
        }
        // Added folders only, at most three levels deep; never the whole disk.
        walk(&folder, 0, &mut paths);
    }
    paths.extend(config.files.iter().map(|p| util::expand_user(p)));
    paths
}

fn walk(dir: &Path, depth: usize, paths: &mut Vec<PathBuf>) {
    if paths.len() >= 10_000 {
        return;
    }
    if dir.join("project.json").is_file() {
        paths.push(dir.to_path_buf());
        return;
    }
    let Ok(entries) = fs::read_dir(dir) else { return };
    let mut subdirs = Vec::new();
    for entry in entries.flatten() {
        let Ok(kind) = entry.file_type() else { continue };
        let path = entry.path();
        if kind.is_dir() {
            subdirs.push(path);
        } else if kind.is_file() && is_media(&path) {
            paths.push(path);
        }
    }
    if depth < 2 {
        for sub in subdirs {
            walk(&sub, depth + 1, paths);
        }
    }
}

pub struct Scan {
    pub wallpapers: Vec<Wallpaper>,
    pub errors: Vec<String>,
}

pub fn scan_library(config: &Config, libraries: &[PathBuf]) -> Scan {
    let mut found = BTreeMap::new();
    let mut errors = Vec::new();
    for path in candidate_paths(config, libraries) {
        match wallpaper_from_path(&path) {
            Ok(wall) => {
                found.insert(wall.path.clone(), wall);
            }
            Err(error) => errors.push(format!("{}: {error}", path.display())),
        }
    }
    let mut wallpapers: Vec<Wallpaper> = found.into_values().collect();
    wallpapers.sort_by_cached_key(|w| w.title.to_lowercase());
    Scan { wallpapers, errors }
}

/// Cheap change detector: directory listings and modification times, no JSON parsing.
pub fn library_signature(config: &Config, libraries: &[PathBuf]) -> u64 {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    for path in candidate_paths(config, libraries) {
        path.hash(&mut hasher);
        if let Ok(meta) = fs::metadata(&path) {
            use std::os::unix::fs::MetadataExt;
            (meta.mtime(), meta.mtime_nsec(), meta.len()).hash(&mut hasher);
        }
    }
    hasher.finish()
}

pub fn initial_wallpaper(libraries: &[PathBuf]) -> Option<Wallpaper> {
    for engine in engine_directories(libraries) {
        let folder = engine.join("projects/defaultprojects");
        let mut candidates = vec![folder.join("deep_space/project.json")];
        let mut others = Vec::new();
        project_children(&folder, &mut others);
        others.sort();
        candidates.extend(others);
        if let Some(wall) = candidates.iter().find_map(|p| wallpaper_from_path(p).ok()) {
            return Some(wall);
        }
    }
    None
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct WorkshopStatus {
    pub installed: usize,
    pub pending: usize,
    pub queue: String,
}

/// Steam's local download state. Partial downloads never count as wallpapers.
pub fn workshop_status(libraries: &[PathBuf]) -> WorkshopStatus {
    let mut installed = BTreeSet::new();
    let mut pending = BTreeSet::new();
    let mut queue = "pending".to_string();
    let mut newest_log = 0i128;
    for library in libraries {
        let workshop = library.join("steamapps/workshop");
        let manifest = vdf::parse_file(&workshop.join(format!("appworkshop_{APP_ID}.acf"))).ok();
        let manifest = manifest.as_ref().and_then(|m| m.get("AppWorkshop"));
        let mut complete = BTreeSet::new();
        let mut projects = Vec::new();
        project_children(&workshop.join("content").join(APP_ID), &mut projects);
        for project in projects {
            if let Some(name) = project.parent().and_then(Path::file_name) {
                complete.insert(name.to_string_lossy().into_owned());
            }
        }
        installed.extend(complete.iter().cloned());
        let flag = |key: &str| manifest.and_then(|m| m.get(key)).and_then(vdf::Vdf::str) == Some("1");
        if flag("NeedsDownload") || flag("NeedsUpdate") {
            if let Some(details) = manifest.and_then(|m| m.get("WorkshopItemDetails")).and_then(vdf::Vdf::map) {
                pending.extend(details.keys().filter(|k| !complete.contains(*k)).cloned());
            }
            if let Ok(entries) = fs::read_dir(workshop.join("downloads").join(APP_ID)) {
                for entry in entries.flatten() {
                    let name = entry.file_name().to_string_lossy().into_owned();
                    if entry.path().is_dir() && !complete.contains(&name) {
                        pending.insert(name);
                    }
                }
            }
            if pending.is_empty() {
                pending.insert("unknown".into());
            }
        }
        let log = library.join("logs/workshop_log.txt");
        if let Some(mode) = read_workshop_log(&log, &mut newest_log) {
            queue = mode;
        }
    }
    let remaining: BTreeSet<_> = pending.difference(&installed).collect();
    WorkshopStatus {
        installed: installed.len(),
        pending: remaining.len(),
        queue: if remaining.is_empty() { "idle".into() } else { queue },
    }
}

fn read_workshop_log(log: &Path, newest: &mut i128) -> Option<String> {
    use std::io::{Read, Seek, SeekFrom};
    use std::os::unix::fs::MetadataExt;
    let meta = fs::metadata(log).ok()?;
    let stamp = meta.mtime() as i128 * 1_000_000_000 + meta.mtime_nsec() as i128;
    if stamp < *newest {
        return None;
    }
    let mut file = fs::File::open(log).ok()?;
    file.seek(SeekFrom::Start(meta.len().saturating_sub(131_072))).ok()?;
    let mut data = Vec::new();
    file.read_to_end(&mut data).ok()?;
    let mut mode = "pending";
    for line in String::from_utf8_lossy(&data).lines() {
        if !line.contains("[AppID 431960]") {
            continue;
        }
        if line.contains("Starting Workshop download job") {
            mode = "downloading";
        } else if line.contains("Update canceled:") || line.contains("Download paused") {
            mode = "paused";
        } else if line.contains("Workshop download finished") {
            mode = "pending";
        }
    }
    *newest = stamp;
    Some(mode.into())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("nw-test-{name}-{}", util::random_hex(6)));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn reads_scene_and_video_projects() {
        let root = temp("projects");
        let scene = root.join("123");
        fs::create_dir_all(&scene).unwrap();
        fs::write(scene.join("project.json"), r#"{"type": "Scene", "title": "Snow", "file": "scene.json"}"#).unwrap();
        fs::write(scene.join("preview.jpg"), b"x").unwrap();
        let wall = wallpaper_from_path(&scene.join("project.json")).unwrap();
        assert_eq!((wall.kind.as_str(), wall.title.as_str(), wall.workshop_id.as_str()), ("scene", "Snow", "123"));
        assert!(wall.media.is_empty());
        assert!(wall.preview.ends_with("preview.jpg"));

        let video = root.join("clip");
        fs::create_dir_all(&video).unwrap();
        fs::write(video.join("project.json"), r#"{"file": "a b.mp4"}"#).unwrap();
        assert!(wallpaper_from_path(&video).is_err());
        fs::write(video.join("a b.mp4"), b"x").unwrap();
        let wall = wallpaper_from_path(&video).unwrap();
        assert_eq!(wall.kind, "video");
        assert!(wall.media_uri.ends_with("a%20b.mp4"));
        assert_eq!(wall.title, "clip");
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn rejects_paths_outside_project_and_applications() {
        let root = temp("escape");
        fs::write(root.join("project.json"), r#"{"type": "video", "file": "../../etc/passwd"}"#).unwrap();
        assert!(wallpaper_from_path(&root).unwrap_err().to_string().contains("fuera de su carpeta"));
        fs::write(root.join("project.json"), r#"{"type": "application", "file": "x.exe"}"#).unwrap();
        assert!(wallpaper_from_path(&root).is_err());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn classifies_plain_media() {
        let root = temp("media");
        for name in ["a.GIF", "b.webp", "c.mkv", "d.txt"] {
            fs::write(root.join(name), b"x").unwrap();
        }
        assert_eq!(wallpaper_from_path(&root.join("a.GIF")).unwrap().kind, "gif");
        assert_eq!(wallpaper_from_path(&root.join("b.webp")).unwrap().kind, "image");
        let video = wallpaper_from_path(&root.join("c.mkv")).unwrap();
        assert_eq!(video.kind, "video");
        assert!(video.preview.is_empty());
        assert!(wallpaper_from_path(&root.join("d.txt")).is_err());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn discovers_libraries_and_workshop_state() {
        let home = temp("home");
        let steam = home.join(".local/share/Steam");
        let extra = home.join("games");
        fs::create_dir_all(steam.join("steamapps")).unwrap();
        fs::create_dir_all(extra.join("steamapps/workshop/content/431960/77")).unwrap();
        fs::create_dir_all(extra.join("steamapps/workshop/downloads/431960/88")).unwrap();
        fs::write(extra.join("steamapps/workshop/content/431960/77/project.json"), "{}").unwrap();
        fs::write(
            steam.join("steamapps/libraryfolders.vdf"),
            format!("\"libraryfolders\" {{ \"0\" {{ \"path\" \"{}\" }} \"1\" {{ \"path\" \"{}\" }} }}", steam.display(), extra.display()),
        )
        .unwrap();
        fs::write(
            extra.join("steamapps/workshop/appworkshop_431960.acf"),
            "\"AppWorkshop\" { \"NeedsDownload\" \"1\" \"WorkshopItemDetails\" { \"77\" {} \"88\" {} } }",
        )
        .unwrap();
        let libraries = steam_libraries_in(&home);
        assert_eq!(libraries.len(), 2);
        let status = workshop_status(&libraries);
        assert_eq!((status.installed, status.pending, status.queue.as_str()), (1, 1, "pending"));
        fs::remove_dir_all(home).unwrap();
    }
}
