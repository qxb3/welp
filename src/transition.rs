//! Transition presets: once as GLSL, once as scalar CPU code.
//!
//! Every preset is available on both backends, so switching to the CPU renderer never
//! costs you a transition. User `.frag` shaders are GPU-only (they are arbitrary GLSL);
//! the CPU backend rejects them with a clear message instead of silently falling back.
//!
//! ## One desktop, not N screens
//!
//! Transitions are authored in **desktop space**: `v_uv` is 0..1 across the whole
//! desktop bounding box, not across one output. A circle is one circle centred on the
//! desktop, a wipe is one edge, and both continue across monitor borders instead of
//! restarting per screen. That holds for custom shaders too — they get the same
//! contract for free.
//!
//! ## Shader contract
//!
//! A shader body is concatenated after [`SHADER_PREAMBLE`], so it is plain GLSL ES 1.00
//! and may use:
//!
//! ```glsl
//! varying vec2 v_uv;        // 0..1 across the whole desktop
//! uniform float u_progress; // eased 0..1
//! uniform vec2 u_resolution;      // this output in device pixels
//! uniform vec2 u_output_origin;   // this output's top-left in desktop pixels
//! uniform vec2 u_output_size;     // this output's size in desktop pixels
//! uniform vec2 u_desktop_size;    // bounding box of all outputs, desktop pixels
//! uniform vec2 u_origin;          // effect origin in desktop pixels
//! uniform float u_radius;         // distance from u_origin to the farthest desktop corner
//! uniform float u_plane;          // 0 = per-output cover, 1 = one desktop-wide image
//! uniform float u_time;           // seconds since the transition started
//! vec2 ww_px(vec2 duv);           // desktop uv -> desktop pixels
//! vec2 ww_local(vec2 duv);        // desktop uv -> this output's 0..1 uv
//! vec4 ww_from(vec2 duv);         // previous wallpaper, sampled through the image plane
//! vec4 ww_to(vec2 duv);           // next wallpaper
//! vec2 ww_picture(vec2 duv);      // desktop uv -> picture uv (below)
//! vec4 ww_from_p(vec2 puv);       // previous wallpaper at a picture uv
//! vec4 ww_to_p(vec2 puv);         // next wallpaper at a picture uv
//! float ww_sweep(float p);        // desktop-wide progress seen from this output
//! float ww_dist(vec2 duv);        // 0 at u_origin, 1 at the farthest desktop corner
//! float ww_hash(vec2 p);          // stable 0..1 noise
//! ```
//!
//! Work in `ww_px()` when a shape must stay round or keep a constant thickness on a
//! non-square (or multi-monitor) desktop; `v_uv` alone is anisotropically scaled.
//!
//! The image plane decides what `ww_from`/`ww_to` sample:
//!
//! * [`Plane::PerOutput`] — each monitor covers the wallpaper to itself; sampling is
//!   mapped through this output's crop.
//! * [`Plane::Desktop`] — the wallpaper is one picture over the whole desktop; every
//!   output samples the same rect, so content moves across the bezel seamlessly.
//!
//! A preset that moves the picture (slide) works in **picture space** — `ww_picture`
//! maps a desktop uv to 0..1 over the picture the plane chose — and drives that move
//! with `ww_sweep(u_progress)`, so the edge sweeping across the desktop is in the same
//! place on screen in both planes and a monitor takes its turn only when the sweep
//! reaches it. `ww_sweep` is exactly `u_progress` on the desktop plane, `u_progress`
//! again for a single output, and a shifted window on each panel of a per-output
//! desktop; one picture width of picture space is then a panel width, so nothing runs
//! off the end of its own crop and gets clamped, and the pixels per second match the
//! desktop-wide sweep.

use std::path::{Path, PathBuf};

use crate::imageutil;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Builtin {
    Fade,
    Wipe,
    Slide,
    Circle,
    Dissolve,
    Ripple,
    Zoom,
    Blinds,
}

impl Builtin {
    pub const ALL: &'static [Builtin] = &[
        Builtin::Fade,
        Builtin::Wipe,
        Builtin::Slide,
        Builtin::Circle,
        Builtin::Dissolve,
        Builtin::Ripple,
        Builtin::Zoom,
        Builtin::Blinds,
    ];

    pub fn name(self) -> &'static str {
        match self {
            Builtin::Fade => "fade",
            Builtin::Wipe => "wipe",
            Builtin::Slide => "slide",
            Builtin::Circle => "circle",
            Builtin::Dissolve => "dissolve",
            Builtin::Ripple => "ripple",
            Builtin::Zoom => "zoom",
            Builtin::Blinds => "blinds",
        }
    }

    pub fn from_name(name: &str) -> Option<Builtin> {
        let needle = name.trim().to_ascii_lowercase().replace('_', "-");
        Builtin::ALL.iter().copied().find(|b| b.name() == needle)
    }

    /// Fragment shader body, without the preamble.
    pub fn glsl(self) -> &'static str {
        match self {
            Builtin::Fade => include_str!("../shaders/fade.frag"),
            Builtin::Wipe => include_str!("../shaders/wipe.frag"),
            Builtin::Slide => include_str!("../shaders/slide.frag"),
            Builtin::Circle => include_str!("../shaders/circle.frag"),
            Builtin::Dissolve => include_str!("../shaders/dissolve.frag"),
            Builtin::Ripple => include_str!("../shaders/ripple.frag"),
            Builtin::Zoom => include_str!("../shaders/zoom.frag"),
            Builtin::Blinds => include_str!("../shaders/blinds.frag"),
        }
    }
}

/// How the wallpaper is laid out across the monitors.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Plane {
    /// Each output cover-crops the wallpaper to itself (default).
    #[default]
    PerOutput,
    /// The wallpaper is one picture spanning the whole desktop bounding box.
    Desktop,
}

impl Plane {
    pub fn name(self) -> &'static str {
        match self {
            Plane::PerOutput => "per-output",
            Plane::Desktop => "desktop",
        }
    }

    pub fn parse(raw: &str) -> Option<Plane> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "per-output" | "per_output" | "peroutput" | "output" | "each" | "monitor" => {
                Some(Plane::PerOutput)
            }
            "desktop" | "single" | "one" | "span" | "unified" => Some(Plane::Desktop),
            _ => None,
        }
    }

    pub fn as_f32(self) -> f32 {
        match self {
            Plane::PerOutput => 0.0,
            Plane::Desktop => 1.0,
        }
    }
}

/// Where a pixel of one output sits on the desktop, plus what it draws from.
///
/// All sizes are desktop logical pixels; `scale` is the output's device pixel ratio.
#[derive(Clone, Copy, Debug)]
pub struct Canvas {
    /// This output's top-left corner in desktop pixels.
    pub origin: (f32, f32),
    /// This output's size in desktop pixels.
    pub size: (f32, f32),
    /// Bounding box of every output.
    pub desktop: (f32, f32),
    /// Device pixels per logical pixel for this output.
    pub scale: f32,
    /// How the wallpaper is laid out.
    pub plane: Plane,
    /// Effect origin (circle/ripple centre) in desktop pixels.
    pub origin_px: (f32, f32),
}

impl Canvas {
    /// A canvas for a single output that fills the whole desktop.
    pub fn single(w: usize, h: usize) -> Canvas {
        let size = (w.max(1) as f32, h.max(1) as f32);
        Canvas {
            origin: (0.0, 0.0),
            size,
            desktop: size,
            scale: 1.0,
            plane: Plane::PerOutput,
            origin_px: (size.0 * 0.5, size.1 * 0.5),
        }
    }

