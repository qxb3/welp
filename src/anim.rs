//! Animated wallpapers: GIF and video frame sources.
//!
//! A still wallpaper is decoded once and uploaded once; an animated one
//! produces a new [`Image`] whenever the animation clock crosses a frame
//! boundary. The daemon owns one [`Animation`] per animated path (started
//! when the path is first set) and pushes each new frame into the painter
//! with `Painter::set_live_frame`; the paint paths themselves are unchanged.
//!
//! * **GIF** decodes natively through the `image` crate (which composites
//!   disposal correctly and yields full-canvas frames). Small GIFs are
//!   preloaded whole; past a decoded-size cap the source switches to
//!   streaming (sequential re-decode per loop) so a huge GIF cannot eat the
//!   daemon's memory. A single-frame GIF is not animated — `open` returns
//!   `None` and the still path loads it as a picture.
//! * **Video** (mp4/mov/webm/…) has no pure-Rust decoder worth having, so it
//!   shells out to `ffmpeg` — probed with `ffprobe` for size/fps, decoded to
//!   raw RGBA on a pipe, one sequential stream, restarted at loop points.
//!   Both tools must be on `PATH`; `open` fails with that message otherwise,
//!   which `welp set` reports like any other bad wallpaper.

use std::io::{BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use image::AnimationDecoder;

use crate::imageutil::Image;

/// Decoded-size cap for preloading a GIF whole (1920×1080×4 B ≈ 8 MB a frame,
/// so this is roughly two dozen full-HD frames before streaming kicks in).
const GIF_PRELOAD_CAP: u64 = 256 * 1024 * 1024;

/// Extensions treated as animated. Detection is by extension; an undecodable
/// file fails at `open` with the decoder's error, like a corrupt still.
pub fn is_animated(path: &Path) -> bool {
    match path.extension().and_then(|e| e.to_str()) {
        Some(ext) => {
            let ext = ext.to_ascii_lowercase();
            matches!(ext.as_str(), "gif" | "mp4" | "mov" | "m4v" | "webm" | "mkv")
        }
        None => false,
    }
}

/// Fit `w`×`h` inside `target` preserving aspect, never upscaling.
/// `None` target (or already fitting) returns the size unchanged.
fn fit_dims(w: u32, h: u32, target: Option<(u32, u32)>) -> (u32, u32) {
    let Some((tw, th)) = target else { return (w, h) };
    if w <= tw && h <= th {
        return (w, h);
    }
    let scale = (tw as f64 / w as f64).min(th as f64 / h as f64);
    (
        ((w as f64 * scale).round() as u32).max(1),
        ((h as f64 * scale).round() as u32).max(1),
    )
}

/// Downscale a decoded GIF frame to fit `target` (see `fit_dims`); frames
/// already inside the box pass through untouched (same Rc).
fn fit_within(img: Arc<Image>, target: Option<(u32, u32)>) -> Arc<Image> {
    let Some((tw, th)) = target else { return img };
    let (w, h) = fit_dims(img.width, img.height, target);
    if (w, h) == (img.width, img.height) {
        return img;
    }
    let Some(src) = image::RgbaImage::from_raw(img.width, img.height, img.rgba.clone()) else {
        return img;
    };
    let resized = image::DynamicImage::ImageRgba8(src)
        .resize(tw, th, image::imageops::FilterType::Triangle)
        .to_rgba8();
    Arc::new(Image {
        width: resized.width(),
        height: resized.height(),
        rgba: resized.into_raw(),
    })
}

/// Frame duration to actually animate at: stills (attached pictures,
/// single-frame clips) get a day-long frame so they paint once and never
/// wake the loop; absurd rates (>240 fps, a common muxer lie for cover
/// art) clamp to 240.
fn effective_frame_dur(rate: Option<Duration>, still: bool) -> Duration {
    if still {
        return Duration::from_secs(86_400);
    }
    match rate {
        Some(d) if d.as_secs_f64() < 1.0 / 240.0 => Duration::from_secs_f64(1.0 / 240.0),
        Some(d) => d,
        None => Duration::from_secs_f64(1.0 / 30.0),
    }
}

fn is_gif(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .map(|e| e.eq_ignore_ascii_case("gif"))
        .unwrap_or(false)
}

/// Colour-conversion parameters for NV12 frames, from ffprobe metadata.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct YuvMatrix {
    pub bt709: bool,
    pub full_range: bool,
}

/// One decoded animation frame, in whichever format the source produced.
/// GIFs (and video when opted out) are RGBA; GPU-bound video can skip the
/// RGB conversion in ffmpeg entirely and travel as NV12 — 62% fewer bytes
/// through the pipe, staging, and upload at 1440p — converted by the GPU
/// sampler/shader instead.
#[derive(Clone)]
pub enum LiveFrame {
    Rgba(Arc<Image>),
    Nv12 { width: u32, height: u32, data: Arc<Vec<u8>>, matrix: YuvMatrix },
}

