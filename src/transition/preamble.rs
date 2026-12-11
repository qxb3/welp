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
uniform vec2 u_direction;
uniform float u_radius;
uniform float u_plane;
uniform float u_from_flip;
uniform float u_to_flip;
uniform sampler2D u_from_yuvtex;
uniform sampler2D u_to_yuvtex;
uniform float u_from_isyuv;
uniform float u_to_isyuv;
uniform float u_from_709;
uniform float u_to_709;
uniform float u_from_full;
uniform float u_to_full;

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

// Directional helpers: u_direction is a unit vector in desktop pixel space
// (y down). Rects are anchored at (0,0), so the projection range of a rect
// of the given size onto a direction is captured by its negative/positive parts.
vec2 ww_proj_range(vec2 dir, vec2 size) {
    vec2 a = dir * size;
    return vec2(min(0.0, a.x) + min(0.0, a.y), max(0.0, a.x) + max(0.0, a.y));
}

// 0 at the edge the sweep starts from, 1 at the edge it travels to.
float ww_along(vec2 duv) {
    vec2 r = ww_proj_range(u_direction, u_desktop_size);
    return clamp((dot(ww_px(duv), u_direction) - r.x) / max(r.y - r.x, 1e-4), 0.0, 1.0);
}

// Desktop extent along u_direction, in pixels.
float ww_dir_span() {
    vec2 r = ww_proj_range(u_direction, u_desktop_size);
    return max(r.y - r.x, 1e-4);
}

// Pixels perpendicular to u_direction (direction rotated +90°), from the far edge.
float ww_perp(vec2 duv) {
    vec2 p = vec2(-u_direction.y, u_direction.x);
    vec2 r = ww_proj_range(p, u_desktop_size);
    return dot(ww_px(duv), p) - r.x;
}

// ww_sweep generalized to an axis: the output's interval is its rect
// projected onto that axis. Reduces to ww_sweep for (1,0).
float ww_sweep_dir_d(float p, vec2 dir) {
    if (u_plane > 0.5) {
        return clamp(p, 0.0, 1.0);
    }
    vec2 des = ww_proj_range(dir, u_desktop_size);
    vec2 outr = ww_proj_range(dir, u_output_size);
    float span = max(des.y - des.x, 1e-4);
    float a = (dot(u_output_origin, dir) + outr.x - des.x) / span;
    float b = (dot(u_output_origin, dir) + outr.y - des.x) / span;
    return clamp((p - (1.0 - b)) / max(b - a, 1e-4), 0.0, 1.0);
}

float ww_sweep_dir(float p) {
    return ww_sweep_dir_d(p, u_direction);
}

// Slide axis: u_direction snapped to its dominant axis. Translating two
// frame-sized pictures along a true diagonal leaves corner triangles that
// neither covers (rendered as clamp-stretched wedges at the seam), so slide
// travels along the dominant axis instead; wipe/blinds keep the exact angle.
vec2 ww_slide_dir() {
    vec2 d = u_direction;
    return abs(d.x) >= abs(d.y) ? vec2(sign(d.x), 0.0) : vec2(0.0, sign(d.y));
}

vec2 ww_pic_size() {
    return mix(u_output_size, u_desktop_size, u_plane);
}

// ww_along in picture space (puv is 0..1 over the picture).
float ww_along_pic_d(vec2 puv, vec2 dir) {
    vec2 pic = ww_pic_size();
    vec2 r = ww_proj_range(dir, pic);
    return clamp((dot(puv * pic, dir) - r.x) / max(r.y - r.x, 1e-4), 0.0, 1.0);
}

float ww_along_pic(vec2 puv) {
    return ww_along_pic_d(puv, u_direction);
}

// Picture-uv offset for a slide of fraction s along dir by s of the
// picture's full extent along that axis.
vec2 ww_pic_shift_d(float s, vec2 dir) {
    vec2 pic = ww_pic_size();
    vec2 r = ww_proj_range(dir, pic);
    return dir * (s * (r.y - r.x)) / max(pic, vec2(1.0));
}

vec2 ww_pic_shift(float s) {
    return ww_pic_shift_d(s, u_direction);
}

