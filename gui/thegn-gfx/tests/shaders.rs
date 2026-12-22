//! Every pipeline's WGSL must parse and validate — with no adapter. The CI
//! box has none, so this is what catches a shader typo before a user's GPU
//! does. Validation uses the baseline capability set (no optional features),
//! which is the intersection of what WebGPU and WebGL2 offer.

use naga::valid::{Capabilities, ValidationFlags, Validator};

fn validate(name: &str, src: &str) -> naga::Module {
    let module = naga::front::wgsl::parse_str(src)
        .unwrap_or_else(|e| panic!("{name}: {}", e.emit_to_string(src)));
    Validator::new(ValidationFlags::all(), Capabilities::empty())
        .validate(&module)
        .unwrap_or_else(|e| panic!("{name}: validation failed: {e:?}"));
    module
}

#[test]
fn every_pipeline_shader_validates() {
    for (name, src) in thegn_gfx::shaders::all() {
        let m = validate(name, &src);
        let entry_points: Vec<_> = m.entry_points.iter().map(|e| e.name.as_str()).collect();
        assert!(
            entry_points.contains(&"vs_main") && entry_points.contains(&"fs_main"),
            "{name}: {entry_points:?}"
        );
    }
}

/// The Rust-side uniform layouts mirror the WGSL structs; a field reorder on
/// either side would silently corrupt every list.
#[test]
fn uniform_structs_match_their_rust_mirrors() {
    let m = validate(
        "common",
        &format!(
            "{}\n@vertex fn vs_main() -> @builtin(position) vec4<f32> {{ return vec4<f32>(globals.viewport, list.translate); }}\n@fragment fn fs_main() -> @location(0) vec4<f32> {{ return vec4<f32>(0.0); }}",
            thegn_gfx::shaders::COMMON
        ),
    );
    let size_of = |name: &str| {
        let (_, ty) = m
            .types
            .iter()
            .find(|(_, t)| t.name.as_deref() == Some(name))
            .unwrap_or_else(|| panic!("no struct {name}"));
        match ty.inner {
            naga::TypeInner::Struct { span, .. } => span as usize,
            _ => panic!("{name} is not a struct"),
        }
    };
    assert_eq!(
        size_of("ListUniform"),
        size_of_val(&thegn_gfx::ListUniform::default())
    );
    assert_eq!(size_of("Globals"), 16);
}

#[test]
fn instance_strides_match_the_vertex_layouts() {
    use thegn_gfx::{CellGlyph, CellQuad, GlyphInstance, QuadInstance};
    assert_eq!(size_of::<QuadInstance>(), 64);
    assert_eq!(size_of::<GlyphInstance>(), 64);
    assert_eq!(size_of::<CellQuad>(), 16);
    assert_eq!(size_of::<CellGlyph>(), 16);
}
