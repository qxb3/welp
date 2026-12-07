//! The Wayland daemon: one background layer-shell surface per output, driven by a
//! single shared clock.
//!
//! Frame pacing is the compositor's: each output requests a `wl_surface.frame`
//! callback and paints when it arrives, so a 60 Hz and a 144 Hz monitor each run at
//! their own rate while sampling the *same* transition progress. When nothing is
//! animating the loop blocks in `poll(2)` with no timeout — an idle wallpaper costs
//! exactly zero wakeups.

use std::collections::HashMap;
use std::os::raw::c_void;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use wayland_client::globals::{registry_queue_init, GlobalListContents};
use wayland_client::protocol::{
    wl_buffer::WlBuffer,
    wl_callback::WlCallback,
    wl_compositor::WlCompositor,
    wl_output::{self, WlOutput},
    wl_registry::{self, WlRegistry},
    wl_shm::WlShm,
    wl_shm_pool::WlShmPool,
    wl_surface::WlSurface,
};
use std::os::fd::{AsFd, AsRawFd};

use wayland_client::{backend::ObjectId, Connection, Dispatch, EventQueue, Proxy, QueueHandle, WEnum};
use wayland_protocols_wlr::output_management::v1::client::{
    zwlr_output_head_v1::{self, Event as HeadEvent, ZwlrOutputHeadV1},
    zwlr_output_manager_v1::{self, Event as ManagerEvent, ZwlrOutputManagerV1},
    zwlr_output_mode_v1::ZwlrOutputModeV1,
};
use wayland_protocols_wlr::layer_shell::v1::client::{
    zwlr_layer_shell_v1::{Layer, ZwlrLayerShellV1},
    zwlr_layer_surface_v1::{
        Anchor, Event as LayerEvent, KeyboardInteractivity, ZwlrLayerSurfaceV1,
    },
};

use crate::cpu_painter::CpuPainter;
use crate::gl_painter::{GlPainter, OutputGeom, Scene};
use crate::ipc::{self, IpcListener, Request};
use crate::layout::{Compositor, HeadPos};
use crate::timeline::{Easing, Timeline};
use crate::transition::{OriginSpec, Plane, ShaderLibrary};
#[cfg(feature = "vulkan")]
use crate::vk_painter::VkPainter;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Backend {
    Auto,
    Gl,
    Vulkan,
    Cpu,
}

impl Backend {
    pub fn from_name(name: &str) -> Option<Backend> {
        match name.trim().to_ascii_lowercase().as_str() {
            "auto" => Some(Backend::Auto),
            "gl" | "gpu" | "egl" | "opengl" => Some(Backend::Gl),
            "vulkan" | "vk" => Some(Backend::Vulkan),
            "cpu" | "software" | "shm" => Some(Backend::Cpu),
            _ => None,
        }
    }
}

#[derive(Clone, Debug)]
pub struct DaemonConfig {
    pub backend: Backend,
    pub transition: String,
    pub duration: Duration,
    pub easing: Easing,
    pub wallpaper: Option<PathBuf>,
    pub plane: Plane,
    pub origin: OriginSpec,
    pub verbose: bool,
}

impl Default for DaemonConfig {
    fn default() -> DaemonConfig {
        DaemonConfig {
            backend: Backend::Auto,
            transition: "fade".into(),
            duration: Duration::from_millis(800),
            easing: Easing::DEFAULT,
            wallpaper: None,
            plane: Plane::default(),
            origin: OriginSpec::default(),
            verbose: false,
        }
    }
}

/// Identifies an output (and its surfaces) in dispatch callbacks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OutputId(pub usize);

#[derive(Clone, Debug)]
struct HeadState {
    name: String,
    position: (i32, i32),
    enabled: bool,
}

struct Output {
    id: usize,
    registry_name: u32,
    /// Kept alive for as long as its layer surface exists.
    #[allow(dead_code)]
    wl_output: WlOutput,
    name: String,
    description: String,
    position: (i32, i32),
    scale: i32,
    mode: (u32, u32),
    size: (u32, u32),
    configured: bool,
    surface: WlSurface,
    layer: Option<ZwlrLayerSurfaceV1>,
    displayed: Option<PathBuf>,
    pending: Option<PathBuf>,
    callback_since: Option<Instant>,
    needs_paint: bool,
    /// Last 25%-progress bucket dumped, so `WELP_DUMP_FRAMES` writes one file per step.
    last_dump_bucket: i32,
}

impl Output {
    fn label(&self) -> String {
        if self.name.is_empty() {
            format!("OUTPUT-{}", self.id)
        } else {
            self.name.clone()
        }
    }
}

/// The live render backend. Boxed because the Vulkan state is several kilobytes and
/// exactly one of these exists for the whole daemon.
enum Painter {
    Gl(Box<GlPainter>),
    #[cfg(feature = "vulkan")]
    Vk(Box<VkPainter>),
    Cpu(Box<CpuPainter>),
}

impl Painter {
    fn info(&self) -> &str {
        match self {
            Painter::Gl(p) => p.info(),
            #[cfg(feature = "vulkan")]
            Painter::Vk(p) => p.info(),
            Painter::Cpu(p) => p.info(),
        }
    }

