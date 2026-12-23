//! GPU backend: one EGL context, one `wl_egl_window` per output, GLES2 shaders.
//!
//! Everything is cached: shader programs keyed by their own source (so editing a
//! `.frag` file takes effect on the next `set`), textures keyed by path. A static
//! wallpaper costs zero GPU work — the frame is drawn once and the loop goes to sleep.

use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use std::os::raw::c_void;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use glow::HasContext;
use khronos_egl as egl;
use wayland_client::protocol::wl_surface::WlSurface;
use wayland_client::Proxy;
use wayland_egl::WlEglSurface;

use crate::anim::{LiveFrame, YuvMatrix};
use crate::imageutil;
use crate::transition::{self, ShaderLibrary};

/// EGL_PLATFORM_WAYLAND_KHR (khronos-egl does not export platform enums).
const EGL_PLATFORM_WAYLAND_KHR: egl::Enum = 0x31D8;
/// EGL_PLATFORM_SURFACELESS_MESA (test-only offscreen rendering).
#[cfg(test)]
const EGL_PLATFORM_SURFACELESS_MESA: egl::Enum = 0x31DD;

/// Geometry of one output, in desktop logical pixels.
#[derive(Clone, Copy, Debug)]
pub struct OutputGeom {
    pub origin: (f32, f32),
    pub size: (f32, f32),
    pub scale: i32,
}

impl OutputGeom {
    pub fn buffer_size(&self) -> (i32, i32) {
        let s = self.scale.max(1) as f32;
        (
            (self.size.0 * s).round().max(1.0) as i32,
            (self.size.1 * s).round().max(1.0) as i32,
        )
    }
}

/// What to draw on one output right now.
pub struct Scene<'a> {
    pub from: Option<&'a Path>,
    pub to: &'a Path,
    pub progress: f32,
    pub transition: &'a str,
    pub time: f32,
    pub geom: OutputGeom,
    pub desktop_size: (f32, f32),
    pub plane: transition::Plane,
    /// Radial preset origin, desktop pixels.
    pub origin_px: (f32, f32),
    /// Unit travel direction in desktop pixel space (see `u_direction`).
    pub direction: (f32, f32),
}

/// Everything `draw` needs that is not already in [`Scene`]: the target
/// size (window or framebuffer, in buffer pixels), the cover crops and the
/// radial radius, all derived from the two textures by `draw_params`.
struct DrawParams {
    width: i32,
    height: i32,
    radius: f32,
    from_rect: imageutil::UvRect,
    to_rect: imageutil::UvRect,
    /// 1.0 when the texture is stored bottom-up (stills), 0.0 top-down (live).
    from_flip: f32,
    to_flip: f32,
    from_isyuv: f32,
    to_isyuv: f32,
    from_709: f32,
    to_709: f32,
    from_full: f32,
    to_full: f32,
}

struct GpuTexture {
    id: glow::Texture,
    width: u32,
    height: u32,
    /// True when rows are stored top-down (live animation frames, uploaded
    /// without the flip copy stills get via load_bottom_up).
    top_down: bool,
    /// NV12 live frame: `id` is the luma (GL_LUMINANCE) texture and
    /// `chroma` the interleaved UV plane (GL_LUMINANCE_ALPHA, half size).
    chroma: Option<glow::Texture>,
    yuv: bool,
    bt709: bool,
    full: bool,
}

struct Program {
    id: glow::Program,
    locs: Locs,
}

// Copy so a program can be borrowed briefly and used while the painter mutates
// unrelated fields (graphics state, current surface).
#[derive(Clone, Copy)]
struct Locs {
    from: Option<glow::UniformLocation>,
    to: Option<glow::UniformLocation>,
    progress: Option<glow::UniformLocation>,
    time: Option<glow::UniformLocation>,
    resolution: Option<glow::UniformLocation>,
    from_uv: Option<glow::UniformLocation>,
    from_size: Option<glow::UniformLocation>,
    to_uv: Option<glow::UniformLocation>,
    to_size: Option<glow::UniformLocation>,
    output_origin: Option<glow::UniformLocation>,
    output_size: Option<glow::UniformLocation>,
    desktop_size: Option<glow::UniformLocation>,
    plane: Option<glow::UniformLocation>,
    origin: Option<glow::UniformLocation>,
    direction: Option<glow::UniformLocation>,
    radius: Option<glow::UniformLocation>,
    from_flip: Option<glow::UniformLocation>,
    to_flip: Option<glow::UniformLocation>,
    from_yuvtex: Option<glow::UniformLocation>,
    to_yuvtex: Option<glow::UniformLocation>,
    from_isyuv: Option<glow::UniformLocation>,
    to_isyuv: Option<glow::UniformLocation>,
    from_709: Option<glow::UniformLocation>,
    to_709: Option<glow::UniformLocation>,
    from_full: Option<glow::UniformLocation>,
    to_full: Option<glow::UniformLocation>,
}

struct Window {
    egl_surface: egl::Surface,
    wl_egl: WlEglSurface,
    width: i32,
    height: i32,
}

pub struct GlPainter {
    egl: egl::DynamicInstance<egl::EGL1_5>,
    display: egl::Display,
    config: egl::Config,
    context: egl::Context,
    gl: glow::Context,
    vbo: glow::Buffer,
    attrib_loc: u32,
    windows: HashMap<usize, Window>,
    programs: HashMap<u64, Program>,
    /// Textures by (path, frame sequence): sequence 0 is the decoded still,
    /// animated sources use their live frame sequence so a new frame uploads
    /// as a new entry (reusing the previous entry's GL name, see texture_for).
    textures: HashMap<(PathBuf, u64), Rc<GpuTexture>>,
    /// Current decoded frame per animated path, pushed by the daemon.
    live: HashMap<PathBuf, (u64, LiveFrame)>,
    shaders: ShaderLibrary,
    current: Option<usize>,
    vertex_shader: glow::Shader,
    info: String,
}

