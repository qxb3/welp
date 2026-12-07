# welp

A small, fast Wayland wallpaper daemon with GPU shader transitions and
multi-monitor animation sync.

- **Two render backends** — `gl` (EGL + GLES2, custom GLSL shaders) and `cpu`
  (software `wl_shm`, no GPU required). `auto` picks GL and falls back cleanly.
- **Eight transitions** on both backends: `fade wipe slide circle dissolve ripple
  zoom blinds`, plus any `.frag` shader you drop in the shader directory.
- **One transition, one desktop.** Every preset — and every shader you write — works
  in *desktop* coordinates, so a circle is a single circle centred on the desk and a
  wipe is a single edge, continuing onto the next monitor instead of restarting per
  screen. One shared clock keeps a 60 Hz and a 144 Hz display on the same instant.
- **Idle means idle.** When no transition is running the daemon blocks in `poll(2)`
  with no timers: measured 0 CPU ticks over 3 seconds on a 3-output desktop.
- **Small.** No async runtime, no toolkit, no config file. ~4k lines of Rust plus
  shaders.

## Requirements

- Wayland compositor with `zwlr_layer_shell_v1` (sway, Hyprland, river, niri, …)
- For the GPU backend: EGL + OpenGL ES 2 (`libEGL.so.1`, `libGLESv2.so.2`)
- For the CPU backend: just `wl_shm`

## Build

```sh
cargo build --release
sudo install -m755 target/release/welp /usr/local/bin/welp
```

## Quick start

```sh
welp daemon --wallpaper ~/pictures/mountains.png &   # start
welp set ~/pictures/city.png --transition wipe        # change, animated
welp status                                           # backend, outputs, settings
welp stop
```

## Commands

```
welp daemon [OPTIONS]        run the daemon
welp set <IMAGE> [OPTIONS]   change the wallpaper
welp list-transitions        list built-in and user shader transitions
welp status                  backend, outputs, current transition
welp ping                    is the daemon alive?
welp stop                    shut the daemon down
```

Daemon options: `-b/--backend auto|gl|cpu`, `-t/--transition`, `-d/--duration <ms>`,
`-e/--easing`, `-p/--plane per-output|desktop`, `-g/--origin <WHERE>`,
`-w/--wallpaper <IMAGE>`, `-v/--verbose`.

`set` options: `-o/--output <NAME>` (repeatable, defaults to all outputs),
`-t/--transition`, `-d/--duration`, `-e/--easing`, `-p/--plane`, `-g/--origin`.

When an `--output` is given the wallpaper changes only there; the other monitors
keep what they have:

```sh
welp set ~/pictures/a.png --output DP-1 --transition slide
welp set ~/pictures/b.png --output HDMI-A-1 --transition slide
```

## Transitions and easings

Built-in transitions: `fade wipe slide circle dissolve ripple zoom blinds`.

Easings: `linear in-quad out-quad in-out-quad in-cubic out-cubic in-out-cubic
in-sine out-sine in-out-sine in-expo out-expo in-out-expo out-back`.

Durations are milliseconds and are clamped to 60 s. Changing wallpaper while a
transition runs starts a new transition from the last requested image.

## Custom shaders (GPU backend)

Put `<name>.frag` in `$XDG_CONFIG_HOME/welp/shaders` (or `$WELP_SHADERS`) and use it
like a built-in. Shaders are compiled lazily: edit the file and run `welp set` again,
no daemon restart needed. A broken shader is reported by `welp set` and never breaks
the running wallpaper.

The body is GLSL ES 1.00 (`#version 100` is prepended, do not add your own). This is
the complete contract:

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
float ww_dist(vec2 duv);        // 0 at u_origin, 1 at the farthest corner
float ww_hash(vec2 p);          // stable 0..1 noise