    fn backend_name(&self) -> &'static str {
        match self {
            Painter::Gl(_) => "gl",
            #[cfg(feature = "vulkan")]
            Painter::Vk(_) => "vulkan",
            Painter::Cpu(_) => "cpu",
        }
    }

    fn ensure(
        &mut self,
        id: usize,
        surface: &WlSurface,
        size: (u32, u32),
        scale: i32,
        qh: &QueueHandle<Daemon>,
    ) -> Result<(), String> {
        let geom = OutputGeom { origin: (0.0, 0.0), size: (size.0 as f32, size.1 as f32), scale };
        let (bw, bh) = geom.buffer_size();
        match self {
            Painter::Gl(p) => p.ensure_window(id, surface, bw, bh),
            // SAFETY: the surface belongs to this output and outlives the swapchain
            // built from it.
            #[cfg(feature = "vulkan")]
            Painter::Vk(p) => unsafe {
                p.ensure_window(id, surface.id().as_ptr() as *mut _, bw as u32, bh as u32)
            },
            Painter::Cpu(p) => p.ensure_surface(id, qh, bw, bh),
        }
    }

    fn paint(
        &mut self,
        out: &Output,
        scene: &Scene,
        dump: Option<&std::path::Path>,
    ) -> Result<Option<WlBuffer>, String> {
        match self {
            Painter::Gl(p) => p.paint(out.id, scene, dump).map(|_| None),
            #[cfg(feature = "vulkan")]
            Painter::Vk(p) => p.paint(out.id, scene, dump).map(|_| None),
            Painter::Cpu(p) => p.paint(out.id, scene, dump).map(Some),
        }
    }

    /// Decode/scale/upload an image up front, so the first frame of a transition does
    /// not stall on it (decoding a large wallpaper can take hundreds of milliseconds).
    fn prepare(
        &mut self,
        path: &std::path::Path,
        geom: OutputGeom,
        desktop: (f32, f32),
        plane: Plane,
    ) -> Result<(), String> {
        match self {
            Painter::Gl(p) => p.prepare(path),
            #[cfg(feature = "vulkan")]
            Painter::Vk(p) => p.prepare(path),
            Painter::Cpu(p) => {
                let canvas = crate::transition::Canvas {
                    origin: geom.origin,
                    size: geom.size,
                    desktop,
                    scale: geom.scale.max(1) as f32,
                    plane,
                    origin_px: (0.0, 0.0),
                };
                let (w, h) = canvas.source_size();
                p.prepare(path, w, h)
            }
        }
    }

    fn validate_transition(&mut self, name: &str) -> Result<(), String> {
        match self {
            Painter::Gl(p) => p.preflight(name),
            #[cfg(feature = "vulkan")]
            Painter::Vk(p) => p.preflight(name),
            Painter::Cpu(p) => p.resolve(name).map(|_| ()),
        }
    }

    fn forget(&mut self, id: usize) {
        match self {
            Painter::Gl(p) => p.forget_window(id),
            #[cfg(feature = "vulkan")]
            Painter::Vk(p) => p.forget_window(id),
            Painter::Cpu(p) => p.forget_window(id),
        }
    }

    fn destroy(&mut self) {
        match self {
            Painter::Gl(p) => p.destroy(),
            #[cfg(feature = "vulkan")]
            Painter::Vk(p) => p.destroy(),
            Painter::Cpu(p) => p.destroy(),
        }
    }
}

pub struct Daemon {
    conn: Connection,
    qh: QueueHandle<Daemon>,
    registry: WlRegistry,
    compositor: WlCompositor,
    layer_shell: ZwlrLayerShellV1,
    painter: Painter,
    shaders: ShaderLibrary,
    outputs: Vec<Output>,
    next_output_id: usize,
    desktop: (f32, f32),
    desktop_origin: (i32, i32),
    transition: Option<Timeline>,
    transition_name: String,
    duration: Duration,
    easing: Easing,
    /// How the wallpaper is laid out across monitors for the current transition.
    plane: Plane,
    /// Requested origin (centre, corner, random, cursor, exact point).
    origin: OriginSpec,
    /// Resolved origin in desktop pixels.
    origin_px: (f32, f32),
    wallpaper: Option<PathBuf>,
    /// Optional layout source: wlroots compositors report real head positions here,
    /// unlike `wl_output.geometry` which is almost always 0,0.
    output_manager: Option<ZwlrOutputManagerV1>,
    heads: HashMap<ObjectId, HeadState>,
    /// Effective position per output id, honouring the fallback layout.
    layout_pos: HashMap<usize, (i32, i32)>,
    /// Detected compositor (the session, not the wl_compositor object).
    session: Compositor,
    /// Positions reported by the compositor itself (authoritative when present).
    compositor_layout: HashMap<String, (i32, i32)>,
    last_layout_query: Option<Instant>,
    /// Where the current desktop box came from, for `welp status`.
    layout_source: String,
    ipc: IpcListener,
    verbose: bool,
    exit: bool,
    /// When `WELP_DUMP_FRAMES=<dir>` is set, frames are written there as PNGs.
    dump_dir: Option<PathBuf>,
    /// When `WELP_FRAME_LOG=<file>` is set, one line per painted frame is appended
    /// (`label`, monotonic nanoseconds, progress) for pacing measurements.
    frame_log: Option<PathBuf>,
}