impl GlPainter {
    /// # Safety
    /// `display_ptr` must be a live `wl_display` that outlives the returned painter.
    pub unsafe fn new(
        display_ptr: *mut c_void,
        shaders: ShaderLibrary,
    ) -> Result<GlPainter, String> {
        // SAFETY: `display_ptr` is the live wl_display owned by the connection, which
        // outlives the painter (the daemon owns both).
        unsafe {
            let egl = egl::DynamicInstance::<egl::EGL1_5>::load_required()
                .map_err(|e| format!("cannot load libEGL: {e}"))?;
            let display = egl
                .get_platform_display(EGL_PLATFORM_WAYLAND_KHR, display_ptr, &[egl::ATTRIB_NONE])
                .map_err(|e| format!("eglGetPlatformDisplay(Wayland) failed: {e:?}"))?;
            let (major, minor) = egl
                .initialize(display)
                .map_err(|e| format!("eglInitialize failed: {e:?}"))?;
            egl.bind_api(egl::OPENGL_ES_API)
                .map_err(|e| format!("eglBindAPI(OpenGL ES) failed: {e:?}"))?;

            let config = egl
                .choose_first_config(
                    display,
                    &[
                        egl::RED_SIZE,
                        8,
                        egl::GREEN_SIZE,
                        8,
                        egl::BLUE_SIZE,
                        8,
                        egl::ALPHA_SIZE,
                        0,
                        egl::SURFACE_TYPE,
                        egl::WINDOW_BIT,
                        egl::RENDERABLE_TYPE,
                        egl::OPENGL_ES2_BIT,
                        egl::NONE,
                    ],
                )
                .map_err(|e| format!("eglChooseConfig failed: {e:?}"))?
                .ok_or_else(|| "no EGL config supports an ES2 window surface".to_string())?;

            let context = egl
                .create_context(
                    display,
                    config,
                    None,
                    &[egl::CONTEXT_MAJOR_VERSION, 2, egl::NONE],
                )
                .map_err(|e| format!("eglCreateContext failed: {e:?}"))?;

            Self::init_gl(egl, display, config, context, major, minor, shaders)
        }
    }

    /// Shared GL setup once an EGL context exists: make it current, build the
    /// glow context, compile the vertex shader and the fullscreen-quad VBO.
    /// Used by both the Wayland constructor and the surfaceless test one.
    fn init_gl(
        egl: egl::DynamicInstance<egl::EGL1_5>,
        display: egl::Display,
        config: egl::Config,
        context: egl::Context,
        major: i32,
        minor: i32,
        shaders: ShaderLibrary,
    ) -> Result<GlPainter, String> {
        // SAFETY: the context was just created on `display` by the caller;
        // making it current (surfaceless) is the first use.
        unsafe {
        // A current context is required before glow introspects GL_VERSION.
        egl.make_current(display, None, None, Some(context))
            .map_err(|e| format!("eglMakeCurrent failed: {e:?}"))?;

        let gl = glow::Context::from_loader_function(|name| {
            egl.get_proc_address(name)
                .map(|f| f as *const c_void)
                .unwrap_or(std::ptr::null())
        });

        let info = format!(
            "EGL {major}.{minor} / {} / {}",
            gl.get_parameter_string(glow::VENDOR),
            gl.get_parameter_string(glow::RENDERER)
        );

        let vertex_shader = compile_shader(&gl, glow::VERTEX_SHADER, transition::VERTEX_SHADER)
            .map_err(|e| format!("vertex shader: {e}"))?;

        let vbo = gl.create_buffer().map_err(|e| format!("glGenBuffers: {e}"))?;
        gl.bind_buffer(glow::ARRAY_BUFFER, Some(vbo));
        let quad: [f32; 8] = [0.0, 0.0, 1.0, 0.0, 0.0, 1.0, 1.0, 1.0];
        gl.buffer_data_u8_slice(
            glow::ARRAY_BUFFER,
            as_bytes(&quad),
            glow::STATIC_DRAW,
        );
        gl.pixel_store_i32(glow::UNPACK_ALIGNMENT, 1);
        gl.disable(glow::BLEND);
        gl.disable(glow::DEPTH_TEST);
        gl.disable(glow::SCISSOR_TEST);

        Ok(GlPainter {
            egl,
            display,
            config,
            context,
            gl,
            vbo,
            attrib_loc: 0,
            windows: HashMap::new(),
            programs: HashMap::new(),
            textures: HashMap::new(),
            live: HashMap::new(),
            shaders,
            current: None,
            vertex_shader,
            info,
        })
        }
    }

    /// Surfaceless-context constructor for tests: same painter, but rendering
    /// goes to an offscreen framebuffer instead of a `wl_surface`.
    /// `EGL_PLATFORM_SURFACELESS_MESA` + `EGL_KHR_surfaceless_context` make
    /// `make_current` with no surface work on Mesa (llvmpipe included), which
    /// is what the CPU↔GPU parity test runs on.
    #[cfg(test)]
    fn new_surfaceless(shaders: ShaderLibrary) -> Result<GlPainter, String> {
        // SAFETY: null native display = EGL_DEFAULT_DISPLAY for the surfaceless
        // platform; everything created here is owned by the returned painter.
        unsafe {
            let egl = egl::DynamicInstance::<egl::EGL1_5>::load_required()
                .map_err(|e| format!("cannot load libEGL: {e}"))?;
            let display = egl
                .get_platform_display(
                    EGL_PLATFORM_SURFACELESS_MESA,
                    std::ptr::null_mut(),
                    &[egl::ATTRIB_NONE],
                )
                .map_err(|e| format!("eglGetPlatformDisplay(surfaceless) failed: {e:?}"))?;
            let (major, minor) = egl
                .initialize(display)
                .map_err(|e| format!("eglInitialize failed: {e:?}"))?;
            egl.bind_api(egl::OPENGL_ES_API)
                .map_err(|e| format!("eglBindAPI(OpenGL ES) failed: {e:?}"))?;
            let config = egl
                .choose_first_config(
                    display,
                    &[
                        egl::RED_SIZE,
                        8,
                        egl::GREEN_SIZE,
                        8,
                        egl::BLUE_SIZE,
                        8,
                        egl::ALPHA_SIZE,
                        0,
                        egl::SURFACE_TYPE,
                        egl::PBUFFER_BIT,
                        egl::RENDERABLE_TYPE,
                        egl::OPENGL_ES2_BIT,
                        egl::NONE,
                    ],
                )
                .map_err(|e| format!("eglChooseConfig failed: {e:?}"))?
                .ok_or_else(|| "no EGL config supports an ES2 surfaceless context".to_string())?;
            let context = egl
                .create_context(display, config, None, &[egl::CONTEXT_MAJOR_VERSION, 2, egl::NONE])
                .map_err(|e| format!("eglCreateContext failed: {e:?}"))?;
            Self::init_gl(egl, display, config, context, major, minor, shaders)
        }
    }

