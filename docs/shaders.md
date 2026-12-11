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
uniform vec2 u_direction;       // unit travel direction, desktop pixels (y down)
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
float ww_along(vec2 duv);       // 0..1 along u_direction across the desktop
float ww_dir_span();            // desktop extent along u_direction, in pixels
float ww_perp(vec2 duv);        // pixels perpendicular to u_direction
float ww_sweep_dir(float p);    // ww_sweep generalized to u_direction
float ww_along_pic(vec2 puv);   // ww_along in picture space
float ww_dist(vec2 duv);        // 0 at u_origin, 1 at the farthest corner
float ww_hash(vec2 p);          // stable 0..1 noise

void main() { /* write gl_FragColor */ }
```

`v_uv` is **desktop space**, so every shader you write is one desktop-wide effect for
free: a circle is one circle, a wipe is one edge, and both carry on into the next
monitor instead of starting over on each screen. `ww_from`/`ww_to` take desktop uv
too and do the right thing for whichever image plane is selected.

## Direction

`--direction` (daemon default, overridable per `set`) sets `u_direction`: the unit
vector, in desktop pixel space, that directional effects travel along. It accepts
`left`, `right`, `up`, `down`, diagonals like `down-right`, an angle like `45deg`
(degrees clockwise from +x, y down, so `90deg` is straight down), a raw vector like
`1,0`, or `random`. The built-in `wipe`, `slide` and `blinds` are written against it —
change the direction and they all turn together — and custom shaders get the same
helpers instead of hardcoding an axis:

```glsl
void main() {
    // A diagonal wipe in whatever direction was requested, feathered in pixels:
    float feather = 120.0;
    float span = ww_dir_span();
    float m = clamp(
        (u_progress * (span + feather) - ww_along(v_uv) * span) / feather,
        0.0, 1.0);
    gl_FragColor = mix(ww_from(v_uv), ww_to(v_uv), m);
}
```

`ww_along` is the desktop coordinate projected onto `u_direction`, normalized 0 at the
starting edge to 1 at the edge it travels to; `ww_perp` is the perpendicular pixel
coordinate (for bands/staggering), and `ww_sweep_dir(p)` is `ww_sweep` generalized to
the direction, for shaders that move the picture. Working in pixel-space projections
means 45° stays 45° on screen whatever the desktop aspect, and the effect still crosses
monitor borders as one desktop-wide motion.

One exception: `slide` snaps its travel to the direction's dominant axis. Translating
two frame-sized pictures along a true diagonal leaves corner triangles that neither
picture covers — they show up as stretched smears at the seam — so a diagonal
`--direction` slides horizontally or vertically (whichever component dominates) while
`wipe`/`blinds` and custom shaders using `ww_along` follow the exact angle.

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

Three small pieces to start with, then two complete effects written in full.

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

### liquid-merge — displacing the picture

A viscous front pours the new picture in and pushes the old one out. Both layers are
sampled ahead of themselves near the crest, so the old picture compresses into the front
while the new one slips in behind it, and every distortion is multiplied by
`sin(u_progress * PI)` so progress 0 and 1 come out exact. Save as
`$XDG_CONFIG_HOME/welp/shaders/liquid-merge.frag` and run
`welp set next.png --transition liquid-merge --duration 1200`.

```glsl
// Gaussian falloff in picture units (1.0 = one panel width on a two-panel desktop).
float band(float d, float w) {
    return exp(-(d * d) / (2.0 * w * w));
}

