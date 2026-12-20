//! Export media and a personal avatar into a self-contained SDDM theme bundle.

use crate::config::Config;
use crate::library;
use crate::util;
use anyhow::{bail, Context, Result};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

const THEME: [(&str, &[u8]); 6] = [
    ("ActionButton.qml", include_bytes!("../integrations/sddm/theme/ActionButton.qml")),
    ("LoginView.qml", include_bytes!("../integrations/sddm/theme/LoginView.qml")),
    ("Main.qml", include_bytes!("../integrations/sddm/theme/Main.qml")),
    ("VideoWallpaper.qml", include_bytes!("../integrations/sddm/theme/VideoWallpaper.qml")),
    ("metadata.desktop", include_bytes!("../integrations/sddm/theme/metadata.desktop")),
    ("theme.conf", include_bytes!("../integrations/sddm/theme/theme.conf")),
];
const INSTALLER: &[u8] = include_bytes!("../integrations/sddm/install.py");

/// Decode locally, crop to a centred square and write a transparent circular PNG.
pub fn circular_avatar(source: &Path, target: &Path) -> Result<()> {
    let image = image::ImageReader::open(source)?
        .with_guessed_format()?
        .decode()
        .context("No se pudo leer la foto de perfil.")?
        .into_rgba8();
    let side = image.width().min(image.height());
    let square = image::imageops::crop_imm(&image, (image.width() - side) / 2, (image.height() - side) / 2, side, side).to_image();
    let mut photo = image::imageops::resize(&square, 256, 256, image::imageops::FilterType::Triangle);
    for (x, y, pixel) in photo.enumerate_pixels_mut() {
        let distance = ((x as f64 - 127.5).powi(2) + (y as f64 - 127.5).powi(2)).sqrt();
        let coverage = (128.0 - distance).clamp(0.0, 1.0);
        pixel[3] = (pixel[3] as f64 * coverage).round() as u8;
    }
    photo.save_with_format(target, image::ImageFormat::Png)?;
    Ok(())
}

fn account() -> (String, String) {
    unsafe {
        let entry = libc::getpwuid(libc::getuid());
        if entry.is_null() {
            let name = std::env::var("USER").unwrap_or_default();
            return (name.clone(), name);
        }
        let name = std::ffi::CStr::from_ptr((*entry).pw_name).to_string_lossy().into_owned();
        let gecos = std::ffi::CStr::from_ptr((*entry).pw_gecos).to_string_lossy().into_owned();
        let display = gecos.split(',').next().unwrap_or("").trim().to_string();
        (name.clone(), if display.is_empty() { name } else { display })
    }
}

fn ini_value(value: &str) -> String {
    value.replace(['\n', '\r'], " ")
}

pub fn prepare(path: Option<&str>, avatar: Option<&str>) -> Result<PathBuf> {
    let config = Config::load();
    let path = path
        .map(str::to_string)
        .filter(|p| !p.is_empty())
        .or_else(|| Some(config.login_wallpaper.clone()).filter(|p| !p.is_empty()))
        .or_else(|| config.selection.as_ref().map(|s| s.path.clone()))
        .context("Selecciona primero un fondo para el inicio de sesión.")?;
    let wall = library::wallpaper_from_path(Path::new(&path))?;
    let avatar = avatar
        .map(str::to_string)
        .filter(|a| !a.is_empty())
        .or_else(|| Some(config.login_avatar.clone()).filter(|a| !a.is_empty()))
        .map(|a| util::expand_user(&a))
        .unwrap_or_else(|| util::home().join(".face"));
    let avatar = util::resolve(&avatar);
    if !avatar.is_file() {
        bail!("Elige una foto de perfil para el inicio de sesión.");
    }
    let destination = util::data_dir().join("login-bundles");
    fs::create_dir_all(&destination)?;
    let bundle = destination.join(format!("ninetales-{}", util::random_hex(4)));
    fs::create_dir(&bundle)?;
    let result = build(&bundle, &wall, &avatar);
    if result.is_err() {
        let _ = fs::remove_dir_all(&bundle);
    }
    result.map(|_| bundle)
}