    /// Centre of the desktop, the default effect origin.
    pub fn desktop_centre(desktop: (f32, f32)) -> (f32, f32) {
        (desktop.0.max(1.0) * 0.5, desktop.1.max(1.0) * 0.5)
    }

    /// Distance from the effect origin to the farthest desktop corner: the radius at
    /// which a radial reveal has covered every output.
    pub fn max_radius(&self) -> f32 {
        let (w, h) = (self.desktop.0.max(1.0), self.desktop.1.max(1.0));
        let (ox, oy) = self.origin_px;
        let mut r: f32 = 1.0;
        for (cx, cy) in [(0.0, 0.0), (w, 0.0), (0.0, h), (w, h)] {
            let d = ((cx - ox).powi(2) + (cy - oy).powi(2)).sqrt();
            r = r.max(d);
        }
        r
    }

    /// Frame pixel centre -> desktop uv.
    pub fn desktop_uv(&self, x: f32, y: f32) -> (f32, f32) {
        let s = self.scale.max(1e-3);
        let dx = self.origin.0 + (x + 0.5) / s;
        let dy = self.origin.1 + (y + 0.5) / s;
        (
            dx / self.desktop.0.max(1.0),
            dy / self.desktop.1.max(1.0),
        )
    }

    /// Desktop uv -> desktop pixels.
    pub fn px(&self, duv: (f32, f32)) -> (f32, f32) {
        (duv.0 * self.desktop.0.max(1.0), duv.1 * self.desktop.1.max(1.0))
    }

    /// Desktop uv -> the uv to sample the source image with.
    ///
    /// Source textures are cover-cropped to the output (per-output plane) or to the
    /// desktop (desktop plane); this yields the right coordinates for both. Values
    /// outside 0..1 are clamped by the sampler, which is what makes an image edge
    /// hold still instead of wrapping.
    pub fn source_uv(&self, duv: (f32, f32)) -> (f32, f32) {
        match self.plane {
            Plane::Desktop => duv,
            Plane::PerOutput => {
                let (dx, dy) = self.px(duv);
                (
                    (dx - self.origin.0) / self.size.0.max(1.0),
                    (dy - self.origin.1) / self.size.1.max(1.0),
                )
            }
        }
    }

    /// A left-to-right sweep across the desktop, seen from this canvas: 0 until the
    /// edge reaches the output's right side, 1 once it has left its left side. The
    /// edge lands at the same screen position in both planes, so a panel takes its
    /// turn when the sweep arrives instead of running the whole transition itself.
    pub fn sweep(&self, p: f32) -> f32 {
        let (left, wide) = match self.plane {
            Plane::Desktop => (0.0, 1.0),
            Plane::PerOutput => (
                self.origin.0 / self.desktop.0.max(1.0),
                self.size.0 / self.desktop.0.max(1.0),
            ),
        };
        ((p - (1.0 - left - wide)) / wide.max(1e-4)).clamp(0.0, 1.0)
    }

    /// True when desktop uv lands exactly on source pixel centres, so presets that
    /// only mix pixels can index the image directly instead of sampling bilinearly.
    pub fn pixel_aligned(&self) -> bool {
        let s = self.scale.max(1e-3);
        let aligned = |v: f32| (v - v.round()).abs() < 1e-3;
        aligned(self.origin.0 * s)
            && aligned(self.origin.1 * s)
            && aligned(self.desktop.0 * s)
            && aligned(self.desktop.1 * s)
    }

    /// Device-pixel size of the source image this canvas samples.
    pub fn source_size(&self) -> (u32, u32) {
        let s = self.scale.max(1e-3);
        let (w, h) = match self.plane {
            Plane::Desktop => (self.desktop.0, self.desktop.1),
            Plane::PerOutput => (self.size.0, self.size.1),
        };
        (
            (w * s).round().max(1.0) as u32,
            (h * s).round().max(1.0) as u32,
        )
    }
}

/// Where a radial transition starts.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum OriginSpec {
    Center,
    TopLeft,
    TopRight,
    BottomLeft,
    BottomRight,
    /// A fresh random point on the desktop, picked each time a transition starts.
    Random,
    /// The pointer position when the transition starts (falls back to the centre when
    /// the compositor cannot report it).
    Cursor,
    /// An exact point in desktop pixels.
    Point(f32, f32),
}

impl Default for OriginSpec {
    fn default() -> Self {
        OriginSpec::Center
    }
}

impl OriginSpec {
    pub fn parse(raw: &str) -> Result<OriginSpec, String> {
        let text = raw.trim().to_ascii_lowercase().replace('_', "-");
        let spec = match text.as_str() {
            "" | "center" | "centre" | "middle" => OriginSpec::Center,
            "top-left" | "topleft" | "tl" => OriginSpec::TopLeft,
            "top-right" | "topright" | "tr" => OriginSpec::TopRight,
            "bottom-left" | "bottomleft" | "bl" => OriginSpec::BottomLeft,
            "bottom-right" | "bottomright" | "br" => OriginSpec::BottomRight,
            "random" | "rand" => OriginSpec::Random,
            "cursor" | "pointer" | "mouse" => OriginSpec::Cursor,
            other => {
                let (xs, ys) = other
                    .split_once(',')
                    .ok_or_else(|| {
                        format!(
                            "unknown origin '{raw}' (use center, top-left, top-right, \
                             bottom-left, bottom-right, random, cursor, or X,Y)"
                        )
                    })?;
                let x: f32 = xs
                    .trim()
                    .parse()
                    .map_err(|_| format!("origin '{raw}': '{xs}' is not a number"))?;
                let y: f32 = ys
                    .trim()
                    .parse()
                    .map_err(|_| format!("origin '{raw}': '{ys}' is not a number"))?;
                OriginSpec::Point(x, y)
            }
        };
        Ok(spec)
    }

    pub fn name(&self) -> String {
        match self {
            OriginSpec::Center => "center".into(),
            OriginSpec::TopLeft => "top-left".into(),
            OriginSpec::TopRight => "top-right".into(),
            OriginSpec::BottomLeft => "bottom-left".into(),
            OriginSpec::BottomRight => "bottom-right".into(),
            OriginSpec::Random => "random".into(),
            OriginSpec::Cursor => "cursor".into(),
            OriginSpec::Point(x, y) => format!("{x:.0},{y:.0}"),
        }
    }

    /// Resolve to desktop pixels. `cursor` is the pointer position if the compositor
    /// reported one; `seed` makes `Random` differ per transition.
    pub fn resolve(&self, desktop: (f32, f32), cursor: Option<(f32, f32)>, seed: u64) -> (f32, f32) {
        let (w, h) = (desktop.0.max(1.0), desktop.1.max(1.0));
        let inset = 0.5; // keep a corner origin strictly inside the desktop
        match *self {
            OriginSpec::Center => Canvas::desktop_centre(desktop),
            OriginSpec::TopLeft => (inset, inset),
            OriginSpec::TopRight => (w - inset, inset),
            OriginSpec::BottomLeft => (inset, h - inset),
            OriginSpec::BottomRight => (w - inset, h - inset),
            OriginSpec::Cursor => cursor.unwrap_or_else(|| Canvas::desktop_centre(desktop)),
            OriginSpec::Point(x, y) => (x.clamp(0.0, w), y.clamp(0.0, h)),
            OriginSpec::Random => {
                let mut s = seed | 1;
                let mut next = || {
                    s ^= s << 13;
                    s ^= s >> 7;
                    s ^= s << 17;
                    (s >> 11) as f32 / (1u64 << 53) as f32
                };
                let x = next() * w;
                let y = next() * h;
                (x.clamp(inset, w - inset), y.clamp(inset, h - inset))
            }
        }
    }
}

