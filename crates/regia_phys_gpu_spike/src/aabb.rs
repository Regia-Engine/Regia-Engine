// SPDX-License-Identifier: MPL-2.0
//! Axis-aligned boxes. Overlap is closed: shared faces and corners count.

/// An axis-aligned box. `min` is the low corner and `max` is the high corner, componentwise.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Aabb {
    /// Low corner.
    pub min: [f32; 3],
    /// High corner.
    pub max: [f32; 3],
}

impl Aabb {
    /// A box that contains both `self` and `other`.
    ///
    /// Each output component is one of the two inputs (`min` of the lows, `max` of the highs),
    /// so the union does not round.
    #[must_use]
    pub fn union(self, other: Self) -> Self {
        Self {
            min: [
                self.min[0].min(other.min[0]),
                self.min[1].min(other.min[1]),
                self.min[2].min(other.min[2]),
            ],
            max: [
                self.max[0].max(other.max[0]),
                self.max[1].max(other.max[1]),
                self.max[2].max(other.max[2]),
            ],
        }
    }

    /// Closed overlap: true when the boxes share any point, including a face or a corner.
    #[must_use]
    pub fn overlaps(self, other: Self) -> bool {
        self.min[0] <= other.max[0]
            && other.min[0] <= self.max[0]
            && self.min[1] <= other.max[1]
            && other.min[1] <= self.max[1]
            && self.min[2] <= other.max[2]
            && other.min[2] <= self.max[2]
    }

    /// Sphere box. The radius is added and subtracted on each axis.
    #[must_use]
    pub fn from_sphere(center: [f32; 3], radius: f32) -> Self {
        Self {
            min: [center[0] - radius, center[1] - radius, center[2] - radius],
            max: [center[0] + radius, center[1] + radius, center[2] + radius],
        }
    }

    /// Box from a center and per-axis half extents.
    #[must_use]
    pub fn from_box(center: [f32; 3], half: [f32; 3]) -> Self {
        Self {
            min: [center[0] - half[0], center[1] - half[1], center[2] - half[2]],
            max: [center[0] + half[0], center[1] + half[1], center[2] + half[2]],
        }
    }
}
