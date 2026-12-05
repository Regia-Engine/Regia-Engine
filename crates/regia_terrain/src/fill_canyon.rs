// SPDX-License-Identifier: MPL-2.0
//! Where the planet-shine fill on the ground takes the reduced occlusion (ADR-8412).
//!
//! The shared terrain colour pass multiplies the sky body's fill by an occlusion. By default it
//! is the full indirect stack (the heightfield cavity, the baked macro AO, the layers' ORM
//! occlusion and the screen-space AO, `vis` in `terrain.wgsl`). The canyon-scale visibility
//! (`min(macro AO, SSAO)`) suits a shadowless fill from a small disc better, but switched on for
//! the whole map it lifts every fill-lit trench and canyon floor too. [`FillCanyonScope`] picks
//! where it applies; [`fill_visibility`] and [`near_occluder_shade`] are the CPU mirrors of the
//! shader's pick and of its proxy weight (`mesh_occluder_shade`).

use regia_core::glam::{Vec2, Vec3};
use regia_render::{MAX_MESH_OCCLUDERS, MeshOccluderBlock};

/// Where the planet-shine fill's visibility is the canyon-scale occlusion only
/// (`TerrainSharedDraw::set_fill_canyon_scope`). The default, [`Self::Off`], keeps the full
/// indirect occlusion stack everywhere.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum FillCanyonScope {
    /// The full indirect occlusion stack everywhere (the default; the look before ADR-8412).
    #[default]
    Off,
    /// The canyon-scale macro AO and the SSAO only, on every fill-lit pixel of the map
    /// (`set_fill_canyon_visibility(true)`).
    MapWide,
    /// The canyon-scale occlusion only in the sun shade of a mesh occluder (a hull box sent as
    /// a `regia_render::MeshOccluder`), in proportion to [`near_occluder_shade`]; the full stack
    /// everywhere else, so trench and canyon floors away from the hulls keep their look.
    NearOccluders,
}

impl FillCanyonScope {
    /// Every scope, in the order of [`Self::NAMES`].
    pub const ALL: [Self; 3] = [Self::Off, Self::MapWide, Self::NearOccluders];

    /// The scopes' protocol names (`terrain.get_ground_look`'s `fill_canyon_scope`).
    pub const NAMES: [&'static str; 3] = ["off", "map_wide", "near_occluders"];

    /// The protocol name.
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::Off => Self::NAMES[0],
            Self::MapWide => Self::NAMES[1],
            Self::NearOccluders => Self::NAMES[2],
        }
    }

    /// The scope named `name` (one of [`Self::NAMES`]).
    #[must_use]
    pub fn from_name(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|s| s.name() == name)
    }

    /// The colour pass's `fill_dir.w` with a fill light on: 1 off, 2 map-wide, 3 near
    /// occluders (no uniform layout change; 0 stays "no fill").
    #[must_use]
    pub fn uniform_w(self) -> f32 {
        match self {
            Self::Off => 1.0,
            Self::MapWide => 2.0,
            Self::NearOccluders => 3.0,
        }
    }

    /// The scope stored as a small integer (the agent handle's atomic).
    #[must_use]
    pub(crate) fn to_u8(self) -> u8 {
        match self {
            Self::Off => 0,
            Self::MapWide => 1,
            Self::NearOccluders => 2,
        }
    }

    /// The inverse of [`Self::to_u8`]; anything else is [`Self::Off`].
    #[must_use]
    pub(crate) fn from_u8(v: u8) -> Self {
        match v {
            1 => Self::MapWide,
            2 => Self::NearOccluders,
            _ => Self::Off,
        }
    }
}

/// The fill's visibility on one ground pixel, CPU mirror of the colour pass's pick
/// (`terrain.wgsl`, the planet-shine block): `vis` is the full indirect stack, `macro_ao` and
/// `ssao` the canyon-scale terms, `occluder_weight` the pixel's [`near_occluder_shade`].
/// [`FillCanyonScope::Off`] returns `vis`, [`FillCanyonScope::MapWide`] `min(macro_ao, ssao)`,
/// and [`FillCanyonScope::NearOccluders`] moves linearly from `vis` (weight 0) to that
/// (weight 1).
#[must_use]
pub fn fill_visibility(
    scope: FillCanyonScope,
    vis: f32,
    macro_ao: f32,
    ssao: f32,
    occluder_weight: f32,
) -> f32 {
    let reduced = macro_ao.min(ssao);
    match scope {
        FillCanyonScope::Off => vis,
        FillCanyonScope::MapWide => reduced,
        FillCanyonScope::NearOccluders => {
            let w = occluder_weight.clamp(0.0, 1.0);
            if w > 0.0 { vis + (reduced - vis) * w } else { vis }
        }
    }
}

