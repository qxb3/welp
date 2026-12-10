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
            matches!(ext.as_str(), "gif" | "mp4" | "mov" | "m4v" | "webm" | "mkv" | "wvid")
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
    /// GIF follows its authored timeline exactly. Video and .wvid are
    /// decoder-driven through `present_latest`: whatever the newest
    /// decoded frame is gets presented when due, and the clock rebases
    /// to it, so a decoder slower than realtime plays at decode pace
    /// with frames dropped — never accumulating catch-up debt.
    pub fn frame_at(&mut self, now: Instant) -> Result<Option<(u64, LiveFrame)>, String> {
        // Decoder-thread sources first: extract the newest frame without
        // holding a borrow on self.source across the presentation step.
        // Only drain the channel when nothing is held: replacing a held
        // frame with newer ones on every poll starves the schedule gate
        // forever (pending always lands ahead of due_seq + 1).
        let thread_frame = match &mut self.source {
            Source::Video(v) => Some(
                if self.pending.is_none() {
                    v.try_recv_latest().map(|l| (l, v.frame_dur))
                } else {
                    Ok((None, v.frame_dur))
                },
            ),
            Source::Wvid(w) => Some(
                if self.pending.is_none() {
                    w.try_recv_latest().map(|l| (l, w.frame_dur))
                } else {
                    Ok((None, w.frame_dur))
                },
            ),
            Source::Gif(_) => None,
        };
        if let Some(result) = thread_frame {
            let (latest, frame_dur) = result?;
            return self.present_latest(latest, frame_dur, now);
        }
        match &mut self.source {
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
            _ => unreachable!("decoder-thread sources handled above"),
        }
    }

    /// Schedule-gated presentation shared by the decoder-thread sources
    /// (video and .wvid): the thread runs ahead of realtime, but frames
    /// present only when due (one slot early tolerance); a late frame
    /// rebases the clock so the daemon never bursts to catch up.
    fn present_latest(
        &mut self,
        latest: Option<(u64, LiveFrame)>,
        frame_dur: Duration,
        now: Instant,
    ) -> Result<Option<(u64, LiveFrame)>, String> {
        if self.pending.is_none() {
            self.pending = latest;
        }
        let elapsed = now.saturating_duration_since(self.start);
        let step = frame_dur.as_nanos().max(1);
        let due_seq = (elapsed.as_nanos() / step) as u64;
        let ready = self
            .pending
            .as_ref()
            .is_some_and(|(seq, _)| *seq <= due_seq + 1);
        if ready {
            let (seq, image) = self.pending.take().expect("checked above");
            if seq < due_seq {
                let dur = frame_dur.mul_f64(seq as f64);
                self.start = now.checked_sub(dur).unwrap_or(self.start);
            }
            self.last_seq = Some(seq);
            Ok(Some((seq, image)))
        } else {
            Ok(None)
        }
    }

    /// When the next frame boundary falls, for the daemon's poll timeout.
    pub fn next_deadline(&self, now: Instant) -> Instant {
        let elapsed = now.saturating_duration_since(self.start);
        let (_, _, until_next) = self.source.timing(elapsed);
        now + until_next
    }

    /// Sequence of the most recently presented frame, if any. The daemon
    /// compares this per output to decide repaint dirty-marking.
    pub fn last_seq(&self) -> Option<u64> {
        self.last_seq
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
    Wvid(WvidSource),
}

