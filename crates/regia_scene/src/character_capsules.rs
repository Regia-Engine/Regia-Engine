// SPDX-License-Identifier: MPL-2.0
//! A character's body as a small set of world-space capsules (ADR-11270).
//!
//! [`CharacterCapsules`] is runtime data, rebuilt every frame from the character's posed
//! skeleton (`regia_animation::CapsuleRig` and its posing system) or written by a host that
//! poses its own bodies (ragdolls, physics characters). It is never saved: no scene or asset
//! format holds it.
//!
//! It lives in the scene crate so every reader can see it without depending on animation:
//! the renderer's capsule occlusion (`regia_render::capsule_occlusion`) darkens the indirect
//! light around the body with it, and the foliage contact work bends grass and leaves with the
//! same capsules instead of building a second body proxy.

use regia_core::math::Vec3;
use regia_ecs::prelude::*;

/// Most capsules one character carries; [`CharacterCapsules::push`] drops the rest.
pub const MAX_CAPSULES_PER_CHARACTER: usize = 24;

/// One body capsule: the segment `a`–`b` swept by a sphere of `radius`, world metres.
/// A sphere is `a == b`.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct BodyCapsule {
    /// One end of the segment.
    pub a: Vec3,
    /// The other end of the segment.
    pub b: Vec3,
    /// Radius, metres (> 0).
    pub radius: f32,
}

impl BodyCapsule {
    /// A capsule from `a` to `b`.
    #[must_use]
    pub fn new(a: Vec3, b: Vec3, radius: f32) -> Self {
        Self { a, b, radius }
    }

    /// Finite ends and a finite positive radius.
    #[must_use]
    pub fn is_usable(&self) -> bool {
        self.a.is_finite() && self.b.is_finite() && self.radius.is_finite() && self.radius > 0.0
    }

    /// Distance from `p` to the segment (0 on it).
    #[must_use]
    pub fn segment_distance(&self, p: Vec3) -> f32 {
        let ab = self.b - self.a;
        let len2 = ab.length_squared();
        let t = if len2 > 1e-12 {
            ((p - self.a).dot(ab) / len2).clamp(0.0, 1.0)
        } else {
            0.0
        };
        (self.a + ab * t).distance(p)
    }
}

/// A character's body capsules in world space, rebuilt every frame (module docs).
#[derive(Component, Clone, Debug, Default, PartialEq)]
pub struct CharacterCapsules {
    /// The capsules, at most [`MAX_CAPSULES_PER_CHARACTER`].
    pub capsules: Vec<BodyCapsule>,
}

impl CharacterCapsules {
    /// Appends `capsule` when it is usable and the set has room; `false` when it was dropped.
    pub fn push(&mut self, capsule: BodyCapsule) -> bool {
        if !capsule.is_usable() || self.capsules.len() >= MAX_CAPSULES_PER_CHARACTER {
            return false;
        }
        self.capsules.push(capsule);
        true
    }

    /// The sphere that holds every capsule: centre and radius (`None` for an empty set).
    #[must_use]
    pub fn bounds(&self) -> Option<(Vec3, f32)> {
        let first = self.capsules.first()?;
        let (mut lo, mut hi) = (first.a.min(first.b), first.a.max(first.b));
        for c in &self.capsules {
            lo = lo.min(c.a.min(c.b));
            hi = hi.max(c.a.max(c.b));
        }
        let centre = (lo + hi) * 0.5;
        let radius = self
            .capsules
            .iter()
            .map(|c| centre.distance(c.a).max(centre.distance(c.b)) + c.radius)
            .fold(0.0f32, f32::max);
        Some((centre, radius))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn push_drops_unusable_and_overflowing_capsules() {
        let mut set = CharacterCapsules::default();
        assert!(!set.push(BodyCapsule::new(Vec3::ZERO, Vec3::Y, 0.0)));
        assert!(!set.push(BodyCapsule::new(Vec3::NAN, Vec3::Y, 0.1)));
        for _ in 0..MAX_CAPSULES_PER_CHARACTER {
            assert!(set.push(BodyCapsule::new(Vec3::ZERO, Vec3::Y, 0.1)));
        }
        assert!(!set.push(BodyCapsule::new(Vec3::ZERO, Vec3::Y, 0.1)));
        assert_eq!(set.capsules.len(), MAX_CAPSULES_PER_CHARACTER);
    }

    #[test]
    fn bounds_hold_every_capsule() {
        let mut set = CharacterCapsules::default();
        set.push(BodyCapsule::new(
            Vec3::new(0.0, 0.1, 0.0),
            Vec3::new(0.0, 1.6, 0.0),
            0.15,
        ));
        set.push(BodyCapsule::new(
            Vec3::new(-0.8, 1.4, 0.0),
            Vec3::new(0.8, 1.4, 0.0),
            0.05,
        ));
        let (c, r) = set.bounds().unwrap_or((Vec3::ZERO, 0.0));
        for cap in &set.capsules {
            assert!(c.distance(cap.a) + cap.radius <= r + 1e-5);
            assert!(c.distance(cap.b) + cap.radius <= r + 1e-5);
        }
        assert!(CharacterCapsules::default().bounds().is_none());
    }

    #[test]
    fn segment_distance_is_zero_on_the_segment() {
        let c = BodyCapsule::new(Vec3::ZERO, Vec3::new(0.0, 2.0, 0.0), 0.1);
        assert!(c.segment_distance(Vec3::new(0.0, 1.0, 0.0)) < 1e-6);
        assert!((c.segment_distance(Vec3::new(1.0, 1.0, 0.0)) - 1.0).abs() < 1e-6);
        assert!((c.segment_distance(Vec3::new(0.0, 3.0, 0.0)) - 1.0).abs() < 1e-6);
    }
}
