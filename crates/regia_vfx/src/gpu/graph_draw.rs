// SPDX-License-Identifier: MPL-2.0
//! Particle material graphs (`.vfx.ron` v10 `render.graph`, ADR-16099): the graph slots an
//! emitter record names in `events.w` and the billboard pipeline pair of each cooked graph.
//!
//! A slot is one cooked graph ([`CookedParticleGraph::key`]): two names that cook to the same
//! shader share it. Each slot builds its pipelines per colour format on demand
//! ([`regia_render::pipeline_warm::DeferredPipeline::on_demand`]); the every-path pair cannot
//! stand in for a graph, so an emitter draws nothing until its graph's pair is ready. The table
//! holds at most [`MAX_PARTICLE_GRAPHS`] graphs, so the pipeline cache is bounded by that times
//! the formats drawn.

use std::collections::HashMap;
use std::sync::Arc;

use regia_matgraph::CookedParticleGraph;

use super::shaders::{
    BILLBOARD, BILLBOARD_GRAPH, COMMON, LUT_FNS, PARTICLE_RENDER_BINDINGS, WATER_SURFACE_BINDINGS,
};

/// Most particle graphs one VFX context draws at once.
pub const MAX_PARTICLE_GRAPHS: u32 = 16;

/// `EmitterGpu::events[3]` of an emitter whose graph is missing or refused: no pipeline's
/// `graph_id` matches it, so the emitter draws nothing.
pub const GRAPH_NONE: u32 = u32::MAX;

/// Why a particle graph has no slot.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum GraphRefusal {
    /// Every slot holds another graph.
    #[error("all {MAX_PARTICLE_GRAPHS} particle graph slots hold other graphs")]
    Full,
}

impl GraphRefusal {
    /// The agent error code (`graph_full`).
    #[must_use]
    pub fn code(&self) -> &'static str {
        match self {
            Self::Full => "graph_full",
        }
    }
}

/// The WGSL module of `graph`'s billboards: the particle renderer, the graph fragment stage and
/// the cooked graph (its contract, baked parameters and `particle_material`).
#[must_use]
pub fn graph_billboard_source(graph: &CookedParticleGraph) -> String {
    format!(
        "{COMMON}{PARTICLE_RENDER_BINDINGS}{WATER_SURFACE_BINDINGS}{LUT_FNS}{BILLBOARD}{BILLBOARD_GRAPH}{}",
        graph.shader_source()
    )
}

/// A particle graph reading every particle input, for shader checks of the graph billboards.
const REFERENCE_GRAPH: &str = r#"(
    format_version: 8,
    name: "reference",
    domain: Particle,
    params: [(name: "tint", value: Vec3((1.0, 0.5, 0.25)))],
    nodes: {
        "age": Input("age"),
        "color": Input("color"),
        "uv": Input("uv"),
        "frame": Input("frame"),
        "blend": Input("frame_blend"),
        "tint": Param("tint"),
        "rgb": Swizzle(input: "color", channels: "xyz"),
        "lit": Mul("rgb", "tint"),
        "u": Swizzle(input: "uv", channels: "x"),
        "fb": Add("frame", "blend"),
        "fade": OneMinus("age"),
        "a": Mul("fade", "u"),
        "alpha": Add("a", "fb"),
    },
    output: (base_color: Some("lit"), alpha: Some("alpha")),
)"#;

/// [`graph_billboard_source`] of a reference graph (`cargo xtask check-shaders`). Empty when it
/// does not cook, which the shader checks report as a broken module.
#[must_use]
pub fn reference_graph_source() -> String {
    regia_matgraph::MaterialGraph::from_ron(REFERENCE_GRAPH)
        .ok()
        .and_then(|graph| CookedParticleGraph::cook(&graph).ok())
        .map(|cooked| graph_billboard_source(&cooked))
        .unwrap_or_default()
}

/// One cooked graph and its pipelines by colour format.
struct GraphSlot<P> {
    key: u64,
    graph: Arc<CookedParticleGraph>,
    pipes: HashMap<wgpu::TextureFormat, P>,
}

/// The graph slots of one VFX context. `P` is the per-format pipeline handle (a deferred
/// billboard pair in the renderer).
pub(crate) struct ParticleGraphs<P> {
    /// Slot `n` (an emitter's `events.w`) is `slots[n - 1]`.
    slots: Vec<Option<GraphSlot<P>>>,
    /// The cooked graph each registered name resolved to last.
    names: HashMap<String, u64>,
}

impl<P> Default for ParticleGraphs<P> {
    fn default() -> Self {
        Self {
            slots: Vec::new(),
            names: HashMap::new(),
        }
    }
}

impl<P: Clone> ParticleGraphs<P> {
    /// The slot (`1..=MAX_PARTICLE_GRAPHS`) of `graph` registered as `name`. A name that now
    /// cooks to another graph frees its old slot when no other name uses it.
    pub(crate) fn slot(&mut self, name: &str, graph: &Arc<CookedParticleGraph>) -> Result<u32, GraphRefusal> {
        let old = self.names.insert(name.to_string(), graph.key);
        if let Some(old) = old
            && old != graph.key
            && !self.names.values().any(|&k| k == old)
        {
            for slot in &mut self.slots {
                if slot.as_ref().is_some_and(|s| s.key == old) {
                    *slot = None;
                }
            }
        }
        if let Some(i) = self
            .slots
            .iter()
            .position(|s| s.as_ref().is_some_and(|s| s.key == graph.key))
        {
            return Ok(i as u32 + 1);
        }
        let fresh = GraphSlot {
            key: graph.key,
            graph: Arc::clone(graph),
            pipes: HashMap::new(),
        };
        if let Some(i) = self.slots.iter().position(Option::is_none) {
            self.slots[i] = Some(fresh);
            return Ok(i as u32 + 1);
        }
        if self.slots.len() < MAX_PARTICLE_GRAPHS as usize {
            self.slots.push(Some(fresh));
            return Ok(self.slots.len() as u32);
        }
        self.names.remove(name);
        Err(GraphRefusal::Full)
    }

