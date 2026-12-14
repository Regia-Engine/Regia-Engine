// SPDX-License-Identifier: MPL-2.0
//! Moving map objects in the front pane (ADR-7853): with an object layer active in the layer
//! tree, a click selects the object under the pointer (or clears the selection), and a drag moves
//! it, snapping to the guides and to smart guides (edge and center alignment with the layer's
//! other objects, equal spacing to its neighbors) unless snapping is off or Alt is held. The
//! alignment lines and spacing hints are drawn while dragging. A drag is one undo entry.
//!
//! Object boxes follow the object's rotation (clockwise about its position, as Tiled turns it):
//! the pane draws the turned box, a click hits it, and snapping uses its bounds. Dragging works on
//! every orientation: the move is taken in level units and turned back into the map's object
//! space ([`moved_position`]), which on an isometric map is the unrotated grid rather than map
//! pixels.

use regia_2d::tilemap::{MapLayer, MapObject, ObjectLayer, ObjectShape, TileMapAsset};
use regia_core::math::{Vec2, Vec3};
use regia_ecs::prelude::*;

use super::guides::{self, Box2, SnapResult};
use super::layers::LayerEditCommand;
use super::{Mode2d, push_command};
use crate::views::ViewCamera;

/// An object drag in progress.
#[derive(Debug, Clone, PartialEq)]
pub struct ObjectDrag {
    /// The object layer.
    pub layer: usize,
    /// The object's id.
    pub id: u32,
    /// The level point the drag started at.
    pub grab: [f32; 2],
    /// The object's file position when the drag started.
    pub start: [f32; 2],
    /// The object layer before the drag (the undo entry's `before`).
    pub before: ObjectLayer,
    /// What the last move snapped to (drawn in the pane).
    pub snap: SnapResult,
}

/// The corners of `object`'s box in level units (+Y up), turned by its rotation: Tiled rotates an
/// object clockwise about its position (the top-left corner; the bottom-left for tile objects).
/// The order is the box's own: for a turn of zero, left-top, right-top, right-bottom,
/// left-bottom (a tile object starts at its bottom-left).
#[must_use]
pub fn object_corners(map: &TileMapAsset, object: &MapObject) -> [[f32; 2]; 4] {
    let [ax, ay] = map.object_world_position(object);
    let [w, h] = object.size;
    // Offsets from the anchor, +Y up.
    let local = match object.shape {
        ObjectShape::Tile(_) => [[0.0, 0.0], [w, 0.0], [w, h], [0.0, h]],
        _ => [[0.0, 0.0], [w, 0.0], [w, -h], [0.0, -h]],
    };
    let (sin, cos) = object.rotation.to_radians().sin_cos();
    // Clockwise on screen is a negative turn in a +Y-up frame.
    local.map(|[x, y]| [ax + x * cos + y * sin, ay - x * sin + y * cos])
}

/// The file position of an object that was at file position `start` after its anchor moved by
/// `delta` level units (+Y up). Level space is map pixels with Y flipped, and the conversion from
/// object space to map pixels is affine, so the moved anchor is converted back with
/// [`regia_2d::tilemap::Orientation::map_pixels_to_object`]: on orthogonal, staggered and
/// hexagonal maps that is the identity, on an isometric map it undoes the grid's projection.
#[must_use]
pub fn moved_position(map: &TileMapAsset, start: [f32; 2], delta: [f32; 2]) -> [f32; 2] {
    let g = map.grid_size();
    let orientation = map.orientation;
    let at = orientation.object_to_map_pixels(g, [f64::from(start[0]), f64::from(start[1])]);
    // Map pixels run +Y down.
    let to = [at[0] + f64::from(delta[0]), at[1] - f64::from(delta[1])];
    let [x, y] = orientation.map_pixels_to_object(g, to);
    [x as f32, y as f32]
}

/// The box of `object` in level units (+Y up from the map's bottom-left corner): the bounds of its
/// turned corners (the box itself when it is not rotated).
#[must_use]
pub fn object_box(map: &TileMapAsset, object: &MapObject) -> Box2 {
    let corners = object_corners(map, object);
    let mut min = corners[0];
    let mut max = corners[0];
    for corner in &corners[1..] {
        for axis in 0..2 {
            min[axis] = min[axis].min(corner[axis]);
            max[axis] = max[axis].max(corner[axis]);
        }
    }
    Box2 { min, max }
}

