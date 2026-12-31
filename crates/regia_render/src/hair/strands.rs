// SPDX-License-Identifier: MPL-2.0
//! Guide samples for desktop ribbons, their card transition (ADR-15941) and the pose a guide
//! simulation writes over them (ADR-16734).

use std::sync::{Arc, Mutex, PoisonError};

use regia_asset::groom::{GroomAsset, GroomDerivedData, GroomError, GroomInterpolation, GroomShading};
use regia_core::glam::{Mat4, Vec3, Vec4};

/// Number of equal arc-length intervals per rendered fiber.
pub const SEGMENTS: usize = 12;
/// Per-groom working-set limit (a 26 MiB interpolated point buffer).
pub const MAX_RENDER_STRANDS: u32 = 131_072;

/// Whether this platform draws grooms as fibers. The others draw the authored cards.
pub const STRANDS_DRAWN: bool =
    !cfg!(any(target_os = "android", target_os = "ios")) && !cfg!(target_arch = "wasm32");

/// Continuous coverage of the two representations and the nested prefix of generated fibers.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct StrandLod {
    /// Number of children dispatched and drawn.
    pub strands: u32,
    /// Optical coverage fraction contributed by fibers.
    pub strand_coverage: f32,
    /// Coverage fraction of the authored card surface.
    pub card_coverage: f32,
    pub(crate) density: f32,
}

impl StrandLod {
    /// Selects from the projected enclosing diameter in pixels and the groom's authored count.
    pub fn from_pixels(diameter: f32, maximum: u32) -> Self {
        fn smooth(t: f32) -> f32 {
            let t = t.clamp(0.0, 1.0);
            t * t * (3.0 - 2.0 * t)
        }
        let diameter = if maximum == 0 { 0.0 } else { diameter.max(0.0) };
        let strand_coverage = smooth((diameter - 24.0) / 72.0);
        let density = smooth((diameter - 24.0) / 232.0);
        let strands = (maximum.min(MAX_RENDER_STRANDS) as f32 * density).ceil() as u32;
        Self {
            strands,
            strand_coverage,
            card_coverage: 1.0 - strand_coverage,
            density,
        }
    }
}

/// Guides moved by a simulation, resampled for upload.
#[derive(Debug)]
pub(crate) struct StrandPose {
    /// Names this pose to the upload; never 0, which stands for the rest shape.
    pub(crate) serial: u64,
    pub(crate) points: Vec<[f32; 4]>,
    center: Vec3,
    radius: f32,
}

#[derive(Debug, Default)]
struct PoseSlot {
    serial: u64,
    pose: Option<Arc<StrandPose>>,
}

/// Why [`StrandGroom::set_guides`] refused a pose. The previous pose stays.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum StrandPoseError {
    /// The pose must hold one position per authored guide point.
    #[error("the pose has {given} points; the groom has {expected}")]
    PointCount {
        /// Points in the pose.
        given: usize,
        /// Points in the groom.
        expected: usize,
    },
    /// A position is NaN or infinite.
    #[error("point {0} of the pose is not finite")]
    NotFinite(usize),
}

/// A validated groom resampled once at attachment time. Share it across card instances with an
/// `Arc`; an instance whose guides move on their own takes a [`StrandGroom::fork`].
#[derive(Debug)]
pub struct StrandGroom {
    pub(crate) points: Vec<[f32; 4]>,
    /// Authored guide points, in the asset's order.
    rest: Vec<Vec3>,
    /// Start of each authored guide in `rest`, plus the total.
    offsets: Vec<u32>,
    /// Where each entry of `points` lies: the rest point before it and the mix toward the next.
    samples: Vec<(u32, f32)>,
    /// Added to the extent of the guides to enclose every fiber.
    margin: f32,
    pose: Mutex<PoseSlot>,
    pub(crate) neighbors: Vec<u32>,
    pub(crate) interpolation: GroomInterpolation,
    pub(crate) shading: GroomShading,
    center: Vec3,
    radius: f32,
}

/// World-space culling sphere and the stretch applied to fiber widths.
pub(crate) struct GroomBounds {
    pub(crate) center: Vec3,
    pub(crate) radius: f32,
    pub(crate) scale: f32,
}

