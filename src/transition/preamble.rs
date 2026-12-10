//! GLSL preamble strings shared by every fragment shader: the vertex
//! shaders and the `ww_*` helper library, in GLES2 and Vulkan (310 es)
//! dialects. Split out of `mod.rs`, which re-exports them, so the shader
//! contract can be read (and diffed) without the CPU blender around it.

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
    // Hash-without-sine (Hoskins): only mul/add/fract, so the CPU reference
    // in transition/mod.rs reproduces this bit-for-bit-ish in f32. The old
    // sin hash decorrelated between GPU sin and libm sin, making CPU and
    // GPU dissolve frames differ in ~half their pixels mid-transition.
    vec3 p3 = fract(vec3(p.xyx) * 0.1031);
    p3 += dot(p3, p3.yzx + 33.33);
    return fract((p3.x + p3.y) * p3.z);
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
    // Hash-without-sine (Hoskins): only mul/add/fract, so the CPU reference
    // in transition/mod.rs reproduces this bit-for-bit-ish in f32. The old
    // sin hash decorrelated between GPU sin and libm sin, making CPU and
    // GPU dissolve frames differ in ~half their pixels mid-transition.
    vec3 p3 = fract(vec3(p.xyx) * 0.1031);
    p3 += dot(p3, p3.yzx + 33.33);
    return fract((p3.x + p3.y) * p3.z);
}
"#;

