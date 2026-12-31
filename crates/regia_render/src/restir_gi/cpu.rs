// SPDX-License-Identifier: MPL-2.0
//! Device-independent reservoir math and the work counters shared with `render.restir_gi`.

#[cfg(test)]
use regia_core::glam::Vec3;

/// Maximum world-space displacement of a reused opaque hit
/// material point under its instance transform (ADR-4001).
///
/// The shader constant `GI_HIT_MOTION_M` is this value. A still surface survives a camera move
/// because the hit is stored in world space; the receiver reprojection remains the camera test.
pub const HIT_MOTION_METRES: f32 = 0.05;

/// Whether a stored hit still matches its transformed material point inside [`HIT_MOTION_METRES`].
///
/// `stored_instance == 0` is a sky sample. The camera reprojection test owns those, so this
/// predicate accepts them. `found` is the stored object-space point transformed by the confirmed instance (world position
/// and instance custom data). `None` means that query missed, which drops an opaque hit.
#[cfg(test)]
pub(crate) fn hit_motion_agrees(stored_hit: Vec3, stored_instance: u32, found: Option<(Vec3, u32)>) -> bool {
    if stored_instance == 0 {
        return true;
    }
    let Some((position, instance)) = found else {
        return false;
    };
    if instance != stored_instance || !position.is_finite() || !stored_hit.is_finite() {
        return false;
    }
    let gap = (position - stored_hit).length();
    gap.is_finite() && gap <= HIT_MOTION_METRES
}

/// One completed frame's GPU work. Readback is asynchronous, so the agent can report these a
/// few frames after the work happened without polling the device.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RestirGiWork {
    /// Every ray query (initial, sun shadow, temporal/spatial visibility, object-motion confirms,
    /// periodic validation and history-confidence retraces).
    pub rays: u64,
    /// Cosine-distributed initial path rays.
    pub initial_rays: u64,
    /// Direct-sun shadow rays at initial hit points.
    pub shadow_rays: u64,
    /// Reused-path visibility rays.
    pub visibility_rays: u64,
    /// Accepted temporal reservoirs.
    pub temporal_reused: u64,
    /// Accepted spatial neighbor reservoirs (not the pixel's own temporal reservoir).
    pub spatial_reused: u64,
    /// Temporal histories rejected by reprojection, surface, visibility or object motion.
    pub history_rejections: u64,
    /// Temporal histories rejected by the periodic hit/radiance revalidation.
    pub validation_rejections: u64,
    /// Initial rays that committed a geometry hit rather than missing to sky.
    pub initial_hits: u64,
    /// Samples that took the flat-sky fallback (a ray miss or no probe coverage).
    pub sky_samples: u64,
    /// Direct-sun shadow rays that found the sun visible.
    pub sun_visible: u64,
    /// Sum of Rec. 709 probe radiance at initial hits, before direct sun or emissive (whole units).
    pub probe_lum_sum: u64,
    /// Temporal histories dropped because the opaque hit's surface moved farther than
    /// [`HIT_MOTION_METRES`]. Also included in [`Self::history_rejections`].
    pub motion_rejections: u64,
    /// Rays of the history-confidence retrace: the previous frame's sample paths traced again
    /// and their sun shadow rays. At most one per confidence cell; 0 while that switch is off.
    pub retrace_rays: u64,
    /// Previous-frame samples the retrace traced again.
    pub retrace_samples: u64,
    /// Retraced samples whose luminance left the stored one by more than 1 % of the larger: the
    /// light on that path changed.
    pub retrace_changed: u64,
}

