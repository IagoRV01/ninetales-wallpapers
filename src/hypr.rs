//! Hyprland IPC over its UNIX sockets: no `hyprctl` process per query.

use crate::util;
use serde_json::Value;
use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::time::Duration;

pub fn request(command: &str) -> Option<String> {
    let dir = util::hyprland_socket_dir()?;
    let mut stream = UnixStream::connect(dir.join(".socket.sock")).ok()?;
    stream.set_read_timeout(Some(Duration::from_secs(2))).ok()?;
    stream.set_write_timeout(Some(Duration::from_secs(2))).ok()?;
    stream.write_all(command.as_bytes()).ok()?;
    let mut reply = String::new();
    stream.read_to_string(&mut reply).ok()?;
    Some(reply)
}

pub fn json(command: &str) -> Option<Value> {
    serde_json::from_str(&request(&format!("j/{command}"))?).ok()
}

#[derive(Clone, Debug, PartialEq)]
pub struct Monitor {
    pub id: i64,
    pub name: String,
    pub width: u32,
    pub height: u32,
    pub scale: f64,
    pub dpms: bool,
    pub workspace: i64,
    /// Special workspace shown on top of this monitor (0 when none).
    pub special: i64,
    /// Logical position in the layout.
    pub x: f64,
    pub y: f64,
    pub transform: i64,
    /// Space reserved by bars: left, top, right, bottom.
    pub reserved: [f64; 4],
}

impl Monitor {
    /// Logical area left for windows: the output minus bars and panels.
    pub fn usable_area(&self) -> (f64, f64, f64, f64) {
        let scale = if self.scale > 0.0 { self.scale } else { 1.0 };
        let (mut w, mut h) = (self.width as f64 / scale, self.height as f64 / scale);
        if self.transform % 2 == 1 {
            std::mem::swap(&mut w, &mut h);
        }
        let [left, top, right, bottom] = self.reserved;
        (self.x + left, self.y + top, self.x + w - right, self.y + h - bottom)
    }
}

pub fn monitors() -> Vec<Monitor> {
    parse_monitors(&json("monitors").unwrap_or(Value::Null))
}

pub fn parse_monitors(value: &Value) -> Vec<Monitor> {
    value
        .as_array()
        .map(|list| {
            list.iter()
                .filter_map(|m| {
                    Some(Monitor {
                        id: m.get("id")?.as_i64()?,
                        name: m.get("name")?.as_str()?.to_string(),
                        width: m.get("width").and_then(Value::as_u64).unwrap_or(0) as u32,
                        height: m.get("height").and_then(Value::as_u64).unwrap_or(0) as u32,
                        scale: m.get("scale").and_then(Value::as_f64).unwrap_or(1.0),
                        dpms: m.get("dpmsStatus").and_then(Value::as_bool).unwrap_or(true),
                        workspace: m.pointer("/activeWorkspace/id").and_then(Value::as_i64).unwrap_or(-1),
                        special: m.pointer("/specialWorkspace/id").and_then(Value::as_i64).unwrap_or(0),
                        x: m.get("x").and_then(Value::as_f64).unwrap_or(0.0),
                        y: m.get("y").and_then(Value::as_f64).unwrap_or(0.0),
                        transform: m.get("transform").and_then(Value::as_i64).unwrap_or(0),
                        reserved: {
                            let mut r = [0.0; 4];
                            for (slot, value) in r.iter_mut().zip(m.get("reserved").and_then(Value::as_array).into_iter().flatten()) {
                                *slot = value.as_f64().unwrap_or(0.0);
                            }
                            r
                        },
                    })
                })
                .collect()
        })
        .unwrap_or_default()
}

/// Outputs whose layer list contains a mapped surface owned by `pids`.
pub fn layer_outputs(layers: &Value, pids: &[i32]) -> Vec<String> {
    fn contains(value: &Value, pids: &[i32]) -> bool {
        match value {
            Value::Object(map) => {
                let owned = map.get("pid").and_then(Value::as_i64).is_some_and(|p| pids.contains(&(p as i32)));
                (owned && map.get("mapped").and_then(Value::as_bool).unwrap_or(true))
                    || map.values().any(|v| contains(v, pids))
            }
            Value::Array(list) => list.iter().any(|v| contains(v, pids)),
            _ => false,
        }
    }
    layers
        .as_object()
        .map(|outputs| outputs.iter().filter(|(_, data)| contains(data, pids)).map(|(name, _)| name.clone()).collect())
        .unwrap_or_default()
}

/// Fraction (0–1) of a monitor's usable area hidden by windows of its visible
/// workspaces. Works the same for floating and tiled layouts; a fullscreen
/// window counts as covering everything.
pub fn coverage(monitor: &Monitor, clients: &Value) -> f64 {
    let (left, top, right, bottom) = monitor.usable_area();
    if right <= left || bottom <= top {
        return 0.0;
    }
    let mut rects = Vec::new();
    for client in clients.as_array().into_iter().flatten() {
        let flag = |key: &str, default: bool| client.get(key).and_then(Value::as_bool).unwrap_or(default);
        if !flag("mapped", true) || flag("hidden", false) || !flag("visible", true) {
            continue;
        }
        let workspace = client.pointer("/workspace/id").and_then(Value::as_i64).unwrap_or(i64::MIN);
        let on_monitor = client.get("monitor").and_then(Value::as_i64) == Some(monitor.id);
        let shown = workspace == monitor.workspace
            || (monitor.special != 0 && workspace == monitor.special)
            || (flag("pinned", false) && on_monitor);
        if !shown {
            continue;
        }
        if client.get("fullscreen").and_then(Value::as_i64).unwrap_or(0) > 0 {
            return 1.0;
        }
        let pair = |key: &str| {
            let list = client.get(key)?.as_array()?;
            Some((list.first()?.as_f64()?, list.get(1)?.as_f64()?))
        };
        let (Some((x, y)), Some((w, h))) = (pair("at"), pair("size")) else { continue };
        let rect = (x.max(left), y.max(top), (x + w).min(right), (y + h).min(bottom));
        if rect.2 > rect.0 && rect.3 > rect.1 {
            rects.push(rect);
        }
    }
    union_area(&rects) / ((right - left) * (bottom - top))
}