/// The topmost object of `layer` whose turned box holds `point` (the last drawn wins), within
/// `slack` level units.
#[must_use]
pub fn object_at(map: &TileMapAsset, layer: usize, point: [f32; 2], slack: f32) -> Option<u32> {
    let objects = map.object_layer(layer)?;
    objects.objects.iter().rev().find_map(|o| {
        // Turn the point back about the anchor, then test it against the unturned box.
        let [ax, ay] = map.object_world_position(o);
        let (sin, cos) = o.rotation.to_radians().sin_cos();
        let (dx, dy) = (point[0] - ax, point[1] - ay);
        let local = [dx * cos - dy * sin, dx * sin + dy * cos];
        let [w, h] = o.size;
        let (lo, hi) = match o.shape {
            ObjectShape::Tile(_) => ([0.0, 0.0], [w, h]),
            _ => ([0.0, -h], [w, 0.0]),
        };
        let inside = (0..2).all(|a| local[a] >= lo[a] - slack && local[a] <= hi[a] + slack);
        inside.then_some(o.id)
    })
}

impl Mode2d {
    /// Starts dragging object `id` of the active object layer from level point `grab`.
    pub fn begin_object_drag(&mut self, id: u32, grab: [f32; 2]) -> bool {
        let (Some(layer), Some(doc)) = (self.object_layer, self.doc.as_ref()) else {
            return false;
        };
        let Some(before) = doc.map.object_layer(layer).cloned() else {
            return false;
        };
        let Some(object) = before.objects.iter().find(|o| o.id == id) else {
            return false;
        };
        self.selected_object = Some(id);
        self.object_drag = Some(ObjectDrag {
            layer,
            id,
            grab,
            start: object.position,
            before,
            snap: SnapResult::default(),
        });
        true
    }

    /// Moves the dragged object so the grab point follows `to` (level units), snapped within
    /// `tolerance` level units unless `free`.
    pub fn drag_object_to(&mut self, to: [f32; 2], tolerance: f32, free: bool) {
        let Some(drag) = self.object_drag.as_mut() else {
            return;
        };
        let Some(doc) = self.doc.as_mut() else { return };
        let map = &doc.map;
        let Some(object) = drag.before.objects.iter().find(|o| o.id == drag.id) else {
            return;
        };
        let delta = [to[0] - drag.grab[0], to[1] - drag.grab[1]];
        let moved = object_box(map, object).offset(delta);
        let others: Vec<Box2> = drag
            .before
            .objects
            .iter()
            .filter(|o| o.id != drag.id)
            .map(|o| object_box(map, o))
            .collect();
        drag.snap = if free || !self.guides.snap {
            SnapResult::default()
        } else {
            guides::snap_move(moved, &others, &self.guides.guides, tolerance)
        };
        let d = [delta[0] + drag.snap.offset[0], delta[1] + drag.snap.offset[1]];
        let position = moved_position(map, drag.start, d);
        if let Some(MapLayer::Objects(layer)) = doc.map.layers.get_mut(drag.layer)
            && let Some(o) = layer.objects.iter_mut().find(|o| o.id == drag.id)
            && o.position != position
        {
            o.position = position;
            doc.dirty = true;
        }
    }

    /// Ends the drag; the undo command when the object moved.
    pub fn end_object_drag(&mut self) -> Option<LayerEditCommand> {
        let drag = self.object_drag.take()?;
        let doc = self.doc.as_ref()?;
        let after = doc.map.object_layer(drag.layer)?.clone();
        (after != drag.before).then(|| LayerEditCommand::Objects {
            path: doc.path.clone(),
            layer: drag.layer,
            before: drag.before,
            after,
        })
    }
}