impl Source {
    fn open(path: &Path, target: Option<(u32, u32)>, yuv: bool) -> Result<Option<Source>, String> {
        if looks_like_wvid(path) {
            return Ok(Some(Source::Wvid(WvidSource::open(path)?)));
        }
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
            Source::Wvid(w) => w.timing(elapsed),
        }
    }

    fn width(&self) -> u32 {
        match self {
            Source::Gif(g) => g.width,
            Source::Video(v) => v.width,
            Source::Wvid(w) => w.width,
        }
    }

    fn height(&self) -> u32 {
        match self {
            Source::Gif(g) => g.height,
            Source::Video(v) => v.height,
            Source::Wvid(w) => w.height,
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

/// Launch one ffmpeg decode pass for an attempt: VAAPI hardware decode
/// where offered (then CPU scale+download), software decode otherwise.
/// Output is rawvideo on stdout: NV12 when `yuv`, RGBA when not.
#[allow(clippy::too_many_arguments)]
fn spawn_ffmpeg(
    attempt: &DecodeAttempt,
    path: &Path,
    width: u32,
    height: u32,
    src_width: u32,
    src_height: u32,
    yuv: bool,
    loop_input: bool,
) -> Option<std::process::Child> {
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
    if loop_input {
        // Loop inside ffmpeg: respawning the process at each EOF cost a
        // visible freeze (~200ms+) at every loop point.
        cmd.args(["-stream_loop", "-1"]);
    }
    cmd.args(["-i"]).arg(path).args(["-map", "0:v:0", "-an"]);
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
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()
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
        let spawned = spawn_ffmpeg(attempt, &path, width, height, src_width, src_height, yuv, true);
        let mut produced: u64 = 0;
        if let Some(mut child) = spawned {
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

// ---------------------------------------------------------------------------
// Pre-rendered .wvid container
// ---------------------------------------------------------------------------
//
// A .wvid file is a video/gif pre-rendered once (offline, with ffmpeg) into
// display-size NV12 tiles: only tiles that meaningfully changed are stored
// (zstd), the rest are reconstructed from the previous frame at playback.
// Runtime cost is then decompress-dirty-tiles + upload — no ffmpeg process,
// no scale/convert pipeline per frame. Static stretches cost literally
// nothing: frames with zero dirty tiles are skipped without a paint.

const WVID_MAGIC: &[u8; 8] = b"WELPNV12";
const WVID_VERSION: u32 = 2;
const WVID_HEADER: u64 = 64;
const WVID_TILE: u32 = 64;
/// Mean per-byte absolute difference above which a tile counts as dirty.
const TILE_DIRTY_THRESHOLD: f64 = 1.5;
/// Fraction of bytes differing by >16 above which a tile counts as dirty.
const TILE_DIRTY_FRACTION: f64 = 0.01;
/// Fraction of bytes differing by >32 above which a tile counts as dirty.
/// The >16 test alone misses bright slivers (a few pixels wide, e.g. a
/// falling petal crossing a tile edge): too few bytes for the fraction or
/// mean tests, but the stale bright pixels then linger as visible streak
/// ghosts. A tiny high-contrast fraction catches them while still
/// ignoring encoder noise, which rarely differs by >32 at all.
const TILE_DIRTY_FRACTION_STRONG: f64 = 0.001;
/// Fraction of bytes differing by >20 above which a tile counts as dirty.
/// Catches moderate-contrast specks (snow, embers) a few bytes wide that
/// the >32 fraction still misses at 0.1% of a 6144-byte tile (~6 bytes):
/// two such bytes in a tile suffice here. On dark frames a stale speck
/// differing by only ~25 levels is plainly visible, so the test is
/// deliberately sensitive. Measured on a 4K animated loop it raises the
/// dirty-tile count ~35% over the >32 test alone while taking
/// moderate-contrast stale pixels from ~550/frame to ~0.
const TILE_DIRTY_FRACTION_MID: f64 = 0.0002;
/// Any single byte differing by more than this marks the tile dirty: a
/// one-pixel sparkle is invisible to every fraction test.
const TILE_DIRTY_ANY_STRONG: u32 = 48;

/// Whether `raw` differs enough from the stored tile `praw` to be stored.
/// Any one criterion marks the tile dirty; see the constants above.
fn tile_dirty(raw: &[u8], praw: &[u8]) -> bool {
    let (mut sum, mut big, mut mid, mut strong, mut huge) = (0u64, 0u64, 0u64, 0u64, 0u64);
    for (a, b) in raw.iter().zip(praw) {
        let d = u64::from(a.abs_diff(*b));
        sum += d;
        if d > 16 {
            big += 1;
        }
        if d > 20 {
            mid += 1;
        }
        if d > 32 {
            strong += 1;
        }
        if d > u64::from(TILE_DIRTY_ANY_STRONG) {
            huge += 1;
        }
    }
    let n = raw.len().max(1) as f64;
    sum as f64 / n > TILE_DIRTY_THRESHOLD
        || big as f64 / n > TILE_DIRTY_FRACTION
        || strong as f64 / n > TILE_DIRTY_FRACTION_STRONG
        || mid as f64 / n > TILE_DIRTY_FRACTION_MID
        || huge > 0
}

fn looks_like_wvid(path: &Path) -> bool {
    let Ok(mut f) = std::fs::File::open(path) else { return false };
    let mut magic = [0u8; 8];
    f.read_exact(&mut magic).is_ok() && &magic == WVID_MAGIC
}

fn wvid_tile_dims(w: u32, h: u32, tile: u32, tx: u32, ty: u32) -> (u32, u32) {
    (tile.min(w - tx * tile), tile.min(h - ty * tile))
}

/// Pack one NV12 tile (luma rows, then interleaved chroma rows) into a
/// contiguous buffer for compression/storage.
fn tile_raw(frame: &[u8], w: u32, h: u32, tx: u32, ty: u32, tile: u32) -> Vec<u8> {
    let (tw, th) = wvid_tile_dims(w, h, tile, tx, ty);
    let (x0, y0) = (tx * tile, ty * tile);
    let mut out = Vec::with_capacity((tw * th * 3 / 2) as usize);
    for row in 0..th {
        let off = ((y0 + row) * w + x0) as usize;
        out.extend_from_slice(&frame[off..off + tw as usize]);
    }
    let uv_base = (w * h) as usize;
    for row in 0..th / 2 {
        let off = uv_base + (((y0 / 2) + row) * w + x0) as usize;
        out.extend_from_slice(&frame[off..off + tw as usize]);
    }
    out
}

fn scatter_tile(cur: &mut [u8], w: u32, h: u32, tx: u32, ty: u32, tile: u32, raw: &[u8]) {
    let (tw, th) = wvid_tile_dims(w, h, tile, tx, ty);
    let (x0, y0) = (tx * tile, ty * tile);
    let mut src = 0usize;
    for row in 0..th {
        let off = ((y0 + row) * w + x0) as usize;
        cur[off..off + tw as usize].copy_from_slice(&raw[src..src + tw as usize]);
        src += tw as usize;
    }
    let uv_base = (w * h) as usize;
    for row in 0..th / 2 {
        let off = uv_base + (((y0 / 2) + row) * w + x0) as usize;
        cur[off..off + tw as usize].copy_from_slice(&raw[src..src + tw as usize]);
        src += tw as usize;
    }
}

fn encode_wvid_frame(
    frame: &[u8],
    stored: &mut [u8],
    w: u32,
    h: u32,
    tile: u32,
) -> Vec<u8> {
    let tiles_x = w.div_ceil(tile);
    let tiles_y = h.div_ceil(tile);
    let bitmap_len = ((tiles_x * tiles_y) as usize).div_ceil(8);
    let mut out = vec![0u8; bitmap_len];
    let mut body: Vec<u8> = Vec::new();
    for ty in 0..tiles_y {
        for tx in 0..tiles_x {
            let raw = tile_raw(frame, w, h, tx, ty, tile);
            let praw = tile_raw(stored, w, h, tx, ty, tile);
            if tile_dirty(&raw, &praw) {
                let t = (ty * tiles_x + tx) as usize;
                out[t / 8] |= 1 << (t % 8);
                let comp = zstd::bulk::compress(&raw, 3).expect("zstd compress in-memory");
                body.extend_from_slice(&(comp.len() as u32).to_le_bytes());
                body.extend_from_slice(&comp);
                scatter_tile(stored, w, h, tx, ty, tile, &raw);
            }
        }
    }
    out.extend_from_slice(&body);
    out
}

struct WvidPlayer {
    frame_dur: Duration,
    file: std::fs::File,
    width: u32,
    height: u32,
    frame_count: u32,
    tile: u32,
    tiles_x: u32,
    tiles_y: u32,
    matrix: YuvMatrix,
    index: Vec<(u64, u32)>,
    cur: Vec<u8>,
    cur_idx: i64,
}

impl WvidPlayer {
    fn frame_dur(&self) -> Duration {
        self.frame_dur
    }

    fn reconstruct(&mut self, seq: u64) -> Result<(LiveFrame, bool), String> {
        use std::os::unix::fs::FileExt;
        let idx = (seq % self.frame_count as u64) as usize;
        if idx as i64 == self.cur_idx {
            return Ok((self.current_frame(), false));
        }
        if (idx as i64) < self.cur_idx {
            self.cur.iter_mut().for_each(|b| *b = 0);
            self.cur_idx = -1;
        }
        let mut changed = false;
        while (self.cur_idx + 1) as usize <= idx {
            let f = (self.cur_idx + 1) as usize;
            let (off, len) = self.index[f];
            let mut payload = vec![0u8; len as usize];
            self.file
                .read_exact_at(&mut payload, off)
                .map_err(|e| format!("cannot read .wvid frame {f}: {e}"))?;
            let any = self.apply_payload(f, &payload)?;
            if f == idx {
                changed = any;
            }
            self.cur_idx = f as i64;
        }
        Ok((self.current_frame(), changed))
    }

    /// Decompress one frame payload's dirty tiles into `cur`. Tiles are
    /// independent: decompression fans out over scoped threads (a full
    /// 1440p frame is ~920 tiles; serial zstd calls capped presentation
    /// near 48fps), scatter stays sequential.
    fn apply_payload(&mut self, f: usize, payload: &[u8]) -> Result<bool, String> {
        let bitmap_len = ((self.tiles_x * self.tiles_y) as usize).div_ceil(8);
        let bitmap = &payload[..bitmap_len];
        let mut jobs: Vec<(usize, std::ops::Range<usize>)> = Vec::new();
        let mut cursor = bitmap_len;
        for ty in 0..self.tiles_y {
            for tx in 0..self.tiles_x {
                let t = (ty * self.tiles_x + tx) as usize;
                if bitmap[t / 8] >> (t % 8) & 1 == 0 {
                    continue;
                }
                let clen =
                    u32::from_le_bytes(payload[cursor..cursor + 4].try_into().unwrap()) as usize;
                cursor += 4;
                jobs.push((t, cursor..cursor + clen));
                cursor += clen;
            }
        }
        if jobs.is_empty() {
            return Ok(false);
        }
        let mut raws: Vec<Vec<u8>> = jobs
            .iter()
            .map(|(t, _)| {
                let tx = (*t as u32) % self.tiles_x;
                let ty = (*t as u32) / self.tiles_x;
                let (tw, th) = wvid_tile_dims(self.width, self.height, self.tile, tx, ty);
                vec![0u8; (tw * th * 3 / 2) as usize]
            })
            .collect();
        let decompress = |jobs: &[(usize, std::ops::Range<usize>)],
                          raws: &mut [Vec<u8>]|
         -> Result<(), String> {
            for ((_, range), buf) in jobs.iter().zip(raws.iter_mut()) {
                let written = zstd::bulk::decompress_to_buffer(&payload[range.clone()], buf)
                    .map_err(|e| format!("corrupt .wvid frame {f}: {e}"))?;
                if written != buf.len() {
                    return Err(format!("corrupt .wvid frame {f}: tile size mismatch"));
                }
            }
            Ok(())
        };
        if jobs.len() >= 32 {
            let chunk = jobs.len().div_ceil(4);
            std::thread::scope(|scope| -> Result<(), String> {
                let mut handles = Vec::new();
                for (job_chunk, raw_chunk) in jobs.chunks(chunk).zip(raws.chunks_mut(chunk)) {
                    handles.push(scope.spawn(move || decompress(job_chunk, raw_chunk)));
                }
                for h in handles {
                    h.join().expect("wvid decompress worker panicked")?;
                }
                Ok(())
            })?;
        } else {
            decompress(&jobs, &mut raws)?;
        }
        for ((t, _), raw) in jobs.iter().zip(raws.iter()) {
            let tx = (*t as u32) % self.tiles_x;
            let ty = (*t as u32) / self.tiles_x;
            scatter_tile(&mut self.cur, self.width, self.height, tx, ty, self.tile, raw);
        }
        Ok(true)
    }

    fn current_frame(&self) -> LiveFrame {
        LiveFrame::Nv12 {
            width: self.width,
            height: self.height,
            data: Arc::new(self.cur.clone()),
            matrix: self.matrix,
        }
    }
}

/// Playback handle: the player state lives on a decoder thread feeding a
/// capacity-1 channel, exactly like the video path — the event loop only
/// ever drains the newest frame.
struct WvidSource {
    width: u32,
    height: u32,
    frame_dur: Duration,
    rx: std::sync::mpsc::Receiver<(u64, LiveFrame)>,
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl WvidPlayer {
    fn open(path: &Path) -> Result<WvidPlayer, String> {
        use std::os::unix::fs::FileExt;
        let file = std::fs::File::open(path)
            .map_err(|e| format!("cannot open {}: {e}", path.display()))?;
        let mut hdr = [0u8; 64];
        file.read_exact_at(&mut hdr, 0)
            .map_err(|e| format!("cannot read {}: {e}", path.display()))?;
        if &hdr[..8] != WVID_MAGIC {
            return Err(format!("{} is not a .wvid file", path.display()));
        }
        let rd = |off: usize| u32::from_le_bytes(hdr[off..off + 4].try_into().unwrap());
        if rd(8) != WVID_VERSION {
            return Err(format!("{}: unsupported .wvid version {}", path.display(), rd(8)));
        }
        let (width, height, tile, count) = (rd(12), rd(16), rd(28), rd(32));
        if width == 0 || height == 0 || count == 0 || tile == 0 {
            return Err(format!("{}: empty .wvid file", path.display()));
        }
        let index_offset = u64::from_le_bytes(hdr[40..48].try_into().unwrap());
        let index_offset = if index_offset == 0 { WVID_HEADER } else { index_offset };
        let mut index_bytes = vec![0u8; count as usize * 12];
        file.read_exact_at(&mut index_bytes, index_offset)
            .map_err(|e| format!("cannot read {} index: {e}", path.display()))?;
        let index: Vec<(u64, u32)> = index_bytes
            .chunks_exact(12)
            .map(|c| {
                (
                    u64::from_le_bytes(c[..8].try_into().unwrap()),
                    u32::from_le_bytes(c[8..].try_into().unwrap()),
                )
            })
            .collect();
        let frame_dur = if count <= 1 {
            Duration::from_secs(86_400)
        } else {
            Duration::from_micros(rd(24).max(1) as u64)
        };
        let flags = hdr[36];
        let matrix = YuvMatrix { bt709: flags & 1 != 0, full_range: flags & 2 != 0 };
        Ok(WvidPlayer {
            frame_dur,
            file,
            width,
            height,
            frame_count: count,
            tile,
            tiles_x: width.div_ceil(tile),
            tiles_y: height.div_ceil(tile),
            matrix,
            index,
            cur: vec![0u8; width as usize * height as usize * 3 / 2],
            cur_idx: -1,
        })
    }
}

impl WvidSource {
    fn open(path: &Path) -> Result<WvidSource, String> {
        let player = WvidPlayer::open(path)?;
        let (width, height, frame_dur) = (player.width, player.height, player.frame_dur());
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let thread_stop = stop.clone();
        let handle = std::thread::spawn(move || wvid_loop(player, thread_stop, tx));
        Ok(WvidSource {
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

    fn try_recv_latest(&mut self) -> Result<Option<(u64, LiveFrame)>, String> {
        let mut latest = None;
        loop {
            match self.rx.try_recv() {
                Ok(item) => latest = Some(item),
                Err(std::sync::mpsc::TryRecvError::Empty) => break,
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    return Err("wvid decoder thread exited".to_string())
                }
            }
        }
        Ok(latest)
    }
}

impl Drop for WvidSource {
    fn drop(&mut self) {
        self.stop.store(true, std::sync::atomic::Ordering::Relaxed);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

/// Player thread: reconstruct frames sequentially (tiles are independent
/// within a frame; frames depend on the previous reconstruction), send
/// only changed ones into the capacity-1 channel. Unchanged frames pace
/// the loop by sleeping one frame duration instead of spinning.
fn wvid_loop(
    mut player: WvidPlayer,
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
    tx: std::sync::mpsc::SyncSender<(u64, LiveFrame)>,
) {
    use std::sync::atomic::Ordering;
    let frame_dur = player.frame_dur();
    let mut seq: u64 = 0;
    // Small local prefetch queue: reconstructing ahead while queued frames
    // drain hides the loop-wrap cost (frame 0 is a full-frame rebuild) and
    // decompression bursts behind one channel slot.
    let mut queue: std::collections::VecDeque<(u64, LiveFrame)> = std::collections::VecDeque::new();
    while !stop.load(Ordering::Relaxed) {
        if let Some(front) = queue.front().cloned() {
            match tx.try_send(front) {
                Ok(()) => {
                    queue.pop_front();
                }
                Err(std::sync::mpsc::TrySendError::Full(_)) => {}
                Err(std::sync::mpsc::TrySendError::Disconnected(_)) => return,
            }
        }
        if queue.len() >= 6 {
            std::thread::sleep(Duration::from_millis(2));
            continue;
        }
        let (frame, changed) = match player.reconstruct(seq) {
            Ok(x) => x,
            Err(_) => return,
        };
        if changed {
            queue.push_back((seq, frame));
        } else if queue.is_empty() {
            // Static stretch: pace by content clock instead of spinning
            // through the file.
            std::thread::sleep(frame_dur.min(Duration::from_millis(100)));
        }
        seq += 1;
    }
}

/// Pre-render a video/gif into a `.wvid` file: display-size NV12 tiles,
/// only changed tiles stored (zstd). Playback then needs no ffmpeg process
/// and no per-frame decode — see `WvidSource`.
pub fn render(input: &Path, output: &Path, scale: f32) -> Result<String, String> {
    use std::io::{Seek, SeekFrom, Write};
    if !(scale > 0.0 && scale <= 1.0) {
        return Err("--scale must be in (0, 1]".to_string());
    }
    let (src_width, src_height, frame_dur, matrix) = probe(input)?;
    let (mut width, mut height) = fit_dims(
        src_width,
        src_height,
        Some((
            ((src_width as f32 * scale).round() as u32).max(2),
            ((src_height as f32 * scale).round() as u32).max(2),
        )),
    );
    width = (width & !1).max(2);
    height = (height & !1).max(2);
    let attempts = decode_attempts();
    let mut file = std::fs::File::create(output)
        .map_err(|e| format!("cannot create {}: {e}", output.display()))?;
    let mut header = [0u8; 64];
    header[..8].copy_from_slice(WVID_MAGIC);
    let put = |hdr: &mut [u8; 64], off: usize, v: u32| {
        hdr[off..off + 4].copy_from_slice(&v.to_le_bytes())
    };
    put(&mut header, 8, WVID_VERSION);
    put(&mut header, 12, width);
    put(&mut header, 16, height);
    put(&mut header, 20, 1_000_000);
    put(&mut header, 24, frame_dur.as_micros().min(u32::MAX as u128) as u32);
    put(&mut header, 28, WVID_TILE);
    put(&mut header, 32, 0);
    header[36] = (if matrix.bt709 { 1 } else { 0 }) | (if matrix.full_range { 2 } else { 0 });
    file.write_all(&header).map_err(|e| format!("cannot write {}: {e}", output.display()))?;
    let frame_bytes = width as usize * height as usize * 3 / 2;
    let mut index: Vec<(u64, u32)> = Vec::new();
    let mut stored = vec![0u8; frame_bytes];
    let mut rendered = false;
    for attempt in &attempts {
        let Some(mut child) =
            spawn_ffmpeg(attempt, input, width, height, src_width, src_height, true, false)
        else {
            continue;
        };
        let mut reader = BufReader::new(child.stdout.take().expect("stdout was piped"));
        let start_pos = file
            .stream_position()
            .map_err(|e| format!("cannot write {}: {e}", output.display()))?;
        let mut buf = vec![0u8; frame_bytes];
        let mut produced: u64 = 0;
        while reader.read_exact(&mut buf).is_ok() {
            let payload = encode_wvid_frame(&buf, &mut stored, width, height, WVID_TILE);
            let off = file
                .stream_position()
                .map_err(|e| format!("cannot write {}: {e}", output.display()))?;
            file.write_all(&payload)
                .map_err(|e| format!("cannot write {}: {e}", output.display()))?;
            index.push((off, payload.len() as u32));
            produced += 1;
            if produced % 240 == 0 {
                eprintln!("welp render: {produced} frames");
            }
        }
        let _ = child.kill();
        let _ = child.wait();
        if produced > 0 {
            rendered = true;
            break;
        }
        file.seek(SeekFrom::Start(start_pos))
            .map_err(|e| format!("cannot write {}: {e}", output.display()))?;
        file.set_len(start_pos)
            .map_err(|e| format!("cannot write {}: {e}", output.display()))?;
        index.clear();
        stored.iter_mut().for_each(|b| *b = 0);
    }
    if !rendered {
        return Err(format!(
            "no frames decoded from {} ({FFMPEG_HINT})",
            input.display()
        ));
    }
    let index_offset = file
        .stream_position()
        .map_err(|e| format!("cannot write {}: {e}", output.display()))?;
    for (off, len) in &index {
        file.write_all(&off.to_le_bytes())
            .and_then(|_| file.write_all(&len.to_le_bytes()))
            .map_err(|e| format!("cannot write {}: {e}", output.display()))?;
    }
    file.seek(SeekFrom::Start(40))
        .and_then(|_| file.write_all(&index_offset.to_le_bytes()))
        .and_then(|_| file.seek(SeekFrom::Start(32)))
        .and_then(|_| file.write_all(&(index.len() as u32).to_le_bytes()))
        .map_err(|e| format!("cannot write {}: {e}", output.display()))?;
    let total = file.metadata().map(|m| m.len()).unwrap_or(0);
    Ok(format!(
        "rendered {} frames {width}x{height} -> {} ({total} bytes)",
        index.len(),
        output.display()
    ))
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

    #[test]
    fn tile_pack_scatter_roundtrip() {
        let (w, h) = (128u32, 64u32);
        let mut frame = vec![0u8; (w * h * 3 / 2) as usize];
        for (i, b) in frame.iter_mut().enumerate() {
            *b = (i % 251) as u8;
        }
        let raw = tile_raw(&frame, w, h, 1, 0, 64);
        assert_eq!(raw.len(), 64 * 64 * 3 / 2);
        let mut back = vec![0u8; frame.len()];
        scatter_tile(&mut back, w, h, 1, 0, 64, &raw);
        // The scattered tile region must equal the original region.
        let expect = tile_raw(&back, w, h, 1, 0, 64);
        assert_eq!(raw, expect);
        // Neighbouring tile untouched (still zero).
        let neigh = tile_raw(&back, w, h, 0, 0, 64);
        assert!(neigh.iter().all(|&b| b == 0));
    }

    #[test]
    fn tile_dirty_catches_bright_slivers() {
        // One full 64x64 tile's raw size; a 2px-wide bright sliver is
        // ~128 changed bytes by >32 (~2% here, far less in a real tile —
        // use a larger canvas so the fraction tests are the deciding ones).
        let n = 1024 * 1024;
        let base = vec![16u8; n];
        // Identical and encoder-noise-sized changes stay clean.
        assert!(!tile_dirty(&base, &base));
        let mut noise = base.clone();
        for b in noise.iter_mut().take(1000) {
            *b = 24; // +8 everywhere on 0.1% of bytes: below every test
        }
        assert!(!tile_dirty(&noise, &base));
        // Bright sliver: 0.2% of bytes jump by 200. Mean (~0.4) and the
        // >16 fraction (0.2% < 1%) both pass, but >32 fraction (0.2% >
        // 0.1%) must catch it — this was the streak-ghost artifact.
        let mut sliver = base.clone();
        for b in sliver.iter_mut().take(n / 500) {
            *b = 216;
        }
        assert!(tile_dirty(&sliver, &base), "bright sliver must be dirty");
        // One moderately strong pixel (diff 40: above >20/>32, below the
        // any-byte >48 test, and far below every fraction) stays clean.
        let mut speck = base.clone();
        speck[0] = 56;
        assert!(!tile_dirty(&speck, &base));
        // A few hundred bytes differing by 24: mean and >16 fraction pass,
        // the >20 fraction (>0.02%) alone catches them.
        let mut mid = base.clone();
        for b in mid.iter_mut().take(300) {
            *b = 40;
        }
        assert!(tile_dirty(&mid, &base), "moderate speck field must be dirty");
        // Any single byte differing by >48 is dirty on its own.
        let mut hot = base.clone();
        hot[0] = 216;
        assert!(tile_dirty(&hot, &base), "single hot byte must be dirty");
        // Broad subtle change still caught by the mean test.
        let mut broad = base.clone();
        for b in broad.iter_mut() {
            *b = 20; // +4 everywhere: mean 4 > 1.5
        }
        assert!(tile_dirty(&broad, &base));
    }

    #[test]
    fn wvid_render_roundtrip_and_duplicate_skip() {
        if Command::new("ffmpeg").arg("-version").output().is_err()
            || Command::new("ffprobe").arg("-version").output().is_err()
        {
            eprintln!("skipping wvid test: ffmpeg unavailable");
            return;
        }
        let dir = std::env::temp_dir().join(format!("welp-wvid-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let segments = dir.join("segments.mp4");
        let status = Command::new("ffmpeg")
            .args([
                "-y", "-v", "error",
                "-f", "lavfi", "-i", "color=c=red:s=64x64:r=10:d=1",
                "-f", "lavfi", "-i", "color=c=blue:s=64x64:r=10:d=1",
                "-filter_complex", "[0][1]concat=n=2:v=1:a=0,format=yuv420p",
                "-c:v", "libx264", "-pix_fmt", "yuv420p",
            ])
            .arg(&segments)
            .status()
            .unwrap();
        assert!(status.success(), "ffmpeg fixture generation failed");
        let wvid = dir.join("segments.wvid");
        let summary = render(&segments, &wvid, 1.0).unwrap();
        assert!(summary.contains("20 frames"), "{summary}");
        let mut anim = Animation::open(&wvid, None, false).unwrap().expect("wvid animates");
        let f0 = wait_frame(&mut anim);
        assert!(matches!(f0.1, LiveFrame::Nv12 { .. }), "wvid frames are NV12");
        assert!(f0.1.pixel(32, 32)[0] > 200, "expected red first, got {:?}", f0.1.pixel(32, 32));
        let mut f = f0;
        let mut saw_blue = false;
        while f.0 < 25 {
            f = wait_frame(&mut anim);
            if f.1.pixel(32, 32)[2] > 200 {
                saw_blue = true;
                break;
            }
        }
        assert!(saw_blue, "never saw blue (last seq {}, px {:?})", f.0, f.1.pixel(32, 32));

        // Static clip: identical frames encode to zero dirty tiles and
        // playback reports them as duplicates (no paint).
        let solid = dir.join("solid.mp4");
        let status = Command::new("ffmpeg")
            .args(["-y", "-v", "error", "-f", "lavfi", "-i", "color=c=red:s=64x64:r=10:d=1"])
            .arg(&solid)
            .status()
            .unwrap();
        assert!(status.success());
        let solid_wvid = dir.join("solid.wvid");
        render(&solid, &solid_wvid, 1.0).unwrap();
        let mut anim = Animation::open(&solid_wvid, None, false).unwrap().expect("static wvid opens");
        let _first = wait_frame(&mut anim);
        let dup = anim.frame_at(anim.start + Duration::from_millis(350)).unwrap();
        assert!(dup.is_none(), "static .wvid frame must be skipped as duplicate");
        let _ = std::fs::remove_dir_all(&dir);
    }

}
