# The `.wvid` container format

`.wvid` is welp's pre-rendered loop format, produced offline by
`welp render <video/gif> -o out.wvid` and played back with no ffmpeg
process at runtime. This document is the complete on-disk specification
(format **version 2**) — enough to write an independent reader, e.g. to
extract a thumbnail without welp.

The design in one paragraph: frames are NV12 at display size, each frame
is stored only as the set of 64×64 tiles that *meaningfully* changed since
the last stored reconstruction, each tile compressed independently with
zstd. Playback reconstructs frames by applying those tile deltas in order.
Mostly-static loops therefore store (and decompress, and upload) almost
nothing per frame.

Conventions: **all integers are little-endian**; all offsets are absolute
byte offsets from the start of the file. Frames are indexed from 0.

## File layout

```
+------------------------------+
| Header (64 bytes)            |
+------------------------------+
| Frame 0 payload              |
| Frame 1 payload              |
| ...                          |
| Frame N-1 payload            |
+------------------------------+
| Index (N × 12 bytes)         |
+------------------------------+
```

Frame payloads are written sequentially starting at byte 64, in frame
order. The index is appended after the last payload; the header is patched
at the end of rendering with the final frame count and index offset, so a
reader must read the header and index first, then seek to payloads.

## Header (64 bytes)

| Offset | Size | Type    | Meaning |
|-------:|-----:|---------|---------|
| 0      | 8    | chars   | Magic: `WELPNV12` |
| 8      | 4    | u32     | Format version. Currently **2**; readers must reject anything else. |
| 12     | 4    | u32     | Frame width in pixels. Must be even. |
| 16     | 4    | u32     | Frame height in pixels. Must be even. |
| 20     | 4    | u32     | Always `1_000_000` in v2 files (see timing note below). |
| 24     | 4    | u32     | Frame duration in **microseconds**, capped at `u32::MAX`. This is the authoritative timing field (see below). |
| 28     | 4    | u32     | Tile size in pixels. Writer always uses 64. |
| 32     | 4    | u32     | Frame count. |
| 36     | 1    | u8      | Colour flags: bit 0 = BT.709 matrix (else BT.601), bit 1 = full range (else limited). Other bits reserved, written as 0. |
| 37     | 3    | bytes   | Reserved. Written as 0; readers ignore. |
| 40     | 8    | u64     | Index offset (absolute). `0` means 64 (legacy fallback in the reference reader). |
| 48     | 16   | bytes   | Reserved. Written as 0; readers ignore. |

Timing: v2 files have a **constant** frame rate. The writer stores
`fps_num = 1_000_000` at offset 20 and the frame duration in microseconds
at offset 24, i.e. readers should compute
`frame_duration = Duration::from_micros(field24)` and ignore field 20
(that field exists so the header shape doesn't have to change if a future
version stores a rational rate). A file with `frame_count <= 1` is a
still: reference players treat its frame duration as one day so it never
needs repainting.

Validation the reference reader performs: magic must match, version must
be 2, width/height/frame_count/tile must be non-zero. Truncated reads,
zstd errors, and decompressed tile-size mismatches are hard errors.

## Index

`frame_count` entries of 12 bytes each at `index_offset`:

| Offset | Size | Type | Meaning |
|-------:|-----:|------|---------|
| +0     | 8    | u64  | Absolute offset of this frame's payload. |
| +8     | 4    | u32  | Payload length in bytes. |

## Frame payload

```
+------------------------------+
| Dirty-tile bitmap            |
+------------------------------+
| For each set bit, in raster  |
| order:                       |
|   u32 compressed length      |
|   zstd frame bytes           |
+------------------------------+
```

- `tiles_x = ceil(width / tile)`, `tiles_y = ceil(height / tile)`.
- Bitmap length is `ceil(tiles_x * tiles_y / 8)` bytes. Tile `t`
  (raster order: `t = ty * tiles_x + tx`) is bit `t % 8` of byte `t / 8`
  (LSB-first). A set bit means "this tile's new pixels are stored in this
  payload"; a clear bit means "keep whatever the previous reconstructed
  frame had here".
- After the bitmap, dirty tiles appear in raster order. Each is a u32
  little-endian compressed length followed by exactly that many bytes of a
  standard, independently-decodable **zstd frame** (the reference writer
  uses `zstd::bulk::compress(data, 3)`; level and encoder are not recorded
  — any valid zstd frame is legal). There is no padding or alignment.

A payload with an all-zero bitmap is exactly the bitmap bytes long and
means "identical to the previous frame".

## Tile geometry and raw layout

Tile `(tx, ty)` covers pixels `x ∈ [tx*tile, min((tx+1)*tile, width))`,
`y ∈ [ty*tile, min((ty+1)*tile, height))` — edge tiles are clipped.
With `tw × th` the clipped size, the decompressed tile is
`tw*th*3/2` bytes, packed as:

1. **Luma**: `th` rows of `tw` bytes, top-to-bottom, taken from the frame's
   Y plane (row stride = full frame width).
2. **Chroma**: `th/2` rows of `tw` bytes, top-to-bottom, taken from the
   frame's interleaved UV plane (pixel pairs `U,V,U,V…`, row stride =
   full frame width in bytes, starting at frame offset `width*height`).

Because frame dimensions are even and the tile size is even, `tw` and
`th` are always even, so the 2×2 chroma subsampling aligns to whole
texels everywhere including edges.

