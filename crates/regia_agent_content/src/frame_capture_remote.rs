// SPDX-License-Identifier: MPL-2.0
//! `render.capture_frame` (ADR-15242): a bounded summary of this process's frame.
//!
//! The reply is pass names, a draw count, and a size. It does not copy a GPU image and it does
//! not replay draws. A host that has prepared [`PreparedFrameSummary`] supplies the numbers;
//! otherwise every field is empty or zero.

use regia_app::prelude::*;
use serde_json::{Value, json};

use crate::protocol::RpcError;

/// Numbers a host prepared for `capture_frame`. Absent means an empty summary.
#[derive(Resource, Clone, Debug, Default)]
pub struct PreparedFrameSummary {
    /// Pass names in draw order.
    pub passes: Vec<String>,
    /// Draw count across those passes.
    pub draws: u32,
    /// Frame width in pixels.
    pub width: u32,
    /// Frame height in pixels.
    pub height: u32,
}

/// `render.capture_frame`: the prepared summary, or zeros when none was stored.
#[doc(hidden)]
pub fn capture_frame(world: &World, _params: &Value) -> Result<Value, RpcError> {
    let summary = world.get_resource::<PreparedFrameSummary>();
    Ok(json!({
        "passes": summary.map(|row| row.passes.clone()).unwrap_or_default(),
        "draws": summary.map(|row| row.draws).unwrap_or(0),
        "width": summary.map(|row| row.width).unwrap_or(0),
        "height": summary.map(|row| row.height).unwrap_or(0),
        "source": "process",
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn capture_frame_returns_zeros_without_a_summary_and_the_prepared_numbers() {
        let world = World::new();
        let value = capture_frame(&world, &json!({})).expect("empty summary");
        assert_eq!(value["source"], "process");
        assert_eq!(value["draws"], 0);
        assert_eq!(value["width"], 0);
        assert_eq!(value["height"], 0);
        assert_eq!(value["passes"].as_array().map(Vec::len), Some(0));

        let mut world = World::new();
        world.insert_resource(PreparedFrameSummary {
            passes: vec!["color".into()],
            draws: 3,
            width: 16,
            height: 8,
        });
        let value = capture_frame(&world, &json!({})).expect("prepared summary");
        assert_eq!(value["draws"], 3);
        assert_eq!(value["width"], 16);
        assert_eq!(value["height"], 8);
        assert_eq!(value["passes"][0], "color");
        assert_eq!(value["source"], "process");
    }
}
