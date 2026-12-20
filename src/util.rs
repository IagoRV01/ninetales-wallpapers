//! Small filesystem, process and path helpers shared by every subcommand.

use anyhow::{bail, Context, Result};
use serde::Serialize;
use std::ffi::OsStr;
use std::fs;
use std::io::{Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};
use std::sync::OnceLock;
use std::time::{SystemTime, UNIX_EPOCH};

pub const APP_ID: &str = "io.github.iago.NinetalesWallpapers";

pub fn home() -> &'static Path {
    static HOME: OnceLock<PathBuf> = OnceLock::new();
    HOME.get_or_init(|| {
        std::env::var_os("HOME")
            .filter(|h| !h.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("/"))
    })
}

fn xdg(variable: &str, fallback: &str) -> PathBuf {
    std::env::var_os(variable)
        .filter(|v| Path::new(v).is_absolute())
        .map(PathBuf::from)
        .unwrap_or_else(|| home().join(fallback))
}

pub fn config_dir() -> PathBuf {
    xdg("XDG_CONFIG_HOME", ".config").join("ninetales-wallpapers")
}

pub fn state_dir() -> PathBuf {
    xdg("XDG_STATE_HOME", ".local/state").join("ninetales-wallpapers")
}

pub fn cache_dir() -> PathBuf {
    xdg("XDG_CACHE_HOME", ".cache").join("ninetales-wallpapers")
}

pub fn data_dir() -> PathBuf {
    home().join(".local/share/ninetales-wallpapers")
}

pub fn config_file() -> PathBuf {
    config_dir().join("config.json")
}

pub fn status_file() -> PathBuf {
    state_dir().join("runtime.json")
}

pub fn now_ms() -> f64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs_f64() * 1000.0).unwrap_or(0.0)
}

pub fn now_secs() -> f64 {
    now_ms() / 1000.0
}

pub fn now_ns() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_nanos() as u64).unwrap_or(0)
}

/// Write JSON through a synced temporary file so readers never see partial state.
pub fn atomic_json<T: Serialize + ?Sized>(path: &Path, value: &T) -> Result<()> {
    let mut data = serde_json::to_vec_pretty(value)?;
    data.push(b'\n');
    atomic_write(path, &data)
}

pub fn atomic_write(path: &Path, data: &[u8]) -> Result<()> {
    let parent = path.parent().context("path without parent")?;
    fs::create_dir_all(parent)?;
    let name = path.file_name().context("path without name")?.to_string_lossy();
    let temp = parent.join(format!(".{name}.{}.{}", std::process::id(), random_hex(4)));
    let result = (|| -> Result<()> {
        let mut file = fs::File::create(&temp)?;
        file.write_all(data)?;
        file.sync_all()?;
        fs::rename(&temp, path)?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temp);
    }
    result
}

pub fn read_json(path: &Path) -> Option<serde_json::Value> {
    serde_json::from_slice(&fs::read(path).ok()?).ok()
}

/// Cryptographically random hexadecimal text from the kernel CSPRNG.
pub fn random_hex(bytes: usize) -> String {
    hex(&random_bytes(bytes))
}

pub fn random_bytes(count: usize) -> Vec<u8> {
    let mut buffer = vec![0u8; count];
    let mut file = fs::File::open("/dev/urandom").expect("/dev/urandom");
    file.read_exact(&mut buffer).expect("/dev/urandom");
    buffer
}

pub fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

pub fn is_executable(path: &Path) -> bool {
    fs::metadata(path).map(|m| m.is_file() && m.permissions().mode() & 0o111 != 0).unwrap_or(false)
}

pub fn which(name: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path).map(|dir| dir.join(name)).find(|candidate| is_executable(candidate))
}

/// Lexical normalisation: resolve `.` and `..` without touching the filesystem.
pub fn normalize(path: &Path) -> PathBuf {
    let mut result = PathBuf::new();
    for component in path.components() {
        match component {
            Component::ParentDir => {
                result.pop();
            }
            Component::CurDir => {}
            other => result.push(other.as_os_str()),
        }
    }
    result
}

/// Canonicalise when possible, otherwise normalise lexically (missing files).
pub fn resolve(path: &Path) -> PathBuf {
    fs::canonicalize(path).unwrap_or_else(|_| {
        let absolute = if path.is_absolute() {
            path.to_path_buf()
        } else {
            std::env::current_dir().unwrap_or_default().join(path)
        };
        normalize(&absolute)
    })
}

