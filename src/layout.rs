//! Where the monitors physically are.
//!
//! Desktop-space shaders (a wipe that sweeps the whole setup) need each output's
//! position, not just its size. Neither `wl_output.geometry` (often 0,0) nor
//! `zwlr_output_manager_v1` (missing on Hyprland) can be relied on, so welp detects the
//! compositor from the session environment and asks it directly:
//!
//! | compositor | command |
//! |---|---|
//! | Hyprland | `hyprctl -j monitors` |
//! | sway | `swaymsg -t get_outputs -r` |
//! | niri | `niri msg -j outputs` |
//!
//! This is only consulted when the protocol-level sources do not agree on a layout, and
//! only at startup and on output changes, so the daemon still sleeps when idle.

use std::collections::HashMap;
use std::ffi::OsString;
use std::process::{Command, Output, Stdio};
use std::sync::mpsc;
use std::time::Duration;

use serde_json::Value;

/// How long a compositor query may run before it is killed. These commands
/// answer in milliseconds; anything slower is hung, and a hung compositor CLI
/// must not wedge the daemon's event loop.
pub const QUERY_TIMEOUT: Duration = Duration::from_secs(2);

/// Run `program args…`, capturing output, and kill it after `timeout`.
///
/// `wait_with_output` runs on a helper thread so the deadline can be enforced
/// with `recv_timeout`; on expiry the child is SIGKILLed by pid. The helper
/// thread then finishes promptly (its pipes close with the child) and its
/// result is simply dropped.
fn run_capture_with(
    program: &str,
    args: &[&str],
    timeout: Duration,
) -> Result<Output, String> {
    let child = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("cannot run {program}: {e}"))?;
    let pid = child.id();
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(child.wait_with_output());
    });
    match rx.recv_timeout(timeout) {
        Ok(Ok(output)) => Ok(output),
        Ok(Err(e)) => Err(format!("cannot run {program}: {e}")),
        Err(_) => {
            // SAFETY: `pid` is our just-spawned child; SIGKILL to a pid we own.
            // A raced exit only makes the kill a no-op (ESRCH ignored).
            unsafe { libc::kill(pid as libc::pid_t, libc::SIGKILL) };
            Err(format!(
                "{program} timed out after {}ms",
                timeout.as_millis()
            ))
        }
    }
}

fn run_capture(program: &str, args: &[&str]) -> Result<Output, String> {
    run_capture_with(program, args, QUERY_TIMEOUT)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Compositor {
    Hyprland,
    Sway,
    Niri,
    Unknown,
}

impl Compositor {
    pub fn name(self) -> &'static str {
        match self {
            Compositor::Hyprland => "hyprland",
            Compositor::Sway => "sway",
            Compositor::Niri => "niri",
            Compositor::Unknown => "unknown",
        }
    }

    pub fn detect() -> Compositor {
        detect_with(|key| std::env::var_os(key))
    }

    /// Ask the compositor for its current head positions.
    pub fn query(self) -> Result<Vec<HeadPos>, String> {
        // The command to run, its arguments, and the parser for its output.
        type Query = (
            &'static str,
            &'static [&'static str],
            fn(&str) -> Result<Vec<HeadPos>, String>,
        );
        let (program, args, parser): Query = match self {
            Compositor::Hyprland => ("hyprctl", &["-j", "monitors"], parse_hyprland),
            Compositor::Sway => ("swaymsg", &["-t", "get_outputs", "-r"], parse_sway),
            Compositor::Niri => ("niri", &["msg", "-j", "outputs"], parse_niri),
            Compositor::Unknown => return Err("compositor not recognised".into()),
        };

        let output = run_capture(program, args)?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(format!(
                "{program} failed ({}): {}",
                output.status,
                stderr.trim()
            ));
        }
        let text = String::from_utf8(output.stdout)
            .map_err(|e| format!("{program} produced invalid UTF-8: {e}"))?;
        let heads = parser(&text)?;
        if heads.is_empty() {
            return Err(format!("{program} reported no active outputs"));
        }
        Ok(heads)
    }

    /// Pointer position in desktop pixels, where the compositor can report it.
    ///
    /// A background layer surface never receives pointer motion (windows are on top
    /// of it), so this asks the compositor instead. Compositors without such a query
    /// return `None` and callers fall back to the desktop centre.
    pub fn cursor_position(self) -> Option<(f32, f32)> {
        let (program, args): (&str, &[&str]) = match self {
            Compositor::Hyprland => ("hyprctl", &["cursorpos"]),
            _ => return None,
        };
        let output = run_capture(program, args).ok()?;
        if !output.status.success() {
            return None;
        }
        parse_point(&String::from_utf8(output.stdout).ok()?)
    }
}

