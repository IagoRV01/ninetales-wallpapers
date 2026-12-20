//! Per-user installation, removal and desktop repairs. No administrator rights.

use crate::config::Config;
use crate::core::{self, Runtime};
use crate::util;
use anyhow::{bail, Context, Result};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

const MARKER_QML: &str = "NINETALES_NATIVE_WALLPAPER";
const LUA_BEGIN: &str = "-- NINETALES_WALLPAPERS_BEGIN";
const LUA_END: &str = "-- NINETALES_WALLPAPERS_END";
const RENDERER_SCRIPT: &[u8] = include_bytes!("../install-renderer.sh");
const RENDERER_PATCH: &[u8] = include_bytes!("../patch-renderer.py");
const ICONS_CPP: &[u8] = include_bytes!("../integrations/caelestia-icons/iconpaths.cpp");
const ICONS_VERIFY: &[u8] = include_bytes!("../integrations/caelestia-icons/verify.cpp");
const ICONS_QMLDIR: &[u8] = include_bytes!("../integrations/caelestia-icons/qmldir");
const APP_ICON: &[u8] = include_bytes!("../ui/icon.png");

const QML_PATCH: &str = r#"
        // NINETALES_NATIVE_WALLPAPER: ocultar el fondo sólo tras presentar uno nuevo.
        property var nativeWallpaperState: ({})
        property double nativeWallpaperNow: Date.now()
        readonly property bool nativeWallpaperActive: nativeWallpaperState.active === true
            && nativeWallpaperNow - (nativeWallpaperState.heartbeat ?? 0) < 15000
            && (nativeWallpaperState.ready_outputs ?? []).includes(modelData.name)
        readonly property bool effectiveWallpaperEnabled: contentItem.Config.background.wallpaperEnabled && !nativeWallpaperActive
        mask: nativeWallpaperActive ? nativeWallpaperInputMask : null

        Region { id: nativeWallpaperInputMask }
        FileView {
            path: `${Quickshell.env("XDG_STATE_HOME") || Quickshell.env("HOME") + "/.local/state"}/ninetales-wallpapers/runtime.json`
            printErrors: false
            watchChanges: true
            onFileChanged: reload()
            onLoaded: {
                try { win.nativeWallpaperState = JSON.parse(text()); }
                catch (error) { win.nativeWallpaperState = ({}); }
            }
            onLoadFailed: win.nativeWallpaperState = ({})
        }
        Timer {
            interval: 2000
            running: true
            repeat: true
            onTriggered: win.nativeWallpaperNow = Date.now()
        }
"#;

const LUA_PATCH: &str = r#"
-- NINETALES_WALLPAPERS_BEGIN
hl.on("hyprland.start", function()
    hl.exec_cmd(os.getenv("HOME") .. "/.local/bin/ninetales-wallpapers autostart")
end)
hl.bind("SUPER + ALT + W", hl.dsp.exec_cmd(os.getenv("HOME") .. "/.local/bin/ninetales-wallpapers gui"))
-- NINETALES_WALLPAPERS_END
"#;

fn background_qml() -> PathBuf {
    util::home().join(".config/quickshell/caelestia/modules/background/Background.qml")
}

fn hypr_user() -> PathBuf {
    util::home().join(".config/caelestia/hypr-user.lua")
}

fn backup_dir(prefix: &str) -> Result<PathBuf> {
    let stamp = util::now_ns();
    let dir = util::state_dir().join("backups").join(format!("{prefix}{stamp}"));
    fs::create_dir_all(&dir)?;
    Ok(dir)
}

fn backup(file: &Path, dir: &Path) -> Result<()> {
    if file.is_file() {
        let relative = file.strip_prefix(util::home()).unwrap_or(file);
        let target = dir.join(relative.to_string_lossy().trim_start_matches('/'));
        fs::create_dir_all(target.parent().unwrap())?;
        fs::copy(file, target)?;
    }
    Ok(())
}

fn restore(file: &Path, dir: &Path) -> Result<()> {
    let relative = file.strip_prefix(util::home()).unwrap_or(file);
    fs::copy(dir.join(relative.to_string_lossy().trim_start_matches('/')), file)?;
    Ok(())
}