/// The pane's pointer input while an object layer is active: select, drag with snapping. True
/// when the object layer took the input (no tile tool runs then).
pub(super) fn object_input(
    ui: &egui::Ui,
    world: &mut World,
    mode: &mut Mode2d,
    response: &egui::Response,
    view: &ViewCamera,
    size: Vec2,
) -> bool {
    let Some(layer) = mode.object_layer else {
        return false;
    };
    let primary = egui::PointerButton::Primary;
    let local = |p: egui::Pos2| {
        let l = p - response.rect.left_top();
        Vec2::new(l.x, l.y)
    };
    let units_per_px = view.units_per_pixel(size.y);
    let at =
        |mode: &Mode2d, p: Option<egui::Pos2>| p.map(local).and_then(|p| mode.level_at_pixel(view, p, size));
    if mode.object_drag.is_none() && (response.drag_started_by(primary) || response.clicked_by(primary)) {
        let press = at(mode, ui.input(|i| i.pointer.press_origin()));
        let hit = press.and_then(|p| {
            mode.doc
                .as_ref()
                .and_then(|d| object_at(&d.map, layer, p, units_per_px * 2.0))
        });
        match (hit, press) {
            (Some(id), Some(grab)) if response.drag_started_by(primary) => {
                mode.begin_object_drag(id, grab);
            }
            (Some(id), _) => mode.selected_object = Some(id),
            (None, _) => mode.selected_object = None,
        }
    }
    if mode.object_drag.is_some() {
        let free = ui.input(|i| i.modifiers.alt);
        if let Some(to) = at(
            mode,
            response
                .hover_pos()
                .or_else(|| ui.input(|i| i.pointer.latest_pos())),
        ) {
            mode.drag_object_to(to, units_per_px * guides::SNAP_PX, free);
        }
        if (response.drag_stopped_by(primary) || !ui.input(|i| i.pointer.primary_down()))
            && let Some(command) = mode.end_object_drag()
        {
            push_command(world, Box::new(command));
        }
    }
    true
}

