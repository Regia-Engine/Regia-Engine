// SPDX-License-Identifier: MPL-2.0
//! Procedural mesh helpers (spec 23 § 6, ADR-7240): extrude with bevel, lathe, boolean-lite plane
//! clipping and planar/box UV projection, all producing the engine's [`CpuMesh`].
//!
//! Every operation is deterministic to the bit on every platform: the code uses only `+ - * /`
//! and `sqrt` (which IEEE 754 defines exactly), the engine's platform-independent
//! [`regia_core::math::det::sin_cos`] for angles, fixed iteration orders, and no hash-map
//! iteration on output paths. [`mesh_hash`] pins the bytes in the tests.
//!
//! ```
//! use regia_gen::{Bevel, ExtrudeOptions, Profile, extrude, mesh_stats};
//!
//! // A 2 m × 1 m slab, 0.5 m thick, with a two-step bevel on its cap edges.
//! let profile = Profile::new(vec![[0.0, 0.0], [2.0, 0.0], [2.0, 1.0], [0.0, 1.0]]);
//! let options = ExtrudeOptions { depth: 0.5, bevel: Some(Bevel { width: 0.05, segments: 2 }) };
//! let mesh = extrude(&profile, &options)?;
//! let stats = mesh_stats(&mesh);
//! assert!(stats.watertight);
//! # Ok::<(), regia_gen::GenError>(())
//! ```
//!
//! The texture and heightfield half (ADR-7280): seeded value, gradient and cellular noise with fBm
//! or ridged octaves, tileable on request ([`noise_image`]); image masks ([`threshold`],
//! [`levels`], [`blend`], [`blur`]) over the R32F [`FloatImage`]; edge and cavity masks baked from
//! a mesh's dihedral angles into UV space ([`curvature_masks`]); an edge-wear and grime recipe
//! ([`wear_masks`]); and [`Heightfield`] tools (noise fill, terrace, flatten-to-pad, clamp,
//! normalize, thermal erosion, slope and normal maps, export to the terrain heightmap form and to
//! a mesh grid). Integer hashing and exact IEEE operations only, so the bytes match on every
//! platform too ([`image_hash`], [`Heightfield::hash`]).
//!
//! Rounded boxes, chamfered and knurled cylinders, annuli, tubes and sweeps ([`rounded_box`],
//! [`cylinder`], [`annulus`], [`tube`], [`sweep_rounded_rect`], [`sweep_section`]) and a
//! marching-squares contour helper ([`contours`], ADR-8044). Same determinism rules.
//!
//! Booleans of two overlapping closed solids ([`union`], [`difference`], [`intersection`], KI-WD-042)
//! use an exact-predicate mesh arrangement (ADR-16564); [`boolean_with_provenance`] takes larger solids and
//! keeps source triangles, without a promise of equal bytes across platforms (ADR-15413); bevels merge and split outlines via a
//! straight-skeleton wavefront; and triangulation scales to [`MAX_RING_POINTS`] points via
//! O(n log n) sweep-line monotone decomposition.

mod build;
mod clip;
mod csg;
mod csg_scale;
mod exact;
mod extrude;
mod lathe;
mod recipe;
mod triangulate;
mod uv;
// Texture and heightfield half (ADR-7280).
mod curvature;
mod heightfield;
mod heightfield_recipe;
mod image;
mod masks;
mod noise;
mod texture_recipe;
mod wear;
// Rounded primitives, sweeps and marching-squares contours (ADR-8044).
mod contour;
mod meshkit;
// Terrain shaping and analysis operators (partner absorb row C-19, ADR-8515).
pub mod terrain_ops;
// Polygon-modeling kernel (spec 127, ADR-10749).
pub mod edit;

use std::collections::HashMap;