/// Edge softness of a shadow footprint: this share of the polygon's radius outside its edge.
const SHADE_SOFT: f32 = 0.25;

/// Softness floor, metres.
const SHADE_SOFT_MIN: f32 = 0.1;

/// Least box height (metres) the vertical fade uses.
const SHADE_MIN_HEIGHT: f32 = 0.5;

/// How much the ground point `p` lies in a mesh occluder's sun shade, `0..=1`: CPU mirror of
/// `mesh_occluder_shade` in `terrain.wgsl` on flat ground (the pass also moves a downhill point
/// along the sun first: [`near_occluder_shade_toward`]). Per occluder with a sun-shadow polygon (three or
/// more vertices: the sun at least ~3° up), 1 inside the polygon on its ground plane, falling
/// to 0 over a quarter of the polygon's radius (at least 0.1 m) outside its edge, and over one
/// to two box heights (top above the ground plane, at least 0.5 m) above or below the plane;
/// the largest over the occluders. 0 with no occluders or far from all of them.
///
/// An occluder with no polygon (the sun under ~3°, or below the horizon) takes its ground
/// footprint instead (ADR-10182, v0.6.0 KI-GI-003): the box projected straight down, grown by
/// the box height (at most twice the footprint's radius), with the same soft edge and vertical
/// fade, so the ground under and beside a hull still takes the lift at night.
#[must_use]
pub fn near_occluder_shade(block: &MeshOccluderBlock, p: [f32; 3]) -> f32 {
    near_occluder_shade_toward(block, p, [0.0, 1.0, 0.0])
}

/// [`near_occluder_shade`] with downhill slopes handled, the CPU mirror of `mesh_occluder_shade`
/// as the terrain pass runs it (ADR-10182, v0.6.0 KI-GI-003): a point below a proxy's ground
/// plane is first moved along `toward_sun` (unit or not; the frame's sun) to where its ray to the
/// sun crosses the plane, and that crossing is tested against the polygon, so a point downhill of
/// the box is in the shade exactly when the box blocks its sun (the shadow stretches down a slope).
/// A point on or above the plane is tested where it is, as before (uphill stays approximate: the
/// box may lie behind the point). The vertical fade still reads the point's own height. With the
/// sun under ~3° (or a zero direction) there is no move, and [`near_occluder_shade`] is this with
/// the sun straight up (the flat test).
#[must_use]
pub fn near_occluder_shade_toward(block: &MeshOccluderBlock, p: [f32; 3], toward_sun: [f32; 3]) -> f32 {
    let l = Vec3::from_array(toward_sun).normalize_or_zero();
    let p = Vec3::from_array(p);
    let count = block.count().min(MAX_MESH_OCCLUDERS);
    let listed = block.cell_mask(p);
    let mut cover = 0.0f32;
    for i in 0..count {
        if listed & (1 << i) == 0 {
            continue;
        }
        let [sx, sz, radius, ground_y] = block.shadow_bounds[i];
        let occ = &block.items[i];
        let depth: f32 = (0..3).map(|k| occ.axes[k][1].abs() * occ.axes[k][3]).sum();
        let tall = (occ.center[1] + depth - ground_y).max(SHADE_MIN_HEIGHT);
        let q = Vec2::new(p.x, p.z);
        if radius < 0.0 {
            let (sd, r) = footprint_sd(q, Vec2::new(occ.center[0], occ.center[2]), &occ.axes);
            if r < 1e-4 {
                continue;
            }
            let margin = tall.min(2.0 * r);
            let soft = (SHADE_SOFT * r).max(SHADE_SOFT_MIN);
            if sd + margin < -soft {
                continue;
            }
            let vertical = 1.0 - smoothstep(tall, 2.0 * tall, (p.y - ground_y).abs());
            cover = cover.max(smoothstep(-soft, 0.0, sd + margin) * vertical);
            continue;
        }
        // A point below the plane is tested where its ray to the sun crosses the plane (exact:
        // the box is above it); a point on or above the plane is tested where it is.
        let q = if l.y >= 0.05 && p.y < ground_y {
            q - Vec2::new(l.x, l.z) * ((p.y - ground_y) / l.y)
        } else {
            q
        };
        let soft = (SHADE_SOFT * radius).max(SHADE_SOFT_MIN);
        if q.distance(Vec2::new(sx, sz)) > radius + soft {
            continue;
        }
        let vertical = 1.0 - smoothstep(tall, 2.0 * tall, (p.y - ground_y).abs());
        if vertical <= 0.0 {
            continue;
        }
        let verts = ((occ.faces[1][3] + 0.5) as usize).min(6);
        let vertex = |j: usize| {
            let row = occ.shadow[j / 2];
            Vec2::new(row[(j % 2) * 2], row[(j % 2) * 2 + 1])
        };
        let mut sd = f32::MAX;
        for j in 0..verts {
            let (a, b) = (vertex(j), vertex((j + 1) % verts));
            let e = b - a;
            let inward = Vec2::new(-e.y, e.x) / e.length().max(1e-6);
            sd = sd.min((q - a).dot(inward));
        }
        cover = cover.max(smoothstep(-soft, 0.0, sd) * vertical);
    }
    cover
}

