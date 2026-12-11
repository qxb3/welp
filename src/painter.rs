//! The render-backend boundary.
//!
//! One trait, three implementations (`gl_painter`, `vk_painter`, `cpu_painter`).
//! The daemon holds a `Box<dyn Painter>` and never matches on the concrete
//! backend again — previously this was a hand-written dispatch enum in
//! `daemon.rs` whose every method repeated the same three-way match.
//!
//! The signatures here are the *unified* ones. Each backend's divergent
//! inherent API is adapted in its trait impl below:
//!
//! * GPU backends present internally and return `None` from `paint`; the CPU
//!   backend blends into an shm buffer and returns it for the daemon to
//!   attach (`Some(buffer)`).
//! * `prepare` takes the output geometry + desktop box + plane for every
//!   backend; GPU backends ignore them (they upload the full-size image),
//!   the CPU backend needs them to pre-scale to exactly what its canvas
//!   will sample.
//! * `validate_transition` is `preflight` (compile the shader) on GPU
//!   backends and `resolve` (must be a built-in) on CPU.

use std::path::Path;

use wayland_client::protocol::{wl_buffer::WlBuffer, wl_surface::WlSurface};
#[cfg(feature = "vulkan")]
use wayland_client::Proxy;
use wayland_client::QueueHandle;

use crate::cpu_painter::CpuPainter;
use crate::daemon::Daemon;
use crate::gl_painter::{GlPainter, OutputGeom, Scene};
use crate::anim::LiveFrame;
use crate::transition::{Canvas, Plane};
#[cfg(feature = "vulkan")]
use crate::vk_painter::VkPainter;

pub trait Painter {
    /// Renderer identification string for `welp status` / startup logs.
    fn info(&self) -> &str;
    /// Short backend name: `"gl"`, `"vulkan"`, or `"cpu"`.
    fn backend_name(&self) -> &'static str;
    /// Create or resize the drawing surface for one output.
    fn ensure(
        &mut self,
        id: usize,
        surface: &WlSurface,
        size: (u32, u32),
        scale: i32,
        qh: &QueueHandle<Daemon>,
    ) -> Result<(), String>;
    /// Paint one frame. Returns the buffer to attach on CPU, `None` when the
    /// backend presented by itself (GPU).
    fn paint(
        &mut self,
        id: usize,
        scene: &Scene,
        dump: Option<&Path>,
    ) -> Result<Option<WlBuffer>, String>;
    /// Decode/scale/upload an image up front, so the first frame of a
    /// transition does not stall on it.
    fn prepare(
        &mut self,
        path: &Path,
        geom: OutputGeom,
        desktop: (f32, f32),
        plane: Plane,
    ) -> Result<(), String>;
    /// Push a newly decoded animation frame for `path`. The next paint of
    /// that path must show this frame; backends reuse the previous frame's
    /// texture storage when the size is unchanged.
    fn set_live_frame(&mut self, path: &Path, seq: u64, frame: LiveFrame);
    /// Check a transition can run on this backend, without drawing.
    fn validate_transition(&mut self, name: &str) -> Result<(), String>;
    /// Drop one output's surface/window (hot-unplug).
    fn forget(&mut self, id: usize);
    /// Tear everything down (shutdown).
    fn destroy(&mut self);
}

/// Buffer-pixel size for an output, shared by every backend's `ensure`.
fn buffer_size(size: (u32, u32), scale: i32) -> (i32, i32) {
    OutputGeom { origin: (0.0, 0.0), size: (size.0 as f32, size.1 as f32), scale }
        .buffer_size()
}

impl Painter for GlPainter {
    fn info(&self) -> &str {
        <GlPainter>::info(self)
    }

