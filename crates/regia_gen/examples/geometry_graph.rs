// SPDX-License-Identifier: MPL-2.0
//! Headless twelve-node terrain-and-rock sample, including dirty-cache diagnostics.

use regia_gen::geometry_graph::{Evaluator, Graph, NodeOp};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut graph = Graph::scattered_rocks();
    if std::env::args().any(|arg| arg == "--asset") {
        println!("{}", graph.to_json()?);
        return Ok(());
    }
    let mut evaluator = Evaluator::default();
    for label in ["initial", "cached", "changed"] {
        if label == "changed"
            && let Some(node) = graph.nodes.get_mut(&7)
            && let NodeOp::Transform { scale, .. } = &mut node.op
        {
            *scale = [0.4, 0.5, 0.6];
        }
        let result = evaluator.evaluate(&graph)?;
        let counts = result
            .mesh()
            .map(|mesh| (mesh.positions.len(), mesh.triangles.len()));
        println!(
            "{label}: hash={} mesh={counts:?} executed={:?} cached={:?}",
            result.hash, result.executed, result.cached
        );
    }
    Ok(())
}