pub const VERTEX_SHADER: &str = r#"attribute vec2 a_pos;
uniform vec2 u_output_origin;
uniform vec2 u_output_size;
uniform vec2 u_desktop_size;
varying vec2 v_uv;
void main() {
    // v_uv is desktop space, y down (top-left of the desktop is 0,0): the quad spans
    // this output, but uv spans the desktop. a_pos.y runs bottom-up in clip space.
    vec2 p = vec2(a_pos.x, 1.0 - a_pos.y);
    v_uv = (u_output_origin + p * u_output_size) / max(u_desktop_size, vec2(1.0));
    gl_Position = vec4(a_pos * 2.0 - 1.0, 0.0, 1.0);
}
"#;

pub const SHADER_PREAMBLE: &str = r#"#version 100
#ifdef GL_FRAGMENT_PRECISION_HIGH
precision highp float;
#else
precision mediump float;
#endif

varying vec2 v_uv;

uniform sampler2D u_from;
uniform sampler2D u_to;
uniform float u_progress;
uniform float u_time;
uniform vec2 u_resolution;
uniform vec2 u_from_uv;
uniform vec2 u_from_size;
uniform vec2 u_to_uv;
uniform vec2 u_to_size;
uniform vec2 u_output_origin;
uniform vec2 u_output_size;
uniform vec2 u_desktop_size;
uniform vec2 u_origin;
uniform float u_radius;
uniform float u_plane;

vec2 ww_px(vec2 duv) {
    return duv * u_desktop_size;
}

// Desktop uv -> this output's own 0..1 uv.
vec2 ww_local(vec2 duv) {
    return (duv * u_desktop_size - u_output_origin) / max(u_output_size, vec2(1.0));
}

// Desktop uv -> picture-space uv: 0..1 over this output's image on the per-output
// plane, over the desktop picture on the desktop plane.
vec2 ww_picture(vec2 duv) {
    return mix(ww_local(duv), duv, u_plane);
}

// A left-to-right sweep that crosses the desktop once, seen from this output: 0 until
// the edge reaches its right side, 1 once the edge has left its left side. The edge
// lands at the same screen position in both planes, so a small monitor no longer
// finishes its share of the transition before the sweep gets there.
float ww_sweep(float p) {
    float left = mix(u_output_origin.x / max(u_desktop_size.x, 1.0), 0.0, u_plane);
    float wide = mix(u_output_size.x / max(u_desktop_size.x, 1.0), 1.0, u_plane);
    return clamp((p - (1.0 - left - wide)) / max(wide, 1e-4), 0.0, 1.0);
}

vec4 ww_pick(sampler2D tex, vec2 rect_uv, vec2 rect_size, vec2 duv) {
    vec2 uv = mix(ww_local(duv), duv, u_plane);
    vec2 c = clamp(uv, 0.0, 1.0);
    // Textures are uploaded bottom-up, so mirror v inside the crop rect.
    return texture2D(tex, rect_uv + vec2(c.x, 1.0 - c.y) * rect_size);
}

vec4 ww_from(vec2 duv) {
    return ww_pick(u_from, u_from_uv, u_from_size, duv);
}

vec4 ww_to(vec2 duv) {
    return ww_pick(u_to, u_to_uv, u_to_size, duv);
}

// Picture-space uv -> the desktop uv ww_from/ww_to expect.
vec2 ww_desktop_of(vec2 puv) {
    return mix(
        (u_output_origin + puv * u_output_size) / max(u_desktop_size, vec2(1.0)),
        puv,
        u_plane
    );
}

vec4 ww_from_p(vec2 puv) {
    return ww_from(ww_desktop_of(puv));
}

vec4 ww_to_p(vec2 puv) {
    return ww_to(ww_desktop_of(puv));
}

// 0 at the effect origin, 1 at the farthest desktop corner.
float ww_dist(vec2 duv) {
    return length(ww_px(duv) - u_origin) / max(u_radius, 1.0);
}

float ww_hash(vec2 p) {
    return fract(sin(dot(p, vec2(12.9898, 78.233))) * 43758.5453);
}
"#;

/// Vertex shader for the Vulkan backend: one fullscreen triangle, no vertex buffer,
/// and the same desktop-space `v_uv` as the GL path. Vulkan's clip space has y down,
/// which matches our uv, so nothing is flipped here.
pub const VERTEX_SHADER_VK: &str = r#"#version 310 es
precision highp float;

layout(set = 0, binding = 2) uniform Params {
    float u_progress;
    float u_time;
    vec2 u_resolution;
    vec2 u_from_uv;
    vec2 u_from_size;
    vec2 u_to_uv;
    vec2 u_to_size;
    vec2 u_output_origin;
    vec2 u_output_size;
    vec2 u_desktop_size;
    vec2 u_origin;
    float u_radius;
    float u_plane;
};

layout(location = 0) out vec2 v_uv;

void main() {
    // A single oversized triangle: uv is 0..1 across the visible screen and 0..2 at
    // the two off-screen vertices.
    vec2 uv = vec2(float((gl_VertexIndex << 1) & 2), float(gl_VertexIndex & 2));
    v_uv = (u_output_origin + uv * u_output_size) / max(u_desktop_size, vec2(1.0));
    gl_Position = vec4(uv * 2.0 - 1.0, 0.0, 1.0);
}
"#;

/// The same contract as [`SHADER_PREAMBLE`], in the dialect Vulkan needs: the uniform
/// values arrive as an anonymous push-constant block (so the names match), the
/// samplers carry explicit bindings, and the output is a declared `out` variable.
///
/// Preset bodies are written once and compiled against both preambles; the only
/// rewrite applied is `gl_FragColor` -> `ww_out` and `texture2D` -> `texture`.
pub const SHADER_PREAMBLE_VK: &str = r#"#version 310 es
precision highp float;

layout(location = 0) in vec2 v_uv;
layout(location = 0) out vec4 ww_out;

layout(set = 0, binding = 0) uniform sampler2D u_from;
layout(set = 0, binding = 1) uniform sampler2D u_to;

layout(set = 0, binding = 2) uniform Params {
    float u_progress;
    float u_time;
    vec2 u_resolution;
    vec2 u_from_uv;
    vec2 u_from_size;
    vec2 u_to_uv;
    vec2 u_to_size;
    vec2 u_output_origin;
    vec2 u_output_size;
    vec2 u_desktop_size;
    vec2 u_origin;
    float u_radius;
    float u_plane;
};

vec2 ww_px(vec2 duv) {
    return duv * u_desktop_size;
}

vec2 ww_local(vec2 duv) {
    return (duv * u_desktop_size - u_output_origin) / max(u_output_size, vec2(1.0));
}

vec2 ww_picture(vec2 duv) {
    return mix(ww_local(duv), duv, u_plane);
}

float ww_sweep(float p) {
    float left = mix(u_output_origin.x / max(u_desktop_size.x, 1.0), 0.0, u_plane);
    float wide = mix(u_output_size.x / max(u_desktop_size.x, 1.0), 1.0, u_plane);
    return clamp((p - (1.0 - left - wide)) / max(wide, 1e-4), 0.0, 1.0);
}

