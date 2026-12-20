//! Experimental Proton → private Xvfb window → native Wayland background bridge.
//!
//! Never captures the user's display. Every child, prefix and buffer belongs to
//! this bridge. The renderer's virtual screen is copied with MIT-SHM straight
//! into the player's Wayland buffers; nothing is encoded or decoded.

use crate::config::Config;
use crate::proton::{self, Found};
use crate::util::{self, signals};
use crate::{core, hypr, library};
use anyhow::{anyhow, bail, Context, Result};
use std::collections::HashMap;
use std::fs::File;
use std::io::{BufRead, BufReader, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};
use x11rb::connection::Connection as _;
use x11rb::protocol::xproto::{AtomEnum, ConnectionExt as _, ImageFormat};

pub struct Bridge {
    log: File,
    children: Vec<Child>,
    env: Option<HashMap<String, String>>,
    found: Option<Found>,
    root: PathBuf,
    temp: Option<PathBuf>,
}

impl Bridge {
    pub fn new(log: File) -> Bridge {
        let root = util::data_dir().join("proton");
        Bridge { log, children: Vec::new(), env: None, found: None, root, temp: None }
    }

    fn say(&mut self, text: &str) {
        let _ = writeln!(self.log, "{text}");
    }

    fn launch(&mut self, argv: &[String], env: &HashMap<String, String>, cwd: Option<&Path>, capture: bool) -> Result<usize> {
        let mut command = Command::new(&argv[0]);
        command.args(&argv[1..]).env_clear().envs(env).stdin(Stdio::null());
        if capture {
            command.stdout(Stdio::piped()).stderr(self.log.try_clone()?);
        } else {
            command.stdout(self.log.try_clone()?).stderr(self.log.try_clone()?);
        }
        if let Some(cwd) = cwd {
            command.current_dir(cwd);
        }
        let child = command.spawn().with_context(|| argv[0].clone())?;
        self.children.push(child);
        Ok(self.children.len() - 1)
    }

