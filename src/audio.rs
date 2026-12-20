//! Mute only the wallpaper's playback streams while another application is audible.

use crate::config::Config;
use crate::util::{self, APP_ID};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

pub fn renderer_environment(env: &mut HashMap<String, String>) {
    let mut pipewire = env.get("PIPEWIRE_PROPS").map(|s| s.trim().to_string()).unwrap_or_default();
    if pipewire.starts_with('{') && pipewire.ends_with('}') {
        pipewire = pipewire[1..pipewire.len() - 1].to_string();
    }
    let pulse = env.get("PULSE_PROP").cloned().unwrap_or_default();
    env.insert("PULSE_PROP".into(), format!("{pulse} application.id={APP_ID}"));
    env.insert("PIPEWIRE_PROPS".into(), format!("{{ {pipewire} application.id=\"{APP_ID}\" }}"));
}

/// Follow parent IDs; a generic Wine/Steam process name is never enough.
pub fn descendant(mut pid: i32, roots: &HashSet<i32>, parent: &dyn Fn(i32) -> Option<i32>) -> bool {
    let mut seen = HashSet::new();
    while pid > 1 && seen.insert(pid) {
        if roots.contains(&pid) {
            return true;
        }
        match parent(pid) {
            Some(next) => pid = next,
            None => break,
        }
    }
    false
}

fn prop<'a>(stream: &'a Value, key: &str) -> Option<&'a Value> {
    stream.get("properties")?.get(key)
}

fn prop_str(stream: &Value, key: &str) -> String {
    match prop(stream, key) {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Number(n)) => n.to_string(),
        _ => String::new(),
    }
}

pub fn owned(stream: &Value, roots: &HashSet<i32>, parent: &dyn Fn(i32) -> Option<i32>) -> bool {
    if prop_str(stream, "application.id") == APP_ID {
        return true;
    }
    prop_str(stream, "application.process.id").parse::<i32>().is_ok_and(|pid| descendant(pid, roots, parent))
}

pub fn audible(stream: &Value) -> bool {
    if stream.get("corked").and_then(Value::as_bool).unwrap_or(true) || stream.get("mute").and_then(Value::as_bool).unwrap_or(false) {
        return false;
    }
    let role = prop_str(stream, "media.role").to_lowercase();
    if matches!(role.as_str(), "event" | "notification" | "phone" | "communication") {
        return false;
    }
    // RustDesk keeps an uncorked transport open even without music or video.
    let mut application = prop_str(stream, "application.process.binary");
    if application.is_empty() {
        application = prop_str(stream, "application.name");
    }
    let name = application.rsplit('/').next().unwrap_or("").to_lowercase();
    if name == "rustdesk" || name == "rustdesk.exe" {
        return false;
    }
    stream
        .get("volume")
        .and_then(Value::as_object)
        .is_some_and(|channels| channels.values().any(|c| c.get("value").and_then(Value::as_u64).unwrap_or(0) > 0))
}

type Identity = (String, String, String);

fn identity(stream: &Value) -> Identity {
    let client = stream.get("client").map(|c| c.to_string()).unwrap_or_default();
    (client, prop_str(stream, "application.process.id"), prop_str(stream, "object.serial"))
}

pub trait Mixer {
    fn streams(&mut self) -> Result<Vec<Value>, String>;
    fn set_mute(&mut self, index: u64, mute: bool) -> bool;
}

pub struct Pactl;

impl Mixer for Pactl {
    fn streams(&mut self) -> Result<Vec<Value>, String> {
        let output = Command::new("pactl")
            .args(["--format=json", "list", "sink-inputs"])
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output()
            .map_err(|e| e.to_string())?;
        if !output.status.success() {
            return Err("Audio server unavailable".into());
        }
        match serde_json::from_slice(&output.stdout) {
            Ok(Value::Array(list)) => Ok(list),
            _ => Err("Invalid audio stream list".into()),
        }
    }

    fn set_mute(&mut self, index: u64, mute: bool) -> bool {
        Command::new("pactl")
            .args(["set-sink-input-mute", &index.to_string(), if mute { "1" } else { "0" }])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    }
}

/// `pactl subscribe` delivers change notifications so the supervisor polls on demand.
pub fn subscribe() -> Option<std::process::Child> {
    Command::new("pactl")
        .arg("subscribe")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()
}

pub fn is_stream_event(line: &str) -> bool {
    line.contains("sink-input")
}

#[derive(Default)]
pub struct WallpaperAudio {
    changed: HashMap<u64, Identity>,
    hold_until: Option<Instant>,
    pub auto_muted: bool,
    pub error: String,
    reset_pending: bool,
}

impl WallpaperAudio {
    /// The server may restore an earlier automatic mute; honour Sound once per playback.
    pub fn begin_playback(&mut self) {
        self.changed.clear();
        self.reset_pending = true;
    }

    /// Time at which a pending automatic mute must be released, if any.
    pub fn next_deadline(&self) -> Option<Instant> {
        self.hold_until.filter(|_| self.auto_muted)
    }

    pub fn poll(&mut self, config: &Config, roots: &HashSet<i32>, mixer: &mut dyn Mixer, now: Instant) {
        self.poll_with(config, roots, mixer, now, &util::parent_pid)
    }

