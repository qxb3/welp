<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/logo-dark.svg">
  <img src="docs/logo.svg" alt="welp" width="72" height="72">
</picture>

# welp

A very cool Wayland wallpaper daemon.

[![eight transitions sweeping a two-monitor desktop](docs/demo.webp)](docs/demo.mp4)

Two 960×540 headless outputs side by side (the thin dark line is the 12 px gap in the
layout), `--plane desktop`, one shared clock: `fade`, `wipe`, `slide`, `circle`,
`dissolve`, `ripple`, `zoom`, `blinds`. Each sweep is one desktop-wide animation that
spans both screens rather than restarting on the second one.
[Full 60 fps recording](docs/demo.mp4).

- **One transition, one desktop.** Every preset — and every shader you write — works in
  *desktop* coordinates, so a circle is a single circle centred on the desk and a wipe
  is a single edge that carries on into the next monitor instead of restarting per
  screen. One shared clock keeps a 60 Hz and a 144 Hz display on the same instant.
- **Two GPU backends and a software one.** `gl` (EGL + GLES2) and `vulkan` run custom
  GLSL; `cpu` needs nothing but `wl_shm`. `auto` tries GL and falls back cleanly. Vulkan
  is a cargo feature, on by default; without it the binary has no `ash` or `shaderc`
  dependency at all.
- **Eight transitions** on every backend: `fade wipe slide circle dissolve ripple zoom
  blinds`, plus any `.frag` file you drop in the shader directory.
- **Idle means idle.** With no transition running the daemon blocks in `poll(2)` with no
  timers: 0 CPU ticks over 3 seconds on a 3-output desktop.
- **Small.** No async runtime, no toolkit, no config file. ~7.4k lines of Rust
  (tests included) plus shaders.

## Requirements

- A Wayland compositor with `zwlr_layer_shell_v1` (sway, Hyprland, river, niri, …)
- GL backend: EGL + OpenGL ES 2 (`libEGL.so.1`, `libGLESv2.so.2`)
- Vulkan backend: `libvulkan.so.1` at runtime, plus a GLSL compiler — see below
- CPU backend: just `wl_shm`
- Link-time: `libwayland-client`, `libwayland-egl`, `libffi`

### The Vulkan backend's GLSL compiler

`shaderc` compiles shaders at runtime, and it comes one of two ways:

| build | what you get | needs |
|---|---|---|
| default (`--features vulkan`) | links the distro's `shaderc`, so `libshaderc_shared`, `libglslang` and `libSPIRV-Tools` are runtime dependencies | `shaderc` installed at build time |
| `--features vendored-shaderc` | compiles the copy bundled in the crate into the binary; nothing shaderc-shaped at runtime | `cmake`, `python3`, a C++ toolchain |

The vendored build is what the release tarballs use, because glslang's soname moves
between distro releases and a linked binary then only runs on the machine that built it.
Distro packagers normally want the opposite: link the distro's `shaderc` and declare the
dependency.

## Build

```sh
cargo build --release                              # GL + CPU + Vulkan
cargo build --release --no-default-features        # GL + CPU only: no C++, no shaderc
cargo build --release --features vendored-shaderc  # self-contained, for redistribution
sudo install -m755 target/release/welp /usr/local/bin/welp
sudo install -Dm644 contrib/welp.1 /usr/local/share/man/man1/welp.1
```

`cargo install welp` works too and puts the binary in `~/.cargo/bin`.

> Build note: if your environment exports `CFLAGS` containing `-flto=auto`
> (some distro makepkg defaults do), the bundled zstd C build can fail at
> link time with undefined `ZSTD_*` symbols under `rust-lld`. Drop
> `-flto=auto` from `CFLAGS` for the `welp` build (the AUR package does this
> via `options=(!lto)`), or build with `--no-default-features` if you don't
> need the Vulkan backend.

Installing `contrib/welp.1` gives you `man welp`; it covers the commands, options,
planes, origins, transitions and easings.

### Released tarballs

Every tagged release carries four, named `welp-<version>-linux-x86_64.tar.gz`,
`...-aarch64.tar.gz`, `...-x86_64-musl.tar.gz` and `...-aarch64-musl.tar.gz`. Each unpacks
to a `/usr`-shaped tree: `bin/welp`, `share/man/man1/welp.1`, `share/systemd/user/`.

The plain tarballs are glibc builds. The `-musl` ones are dynamically linked against
musl, so they are for Alpine and other musl distros, and want `wayland`, `libffi` and
`libstdc++` from the distro. All four compile shaderc in, so none of them need the
`shaderc` or `glslang` libraries at runtime.