pub fn patch_background(source: &str) -> Result<String> {
    if source.contains(MARKER_QML) {
        return Ok(source.to_string());
    }
    if source.matches("contentItem.Config.background.wallpaperEnabled").count() != 2
        || source.matches("active: Config.background.wallpaperEnabled").count() != 1
    {
        bail!("La estructura de Caelestia cambió; se requiere revisar la integración.");
    }
    let marker = "        required property ShellScreen modelData\n";
    if !source.contains(marker) {
        bail!("La estructura de Caelestia cambió; se requiere revisar la integración.");
    }
    let source = source.replacen("import Quickshell\n", "import Quickshell\nimport Quickshell.Io\n", 1);
    let source = source.replacen(marker, &format!("{marker}{QML_PATCH}"), 1);
    Ok(source
        .replace("WlrLayershell.layer: contentItem.Config.background.wallpaperEnabled ?", "WlrLayershell.layer: win.effectiveWallpaperEnabled ?")
        .replace("color: contentItem.Config.background.wallpaperEnabled ?", "color: win.effectiveWallpaperEnabled ?")
        .replace("active: Config.background.wallpaperEnabled", "active: win.effectiveWallpaperEnabled"))
}

pub fn unpatch_background(source: &str) -> String {
    let mut source = source.to_string();
    if let Some(start) = source.find(&format!("        // {MARKER_QML}:")) {
        if let Some(length) = source[start..].find("        screen: modelData") {
            source.replace_range(start..start + length, "");
        }
    }
    source = source
        .replace("WlrLayershell.layer: win.effectiveWallpaperEnabled ?", "WlrLayershell.layer: contentItem.Config.background.wallpaperEnabled ?")
        .replace("color: win.effectiveWallpaperEnabled ?", "color: contentItem.Config.background.wallpaperEnabled ?")
        .replace("active: win.effectiveWallpaperEnabled", "active: Config.background.wallpaperEnabled");
    if !source.contains("FileView {") {
        source = source.replacen("import Quickshell.Io\n", "", 1);
    }
    source
}

pub fn unpatch_lua(source: &str) -> String {
    let begin = format!("\n{LUA_BEGIN}\n");
    if let Some(start) = source.find(&begin) {
        if let Some(end) = source[start..].find(&format!("{LUA_END}\n")) {
            let stop = start + end + LUA_END.len() + 1;
            return format!("{}\n{}", &source[..start], &source[stop..]);
        }
    }
    source.to_string()
}

fn install_binary(source: &Path, target: &Path) -> Result<()> {
    if util::resolve(source) == util::resolve(target) {
        return Ok(());
    }
    fs::create_dir_all(target.parent().unwrap())?;
    let staged = target.with_file_name(format!(".{}.new", target.file_name().unwrap().to_string_lossy()));
    fs::copy(source, &staged)?;
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(&staged, fs::Permissions::from_mode(0o755))?;
    // rename keeps a running old binary intact.
    fs::rename(&staged, target)?;
    Ok(())
}

pub fn tools_dir() -> PathBuf {
    util::data_dir().join("tools")
}

