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

use std::collections::HashMap;
use std::ffi::{c_void, CStr};
use std::path::{Path, PathBuf};
use std::rc::Rc;

use ash::vk;

use crate::gl_painter::Scene;
use crate::imageutil::{self, UvRect};
use crate::transition::{self, Canvas, Plane, ShaderLibrary};

const FRAMES_IN_FLIGHT: usize = 2;

/// Bytes of the parameter block; must match the layout in
/// [`transition::SHADER_PREAMBLE_VK`] and [`Push`].
const PARAM_SIZE: u32 = 88;

fn main_cstr() -> &'static CStr {
    // SAFETY: no interior NUL.
    unsafe { CStr::from_bytes_with_nul_unchecked(b"main\0") }
}

fn color_range() -> vk::ImageSubresourceRange {
    vk::ImageSubresourceRange::default()
        .aspect_mask(vk::ImageAspectFlags::COLOR)
        .level_count(1)
        .layer_count(1)
}

struct Texture {
    image: vk::Image,
    memory: vk::DeviceMemory,
    view: vk::ImageView,
    width: u32,
    height: u32,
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
    bound: Option<(vk::ImageView, vk::ImageView)>,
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
    textures: HashMap<PathBuf, Rc<Texture>>,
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
}

impl VkPainter {
    pub fn new(display_ptr: *mut c_void, shaders: ShaderLibrary) -> Result<VkPainter, String> {
        // SAFETY: every call below is checked and objects are owned by the painter,
        // which is dropped before the wl_display it draws to.
        unsafe { VkPainter::create(display_ptr, shaders) }
    }