impl LiveFrame {
    pub fn width(&self) -> u32 {
        match self {
            LiveFrame::Rgba(img) => img.width,
            LiveFrame::Nv12 { width, .. } => *width,
        }
    }
    pub fn height(&self) -> u32 {
        match self {
            LiveFrame::Rgba(img) => img.height,
            LiveFrame::Nv12 { height, .. } => *height,
        }
    }
    /// Test/diagnostic pixel access (converts the single pixel for NV12).
    pub fn pixel(&self, x: u32, y: u32) -> [u8; 4] {
        match self {
            LiveFrame::Rgba(img) => img.pixel(x, y),
            LiveFrame::Nv12 { data, width, height, matrix } => {
                let img = nv12_to_rgba(data, *width, *height, *matrix);
                img.pixel(x, y)
            }
        }
    }
}

/// Convert a packed NV12 frame (Y plane, then interleaved UV plane at half
/// resolution) to RGBA. Used by the CPU backend; GPU backends convert in
/// the sampler/shader instead.
pub fn nv12_to_rgba(data: &[u8], width: u32, height: u32, matrix: YuvMatrix) -> Image {
    let (w, h) = (width as usize, height as usize);
    let mut rgba = vec![0u8; w * h * 4];
    let (yo, ys, cs) = if matrix.full_range {
        (0.0f32, 1.0f32, 1.0f32)
    } else {
        (16.0 / 255.0, 255.0 / 219.0, 255.0 / 224.0)
    };
    let uv_base = w * h;
    for y in 0..h {
        for x in 0..w {
            let yy = (data[y * w + x] as f32 / 255.0 - yo) * ys;
            let base = uv_base + (y / 2) * w + (x / 2) * 2;
            let u = (data[base] as f32 / 255.0 - 0.5) * cs;
            let v = (data[base + 1] as f32 / 255.0 - 0.5) * cs;
            let (r, g, b) = if matrix.bt709 {
                (yy + 1.5748 * v, yy - 0.187324 * u - 0.468124 * v, yy + 1.8556 * u)
            } else {
                (yy + 1.596 * v, yy - 0.813 * v - 0.392 * u, yy + 2.018 * u)
            };
            let i = (y * w + x) * 4;
            rgba[i] = (r.clamp(0.0, 1.0) * 255.0).round() as u8;
            rgba[i + 1] = (g.clamp(0.0, 1.0) * 255.0).round() as u8;
            rgba[i + 2] = (b.clamp(0.0, 1.0) * 255.0).round() as u8;
            rgba[i + 3] = 255;
        }
    }
    Image { width, height, rgba }
}

/// Map ffprobe colour metadata to conversion parameters. Unspecified
/// space follows the swscale heuristic (HD → BT.709, SD → BT.601), which
/// is what our previous ffmpeg-side RGBA conversion effectively used.
fn yuv_matrix(space: Option<&str>, range: Option<&str>, height: u32) -> YuvMatrix {
    let bt709 = match space {
        Some("bt709") => true,
        Some("bt601") | Some("smpte170m") | Some("bt470bg") | Some("fcc") => false,
        _ => height >= 720,
    };
    YuvMatrix { bt709, full_range: range == Some("pc") }
}

/// One running animation: a source plus the clock it started on.
pub struct Animation {
    source: Source,
    start: Instant,
    last_seq: Option<u64>,
    /// Decoded-ahead video frame held until its schedule slot arrives.
    pending: Option<(u64, LiveFrame)>,
}

impl Animation {
    /// Open the file at `path`. `Ok(None)` means "not actually animated"
    /// (single-frame GIF) and the caller should treat it as a still.
    /// `target` caps the decoded frame size at the desktop's pixel size:
    /// a 4K60 clip decodes (and uploads) at display size, not source size.
    /// `yuv` asks video sources for NV12 frames (GPU backends only; the CPU
    /// backend converts here instead). GIFs always produce RGBA.
    pub fn open(
        path: &Path,
        target: Option<(u32, u32)>,
        yuv: bool,
    ) -> Result<Option<Animation>, String> {
        Ok(Source::open(path, target, yuv)?.map(|source| Animation {
            source,
            start: Instant::now(),
            last_seq: None,
            pending: None,
        }))
    }

    /// The frame due at `now`, if it is newer than the last one returned.
    ///
    /// GIF follows its authored timeline exactly. Video is decoder-driven:
    /// whatever the newest decoded frame is gets presented and the clock
    /// rebases to it, so a decoder slower than realtime (4K60 software
    /// h264 manages ~40% here) plays at decode pace with frames dropped
    /// by the capacity-1 channel — never accumulating catch-up debt.
    pub fn frame_at(&mut self, now: Instant) -> Result<Option<(u64, LiveFrame)>, String> {
        match &mut self.source {
            Source::Video(v) => {
                // Schedule gate: the decoder thread runs ahead of realtime
                // (it has buffers to fill), but presentation stays paced
                // by the source clock. A frame more than one slot early is
                // held in `pending`; a late frame rebases the clock so the
                // daemon never bursts to catch up.
                if self.pending.is_none() {
                    self.pending = v.try_recv_latest()?;
                }
                let elapsed = now.saturating_duration_since(self.start);
                let (due_seq, _, _) = v.timing(elapsed);
                let ready = self
                    .pending
                    .as_ref()
                    .is_some_and(|(seq, _)| *seq <= due_seq + 1);
                if ready {
                    let (seq, image) = self.pending.take().expect("checked above");
                    if seq < due_seq {
                        let dur = v.frame_dur.mul_f64(seq as f64);
                        self.start = now.checked_sub(dur).unwrap_or(self.start);
                    }
                    self.last_seq = Some(seq);
                    Ok(Some((seq, image)))
                } else {
                    Ok(None)
                }
            }
            Source::Gif(g) => {
                let elapsed = now.saturating_duration_since(self.start);
                let (seq, _, _) = g.timing(elapsed);
                if self.last_seq == Some(seq) {
                    return Ok(None);
                }
                let image = g.frame_for_seq(seq)?;
                self.last_seq = Some(seq);
                Ok(Some((seq, LiveFrame::Rgba(image))))
            }
        }
    }