    fn control(&mut self, args: &[&str]) -> Result<()> {
        let found = self.found.clone().unwrap();
        let env = self.env.clone().unwrap();
        let index = self.launch(&proton::control_command(&found, args), &env, Some(&proton::engine_cwd(&found)), false)?;
        let until = Instant::now() + Duration::from_secs(10);
        loop {
            if let Some(status) = self.children[index].try_wait()? {
                if !status.success() {
                    bail!("El motor oficial rechazó el comando de control.");
                }
                return Ok(());
            }
            if Instant::now() > until {
                let _ = self.children[index].kill();
                bail!("El motor oficial no responde al control.");
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    pub fn run(mut self, on_ready: &mut dyn FnMut(&str)) -> Result<()> {
        std::fs::create_dir_all(&self.root)?;
        let lock = File::create(self.root.join("bridge.lock"))?;
        if unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
            bail!("Ya hay un puente Proton activo.");
        }
        signals::install_all();
        let result = self.play(on_ready);
        self.cleanup();
        match result {
            Err(error) if signals::terminating() => {
                self.say(&format!("Bridge stopped: {error}"));
                Ok(())
            }
            other => other,
        }
    }

    fn seed_prefix(&self) -> Result<()> {
        let prefix = self.root.join("compatdata");
        if prefix.join("pfx").is_dir() {
            return Ok(());
        }
        let seed = library::steam_libraries()
            .into_iter()
            .map(|p| p.join("steamapps/compatdata/431960"))
            .find(|p| p.join("pfx").is_dir());
        std::fs::create_dir_all(&self.root)?;
        let Some(seed) = seed else {
            std::fs::create_dir_all(&prefix)?;
            return Ok(());
        };
        // Preserve DOS drive symlinks; never follow the Z: mapping into the host.
        let staging_root = self.root.join(format!("seed-{}", util::random_hex(6)));
        let staging = staging_root.join("compatdata");
        let result = (|| -> Result<()> {
            util::copy_tree(&seed.join("pfx"), &staging.join("pfx"))?;
            for name in ["version", "tracked_files", "config_info"] {
                if seed.join(name).is_file() {
                    std::fs::copy(seed.join(name), staging.join(name))?;
                }
            }
            // An interrupted copy can never become the active prefix.
            if prefix.exists() {
                std::fs::remove_dir(&prefix)?;
            }
            std::fs::rename(&staging, &prefix)?;
            Ok(())
        })();
        let _ = std::fs::remove_dir_all(&staging_root);
        result
    }

    fn start_xvfb(&mut self, width: u32, height: u32, authority: &Path) -> Result<(usize, String)> {
        let mut fds = [0; 2];
        if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) } != 0 {
            bail!("pipe: {}", std::io::Error::last_os_error());
        }
        let (read, write) = unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) };
        let write_fd = write.as_raw_fd();
        let mut command = Command::new("Xvfb");
        command
            .args(["-displayfd", &write_fd.to_string(), "-screen", "0", &format!("{width}x{height}x24"), "-noreset",
                   "-nolisten", "tcp", "-auth"])
            .arg(authority)
            .stdin(Stdio::null())
            .stdout(self.log.try_clone()?)
            .stderr(self.log.try_clone()?);
        use std::os::unix::process::CommandExt;
        unsafe {
            command.pre_exec(move || {
                libc::fcntl(write_fd, libc::F_SETFD, 0);
                Ok(())
            });
        }
        self.children.push(command.spawn().context("Xvfb")?);
        drop(write);
        let mut poll = libc::pollfd { fd: read.as_raw_fd(), events: libc::POLLIN, revents: 0 };
        if unsafe { libc::poll(&mut poll, 1, 10_000) } <= 0 {
            bail!("Xvfb no inició una pantalla virtual.");
        }
        let mut buffer = [0u8; 64];
        let count = unsafe { libc::read(read.as_raw_fd(), buffer.as_mut_ptr() as *mut libc::c_void, buffer.len()) };
        let number = String::from_utf8_lossy(&buffer[..count.max(0) as usize]).trim().to_string();
        if number.is_empty() || !number.bytes().all(|b| b.is_ascii_digit()) {
            bail!("Xvfb devolvió una pantalla no válida.");
        }
        Ok((self.children.len() - 1, number))
    }

    fn play(&mut self, on_ready: &mut dyn FnMut(&str)) -> Result<()> {
        let config = Config::load();
        let libraries = library::steam_libraries();
        let found = proton::validate(&config, &libraries)?;
        let found = proton::prepare_application(&found, &config, &self.root.join("application"))?;
        self.found = Some(found.clone());
        let selection = config.selection.as_ref().context("Selecciona un fondo.")?;
        let wall = library::wallpaper_from_path(Path::new(&selection.path))?;
        let screens: Vec<_> = hypr::monitors().into_iter().filter(|s| config.output == "*" || config.output == s.name).collect();
        if screens.is_empty() {
            bail!("No hay monitores disponibles.");
        }
        // A single private render is mirrored to the selected outputs; no desktop capture.
        let width = screens.iter().map(|s| s.width).max().unwrap_or(1920).max(2);
        let height = screens.iter().map(|s| s.height).max().unwrap_or(1080).max(2);
        let (width, height) = (width + width % 2, height + height % 2);
        let fps = config.fps.min(30);
        self.say("NW_STAGE: Preparing the Proton prefix");
        self.seed_prefix()?;

        let temp = std::env::temp_dir().join(format!("nw-proton-{}", util::random_hex(6)));
        std::fs::create_dir(&temp)?;
        std::fs::set_permissions(&temp, std::os::unix::fs::PermissionsExt::from_mode(0o700))?;
        self.temp = Some(temp.clone());
        let authority = temp.join("Xauthority");
        let cookie = util::random_bytes(16);
        // A wildcard-family record permits Xvfb's dynamically allocated display.
        write_authority(&authority, "", &cookie)?;
        let (xvfb, number) = self.start_xvfb(width, height, &authority)?;
        // Same cookie plus the now-known number for clients that need an exact match.
        write_authority(&authority, &number, &cookie)?;
        let display = format!(":{number}");
        let env = proton::environment(&found, &display, &authority, &self.root.join("compatdata"));
        self.env = Some(env.clone());

        self.say("NW_STAGE: Checking the private X11 connection");
        std::env::set_var("XAUTHORITY", &authority);
        let (conn, screen) = x11rb::connect(Some(&display)).map_err(|e| anyhow!("No se puede conectar a la pantalla virtual. Consulta official-renderer.log. ({e})"))?;
        let root = conn.setup().roots[screen].root;

        self.say("NW_STAGE: Starting Wallpaper Engine through Proton");
        let startup = self.launch(&proton::command(&found, &["-silent"]), &env, Some(&proton::engine_cwd(&found)), false)?;
        let title = format!("NinetalesWallpaper-{}", util::random_hex(8));
        let deadline = Instant::now() + Duration::from_secs(100);
        let mut next_open = Instant::now() + Duration::from_secs(8);
        let mut window = None;
        while Instant::now() < deadline && !signals::terminating() {
            if self.children[xvfb].try_wait()?.is_some() {
                bail!("La pantalla virtual se cerró.");
            }
            if let Some(status) = self.children[startup].try_wait()? {
                if !status.success() {
                    bail!("Proton terminó al iniciar ({}). Consulta official-renderer.log.", status.code().unwrap_or(-1));
                }
            }
            if Instant::now() >= next_open {
                let argv = proton::open_command(&found, &wall, &title, width, height);
                self.launch(&argv, &env, Some(&proton::engine_cwd(&found)), false)?;
                next_open = Instant::now() + Duration::from_secs(15);
            }
            window = find_window(&conn, root, &title)?;
            if window.is_some() {
                break;
            }
            signals::sleep(1.0);
        }
        if signals::terminating() {
            bail!("Bridge stopped");
        }
        let window = window.context("Proton no abrió el fondo oficial. Consulta renderer.log; puedes volver al motor nativo.")?;
        self.say(&format!("NW_STAGE: Wallpaper window 0x{window:x} found; starting the Wayland stream"));
        self.control(&[if config.muted { "mute" } else { "unmute" }])?;
        self.control(&["play"])?;
        let mut visible = self.inspect(&conn, window, "official-window.png") && self.inspect(&conn, root, "official-display.png");
        if !visible {
            signals::sleep(5.0);
            // Wine's GL child windows can be absent from the parent's image;
            // the dedicated viewport contains only this renderer.
            visible = self.inspect(&conn, window, "official-window.png") && self.inspect(&conn, root, "official-display.png");
        }
        if !visible {
            bail!("El motor oficial produce una imagen negra. Consulta official-display.png y official-renderer.log.");
        }
        drop(conn);

        let mut player_env: HashMap<String, String> = proton::native_environment(&std::env::vars().collect());
        player_env.insert("XAUTHORITY".into(), authority.to_string_lossy().into_owned());
        let argv = vec![core::cli_binary().to_string_lossy().into_owned(), "player".into(), "--x11".into(), display.clone(),
                        "--fps".into(), fps.to_string()];
        let player = self.launch(&argv, &player_env, None, true)?;
        let (tx, rx) = mpsc::channel::<String>();
        let stdout = self.children[player].stdout.take().unwrap();
        let mut log = self.log.try_clone()?;
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                let _ = writeln!(log, "{line}");
                if line.contains("NW_READY:") || line.contains("NW_ERROR:") {
                    let _ = tx.send(line);
                }
            }
        });
        let mut paused = false;
        while !signals::terminating() {
            while let Ok(line) = rx.try_recv() {
                if let Some((_, error)) = line.split_once("NW_ERROR:") {
                    bail!("{}", error.trim());
                }
                if let Some((_, output)) = line.split_once("NW_READY:") {
                    on_ready(output.trim());
                }
            }
            for (name, index) in [("Xvfb", xvfb), ("reproductor", player)] {
                if let Some(status) = self.children[index].try_wait()? {
                    bail!("El proceso {name} se cerró ({}).", status.code().unwrap_or(-1));
                }
            }
            if let Some(pause) = signals::take_pause() {
                if pause != paused {
                    let pid = self.children[player].id() as i32;
                    if pause {
                        self.control(&["pause"])?;
                        util::send_signal(pid, libc::SIGSTOP);
                    } else {
                        util::send_signal(pid, libc::SIGCONT);
                        self.control(&["play"])?;
                    }
                    paused = pause;
                }
            }
            signals::sleep(0.25);
        }
        Ok(())
    }

    /// Copy one frame, record diagnostics and report whether it is not black.
    fn inspect(&mut self, conn: &impl x11rb::connection::Connection, drawable: u32, name: &str) -> bool {
        let result = (|| -> Result<(bool, u8, f64)> {
            let geometry = conn.get_geometry(drawable)?.reply()?;
            let (w, h) = (geometry.width as u32, geometry.height as u32);
            let image = conn.get_image(ImageFormat::Z_PIXMAP, drawable, 0, 0, w as u16, h as u16, !0)?.reply()?;
            let data = image.data;
            let stride = (data.len() as u32 / h.max(1)) as usize;
            let mut rgb = image::RgbImage::new(w, h);
            let (mut peak, mut sum, mut count) = (0u8, 0u64, 0u64);
            for (y, row) in data.chunks_exact(stride).enumerate().take(h as usize) {
                for x in 0..w as usize {
                    let p = &row[x * 4..x * 4 + 3];
                    rgb.put_pixel(x as u32, y as u32, image::Rgb([p[2], p[1], p[0]]));
                    if x % 8 == 0 && y % 8 == 0 {
                        peak = peak.max(p[0]).max(p[1]).max(p[2]);
                        sum += p.iter().map(|&v| v as u64).sum::<u64>();
                        count += 3;
                    }
                }
            }
            let preview = image::imageops::thumbnail(&rgb, 1280, (1280 * h / w.max(1)).max(1));
            preview.save(util::state_dir().join(name))?;
            Ok((peak > 5, peak, sum as f64 / count.max(1) as f64))
        })();
        match result {
            Ok((visible, peak, mean)) => {
                self.say(&format!("NW_FRAME: {name} peak={peak} mean={mean:.3}"));
                visible
            }
            Err(error) => {
                self.say(&format!("NW_FRAME: {name} unavailable: {error}"));
                false
            }
        }
    }

    fn cleanup(&mut self) {
        // Wine may detach from its process group: address only the private prefix.
        if let (Some(env), Some(found)) = (&self.env, &self.found) {
            let wineserver = Path::new(&found.proton).parent().map(|p| p.join("files/bin/wineserver"));
            if let Some(wineserver) = wineserver.filter(|w| w.is_file()) {
                if let Ok(mut child) = Command::new(wineserver).arg("-k").env_clear().envs(env).stdin(Stdio::null())
                    .stdout(Stdio::null()).stderr(Stdio::null()).spawn()
                {
                    let until = Instant::now() + Duration::from_secs(3);
                    while Instant::now() < until && matches!(child.try_wait(), Ok(None)) {
                        std::thread::sleep(Duration::from_millis(50));
                    }
                    let _ = child.kill();
                    let _ = child.wait();
                }
            }
        }
        for child in self.children.iter_mut().rev() {
            if matches!(child.try_wait(), Ok(None)) {
                let pid = child.id() as i32;
                util::send_signal(pid, libc::SIGCONT);
                util::send_signal(pid, libc::SIGTERM);
                let until = Instant::now() + Duration::from_secs(1);
                while Instant::now() < until && matches!(child.try_wait(), Ok(None)) {
                    std::thread::sleep(Duration::from_millis(20));
                }
                let _ = child.kill();
                let _ = child.wait();
            }
        }
        self.children.clear();
        self.env = None;
        // Credentials stay until every process that used them has stopped.
        if let Some(temp) = self.temp.take() {
            let _ = std::fs::remove_dir_all(temp);
        }
    }
}