pub use build::{flat_normals, merge, scale, translate};
pub use clip::{Plane, clip, intersect_convex};
pub use csg::{MAX_CSG_TRIANGLES, difference, intersection, union};
pub use csg_scale::{CsgResult, MAX_BOOLEAN_TRIANGLES, boolean_with_provenance};
pub use extrude::{Bevel, ExtrudeOptions, Profile, extrude, rounded_rect};
pub use lathe::{LatheOptions, lathe};
pub use recipe::{Op, Recipe, RecipeLimits, Shape, build_recipe};
pub use regia_asset::CpuMesh;
/// Solid boolean operation and original face provenance types.
pub use regia_mesh_bool::{BoolOp, FaceSource};
pub use triangulate::triangulate;
pub use uv::{Axis, uv_box, uv_planar};
// Texture and heightfield half (ADR-7280).
pub use curvature::{CurvatureMasks, CurvatureOptions, MAX_DILATE, curvature_masks};
/// [`Heightfield`] under a name that does not collide with `regia_asset::Heightfield` (the cooked
/// 16-bit grid): this one is the f32 metres grid with a spacing and the editing tools (KI-WD-011).
pub use heightfield::Heightfield as GridHeightfield;
pub use heightfield::{
    Erosion, ErosionReport, Heightfield, MAX_EROSION_RATE, MAX_HEIGHTFIELD_EDGE, Pad, TerrainExport,
    TerrainRectExport,
};
pub use heightfield_recipe::{
    HeightOp, HeightfieldLimits, HeightfieldRecipe, build_heightfield, heightfield_work,
};
pub use image::{
    FloatImage, ImageStats, MAX_IMAGE_PIXELS, image_hash, pack_rgba8, quantize_u8, quantize_u16, r16_hash,
    rgba8_hash,
};
pub use masks::{
    BlendMode, Levels, MAX_BLUR_PASSES, MAX_BLUR_RADIUS, blend, blur, invert, levels, threshold,
};
pub use noise::{Fractal, MAX_NOISE_CELLS, MAX_OCTAVES, NoiseKind, NoiseParams, NoiseSampler, noise_image};
pub use texture_recipe::{
    Layer, MaskOp, Source, TextureFormat, TextureLimits, TextureOutput, TextureRecipe, build_texture,
    texture_work,
};
pub use wear::{WearMasks, WearOptions, wear_masks};
// Rounded primitives, sweeps and marching-squares contours (ADR-8044).
pub use contour::{
    Contour, ContourOptions, MAX_CONTOUR_EDGE, MAX_CONTOUR_LEVELS, MAX_SMOOTH_PASSES, ScalarGrid, contours,
};
pub use meshkit::{
    AnnulusOptions, CylinderOptions, Frame, RailFrame, SweepRect, TubeOptions, annulus, cylinder,
    rounded_box, sweep_rounded_rect, sweep_section, tube,
};

/// The most points a profile may have, all rings together (large rings use O(n log n) sweep-line
/// monotone triangulation, ADR-16564).
pub const MAX_RING_POINTS: usize = 65_536;

/// The most segments a lathe or bevel may ask for.
pub const MAX_SEGMENTS: u32 = 1024;

/// The most vertices one operation may produce.
pub const MAX_VERTICES: usize = 4_000_000;

/// Errors of the mesh helpers.
#[derive(Clone, Debug, PartialEq, thiserror::Error)]
pub enum GenError {
    /// An input is out of its documented range (a non-finite value, too few points, a zero
    /// plane normal, a zero-area ring).
    #[error("invalid input: {0}")]
    InvalidInput(String),
    /// The bevel inset turns an edge of the profile around: the width is larger than the
    /// profile's narrowest feature allows.
    #[error("bevel width {width} is too wide for the profile (edge {edge} of ring {ring} flips)")]
    BevelTooWide {
        /// The requested bevel width.
        width: f32,
        /// The ring (0 = outer, 1.. = holes in order).
        ring: usize,
        /// The edge index within the ring.
        edge: usize,
    },
    /// A clip's cut edges do not close into loops (the input mesh is open along the plane).
    #[error("the cut along the clip plane does not close into loops ({open_edges} open cut edges)")]
    CapNotClosed {
        /// Cut edges left over after chaining loops.
        open_edges: usize,
    },
    /// The request is larger than a documented limit.
    #[error("{what} is {value}, above the limit of {limit}")]
    TooLarge {
        /// What was counted.
        what: &'static str,
        /// The requested amount.
        value: usize,
        /// The limit.
        limit: usize,
    },
}

