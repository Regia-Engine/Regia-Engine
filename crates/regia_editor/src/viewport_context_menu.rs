// SPDX-License-Identifier: MPL-2.0
//! The viewport pane's context menu (ADR-13225). A right-click on a pane (a click, not the
//! secondary drag that flies the camera), or Shift+F10 while the pane has keyboard focus, opens it.
//! The surface under the click (the pane center from the keyboard) is cast once when the menu opens
//! and kept in egui temp data while the menu is open: view state, never on the undo stack.
//!
//! Entries:
//!
//! - **Play from here**: a play session whose player starts on that surface point
//!   ([`PlayStart::Point`]): a play-only player start like the editor camera option's, facing the
//!   editor camera's heading. It never changes the Play dropdown's choice. Greyed out with a reason
//!   when no surface is under the click or a session already runs. Agent:
//!   `editor.play { start: "point", point }` or `{ start: "point", x, y }` (`book/agents/pie-modes.md`).

use regia_core::math::{Vec2, Vec3};

use crate::agent_parity::{VIEW_PLAY_FROM_HERE, action_enabled};
use crate::engine::ecs::prelude::*;
use crate::pie::{PieRequest, PieRequests, PieStatus, PlayOptions};
use crate::pie_controls::{PlayStart, StartPoint};
use crate::views::ViewCamera;

/// Where the pane's menu was opened: the pane pixel cast into the level, in the `render_size`
/// buffer the pane draws.
#[derive(Clone, Copy)]
pub struct PaneHit<'a> {
    /// The pane's view.
    pub view: &'a ViewCamera,
    /// The pane's render buffer size, pixels.
    pub render_size: Vec2,
    /// Maps a pane-local point offset to a buffer pixel.
    pub to_pixel: &'a dyn Fn(egui::Vec2) -> Vec2,
}

/// The surface point under the buffer pixel `pixel` of a pane seen through `view`
/// ([`crate::surface_tools::surface_at`]: terrain, then drawn meshes). `None` over empty space.
#[must_use]
pub fn surface_point(world: &World, view: &ViewCamera, render_size: Vec2, pixel: Vec2) -> Option<Vec3> {
    crate::surface_tools::surface_at(world, view, render_size, pixel, &[]).map(|hit| hit.position)
}

/// Queues a play session that starts on `point` (Play from here). Answers whether it was queued:
/// not when a session already runs or the point is not finite.
pub fn play_from_here(world: &mut World, point: Vec3) -> bool {
    let playing = world
        .get_resource::<PieStatus>()
        .is_some_and(|status| status.mode.is_some());
    let Some(point) = StartPoint::new(point).filter(|_| !playing) else {
        return false;
    };
    world
        .get_resource_or_insert_with::<PieRequests>(Default::default)
        .push(PieRequest::PlayWith(PlayOptions {
            start: Some(PlayStart::Point(point)),
            ..PlayOptions::default()
        }));
    true
}

/// The egui temp-data id of the point the open menu of `response`'s pane acts on.
fn point_id(response: &egui::Response) -> egui::Id {
    response.id.with("viewport-context-point")
}

/// Opens and draws the context menu of one pane. `enabled` is false while the pane does not take
/// the menu (a possessed play view, kit painting): a right-click then opens nothing.
pub fn pane_menu(world: &mut World, response: &egui::Response, hit: &PaneHit<'_>, enabled: bool) {
    if !enabled {
        return;
    }
    let ctx = &response.ctx;
    let by_key =
        response.has_focus() && ctx.input_mut(|i| i.consume_key(egui::Modifiers::SHIFT, egui::Key::F10));
    let at = if by_key {
        Some(response.rect.center())
    } else if response.secondary_clicked() {
        response.interact_pointer_pos()
    } else {
        None
    };
    if let Some(at) = at {
        let _span = tracing::info_span!(target: "regia_editor", "viewport_context_menu_cast").entered();
        let pixel = (hit.to_pixel)(at - response.rect.left_top());
        let point = surface_point(world, hit.view, hit.render_size, pixel).map(|p| p.to_array());
        ctx.data_mut(|d| d.insert_temp(point_id(response), point));
    }
    let point = ctx
        .data(|d| d.get_temp::<Option<[f32; 3]>>(point_id(response)))
        .flatten()
        .map(Vec3::from_array);
    crate::inspector::reflect_ui::context_menu_with_key(response, by_key, |ui| {
        menu_entries(ui, world, point);
    });
}