impl Daemon {
    /// Connect, bind everything we need and create a layer surface per output.
    /// The event queue is returned separately: dispatching needs `&mut Daemon`.
    pub fn new(config: DaemonConfig) -> Result<(Daemon, EventQueue<Daemon>), String> {
        let conn = Connection::connect_to_env()
            .map_err(|e| format!("cannot connect to the Wayland compositor: {e}"))?;
        let (globals, queue) = registry_queue_init::<Daemon>(&conn)
            .map_err(|e| format!("cannot read the Wayland registry: {e}"))?;
        let qh = queue.handle();

        let compositor: WlCompositor = globals
            .bind(&qh, 4..=4, ())
            .map_err(|e| format!("compositor does not support wl_compositor v4: {e}"))?;
        let layer_shell: ZwlrLayerShellV1 = globals
            .bind(&qh, 1..=4, ())
            .map_err(|e| format!("compositor does not support wlr-layer-shell: {e}"))?;
        let shm: Option<WlShm> = globals.bind(&qh, 1..=1, ()).ok();

        let ipc = IpcListener::bind()?;
        let shaders = ShaderLibrary::default();
        let session = Compositor::detect();

        let painter = match config.backend {
            // SAFETY: the painter keeps `conn`'s display alive for as long as it draws,
            // and the daemon owns both.
            Backend::Gl => Painter::Gl(Box::new(unsafe {
                GlPainter::new(display_ptr(&conn), shaders.clone())?
            })),
            Backend::Vulkan => {
                #[cfg(feature = "vulkan")]
                {
                    Painter::Vk(Box::new(unsafe {
                        VkPainter::new(display_ptr(&conn), shaders.clone())?
                    }))
                }
                #[cfg(not(feature = "vulkan"))]
                return Err(
                    "this build has no Vulkan backend (rebuild with --features vulkan, or use gl or cpu)"
                        .to_string(),
                );
            }
            Backend::Cpu => {
                let shm = shm.clone().ok_or_else(|| {
                    "the compositor does not advertise wl_shm, which the CPU backend needs"
                        .to_string()
                })?;
                Painter::Cpu(Box::new(CpuPainter::new(shm)))
            }
            // SAFETY: as above; the display outlives the painter.
            Backend::Auto => match unsafe { GlPainter::new(display_ptr(&conn), shaders.clone()) } {
                Ok(gl) => Painter::Gl(Box::new(gl)),
                Err(e) => {
                    let shm = shm.clone().ok_or_else(|| {
                        format!("GPU backend unavailable ({e}) and wl_shm is missing")
                    })?;
                    eprintln!("welp: GPU backend unavailable ({e}); falling back to CPU");
                    Painter::Cpu(Box::new(CpuPainter::new(shm)))
                }
            },
        };

        // Bind before `qh` is moved into the struct.
        let output_manager = globals
            .bind::<ZwlrOutputManagerV1, _, _>(&qh, 1..=4, ())
            .ok();

        let mut daemon = Daemon {
            registry: globals.registry().clone(),
            conn,
            qh,
            compositor,
            layer_shell,
            painter,
            shaders,
            outputs: Vec::new(),
            next_output_id: 0,
            desktop: (1920.0, 1080.0),
            desktop_origin: (0, 0),
            output_manager,
            heads: HashMap::new(),
            layout_pos: HashMap::new(),
            session,
            compositor_layout: HashMap::new(),
            last_layout_query: None,
            layout_source: "none".into(),
            transition: None,
            transition_name: config.transition.clone(),
            duration: config.duration,
            easing: config.easing,
            plane: config.plane,
            origin: config.origin,
            origin_px: (0.0, 0.0),
            wallpaper: config.wallpaper.clone(),
            ipc,
            verbose: config.verbose,
            exit: false,
            dump_dir: std::env::var_os("WELP_DUMP_FRAMES").map(PathBuf::from),
            frame_log: std::env::var_os("WELP_FRAME_LOG").map(PathBuf::from),
        };

        if daemon.output_manager.is_none() {
            daemon.log(&format!(
                "no wlr-output-management; will ask {} for the monitor layout",
                session.name()
            ));
        }

        // The initial registry list is not replayed through our Dispatch impl, so bind
        // outputs explicitly here. Hotplug events do go through Dispatch below.
        for global in globals.contents().clone_list() {
            if global.interface == "wl_output" {
                daemon.create_output(global.name, global.version);
            }
        }

        if daemon.outputs.is_empty() {
            return Err("the compositor reports no outputs".into());
        }

        // Outputs are known now, so a random or cursor origin can be placed.
        daemon.refresh_origin();

        if let Some(path) = config.wallpaper {
            let path = normalize_path(&path)?;
            verify_transition(&mut daemon.painter, &daemon.transition_name)?;
            for out in &mut daemon.outputs {
                out.displayed = Some(path.clone());
                out.needs_paint = true;
            }
            daemon.wallpaper = Some(path);
        }

        Ok((daemon, queue))
    }

    fn create_output(&mut self, registry_name: u32, version: u32) {
        let id = self.next_output_id;
        self.next_output_id += 1;

        let wl_output: WlOutput = self.registry.bind(
            registry_name,
            version.min(4),
            &self.qh,
            OutputId(id),
        );
        let surface = self.compositor.create_surface(&self.qh, ());
        surface.set_buffer_scale(1);

        let layer = self.layer_shell.get_layer_surface(
            &surface,
            Some(&wl_output),
            Layer::Background,
            "welp".to_string(),
            &self.qh,
            OutputId(id),
        );
        layer.set_anchor(Anchor::Top | Anchor::Bottom | Anchor::Left | Anchor::Right);
        // -1: cover the whole output instead of the area left over by bars/panels.
        // A wallpaper must not be inset by another layer's exclusive zone.
        layer.set_exclusive_zone(-1);
        layer.set_keyboard_interactivity(KeyboardInteractivity::None);
        // Size (0,0) with all edges anchored asks the compositor for the full output.
        layer.set_size(0, 0);
        surface.commit();

        self.outputs.push(Output {
            id,
            registry_name,
            wl_output,
            name: String::new(),
            description: String::new(),
            position: (0, 0),
            scale: 1,
            mode: (0, 0),
            size: (0, 0),
            configured: false,
            surface,
            layer: Some(layer),
            displayed: self.wallpaper.clone(),
            pending: None,
            callback_since: None,
            needs_paint: false,
            last_dump_bucket: -1,
        });
        self.log(&format!("output {id} added (registry {registry_name})"));
    }

