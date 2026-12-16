// SPDX-License-Identifier: MPL-2.0
//! Layout annotations belonging to one graph canvas.

use std::collections::{BTreeMap, BTreeSet};

use super::frames::COMMENT_MIN_SIZE;

/// A comment frame's title and bounds in canvas coordinates.
#[derive(Clone, Debug, PartialEq)]
pub struct CommentFrame {
    /// Text shown in the header.
    pub title: String,
    /// Minimum corner, as `[x, y]`.
    pub min: [f32; 2],
    /// Maximum corner, as `[x, y]`.
    pub max: [f32; 2],
}

/// An annotation edit rejected by the layout model.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum LayoutError {
    /// The bounds are non-finite, reversed, or smaller than the shared frame minimum.
    #[error("comment frame bounds must be finite and at least {COMMENT_MIN_SIZE} points per side")]
    InvalidBounds,
    /// The frame ID does not refer to a frame on this canvas.
    #[error("no comment frame with ID {0} on this canvas")]
    MissingFrame(u32),
    /// No further unique frame ID can be assigned.
    #[error("canvas comment frame IDs exhausted")]
    FrameIdsExhausted,
    /// At least one wire point is non-finite.
    #[error("reroute coordinates must be finite")]
    InvalidPoint,
}

/// Comment frames and ordered wire points. The host supplies a stable wire key `W` and owns
/// the lifetime of the layout. The data is independent of the graph's topology and persistence.
#[derive(Clone, Debug, PartialEq)]
pub struct CanvasLayout<W> {
    last_frame: u32,
    colors: BTreeMap<u32, [u8; 3]>,
    pinned: BTreeSet<u32>,
    frames: BTreeMap<u32, CommentFrame>,
    reroutes: BTreeMap<W, Vec<[f32; 2]>>,
}

impl<W> Default for CanvasLayout<W> {
    fn default() -> Self {
        Self {
            last_frame: 0,
            colors: BTreeMap::new(),
            pinned: BTreeSet::new(),
            frames: BTreeMap::new(),
            reroutes: BTreeMap::new(),
        }
    }
}

