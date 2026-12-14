// SPDX-License-Identifier: MPL-2.0
//! Plain `f32` physics state types with their canonical snapshot encodings.
//!
//! These are the state a body carries between ticks: where it is ([`BasisPose`]) and what it
//! collides as ([`Collider`]). They are plain data with public fields, `Copy`, and no math: a
//! physics layer does its arithmetic in its own types and stores the result here, so the snapshot
//! bytes do not depend on a math library.
//!
//! Encodings ([`Codec`]), all floats as raw bits:
//!
//! - [`Vec3`]: `x`, `y`, `z`.
//! - [`Basis3`]: `right`, `up`, `front` (36 bytes).
//! - [`BasisPose`]: the rotation's three axes, then the position (48 bytes).
//! - [`Collider`]: a shape tag (`0` none, `1` sphere, `2` box, `3` hull), the shape's floats, then the
//!   mass.
//!
//! A radius is a single [`Writer::put_f32`].
//!
//! [`Vec3`] is the solver's [`crate::linalg::Vec3`]: the snapshot stores the same three `f32`
//! fields the solver computes with. [`Basis3`] and [`BasisPose`] keep their axis-named layout
//! because the snapshot encoding is defined by it; the solver's column matrix is
//! [`crate::linalg::Mat3`] and its pose is [`crate::linalg::Transform`].

use crate::snap::{Codec, Error, Reader, Writer};

pub use crate::linalg::Vec3;

impl Codec for Vec3 {
    fn encode(&self, w: &mut Writer) {
        w.put_vec3(*self);
    }
    fn decode(r: &mut Reader<'_>) -> Result<Self, Error> {
        r.vec3()
    }
}

/// An orientation as a 3x3 matrix stored by columns: the body's own axes written in world
/// coordinates.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Basis3 {
    /// The body's right axis (+x in its own frame).
    pub right: Vec3,
    /// The body's up axis (+y in its own frame).
    pub up: Vec3,
    /// The body's front axis (+z in its own frame).
    pub front: Vec3,
}

impl Basis3 {
    /// No rotation: the body's axes coincide with the world's.
    pub const IDENTITY: Basis3 = Basis3 {
        right: Vec3::new(1.0, 0.0, 0.0),
        up: Vec3::new(0.0, 1.0, 0.0),
        front: Vec3::new(0.0, 0.0, 1.0),
    };
}

impl Default for Basis3 {
    fn default() -> Self {
        Basis3::IDENTITY
    }
}

impl Codec for Basis3 {
    fn encode(&self, w: &mut Writer) {
        for v in [self.right, self.up, self.front] {
            w.put_vec3(v);
        }
    }
    fn decode(r: &mut Reader<'_>) -> Result<Self, Error> {
        Ok(Basis3 {
            right: r.vec3()?,
            up: r.vec3()?,
            front: r.vec3()?,
        })
    }
}

/// Where a body is and how it faces.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct BasisPose {
    /// Position in world coordinates.
    pub position: Vec3,
    /// Orientation.
    pub rotation: Basis3,
}

impl BasisPose {
    /// At the origin, unrotated.
    pub const IDENTITY: BasisPose = BasisPose {
        position: Vec3::ZERO,
        rotation: Basis3::IDENTITY,
    };

    /// At `position`, unrotated.
    pub const fn at(position: Vec3) -> Self {
        BasisPose {
            position,
            rotation: Basis3::IDENTITY,
        }
    }
}

impl Default for BasisPose {
    fn default() -> Self {
        BasisPose::IDENTITY
    }
}

impl Codec for BasisPose {
    /// The rotation's `right`, `up`, `front`, then the position: twelve floats.
    fn encode(&self, w: &mut Writer) {
        self.rotation.encode(w);
        w.put_vec3(self.position);
    }
    fn decode(r: &mut Reader<'_>) -> Result<Self, Error> {
        let rotation = Basis3::decode(r)?;
        Ok(BasisPose {
            position: r.vec3()?,
            rotation,
        })
    }
}

/// The volume of a body, in its own frame (the body's rotation applies to a box and a hull).
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum ColliderShape {
    /// Does not collide with anything.
    None,
    /// A sphere around the body's position.
    Sphere {
        /// Radius.
        radius: f32,
    },
    /// A box fixed to the body's axes.
    Box {
        /// Centre of the box relative to the body's position, in the body's frame.
        centre: [f32; 3],
        /// Half the box's size along the body's right, up and front axes.
        half: [f32; 3],
    },
    /// Convex hulls kept as static data elsewhere; the body stores only their bounding sphere,
    /// which stands in for them where the hulls are not loaded.
    Hull {
        /// Bounding sphere centre relative to the body's position, in the body's frame.
        centre: [f32; 3],
        /// Bounding sphere radius.
        radius: f32,
        /// The sphere radius the body would have without hulls, for walls that push spheres only.
        wall: f32,
    },
}

