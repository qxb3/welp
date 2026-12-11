//! CPU backend: software blending into `wl_shm` buffers.
//!
//! Used when EGL is unavailable (`--backend cpu`) and also useful to compare against
//! the GPU path. Wallpapers are decoded once and pre-scaled once per output size, so a
//! frame is a pure blend over two tightly packed RGBA buffers; rows are fanned out over
//! the available cores. Like the GPU path, a static wallpaper stops the loop entirely.

use std::collections::HashMap;
use std::os::fd::{AsFd, AsRawFd, FromRawFd, OwnedFd};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use wayland_client::protocol::{
    wl_buffer::WlBuffer,
    wl_shm::{Format, WlShm},
    wl_shm_pool::WlShmPool,
};
use wayland_client::{Dispatch, QueueHandle};

use crate::anim::{nv12_to_rgba, LiveFrame};
use crate::imageutil::{self, Image};
use crate::transition::{self, Builtin, Order};

use crate::gl_painter::Scene;

const MAX_SCALED: usize = 6;

/// Cache key for pre-scaled wallpapers: (path, frame sequence, w, h).
/// Sequence 0 is a still; animated frames carry their live sequence.
type ScaledKey = (PathBuf, u64, u32, u32);
const MAX_ORIGINALS: usize = 3;

pub struct CpuPainter {
    shm: WlShm,
    surfaces: HashMap<usize, CpuSurface>,
    originals: HashMap<PathBuf, Arc<Image>>,
    scaled: HashMap<ScaledKey, (Arc<Image>, u64)>,
    /// Current decoded frame per animated path, pushed by the daemon.
    live: HashMap<PathBuf, (u64, LiveFrame)>,
    clock: u64,
    threads: usize,
    order: Order,
    info: String,
}

struct Mmap {
    ptr: *mut u8,
    len: usize,
}

impl Mmap {
    fn new(fd: &OwnedFd, len: usize) -> Result<Mmap, String> {
        // SAFETY: a freshly sized memfd is mapped shared read/write for `len` bytes and
        // unmapped in Drop.
        let ptr = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                len,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                fd.as_raw_fd(),
                0,
            )
        };
        if ptr == libc::MAP_FAILED {
            return Err(format!("mmap failed: {}", std::io::Error::last_os_error()));
        }
        Ok(Mmap { ptr: ptr as *mut u8, len })
    }

    fn as_mut(&mut self) -> &mut [u8] {
        // SAFETY: mapped for `len` bytes and only borrowed for this painter's lifetime.
        unsafe { std::slice::from_raw_parts_mut(self.ptr, self.len) }
    }
}

impl Drop for Mmap {
    fn drop(&mut self) {
        // SAFETY: ptr/len are exactly what mmap returned.
        unsafe {
            libc::munmap(self.ptr as *mut libc::c_void, self.len);
        }
    }
}

struct CpuSurface {
    buffers: Vec<WlBuffer>,
    map: Mmap,
    width: i32,
    height: i32,
    frame_bytes: usize,
    front: usize,
}

impl CpuPainter {
    pub fn new(shm: WlShm) -> CpuPainter {
        let threads = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(1)
            .min(8);
        let order = if cfg!(target_endian = "little") { Order::Bgra } else { Order::Rgba };
        CpuPainter {
            shm,
            surfaces: HashMap::new(),
            originals: HashMap::new(),
            scaled: HashMap::new(),
            live: HashMap::new(),
            clock: 0,
            threads,
            order,
            info: format!("software, {} thread{}", threads, if threads == 1 { "" } else { "s" }),
        }
    }

    pub fn info(&self) -> &str {
        &self.info
    }

    /// Allocate (or resize) the double buffer for one output. Sizes are buffer pixels.
    pub fn ensure_surface<D>(
        &mut self,
        key: usize,
        qh: &QueueHandle<D>,
        width: i32,
        height: i32,
    ) -> Result<(), String>
    where
        D: Dispatch<WlShmPool, ()> + Dispatch<WlBuffer, ()> + 'static,
    {
        let width = width.max(1);
        let height = height.max(1);
        if let Some(surf) = self.surfaces.get(&key) {
            if surf.width == width && surf.height == height {
                return Ok(());
            }
        }
        // Old buffers must be gone before the surface is resized.
        self.surfaces.remove(&key);

        let stride = width * 4;
        let frame_bytes = (stride * height) as usize;
        let pool_size = frame_bytes * 2;

        let fd = create_memfd(pool_size)?;
        let map = Mmap::new(&fd, pool_size)?;
        let pool = self.shm.create_pool(fd.as_fd(), pool_size as i32, qh, ());

        let mut buffers = Vec::with_capacity(2);
        for i in 0..2 {
            buffers.push(pool.create_buffer(
                (i * frame_bytes) as i32,
                width,
                height,
                stride,
                Format::Xrgb8888,
                qh,
                (),
            ));
        }
        pool.destroy();

        self.surfaces.insert(
            key,
            CpuSurface { buffers, map, width, height, frame_bytes, front: 0 },
        );
        Ok(())
    }