impl GenError {
    /// The stable error code the agent protocol reports (`gen.mesh`, `gen.contour`, `book/agents/gen-mesh.md`):
    /// `gen_invalid_input`, `gen_bevel_too_wide`, `gen_cap_not_closed` or `gen_too_large`.
    pub fn code(&self) -> &'static str {
        match self {
            Self::InvalidInput(_) => "gen_invalid_input",
            Self::BevelTooWide { .. } => "gen_bevel_too_wide",
            Self::CapNotClosed { .. } => "gen_cap_not_closed",
            Self::TooLarge { .. } => "gen_too_large",
        }
    }
}

/// Facts about a mesh: counts, closedness, bounds, UV range, volume and a byte hash.
#[derive(Clone, Debug, PartialEq)]
pub struct MeshStats {
    /// Vertex count.
    pub vertices: usize,
    /// Triangle count.
    pub triangles: usize,
    /// Every edge, after welding equal positions, is used exactly once in each direction and no
    /// triangle is degenerate: a closed, consistently oriented 2-manifold surface.
    pub watertight: bool,
    /// Directed edges with no opposite edge (holes in the surface).
    pub boundary_edges: usize,
    /// Directed edges used more than once (non-manifold or inconsistently wound).
    pub non_manifold_edges: usize,
    /// Triangles whose welded corners repeat (zero area by topology).
    pub degenerate_triangles: usize,
    /// Distinct positions (equal bits weld; `-0.0` welds with `0.0`).
    pub welded_positions: usize,
    /// Position bounds `(min, max)`, `None` for an empty mesh.
    pub bounds: Option<([f32; 3], [f32; 3])>,
    /// UV bounds `(min, max)`, `None` when the mesh has no UVs.
    pub uv_bounds: Option<([f32; 2], [f32; 2])>,
    /// Signed enclosed volume by the divergence theorem (positive when triangles face outward).
    /// Meaningful for watertight meshes only.
    pub volume: f64,
    /// [`mesh_hash`] of the mesh.
    pub hash: String,
}

/// The weld key of a position: its bits, with `-0.0` folded into `0.0`.
pub(crate) fn weld_key(p: [f32; 3]) -> [u32; 3] {
    p.map(|c| (c + 0.0).to_bits())
}

