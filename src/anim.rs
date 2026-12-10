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
use std::process::{Child, Command, Stdio};
use std::rc::Rc;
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

fn is_gif(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .map(|e| e.eq_ignore_ascii_case("gif"))
        .unwrap_or(false)
}

/// One running animation: a source plus the clock it started on.
pub struct Animation {
    source: Source,
    start: Instant,
    last_seq: Option<u64>,
}

impl Animation {
    /// Open the file at `path`. `Ok(None)` means "not actually animated"
    /// (single-frame GIF) and the caller should treat it as a still.
    pub fn open(path: &Path) -> Result<Option<Animation>, String> {
        Ok(Source::open(path)?.map(|source| Animation {
            source,
            start: Instant::now(),
            last_seq: None,
        }))
    }

    /// The frame due at `now`, if it is newer than the last one returned.
    pub fn frame_at(&mut self, now: Instant) -> Result<Option<(u64, Rc<Image>)>, String> {
        let elapsed = now.saturating_duration_since(self.start);
        let (seq, _, _) = self.source.timing(elapsed);
        if self.last_seq == Some(seq) {
            return Ok(None);
        }
        let image = self.source.frame_for_seq(seq)?;
        self.last_seq = Some(seq);
        Ok(Some((seq, image)))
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
    fn open(path: &Path) -> Result<Option<Source>, String> {
        if is_gif(path) {
            Ok(GifSource::open(path)?.map(Source::Gif))
        } else {
            Ok(Some(Source::Video(VideoSource::open(path)?)))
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

    fn frame_for_seq(&mut self, seq: u64) -> Result<Rc<Image>, String> {
        match self {
            Source::Gif(g) => g.frame_for_seq(seq),
            Source::Video(v) => v.frame_for_seq(seq),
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
    frames: Vec<Option<Rc<Image>>>,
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
    fn open(path: &Path) -> Result<Option<GifSource>, String> {
        let mut delays: Vec<Duration> = Vec::new();
        let mut frames: Vec<Option<Rc<Image>>> = Vec::new();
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
                    frames.push(Some(Rc::new(Image {
                        width: buffer.width(),
                        height: buffer.height(),
                        rgba: buffer.as_raw().clone(),
                    })));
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

    fn frame_for_seq(&mut self, seq: u64) -> Result<Rc<Image>, String> {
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
                        let img = Rc::new(Image {
                            width: buffer.width(),
                            height: buffer.height(),
                            rgba: buffer.as_raw().clone(),
                        });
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
    path: PathBuf,
    width: u32,
    height: u32,
    frame_dur: Duration,
    child: Option<Child>,
    reader: Option<BufReader<std::process::ChildStdout>>,
    /// Absolute sequence number of the decoder's current frame position.
    base_seq: u64,
    /// Frames already consumed in the current ffmpeg pass.
    pos_in_pass: u64,
    restarts_without_read: usize,
}

const FFMPEG_HINT: &str =
    "video wallpapers need ffmpeg/ffprobe in PATH (install the ffmpeg package)";

impl VideoSource {
    fn open(path: &Path) -> Result<VideoSource, String> {
        let (width, height, frame_dur) = probe(path)?;
        Ok(VideoSource {
            path: path.to_path_buf(),
            width,
            height,
            frame_dur,
            child: None,
            reader: None,
            base_seq: 0,
            pos_in_pass: 0,
            restarts_without_read: 0,
        })
    }

    fn timing(&self, elapsed: Duration) -> (u64, usize, Duration) {
        let step = self.frame_dur.as_nanos().max(1);
        let idx = elapsed.as_nanos() / step;
        let until = Duration::from_nanos((step - elapsed.as_nanos() % step) as u64);
        (idx as u64, 0, until)
    }

    fn spawn(&mut self) -> Result<(), String> {
        self.kill_child();
        let mut child = Command::new("ffmpeg")
            .args(["-v", "error", "-i"])
            .arg(&self.path)
            .args(["-f", "rawvideo", "-pix_fmt", "rgba", "pipe:1"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| format!("cannot start ffmpeg: {e}; {FFMPEG_HINT}"))?;
        let stdout = child.stdout.take().expect("stdout was piped");
        self.reader = Some(BufReader::new(stdout));
        self.child = Some(child);
        self.pos_in_pass = 0;
        Ok(())
    }

    fn kill_child(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
        self.reader = None;
    }

    /// Read exactly one frame's worth of RGBA; `false` at end of stream.
    fn read_frame_into(&mut self, buf: &mut [u8]) -> bool {
        match self.reader.as_mut() {
            Some(reader) => match reader.read_exact(buf) {
                Ok(()) => {
                    self.pos_in_pass += 1;
                    self.restarts_without_read = 0;
                    true
                }
                Err(_) => false,
            },
            None => false,
        }
    }

    fn frame_for_seq(&mut self, seq: u64) -> Result<Rc<Image>, String> {
        let frame_bytes = self.width as usize * self.height as usize * 4;
        let mut buf = vec![0u8; frame_bytes];
        loop {
            if self.reader.is_none() || seq < self.base_seq {
                self.base_seq = seq;
                self.spawn()?;
            }
            let rel = seq - self.base_seq;
            if self.pos_in_pass > rel {
                // Asked for a frame behind the decoder: restart at `seq`.
                self.base_seq = seq;
                self.spawn()?;
                continue;
            }
            let ok = if self.pos_in_pass == rel {
                if self.read_frame_into(&mut buf) {
                    return Ok(Rc::new(Image {
                        width: self.width,
                        height: self.height,
                        rgba: buf,
                    }));
                }
                false
            } else {
                // Skip forward, discarding.
                self.read_frame_into(&mut buf)
            };
            if !ok {
                // End of this ffmpeg pass: loop. `base_seq` advances by the
                // frames the pass actually produced, keeping sequences
                // monotonic across loops without quadratic re-skipping.
                self.restarts_without_read += 1;
                if self.restarts_without_read > 2 {
                    return Err(format!(
                        "no decodable video frames in {}",
                        self.path.display()
                    ));
                }
                self.base_seq += self.pos_in_pass;
                self.spawn()?;
            }
        }
    }
}

impl Drop for VideoSource {
    fn drop(&mut self) {
        self.kill_child();
    }
}

/// `ffprobe` for (width, height, frame duration) of the first video stream.
fn probe(path: &Path) -> Result<(u32, u32, Duration), String> {
    let output = Command::new("ffprobe")
        .args([
            "-v",
            "error",
            "-select_streams",
            "v:0",
            "-show_entries",
            "stream=width,height,avg_frame_rate,r_frame_rate",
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
    let mut frame_dur = Duration::from_secs_f64(1.0 / 30.0);
    for key in ["avg_frame_rate", "r_frame_rate"] {
        if let Some(d) = stream.get(key).and_then(|v| v.as_str()).and_then(parse_rate) {
            frame_dur = d;
            break;
        }
    }
    Ok((width, height, frame_dur))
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
            path: PathBuf::from("x.mp4"),
            width: 2,
            height: 2,
            frame_dur: Duration::from_millis(40),
            child: None,
            reader: None,
            base_seq: 0,
            pos_in_pass: 0,
            restarts_without_read: 0,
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
        let mut anim = Animation::open(&path).unwrap().expect("two-frame gif is animated");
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
        assert!(Animation::open(&path).unwrap().is_none());
        let _ = std::fs::remove_dir_all(&dir);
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
        let mut anim = Animation::open(&path).unwrap().expect("mp4 is animated");
        assert_eq!((anim.width(), anim.height()), (16, 16));
        let f0 = anim.frame_at(anim.start).unwrap().expect("first frame");
        let px = f0.1.pixel(8, 8);
        assert!(px[0] > 200 && px[1] < 80 && px[2] < 80, "expected red, got {px:?}");
        // 600 ms in: the 500 ms clip has looped; still red, newer sequence.
        let f1 = anim
            .frame_at(anim.start + Duration::from_millis(600))
            .unwrap()
            .expect("looped frame");
        let px = f1.1.pixel(8, 8);
        assert!(px[0] > 200 && px[1] < 80 && px[2] < 80, "expected red after loop, got {px:?}");
        assert!(f1.0 > f0.0);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
