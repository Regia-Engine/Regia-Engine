// SPDX-License-Identifier: MPL-2.0
//! Presence indicators compose existing theme tokens, GUID identity and silhouette masks.

use regia_core::math::{Vec2, Vec3};

use super::*;
use crate::overlays::OverlayShape;

fn color(world: &World, slot: u8) -> egui::Color32 {
    let tokens = &crate::theme::tokens(world).overlay;
    [
        tokens.icon_camera,
        tokens.icon_audio,
        tokens.icon_decal,
        tokens.icon_light,
        tokens.gizmo_x,
        tokens.gizmo_y,
        tokens.gizmo_z,
        tokens.reverb_zone,
    ][usize::from(slot).min(MAX_PARTICIPANTS - 1)]
}

/// Adds named color dots for remote users selecting this entity, and a lock badge in the holder's
/// color while another participant holds an edit lease on it. No local selection is changed.
pub fn outliner_indicator(ui: &mut egui::Ui, world: &World, entity: Entity) {
    for participant in selected_by(world, entity) {
        let label = format!("Selected by {} ({})", participant.name, participant.id);
        let response = ui.label(egui::RichText::new("●").color(color(world, participant.color)));
        let _ = crate::a11y_audit::name(response, egui::WidgetType::Label, &label);
    }
    if let Some(holder) = locked_by(world, entity) {
        let label = tr!(
            "ed-collab-locked-by",
            "Locked by { $name } ({ $id })",
            name = holder.name,
            id = holder.id
        );
        // The lock glyph keeps the badge apart from the selection dots; color alone never
        // carries the meaning, the accessible name does.
        let response = ui.label(egui::RichText::new("🔒").color(color(world, holder.color)));
        let _ = crate::a11y_audit::name(response, egui::WidgetType::Label, &label);
    }
}

/// The Inspector's read-only notice while another participant holds an edit lease on `entity`;
/// `None` when this editor may edit it.
#[must_use]
pub fn inspector_lock_notice(world: &World, entity: Entity) -> Option<String> {
    locked_by(world, entity).map(|holder| {
        tr!(
            "ed-collab-inspector-locked",
            "Locked by { $name } ({ $id }): read-only until the lease ends.",
            name = holder.name,
            id = holder.id
        )
    })
}

/// The remote participant holding this entity, as reported by the host.
pub(super) fn locked_by(world: &World, entity: Entity) -> Option<Participant> {
    let guid = world.get::<EntityGuid>(entity)?;
    let holder = world
        .get_resource::<coedit::CoeditSession>()?
        .leases()
        .0
        .holder(&coedit::leases::LeaseKey::Entity(guid.0))?;
    let session = world.get_resource::<Session>()?;
    if Some(holder) == session.self_id() {
        return None;
    }
    session.participants().into_iter().find(|p| p.id == holder)
}

fn camera_shapes(
    world: &World,
    frame: &crate::render::PaneFrame,
    participants: &[Participant],
) -> Vec<OverlayShape> {
    let mut shapes = vec![];
    let size = Vec2::new(frame.image.width() as f32, frame.image.height() as f32);
    for participant in participants {
        let camera = participant.presence.camera.camera(1.0);
        let eye = camera.eye();
        let forward = camera.forward();
        let right = camera.right();
        let up = right.cross(forward).normalize_or_zero();
        // A fixed one-metre camera marker, independent of the remote orbit distance.
        let center = eye + forward;
        let corners = [
            center - right * 0.5 - up * 0.3,
            center + right * 0.5 - up * 0.3,
            center + right * 0.5 + up * 0.3,
            center - right * 0.5 + up * 0.3,
        ];
        let color = color(world, participant.color);
        let mut line = |a: Vec3, b: Vec3| {
            if let Some((a, b)) = crate::viewport::clip_segment_to_near(
                frame.view.eye,
                frame.view.forward(),
                frame.view.near * 0.5,
                a,
                b,
            ) && let (Some(a), Some(b)) = (frame.view.project(a, size), frame.view.project(b, size))
            {
                shapes.push(OverlayShape::Line {
                    a,
                    b,
                    color,
                    thickness: 0,
                });
            }
        };
        for (i, corner) in corners.iter().enumerate() {
            line(eye, *corner);
            line(*corner, corners[(i + 1) % 4]);
        }
        line(center + up * 0.3, center + up * 0.65);
    }
    shapes
}