void main() { /* write gl_FragColor */ }
```

`v_uv` is **desktop space**, so every shader you write is one desktop-wide effect for
free: a circle is one circle, a wipe is one edge, and both carry on into the next
monitor instead of starting over on each screen. `ww_from`/`ww_to` take desktop uv
too and do the right thing for whichever image plane is selected.

A minimal example — `crossfade.frag`:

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

Use `ww_px()` when a shape must keep a constant size in pixels (edges, bands,
thickness); `v_uv` alone is stretched to the desktop's aspect ratio. Use
`ww_local()` only when you deliberately want this output's own 0..1 coordinates.

Upgrading a shader written before desktop coordinates: `v_uv` used to be per output.
Replace `ww_from(v_uv)`/`ww_to(v_uv)` with the same calls (unchanged), and any geometry
you wrote against the old per-output `v_uv` with `ww_local(v_uv)`.

The CPU backend cannot run arbitrary GLSL: asking for a custom shader there fails
with a clear message, while the eight built-ins work identically.

## Backends

| | `gl` | `cpu` |
|---|---|---|
| API | EGL + GLES2 | `wl_shm` + threads |
| Custom shaders | yes | no |
| Transitions | all + custom | 8 built-ins |
| Best for | normal desktops | no-GPU setups, fallback |

`--backend auto` (default) tries GL and falls back to CPU with a warning. `welp
status` reports which one is live and the renderer string.

## Multi-monitor: one desktop, not N screens

A transition is computed in **desktop coordinates**: `v_uv` spans the whole desktop
bounding box, so a circle is one circle and a wipe is one edge, sweeping across the
monitor setup instead of restarting on every screen. The same contract applies to
custom shaders, so anything you write behaves the same way.

### Where the effect starts

`-g/--origin` picks the point radial transitions (circle, ripple) grow from:

```sh
welp set ~/pic.png --transition circle --origin center      # default
welp set ~/pic.png --transition ripple --origin top-left
welp set ~/pic.png --transition circle --origin random      # new point each time
welp set ~/pic.png --transition circle --origin cursor      # pointer position
welp set ~/pic.png --transition circle --origin 400,120      # exact desktop pixel
```

`cursor` asks the compositor (`hyprctl cursorpos` on Hyprland); a background surface
never receives pointer motion itself. Where that is unavailable it falls back to the
centre of the desktop.

### One picture or one per screen

`-p/--plane` chooses how the wallpaper itself is laid out:

| plane | what you get |
|---|---|
| `per-output` (default) | each monitor cover-crops the wallpaper to itself; the transition shape still spans the desktop |
| `desktop` | the wallpaper is one picture over the desktop bounding box, so during slide/zoom the content flows across the bezel with no seam |

```sh
welp set ~/pic.png --plane desktop --transition slide --duration 1200
```

Use `desktop` when you want the monitors to behave exactly like one big screen (and
accept that each monitor then shows only its slice of the picture); `per-output`
keeps each screen looking like a normal single-monitor wallpaper.

- One layer-shell background surface per output, anchored on all edges so it covers the
  output (it deliberately opts out of other layers' exclusive zones).
- **One shared clock**: `set` starts a single timeline; every output derives its
  progress from it. Each output still renders on its own `wl_surface.frame` callback,
  so 60/120/144 Hz displays are paced by the compositor, all showing the same instant.
- **Monitor positions are read from the compositor**, because `wl_output.geometry`
  reports `0,0` on many compositors. Priority order:
  1. the compositor itself, detected from the session:
     `hyprctl -j monitors` (Hyprland), `swaymsg -t get_outputs -r` (sway),
     `niri msg -j outputs` (niri);
  2. `zwlr_output_manager_v1` head positions when the compositor implements it;
  3. `wl_output.geometry`;
  4. left-to-right in output order, as a last resort.

  `welp status` reports which source is in use (`layout=hyprland`, …).
- Outputs are created and removed at runtime (hotplug) and picked up by the daemon. A
  new output immediately gets the current wallpaper and joins the desktop box.
- Rotation/flip are left to the compositor: positions are the logical ones the
  compositor reports, which is the space in which your desktop is laid out.

## Performance notes

Measured on a 2560x1440 output (12-core Ryzen, software backend) and on a real
2560x1440 @144 Hz + 1920x1080 @60 Hz hybrid-GPU setup (GL backend):

| | before | after |
|---|---|---|
| `cpu` fade / wipe / circle / dissolve / blinds @1440p | 56-109 ms/frame | 16-17 ms/frame, i.e. refresh-limited at 60 Hz |
| `cpu` slide / zoom / ripple @1440p | 71-105 ms/frame | 48-71 ms/frame |
| `gl` transition pacing (144 Hz screen) | - | 722 frames / 5 s, median 6.9 ms, p99 7.3 ms |
| `gl` transition pacing (60 Hz screen) | - | 302 frames / 5 s, median 16.7 ms |

- Images are decoded once and uploaded once; textures and compiled shader programs
  are cached (custom shaders cache by source hash, which is what makes hot reload
  work).
- A wallpaper is decoded *before* its transition clock starts, so a slow decode never
  shows up as a jump mid-animation (an 8.5 MB PNG takes ~350 ms to decode; it used to
  be spent after 0 % of the transition had already elapsed).
- Presets that only mix pixels (fade, wipe, circle, dissolve, blinds) read source
  pixels directly instead of sampling bilinearly, and the CPU loop advances desktop
  coordinates by addition rather than dividing per pixel. That is where the 3.5-7x
  comes from; the resampling presets (slide, zoom, ripple) get about 1.5x from
  fixed-point bilinear weights.
- A static wallpaper is drawn exactly one time and the loop then sleeps. There is no
  timer, no redraw, no per-frame allocation.
- Frame pacing comes from the compositor's frame callbacks. A 50 ms watchdog only
  kicks in if callbacks stop arriving (for example when the surface is fully covered).
- The CPU backend pre-scales each wallpaper once per geometry (output size, or the
desktop size for the `desktop` plane), then blends rows across all cores with no
  intermediate buffers.
- CPU transitions are byte-identical whether rows are split across threads or not
  (unit-tested).

## Debugging

`WELP_DUMP_FRAMES=<dir>` makes the daemon write a PNG for each 25% step of every
transition (`<output>-p000.png` … `<output>-p100.png`). Useful for shader authoring
and for checking that what you see is what the renderer produced. It costs one
readback per step and nothing at all when unset.

`WELP_FRAME_LOG=<file>` appends one line per painted frame (`output`, monotonic
nanoseconds, eased progress). Diffing timestamps is how the pacing numbers above were
measured; it is also the quickest way to check for jank on a new compositor.

`--verbose` logs output creation, configuration changes, layout recomputation and the
IPC socket path.

## Limitations

- No Vulkan backend. Custom shaders are GLSL/GLES2, and a Vulkan path would need
  runtime SPIR-V compilation, which is far heavier than the whole daemon.
- Wayland only; X11 is not supported.
- The wallpaper is not persisted: after a restart, pass `--wallpaper` or use the
  systemd unit below.
- No video/GIF wallpapers, no fit modes other than cover.
- `--origin cursor` needs a compositor that can report the pointer position;
  otherwise the transition starts from the desktop centre.
- Monitor layout is re-read when the compositor reports an output change; if you
  rearrange monitors in a way that generates no Wayland event, restart the daemon.

## systemd user service

```sh
mkdir -p ~/.config/systemd/user
cp contrib/welp.service ~/.config/systemd/user/
# edit the wallpaper path inside the unit
systemctl --user enable --now welp.service
```

## License

MIT
