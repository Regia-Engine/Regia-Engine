// SPDX-License-Identifier: MIT
// Portions ported from stephomi/sculptgl @ 8e45dafc0f7906e5238dfffc1a2df742bd25f29d (MIT), src/editing/tools/{Brush,Inflate,Flatten,Pinch,Crease,Smooth,Move,Drag,Masking}.js
// https://github.com/stephomi/sculptgl
// MIT License
//
// Copyright (c) 2019 Stéphane GINIER
//
// Permission is hereby granted, free of charge, to any person obtaining a copy
// of this software and associated documentation files (the "Software"), to deal
// in the Software without restriction, including without limitation the rights
// to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
// copies of the Software, and to permit persons to whom the Software is
// furnished to do so, subject to the following conditions:
//
// The above copyright notice and this permission notice shall be included in all
// copies or substantial portions of the Software.
//
// THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
// IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
// FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
// AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
// LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
// OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
// SOFTWARE.

use glam::Vec3;
use serde::{Deserialize, Serialize};

use crate::Error;

/// Sculpt brush kernel.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BrushKind {
    /// Displace along the supplied surface normal.
    #[default]
    Draw,
    /// Build a strip toward a raised plane in the stroke's tangent frame.
    ClayStrips,
    /// Displace along each vertex's area-weighted normal.
    Inflate,
    /// Blend toward the one-ring neighbor average.
    Smooth,
    /// Project toward the sample's tangent plane.
    Flatten,
    /// Pull toward the sample center in its tangent plane.
    Pinch,
    /// Combine radial contraction with a narrow negative normal displacement.
    Crease,
    /// Move the initial selected vertices by explicit sample deltas.
    Grab,
    /// Move the current selection by explicit sample deltas, allowing topology to grow.
    SnakeHook,
    /// Paint the protected fraction; negative strength erases the mask.
    Mask,
}

/// Radial attenuation at normalized distance `d`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Falloff {
    /// `1 - 4*d^3 + 3*d^4`, clamped to the unit interval.
    #[default]
    Smooth,
    /// `1 - d`.
    Linear,
    /// `(1 - d)^2`.
    Sharp,
    /// Constant inside the radius, zero at and outside the edge.
    Constant,
}

impl Falloff {
    /// Evaluate the curve; non-finite distances and distances at or above one return zero.
    pub fn weight(self, distance: f32) -> f32 {
        if !distance.is_finite() || distance >= 1.0 {
            return 0.0;
        }
        let d = distance.max(0.0);
        match self {
            Self::Smooth => smooth_falloff(d),
            Self::Linear => 1.0 - d,
            Self::Sharp => (1.0 - d) * (1.0 - d),
            Self::Constant => 1.0,
        }
    }
}

/// Independent reflections through object-space coordinate planes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Symmetry {
    /// Reflect through X = 0.
    pub x: bool,
    /// Reflect through Y = 0.
    pub y: bool,
    /// Reflect through Z = 0.
    pub z: bool,
}

impl Symmetry {
    pub(crate) fn reflections(self) -> Vec<Vec3> {
        let mut values = vec![Vec3::ONE];
        for (axis, enabled) in [self.x, self.y, self.z].into_iter().enumerate() {
            if enabled {
                for i in 0..values.len() {
                    let mut v = values[i];
                    v[axis] = -1.0;
                    values.push(v);
                }
            }
        }
        values
    }
}

/// Maximum edge length for adaptive topology. The lower target is 0.3 times this length.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DetailSize {
    /// Object-space units.
    World(f32),
    /// Pixels, multiplied by each sample's explicit `world_per_pixel`.
    Screen(f32),
}

/// Parameters held fixed from begin through end of a stroke.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Brush {
    /// Deformation kernel.
    pub kind: BrushKind,
    /// Object-space brush radius, in `[1e-5, 1e5]`.
    pub radius: f32,
    /// Signed strength in `[-1, 1]`; a negative mask strength erases.
    pub strength: f32,
    /// Falloff curve.
    pub falloff: Falloff,
    /// Coordinate-plane reflections, combined in a fixed order.
    pub symmetry: Symmetry,
    /// Stamp spacing as a fraction of radius. Zero uses exactly one stamp per explicit sample.
    pub spacing: f32,
    /// Optional adaptive edge-length target; not compatible with multiresolution levels or grab.
    pub detail: Option<DetailSize>,
}