/// Area of a union of rectangles (left, top, right, bottom) by coordinate compression.
fn union_area(rects: &[(f64, f64, f64, f64)]) -> f64 {
    let mut xs: Vec<f64> = rects.iter().flat_map(|r| [r.0, r.2]).collect();
    let mut ys: Vec<f64> = rects.iter().flat_map(|r| [r.1, r.3]).collect();
    xs.sort_by(f64::total_cmp);
    xs.dedup();
    ys.sort_by(f64::total_cmp);
    ys.dedup();
    let mut area = 0.0;
    for x in xs.windows(2) {
        for y in ys.windows(2) {
            let (cx, cy) = ((x[0] + x[1]) / 2.0, (y[0] + y[1]) / 2.0);
            if rects.iter().any(|r| r.0 <= cx && cx < r.2 && r.1 <= cy && cy < r.3) {
                area += (x[1] - x[0]) * (y[1] - y[0]);
            }
        }
    }
    area
}

/// Open the event socket (`.socket2.sock`).
pub fn events() -> Option<UnixStream> {
    UnixStream::connect(util::hyprland_socket_dir()?.join(".socket2.sock")).ok()
}

/// Events after which pause conditions or outputs must be re-evaluated.
pub fn relevant_event(name: &str) -> bool {
    matches!(
        name,
        "activewindow" | "activewindowv2" | "fullscreen" | "workspace" | "workspacev2" | "focusedmon"
            | "focusedmonv2" | "openwindow" | "closewindow" | "movewindow" | "movewindowv2"
            | "changefloatingmode" | "monitoradded" | "monitoraddedv2" | "monitorremoved"
            | "monitorremovedv2" | "activespecial" | "activespecialv2" | "minimized" | "configreloaded"
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn finds_layer_outputs_by_pid() {
        let layers = json!({
            "eDP-1": {"levels": {"0": [{"pid": 7, "namespace": "a"}], "1": []}},
            "HDMI-A-1": {"levels": {"0": [{"pid": 8}]}},
            "DP-1": {"levels": {"0": [{"pid": 7, "mapped": false}]}}
        });
        assert_eq!(layer_outputs(&layers, &[7]), vec!["eDP-1".to_string()]);
    }

    fn laptop() -> Monitor {
        Monitor { id: 0, name: "eDP-1".into(), width: 1920, height: 1080, scale: 1.0, dpms: true, workspace: 1,
                  special: 0, x: 0.0, y: 0.0, transform: 0, reserved: [56.0, 0.0, 0.0, 0.0] }
    }

    #[test]
    fn measures_floating_and_tiled_coverage() {
        let monitor = laptop();
        let usable = (1920.0 - 56.0) * 1080.0;
        let floating = json!([
            {"workspace": {"id": 1}, "floating": true, "at": [364, 162], "size": [1248, 756], "monitor": 0},
            {"workspace": {"id": 1}, "floating": true, "at": [500, 300], "size": [100, 100], "monitor": 0},
            {"workspace": {"id": 2}, "floating": true, "at": [0, 0], "size": [1920, 1080], "monitor": 0}
        ]);
        let expected = 1248.0 * 756.0 / usable;
        assert!((coverage(&monitor, &floating) - expected).abs() < 1e-9, "overlaps count once");
        let tiled = json!([{"workspace": {"id": 1}, "floating": false, "at": [66, 10], "size": [1844, 1060]}]);
        assert!(coverage(&monitor, &tiled) > 0.95);
        let fullscreen = json!([{"workspace": {"id": 1}, "fullscreen": 2, "at": [0, 0], "size": [10, 10]}]);
        assert_eq!(coverage(&monitor, &fullscreen), 1.0);
        let elsewhere = json!([{"workspace": {"id": 3}, "at": [0, 0], "size": [1920, 1080]},
                               {"workspace": {"id": 1}, "hidden": true, "at": [0, 0], "size": [1920, 1080]}]);
        assert_eq!(coverage(&monitor, &elsewhere), 0.0);
    }

    #[test]
    fn counts_special_and_pinned_windows() {
        let mut monitor = laptop();
        let clients = json!([
            {"workspace": {"id": -98}, "at": [56, 0], "size": [932, 1080], "monitor": 0},
            {"workspace": {"id": 5}, "pinned": true, "at": [988, 0], "size": [932, 1080], "monitor": 0}
        ]);
        assert!((coverage(&monitor, &clients) - 0.5).abs() < 1e-9, "pinned window only");
        monitor.special = -98;
        assert!((coverage(&monitor, &clients) - 1.0).abs() < 1e-9);
    }

    #[test]
    fn parses_monitors() {
        let value = json!([{"id": 0, "name": "eDP-1", "width": 1920, "height": 1080, "scale": 1.25,
            "dpmsStatus": false, "activeWorkspace": {"id": 4}}]);
        let monitors = parse_monitors(&value);
        assert_eq!(monitors[0].workspace, 4);
        assert!(!monitors[0].dpms);
    }
}