/// Counts, closedness, bounds, UV range, volume and hash of `mesh` ([`MeshStats`]).
pub fn mesh_stats(mesh: &CpuMesh) -> MeshStats {
    let mut ids: HashMap<[u32; 3], u32> = HashMap::new();
    let welded: Vec<u32> = mesh
        .positions
        .iter()
        .map(|p| {
            let next = ids.len() as u32;
            *ids.entry(weld_key(*p)).or_insert(next)
        })
        .collect();
    let mut edges: HashMap<(u32, u32), u32> = HashMap::new();
    let mut degenerate = 0;
    let mut volume = 0.0f64;
    for t in mesh.indices.as_chunks::<3>().0 {
        let w = [t[0], t[1], t[2]].map(|i| welded.get(i as usize).copied().unwrap_or(u32::MAX));
        if w[0] == w[1] || w[1] == w[2] || w[0] == w[2] || w.contains(&u32::MAX) {
            degenerate += 1;
            continue;
        }
        for k in 0..3 {
            *edges.entry((w[k], w[(k + 1) % 3])).or_insert(0) += 1;
        }
        let [a, b, c] = [t[0], t[1], t[2]].map(|i| mesh.positions[i as usize].map(f64::from));
        // a · (b × c) / 6
        volume += (a[0] * (b[1] * c[2] - b[2] * c[1])
            + a[1] * (b[2] * c[0] - b[0] * c[2])
            + a[2] * (b[0] * c[1] - b[1] * c[0]))
            / 6.0;
    }
    let mut boundary = 0;
    let mut non_manifold = 0;
    for (&(a, b), &n) in &edges {
        if n > 1 {
            non_manifold += 1;
        }
        if !edges.contains_key(&(b, a)) {
            boundary += 1;
        }
    }
    let bounds = (!mesh.positions.is_empty()).then(|| {
        let mut lo = [f32::INFINITY; 3];
        let mut hi = [f32::NEG_INFINITY; 3];
        for p in &mesh.positions {
            lo = std::array::from_fn(|k| lo[k].min(p[k]));
            hi = std::array::from_fn(|k| hi[k].max(p[k]));
        }
        (lo, hi)
    });
    let uv_bounds = (!mesh.uvs.is_empty()).then(|| {
        let mut lo = [f32::INFINITY; 2];
        let mut hi = [f32::NEG_INFINITY; 2];
        for p in &mesh.uvs {
            lo = std::array::from_fn(|k| lo[k].min(p[k]));
            hi = std::array::from_fn(|k| hi[k].max(p[k]));
        }
        (lo, hi)
    });
    MeshStats {
        vertices: mesh.positions.len(),
        triangles: mesh.indices.len() / 3,
        watertight: !mesh.indices.is_empty() && boundary == 0 && non_manifold == 0 && degenerate == 0,
        boundary_edges: boundary,
        non_manifold_edges: non_manifold,
        degenerate_triangles: degenerate,
        welded_positions: ids.len(),
        bounds,
        uv_bounds,
        volume,
        hash: mesh_hash(mesh),
    }
}

/// A BLAKE3 hash (hex) of the mesh's positions, normals, UVs and indices, by bits, and of its
/// vertex colors when it has any (KI-WD-043: a `sweep_section` wear ramp changes only the colors).
/// Two meshes with the same hash are byte-identical in those arrays; tests pin it across platforms.
/// A mesh without colors hashes to the same bytes as before colors were covered.
pub fn mesh_hash(mesh: &CpuMesh) -> String {
    let mut h = blake3::Hasher::new();
    h.update(b"regia_gen.mesh.v1");
    for len in [
        mesh.positions.len(),
        mesh.normals.len(),
        mesh.uvs.len(),
        mesh.indices.len(),
    ] {
        h.update(&(len as u64).to_le_bytes());
    }
    for v in mesh.positions.iter().chain(&mesh.normals).flatten() {
        h.update(&v.to_bits().to_le_bytes());
    }
    for v in mesh.uvs.iter().flatten() {
        h.update(&v.to_bits().to_le_bytes());
    }
    for i in &mesh.indices {
        h.update(&i.to_le_bytes());
    }
    if !mesh.colors.is_empty() {
        h.update(b"colors");
        h.update(&(mesh.colors.len() as u64).to_le_bytes());
        for v in mesh.colors.iter().flatten() {
            h.update(&v.to_bits().to_le_bytes());
        }
    }
    h.finalize().to_hex().to_string()
}

pub(crate) fn finite(what: &str, values: &[f32]) -> Result<(), GenError> {
    if values.iter().all(|v| v.is_finite()) {
        Ok(())
    } else {
        Err(GenError::InvalidInput(format!("{what} must be finite")))
    }
}

pub(crate) fn check_vertices(n: usize) -> Result<(), GenError> {
    if n > MAX_VERTICES {
        Err(GenError::TooLarge {
            what: "vertex count",
            value: n,
            limit: MAX_VERTICES,
        })
    } else {
        Ok(())
    }
}
/// Typed procedural geometry graphs and cached runtime evaluation.
pub mod geometry_graph;
/// Catmull-Clark with edge and vertex creases and limit frames.
pub mod subdivision;

