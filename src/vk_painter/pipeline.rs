//! Shader modules and graphics pipelines, cached per source hash.

use super::*;

impl VkPainter {
    /// Compile a transition without drawing, so `welp set` can reject a bad shader.
    /// The module is cached, so the first painted frame does not compile it again.
    pub fn preflight(&mut self, name: &str) -> Result<(), String> {
        let source = self.shaders.fragment_source_vk(name)?;
        self.module_for(&source).map(|_| ())
    }

    pub(super) fn module_for(&mut self, source: &str) -> Result<vk::ShaderModule, String> {
        // SAFETY: module contract (see mod.rs) — every object touched
        // is owned by this painter and the device outlives it.
        unsafe {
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
    }

    pub(super) fn pipeline_for(&mut self, win: &mut Window, name: &str) -> Result<vk::Pipeline, String> {
        // SAFETY: module contract (see mod.rs) — every object touched
        // is owned by this painter and the device outlives it.
        unsafe {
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
    }

}
