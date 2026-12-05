// SPDX-License-Identifier: MPL-2.0
//! Per-window 2D draw submissions (ADR-10470).
//!
//! One draw list is not copied onto every window. [`submit_draw2d_for_window`] appends an item to
//! that window's list. A submit that does not name a window goes to the unscoped list
//! ([`submit_draw2d_unscoped`]) and is not copied onto any window: [`draw2d_items_for_window`]
//! never returns it. The caller that draws the primary window and also wants those items reads
//! [`draw2d_unscoped_items`] itself. This module does not choose a primary window.
//!
//! [`Draw2dWindowItem::Triangle`] records that a triangle was submitted. It is not a shader kind:
//! `draw2d.wgsl` is unchanged, and filled-triangle and radial-gradient instance kinds stay where
//! they are. The window loop still calls `OverlayDraw::draw` once per window until it passes a
//! window into `OverlayDraw::draw_for_window` (`surface.rs`, `record_overlay_on` in
//! `render_windows`). This module does not edit that call.

use regia_app::prelude::Entity;

/// Which window a 2D submission belongs to.
///
/// A test builds one with [`Self::from_raw`]. The window loop uses [`Self::from_entity`] on the
/// window entity.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Draw2dWindowId(u64);

impl Draw2dWindowId {
    /// An id that is not an entity. Tests use this.
    #[must_use]
    pub const fn from_raw(raw: u64) -> Self {
        Self(raw)
    }

    /// The window entity's bits (`Entity::to_bits`).
    #[must_use]
    pub fn from_entity(entity: Entity) -> Self {
        Self(entity.to_bits())
    }

    /// The stored bits.
    #[must_use]
    pub const fn raw(self) -> u64 {
        self.0
    }
}

/// One submitted 2D item.
///
/// `Triangle` is a record of a submission (three corners in physical pixels, origin top-left,
/// +Y down, and a straight-alpha colour). Nothing here rasterizes it.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Draw2dWindowItem {
    /// A filled triangle: three corners and a straight-alpha colour.
    Triangle {
        /// First corner, physical pixels.
        a: [f32; 2],
        /// Second corner, physical pixels.
        b: [f32; 2],
        /// Third corner, physical pixels.
        c: [f32; 2],
        /// Straight-alpha colour, `r g b a` in 0..=1.
        color: [f32; 4],
    },
    /// A primitive the caller names with `tag` (a box, a segment, a glyph run, and so on).
    Primitive {
        /// Caller-defined tag. Two tags are different primitives.
        tag: u32,
    },
}

/// The per-window lists and the unscoped list.
///
/// The store does not clear itself. A frame that reuses it calls [`Self::clear`] once before
/// the frame's submits, or items stay until then.
#[derive(Debug, Clone, Default)]
pub struct Draw2dWindowLists {
    windows: Vec<WindowItems>,
    unscoped: Vec<Draw2dWindowItem>,
}

#[derive(Debug, Clone)]
struct WindowItems {
    id: Draw2dWindowId,
    items: Vec<Draw2dWindowItem>,
}

impl Draw2dWindowLists {
    /// Drops every window's items and the unscoped items.
    pub fn clear(&mut self) {
        self.windows.clear();
        self.unscoped.clear();
    }
}

/// Appends `item` to `window`'s list. Other windows' lists are left as they are.
pub fn submit_draw2d_for_window(
    lists: &mut Draw2dWindowLists,
    window: Draw2dWindowId,
    item: Draw2dWindowItem,
) {
    if let Some(slot) = lists.windows.iter_mut().find(|slot| slot.id == window) {
        slot.items.push(item);
        return;
    }
    lists.windows.push(WindowItems {
        id: window,
        items: vec![item],
    });
}

/// Appends `item` to the unscoped list.
///
/// The item is not copied onto any window. [`draw2d_items_for_window`] does not return it.
pub fn submit_draw2d_unscoped(lists: &mut Draw2dWindowLists, item: Draw2dWindowItem) {
    lists.unscoped.push(item);
}

/// The items submitted for `window`, in submit order. Unscoped items are not included.
#[must_use]
pub fn draw2d_items_for_window(lists: &Draw2dWindowLists, window: Draw2dWindowId) -> &[Draw2dWindowItem] {
    lists
        .windows
        .iter()
        .find(|slot| slot.id == window)
        .map_or(&[], |slot| slot.items.as_slice())
}

/// The items from submits that did not name a window, in submit order.
#[must_use]
pub fn draw2d_unscoped_items(lists: &Draw2dWindowLists) -> &[Draw2dWindowItem] {
    lists.unscoped.as_slice()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn triangle() -> Draw2dWindowItem {
        Draw2dWindowItem::Triangle {
            a: [0.0, 0.0],
            b: [10.0, 0.0],
            c: [0.0, 10.0],
            color: [1.0, 0.0, 0.0, 1.0],
        }
    }

    #[test]
    fn a_triangle_submitted_for_window_a_is_absent_from_window_b() {
        let a = Draw2dWindowId::from_raw(1);
        let b = Draw2dWindowId::from_raw(2);
        let mut lists = Draw2dWindowLists::default();
        let tri = triangle();
        let mark = Draw2dWindowItem::Primitive { tag: 7 };
        submit_draw2d_for_window(&mut lists, a, tri);
        submit_draw2d_for_window(&mut lists, b, mark);

        assert_eq!(draw2d_items_for_window(&lists, a), &[tri]);
        assert_eq!(draw2d_items_for_window(&lists, b), &[mark]);
        assert!(
            !draw2d_items_for_window(&lists, a).contains(&mark),
            "window B's primitive is absent from A"
        );
        assert!(
            !draw2d_items_for_window(&lists, b).contains(&tri),
            "the triangle submitted for A is absent from B"
        );
        assert!(draw2d_items_for_window(&lists, Draw2dWindowId::from_raw(3)).is_empty());
    }

    #[test]
    fn a_submit_that_names_no_window_stays_off_every_window_list() {
        let a = Draw2dWindowId::from_raw(1);
        let b = Draw2dWindowId::from_raw(2);
        let mut lists = Draw2dWindowLists::default();
        let loose = Draw2dWindowItem::Primitive { tag: 1 };
        submit_draw2d_for_window(&mut lists, a, triangle());
        submit_draw2d_unscoped(&mut lists, loose);

        assert_eq!(draw2d_unscoped_items(&lists), &[loose]);
        assert!(
            !draw2d_items_for_window(&lists, a).contains(&loose),
            "an unscoped submit is not copied onto window A"
        );
        assert!(
            !draw2d_items_for_window(&lists, b).contains(&loose),
            "an unscoped submit is not copied onto window B"
        );
        assert_eq!(draw2d_items_for_window(&lists, b).len(), 0);
    }

    #[test]
    fn from_entity_uses_the_entity_bits() {
        let entity = Entity::from_bits(0x100);
        assert_eq!(Draw2dWindowId::from_entity(entity).raw(), entity.to_bits());
        assert_eq!(Draw2dWindowId::from_entity(entity).raw(), 0x100);
    }
}