fn write_authority(path: &Path, number: &str, cookie: &[u8]) -> Result<()> {
    fn field(out: &mut Vec<u8>, data: &[u8]) {
        out.extend((data.len() as u16).to_be_bytes());
        out.extend(data);
    }
    let mut data = 65535u16.to_be_bytes().to_vec();
    field(&mut data, b"");
    field(&mut data, number.as_bytes());
    field(&mut data, b"MIT-MAGIC-COOKIE-1");
    field(&mut data, cookie);
    use std::os::unix::fs::OpenOptionsExt;
    let mut file = std::fs::OpenOptions::new().create(true).write(true).truncate(true).mode(0o600).open(path)?;
    file.write_all(&data)?;
    Ok(())
}

fn window_name(conn: &impl x11rb::connection::Connection, window: u32, net_name: u32) -> Option<String> {
    let wm_name: u32 = AtomEnum::WM_NAME.into();
    for property in [net_name, wm_name] {
        if property == 0 {
            continue;
        }
        let reply = conn.get_property(false, window, property, AtomEnum::ANY, 0, 1024).ok()?.reply().ok()?;
        if !reply.value.is_empty() {
            return Some(String::from_utf8_lossy(&reply.value).into_owned());
        }
    }
    None
}

fn find_window(conn: &impl x11rb::connection::Connection, root: u32, title: &str) -> Result<Option<u32>> {
    let net_name = conn.intern_atom(false, b"_NET_WM_NAME")?.reply().map(|r| r.atom).unwrap_or(0);
    let mut stack = vec![root];
    while let Some(window) = stack.pop() {
        if window != root && window_name(conn, window, net_name).as_deref() == Some(title) {
            return Ok(Some(window));
        }
        if let Ok(tree) = conn.query_tree(window)?.reply() {
            stack.extend(tree.children);
        }
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn writes_wildcard_authority_records() {
        let path = std::env::temp_dir().join(format!("nw-auth-{}", util::random_hex(4)));
        write_authority(&path, "12", &[1; 16]).unwrap();
        let data = std::fs::read(&path).unwrap();
        assert_eq!(&data[..2], &[0xff, 0xff]);
        assert_eq!(&data[2..4], &[0, 0]);
        assert_eq!(&data[4..8], &[0, 2, b'1', b'2']);
        assert_eq!(&data[8..10], &[0, 18]);
        assert_eq!(data.len(), 2 + 2 + 4 + 20 + 18);
        std::fs::remove_file(path).unwrap();
    }
}