    fn position_of(&self, id: usize) -> Option<usize> {
        self.outputs.iter().position(|o| o.id == id)
    }

    fn remove_output(&mut self, id: usize) {
        let Some(pos) = self.position_of(id) else { return };
        let mut out = self.outputs.remove(pos);
        let label = out.label();
        self.painter.forget(id);
        if let Some(layer) = out.layer.take() {
            layer.destroy();
        }
        out.surface.destroy();
        self.recompute_desktop();
        for o in &mut self.outputs {
            o.needs_paint = true;
        }
        self.log(&format!("output {label} removed"));
    }

    fn remove_output_by_registry_name(&mut self, registry_name: u32) {
        if let Some(out) = self.outputs.iter().find(|o| o.registry_name == registry_name) {
            let id = out.id;
            self.remove_output(id);
            self.refresh_compositor_layout(false);
        }
    }

    fn recompute_desktop(&mut self) {
        self.layout_pos.clear();
        let configured: Vec<usize> = (0..self.outputs.len())
            .filter(|i| self.outputs[*i].configured)
            .collect();
        if configured.is_empty() {
            self.desktop_origin = (0, 0);
            self.desktop = (1920.0, 1080.0);
            return;
        }

        // Position priority: the compositor's own answer (hyprctl/swaymsg/niri), then
        // wlr-output-management heads, then wl_output.geometry, which lies often.
        let mut positions: Vec<(usize, (i32, i32))> = Vec::with_capacity(configured.len());
        let mut from_compositor = false;
        let mut from_heads = false;
        for &i in &configured {
            let out = &self.outputs[i];
            let label = out.label();
            let pos = if let Some(pos) = self.compositor_layout.get(&label).copied() {
                from_compositor = true;
                pos
            } else if let Some(head) = self
                .heads
                .values()
                .find(|h| !h.name.is_empty() && h.name == label)
            {
                from_heads = true;
                head.position
            } else {
                out.position
            };
            positions.push((i, pos));
        }

        // If the compositor exposes no layout at all every head sits at 0,0; lay those
        // out left-to-right so desktop-space shaders still get a sane bounding box.
        let mut seen = std::collections::HashSet::new();
        let duplicated = positions.len() > 1 && positions.iter().any(|(_, p)| !seen.insert(*p));
        if duplicated {
            let mut x = 0;
            for (i, pos) in positions.iter_mut() {
                *pos = (x, 0);
                x += self.outputs[*i].size.0 as i32;
            }
        }

        let mut min = (i32::MAX, i32::MAX);
        let mut max = (i32::MIN, i32::MIN);
        for (i, (x, y)) in positions {
            let out = &self.outputs[i];
            let (w, h) = (out.size.0 as i32, out.size.1 as i32);
            self.layout_pos.insert(out.id, (x, y));
            min.0 = min.0.min(x);
            min.1 = min.1.min(y);
            max.0 = max.0.max(x + w);
            max.1 = max.1.max(y + h);
        }

        self.desktop_origin = min;
        self.desktop = (
            (max.0 - min.0).max(1) as f32,
            (max.1 - min.1).max(1) as f32,
        );
        // Keep centre/corner origins glued to the desktop as it changes. Random and
        // cursor are resolved per transition, in `refresh_origin`.
        if !matches!(self.origin, OriginSpec::Random | OriginSpec::Cursor) {
            self.origin_px = self.origin.resolve(self.desktop, None, 1);
        }

        self.layout_source = if duplicated {
            "assumed left-to-right".to_string()
        } else if from_compositor {
            self.session.name().to_string()
        } else if from_heads {
            "wlr-output-management".to_string()
        } else {
            "wl_output geometry".to_string()
        };
    }

    /// Ask the compositor where its monitors are. Runs at startup and on output
    /// changes only, debounced so a burst of output events costs one subprocess.
    fn refresh_compositor_layout(&mut self, force: bool) {
        if self.session == Compositor::Unknown {
            return;
        }
        if !force {
            if let Some(last) = self.last_layout_query {
                if last.elapsed() < Duration::from_millis(500) {
                    return;
                }
            }
        }
        self.last_layout_query = Some(Instant::now());

        let heads = match self.session.query() {
            Ok(heads) => heads,
            Err(e) => {
                self.log(&format!(
                    "cannot read layout from {}: {e}",
                    self.session.name()
                ));
                return;
            }
        };

        let mut changed = false;
        let mut known = Vec::with_capacity(heads.len());
        for HeadPos { name, x, y } in heads {
            if self.compositor_layout.insert(name.clone(), (x, y)) != Some((x, y)) {
                changed = true;
            }
            known.push(name);
        }
        let before = self.compositor_layout.len();
        self.compositor_layout.retain(|name, _| known.contains(name));
        if self.compositor_layout.len() != before {
            changed = true;
        }

        self.log(&format!(
            "layout from {}: {:?}",
            self.session.name(),
            self.compositor_layout
        ));

        if changed {
            self.recompute_desktop();
            for out in &mut self.outputs {
                out.needs_paint = true;
            }
            self.paint_dirty();
        }
    }

