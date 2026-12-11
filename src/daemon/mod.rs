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
use crate::painter::Painter;
use crate::timeline::{Easing, Timeline};
use crate::transition::{DirectionSpec, OriginSpec, Plane, ShaderLibrary};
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
    pub direction: DirectionSpec,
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
            direction: DirectionSpec::default(),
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
    /// Current mode refresh rate in Hz (0 until the compositor reports one);
    /// the default animation/transition fps when config sets neither.
    refresh_hz: u32,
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
    /// Per-path next allowed animation presentation time on this output
    /// (config.yaml fps cap); absent means due immediately.
    anim_due: HashMap<PathBuf, Instant>,
    /// Last animation sequence actually presented on this output, per path.
    /// Tick marking compares the live sequence against this so a frame
    /// whose dirty signal raced the due check is not silently dropped.
    presented_seq: HashMap<PathBuf, u64>,
    /// Next allowed transition repaint time on this output
    /// (config.yaml transition_fps cap).
    transition_due: Instant,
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

pub struct Daemon {
    conn: Connection,
    qh: QueueHandle<Daemon>,
    registry: WlRegistry,
    compositor: WlCompositor,
    layer_shell: ZwlrLayerShellV1,
    painter: Box<dyn Painter>,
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
    /// Requested travel direction for directional transitions.
    direction: DirectionSpec,
    /// Resolved unit direction vector, desktop pixel space.
    direction_vec: (f32, f32),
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
    /// Running animated wallpapers by path (GIF/video), started on demand.
    animations: HashMap<PathBuf, crate::anim::Animation>,
    /// Paths whose animation failed to open/decode; not retried until set again.
    anim_failed: std::collections::HashSet<PathBuf>,
    /// User config (config.yaml): animation/transition fps caps. Reloaded
    /// on every `set`/`status` so edits apply without a restart. (Named
    /// `user_config` here to avoid clashing with `DaemonConfig`.)
    user_config: crate::config::Config,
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

        let painter: Box<dyn Painter> = match config.backend {
            // SAFETY: the painter keeps `conn`'s display alive for as long as it draws,
            // and the daemon owns both.
            Backend::Gl => Box::new(unsafe {
                GlPainter::new(display_ptr(&conn), shaders.clone())?
            }),
            Backend::Vulkan => {
                #[cfg(feature = "vulkan")]
                {
                    // SAFETY: as the GL arm — the display outlives the painter.
                    Box::new(unsafe {
                        VkPainter::new(display_ptr(&conn), shaders.clone())?
                    })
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
                Box::new(CpuPainter::new(shm))
            }
            // SAFETY: as above; the display outlives the painter.
            Backend::Auto => match unsafe { GlPainter::new(display_ptr(&conn), shaders.clone()) } {
                Ok(gl) => Box::new(gl),
                Err(e) => {
                    let shm = shm.clone().ok_or_else(|| {
                        format!("GPU backend unavailable ({e}) and wl_shm is missing")
                    })?;
                    eprintln!("welp: GPU backend unavailable ({e}); falling back to CPU");
                    Box::new(CpuPainter::new(shm))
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
            direction: config.direction,
            direction_vec: (1.0, 0.0),
            wallpaper: config.wallpaper.clone(),
            ipc,
            verbose: config.verbose,
            exit: false,
            dump_dir: std::env::var_os("WELP_DUMP_FRAMES").map(PathBuf::from),
            frame_log: std::env::var_os("WELP_FRAME_LOG").map(PathBuf::from),
            animations: HashMap::new(),
            anim_failed: std::collections::HashSet::new(),
            user_config: crate::config::Config::load(),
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
            daemon.painter.validate_transition(&daemon.transition_name)?;
            for out in &mut daemon.outputs {
                out.displayed = Some(path.clone());
                out.needs_paint = true;
            }
            daemon.wallpaper = Some(path);
        }

        Ok((daemon, queue))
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
        self.direction_vec = self.direction.resolve(seed);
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
        direction: Option<DirectionSpec>,
    ) -> Result<String, String> {
        let path = normalize_path(path)?;
        self.user_config = crate::config::Config::load();
        let name = transition.unwrap_or_else(|| self.transition_name.clone());
        self.painter.validate_transition(&name)?;
        // Open an animated wallpaper (if any) before mutating outputs, so a
        // missing ffmpeg or an undecodable file fails the `set` cleanly and
        // the current wallpaper stays up.
        self.ensure_animation_fresh(&path)?;
        let duration = duration.map(Duration::from_millis).unwrap_or(self.duration);
        let easing = easing.unwrap_or(self.easing);
        self.plane = plane.unwrap_or(self.plane);
        self.origin = origin.unwrap_or(self.origin);
        self.direction = direction.unwrap_or(self.direction);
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
        self.prune_animations();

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
                if self.painter.backend_name() == "cpu" {
                    names.retain(|n| crate::transition::Builtin::from_name(n).is_some());
                }
                format!("ok {}", names.join(", "))
            }
            "status" => {
                self.user_config = crate::config::Config::load();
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
                    "ok backend={} renderer={} outputs={} transition={} duration={}ms easing={} plane={} origin={} direction={} desktop={}x{} layout={} animated={} anim_fps={} transition_fps={}",
                    self.painter.backend_name(),
                    self.painter.info(),
                    outputs.join(", "),
                    self.transition_name,
                    self.duration.as_millis(),
                    self.easing.name(),
                    self.plane.name(),
                    self.origin.name(),
                    self.direction.name(),
                    self.desktop.0,
                    self.desktop.1,
                    self.layout_source,
                    if self.animations.is_empty() {
                        "no".to_string()
                    } else {
                        self.animations
                            .keys()
                            .map(|p| {
                                p.file_name()
                                    .map(|f| f.to_string_lossy().into_owned())
                                    .unwrap_or_else(|| p.display().to_string())
                            })
                            .collect::<Vec<_>>()
                            .join(",")
                    },
                    self.outputs
                        .iter()
                        .map(|o| fmt_fps(self.effective_fps(o)))
                        .collect::<Vec<_>>()
                        .join(","),
                    self.outputs
                        .iter()
                        .map(|o| fmt_fps(self.effective_transition_fps(o)))
                        .collect::<Vec<_>>()
                        .join(","),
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
                let direction = match req.param("direction") {
                    Some(raw) => match DirectionSpec::parse(raw) {
                        Ok(d) => Some(d),
                        Err(e) => return format!("err {e}"),
                    },
                    None => None,
                };
                let path = PathBuf::from(path);
                match self.apply(
                    path.as_path(), &outputs, transition, duration, easing, plane, origin, direction,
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

            let timeout_ms: libc::c_int = self.poll_timeout_ms(Instant::now());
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

/// Compact fps formatting for `status`: 60.0 -> "60", 29.97 -> "29.97".
fn fmt_fps(f: f64) -> String {
    if f == f.trunc() {
        format!("{}", f as i64)
    } else {
        format!("{f}")
    }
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

mod outputs;
mod paint;
mod anim;
mod dispatch;