#[cfg(test)]
mod kib_procgen_robust_csg_tests {
    use super::*;

    fn ngon(n: usize, r: f32) -> Vec<[f32; 2]> {
        (0..n)
            .map(|i| {
                let (s, c) = regia_core::math::det::sin_cos(std::f32::consts::TAU * i as f32 / n as f32);
                [r * c, r * s]
            })
            .collect()
    }

    fn prism(profile: Vec<[f32; 2]>, depth: f32) -> CpuMesh {
        extrude(&Profile::new(profile), &ExtrudeOptions { depth, bevel: None }).expect("prism")
    }

    fn cuboid(sx: f32, sy: f32, sz: f32) -> CpuMesh {
        prism(vec![[0.0, 0.0], [sx, 0.0], [sx, sy], [0.0, sy]], sz)
    }

    fn rotated_about_x(mesh: &CpuMesh, by: [f32; 3]) -> CpuMesh {
        let mut out = mesh.clone();
        for p in &mut out.positions {
            *p = [p[0] + by[0], p[2] + by[1], -p[1] + by[2]];
        }
        for n in &mut out.normals {
            *n = [n[0], n[2], -n[1]];
        }
        out
    }

    fn winding(mesh: &CpuMesh, p: [f64; 3]) -> f64 {
        let at = |i: u32| -> [f64; 3] {
            let v = mesh.positions[i as usize];
            std::array::from_fn(|k| f64::from(v[k]) - p[k])
        };
        let dot = |a: [f64; 3], b: [f64; 3]| a[0] * b[0] + a[1] * b[1] + a[2] * b[2];
        let len = |a: [f64; 3]| dot(a, a).sqrt();
        let (tris, _) = mesh.indices.as_chunks::<3>();
        let mut total = 0.0;
        for &[i, j, k] in tris {
            let (a, b, c) = (at(i), at(j), at(k));
            let cross = [
                b[1] * c[2] - b[2] * c[1],
                b[2] * c[0] - b[0] * c[2],
                b[0] * c[1] - b[1] * c[0],
            ];
            let (la, lb, lc) = (len(a), len(b), len(c));
            let den = la * lb * lc + dot(a, b) * lc + dot(a, c) * lb + dot(b, c) * la;
            total += 2.0 * dot(a, cross).atan2(den);
        }
        total / (4.0 * std::f64::consts::PI)
    }

