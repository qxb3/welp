//! welp — a fast, small Wayland wallpaper daemon.
//!
//! The design has three layers:
//!
//! * [`timeline`] owns the clock. Every output samples *one* clock, which is what
//!   keeps a transition in sync across monitors with different refresh rates.
//! * [`transition`] owns the look of a transition: the same eight presets exist twice,
//!   once as GLSL (GPU backend) and once as tight scalar code (CPU backend), plus any
//!   user `.frag` files found in the shader directory.
//! * [`gl_painter`], [`vk_painter`] / [`cpu_painter`] own presentation, one `wl_surface`
//!   per output. The Vulkan one is behind the `vulkan` feature, on by default; without
//!   it the binary has no `ash`/`shaderc` dependency at all.

pub mod cli;
pub mod cpu_painter;
pub mod daemon;
pub mod gl_painter;
pub mod imageutil;
pub mod ipc;
pub mod layout;
pub mod timeline;
pub mod transition;
#[cfg(feature = "vulkan")]
pub mod vk_painter;