    fn geom_for(&self, out: &Output) -> OutputGeom {
        let pos = self.layout_pos.get(&out.id).copied().unwrap_or(out.position);
        OutputGeom {
            origin: (
                (pos.0 - self.desktop_origin.0) as f32,
                (pos.1 - self.desktop_origin.1) as f32,
            ),
            size: (out.size.0 as f32, out.size.1 as f32),
            scale: out.scale,
        }
    }

    /// Draw one output at the current progress of the shared clock.
    fn paint_output(&mut self, idx: usize) {
        if idx >= self.outputs.len() {
            return;
        }
        {
            let out = &self.outputs[idx];
            if !out.configured || out.size.0 == 0 || out.size.1 == 0 {
                return;
            }
        }

        let now = Instant::now();
        let out = &self.outputs[idx];
        let Some(to) = out.pending.clone().or_else(|| out.displayed.clone()) else {
            return;
        };
        let from = if out.pending.is_some() { out.displayed.clone() } else { None };
        let (progress, time) = match &self.transition {
            Some(tl) => (
                tl.progress(now),
                now.saturating_duration_since(tl.start).as_secs_f32(),
            ),
            None => (1.0, 0.0),
        };
        let geom = self.geom_for(out);
        let scene = Scene {
            from: from.as_deref(),
            to: &to,
            progress,
            transition: &self.transition_name,
            time,
            geom,
            desktop_size: self.desktop,
            plane: self.plane,
            origin_px: self.origin_px,
        };

        // Debug aid: snapshot the frame once per 25% of the transition.
        let bucket = (progress.clamp(0.0, 1.0) * 4.0).floor() as i32;
        let dump = self.dump_dir.as_ref().and_then(|dir| {
            let out = &self.outputs[idx];
            if bucket > out.last_dump_bucket {
                Some(dir.join(format!("{}-p{:03}.png", out.label(), bucket * 25)))
            } else {
                None
            }
        });

        // Timestamp before the draw, and the draw's own cost after it: pacing and
        // per-frame backend cost then come out of one log.
        let frame_ns = if self.frame_log.is_some() {
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        } else {
            0
        };

        let animating = self.transition.is_some();
        let out = &mut self.outputs[idx];
        if animating && out.callback_since.is_none() {
            out.surface.frame(&self.qh, OutputId(out.id));
            out.callback_since = Some(now);
        }
        if dump.is_some() {
            out.last_dump_bucket = bucket;
        }

        let paint_start = std::time::Instant::now();
        let painted = self.painter.paint(out, &scene, dump.as_deref());
        let paint_us = paint_start.elapsed().as_micros();
        match painted {
            Ok(Some(buffer)) => {
                let (bw, bh) = geom.buffer_size();
                out.surface.attach(Some(&buffer), 0, 0);
                out.surface.damage_buffer(0, 0, bw, bh);
                out.surface.commit();
            }
            Ok(None) => {}
            Err(e) => eprintln!("welp: paint failed: {e}"),
        }
        out.needs_paint = false;
        let label = self.outputs[idx].label();

        if let Some(path) = &self.frame_log {
            use std::io::Write as _;
            if let Ok(mut f) = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(path)
            {
                let _ = writeln!(f, "{label}\t{frame_ns}\t{progress:.4}\t{paint_us}");
            }
        }
    }

    fn paint_dirty(&mut self) {
        for idx in 0..self.outputs.len() {
            if self.outputs[idx].needs_paint {
                self.paint_output(idx);
            }
        }
    }

    fn finish_transition(&mut self) {
        for out in &mut self.outputs {
            if let Some(pending) = out.pending.take() {
                out.displayed = Some(pending);
            }
        }
        self.transition = None;
    }

    /// Drive the animation from wall-clock time. Callbacks normally call
    /// [`Daemon::paint_output`] directly; this is the safety net for compositors that
    /// stop sending frame callbacks (for example when the surface is occluded).
    fn tick(&mut self) {
        let now = Instant::now();
        match self.transition {
            None => self.paint_dirty(),
            Some(tl) => {
                let done = tl.is_done(now);
                if done {
                    for out in &mut self.outputs {
                        out.needs_paint = true;
                    }
                }
                for idx in 0..self.outputs.len() {
                    let out = &self.outputs[idx];
                    if !out.configured {
                        continue;
                    }
                    let stalled = match out.callback_since {
                        Some(since) => now.saturating_duration_since(since) > Duration::from_millis(50),
                        None => true,
                    };
                    if out.needs_paint || stalled {
                        self.paint_output(idx);
                    }
                }
                if done {
                    self.finish_transition();
                }
            }
        }
    }

    fn resolve_targets(&self, names: &[String]) -> Result<Vec<usize>, String> {
        if names.is_empty() {
            return Ok((0..self.outputs.len()).collect());
        }
        let mut out = Vec::new();
        for name in names {
            let found = self
                .outputs
                .iter()
                .position(|o| o.label().eq_ignore_ascii_case(name) || o.name.eq_ignore_ascii_case(name))
                .ok_or_else(|| {
                    let known: Vec<String> = self.outputs.iter().map(Output::label).collect();
                    format!("no output named '{name}' (have: {})", known.join(", "))
                })?;
            if !out.contains(&found) {
                out.push(found);
            }
        }
        Ok(out)
    }

    /// Resolve the requested origin against the current desktop.
    fn refresh_origin(&mut self) {
        let cursor = match self.origin {
            OriginSpec::Cursor => self.session.cursor_position(),
            _ => None,
        };
        let seed = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(0x9E37_79B9_7F4A_7C15)
            | 1;
        self.origin_px = self.origin.resolve(self.desktop, cursor, seed);
    }

