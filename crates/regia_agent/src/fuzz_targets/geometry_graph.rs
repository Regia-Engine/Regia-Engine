// SPDX-License-Identifier: MPL-2.0
//! Bounded geometry graph decoding, validation, migration and canonical round trips.

use super::{BUG_PREFIX, FuzzTarget, formats::text};
use regia_gen::geometry_graph::{Evaluator, Graph, MAX_ELEMENTS};

pub(super) fn target() -> FuzzTarget {
    text(
        "geometry-graph",
        Some("geometry-graph"),
        regia_gen::geometry_graph::FORMAT_VERSION,
        true,
        || Graph::scattered_rocks().to_json().unwrap_or_default(),
        load,
    )
}
fn load(input: &str) -> Result<String, String> {
    let graph = Graph::from_json(input).map_err(|e| e.to_string())?;
    // Parse every valid authoring document. Evaluate a small fixed sample domain to keep
    // malformed numeric mutations from turning a parser fuzz case into a large mesh job.
    if graph.nodes.len() <= 16 && graph.validate().is_ok() {
        let bounded = graph.nodes.values().all(|n| match &n.op {
            regia_gen::geometry_graph::NodeOp::Int { value } => (0..=32).contains(value),
            regia_gen::geometry_graph::NodeOp::Cylinder { sides, .. } => *sides <= 16,
            regia_gen::geometry_graph::NodeOp::Line { segments, .. } => *segments <= 16,
            regia_gen::geometry_graph::NodeOp::CurveToMesh { sides, .. } => *sides <= 16,
            regia_gen::geometry_graph::NodeOp::Scatter { count, .. } => *count <= 32,
            regia_gen::geometry_graph::NodeOp::Grid { cells, .. } => cells.iter().all(|n| *n <= 16),
            regia_gen::geometry_graph::NodeOp::Sphere { segments, rings, .. } => {
                *segments <= 16 && *rings <= 16
            }
            regia_gen::geometry_graph::NodeOp::Subdivide { levels } => *levels <= 1,
            regia_gen::geometry_graph::NodeOp::Array { count, .. } => *count <= 4,
            regia_gen::geometry_graph::NodeOp::Boolean { .. }
            | regia_gen::geometry_graph::NodeOp::Bevel { .. } => false,
            _ => true,
        });
        if bounded && let Ok(result) = Evaluator::default().evaluate(&graph) {
            if result.mesh().is_some_and(|m| m.positions.len() > MAX_ELEMENTS) {
                return Err(format!("{BUG_PREFIX}geometry limit violated"));
            }
            let repeated = Evaluator::default().evaluate(&graph).map_err(|e| e.to_string())?;
            if result.hash != repeated.hash {
                return Err(format!("{BUG_PREFIX}non-deterministic geometry"));
            }
        }
    }
    graph.to_json().map_err(|e| e.to_string())
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn geometry_graph_fuzz_target_migrates_and_repeats() {
        let input = Graph::scattered_rocks().to_json().expect("sample");
        let encoded = load(&input).expect("load");
        assert_eq!(load(&encoded).expect("reload"), encoded);
        let mut bad: serde_json::Value = serde_json::from_str(&input).expect("json");
        bad["nodes"]["1"]["inputs"] = serde_json::json!({"mesh":12});
        assert!(load(&bad.to_string()).is_err());
        for cut in (0..input.len()).step_by(19) {
            let _ = load(&input[..cut]);
        }
    }

    #[test]
    fn geometry_graph_corpus_versions_load_to_the_same_current_document() {
        let old = include_str!("../../tests/fixtures/format-corpus/geometry-graph/v0.geonodes.json");
        let current = include_str!("../../tests/fixtures/format-corpus/geometry-graph/v1.geonodes.json");
        assert_eq!(load(old).expect("prototype"), load(current).expect("current"));
    }

    #[test]
    fn geometry_graph_seeded_mutations_have_no_engine_failures() {
        let report = super::super::run(&target(), None, 0x_6e6f_6465, 256).expect("fuzz run");
        assert!(report.is_clean(), "{report:?}");
        assert_eq!(report.accepted + report.rejected, 256);
    }
}