/// Paints remote selection silhouettes and camera gizmos before the local selection outline.
/// Called by the shared live/capture outline hook, so game view and Outline visibility apply.
pub fn paint(frame: &mut crate::render::PaneFrame, world: &World) {
    let Some(session) = world.get_resource::<Session>() else {
        return;
    };
    let participants = session.remote_participants();
    if participants.is_empty() {
        return;
    }
    let _span = tracing::info_span!(target: "regia_editor", "collab_indicators").entered();
    if let Some(ids) = &frame.ids {
        // Leased entities first get a soft fill in the holder's color, so the selection
        // outlines below stay on top of it.
        let locks = lock_tints(world, &ids.entities);
        if !locks.is_empty() {
            for (index, pixel) in frame.image.pixels.iter_mut().enumerate() {
                let x = (index % ids.width as usize) as u32;
                let y = (index / ids.width as usize) as u32;
                if let Some((entity, _)) = ids.at(x, y)
                    && let Some(tint) = locks.get(&entity)
                {
                    *pixel = soften(*pixel, *tint);
                }
            }
        }
        let owners: std::collections::HashMap<_, Vec<_>> = ids
            .entities
            .iter()
            .filter_map(|entity| {
                let guid = world.get::<EntityGuid>(*entity)?;
                let colors: Vec<_> = participants
                    .iter()
                    .filter(|p| p.presence.selection.contains(&guid.0))
                    .map(|p| color(world, p.color))
                    .collect();
                (!colors.is_empty()).then_some((*entity, colors))
            })
            .collect();
        // One union mask, regardless of participant count. The outer pixel survives the
        // existing local one-pixel outline; shared selections alternate their owners' colors.
        let mask = if owners.is_empty() {
            Vec::new()
        } else {
            ids.outline_mask(&|entity| owners.contains_key(&entity), 2)
        };
        for (index, (pixel, outline)) in frame.image.pixels.iter_mut().zip(mask).enumerate() {
            if !outline {
                continue;
            }
            let x = (index % ids.width as usize) as i32;
            let y = (index / ids.width as usize) as i32;
            let closest = (-2..=2)
                .flat_map(|dy| (-2..=2).map(move |dx| (dx, dy)))
                .filter_map(|(dx, dy)| {
                    let (entity, _) = ids.at((x + dx) as u32, (y + dy) as u32)?;
                    owners.get(&entity).map(|colors| (dx * dx + dy * dy, colors))
                })
                .min_by_key(|(distance, _)| *distance);
            if let Some((_, colors)) = closest {
                *pixel = colors[(x as usize + y as usize) % colors.len()];
            }
        }
    }
    let shapes = camera_shapes(world, frame, &participants);
    crate::overlays::paint_shapes(&mut frame.image, &shapes);
}

/// The holder's color for each of `entities` another participant leases; empty (and no per-entity
/// lookups) while no other participant holds a lease.
fn lock_tints(world: &World, entities: &[Entity]) -> std::collections::HashMap<Entity, egui::Color32> {
    if !remote_leases(world) {
        return std::collections::HashMap::new();
    }
    entities
        .iter()
        .filter_map(|entity| Some((*entity, color(world, locked_by(world, *entity)?.color))))
        .collect()
}

/// Whether a participant other than this editor holds any edit lease (host or guest).
pub(super) fn remote_leases(world: &World) -> bool {
    let self_id = world.get_resource::<Session>().and_then(Session::self_id);
    world
        .get_resource::<coedit::CoeditSession>()
        .is_some_and(|session| {
            session
                .leases()
                .0
                .iter()
                .any(|(_, lease)| Some(lease.holder) != self_id)
        })
}

/// A quarter of the way from `base` to `tint`, keeping `base`'s alpha: a soft silhouette that
/// leaves the entity's own shading readable.
fn soften(base: egui::Color32, tint: egui::Color32) -> egui::Color32 {
    let mix = |a: u8, b: u8| u8::try_from((u16::from(a) * 3 + u16::from(b)) / 4).unwrap_or(u8::MAX);
    egui::Color32::from_rgba_premultiplied(
        mix(base.r(), tint.r()),
        mix(base.g(), tint.g()),
        mix(base.b(), tint.b()),
        base.a(),
    )
}

pub(crate) fn slot_color(world: &World, slot: u8) -> egui::Color32 {
    color(world, slot)
}

pub(super) fn participant_color(world: &World, participant: &Participant) -> egui::Color32 {
    color(world, participant.color)
}