pub fn install() -> Result<()> {
    let background = background_qml();
    let user = hypr_user();
    for file in [&background, &user] {
        if !file.is_file() {
            bail!("No se encuentra {}. Se requiere la configuración de Caelestia compatible.", file.display());
        }
    }
    let backup = backup_dir("")?;
    for file in [&background, &user] {
        self::backup(file, &backup)?;
    }
    let previous = util::state_dir().join("backup-actual");
    let original = util::state_dir().join("backup-original");
    if !original.exists() {
        let first = fs::read_to_string(&previous).unwrap_or_else(|_| format!("{}\n", backup.display()));
        fs::write(&original, first)?;
    }
    fs::write(&previous, format!("{}\n", backup.display()))?;

    let source = fs::read_to_string(&background)?;
    let patched = patch_background(&source)?;
    if patched != source {
        fs::write(&background, patched)?;
    }
    let lua = fs::read_to_string(&user)?;
    if !lua.contains(LUA_BEGIN) {
        fs::write(&user, format!("{lua}{LUA_PATCH}"))?;
    }
    let check = Command::new("Hyprland")
        .args(["--verify-config", "-c"])
        .arg(util::home().join(".config/hypr/hyprland.lua"))
        .output()
        .context("Hyprland")?;
    let report = format!("{}{}", String::from_utf8_lossy(&check.stdout), String::from_utf8_lossy(&check.stderr));
    fs::write(util::state_dir().join("validacion-hyprland.log"), &report)?;
    if !check.status.success() || !String::from_utf8_lossy(&check.stdout).contains("config ok") {
        for file in [&background, &user] {
            restore(file, &backup)?;
        }
        bail!("Falló la validación de Hyprland. Se restauraron los archivos anteriores.");
    }

    let bin = util::home().join(".local/bin");
    let cli = core::cli_binary();
    install_binary(&cli, &bin.join("ninetales-wallpapers"))?;
    let gui = cli.with_file_name("ninetales-wallpapers-gui");
    if gui.is_file() {
        install_binary(&gui, &bin.join("ninetales-wallpapers-gui"))?;
    }
    let tools = tools_dir();
    fs::create_dir_all(&tools)?;
    fs::write(tools.join("install-renderer.sh"), RENDERER_SCRIPT)?;
    fs::write(tools.join("patch-renderer.py"), RENDERER_PATCH)?;

    let launcher = bin.join("ninetales-wallpapers");
    let applications = util::home().join(".local/share/applications");
    fs::create_dir_all(&applications)?;
    let desktop = applications.join(format!("{}.desktop", util::APP_ID));
    let sprite = util::home().join(".local/share/fastfetch/ninetales-alola-shiny/ninetales.png");
    let icons = util::home().join(".local/share/icons/hicolor/256x256/apps");
    fs::create_dir_all(&icons)?;
    fs::write(icons.join(format!("{}.png", util::APP_ID)), APP_ICON)?;
    let icon = if sprite.is_file() { sprite.to_string_lossy().into_owned() } else { util::APP_ID.into() };
    fs::write(&desktop, format!(
        "[Desktop Entry]\nType=Application\nName=Ninetales Wallpapers\nComment=Fondos de Wallpaper Engine, vídeos y GIF para Hyprland\n\
         Exec={} gui\nIcon={icon}\nTerminal=false\nCategories=Settings;DesktopSettings;\n\
         Keywords=Wallpaper;Steam;Workshop;Fondo;Animado;Ninetales;\nStartupNotify=true\nStartupWMClass={}\n",
        launcher.display(), util::APP_ID
    ))?;
    let old_desktop = applications.join("ninetales-wallpapers.desktop");
    if fs::read_to_string(&old_desktop).is_ok_and(|t| t.contains(&format!("Exec={} gui", launcher.display()))) {
        fs::copy(&old_desktop, backup.join("ninetales-wallpapers.desktop"))?;
        fs::remove_file(&old_desktop)?;
    }
    if !util::config_file().exists() {
        Config::default().save()?;
    }
    if !util::status_file().exists() {
        util::atomic_json(&util::status_file(), &Runtime { status: "detenido".into(), detail: "Selecciona un fondo.".into(), ..Default::default() })?;
    }
    println!("Gestor instalado: {}", launcher.display());
    println!("Inicio automático configurado. Super+Alt+W abre el selector.");
    println!("Copia de seguridad: {}", backup.display());
    Ok(())
}

pub fn uninstall() -> Result<()> {
    Config::update(|c| {
        c.selection = None;
        c.autostart = false;
    })?;
    let status = core::status();
    if util::is_our_process(status.pid, "daemon") {
        util::send_signal(status.pid, libc::SIGTERM);
        std::thread::sleep(std::time::Duration::from_secs(1));
    }
    let backup = backup_dir("desinstalar-")?;
    let background = background_qml();
    if let Ok(source) = fs::read_to_string(&background) {
        if source.contains(MARKER_QML) {
            fs::copy(&background, backup.join("Background.qml"))?;
            fs::write(&background, unpatch_background(&source))?;
        }
    }
    let user = hypr_user();
    if let Ok(source) = fs::read_to_string(&user) {
        if source.contains(LUA_BEGIN) {
            fs::copy(&user, backup.join("hypr-user.lua"))?;
            fs::write(&user, unpatch_lua(&source))?;
        }
    }
    let bin = util::home().join(".local/bin");
    for file in [
        util::home().join(format!(".local/share/applications/{}.desktop", util::APP_ID)),
        bin.join("ninetales-wallpapers"),
        bin.join("ninetales-wallpapers-gui"),
    ] {
        if file.exists() {
            fs::copy(&file, backup.join(file.file_name().unwrap()))?;
            fs::remove_file(&file)?;
        }
    }
    println!("Gestor retirado. Se conservan tus fondos, ajustes, registros, el motor de escenas y el prefijo de Proton.");
    println!("Copia de los archivos retirados: {}", backup.display());
    Ok(())
}