/// The neutral default mass of a [`Collider`]: `1.0`, so a body nobody tuned has unit inertia and
/// impulses read as velocity changes. Games set their own masses.
pub const DEFAULT_MASS: f32 = 1.0;

/// What a body collides as: its shape and its mass.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Collider {
    /// The volume.
    pub shape: ColliderShape,
    /// Mass; only moving bodies use it.
    pub mass: f32,
}

impl Collider {
    /// No volume, [`DEFAULT_MASS`].
    pub const NONE: Collider = Collider {
        shape: ColliderShape::None,
        mass: DEFAULT_MASS,
    };
}

impl Default for Collider {
    fn default() -> Self {
        Collider::NONE
    }
}

impl Codec for Collider {
    /// The shape tag, the shape's floats, then the mass.
    fn encode(&self, w: &mut Writer) {
        match self.shape {
            ColliderShape::None => w.put_u8(0),
            ColliderShape::Sphere { radius } => {
                w.put_u8(1);
                w.put_f32(radius);
            }
            ColliderShape::Box { centre, half } => {
                w.put_u8(2);
                for v in centre.into_iter().chain(half) {
                    w.put_f32(v);
                }
            }
            ColliderShape::Hull { centre, radius, wall } => {
                w.put_u8(3);
                for v in centre.into_iter().chain([radius, wall]) {
                    w.put_f32(v);
                }
            }
        }
        w.put_f32(self.mass);
    }

    /// An unknown tag is `Invalid("unknown collider shape")`.
    fn decode(r: &mut Reader<'_>) -> Result<Self, Error> {
        let shape = match r.u8()? {
            0 => ColliderShape::None,
            1 => ColliderShape::Sphere { radius: r.f32()? },
            2 => {
                let mut v = [0.0f32; 6];
                for c in &mut v {
                    *c = r.f32()?;
                }
                ColliderShape::Box {
                    centre: [v[0], v[1], v[2]],
                    half: [v[3], v[4], v[5]],
                }
            }
            3 => {
                let mut v = [0.0f32; 5];
                for c in &mut v {
                    *c = r.f32()?;
                }
                ColliderShape::Hull {
                    centre: [v[0], v[1], v[2]],
                    radius: v[3],
                    wall: v[4],
                }
            }
            _ => return Err(Error::Invalid("unknown collider shape")),
        };
        Ok(Collider {
            shape,
            mass: r.f32()?,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encoded_sizes() {
        let size = |f: &dyn Fn(&mut Writer)| {
            let mut w = Writer::new();
            f(&mut w);
            w.len()
        };
        assert_eq!(size(&|w| BasisPose::IDENTITY.encode(w)), 48);
        assert_eq!(size(&|w| Collider::NONE.encode(w)), 5);
        let hull = Collider {
            shape: ColliderShape::Hull {
                centre: [0.0; 3],
                radius: 1.0,
                wall: 1.0,
            },
            mass: 2.0,
        };
        assert_eq!(size(&|w| hull.encode(w)), 25);
    }

    #[test]
    fn transform_writes_the_axes_before_the_position() {
        let t = BasisPose::at(Vec3::new(5.0, 6.0, 7.0));
        let mut w = Writer::new();
        t.encode(&mut w);
        let bytes = w.as_bytes();
        assert_eq!(&bytes[0..4], &1.0f32.to_bits().to_le_bytes());
        assert_eq!(&bytes[36..40], &5.0f32.to_bits().to_le_bytes());
        assert_eq!(BasisPose::decode(&mut Reader::new(bytes)), Ok(t));
    }

    #[test]
    fn unknown_collider_tag_is_refused() {
        assert_eq!(
            Collider::decode(&mut Reader::new(&[4, 0, 0, 0, 0])),
            Err(Error::Invalid("unknown collider shape"))
        );
    }

    #[test]
    fn defaults_are_neutral() {
        assert_eq!(Collider::default().mass, 1.0);
        assert_eq!(BasisPose::default(), BasisPose::IDENTITY);
        assert_eq!(Basis3::default(), Basis3::IDENTITY);
    }
}
