//! Image upload: texture cache, host buffers, one-shot transfers.

use super::*;

impl VkPainter {
    /// Decode and upload an image now, so the first frame does not pay for it.
    pub fn prepare(&mut self, path: &Path) -> Result<(), String> {
        self.texture_for(path).map(|_| ())
    }

    /// Push a decoded animation frame for `path`; also destroys any
    /// retired (size-changed) textures whose last frame has been dropped.
    pub fn set_live_frame(
        &mut self,
        path: &Path,
        seq: u64,
        image: std::sync::Arc<crate::imageutil::Image>,
    ) {
        self.live.insert(path.to_path_buf(), (seq, image));
        self.collect_retired();
    }

    fn collect_retired(&mut self) {
        if self.retired.is_empty() {
            return;
        }
        let mut keep = Vec::new();
        let mut idled = false;
        let retired = std::mem::take(&mut self.retired);
        for rc in retired {
            match Rc::try_unwrap(rc) {
                Ok(tex) => {
                    if !idled {
                        // SAFETY: device_wait_idle on our own device.
                        unsafe { self.device.device_wait_idle().ok(); };
                        idled = true;
                    }
                    self.destroy_texture(tex);
                }
                Err(rc) => keep.push(rc),
            }
        }
        self.retired = keep;
    }

    pub(super) fn texture_for(&mut self, path: &Path) -> Result<Rc<Texture>, String> {
        let (seq, live_img) = match self.live.get(path) {
            Some((seq, img)) => (*seq, Some(img.clone())),
            None => (0, None),
        };
        let key = (path.to_path_buf(), seq);
        if let Some(texture) = self.textures.get(&key) {
            return Ok(texture.clone());
        }
        if let Some(img) = live_img {
            // Reuse the previous frame's image object when the size is
            // unchanged (the common case): re-upload the pixels and keep
            // the same view, so descriptors do not change either.
            let old_key = self
                .textures
                .keys()
                .find(|(p, s)| p == path && *s != seq)
                .cloned();
            if let Some(old_key) = old_key {
                let old = self.textures[&old_key].clone();
                if old.width == img.width && old.height == img.height {
                        self.copy_into(
                            &img,
                            old.image,
                            vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL,
                            vk::PipelineStageFlags::FRAGMENT_SHADER,
                            vk::AccessFlags::SHADER_READ,
                        )?;
                        self.textures.remove(&old_key);
                    self.textures.insert(key, old.clone());
                    return Ok(old);
                }
                // Size changed: retire the old texture (destroyed once its
                // last Rc drops and the device is idle, see collect_retired).
                self.textures.remove(&old_key);
                self.retired.push(old);
            }
            let texture = Rc::new(self.upload(&img)?);
            self.textures.insert(key, texture.clone());
            return Ok(texture);
        }
        let image = imageutil::load(path)?;
        let texture = Rc::new(self.upload(&image)?);
        self.textures.insert(key, texture.clone());
        Ok(texture)
    }