/// Paints the active object layer's boxes (the selected one in the selection color) and, while
/// dragging, the smart-guide lines and spacing hints, in theme colors.
pub(super) fn paint_objects(
    painter: &egui::Painter,
    rect: egui::Rect,
    mode: &Mode2d,
    view: &ViewCamera,
    size: Vec2,
    tokens: &crate::theme::ThemeTokens,
) {
    let (Some(layer), Some(doc)) = (mode.object_layer, mode.doc.as_ref()) else {
        return;
    };
    let Some(objects) = doc.map.object_layer(layer) else {
        return;
    };
    let px = |p: [f32; 2]| {
        view.project(mode.origin + Vec3::new(p[0], p[1], 0.0), size)
            .map(|v| rect.min + egui::vec2(v.x, v.y))
    };
    for object in &objects.objects {
        let selected = mode.selected_object == Some(object.id);
        let color = if selected {
            tokens.overlay.selection_outline
        } else {
            tokens.overlay.bounds
        };
        let stroke = egui::Stroke::new(if selected { 2.0 } else { 1.0 }, color);
        if object.rotation == 0.0 {
            let b = object_box(&doc.map, object);
            let (Some(a), Some(c)) = (px([b.min[0], b.max[1]]), px([b.max[0], b.min[1]])) else {
                continue;
            };
            painter.rect_stroke(
                egui::Rect::from_two_pos(a, c),
                0.0,
                stroke,
                egui::StrokeKind::Middle,
            );
        } else {
            let corners: Vec<egui::Pos2> = object_corners(&doc.map, object)
                .into_iter()
                .filter_map(px)
                .collect();
            if corners.len() == 4 {
                painter.add(egui::Shape::closed_line(corners, stroke));
            }
        }
    }
    if let Some(drag) = &mode.object_drag {
        let line = egui::Stroke::new(1.0, tokens.overlay.gizmo_ring);
        let hint = egui::Stroke::new(1.0, tokens.overlay.grid_major);
        for (lines, stroke) in [(&drag.snap.lines, line), (&drag.snap.spacing, hint)] {
            for l in lines {
                if let (Some(a), Some(b)) = (px(l.a), px(l.b)) {
                    painter.line_segment([a, b], stroke);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::map;
    use super::*;

    fn rotated(rotation: f32, shape: ObjectShape) -> TileMapAsset {
        let mut map = map();
        if let Some(MapLayer::Objects(layer)) = map.layers.get_mut(0) {
            layer.objects.push(MapObject {
                id: 5,
                name: String::new(),
                class: String::new(),
                position: [48.0, 32.0],
                size: [32.0, 8.0],
                rotation,
                shape,
                properties: Default::default(),
            });
        }
        map
    }

    /// KI-WD-052: an object's box follows its rotation (clockwise about its position): a click
    /// inside the turned box hits it and one in the old, unturned place does not.
    #[test]
    fn a_rotated_object_is_hit_where_it_is_drawn() {
        // The 6 x 4 map of 16 px tiles is 96 x 64 px; the object's anchor is level (48, 32).
        let plain = rotated(0.0, ObjectShape::Rect);
        assert_eq!(object_at(&plain, 0, [64.0, 28.0], 0.0), Some(5));
        assert_eq!(object_at(&plain, 0, [44.0, 16.0], 0.0), None);
        // 90 degrees clockwise: the 32 x 8 box hangs below the anchor, x 40..48, level y 0..32.
        let turned = rotated(90.0, ObjectShape::Rect);
        assert_eq!(
            object_at(&turned, 0, [44.0, 16.0], 0.0),
            Some(5),
            "in the turned box"
        );
        assert_eq!(
            object_at(&turned, 0, [64.0, 28.0], 0.0),
            None,
            "not in the old place"
        );
        let object = &turned.object_layer(0).expect("layer").objects[0];
        let b = object_box(&turned, object);
        for (got, want) in b.min.iter().chain(&b.max).zip([40.0, 0.0, 48.0, 32.0]) {
            assert!((got - want).abs() < 1e-3, "{b:?}");
        }
        // A tile object anchors at its bottom-left: 90 degrees clockwise swings it to the right.
        let tile = rotated(90.0, ObjectShape::Tile(1));
        let object = &tile.object_layer(0).expect("layer").objects[0];
        let b = object_box(&tile, object);
        for (got, want) in b.min.iter().chain(&b.max).zip([48.0, 0.0, 56.0, 32.0]) {
            assert!((got - want).abs() < 1e-3, "{b:?}");
        }
        assert_eq!(object_at(&tile, 0, [52.0, 16.0], 0.0), Some(5));
    }

    /// KI-WD-052: an object drags on an isometric map. The grab point follows the pointer in level
    /// units, the file position is written back in the map's object space (the unrotated grid),
    /// and the drag is one undo entry; orthogonal, staggered and hexagonal drags write the plain pixel offset.
    #[test]
    fn an_object_drags_on_an_isometric_map() {
        for (orientation, want) in [
            (regia_2d::tilemap::Orientation::Isometric, None),
            (regia_2d::tilemap::Orientation::Orthogonal, Some([58.0, 38.0])),
            (
                regia_2d::tilemap::Orientation::Staggered {
                    axis: regia_2d::tilemap::StaggerAxis::X,
                    index: regia_2d::tilemap::StaggerIndex::Even,
                },
                Some([58.0, 38.0]),
            ),
            (
                regia_2d::tilemap::Orientation::Staggered {
                    axis: regia_2d::tilemap::StaggerAxis::Y,
                    index: regia_2d::tilemap::StaggerIndex::Odd,
                },
                Some([58.0, 38.0]),
            ),
            (
                regia_2d::tilemap::Orientation::Hexagonal {
                    axis: regia_2d::tilemap::StaggerAxis::X,
                    index: regia_2d::tilemap::StaggerIndex::Even,
                    side_length: 8,
                },
                Some([58.0, 38.0]),
            ),
            (
                regia_2d::tilemap::Orientation::Hexagonal {
                    axis: regia_2d::tilemap::StaggerAxis::Y,
                    index: regia_2d::tilemap::StaggerIndex::Odd,
                    side_length: 8,
                },
                Some([58.0, 38.0]),
            ),
        ] {
            let mut map = rotated(0.0, ObjectShape::Rect);
            map.orientation = orientation;
            let mut mode = Mode2d {
                object_layer: Some(0),
                ..Mode2d::default()
            };
            mode.doc = Some(crate::mode2d::TileDocument {
                path: std::path::PathBuf::from("level.tilemap.ron"),
                map,
                dirty: false,
                images: Vec::new(),
            });
            let anchor = {
                let doc = mode.doc.as_ref().expect("doc");
                let object = &doc.map.object_layer(0).expect("layer").objects[0];
                doc.map.object_world_position(object)
            };
            let grab = [anchor[0] + 2.0, anchor[1] - 2.0];
            assert!(mode.begin_object_drag(5, grab), "{orientation:?}");
            mode.drag_object_to([grab[0] + 10.0, grab[1] - 6.0], 0.0, true);
            let doc = mode.doc.as_ref().expect("doc");
            let object = &doc.map.object_layer(0).expect("layer").objects[0];
            let now = doc.map.object_world_position(object);
            for (got, want) in now.iter().zip([anchor[0] + 10.0, anchor[1] - 6.0]) {
                assert!((got - want).abs() < 1e-3, "{orientation:?}: {now:?}");
            }
            assert!(doc.dirty, "{orientation:?}");
            if let Some(want) = want {
                assert_eq!(object.position, want, "{orientation:?}");
            } else {
                // Isometric object space is not map pixels: the stored position moves by another
                // vector than the one on screen.
                assert_ne!(object.position, [58.0, 38.0], "{orientation:?}");
            }
            assert!(
                mode.end_object_drag().is_some(),
                "{orientation:?}: one undo entry"
            );
        }
    }
}