    pub fn info(&self) -> &str {
        &self.info
    }

    /// Create or resize the EGL window for `key`. `width`/`height` are buffer pixels.
    pub fn ensure_window(
        &mut self,
        key: usize,
        surface: &WlSurface,
        width: i32,
        height: i32,
    ) -> Result<(), String> {
        let width = width.max(1);
        let height = height.max(1);
        if let Some(win) = self.windows.get_mut(&key) {
            if win.width != width || win.height != height {
                win.wl_egl.resize(width, height, 0, 0);
                win.width = width;
                win.height = height;
                self.current = None;
            }
            return Ok(());
        }

        let wl_egl = WlEglSurface::new(surface.id(), width, height)
            .map_err(|e| format!("wl_egl_window_create failed: {e:?}"))?;
        // SAFETY: the wl_egl_window lives in `Window`, which is dropped before the
        // wl_surface (the daemon drops painter windows first).
        let egl_surface = unsafe {
            self.egl
                .create_window_surface(
                    self.display,
                    self.config,
                    wl_egl.ptr() as *mut c_void,
                    None,
                )
                .map_err(|e| format!("eglCreateWindowSurface failed: {e:?}"))?
        };
        self.windows.insert(key, Window { egl_surface, wl_egl, width, height });
        Ok(())
    }

    pub fn forget_window(&mut self, key: usize) {
        if let Some(win) = self.windows.remove(&key) {
            let _ = self.egl.destroy_surface(self.display, win.egl_surface);
            self.current = None;
        }
    }

    /// Drop every window (used when quitting).
    pub fn destroy(&mut self) {
        let keys: Vec<usize> = self.windows.keys().copied().collect();
        for k in keys {
            self.forget_window(k);
        }
        // SAFETY: all GL objects below are owned by this painter.
        unsafe {
            for (_, tex) in self.textures.drain() {
                if let Ok(t) = Rc::try_unwrap(tex) {
                    self.gl.delete_texture(t.id);
                    if let Some(uv) = t.chroma {
                        self.gl.delete_texture(uv);
                    }
                }
            }
            for (_, prog) in self.programs.drain() {
                self.gl.delete_program(prog.id);
            }
            self.gl.delete_shader(self.vertex_shader);
            self.gl.delete_buffer(self.vbo);
            let _ = self
                .egl
                .make_current(self.display, None, None, None);
            let _ = self.egl.destroy_context(self.display, self.context);
            let _ = self.egl.terminate(self.display);
        }
    }

    /// Compile (and cache) a transition without drawing anything, so `welp set` can
    /// report a bad shader before the wallpaper changes.
    pub fn preflight(&mut self, name: &str) -> Result<(), String> {
        self.program_for(name).map(|_| ())
    }

    /// Decode and upload an image now, so the first frame does not pay for it.
    pub fn prepare(&mut self, path: &Path) -> Result<(), String> {
        self.texture_for(path).map(|_| ())
    }

    fn program_for(&mut self, name: &str) -> Result<&Program, String> {
        let source = self.shaders.fragment_source(name)?;
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        source.hash(&mut hasher);
        let key = hasher.finish();

        if !self.programs.contains_key(&key) {
            let fragment = compile_shader(&self.gl, glow::FRAGMENT_SHADER, &source)
                .map_err(|e| format!("shader '{name}': {e}"))?;
            // SAFETY: shaders/handles are ours and the context is current.
            unsafe {
                let id = self.gl.create_program().map_err(|e| e.to_string())?;
                self.gl.attach_shader(id, self.vertex_shader);
                self.gl.attach_shader(id, fragment);
                self.gl.link_program(id);
                let linked = self.gl.get_program_link_status(id);
                self.gl.detach_shader(id, fragment);
                self.gl.delete_shader(fragment);
                if !linked {
                    let log = self.gl.get_program_info_log(id);
                    self.gl.delete_program(id);
                    return Err(format!("shader '{name}' failed to link: {log}"));
                }
                let locs = Locs::resolve(&self.gl, id);
                let attrib = self.gl.get_attrib_location(id, "a_pos").unwrap_or(0);
                self.programs.insert(key, Program { id, locs });
                self.attrib_loc = attrib;
            }
        }
        Ok(&self.programs[&key])
    }

    /// Push a decoded animation frame for `path`. The next `texture_for`
    /// uploads it (reusing the previous frame's GL texture name when the
    /// size is unchanged — the common case — so per-frame cost is the pixel
    /// upload, not allocation churn).
    pub fn set_live_frame(
        &mut self,
        path: &Path,
        seq: u64,
        frame: LiveFrame,
    ) {
        self.live.insert(path.to_path_buf(), (seq, frame));
    }