    #[test]
    fn kib_procgen_robust_csg_bevel_merges_short_edge_and_splits_neck() {
        // 1. Short chamfered corner edge (length ~0.141 < 0.207 miter travel) collapses under bevel width 0.25.
        let notched = Profile::new(vec![[0.0, 0.0], [3.90, 0.0], [4.0, 0.10], [4.0, 2.0], [0.0, 2.0]]);
        let m = extrude(
            &notched,
            &ExtrudeOptions {
                depth: 1.0,
                bevel: Some(Bevel {
                    width: 0.25,
                    segments: 2,
                }),
            },
        )
        .expect("short-edge bevel must collapse cleanly");
        m.validate().expect("valid mesh");
        let s = mesh_stats(&m);
        assert!(s.watertight, "short-edge bevel not watertight: {s:?}");
        assert!(s.volume > 4.0 && s.volume < 8.0, "volume {}", s.volume);
        assert_eq!(s.bounds, Some(([0.0, 0.0, 0.0], [4.0, 2.0, 1.0])));

        // 2. Dumbbell with narrow waist (height 0.3) splits into two cap islands at bevel width 0.25.
        let dumbbell = Profile::new(vec![
            [0.0, 0.0],
            [2.0, 0.0],
            [2.0, 0.85],
            [3.0, 0.85],
            [3.0, 0.0],
            [5.0, 0.0],
            [5.0, 2.0],
            [3.0, 2.0],
            [3.0, 1.15],
            [2.0, 1.15],
            [2.0, 2.0],
            [0.0, 2.0],
        ]);
        let dm = extrude(
            &dumbbell,
            &ExtrudeOptions {
                depth: 1.0,
                bevel: Some(Bevel {
                    width: 0.25,
                    segments: 2,
                }),
            },
        )
        .expect("dumbbell bevel must split waist cleanly");
        dm.validate().expect("valid dumbbell");
        let ds = mesh_stats(&dm);
        assert!(ds.watertight, "dumbbell bevel not watertight: {ds:?}");
        assert!(ds.volume > 5.0 && ds.volume < 8.3, "volume {}", ds.volume);
        let front_cap: Vec<[f32; 3]> = dm
            .positions
            .iter()
            .copied()
            .filter(|p| (p[2] - 1.0).abs() < 1e-5)
            .collect();
        assert!(
            front_cap.iter().any(|p| p[0] < 1.8) && front_cap.iter().any(|p| p[0] > 3.2),
            "front cap must contain both split islands: {front_cap:?}"
        );
        assert!(
            front_cap.iter().all(|p| p[0] <= 2.01 || p[0] >= 2.99),
            "pinched waist must not remain on the z=1 cap"
        );
        // Pinched waist is strictly outside near the top cap (no self-intersecting bowtie).
        assert!(winding(&dm, [2.5, 1.0, 0.99]).abs() < 1e-3);
        assert!((winding(&dm, [1.0, 1.0, 0.5]) - 1.0).abs() < 1e-3);
        assert!((winding(&dm, [4.0, 1.0, 0.5]) - 1.0).abs() < 1e-3);

        // 3. Hole close to outer boundary merges into outer ring (U-shape cap).
        let outer_hole_merge = Profile::new(vec![[0.0, 0.0], [4.0, 0.0], [4.0, 4.0], [0.0, 4.0]])
            .with_hole(vec![[1.5, 0.15], [2.5, 0.15], [2.5, 1.15], [1.5, 1.15]]);
        let hm = extrude(
            &outer_hole_merge,
            &ExtrudeOptions {
                depth: 1.0,
                bevel: Some(Bevel {
                    width: 0.25,
                    segments: 2,
                }),
            },
        )
        .expect("hole-to-outer bevel merge must succeed");
        hm.validate().expect("valid hole-outer merge");
        let hs = mesh_stats(&hm);
        assert!(hs.watertight, "hole-outer merge not watertight: {hs:?}");
        assert!(hs.volume > 8.0 && hs.volume < 15.0, "volume {}", hs.volume);
        assert_eq!(hs.bounds, Some(([0.0, 0.0, 0.0], [4.0, 4.0, 1.0])));

        // 4. Two nearby holes merge into one hole under bevel.
        let two_holes_merge = Profile::new(vec![[0.0, 0.0], [6.0, 0.0], [6.0, 4.0], [0.0, 4.0]])
            .with_hole(vec![[1.0, 1.0], [2.85, 1.0], [2.85, 3.0], [1.0, 3.0]])
            .with_hole(vec![[3.15, 1.0], [5.0, 1.0], [5.0, 3.0], [3.15, 3.0]]);
        let thm = extrude(
            &two_holes_merge,
            &ExtrudeOptions {
                depth: 1.0,
                bevel: Some(Bevel {
                    width: 0.25,
                    segments: 2,
                }),
            },
        )
        .expect("hole-to-hole bevel merge must succeed");
        thm.validate().expect("valid hole-hole merge");
        let ths = mesh_stats(&thm);
        assert!(ths.watertight, "hole-hole merge not watertight: {ths:?}");
        assert!(ths.volume > 8.0 && ths.volume < 17.0, "volume {}", ths.volume);

        // 5. Producer-to-consumer via build_recipe (gen.mesh surface).
        let recipe = Recipe {
            shape: Shape::Extrude {
                profile: dumbbell.outer,
                holes: vec![],
                depth: 1.0,
                bevel: Some(Bevel {
                    width: 0.25,
                    segments: 2,
                }),
            },
            ops: vec![],
        };
        let via_recipe =
            build_recipe(&recipe, &RecipeLimits::default()).expect("dumbbell bevel via build_recipe");
        assert!(mesh_stats(&via_recipe).watertight);

        // 6. Explicit refusal when the bevel eliminates the entire profile.
        let thin = Profile::new(vec![[0.0, 0.0], [4.0, 0.0], [4.0, 0.2], [0.0, 0.2]]);
        let err = extrude(
            &thin,
            &ExtrudeOptions {
                depth: 2.0,
                bevel: Some(Bevel {
                    width: 0.5,
                    segments: 1,
                }),
            },
        )
        .expect_err("total collapse must still be BevelTooWide");
        assert_eq!(err.code(), "gen_bevel_too_wide");
    }

