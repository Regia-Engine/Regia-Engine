// SPDX-License-Identifier: MPL-2.0
//! Layout annotations belonging to one graph canvas.

use std::collections::BTreeMap;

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
    frames: BTreeMap<u32, CommentFrame>,
    reroutes: BTreeMap<W, Vec<[f32; 2]>>,
}

impl<W> Default for CanvasLayout<W> {
    fn default() -> Self {
        Self {
            last_frame: 0,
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
        self.frames.remove(&id).is_some()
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
