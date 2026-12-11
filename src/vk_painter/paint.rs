//! Frame recording/submission per window.

use super::*;

impl VkPainter {
    pub fn paint(&mut self, id: usize, scene: &Scene, dump: Option<&Path>) -> Result<(), String> {
        let to = self.texture_for(scene.to)?;
        let from = match scene.from {
            Some(path) => self.texture_for(path)?,
            None => to.clone(),
        };
        let Some(mut win) = self.windows.remove(&id) else {
            return Err(format!("no swapchain for output {id}"));
        };
        let result = self.paint_window(&mut win, scene, &from, &to, dump);
        self.windows.insert(id, win);
        result
    }

    pub(super) fn paint_window(
        &mut self,
        win: &mut Window,
        scene: &Scene,
        from: &Texture,
        to: &Texture,
        dump: Option<&Path>,
    ) -> Result<(), String> {
        // SAFETY: module contract (see mod.rs) — every object touched
        // is owned by this painter and the device outlives it.
        unsafe {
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
                direction: scene.direction,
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
                from_isyuv: if from.yuv { 1.0 } else { 0.0 },
                to_isyuv: if to.yuv { 1.0 } else { 0.0 },
                from_709: if from.bt709 { 1.0 } else { 0.0 },
                to_709: if to.bt709 { 1.0 } else { 0.0 },
                from_full: if from.full { 1.0 } else { 0.0 },
                to_full: if to.full { 1.0 } else { 0.0 },
                direction: [scene.direction.0, scene.direction.1],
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
            // Bindings 3/4 carry the chroma planes for NV12 sources (unused
            // otherwise; bound to the luma view to keep the set valid).
            let from_uv_view = from.uv.map(|(_, _, v)| v).unwrap_or(from.view);
            let to_uv_view = to.uv.map(|(_, _, v)| v).unwrap_or(to.view);
            let wanted = (from.view, to.view, from_uv_view, to_uv_view);
            if win.bound != Some(wanted) {
                let mk_info = |view| {
                    [vk::DescriptorImageInfo::default()
                        .image_view(view)
                        .image_layout(vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL)
                        .sampler(self.sampler)]
                };
                let from_info = mk_info(from.view);
                let to_info = mk_info(to.view);
                let from_uv_info = mk_info(from_uv_view);
                let to_uv_info = mk_info(to_uv_view);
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
                    vk::WriteDescriptorSet::default()
                        .dst_set(win.desc)
                        .dst_binding(3)
                        .descriptor_type(vk::DescriptorType::COMBINED_IMAGE_SAMPLER)
                        .image_info(&from_uv_info),
                    vk::WriteDescriptorSet::default()
                        .dst_set(win.desc)
                        .dst_binding(4)
                        .descriptor_type(vk::DescriptorType::COMBINED_IMAGE_SAMPLER)
                        .image_info(&to_uv_info),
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
    }

    pub(super) fn alloc_cmd(&self) -> Result<vk::CommandBuffer, String> {
        // SAFETY: module contract (see mod.rs) — every object touched
        // is owned by this painter and the device outlives it.
        unsafe {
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
    }

    /// Record one whole frame for `image_index`. Everything except the parameters is
    /// baked in, and the parameters are read through a dynamic offset, so the result
    /// can be submitted unchanged on later frames.
    pub(super) fn record_frame(
        &self,
        cmd: vk::CommandBuffer,
        win: &Window,
        pipeline: vk::Pipeline,
        image_index: u32,
        copy_to: Option<vk::Buffer>,
    ) -> Result<(), String> {
        // SAFETY: module contract (see mod.rs) — every object touched
        // is owned by this painter and the device outlives it.
        unsafe {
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
    }

    /// Command buffer for this image and program, recorded once.
    pub(super) fn cached_cmd(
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

    pub(super) fn save_readback(
        &self,
        buffer: vk::Buffer,
        memory: vk::DeviceMemory,
        extent: vk::Extent2D,
        format: vk::Format,
        path: &Path,
    ) -> Result<(), String> {
        // SAFETY: module contract (see mod.rs) — every object touched
        // is owned by this painter and the device outlives it.
        unsafe {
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
    }

}