/// Parse `x,y` (also `x, y`), the shape `hyprctl cursorpos` prints.
fn parse_point(text: &str) -> Option<(f32, f32)> {
    let (x, y) = text.trim().split_once(',')?;
    Some((x.trim().parse().ok()?, y.trim().parse().ok()?))
}

/// Detection order matters: session-specific sockets are more reliable than the
/// desktop name, which can be a generic string like `Hyprland` or `wlroots`.
fn detect_with<F>(get: F) -> Compositor
where
    F: Fn(&str) -> Option<OsString>,
{
    if get("HYPRLAND_INSTANCE_SIGNATURE").is_some() {
        return Compositor::Hyprland;
    }
    if get("SWAYSOCK").is_some() {
        return Compositor::Sway;
    }
    if get("NIRI_SOCKET").is_some() {
        return Compositor::Niri;
    }
    let desktop = get("XDG_CURRENT_DESKTOP")
        .and_then(|value| value.into_string().ok())
        .unwrap_or_default()
        .to_ascii_lowercase();
    if desktop.contains("hyprland") {
        Compositor::Hyprland
    } else if desktop.contains("sway") {
        Compositor::Sway
    } else if desktop.contains("niri") {
        Compositor::Niri
    } else {
        Compositor::Unknown
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HeadPos {
    pub name: String,
    pub x: i32,
    pub y: i32,
}

impl HeadPos {
    pub fn map(heads: &[HeadPos]) -> HashMap<String, (i32, i32)> {
        heads
            .iter()
            .map(|head| (head.name.clone(), (head.x, head.y)))
            .collect()
    }
}

#[inline]
fn number(value: &Value) -> Option<i64> {
    value
        .as_i64()
        .or_else(|| value.as_f64().map(|f| f.round() as i64))
}

fn invalid_json(err: serde_json::Error) -> String {
    format!("invalid layout JSON: {err}")
}

/// Hyprland: `[{ "name": "DP-1", "x": 0, "y": 1080, ... }]`
pub fn parse_hyprland(json: &str) -> Result<Vec<HeadPos>, String> {
    let root: Value = serde_json::from_str(json).map_err(invalid_json)?;
    let monitors = root
        .as_array()
        .ok_or_else(|| "expected a JSON array of monitors".to_string())?;
    let mut heads = Vec::new();
    for monitor in monitors {
        let Some(name) = monitor.get("name").and_then(Value::as_str) else { continue };
        if monitor.get("disabled").and_then(Value::as_bool).unwrap_or(false) {
            continue;
        }
        // Mirrored monitors report the source's coordinates; skip them. Hyprland
        // spells "not mirrored" as the literal string "none".
        let mirror = monitor.get("mirrorOf").and_then(Value::as_str).unwrap_or("");
        let mirrored = !mirror.is_empty() && !mirror.eq_ignore_ascii_case("none");
        if mirrored {
            continue;
        }
        let (Some(x), Some(y)) = (
            monitor.get("x").and_then(number),
            monitor.get("y").and_then(number),
        ) else {
            continue;
        };
        heads.push(HeadPos { name: name.to_string(), x: x as i32, y: y as i32 });
    }
    Ok(heads)
}

/// sway: `[{ "name": "DP-1", "active": true, "rect": { "x": 0, "y": 0, ... } }]`
pub fn parse_sway(json: &str) -> Result<Vec<HeadPos>, String> {
    let root: Value = serde_json::from_str(json).map_err(invalid_json)?;
    let outputs = root
        .as_array()
        .ok_or_else(|| "expected a JSON array of outputs".to_string())?;
    let mut heads = Vec::new();
    for output in outputs {
        let Some(name) = output.get("name").and_then(Value::as_str) else { continue };
        if !output.get("active").and_then(Value::as_bool).unwrap_or(true) {
            continue;
        }
        let Some(rect) = output.get("rect") else { continue };
        let (Some(x), Some(y)) = (rect.get("x").and_then(number), rect.get("y").and_then(number))
        else {
            continue;
        };
        heads.push(HeadPos { name: name.to_string(), x: x as i32, y: y as i32 });
    }
    Ok(heads)
}

/// niri: `{ "DP-1": { "name": "DP-1", "logical": { "x": 0, "y": 0, ... } } }`
pub fn parse_niri(json: &str) -> Result<Vec<HeadPos>, String> {
    let root: Value = serde_json::from_str(json).map_err(invalid_json)?;
    let outputs = root
        .as_object()
        .ok_or_else(|| "expected a JSON object of outputs".to_string())?;
    let mut heads = Vec::new();
    for (key, output) in outputs {
        let name = output
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or(key.as_str());
        // Positions live in "logical"; fall back to the object itself for older niri.
        let rect = output.get("logical").unwrap_or(output);
        let (Some(x), Some(y)) = (rect.get("x").and_then(number), rect.get("y").and_then(number))
        else {
            continue;
        };
        heads.push(HeadPos { name: name.to_string(), x: x as i32, y: y as i32 });
    }
    Ok(heads)
}

#[cfg(test)]
mod tests {
    use super::*;

    const HYPRLAND: &str = include_str!("../tests/fixtures/hyprland-monitors.json");
    const SWAY: &str = include_str!("../tests/fixtures/sway-outputs.json");

    #[test]
    fn hyprland_fixture_reports_real_positions() {
        let heads = parse_hyprland(HYPRLAND).unwrap();
        let map = HeadPos::map(&heads);
        // Captured from a real two-monitor Hyprland session, stacked off-origin.
        assert_eq!(map.get("DP-1"), Some(&(0, 1080)));
        assert_eq!(map.get("HDMI-A-1"), Some(&(305, 0)));
        let width = heads.iter().map(|h| h.x).max().unwrap() - heads.iter().map(|h| h.x).min().unwrap();
        assert!(width < 2560, "fixture should not be a simple left-to-right row");
    }

    #[test]
    fn sway_fixture_reports_side_by_side_layout() {
        let heads = parse_sway(SWAY).unwrap();
        let map = HeadPos::map(&heads);
        assert_eq!(map.get("HEADLESS-1"), Some(&(0, 0)));
        assert_eq!(map.get("HEADLESS-2"), Some(&(1280, 0)));
    }

    #[test]
    fn niri_shape_is_supported() {
        let json = r#"{
            "eDP-1": {
                "name": "eDP-1",
                "logical": { "x": -1920, "y": 200, "width": 1920, "height": 1080, "scale": 1.0 }
            },
            "DP-2": { "logical": { "x": 0, "y": 0 } }
        }"#;
        let map = HeadPos::map(&parse_niri(json).unwrap());
        assert_eq!(map.get("eDP-1"), Some(&(-1920, 200)));
        assert_eq!(map.get("DP-2"), Some(&(0, 0)));
    }

    #[test]
    fn disabled_and_mirrored_heads_are_skipped() {
        let json = r#"[
            { "name": "A", "x": 0, "y": 0, "mirrorOf": "none" },
            { "name": "B", "x": 0, "y": 0, "disabled": true },
            { "name": "C", "x": 100, "y": 0, "mirrorOf": "A" },
            { "name": "D", "x": 200, "y": 0, "mirrorOf": "" }
        ]"#;
        let heads = parse_hyprland(json).unwrap();
        assert_eq!(
            heads,
            vec![
                HeadPos { name: "A".into(), x: 0, y: 0 },
                HeadPos { name: "D".into(), x: 200, y: 0 },
            ]
        );
    }

    #[test]
    fn sway_inactive_outputs_are_skipped() {
        let json = r#"[
            { "name": "A", "active": true, "rect": { "x": 0, "y": 0 } },
            { "name": "B", "active": false, "rect": { "x": 1920, "y": 0 } }
        ]"#;
        let map = HeadPos::map(&parse_sway(json).unwrap());
        assert_eq!(map.len(), 1);
        assert!(map.contains_key("A"));
    }

    #[test]
    fn malformed_json_is_an_error_not_a_panic() {
        assert!(parse_hyprland("not json").is_err());
        assert!(parse_sway("{}").is_err());
        assert!(parse_niri("[]").is_err());
        assert!(parse_hyprland("").is_err());
        assert!(parse_hyprland("[]").unwrap().is_empty());
    }

    #[test]
    fn float_coordinates_are_accepted() {
        let json = r#"[{ "name": "A", "x": 1280.0, "y": -20.4 }]"#;
        let heads = parse_hyprland(json).unwrap();
        assert_eq!((heads[0].x, heads[0].y), (1280, -20));
    }

    #[test]
    fn detection_prefers_session_sockets_over_desktop_name() {
        let env = |pairs: &'static [(&'static str, &'static str)]| {
            move |key: &str| {
                pairs
                    .iter()
                    .find(|(k, _)| *k == key)
                    .map(|(_, v)| OsString::from(*v))
            }
        };
        assert_eq!(
            detect_with(env(&[("HYPRLAND_INSTANCE_SIGNATURE", "abc")])),
            Compositor::Hyprland
        );
        assert_eq!(detect_with(env(&[("SWAYSOCK", "/run/sway.sock")])), Compositor::Sway);
        assert_eq!(detect_with(env(&[("NIRI_SOCKET", "/run/niri.sock")])), Compositor::Niri);
        assert_eq!(
            detect_with(env(&[("XDG_CURRENT_DESKTOP", "Hyprland")])),
            Compositor::Hyprland
        );
        assert_eq!(
            detect_with(env(&[("XDG_CURRENT_DESKTOP", "sway;wlroots")])),
            Compositor::Sway
        );
        assert_eq!(detect_with(env(&[])), Compositor::Unknown);
        // A socket wins even when the desktop name says something else.
        assert_eq!(
            detect_with(env(&[
                ("SWAYSOCK", "/run/sway.sock"),
                ("XDG_CURRENT_DESKTOP", "Hyprland"),
            ])),
            Compositor::Sway
        );
    }

    #[test]
    fn unknown_compositor_never_spawns_anything() {
        assert!(Compositor::Unknown.query().is_err());
    }

    #[test]
    fn capture_returns_fast_output() {
        let out = run_capture_with("/bin/true", &[], Duration::from_secs(2)).unwrap();
        assert!(out.status.success());
    }

    #[test]
    fn capture_kills_a_hung_child_at_the_deadline() {
        let started = std::time::Instant::now();
        let err = run_capture_with("sleep", &["30"], Duration::from_millis(150)).unwrap_err();
        assert!(err.contains("timed out"), "unexpected error: {err}");
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "hung child was not killed promptly"
        );
    }

    #[test]
    fn capture_reports_missing_program() {
        let err = run_capture_with("welp-no-such-program-xyz", &[], Duration::from_secs(2))
            .unwrap_err();
        assert!(err.contains("cannot run"), "unexpected error: {err}");
    }
}
