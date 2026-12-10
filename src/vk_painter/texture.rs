//! Image upload: texture cache, host buffers, one-shot transfers.

use super::*;

use std::sync::Arc;

use crate::anim::{nv12_to_rgba, LiveFrame, YuvMatrix};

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
        frame: LiveFrame,
    ) {
        self.live.insert(path.to_path_buf(), (seq, frame));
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
        let (seq, mut live_frame) = match self.live.get(path) {
            Some((seq, frame)) => (*seq, Some(frame.clone())),
            None => (0, None),
        };
        let key = (path.to_path_buf(), seq);
        if let Some(texture) = self.textures.get(&key) {
            return Ok(texture.clone());
        }
        // After an external-YUV failure, convert NV12 host-side permanently.
        if self.yuv_failed {
            if let Some(LiveFrame::Nv12 { width, height, data, matrix }) = &live_frame {
                live_frame = Some(LiveFrame::Rgba(Arc::new(nv12_to_rgba(
                    data, *width, *height, *matrix,
                ))));
            }
        }
        if let Some(LiveFrame::Rgba(img)) = live_frame.clone() {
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
                if !old.yuv && old.width == img.width && old.height == img.height {
                        self.copy_into(
                            &img.rgba,
                            old.image,
                            vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL,
                            vk::PipelineStageFlags::FRAGMENT_SHADER,
                            vk::AccessFlags::SHADER_READ,
                            &[Self::rgba_region(img.width, img.height)],
                            vk::ImageAspectFlags::COLOR,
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
        if let Some(LiveFrame::Nv12 { width, height, data, matrix }) = live_frame {
            // External-YUV image sampled through a conversion sampler: the
            // shader sees plain RGB, no conversion uniforms needed here.
            let reuse_key = if seq >= 2 {
                self.textures.keys().find(|(p, s)| p == path && *s == seq - 2).cloned()
            } else {
                None
            };
            if let Some(old_key) = reuse_key {
                let old = self.textures[&old_key].clone();
                if old.yuv && old.width == width && old.height == height {
                    let y_len = width as usize * height as usize;
                    let (y_plane, uv_plane) = data.split_at(y_len);
                    let uv_image = old.uv.expect("yuv textures carry a uv plane").0;
                    self.copy_into(
                        y_plane,
                        old.image,
                        vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL,
                        vk::PipelineStageFlags::FRAGMENT_SHADER,
                        vk::AccessFlags::SHADER_READ,
                        &[Self::rgba_region(width, height)],
                        vk::ImageAspectFlags::COLOR,
                    )?;
                    self.copy_into(
                        uv_plane,
                        uv_image,
                        vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL,
                        vk::PipelineStageFlags::FRAGMENT_SHADER,
                        vk::AccessFlags::SHADER_READ,
                        &[Self::rgba_region(width / 2, height / 2)],
                        vk::ImageAspectFlags::COLOR,
                    )?;
                    self.textures.remove(&old_key);
                    self.textures.insert(key, old.clone());
                    return Ok(old);
                }
                self.textures.remove(&old_key);
                self.retired.push(old);
            }
            match self.upload_yuv(&data, width, height, matrix) {
                Ok(tex) => {
                    let tex = Rc::new(tex);
                    self.textures.insert(key, tex.clone());
                    return Ok(tex);
                }
                Err(e) => {
                    self.yuv_failed = true;
                    eprintln!(
                        "welp: Vulkan YUV textures unavailable ({e}); converting NV12 on the CPU instead"
                    );
                    let img = Arc::new(nv12_to_rgba(&data, width, height, matrix));
                    let tex = Rc::new(self.upload(&img)?);
                    self.textures.insert(key, tex.clone());
                    return Ok(tex);
                }
            }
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
            &image.rgba,
            vk_image,
            vk::ImageLayout::UNDEFINED,
            vk::PipelineStageFlags::TOP_OF_PIPE,
            vk::AccessFlags::empty(),
            &[Self::rgba_region(w, h)],
            vk::ImageAspectFlags::COLOR,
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

            Ok(Texture { image: vk_image, memory, view, width: w, height: h, yuv: false, bt709: false, full: false, uv: None })
        }
    }

    /// Upload `image` pixels into an existing Vulkan image: staging buffer,
    /// one-shot copy, layout barriers both ways. For a fresh image the old
    /// layout is UNDEFINED; for a reused frame texture it is SHADER_READ_ONLY.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn copy_into(
        &mut self,
        bytes: &[u8],
        vk_image: vk::Image,
        old_layout: vk::ImageLayout,
        src_stage: vk::PipelineStageFlags,
        src_access: vk::AccessFlags,
        regions: &[vk::BufferImageCopy],
        aspect: vk::ImageAspectFlags,
    ) -> Result<(), String> {
        let size = bytes.len() as vk::DeviceSize;
        // SAFETY: module contract (see mod.rs) — every object touched
        // is owned by this painter and the device outlives it.
        unsafe {
            // Double-buffered staging: alternate slots per upload and wait
            // on a slot's fence only when reusing it (two uploads ago, long
            // done) — never synchronously in the hot path. The previous
            // design created a fence, submitted, and waited every frame.
            let idx = self.staging_next;
            self.staging_next ^= 1;
            if let Some((b, m, cap, ptr, fence, pending_cmd)) = self.staging_slots[idx].take() {
                if let Some(old_cmd) = pending_cmd {
                    self.device
                        .wait_for_fences(&[fence], true, u64::MAX)
                        .map_err(|e| format!("vkWaitForFences: {e}"))?;
                    self.device.free_command_buffers(self.cmd_pool, &[old_cmd]);
                    self.device
                        .reset_fences(&[fence])
                        .map_err(|e| format!("vkResetFences: {e}"))?;
                }
                if cap >= size {
                    self.staging_slots[idx] = Some((b, m, cap, ptr, fence, None));
                } else {
                    self.device.unmap_memory(m);
                    self.device.destroy_buffer(b, None);
                    self.device.free_memory(m, None);
                    let (nb, nm) =
                        self.create_host_buffer(size, vk::BufferUsageFlags::TRANSFER_SRC)?;
                    let nptr = self
                        .device
                        .map_memory(nm, 0, size, vk::MemoryMapFlags::empty())
                        .map_err(|e| format!("vkMapMemory: {e}"))? as *mut u8;
                    self.staging_slots[idx] = Some((nb, nm, size, nptr, fence, None));
                }
            } else {
                let (b, m) =
                    self.create_host_buffer(size, vk::BufferUsageFlags::TRANSFER_SRC)?;
                let ptr = self
                    .device
                    .map_memory(m, 0, size, vk::MemoryMapFlags::empty())
                    .map_err(|e| format!("vkMapMemory: {e}"))? as *mut u8;
                let fence = self
                    .device
                    .create_fence(&vk::FenceCreateInfo::default(), None)
                    .map_err(|e| format!("vkCreateFence: {e}"))?;
                self.staging_slots[idx] = Some((b, m, size, ptr, fence, None));
            }
            let (staging, ptr, fence) = {
                let s = self.staging_slots[idx].as_ref().expect("just set");
                (s.0, s.3, s.4)
            };
            std::ptr::copy_nonoverlapping(bytes.as_ptr(), ptr, size as usize);
            let range = vk::ImageSubresourceRange::default()
                .aspect_mask(aspect)
                .level_count(1)
                .layer_count(1);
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
                    .subresource_range(range)
                    .src_access_mask(src_access)
                    .dst_access_mask(vk::AccessFlags::TRANSFER_WRITE)],
            );
            self.device.cmd_copy_buffer_to_image(
                cmd,
                staging,
                vk_image,
                vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                regions,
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
                    .subresource_range(range)
                    .src_access_mask(vk::AccessFlags::TRANSFER_WRITE)
                    .dst_access_mask(vk::AccessFlags::SHADER_READ)],
            );
            self.one_shot_submit(cmd, fence)?;
            // Copy is in flight on this slot: the cmd buffer stays alive
            // in the slot and is freed only after its fence completes at
            // the next reuse of this slot.
            self.staging_slots[idx].as_mut().expect("just set").5 = Some(cmd);
            Ok(())
        }
    }

    fn rgba_region(w: u32, h: u32) -> vk::BufferImageCopy {
        vk::BufferImageCopy::default()
            .image_subresource(
                vk::ImageSubresourceLayers::default()
                    .aspect_mask(vk::ImageAspectFlags::COLOR)
                    .layer_count(1),
            )
            .image_extent(vk::Extent3D { width: w, height: h, depth: 1 })
    }


    /// Create a two-plane external-YUV image for one NV12 frame, with a
    /// YCbCr-conversion sampler so the existing shader samples RGB.
    fn plane_image(
        &self,
        format: vk::Format,
        w: u32,
        h: u32,
    ) -> Result<(vk::Image, vk::DeviceMemory, vk::ImageView), String> {
        // SAFETY: module contract (see mod.rs).
        unsafe {
            let image = self
                .device
                .create_image(
                    &vk::ImageCreateInfo::default()
                        .image_type(vk::ImageType::TYPE_2D)
                        .format(format)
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
            let req = self.device.get_image_memory_requirements(image);
            let memory = match self.device.allocate_memory(
                &vk::MemoryAllocateInfo::default()
                    .allocation_size(req.size)
                    .memory_type_index(
                        self.memory_type(req.memory_type_bits, vk::MemoryPropertyFlags::DEVICE_LOCAL)
                            .ok_or_else(|| "no device-local memory for a texture".to_string())?,
                    ),
                None,
            ) {
                Ok(m) => m,
                Err(e) => {
                    self.device.destroy_image(image, None);
                    return Err(format!("vkAllocateMemory: {e}"));
                }
            };
            if let Err(e) = self.device.bind_image_memory(image, memory, 0) {
                self.device.destroy_image(image, None);
                self.device.free_memory(memory, None);
                return Err(format!("vkBindImageMemory: {e}"));
            }
            let view = self
                .device
                .create_image_view(
                    &vk::ImageViewCreateInfo::default()
                        .image(image)
                        .view_type(vk::ImageViewType::TYPE_2D)
                        .format(format)
                        .subresource_range(color_range()),
                    None,
                )
                .map_err(|e| format!("vkCreateImageView: {e}"))?;
            Ok((image, memory, view))
        }
    }

    /// Two-plane NV12 texture: R8 luma + R8G8 chroma at half resolution.
    /// The shader converts YUV→RGB (same approach as GL); external-format
    /// YCbCr sampler sampling proved unreliable (luma-only output on RADV).
    pub(super) fn upload_yuv(
        &mut self,
        data: &[u8],
        width: u32,
        height: u32,
        matrix: YuvMatrix,
    ) -> Result<Texture, String> {
        let y_len = width as usize * height as usize;
        let (y_plane, uv_plane) = data.split_at(y_len);
        let (y_image, y_memory, y_view) =
            self.plane_image(vk::Format::R8_UNORM, width, height)?;
        let uv = match self.plane_image(vk::Format::R8G8_UNORM, width / 2, height / 2) {
            Ok(uv) => uv,
            Err(e) => {
                // SAFETY: module contract.
                unsafe {
                    self.device.destroy_image_view(y_view, None);
                    self.device.destroy_image(y_image, None);
                    self.device.free_memory(y_memory, None);
                }
                return Err(e);
            }
        };
        self.copy_into(
            y_plane,
            y_image,
            vk::ImageLayout::UNDEFINED,
            vk::PipelineStageFlags::TOP_OF_PIPE,
            vk::AccessFlags::empty(),
            &[Self::rgba_region(width, height)],
            vk::ImageAspectFlags::COLOR,
        )?;
        self.copy_into(
            uv_plane,
            uv.0,
            vk::ImageLayout::UNDEFINED,
            vk::PipelineStageFlags::TOP_OF_PIPE,
            vk::AccessFlags::empty(),
            &[Self::rgba_region(width / 2, height / 2)],
            vk::ImageAspectFlags::COLOR,
        )?;
        Ok(Texture {
            image: y_image,
            memory: y_memory,
            view: y_view,
            width,
            height,
            yuv: true,
            bt709: matrix.bt709,
            full: matrix.full_range,
            uv: Some(uv),
        })
    }

    pub(super) fn destroy_texture(&self, texture: Texture) {
        // SAFETY: module contract (see mod.rs) — every object touched
        // is owned by this painter and the device outlives it.
        unsafe {
            if let Some((uv_image, uv_memory, uv_view)) = texture.uv {
                self.device.destroy_image_view(uv_view, None);
                self.device.destroy_image(uv_image, None);
                self.device.free_memory(uv_memory, None);
            }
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

    pub(super) fn one_shot_submit(
        &self,
        cmd: vk::CommandBuffer,
        fence: vk::Fence,
    ) -> Result<(), String> {
        // SAFETY: module contract (see mod.rs) — every object touched
        // is owned by this painter and the device outlives it.
        unsafe {
            self.device
                .end_command_buffer(cmd)
                .map_err(|e| format!("vkEndCommandBuffer: {e}"))?;
            self.device
                .queue_submit(
                    self.queue,
                    &[vk::SubmitInfo::default().command_buffers(&[cmd])],
                    fence,
                )
                .map_err(|e| format!("vkQueueSubmit: {e}"))?;
            // The caller owns `cmd` now: it is freed after `fence` completes
            // (see the staging slot that parked it in copy_into).
            Ok(())
        }
    }

}
