//! Persistent settings, compatible with the JSON written by earlier releases.

use crate::library::Wallpaper;
use crate::util;
use anyhow::{bail, Result};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

pub const FPS_CHOICES: [u32; 4] = [15, 24, 30, 60];
pub const SCALING_CHOICES: [&str; 3] = ["fill", "fit", "stretch"];
pub const COVERED_CHOICES: [u32; 3] = [0, 50, 90];

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct Config {
    pub selection: Option<Wallpaper>,
    pub output: String,
    pub fps: u32,
    pub muted: bool,
    pub scaling: String,
    pub manual_paused: bool,
    pub pause_fullscreen: bool,
    pub pause_battery: bool,
    /// Pause while tiled windows cover every selected output (largest GPU saving).
    pub pause_covered: bool,
    /// Share of the output windows must hide to pause: 0 means any window.
    pub covered_threshold: u32,
    pub autostart: bool,
    pub library_paths: Vec<String>,
    pub files: Vec<String>,
    pub generation: u64,
    pub backend: String,
    pub language: String,
    pub steam_tracking: bool,
    pub steam_on_open: bool,
    pub auto_mute: bool,
    pub login_avatar: String,
    pub login_wallpaper: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub assets_dir: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub official_exe: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub proton_path: Option<String>,
    /// Keys written by other versions are preserved verbatim.
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

impl Default for Config {
    fn default() -> Self {
        Config {
            selection: None,
            output: "*".into(),
            fps: 30,
            muted: true,
            scaling: "fill".into(),
            manual_paused: false,
            pause_fullscreen: true,
            pause_battery: false,
            pause_covered: false,
            covered_threshold: 0,
            autostart: true,
            library_paths: vec![],
            files: vec![],
            generation: 0,
            backend: "proton".into(),
            language: "auto".into(),
            steam_tracking: true,
            steam_on_open: true,
            auto_mute: true,
            login_avatar: String::new(),
            login_wallpaper: String::new(),
            assets_dir: None,
            official_exe: None,
            proton_path: None,
            extra: Map::new(),
        }
    }
}

impl Config {
    pub fn load() -> Config {
        std::fs::read(util::config_file())
            .ok()
            .and_then(|data| Self::parse(&data))
            .unwrap_or_default()
    }

    /// Tolerant parsing: a single malformed field must not discard every setting.
    pub fn parse(data: &[u8]) -> Option<Config> {
        let value: Value = serde_json::from_slice(data).ok()?;
        let Value::Object(mut map) = value else { return None };
        if let Ok(config) = serde_json::from_value::<Config>(Value::Object(map.clone())) {
            return Some(config);
        }
        let defaults = serde_json::to_value(Config::default()).ok()?;
        let defaults = defaults.as_object()?;
        map.retain(|key, value| match defaults.get(key) {
            Some(default) => std::mem::discriminant(default) == std::mem::discriminant(value)
                || (default.is_null() || value.is_null()) && key == "selection",
            None => true,
        });
        if map.get("selection").is_some_and(|s| serde_json::from_value::<Wallpaper>(s.clone()).is_err()) {
            map.insert("selection".into(), Value::Null);
        }
        serde_json::from_value(Value::Object(map)).ok()
    }

    pub fn save(&self) -> Result<()> {
        util::atomic_json(&util::config_file(), self)
    }

    /// Load, change and atomically store the configuration in one step.
    pub fn update(change: impl FnOnce(&mut Config)) -> Result<Config> {
        let mut config = Config::load();
        change(&mut config);
        config.save()?;
        Ok(config)
    }

    pub fn validate_playback(&self) -> Result<()> {
        if !FPS_CHOICES.contains(&self.fps) {
            bail!("FPS no válido.");
        }
        if !SCALING_CHOICES.contains(&self.scaling.as_str()) {
            bail!("Ajuste de imagen no válido.");
        }
        if self.backend != "native" && self.backend != "proton" {
            bail!("Motor no válido.");
        }
        Ok(())
    }

    /// Fields whose change requires restarting the renderer.
    pub fn playback_signature(&self) -> String {
        serde_json::json!({
            "selection": self.selection.as_ref().map(|s| &s.path),
            "output": self.output, "fps": self.fps, "muted": self.muted,
            "scaling": self.scaling, "generation": self.generation, "backend": self.backend,
            "official_exe": self.official_exe, "proton_path": self.proton_path,
            "steam_tracking": self.steam_tracking,
        })
        .to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_previous_python_configuration() {
        let data = br#"{"selection": {"path": "/w/1", "title": "T", "kind": "scene", "media": "",
            "preview": "/w/1/preview.jpg", "workshop_id": "1", "media_uri": ""}, "output": "eDP-1",
            "fps": 60, "muted": false, "custom": 5}"#;
        let config = Config::parse(data).unwrap();
        assert_eq!(config.fps, 60);
        assert_eq!(config.selection.unwrap().title, "T");
        assert_eq!(config.extra["custom"], 5);
        assert!(config.pause_fullscreen);
    }

    #[test]
    fn invalid_field_keeps_other_settings() {
        let config = Config::parse(br#"{"fps": "fast", "muted": false, "selection": 3}"#).unwrap();
        assert_eq!(config.fps, 30);
        assert!(!config.muted);
        assert!(config.selection.is_none());
    }

    #[test]
    fn rejects_invalid_playback_values() {
        let mut config = Config::default();
        config.fps = 31;
        assert!(config.validate_playback().is_err());
        config.fps = 24;
        config.scaling = "zoom".into();
        assert!(config.validate_playback().is_err());
    }
}