impl Default for Brush {
    fn default() -> Self {
        Self {
            kind: BrushKind::Draw,
            radius: 0.2,
            strength: 0.5,
            falloff: Falloff::Smooth,
            symmetry: Symmetry::default(),
            spacing: 0.0,
            detail: None,
        }
    }
}

impl Brush {
    pub(crate) fn validate(&self) -> Result<(), Error> {
        if !self.radius.is_finite()
            || !(1e-5..=1e5).contains(&self.radius)
            || !self.strength.is_finite()
            || !(-1.0..=1.0).contains(&self.strength)
            || !self.spacing.is_finite()
            || !(0.0..=2.0).contains(&self.spacing)
            || (self.spacing > 0.0 && self.spacing < 0.001)
        {
            return Err(Error::InvalidInput("brush radius, strength or spacing".into()));
        }
        if let Some(DetailSize::World(d) | DetailSize::Screen(d)) = self.detail
            && (!d.is_finite() || !(1e-5..=1e5).contains(&d))
        {
            return Err(Error::InvalidInput("detail size".into()));
        }
        if self.kind == BrushKind::Grab && self.detail.is_some() {
            return Err(Error::State(
                "grab holds a fixed selection; use snake_hook with dyntopo".into(),
            ));
        }
        Ok(())
    }
}

/// One replay input. Coordinates and deltas are object-space; no clock, cursor or camera is read.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Sample {
    /// Brush center.
    pub center: [f32; 3],
    /// Nonzero surface normal, normalized by the kernel.
    pub normal: [f32; 3],
    /// Pressure multiplier in `[0, 1]`.
    pub pressure: f32,
    /// Movement since the previous explicit sample, applied by grab and snake hook.
    /// Spacing carries unapplied movement forward to the next stamp; the first sample applies it directly.
    pub delta: [f32; 3],
    /// Positive object units per pixel at the sample depth, for screen-space detail.
    pub world_per_pixel: f32,
}

impl Sample {
    pub(crate) fn validate(self) -> Result<(), Error> {
        if self
            .center
            .iter()
            .chain(&self.normal)
            .chain(&self.delta)
            .any(|x| !x.is_finite() || x.abs() > 1e6)
            || Vec3::from_array(self.normal).length_squared() < 1e-20
            || !self.pressure.is_finite()
            || !(0.0..=1.0).contains(&self.pressure)
            || !self.world_per_pixel.is_finite()
            || !(1e-9..=1e5).contains(&self.world_per_pixel)
        {
            return Err(Error::InvalidInput("stroke sample".into()));
        }
        Ok(())
    }
}

fn smooth_falloff(d: f32) -> f32 {
    let d2 = d * d;
    (3.0 * d2 * d2 - 4.0 * d2 * d + 1.0).clamp(0.0, 1.0)
}

pub(crate) struct KernelPoint {
    pub position: Vec3,
    pub normal: Vec3,
    pub smooth: Vec3,
    pub weight: f32,
    pub mask: f32,
}

