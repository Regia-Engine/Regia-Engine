// SPDX-License-Identifier: MPL-2.0
// Dynamic caster overlay (ADR-10118): copies one sun cascade's depth into another, texel for
// texel, inside the scissor. The live map's page under a moving caster takes the static layer's
// depth before the moving casters are drawn over it; the static layer takes the live map's depth
// when the overlay engages.

@group(0) @binding(0) var source_depth: texture_depth_2d;

struct BlitOut {
    @builtin(position) clip: vec4<f32>,
}

@vertex
fn vs_main(@builtin(vertex_index) vertex_index: u32) -> BlitOut {
    // Corners (-1,-1), (3,-1), (-1,3). Scalars, not a function-local array:
    // naga tags that array with ArrayStride and SPIR-V 1.6 rejects it.
    let x = select(-1.0, 3.0, vertex_index == 1u);
    let y = select(-1.0, 3.0, vertex_index == 2u);
    return BlitOut(vec4<f32>(x, y, 0.0, 1.0));
}

@fragment
fn fs_main(in: BlitOut) -> @builtin(frag_depth) f32 {
    // Same-size maps: the fragment's texel is the source texel.
    return textureLoad(source_depth, vec2<i32>(in.clip.xy), 0);
}
