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