    fn texture_for(&mut self, path: &Path) -> Result<Rc<GpuTexture>, String> {
        let (seq, live_frame) = match self.live.get(path) {
            Some((seq, frame)) => (*seq, Some(frame.clone())),
            None => (0, None),
        };
        let key = (path.to_path_buf(), seq);
        if let Some(tex) = self.textures.get(&key) {
            return Ok(tex.clone());
        }
        if let Some(LiveFrame::Rgba(img)) = live_frame.clone() {
            // Live frames upload top-down as decoded; the shader flips via
            // u_from_flip/u_to_flip (see ww_pick), so there is no per-frame
            // flip copy of the whole picture.
            // Ping-pong reuse: re-upload into the texture from two frames
            // ago, not last frame's. Writing into a texture the previous
            // draw is still sampling stalls on implicit sync (measured
            // ~16 ms median paint at 1440p); tex_sub_image_2d into an
            // idle texture of the same size avoids both the realloc of
            // tex_image_2d and that stall.
            let reuse_key = if seq >= 2 {
                self.textures.keys().find(|(p, s)| p == path && *s == seq - 2).cloned()
            } else {
                None
            };
            if let Some(old_key) = reuse_key {
                let old = self.textures[&old_key].clone();
                if old.width == img.width && old.height == img.height {
                    // SAFETY: texture creation on our own context (the single
                    // context is current from init_gl onwards).
                    unsafe {
                        self.gl.bind_texture(glow::TEXTURE_2D, Some(old.id));
                        self.gl.tex_sub_image_2d(
                            glow::TEXTURE_2D,
                            0,
                            0,
                            0,
                            img.width as i32,
                            img.height as i32,
                            glow::RGBA,
                            glow::UNSIGNED_BYTE,
                            glow::PixelUnpackData::Slice(Some(&img.rgba)),
                        );
                    }
                    self.textures.remove(&old_key);
                    self.textures.insert(key, old.clone());
                    return Ok(old);
                }
                // Size changed: drop the stale entry (its GL name is
                // deleted by trim_textures/destroy; rare path).
                self.textures.remove(&old_key);
            }
            let tex = Rc::new(self.upload_texture(img.width, img.height, &img.rgba, true)?);
            self.textures.insert(key, tex.clone());
            return Ok(tex);
        }
        if let Some(LiveFrame::Nv12 { width, height, data, matrix }) = live_frame {
            // NV12: luma plane then interleaved chroma at half resolution.
            // Same ping-pong discipline as RGBA live frames.
            let y_len = width as usize * height as usize;
            let (y_plane, uv_plane) = data.split_at(y_len);
            let reuse_key = if seq >= 2 {
                self.textures.keys().find(|(p, s)| p == path && *s == seq - 2).cloned()
            } else {
                None
            };
            if let Some(old_key) = reuse_key {
                let old = self.textures[&old_key].clone();
                if old.yuv && old.width == width && old.height == height {
                    let chroma = old.chroma.expect("yuv textures carry chroma");
                    // SAFETY: own context; plane sizes match the textures.
                    unsafe {
                        self.gl.bind_texture(glow::TEXTURE_2D, Some(old.id));
                        self.gl.tex_sub_image_2d(
                            glow::TEXTURE_2D, 0, 0, 0,
                            width as i32, height as i32,
                            glow::LUMINANCE, glow::UNSIGNED_BYTE,
                            glow::PixelUnpackData::Slice(Some(y_plane)),
                        );
                        self.gl.bind_texture(glow::TEXTURE_2D, Some(chroma));
                        self.gl.tex_sub_image_2d(
                            glow::TEXTURE_2D, 0, 0, 0,
                            (width / 2) as i32, (height / 2) as i32,
                            glow::LUMINANCE_ALPHA, glow::UNSIGNED_BYTE,
                            glow::PixelUnpackData::Slice(Some(uv_plane)),
                        );
                    }
                    self.textures.remove(&old_key);
                    self.textures.insert(key, old.clone());
                    return Ok(old);
                }
                self.textures.remove(&old_key);
            }
            let tex = Rc::new(self.upload_yuv_texture(width, height, y_plane, uv_plane, matrix)?);
            self.textures.insert(key, tex.clone());
            return Ok(tex);
        }
        if let Some(tex) = self.textures.get(&key) {
            return Ok(tex.clone());
        }
        // GL textures start at the bottom-left, decoded images at the top-left, so the
        // rows are converted straight into that order: v=0 is the bottom of the picture
        // and the result is upright.
        let img = imageutil::load_bottom_up(path)?;
        let tex = Rc::new(self.upload_texture(img.width, img.height, &img.rgba, false)?);
        self.textures.insert(key, tex.clone());
        Ok(tex)
    }

    fn upload_texture(&self, width: u32, height: u32, rgba: &[u8], top_down: bool) -> Result<GpuTexture, String> {
        // SAFETY: texture creation on our own context.
        unsafe {
            let id = self.gl.create_texture().map_err(|e| e.to_string())?;
            self.gl.bind_texture(glow::TEXTURE_2D, Some(id));
            self.gl.tex_parameter_i32(glow::TEXTURE_2D, glow::TEXTURE_MIN_FILTER, glow::LINEAR as i32);
            self.gl.tex_parameter_i32(glow::TEXTURE_2D, glow::TEXTURE_MAG_FILTER, glow::LINEAR as i32);
            self.gl.tex_parameter_i32(glow::TEXTURE_2D, glow::TEXTURE_WRAP_S, glow::CLAMP_TO_EDGE as i32);
            self.gl.tex_parameter_i32(glow::TEXTURE_2D, glow::TEXTURE_WRAP_T, glow::CLAMP_TO_EDGE as i32);
            self.gl.tex_image_2d(
                glow::TEXTURE_2D,
                0,
                glow::RGBA as i32,
                width as i32,
                height as i32,
                0,
                glow::RGBA,
                glow::UNSIGNED_BYTE,
                glow::PixelUnpackData::Slice(Some(rgba)),
            );
            Ok(GpuTexture { id, width, height, top_down, chroma: None, yuv: false, bt709: false, full: false })
        }
    }