    pub fn forget_window(&mut self, key: usize) {
        self.surfaces.remove(&key);
    }

    pub fn destroy(&mut self) {
        self.surfaces.clear();
        self.scaled.clear();
        self.originals.clear();
    }

    /// Transition name must be a built-in: arbitrary GLSL cannot run here.
    pub fn resolve(&self, name: &str) -> Result<Builtin, String> {
        Builtin::from_name(name).ok_or_else(|| {
            format!(
                "'{name}' is a custom shader and needs the GPU backend (run the daemon with --backend gl)"
            )
        })
    }

    /// Blend one frame and return the buffer that should be attached and committed.
    /// When `dump` is set the just-blended frame is also written out as a PNG.
    pub fn paint(&mut self, key: usize, scene: &Scene, dump: Option<&Path>) -> Result<WlBuffer, String> {
        let kind = self.resolve(scene.transition)?;
        // One geometry for both the blend and the source images: the sources are
        // already scaled to what this canvas samples, so the hot loop never resizes.
        let canvas = transition::Canvas {
            origin: scene.geom.origin,
            size: scene.geom.size,
            desktop: scene.desktop_size,
            scale: scene.geom.scale.max(1) as f32,
            plane: scene.plane,
            origin_px: scene.origin_px,
            direction: scene.direction,
        };
        let (src_w, src_h) = canvas.source_size();
        let to = self.scaled_for(scene.to, src_w, src_h)?;
        let from = match scene.from {
            Some(p) => self.scaled_for(p, src_w, src_h)?,
            None => to.clone(),
        };

        let Some(surf) = self.surfaces.get_mut(&key) else {
            return Err(format!("no shm surface for output {key}"));
        };
        let frame_bytes = surf.frame_bytes;
        let (w, h) = (surf.width as usize, surf.height as usize);
        let index = surf.front;
        surf.front ^= 1;
        let order = self.order;
        let threads = self.threads.max(1);
        let buffer = surf.buffers[index].clone();

        let dst = &mut surf.map.as_mut()[index * frame_bytes..(index + 1) * frame_bytes];
        blend_frame(
            kind,
            &canvas,
            scene.progress,
            &from.rgba,
            &to.rgba,
            src_w as usize,
            src_h as usize,
            w,
            h,
            dst,
            order,
            threads,
        );

        if let Some(path) = dump {
            if let Err(e) = dump_frame(dst, w, h, order, path) {
                eprintln!("welp: cannot dump frame: {e}");
            }
        }

        Ok(buffer)
    }

    /// Decode and pre-scale an image now, so the first frame does not pay for it.
    pub fn prepare(&mut self, path: &Path, w: u32, h: u32) -> Result<(), String> {
        self.scaled_for(path, w, h).map(|_| ())
    }

    /// Push a decoded animation frame for `path`.
    pub fn set_live_frame(&mut self, path: &Path, seq: u64, frame: LiveFrame) {
        self.live.insert(path.to_path_buf(), (seq, frame));
    }

    fn scaled_for(&mut self, path: &Path, bw: u32, bh: u32) -> Result<Arc<Image>, String> {
        let (bw, bh) = (bw.max(1), bh.max(1));
        let (seq, live_img) = match self.live.get(path) {
            Some((seq, img)) => (*seq, Some(img.clone())),
            None => (0, None),
        };
        let key = (path.to_path_buf(), seq, bw, bh);
        self.clock += 1;
        if let Some((img, used)) = self.scaled.get_mut(&key) {
            *used = self.clock;
            return Ok(img.clone());
        }
        let scaled: Arc<Image> = match live_img {
            // Animated frame at exactly the canvas size: no resize and no
            // pixel copy — the Arc is shared straight into the cache.
            // (NV12 frames convert here; GPU backends convert in-shader.)
            Some(LiveFrame::Rgba(img)) if img.width == bw && img.height == bh => img,
            Some(LiveFrame::Rgba(img)) => Arc::new(imageutil::resize_cover(&img, bw, bh)),
            Some(LiveFrame::Nv12 { width, height, data, matrix }) => {
                let img = nv12_to_rgba(&data, width, height, matrix);
                if width == bw && height == bh {
                    Arc::new(img)
                } else {
                    Arc::new(imageutil::resize_cover(&img, bw, bh))
                }
            }
            None => {
                let original = self.original_for(path)?;
                Arc::new(imageutil::resize_cover(&original, bw, bh))
            }
        };
        self.scaled.insert(key, (scaled.clone(), self.clock));
        self.evict_scaled();
        Ok(scaled)
    }