pub fn expand_user(path: &str) -> PathBuf {
    match path.strip_prefix("~/") {
        Some(rest) => home().join(rest),
        None if path == "~" => home().to_path_buf(),
        None => PathBuf::from(path),
    }
}

pub fn file_uri(path: &Path) -> String {
    let mut uri = String::from("file://");
    for &byte in path.as_os_str().as_bytes() {
        if byte.is_ascii_alphanumeric() || b"/-_.~".contains(&byte) {
            uri.push(byte as char);
        } else {
            uri.push_str(&format!("%{byte:02X}"));
        }
    }
    uri
}

pub fn lower_extension(path: &Path) -> String {
    path.extension().map(|e| e.to_string_lossy().to_lowercase()).unwrap_or_default()
}

/// Command line of a process owned by the current user, or None.
pub fn own_process_args(pid: i32) -> Option<Vec<Vec<u8>>> {
    if pid <= 1 {
        return None;
    }
    let proc = PathBuf::from(format!("/proc/{pid}"));
    let meta = fs::metadata(&proc).ok()?;
    if meta.uid() != unsafe { libc::getuid() } {
        return None;
    }
    let raw = fs::read(proc.join("cmdline")).ok()?;
    Some(raw.split(|&b| b == 0).filter(|a| !a.is_empty()).map(<[u8]>::to_vec).collect())
}

/// True when the process is one of this application's entry points running `command`.
pub fn is_our_process(pid: i32, command: &str) -> bool {
    let Some(args) = own_process_args(pid) else { return false };
    let ours = args.iter().take(3).any(|a| {
        let name = Path::new(OsStr::from_bytes(a)).file_name().map(|n| n.as_bytes().to_vec()).unwrap_or_default();
        name == b"ninetales-wallpapers" || a.windows(20).any(|w| w == b"ninetales_wallpapers")
    });
    ours && args.iter().any(|a| a == command.as_bytes())
}

pub fn send_signal(pid: i32, signal: i32) -> bool {
    pid > 1 && unsafe { libc::kill(pid, signal) } == 0
}

pub fn parent_pid(pid: i32) -> Option<i32> {
    let data = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    data.rsplit_once(')')?.1.split_whitespace().nth(1)?.parse().ok()
}

/// Resident memory of a process tree in KiB and its children, for the live usage display.
pub fn process_tree(root: i32) -> Vec<i32> {
    let mut children: std::collections::HashMap<i32, Vec<i32>> = Default::default();
    if let Ok(entries) = fs::read_dir("/proc") {
        for entry in entries.flatten() {
            if let Some(pid) = entry.file_name().to_str().and_then(|n| n.parse::<i32>().ok()) {
                if let Some(parent) = parent_pid(pid) {
                    children.entry(parent).or_default().push(pid);
                }
            }
        }
    }
    let mut result = vec![root];
    let mut index = 0;
    while index < result.len() {
        if let Some(list) = children.get(&result[index]) {
            result.extend(list);
        }
        index += 1;
    }
    result
}

pub fn rss_kib(pid: i32) -> u64 {
    fs::read_to_string(format!("/proc/{pid}/status"))
        .ok()
        .and_then(|s| {
            s.lines()
                .find(|l| l.starts_with("VmRSS:"))
                .and_then(|l| l.split_whitespace().nth(1)?.parse().ok())
        })
        .unwrap_or(0)
}

/// utime + stime in clock ticks.
pub fn cpu_ticks(pid: i32) -> u64 {
    fs::read_to_string(format!("/proc/{pid}/stat"))
        .ok()
        .and_then(|s| {
            let fields: Vec<&str> = s.rsplit_once(')')?.1.split_whitespace().collect();
            Some(fields.get(11)?.parse::<u64>().ok()? + fields.get(12)?.parse::<u64>().ok()?)
        })
        .unwrap_or(0)
}

pub fn clock_ticks() -> u64 {
    let value = unsafe { libc::sysconf(libc::_SC_CLK_TCK) };
    if value > 0 { value as u64 } else { 100 }
}