    #[allow(clippy::too_many_arguments)]
    fn apply(
        &mut self,
        path: &std::path::Path,
        outputs: &[String],
        transition: Option<String>,
        duration: Option<u64>,
        easing: Option<Easing>,
        plane: Option<Plane>,
        origin: Option<OriginSpec>,
    ) -> Result<String, String> {
        let path = normalize_path(path)?;
        let name = transition.unwrap_or_else(|| self.transition_name.clone());
        verify_transition(&mut self.painter, &name)?;
        let duration = duration.map(Duration::from_millis).unwrap_or(self.duration);
        let easing = easing.unwrap_or(self.easing);
        self.plane = plane.unwrap_or(self.plane);
        self.origin = origin.unwrap_or(self.origin);
        self.refresh_origin();
        let targets = self.resolve_targets(outputs)?;

        for idx in &targets {
            let out = &mut self.outputs[*idx];
            if out.displayed.as_ref() == Some(&path) && out.pending.is_none() {
                continue;
            }
            if out.displayed.is_none() {
                // First wallpaper on this output: no transition from nothing.
                out.displayed = Some(path.clone());
                out.pending = None;
            } else {
                out.pending = Some(path.clone());
            }
            out.needs_paint = true;
            // Let a new transition emit its own 0/25/50/75/100 snapshots.
            out.last_dump_bucket = -1;
        }

        self.transition_name = name.clone();
        self.duration = duration;
        self.easing = easing;
        if outputs.is_empty() {
            self.wallpaper = Some(path.clone());
        }

        // Load the new wallpaper before the clock starts: decoding is the slowest part
        // of a change, and doing it mid-transition makes the animation jump.
        let geoms: Vec<(usize, OutputGeom)> = targets
            .iter()
            .map(|i| (*i, self.geom_for(&self.outputs[*i])))
            .collect();
        for (_, geom) in &geoms {
            self.painter.prepare(&path, *geom, self.desktop, self.plane)?;
        }

        let animating = self.outputs.iter().any(|o| o.pending.is_some());
        if animating {
            if duration.is_zero() {
                self.finish_transition();
            } else {
                self.transition = Some(Timeline::new(duration, easing));
            }
        }
        self.paint_dirty();

        let labels: Vec<String> = targets
            .iter()
            .filter_map(|i| self.outputs.get(*i).map(Output::label))
            .collect();
        Ok(format!(
            "{} on {} ({} ms, {}, {} plane, origin {})",
            name,
            if labels.is_empty() { "no outputs".to_string() } else { labels.join(", ") },
            duration.as_millis(),
            easing.name(),
            self.plane.name(),
            self.origin.name()
        ))
    }

    fn handle_request(&mut self, req: Request) -> String {
        match req.command.as_str() {
            "ping" => "ok pong".into(),
            "list" | "list-transitions" => {
                let mut names = self.shaders.all_names();
                if matches!(self.painter, Painter::Cpu(_)) {
                    names.retain(|n| crate::transition::Builtin::from_name(n).is_some());
                }
                format!("ok {}", names.join(", "))
            }
            "status" => {
                let outputs: Vec<String> = self
                    .outputs
                    .iter()
                    .map(|o| {
                        format!(
                            "{} {}x{}@{}{}",
                            o.label(),
                            o.size.0,
                            o.size.1,
                            o.scale,
                            if o.configured { "" } else { " (pending configure)" }
                        )
                    })
                    .collect();
                format!(
                    "ok backend={} renderer={} outputs={} transition={} duration={}ms easing={} plane={} origin={} desktop={}x{} layout={}",
                    self.painter.backend_name(),
                    self.painter.info(),
                    outputs.join(", "),
                    self.transition_name,
                    self.duration.as_millis(),
                    self.easing.name(),
                    self.plane.name(),
                    self.origin.name(),
                    self.desktop.0,
                    self.desktop.1,
                    self.layout_source,
                )
            }
            "set" => {
                let Some(path) = req.param("path") else {
                    return "err set needs path=<file>".into();
                };
                let outputs: Vec<String> = req.all("output").iter().map(|s| s.to_string()).collect();
                let transition = req.param("transition").map(str::to_string);
                let duration = match req.param("duration") {
                    Some(raw) => match raw.parse::<u64>() {
                        Ok(ms) => Some(ms.min(60_000)),
                        Err(_) => return format!("err duration '{raw}' is not a number of milliseconds"),
                    },
                    None => None,
                };
                let easing = match req.param("easing") {
                    Some(raw) => match Easing::from_name(raw) {
                        Some(e) => Some(e),
                        None => return format!("err unknown easing '{raw}'"),
                    },
                    None => None,
                };
                let plane = match req.param("plane") {
                    Some(raw) => match Plane::parse(raw) {
                        Some(p) => Some(p),
                        None => {
                            return format!(
                                "err unknown plane '{raw}' (use desktop or per-output)"
                            )
                        }
                    },
                    None => None,
                };
                let origin = match req.param("origin") {
                    Some(raw) => match OriginSpec::parse(raw) {
                        Ok(o) => Some(o),
                        Err(e) => return format!("err {e}"),
                    },
                    None => None,
                };
                let path = PathBuf::from(path);
                match self.apply(
                    path.as_path(), &outputs, transition, duration, easing, plane, origin,
                ) {
                    Ok(msg) => format!("ok {msg}"),
                    Err(e) => format!("err {e}"),
                }
            }
            "stop" | "quit" => {
                self.exit = true;
                "ok bye".into()
            }
            other => format!("err unknown command '{other}'"),
        }
    }