    /// When the next frame boundary falls, for the daemon's poll timeout.
    pub fn next_deadline(&self, now: Instant) -> Instant {
        let elapsed = now.saturating_duration_since(self.start);
        let (_, _, until_next) = self.source.timing(elapsed);
        now + until_next
    }

    pub fn width(&self) -> u32 {
        self.source.width()
    }

    pub fn height(&self) -> u32 {
        self.source.height()
    }
}

enum Source {
    Gif(GifSource),
    Video(VideoSource),
}

impl Source {
    fn open(path: &Path, target: Option<(u32, u32)>, yuv: bool) -> Result<Option<Source>, String> {
        if is_gif(path) {
            Ok(GifSource::open(path, target)?.map(Source::Gif))
        } else {
            Ok(Some(Source::Video(VideoSource::open(path, target, yuv)?)))
        }
    }

    /// (absolute sequence, frame index within one loop, time until the next
    /// frame boundary) for `elapsed` since the animation started. The
    /// sequence is monotonic for the life of the source — painters key their
    /// texture caches by it, so it must never repeat or go backwards.
    fn timing(&self, elapsed: Duration) -> (u64, usize, Duration) {
        match self {
            Source::Gif(g) => g.timing(elapsed),
            Source::Video(v) => v.timing(elapsed),
        }
    }

    fn width(&self) -> u32 {
        match self {
            Source::Gif(g) => g.width,
            Source::Video(v) => v.width,
        }
    }

    fn height(&self) -> u32 {
        match self {
            Source::Gif(g) => g.height,
            Source::Video(v) => v.height,
        }
    }
}

// ---------------------------------------------------------------------------
// GIF
// ---------------------------------------------------------------------------

struct GifSource {
    path: PathBuf,
    width: u32,
    height: u32,
    delays: Vec<Duration>,
    total: Duration,
    /// Preloaded frames; `None` entries in streaming mode.
    frames: Vec<Option<Arc<Image>>>,
    target: Option<(u32, u32)>,
    stream: Option<image::Frames<'static>>,
    stream_next_seq: u64,
}

type GifFrames = image::Frames<'static>;

fn gif_frames(path: &Path) -> Result<GifFrames, String> {
    use image::ImageDecoder;
    let file =
        std::fs::File::open(path).map_err(|e| format!("cannot open {}: {e}", path.display()))?;
    let decoder = image::codecs::gif::GifDecoder::new(BufReader::new(file))
        .map_err(|e| format!("cannot decode {}: {e}", path.display()))?;
    let _ = decoder.dimensions();
    Ok(decoder.into_frames())
}

impl GifSource {
    fn open(path: &Path, target: Option<(u32, u32)>) -> Result<Option<GifSource>, String> {
        let mut delays: Vec<Duration> = Vec::new();
        let mut frames: Vec<Option<Arc<Image>>> = Vec::new();
        let mut decoded_bytes: u64 = 0;
        let mut preloaded = true;
        for frame in gif_frames(path)? {
            let frame = frame.map_err(|e| format!("cannot decode {}: {e}", path.display()))?;
            // GIF delays of 0 mean "unspecified"; browsers show those at
            // 100 ms. A zero delay would also stall the locator below.
            let delay = Duration::from(frame.delay());
            delays.push(if delay.is_zero() { Duration::from_millis(100) } else { delay });
            if preloaded {
                let buffer = frame.buffer();
                decoded_bytes += buffer.len() as u64;
                if decoded_bytes > GIF_PRELOAD_CAP {
                    // Too big to hold: keep the timings, stream the pixels.
                    preloaded = false;
                    frames.fill(None);
                    frames.push(None);
                } else {
                    frames.push(Some(fit_within(
                        Arc::new(Image {
                            width: buffer.width(),
                            height: buffer.height(),
                            rgba: buffer.as_raw().clone(),
                        }),
                        target,
                    )));
                }
            } else {
                frames.push(None);
            }
        }
        if delays.len() <= 1 {
            return Ok(None);
        }
        let (width, height) = match frames.iter().find_map(|f| f.as_ref()) {
            Some(img) => (img.width, img.height),
            None => {
                // Streaming mode yet to decode anything: the logical screen
                // size is on the first frame of a fresh iterator.
                let file = std::fs::File::open(path)
                    .map_err(|e| format!("cannot open {}: {e}", path.display()))?;
                let decoder = image::codecs::gif::GifDecoder::new(BufReader::new(file))
                    .map_err(|e| format!("cannot decode {}: {e}", path.display()))?;
                use image::ImageDecoder;
                decoder.dimensions()
            }
        };
        let total: Duration = delays.iter().sum();
        Ok(Some(GifSource {
            path: path.to_path_buf(),
            width,
            height,
            delays,
            total,
            frames,
            target,
            stream: if preloaded { None } else { Some(gif_frames(path)?) },
            stream_next_seq: 0,
        }))
    }