    pub fn poll_with(&mut self, config: &Config, roots: &HashSet<i32>, mixer: &mut dyn Mixer, now: Instant,
                     parent: &dyn Fn(i32) -> Option<i32>) {
        let streams = match mixer.streams() {
            Ok(streams) => streams,
            Err(_) => {
                self.error = "No se puede comprobar el audio de otras aplicaciones.".into();
                return;
            }
        };
        let (mine, others): (Vec<&Value>, Vec<&Value>) = streams.iter().partition(|s| owned(s, roots, parent));
        if others.iter().any(|s| audible(s)) {
            self.hold_until = Some(now + Duration::from_secs(1));
        }
        self.auto_muted = config.auto_mute && self.hold_until.is_some_and(|h| now < h);
        let current: HashMap<u64, Identity> =
            mine.iter().filter_map(|s| Some((s.get("index")?.as_u64()?, identity(s)))).collect();
        self.changed.retain(|k, v| current.get(k) == Some(v));
        let initialise = self.reset_pending && !mine.is_empty();
        let mute = config.muted || self.auto_muted;
        let mut failed = false;
        for stream in &mine {
            let Some(index) = stream.get("index").and_then(Value::as_u64) else { continue };
            // After initialisation, never unmute a stream that the user muted.
            if !mute && !self.changed.contains_key(&index) && !initialise {
                continue;
            }
            if mute == stream.get("mute").and_then(Value::as_bool).unwrap_or(false) {
                continue;
            }
            if mixer.set_mute(index, mute) {
                if mute {
                    self.changed.insert(index, identity(stream));
                } else {
                    self.changed.remove(&index);
                }
            } else {
                failed = true;
            }
        }
        // While another app plays, keep initialisation pending: its end must unmute as well.
        if initialise && !self.auto_muted && !failed {
            self.reset_pending = false;
        }
        self.error = if failed { "No se ha podido cambiar el silencio del fondo.".into() } else { String::new() };
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    struct Fake {
        streams: Vec<Value>,
        calls: Vec<(u64, bool)>,
    }

    impl Mixer for Fake {
        fn streams(&mut self) -> Result<Vec<Value>, String> {
            Ok(self.streams.clone())
        }
        fn set_mute(&mut self, index: u64, mute: bool) -> bool {
            self.calls.push((index, mute));
            for s in &mut self.streams {
                if s["index"] == index {
                    s["mute"] = json!(mute);
                }
            }
            true
        }
    }

    fn stream(index: u64, pid: i32, mute: bool, corked: bool) -> Value {
        json!({"index": index, "client": index, "mute": mute, "corked": corked,
               "volume": {"front-left": {"value": 65536}},
               "properties": {"application.process.id": pid.to_string(), "object.serial": index.to_string()}})
    }

    fn parent(pid: i32) -> Option<i32> {
        match pid { 11 => Some(10), _ => None }
    }

    #[test]
    fn ducks_wallpaper_while_other_app_plays() {
        let mut config = Config::default();
        config.muted = false;
        let roots = HashSet::from([10]);
        let mut mixer = Fake { streams: vec![stream(1, 11, false, false), stream(2, 50, false, false)], calls: vec![] };
        let mut audio = WallpaperAudio::default();
        let start = Instant::now();
        audio.poll_with(&config, &roots, &mut mixer, start, &parent);
        assert!(audio.auto_muted);
        assert_eq!(mixer.calls, vec![(1, true)]);
        mixer.streams[1]["corked"] = json!(true);
        audio.poll_with(&config, &roots, &mut mixer, start + Duration::from_millis(500), &parent);
        assert!(audio.auto_muted, "one second release delay");
        audio.poll_with(&config, &roots, &mut mixer, start + Duration::from_secs(2), &parent);
        assert!(!audio.auto_muted);
        assert_eq!(mixer.calls.last(), Some(&(1, false)));
    }

    #[test]
    fn preserves_user_mute_but_initialises_new_playback() {
        let mut config = Config::default();
        config.muted = false;
        let roots = HashSet::from([10]);
        let mut mixer = Fake { streams: vec![stream(1, 11, true, false)], calls: vec![] };
        let mut audio = WallpaperAudio::default();
        audio.poll_with(&config, &roots, &mut mixer, Instant::now(), &parent);
        assert!(mixer.calls.is_empty(), "a stream muted by the user stays muted");
        audio.begin_playback();
        audio.poll_with(&config, &roots, &mut mixer, Instant::now(), &parent);
        assert_eq!(mixer.calls, vec![(1, false)], "an inherited mute is released once");
        mixer.streams[0]["mute"] = json!(true);
        audio.poll_with(&config, &roots, &mut mixer, Instant::now(), &parent);
        assert_eq!(mixer.calls.len(), 1);
    }

    #[test]
    fn ignores_notifications_and_rustdesk() {
        let mut s = stream(3, 1, false, false);
        assert!(audible(&s));
        s["properties"]["media.role"] = json!("Notification");
        assert!(!audible(&s));
        let mut r = stream(4, 1, false, false);
        r["properties"]["application.process.binary"] = json!("/usr/bin/rustdesk");
        assert!(!audible(&r));
    }

    #[test]
    fn tags_renderer_environment() {
        let mut env = HashMap::from([("PIPEWIRE_PROPS".to_string(), "{ media.role=Music }".to_string())]);
        renderer_environment(&mut env);
        assert!(env["PIPEWIRE_PROPS"].contains("media.role=Music"));
        assert!(env["PIPEWIRE_PROPS"].ends_with(&format!("application.id=\"{APP_ID}\" }}")));
        assert!(env["PULSE_PROP"].contains(APP_ID));
    }
}