## Reconstruction semantics

Decoding is stateful and sequential. The decoder keeps a current NV12
frame buffer, initially all zero bytes.

- To show frame `i`: reset the buffer to zeros if `i` is before the
  current position, then apply payloads `0..=i` in order (or continue
  from the current position if `i` is ahead). Applying a payload means:
  for each set bitmap bit, decompress that tile and scatter it into the
  buffer at the tile's position.
- Frame 0 is therefore self-contained *given the zero initial canvas*:
  tiles omitted from frame 0's payload are black (or, in NV12 terms,
  Y=U=V=0). A correct frame-0 reconstruction must start from zeros.
- Playback loops by index modulo `frame_count` (sequence numbers keep
  counting up across loops in welp's player; the format only defines the
  within-file order).

**Encoder model** (what "changed" means when writing): the encoder keeps
a *stored reconstruction* canvas, initially zeros, and compares each
source tile against the same tile in that canvas — not against the
previous source frame. A tile is stored iff any of

- mean absolute byte difference `> 1.5`, **or**
- more than 1% of its bytes differ by more than 16, **or**
- more than 0.1% of its bytes differ by more than 32, **or**
- more than 0.02% of its bytes differ by more than 20, **or**
- any single byte differs by more than 48.

(The last three tests catch small features a few pixels wide — a petal
crossing a tile edge, a snow speck on a dark sky — which are too few
bytes for the first two tests but would otherwise linger as stale
streak ghosts.)

Stored tiles are then scattered into the stored canvas, so slow motion
accumulates until it crosses the threshold and is stored as one update;
sub-threshold changes are permanently dropped (the format is lossy in
exactly this respect, by design). Resulting artifacts: slowly-moving
fine detail may step or freeze until it accumulates enough difference,
and per-frame encoder noise below the thresholds never reaches disk.

## Colour

Frames are NV12 (Y plane + interleaved UV plane). Interpretation is
entirely described by the header flags byte: matrix (BT.601 vs BT.709)
and range (limited vs full). At render time these come from the source
stream's ffprobe metadata (`color_space`/`color_range`): explicit
`bt709`/`bt601`/`smpte170m`/`bt470bg`/`fcc` win; unspecified defaults to
BT.709 at height ≥ 720, BT.601 below; full range only when the source
says `pc`.

Reference conversion to RGBA (used by welp's CPU backend; GPU backends
perform the equivalent in-shader or in the sampler):

```
yo = full ? 0.0 : 16/255        ys = full ? 1.0 : 255/219
cs = full ? 1.0 : 255/224
yy = (Y/255 − yo) * ys
u  = (U/255 − 0.5) * cs         v = (V/255 − 0.5) * cs
BT.601:  R = yy + 1.596v        G = yy − 0.813v − 0.392u    B = yy + 2.018u
BT.709:  R = yy + 1.5748v       G = yy − 0.187324u − 0.468124v   B = yy + 1.8556u
(clamp each channel to 0..1; alpha = 255)
```

## Writing a valid file (what `welp render` does)

1. Probe the input (ffprobe): source dimensions, average frame rate,
   colour space/range. Compute output dimensions: scale the source by
   `--scale` (default 1.0, must be in (0, 1]), fit within that box
   preserving aspect, never upscale, then round **down** to even.
2. Decode the input to raw NV12 at the output size via ffmpeg
   (`-map 0:v:0 -an`, scale filter; VAAPI hardware decode is attempted
   first where available, software fallback otherwise). No
   `-stream_loop`: rendering reads the input exactly once.
3. For each frame in decode order, encode a payload per the rules above
   (stored canvas starts zeroed), append it to the file, remember
   `(offset, len)` in the index.
4. Append the index, then patch `index_offset` (offset 40) and
   `frame_count` (offset 32) in the header.

If a decode attempt produces zero frames it is discarded (file truncated
back to the header) and the next attempt is tried; if every attempt
produces nothing, rendering fails.

## Extracting a thumbnail externally

Frame 0 needs no chain: zero-fill an NV12 buffer, apply frame 0's payload
(Section "Frame payload"), convert with the header flags, write a PNG.
For frame *N*, apply payloads `0..=N` in order. In pseudocode:

```
read header (64B), index_offset, index
cur = bytes(width*height*3//2)
for f in 0..=target:
    payload = read(index[f].offset, index[f].len)
    bitmap, body = payload[:bitmap_len], payload[bitmap_len:]
    for each set tile bit in raster order:
        clen = u32(body); raw = zstd_decompress(body[4:4+clen])
        scatter raw tile into cur at (tx*tile, ty*tile)
convert cur from NV12 with header flags → RGB image
```

Only a zstd decoder is required beyond the format itself; each tile is an
independent standard zstd frame.

## Limitations and non-goals

- One video stream, no audio, constant frame rate, even dimensions only.
- No random access: frame *N* requires replaying deltas from frame 0
  (cheap in practice — unchanged frames are bitmap-only — but O(N) in
  payload reads).
- No checksums: corruption is detected only via zstd frame integrity and
  decompressed-size mismatch.
- Lossy in two ways: source encode quality, and the dirty-tile threshold
  (sub-threshold motion is dropped until it accumulates).
- Version 2 is the only defined version. Reserved header bytes and
  unknown flag bits must be written as zero and are ignored by readers,
  which is where a future version would grow first.
