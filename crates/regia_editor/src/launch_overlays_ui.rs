// SPDX-License-Identifier: MPL-2.0
//! The launch bar's debug overlays (ADR-13225, ADR-13273): which runtime overlays a launched game
//! or a separate-process play session draws (`regia_framework::launch_overlays`): colliders,
//! navigation paths, crowd avoidance and redraw regions.
//!
//! The choice is session view state: a world resource, never saved and never on the undo stack. A
//! launch passes it as the `--debug-overlays` application argument (in the dev-launch payload on
//! Android and iOS); separate-process play sets `REGIA_DEBUG_OVERLAYS` on every child. Agent:
//! `editor.launch { debug_overlays: [...] }` sets the same choice before it launches
//! (`book/agents/editor-launch.md`).

use regia_agent::protocol::{INVALID_PARAMS, RpcError};
use regia_framework::launch_overlays::LaunchOverlay;
use serde_json::Value;

use crate::agent_parity::{
    EditorAction, LAUNCH_OVERLAY_AVOIDANCE, LAUNCH_OVERLAY_COLLIDERS, LAUNCH_OVERLAY_NAV_PATHS,
    LAUNCH_OVERLAY_REDRAW_REGIONS, action_toggle,
};
use crate::engine::ecs::prelude::*;

/// Error codes (`data.code`).
pub mod codes {
    /// `debug_overlays` is not an array of overlay names.
    pub const BAD_OVERLAY: &str = "launch_bad_overlay";
}

/// The overlays the next launch or separate-process play session asks the game to draw.
#[derive(Resource, Clone, Debug, Default, PartialEq, Eq)]
pub struct LaunchDebugOverlays {
    /// The chosen overlays, sorted, no repeats.
    pub overlays: Vec<LaunchOverlay>,
}

impl LaunchDebugOverlays {
    /// Turns `overlay` on or off.
    pub fn set(&mut self, overlay: LaunchOverlay, on: bool) {
        self.overlays.retain(|o| *o != overlay);
        if on {
            self.overlays.push(overlay);
            self.overlays.sort_unstable();
        }
    }

    /// Whether `overlay` is chosen.
    #[must_use]
    pub fn contains(&self, overlay: LaunchOverlay) -> bool {
        self.overlays.contains(&overlay)
    }
}

/// The overlays chosen now (none without the resource).
#[must_use]
pub fn selected(world: &World) -> Vec<LaunchOverlay> {
    world
        .get_resource::<LaunchDebugOverlays>()
        .map(|o| o.overlays.clone())
        .unwrap_or_default()
}

/// The launch bar action of `overlay`.
#[must_use]
pub fn action(overlay: LaunchOverlay) -> &'static EditorAction {
    match overlay {
        LaunchOverlay::Colliders => &LAUNCH_OVERLAY_COLLIDERS,
        LaunchOverlay::NavPaths => &LAUNCH_OVERLAY_NAV_PATHS,
        LaunchOverlay::Avoidance => &LAUNCH_OVERLAY_AVOIDANCE,
        LaunchOverlay::RedrawRegions => &LAUNCH_OVERLAY_REDRAW_REGIONS,
    }
}

/// Reads the `debug_overlays` parameter: absent leaves the choice alone; an array of names
/// replaces it (an empty array clears it).
///
/// # Errors
///
/// `invalid_params` with code [`codes::BAD_OVERLAY`] when the value is not an array of known names.
pub fn apply_param(world: &mut World, params: &Value) -> Result<(), RpcError> {
    let Some(value) = params.get("debug_overlays") else {
        return Ok(());
    };
    let bad = |message: String| {
        RpcError::new(
            INVALID_PARAMS,
            codes::BAD_OVERLAY,
            message,
            "pass an array of \"colliders\", \"nav_paths\", \"avoidance\" and \"redraw_regions\"",
        )
    };
    let Value::Array(names) = value else {
        return Err(bad("debug_overlays must be an array of overlay names".into()));
    };
    let mut chosen = LaunchDebugOverlays::default();
    for name in names {
        let overlay = name
            .as_str()
            .and_then(LaunchOverlay::from_name)
            .ok_or_else(|| bad(format!("unknown debug overlay {name}")))?;
        chosen.set(overlay, true);
    }
    world.insert_resource(chosen);
    Ok(())
}

