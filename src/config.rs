//! User configuration from `$XDG_CONFIG_HOME/welp/config.yaml`
//! (`$WELP_CONFIG` overrides the path; `~/.config/welp/config.yaml` is the
//! fallback when `XDG_CONFIG_HOME` is unset). A missing or invalid file
//! falls back to defaults with a warning — a typo in the config must never
//! stop the wallpaper daemon from starting.
//!
//! Two independent frame-rate caps, each global and per-monitor:
//!
//! ```yaml
//! # Animated wallpaper (GIF/MP4/.wvid) presentation rate…
//! fps: 30
//! # …and how often transitions repaint while masking.
//! transition_fps: 60
//! # Per-monitor overrides (names as reported by `welp status`).
//! outputs:
//!   DP-1:
//!     fps: 30
//!     transition_fps: 120
//!   HDMI-A-1:
//!     fps: 10
//! ```
//!
//! Resolution order for either cap: per-output value → global value →
//! the monitor's refresh rate (from `wl_output.mode`, 60 when unknown).
//! Lowering the animation cap below the source rate drops frames (the
//! decoder thread backpressures); lowering the transition cap makes
//! masks step at that rate instead of every vsync. The daemon reloads
//! this file on every `set`/`status`, so edits apply without a restart.

use std::collections::HashMap;
use std::path::PathBuf;

use serde::Deserialize;

#[derive(Clone, Debug, Default, Deserialize)]
pub struct Config {
    /// Global animation (GIF/MP4/.wvid) fps cap, when set.
    pub fps: Option<f64>,
    /// Global transition repaint fps cap, when set.
    pub transition_fps: Option<f64>,
    /// Per-output overrides, keyed by output name (e.g. `DP-1`).
    #[serde(default)]
    pub outputs: HashMap<String, OutputConfig>,
}

#[derive(Clone, Debug, Default, Deserialize)]
pub struct OutputConfig {
    pub fps: Option<f64>,
    pub transition_fps: Option<f64>,
}

impl Config {
    /// The config file path: `$WELP_CONFIG`, else
    /// `$XDG_CONFIG_HOME/welp/config.yaml`, else `~/.config/welp/config.yaml`.
    pub fn path() -> Option<PathBuf> {
        if let Some(p) = std::env::var_os("WELP_CONFIG") {
            return Some(PathBuf::from(p));
        }
        if let Some(x) = std::env::var_os("XDG_CONFIG_HOME") {
            return Some(PathBuf::from(x).join("welp").join("config.yaml"));
        }
        std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config/welp/config.yaml"))
    }

    /// Load and validate the config file. Missing file → defaults;
    /// unreadable/invalid file → warning + defaults.
    pub fn load() -> Config {
        let Some(path) = Self::path() else { return Config::default() };
        match std::fs::read_to_string(&path) {
            Ok(text) => match Self::parse(&text) {
                Ok(c) => c,
                Err(e) => {
                    eprintln!("welp: ignoring invalid {}: {e}", path.display());
                    Config::default()
                }
            },
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Config::default(),
            Err(e) => {
                eprintln!("welp: cannot read {}: {e}", path.display());
                Config::default()
            }
        }
    }

    pub fn parse(text: &str) -> Result<Config, String> {
        if text.trim().is_empty() {
            return Ok(Config::default());
        }
        let mut c: Config = serde_yaml::from_str(text).map_err(|e| e.to_string())?;
        c.sanitize();
        Ok(c)
    }

    /// Drop invalid fps values (non-finite, <= 0, or > 1000) with a warning
    /// each, so the fallback chain decides instead of the daemon pacing
    /// itself into a spin or a standstill.
    fn sanitize(&mut self) {
        fn clean(what: &str, v: &mut Option<f64>) {
            if let Some(f) = *v {
                if !(f.is_finite() && f > 0.0 && f <= 1000.0) {
                    eprintln!("welp: ignoring invalid fps {f} for {what} in config");
                    *v = None;
                }
            }
        }
        clean("fps", &mut self.fps);
        clean("transition_fps", &mut self.transition_fps);
        for (name, oc) in &mut self.outputs {
            clean(&format!("outputs.{name}.fps"), &mut oc.fps);
            clean(&format!("outputs.{name}.transition_fps"), &mut oc.transition_fps);
        }
    }

    /// Effective animation fps for one output: per-output `fps`, else the
    /// global `fps`, else the monitor refresh rate, else 60.
    pub fn effective_fps(&self, output: &str, refresh_hz: u32) -> f64 {
        resolve(
            self.outputs.get(output).and_then(|o| o.fps),
            self.fps,
            refresh_hz,
        )
    }