/// A box's ground footprint, its projection straight down onto XZ (CPU mirror of
/// `mesh_occluder_footprint_sd` in `terrain.wgsl`, ADR-10182): the zonotope of the three
/// half-axis vectors' XZ parts (`axes[k]`: unit axis xyz, half extent w) around the centre `c`.
/// Returns the signed distance of `q` to its edges (positive inside: the least margin over the
/// edge-normal slabs, as the polygon test measures) and its radius (the farthest vertex from
/// the centre). A vertical axis adds no slab.
fn footprint_sd(q: Vec2, c: Vec2, axes: &[[f32; 4]; 3]) -> (f32, f32) {
    let g = axes.map(|a| Vec2::new(a[0], a[2]) * a[3]);
    let d = q - c;
    let mut sd = f32::MAX;
    for gk in g {
        let len = gk.length();
        if len < 1e-4 {
            continue;
        }
        let n = Vec2::new(-gk.y, gk.x) / len;
        let s: f32 = g.iter().map(|gj| n.dot(*gj).abs()).sum();
        sd = sd.min(s - n.dot(d).abs());
    }
    let r = [
        g[0] + g[1] + g[2],
        g[0] + g[1] - g[2],
        g[0] - g[1] + g[2],
        g[0] - g[1] - g[2],
    ]
    .iter()
    .map(|v| v.length())
    .fold(0.0f32, f32::max);
    (sd, r)
}