pub fn hyprland_socket_dir() -> Option<PathBuf> {
    let runtime = std::env::var_os("XDG_RUNTIME_DIR")?;
    let signature = std::env::var("HYPRLAND_INSTANCE_SIGNATURE").ok()?;
    if signature.is_empty() || signature.contains('/') {
        return None;
    }
    Some(Path::new(&runtime).join("hypr").join(signature))
}

pub fn session_alive() -> bool {
    use std::os::unix::fs::FileTypeExt;
    hyprland_socket_dir()
        .and_then(|d| fs::metadata(d.join(".socket.sock")).ok())
        .map(|m| m.file_type().is_socket())
        .unwrap_or(false)
}

/// Copy a directory tree, recreating symlinks rather than following them.
pub fn copy_tree(source: &Path, target: &Path) -> Result<()> {
    fs::create_dir_all(target)?;
    for entry in fs::read_dir(source)? {
        let entry = entry?;
        let kind = entry.file_type()?;
        let destination = target.join(entry.file_name());
        if kind.is_symlink() {
            std::os::unix::fs::symlink(fs::read_link(entry.path())?, &destination)?;
        } else if kind.is_dir() {
            copy_tree(&entry.path(), &destination)?;
        } else if kind.is_file() {
            fs::copy(entry.path(), &destination)?;
        }
    }
    Ok(())
}

pub fn ensure(condition: bool, message: &str) -> Result<()> {
    if !condition {
        bail!("{message}");
    }
    Ok(())
}

pub fn open_log(name: &str) -> Result<fs::File> {
    let dir = state_dir();
    fs::create_dir_all(&dir)?;
    Ok(fs::OpenOptions::new().create(true).append(true).open(dir.join(name))?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_parent_components() {
        assert_eq!(normalize(Path::new("/a/b/../c/./d")), PathBuf::from("/a/c/d"));
        assert_eq!(normalize(Path::new("/a/../../etc")), PathBuf::from("/etc"));
    }

    #[test]
    fn file_uris_are_escaped() {
        assert_eq!(file_uri(Path::new("/tmp/a b#.mp4")), "file:///tmp/a%20b%23.mp4");
    }

    #[test]
    fn random_hex_has_requested_length() {
        let value = random_hex(16);
        assert_eq!(value.len(), 32);
        assert!(value.chars().all(|c| c.is_ascii_hexdigit()));
    }
}

/// Async-signal-safe flags for the simple loops (Steam supervisor, bridge, wrapper).
pub mod signals {
    use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};

    static TERMINATE: AtomicBool = AtomicBool::new(false);
    /// 0 = no request, SIGUSR1 = pause, SIGUSR2 = resume.
    static PAUSE: AtomicI32 = AtomicI32::new(0);

    extern "C" fn handler(signal: libc::c_int) {
        match signal {
            libc::SIGUSR1 | libc::SIGUSR2 => PAUSE.store(signal, Ordering::SeqCst),
            _ => TERMINATE.store(true, Ordering::SeqCst),
        }
    }

    fn install(signal: libc::c_int) {
        unsafe {
            let mut action: libc::sigaction = std::mem::zeroed();
            action.sa_sigaction = handler as *const () as usize;
            libc::sigemptyset(&mut action.sa_mask);
            libc::sigaction(signal, &action, std::ptr::null_mut());
        }
    }

    pub fn install_all() {
        for signal in [libc::SIGTERM, libc::SIGINT, libc::SIGHUP, libc::SIGUSR1, libc::SIGUSR2] {
            install(signal);
        }
    }

    pub fn terminating() -> bool {
        TERMINATE.load(Ordering::SeqCst)
    }

    pub fn request_stop() {
        TERMINATE.store(true, Ordering::SeqCst);
    }

    /// Pending pause request: Some(true) to pause, Some(false) to resume.
    pub fn take_pause() -> Option<bool> {
        match PAUSE.swap(0, Ordering::SeqCst) {
            libc::SIGUSR1 => Some(true),
            libc::SIGUSR2 => Some(false),
            _ => None,
        }
    }

    /// Sleep in short steps; returns false once termination was requested.
    pub fn sleep(seconds: f64) -> bool {
        let until = std::time::Instant::now() + std::time::Duration::from_secs_f64(seconds);
        while std::time::Instant::now() < until {
            if terminating() {
                return false;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        !terminating()
    }
}