vec4 ww_pick(sampler2D tex, vec2 rect_uv, vec2 rect_size, vec2 duv) {
    vec2 uv = mix(ww_local(duv), duv, u_plane);
    vec2 c = clamp(uv, 0.0, 1.0);
    // Unlike GL, textures are uploaded top-down here, so v is not mirrored.
    return texture(tex, rect_uv + c * rect_size);
}

vec4 ww_from(vec2 duv) {
    return ww_pick(u_from, u_from_uv, u_from_size, duv);
}

vec4 ww_to(vec2 duv) {
    return ww_pick(u_to, u_to_uv, u_to_size, duv);
}

vec2 ww_desktop_of(vec2 puv) {
    return mix(
        (u_output_origin + puv * u_output_size) / max(u_desktop_size, vec2(1.0)),
        puv,
        u_plane
    );
}

vec4 ww_from_p(vec2 puv) {
    return ww_from(ww_desktop_of(puv));
}

vec4 ww_to_p(vec2 puv) {
    return ww_to(ww_desktop_of(puv));
}

float ww_dist(vec2 duv) {
    return length(ww_px(duv) - u_origin) / max(u_radius, 1.0);
}

float ww_hash(vec2 p) {
    return fract(sin(dot(p, vec2(12.9898, 78.233))) * 43758.5453);
}
"#;

/// Where user shaders live: `$WELP_SHADERS`, else `$XDG_CONFIG_HOME/welp/shaders`,
/// else `~/.config/welp/shaders`.
pub fn shader_dir() -> Option<PathBuf> {
    if let Some(dir) = std::env::var_os("WELP_SHADERS") {
        return Some(PathBuf::from(dir));
    }
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))?;
    Some(base.join("welp").join("shaders"))
}

/// Access to the built-in presets plus any `.frag` files the user dropped in the
/// shader directory.
#[derive(Clone, Debug)]
pub struct ShaderLibrary {
    dir: Option<PathBuf>,
}

impl Default for ShaderLibrary {
    fn default() -> Self {
        ShaderLibrary { dir: shader_dir() }
    }
}

impl ShaderLibrary {
    pub fn new(dir: Option<PathBuf>) -> Self {
        ShaderLibrary { dir }
    }

    pub fn dir(&self) -> Option<&Path> {
        self.dir.as_deref()
    }

    /// Names of user shaders, sorted, without the `.frag` extension.
    pub fn custom_names(&self) -> Vec<String> {
        let Some(dir) = &self.dir else { return Vec::new() };
        let Ok(entries) = std::fs::read_dir(dir) else { return Vec::new() };
        let mut names: Vec<String> = entries
            .flatten()
            .filter(|e| e.file_type().map(|t| t.is_file()).unwrap_or(false))
            .filter_map(|e| {
                let path = e.path();
                let ext = path.extension()?.to_str()?;
                if ext.eq_ignore_ascii_case("frag") {
                    path.file_stem()?.to_str().map(str::to_owned)
                } else {
                    None
                }
            })
            .collect();
        names.sort();
        names.dedup();
        names
    }

    /// Every name the daemon can render, built-ins first.
    pub fn all_names(&self) -> Vec<String> {
        let mut out: Vec<String> = Builtin::ALL.iter().map(|b| b.name().to_string()).collect();
        out.extend(self.custom_names());
        out
    }

    pub fn is_builtin(name: &str) -> bool {
        Builtin::from_name(name).is_some()
    }

    /// Full fragment source (preamble + body) for `name`.
    pub fn fragment_source(&self, name: &str) -> Result<String, String> {
        if let Some(builtin) = Builtin::from_name(name) {
            return Ok(format!("{SHADER_PREAMBLE}{}", builtin.glsl()));
        }
        let Some(dir) = &self.dir else {
            return Err(format!("unknown transition '{name}' (no shader directory)"));
        };
        let path = dir.join(format!("{name}.frag"));
        let body = std::fs::read_to_string(&path)
            .map_err(|e| format!("unknown transition '{name}' ({}: {e})", path.display()))?;
        if body.trim().is_empty() {
            return Err(format!("shader {} is empty", path.display()));
        }
        Ok(format!("{SHADER_PREAMBLE}{body}"))
    }

    /// Full fragment source for the Vulkan backend (see [`SHADER_PREAMBLE_VK`]).
    pub fn fragment_source_vk(&self, name: &str) -> Result<String, String> {
        let gl = self.fragment_source(name)?;
        let body = gl.strip_prefix(SHADER_PREAMBLE).unwrap_or(&gl);
        let body = body.replace("gl_FragColor", "ww_out").replace("texture2D", "texture");
        Ok(format!("{SHADER_PREAMBLE_VK}{body}"))
    }
}

/// Byte order for CPU output buffers. `wl_shm` XRGB8888 is little-endian BGRA.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Order {
    Rgba,
    Bgra,
}

#[inline]
fn store(dst: &mut [u8], i: usize, c: [u8; 4], order: Order) {
    match order {
        Order::Rgba => {
            dst[i] = c[0];
            dst[i + 1] = c[1];
            dst[i + 2] = c[2];
            dst[i + 3] = c[3];
        }
        Order::Bgra => {
            dst[i] = c[2];
            dst[i + 1] = c[1];
            dst[i + 2] = c[0];
            dst[i + 3] = c[3];
        }
    }
}

#[inline]
fn mix(a: [u8; 4], b: [u8; 4], m: f32) -> [u8; 4] {
    let m = m.clamp(0.0, 1.0);
    let inv = 1.0 - m;
    [
        (a[0] as f32 * inv + b[0] as f32 * m).round() as u8,
        (a[1] as f32 * inv + b[1] as f32 * m).round() as u8,
        (a[2] as f32 * inv + b[2] as f32 * m).round() as u8,
        255,
    ]
}

#[inline]
fn hash2(x: u32, y: u32) -> f32 {
    let mut h = x.wrapping_mul(374_761_393).wrapping_add(y.wrapping_mul(668_265_263));
    h = (h ^ (h >> 13)).wrapping_mul(1_274_126_177);
    h ^= h >> 16;
    (h & 0x00FF_FFFF) as f32 / 16_777_215.0
}