On Arch, `welp` is in the AUR (`yay -S welp`) and builds against the distro's `shaderc`.

## Quick start

```sh
welp daemon --wallpaper ~/pictures/mountains.png &   # start
welp set ~/pictures/city.png --transition wipe        # change, animated
welp status                                           # backend, outputs, settings
welp stop
```

To start it with your session, see [systemd user service](#systemd-user-service).

## Commands

| command | what it does |
|---|---|
| `welp daemon [OPTIONS]` | run the daemon |
| `welp set <IMAGE> [OPTIONS]` | change the wallpaper with a transition |
| `welp list-transitions` | list built-in and user shader transitions |
| `welp status` | backend, outputs, current transition, layout source |
| `welp ping` | is the daemon alive? |
| `welp stop` | shut the daemon down |

Daemon options: `-b/--backend auto|gl|vulkan|cpu`, `-t/--transition`, `-d/--duration <ms>`,
`-e/--easing`, `-p/--plane per-output|desktop`, `-g/--origin <WHERE>`,
`-w/--wallpaper <IMAGE>`, `-v/--verbose`.

`set` options: `-o/--output <NAME>` (repeatable, defaults to all outputs),
`-t/--transition`, `-d/--duration`, `-e/--easing`, `-p/--plane`, `-g/--origin`.

With `--output` only that monitor changes and the others keep what they have:

```sh
welp set ~/pictures/a.png --output DP-1 --transition slide
welp set ~/pictures/b.png --output HDMI-A-1 --transition slide
```

## Transitions

| name | what it does |
|---|---|
| `fade` | crossfade |
| `wipe` | one edge sweeps left to right |
| `slide` | the picture scrolls out to the left and the next one follows it in |
| `circle` | radial reveal from the origin |
| `dissolve` | noise dissolve |
| `ripple` | radial wave, then a reveal behind it |
| `zoom` | the old picture pushes towards the viewer, the new one settles from 1.15x |
| `blinds` | alternating horizontal bands open |

Easings: `linear in-quad out-quad in-out-quad in-cubic out-cubic in-out-cubic in-sine
out-sine in-out-sine in-expo out-expo in-out-expo out-back` (default `in-out-cubic`).

Durations are milliseconds, clamped to 60 s (default 800 ms). Changing the wallpaper
while a transition runs starts a new transition from the last requested image.

## Multi-monitor

### One picture or one per screen

`-p/--plane` chooses how the wallpaper itself is laid out:

| plane | what you get |
|---|---|
| `per-output` (default) | each monitor cover-crops the wallpaper to itself; transitions still sweep the desktop, so a slide crosses the bezel, and every monitor takes its turn at the same moment as with one picture |
| `desktop` | the wallpaper is one picture over the desktop bounding box, so during slide/zoom the content flows across the bezel with no seam |

```sh
welp set ~/pic.png --plane desktop --transition slide --duration 1200
```

Use `desktop` when you want the monitors to behave exactly like one big screen (and
accept that each monitor then shows only its slice of the picture); `per-output` keeps
each screen looking like a normal single-monitor wallpaper.

### Where the effect starts

`-g/--origin` picks the point radial transitions (circle, ripple) grow from:

```sh
welp set ~/pic.png --transition circle --origin center      # default
welp set ~/pic.png --transition ripple --origin top-left
welp set ~/pic.png --transition circle --origin random      # new point each time
welp set ~/pic.png --transition circle --origin cursor      # pointer position
welp set ~/pic.png --transition circle --origin 400,120     # exact desktop pixel
```

`cursor` asks the compositor (`hyprctl cursorpos` on Hyprland); a background surface
never receives pointer motion itself. Where that is unavailable it falls back to the
centre of the desktop.

### How it stays in sync

- One layer-shell background surface per output, anchored on all edges so it covers the
  output (it deliberately opts out of other layers' exclusive zones).
- **One shared clock**: `set` starts a single timeline and every output derives its
  progress from it. Each output still renders on its own `wl_surface.frame` callback, so
  60/120/144 Hz displays are paced by the compositor while showing the same instant.
- **Monitor positions are read from the compositor**, because `wl_output.geometry`
  reports `0,0` on many compositors. Priority order: the compositor itself, detected
  from the session (`hyprctl -j monitors`, `swaymsg -t get_outputs -r`,
  `niri msg -j outputs`); `zwlr_output_manager_v1` head positions; `wl_output.geometry`;
  then left-to-right in output order as a last resort. `welp status` reports which one
  is in use (`layout=hyprland`, …).
- Outputs are created and removed at runtime (hotplug). A new output immediately gets
  the current wallpaper and joins the desktop box.
- Rotation and flip are left to the compositor: positions are the logical ones it
  reports, which is the space your desktop is laid out in.

## Backends

| | `gl` | `vulkan` | `cpu` |
|---|---|---|---|
| API | EGL + GLES2 | Vulkan 1.1 (ash) | `wl_shm` + threads |
| Shaders | GLSL ES 1.00 | GLSL ES 1.00, compiled to SPIR-V | none |
| Custom shaders | yes | yes, if they compile as SPIR-V | no |
| Transitions | all + custom | all + custom | 8 built-ins |
| Best for | normal desktops | Vulkan-only setups | no-GPU setups, fallback |

`--backend auto` (default) tries GL and falls back to CPU with a warning; Vulkan is
opt-in with `--backend vulkan`. `welp status` reports which one is live and the renderer
string (e.g. `Vulkan / AMD Radeon RX 6600 XT (RADV NAVI23)`).

## Animated wallpapers (GIF & video)

`welp set clip.gif` and `welp set clip.mp4` (also `.mov`/`.webm`/`.m4v`/`.mkv`) just work:
the file loops as your wallpaper on every backend, transitions into and out of it show
the frame that is current at that instant, and per-output sets animate only that output.
`welp status` reports `animated=<file>` while one is running.

- **GIF** decodes natively. Small GIFs are held decoded in memory; past ~256 MB of
  decoded frames the decoder streams instead, re-reading per loop.
- **Video** needs `ffmpeg` and `ffprobe` on `PATH` at runtime (on Arch: the `ffmpeg`
  package). Frames are decoded by a child `ffmpeg` process into a pipe; without it,
  `welp set clip.mp4` fails with that message and the current wallpaper stays up.
- **Pre-rendered `.wvid`** (recommended for loops you play for hours): `welp render
  clip.mp4 -o clip.wvid` transcodes once into a tile-delta NV12 container (only
  changed 64×64 tiles are stored, zstd-compressed; the reconstruction is within
  4/255 per byte of the source by default, and `--lossless` makes it
  bit-identical at a larger file size). Playback then runs with **no
  ffmpeg process at all** — measured on a 4K60 clip at 1440p, total CPU drops from
  ~1.2 cores (live decode) to ~0.15–0.2 cores, and mostly-static loops drop to
  effectively idle (frames with no changed tiles are skipped without painting).
- **Frame-rate caps** in `~/.config/welp/config.yaml` (XDG config dir; the daemon
  reloads it on every `set`/`status`). Two independent caps — animation playback
  and transition repainting — each global and per-monitor:

  ```yaml
  fps: 30                # GIF/MP4/.wvid presentation cap
  transition_fps: 60     # transition repaint cap
  outputs:
    DP-1:
      fps: 30
      transition_fps: 120
  ```

  Resolution order per cap: per-output → global → the monitor's refresh rate →
  60. Nothing set means animations and transitions run at each monitor's
  refresh rate; caps below the source rate drop frames (and the decoder
  backpressures, so capped playback also saves the decode CPU). Lowering
  `transition_fps` steps the mask at that rate instead of every vsync.

  Per-output values may also be the token `hz`, `@hz`, or `@refresh_rate`
  (quote the `@` forms in YAML): "this monitor's refresh rate" — explicitly
  exempting that display from a global cap without hardcoding its rate.
  Tokens are only meaningful per-output; at the top level they're dropped
  with a warning. Plain numbers as strings (`"144"`, `"@144"`, `"144hz"`)
  work too.

- Per frame, backends re-upload pixels into the *existing* texture (no allocation
  churn) and the daemon wakes only on frame boundaries. Video decodes on a helper
  thread (VAAPI hardware decode where available, software fallback) scaled to your
  desktop size and travels as NV12 — 62% fewer bytes than RGBA — with YUV→RGB
  conversion in the GPU shader/sampler. A decoder slower than realtime (4K60
  software h264 manages ~40% here) drops frames and plays at decode pace instead of
  wedging the daemon. Measured in the headless harness at 720p×2 outputs:
  ~0.1 ms/paint on GL vs ~3.3 ms on CPU — and a still wallpaper still costs zero
  wakeups and zero CPU ticks, exactly as before.
- A single-frame GIF is treated as a still.

## Custom shaders

Put `<name>.frag` in `$XDG_CONFIG_HOME/welp/shaders` (or `$WELP_SHADERS`) and use it like
a built-in. Shaders compile lazily and cache by source hash, so editing the file and
running `welp set` again is the whole workflow; a broken shader is reported by
`welp set` and never breaks the running wallpaper.

```glsl
void main() {
    gl_FragColor = mix(ww_from(v_uv), ww_to(v_uv), u_progress);
}
```

`v_uv` spans the whole desktop, and `ww_from`/`ww_to`/`ww_picture`/`ww_sweep` are there
so a shader that moves the picture behaves the same on every monitor. The full contract,
the conventions the built-ins follow, and worked examples are in
[docs/shaders.md](docs/shaders.md).

## Docs

- [Writing transitions](docs/shaders.md) — the shader contract and examples
- [Measurements](docs/performance.md) — per-frame cost, pacing, `set` latency, method
- [.wvid format](docs/wvid.md) — byte layout of the pre-rendered loop container

## Debugging

`WELP_DUMP_FRAMES=<dir>` writes a PNG for each 25 % step of every transition
(`<output>-p000.png` … `<output>-p100.png`). Useful for shader authoring and for
checking that what you see is what the renderer produced; it costs one readback per
step and nothing when unset.

`WELP_FRAME_LOG=<file>` appends one line per painted frame (`output`, monotonic
nanoseconds, eased progress, microseconds spent inside the backend's paint call) — the
quickest way to spot jank on a new compositor.

`--verbose` logs output creation, configuration changes, layout recomputation and the
IPC socket path.

## Limitations

- Wayland only; X11 is not supported.
- The Vulkan backend compiles a shader the first time it is used: the first `set` with a
  new transition costs ~80 ms (shaderc + pipeline creation), later ones ~7 ms. Shader
  modules and pipelines are cached, so switching back is free.
- Custom shaders written against GLES2-only builtins (`gl_FragData`, `textureCube`, …)
  can compile for GL and not for Vulkan; the Vulkan backend reports the compiler error
  instead of drawing nothing.
- The wallpaper is not persisted: after a restart, pass `--wallpaper` or use the systemd
  unit below.
- No fit modes other than cover (animated GIF/video included — see below).
- `--origin cursor` needs a compositor that can report the pointer position; otherwise
  the transition starts from the desktop centre.
- Monitor layout is re-read when the compositor reports an output change; if you
  rearrange monitors in a way that generates no Wayland event, restart the daemon.

## systemd user service

```sh
mkdir -p ~/.config/systemd/user
cp contrib/welp.service ~/.config/systemd/user/
# edit the wallpaper path inside the unit
systemctl --user enable --now welp.service
```

## Contributing

```sh
cargo test                        # presets, planes, layout parsers, IPC
cargo clippy --all-targets
```

The eight presets exist twice — GLSL in `shaders/` and scalar code in
`src/transition/mod.rs` — so a change to one is expected to come with the matching change
to the other. The tests pin the CPU reference (`endpoints_are_exact_for_every_preset`,
`stitched_outputs_match_a_single_desktop_render`), pin every shared numeric parameter to
the literal in its `.frag` file (`shared_parameters_match_shader_literals`), check
mid-transition convergence (`mid_transition_converges_monotonically_for_every_preset`),
compile every built-in to SPIR-V for the Vulkan backend, and check that the parameter
block matches the shader source. CPU↔GPU pixel parity at intermediate progress is
asserted headlessly (`gpu_frames_match_cpu_reference_at_intermediate_progress` renders
every preset at p=0.25/0.5/0.75 through the production GL draw path on a surfaceless
EGL context and compares against the CPU reference within a few LSB; it skips when no
surfaceless Mesa context is available). Layout parsing is tested against the
captured compositor output in `tests/fixtures/`.

`cargo test --no-default-features` runs the suite without Vulkan (69 of the 72 tests),
and `tests/e2e-headless.sh` exercises animated wallpapers end to end against a headless
sway (also a CI job).

## Versioning

`welp` follows [Semantic Versioning](https://semver.org/spec/v2.0.0.html), tagged
`vMAJOR.MINOR.PATCH`.

- **Major** — something already in use breaks: a command or flag that scripts call, the
  IPC line protocol in `$XDG_RUNTIME_DIR/welp-*.sock`, a `WELP_*` variable, the unit
  name, or the shader contract (`v_uv`, the `ww_*` helpers, what `u_progress` means) in a
  way that changes what an existing `.frag` draws.
- **Minor** — additive: a transition, a flag, an easing, a helper in the shader preamble.
  Existing shaders, scripts and unit files keep working.
- **Patch** — fixes, performance, docs.

A transition that looks different is still a patch as long as the contract holds:
mid-transition pixels are not an interface, the endpoints are (and they are tested).
The 0.x line was the exception — 0.1.0 was the first build worth publishing, and 1.0.0
froze the shader contract and the IPC protocol.

Release notes are a flat list of the release's commits, one per line, oldest first, as
`@author subject`.

## License

MIT — see [LICENSE](LICENSE).