/// The menu's entries for the cast `point`.
fn menu_entries(ui: &mut egui::Ui, world: &mut World, point: Option<Vec3>) {
    let playing = world
        .get_resource::<PieStatus>()
        .is_some_and(|status| status.mode.is_some());
    let entry = action_enabled(ui, point.is_some() && !playing, &VIEW_PLAY_FROM_HERE, None);
    let entry = if playing {
        entry.on_disabled_hover_text(tr!(
            "ed-viewport-context-menu-stop-the-running-session-first",
            "Stop the running play session first"
        ))
    } else if point.is_none() {
        entry.on_disabled_hover_text(tr!(
            "ed-viewport-context-menu-no-surface-under-the-click",
            "No surface under the click to start on"
        ))
    } else {
        entry.on_hover_text(tr!(
            "ed-viewport-context-menu-play-with-the-player-on-this",
            "Play with the player starting on this surface (this session only)"
        ))
    };
    if entry.clicked()
        && let Some(point) = point
    {
        play_from_here(world, point);
        ui.close();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::sync::Arc;

    use regia_render::{CpuMesh, LabMaterial, MeshRenderer};
    use regia_scene::prelude::{GlobalTransform, Transform};

    use crate::canvas_keys::test_input::{frame, key, labels_of, tab_to};
    use crate::viewport::EditorCamera;

    /// A 100 m ground slab whose top face is y = 0.
    fn ground(world: &mut World) {
        let (vertices, indices) = regia_render::box_mesh([50.0, 0.5, 50.0]);
        let transform = Transform::from_translation(Vec3::new(0.0, -0.5, 0.0));
        world.spawn((
            transform,
            GlobalTransform(transform.compute_affine()),
            MeshRenderer::new(
                Arc::new(CpuMesh { vertices, indices }),
                Arc::new(LabMaterial::default()),
            ),
        ));
    }

    fn queued(world: &World) -> Vec<PieRequest> {
        world
            .get_resource::<PieRequests>()
            .map(|r| r.queue.clone())
            .unwrap_or_default()
    }

    #[test]
    fn play_from_here_queues_a_point_start_unless_playing() {
        let mut world = World::new();
        assert!(play_from_here(&mut world, Vec3::new(1.0, 0.0, 2.0)));
        let point = StartPoint::new(Vec3::new(1.0, 0.0, 2.0)).expect("finite");
        assert_eq!(
            queued(&world),
            vec![PieRequest::PlayWith(PlayOptions {
                start: Some(PlayStart::Point(point)),
                ..PlayOptions::default()
            })]
        );
        assert!(!play_from_here(&mut world, Vec3::splat(f32::NAN)));
        world.insert_resource(PieStatus {
            mode: Some(crate::pie::PlayMode::Playing),
            ..Default::default()
        });
        assert!(!play_from_here(&mut world, Vec3::ZERO), "a session already runs");
        assert_eq!(queued(&world).len(), 1);
    }

    /// PIE-05 keyboard path: Tab reaches the pane, Shift+F10 opens its menu on the surface under
    /// the pane center, and Enter on "Play from here" queues a session starting there.
    #[test]
    fn the_pane_menu_plays_from_the_surface_under_the_keyboard_point() {
        let ctx = egui::Context::default();
        let size = [640.0, 480.0];
        let mut world = World::new();
        ground(&mut world);
        let camera = EditorCamera::default();
        let view = ViewCamera::of(crate::views::ViewKind::Perspective, &camera);
        let render_size = Vec2::new(400.0, 300.0);
        let to_pixel = |local: egui::Vec2| Vec2::new(local.x, local.y);
        let hit = PaneHit {
            view: &view,
            render_size,
            to_pixel: &to_pixel,
        };
        let mut draw = |ui: &mut egui::Ui| {
            let rect = egui::Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(400.0, 300.0));
            let response = ui.interact(rect, egui::Id::new("pane"), egui::Sense::click_and_drag());
            let response =
                crate::a11y_audit::spoken_only(response, egui::WidgetType::Panel, "Viewport pane 1");
            pane_menu(&mut world, &response, &hit, true);
        };
        tab_to(&ctx, size, "Viewport pane 1", false, 4, &mut draw);
        frame(
            &ctx,
            size,
            vec![key(egui::Key::F10, egui::Modifiers::SHIFT)],
            &mut draw,
        );
        let update = frame(&ctx, size, vec![], &mut draw);
        let buttons = labels_of(&update, egui::accesskit::Role::Button);
        assert!(buttons.iter().any(|b| b == "Play from here"), "{buttons:?}");
        tab_to(&ctx, size, "Play from here", false, 4, &mut draw);
        frame(
            &ctx,
            size,
            vec![key(egui::Key::Enter, egui::Modifiers::NONE)],
            &mut draw,
        );
        drop(draw);
        let queue = queued(&world);
        let [PieRequest::PlayWith(options)] = queue.as_slice() else {
            panic!("one play request: {queue:?}");
        };
        let Some(PlayStart::Point(point)) = options.start else {
            panic!("a point start: {options:?}");
        };
        // The pane center looks at the camera target, which sits on the ground.
        let want = surface_point(&world, &view, render_size, render_size * 0.5).expect("ground");
        assert!(
            (point.get() - want).length() < 1e-4,
            "{:?} vs {want:?}",
            point.get()
        );
        assert!(point.get().y.abs() < 1e-3, "on the ground: {:?}", point.get());
    }

    /// Over empty space the entry is greyed out and a click queues nothing.
    #[test]
    fn the_pane_menu_greys_out_play_from_here_over_empty_space() {
        let mut world = World::new();
        let ctx = egui::Context::default();
        let size = [640.0, 480.0];
        let mut draw = |ui: &mut egui::Ui| menu_entries(ui, &mut world, None);
        let update = frame(&ctx, size, vec![], &mut draw);
        drop(draw);
        let disabled = update
            .nodes
            .iter()
            .any(|(_, node)| node.label() == Some("Play from here") && node.is_disabled());
        assert!(disabled, "greyed out");
        assert!(queued(&world).is_empty());
    }
}