impl<W: Ord> CanvasLayout<W> {
    /// Frames in ascending ID order.
    pub fn frames(&self) -> impl ExactSizeIterator<Item = (u32, &CommentFrame)> + '_ {
        self.frames.iter().map(|(&id, frame)| (id, frame))
    }

    /// The comment frame with this ID.
    #[must_use]
    pub fn frame(&self, id: u32) -> Option<&CommentFrame> {
        self.frames.get(&id)
    }

    /// Adds a frame, returning its stable ID. IDs are never reused during this layout's lifetime.
    ///
    /// # Errors
    ///
    /// Returns an error for invalid bounds or exhausted IDs.
    pub fn add_frame(&mut self, frame: CommentFrame) -> Result<u32, LayoutError> {
        check_bounds(&frame)?;
        let id = self
            .last_frame
            .checked_add(1)
            .ok_or(LayoutError::FrameIdsExhausted)?;
        self.frames.insert(id, frame);
        self.last_frame = id;
        Ok(id)
    }

    /// Replaces a frame's title and bounds, keeping its ID.
    ///
    /// # Errors
    ///
    /// Returns an error for invalid bounds or a missing ID.
    pub fn set_frame(&mut self, id: u32, frame: CommentFrame) -> Result<(), LayoutError> {
        check_bounds(&frame)?;
        *self.frames.get_mut(&id).ok_or(LayoutError::MissingFrame(id))? = frame;
        Ok(())
    }

    /// Removes the frame. Returns whether the ID was in use.
    pub fn remove_frame(&mut self, id: u32) -> bool {
        self.colors.remove(&id);
        self.pinned.remove(&id);
        self.frames.remove(&id).is_some()
    }

    /// The optional user-selected sRGB tint; absent means use the current theme.
    #[must_use]
    pub fn color(&self, id: u32) -> Option<[u8; 3]> {
        self.colors.get(&id).copied()
    }

    /// Changes a frame's tint without changing its bounds.
    ///
    /// # Errors
    ///
    /// Returns an error if the frame ID is absent.
    pub fn set_color(&mut self, id: u32, color: [u8; 3]) -> Result<(), LayoutError> {
        self.frame(id).ok_or(LayoutError::MissingFrame(id))?;
        self.colors.insert(id, color);
        Ok(())
    }

    /// Whether arrangement and direct frame dragging should preserve this frame.
    #[must_use]
    pub fn is_pinned(&self, id: u32) -> bool {
        self.pinned.contains(&id)
    }

    /// Sets a session-local frame pin.
    ///
    /// # Errors
    ///
    /// Returns an error if the frame ID is absent.
    pub fn set_pinned(&mut self, id: u32, pinned: bool) -> Result<(), LayoutError> {
        self.frame(id).ok_or(LayoutError::MissingFrame(id))?;
        if pinned {
            self.pinned.insert(id);
        } else {
            self.pinned.remove(&id);
        }
        Ok(())
    }

    /// Whether a node position is held by any pinned frame.
    #[must_use]
    pub fn position_is_pinned(&self, at: [f32; 2]) -> bool {
        self.pinned
            .iter()
            .filter_map(|id| self.frame(*id))
            .any(|f| super::frames::holds(f.min, f.max, at))
    }

    /// Moves a frame and every geometrically nested frame once by `delta`.
    /// A pinned frame refuses its own move; a pinned nested frame travels with its parent,
    /// as hosts carry every node inside the parent's bounds. Invalid moves change nothing.
    ///
    /// # Errors
    ///
    /// Returns an error for an absent frame or invalid resulting bounds.
    pub fn move_frame(&mut self, id: u32, delta: [f32; 2]) -> Result<(), LayoutError> {
        let parent = self.frame(id).ok_or(LayoutError::MissingFrame(id))?;
        if self.is_pinned(id) {
            return Ok(());
        }
        let moved: Vec<_> = self
            .frames()
            .filter(|(child, frame)| {
                *child == id
                    || super::frames::contains_frame((parent.min, parent.max), (frame.min, frame.max))
            })
            .map(|(id, frame)| {
                let next = super::overlay::nudged(frame, delta);
                check_bounds(&next).map(|()| (id, next))
            })
            .collect::<Result<_, _>>()?;
        for (id, frame) in moved {
            self.frames.insert(id, frame);
        }
        Ok(())
    }

    /// Rerouted wires in key order, with points in source-to-destination order.
    pub fn reroutes(&self) -> impl ExactSizeIterator<Item = (&W, &[[f32; 2]])> + '_ {
        self.reroutes
            .iter()
            .map(|(wire, points)| (wire, points.as_slice()))
    }

    /// The reroute points for the wire, or an empty slice when it has no points.
    #[must_use]
    pub fn points(&self, wire: &W) -> &[[f32; 2]] {
        self.reroutes.get(wire).map_or(&[], Vec::as_slice)
    }

    /// Replaces the wire's points. An empty list clears the reroute.
    ///
    /// # Errors
    ///
    /// Returns an error for non-finite coordinates and preserves the previous points.
    pub fn set_points(&mut self, wire: W, points: Vec<[f32; 2]>) -> Result<(), LayoutError> {
        if !points.iter().flatten().all(|point| point.is_finite()) {
            return Err(LayoutError::InvalidPoint);
        }
        if points.is_empty() {
            self.reroutes.remove(&wire);
        } else {
            self.reroutes.insert(wire, points);
        }
        Ok(())
    }

    /// Drops points for wires the host no longer recognizes.
    pub fn retain_wires(&mut self, mut live: impl FnMut(&W) -> bool) {
        self.reroutes.retain(|wire, _| live(wire));
    }
}

fn check_bounds(frame: &CommentFrame) -> Result<(), LayoutError> {
    if frame.min.into_iter().zip(frame.max).all(|(min, max)| {
        let width = max - min;
        width.is_finite() && width >= COMMENT_MIN_SIZE
    }) {
        Ok(())
    } else {
        Err(LayoutError::InvalidBounds)
    }
}