    fn upload_yuv_texture(
        &self,
        width: u32,
        height: u32,
        y_plane: &[u8],
        uv_plane: &[u8],
        matrix: YuvMatrix,
    ) -> Result<GpuTexture, String> {
        // SAFETY: texture creation on our own context.
        unsafe {
            let make = |internal: u32, w: i32, h: i32, data: &[u8]| -> Result<glow::Texture, String> {
                let id = self.gl.create_texture().map_err(|e| e.to_string())?;
                self.gl.bind_texture(glow::TEXTURE_2D, Some(id));
                self.gl.tex_parameter_i32(glow::TEXTURE_2D, glow::TEXTURE_MIN_FILTER, glow::LINEAR as i32);
                self.gl.tex_parameter_i32(glow::TEXTURE_2D, glow::TEXTURE_MAG_FILTER, glow::LINEAR as i32);
                self.gl.tex_parameter_i32(glow::TEXTURE_2D, glow::TEXTURE_WRAP_S, glow::CLAMP_TO_EDGE as i32);
                self.gl.tex_parameter_i32(glow::TEXTURE_2D, glow::TEXTURE_WRAP_T, glow::CLAMP_TO_EDGE as i32);
                self.gl.tex_image_2d(
                    glow::TEXTURE_2D, 0, internal as i32, w, h, 0,
                    internal, glow::UNSIGNED_BYTE,
                    glow::PixelUnpackData::Slice(Some(data)),
                );
                Ok(id)
            };
            let id = make(glow::LUMINANCE, width as i32, height as i32, y_plane)?;
            let chroma = make(
                glow::LUMINANCE_ALPHA,
                (width / 2) as i32,
                (height / 2) as i32,
                uv_plane,
            )?;
            Ok(GpuTexture {
                id,
                width,
                height,
                top_down: true,
                chroma: Some(chroma),
                yuv: true,
                bt709: matrix.bt709,
                full: matrix.full_range,
            })
        }
    }

    /// Draw and present one output. When `dump` is set, the drawn frame is read back
    /// from the framebuffer and written as a PNG (a debugging aid for shader authors).
    pub fn paint(&mut self, key: usize, scene: &Scene, dump: Option<&Path>) -> Result<(), String> {
        let Some(win) = self.windows.get(&key) else {
            return Err(format!("no EGL window for output {key}"));
        };
        let (egl_surface, width, height) = (win.egl_surface, win.width, win.height);

        // Context current before any texture upload: texture_for issues GL
        // calls that require a current context, and relying on whichever
        // surface a previous paint left current is fragile.
        if self.current != Some(key) {
            self.egl
                .make_current(
                    self.display,
                    Some(egl_surface),
                    Some(egl_surface),
                    Some(self.context),
                )
                .map_err(|e| format!("eglMakeCurrent failed: {e:?}"))?;
            // Do not block the daemon loop on any one monitor's vsync.
            // eglSwapInterval applies to the window of the current surface,
            // so it must be called after make_current, per output.
            let _ = self.egl.swap_interval(self.display, 0);
            self.current = Some(key);
        }

        let to = self.texture_for(scene.to)?;
        let from = match scene.from {
            Some(p) => self.texture_for(p)?,
            None => to.clone(),
        };
        let params = self.draw_params(&from, &to, scene, width, height);

        // Copy the program handle out so the painter stays mutable below.
        let (program_id, locs) = {
            let program = self.program_for(scene.transition)?;
            (program.id, program.locs)
        };

        self.draw(program_id, &locs, &from, &to, scene, &params);

        // Read before swapping: the back buffer is what we just drew.
        if let Some(path) = dump {
            if let Err(e) = self.read_back(width, height, path) {
                eprintln!("welp: cannot dump frame: {e}");
            }
        }

        self.egl
            .swap_buffers(self.display, egl_surface)
            .map_err(|e| format!("eglSwapBuffers failed: {e:?}"))?;

        self.trim_textures(scene);
        Ok(())
    }

    /// Target size, cover crops and radial radius for one draw.
    fn draw_params(
        &self,
        from: &GpuTexture,
        to: &GpuTexture,
        scene: &Scene,
        width: i32,
        height: i32,
    ) -> DrawParams {
        // Which crop the shaders sample from: this output's own cover crop, or one
        // image spanning the whole desktop bounding box.
        let (crop_w, crop_h) = match scene.plane {
            transition::Plane::Desktop => (
                scene.desktop_size.0.max(1.0).round() as u32,
                scene.desktop_size.1.max(1.0).round() as u32,
            ),
            transition::Plane::PerOutput => (width.max(1) as u32, height.max(1) as u32),
        };
        let (from_rect, to_rect) = (
            imageutil::UvRect::cover(from.width, from.height, crop_w, crop_h),
            imageutil::UvRect::cover(to.width, to.height, crop_w, crop_h),
        );
        let radius = {
            let canvas = transition::Canvas {
                origin: scene.geom.origin,
                size: scene.geom.size,
                desktop: scene.desktop_size,
                scale: scene.geom.scale.max(1) as f32,
                plane: scene.plane,
                origin_px: scene.origin_px,
                direction: scene.direction,
            };
            canvas.max_radius()
        };
        DrawParams {
            width,
            height,
            radius,
            from_rect,
            to_rect,
            from_flip: if from.top_down { 0.0 } else { 1.0 },
            to_flip: if to.top_down { 0.0 } else { 1.0 },
            from_isyuv: if from.yuv { 1.0 } else { 0.0 },
            to_isyuv: if to.yuv { 1.0 } else { 0.0 },
            from_709: if from.bt709 { 1.0 } else { 0.0 },
            to_709: if to.bt709 { 1.0 } else { 0.0 },
            from_full: if from.full { 1.0 } else { 0.0 },
            to_full: if to.full { 1.0 } else { 0.0 },
        }
    }