fn build(bundle: &Path, wall: &library::Wallpaper, avatar: &Path) -> Result<()> {
    let theme = bundle.join("theme");
    let assets = theme.join("assets");
    fs::create_dir_all(&assets)?;
    for (name, data) in THEME {
        fs::write(theme.join(name), data)?;
    }
    circular_avatar(avatar, &assets.join("avatar.png"))?;
    let kind = wall.kind.as_str();
    let source = PathBuf::from(if matches!(kind, "image" | "gif" | "video") { &wall.media } else { &wall.preview });
    if !source.is_file() {
        bail!("Este fondo no incluye una imagen de vista previa para el inicio de sesión.");
    }
    if fs::metadata(&source)?.len() > 512 * 1024 * 1024 {
        bail!("El fondo de inicio de sesión no puede superar 512 MiB.");
    }
    let suffix = source.extension().map(|e| format!(".{}", e.to_string_lossy().to_lowercase())).unwrap_or_default();
    let mut background = format!("assets/background{suffix}");
    let mut animation = String::new();
    if kind == "video" {
        let ffmpeg = util::which("ffmpeg").context("Se necesita ffmpeg para preparar la vista previa del vídeo.")?;
        animation = background.clone();
        fs::copy(&source, theme.join(&animation))?;
        background = "assets/poster.jpg".into();
        let status = Command::new(ffmpeg)
            .args(["-nostdin", "-hide_banner", "-loglevel", "error", "-y", "-i"])
            .arg(&source)
            .args(["-frames:v", "1", "-vf", "scale=1920:-2", "-threads", "1", "-update", "1"])
            .arg(theme.join(&background))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()?;
        if !status.success() {
            bail!("No se pudo generar una vista previa del vídeo.");
        }
    } else {
        fs::copy(&source, theme.join(&background))?;
        if kind == "gif" {
            animation = background.clone();
        }
    }
    let (user, display) = account();
    let animation_kind = if matches!(kind, "gif" | "video") { kind } else { "image" };
    let conf = format!(
        "[General]\nBackground = {}\nAnimation = {}\nAnimationKind = {}\nAvatar = assets/avatar.png\nCustomUser = {}\nDisplayName = {}\n\n",
        ini_value(&background), ini_value(&animation), animation_kind, ini_value(&user), ini_value(&display)
    );
    fs::write(theme.join("theme.conf"), conf)?;
    fs::write(bundle.join("install.py"), INSTALLER)?;
    fs::write(bundle.join("install.sh"), "#!/bin/sh\nset -eu\ncd -- \"$(dirname -- \"$0\")\"\nexec /usr/bin/python3 ./install.py\n")?;
    let mut files = BTreeMap::new();
    hash_tree(&theme, &theme, &mut files)?;
    util::atomic_json(&bundle.join("manifest.json"), &serde_json::json!({"files": files, "video": kind == "video"}))?;
    Ok(())
}

fn hash_tree(root: &Path, dir: &Path, into: &mut BTreeMap<String, String>) -> Result<()> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        if entry.file_type()?.is_dir() {
            hash_tree(root, &path, into)?;
        } else {
            let relative = path.strip_prefix(root)?.to_string_lossy().into_owned();
            into.insert(relative, util::hex(&Sha256::digest(fs::read(&path)?)));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn avatar_is_circular_and_transparent() {
        let dir = std::env::temp_dir().join(format!("nw-avatar-{}", util::random_hex(4)));
        fs::create_dir_all(&dir).unwrap();
        let source = dir.join("photo.png");
        image::RgbaImage::from_pixel(400, 300, image::Rgba([200, 10, 10, 255])).save(&source).unwrap();
        let target = dir.join("avatar.png");
        circular_avatar(&source, &target).unwrap();
        let avatar = image::open(&target).unwrap().into_rgba8();
        assert_eq!(avatar.dimensions(), (256, 256));
        assert_eq!(avatar.get_pixel(0, 0)[3], 0);
        assert_eq!(avatar.get_pixel(128, 128)[3], 255);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn bundles_image_wallpapers_with_manifest() {
        let dir = std::env::temp_dir().join(format!("nw-login-{}", util::random_hex(4)));
        fs::create_dir_all(&dir).unwrap();
        let photo = dir.join("me.png");
        image::RgbaImage::from_pixel(64, 64, image::Rgba([1, 2, 3, 255])).save(&photo).unwrap();
        let wallpaper = dir.join("wall.png");
        image::RgbaImage::from_pixel(32, 18, image::Rgba([9, 9, 9, 255])).save(&wallpaper).unwrap();
        let wall = library::wallpaper_from_path(&wallpaper).unwrap();
        let bundle = dir.join("bundle");
        fs::create_dir(&bundle).unwrap();
        build(&bundle, &wall, &photo).unwrap();
        let manifest: serde_json::Value = serde_json::from_slice(&fs::read(bundle.join("manifest.json")).unwrap()).unwrap();
        assert!(manifest["files"]["assets/background.png"].is_string());
        assert_eq!(manifest["video"], false);
        let conf = fs::read_to_string(bundle.join("theme/theme.conf")).unwrap();
        assert!(conf.contains("AnimationKind = image"));
        fs::remove_dir_all(dir).unwrap();
    }
}