pub(crate) fn deform(brush: &Brush, sample: Sample, point: KernelPoint) -> (Vec3, f32) {
    let p = point.position;
    let weight = point.weight * sample.pressure;
    if brush.kind == BrushKind::Mask {
        return (p, (point.mask + weight * brush.strength).clamp(0.0, 1.0));
    }
    let w = weight * (1.0 - point.mask);
    let s = brush.strength;
    let center = Vec3::from_array(sample.center);
    let n = Vec3::from_array(sample.normal).normalize();
    let delta = Vec3::from_array(sample.delta);
    let offset = p - center;
    let tangent = offset - n * offset.dot(n);
    let d = match brush.kind {
        BrushKind::Draw => n * (w * s * brush.radius * 0.1),
        BrushKind::Inflate => point.normal * (w * s * brush.radius * 0.1),
        BrushKind::Smooth => (point.smooth - p) * (w * s.abs()),
        BrushKind::Flatten => -n * (offset.dot(n) * w * s.abs()),
        BrushKind::Pinch => -tangent * (w * s * 0.05),
        BrushKind::Crease => {
            -tangent * (w * s.abs() * 0.07) - n * (w * w * w * w * w * s * brush.radius * 0.07)
        }
        BrushKind::Grab | BrushKind::SnakeHook => delta * (w * s),
        BrushKind::ClayStrips => {
            let axis = (delta - n * delta.dot(n))
                .try_normalize()
                .unwrap_or_else(|| n.any_orthonormal_vector());
            let side = n.cross(axis);
            let strip = (1.0 - (offset.dot(side) / (brush.radius * 0.35)).abs()).clamp(0.0, 1.0);
            let target = brush.radius * 0.1 * s.signum();
            n * ((target - offset.dot(n)) * w * s.abs() * strip)
        }
        BrushKind::Mask => Vec3::ZERO,
    };
    (p + d, point.mask)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> Sample {
        Sample {
            center: [0.0; 3],
            normal: Vec3::Z.to_array(),
            pressure: 1.0,
            delta: Vec3::X.to_array(),
            world_per_pixel: 0.01,
        }
    }

    fn apply(kind: BrushKind, position: Vec3, sample: Sample) -> Vec3 {
        deform(
            &Brush {
                kind,
                radius: 1.0,
                strength: 1.0,
                ..Brush::default()
            },
            sample,
            KernelPoint {
                position,
                normal: Vec3::X,
                smooth: Vec3::ZERO,
                weight: 1.0,
                mask: 0.0,
            },
        )
        .0
    }

    #[test]
    fn draw_uses_sample_normal_and_inflate_uses_vertex_normal() {
        let draw = apply(BrushKind::Draw, Vec3::ZERO, sample());
        let inflate = apply(BrushKind::Inflate, Vec3::ZERO, sample());
        assert!(draw.z > 0.0);
        assert_eq!(draw.x, 0.0);
        assert!(inflate.x > 0.0);
        assert_eq!(inflate.z, 0.0);
    }

    #[test]
    fn flatten_reaches_the_plane_and_smooth_reaches_the_neighbor_mean() {
        let p = Vec3::new(0.2, 0.3, 0.4);
        assert_eq!(apply(BrushKind::Flatten, p, sample()), Vec3::new(0.2, 0.3, 0.0));
        assert_eq!(apply(BrushKind::Smooth, p, sample()), Vec3::ZERO);
    }

    #[test]
    fn pinch_contracts_tangentially_and_crease_also_cuts_into_the_plane() {
        let p = Vec3::new(0.5, 0.0, 0.0);
        let pinch = apply(BrushKind::Pinch, p, sample());
        let crease = apply(BrushKind::Crease, p, sample());
        assert!(pinch.x > 0.0 && pinch.x < p.x);
        assert_eq!(pinch.z, 0.0);
        assert!(crease.x > 0.0 && crease.x < p.x);
        assert!(crease.z < 0.0);
    }

    #[test]
    fn clay_strip_footprint_rotates_with_the_motion_direction() {
        let p = Vec3::new(0.6, 0.0, 0.0);
        assert!(apply(BrushKind::ClayStrips, p, sample()).z > 0.0);
        let across = Sample {
            delta: Vec3::Y.to_array(),
            ..sample()
        };
        assert_eq!(apply(BrushKind::ClayStrips, p, across), p);
    }

    #[test]
    fn falloff_curves_are_bounded_monotone_and_vanish_at_the_edge() {
        for curve in [
            Falloff::Smooth,
            Falloff::Linear,
            Falloff::Sharp,
            Falloff::Constant,
        ] {
            let mut previous = 1.0;
            assert_eq!(curve.weight(0.0), 1.0);
            for i in 1..=32 {
                let value = curve.weight(i as f32 / 32.0);
                assert!((0.0..=previous).contains(&value));
                previous = value;
            }
            assert_eq!(curve.weight(1.0), 0.0);
            assert_eq!(curve.weight(f32::NAN), 0.0);
        }
    }
}