vec3 ww_yuv2rgb(float y, vec2 uv, float m709, float full) {
    float yo = mix(16.0 / 255.0, 0.0, full);
    float ys = mix(255.0 / 219.0, 1.0, full);
    float cs = mix(255.0 / 224.0, 1.0, full);
    float yy = (y - yo) * ys;
    float u = uv.x * cs;
    float v = uv.y * cs;
    vec3 c601 = vec3(yy + 1.596 * v, yy - 0.813 * v - 0.392 * u, yy + 2.018 * u);
    vec3 c709 = vec3(yy + 1.5748 * v, yy - 0.187324 * u - 0.468124 * v, yy + 1.8556 * u);
    return clamp(mix(c601, c709, m709), 0.0, 1.0);
}

vec4 ww_pick(sampler2D tex, sampler2D uvtex, vec2 rect_uv, vec2 rect_size, vec2 duv, float flip, float isyuv, float m709, float full) {
    vec2 uv = mix(ww_local(duv), duv, u_plane);
    vec2 c = clamp(uv, 0.0, 1.0);
    // flip=1: texture stored bottom-up (stills). flip=0: stored top-down
    // (live animation frames, uploaded without a flip copy).
    float vy = mix(c.y, 1.0 - c.y, flip);
    vec2 tuv = rect_uv + vec2(c.x, vy) * rect_size;
    if (isyuv < 0.5) {
        return texture2D(tex, tuv);
    }
    float yy = texture2D(tex, tuv).r;
    vec2 cc = texture2D(uvtex, tuv).ra - 0.5;
    return vec4(ww_yuv2rgb(yy, cc, m709, full), 1.0);
}

vec4 ww_from(vec2 duv) {
    return ww_pick(u_from, u_from_yuvtex, u_from_uv, u_from_size, duv, u_from_flip, u_from_isyuv, u_from_709, u_from_full);
}