    fn original_for(&mut self, path: &Path) -> Result<Arc<Image>, String> {
        if let Some(img) = self.originals.get(path) {
            return Ok(img.clone());
        }
        let img = Arc::new(imageutil::load(path)?);
        self.originals.insert(path.to_path_buf(), img.clone());
        if self.originals.len() > MAX_ORIGINALS {
            let keep: Vec<PathBuf> = self
                .originals
                .iter()
                .filter(|(_, i)| Arc::strong_count(i) > 1)
                .map(|(p, _)| p.clone())
                .collect();
            let victim = self
                .originals
                .iter()
                .map(|(p, i)| (p.clone(), Arc::strong_count(i), i.width * i.height))
                .filter(|(p, count, _)| *count == 1 && !keep.contains(p))
                .min_by_key(|(_, _, px)| *px)
                .map(|(p, _, _)| p);
            if let Some(v) = victim {
                self.originals.remove(&v);
            }
        }
        Ok(img)
    }

    fn evict_scaled(&mut self) {
        if self.scaled.len() > MAX_SCALED {
            let mut victims: Vec<(ScaledKey, u64, u32)> = self
                .scaled
                .iter()
                .filter(|(_, (img, _))| Arc::strong_count(img) == 1)
                .map(|(k, (img, used))| (k.clone(), *used, img.width * img.height))
                .collect();
            victims.sort_by_key(|(_, used, _)| *used);
            for (key, _, _) in victims {
                if self.scaled.len() <= MAX_SCALED {
                    break;
                }
                self.scaled.remove(&key);
            }
        }
    }

}

/// Convert a packed output buffer to RGBA and save it as a PNG.
fn dump_frame(
    src: &[u8],
    w: usize,
    h: usize,
    order: Order,
    path: &Path,
) -> Result<(), String> {
    let mut rgba = Vec::with_capacity(w * h * 4);
    for px in src.chunks_exact(4) {
        match order {
            Order::Rgba => rgba.extend_from_slice(&[px[0], px[1], px[2], 255]),
            Order::Bgra => rgba.extend_from_slice(&[px[2], px[1], px[0], 255]),
        }
    }
    image::save_buffer(path, &rgba, w as u32, h as u32, image::ColorType::Rgba8)
        .map_err(|e| format!("{}: {e}", path.display()))
}

fn create_memfd(size: usize) -> Result<OwnedFd, String> {
    let name = c"welp-shm";
    // SAFETY: memfd_create returns a new fd owned by us.
    let fd = unsafe { libc::memfd_create(name.as_ptr(), libc::MFD_CLOEXEC) };
    if fd < 0 {
        return Err(format!("memfd_create failed: {}", std::io::Error::last_os_error()));
    }
    // SAFETY: fd is a fresh descriptor we own.
    let fd = unsafe { OwnedFd::from_raw_fd(fd) };
    // SAFETY: fd is valid and we truncate to the requested size.
    let rc = unsafe { libc::ftruncate(fd.as_raw_fd(), size as libc::off_t) };
    if rc != 0 {
        return Err(format!("ftruncate failed: {}", std::io::Error::last_os_error()));
    }
    Ok(fd)
}

/// Split rows across threads and blend in place.
#[allow(clippy::too_many_arguments)]
fn blend_frame(
    kind: Builtin,
    canvas: &transition::Canvas,
    progress: f32,
    from: &[u8],
    to: &[u8],
    src_w: usize,
    src_h: usize,
    w: usize,
    h: usize,
    dst: &mut [u8],
    order: Order,
    threads: usize,
) {
    if h == 0 || w == 0 {
        return;
    }
    let stride = w * 4;
    let usable = threads.min(h / 32).max(1);
    if usable == 1 {
        transition::blend_rows(
            kind, canvas, progress, from, to, src_w, src_h, w, h, 0, h, dst, order,
        );
        return;
    }
    let rows = h.div_ceil(usable);
    std::thread::scope(|scope| {
        for (chunk_idx, chunk) in dst.chunks_mut(rows * stride).enumerate() {
            let y0 = chunk_idx * rows;
            let y1 = (y0 + rows).min(h);
            scope.spawn(move || {
                transition::blend_rows(
                    kind, canvas, progress, from, to, src_w, src_h, w, h, y0, y1, chunk, order,
                );
            });
        }
    });
}
