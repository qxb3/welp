//! Vulkan backend: `ash` for the API, one swapchain per output, and GLSL compiled at
//! runtime by `shaderc`.
//!
//! The renderer is deliberately small: a fullscreen triangle, the scalars in push
//! constants (88 bytes, inside the guaranteed 128) and the two wallpapers as combined
//! image samplers. No vertex buffer, no depth, no MSAA, no render graph — a wallpaper
//! is a quad with a fragment shader.
//!
//! Presentation prefers `MAILBOX` (unthrottled, no tearing) and falls back to `FIFO`,
//! so the compositor's frame callbacks decide the rate, exactly like the GL backend
//! whose swap interval is 0.
//!
//! # Safety invariants
//!
//! `ash` is entirely `unsafe`. The internal helpers in the submodules
//! (`window`, `texture`, `pipeline`, `paint`) are therefore *safe* fns that
//! encapsulate the unsafe calls in one block each, under one shared
//! contract: every Vulkan object they touch is owned by this `VkPainter`
//! (or by the `Window`/`Texture` passed in), the device and instance
//! outlive them all, and `destroy` tears down in dependency order
//! (idle → windows → textures → modules → pools/layouts → device →
//! instance). The only caller-supplied guarantees left are the raw-pointer
//! ones on `new`/`ensure_window`/`create_window`, documented on each.

use std::collections::HashMap;
use std::ffi::{c_void, CStr};
use std::path::{Path, PathBuf};
use std::rc::Rc;

use ash::vk;

use crate::gl_painter::Scene;
use crate::imageutil::{self, UvRect};
use crate::transition::{self, Canvas, Plane, ShaderLibrary};

mod paint;
mod pipeline;
mod texture;
mod window;
#[cfg(test)]
mod tests;

const FRAMES_IN_FLIGHT: usize = 2;

/// Bytes of the parameter block; must match the layout in
/// [`transition::SHADER_PREAMBLE_VK`] and [`Push`].
const PARAM_SIZE: u32 = 120;

fn main_cstr() -> &'static CStr {
    c"main"
}

fn color_range() -> vk::ImageSubresourceRange {
    vk::ImageSubresourceRange::default()
        .aspect_mask(vk::ImageAspectFlags::COLOR)
        .level_count(1)
        .layer_count(1)
}

/// One reusable staging slot: (buffer, memory, capacity, mapped ptr, fence, copy pending).
/// (buffer, memory, capacity, mapped ptr, fence, in-flight cmd buffer).
/// The cmd buffer is freed only after its fence completes at slot reuse —
/// freeing it at submit time is a use-after-free the GPU reads as garbage.
type StagingSlot = (vk::Buffer, vk::DeviceMemory, u64, *mut u8, vk::Fence, Option<vk::CommandBuffer>);

struct Texture {
    image: vk::Image,
    memory: vk::DeviceMemory,
    view: vk::ImageView,
    width: u32,
    height: u32,
    /// NV12 live frame: `image`/`view` are the luma plane (R8) and `uv`
    /// the interleaved chroma plane (R8G8 at half resolution); the shader
    /// converts YUV→RGB itself (external-format YCbCr sampler sampling
    /// proved unreliable across drivers — red-only output on RADV).
    yuv: bool,
    bt709: bool,
    full: bool,
    uv: Option<(vk::Image, vk::DeviceMemory, vk::ImageView)>,
}

struct Frame {
    image_available: vk::Semaphore,
    render_finished: vk::Semaphore,
    fence: vk::Fence,
}