    fn timing(&self, elapsed: Duration) -> (u64, usize, Duration) {
        let n = self.delays.len() as u64;
        let total_ns = self.total.as_nanos().max(1);
        let elapsed_ns = elapsed.as_nanos();
        let pass = elapsed_ns / total_ns;
        let within = elapsed_ns % total_ns;
        let mut acc: u128 = 0;
        for (idx, delay) in self.delays.iter().enumerate() {
            acc += delay.as_nanos();
            if within < acc {
                let until = Duration::from_nanos((acc - within) as u64);
                return ((pass * n as u128 + idx as u128) as u64, idx, until);
            }
        }
        // Unreachable (within < total by construction), but stay total.
        ((pass * n as u128) as u64, 0, self.delays[0])
    }

    fn frame_for_seq(&mut self, seq: u64) -> Result<Arc<Image>, String> {
        let idx = (seq % self.delays.len() as u64) as usize;
        if let Some(img) = &self.frames[idx] {
            return Ok(img.clone());
        }
        // Streaming: walk the iterator forward to `seq`, reopening at pass
        // boundaries (and if ever asked to go backwards).
        let mut guard = 0usize;
        loop {
            guard += 1;
            if guard > 4 * self.delays.len() + 16 {
                return Err(format!("cannot decode frame {seq} of {}", self.path.display()));
            }
            if self.stream_next_seq > seq {
                self.stream = Some(gif_frames(&self.path)?);
                self.stream_next_seq = 0;
                continue;
            }
            let exhausted = match self.stream.as_mut().map(|s| s.next()) {
                Some(Some(Ok(frame))) => {
                    if self.stream_next_seq == seq {
                        let buffer = frame.buffer();
                        let img = fit_within(
                            Arc::new(Image {
                                width: buffer.width(),
                                height: buffer.height(),
                                rgba: buffer.as_raw().clone(),
                            }),
                            self.target,
                        );
                        self.stream_next_seq += 1;
                        return Ok(img);
                    }
                    self.stream_next_seq += 1;
                    false
                }
                Some(Some(Err(e))) => {
                    return Err(format!("cannot decode {}: {e}", self.path.display()))
                }
                _ => true, // iterator ended (or missing): reopen below
            };
            if exhausted {
                self.stream = Some(gif_frames(&self.path)?);
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Video (ffmpeg subprocess)
// ---------------------------------------------------------------------------

struct VideoSource {
    /// Output (scaled) dimensions: what ffmpeg emits and frames measure.
    width: u32,
    height: u32,
    frame_dur: Duration,
    /// Latest decoded frame from the decoder thread (capacity 1: the
    /// channel itself is the frame-dropper when display is slower).
    rx: std::sync::mpsc::Receiver<(u64, LiveFrame)>,
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
    handle: Option<std::thread::JoinHandle<()>>,
}

const FFMPEG_HINT: &str =
    "video wallpapers need ffmpeg/ffprobe in PATH (install the ffmpeg package)";

impl VideoSource {
    fn open(path: &Path, target: Option<(u32, u32)>, yuv: bool) -> Result<VideoSource, String> {
        let (src_width, src_height, frame_dur, matrix) = probe(path)?;
        let (mut width, mut height) = fit_dims(src_width, src_height, target);
        if yuv {
            // NV12 subsamples chroma 2x2: dimensions must be even.
            width = (width & !1).max(2);
            height = (height & !1).max(2);
        }
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let thread_stop = stop.clone();
        let thread_path = path.to_path_buf();
        let attempts = decode_attempts();
        let handle = std::thread::spawn(move || {
            decode_loop(
                thread_path,
                width,
                height,
                src_width,
                src_height,
                attempts,
                yuv,
                matrix,
                thread_stop,
                tx,
            )
        });
        Ok(VideoSource {
            width,
            height,
            frame_dur,
            rx,
            stop,
            handle: Some(handle),
        })
    }

    fn timing(&self, elapsed: Duration) -> (u64, usize, Duration) {
        let step = self.frame_dur.as_nanos().max(1);
        let idx = elapsed.as_nanos() / step;
        let until = Duration::from_nanos((step - elapsed.as_nanos() % step) as u64);
        (idx as u64, 0, until)
    }

    /// The newest frame the decoder thread has produced, if any. Never
    /// blocks: a slow decoder (4K60 software h264 runs at ~40% of realtime
    /// here) degrades to fewer presented frames, not a wedged event loop.
    fn try_recv_latest(&mut self) -> Result<Option<(u64, LiveFrame)>, String> {
        let mut latest = None;
        loop {
            match self.rx.try_recv() {
                Ok(item) => latest = Some(item),
                Err(std::sync::mpsc::TryRecvError::Empty) => break,
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    return Err(format!("ffmpeg exited while decoding video; {FFMPEG_HINT}"))
                }
            }
        }
        Ok(latest)
    }
}

impl Drop for VideoSource {
    fn drop(&mut self) {
        self.stop.store(true, std::sync::atomic::Ordering::Relaxed);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

/// How one ffmpeg pass should be launched. Hardware decode first (VAAPI
/// where available — software 4K60 h264 costs ~400% CPU at realtime pace,
/// VAAPI-screened download+scale ~165%), then software as the floor.
#[derive(Clone)]
enum DecodeAttempt {
    Vaapi { driver: Option<&'static str>, device: PathBuf },
    Software,
}

/// Attempt ladder: radeonsi on AMD render nodes first (our own session
/// exports LIBVA_DRIVER_NAME=nvidia, which must not be trusted blindly),
/// then the inherited driver on every node, then pure software.
fn decode_attempts() -> Vec<DecodeAttempt> {
    let mut nodes: Vec<PathBuf> = std::fs::read_dir("/dev/dri")
        .map(|rd| {
            rd.filter_map(|e| e.ok())
                .map(|e| e.path())
                .filter(|p| {
                    p.file_name()
                        .and_then(|n| n.to_str())
                        .map(|n| n.starts_with("renderD"))
                        .unwrap_or(false)
                })
                .collect()
        })
        .unwrap_or_default();
    nodes.sort();
    let mut attempts = Vec::new();
    for node in &nodes {
        if is_amd_node(node) {
            attempts.push(DecodeAttempt::Vaapi {
                driver: Some("radeonsi"),
                device: node.clone(),
            });
        }
    }
    for node in &nodes {
        attempts.push(DecodeAttempt::Vaapi { driver: None, device: node.clone() });
    }
    attempts.push(DecodeAttempt::Software);
    attempts
}

fn is_amd_node(node: &Path) -> bool {
    let Some(name) = node.file_name().and_then(|n| n.to_str()) else { return false };
    std::fs::read_to_string(format!("/sys/class/drm/{name}/device/vendor"))
        .map(|v| v.trim() == "0x1002")
        .unwrap_or(false)
}

/// Decoder thread body: sequential ffmpeg passes, one frame at a time into
/// a capacity-1 channel (blocking send = backpressure). Loops the file by
/// respawning ffmpeg at EOF; sequences keep counting across loops. A pass
/// that produces no frames advances to the next decode attempt (VAAPI
/// driver/device mismatch is the common cause), with software last.
#[allow(clippy::too_many_arguments)]
fn decode_loop(
    path: PathBuf,
    width: u32,
    height: u32,
    src_width: u32,
    src_height: u32,
    attempts: Vec<DecodeAttempt>,
    yuv: bool,
    matrix: YuvMatrix,
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
    tx: std::sync::mpsc::SyncSender<(u64, LiveFrame)>,
) {
    use std::sync::atomic::Ordering;
    let frame_bytes = if yuv {
        width as usize * height as usize * 3 / 2
    } else {
        width as usize * height as usize * 4
    };
    let mut seq: u64 = 0;
    let mut attempt_idx = 0usize;
    while !stop.load(Ordering::Relaxed) {
        let attempt = &attempts[attempt_idx];
        let mut cmd = Command::new("ffmpeg");
        cmd.args(["-v", "error"]);
        match attempt {
            DecodeAttempt::Vaapi { driver, device } => {
                cmd.args(["-hwaccel", "vaapi", "-hwaccel_device"]).arg(device);
                if let Some(driver) = driver {
                    cmd.env("LIBVA_DRIVER_NAME", driver);
                }
            }
            DecodeAttempt::Software => {}
        }
        cmd.args(["-i"]).arg(&path).args(["-map", "0:v:0", "-an"]);
        if (width, height) != (src_width, src_height) {
            // VAAPI leaves the CPU with download + software scale only:
            // cap the filter-graph threads at 2 and use bilinear — at
            // realtime pace that measured ~40% less CPU-seconds than the
            // auto-threaded bicubic default (wallpaper content tolerates
            // the slight softness). Software decode keeps both defaults.
            if matches!(attempt, DecodeAttempt::Vaapi { .. }) {
                cmd.args([
                    "-threads",
                    "2",
                    "-vf",
                    &format!("scale={width}:{height}:flags=bilinear"),
                ]);
            } else {
                cmd.args(["-vf", &format!("scale={width}:{height}")]);
            }
        }
        cmd.args(["-f", "rawvideo", "-pix_fmt", if yuv { "nv12" } else { "rgba" }, "pipe:1"]);
        let spawned = cmd
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn();
        let mut produced: u64 = 0;
        if let Ok(mut child) = spawned {
            let mut reader = BufReader::new(child.stdout.take().expect("stdout was piped"));
            let mut buf = vec![0u8; frame_bytes];
            while !stop.load(Ordering::Relaxed) {
                match reader.read_exact(&mut buf) {
                    Ok(()) => {}
                    Err(_) => break,
                }
                let image = if yuv {
                    LiveFrame::Nv12 {
                        width,
                        height,
                        data: Arc::new(std::mem::replace(&mut buf, vec![0u8; frame_bytes])),
                        matrix,
                    }
                } else {
                    LiveFrame::Rgba(Arc::new(Image {
                        width,
                        height,
                        rgba: std::mem::replace(&mut buf, vec![0u8; frame_bytes]),
                    }))
                };
                let mut pending = (seq, image);
                let mut sent = false;
                while !stop.load(Ordering::Relaxed) {
                    match tx.try_send(pending) {
                        Ok(()) => {
                            sent = true;
                            break;
                        }
                        Err(std::sync::mpsc::TrySendError::Full(item)) => {
                            pending = item;
                            std::thread::sleep(Duration::from_millis(5));
                        }
                        Err(std::sync::mpsc::TrySendError::Disconnected(_)) => return,
                    }
                }
                if !sent {
                    break;
                }
                seq += 1;
                produced += 1;
            }
            let _ = child.kill();
            let _ = child.wait();
        }
        if stop.load(Ordering::Relaxed) {
            return;
        }
        if produced == 0 {
            if attempt_idx + 1 < attempts.len() {
                attempt_idx += 1;
            } else {
                return;
            }
        }
    }
}

/// `ffprobe` for (width, height, frame duration) of the first video stream.
fn probe(path: &Path) -> Result<(u32, u32, Duration, YuvMatrix), String> {
    let output = Command::new("ffprobe")
        .args([
            "-v",
            "error",
            "-select_streams",
            "v:0",
            "-show_entries",
            "stream=width,height,avg_frame_rate,r_frame_rate,nb_frames,color_space,color_range",
            "-show_entries",
            "stream_disposition=attached_pic",
            "-of",
            "json",
        ])
        .arg(path)
        .output()
        .map_err(|e| format!("cannot run ffprobe: {e}; {FFMPEG_HINT}"))?;
    if !output.status.success() {
        return Err(format!(
            "ffprobe cannot read {}: {}",
            path.display(),
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    let value: serde_json::Value = serde_json::from_slice(&output.stdout)
        .map_err(|e| format!("cannot parse ffprobe output for {}: {e}", path.display()))?;
    let stream = value
        .get("streams")
        .and_then(|s| s.as_array())
        .and_then(|a| a.first())
        .ok_or_else(|| format!("no video stream in {}", path.display()))?;
    let width = stream.get("width").and_then(|v| v.as_u64()).unwrap_or(0) as u32;
    let height = stream.get("height").and_then(|v| v.as_u64()).unwrap_or(0) as u32;
    if width == 0 || height == 0 {
        return Err(format!("no video picture size in {}", path.display()));
    }
    let mut rate = None;
    for key in ["avg_frame_rate", "r_frame_rate"] {
        if let Some(d) = stream.get(key).and_then(|v| v.as_str()).and_then(parse_rate) {
            rate = Some(d);
            break;
        }
    }
    // Cover art and single-frame clips must not animate: they paint once
    // and then never wake the loop (see effective_frame_dur).
    let attached_pic = stream
        .get("disposition")
        .and_then(|d| d.get("attached_pic"))
        .and_then(|v| v.as_i64())
        .unwrap_or(0)
        == 1;
    let single_frame = stream.get("nb_frames").and_then(|v| v.as_str()) == Some("1");
    let frame_dur = effective_frame_dur(rate, attached_pic || single_frame);
    let matrix = yuv_matrix(
        stream.get("color_space").and_then(|v| v.as_str()),
        stream.get("color_range").and_then(|v| v.as_str()),
        height,
    );
    Ok((width, height, frame_dur, matrix))
}

/// `"30000/1001"` → the frame duration it describes.
fn parse_rate(text: &str) -> Option<Duration> {
    let (num, den) = text.split_once('/')?;
    let num: f64 = num.parse().ok()?;
    let den: f64 = den.parse().ok()?;
    if num <= 0.0 || den <= 0.0 {
        return None;
    }
    Some(Duration::from_secs_f64(den / num))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn animated_extensions_are_detected() {
        for name in ["a.gif", "a.GIF", "a.mp4", "a.mov", "a.webm", "a.m4v", "a.mkv"] {
            assert!(is_animated(Path::new(name)), "{name}");
        }
        for name in ["a.png", "a.jpg", "a.webp", "noext", "a.gif.png"] {
            assert!(!is_animated(Path::new(name)), "{name}");
        }
    }

    #[test]
    fn gif_timing_locates_frames_and_wraps() {
        let mut src = GifSource {
            path: PathBuf::from("x.gif"),
            width: 1,
            height: 1,
            delays: vec![
                Duration::from_millis(100),
                Duration::from_millis(200),
                Duration::from_millis(100),
            ],
            total: Duration::from_millis(400),
            frames: vec![None, None, None],
            target: None,
            stream: None,
            stream_next_seq: 0,
        };
        let at = |ms: u64| src.timing(Duration::from_millis(ms));
        assert_eq!(at(0), (0, 0, Duration::from_millis(100)));
        assert_eq!(at(99), (0, 0, Duration::from_millis(1)));
        assert_eq!(at(100), (1, 1, Duration::from_millis(200)));
        assert_eq!(at(399), (2, 2, Duration::from_millis(1)));
        assert_eq!(at(400), (3, 0, Duration::from_millis(100)));
        assert_eq!(at(850), (6, 0, Duration::from_millis(50)));
        src.frames.clear();
    }

    #[test]
    fn video_timing_is_constant_fps() {
        let v = VideoSource {
            width: 2,
            height: 2,
            frame_dur: Duration::from_millis(40),
            rx: std::sync::mpsc::sync_channel(1).1,
            stop: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            handle: None,
        };
        assert_eq!(v.timing(Duration::ZERO), (0, 0, Duration::from_millis(40)));
        assert_eq!(v.timing(Duration::from_millis(95)), (2, 0, Duration::from_millis(25)));
        assert_eq!(v.timing(Duration::from_secs(10)).0, 250);
    }

    fn solid_frame(w: u32, h: u32, px: [u8; 4], delay_ms: u32) -> image::Frame {
        let mut buffer = image::RgbaImage::new(w, h);
        for p in buffer.pixels_mut() {
            *p = image::Rgba(px);
        }
        image::Frame::from_parts(
            buffer,
            0,
            0,
            image::Delay::from_numer_denom_ms(delay_ms, 1),
        )
    }

    #[test]
    fn gif_frames_decode_and_loop() {
        let dir = std::env::temp_dir().join(format!("welp-anim-gif-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("two.gif");
        {
            let file = std::fs::File::create(&path).unwrap();
            let mut encoder = image::codecs::gif::GifEncoder::new(file);
            encoder.encode_frame(solid_frame(8, 8, [255, 0, 0, 255], 100)).unwrap();
            encoder.encode_frame(solid_frame(8, 8, [0, 0, 255, 255], 100)).unwrap();
        }
        let mut anim = Animation::open(&path, None, false).unwrap().expect("two-frame gif is animated");
        let f0 = anim.frame_at(Instant::now()).unwrap().expect("first frame");
        assert_eq!(f0.1.pixel(0, 0), [255, 0, 0, 255]);
        // Same instant again: no new frame.
        assert!(anim.frame_at(anim.start).unwrap().is_none());
        let f1 = anim
            .frame_at(anim.start + Duration::from_millis(150))
            .unwrap()
            .expect("second frame");
        assert_eq!(f1.1.pixel(0, 0), [0, 0, 255, 255]);
        assert!(f1.0 > f0.0, "sequence must increase");
        // Past the 200 ms loop: back to red, with a higher sequence.
        let f2 = anim
            .frame_at(anim.start + Duration::from_millis(260))
            .unwrap()
            .expect("looped frame");
        assert_eq!(f2.1.pixel(0, 0), [255, 0, 0, 255]);
        assert!(f2.0 > f1.0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn single_frame_gif_is_a_still() {
        let dir = std::env::temp_dir().join(format!("welp-anim-still-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("one.gif");
        {
            let file = std::fs::File::create(&path).unwrap();
            let mut encoder = image::codecs::gif::GifEncoder::new(file);
            encoder.encode_frame(solid_frame(4, 4, [0, 255, 0, 255], 100)).unwrap();
        }
        assert!(Animation::open(&path, None, false).unwrap().is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Poll `frame_at` until a frame arrives (video decodes on a thread).
    fn wait_frame(anim: &mut Animation) -> (u64, LiveFrame) {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if let Some(f) = anim.frame_at(Instant::now()).expect("frame_at") {
                return f;
            }
            assert!(Instant::now() < deadline, "timed out waiting for a frame");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn mp4_frames_decode_and_loop() {
        if Command::new("ffmpeg").arg("-version").output().is_err()
            || Command::new("ffprobe").arg("-version").output().is_err()
        {
            eprintln!("skipping mp4 test: ffmpeg/ffprobe unavailable");
            return;
        }
        let dir = std::env::temp_dir().join(format!("welp-anim-mp4-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("red.mp4");
        let status = Command::new("ffmpeg")
            .args(["-y", "-v", "error", "-f", "lavfi", "-i", "color=c=red:s=16x16:r=10:d=0.5"])
            .arg(&path)
            .status()
            .unwrap();
        assert!(status.success(), "ffmpeg fixture generation failed");
        let mut anim = Animation::open(&path, None, false).unwrap().expect("mp4 is animated");
        assert_eq!((anim.width(), anim.height()), (16, 16));
        let f0 = wait_frame(&mut anim);
        assert_eq!(f0.0, 0);
        let px = f0.1.pixel(8, 8);
        assert!(px[0] > 200 && px[1] < 80 && px[2] < 80, "expected red, got {px:?}");
        // Consume until past the 5-frame clip: the decoder looped.
        let mut f = f0;
        while f.0 < 6 {
            f = wait_frame(&mut anim);
        }
        let px = f.1.pixel(8, 8);
        assert!(px[0] > 200 && px[1] < 80 && px[2] < 80, "expected red after loop, got {px:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }
    #[test]
    fn fit_dims_never_upscales_and_preserves_aspect() {
        assert_eq!(fit_dims(3840, 2160, None), (3840, 2160));
        assert_eq!(fit_dims(3840, 2160, Some((1920, 1080))), (1920, 1080));
        assert_eq!(fit_dims(320, 180, Some((1920, 1080))), (320, 180));
        // Box is wider than tall relative to the source: height binds.
        assert_eq!(fit_dims(3840, 2160, Some((2560, 720))), (1280, 720));
    }

    #[test]
    fn effective_frame_dur_clamps_rates_and_stills() {
        assert_eq!(
            effective_frame_dur(Some(Duration::from_millis(0)), false),
            Duration::from_secs_f64(1.0 / 240.0)
        );
        assert_eq!(
            effective_frame_dur(Some(Duration::from_millis(16)), false),
            Duration::from_millis(16)
        );
        assert_eq!(effective_frame_dur(None, false), Duration::from_secs_f64(1.0 / 30.0));
        assert_eq!(
            effective_frame_dur(Some(Duration::from_millis(16)), true),
            Duration::from_secs(86_400)
        );
    }

    #[test]
    fn mp4_decodes_through_segments() {
        if Command::new("ffmpeg").arg("-version").output().is_err() {
            eprintln!("skipping mp4 segments test: ffmpeg unavailable");
            return;
        }
        let dir = std::env::temp_dir().join(format!("welp-anim-seek-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("segments.mp4");
        let status = Command::new("ffmpeg")
            .args([
                "-y", "-v", "error",
                "-f", "lavfi", "-i", "color=c=red:s=64x64:r=10:d=1",
                "-f", "lavfi", "-i", "color=c=blue:s=64x64:r=10:d=1",
                "-filter_complex", "[0][1]concat=n=2:v=1:a=0,format=yuv420p",
                "-c:v", "libx264", "-pix_fmt", "yuv420p",
            ])
            .arg(&path)
            .status()
            .unwrap();
        assert!(status.success(), "ffmpeg fixture generation failed");
        let mut anim = Animation::open(&path, None, false).unwrap().expect("mp4 is animated");
        let f0 = wait_frame(&mut anim);
        assert!(f0.1.pixel(32, 32)[0] > 200, "expected red first, got {:?}", f0.1.pixel(32, 32));
        // Consume through the red segment into the blue one (seq >= 15):
        // the decoder thread runs ahead and drops frames the channel
        // cannot hold, so this must arrive promptly, not after stepping
        // through every frame synchronously.
        let mut f = f0;
        while f.0 < 15 {
            f = wait_frame(&mut anim);
        }
        assert!(f.1.pixel(32, 32)[2] > 200, "expected blue at seq {}, got {:?}", f.0, f.1.pixel(32, 32));
        let _ = std::fs::remove_dir_all(&dir);
    }
    #[test]
    fn attached_pic_mp4_is_a_still_not_an_animation_clock() {
        if Command::new("ffmpeg").arg("-version").output().is_err() {
            eprintln!("skipping attached-pic test: ffmpeg unavailable");
            return;
        }
        let dir = std::env::temp_dir().join(format!("welp-anim-cover-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("cover.mp4");
        let status = Command::new("ffmpeg")
            .args([
                "-y", "-v", "error",
                "-f", "lavfi", "-i", "sine=frequency=440:d=2",
                "-f", "lavfi", "-i", "color=c=red:s=64x64:d=0.04:r=25",
                "-map", "1:v", "-map", "0:a", "-frames:v", "1",
                "-c:v", "mjpeg", "-c:a", "aac", "-disposition:v", "attached_pic",
            ])
            .arg(&path)
            .status()
            .unwrap();
        assert!(status.success(), "ffmpeg fixture generation failed");
        let mut anim = Animation::open(&path, None, false).unwrap().expect("cover mp4 opens");
        let f0 = wait_frame(&mut anim);
        assert!(f0.1.pixel(32, 32)[0] > 200, "expected red cover, got {:?}", f0.1.pixel(32, 32));
        // No second frame boundary for a day: it must never wake the loop.
        // (The decoder thread may re-send the same picture at seq 1+ after
        // its ffmpeg pass ends; the deadline is what keeps the daemon
        // from ever asking.)
        let deadline = anim.next_deadline(anim.start);
        assert!(
            deadline.saturating_duration_since(anim.start) > Duration::from_secs(3600),
            "still deadline too close: {deadline:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }


    #[test]
    fn yuv_matrix_mapping() {
        let m = |cs: Option<&str>, r: Option<&str>, h: u32| yuv_matrix(cs, r, h);
        assert!(m(Some("bt709"), None, 480).bt709);
        assert!(!m(Some("bt601"), None, 2160).bt709);
        assert!(!m(Some("smpte170m"), None, 1080).bt709);
        // Unspecified falls back to the swscale heuristic by height.
        assert!(m(None, None, 1080).bt709);
        assert!(!m(None, None, 480).bt709);
        assert!(m(Some("unknown"), Some("pc"), 480).full_range);
        assert!(!m(Some("bt709"), Some("tv"), 1080).full_range);
        assert!(!m(Some("bt709"), None, 1080).full_range);
    }

    #[test]
    fn nv12_conversion_grey_black_white_and_red() {
        let limited601 = YuvMatrix { bt709: false, full_range: false };
        let grey = nv12_to_rgba(&[128, 128, 128, 128, 128, 128], 2, 2, limited601);
        for px in grey.rgba.chunks_exact(4) {
            for &c in &px[..3] {
                assert!((122..=138).contains(&c), "grey channel {c}");
            }
            assert_eq!(px[3], 255);
        }
        let black = nv12_to_rgba(&[16, 16, 16, 16, 128, 128], 2, 2, limited601);
        assert!(black.rgba[..3].iter().all(|&c| c <= 2), "black: {:?}", &black.rgba[..3]);
        let white = nv12_to_rgba(&[235, 235, 235, 235, 128, 128], 2, 2, limited601);
        assert!(white.rgba[..3].iter().all(|&c| c >= 253), "white: {:?}", &white.rgba[..3]);
        // BT.709 limited pure red (Y=63, U=102, V=240).
        let red = nv12_to_rgba(
            &[63, 63, 63, 63, 102, 240],
            2,
            2,
            YuvMatrix { bt709: true, full_range: false },
        );
        let px = red.pixel(0, 0);
        assert!(px[0] > 200 && px[1] < 40 && px[2] < 40, "red decoded as {px:?}");
    }

}