/// The overlay toggles of the launch bar: one per overlay, keyboard-reachable, named by its label.
pub fn toggles(ui: &mut egui::Ui, world: &mut World) {
    ui.label(tr!("ed-launch-overlays-ui-label", "Overlays:"));
    let mut chosen = world
        .get_resource::<LaunchDebugOverlays>()
        .cloned()
        .unwrap_or_default();
    let mut changed = false;
    for overlay in LaunchOverlay::ALL {
        let mut on = chosen.contains(overlay);
        let response = action_toggle(ui, action(overlay), &mut on).on_hover_text(match overlay {
            LaunchOverlay::Colliders => tr!(
                "ed-launch-overlays-ui-colliders-hint",
                "The launched game draws collider outlines"
            ),
            LaunchOverlay::NavPaths => tr!(
                "ed-launch-overlays-ui-nav-paths-hint",
                "The launched game draws each agent's remaining path"
            ),
            LaunchOverlay::Avoidance => tr!(
                "ed-launch-overlays-ui-avoidance-hint",
                "The launched game draws crowd agents' radius, velocity and desired velocity"
            ),
            LaunchOverlay::RedrawRegions => tr!(
                "ed-launch-overlays-ui-redraw-regions-hint",
                "The launched game outlines the UI regions it redraws"
            ),
        });
        if response.changed() {
            chosen.set(overlay, on);
            changed = true;
        }
    }
    if changed {
        world.insert_resource(chosen);
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::canvas_keys::test_input::{frame, key, tab_to};

    #[test]
    fn the_param_replaces_the_choice_and_refuses_unknown_names() {
        let mut world = World::new();
        apply_param(&mut world, &json!({})).expect("absent");
        assert!(selected(&world).is_empty());
        apply_param(
            &mut world,
            &json!({ "debug_overlays": ["avoidance", "colliders", "avoidance"] }),
        )
        .expect("known");
        assert_eq!(
            selected(&world),
            vec![LaunchOverlay::Colliders, LaunchOverlay::Avoidance]
        );
        for bad in [
            json!({ "debug_overlays": ["redraw"] }),
            json!({ "debug_overlays": "colliders" }),
        ] {
            let err = apply_param(&mut world, &bad).expect_err("refused");
            assert_eq!(
                err.data
                    .as_ref()
                    .and_then(|d| d.get("code"))
                    .and_then(Value::as_str),
                Some(codes::BAD_OVERLAY),
                "{err:?}"
            );
        }
        // A refusal keeps the earlier choice.
        assert_eq!(selected(&world).len(), 2);
        apply_param(&mut world, &json!({ "debug_overlays": [] })).expect("clears");
        assert!(selected(&world).is_empty());
    }

    /// PIE-12 keyboard path: Tab reaches the Nav paths toggle and Space turns it on.
    #[test]
    fn the_toggles_are_keyboard_reachable() {
        let ctx = egui::Context::default();
        let size = [640.0, 120.0];
        let mut world = World::new();
        let mut draw = |ui: &mut egui::Ui| {
            ui.horizontal(|ui| toggles(ui, &mut world));
        };
        tab_to(&ctx, size, "Nav paths", false, 6, &mut draw);
        frame(
            &ctx,
            size,
            vec![key(egui::Key::Space, egui::Modifiers::NONE)],
            &mut draw,
        );
        drop(draw);
        assert_eq!(selected(&world), vec![LaunchOverlay::NavPaths]);
    }
}