    unsafe fn create(
        display_ptr: *mut c_void,
        shaders: ShaderLibrary,
    ) -> Result<VkPainter, String> {
        let entry = ash::Entry::load().map_err(|e| format!("cannot load libvulkan: {e}"))?;
        let instance = {
            let app_name = CStr::from_bytes_with_nul(b"welp\0").unwrap();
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
            windows: HashMap::new(),
            info: format!("Vulkan / {gpu_name}"),
        })
    }

    pub fn info(&self) -> &str {
        &self.info
    }

    pub fn ensure_window(
        &mut self,
        id: usize,
        surface_ptr: *mut c_void,
        width: u32,
        height: u32,
    ) -> Result<(), String> {
        unsafe {
            let (width, height) = (width.max(1), height.max(1));
            if let Some(win) = self.windows.get(&id) {
                if win.extent.width == width && win.extent.height == height {
                    return Ok(());
                }
            }
            if let Some(mut win) = self.windows.remove(&id) {
                self.destroy_window(&mut win);
            }
            let win = self.create_window(surface_ptr, width, height)?;
            self.windows.insert(id, win);
            Ok(())
        }
    }

    pub fn forget_window(&mut self, id: usize) {
        if let Some(mut win) = self.windows.remove(&id) {
            unsafe { self.destroy_window(&mut win) };
        }
    }

    unsafe fn destroy_window(&mut self, win: &mut Window) {
        self.device.device_wait_idle().ok();
        for frame in win.frames.drain(..) {
            self.device.destroy_semaphore(frame.image_available, None);
            self.device.destroy_semaphore(frame.render_finished, None);
            self.device.destroy_fence(frame.fence, None);
        }
        for fb in win.framebuffers.drain(..) {
            self.device.destroy_framebuffer(fb, None);
        }
        for view in win.views.drain(..) {
            self.device.destroy_image_view(view, None);
        }
        for (_, pipeline) in win.pipelines.drain() {
            self.device.destroy_pipeline(pipeline, None);
        }
        let cmds: Vec<vk::CommandBuffer> = win.cmds.drain().map(|(_, c)| c).collect();
        if !cmds.is_empty() {
            self.device.free_command_buffers(self.cmd_pool, &cmds);
        }
        self.device.unmap_memory(win.ubo_mem);
        self.device.destroy_buffer(win.ubo, None);
        self.device.free_memory(win.ubo_mem, None);
        self.device.destroy_render_pass(win.render_pass, None);
        self.swapchain_loader.destroy_swapchain(win.swapchain, None);
        self.surface_loader.destroy_surface(win.surface, None);
    }

    /// Decode and upload an image now, so the first frame does not pay for it.
    pub fn prepare(&mut self, path: &Path) -> Result<(), String> {
        unsafe { self.texture_for(path) }.map(|_| ())
    }

    /// Compile a transition without drawing, so `welp set` can reject a bad shader.
    /// The module is cached, so the first painted frame does not compile it again.
    pub fn preflight(&mut self, name: &str) -> Result<(), String> {
        let source = self.shaders.fragment_source_vk(name)?;
        unsafe { self.module_for(&source) }.map(|_| ())
    }

    unsafe fn module_for(&mut self, source: &str) -> Result<vk::ShaderModule, String> {
        use std::hash::{Hash, Hasher};
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        source.hash(&mut hasher);
        let key = hasher.finish();
        if let Some(module) = self.modules.get(&key) {
            return Ok(*module);
        }
        let spirv = compile_glsl(source, shaderc::ShaderKind::Fragment, "welp.frag")?;
        let module = self
            .device
            .create_shader_module(&vk::ShaderModuleCreateInfo::default().code(&spirv), None)
            .map_err(|e| format!("vkCreateShaderModule: {e}"))?;
        self.modules.insert(key, module);
        Ok(module)
    }

    unsafe fn create_window(
        &mut self,
        surface_ptr: *mut c_void,
        width: u32,
        height: u32,
    ) -> Result<Window, String> {
        let display_ptr = self.display_ptr;
        let wayland_loader =
            ash::khr::wayland_surface::Instance::new(&self._entry, &self.instance);
        let surface = wayland_loader
            .create_wayland_surface(
                &vk::WaylandSurfaceCreateInfoKHR::default()
                    .display(display_ptr as *mut vk::wl_display)
                    .surface(surface_ptr as *mut vk::wl_surface),
                None,
            )
            .map_err(|e| format!("vkCreateWaylandSurfaceKHR: {e}"))?;

        let caps = self
            .surface_loader
            .get_physical_device_surface_capabilities(self.physical, surface)
            .map_err(|e| format!("get_surface_capabilities: {e}"))?;
        let formats = self
            .surface_loader
            .get_physical_device_surface_formats(self.physical, surface)
            .map_err(|e| format!("get_surface_formats: {e}"))?;
        let modes = self
            .surface_loader
            .get_physical_device_surface_present_modes(self.physical, surface)
            .map_err(|e| format!("get_present_modes: {e}"))?;

        let format = formats
            .iter()
            .find(|f| f.format == vk::Format::B8G8R8A8_UNORM)
            .or_else(|| formats.iter().find(|f| f.format == vk::Format::R8G8B8A8_UNORM))
            .copied()
            .unwrap_or(vk::SurfaceFormatKHR {
                format: vk::Format::B8G8R8A8_UNORM,
                color_space: vk::ColorSpaceKHR::SRGB_NONLINEAR,
            });
        let present_mode = if modes.contains(&vk::PresentModeKHR::MAILBOX) {
            vk::PresentModeKHR::MAILBOX
        } else {
            vk::PresentModeKHR::FIFO
        };
        let extent = vk::Extent2D {
            width: if caps.current_extent.width != u32::MAX {
                caps.current_extent.width
            } else {
                width
            },
            height: if caps.current_extent.height != u32::MAX {
                caps.current_extent.height
            } else {
                height
            },
        };
        let mut min_images = caps.min_image_count.saturating_add(1).max(2);
        if caps.max_image_count > 0 {
            min_images = min_images.min(caps.max_image_count);
        }
        let swapchain = self
            .swapchain_loader
            .create_swapchain(
                &vk::SwapchainCreateInfoKHR::default()
                    .surface(surface)
                    .min_image_count(min_images)
                    .image_format(format.format)
                    .image_color_space(format.color_space)
                    .image_extent(extent)
                    .image_array_layers(1)
                    .image_usage(
                        vk::ImageUsageFlags::COLOR_ATTACHMENT | vk::ImageUsageFlags::TRANSFER_SRC,
                    )
                    .image_sharing_mode(vk::SharingMode::EXCLUSIVE)
                    .pre_transform(caps.current_transform)
                    .composite_alpha(vk::CompositeAlphaFlagsKHR::OPAQUE)
                    .present_mode(present_mode)
                    .clipped(true),
                None,
            )
            .map_err(|e| format!("vkCreateSwapchainKHR: {e}"))?;
        let images = self
            .swapchain_loader
            .get_swapchain_images(swapchain)
            .map_err(|e| format!("get_swapchain_images: {e}"))?;
        let views = images
            .iter()
            .map(|image| {
                self.device.create_image_view(
                    &vk::ImageViewCreateInfo::default()
                        .image(*image)
                        .view_type(vk::ImageViewType::TYPE_2D)
                        .format(format.format)
                        .subresource_range(color_range()),
                    None,
                )
            })
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| format!("vkCreateImageView: {e}"))?;

        let attachment = vk::AttachmentDescription::default()
            .format(format.format)
            .samples(vk::SampleCountFlags::TYPE_1)
            .load_op(vk::AttachmentLoadOp::CLEAR)
            .store_op(vk::AttachmentStoreOp::STORE)
            .stencil_load_op(vk::AttachmentLoadOp::DONT_CARE)
            .stencil_store_op(vk::AttachmentStoreOp::DONT_CARE)
            .initial_layout(vk::ImageLayout::UNDEFINED)
            // Left ready for a frame dump copy; an explicit barrier moves it to
            // PRESENT_SRC_KHR at the end of every frame.
            .final_layout(vk::ImageLayout::TRANSFER_SRC_OPTIMAL);
        let color_ref = [vk::AttachmentReference::default()
            .attachment(0)
            .layout(vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL)];
        let subpass = vk::SubpassDescription::default()
            .pipeline_bind_point(vk::PipelineBindPoint::GRAPHICS)
            .color_attachments(&color_ref);
        let dependency = vk::SubpassDependency::default()
            .src_subpass(vk::SUBPASS_EXTERNAL)
            .dst_subpass(0)
            .src_stage_mask(vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT)
            .dst_stage_mask(vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT)
            .dst_access_mask(vk::AccessFlags::COLOR_ATTACHMENT_WRITE);
        let attachments = [attachment];
        let subpasses = [subpass];
        let dependencies = [dependency];
        let render_pass = self
            .device
            .create_render_pass(
                &vk::RenderPassCreateInfo::default()
                    .attachments(&attachments)
                    .subpasses(&subpasses)
                    .dependencies(&dependencies),
                None,
            )
            .map_err(|e| format!("vkCreateRenderPass: {e}"))?;

        let framebuffers = views
            .iter()
            .map(|view| {
                self.device.create_framebuffer(
                    &vk::FramebufferCreateInfo::default()
                        .render_pass(render_pass)
                        .attachments(&[*view])
                        .width(extent.width)
                        .height(extent.height)
                        .layers(1),
                    None,
                )
            })
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| format!("vkCreateFramebuffer: {e}"))?;

        let set_layouts = [self.desc_layout];
        let desc = self
            .device
            .allocate_descriptor_sets(
                &vk::DescriptorSetAllocateInfo::default()
                    .descriptor_pool(self.desc_pool)
                    .set_layouts(&set_layouts),
            )
            .map_err(|e| format!("vkAllocateDescriptorSets: {e}"))?[0];

        // One parameter slot per swapchain image: a frame writes 88 bytes here and
        // submits an already-recorded command buffer.
        let stride = self.param_stride;
        let ubo_size = stride * images.len() as vk::DeviceSize;
        let (ubo, ubo_mem) =
            self.create_host_buffer(ubo_size, vk::BufferUsageFlags::UNIFORM_BUFFER)?;
        let ubo_ptr = self
            .device
            .map_memory(ubo_mem, 0, ubo_size, vk::MemoryMapFlags::empty())
            .map_err(|e| format!("vkMapMemory: {e}"))? as *mut u8;
        let buffer_info = [vk::DescriptorBufferInfo::default()
            .buffer(ubo)
            .offset(0)
            .range(PARAM_SIZE as u64)];
        self.device.update_descriptor_sets(
            &[vk::WriteDescriptorSet::default()
                .dst_set(desc)
                .dst_binding(2)
                .descriptor_type(vk::DescriptorType::UNIFORM_BUFFER_DYNAMIC)
                .buffer_info(&buffer_info)],
            &[],
        );

        let semaphore_info = vk::SemaphoreCreateInfo::default();
        let fence_info = vk::FenceCreateInfo::default().flags(vk::FenceCreateFlags::SIGNALED);
        let mut frames = Vec::with_capacity(FRAMES_IN_FLIGHT);
        for _ in 0..FRAMES_IN_FLIGHT {
            frames.push(Frame {
                image_available: self
                    .device
                    .create_semaphore(&semaphore_info, None)
                    .map_err(|e| format!("vkCreateSemaphore: {e}"))?,
                render_finished: self
                    .device
                    .create_semaphore(&semaphore_info, None)
                    .map_err(|e| format!("vkCreateSemaphore: {e}"))?,
                fence: self
                    .device
                    .create_fence(&fence_info, None)
                    .map_err(|e| format!("vkCreateFence: {e}"))?,
            });
        }

        Ok(Window {
            surface,
            swapchain,
            format: format.format,
            extent,
            images,
            views,
            render_pass,
            framebuffers,
            pipelines: HashMap::new(),
            cmds: HashMap::new(),
            desc,
            ubo,
            ubo_mem,
            ubo_ptr,
            ubo_stride: stride,
            frames,
            cursor: 0,
            bound: None,
            program: None,
        })
    }

    unsafe fn texture_for(&mut self, path: &Path) -> Result<Rc<Texture>, String> {
        if let Some(texture) = self.textures.get(path) {
            return Ok(texture.clone());
        }
        let image = imageutil::load(path)?;
        let texture = Rc::new(self.upload(&image)?);
        self.textures.insert(path.to_path_buf(), texture.clone());
        Ok(texture)
    }

    unsafe fn upload(&mut self, image: &imageutil::Image) -> Result<Texture, String> {
        let (w, h) = (image.width, image.height);
        let size = w as vk::DeviceSize * h as vk::DeviceSize * 4;
        let vk_image = self
            .device
            .create_image(
                &vk::ImageCreateInfo::default()
                    .image_type(vk::ImageType::TYPE_2D)
                    .format(vk::Format::R8G8B8A8_UNORM)
                    .extent(vk::Extent3D { width: w, height: h, depth: 1 })
                    .mip_levels(1)
                    .array_layers(1)
                    .samples(vk::SampleCountFlags::TYPE_1)
                    .tiling(vk::ImageTiling::OPTIMAL)
                    .usage(vk::ImageUsageFlags::SAMPLED | vk::ImageUsageFlags::TRANSFER_DST)
                    .sharing_mode(vk::SharingMode::EXCLUSIVE)
                    .initial_layout(vk::ImageLayout::UNDEFINED),
                None,
            )
            .map_err(|e| format!("vkCreateImage: {e}"))?;
        let req = self.device.get_image_memory_requirements(vk_image);
        let memory = self
            .device
            .allocate_memory(
                &vk::MemoryAllocateInfo::default()
                    .allocation_size(req.size)
                    .memory_type_index(
                        self.memory_type(req.memory_type_bits, vk::MemoryPropertyFlags::DEVICE_LOCAL)
                            .ok_or_else(|| "no device-local memory for a texture".to_string())?,
                    ),
                None,
            )
            .map_err(|e| format!("vkAllocateMemory: {e}"))?;
        self.device
            .bind_image_memory(vk_image, memory, 0)
            .map_err(|e| format!("vkBindImageMemory: {e}"))?;

        let (staging, staging_memory) =
            self.create_host_buffer(size, vk::BufferUsageFlags::TRANSFER_SRC)?;
        let ptr = self
            .device
            .map_memory(staging_memory, 0, size, vk::MemoryMapFlags::empty())
            .map_err(|e| format!("vkMapMemory: {e}"))? as *mut u8;
        std::ptr::copy_nonoverlapping(image.rgba.as_ptr(), ptr, size as usize);
        self.device.unmap_memory(staging_memory);

        let cmd = self.one_shot_begin()?;
        self.device.cmd_pipeline_barrier(
            cmd,
            vk::PipelineStageFlags::TOP_OF_PIPE,
            vk::PipelineStageFlags::TRANSFER,
            vk::DependencyFlags::empty(),
            &[],
            &[],
            &[vk::ImageMemoryBarrier::default()
                .old_layout(vk::ImageLayout::UNDEFINED)
                .new_layout(vk::ImageLayout::TRANSFER_DST_OPTIMAL)
                .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                .image(vk_image)
                .subresource_range(color_range())
                .dst_access_mask(vk::AccessFlags::TRANSFER_WRITE)],
        );
        self.device.cmd_copy_buffer_to_image(
            cmd,
            staging,
            vk_image,
            vk::ImageLayout::TRANSFER_DST_OPTIMAL,
            &[vk::BufferImageCopy::default()
                .image_subresource(
                    vk::ImageSubresourceLayers::default()
                        .aspect_mask(vk::ImageAspectFlags::COLOR)
                        .layer_count(1),
                )
                .image_extent(vk::Extent3D { width: w, height: h, depth: 1 })],
        );
        self.device.cmd_pipeline_barrier(
            cmd,
            vk::PipelineStageFlags::TRANSFER,
            vk::PipelineStageFlags::FRAGMENT_SHADER,
            vk::DependencyFlags::empty(),
            &[],
            &[],
            &[vk::ImageMemoryBarrier::default()
                .old_layout(vk::ImageLayout::TRANSFER_DST_OPTIMAL)
                .new_layout(vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL)
                .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                .image(vk_image)
                .subresource_range(color_range())
                .src_access_mask(vk::AccessFlags::TRANSFER_WRITE)
                .dst_access_mask(vk::AccessFlags::SHADER_READ)],
        );
        self.one_shot_end(cmd)?;
        self.device.destroy_buffer(staging, None);
        self.device.free_memory(staging_memory, None);

        let view = self
            .device
            .create_image_view(
                &vk::ImageViewCreateInfo::default()
                    .image(vk_image)
                    .view_type(vk::ImageViewType::TYPE_2D)
                    .format(vk::Format::R8G8B8A8_UNORM)
                    .subresource_range(color_range()),
                None,
            )
            .map_err(|e| format!("vkCreateImageView: {e}"))?;

        Ok(Texture { image: vk_image, memory, view, width: w, height: h })
    }

    unsafe fn destroy_texture(&self, texture: Texture) {
        self.device.destroy_image_view(texture.view, None);
        self.device.destroy_image(texture.image, None);
        self.device.free_memory(texture.memory, None);
    }

    fn memory_type(&self, bits: u32, want: vk::MemoryPropertyFlags) -> Option<u32> {
        let props = unsafe { self.instance.get_physical_device_memory_properties(self.physical) };
        (0..props.memory_type_count).find(|i| {
            bits & (1 << i) != 0 && props.memory_types[*i as usize].property_flags.contains(want)
        })
    }

    unsafe fn create_host_buffer(
        &self,
        size: vk::DeviceSize,
        usage: vk::BufferUsageFlags,
    ) -> Result<(vk::Buffer, vk::DeviceMemory), String> {
        let buffer = self
            .device
            .create_buffer(
                &vk::BufferCreateInfo::default()
                    .size(size)
                    .usage(usage)
                    .sharing_mode(vk::SharingMode::EXCLUSIVE),
                None,
            )
            .map_err(|e| format!("vkCreateBuffer: {e}"))?;
        let req = self.device.get_buffer_memory_requirements(buffer);
        let host = vk::MemoryPropertyFlags::HOST_VISIBLE | vk::MemoryPropertyFlags::HOST_COHERENT;
        let memory = self
            .device
            .allocate_memory(
                &vk::MemoryAllocateInfo::default()
                    .allocation_size(req.size)
                    .memory_type_index(
                        self.memory_type(req.memory_type_bits, host)
                            .ok_or_else(|| "no host-visible memory".to_string())?,
                    ),
                None,
            )
            .map_err(|e| format!("vkAllocateMemory: {e}"))?;
        self.device
            .bind_buffer_memory(buffer, memory, 0)
            .map_err(|e| format!("vkBindBufferMemory: {e}"))?;
        Ok((buffer, memory))
    }

    unsafe fn one_shot_begin(&self) -> Result<vk::CommandBuffer, String> {
        let cmd = self.alloc_cmd()?;
        self.device
            .begin_command_buffer(
                cmd,
                &vk::CommandBufferBeginInfo::default()
                    .flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT),
            )
            .map_err(|e| format!("vkBeginCommandBuffer: {e}"))?;
        Ok(cmd)
    }

    unsafe fn one_shot_end(&self, cmd: vk::CommandBuffer) -> Result<(), String> {
        self.device
            .end_command_buffer(cmd)
            .map_err(|e| format!("vkEndCommandBuffer: {e}"))?;
        let fence = self
            .device
            .create_fence(&vk::FenceCreateInfo::default(), None)
            .map_err(|e| format!("vkCreateFence: {e}"))?;
        self.device
            .queue_submit(
                self.queue,
                &[vk::SubmitInfo::default().command_buffers(&[cmd])],
                fence,
            )
            .map_err(|e| format!("vkQueueSubmit: {e}"))?;
        self.device
            .wait_for_fences(&[fence], true, u64::MAX)
            .map_err(|e| format!("vkWaitForFences: {e}"))?;
        self.device.destroy_fence(fence, None);
        self.device.free_command_buffers(self.cmd_pool, &[cmd]);
        Ok(())
    }

    unsafe fn pipeline_for(&mut self, win: &mut Window, name: &str) -> Result<vk::Pipeline, String> {
        use std::hash::{Hash, Hasher};
        let key = match &win.program {
            Some((cached, key)) if cached == name => *key,
            _ => {
                let source = self.shaders.fragment_source_vk(name)?;
                let mut hasher = std::collections::hash_map::DefaultHasher::new();
                source.hash(&mut hasher);
                let key = hasher.finish();
                win.program = Some((name.to_string(), key));
                key
            }
        };
        if let Some(pipeline) = win.pipelines.get(&key) {
            return Ok(*pipeline);
        }
        let source = match &win.program {
            Some((cached, _)) if cached == name => self.shaders.fragment_source_vk(name)?,
            _ => unreachable!(),
        };
        let frag = self.module_for(&source).map_err(|e| format!("shader '{name}': {e}"))?;

        let stages = [
            vk::PipelineShaderStageCreateInfo::default()
                .stage(vk::ShaderStageFlags::VERTEX)
                .module(self.vertex_module)
                .name(main_cstr()),
            vk::PipelineShaderStageCreateInfo::default()
                .stage(vk::ShaderStageFlags::FRAGMENT)
                .module(frag)
                .name(main_cstr()),
        ];
        let vertex_input = vk::PipelineVertexInputStateCreateInfo::default();
        let input_assembly = vk::PipelineInputAssemblyStateCreateInfo::default()
            .topology(vk::PrimitiveTopology::TRIANGLE_LIST);
        let viewport = [vk::Viewport {
            x: 0.0,
            y: 0.0,
            width: win.extent.width as f32,
            height: win.extent.height as f32,
            min_depth: 0.0,
            max_depth: 1.0,
        }];
        let scissor = [vk::Rect2D {
            offset: vk::Offset2D::default(),
            extent: win.extent,
        }];
        let viewport_state = vk::PipelineViewportStateCreateInfo::default()
            .viewports(&viewport)
            .scissors(&scissor);
        let raster = vk::PipelineRasterizationStateCreateInfo::default()
            .polygon_mode(vk::PolygonMode::FILL)
            .cull_mode(vk::CullModeFlags::NONE)
            .front_face(vk::FrontFace::COUNTER_CLOCKWISE)
            .line_width(1.0);
        let multisample = vk::PipelineMultisampleStateCreateInfo::default()
            .rasterization_samples(vk::SampleCountFlags::TYPE_1);
        let blend_attachment = vk::PipelineColorBlendAttachmentState::default()
            .color_write_mask(
                vk::ColorComponentFlags::R | vk::ColorComponentFlags::G
                    | vk::ColorComponentFlags::B | vk::ColorComponentFlags::A,
            );
        let blend = [blend_attachment];
        let color_blend = vk::PipelineColorBlendStateCreateInfo::default().attachments(&blend);
        let info = vk::GraphicsPipelineCreateInfo::default()
            .stages(&stages)
            .vertex_input_state(&vertex_input)
            .input_assembly_state(&input_assembly)
            .viewport_state(&viewport_state)
            .rasterization_state(&raster)
            .multisample_state(&multisample)
            .color_blend_state(&color_blend)
            .layout(self.pipeline_layout)
            .render_pass(win.render_pass)
            .subpass(0);
        let pipelines = self
            .device
            .create_graphics_pipelines(vk::PipelineCache::null(), &[info], None)
            .map_err(|(_, e)| format!("vkCreateGraphicsPipelines: {e}"))?;
        win.pipelines.insert(key, pipelines[0]);
        Ok(pipelines[0])
    }

    pub fn paint(&mut self, id: usize, scene: &Scene, dump: Option<&Path>) -> Result<(), String> {
        let to = match unsafe { self.texture_for(scene.to) } {
            Ok(t) => t,
            Err(e) => return Err(e),
        };
        let from = match scene.from {
            Some(path) => match unsafe { self.texture_for(path) } {
                Ok(t) => t,
                Err(e) => return Err(e),
            },
            None => to.clone(),
        };
        let Some(mut win) = self.windows.remove(&id) else {
            return Err(format!("no swapchain for output {id}"));
        };
        let result = unsafe { self.paint_window(&mut win, scene, &from, &to, dump) };
        self.windows.insert(id, win);
        result
    }

    unsafe fn paint_window(
        &mut self,
        win: &mut Window,
        scene: &Scene,
        from: &Texture,
        to: &Texture,
        dump: Option<&Path>,
    ) -> Result<(), String> {
        let (width, height) = (win.extent.width, win.extent.height);
        let (crop_w, crop_h) = match scene.plane {
            Plane::Desktop => (
                scene.desktop_size.0.max(1.0).round() as u32,
                scene.desktop_size.1.max(1.0).round() as u32,
            ),
            Plane::PerOutput => (width.max(1), height.max(1)),
        };
        let from_rect = UvRect::cover(from.width, from.height, crop_w, crop_h);
        let to_rect = UvRect::cover(to.width, to.height, crop_w, crop_h);
        let radius = Canvas {
            origin: scene.geom.origin,
            size: scene.geom.size,
            desktop: scene.desktop_size,
            scale: scene.geom.scale.max(1) as f32,
            plane: scene.plane,
            origin_px: scene.origin_px,
        }
        .max_radius();

        let push = Push {
            progress: scene.progress,
            time: scene.time,
            resolution: [width as f32, height as f32],
            from_uv: [from_rect.u0, from_rect.v0],
            from_size: [from_rect.du, from_rect.dv],
            to_uv: [to_rect.u0, to_rect.v0],
            to_size: [to_rect.du, to_rect.dv],
            output_origin: [scene.geom.origin.0, scene.geom.origin.1],
            output_size: [scene.geom.size.0, scene.geom.size.1],
            desktop_size: [scene.desktop_size.0.max(1.0), scene.desktop_size.1.max(1.0)],
            origin: [scene.origin_px.0, scene.origin_px.1],
            radius,
            plane: scene.plane.as_f32(),
        };

        let pipeline = self.pipeline_for(win, scene.transition)?;
        let program = win.program.as_ref().map(|(_, key)| *key).unwrap_or(0);
        let frame_index = win.cursor;
        let fence = win.frames[frame_index].fence;
        let image_available = win.frames[frame_index].image_available;
        let render_finished = win.frames[frame_index].render_finished;

        self.device
            .wait_for_fences(&[fence], true, u64::MAX)
            .map_err(|e| format!("vkWaitForFences: {e}"))?;

        let image_index = match self.swapchain_loader.acquire_next_image(
            win.swapchain,
            u64::MAX,
            image_available,
            vk::Fence::null(),
        ) {
            Ok((index, _)) => index,
            // A resize raced us; the daemon rebuilds the window on the next configure.
            Err(vk::Result::ERROR_OUT_OF_DATE_KHR) => return Ok(()),
            Err(e) => return Err(format!("vkAcquireNextImageKHR: {e}")),
        };

        // The only data that changes per frame: 88 bytes into this image's slot. The
        // command buffer is already recorded against that slot.
        std::ptr::copy_nonoverlapping(
            &push as *const Push as *const u8,
            win.ubo_ptr
                .add(image_index as usize * win.ubo_stride as usize),
            std::mem::size_of::<Push>(),
        );

        // Descriptors only change when a different pair of wallpapers is set.
        let wanted = (from.view, to.view);
        if win.bound != Some(wanted) {
            let from_info = [vk::DescriptorImageInfo::default()
                .image_view(from.view)
                .image_layout(vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL)
                .sampler(self.sampler)];
            let to_info = [vk::DescriptorImageInfo::default()
                .image_view(to.view)
                .image_layout(vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL)
                .sampler(self.sampler)];
            let writes = [
                vk::WriteDescriptorSet::default()
                    .dst_set(win.desc)
                    .dst_binding(0)
                    .descriptor_type(vk::DescriptorType::COMBINED_IMAGE_SAMPLER)
                    .image_info(&from_info),
                vk::WriteDescriptorSet::default()
                    .dst_set(win.desc)
                    .dst_binding(1)
                    .descriptor_type(vk::DescriptorType::COMBINED_IMAGE_SAMPLER)
                    .image_info(&to_info),
            ];
            self.device.update_descriptor_sets(&writes, &[]);
            win.bound = Some(wanted);
        }

        // A dump needs its own readback copy, so it records a throwaway command
        // buffer; the steady path reuses the one recorded for this image and program.
        let (cmd, readback) = match dump {
            Some(path) => {
                let cmd = self.alloc_cmd()?;
                let size = win.extent.width as vk::DeviceSize
                    * win.extent.height as vk::DeviceSize
                    * 4;
                let (buffer, memory) =
                    self.create_host_buffer(size, vk::BufferUsageFlags::TRANSFER_DST)?;
                self.record_frame(cmd, win, pipeline, image_index, Some(buffer))?;
                (cmd, Some((buffer, memory, path.to_path_buf())))
            }
            None => (self.cached_cmd(win, program, pipeline, image_index)?, None),
        };

        self.device
            .reset_fences(&[fence])
            .map_err(|e| format!("vkResetFences: {e}"))?;
        let wait_semaphores = [image_available];
        let wait_stages = [vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT];
        let signal_semaphores = [render_finished];
        self.device
            .queue_submit(
                self.queue,
                &[vk::SubmitInfo::default()
                    .wait_semaphores(&wait_semaphores)
                    .wait_dst_stage_mask(&wait_stages)
                    .command_buffers(&[cmd])
                    .signal_semaphores(&signal_semaphores)],
                fence,
            )
            .map_err(|e| format!("vkQueueSubmit: {e}"))?;

        let swapchains = [win.swapchain];
        let indices = [image_index];
        let present = vk::PresentInfoKHR::default()
            .wait_semaphores(&signal_semaphores)
            .swapchains(&swapchains)
            .image_indices(&indices);
        match self.swapchain_loader.queue_present(self.queue, &present) {
            Ok(_) => {}
            Err(vk::Result::ERROR_OUT_OF_DATE_KHR) => {}
            Err(e) => return Err(format!("vkQueuePresentKHR: {e}")),
        }

        if let Some((buffer, memory, path)) = readback {
            self.device
                .wait_for_fences(&[fence], true, u64::MAX)
                .map_err(|e| format!("vkWaitForFences: {e}"))?;
            self.save_readback(buffer, memory, win.extent, win.format, &path)?;
            self.device.free_command_buffers(self.cmd_pool, &[cmd]);
        }

        win.cursor = (win.cursor + 1) % FRAMES_IN_FLIGHT;
        Ok(())
    }

    unsafe fn alloc_cmd(&self) -> Result<vk::CommandBuffer, String> {
        let cmds = self
            .device
            .allocate_command_buffers(
                &vk::CommandBufferAllocateInfo::default()
                    .command_pool(self.cmd_pool)
                    .level(vk::CommandBufferLevel::PRIMARY)
                    .command_buffer_count(1),
            )
            .map_err(|e| format!("vkAllocateCommandBuffers: {e}"))?;
        Ok(cmds[0])
    }

    /// Record one whole frame for `image_index`. Everything except the parameters is
    /// baked in, and the parameters are read through a dynamic offset, so the result
    /// can be submitted unchanged on later frames.
    unsafe fn record_frame(
        &self,
        cmd: vk::CommandBuffer,
        win: &Window,
        pipeline: vk::Pipeline,
        image_index: u32,
        copy_to: Option<vk::Buffer>,
    ) -> Result<(), String> {
        self.device
            .begin_command_buffer(
                cmd,
                &vk::CommandBufferBeginInfo::default()
                    .flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT),
            )
            .map_err(|e| format!("vkBeginCommandBuffer: {e}"))?;

        let clear = [vk::ClearValue {
            color: vk::ClearColorValue { float32: [0.0, 0.0, 0.0, 1.0] },
        }];
        self.device.cmd_begin_render_pass(
            cmd,
            &vk::RenderPassBeginInfo::default()
                .render_pass(win.render_pass)
                .framebuffer(win.framebuffers[image_index as usize])
                .render_area(vk::Rect2D {
                    offset: vk::Offset2D::default(),
                    extent: win.extent,
                })
                .clear_values(&clear),
            vk::SubpassContents::INLINE,
        );
        self.device
            .cmd_bind_pipeline(cmd, vk::PipelineBindPoint::GRAPHICS, pipeline);
        let offset = (image_index as u64 * win.ubo_stride) as u32;
        self.device.cmd_bind_descriptor_sets(
            cmd,
            vk::PipelineBindPoint::GRAPHICS,
            self.pipeline_layout,
            0,
            &[win.desc],
            &[offset],
        );
        self.device.cmd_draw(cmd, 3, 1, 0, 0);
        self.device.cmd_end_render_pass(cmd);

        // Debug dumps read the image back while it is still TRANSFER_SRC.
        if let Some(buffer) = copy_to {
            self.device.cmd_copy_image_to_buffer(
                cmd,
                win.images[image_index as usize],
                vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
                buffer,
                &[vk::BufferImageCopy::default()
                    .image_subresource(
                        vk::ImageSubresourceLayers::default()
                            .aspect_mask(vk::ImageAspectFlags::COLOR)
                            .layer_count(1),
                    )
                    .image_extent(vk::Extent3D {
                        width: win.extent.width,
                        height: win.extent.height,
                        depth: 1,
                    })],
            );
        }

        self.device.cmd_pipeline_barrier(
            cmd,
            vk::PipelineStageFlags::TRANSFER,
            vk::PipelineStageFlags::BOTTOM_OF_PIPE,
            vk::DependencyFlags::empty(),
            &[],
            &[],
            &[vk::ImageMemoryBarrier::default()
                .old_layout(vk::ImageLayout::TRANSFER_SRC_OPTIMAL)
                .new_layout(vk::ImageLayout::PRESENT_SRC_KHR)
                .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                .image(win.images[image_index as usize])
                .subresource_range(color_range())
                .src_access_mask(vk::AccessFlags::TRANSFER_READ)],
        );
        self.device
            .end_command_buffer(cmd)
            .map_err(|e| format!("vkEndCommandBuffer: {e}"))
    }

    /// Command buffer for this image and program, recorded once.
    unsafe fn cached_cmd(
        &mut self,
        win: &mut Window,
        program: u64,
        pipeline: vk::Pipeline,
        image_index: u32,
    ) -> Result<vk::CommandBuffer, String> {
        let key = (program, image_index);
        if let Some(cmd) = win.cmds.get(&key) {
            return Ok(*cmd);
        }
        let cmd = self.alloc_cmd()?;
        self.record_frame(cmd, win, pipeline, image_index, None)?;
        win.cmds.insert(key, cmd);
        Ok(cmd)
    }

    unsafe fn save_readback(
        &self,
        buffer: vk::Buffer,
        memory: vk::DeviceMemory,
        extent: vk::Extent2D,
        format: vk::Format,
        path: &Path,
    ) -> Result<(), String> {
        let size = extent.width as u64 * extent.height as u64 * 4;
        let ptr = self
            .device
            .map_memory(memory, 0, size, vk::MemoryMapFlags::empty())
            .map_err(|e| format!("vkMapMemory: {e}"))? as *const u8;
        let slice = std::slice::from_raw_parts(ptr, size as usize);
        let mut pixels = slice.to_vec();
        // Swapchain formats are BGRA here; PNG wants RGBA.
        if format == vk::Format::B8G8R8A8_UNORM {
            for px in pixels.chunks_exact_mut(4) {
                px.swap(0, 2);
            }
        }
        self.device.unmap_memory(memory);
        self.device.destroy_buffer(buffer, None);
        self.device.free_memory(memory, None);
        image::save_buffer(
            path,
            &pixels,
            extent.width,
            extent.height,
            image::ColorType::Rgba8,
        )
        .map_err(|e| format!("{}: {e}", path.display()))
    }

    pub fn destroy(&mut self) {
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
            let textures: Vec<Texture> = self
                .textures
                .drain()
                .filter_map(|(_, t)| Rc::try_unwrap(t).ok())
                .collect();
            for texture in textures {
                self.destroy_texture(texture);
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transition::{Builtin, ShaderLibrary};

    /// Every preset body must survive the Vulkan dialect. This catches a shader that
    /// works under GLES2 but not SPIR-V before it reaches a screen.
    #[test]
    fn every_builtin_compiles_to_spirv() {
        let library = ShaderLibrary::new(None);
        for builtin in Builtin::ALL {
            let source = library
                .fragment_source_vk(builtin.name())
                .expect("fragment source");
            let spirv = compile_glsl(&source, shaderc::ShaderKind::Fragment, builtin.name())
                .unwrap_or_else(|e| panic!("{}: {e}", builtin.name()));
            assert_eq!(spirv[0], 0x0723_0203, "{}: not SPIR-V", builtin.name());
            assert!(spirv.len() > 20, "{}: suspiciously small", builtin.name());
        }
    }

    #[test]
    fn vertex_shader_compiles_to_spirv() {
        let spirv = compile_glsl(
            crate::transition::VERTEX_SHADER_VK,
            shaderc::ShaderKind::Vertex,
            "welp.vert",
        )
        .expect("vertex shader");
        assert_eq!(spirv[0], 0x0723_0203);
    }

    #[test]
    fn push_block_matches_the_shader() {
        assert_eq!(std::mem::size_of::<Push>(), PARAM_SIZE as usize);
    }
}
