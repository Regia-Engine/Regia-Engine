// SPDX-License-Identifier: MPL-2.0
//! Entity outlines the `agent_changes` screenshot overlay draws (spec 146 § 7, ADR-16516).
//!
//! The editor writes this resource from the current turn and earlier session touches. A runtime
//! host that never sets it draws nothing. The bytes are straight RGBA8, the same order as the
//! other screenshot overlay colors.

use regia_app::prelude::*;

/// Current-turn outline color when the editor has not published a theme color yet.
pub const TURN_COLOR: [u8; 4] = [64, 196, 255, 255];
/// Earlier-session outline color: the same hue at a lower alpha.
pub const EARLIER_COLOR: [u8; 4] = [64, 196, 255, 96];

/// Entities the `agent_changes` overlay outlines, plus the colors to draw them with.
#[derive(Resource, Debug, Clone, PartialEq, Eq)]
pub struct AgentChangeOutline {
    /// Entities touched by the current turn. Drawn with [`Self::turn_color`].
    pub turn: Vec<u64>,
    /// Entities touched by an earlier turn of the same session. Drawn with [`Self::earlier_color`].
    pub earlier: Vec<u64>,
    /// When false, the overlay draws no segments even if the lists are non-empty.
    pub enabled: bool,
    /// Straight RGBA8 of the current-turn outline.
    pub turn_color: [u8; 4],
    /// Straight RGBA8 of the earlier-session outline.
    pub earlier_color: [u8; 4],
}

impl Default for AgentChangeOutline {
    fn default() -> Self {
        Self {
            turn: Vec::new(),
            earlier: Vec::new(),
            enabled: false,
            turn_color: TURN_COLOR,
            earlier_color: EARLIER_COLOR,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use regia_core::math::{Affine3A, Vec3};
    use regia_scene::GlobalTransform;
    // The dispatcher links its own build of this module, so its types are the ones to name.
    use regia_agent::internals::agent_outline::AgentChangeOutline;

    #[test]
    fn disabled_outline_draws_nothing_and_an_enabled_entity_draws_a_box() {
        let mut world = World::new();
        let entity = world
            .spawn(GlobalTransform(Affine3A::from_translation(Vec3::new(
                2.0, 1.0, 0.0,
            ))))
            .id();
        world.insert_resource(AgentChangeOutline {
            turn: vec![entity.to_bits()],
            earlier: Vec::new(),
            enabled: false,
            ..AgentChangeOutline::default()
        });
        assert!(crate::seeing_overlays::segments_for(&world, &["agent_changes"]).is_empty());
        world.resource_mut::<AgentChangeOutline>().enabled = true;
        let segments = crate::seeing_overlays::segments_for(&world, &["agent_changes"]);
        assert_eq!(segments.len(), 12, "a wire box has 12 edges");
        assert!(segments.iter().all(|segment| segment.color == TURN_COLOR));
    }
}
