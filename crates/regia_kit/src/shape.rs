// SPDX-License-Identifier: MPL-2.0
//! Kit volumes: the shapes of triggers, hitboxes and pickups, and the point-in-shape test the kit's
//! overlap checks use.
//!
//! The 3D shapes live in the entity's local frame (rotation applied, scale ignored); the 2D shapes
//! lie in the world XY plane (the 2D toolkit's plane) and ignore Z. A test point is "inside" when its
//! distance to the shape is at most `inflate`, which is how a hitbox of radius `r` overlaps a volume:
//! the kit tests the hitbox's center with `inflate = r`.

use regia_core::math::{Quat, Vec2, Vec3};
use regia_ecs::prelude::*;

/// A kit volume (module docs).
#[derive(Reflect, Debug, Clone, Copy, PartialEq)]
#[reflect(Default)]
pub enum KitShape {
    /// A sphere of `radius` meters around the entity.
    Sphere {
        /// Radius in meters.
        radius: f32,
    },
    /// An oriented box: `half_extents` meters along the entity's local axes.
    Box {
        /// Half the box size along each local axis, in meters.
        half_extents: Vec3,
    },
    /// A circle of `radius` in the world XY plane (2D).
    Circle {
        /// Radius in world units.
        radius: f32,
    },
    /// An axis-aligned rectangle in the world XY plane (2D).
    Rect {
        /// Half the rectangle size along X and Y.
        half_extents: Vec2,
    },
}

impl Default for KitShape {
    fn default() -> Self {
        Self::Sphere { radius: 0.5 }
    }
}

impl KitShape {
    /// Whether `point` lies within `inflate` of this shape placed at `center` with `rotation`.
    #[must_use]
    pub fn contains(&self, center: Vec3, rotation: Quat, point: Vec3, inflate: f32) -> bool {
        let inflate = inflate.max(0.0);
        match *self {
            Self::Sphere { radius } => {
                let reach = radius.max(0.0) + inflate;
                center.distance_squared(point) <= reach * reach
            }
            Self::Box { half_extents } => {
                let local = rotation.inverse() * (point - center);
                let outside = (local.abs() - half_extents.abs()).max(Vec3::ZERO);
                outside.length_squared() <= inflate * inflate
            }
            Self::Circle { radius } => {
                let reach = radius.max(0.0) + inflate;
                center.truncate().distance_squared(point.truncate()) <= reach * reach
            }
            Self::Rect { half_extents } => {
                let local = point.truncate() - center.truncate();
                let outside = (local.abs() - half_extents.abs()).max(Vec2::ZERO);
                outside.length_squared() <= inflate * inflate
            }
        }
    }

    /// The radius of a sphere (or circle) around the shape's center that holds the whole shape: what
    /// a hitbox of this shape inflates another volume by.
    #[must_use]
    pub fn bounding_radius(&self) -> f32 {
        match *self {
            Self::Sphere { radius } | Self::Circle { radius } => radius.max(0.0),
            Self::Box { half_extents } => half_extents.abs().length(),
            Self::Rect { half_extents } => half_extents.abs().length(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sphere_box_circle_rect_contain_and_inflate() {
        let at = Vec3::new(1.0, 2.0, 3.0);
        let sphere = KitShape::Sphere { radius: 1.0 };
        assert!(sphere.contains(at, Quat::IDENTITY, at + Vec3::X * 0.9, 0.0));
        assert!(!sphere.contains(at, Quat::IDENTITY, at + Vec3::X * 1.2, 0.0));
        assert!(sphere.contains(at, Quat::IDENTITY, at + Vec3::X * 1.2, 0.3));

        let boxed = KitShape::Box {
            half_extents: Vec3::new(2.0, 0.5, 0.5),
        };
        assert!(boxed.contains(Vec3::ZERO, Quat::IDENTITY, Vec3::new(1.9, 0.0, 0.0), 0.0));
        // Turned a quarter around Y, the long axis runs along Z.
        let turned = Quat::from_rotation_y(std::f32::consts::FRAC_PI_2);
        assert!(!boxed.contains(Vec3::ZERO, turned, Vec3::new(1.9, 0.0, 0.0), 0.0));
        assert!(boxed.contains(Vec3::ZERO, turned, Vec3::new(0.0, 0.0, 1.9), 0.0));

        let circle = KitShape::Circle { radius: 1.0 };
        assert!(circle.contains(Vec3::ZERO, Quat::IDENTITY, Vec3::new(0.5, 0.5, 40.0), 0.0));
        let rect = KitShape::Rect {
            half_extents: Vec2::new(1.0, 2.0),
        };
        assert!(rect.contains(Vec3::ZERO, Quat::IDENTITY, Vec3::new(0.9, -1.9, 0.0), 0.0));
        assert!(!rect.contains(Vec3::ZERO, Quat::IDENTITY, Vec3::new(1.1, 0.0, 0.0), 0.0));
        assert!((rect.bounding_radius() - 5.0_f32.sqrt()).abs() < 1e-6);
    }
}