/// WGSL `smoothstep`.
fn smoothstep(e0: f32, e1: f32, x: f32) -> f32 {
    let t = ((x - e0) / (e1 - e0)).clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

#[cfg(test)]
mod tests {
    use super::*;
    use regia_render::{MeshOccluder, OccluderLighting};

    #[test]
    fn off_keeps_the_full_stack() {
        for (vis, macro_ao, ssao, w) in [(0.31, 0.9, 1.0, 0.0), (0.31, 0.9, 1.0, 1.0), (0.8, 0.2, 0.5, 0.5)] {
            assert_eq!(fill_visibility(FillCanyonScope::Off, vis, macro_ao, ssao, w), vis);
        }
    }

    #[test]
    fn map_wide_is_the_canyon_scale_min_everywhere() {
        for w in [0.0, 0.4, 1.0] {
            assert_eq!(fill_visibility(FillCanyonScope::MapWide, 0.31, 0.9, 0.7, w), 0.7);
            assert_eq!(fill_visibility(FillCanyonScope::MapWide, 0.31, 0.6, 0.7, w), 0.6);
        }
    }

    #[test]
    fn near_occluders_moves_from_the_stack_to_the_reduced_term_with_the_weight() {
        let (vis, macro_ao, ssao) = (0.31, 0.9, 0.8);
        let at = |w: f32| fill_visibility(FillCanyonScope::NearOccluders, vis, macro_ao, ssao, w);
        assert_eq!(at(0.0), vis, "no occluder: the full stack, bit for bit");
        assert_eq!(at(-1.0), vis, "a negative weight is none");
        assert!((at(1.0) - 0.8).abs() < 1e-6, "under a hull: the reduced term");
        assert!((at(2.0) - 0.8).abs() < 1e-6, "the weight saturates at 1");
        let mut last = at(0.0);
        for k in 1..=20 {
            let v = at(k as f32 / 20.0);
            assert!(
                v >= last,
                "not monotonic at w = {}: {v} < {last}",
                k as f32 / 20.0
            );
            last = v;
        }
        // The reduced term may be the darker one (multi-bounce can lift `vis` above it): still
        // monotonic, now downward.
        let down = |w: f32| fill_visibility(FillCanyonScope::NearOccluders, 0.9, 0.5, 1.0, w);
        assert!(down(0.5) < down(0.0) && down(1.0) < down(0.5));
    }

    #[test]
    fn names_and_uniform_codes_round_trip() {
        for scope in FillCanyonScope::ALL {
            assert_eq!(FillCanyonScope::from_name(scope.name()), Some(scope));
            assert_eq!(FillCanyonScope::from_u8(scope.to_u8()), scope);
        }
        assert_eq!(FillCanyonScope::from_name("on"), None);
        assert_eq!(FillCanyonScope::default(), FillCanyonScope::Off);
        assert_eq!(FillCanyonScope::Off.uniform_w(), 1.0);
        assert_eq!(FillCanyonScope::MapWide.uniform_w(), 2.0);
        assert_eq!(FillCanyonScope::NearOccluders.uniform_w(), 3.0);
    }

    /// A 4 × 2 × 2 m hull standing on y = 0 at the origin, sun 45° up from +X.
    fn hull_block() -> MeshOccluderBlock {
        let hull = MeshOccluder {
            center: [0.0, 1.0, 0.0],
            axes: [[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]],
            half_extents: [2.0, 1.0, 1.0],
            albedo: [0.3, 0.3, 0.3],
            ground_y: 0.0,
            far_band: false,
        };
        let s = std::f32::consts::FRAC_1_SQRT_2;
        MeshOccluderBlock::build(
            &[hull],
            &OccluderLighting {
                toward_sun: [s, s, 0.0],
                sun: [0.0; 3],
                sky_ambient: [[0.0; 3]; 2],
                fill: Some([[-0.6, 0.6, 0.53], [1600.0; 3]]),
                eye: [0.0, 10.0, -20.0],
            },
        )
    }

    #[test]
    fn the_shade_weight_covers_the_hulls_sun_shadow_and_nothing_far() {
        let block = hull_block();
        assert_eq!(block.count(), 1);
        // Under the hull and on its shadow side (-X: the sun is toward +X).
        assert_eq!(near_occluder_shade(&block, [0.0, 0.0, 0.0]), 1.0);
        assert_eq!(near_occluder_shade(&block, [-3.0, 0.0, 0.0]), 1.0);
        // Sunlit ground on the sun side, far ground, and a trench floor 20 m down under the
        // shadow: none.
        assert_eq!(near_occluder_shade(&block, [6.0, 0.0, 0.0]), 0.0);
        assert_eq!(near_occluder_shade(&block, [60.0, 0.0, 40.0]), 0.0);
        assert_eq!(near_occluder_shade(&block, [-3.0, -20.0, 0.0]), 0.0);
        // No occluders: none.
        assert_eq!(
            near_occluder_shade(&MeshOccluderBlock::default(), [0.0, 0.0, 0.0]),
            0.0
        );
    }

    #[test]
    fn the_shade_weight_fades_monotonically_past_the_polygon_edge() {
        let block = hull_block();
        // Walk out along +Z from the hull's middle: the shadow's side edge is at z = 1.
        let mut last = 1.0;
        let mut saw_partial = false;
        for k in 0..=40 {
            let z = 0.5 + k as f32 * 0.05;
            let w = near_occluder_shade(&block, [-1.0, 0.0, z]);
            assert!(w <= last + 1e-6, "rises at z = {z}: {w} > {last}");
            saw_partial |= w > 0.0 && w < 1.0;
            last = w;
        }
        assert!(saw_partial, "no soft edge");
        assert_eq!(last, 0.0, "still shaded 2.5 m out");
    }

    /// The hull of `hull_block` under a sun `toward_sun` that casts no polygon.
    fn hull_block_toward(toward_sun: [f32; 3]) -> MeshOccluderBlock {
        let hull = MeshOccluder {
            center: [0.0, 1.0, 0.0],
            axes: [[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]],
            half_extents: [2.0, 1.0, 1.0],
            albedo: [0.3; 3],
            ground_y: 0.0,
            far_band: false,
        };
        MeshOccluderBlock::build(
            &[hull],
            &OccluderLighting {
                toward_sun,
                sun: [0.0; 3],
                sky_ambient: [[0.0; 3]; 2],
                fill: None,
                eye: [0.0, 10.0, -20.0],
            },
        )
    }

    /// v0.6.0 KI-GI-003 (ADR-10182): with the sun under ~3° (on the horizon, or below it at night)
    /// a box casts no sun-shadow polygon, and `NearOccluders` lifted nothing at all. The weight
    /// now falls back to the box's ground footprint grown by its height (2 m here): the ground
    /// under and beside the 4 × 2 m hull takes the full lift, the weight fades past that, and
    /// far ground and a trench floor 20 m down take none.
    #[test]
    fn a_low_sun_takes_the_footprint_grown_by_the_box_height() {
        for toward_sun in [
            [1.0, 0.0, 0.0],
            [0.6, -0.8, 0.0],
            [0.0, 0.03, 1.0],
            [0.0, -1.0, 0.0],
        ] {
            let block = hull_block_toward(toward_sun);
            assert!(block.shadow_bounds[0][2] < 0.0, "{toward_sun:?} casts no polygon");
            let at = |p: [f32; 3]| near_occluder_shade(&block, p);
            assert_eq!(at([0.0, 0.0, 0.0]), 1.0, "{toward_sun:?}: under the hull");
            assert_eq!(at([-3.0, 0.0, 0.0]), 1.0, "{toward_sun:?}: 1 m beside it");
            assert_eq!(at([3.9, 0.0, 0.0]), 1.0, "{toward_sun:?}: 1.9 m beside it");
            assert_eq!(
                at([0.0, 0.0, 2.9]),
                1.0,
                "{toward_sun:?}: 1.9 m beside its long side"
            );
            let edge = at([-4.3, 0.0, 0.0]);
            assert!(
                edge > 0.0 && edge < 1.0,
                "{toward_sun:?}: a soft edge, got {edge}"
            );
            assert_eq!(at([-5.0, 0.0, 0.0]), 0.0, "{toward_sun:?}: 3 m beside it");
            assert_eq!(at([60.0, 0.0, 40.0]), 0.0, "{toward_sun:?}: far ground");
            assert_eq!(at([-3.0, -20.0, 0.0]), 0.0, "{toward_sun:?}: a trench 20 m down");
            // Monotonic walking out.
            let mut last = 1.0;
            for k in 0..=40 {
                let w = at([-3.5 - k as f32 * 0.05, 0.0, 0.0]);
                assert!(
                    w <= last + 1e-6,
                    "{toward_sun:?}: rises at step {k}: {w} > {last}"
                );
                last = w;
            }
        }
    }

    /// v0.6.0 KI-GI-003, slopes (ADR-10182): the flat test missed ground downhill of a hull that
    /// the hull shades (its shadow stretches down a slope). A point below the plane is tested
    /// where its ray to the sun crosses the plane, so a grid of points 0.5 m and 1.5 m under the
    /// plane takes the full weight exactly where a ray cast toward the sun meets the box, and less
    /// where it misses. Points on or above the plane keep the flat test's value.
    #[test]
    fn a_downhill_point_takes_the_weight_where_its_ray_to_the_sun_meets_the_box() {
        let block = hull_block();
        let s = std::f32::consts::FRAC_1_SQRT_2;
        let toward = [s, s, 0.0];
        // 2 m under the plane, 1.5 m past the flat shadow's far end (x = -4): its ray to the sun
        // crosses the plane at x = -3.5 and meets the box's -X face at y = 1.5.
        assert_eq!(near_occluder_shade_toward(&block, [-5.5, -2.0, 0.0], toward), 1.0);
        assert_eq!(
            near_occluder_shade(&block, [-5.5, -2.0, 0.0]),
            0.0,
            "the flat test misses it"
        );
        // Downhill on the sun side: the ray leaves the box behind.
        assert_eq!(near_occluder_shade_toward(&block, [6.0, -1.0, 0.0], toward), 0.0);
        // On and above the plane: the flat test, bit for bit.
        for p in [
            [-3.0, 0.0, 0.0],
            [6.0, 0.0, 0.0],
            [3.0, 1.0, 0.0],
            [-1.0, 0.5, 1.2],
            [-4.2, 0.3, 0.4],
        ] {
            assert_eq!(
                near_occluder_shade_toward(&block, p, toward).to_bits(),
                near_occluder_shade(&block, p).to_bits(),
                "{p:?}"
            );
        }
        // Ray cast against the box (x -2..2, y 0..2, z -1..1) from points under the plane.
        let l = Vec3::new(s, s, 0.0);
        let (lo, hi) = (Vec3::new(-2.0, 0.0, -1.0), Vec3::new(2.0, 2.0, 1.0));
        let hits = |p: Vec3| {
            let (mut t0, mut t1) = (0.0f32, f32::MAX);
            for k in 0..3 {
                if l[k].abs() < 1e-6 {
                    if p[k] < lo[k] || p[k] > hi[k] {
                        return false;
                    }
                    continue;
                }
                let (a, b) = ((lo[k] - p[k]) / l[k], (hi[k] - p[k]) / l[k]);
                t0 = t0.max(a.min(b));
                t1 = t1.min(a.max(b));
            }
            t0 <= t1
        };
        let (mut shaded, mut lit) = (0, 0);
        for y in [-0.5f32, -1.5] {
            for i in 0..48 {
                for j in 0..17 {
                    let p = Vec3::new(-8.13 + 0.3 * i as f32, y, -2.47 + 0.3 * j as f32);
                    // Skip points whose crossing is within 2 cm of the shadow rectangle's edge.
                    let q = Vec2::new(p.x - y, p.z);
                    let edge = (q.x + 4.0)
                        .abs()
                        .min((q.x - 2.0).abs())
                        .min((q.y.abs() - 1.0).abs());
                    if edge < 0.02 {
                        continue;
                    }
                    let w = near_occluder_shade_toward(&block, p.to_array(), toward);
                    if hits(p) {
                        assert_eq!(w, 1.0, "{p}: the ray meets the box, weight {w}");
                        shaded += 1;
                    } else {
                        assert!(w < 1.0, "{p}: the ray misses the box, weight {w}");
                        lit += 1;
                    }
                }
            }
        }
        assert!(shaded > 20 && lit > 20, "{shaded} shaded, {lit} lit");
    }

    /// The footprint's signed distance is the convex hull of the box corners projected straight
    /// down, for an upright, a yawed and a tilted box (the polygon test's edge distance).
    #[test]
    fn the_footprint_is_the_hull_of_the_projected_corners() {
        use regia_core::glam::{Quat, Vec3};
        let boxes = [
            (Quat::IDENTITY, [2.0, 1.0, 1.0]),
            (Quat::from_rotation_y(0.5), [2.0, 1.0, 0.7]),
            (
                Quat::from_rotation_y(0.9) * Quat::from_rotation_x(0.4) * Quat::from_rotation_z(0.25),
                [1.5, 0.8, 1.1],
            ),
        ];
        for (rot, h) in boxes {
            let ax = [rot * Vec3::X, rot * Vec3::Y, rot * Vec3::Z];
            let axes = std::array::from_fn(|k| [ax[k].x, ax[k].y, ax[k].z, h[k]]);
            let c = Vec2::new(3.0, -1.0);
            let corners: Vec<Vec2> = (0..8)
                .map(|i| {
                    let s = |b: usize| if i & (1 << b) == 0 { -1.0 } else { 1.0 };
                    let v = ax[0] * h[0] * s(0) + ax[1] * h[1] * s(1) + ax[2] * h[2] * s(2);
                    c + Vec2::new(v.x, v.z)
                })
                .collect();
            // Gift-wrap hull, counter-clockwise.
            let start = corners
                .iter()
                .copied()
                .fold(corners[0], |a, b| if (b.x, b.y) < (a.x, a.y) { b } else { a });
            let mut hull = vec![start];
            loop {
                let cur = *hull.last().unwrap_or(&start);
                let mut next = corners[0];
                for &p in &corners {
                    let (e, f) = (next - cur, p - cur);
                    let cross = e.x * f.y - e.y * f.x;
                    if next == cur || cross < 0.0 || (cross == 0.0 && f.length() > e.length()) {
                        next = p;
                    }
                }
                if next == start || hull.len() > 8 {
                    break;
                }
                hull.push(next);
            }
            let radius = corners.iter().map(|p| p.distance(c)).fold(0.0, f32::max);
            for k in 0..64 {
                let a = k as f32 * 0.37;
                let q = c + Vec2::new(a.cos(), a.sin()) * (0.1 + 0.06 * k as f32);
                let mut want = f32::MAX;
                for j in 0..hull.len() {
                    let (p0, p1) = (hull[j], hull[(j + 1) % hull.len()]);
                    let e = p1 - p0;
                    let inward = Vec2::new(-e.y, e.x) / e.length();
                    want = want.min((q - p0).dot(inward));
                }
                let (sd, r) = footprint_sd(q, c, &axes);
                assert!((sd - want).abs() < 1e-4, "{rot:?} at {q}: {sd} vs hull {want}");
                assert!((r - radius).abs() < 1e-4, "radius {r} vs {radius}");
            }
        }
    }
}