    #[test]
    fn kib_procgen_robust_csg_singular_curved_crossing_union_and_difference() {
        // Equal-radius crossing cylinders (Steinmetz singular crossing).
        let block = cuboid(4.0, 4.0, 4.0);
        let along_z = translate(&prism(ngon(16, 0.7), 6.0), [2.0, 2.0, -1.0]);
        let across_y = rotated_about_x(&prism(ngon(16, 0.7), 6.0), [2.0, -1.0, 2.0]);

        let one = difference(&block, &along_z).expect("first cylinder hole");
        let both =
            difference(&one, &across_y).expect("singular equal-radius crossing difference must succeed");
        both.validate().expect("valid crossing holes");
        let s_both = mesh_stats(&both);
        assert!(s_both.watertight, "crossing holes not watertight: {s_both:?}");

        let cyl_u = union(&along_z, &across_y).expect("equal-radius cylinders union");
        let cyl_i = intersection(&along_z, &across_y).expect("equal-radius cylinders intersection");
        let cyl_d = difference(&along_z, &across_y).expect("equal-radius cylinders difference");
        for (name, m) in [
            ("cyl union", &cyl_u),
            ("cyl intersection", &cyl_i),
            ("cyl difference", &cyl_d),
        ] {
            m.validate().expect(name);
            let st = mesh_stats(m);
            assert!(st.watertight, "{name} not watertight: {st:?}");
        }
        let va = mesh_stats(&along_z).volume;
        let vb = mesh_stats(&across_y).volume;
        let vu = mesh_stats(&cyl_u).volume;
        let vi = mesh_stats(&cyl_i).volume;
        let vd = mesh_stats(&cyl_d).volume;
        assert!(
            (vu + vi - va - vb).abs() < 1e-3,
            "inclusion-exclusion failed: {vu} + {vi} vs {va} + {vb}"
        );
        assert!(
            (vd + vi - va).abs() < 1e-3,
            "difference volume failed: {vd} + {vi} vs {va}"
        );
        // Point membership on the crossed block: inside corner stays inside, center of crossing is outside.
        assert!((winding(&both, [0.5, 0.5, 0.5]) - 1.0).abs() < 1e-3);
        assert!(winding(&both, [2.0, 2.0, 2.0]).abs() < 1e-3);
        assert!(winding(&both, [2.0, 0.5, 2.0]).abs() < 1e-3);
        assert!(winding(&both, [2.0, 2.0, 0.5]).abs() < 1e-3);

        // Also verify 24-sided equal-radius crossing cylinders (higher curved tessellation).
        let along_z24 = translate(&prism(ngon(24, 0.7), 6.0), [2.0, 2.0, -1.0]);
        let across_y24 = rotated_about_x(&prism(ngon(24, 0.7), 6.0), [2.0, -1.0, 2.0]);
        let u24 = union(&along_z24, &across_y24).expect("24-gon crossing union");
        let i24 = intersection(&along_z24, &across_y24).expect("24-gon crossing intersection");
        let d24 = difference(&along_z24, &across_y24).expect("24-gon crossing difference");
        assert!(mesh_stats(&u24).watertight);
        assert!(mesh_stats(&i24).watertight);
        assert!(mesh_stats(&d24).watertight);
        assert!(
            (mesh_stats(&u24).volume + mesh_stats(&i24).volume
                - mesh_stats(&along_z24).volume
                - mesh_stats(&across_y24).volume)
                .abs()
                < 1e-3
        );
        assert!(
            (mesh_stats(&d24).volume + mesh_stats(&i24).volume - mesh_stats(&along_z24).volume).abs() < 1e-3
        );

        // Near-degenerate shift (1e-5, smaller than the old 2e-5 weld tolerance).
        let box_a = cuboid(2.0, 2.0, 2.0);
        let box_b = translate(&cuboid(2.0, 2.0, 2.0), [1e-5, 1.0, 0.0]);
        let near_u = union(&box_a, &box_b).expect("near-degenerate union");
        let near_d = difference(&box_a, &box_b).expect("near-degenerate difference");
        assert!(mesh_stats(&near_u).watertight, "near union not watertight");
        assert!(mesh_stats(&near_d).watertight, "near difference not watertight");
        assert!(
            (mesh_stats(&near_u).volume - 12.0).abs() < 1e-3,
            "near union volume {}",
            mesh_stats(&near_u).volume
        );
        assert!(
            (mesh_stats(&near_d).volume - 4.0).abs() < 1e-3,
            "near difference volume {}",
            mesh_stats(&near_d).volume
        );
    }

