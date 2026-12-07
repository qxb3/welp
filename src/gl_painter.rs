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

use crate::imageutil;
use crate::transition::{self, ShaderLibrary};

/// EGL_PLATFORM_WAYLAND_KHR (khronos-egl does not export platform enums).
const EGL_PLATFORM_WAYLAND_KHR: egl::Enum = 0x31D8;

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
}

struct GpuTexture {
    id: glow::Texture,
    width: u32,
    height: u32,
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
    radius: Option<glow::UniformLocation>,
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
    textures: HashMap<PathBuf, Rc<GpuTexture>>,
    shaders: ShaderLibrary,
    current: Option<usize>,
    vertex_shader: glow::Shader,
    info: String,
}

impl GlPainter {
    pub fn new(display_ptr: *mut c_void, shaders: ShaderLibrary) -> Result<GlPainter, String> {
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

            // Do not block the daemon loop on any one monitor's vsync.
            let _ = egl.swap_interval(display, 0);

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
                shaders,
                current: None,
                vertex_shader,
                info,
            })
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

    fn texture_for(&mut self, path: &Path) -> Result<Rc<GpuTexture>, String> {
        if let Some(tex) = self.textures.get(path) {
            return Ok(tex.clone());
        }
        let img = imageutil::load(path)?;
        // GL textures start at the bottom-left, decoded images at the top-left. Upload
        // bottom-up so that v=0 is the bottom of the picture and the result is upright.
        let stride = img.width as usize * 4;
        let mut rows = vec![0u8; img.rgba.len()];
        for y in 0..img.height as usize {
            let src = (img.height as usize - 1 - y) * stride;
            rows[y * stride..(y + 1) * stride].copy_from_slice(&img.rgba[src..src + stride]);
        }

        // SAFETY: texture creation on our own context.
        let tex = unsafe {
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
                img.width as i32,
                img.height as i32,
                0,
                glow::RGBA,
                glow::UNSIGNED_BYTE,
                glow::PixelUnpackData::Slice(Some(&rows)),
            );
            GpuTexture { id, width: img.width, height: img.height }
        };
        let tex = Rc::new(tex);
        self.textures.insert(path.to_path_buf(), tex.clone());
        Ok(tex)
    }

    /// Draw and present one output. When `dump` is set, the drawn frame is read back
    /// from the framebuffer and written as a PNG (a debugging aid for shader authors).
    pub fn paint(&mut self, key: usize, scene: &Scene, dump: Option<&Path>) -> Result<(), String> {
        let to = self.texture_for(scene.to)?;
        let from = match scene.from {
            Some(p) => self.texture_for(p)?,
            None => to.clone(),
        };

        let Some(win) = self.windows.get(&key) else {
            return Err(format!("no EGL window for output {key}"));
        };
        let (egl_surface, width, height) = (win.egl_surface, win.width, win.height);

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
            };
            canvas.max_radius()
        };

        // Copy the program handle out so the painter stays mutable below.
        let (program_id, locs, attrib_loc) = {
            let program = self.program_for(scene.transition)?;
            (program.id, program.locs, self.attrib_loc)
        };

        if self.current != Some(key) {
            self.egl
                .make_current(
                    self.display,
                    Some(egl_surface),
                    Some(egl_surface),
                    Some(self.context),
                )
                .map_err(|e| format!("eglMakeCurrent failed: {e:?}"))?;
            self.current = Some(key);
        }

        let width_f = width as f32;
        let height_f = height as f32;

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
            self.gl.uniform_2_f32_slice(
                locs.origin.as_ref(),
                &[scene.origin_px.0, scene.origin_px.1],
            );
            self.gl.uniform_1_f32(locs.radius.as_ref(), radius);

            self.gl.bind_buffer(glow::ARRAY_BUFFER, Some(self.vbo));
            self.gl.enable_vertex_attrib_array(attrib_loc);
            self.gl
                .vertex_attrib_pointer_f32(attrib_loc, 2, glow::FLOAT, false, 8, 0);
            self.gl.draw_arrays(glow::TRIANGLE_STRIP, 0, 4);

            // Read before swapping: the back buffer is what we just drew.
            if let Some(path) = dump {
                if let Err(e) = self.read_back(width, height, path) {
                    eprintln!("welp: cannot dump frame: {e}");
                }
            }

            self.egl
                .swap_buffers(self.display, egl_surface)
                .map_err(|e| format!("eglSwapBuffers failed: {e:?}"))?;
        }

        self.trim_textures(scene);
        Ok(())
    }

    /// Read the current framebuffer back and save it as RGBA PNG (top-down).
    unsafe fn read_back(&self, width: i32, height: i32, path: &Path) -> Result<(), String> {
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

    /// Keep at most a handful of decoded wallpapers resident.
    fn trim_textures(&mut self, scene: &Scene) {
        const MAX: usize = 6;
        if self.textures.len() <= MAX {
            return;
        }
        let keep: Vec<PathBuf> = [scene.to, scene.from.unwrap_or(scene.to)]
            .iter()
            .map(|p| p.to_path_buf())
            .collect();
        let mut removable: Vec<(PathBuf, u32)> = self
            .textures
            .iter()
            .filter(|(p, t)| !keep.contains(p) && Rc::strong_count(t) == 1)
            .map(|(p, t)| (p.clone(), t.width * t.height))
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
                    unsafe { self.gl.delete_texture(t.id) };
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
            radius: get("u_radius"),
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