    /// The one place uniforms are set and the quad is drawn. Shared by
    /// `paint` (window surface) and the test-only `paint_offscreen`
    /// (framebuffer), so the CPU↔GPU parity test exercises the production
    /// draw rather than a copy of it. The caller must have the context
    /// current and the target bound.
    fn draw(
        &self,
        program_id: glow::Program,
        locs: &Locs,
        from: &GpuTexture,
        to: &GpuTexture,
        scene: &Scene,
        params: &DrawParams,
    ) {
        let (width, height) = (params.width, params.height);
        let width_f = width as f32;
        let height_f = height as f32;
        let (from_rect, to_rect, radius) = (params.from_rect, params.to_rect, params.radius);
        let attrib_loc = self.attrib_loc;
        // SAFETY: GL state is set on this painter's own context.
        unsafe {
            self.gl.viewport(0, 0, width, height);
            self.gl.use_program(Some(program_id));

            self.gl.active_texture(glow::TEXTURE0);
            self.gl.bind_texture(glow::TEXTURE_2D, Some(from.id));
            self.gl.uniform_1_i32(locs.from.as_ref(), 0);

            self.gl.active_texture(glow::TEXTURE1);
            self.gl.bind_texture(glow::TEXTURE_2D, Some(to.id));
            self.gl.uniform_1_i32(locs.to.as_ref(), 1);

            self.gl.uniform_1_f32(locs.progress.as_ref(), scene.progress);
            self.gl.uniform_1_f32(locs.time.as_ref(), scene.time);
            self.gl.uniform_2_f32_slice(locs.resolution.as_ref(), &[width_f, height_f]);
            self.gl
                .uniform_2_f32_slice(locs.from_uv.as_ref(), &[from_rect.u0, from_rect.v0]);
            self.gl
                .uniform_2_f32_slice(locs.from_size.as_ref(), &[from_rect.du, from_rect.dv]);
            self.gl
                .uniform_2_f32_slice(locs.to_uv.as_ref(), &[to_rect.u0, to_rect.v0]);
            self.gl
                .uniform_2_f32_slice(locs.to_size.as_ref(), &[to_rect.du, to_rect.dv]);
            self.gl.uniform_2_f32_slice(
                locs.output_origin.as_ref(),
                &[scene.geom.origin.0, scene.geom.origin.1],
            );
            self.gl.uniform_2_f32_slice(
                locs.output_size.as_ref(),
                &[scene.geom.size.0, scene.geom.size.1],
            );
            self.gl.uniform_2_f32_slice(
                locs.desktop_size.as_ref(),
                &[scene.desktop_size.0.max(1.0), scene.desktop_size.1.max(1.0)],
            );
            self.gl
                .uniform_1_f32(locs.plane.as_ref(), scene.plane.as_f32());
            self.gl.uniform_1_f32(locs.from_flip.as_ref(), params.from_flip);
            self.gl.uniform_1_f32(locs.to_flip.as_ref(), params.to_flip);
            self.gl.active_texture(glow::TEXTURE2);
            self.gl.bind_texture(glow::TEXTURE_2D, Some(from.chroma.unwrap_or(from.id)));
            self.gl.uniform_1_i32(locs.from_yuvtex.as_ref(), 2);
            self.gl.active_texture(glow::TEXTURE3);
            self.gl.bind_texture(glow::TEXTURE_2D, Some(to.chroma.unwrap_or(to.id)));
            self.gl.uniform_1_i32(locs.to_yuvtex.as_ref(), 3);
            self.gl.uniform_1_f32(locs.from_isyuv.as_ref(), params.from_isyuv);
            self.gl.uniform_1_f32(locs.to_isyuv.as_ref(), params.to_isyuv);
            self.gl.uniform_1_f32(locs.from_709.as_ref(), params.from_709);
            self.gl.uniform_1_f32(locs.to_709.as_ref(), params.to_709);
            self.gl.uniform_1_f32(locs.from_full.as_ref(), params.from_full);
            self.gl.uniform_1_f32(locs.to_full.as_ref(), params.to_full);
            self.gl.uniform_2_f32_slice(
                locs.origin.as_ref(),
                &[scene.origin_px.0, scene.origin_px.1],
            );
            self.gl.uniform_2_f32_slice(
                locs.direction.as_ref(),
                &[scene.direction.0, scene.direction.1],
            );
            self.gl.uniform_1_f32(locs.radius.as_ref(), radius);

            self.gl.bind_buffer(glow::ARRAY_BUFFER, Some(self.vbo));
            self.gl.enable_vertex_attrib_array(attrib_loc);
            self.gl
                .vertex_attrib_pointer_f32(attrib_loc, 2, glow::FLOAT, false, 8, 0);
            self.gl.draw_arrays(glow::TRIANGLE_STRIP, 0, 4);
        }
    }

    /// Test-only: draw `scene` into an offscreen framebuffer and read it back
    /// as top-down RGBA. This is the headless counterpart of the
    /// `WELP_DUMP_FRAMES` debugging aid, and what the CPU↔GPU parity test
    /// compares against `transition::blend_rows`.
    #[cfg(test)]
    fn paint_offscreen(&mut self, scene: &Scene) -> Result<Vec<u8>, String> {
        self.egl
            .make_current(self.display, None, None, Some(self.context))
            .map_err(|e| format!("eglMakeCurrent(surfaceless) failed: {e:?}"))?;
        self.current = None;
        let to = self.texture_for(scene.to)?;
        let from = match scene.from {
            Some(p) => self.texture_for(p)?,
            None => to.clone(),
        };
        let (width, height) = scene.geom.buffer_size();
        let params = self.draw_params(&from, &to, scene, width, height);
        let (program_id, locs) = {
            let program = self.program_for(scene.transition)?;
            (program.id, program.locs)
        };

        // SAFETY: the surfaceless context is current and every GL object
        // touched here is created and destroyed by this call.
        let pixels = unsafe {
            let fb = self.gl.create_framebuffer().map_err(|e| e.to_string())?;
            let tex = self.gl.create_texture().map_err(|e| e.to_string())?;
            self.gl.bind_texture(glow::TEXTURE_2D, Some(tex));
            self.gl.tex_parameter_i32(glow::TEXTURE_2D, glow::TEXTURE_MIN_FILTER, glow::LINEAR as i32);
            self.gl.tex_parameter_i32(glow::TEXTURE_2D, glow::TEXTURE_MAG_FILTER, glow::LINEAR as i32);
            self.gl.tex_parameter_i32(glow::TEXTURE_2D, glow::TEXTURE_WRAP_S, glow::CLAMP_TO_EDGE as i32);
            self.gl.tex_parameter_i32(glow::TEXTURE_2D, glow::TEXTURE_WRAP_T, glow::CLAMP_TO_EDGE as i32);
            let empty = vec![0u8; (width.max(1) * height.max(1) * 4) as usize];
            self.gl.tex_image_2d(
                glow::TEXTURE_2D,
                0,
                glow::RGBA as i32,
                width,
                height,
                0,
                glow::RGBA,
                glow::UNSIGNED_BYTE,
                glow::PixelUnpackData::Slice(Some(&empty)),
            );
            self.gl.bind_framebuffer(glow::FRAMEBUFFER, Some(fb));
            self.gl.framebuffer_texture_2d(
                glow::FRAMEBUFFER,
                glow::COLOR_ATTACHMENT0,
                glow::TEXTURE_2D,
                Some(tex),
                0,
            );
            if self.gl.check_framebuffer_status(glow::FRAMEBUFFER) != glow::FRAMEBUFFER_COMPLETE {
                self.gl.bind_framebuffer(glow::FRAMEBUFFER, None);
                self.gl.delete_framebuffer(fb);
                self.gl.delete_texture(tex);
                return Err("offscreen framebuffer is incomplete".to_string());
            }
            self.draw(program_id, &locs, &from, &to, scene, &params);
            let mut raw = vec![0u8; empty.len()];
            self.gl.read_pixels(
                0,
                0,
                width,
                height,
                glow::RGBA,
                glow::UNSIGNED_BYTE,
                glow::PixelPackData::Slice(Some(&mut raw)),
            );
            self.gl.bind_framebuffer(glow::FRAMEBUFFER, None);
            self.gl.delete_framebuffer(fb);
            self.gl.delete_texture(tex);
            // GL's origin is bottom-left; the CPU reference is top-down.
            let stride = (width.max(1) * 4) as usize;
            let mut flipped = vec![0u8; raw.len()];
            for y in 0..height.max(1) as usize {
                let src = (height.max(1) as usize - 1 - y) * stride;
                flipped[y * stride..(y + 1) * stride]
                    .copy_from_slice(&raw[src..src + stride]);
            }
            flipped
        };
        Ok(pixels)
    }