    #[test]
    fn kib_procgen_robust_csg_large_ring_and_bounded_exhaustion() {
        // 5000 outer + 1000 hole = 6000 points (> old 4096 limit).
        let outer = ngon(5000, 10.0);
        let hole = ngon(1000, 2.0);
        let tris = triangulate(&outer, std::slice::from_ref(&hole))
            .expect("6000-point ring with hole must triangulate");
        assert_eq!(tris.len(), 5000 + 1000 + 2 - 2);

        // Extrude of a 5000-point ring is watertight.
        let ext = extrude(
            &Profile::new(outer.clone()),
            &ExtrudeOptions {
                depth: 1.0,
                bevel: None,
            },
        )
        .expect("5000-point extrude");
        assert!(mesh_stats(&ext).watertight);

        // Producer-to-consumer via build_recipe (gen.mesh default limits > old 1024 limit).
        let recipe = Recipe {
            shape: Shape::Extrude {
                profile: ngon(2048, 5.0),
                holes: vec![],
                depth: 1.0,
                bevel: None,
            },
            ops: vec![],
        };
        let built = build_recipe(&recipe, &RecipeLimits::default())
            .expect("2048-point ring must pass default RecipeLimits");
        assert!(mesh_stats(&built).watertight);

        // Explicit bounded exhaustion refusal past MAX_RING_POINTS and RecipeLimits.
        let over_max = ngon(MAX_RING_POINTS + 1, 10.0);
        let err = triangulate(&over_max, &[]).expect_err("past MAX_RING_POINTS must fail");
        assert_eq!(err.code(), "gen_too_large");

        let over_recipe = Recipe {
            shape: Shape::Extrude {
                profile: ngon(RecipeLimits::default().ring_points + 1, 5.0),
                holes: vec![],
                depth: 1.0,
                bevel: None,
            },
            ops: vec![],
        };
        let err = build_recipe(&over_recipe, &RecipeLimits::default())
            .expect_err("past RecipeLimits::ring_points must fail");
        assert_eq!(err.code(), "gen_too_large");
    }
}