    /// Effective transition fps for one output: per-output
    /// `transition_fps`, else the global `transition_fps`, else the
    /// monitor refresh rate, else 60.
    pub fn effective_transition_fps(&self, output: &str, refresh_hz: u32) -> f64 {
        resolve(
            self.outputs.get(output).and_then(|o| o.transition_fps),
            self.transition_fps,
            refresh_hz,
        )
    }
}

fn resolve(per_output: Option<f64>, global: Option<f64>, refresh_hz: u32) -> f64 {
    if let Some(f) = per_output {
        return f;
    }
    if let Some(f) = global {
        return f;
    }
    if refresh_hz > 0 {
        return refresh_hz as f64;
    }
    60.0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_and_missing_are_defaults() {
        let c = Config::parse("").unwrap();
        assert_eq!(c.fps, None);
        assert_eq!(c.transition_fps, None);
        assert!(c.outputs.is_empty());
        assert_eq!(c.effective_fps("DP-1", 144), 144.0);
        assert_eq!(c.effective_transition_fps("DP-1", 144), 144.0);
        assert_eq!(c.effective_fps("DP-1", 0), 60.0);
    }

    #[test]
    fn global_values_parse_int_and_float() {
        let c = Config::parse("fps: 30\ntransition_fps: 29.97\n").unwrap();
        assert_eq!(c.fps, Some(30.0));
        assert_eq!(c.transition_fps, Some(29.97));
        assert_eq!(Config::parse("# comment only\nfps: 24 # trailing\n").unwrap().fps, Some(24.0));
    }

    #[test]
    fn per_output_overrides_global_and_refresh() {
        let c = Config::parse(
            "fps: 30\ntransition_fps: 60\noutputs:\n  DP-1:\n    fps: 120\n    transition_fps: 240\n  HDMI-A-1:\n    fps: 25\n",
        )
        .unwrap();
        assert_eq!(c.effective_fps("DP-1", 60), 120.0);
        assert_eq!(c.effective_transition_fps("DP-1", 60), 240.0);
        assert_eq!(c.effective_fps("HDMI-A-1", 60), 25.0);
        assert_eq!(c.effective_transition_fps("HDMI-A-1", 60), 60.0, "global transition beats refresh");
        assert_eq!(c.effective_fps("DP-2", 144), 30.0, "global beats refresh");
        let bare = Config::parse("outputs:\n  DP-1:\n    fps: 120\n").unwrap();
        assert_eq!(bare.effective_fps("DP-2", 165), 165.0, "refresh is the default");
        assert_eq!(bare.effective_transition_fps("DP-2", 0), 60.0, "unknown refresh falls back to 60");
    }

    #[test]
    fn the_two_caps_are_independent() {
        let c = Config::parse("fps: 10\ntransition_fps: 120\n").unwrap();
        assert_eq!(c.effective_fps("DP-1", 60), 10.0);
        assert_eq!(c.effective_transition_fps("DP-1", 60), 120.0);
        let c2 = Config::parse("transition_fps: 5\n").unwrap();
        assert_eq!(c2.effective_fps("DP-1", 60), 60.0, "anim falls back to refresh");
        assert_eq!(c2.effective_transition_fps("DP-1", 60), 5.0);
    }

    #[test]
    fn invalid_fps_values_are_dropped() {
        let c = Config::parse(
            "fps: -5\ntransition_fps: 0\noutputs:\n  DP-1:\n    fps: 0\n    transition_fps: 5000\n",
        )
        .unwrap();
        assert_eq!(c.fps, None);
        assert_eq!(c.transition_fps, None);
        assert_eq!(c.outputs["DP-1"].fps, None);
        assert_eq!(c.outputs["DP-1"].transition_fps, None);
        assert_eq!(c.effective_fps("DP-1", 75), 75.0);
        assert_eq!(c.effective_transition_fps("DP-1", 75), 75.0);
    }

    #[test]
    fn malformed_yaml_is_an_error() {
        assert!(Config::parse("fps: [unclosed").is_err());
        assert!(Config::parse("outputs: 42").is_err());
    }

    #[test]
    fn quoted_output_names_parse() {
        let c = Config::parse("outputs:\n  \"DP-1\":\n    fps: 90\n    transition_fps: 45\n").unwrap();
        assert_eq!(c.effective_fps("DP-1", 60), 90.0);
        assert_eq!(c.effective_transition_fps("DP-1", 60), 45.0);
    }
}