    /// Read the current framebuffer back and save it as RGBA PNG (top-down).
    /// Private: the only caller is `paint`'s dump path, with the context
    /// current (it has just drawn).
    fn read_back(&self, width: i32, height: i32, path: &Path) -> Result<(), String> {
        // SAFETY: our own context, made current by the caller (`paint`).
        unsafe {
            let w = width.max(1) as usize;
            let h = height.max(1) as usize;
            let mut pixels = vec![0u8; w * h * 4];
            self.gl.read_pixels(
                0,
                0,
                w as i32,
                h as i32,
                glow::RGBA,
                glow::UNSIGNED_BYTE,
                glow::PixelPackData::Slice(Some(&mut pixels)),
            );
            // GL's origin is bottom-left, PNG's is top-left.
            let stride = w * 4;
            let mut flipped = vec![0u8; pixels.len()];
            for y in 0..h {
                let src = (h - 1 - y) * stride;
                flipped[y * stride..(y + 1) * stride].copy_from_slice(&pixels[src..src + stride]);
            }
            image::save_buffer(path, &flipped, w as u32, h as u32, image::ColorType::Rgba8)
                .map_err(|e| format!("{}: {e}", path.display()))
        }
    }

    /// Keep at most a handful of decoded wallpapers resident.
    fn trim_textures(&mut self, scene: &Scene) {
        const MAX: usize = 6;
        if self.textures.len() <= MAX {
            return;
        }
        let keep: Vec<(PathBuf, u64)> = [scene.to, scene.from.unwrap_or(scene.to)]
            .iter()
            .map(|p| {
                let seq = self.live.get(*p).map(|(s, _)| *s).unwrap_or(0);
                (p.to_path_buf(), seq)
            })
            .collect();
        let mut removable: Vec<((PathBuf, u64), u32)> = self
            .textures
            .iter()
            .filter(|(k, t)| !keep.contains(k) && Rc::strong_count(t) == 1)
            .map(|(k, t)| (k.clone(), t.width * t.height))
            .collect();
        // Evict the smallest first: the big one is likely the current wallpaper.
        removable.sort_by_key(|(_, px)| *px);
        for (path, _) in removable {
            if self.textures.len() <= MAX {
                break;
            }
            if let Some(tex) = self.textures.remove(&path) {
                if let Ok(t) = Rc::try_unwrap(tex) {
                    // SAFETY: the texture is ours and no longer referenced.
                    unsafe {
                        self.gl.delete_texture(t.id);
                        if let Some(uv) = t.chroma {
                            self.gl.delete_texture(uv);
                        }
                    }
                }
            }
        }
    }
}

impl Locs {
    fn resolve(gl: &glow::Context, program: glow::Program) -> Locs {
        // SAFETY: `program` is a linked program on the current context.
        let get = |name: &str| unsafe { gl.get_uniform_location(program, name) };
        Locs {
            from: get("u_from"),
            to: get("u_to"),
            progress: get("u_progress"),
            time: get("u_time"),
            resolution: get("u_resolution"),
            from_uv: get("u_from_uv"),
            from_size: get("u_from_size"),
            to_uv: get("u_to_uv"),
            to_size: get("u_to_size"),
            output_origin: get("u_output_origin"),
            plane: get("u_plane"),
            origin: get("u_origin"),
            direction: get("u_direction"),
            radius: get("u_radius"),
            from_flip: get("u_from_flip"),
            to_flip: get("u_to_flip"),
            from_yuvtex: get("u_from_yuvtex"),
            to_yuvtex: get("u_to_yuvtex"),
            from_isyuv: get("u_from_isyuv"),
            to_isyuv: get("u_to_isyuv"),
            from_709: get("u_from_709"),
            to_709: get("u_to_709"),
            from_full: get("u_from_full"),
            to_full: get("u_to_full"),
            output_size: get("u_output_size"),
            desktop_size: get("u_desktop_size"),
        }
    }
}

fn as_bytes(data: &[f32]) -> &[u8] {
    // SAFETY: f32 has no padding and the slice stays alive for the call.
    unsafe { std::slice::from_raw_parts(data.as_ptr() as *const u8, std::mem::size_of_val(data)) }
}

