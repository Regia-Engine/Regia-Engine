// SPDX-License-Identifier: MPL-2.0
//! Geometry-node authoring through graph_kit, the agent protocol and the global undo stack.

mod agent;
mod panel;

use crate::command::{EditorCommand, UndoStack};
use regia_ecs::prelude::*;
use regia_gen::geometry_graph::{Evaluation, Evaluator, Graph, GraphError, NodeOp};

pub(crate) use agent::methods;
pub use panel::panel;

/// Current geometry graph document and its runtime evaluator.
#[derive(Resource, Default)]
pub struct GeometryNodesEditor {
    /// Current document; absent before Create or Load.
    pub document: Option<Graph>,
    /// Monotonic document revision for canvas rebuilding.
    pub revision: u64,
    /// Whether the Geometry tab is selected in the Procedural Graph panel.
    pub active: bool,
    evaluator: Evaluator,
    /// Most recent successful evaluation, retained through canvas-only layout edits.
    pub result: Option<Evaluation>,
}

struct GraphEdit {
    before: Option<Graph>,
    after: Option<Graph>,
}
fn same_operator(a: &NodeOp, b: &NodeOp) -> bool {
    // Canonical encoding preserves signed zero, which changes runtime content hashes.
    a == b
        && matches!(
            (serde_json::to_vec(a), serde_json::to_vec(b)),
            (Ok(a), Ok(b)) if a == b
        )
}
impl GraphEdit {
    fn write(world: &mut World, document: Option<Graph>) {
        let mut state = world.get_resource_or_insert_with(GeometryNodesEditor::default);
        let layout_only = state
            .document
            .as_ref()
            .zip(document.as_ref())
            .is_some_and(|(a, b)| {
                a.version == b.version
                    && a.output == b.output
                    && a.nodes.len() == b.nodes.len()
                    && a.nodes.iter().all(|(id, node)| {
                        b.nodes.get(id).is_some_and(|other| {
                            same_operator(&node.op, &other.op) && node.inputs == other.inputs
                        })
                    })
            });
        state.document = document;
        state.revision = state.revision.wrapping_add(1);
        if !layout_only {
            state.result = None;
        }
        state.active = true;
    }
}
impl EditorCommand for GraphEdit {
    fn apply(&mut self, world: &mut World) {
        Self::write(world, self.after.clone());
    }
    fn revert(&mut self, world: &mut World) {
        Self::write(world, self.before.clone());
    }
    fn merge(&mut self, _next: &dyn EditorCommand) -> bool {
        false
    }
    fn changes_level_state(&self) -> bool {
        false
    }
    fn description(&self) -> String {
        "Edit geometry graph".into()
    }
}

/// Replace the current graph transactionally as one global undo entry.
pub fn replace(world: &mut World, graph: Graph) -> Result<(), GraphError> {
    graph.validate_authoring()?;
    // The encoded bound also limits the retained undo snapshots.
    let encoded = graph.to_json()?;
    let before = world
        .get_resource::<GeometryNodesEditor>()
        .and_then(|s| s.document.clone());
    if before.as_ref().is_some_and(|previous| {
        serde_json::to_string_pretty(previous).is_ok_and(|previous| previous == encoded)
    }) {
        return Ok(());
    }
    let mut command = GraphEdit {
        before,
        after: Some(graph),
    };
    command.apply(world);
    let mut stack = world.get_resource_or_insert_with(UndoStack::new);
    stack.seal();
    stack.push(Box::new(command));
    stack.seal();
    Ok(())
}

/// Evaluate the open document using its persistent cache and publish the result for the panel.
pub fn evaluate(world: &mut World) -> Result<Evaluation, GraphError> {
    let mut state = world.get_resource_or_insert_with(GeometryNodesEditor::default);
    let graph = state
        .document
        .clone()
        .ok_or_else(|| GraphError::Invalid("no geometry graph is open".into()))?;
    let result = state.evaluator.evaluate(&graph)?;
    state.result = Some(result.clone());
    Ok(result)
}

/// Select placement or geometry authoring within the existing Procedural Graph panel.
/// Returns true when the geometry panel consumed the available area.
pub fn tab(ui: &mut egui::Ui, world: &mut World) -> bool {
    let mut active = world
        .get_resource::<GeometryNodesEditor>()
        .is_some_and(|s| s.active);
    ui.horizontal(|ui| {
        ui.selectable_value(
            &mut active,
            false,
            tr!("ed-geometry-nodes-placement", "Placement"),
        );
        ui.selectable_value(
            &mut active,
            true,
            tr!("ed-geometry-nodes-geometry", "Geometry nodes"),
        );
    });
    if active
        != world
            .get_resource::<GeometryNodesEditor>()
            .is_some_and(|s| s.active)
    {
        world
            .get_resource_or_insert_with(GeometryNodesEditor::default)
            .active = active;
    }
    if active {
        panel(ui, world);
    }
    active
}
