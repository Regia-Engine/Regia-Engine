// SPDX-License-Identifier: MPL-2.0
//! Connection identities for animation canvas annotations.

use serde::{Deserialize, Serialize};

use super::model::{GraphModel, NodeId, Scope};

/// A wire between two pose nodes, or to the scope's output.
#[derive(Clone, Debug, Deserialize, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct CanvasWire {
    /// The node producing the pose.
    pub(crate) child: NodeId,
    /// The receiving node. Absent for the canvas output.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) parent: Option<NodeId>,
    /// The receiving input's name. Absent for the canvas output.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) input: Option<String>,
}

impl CanvasWire {
    /// Whether this exact connection still exists on this canvas.
    pub(crate) fn exists(&self, graph: &GraphModel, scope: &Scope) -> bool {
        if graph
            .nodes
            .get(&self.child)
            .is_none_or(|child| &child.scope != scope)
        {
            return false;
        }
        match (self.parent, self.input.as_deref()) {
            (None, None) => graph.scope_output(scope) == Some(self.child),
            (Some(parent), Some(input)) => graph.nodes.get(&parent).is_some_and(|parent| {
                &parent.scope == scope
                    && parent
                        .kind
                        .input_names()
                        .iter()
                        .position(|name| name == input)
                        .and_then(|index| parent.inputs.get(index))
                        .is_some_and(|child| *child == Some(self.child))
            }),
            _ => false,
        }
    }
}