    fn backend_name(&self) -> &'static str {
        "gl"
    }

    fn ensure(
        &mut self,
        id: usize,
        surface: &WlSurface,
        size: (u32, u32),
        scale: i32,
        _qh: &QueueHandle<Daemon>,
    ) -> Result<(), String> {
        let (bw, bh) = buffer_size(size, scale);
        <GlPainter>::ensure_window(self, id, surface, bw, bh)
    }

    fn paint(
        &mut self,
        id: usize,
        scene: &Scene,
        dump: Option<&Path>,
    ) -> Result<Option<WlBuffer>, String> {
        <GlPainter>::paint(self, id, scene, dump).map(|_| None)
    }

    fn prepare(
        &mut self,
        path: &Path,
        _geom: OutputGeom,
        _desktop: (f32, f32),
        _plane: Plane,
    ) -> Result<(), String> {
        <GlPainter>::prepare(self, path)
    }

    fn set_live_frame(&mut self, path: &Path, seq: u64, frame: LiveFrame) {
        <GlPainter>::set_live_frame(self, path, seq, frame)
    }

    fn validate_transition(&mut self, name: &str) -> Result<(), String> {
        <GlPainter>::preflight(self, name)
    }

    fn forget(&mut self, id: usize) {
        <GlPainter>::forget_window(self, id)
    }

    fn destroy(&mut self) {
        <GlPainter>::destroy(self)
    }
}

#[cfg(feature = "vulkan")]
impl Painter for VkPainter {
    fn info(&self) -> &str {
        <VkPainter>::info(self)
    }

    fn backend_name(&self) -> &'static str {
        "vulkan"
    }

    fn ensure(
        &mut self,
        id: usize,
        surface: &WlSurface,
        size: (u32, u32),
        scale: i32,
        _qh: &QueueHandle<Daemon>,
    ) -> Result<(), String> {
        let (bw, bh) = buffer_size(size, scale);
        // SAFETY: the surface belongs to this output and outlives the swapchain
        // built from it (the window is forgotten before the surface dies).
        unsafe {
            <VkPainter>::ensure_window(
                self,
                id,
                surface.id().as_ptr() as *mut _,
                bw as u32,
                bh as u32,
            )
        }
    }

    fn paint(
        &mut self,
        id: usize,
        scene: &Scene,
        dump: Option<&Path>,
    ) -> Result<Option<WlBuffer>, String> {
        <VkPainter>::paint(self, id, scene, dump).map(|_| None)
    }

    fn prepare(
        &mut self,
        path: &Path,
        _geom: OutputGeom,
        _desktop: (f32, f32),
        _plane: Plane,
    ) -> Result<(), String> {
        <VkPainter>::prepare(self, path)
    }

    fn set_live_frame(&mut self, path: &Path, seq: u64, frame: LiveFrame) {
        <VkPainter>::set_live_frame(self, path, seq, frame)
    }

    fn validate_transition(&mut self, name: &str) -> Result<(), String> {
        <VkPainter>::preflight(self, name)
    }

    fn forget(&mut self, id: usize) {
        <VkPainter>::forget_window(self, id)
    }

    fn destroy(&mut self) {
        <VkPainter>::destroy(self)
    }
}

impl Painter for CpuPainter {
    fn info(&self) -> &str {
        <CpuPainter>::info(self)
    }

    fn backend_name(&self) -> &'static str {
        "cpu"
    }

    fn ensure(
        &mut self,
        id: usize,
        _surface: &WlSurface,
        size: (u32, u32),
        scale: i32,
        qh: &QueueHandle<Daemon>,
    ) -> Result<(), String> {
        let (bw, bh) = buffer_size(size, scale);
        <CpuPainter>::ensure_surface(self, id, qh, bw, bh)
    }

    fn paint(
        &mut self,
        id: usize,
        scene: &Scene,
        dump: Option<&Path>,
    ) -> Result<Option<WlBuffer>, String> {
        <CpuPainter>::paint(self, id, scene, dump).map(Some)
    }

    fn prepare(
        &mut self,
        path: &Path,
        geom: OutputGeom,
        desktop: (f32, f32),
        plane: Plane,
    ) -> Result<(), String> {
        let canvas = Canvas {
            origin: geom.origin,
            size: geom.size,
            desktop,
            scale: geom.scale.max(1) as f32,
            plane,
            origin_px: (0.0, 0.0),
            direction: (1.0, 0.0),
        };
        let (w, h) = canvas.source_size();
        <CpuPainter>::prepare(self, path, w, h)
    }

    fn set_live_frame(&mut self, path: &Path, seq: u64, frame: LiveFrame) {
        <CpuPainter>::set_live_frame(self, path, seq, frame)
    }

    fn validate_transition(&mut self, name: &str) -> Result<(), String> {
        <CpuPainter>::resolve(self, name).map(|_| ())
    }

    fn forget(&mut self, id: usize) {
        <CpuPainter>::forget_window(self, id)
    }

    fn destroy(&mut self) {
        <CpuPainter>::destroy(self)
    }
}
