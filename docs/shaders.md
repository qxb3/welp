# Writing transitions

A transition is a fragment shader that blends the old wallpaper into the new one.
The eight built-ins are written against the same contract, so anything you can
express there you can express in a `.frag` file of your own.

## Where shaders live

Drop `<name>.frag` in `$XDG_CONFIG_HOME/welp/shaders` (or `$WELP_SHADERS`) and use it
like a built-in:

```sh
welp set ~/pictures/city.png --transition my-wipe
```

Shaders are compiled lazily and cached by source hash, so editing the file and
running `welp set` again is the whole workflow — no daemon restart. A shader that
fails to compile is reported by `welp set` and never replaces the running wallpaper.

`welp list-transitions` shows the built-ins plus whatever it found on disk.

## The contract

The body is GLSL ES 1.00. `#version 100` is prepended, do not add your own. This is
everything available:

```glsl
varying vec2 v_uv;              // 0..1 across the whole desktop, y down
uniform float u_progress;       // eased 0..1
uniform float u_time;           // seconds into the transition
uniform vec2 u_resolution;      // this output in device pixels
uniform vec2 u_output_origin;   // this output's top-left in desktop pixels
uniform vec2 u_output_size;     // this output's size in desktop pixels
uniform vec2 u_desktop_size;    // bounding box of all outputs
uniform vec2 u_origin;          // effect origin in desktop pixels
uniform float u_radius;         // origin -> farthest desktop corner
uniform float u_plane;          // 0 = per-output image, 1 = one desktop image
vec2 ww_px(vec2 duv);           // desktop uv -> desktop pixels
vec2 ww_local(vec2 duv);        // desktop uv -> 0..1 across this output only
vec4 ww_from(vec2 duv);         // previous wallpaper at a desktop position
vec4 ww_to(vec2 duv);           // next wallpaper at a desktop position
vec2 ww_picture(vec2 duv);      // desktop uv -> 0..1 over the picture (see below)
vec4 ww_from_p(vec2 puv);       // previous wallpaper at a picture position
vec4 ww_to_p(vec2 puv);         // next wallpaper at a picture position
float ww_sweep(float p);        // desktop-wide progress, seen from this output
float ww_dist(vec2 duv);        // 0 at u_origin, 1 at the farthest corner
float ww_hash(vec2 p);          // stable 0..1 noise

void main() { /* write gl_FragColor */ }
```

`v_uv` is **desktop space**, so every shader you write is one desktop-wide effect for
free: a circle is one circle, a wipe is one edge, and both carry on into the next
monitor instead of starting over on each screen. `ww_from`/`ww_to` take desktop uv
too and do the right thing for whichever image plane is selected.

## Moving the picture

A shader that *moves the picture* rather than drawing a shape over it should work in
**picture space**: `ww_picture(v_uv)` is 0..1 over the image the plane chose, so 1.0
is one panel width with `per-output` and the whole desktop with `desktop`, and
`ww_from_p`/`ww_to_p` sample there.

Drive the move with `ww_sweep(u_progress)` instead of `u_progress`: it is plain
`u_progress` for a desktop-wide picture and a delayed, equally fast window on each
`per-output` panel, so the moving edge sits at the same place on screen in both planes
and a monitor only takes its turn once the sweep reaches it. Shifting desktop uv
instead runs a panel's picture past the end of its own crop and clamps most of that
screen to its edge column.

`shaders/slide.frag` is the worked example: the old picture scrolls out to the left
and the new one follows it in, as one strip crossing the desktop.

## Examples

A crossfade:

```glsl
void main() {
    gl_FragColor = mix(ww_from(v_uv), ww_to(v_uv), u_progress);
}
```

A circle that grows from the configured origin, round whatever the desktop shape:

```glsl
void main() {
    float dist = ww_dist(v_uv);                 // already pixel-correct
    float m = smoothstep(0.0, 1.0, clamp((u_progress * 1.15 - dist) / 0.15, 0.0, 1.0));
    gl_FragColor = mix(ww_from(v_uv), ww_to(v_uv), m);
}
```

An edge with a constant pixel width, because it is measured in pixels rather than in
the stretched `v_uv`:

```glsl
void main() {
    float x = ww_px(v_uv).x;
    float feather = 3.0;
    float m = clamp((u_progress * (u_desktop_size.x + feather) - x) / feather, 0.0, 1.0);
    gl_FragColor = mix(ww_from(v_uv), ww_to(v_uv), m);
}
```

## Conventions the built-ins follow

- **Endpoints are exact.** At `u_progress == 0.0` the frame must be the old wallpaper
  untouched, and at `1.0` the new one untouched; anything else leaves a residue after
  the transition ends.
- Use `ww_px()` when a shape must keep a constant size in pixels (edges, bands,
  thickness); `v_uv` alone is stretched to the desktop's aspect ratio.
- Use `ww_local()` only when you deliberately want this output's own 0..1
  coordinates, for example to fade each monitor's edges individually.
- Scale anything driven by `u_progress` a little past 1.0 if the effect needs to clear
  the far corner (`1.15` in the circle above), so the last pixel is not left mid-effect.

## Portability

Both GPU backends run the same source. Vulkan compiles it at runtime with `shaderc`
after rewriting `gl_FragColor` → `out vec4` and `texture2D` → `texture`, so a shader
written for GL works there too; one that only compiles for GL is rejected at `set`
time with the compiler's message instead of showing a black screen.

The CPU backend cannot run GLSL at all: asking for a custom shader there fails with a
clear message, while the eight built-ins behave identically.

## Shaders written before desktop coordinates

`v_uv` used to be per output. `ww_from(v_uv)`/`ww_to(v_uv)` are unchanged, so those
calls still do the same thing; any geometry written against the old per-output `v_uv`
needs `ww_local(v_uv)` wrapped around it.