struct Window {
    surface: vk::SurfaceKHR,
    swapchain: vk::SwapchainKHR,
    format: vk::Format,
    extent: vk::Extent2D,
    images: Vec<vk::Image>,
    views: Vec<vk::ImageView>,
    render_pass: vk::RenderPass,
    framebuffers: Vec<vk::Framebuffer>,
    /// Compiled pipelines keyed by shader source hash, so switching back to a
    /// transition you already used is free.
    pipelines: HashMap<u64, vk::Pipeline>,
    /// Recorded command buffers, keyed by (program, swapchain image). Recording is
    /// what costs driver time, so a frame that only changes progress records nothing.
    cmds: HashMap<(u64, u32), vk::CommandBuffer>,
    desc: vk::DescriptorSet,
    /// Host-visible block holding one `Push` per swapchain image, read through a
    /// dynamic offset so the command buffer stays static.
    ubo: vk::Buffer,
    ubo_mem: vk::DeviceMemory,
    ubo_ptr: *mut u8,
    ubo_stride: u64,
    frames: Vec<Frame>,
    cursor: usize,
    /// Texture views currently written into the descriptor set, so the set is only
    /// rewritten when the wallpaper pair actually changes.
    bound: Option<(vk::ImageView, vk::ImageView, vk::ImageView, vk::ImageView)>,
    /// Transition name currently compiled, so the per-frame path never rebuilds the
    /// shader source unless the transition changed.
    program: Option<(String, u64)>,
}

pub struct VkPainter {
    _entry: ash::Entry,
    display_ptr: *mut c_void,
    instance: ash::Instance,
    surface_loader: ash::khr::surface::Instance,
    device: ash::Device,
    physical: vk::PhysicalDevice,
    queue: vk::Queue,
    swapchain_loader: ash::khr::swapchain::Device,
    cmd_pool: vk::CommandPool,
    desc_pool: vk::DescriptorPool,
    desc_layout: vk::DescriptorSetLayout,
    pipeline_layout: vk::PipelineLayout,
    sampler: vk::Sampler,
    /// Alignment-corrected stride between parameter slots (`min_uniform_buffer_offset_alignment`).
    param_stride: u64,
    vertex_module: vk::ShaderModule,
    shaders: ShaderLibrary,
    /// Fragment modules keyed by source hash; kept for the life of the painter.
    modules: HashMap<u64, vk::ShaderModule>,
    /// Textures by (path, frame sequence): 0 = decoded still, animated
    /// sources use their live sequence (reused in place, see texture.rs).
    textures: HashMap<(PathBuf, u64), Rc<Texture>>,
    /// Current decoded frame per animated path, pushed by the daemon.
    live: HashMap<PathBuf, (u64, crate::anim::LiveFrame)>,
    /// Size-changed textures awaiting an idle device before destruction.
    retired: Vec<Rc<Texture>>,
    /// Reused staging buffer for frame uploads, persistently mapped:
    /// (buffer, memory, capacity, mapped pointer). Allocating or mapping
    /// host memory per video frame is a measurable stall; the memory is
    /// HOST_COHERENT so no flush is needed between frames.
    /// Double-buffered staging slots for frame uploads (see copy_into).
    staging_slots: [Option<StagingSlot>; 2],
    staging_next: usize,
    /// Set once an external-YUV upload fails on this driver; NV12 frames
    /// then take the RGBA conversion path instead.
    yuv_failed: bool,
    windows: HashMap<usize, Window>,
    info: String,
}

/// The push-constant block, mirrored by [`transition::SHADER_PREAMBLE_VK`]. Fields are
/// ordered scalars-first so every `vec2` lands on an 8-byte boundary (std430).
#[repr(C)]
#[derive(Clone, Copy)]
struct Push {
    progress: f32,
    time: f32,
    resolution: [f32; 2],
    from_uv: [f32; 2],
    from_size: [f32; 2],
    to_uv: [f32; 2],
    to_size: [f32; 2],
    output_origin: [f32; 2],
    output_size: [f32; 2],
    desktop_size: [f32; 2],
    origin: [f32; 2],
    radius: f32,
    plane: f32,
    from_isyuv: f32,
    to_isyuv: f32,
    from_709: f32,
    to_709: f32,
    from_full: f32,
    to_full: f32,
    direction: [f32; 2],
}