void main() {
    vec2 puv = ww_picture(v_uv);
    float p = ww_sweep(u_progress);

    // Every distortion fades out at both ends, so progress 0 and 1 are clean frames.
    float amp = sin(u_progress * 3.14159265);

    // A meniscus, not a line: a broad bulge that leads in the middle of the desk, plus
    // two sines of different periods, slow in u_time so the front keeps moving even when
    // the sweep is nearly still.
    float wob = 0.024 * sin(puv.y * 3.14159265)
              + 0.018 * sin(puv.y * 5.0 + u_time * 1.3)
              + 0.009 * sin(puv.y * 11.0 - u_time * 2.1 + 1.7);

    // The front starts and ends off-picture so it never pops in at either end.
    float front = mix(-0.10, 1.10, p) + wob * amp;
    float d = puv.x - front;

    // Fluid drag: each layer samples ahead of itself near the crest, which pulls its
    // content towards the front. The old picture is dragged harder, so it compresses
    // visibly while the new one slips in behind it.
    float g = band(d, 0.030);
    vec2 q = puv;
    q.y += 0.010 * sin(puv.x * 7.0 - u_time * 1.6) * band(d, 0.045) * amp;
    vec4 a = ww_from_p(q + vec2(0.085 * g * amp, 0.0));
    vec4 b = ww_to_p(q - vec2(0.045 * g * amp, 0.0));

    // Crisp boundary: ~8 px of feather on a 1920 px desktop, carried by the wobble.
    float m = 1.0 - smoothstep(-0.004, 0.004, d);
    vec4 col = mix(a, b, m);

    // Wet rim: compress the old side darker just behind the crest, light the crest
    // itself, and cool the first few pixels of the new surface. A fainter echo follows
    // one step behind.
    col.rgb *= 1.0 - 0.28 * band(d, 0.012) * amp * (1.0 - m);
    col.rgb += 0.16 * band(d, 0.004) * amp;
    col.rgb = mix(col.rgb, col.rgb * vec3(0.92, 1.00, 1.14), band(d, 0.012) * amp);
    col.rgb *= 1.0 - 0.08 * band(d + 0.075, 0.020) * amp;

    gl_FragColor = vec4(col.rgb, 1.0);
}
```

### page-turn — a crease that travels

The old picture behaves like a sheet of paper: its right edge lifts, the crease travels
left across the desktop, and the new picture is already lying underneath. Behind the
crease is the back of the turned sheet — the old picture mirrored about the fold and
foreshortened, dark in the crease and lit at its free edge — and the crease is a cylinder
rather than a straight line, so it is widest across the middle of the desk and tapers at
the top and bottom. A contact shadow runs ahead of it on the new picture and a softer one
behind it on the old. Save as `$XDG_CONFIG_HOME/welp/shaders/page-turn.frag`.

```glsl
// Soft falloff, measured in picture units (1.0 = one panel width on a two-panel desk).
float band(float d, float w) {
    return exp(-(d * d) / (2.0 * w * w));
}

void main() {
    vec2 puv = ww_picture(v_uv);
    float p = ww_sweep(u_progress);

    // Ends off-picture at both ends so the crease never pops in.
    float crease = mix(1.15, -0.15, p);
    // A real sheet is never square: a slight skew across the desk and a slow drift keep
    // the edge from looking machine-cut.
    crease += 0.008 * (0.5 - puv.y) + 0.003 * sin(u_time * 0.9);

    // The curl is narrow at both ends and widest mid-turn, and it is a cylinder rather
    // than a flat strip: widest across the middle of the desk, tapering towards the top
    // and bottom edges.
    float amp = sin(u_progress * 3.14159265);
    float curve = 0.72 + 0.28 * sin(puv.y * 3.14159265);
    float fold = 0.115 * amp * curve;

    // a > 0 where the sheet still covers the desk, a < 0 where it has left.
    float a = crease - puv.x;
    vec4 col;

    if (a < 0.0) {
        // Revealed: the new picture, with the sheet's contact shadow running ahead of
        // the crease and a darker line right where the edge meets the surface.
        float x = puv.x - crease;
        col = ww_to_p(puv);
        col.rgb *= 1.0 - 0.42 * band(x, 0.060) * amp;
        col.rgb *= 1.0 - 0.30 * band(x, 0.008) * amp;
    } else if (a < fold) {
        // The back of the sheet. Foreshortened: the old picture is mirrored about the
        // crease and pulled in, so the strip reads as a surface tilted away rather than
        // a flat stripe.
        vec2 back = vec2(crease + (crease - puv.x) * 2.4, puv.y);
        col = ww_from_p(back);
        float lift = smoothstep(0.0, 1.0, a / max(fold, 0.0001));
        // Light comes from the upper left, so the sheet is ever so slightly brighter
        // towards the top of the desk.
        float sheen = 0.94 + 0.06 * sin(puv.y * 3.14159265 + 1.2);
        col.rgb *= mix(0.46, 1.02, lift) * sheen;
        // The free edge catches the light; it is the only hard highlight in the effect.
        float edge = 0.85 + 0.15 * sin(puv.y * 3.14159265);
        col.rgb += vec3(0.94, 0.97, 1.00) * band(a - fold, 0.007) * 0.34 * amp * edge;
        col.rgb = mix(col.rgb, col.rgb * vec3(0.98, 1.00, 1.05), band(a - fold, 0.014) * amp);
        // Paper has thickness: a hairline where the back meets the desk at the crease.
        col.rgb += 0.10 * band(a, 0.004) * amp;
    } else {
        // Still flat: the old picture, darkening where the sheet hangs over it.
        col = ww_from_p(puv);
        col.rgb *= 1.0 - 0.26 * band(a - fold, 0.050) * amp;
    }

    gl_FragColor = vec4(col.rgb, 1.0);
}
```

Both are one pass and about a dozen texture fetches per pixel. They are worth reading
next to `shaders/slide.frag`: slide moves a crop, these move the *content* inside it.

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