    pub(super) fn upload(&mut self, image: &imageutil::Image) -> Result<Texture, String> {
        // SAFETY: module contract (see mod.rs) — every object touched
        // is owned by this painter and the device outlives it.
        unsafe {
            let (w, h) = (image.width, image.height);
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
        self.copy_into(
            image,
            vk_image,
            vk::ImageLayout::UNDEFINED,
            vk::PipelineStageFlags::TOP_OF_PIPE,
            vk::AccessFlags::empty(),
        )?;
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
    }

    /// Upload `image` pixels into an existing Vulkan image: staging buffer,
    /// one-shot copy, layout barriers both ways. For a fresh image the old
    /// layout is UNDEFINED; for a reused frame texture it is SHADER_READ_ONLY.
    pub(super) fn copy_into(
        &mut self,
        image: &imageutil::Image,
        vk_image: vk::Image,
        old_layout: vk::ImageLayout,
        src_stage: vk::PipelineStageFlags,
        src_access: vk::AccessFlags,
    ) -> Result<(), String> {
        let (w, h) = (image.width, image.height);
        let size = w as vk::DeviceSize * h as vk::DeviceSize * 4;
        // SAFETY: module contract (see mod.rs) — every object touched
        // is owned by this painter and the device outlives it.
        unsafe {
            // Reuse the (persistently mapped) staging buffer across frames
            // (grow-only): a fresh vkAllocateMemory/map per video frame is
            // a driver-level stall. HOST_COHERENT memory needs no flush.
            let staging = match self.staging_cache {
                Some((buffer, _, cap, ptr)) if cap >= size => {
                    let _ = buffer;
                    (buffer, ptr)
                }
                Some((buffer, memory, _, _ptr)) => {
                    self.device.unmap_memory(memory);
                    self.device.destroy_buffer(buffer, None);
                    self.device.free_memory(memory, None);
                    let (b, m) =
                        self.create_host_buffer(size, vk::BufferUsageFlags::TRANSFER_SRC)?;
                    let ptr = self
                        .device
                        .map_memory(m, 0, size, vk::MemoryMapFlags::empty())
                        .map_err(|e| format!("vkMapMemory: {e}"))? as *mut u8;
                    self.staging_cache = Some((b, m, size, ptr));
                    (b, ptr)
                }
                None => {
                    let (b, m) =
                        self.create_host_buffer(size, vk::BufferUsageFlags::TRANSFER_SRC)?;
                    let ptr = self
                        .device
                        .map_memory(m, 0, size, vk::MemoryMapFlags::empty())
                        .map_err(|e| format!("vkMapMemory: {e}"))? as *mut u8;
                    self.staging_cache = Some((b, m, size, ptr));
                    (b, ptr)
                }
            }
            .0;
            let ptr = self.staging_cache.map(|(_, _, _, p)| p).expect("just set");
            std::ptr::copy_nonoverlapping(image.rgba.as_ptr(), ptr, size as usize);
            let cmd = self.one_shot_begin()?;
            self.device.cmd_pipeline_barrier(
                cmd,
                src_stage,
                vk::PipelineStageFlags::TRANSFER,
                vk::DependencyFlags::empty(),
                &[],
                &[],
                &[vk::ImageMemoryBarrier::default()
                    .old_layout(old_layout)
                    .new_layout(vk::ImageLayout::TRANSFER_DST_OPTIMAL)
                    .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                    .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                    .image(vk_image)
                    .subresource_range(color_range())
                    .src_access_mask(src_access)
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
            // Staging buffer stays cached for the next frame.
            Ok(())
        }
    }

    pub(super) fn destroy_texture(&self, texture: Texture) {
        // SAFETY: module contract (see mod.rs) — every object touched
        // is owned by this painter and the device outlives it.
        unsafe {
            self.device.destroy_image_view(texture.view, None);
            self.device.destroy_image(texture.image, None);
            self.device.free_memory(texture.memory, None);
        }
    }

    pub(super) fn memory_type(&self, bits: u32, want: vk::MemoryPropertyFlags) -> Option<u32> {
        // SAFETY: querying our own instance/physical device.
        let props = unsafe { self.instance.get_physical_device_memory_properties(self.physical) };
        (0..props.memory_type_count).find(|i| {
            bits & (1 << i) != 0 && props.memory_types[*i as usize].property_flags.contains(want)
        })
    }

    pub(super) fn create_host_buffer(
        &self,
        size: vk::DeviceSize,
        usage: vk::BufferUsageFlags,
    ) -> Result<(vk::Buffer, vk::DeviceMemory), String> {
        // SAFETY: module contract (see mod.rs) — every object touched
        // is owned by this painter and the device outlives it.
        unsafe {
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
    }

    pub(super) fn one_shot_begin(&self) -> Result<vk::CommandBuffer, String> {
        // SAFETY: module contract (see mod.rs) — every object touched
        // is owned by this painter and the device outlives it.
        unsafe {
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
    }

    pub(super) fn one_shot_end(&self, cmd: vk::CommandBuffer) -> Result<(), String> {
        // SAFETY: module contract (see mod.rs) — every object touched
        // is owned by this painter and the device outlives it.
        unsafe {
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
    }

}