impl VkPainter {
    /// # Safety
    /// `display_ptr` must be a live `wl_display` that outlives the returned painter.
    pub unsafe fn new(
        display_ptr: *mut c_void,
        shaders: ShaderLibrary,
    ) -> Result<VkPainter, String> {
        VkPainter::create(display_ptr, shaders)
    }

    // Only called from `new`, whose `# Safety` contract covers `display_ptr`.
    unsafe fn create(
        display_ptr: *mut c_void,
        shaders: ShaderLibrary,
    ) -> Result<VkPainter, String> {
        let entry = ash::Entry::load().map_err(|e| format!("cannot load libvulkan: {e}"))?;
        let instance = {
            let app_name = c"welp";
            let app_info = vk::ApplicationInfo::default()
                .application_name(app_name)
                .api_version(vk::make_api_version(0, 1, 1, 0));
            let extensions = [
                ash::khr::surface::NAME.as_ptr(),
                ash::khr::wayland_surface::NAME.as_ptr(),
            ];
            let info = vk::InstanceCreateInfo::default()
                .application_info(&app_info)
                .enabled_extension_names(&extensions);
            entry
                .create_instance(&info, None)
                .map_err(|e| format!("vkCreateInstance: {e}"))?
        };
        let surface_loader = ash::khr::surface::Instance::new(&entry, &instance);
        let wayland_loader = ash::khr::wayland_surface::Instance::new(&entry, &instance);

        let physicals = instance
            .enumerate_physical_devices()
            .map_err(|e| format!("enumerate_physical_devices: {e}"))?;
        if physicals.is_empty() {
            return Err("no Vulkan physical devices found".into());
        }

        // Presentation support can be queried per display, no surface required.
        let mut chosen: Option<(vk::PhysicalDevice, u32, i32, String)> = None;
        for phys in physicals {
            let props = instance.get_physical_device_properties(phys);
            let name = CStr::from_ptr(props.device_name.as_ptr())
                .to_string_lossy()
                .into_owned();
            let has_swapchain = instance
                .enumerate_device_extension_properties(phys)
                .map(|exts| {
                    exts.iter()
                        .any(|e| CStr::from_ptr(e.extension_name.as_ptr()) == ash::khr::swapchain::NAME)
                })
                .unwrap_or(false);
            if !has_swapchain {
                continue;
            }
            let queues = instance.get_physical_device_queue_family_properties(phys);
            let mut graphics = None;
            for (index, queue) in queues.iter().enumerate() {
                if queue.queue_flags.contains(vk::QueueFlags::GRAPHICS)
                    && wayland_loader.get_physical_device_wayland_presentation_support(
                        phys,
                        index as u32,
                        &mut *(display_ptr as *mut vk::wl_display),
                    )
                {
                    graphics = Some(index as u32);
                    break;
                }
            }
            let Some(qfam) = graphics else { continue };
            let score = match props.device_type {
                vk::PhysicalDeviceType::DISCRETE_GPU => 30,
                vk::PhysicalDeviceType::INTEGRATED_GPU => 20,
                vk::PhysicalDeviceType::VIRTUAL_GPU => 10,
                _ => 1,
            };
            let better = chosen.as_ref().map(|c| score > c.2).unwrap_or(true);
            if better {
                chosen = Some((phys, qfam, score, name));
            }
        }
        let (physical, qfam, _, gpu_name) = chosen.ok_or_else(|| {
            "no Vulkan device can draw to this Wayland display (is a driver installed?)"
                .to_string()
        })?;

        let device = {
            let priority = [1.0f32];
            let queue_info = [vk::DeviceQueueCreateInfo::default()
                .queue_family_index(qfam)
                .queue_priorities(&priority)];
            let ext = [ash::khr::swapchain::NAME.as_ptr()];
            let features = vk::PhysicalDeviceFeatures::default();
            let info = vk::DeviceCreateInfo::default()
                .queue_create_infos(&queue_info)
                .enabled_extension_names(&ext)
                .enabled_features(&features);
            instance
                .create_device(physical, &info, None)
                .map_err(|e| format!("vkCreateDevice: {e}"))?
        };
        let queue = device.get_device_queue(qfam, 0);

        let cmd_pool = device
            .create_command_pool(
                &vk::CommandPoolCreateInfo::default()
                    .queue_family_index(qfam)
                    .flags(vk::CommandPoolCreateFlags::RESET_COMMAND_BUFFER),
                None,
            )
            .map_err(|e| format!("vkCreateCommandPool: {e}"))?;

        let bindings = [
            vk::DescriptorSetLayoutBinding::default()
                .binding(0)
                .descriptor_type(vk::DescriptorType::COMBINED_IMAGE_SAMPLER)
                .descriptor_count(1)
                .stage_flags(vk::ShaderStageFlags::FRAGMENT),
            vk::DescriptorSetLayoutBinding::default()
                .binding(1)
                .descriptor_type(vk::DescriptorType::COMBINED_IMAGE_SAMPLER)
                .descriptor_count(1)
                .stage_flags(vk::ShaderStageFlags::FRAGMENT),
            vk::DescriptorSetLayoutBinding::default()
                .binding(2)
                .descriptor_type(vk::DescriptorType::UNIFORM_BUFFER_DYNAMIC)
                .descriptor_count(1)
                .stage_flags(vk::ShaderStageFlags::VERTEX | vk::ShaderStageFlags::FRAGMENT),
            vk::DescriptorSetLayoutBinding::default()
                .binding(3)
                .descriptor_type(vk::DescriptorType::COMBINED_IMAGE_SAMPLER)
                .descriptor_count(1)
                .stage_flags(vk::ShaderStageFlags::FRAGMENT),
            vk::DescriptorSetLayoutBinding::default()
                .binding(4)
                .descriptor_type(vk::DescriptorType::COMBINED_IMAGE_SAMPLER)
                .descriptor_count(1)
                .stage_flags(vk::ShaderStageFlags::FRAGMENT),
        ];
        let desc_layout = device
            .create_descriptor_set_layout(
                &vk::DescriptorSetLayoutCreateInfo::default().bindings(&bindings),
                None,
            )
            .map_err(|e| format!("vkCreateDescriptorSetLayout: {e}"))?;

        let set_layouts = [desc_layout];
        let pipeline_layout = device
            .create_pipeline_layout(
                &vk::PipelineLayoutCreateInfo::default().set_layouts(&set_layouts),
                None,
            )
            .map_err(|e| format!("vkCreatePipelineLayout: {e}"))?;

        let pool_sizes = [
            vk::DescriptorPoolSize::default()
                .ty(vk::DescriptorType::COMBINED_IMAGE_SAMPLER)
                .descriptor_count(64),
            vk::DescriptorPoolSize::default()
                .ty(vk::DescriptorType::UNIFORM_BUFFER_DYNAMIC)
                .descriptor_count(32),
        ];
        let desc_pool = device
            .create_descriptor_pool(
                &vk::DescriptorPoolCreateInfo::default()
                    .max_sets(32)
                    .pool_sizes(&pool_sizes)
                    .flags(vk::DescriptorPoolCreateFlags::FREE_DESCRIPTOR_SET),
                None,
            )
            .map_err(|e| format!("vkCreateDescriptorPool: {e}"))?;

        let sampler = device
            .create_sampler(
                &vk::SamplerCreateInfo::default()
                    .mag_filter(vk::Filter::LINEAR)
                    .min_filter(vk::Filter::LINEAR)
                    .address_mode_u(vk::SamplerAddressMode::CLAMP_TO_EDGE)
                    .address_mode_v(vk::SamplerAddressMode::CLAMP_TO_EDGE)
                    .address_mode_w(vk::SamplerAddressMode::CLAMP_TO_EDGE),
                None,
            )
            .map_err(|e| format!("vkCreateSampler: {e}"))?;

        let vertex_spirv = compile_glsl(
            transition::VERTEX_SHADER_VK,
            shaderc::ShaderKind::Vertex,
            "welp.vert",
        )?;
        let vertex_module = device
            .create_shader_module(&vk::ShaderModuleCreateInfo::default().code(&vertex_spirv), None)
            .map_err(|e| format!("vkCreateShaderModule(vertex): {e}"))?;

        let swapchain_loader = ash::khr::swapchain::Device::new(&instance, &device);
        let min_align = instance
            .get_physical_device_properties(physical)
            .limits
            .min_uniform_buffer_offset_alignment
            .max(1) as u64;
        let param_stride = (PARAM_SIZE as u64).div_ceil(min_align) * min_align;

        Ok(VkPainter {
            _entry: entry,
            display_ptr,
            instance,
            surface_loader,
            device,
            physical,
            queue,
            swapchain_loader,
            cmd_pool,
            desc_pool,
            desc_layout,
            pipeline_layout,
            sampler,
            param_stride,
            vertex_module,
            shaders,
            modules: HashMap::new(),
            textures: HashMap::new(),
            live: HashMap::new(),
            retired: Vec::new(),
            staging_slots: [None, None],
            staging_next: 0,
            yuv_failed: false,
            windows: HashMap::new(),
            info: format!("Vulkan / {gpu_name}"),
        })
    }