    /// Graphs holding a slot.
    pub(crate) fn len(&self) -> usize {
        self.slots.iter().flatten().count()
    }

    /// The pipeline handles of `format` for the slots in `wanted` (slot ids; others are
    /// ignored), in slot order. `build` makes the handle of a slot asked for the first time.
    pub(crate) fn pipes_for(
        &mut self,
        format: wgpu::TextureFormat,
        wanted: &[u32],
        mut build: impl FnMut(u32, &Arc<CookedParticleGraph>) -> P,
    ) -> Vec<P> {
        let mut out = Vec::new();
        for (i, slot) in self.slots.iter_mut().enumerate() {
            let id = i as u32 + 1;
            let Some(slot) = slot.as_mut() else {
                continue;
            };
            if !wanted.contains(&id) {
                continue;
            }
            let graph = &slot.graph;
            let pipe = slot.pipes.entry(format).or_insert_with(|| build(id, graph));
            out.push(pipe.clone());
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use regia_matgraph::{GraphDomain, MaterialGraph};

    fn cooked(name: &str, alpha: f32) -> Arc<CookedParticleGraph> {
        let text = format!(
            r#"(format_version: 8, name: "{name}", domain: Particle,
                nodes: {{ "a": Float({alpha:?}) }},
                output: (alpha: Some("a")))"#
        );
        let graph = MaterialGraph::from_ron(&text).expect("test graph parses");
        assert_eq!(graph.domain, GraphDomain::Particle);
        Arc::new(CookedParticleGraph::cook(&graph).expect("test graph cooks"))
    }

    #[test]
    fn names_with_one_cooked_graph_share_a_slot() {
        let mut graphs = ParticleGraphs::<u32>::default();
        let a = cooked("a", 0.5);
        let b = cooked("a", 0.5);
        assert_eq!(graphs.slot("one", &a), Ok(1));
        assert_eq!(graphs.slot("two", &b), Ok(1));
        assert_eq!(graphs.slot("three", &cooked("c", 0.25)), Ok(2));
        assert_eq!(graphs.len(), 2);
    }

    #[test]
    fn a_replaced_graph_frees_its_slot_and_its_pipelines() {
        let mut graphs = ParticleGraphs::<u32>::default();
        assert_eq!(graphs.slot("fx", &cooked("a", 0.5)), Ok(1));
        let mut builds = 0;
        let fmt = wgpu::TextureFormat::Rgba16Float;
        assert_eq!(
            graphs.pipes_for(fmt, &[1], |id, _| {
                builds += 1;
                id
            }),
            vec![1]
        );
        assert_eq!(
            graphs.pipes_for(fmt, &[1], |id, _| {
                builds += 1;
                id
            }),
            vec![1]
        );
        assert_eq!(builds, 1, "a slot builds once per format");
        assert_eq!(
            graphs.slot("fx", &cooked("a", 0.75)),
            Ok(1),
            "the freed slot is reused"
        );
        assert_eq!(graphs.len(), 1);
        assert_eq!(
            graphs.pipes_for(fmt, &[1], |id, _| {
                builds += 1;
                id + 10
            }),
            vec![11]
        );
        assert_eq!(builds, 2, "the new graph builds its own pipelines");
    }

    #[test]
    fn the_table_is_bounded() {
        let mut graphs = ParticleGraphs::<u32>::default();
        for i in 0..MAX_PARTICLE_GRAPHS {
            let alpha = 0.01 * (i + 1) as f32;
            assert_eq!(graphs.slot(&format!("g{i}"), &cooked("g", alpha)), Ok(i + 1));
        }
        assert_eq!(graphs.slot("extra", &cooked("g", 0.99)), Err(GraphRefusal::Full));
        assert_eq!(GraphRefusal::Full.code(), "graph_full");
        assert_eq!(graphs.len(), MAX_PARTICLE_GRAPHS as usize);
        assert!(
            graphs
                .pipes_for(wgpu::TextureFormat::Rgba8Unorm, &[], |id, _| id)
                .is_empty()
        );
    }

    /// The graph billboard module validates and translates to MSL and DX12 HLSL (the naga front
    /// end, validator and back ends; no device).
    #[test]
    fn the_reference_graph_module_validates_for_metal_and_dx12() {
        let source = reference_graph_source();
        assert!(source.contains("fn fs_billboard_graph"), "reference graph cooks");
        let picked = [("vfx particle graph", source.as_str())];
        let problems = regia_render::shader_msl_check::wgsl_msl_problems(&picked);
        assert!(problems.is_empty(), "{problems:?}");
        let problems = regia_render::shader_hlsl::wgsl_dx12_problems(&picked);
        assert!(problems.is_empty(), "{}", problems.join("\n"));
    }

    #[test]
    fn the_graph_billboard_source_holds_the_graph_entry_and_the_material() {
        let source = graph_billboard_source(&cooked("a", 0.5));
        assert!(source.contains("fn fs_billboard_graph"));
        assert!(source.contains("fn particle_material"));
        assert!(source.contains("override graph_id"));
    }
}
