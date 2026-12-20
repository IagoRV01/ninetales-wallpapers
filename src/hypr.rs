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

/// Workspaces with at least one tiled (non-floating) or fullscreen window.
pub fn covered_workspaces(clients: &Value) -> Vec<i64> {
    let mut result = Vec::new();
    for client in clients.as_array().into_iter().flatten() {
        let mapped = client.get("mapped").and_then(Value::as_bool).unwrap_or(true);
        let hidden = client.get("hidden").and_then(Value::as_bool).unwrap_or(false);
        let floating = client.get("floating").and_then(Value::as_bool).unwrap_or(false);
        let fullscreen = client.get("fullscreen").and_then(Value::as_i64).unwrap_or(0) > 0;
        if mapped && !hidden && (!floating || fullscreen) {
            if let Some(id) = client.pointer("/workspace/id").and_then(Value::as_i64) {
                result.push(id);
            }
        }
    }
    result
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

    #[test]
    fn floating_windows_do_not_cover_wallpaper() {
        let clients = json!([
            {"workspace": {"id": 1}, "floating": true, "fullscreen": 0},
            {"workspace": {"id": 2}, "floating": false},
            {"workspace": {"id": 3}, "floating": true, "fullscreen": 2},
            {"workspace": {"id": 4}, "floating": false, "hidden": true}
        ]);
        assert_eq!(covered_workspaces(&clients), vec![2, 3]);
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