    fn handle_ipc(&mut self) {
        for mut stream in self.ipc.accept_ready() {
            let Some(req) = ipc::read_request(&stream) else {
                ipc::respond(&mut stream, "err malformed request");
                continue;
            };
            let reply = self.handle_request(req);
            ipc::respond(&mut stream, &reply);
        }
    }

    fn log(&self, msg: &str) {
        if self.verbose {
            eprintln!("welp: {msg}");
        }
    }

    pub fn run(mut self, mut queue: EventQueue<Daemon>) -> Result<(), String> {
        // First roundtrip delivers output names, modes and layer-surface configures.
        queue
            .roundtrip(&mut self)
            .map_err(|e| format!("Wayland roundtrip failed: {e}"))?;
        self.conn.flush().ok();
        // Now that outputs have names, ask the compositor for the real layout.
        self.refresh_compositor_layout(true);
        self.recompute_desktop();
        self.paint_dirty();

        eprintln!(
            "welp: running on {} output(s), backend {} ({}){}",
            self.outputs.len(),
            self.painter.backend_name(),
            self.painter.info(),
            if self.verbose { "" } else { "; pass --verbose for details" }
        );
        if self.verbose {
            eprintln!("welp: socket {}", self.ipc.path().display());
        }

        while !self.exit {
            self.conn.flush().ok();
            if self.exit {
                break;
            }

            let timeout_ms: libc::c_int = if self.transition.is_some() { 30 } else { -1 };
            let mut fds = [
                libc::pollfd {
                    fd: self.conn.as_fd().as_raw_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                },
                libc::pollfd {
                    fd: self.ipc.raw_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                },
            ];

            // SAFETY: two valid pollfd entries, no pointers retained.
            let rc = unsafe { libc::poll(fds.as_mut_ptr(), 2, timeout_ms) };
            if rc < 0 {
                let err = std::io::Error::last_os_error();
                if err.kind() == std::io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(format!("poll failed: {err}"));
            }

            if fds[0].revents & (libc::POLLERR | libc::POLLHUP) != 0 {
                return Err("the Wayland connection was closed".into());
            }
            if fds[0].revents & libc::POLLIN != 0 {
                if let Some(guard) = self.conn.prepare_read() {
                    let _ = guard.read();
                }
                queue
                    .dispatch_pending(&mut self)
                    .map_err(|e| format!("dispatch failed: {e}"))?;
            }
            if fds[1].revents & libc::POLLIN != 0 {
                self.handle_ipc();
            }

            self.conn.flush().ok();
            self.tick();
        }

        self.painter.destroy();
        Ok(())
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        for out in &self.outputs {
            if let Some(layer) = &out.layer {
                layer.destroy();
            }
            out.surface.destroy();
        }
    }
}

fn verify_transition(painter: &mut Painter, name: &str) -> Result<(), String> {
    painter.validate_transition(name)
}

fn normalize_path(path: &std::path::Path) -> Result<PathBuf, String> {
    let canonical = path
        .canonicalize()
        .map_err(|e| format!("{}: {e}", path.display()))?;
    if !canonical.is_file() {
        return Err(format!("{} is not a file", canonical.display()));
    }
    Ok(canonical)
}

fn display_ptr(conn: &Connection) -> *mut c_void {
    conn.display().id().as_ptr() as *mut c_void
}

// ---------------------------------------------------------------------------
// Wayland dispatch
// ---------------------------------------------------------------------------

impl Dispatch<WlRegistry, GlobalListContents> for Daemon {
    fn event(
        state: &mut Self,
        _registry: &WlRegistry,
        event: wl_registry::Event,
        _data: &GlobalListContents,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        match event {
            wl_registry::Event::Global { name, interface, version }
                if interface == "wl_output" =>
            {
                state.create_output(name, version);
            }
            wl_registry::Event::GlobalRemove { name } => {
                state.remove_output_by_registry_name(name);
            }
            _ => {}
        }
    }
}

impl Dispatch<WlOutput, OutputId> for Daemon {
    fn event(
        state: &mut Self,
        _proxy: &WlOutput,
        event: wl_output::Event,
        data: &OutputId,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        let Some(pos) = state.position_of(data.0) else { return };
        let out = &mut state.outputs[pos];
        match event {
            wl_output::Event::Geometry { x, y, .. } => out.position = (x, y),
            wl_output::Event::Mode { flags, width, height, .. } => {
                match flags {
                    WEnum::Value(mode) if mode.contains(wl_output::Mode::Current) => {
                        out.mode = (width as u32, height as u32);
                    }
                    _ => {}
                }
            }
            wl_output::Event::Scale { factor } if factor > 0 && factor != out.scale => {
                out.scale = factor;
                out.surface.set_buffer_scale(factor);
                // Buffer geometry changed: the painter must rebuild its buffers.
                let (id, surface, size, configured) =
                    (out.id, out.surface.clone(), out.size, out.configured);
                if configured {
                    let scale = out.scale;
                    let qh = state.qh.clone();
                    if let Err(e) = state.painter.ensure(id, &surface, size, scale, &qh) {
                        eprintln!("welp: cannot resize output {id}: {e}");
                    }
                    state.outputs[pos].needs_paint = true;
                }
            }
            wl_output::Event::Name { name } => out.name = name,
            wl_output::Event::Description { description } => out.description = description,
            wl_output::Event::Done => {
                state.recompute_desktop();
                // Monitor arrangement changes arrive here; re-ask the compositor,
                // debounced, so moving a screen does not need a daemon restart.
                state.refresh_compositor_layout(false);
            }
            _ => {}
        }
    }
}