impl StrandGroom {
    /// Resamples each guide by length and selects a nearby guide from the same authored group.
    #[tracing::instrument(name = "prepare_strand_groom", skip_all, fields(guides = asset.guides.len()))]
    pub fn from_asset(asset: &GroomAsset) -> Result<Self, GroomError> {
        let data = GroomDerivedData::from_groom(asset)?;
        let n = asset.guides.len();
        let mut lo = Vec3::splat(f32::MAX);
        let mut hi = Vec3::splat(-f32::MAX);
        let mut max_width = 0.0f32;
        for (p, &width) in data.positions.iter().zip(&data.widths) {
            lo = lo.min(Vec3::from(*p));
            hi = hi.max(Vec3::from(*p));
            max_width = max_width.max(width);
        }
        // Scatter the prefix across the scalp even if the imported curves follow a parting in order.
        let mut order: Vec<_> = (0..n).collect();
        order.sort_unstable_by_key(|&i| {
            let mut h = (i as u32).wrapping_add(asset.interpolation.seed as u32);
            h = (h ^ (h >> 16)).wrapping_mul(0x7feb352d);
            (h ^ (h >> 15)).wrapping_mul(0x846ca68b)
        });
        let mut points = Vec::with_capacity(n * (SEGMENTS + 1));
        let mut samples = Vec::with_capacity(n * (SEGMENTS + 1));
        for &i in &order {
            let start = data.guide_offsets[i] as usize;
            let end = data.guide_offsets[i + 1] as usize;
            let arc = &data.arc_params[start..end];
            let point = |k| Vec3::from(data.positions[k]).extend(data.widths[k]);
            points.push(point(start).to_array());
            samples.push((start as u32, 0.0));
            let mut j = 1;
            for s in 1..SEGMENTS {
                let t = s as f32 / SEGMENTS as f32;
                while j + 1 < arc.len() && arc[j] < t {
                    j += 1;
                }
                let mix = ((t - arc[j - 1]) / (arc[j] - arc[j - 1]).max(f32::EPSILON)).clamp(0.0, 1.0);
                points.push(Vec4::lerp(point(start + j - 1), point(start + j), mix).to_array());
                samples.push(((start + j - 1) as u32, mix));
            }
            points.push(point(end - 1).to_array());
            samples.push((end as u32 - 2, 1.0));
        }
        let axis = (hi - lo).max_position();
        let root = |i: usize| Vec3::from(asset.guides[order[i]].points[0]);
        let group = |i: usize| &asset.guides[order[i]].group;
        let mut spatial: Vec<_> = (0..n).collect();
        spatial.sort_unstable_by(|&i, &j| {
            group(i)
                .cmp(group(j))
                .then_with(|| root(i)[axis].total_cmp(&root(j)[axis]))
        });
        let mut neighbors = vec![0; n];
        for (rank, &i) in spatial.iter().enumerate() {
            let adjacent = &spatial[rank.saturating_sub(4)..(rank + 5).min(n)];
            neighbors[i] = adjacent
                .iter()
                .copied()
                .filter(|&j| j != i && group(j) == group(i))
                .min_by(|&a, &b| {
                    root(i)
                        .distance_squared(root(a))
                        .total_cmp(&root(i).distance_squared(root(b)))
                })
                .unwrap_or(i) as u32;
        }
        Ok(Self {
            points,
            rest: data.positions.iter().map(|&p| Vec3::from(p)).collect(),
            offsets: data.guide_offsets,
            samples,
            margin: asset.interpolation.root_radius_m + max_width * 0.5,
            pose: Mutex::default(),
            neighbors,
            interpolation: asset.interpolation,
            shading: asset.shading,
            center: lo * 0.5 + hi * 0.5,
            radius: (hi * 0.5 - lo * 0.5).length() + asset.interpolation.root_radius_m + max_width * 0.5,
        })
    }

    /// The authored guide points in groom space, guide after guide in the asset's order.
    pub fn rest_guides(&self) -> &[Vec3] {
        &self.rest
    }

    /// Start of each guide in [`Self::rest_guides`], plus the point count.
    pub fn guide_offsets(&self) -> &[u32] {
        &self.offsets
    }

    /// A copy at the rest shape whose pose is independent of this one.
    pub fn fork(&self) -> Self {
        Self {
            points: self.points.clone(),
            rest: self.rest.clone(),
            offsets: self.offsets.clone(),
            samples: self.samples.clone(),
            margin: self.margin,
            pose: Mutex::default(),
            neighbors: self.neighbors.clone(),
            interpolation: self.interpolation,
            shading: self.shading,
            center: self.center,
            radius: self.radius,
        }
    }

