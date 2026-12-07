# Measurements

Numbers from a 2560x1440 reference frame (12-core Ryzen, headless sway at 60 Hz for
per-frame cost) plus a real 2560x1440 @ 144 Hz + 1920x1080 @ 60 Hz Hyprland setup for
pacing. Treat them as orders of magnitude, not a benchmark suite.

## Rendering

| | `cpu` | `gl` | `vulkan` |
|---|---|---|---|
| CPU spent per 1440p frame | 99 ms (≈7 cores busy) | 67 µs | 79 µs |
| 5 s transition on 144 Hz | 48-71 ms/frame | 722 frames, median 6.94 ms, p99 7.11 ms | 725 frames, median 6.94 ms, p99 7.13 ms |
| 5 s transition on 60 Hz | 16-17 ms/frame (capped) | 303 frames, median 16.66 ms, p99 16.81 ms | 303 frames, median 16.67 ms, p99 16.83 ms |

The GPU backends are ahead in wall time because they spend ~70-80 µs of CPU on a
frame, not because they beat the CPU one on single-core work: the software path needs
99 ms of CPU per 1440p frame, which it splits across cores to land at 16-17 ms when
the compositor is at 60 Hz, and cannot at 144 Hz for the resampling presets (slide,
zoom, ripple keep 48-71 ms). Both GPU backends sit exactly on the refresh rate of every
output with a p99 under one frame.

Vulkan cost what it costs deliberately: the first version spent 146 µs/frame against
GL's 114, because it re-recorded a command buffer, rewrote descriptors and hashed the
shader source every frame. Recording stopped being per-frame work (cached command
buffers + a parameter block read through a dynamic offset), descriptor writes only
happen when the wallpaper pair changes, the pipeline is cached per shader, and
viewport/scissor are baked into the pipeline. That is 146 → 79 µs; GL's 67 µs is the
floor here, and the remaining 12 µs is RADV's submit+present against EGL's leaner swap
path. A single fullscreen quad has nothing else left to win: the GPU work is
byte-for-byte the same shader on both backends.

The two GPU backends draw the same thing: one fullscreen triangle, the two wallpapers
as combined image samplers, and the transition's scalars in an 88-byte block. On
Vulkan that block lives in host-visible memory and the command buffer reads it through
a dynamic offset, so a frame writes 88 bytes and submits a command buffer that was
recorded once.

## Changing the wallpaper

Wall time of `welp set`, two outputs (2560x1440 + 1920x1080), 5.7K JPEG:

| | `cpu` | `gl` | `vulkan` |
|---|---|---|---|
| image already used by the daemon | 7 ms | 7 ms | 7 ms |
| image never decoded before | ~352 ms | ~195 ms | ~215 ms |
| a transition the backend has not run yet | — | +0 ms | +80 ms (shaderc + pipeline) |

A wallpaper is decoded *before* its transition clock starts, so a slow decode never
shows up as a jump mid-animation (it used to be spent after 0 % of the transition had
already elapsed). The client waits for that work, which is why the fresh-image row is
hundreds of milliseconds: it is decode time, not IPC.

Decoding was the slowest part of a change and is worth knowing about if you profile
this: for a 5k greyscale PNG, `DynamicImage::to_rgba8` alone cost 220 ms — more than
the PNG decode — because it converts through the crate's generic per-pixel path. The
8-bit formats a wallpaper actually arrives in now expand through a tight loop, and GL
converts straight into its bottom-up texture order instead of copying a flipped
80 MB buffer afterwards. Same pixels, 350 → 130 ms on that file.

## How these numbers were produced

- `WELP_FRAME_LOG=<file>` appends `output`, monotonic nanoseconds, eased progress and
  microseconds inside the backend's paint call for every painted frame. The pacing
  figures are diffs of those timestamps; the per-frame CPU cost is that last column.
- `/proc/<pid>/stat` (`utime+stime`) around a run for total CPU.
- `welp set` wall time for latency, the same command repeated on a copy of the file to
  separate "first decode" from "already cached".
- `WELP_DUMP_FRAMES=<dir>` writes `<output>-p000.png` … `<output>-p100.png` for each
  transition. Comparing those across backends is how the "same picture" claims were
  checked: GL and Vulkan agree to ~0.02 % mean error at the endpoints, and the
  mid-transition difference is one frame of progress on a feathered edge. Stitching the
  per-output frames back into a desktop-sized canvas is how the multi-monitor
  behaviour is verified — a sweep has to land at the same screen column in both image
  planes.

## What stays cheap

- Images are decoded once and uploaded once; textures and compiled shader programs are
  cached (custom shaders cache by source hash, which is what makes hot reload work).
- Presets that only mix pixels (fade, wipe, circle, dissolve, blinds) read source
  pixels directly instead of sampling bilinearly, and the CPU loop advances desktop
  coordinates by addition rather than dividing per pixel. That is where the 3.5-7x
  comes from; the resampling presets (slide, zoom, ripple) get about 1.5x from
  fixed-point bilinear weights.
- A static wallpaper is drawn exactly one time and the loop then sleeps. There is no
  timer, no redraw, no per-frame allocation: 0 CPU ticks over 3 seconds on a 3-output
  desktop.
- Frame pacing comes from the compositor's frame callbacks. A 50 ms watchdog only kicks
  in if callbacks stop arriving (for example when the surface is fully covered).
- The CPU backend pre-scales each wallpaper once per geometry (output size, or the
  desktop size for the `desktop` plane), then blends rows across all cores with no
  intermediate buffers.
- CPU transitions are byte-identical whether rows are split across threads or not
  (unit-tested).
