// SPDX-License-Identifier: MPL-2.0
//! Which of the four compact tools a built-in method belongs to (ADR-15789).
//!
//! Undo wins when any dot-separated segment is `undo`, starts with `undo_` or ends with
//! `_undo`. A mutating method that is not undo is Act. A read method whose `.` or `_`
//! segment is a measurement word is Query. Everything else is Look. Segment equality is
//! exact, so `pickup` is not `pick`.

use crate::schema::MethodSchema;

/// One of the four tools a small-context model calls.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CompactTool {
    /// Read the scene or a method card. Does not edit.
    Look,
    /// Measure or look up a fact: distance, bounds, a method's tool, the grammar.
    Query,
    /// Change the scene.
    Act,
    /// Reverse a previous change.
    Undo,
}

impl CompactTool {
    /// `look`, `query`, `act` or `undo`.
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::Look => "look",
            Self::Query => "query",
            Self::Act => "act",
            Self::Undo => "undo",
        }
    }
}

/// How many built-in methods fall into each tool.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ToolCensus {
    /// Methods mapped to [`CompactTool::Look`].
    pub look: usize,
    /// Methods mapped to [`CompactTool::Query`].
    pub query: usize,
    /// Methods mapped to [`CompactTool::Act`].
    pub act: usize,
    /// Methods mapped to [`CompactTool::Undo`].
    pub undo: usize,
}

impl ToolCensus {
    /// `look + query + act + undo`.
    #[must_use]
    pub fn methods(self) -> usize {
        self.look + self.query + self.act + self.undo
    }
}

/// The tool for one built-in method row.
#[must_use]
pub fn tool_for_method(method: &MethodSchema) -> CompactTool {
    tool_for_name(method.name, method.mutating)
}

/// The tool for a method name and its mutating bit.
#[must_use]
pub fn tool_for_name(name: &str, mutating: bool) -> CompactTool {
    if name.split('.').any(undo_segment) {
        return CompactTool::Undo;
    }
    if mutating {
        return CompactTool::Act;
    }
    if name.split(['.', '_']).any(query_segment) {
        CompactTool::Query
    } else {
        CompactTool::Look
    }
}

/// Count of every built-in method, one tool each.
#[must_use]
pub fn tool_census() -> ToolCensus {
    let mut census = ToolCensus {
        look: 0,
        query: 0,
        act: 0,
        undo: 0,
    };
    for method in crate::schema::METHODS {
        match tool_for_method(method) {
            CompactTool::Look => census.look += 1,
            CompactTool::Query => census.query += 1,
            CompactTool::Act => census.act += 1,
            CompactTool::Undo => census.undo += 1,
        }
    }
    census
}

fn undo_segment(segment: &str) -> bool {
    segment == "undo" || segment.starts_with("undo_") || segment.ends_with("_undo")
}

fn query_segment(segment: &str) -> bool {
    matches!(
        segment,
        "distance"
            | "clearance"
            | "section"
            | "measure"
            | "overlap"
            | "bounds"
            | "ray"
            | "pick"
            | "query"
            | "intersect"
            | "contact"
            | "nearest"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_builtin_method_maps_to_one_compact_tool() {
        let census = tool_census();
        assert_eq!(census.methods(), crate::schema::METHODS.len());
        assert!(census.undo >= 1);
        assert_eq!(tool_for_name("scene.pick", false), CompactTool::Query);
        assert_eq!(tool_for_name("scene.pickup", false), CompactTool::Look);
        assert_eq!(tool_for_name("scene.spawn", true), CompactTool::Act);
        assert_eq!(
            tool_for_name("terrain.undo_grass_density", true),
            CompactTool::Undo
        );
        assert_eq!(tool_for_name("agent.hello", false), CompactTool::Look);
        assert_eq!(tool_for_name("editor.undo", true), CompactTool::Undo);
    }
}