/// Replace the user-local Steam launcher with one that resolves the session's Xwayland.
fn repair_steam(backup: &Path) -> Result<()> {
    let launcher = util::home().join(".local/bin/steam");
    let user = hypr_user();
    for file in [&launcher, &user] {
        self::backup(file, backup)?;
    }
    fs::create_dir_all(launcher.parent().unwrap())?;
    let cli = util::home().join(".local/bin/ninetales-wallpapers");
    fs::write(&launcher, format!("#!/usr/bin/env bash\nexec {} steam-launch \"$@\"\n", crate::steam::shell_quote(&cli.to_string_lossy())))?;
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(&launcher, fs::Permissions::from_mode(0o755))?;
    if let Ok(source) = fs::read_to_string(&user) {
        let old = "dbus-update-activation-environment --systemd WAYLAND_DISPLAY XDG_CURRENT_DESKTOP XDG_SESSION_TYPE";
        let new = "dbus-update-activation-environment --systemd DISPLAY XAUTHORITY WAYLAND_DISPLAY HYPRLAND_INSTANCE_SIGNATURE XDG_CURRENT_DESKTOP XDG_SESSION_TYPE";
        if source.contains(old) {
            fs::write(&user, source.replace(old, new))?;
        }
    }
    println!("Steam launcher repaired; desktop Xwayland is resolved when Steam is opened.");
    Ok(())
}

fn run(program: &Path, args: &[String]) -> Result<()> {
    let status = Command::new(program).args(args).status().with_context(|| program.display().to_string())?;
    if !status.success() {
        bail!("{} failed", program.display());
    }
    Ok(())
}