    /// Moves the guides: one groom-space position per entry of [`Self::rest_guides`]. Every
    /// instance that shares this groom follows from its next frame on. Widths keep their
    /// authored values, and fibers keep their offsets from the guides.
    ///
    /// # Errors
    /// [`StrandPoseError`] for a wrong point count or a non-finite position.
    pub fn set_guides(&self, guides: &[Vec3]) -> Result<(), StrandPoseError> {
        if guides.len() != self.rest.len() {
            return Err(StrandPoseError::PointCount {
                given: guides.len(),
                expected: self.rest.len(),
            });
        }
        let mut lo = Vec3::splat(f32::MAX);
        let mut hi = Vec3::splat(-f32::MAX);
        for (i, &p) in guides.iter().enumerate() {
            if !p.is_finite() {
                return Err(StrandPoseError::NotFinite(i));
            }
            lo = lo.min(p);
            hi = hi.max(p);
        }
        let mut slot = self.pose.lock().unwrap_or_else(PoisonError::into_inner);
        // Reuse the last buffer unless a frame still reads it.
        let mut points = slot
            .pose
            .take()
            .and_then(|pose| Arc::try_unwrap(pose).ok())
            .map(|pose| pose.points)
            .unwrap_or_default();
        points.clear();
        points.extend(self.samples.iter().zip(&self.points).map(|(&(at, mix), rest)| {
            let at = at as usize;
            guides[at].lerp(guides[at + 1], mix).extend(rest[3]).to_array()
        }));
        slot.serial += 1;
        slot.pose = Some(Arc::new(StrandPose {
            serial: slot.serial,
            points,
            center: lo * 0.5 + hi * 0.5,
            radius: (hi * 0.5 - lo * 0.5).length() + self.margin,
        }));
        Ok(())
    }

    /// Returns to the authored shape.
    pub fn clear_pose(&self) {
        self.pose.lock().unwrap_or_else(PoisonError::into_inner).pose = None;
    }

    /// Whether [`Self::set_guides`] moved the guides since the last [`Self::clear_pose`].
    pub fn is_posed(&self) -> bool {
        self.pose().is_some()
    }

    pub(crate) fn pose(&self) -> Option<Arc<StrandPose>> {
        self.pose
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .pose
            .clone()
    }

    /// Fiber count at the closest LOD, bounded by the renderer's working-set limit.
    pub fn strand_count(&self) -> u32 {
        (self.neighbors.len() as u32 * self.interpolation.strands_per_guide).min(MAX_RENDER_STRANDS)
    }