    pub fn info(&self) -> &str {
        &self.info
    }

    pub fn destroy(&mut self) {
        // SAFETY: owned objects only, destroyed in dependency order after
        // `device_wait_idle`; windows (and their dependents) go first.
        unsafe {
            self.device.device_wait_idle().ok();
            let ids: Vec<usize> = self.windows.keys().copied().collect();
            for id in ids {
                self.forget_window(id);
            }
            for module in self.modules.drain().map(|(_, m)| m) {
                self.device.destroy_shader_module(module, None);
            }
            self.device.destroy_shader_module(self.vertex_module, None);
            let mut textures: Vec<Texture> = self
                .textures
                .drain()
                .map(|(_, t)| t)
                .chain(self.retired.drain(..))
                .filter_map(|t| Rc::try_unwrap(t).ok())
                .collect();
            for texture in textures.drain(..) {
                self.destroy_texture(texture);
            }
            for slot in self.staging_slots.iter_mut() {
                if let Some((buffer, memory, _, _ptr, fence, pending_cmd)) = slot.take() {
                    // destroy() already waited for device idle above.
                    if let Some(cmd) = pending_cmd {
                        self.device.free_command_buffers(self.cmd_pool, &[cmd]);
                    }
                    self.device.unmap_memory(memory);
                    self.device.destroy_buffer(buffer, None);
                    self.device.free_memory(memory, None);
                    self.device.destroy_fence(fence, None);
                }
            }
            self.device.destroy_sampler(self.sampler, None);
            self.device.destroy_descriptor_pool(self.desc_pool, None);
            self.device.destroy_descriptor_set_layout(self.desc_layout, None);
            self.device.destroy_pipeline_layout(self.pipeline_layout, None);
            self.device.destroy_command_pool(self.cmd_pool, None);
            self.device.destroy_device(None);
            self.instance.destroy_instance(None);
        }
    }
}

fn compile_glsl(source: &str, kind: shaderc::ShaderKind, name: &str) -> Result<Vec<u32>, String> {
    let compiler = shaderc::Compiler::new().map_err(|e| format!("shaderc: {e}"))?;
    let mut options = shaderc::CompileOptions::new().map_err(|e| format!("shaderc: {e}"))?;
    options.set_target_env(
        shaderc::TargetEnv::Vulkan,
        shaderc::EnvVersion::Vulkan1_1 as u32,
    );
    options.set_optimization_level(shaderc::OptimizationLevel::Performance);
    let artifact = compiler
        .compile_into_spirv(source, kind, name, "main", Some(&options))
        .map_err(|e| format!("{name}: {e}"))?;
    Ok(artifact.as_binary().to_vec())
}

