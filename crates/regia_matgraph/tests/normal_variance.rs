// SPDX-License-Identifier: MPL-2.0
//! Normal-map variance in graph roughness follows the standard material path.

use regia_matgraph::{ColorSpace, MaterialGraph, Node, TextureDecl, compile};

#[test]
fn unpacked_normal_output_keeps_profile_gated_variance() {
    let mut graph = MaterialGraph::new("mapped");
    graph.textures.push(TextureDecl {
        name: "normal".into(),
        path: "assets/n.png".into(),
        color_space: ColorSpace::Linear,
    });
    graph.nodes.insert("uv".into(), Node::TexCoord);
    graph.nodes.insert(
        "sample".into(),
        Node::Sample {
            texture: "normal".into(),
            uv: "uv".into(),
            lod: None,
        },
    );
    graph
        .nodes
        .insert("normal".into(), Node::UnpackNormal("sample".into()));
    graph.output.normal = Some("normal".into());
    let compiled = compile(&graph).expect("mapped graph validates in forward hosts");
    assert!(compiled.wgsl.contains("frame.specular_aa.x > 0.0"));
    assert!(compiled.wgsl.contains("regia::pbr::lighting::toksvig_roughness"));
    assert!(compiled.wgsl.contains("frame.specular_aa.z"));
}

#[test]
fn constant_normal_does_not_gain_normal_map_filtering() {
    let mut graph = MaterialGraph::new("constant");
    graph.nodes.insert("normal".into(), Node::Vec3([0.0, 0.0, 1.0]));
    graph.output.normal = Some("normal".into());
    let compiled = compile(&graph).expect("constant graph");
    assert!(!compiled.wgsl.contains("toksvig_roughness"));
}

#[test]
fn geometric_and_normal_map_variance_can_be_added_in_either_order() {
    use regia_render::specular_aa::{
        SCREEN_VARIANCE, THRESHOLD, TOKSVIG_FLOOR, screen_space_roughness, toksvig_roughness,
    };
    for roughness in [0.0, 0.05, 0.35, 0.9, 1.0] {
        for length in [0.2, 0.8, 0.98, 1.0] {
            for derivative in [0.0, 0.05, 0.5, 2.0] {
                let geometric = |r| {
                    screen_space_roughness(
                        r,
                        [derivative, 0.0, 0.0],
                        [0.0, derivative, 0.0],
                        SCREEN_VARIANCE,
                        THRESHOLD,
                    )
                };
                let preset = toksvig_roughness(geometric(roughness), length, TOKSVIG_FLOOR);
                let graph = geometric(toksvig_roughness(roughness, length, TOKSVIG_FLOOR));
                assert!(
                    (preset - graph).abs() < 1e-6,
                    "{roughness} {length} {derivative}: {preset} vs {graph}"
                );
            }
        }
    }
}
