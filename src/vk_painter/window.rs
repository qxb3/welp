//! Swapchain/window lifecycle: creation, resize, teardown per output.

use super::*;

impl VkPainter {
    /// # Safety
    /// `surface_ptr` must be a live `wl_surface` that outlives the swapchain built for
    /// it.
    pub unsafe fn ensure_window(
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
            self.destroy_window(&mut win);
        }
    }

    pub(super) fn destroy_window(&mut self, win: &mut Window) {
        // SAFETY: module contract (see mod.rs) — every object touched
        // is owned by this painter and the device outlives it.
        unsafe {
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
    }

    pub(super) unsafe fn create_window(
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

}
