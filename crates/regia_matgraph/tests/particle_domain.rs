// SPDX-License-Identifier: MPL-2.0
//! The particle domain (`.matgraph.ron` v8, ADR-16099): a graph with `domain: Particle` reads the
//! particle inputs through `Input` nodes, compiles to `particle_material`, cooks to a
//! [`CookedParticleGraph`] whose shader source validates, and refuses lit-only nodes and outputs
//! with a message that names the problem. A v7 graph reads as a surface graph. Fixed inputs, no
//! GPU.

use regia_matgraph::{
    CookedParticleError, CookedParticleGraph, GraphDomain, MATGRAPH_FORMAT_VERSION, MaterialGraph,
    PARTICLE_INPUTS, compile, graph_hash, validate_particle_code,
};

/// Color ramps from red at spawn to blue at death; alpha fades with age and the particle alpha.
const AGE_RAMP: &str = r#"(
    format_version: 8,
    name: "age_ramp",
    domain: Particle,
    params: [(name: "end", value: Vec3((0.0, 0.0, 1.0)))],
    nodes: {
        "age": Input("age"),
        "color": Input("color"),
        "start": Vec3((1.0, 0.0, 0.0)),
        "end": Param("end"),
        "ramp": Lerp(a: "start", b: "end", t: "age"),
        "fade": OneMinus("age"),
        "pa": Swizzle(input: "color", channels: "w"),
        "alpha": Mul("fade", "pa"),
    },
    output: (base_color: Some("ramp"), alpha: Some("alpha")),
)"#;

fn particle_graph(nodes: &str, output: &str) -> MaterialGraph {
    let text = format!("(format_version: 8, domain: Particle, nodes: {{ {nodes} }}, output: ({output}))");
    MaterialGraph::from_ron(&text).expect("the test graph parses")
}

fn messages(graph: &MaterialGraph) -> String {
    match compile(graph) {
        Ok(_) => String::new(),
        Err(errors) => errors
            .0
            .iter()
            .map(|e| format!("{}: {}", e.node.as_deref().unwrap_or("-"), e.message))
            .collect::<Vec<_>>()
            .join("\n"),
    }
}

#[test]
fn an_age_ramp_compiles_to_particle_material_and_cooks() {
    let graph = MaterialGraph::from_ron(AGE_RAMP).expect("the ramp loads");
    assert_eq!(graph.domain, GraphDomain::Particle);
    let compiled = compile(&graph).expect("the ramp compiles");
    assert_eq!(compiled.domain, GraphDomain::Particle);
    assert!(
        compiled
            .wgsl
            .contains("fn particle_material(in: ParticleMaterialInput)")
    );
    assert!(compiled.wgsl.contains("in.age"), "{}", compiled.wgsl);
    assert!(compiled.wgsl.contains("in.vertex_color"), "{}", compiled.wgsl);
    assert!(
        compiled.wgsl.contains("mg_particle_param(1u).xyz"),
        "{}",
        compiled.wgsl
    );
    assert!(compiled.vertex_wgsl.is_none());
    assert!(
        !compiled.wgsl.contains("material."),
        "no material uniform: {}",
        compiled.wgsl
    );

    let cooked = CookedParticleGraph::cook(&graph).expect("the ramp cooks");
    assert_eq!(cooked.params, vec![[0.0, 0.0, 1.0, 0.0]]);
    validate_particle_code(&cooked.wgsl).expect("the generated code validates");
    let source = cooked.shader_source();
    assert!(
        source.contains("case 1u: { return vec4<f32>(0.0, 0.0, 1.0, 0.0); }"),
        "{source}"
    );
    let back = CookedParticleGraph::from_postcard(&cooked.to_postcard().expect("encode")).expect("decode");
    assert_eq!(back, cooked);
}

#[test]
fn every_particle_input_types_and_reads_its_field() {
    for (name, _) in PARTICLE_INPUTS {
        let graph = particle_graph(
            &format!(
                "\"i\": Input(\"{name}\"), \"x\": Swizzle(input: \"i\", channels: \"x\"), \"c\": Append(\"x\", \"x\"), \"rgb\": Append(\"c\", \"x\")"
            ),
            "base_color: Some(\"rgb\")",
        );
        let compiled = compile(&graph).unwrap_or_else(|e| panic!("{name}: {e}"));
        let field = regia_matgraph::particle_input(name).expect("listed").1;
        assert!(
            compiled.wgsl.contains(&format!("in.{field}")),
            "{name}: {}",
            compiled.wgsl
        );
    }
}

#[test]
fn an_empty_particle_graph_draws_the_particle_color() {
    let graph = particle_graph("", "");
    let compiled = compile(&graph).expect("an empty particle graph compiles");
    assert!(
        compiled.wgsl.contains(
            "return ParticleMaterialOutput(in.vertex_color.rgb, in.vertex_color.a, vec3<f32>(0.0));"
        ),
        "{}",
        compiled.wgsl
    );
}