#[inline]
fn smoothstep(edge0: f32, edge1: f32, x: f32) -> f32 {
    if edge1 <= edge0 {
        return if x < edge0 { 0.0 } else { 1.0 };
    }
    let t = ((x - edge0) / (edge1 - edge0)).clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

/// Softness of the moving edges, in desktop pixels, so a sweep keeps the same
/// feather on any monitor instead of scaling with the desktop width.
const FEATHER_PX: f32 = 120.0;
/// Height of one blind band in desktop pixels; constant, so bands line up across
/// monitors instead of restarting per screen.
const BAND_PX: f32 = 120.0;

/// Sample one source image at a desktop uv position through the canvas mapping.
#[inline]
fn at(img: &[u8], src_w: usize, src_h: usize, canvas: &Canvas, duv: (f32, f32)) -> [u8; 4] {
    let (u, v) = canvas.source_uv(duv);
    imageutil::sample(img, src_w, src_h, u, v)
}

/// Blend rows `y0..y1` of a transition into an output buffer.
///
/// `from` and `to` are already scaled to [`Canvas::source_size`], which keeps the hot
/// loop allocation free and lets the caller fan rows out over threads. `dst` holds
/// exactly the rows being written, so it is indexed relative to `y0` — that is what
/// makes the threaded split work.
#[allow(clippy::too_many_arguments)]
pub fn blend_rows(
    kind: Builtin,
    canvas: &Canvas,
    progress: f32,
    from: &[u8],
    to: &[u8],
    src_w: usize,
    src_h: usize,
    w: usize,
    h: usize,
    y0: usize,
    y1: usize,
    dst: &mut [u8],
    order: Order,
) {
    let p = progress.clamp(0.0, 1.0);
    let y1 = y1.min(h);

    let stride = w * 4;

    // Exact endpoints: avoids a one-frame flash and is the fast path for static frames.
    // Only valid when the source is the same size as the frame: a desktop-plane source
    // still needs its per-output slice sampled out of it.
    if (p <= 0.0 || p >= 1.0) && src_w == w && src_h == h {
        let src = if p >= 1.0 { to } else { from };
        for (row_idx, y) in (y0..y1).enumerate() {
            let src_row = y * stride;
            let dst_row = row_idx * stride;
            for x in (0..stride).step_by(4) {
                let s = src_row + x;
                store(dst, dst_row + x, [src[s], src[s + 1], src[s + 2], 255], order);
            }
        }
        return;
    }

    let (dw, dh) = (canvas.desktop.0.max(1.0), canvas.desktop.1.max(1.0));
    let (origin_x, origin_y) = canvas.origin_px;
    let radius = canvas.max_radius();
    let (cx, cy) = (dw * 0.5, dh * 0.5);
    let pi = std::f32::consts::PI;

    // Presets that only mix (no resampling) can read source pixels directly when the
    // mapping is pixel-aligned. That skips four texture taps and a float divide per
    // pixel, which is most of the cost of a software frame.
    let direct = canvas.pixel_aligned()
        && matches!(
            kind,
            Builtin::Fade | Builtin::Wipe | Builtin::Circle | Builtin::Dissolve | Builtin::Blinds
        );
    let scale = canvas.scale.max(1e-3);
    let base = match canvas.plane {
        Plane::Desktop => (canvas.origin.0 * scale, canvas.origin.1 * scale),
        Plane::PerOutput => (0.0, 0.0),
    };
    let max_ix = (src_w.saturating_sub(1)) as f32;
    let max_iy = (src_h.saturating_sub(1)) as f32;
    // Desktop uv is affine in the pixel coordinate, so advance it by addition instead
    // of dividing twice per pixel.
    let u0 = (canvas.origin.0 + 0.5 / scale) / dw;
    let v0 = (canvas.origin.1 + 0.5 / scale) / dh;
    let du = 1.0 / (scale * dw);
    let dv = 1.0 / (scale * dh);

    for (row_idx, y) in (y0..y1).enumerate() {
        let dst_row = row_idx * stride;
        let v = v0 + y as f32 * dv;
        let py = v * dh;
        let src_row = if direct {
            let iy = (base.1 + y as f32).round().clamp(0.0, max_iy) as usize;
            iy * src_w * 4
        } else {
            0
        };
        for x in 0..w {
            let di = dst_row + x * 4;
            let duv = (u0 + x as f32 * du, v);
            let px = duv.0 * dw;
            let (a, b) = if direct {
                let ix = (base.0 + x as f32).round().clamp(0.0, max_ix) as usize;
                let si = src_row + ix * 4;
                (
                    [from[si], from[si + 1], from[si + 2], 255],
                    [to[si], to[si + 1], to[si + 2], 255],
                )
            } else {
                (
                    at(from, src_w, src_h, canvas, duv),
                    at(to, src_w, src_h, canvas, duv),
                )
            };

            let color = match kind {
                Builtin::Fade => mix(a, b, smoothstep(0.0, 1.0, p)),
                Builtin::Wipe => {
                    let m = ((p * (dw + FEATHER_PX) - px) / FEATHER_PX).clamp(0.0, 1.0);
                    mix(a, b, m)
                }
                Builtin::Slide => {
                    // The old image slides out to the left, the new one follows it in, as
                    // one strip sweeping the desktop. `source_uv` is picture space, and
                    // the sweep makes one picture width equal one panel width, so the
                    // move never leaves the crop and the edge stays at the same screen
                    // position as the desktop-wide version.
                    let (su, sv) = canvas.source_uv(duv);
                    let q = canvas.sweep(p) + su;
                    if q < 1.0 {
                        imageutil::sample(from, src_w, src_h, q, sv)
                    } else {
                        imageutil::sample(to, src_w, src_h, q - 1.0, sv)
                    }
                }
                Builtin::Circle => {
                    let dist = ((px - origin_x).powi(2) + (py - origin_y).powi(2)).sqrt() / radius;
                    let m = smoothstep(0.0, 1.0, ((p * 1.15 - dist) / 0.15).clamp(0.0, 1.0));
                    mix(a, b, m)
                }
                Builtin::Dissolve => {
                    let n = hash2(px.max(0.0) as u32, py.max(0.0) as u32);
                    // The 1.12 makes the last threshold finish exactly at p=1, so the
                    // final frame is a clean copy of the new wallpaper.
                    let m = ((p * 1.12 - n) / 0.12).clamp(0.0, 1.0);
                    mix(a, b, m)
                }
                Builtin::Ripple => {
                    let dx = px - origin_x;
                    let dy = py - origin_y;
                    let len = (dx * dx + dy * dy).sqrt().max(1e-4);
                    let dist = len / radius;
                    // Amplitude fades in and out so both endpoints are clean.
                    let amp = 0.035 * (p * pi).sin();
                    let wave = (dist * 18.0 - p * 12.0).sin() * amp;
                    let shift = (dx / len * wave * radius / dw, dy / len * wave * radius / dh);
                    let a = at(
                        from,
                        src_w,
                        src_h,
                        canvas,
                        (duv.0 + shift.0, duv.1 + shift.1),
                    );
                    let m = smoothstep(0.0, 0.25, p * 1.35 - dist);
                    mix(a, b, m)
                }
                Builtin::Zoom => {
                    // Old image pushes towards the viewer, new one settles from 1.15x.
                    // Both scale about the desktop centre, so the push is one motion.
                    let za = 1.0 + 0.25 * p;
                    let zb = 1.15 - 0.15 * p;
                    let a = at(
                        from,
                        src_w,
                        src_h,
                        canvas,
                        ((cx + (px - cx) / za) / dw, (cy + (py - cy) / za) / dh),
                    );
                    let b = at(
                        to,
                        src_w,
                        src_h,
                        canvas,
                        ((cx + (px - cx) / zb) / dw, (cy + (py - cy) / zb) / dh),
                    );
                    mix(a, b, smoothstep(0.0, 1.0, p * 1.15))
                }
                Builtin::Blinds => {
                    let odd = (py / BAND_PX).floor() % 2.0;
                    let bp = (p * 1.6 - odd * 0.6).clamp(0.0, 1.0);
                    let m = ((bp * (dw + FEATHER_PX) - px) / FEATHER_PX).clamp(0.0, 1.0);
                    mix(a, b, m)
                }
            };
            store(dst, di, color, order);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn buffers(w: usize, h: usize) -> (Vec<u8>, Vec<u8>) {
        let from: Vec<u8> = (0..w * h)
            .flat_map(|_| [10u8, 20, 30, 255])
            .collect();
        let to: Vec<u8> = (0..w * h)
            .flat_map(|_| [200u8, 210, 220, 255])
            .collect();
        (from, to)
    }

    /// Non-uniform images, so transitions that resample (slide, zoom, ripple) actually
    /// change pixels instead of re-reading a constant colour.
    fn gradient_buffers(w: usize, h: usize) -> (Vec<u8>, Vec<u8>) {
        let mut from = Vec::with_capacity(w * h * 4);
        let mut to = Vec::with_capacity(w * h * 4);
        for y in 0..h {
            for x in 0..w {
                from.extend_from_slice(&[(x * 4 % 256) as u8, (y * 9 % 256) as u8, 30, 255]);
                to.extend_from_slice(&[(200 - (x * 3 % 200)) as u8, (210 - (y * 5 % 210)) as u8, 220, 255]);
            }
        }
        (from, to)
    }

    /// Render one whole desktop in a single pass (the reference any multi-monitor
    /// render must reproduce when its outputs are stitched back together).
    fn render(
        kind: Builtin,
        canvas: &Canvas,
        p: f32,
        from: &[u8],
        to: &[u8],
        src_w: usize,
        src_h: usize,
        w: usize,
        h: usize,
    ) -> Vec<u8> {
        let mut dst = vec![0u8; w * h * 4];
        blend_rows(kind, canvas, p, from, to, src_w, src_h, w, h, 0, h, &mut dst, Order::Rgba);
        dst
    }

    #[test]
    fn every_builtin_has_a_shader_and_a_name() {
        for b in Builtin::ALL {
            assert!(!b.glsl().trim().is_empty(), "{} has no glsl", b.name());
            assert!(b.glsl().contains("void main"), "{} glsl has no main", b.name());
            assert_eq!(Builtin::from_name(b.name()), Some(*b));
        }
        assert_eq!(Builtin::from_name("Blinds"), Some(Builtin::Blinds));
        assert_eq!(Builtin::from_name("dissolve"), Some(Builtin::Dissolve));
        assert_eq!(Builtin::from_name(""), None);
    }

    #[test]
    fn endpoints_are_exact_for_every_preset() {
        let (w, h) = (16usize, 9usize);
        let (from, to) = buffers(w, h);
        let canvas = Canvas::single(w, h);
        for b in Builtin::ALL {
            let out = render(*b, &canvas, 0.0, &from, &to, w, h, w, h);
            for px in out.chunks_exact(4) {
                assert_eq!(px, [10, 20, 30, 255], "{} at p=0", b.name());
            }
            let out = render(*b, &canvas, 1.0, &from, &to, w, h, w, h);
            for px in out.chunks_exact(4) {
                assert_eq!(px, [200, 210, 220, 255], "{} at p=1", b.name());
            }
        }
    }

    #[test]
    fn mid_transition_blends_both_images() {
        let (w, h) = (32usize, 18usize);
        let (from, to) = gradient_buffers(w, h);
        let canvas = Canvas::single(w, h);
        for b in Builtin::ALL {
            let out = render(*b, &canvas, 0.5, &from, &to, w, h, w, h);
            let mut changed = 0;
            for (i, px) in out.chunks_exact(4).enumerate() {
                assert_eq!(px[3], 255, "{} left a transparent pixel", b.name());
                let same_from = px == &from[i * 4..i * 4 + 4];
                let same_to = px == &to[i * 4..i * 4 + 4];
                if !same_from && !same_to {
                    changed += 1;
                }
            }
            assert!(
                changed > 0,
                "{} output was byte-identical to one of its inputs mid-transition",
                b.name()
            );
        }
    }

    #[test]
    fn every_row_is_written_for_partial_slices() {
        let (w, h) = (8usize, 6usize);
        let (from, to) = gradient_buffers(w, h);
        let canvas = Canvas::single(w, h);
        let mut dst = vec![0u8; w * h * 4];
        // Exactly how the CPU backend splits a frame over threads: each thread gets
        // only its own rows, so offsets must be relative to y0.
        let half = 3 * w * 4;
        {
            let (top, bottom) = dst.split_at_mut(half);
            blend_rows(Builtin::Fade, &canvas, 0.5, &from, &to, w, h, w, h, 0, 3, top, Order::Rgba);
            blend_rows(Builtin::Fade, &canvas, 0.5, &from, &to, w, h, w, h, 3, 6, bottom, Order::Rgba);
        }
        for px in dst.chunks_exact(4) {
            assert_eq!(px[3], 255);
            assert_ne!(px, [0, 0, 0, 0]);
        }
        let single = render(Builtin::Fade, &canvas, 0.5, &from, &to, w, h, w, h);
        assert_eq!(dst, single);
    }

    #[test]
    fn threaded_split_matches_single_thread_for_every_preset() {
        let (w, h) = (24usize, 16usize);
        let (from, to) = gradient_buffers(w, h);
        let canvas = Canvas::single(w, h);
        for b in Builtin::ALL {
            for p in [0.0f32, 0.37, 0.5, 0.82, 1.0] {
                let single = render(*b, &canvas, p, &from, &to, w, h, w, h);

                let mut split = vec![0u8; w * h * 4];
                let step = 5 * w * 4;
                let mut y = 0;
                for chunk in split.chunks_mut(step) {
                    let rows = chunk.len() / (w * 4);
                    blend_rows(
                        *b, &canvas, p, &from, &to, w, h, w, h, y, y + rows, chunk, Order::Rgba,
                    );
                    y += rows;
                }
                assert_eq!(single, split, "{} at p={p} differs when split", b.name());
            }
        }
    }

    /// The point of this module: rendering each monitor separately and stitching the
    /// frames must reproduce a single desktop-sized render pixel for pixel. A preset
    /// computed from per-output coordinates would disagree right at the seam.
    #[test]
    fn stitched_outputs_match_a_single_desktop_render() {
        let (dw, dh) = (96usize, 40usize);
        // Deliberately different sizes and a vertical offset, like a real setup.
        let panels = [(0usize, 0usize, 64usize, 24usize), (64, 16, 32, 24)];
        let (from, to) = gradient_buffers(dw, dh);

        // Presets that only mix (no resampling), so a per-output crop of the same
        // picture yields the same pixels as the desktop plane.
        let mixers = [
            Builtin::Fade,
            Builtin::Wipe,
            Builtin::Circle,
            Builtin::Dissolve,
            Builtin::Blinds,
        ];

        let origin_px = Canvas::desktop_centre((dw as f32, dh as f32));
        let mut full = Canvas::single(dw, dh);
        full.plane = Plane::Desktop;
        full.origin_px = origin_px;

        for b in Builtin::ALL {
            for p in [0.0f32, 0.2, 0.5, 0.8, 1.0] {
                let single = render(*b, &full, p, &from, &to, dw, dh, dw, dh);

                for plane in [Plane::Desktop, Plane::PerOutput] {
                    if plane == Plane::PerOutput && !mixers.contains(b) {
                        continue; // resampling presets may read outside a panel
                    }
                    let mut stitched = vec![0u8; dw * dh * 4];
                    let mut covered = vec![false; dw * dh];
                    for (px, py, pw, ph) in panels {
                        let canvas = Canvas {
                            origin: (px as f32, py as f32),
                            size: (pw as f32, ph as f32),
                            desktop: (dw as f32, dh as f32),
                            scale: 1.0,
                            plane,
                            origin_px,
                        };
                        // The desktop plane samples the shared picture; the per-output
                        // plane samples that panel's own 1:1 crop of it.
                        let (f, t, sw, sh) = match plane {
                            Plane::Desktop => (from.clone(), to.clone(), dw, dh),
                            Plane::PerOutput => (
                                slice(&from, dw, px, py, pw, ph),
                                slice(&to, dw, px, py, pw, ph),
                                pw,
                                ph,
                            ),
                        };
                        let mut frame = vec![0u8; pw * ph * 4];
                        blend_rows(
                            *b, &canvas, p, &f, &t, sw, sh, pw, ph, 0, ph, &mut frame, Order::Rgba,
                        );
                        blit(&frame, pw, ph, &mut stitched, dw, px, py);
                        for row in 0..ph {
                            for col in 0..pw {
                                covered[(py + row) * dw + px + col] = true;
                            }
                        }
                    }

                    for y in 0..dh {
                        for x in 0..dw {
                            if !covered[y * dw + x] {
                                continue;
                            }
                            let i = (y * dw + x) * 4;
                            // Sampling a panel-sized crop and a desktop-sized image
                            // can differ by a rounding step; geometry must not.
                            for c in 0..3 {
                                let d = stitched[i + c].abs_diff(single[i + c]);
                                assert!(
                                    d <= 2,
                                    "{} ({:?}) at p={p}: pixel {x},{y} channel {c} differs \
                                     from the single-desktop render by {d} ({} vs {})",
                                    b.name(),
                                    plane,
                                    stitched[i + c],
                                    single[i + c]
                                );
                            }
                        }
                    }
                }
            }
        }
    }

    /// 1:1 copy of a rectangle of the desktop image.
    fn slice(src: &[u8], dw: usize, x: usize, y: usize, w: usize, h: usize) -> Vec<u8> {
        let mut out = vec![0u8; w * h * 4];
        for row in 0..h {
            let si = ((y + row) * dw + x) * 4;
            out[row * w * 4..(row + 1) * w * 4].copy_from_slice(&src[si..si + w * 4]);
        }
        out
    }

    fn blit(src: &[u8], sw: usize, sh: usize, dst: &mut [u8], dw: usize, x: usize, y: usize) {
        for row in 0..sh {
            let si = row * sw * 4;
            let di = ((y + row) * dw + x) * 4;
            dst[di..di + sw * 4].copy_from_slice(&src[si..si + sw * 4]);
        }
    }

    #[test]
    fn circle_reaches_every_corner_and_is_a_circle() {
        // A circle at the desktop centre must be finished at the farthest corner and
        // must keep a round shape on a wide desktop (pixel space, not uv space).
        let (dw, dh) = (200usize, 100usize);
        let canvas = Canvas {
            origin: (0.0, 0.0),
            size: (dw as f32, dh as f32),
            desktop: (dw as f32, dh as f32),
            scale: 1.0,
            plane: Plane::Desktop,
            origin_px: Canvas::desktop_centre((dw as f32, dh as f32)),
        };
        assert!((canvas.max_radius() - (100.0f32 * 100.0 + 50.0 * 50.0).sqrt()).abs() < 0.5);

        let (from, to) = buffers(dw, dh);
        let out = render(Builtin::Circle, &canvas, 1.0, &from, &to, dw, dh, dw, dh);
        assert!(out.chunks_exact(4).all(|p| p == [200, 210, 220, 255]));

        // At 25% the revealed radius should be equal along +x and +y (round, not oval).
        let out = render(Builtin::Circle, &canvas, 0.25, &from, &to, dw, dh, dw, dh);
        let is_new = |x: usize, y: usize| out[(y * dw + x) * 4] == 200;
        let mut rx = 0;
        while 100 + rx < dw && is_new(100 + rx, 50) {
            rx += 1;
        }
        let mut ry = 0;
        while 50 + ry < dh && is_new(100, 50 + ry) {
            ry += 1;
        }
        assert!(
            (rx as i32 - ry as i32).abs() <= 2,
            "circle is not round: {rx} px across, {ry} px down"
        );
        assert!(rx > 10, "circle did not grow");
        // And it must not be clipped into a per-output shape: the left half mirrors.
        let mut lx = 0;
        while 100 - lx > 0 && is_new(100 - lx, 50) {
            lx += 1;
        }
        assert!((lx as i32 - rx as i32).abs() <= 2, "circle is lopsided: {lx} vs {rx}");
    }

    #[test]
    fn origin_specs_parse_and_resolve() {
        assert_eq!(OriginSpec::parse("center").unwrap(), OriginSpec::Center);
        assert_eq!(OriginSpec::parse("TOP_LEFT").unwrap(), OriginSpec::TopLeft);
        assert_eq!(OriginSpec::parse("rand").unwrap(), OriginSpec::Random);
        assert_eq!(OriginSpec::parse("cursor").unwrap(), OriginSpec::Cursor);
        assert_eq!(OriginSpec::parse("300,20").unwrap(), OriginSpec::Point(300.0, 20.0));
        assert!(OriginSpec::parse("nope").is_err());
        assert!(OriginSpec::parse("300").is_err());

        let desktop = (2560.0, 2520.0);
        assert_eq!(OriginSpec::Center.resolve(desktop, None, 1), (1280.0, 1260.0));
        assert_eq!(OriginSpec::TopLeft.resolve(desktop, None, 1), (0.5, 0.5));
        assert_eq!(
            OriginSpec::BottomRight.resolve(desktop, None, 1),
            (2559.5, 2519.5)
        );
        assert_eq!(
            OriginSpec::Cursor.resolve(desktop, Some((10.0, 20.0)), 1),
            (10.0, 20.0)
        );
        assert_eq!(
            OriginSpec::Cursor.resolve(desktop, None, 1),
            (1280.0, 1260.0),
            "cursor falls back to the centre"
        );
        // Random stays on the desktop and differs between seeds.
        let a = OriginSpec::Random.resolve(desktop, None, 7);
        let b = OriginSpec::Random.resolve(desktop, None, 8);
        assert!(a.0 >= 0.0 && a.0 <= 2560.0 && a.1 >= 0.0 && a.1 <= 2520.0);
        assert_ne!(a, b);
    }

    #[test]
    fn plane_parsing_is_forgiving() {
        assert_eq!(Plane::parse("desktop"), Some(Plane::Desktop));
        assert_eq!(Plane::parse("PER-OUTPUT"), Some(Plane::PerOutput));
        assert_eq!(Plane::parse("each"), Some(Plane::PerOutput));
        assert_eq!(Plane::parse("banana"), None);
        assert_eq!(Plane::default(), Plane::PerOutput);
    }

    /// The direct (nearest) read used by the mixing presets must land on exactly the
    /// pixel the bilinear sampler would return, including for an output that is not at
    /// the desktop origin.
    #[test]
    fn direct_pixel_path_reads_the_right_source_pixels() {
        // Wide enough that the wipe's 120 px feather leaves both a fully-old and a
        // fully-new region inside the output.
        let (dw, dh) = (2000usize, 100usize);
        let (from, to) = gradient_buffers(dw, dh);
        let (ow, oh) = (200usize, 60usize);
        let (ox, oy) = (900usize, 20usize);
        let canvas = Canvas {
            origin: (ox as f32, oy as f32),
            size: (ow as f32, oh as f32),
            desktop: (dw as f32, dh as f32),
            scale: 1.0,
            plane: Plane::Desktop,
            origin_px: Canvas::desktop_centre((dw as f32, dh as f32)),
        };
        assert!(canvas.pixel_aligned());

        // A wipe at p=0.1 is still fully "old" across this output, so every pixel must
        // be the source pixel at the matching desktop position.
        let mut out = vec![0u8; ow * oh * 4];
        blend_rows(
            Builtin::Wipe, &canvas, 0.1, &from, &to, dw, dh, ow, oh, 0, oh, &mut out, Order::Rgba,
        );
        for y in 0..oh {
            for x in 0..ow {
                let si = ((oy + y) * dw + ox + x) * 4;
                let di = (y * ow + x) * 4;
                assert_eq!(
                    &out[di..di + 4],
                    &from[si..si + 4],
                    "wipe old region wrong at {x},{y}"
                );
            }
        }

        // At p=0.5 the right part of the output is fully new: exact copy of `to`.
        let mut out = vec![0u8; ow * oh * 4];
        blend_rows(
            Builtin::Wipe, &canvas, 0.5, &from, &to, dw, dh, ow, oh, 0, oh, &mut out, Order::Rgba,
        );
        // Wipe m == 1 where px <= p*(dw+120) - 120.
        let fully_new_before = 0.5 * (dw as f32 + 120.0) - 120.0;
        let mut checked = 0;
        for y in 0..oh {
            for x in 0..ow {
                let px = ox as f32 + x as f32 + 0.5;
                if px > fully_new_before {
                    continue;
                }
                let si = ((oy + y) * dw + ox + x) * 4;
                let di = (y * ow + x) * 4;
                assert_eq!(&out[di..di + 4], &to[si..si + 4], "wipe new region wrong at {x},{y}");
                checked += 1;
            }
        }
        assert!(checked > 1000, "test did not cover the new region");

        // Per-output plane: the source is the output's own crop, indexed from 0.
        let mut per = canvas;
        per.plane = Plane::PerOutput;
        let (from_small, to_small) = gradient_buffers(ow, oh);
        let mut small = vec![0u8; ow * oh * 4];
        blend_rows(
            Builtin::Wipe, &per, 0.1, &from_small, &to_small, ow, oh, ow, oh, 0, oh, &mut small,
            Order::Rgba,
        );
        for i in (0..small.len()).step_by(4) {
            assert_eq!(
                &small[i..i + 4],
                &from_small[i..i + 4],
                "per-output indexing wrong at byte {i}"
            );
        }
    }

    /// The slide has to be one sweep across the desktop in both planes: with a panel
    /// that does not start at the desktop's left edge, the edge must arrive at the same
    /// screen position as a desktop-wide slide puts it, and nothing may move before it
    /// gets there. Panels used to run the whole transition themselves, so a narrow
    /// monitor finished before the sweep reached it.
    #[test]
    fn per_output_slide_rides_the_desktop_sweep() {
        let (dw, dh) = (2560usize, 120usize);
        let (ow, oh) = (1920usize, 120usize);
        let ox = 320.0f32;
        let canvas = Canvas {
            origin: (ox, 0.0),
            size: (ow as f32, oh as f32),
            desktop: (dw as f32, dh as f32),
            scale: 1.0,
            plane: Plane::PerOutput,
            origin_px: (ox + ow as f32 / 2.0, oh as f32 / 2.0),
        };
        let (from, to) = (vec![0u8; ow * oh * 4], vec![255u8; ow * oh * 4]);

        for p in [0.0, 0.1, 0.3, 0.5, 0.7, 0.9, 1.0] {
            let mut out = vec![0u8; ow * oh * 4];
            blend_rows(
                Builtin::Slide, &canvas, p, &from, &to, ow, oh, ow, oh, 0, oh, &mut out,
                Order::Rgba,
            );
            // Desktop column the edge sits at, and where that lands on this panel.
            let edge = (1.0 - p) * dw as f32;
            let local = edge - ox;
            if local <= 0.0 || local >= ow as f32 {
                let want = if local <= 0.0 { 255 } else { 0 };
                assert!(
                    out.iter().step_by(4).all(|&v| v == want),
                    "p={p}: edge at desktop x {edge} is off this panel, so it must be all {want}"
                );
            } else {
                let x = (0..ow)
                    .find(|x| out[x * 4] >= 128)
                    .expect("edge on this panel, so part of it is new");
                assert!(
                    (x as f32 - local).abs() <= 1.5,
                    "p={p}: edge at panel x {x}, desktop sweep puts it at {local}"
                );
            }
        }
    }

    /// Inside its turn the panel scrolls its own pair at 1:1, so no column is smeared:
    /// the bug this pins down clamped most of a panel to a single edge column.
    #[test]
    fn per_output_slide_scrolls_one_panel_width() {
        let (ow, oh) = (300usize, 100usize);
        let ramp = |tint: u8| -> Vec<u8> {
            let mut img = Vec::with_capacity(ow * oh * 4);
            for y in 0..oh {
                for x in 0..ow {
                    let u = (x * 255 / (ow - 1)) as u8;
                    let v = (y * 255 / (oh - 1)) as u8;
                    img.extend_from_slice(&[u, v, tint, 255]);
                }
            }
            img
        };
        let (from, to) = (ramp(20), ramp(240));
        // Panel at the desktop's left edge, one third of its width: the sweep arrives at
        // p = 2/3 and clears the panel at p = 1, so 5/6 is halfway through its turn.
        let canvas = Canvas {
            origin: (0.0, 0.0),
            size: (ow as f32, oh as f32),
            desktop: (900.0, 100.0),
            scale: 1.0,
            plane: Plane::PerOutput,
            origin_px: (150.0, 50.0),
        };

        let p = 5.0 / 6.0;
        let mut out = vec![0u8; ow * oh * 4];
        blend_rows(
            Builtin::Slide, &canvas, p, &from, &to, ow, oh, ow, oh, 0, oh, &mut out, Order::Rgba,
        );

        // The seam sits at local x = 1 - q: left of it the old picture's right half
        // scrolls at 1:1 (output x shows source x + q*ow), right of it the new picture's
        // left half comes in the same way.
        let q = canvas.sweep(p);
        assert!((q - 0.5).abs() < 1e-4, "5/6 of the desktop is half of this panel's turn");
        let shift = (q * ow as f32) as usize;
        let seam = ow - shift;
        for y in 0..oh {
            for x in 0..ow {
                let (src, sx) = if x < seam { (&from, x + shift) } else { (&to, x - seam) };
                let di = (y * ow + x) * 4;
                let si = (y * ow + sx) * 4;
                for c in 0..3 {
                    let d = out[di + c].abs_diff(src[si + c]);
                    assert!(
                        d <= 2,
                        "slide at {x},{y} channel {c}: {} is not the scroll of {} ({d} off)",
                        out[di + c],
                        src[si + c]
                    );
                }
            }
        }
    }

    #[test]
    fn per_output_canvas_maps_to_its_own_crop() {
        // Second monitor of a wide desktop: local uv 0 maps to its own left edge.
        let canvas = Canvas {
            origin: (1280.0, 0.0),
            size: (1024.0, 768.0),
            desktop: (2304.0, 768.0),
            scale: 1.0,
            plane: Plane::PerOutput,
            origin_px: Canvas::desktop_centre((2304.0, 768.0)),
        };
        let (u, v) = canvas.desktop_uv(0.0, 0.0);
        assert!((u - 1280.5 / 2304.0).abs() < 1e-6);
        let (su, sv) = canvas.source_uv((u, v));
        assert!(su.abs() < 1e-3 && sv.abs() < 1e-3);
        // Desktop plane samples the shared picture instead.
        let mut d = canvas;
        d.plane = Plane::Desktop;
        assert!((d.source_uv((u, v)).0 - u).abs() < 1e-6);
    }
}