    pub(crate) fn bounds(&self, pose: Option<&StrandPose>, model: Mat4) -> GroomBounds {
        let (center, radius) = pose.map_or((self.center, self.radius), |p| (p.center, p.radius));
        let x = model.x_axis.truncate();
        let y = model.y_axis.truncate();
        let z = model.z_axis.truncate();
        let xy = x.dot(y).abs();
        let xz = x.dot(z).abs();
        let yz = y.dot(z).abs();
        // The maximum absolute row sum of AᵀA bounds squared stretch, including shear.
        // For orthogonal axes the off-diagonal terms vanish, preserving the usual TRS radius.
        let scale = (x.length_squared() + xy + xz)
            .max(y.length_squared() + xy + yz)
            .max(z.length_squared() + xz + yz)
            .sqrt();
        GroomBounds {
            center: model.transform_point3(center),
            radius: (radius * scale).max(0.0001),
            scale,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unequal_segments_keep_arc_length_end_widths_and_guide_groups() {
        let mut asset =
            GroomAsset::from_ron(include_str!("../../../../docs/formats/groom.example.groom.ron"))
                .expect("example groom");
        asset.guides[0].points = vec![[0., 0., 0.], [0., 0.01, 0.], [0., 1., 0.], [0., 1., 0.]];
        asset.guides[0].widths = vec![0.01, 0.006, 0.002, 0.001];
        asset.guides[1].points = vec![[0.1, 0., 0.], [0.1, 1., 0.]];
        let groom = StrandGroom::from_asset(&asset).expect("valid guides");
        assert_eq!(groom.neighbors, [0, 1], "isolated groups keep their own guide");
        let path = groom
            .points
            .as_chunks::<{ SEGMENTS + 1 }>()
            .0
            .iter()
            .find(|g| g[0][0] == 0.0)
            .expect("first group");
        assert_eq!(path[0][3], 0.01);
        assert!((path[SEGMENTS / 2][1] - 0.5).abs() < 1e-6);
        assert_eq!(path[SEGMENTS], [0., 1., 0., 0.001]);
        assert_eq!(groom.strand_count(), 32);
    }

    #[test]
    fn invalid_or_empty_coverage_keeps_cards_and_large_grooms_are_bounded() {
        for (diameter, count) in [(f32::NAN, 100), (-10., 100), (f32::INFINITY, 0)] {
            let lod = StrandLod::from_pixels(diameter, count);
            assert_eq!((lod.strands, lod.card_coverage, lod.strand_coverage), (0, 1., 0.));
        }
        assert_eq!(
            StrandLod::from_pixels(f32::INFINITY, u32::MAX).strands,
            MAX_RENDER_STRANDS
        );
    }

    #[test]
    fn projected_bounds_enclose_sheared_guides_and_stay_tight_for_uniform_scale() {
        let mut asset =
            GroomAsset::from_ron(include_str!("../../../../docs/formats/groom.example.groom.ron"))
                .expect("example groom");
        asset.guides.truncate(1);
        asset.guides[0].points = vec![[-1.0, -1.0, 0.0], [1.0, 1.0, 0.0]];
        asset.guides[0].widths = vec![0.001; 2];
        asset.interpolation.root_radius_m = 0.0;
        let groom = StrandGroom::from_asset(&asset).expect("diagonal guide");
        let shear = Mat4::from_cols(Vec4::X, Vec4::new(1.0, 0.1, 0.0, 0.0), Vec4::Z, Vec4::W);
        let bounds = groom.bounds(None, shear);
        for &point in &asset.guides[0].points {
            let distance = shear.transform_point3(Vec3::from(point)).distance(bounds.center);
            assert!(
                distance <= bounds.radius,
                "guide at {distance} outside radius {}",
                bounds.radius
            );
        }
        let base = groom.bounds(None, Mat4::IDENTITY);
        let scaled = groom.bounds(
            None,
            Mat4::from_rotation_z(0.4) * Mat4::from_scale(Vec3::splat(2.0)),
        );
        assert!((scaled.radius - 2.0 * base.radius).abs() < 1e-5);
    }

    #[test]
    fn a_pose_moves_the_samples_and_bounds_and_clearing_it_restores_the_rest() {
        let asset = GroomAsset::from_ron(include_str!("../../../../docs/formats/groom.example.groom.ron"))
            .expect("example groom");
        let groom = StrandGroom::from_asset(&asset).expect("valid guides");
        let twin = groom.fork();
        assert!(!groom.is_posed());
        let shift = Vec3::new(3.0, -1.0, 0.5);
        let moved: Vec<Vec3> = groom.rest_guides().iter().map(|&p| p + shift).collect();
        groom.set_guides(&moved).expect("same point count");
        let first = groom.pose().expect("posed");
        for (now, rest) in first.points.iter().zip(&groom.points) {
            let step = Vec4::from(*now) - Vec4::from(*rest);
            assert!(
                step.distance(shift.extend(0.0)) < 1e-5,
                "sample moved by {step}, width kept"
            );
        }
        let rest = groom.bounds(None, Mat4::IDENTITY);
        let posed = groom.bounds(Some(&first), Mat4::IDENTITY);
        assert!(posed.center.distance(rest.center + shift) < 1e-5);
        assert!((posed.radius - rest.radius).abs() < 1e-5);

        // The rest shape as a pose has the bits of the unposed samples.
        groom.set_guides(&groom.rest).expect("same point count");
        let second = groom.pose().expect("posed");
        assert_eq!(second.points, groom.points);
        assert!(second.serial > first.serial && first.serial > 0);

        assert_eq!(
            groom.set_guides(&moved[1..]),
            Err(StrandPoseError::PointCount {
                given: moved.len() - 1,
                expected: moved.len()
            })
        );
        let mut broken = moved.clone();
        broken[2].y = f32::NAN;
        assert_eq!(groom.set_guides(&broken), Err(StrandPoseError::NotFinite(2)));
        assert_eq!(
            groom.pose().expect("kept").serial,
            second.serial,
            "a refusal keeps the pose"
        );
        assert!(!twin.is_posed(), "a fork has its own pose");
        groom.clear_pose();
        assert!(!groom.is_posed());
        groom.set_guides(&moved).expect("same point count");
        assert!(
            groom.pose().expect("posed").serial > second.serial,
            "serials are never reused"
        );
    }
}