vec4 ww_to(vec2 duv) {
    return ww_pick(u_to, u_to_yuvtex, u_to_uv, u_to_size, duv, u_to_flip, u_to_isyuv, u_to_709, u_to_full);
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
    float u_from_isyuv;
    float u_to_isyuv;
    float u_from_709;
    float u_to_709;
    float u_from_full;
    float u_to_full;
    vec2 u_direction;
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
layout(set = 0, binding = 3) uniform sampler2D u_from_yuvtex;
layout(set = 0, binding = 4) uniform sampler2D u_to_yuvtex;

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
    float u_from_isyuv;
    float u_to_isyuv;
    float u_from_709;
    float u_to_709;
    float u_from_full;
    float u_to_full;
    vec2 u_direction;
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

// Directional helpers: u_direction is a unit vector in desktop pixel space
// (y down). Rects are anchored at (0,0), so the projection range of a rect
// of the given size onto a direction is captured by its negative/positive parts.
vec2 ww_proj_range(vec2 dir, vec2 size) {
    vec2 a = dir * size;
    return vec2(min(0.0, a.x) + min(0.0, a.y), max(0.0, a.x) + max(0.0, a.y));
}

// 0 at the edge the sweep starts from, 1 at the edge it travels to.
float ww_along(vec2 duv) {
    vec2 r = ww_proj_range(u_direction, u_desktop_size);
    return clamp((dot(ww_px(duv), u_direction) - r.x) / max(r.y - r.x, 1e-4), 0.0, 1.0);
}

// Desktop extent along u_direction, in pixels.
float ww_dir_span() {
    vec2 r = ww_proj_range(u_direction, u_desktop_size);
    return max(r.y - r.x, 1e-4);
}

// Pixels perpendicular to u_direction (direction rotated +90°), from the far edge.
float ww_perp(vec2 duv) {
    vec2 p = vec2(-u_direction.y, u_direction.x);
    vec2 r = ww_proj_range(p, u_desktop_size);
    return dot(ww_px(duv), p) - r.x;
}

// ww_sweep generalized to an axis: the output's interval is its rect
// projected onto that axis. Reduces to ww_sweep for (1,0).
float ww_sweep_dir_d(float p, vec2 dir) {
    if (u_plane > 0.5) {
        return clamp(p, 0.0, 1.0);
    }
    vec2 des = ww_proj_range(dir, u_desktop_size);
    vec2 outr = ww_proj_range(dir, u_output_size);
    float span = max(des.y - des.x, 1e-4);
    float a = (dot(u_output_origin, dir) + outr.x - des.x) / span;
    float b = (dot(u_output_origin, dir) + outr.y - des.x) / span;
    return clamp((p - (1.0 - b)) / max(b - a, 1e-4), 0.0, 1.0);
}

float ww_sweep_dir(float p) {
    return ww_sweep_dir_d(p, u_direction);
}

// Slide axis: u_direction snapped to its dominant axis. Translating two
// frame-sized pictures along a true diagonal leaves corner triangles that
// neither covers (rendered as clamp-stretched wedges at the seam), so slide
// travels along the dominant axis instead; wipe/blinds keep the exact angle.
vec2 ww_slide_dir() {
    vec2 d = u_direction;
    return abs(d.x) >= abs(d.y) ? vec2(sign(d.x), 0.0) : vec2(0.0, sign(d.y));
}

vec2 ww_pic_size() {
    return mix(u_output_size, u_desktop_size, u_plane);
}

// ww_along in picture space (puv is 0..1 over the picture).
float ww_along_pic_d(vec2 puv, vec2 dir) {
    vec2 pic = ww_pic_size();
    vec2 r = ww_proj_range(dir, pic);
    return clamp((dot(puv * pic, dir) - r.x) / max(r.y - r.x, 1e-4), 0.0, 1.0);
}

float ww_along_pic(vec2 puv) {
    return ww_along_pic_d(puv, u_direction);
}

// Picture-uv offset for a slide of fraction s along dir by s of the
// picture's full extent along that axis.
vec2 ww_pic_shift_d(float s, vec2 dir) {
    vec2 pic = ww_pic_size();
    vec2 r = ww_proj_range(dir, pic);
    return dir * (s * (r.y - r.x)) / max(pic, vec2(1.0));
}

vec2 ww_pic_shift(float s) {
    return ww_pic_shift_d(s, u_direction);
}

vec3 ww_yuv2rgb(float y, vec2 uv, float m709, float full) {
    float yo = mix(16.0 / 255.0, 0.0, full);
    float ys = mix(255.0 / 219.0, 1.0, full);
    float cs = mix(255.0 / 224.0, 1.0, full);
    float yy = (y - yo) * ys;
    float u = uv.x * cs;
    float v = uv.y * cs;
    vec3 c601 = vec3(yy + 1.596 * v, yy - 0.813 * v - 0.392 * u, yy + 2.018 * u);
    vec3 c709 = vec3(yy + 1.5748 * v, yy - 0.187324 * u - 0.468124 * v, yy + 1.8556 * u);
    return clamp(mix(c601, c709, m709), 0.0, 1.0);
}

vec4 ww_pick(sampler2D tex, sampler2D uvtex, vec2 rect_uv, vec2 rect_size, vec2 duv, float isyuv, float m709, float full) {
    vec2 uv = mix(ww_local(duv), duv, u_plane);
    vec2 c = clamp(uv, 0.0, 1.0);
    // Unlike GL, textures are uploaded top-down here, so v is not mirrored.
    vec2 tuv = rect_uv + c * rect_size;
    if (isyuv < 0.5) {
        return texture(tex, tuv);
    }
    float yy = texture(tex, tuv).r;
    vec2 cc = texture(uvtex, tuv).rg - 0.5;
    return vec4(ww_yuv2rgb(yy, cc, m709, full), 1.0);
}

vec4 ww_from(vec2 duv) {
    return ww_pick(u_from, u_from_yuvtex, u_from_uv, u_from_size, duv, u_from_isyuv, u_from_709, u_from_full);
}

vec4 ww_to(vec2 duv) {
    return ww_pick(u_to, u_to_yuvtex, u_to_uv, u_to_size, duv, u_to_isyuv, u_to_709, u_to_full);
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