fn compile_shader(
    gl: &glow::Context,
    kind: u32,
    source: &str,
) -> Result<glow::Shader, String> {
    // SAFETY: shader creation on our own context.
    unsafe {
        let shader = gl.create_shader(kind).map_err(|e| e.to_string())?;
        gl.shader_source(shader, source);
        gl.compile_shader(shader);
        if !gl.get_shader_compile_status(shader) {
            let log = gl.get_shader_info_log(shader);
            gl.delete_shader(shader);
            let first = source.lines().take(1).next().unwrap_or("");
            return Err(format!("compile failed ({first}): {log}"));
        }
        Ok(shader)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transition::{blend_rows, Builtin, Canvas, Order, Plane};

    /// Same gradient pair the CPU-reference tests use, so resampling presets
    /// (slide/zoom/ripple) actually move pixels.
    fn gradient(w: usize, h: usize, to: bool) -> Vec<u8> {
        let mut buf = Vec::with_capacity(w * h * 4);
        for y in 0..h {
            for x in 0..w {
                if to {
                    buf.extend_from_slice(&[
                        (200 - (x * 3 % 200)) as u8,
                        (210 - (y * 5 % 210)) as u8,
                        220,
                        255,
                    ]);
                } else {
                    buf.extend_from_slice(&[(x * 4 % 256) as u8, (y * 9 % 256) as u8, 30, 255]);
                }
            }
        }
        buf
    }

    /// Headless CPU↔GPU parity: render every preset at intermediate progress
    /// through the production GL draw path (offscreen FBO, surfaceless EGL —
    /// no compositor needed) and compare against the scalar CPU reference
    /// `blend_rows`. This replaces the manual `WELP_DUMP_FRAMES` eyeball
    /// check: a visual tweak made on only one side now fails here.
    ///
    /// Tolerances are per-channel absolute differences over all pixels: the
    /// mean must be within rounding distance, and only a small fraction of
    /// pixels may differ by more than 16 LSB (float-vs-fixed-point sampling
    /// on edges, and sin-hash threshold flips in `dissolve`).
    #[test]
    fn gpu_frames_match_cpu_reference_at_intermediate_progress() {
        let mut painter = match GlPainter::new_surfaceless(ShaderLibrary::new(None)) {
            Ok(p) => p,
            Err(e) => {
                eprintln!("skipping GPU parity test, surfaceless EGL unavailable: {e}");
                return;
            }
        };
        let (w, h) = (64usize, 36usize);
        let dir = std::env::temp_dir().join(format!("welp-gpu-parity-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let from_buf = gradient(w, h, false);
        let to_buf = gradient(w, h, true);
        let from_path = dir.join("from.png");
        let to_path = dir.join("to.png");
        image::save_buffer(&from_path, &from_buf, w as u32, h as u32, image::ColorType::Rgba8)
            .unwrap();
        image::save_buffer(&to_path, &to_buf, w as u32, h as u32, image::ColorType::Rgba8)
            .unwrap();

        let plain = Canvas::single(w, h);
        let mut diag = Canvas::single(w, h);
        // 30° rather than 45°: at exactly 45° on this small canvas the slide
        // seam passes through pixel centres, so GPU interpolation flips the
        // whole seam row to the other image (a test-geometry degeneracy).
        diag.direction = crate::transition::DirectionSpec::Angle(30.0).resolve(1);
        let mut failures = Vec::new();
        for canvas in [plain, diag] {
        let directional = canvas.direction != (1.0, 0.0);
        let geom = OutputGeom {
            origin: (0.0, 0.0),
            size: (w as f32, h as f32),
            scale: 1,
        };
        for kind in Builtin::ALL {
            if directional
                && !matches!(*kind, Builtin::Wipe | Builtin::Slide | Builtin::Blinds)
            {
                continue;
            }
            for p in [0.25f32, 0.5, 0.75] {
                let mut cpu = vec![0u8; w * h * 4];
                blend_rows(
                    *kind, &canvas, p, &from_buf, &to_buf, w, h, w, h, 0, h, &mut cpu,
                    Order::Rgba,
                );
                let scene = Scene {
                    from: Some(&from_path),
                    to: &to_path,
                    progress: p,
                    transition: kind.name(),
                    time: 0.0,
                    geom,
                    desktop_size: (w as f32, h as f32),
                    plane: Plane::PerOutput,
                    origin_px: (w as f32 * 0.5, h as f32 * 0.5),
                    direction: canvas.direction,
                };
                let gpu = painter.paint_offscreen(&scene).unwrap();
                assert_eq!(gpu.len(), cpu.len());
                let (mut sum, mut max, mut over16, mut over48) = (0u64, 0i32, 0usize, 0usize);
                for px in cpu.chunks_exact(4).zip(gpu.chunks_exact(4)) {
                    let mut worst = 0i32;
                    for c in 0..4 {
                        let d = (px.0[c] as i32 - px.1[c] as i32).abs();
                        sum += d as u64;
                        worst = worst.max(d);
                    }
                    max = max.max(worst);
                    if worst > 16 {
                        over16 += 1;
                    }
                    if worst > 48 {
                        over48 += 1;
                    }
                }
                let pixels = (w * h) as f64;
                let mean = sum as f64 / (pixels * 4.0);
                let frac16 = over16 as f64 / pixels;
                let frac48 = over48 as f64 / pixels;
                eprintln!(
                    "parity {:<8} p={p:.2} mean={mean:.3} max={max} >16={:.2}% >48={:.2}%",
                    kind.name(),
                    frac16 * 100.0,
                    frac48 * 100.0
                );
                if !(mean <= 2.0 && frac16 <= 0.02 && frac48 <= 0.002) {
                    failures.push(format!(
                        "{} p={p}: mean={mean:.3} max={max} >16={:.2}% >48={:.2}%",
                        kind.name(),
                        frac16 * 100.0,
                        frac48 * 100.0
                    ));
                }
            }
        }
        }
        let _ = std::fs::remove_dir_all(&dir);
        assert!(failures.is_empty(), "GPU/CPU parity failures:\n{}", failures.join("\n"));
    }
}