impl Dispatch<ZwlrLayerSurfaceV1, OutputId> for Daemon {
    fn event(
        state: &mut Self,
        proxy: &ZwlrLayerSurfaceV1,
        event: LayerEvent,
        data: &OutputId,
        _conn: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        match event {
            LayerEvent::Configure { serial, width, height } => {
                proxy.ack_configure(serial);
                let Some(pos) = state.position_of(data.0) else { return };
                let (scale, mode, id, surface, label) = {
                    let out = &state.outputs[pos];
                    (out.scale, out.mode, out.id, out.surface.clone(), out.label())
                };
                let scale_u = scale.max(1) as u32;
                let fallback = if mode.0 > 0 && mode.1 > 0 {
                    (mode.0 / scale_u, mode.1 / scale_u)
                } else {
                    (1920, 1080)
                };
                let size = if width > 0 && height > 0 { (width, height) } else { fallback };
                {
                    let out = &mut state.outputs[pos];
                    out.size = size;
                    out.configured = true;
                    out.needs_paint = true;
                }
                if let Err(e) = state.painter.ensure(id, &surface, size, scale, qh) {
                    eprintln!("welp: cannot attach renderer to output {label}: {e}");
                    return;
                }
                if !state.compositor_layout.contains_key(&label) {
                    state.refresh_compositor_layout(true);
                }
                state.recompute_desktop();
                state.log(&format!("output {label} configured {}x{} (scale {scale})", size.0, size.1));
                state.paint_output(pos);
            }
            LayerEvent::Closed => {
                state.remove_output(data.0);
            }
            _ => {}
        }
    }
}

impl Dispatch<WlCallback, OutputId> for Daemon {
    fn event(
        state: &mut Self,
        _proxy: &WlCallback,
        event: wayland_client::protocol::wl_callback::Event,
        data: &OutputId,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        if let wayland_client::protocol::wl_callback::Event::Done { .. } = event {
            let Some(pos) = state.position_of(data.0) else { return };
            state.outputs[pos].callback_since = None;
            if state.transition.is_some() {
                state.paint_output(pos);
            }
        }
    }
}

impl Dispatch<ZwlrOutputManagerV1, ()> for Daemon {
    fn event(
        state: &mut Self,
        _proxy: &ZwlrOutputManagerV1,
        event: ManagerEvent,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        match event {
            ManagerEvent::Head { head } => {
                state.heads.entry(head.id()).or_insert(HeadState {
                    name: String::new(),
                    position: (0, 0),
                    enabled: true,
                });
            }
            ManagerEvent::Done { .. } => {
                state.recompute_desktop();
                for out in &mut state.outputs {
                    out.needs_paint = true;
                }
                state.paint_dirty();
            }
            ManagerEvent::Finished => {
                state.heads.clear();
                state.output_manager = None;
            }
            _ => {}
        }
    }

    wayland_client::event_created_child!(Daemon, ZwlrOutputManagerV1, [
        zwlr_output_manager_v1::EVT_HEAD_OPCODE => (ZwlrOutputHeadV1, ()),
    ]);
}

impl Dispatch<ZwlrOutputHeadV1, ()> for Daemon {
    fn event(
        state: &mut Self,
        proxy: &ZwlrOutputHeadV1,
        event: HeadEvent,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        let key = proxy.id();
        match event {
            HeadEvent::Name { name } => {
                if let Some(head) = state.heads.get_mut(&key) {
                    head.name = name;
                }
            }
            HeadEvent::Position { x, y } => {
                if let Some(head) = state.heads.get_mut(&key) {
                    head.position = (x, y);
                }
            }
            HeadEvent::Enabled { enabled } => {
                if let Some(head) = state.heads.get_mut(&key) {
                    head.enabled = enabled != 0;
                }
            }
            HeadEvent::Finished => {
                state.heads.remove(&key);
            }
            _ => {}
        }
    }

    wayland_client::event_created_child!(Daemon, ZwlrOutputHeadV1, [
        zwlr_output_head_v1::EVT_MODE_OPCODE => (ZwlrOutputModeV1, ()),
    ]);
}

impl Dispatch<ZwlrOutputModeV1, ()> for Daemon {
    fn event(
        _state: &mut Self,
        _proxy: &ZwlrOutputModeV1,
        _event: <ZwlrOutputModeV1 as Proxy>::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<WlCompositor, ()> for Daemon {
    fn event(
        _state: &mut Self,
        _proxy: &WlCompositor,
        _event: <WlCompositor as Proxy>::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<WlSurface, ()> for Daemon {
    fn event(
        _state: &mut Self,
        _proxy: &WlSurface,
        _event: <WlSurface as Proxy>::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<ZwlrLayerShellV1, ()> for Daemon {
    fn event(
        _state: &mut Self,
        _proxy: &ZwlrLayerShellV1,
        _event: <ZwlrLayerShellV1 as Proxy>::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<WlShm, ()> for Daemon {
    fn event(
        _state: &mut Self,
        _proxy: &WlShm,
        _event: <WlShm as Proxy>::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<WlShmPool, ()> for Daemon {
    fn event(
        _state: &mut Self,
        _proxy: &WlShmPool,
        _event: <WlShmPool as Proxy>::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<WlBuffer, ()> for Daemon {
    fn event(
        _state: &mut Self,
        _proxy: &WlBuffer,
        _event: <WlBuffer as Proxy>::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
    }
}