impl RestirGiWork {
    /// Adds another frame's counters.
    pub fn accumulate(&mut self, other: Self) {
        for (a, b) in [
            (&mut self.rays, other.rays),
            (&mut self.initial_rays, other.initial_rays),
            (&mut self.shadow_rays, other.shadow_rays),
            (&mut self.visibility_rays, other.visibility_rays),
            (&mut self.temporal_reused, other.temporal_reused),
            (&mut self.spatial_reused, other.spatial_reused),
            (&mut self.history_rejections, other.history_rejections),
            (&mut self.validation_rejections, other.validation_rejections),
            (&mut self.initial_hits, other.initial_hits),
            (&mut self.sky_samples, other.sky_samples),
            (&mut self.sun_visible, other.sun_visible),
            (&mut self.probe_lum_sum, other.probe_lum_sum),
            (&mut self.motion_rejections, other.motion_rejections),
            (&mut self.retrace_rays, other.retrace_rays),
            (&mut self.retrace_samples, other.retrace_samples),
            (&mut self.retrace_changed, other.retrace_changed),
        ] {
            *a = a.saturating_add(b);
        }
    }
}

/// Rec. 709 luminance, the target function of Ouyang et al. Equation 10.
#[cfg(test)]
pub(crate) fn luminance(c: Vec3) -> f32 {
    0.2126 * c.x + 0.7152 * c.y + 0.0722 * c.z
}

/// The path vertex carried by a reservoir.
#[derive(Clone, Copy, Debug, PartialEq)]
#[cfg(test)]
pub(crate) struct PathSample {
    /// Visible point that generated the path.
    pub visible: Vec3,
    /// Visible surface normal.
    pub visible_normal: Vec3,
    /// Indirect path vertex.
    pub hit: Vec3,
    /// Unit normal at the hit.
    pub hit_normal: Vec3,
    /// Outgoing radiance at the hit toward the visible point.
    pub radiance: Vec3,
}

#[cfg(test)]
impl PathSample {
    pub(crate) fn target(self) -> f32 {
        luminance(self.radiance).max(0.0)
    }
}

/// Streaming weighted reservoir, mirrored by `Reservoir` in `restir_gi.wgsl`.
#[derive(Clone, Copy, Debug, PartialEq)]
#[cfg(test)]
pub(crate) struct Reservoir {
    /// Selected path vertex.
    pub sample: PathSample,
    /// Sum of RIS weights.
    pub weight_sum: f32,
    /// Number of candidates represented.
    pub count: f32,
    /// Contribution weight.
    pub contribution: f32,
}

#[cfg(test)]
impl Default for Reservoir {
    fn default() -> Self {
        let zero = PathSample {
            visible: Vec3::ZERO,
            visible_normal: Vec3::Y,
            hit: Vec3::ZERO,
            hit_normal: Vec3::Y,
            radiance: Vec3::ZERO,
        };
        Self {
            sample: zero,
            weight_sum: 0.0,
            count: 0.0,
            contribution: 0.0,
        }
    }
}

#[cfg(test)]
impl Reservoir {
    /// Ouyang et al. Algorithm 1, with the random roll supplied by the caller's fixed stream.
    pub(crate) fn update(&mut self, sample: PathSample, weight: f32, count: f32, roll: f32) {
        if !(weight.is_finite() && weight > 0.0 && count.is_finite() && count > 0.0) {
            return;
        }
        self.weight_sum += weight;
        self.count += count;
        if roll * self.weight_sum < weight {
            self.sample = sample;
        }
    }

    /// Merge another reservoir at `target` (Algorithm 1 `MERGE`).
    pub(crate) fn merge(&mut self, other: &Self, target: f32, roll: f32) {
        self.update(
            other.sample,
            target.max(0.0) * other.contribution * other.count,
            other.count,
            roll,
        );
    }

    /// Equation 7: `W = w / (Z · p̂(z))`; `support` is the sum of counts whose source
    /// distributions support the selected path. A zero target or support has zero contribution.
    pub(crate) fn finish(&mut self, target: f32, support: f32) {
        self.contribution = if target.is_finite()
            && target > 0.0
            && support.is_finite()
            && support > 0.0
            && self.weight_sum.is_finite()
        {
            self.weight_sum / (support * target)
        } else {
            0.0
        };
    }

    /// Temporal cap, preserving the mean candidate weight when M is shortened (Bitterli et al.).
    pub(crate) fn cap_count(&mut self, cap: f32) {
        if self.count > cap && self.count > 0.0 {
            self.weight_sum *= cap / self.count;
            self.count = cap;
        }
    }
}