#[test]
fn lit_only_nodes_are_refused_with_a_clear_error() {
    for node in [
        "WorldNormal",
        "WorldPosition",
        "ViewDirection",
        "CameraDistance",
        "ObjectPosition",
    ] {
        let graph = particle_graph(
            &format!(
                "\"lit\": {node}, \"x\": Swizzle(input: \"lit\", channels: \"x\"), \"c\": Append(\"x\", \"x\"), \"rgb\": Append(\"c\", \"x\")"
            ),
            "base_color: Some(\"rgb\")",
        );
        let all = messages(&graph);
        assert!(
            all.contains(&format!("lit: `{node}` is a lit-only node")),
            "{node}: {all}"
        );
        assert!(all.contains("read the particle inputs"), "{node}: {all}");
    }
    let graph = particle_graph(
        "\"n\": Vec3((0.0, 0.0, 1.0)), \"r\": Float(0.5)",
        "normal: Some(\"n\"), roughness: Some(\"r\")",
    );
    let all = messages(&graph);
    assert!(
        all.contains("output:normal: a particle graph drives only base_color, alpha and emissive"),
        "{all}"
    );
    assert!(all.contains("output:roughness:"), "{all}");
}

#[test]
fn textures_wind_and_second_uvs_are_refused_in_a_particle_graph() {
    let graph = particle_graph(
        "\"w\": Wind, \"x\": Swizzle(input: \"w\", channels: \"xyx\")",
        "base_color: Some(\"x\")",
    );
    assert!(
        messages(&graph).contains("w: a particle graph has no scene wind"),
        "{}",
        messages(&graph)
    );
    let graph = particle_graph(
        "\"u\": TexCoord1, \"x\": Swizzle(input: \"u\", channels: \"xyx\")",
        "base_color: Some(\"x\")",
    );
    assert!(
        messages(&graph).contains("u: a particle sprite has no second UV set"),
        "{}",
        messages(&graph)
    );
    let graph = MaterialGraph::from_ron(
        r#"(format_version: 8, domain: Particle, textures: [(name: "smoke", path: "smoke.png", color_space: Srgb)], nodes: {}, output: ())"#,
    )
    .expect("parses");
    assert!(
        messages(&graph).contains("texture:smoke: a particle graph cannot declare textures"),
        "{}",
        messages(&graph)
    );
}

#[test]
fn a_surface_graph_cannot_read_particle_inputs() {
    let mut graph = particle_graph(
        "\"a\": Input(\"age\"), \"rgb\": Append(\"a\", \"a\"), \"c\": Append(\"rgb\", \"a\")",
        "base_color: Some(\"c\")",
    );
    graph.domain = GraphDomain::Surface;
    let all = messages(&graph);
    assert!(
        all.contains("a: `age` is a particle input; set the graph's `domain: Particle`"),
        "{all}"
    );
    assert_eq!(
        CookedParticleGraph::cook(&graph)
            .map(|_| ())
            .map_err(|e| matches!(e, CookedParticleError::NotParticle(_))),
        Err(true)
    );
}

#[test]
fn the_domain_changes_the_hash_but_not_surface_hashes() {
    let surface = MaterialGraph::from_ron(
        r#"(format_version: 7, nodes: { "c": Vec3((1.0, 0.0, 0.0)) }, output: (base_color: Some("c")))"#,
    )
    .expect("a v7 graph loads");
    assert_eq!(
        surface.domain,
        GraphDomain::Surface,
        "v7 graphs read as surface graphs"
    );
    assert_eq!(surface.format_version, MATGRAPH_FORMAT_VERSION);
    assert!(
        !surface.to_ron().expect("save").contains("domain"),
        "the default domain is not written"
    );
    let mut particle = surface.clone();
    particle.domain = GraphDomain::Particle;
    assert_ne!(graph_hash(&surface), graph_hash(&particle));
    let text = particle.to_ron().expect("save");
    assert!(text.contains("domain: Particle"), "{text}");
    assert_eq!(MaterialGraph::from_ron(&text).expect("reload"), particle);
}

#[test]
fn a_newer_cooked_particle_graph_is_refused() {
    let graph = MaterialGraph::from_ron(AGE_RAMP).expect("the ramp loads");
    let mut cooked = CookedParticleGraph::cook(&graph).expect("cooks");
    cooked.version += 1;
    let bytes = cooked.to_postcard().expect("encode");
    assert!(matches!(
        CookedParticleGraph::from_postcard(&bytes),
        Err(CookedParticleError::NewerVersion { .. })
    ));
}

#[test]
fn the_v8_corpus_fixture_compiles_and_cooks() {
    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../regia_agent/tests/fixtures/format-corpus/matgraph/v8.matgraph.ron"
    );
    let text = std::fs::read_to_string(path).expect("the v8 fixture is in the corpus");
    let graph = MaterialGraph::from_ron(&text).expect("the v8 fixture loads");
    assert_eq!(graph.domain, GraphDomain::Particle);
    let cooked = CookedParticleGraph::cook(&graph).expect("the v8 fixture cooks");
    validate_particle_code(&cooked.wgsl).expect("validates");
}
