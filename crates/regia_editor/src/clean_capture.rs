// SPDX-License-Identifier: MPL-2.0
//! Clean capture (ADR-16768): while a screen recording runs, the editor leaves out what belongs to
//! the person working and not to the picture: stat counters, debug overlays and toasts.
//!
//! The recorder owns the switch. The code that mounts it inserts [`CleanCapture`] with the
//! recorder's flag, and every drawing site asks [`is_on`]. The user's own show flags, toasts and
//! notification history are never changed, so all of it is back on the frame after the recording
//! stops.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use regia_ecs::prelude::{Resource, World, bevy_ecs};

use crate::views::{ShowFlags, ViewportLayout};

/// The switch: `true` while a recording runs. Shared, so the recorder flips it without the world.
#[derive(Resource, Debug, Clone, Default)]
pub struct CleanCapture(pub Arc<AtomicBool>);

/// Whether the editor draws clean now; `false` in a world without the resource.
#[must_use]
pub fn is_on(world: &World) -> bool {
    world
        .get_resource::<CleanCapture>()
        .is_some_and(|clean| clean.0.load(Ordering::Acquire))
}

/// Turns off the statistics and debug overlays of every pane of `layout`, a copy made for one
/// frame, while [`is_on`]. Authoring helpers (grid, icons, bounds, outline, proxies) stay: they
/// are part of the work a recording shows.
pub(crate) fn mask(world: &World, layout: &mut ViewportLayout) {
    if !is_on(world) {
        return;
    }
    for pane in &mut layout.panes {
        pane.display.show = masked(pane.display.show);
    }
}

fn masked(show: ShowFlags) -> ShowFlags {
    ShowFlags {
        stats: false,
        info: false,
        colliders: false,
        colliders_selected: false,
        light_radii: false,
        navigation: false,
        paths: false,
        post_volumes: false,
        fog: false,
        lockstep: false,
        ai_bt: false,
        ai_state_tree: false,
        ai_goap: false,
        ai_squad: false,
        ai_formation: false,
        ai_move_to: false,
        ai_blackboard: false,
        mesh_normals: false,
        mesh_tangents: false,
        mesh_vertices: false,
        mesh_pivots: false,
        ..show
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The flags a clean frame keeps. A new show flag fails this test until it is sorted into
    /// `masked` or into this list.
    const KEPT: [&str; 8] = [
        "grid",
        "origin",
        "icons",
        "bounds",
        "outline",
        "proxies",
        "preview_light",
        "audio",
    ];

    fn all_on() -> ShowFlags {
        let mut show = ShowFlags::default();
        for name in ShowFlags::NAMES {
            *show.flag_mut(name).expect("a named flag") = true;
        }
        show
    }

    #[test]
    fn a_clean_frame_keeps_only_the_authoring_helpers() {
        let mut show = masked(all_on());
        for name in ShowFlags::NAMES {
            let on = *show.flag_mut(name).expect("a named flag");
            assert_eq!(on, KEPT.contains(&name), "{name}");
        }
    }

    #[test]
    fn the_mask_follows_the_switch() {
        let mut world = World::new();
        let mut layout = ViewportLayout::default();
        layout.panes[2].display.show.stats = true;
        mask(&world, &mut layout);
        assert!(layout.panes[2].display.show.stats, "no recorder, no change");

        let clean = CleanCapture::default();
        world.insert_resource(clean.clone());
        mask(&world, &mut layout);
        assert!(layout.panes[2].display.show.stats, "no recording, no change");

        clean.0.store(true, Ordering::Release);
        mask(&world, &mut layout);
        assert!(!layout.panes[2].display.show.stats);
    }
}