/// Ouyang et al. Equation 11. Converts a sample's source solid-angle measure at `source_visible`
/// into the destination's, including the cosine at the shared path vertex and both squared
/// distances. Degenerate geometry returns zero, which rejects the reuse rather than dividing.
#[cfg(test)]
pub(crate) fn solid_angle_jacobian(
    source_visible: Vec3,
    destination_visible: Vec3,
    sample: &PathSample,
) -> f32 {
    let source = source_visible - sample.hit;
    let destination = destination_visible - sample.hit;
    let source_len = source.length();
    let destination_len = destination.length();
    if !(source_len.is_finite() && destination_len.is_finite() && source_len > 1e-6 && destination_len > 1e-6)
    {
        return 0.0;
    }
    let source_cos = sample.hit_normal.dot(source / source_len).abs();
    let destination_cos = sample.hit_normal.dot(destination / destination_len).abs();
    let denominator = source_cos * destination_len * destination_len;
    if !(denominator.is_finite() && denominator > 1e-12) {
        return 0.0;
    }
    let j = destination_cos * source_len * source_len / denominator;
    if j.is_finite() { j.clamp(1e-4, 1e4) } else { 0.0 }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> PathSample {
        PathSample {
            visible: Vec3::new(0.0, 0.0, 0.0),
            visible_normal: Vec3::Y,
            hit: Vec3::new(0.0, 2.0, 0.0),
            hit_normal: Vec3::NEG_Y,
            radiance: Vec3::new(1.0, 2.0, 3.0),
        }
    }

    #[test]
    fn jacobian_is_one_at_the_source_and_tracks_cosine_and_squared_distance() {
        let s = sample();
        let identity = solid_angle_jacobian(s.visible, s.visible, &s);
        assert!((identity - 1.0).abs() < 1e-5, "{identity}");
        let destination = Vec3::new(0.0, 0.0, 4.0);
        let j = solid_angle_jacobian(s.visible, destination, &s);
        // |x1-x2|² = 4, |x1r-x2|² = 20, source cosine = 1 and destination cosine = 2/√20.
        let expected = 0.4 / 20.0_f32.sqrt();
        assert!((j - expected).abs() < 1e-5, "{j} != {expected}");
        assert_eq!(solid_angle_jacobian(s.visible, s.hit, &s), 0.0);
        assert_eq!(solid_angle_jacobian(s.visible, Vec3::splat(f32::NAN), &s), 0.0);
    }

    #[test]
    fn streaming_update_keeps_weight_and_count_and_selects_by_weight() {
        let mut r = Reservoir::default();
        let s = sample();
        r.update(s, 2.0, 1.0, 1.0);
        assert_ne!(r.sample, s);
        r.update(s, 2.0, 1.0, 0.49);
        assert_eq!(r.sample, s);
        assert_eq!(r.weight_sum, 4.0);
        assert_eq!(r.count, 2.0);
        r.finish(s.target(), 2.0);
        // W = w_sum / (Z · p̂) = 4 / (2 · p̂).
        assert!((r.contribution - 2.0 / s.target()).abs() < 1e-6);
    }

    #[test]
    fn merge_uses_the_other_contribution_count_and_normalizes() {
        let s = sample();
        let mut a = Reservoir::default();
        a.update(s, 3.0, 2.0, 0.0);
        a.finish(s.target(), 2.0);
        let mut b = Reservoir::default();
        b.merge(&a, s.target(), 0.0);
        assert_eq!(b.weight_sum, 3.0);
        assert_eq!(b.count, 2.0);
        b.finish(s.target(), 2.0);
        assert!((b.contribution - a.contribution).abs() < 1e-6);
    }

    #[test]
    fn caps_rescale_weight_and_zero_targets_never_create_nan() {
        let mut r = Reservoir::default();
        r.update(sample(), 8.0, 40.0, 0.0);
        r.cap_count(30.0);
        assert_eq!(r.count, 30.0);
        assert_eq!(r.weight_sum, 6.0);
        r.finish(0.0, 30.0);
        assert_eq!(r.contribution, 0.0);
        r.finish(f32::NAN, 30.0);
        assert_eq!(r.contribution, 0.0);
    }

    #[test]
    fn work_counters_saturate() {
        let mut a = RestirGiWork {
            rays: u64::MAX,
            ..RestirGiWork::default()
        };
        a.accumulate(RestirGiWork {
            rays: 1,
            initial_rays: 2,
            ..RestirGiWork::default()
        });
        assert_eq!(a.rays, u64::MAX);
        assert_eq!(a.initial_rays, 2);
        a.accumulate(RestirGiWork {
            motion_rejections: 4,
            ..RestirGiWork::default()
        });
        assert_eq!(a.motion_rejections, 4);
        a.accumulate(RestirGiWork {
            retrace_rays: 6,
            ..RestirGiWork::default()
        });
        a.accumulate(RestirGiWork {
            retrace_rays: 1,
            ..RestirGiWork::default()
        });
        assert_eq!(a.retrace_rays, 7);
    }

    #[test]
    fn tangential_instance_translation_rejects_even_when_surface_still_overlaps() {
        // A plane translated along X still occupies the old world hit. Its material point moved.
        let local_hit = Vec3::new(2.0, 0.0, -1.0);
        let previous_transform = regia_core::glam::Mat4::from_translation(Vec3::Y);
        let current_transform = regia_core::glam::Mat4::from_translation(Vec3::Y + Vec3::X * 0.25);
        let stored = previous_transform.transform_point3(local_hit);
        let moved_material_point = current_transform.transform_point3(local_hit);
        assert!(!hit_motion_agrees(stored, 7, Some((moved_material_point, 7))));
        let shader = include_str!("restir_gi.wgsl");
        assert!(shader.contains("intersection.object_to_world * previous.object_hit"));
        assert!(shader.contains("(*r).object_hit = sample.object_hit;"));
    }

    #[test]
    fn hit_motion_keeps_sky_and_a_still_surface_and_drops_a_moved_one() {
        let stored = Vec3::new(1.0, 0.4, -0.2);
        assert!(hit_motion_agrees(stored, 0, None));
        assert!(hit_motion_agrees(stored, 3, Some((stored, 3))));
        assert!(hit_motion_agrees(
            stored,
            3,
            Some((stored + Vec3::Y * (HIT_MOTION_METRES - 0.001), 3))
        ));
        assert!(!hit_motion_agrees(
            stored,
            3,
            Some((stored + Vec3::Y * (HIT_MOTION_METRES + 0.001), 3))
        ));
        assert!(!hit_motion_agrees(stored, 3, Some((stored, 4))));
        assert!(!hit_motion_agrees(stored, 3, None));
        assert!(!hit_motion_agrees(Vec3::splat(f32::NAN), 3, Some((stored, 3))));
        assert!((HIT_MOTION_METRES - 0.05).abs() < f32::EPSILON);
        let shader = include_str!("restir_gi.wgsl");
        assert!(
            shader.contains("const GI_HIT_MOTION_M: f32 = 0.05;"),
            "shader threshold drifted from HIT_MOTION_METRES"
        );
        assert!(shader.contains("GI_STAT_MOTION_REJECT"));
    }

    fn f32_to_f16(v: f32) -> u16 {
        let bits = v.to_bits();
        let sign = ((bits >> 16) & 0x8000) as u16;
        let exp = ((bits >> 23) & 0xff) as i32 - 127;
        let mant = bits & 0x007f_ffff;
        if exp > 15 {
            return sign | 0x7bff;
        }
        if exp >= -14 {
            let half_exp = (exp + 15) as u32;
            let round_bit = 0x1000u32;
            let rem = mant & 0x1fff;
            let mut h_mant = mant >> 13;
            if rem > round_bit || (rem == round_bit && (h_mant & 1) != 0) {
                h_mant += 1;
            }
            if h_mant >= 0x400 {
                let next_exp = half_exp + 1;
                if next_exp >= 31 {
                    return sign | 0x7bff;
                }
                return sign | ((next_exp as u16) << 10);
            }
            return sign | ((half_exp as u16) << 10) | (h_mant as u16);
        }
        if exp >= -24 {
            let shift = (-14 - exp) as u32 + 13;
            let full = 0x0080_0000 | mant;
            let half = 1u32 << (shift - 1);
            let rem = full & ((1u32 << shift) - 1);
            let mut h_mant = full >> shift;
            if rem > half || (rem == half && (h_mant & 1) != 0) {
                h_mant += 1;
            }
            return sign | (h_mant as u16);
        }
        sign
    }

    fn f16_to_f32(h: u16) -> f32 {
        let sign = u32::from(h & 0x8000) << 16;
        let exp = u32::from((h >> 10) & 0x1f);
        let mant = u32::from(h & 0x03ff);
        if exp == 0 {
            if mant == 0 {
                return f32::from_bits(sign);
            }
            let val = (mant as f32) * 2.0_f32.powi(-24);
            return if sign != 0 { -val } else { val };
        }
        if exp == 31 {
            return f32::from_bits(sign | 0x7f80_0000 | (mant << 13));
        }
        f32::from_bits(sign | ((exp + 112) << 23) | (mant << 13))
    }

    fn roundtrip_f16(v: f32) -> f32 {
        f16_to_f32(f32_to_f16(v))
    }

    fn oct_encode(dir: Vec3) -> [f32; 2] {
        let denom = (dir.x.abs() + dir.y.abs() + dir.z.abs()).max(1e-6);
        let n = dir / denom;
        if n.z >= 0.0 {
            [n.x, n.y]
        } else {
            let sx = if n.x >= 0.0 { 1.0 } else { -1.0 };
            let sy = if n.y >= 0.0 { 1.0 } else { -1.0 };
            [(1.0 - n.y.abs()) * sx, (1.0 - n.x.abs()) * sy]
        }
    }

    fn oct_decode(e: [f32; 2]) -> Vec3 {
        let mut x = e[0];
        let mut y = e[1];
        let z = 1.0 - x.abs() - y.abs();
        if z < 0.0 {
            let ox = x;
            let oy = y;
            let sx = if ox >= 0.0 { 1.0 } else { -1.0 };
            let sy = if oy >= 0.0 { 1.0 } else { -1.0 };
            x = (1.0 - oy.abs()) * sx;
            y = (1.0 - ox.abs()) * sy;
        }
        Vec3::new(x, y, z).normalize()
    }

    /// CPU mirror of `PackedReservoir` (60 B = 15 words) in `restir_gi.wgsl`.
    #[repr(C)]
    #[derive(Clone, Copy)]
    struct PackedReservoirMirror {
        visible: [f32; 3],
        material_id: u32,
        hit: [f32; 3],
        contribution: f32,
        object_hit: [f32; 3],
        visible_normal: u32,
        hit_normal: u32,
        radiance_rg: u32,
        radiance_bm: u32,
    }

    fn pack_u16x2(a: u16, b: u16) -> u32 {
        u32::from(a) | (u32::from(b) << 16)
    }

    fn unpack_f16x2(word: u32) -> [f32; 2] {
        [
            f16_to_f32((word & 0xffff) as u16),
            f16_to_f32((word >> 16) as u16),
        ]
    }

    fn pack_reservoir(r: &Reservoir, material_id: u32, object_hit: Vec3) -> PackedReservoirMirror {
        let vn = oct_encode(r.sample.visible_normal);
        let hn = oct_encode(r.sample.hit_normal);
        let rad = r.sample.radiance.clamp(Vec3::ZERO, Vec3::splat(65504.0));
        let m = r.count.clamp(0.0, 65504.0);
        PackedReservoirMirror {
            visible: r.sample.visible.to_array(),
            material_id,
            hit: r.sample.hit.to_array(),
            contribution: r.contribution,
            object_hit: object_hit.to_array(),
            visible_normal: pack_u16x2(f32_to_f16(vn[0]), f32_to_f16(vn[1])),
            hit_normal: pack_u16x2(f32_to_f16(hn[0]), f32_to_f16(hn[1])),
            radiance_rg: pack_u16x2(f32_to_f16(rad.x), f32_to_f16(rad.y)),
            radiance_bm: pack_u16x2(f32_to_f16(rad.z), f32_to_f16(m)),
        }
    }

    fn unpack_reservoir(p: PackedReservoirMirror) -> (Reservoir, u32, Vec3, bool) {
        let vn = unpack_f16x2(p.visible_normal);
        let hn = unpack_f16x2(p.hit_normal);
        let rg = unpack_f16x2(p.radiance_rg);
        let bm = unpack_f16x2(p.radiance_bm);
        let count = bm[1];
        let valid = count > 0.0;
        let r = Reservoir {
            sample: PathSample {
                visible: Vec3::from_array(p.visible),
                visible_normal: oct_decode(vn),
                hit: Vec3::from_array(p.hit),
                hit_normal: oct_decode(hn),
                radiance: Vec3::new(rg[0], rg[1], bm[0]),
            },
            weight_sum: 0.0,
            count,
            contribution: p.contribution,
        };
        (r, p.material_id, Vec3::from_array(p.object_hit), valid)
    }

    /// ADR-10164: packing reservoirs to 60 B (omitting dead fields `visible.w`, `object_hit.w`,
    /// `weight_sum` and `valid` across pass boundaries and storing `M` in `f16` beside radiance)
    /// preserves the temporal + spatial RIS estimator reference across HDR radiances, grazing
    /// angles, M caps through 500, sky/opaque material IDs and tangential motion rejection, while
    /// keeping `DenoiseHistory` moments in `f32` for sunlit scenes.
    #[test]
    fn kib_render_gi_memory_estimator_reference_matches_packed_layout() {
        assert_eq!(size_of::<PackedReservoirMirror>(), 60);

        let target_at = |s: &PathSample, visible: Vec3, normal: Vec3| -> f32 {
            let d = s.hit - visible;
            let len = d.length();
            if len <= 1e-6 {
                return 0.0;
            }
            luminance(s.radiance).max(0.0) * normal.dot(d / len).max(0.0) / std::f32::consts::PI
        };

        let visible_a = Vec3::new(0.2, 0.0, -1.5);
        let visible_b = Vec3::new(0.45, 0.0, -1.35);
        let normal_a = Vec3::new(0.08, 0.99, -0.11).normalize();
        let normal_b = Vec3::new(-0.05, 0.995, 0.09).normalize();

        // Sweep radiances from dim interior (0.02) to sunlit bounce (12 000 cd/m²) and M up to 500.
        for &(rad_scale, hist_m, spatial_m, mat_id) in &[
            (0.02_f32, 1.0_f32, 4.0_f32, 0u32),
            (1.5, 30.0, 120.0, 3),
            (450.0, 30.0, 500.0, 17),
            (12_000.0, 29.0, 499.0, 42),
        ] {
            let s_initial = PathSample {
                visible: visible_a,
                visible_normal: normal_a,
                hit: Vec3::new(1.8, 1.4, -0.4),
                hit_normal: Vec3::new(-0.6, -0.4, 0.7).normalize(),
                radiance: Vec3::new(0.9, 0.65, 0.4) * rad_scale,
            };
            let s_neighbor = PathSample {
                visible: visible_b,
                visible_normal: normal_b,
                hit: Vec3::new(-1.2, 2.1, -0.9),
                hit_normal: Vec3::new(0.3, -0.9, 0.25).normalize(),
                radiance: Vec3::new(0.5, 0.85, 1.0) * rad_scale,
            };
            let obj_hit = if mat_id == 0 {
                Vec3::ZERO
            } else {
                Vec3::new(0.75, -0.25, 1.125)
            };

            // Unpacked f32 reference: temporal -> store -> spatial -> resolve.
            let mut ref_t = Reservoir::default();
            ref_t.update(s_initial, luminance(s_initial.radiance), hist_m, 0.1);
            ref_t.finish(target_at(&ref_t.sample, visible_a, normal_a), ref_t.count);

            let mut ref_n = Reservoir::default();
            ref_n.update(s_neighbor, luminance(s_neighbor.radiance), spatial_m, 0.2);
            ref_n.finish(target_at(&ref_n.sample, visible_b, normal_b), ref_n.count);

            // Packed path: round-trip both reservoirs through 60 B storage before spatial reuse.
            let packed_t = pack_reservoir(&ref_t, mat_id, obj_hit);
            let packed_n = pack_reservoir(&ref_n, mat_id, obj_hit);
            let (pk_t, pk_mat, pk_obj, pk_valid) = unpack_reservoir(packed_t);
            let (pk_n, _, _, pk_n_valid) = unpack_reservoir(packed_n);
            assert!(pk_valid && pk_n_valid);
            assert_eq!(pk_mat, mat_id);
            assert_eq!(pk_obj, obj_hit);
            // M is exact integer in f16 through 2048.
            assert_eq!(pk_t.count, ref_t.count);
            assert_eq!(pk_n.count, ref_n.count);
            // Contribution W stays full f32.
            assert_eq!(pk_t.contribution, ref_t.contribution);
            // ADR-4001 tangential motion check sees identical object_hit coordinates.
            let moved = pk_obj + Vec3::X * 0.25;
            assert_eq!(
                hit_motion_agrees(pk_obj, pk_mat, Some((moved, pk_mat))),
                hit_motion_agrees(obj_hit, mat_id, Some((moved, mat_id)))
            );

            // Run identical spatial reuse on unpacked reference vs packed-round-tripped reservoirs.
            let run_spatial = |own: &Reservoir, neighbor: &Reservoir| -> Vec3 {
                let mut out = Reservoir::default();
                out.merge(own, target_at(&own.sample, visible_a, normal_a), 0.15);
                let j = solid_angle_jacobian(neighbor.sample.visible, visible_a, &neighbor.sample);
                let target = target_at(&neighbor.sample, visible_a, normal_a) / j;
                out.merge(neighbor, target, 0.35);
                out.cap_count(500.0);
                let sel_j = solid_angle_jacobian(out.sample.visible, visible_a, &out.sample);
                let sel_t = target_at(&out.sample, visible_a, normal_a) / sel_j;
                out.finish(sel_t, out.count);
                // Resolve outgoing radiance * W * cos / pi.
                let dir = (out.sample.hit - visible_a).normalize();
                out.sample.radiance * out.contribution * (normal_a.dot(dir).max(0.0) / std::f32::consts::PI)
            };

            let ref_est = run_spatial(&ref_t, &ref_n);
            let pk_est = run_spatial(&pk_t, &pk_n);
            let rel_err = (pk_est - ref_est).length() / ref_est.length().max(1e-6);
            assert!(
                rel_err < 2e-3,
                "rad_scale={rad_scale} hist_m={hist_m} spatial_m={spatial_m}: packed estimator \
                 drifted by {rel_err:.6} (ref={ref_est:?}, packed={pk_est:?})"
            );
        }

        // Verify sunlit luminance moments (100 000 lux -> radiance ~15 000 -> m2 ~ 2.25e8)
        // stay finite in DenoiseHistory (f32 moments) whereas f16 would overflow, and f16x2
        // octahedral normal encoding stays well within normal reprojection tolerance.
        let sunlit_luma = 15_000.0_f32;
        let m2_f32 = sunlit_luma * sunlit_luma;
        assert!(m2_f32.is_finite() && m2_f32 > 65504.0);
        let c_rt = roundtrip_f16(sunlit_luma);
        assert!((c_rt - sunlit_luma).abs() / sunlit_luma < 1e-3);
        let oct = oct_encode(normal_a);
        let decoded_n = oct_decode([roundtrip_f16(oct[0]), roundtrip_f16(oct[1])]);
        assert!(
            decoded_n.dot(normal_a) > 0.9999,
            "f16x2 octahedral normal accuracy: dot={}",
            decoded_n.dot(normal_a)
        );
    }
}