/// Build, verify and install the scoped Caelestia icon-path QML module.
fn repair_icons(backup: &Path) -> Result<()> {
    let qt = std::env::var("NW_QT_PREFIX").ok().filter(|p| !p.is_empty()).map(PathBuf::from).or_else(|| {
        fs::read_to_string(util::home().join(".local/state/caelestia-mint/qt-prefix")).ok().map(|s| PathBuf::from(s.trim()))
    });
    let qt = qt.context("Define NW_QT_PREFIX con el Qt SDK usado por Quickshell.")?;
    let build = backup.join("icon-build");
    fs::create_dir_all(&build)?;
    fs::write(build.join("iconpaths.cpp"), ICONS_CPP)?;
    fs::write(build.join("verify.cpp"), ICONS_VERIFY)?;
    let mut includes = vec![format!("-I{}", qt.join("include").display())];
    for module in ["QtCore", "QtGui", "QtQml", "QtNetwork"] {
        includes.push(format!("-I{}", qt.join("include").join(module).display()));
    }
    let s = |p: &Path| p.to_string_lossy().into_owned();
    let mut moc = includes.clone();
    moc.extend([s(&build.join("iconpaths.cpp")), "-o".into(), s(&build.join("iconpaths.moc"))]);
    run(&qt.join("libexec/moc"), &moc)?;
    let libs = vec![format!("-L{}", qt.join("lib").display()), format!("-Wl,-rpath,{}", qt.join("lib").display()),
                    "-lQt6Qml".into(), "-lQt6Gui".into(), "-lQt6Core".into()];
    let mut compile: Vec<String> = vec!["-std=c++17".into(), "-O2".into(), "-shared".into(), "-fPIC".into()];
    compile.extend(includes.clone());
    compile.push(s(&build.join("iconpaths.cpp")));
    compile.extend(libs.clone());
    compile.extend(["-o".into(), s(&build.join("libminticonpaths.so"))]);
    run(Path::new("g++"), &compile)?;
    let test_module = build.join("qml/CaelestiaMint/Icons");
    fs::create_dir_all(&test_module)?;
    fs::copy(build.join("libminticonpaths.so"), test_module.join("libminticonpaths.so"))?;
    fs::write(test_module.join("qmldir"), ICONS_QMLDIR)?;
    let mut verify: Vec<String> = vec!["-std=c++17".into(), "-fPIC".into()];
    verify.extend(includes);
    verify.push(s(&build.join("verify.cpp")));
    verify.extend(libs);
    verify.extend(["-o".into(), s(&build.join("verify-icons"))]);
    run(Path::new("g++"), &verify)?;
    let result = Command::new(build.join("verify-icons"))
        .arg(build.join("qml"))
        .env("QT_QPA_PLATFORM", "offscreen")
        .env("QT_QPA_PLATFORMTHEME", "")
        .env("QT_PLUGIN_PATH", qt.join("plugins"))
        .env("QML_IMPORT_PATH", qt.join("qml"))
        .output()?;
    let log = format!("{}{}", String::from_utf8_lossy(&result.stdout), String::from_utf8_lossy(&result.stderr));
    fs::write(backup.join("icon-verification.log"), &log)?;
    print!("{log}");
    if !result.status.success() {
        bail!("Icon lookup verification failed; installed module and Caelestia shell were not modified.");
    }
    let module = util::home().join(".local/share/caelestia-mint/qml/CaelestiaMint/Icons");
    fs::create_dir_all(&module)?;
    for file in ["libminticonpaths.so", "qmldir"] {
        self::backup(&module.join(file), backup)?;
    }
    let staged = module.join(".libminticonpaths.staged.so");
    fs::copy(build.join("libminticonpaths.so"), &staged)?;
    fs::rename(&staged, module.join("libminticonpaths.so"))?;
    fs::write(module.join("qmldir"), ICONS_QMLDIR)?;
    let shell = util::home().join(".config/quickshell/caelestia/shell.qml");
    self::backup(&shell, backup)?;
    let text = fs::read_to_string(&shell)?;
    if !text.contains("import CaelestiaMint.Icons") {
        fs::write(&shell, text.replacen("import QtQuick\n", "import QtQuick\nimport CaelestiaMint.Icons 1.0\n", 1))?;
    }
    println!("Caelestia now initializes icon search paths before resolving desktop icons.");
    Ok(())
}

pub fn repair_desktop(steam_only: bool) -> Result<()> {
    let backup = backup_dir("desktop-repair-")?;
    repair_steam(&backup)?;
    if !steam_only {
        repair_icons(&backup)?;
    }
    println!("Backup: {}", backup.display());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const CAELESTIA: &str = "import QtQuick\nimport Quickshell\n\nVariants {\n    PanelWindow {\n        id: win\n        required property ShellScreen modelData\n\n        screen: modelData\n        WlrLayershell.layer: contentItem.Config.background.wallpaperEnabled ? WlrLayer.Background : WlrLayer.Bottom\n        color: contentItem.Config.background.wallpaperEnabled ? \"black\" : \"transparent\"\n        Loader {\n            active: Config.background.wallpaperEnabled\n        }\n    }\n}\n";

    #[test]
    fn patches_and_restores_caelestia_background() {
        let patched = patch_background(CAELESTIA).unwrap();
        assert!(patched.contains(MARKER_QML));
        assert!(patched.contains("import Quickshell.Io\n"));
        assert!(patched.contains("active: win.effectiveWallpaperEnabled"));
        assert_eq!(patch_background(&patched).unwrap(), patched, "idempotent");
        assert_eq!(unpatch_background(&patched), CAELESTIA);
        assert!(patch_background("import Quickshell\n").is_err());
    }

    #[test]
    fn removes_only_marked_lua() {
        let source = format!("local a = 1\n{LUA_PATCH}local b = 2\n");
        assert_eq!(unpatch_lua(&source), "local a = 1\n\nlocal b = 2\n");
    }
}
