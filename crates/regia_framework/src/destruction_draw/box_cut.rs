// SPDX-License-Identifier: MPL-2.0
//! Runtime CPU box-cut fallback for broken units without a cooked fracture set.
//!
//! Takes an intact mesh (one or more [`CpuMesh`] and [`CpuMaterial`] parts for a single LOD) and a
//! slice of oriented [`PieceBox`] volumes in the mesh's space, clips source triangles against each
//! box's six planes (Sutherland-Hodgman), borrows nearest triangles for any box that catches no
//! geometry, and builds a reversed-winding inner shell for each piece.
//!
//! The output [`BoxCutSet`] registers into [`super::DestructionMeshes::register_box_cut`] so
//! [`super::HostChunk`] draws it with no other change. [`BoxCutCache`] runs cuts on a single named
//! background thread, drops idle sets after [`BoxCutCache::idle_seconds`], and pins finished sets
//! resident through [`FrameRenderer::pin_keys`] with [`regia_render::mesh_key`] and
//! [`regia_render::shading_model::material_key`].

use std::collections::{BTreeMap, BTreeSet, VecDeque};
#[cfg(not(target_arch = "wasm32"))]
use std::sync::mpsc;
use std::sync::{Arc, Mutex, OnceLock};

use regia_app::prelude::*;
use regia_core::math::{Quat, Vec3};
use regia_render::{CpuMaterial, CpuMesh, FrameRenderer, LabVertex};
use serde::{Deserialize, Serialize};

use super::{BreakHeat, DestructionChunkMeshes, DestructionLodMeshes, DestructionMeshSet};

/// Default inward offset (metres) for the reversed-winding inner shell so it does not z-fight
/// the outer surface at grazing angles.
pub const DEFAULT_INNER_SHELL_OFFSET: f32 = 0.01;

/// Default number of nearest source triangles borrowed by a box that catches zero triangles.
pub const DEFAULT_NEAREST_TRIS: usize = 160;

/// Default idle duration (seconds) after which an unused cached box-cut set is dropped.
pub const DEFAULT_IDLE_SECONDS: f32 = 180.0;

/// Default per-frame triangle budget for [`BoxCutCache::upload_ahead`].
pub const DEFAULT_UPLOAD_BUDGET_TRIS: u64 = 40_000;

/// Distance tolerance for classifying vertices on a box face plane.
const FACE_EPS: f32 = 1e-5;
/// Squared length tolerance for removing consecutive duplicate clip vertices.
const DEDUP_EPS_SQ: f32 = 1e-12;
/// Minimum doubled triangle area squared (`|e1 x e2|^2`) kept after clipping.
const MIN_AREA2_SQ: f32 = 1e-14;
/// Soft upper bound on interned heat materials before reclaiming unreferenced entries.
const HEAT_CACHE_SWEEP_THRESHOLD: usize = 4096;

/// One intact source mesh part in mesh space (or with an optional pre-transform).
#[derive(Clone, Debug)]
pub struct BoxCutPart {
    /// Source triangles for this part.
    pub mesh: Arc<CpuMesh>,
    /// Outer surface material for this part.
    pub material: Arc<CpuMaterial>,
    /// Optional second UV set (`MeshUv1`), one entry per vertex of [`Self::mesh`].
    pub uv1: Option<Arc<Vec<[f32; 2]>>>,
    /// Rotation applied to source vertices into mesh space before cutting.
    pub pre_rotation: Quat,
    /// Translation applied after [`Self::pre_rotation`].
    pub pre_translation: Vec3,
}

impl BoxCutPart {
    /// Creates a mesh-space part with identity pre-transform and no second UV set.
    #[must_use]
    pub fn new(mesh: Arc<CpuMesh>, material: Arc<CpuMaterial>) -> Self {
        Self {
            mesh,
            material,
            uv1: None,
            pre_rotation: Quat::IDENTITY,
            pre_translation: Vec3::ZERO,
        }
    }

    /// Attaches a per-vertex second UV set (`MeshUv1`) to be interpolated across cut edges.
    #[must_use]
    pub fn with_uv1(mut self, uv1: Arc<Vec<[f32; 2]>>) -> Self {
        self.uv1 = Some(uv1);
        self
    }

    /// Sets the rigid pre-transform from the part's local space into mesh space.
    #[must_use]
    pub fn with_transform(mut self, rotation: Quat, translation: Vec3) -> Self {
        self.pre_rotation = rotation;
        self.pre_translation = translation;
        self
    }
}

/// An oriented piece box in the intact mesh's space.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PieceBox {
    /// Center of the box in mesh space.
    pub center: Vec3,
    /// Non-negative half extents along the box's local X, Y, and Z axes.
    /// An infinite component leaves that axis open (unclipped).
    pub half_extents: Vec3,
    /// Orientation of the box's local axes in mesh space.
    pub rotation: Quat,
}

impl PieceBox {
    /// An axis-aligned box with [`Quat::IDENTITY`] rotation.
    #[must_use]
    pub fn axis_aligned(center: Vec3, half_extents: Vec3) -> Self {
        Self {
            center,
            half_extents,
            rotation: Quat::IDENTITY,
        }
    }

    /// An axis-aligned box spanning `lo..=hi`.
    #[must_use]
    pub fn from_bounds(lo: Vec3, hi: Vec3) -> Self {
        let min = lo.min(hi);
        let max = lo.max(hi);
        Self {
            center: (min + max) * 0.5,
            half_extents: (max - min) * 0.5,
            rotation: Quat::IDENTITY,
        }
    }
}

/// Options controlling a runtime box cut.
#[derive(Clone, Debug)]
pub struct BoxCutOptions {
    /// Inward normal offset (metres) of the reversed-winding inner shell.
    pub inner_shell_offset: f32,
    /// Number of nearest source triangles borrowed by any box that catches zero triangles.
    pub nearest_fallback_tris: usize,
    /// Material assigned to every piece's inner shell.
    pub cut_material: Arc<CpuMaterial>,
    /// When `true`, translates each piece's vertices by `-piece_box.center` into box-local space.
    /// Default `false` keeps vertices in mesh space to match [`DestructionMeshSet`] and
    /// [`super::HostChunk`].
    pub recenter_to_box: bool,
}

impl Default for BoxCutOptions {
    fn default() -> Self {
        Self {
            inner_shell_offset: DEFAULT_INNER_SHELL_OFFSET,
            nearest_fallback_tris: DEFAULT_NEAREST_TRIS,
            cut_material: default_cut_material(),
            recenter_to_box: false,
        }
    }
}

/// Default charred interior material for box-cut inner shells.
#[must_use]
pub fn default_cut_material() -> Arc<CpuMaterial> {
    Arc::new(CpuMaterial {
        base_color: [0.045, 0.04, 0.037, 1.0],
        metallic: 0.35,
        roughness: 0.92,
        emissive: [0.0; 3],
        emissive_intensity: 0.0,
        ..CpuMaterial::default()
    })
}

/// One outer-surface mesh part of a cut piece.
#[derive(Clone, Debug)]
pub struct BoxCutSurfacePart {
    /// Clipped outer surface triangles for this material.
    pub mesh: Arc<CpuMesh>,
    /// Material preserved from the intact source part.
    pub material: Arc<CpuMaterial>,
    /// Interpolated second UV set (`MeshUv1`), present when the source part supplied one.
    pub uv1: Option<Arc<Vec<[f32; 2]>>>,
}

/// One piece produced by cutting an intact mesh against a [`PieceBox`].
#[derive(Clone, Debug)]
pub struct BoxCutPiece {
    /// Clipped outer surface slices, grouped in source material order.
    pub surface_parts: Vec<BoxCutSurfacePart>,
    /// Reversed-winding inner shell pulled inward by [`BoxCutOptions::inner_shell_offset`].
    pub inner_shell: Option<Arc<CpuMesh>>,
    /// Axis-aligned minimum corner of this piece's outer vertices.
    pub bounds_min: Vec3,
    /// Axis-aligned maximum corner of this piece's outer vertices.
    pub bounds_max: Vec3,
    /// Total triangles across outer surface parts and inner shell.
    pub triangles: u64,
}

impl BoxCutPiece {
    /// Center of this piece's outer bounding box.
    #[must_use]
    pub fn bounds_center(&self) -> Vec3 {
        if self.bounds_min.x <= self.bounds_max.x {
            (self.bounds_min + self.bounds_max) * 0.5
        } else {
            Vec3::ZERO
        }
    }
}

/// A finished runtime box-cut mesh set, one chunk per [`PieceBox`].
#[derive(Clone, Debug)]
pub struct BoxCutSet {
    /// Pieces in the input [`PieceBox`] slice's order.
    pub pieces: Vec<BoxCutPiece>,
    /// Source LOD index this set was cut from.
    pub lod: u8,
    /// Cut-face material used for every piece's [`BoxCutPiece::inner_shell`].
    pub cut_material: Arc<CpuMaterial>,
    /// Elapsed milliseconds for the cut job that produced this set.
    pub cut_ms: f32,
}

impl BoxCutSet {
    /// Total triangles across all pieces (outer surface and inner shell).
    #[must_use]
    pub fn total_triangles(&self) -> u64 {
        self.pieces.iter().map(|piece| piece.triangles).sum()
    }

    /// Converts this box-cut set into a [`DestructionMeshSet`] with one chunk per piece.
    ///
    /// When a piece has one surface part, its `Arc<CpuMesh>` is shared directly with no copy.
    /// When a piece has multiple materials, the outer meshes are merged for the single-material
    /// [`DestructionMeshSet`] view; [`super::DestructionMeshes::register_box_cut`] preserves all
    /// per-material surface parts and `MeshUv1` streams when drawn through [`super::HostChunk`].
    #[must_use]
    pub fn to_destruction_mesh_set(&self) -> DestructionMeshSet {
        let surface_material = self
            .pieces
            .iter()
            .flat_map(|p| p.surface_parts.iter())
            .map(|s| Arc::clone(&s.material))
            .next()
            .unwrap_or_else(|| Arc::new(CpuMaterial::default()));
        let mut chunks = Vec::with_capacity(self.pieces.len());
        for piece in &self.pieces {
            let surface = match piece.surface_parts.as_slice() {
                [] => None,
                [single] => Some(Arc::clone(&single.mesh)),
                many => {
                    let total_v: usize = many.iter().map(|p| p.mesh.vertices.len()).sum();
                    let total_i: usize = many.iter().map(|p| p.mesh.indices.len()).sum();
                    let mut vertices = Vec::with_capacity(total_v);
                    let mut indices = Vec::with_capacity(total_i);
                    for part in many {
                        let base = vertices.len() as u32;
                        vertices.extend_from_slice(&part.mesh.vertices);
                        indices.extend(part.mesh.indices.iter().map(|&idx| base + idx));
                    }
                    Some(Arc::new(CpuMesh { vertices, indices }))
                }
            };
            chunks.push(DestructionChunkMeshes {
                lods: vec![DestructionLodMeshes {
                    surface,
                    cut: piece.inner_shell.clone(),
                }],
            });
        }
        DestructionMeshSet {
            chunks,
            surface_material,
            cut_material: Arc::clone(&self.cut_material),
        }
    }
}

/// Quantizes cut-face heat cooling into `levels` interned materials so cooling chunks reuse a
/// bounded set of materials instead of creating one per frame.
///
/// Insert as a resource on an app with [`super::DestructionDrawPlugin`] to step
/// [`super::HostChunk`] cut-face emission through interned materials; omit it (or set `levels: 0`)
/// to keep per-entity [`regia_render::RenderOverride`] fading.
#[derive(Resource, Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct HeatSteps {
    /// Discrete heat levels from cold (`0`) to fresh (`levels - 1`). `0` disables stepped swapping.
    pub levels: u8,
}

impl HeatSteps {
    /// Default number of discrete heat steps.
    pub const DEFAULT_LEVELS: u8 = 8;

    /// Maps a cooling fraction in `0.0..=1.0` (`1.0` fresh, `0.0` cold) to a step in `0..levels`.
    /// Uses a quadratic curve so fresh cuts stay bright and cool with a long dull tail.
    #[must_use]
    pub fn level(self, remaining_fraction: f32) -> u8 {
        if self.levels <= 1 || !remaining_fraction.is_finite() || remaining_fraction <= 0.0 {
            return 0;
        }
        let t = remaining_fraction.clamp(0.0, 1.0);
        let glow = t * t;
        let max_level = self.levels - 1;
        ((glow * f32::from(max_level)).ceil() as u8).min(max_level)
    }

    /// Returns the interned material for `base` and `heat` at `remaining_fraction`.
    ///
    /// Step `0` returns `base` unchanged. Nonzero steps share at most `levels - 1` interned
    /// materials per `(base, levels, heat_emissive)` tuple so repeated queries in the same step
    /// return the same `Arc<CpuMaterial>`.
    #[must_use]
    pub fn material(
        self,
        base: &Arc<CpuMaterial>,
        heat: &BreakHeat,
        remaining_fraction: f32,
    ) -> Arc<CpuMaterial> {
        let step = self.level(remaining_fraction);
        if step == 0 || self.levels <= 1 {
            return Arc::clone(base);
        }
        let clamped = heat
            .heat_emissive
            .map(|c| if c.is_finite() { c.clamp(0.0, 1.0) } else { 0.0 });
        if clamped == [0.0; 3] {
            return Arc::clone(base);
        }
        let emissive_bits = clamped.map(canon_f32_bits);
        let base_key = regia_render::shading_model::material_key(base);
        let cache_key = (base_key, self.levels, step, emissive_bits);

        type HeatMaterialKey = (u64, u8, u8, [u32; 3]);
        type HeatMaterialTable = BTreeMap<HeatMaterialKey, Arc<CpuMaterial>>;
        static INTERNED: OnceLock<Mutex<HeatMaterialTable>> = OnceLock::new();
        let mut table = INTERNED
            .get_or_init(|| Mutex::new(BTreeMap::new()))
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if table.len() >= HEAT_CACHE_SWEEP_THRESHOLD {
            table.retain(|_, mat| Arc::strong_count(mat) > 1);
        }
        Arc::clone(table.entry(cache_key).or_insert_with(|| {
            let glow = f32::from(step) / f32::from(self.levels - 1);
            let mut mat = (**base).clone();
            mat.emissive = [
                base.emissive[0] + clamped[0] * glow,
                base.emissive[1] + clamped[1] * glow,
                base.emissive[2] + clamped[2] * glow,
            ];
            mat.emissive_intensity = if base.emissive_intensity > 0.0 {
                base.emissive_intensity
            } else {
                1.0
            };
            Arc::new(mat)
        }))
    }
}

impl Default for HeatSteps {
    fn default() -> Self {
        Self {
            levels: Self::DEFAULT_LEVELS,
        }
    }
}

// ---------------------------------------------------------------------------
// Oriented-box Sutherland-Hodgman clipper.

/// One clip-space vertex pairing mesh-space attributes with box-local coordinates.
#[derive(Clone, Copy)]
struct ClipVertex {
    vertex: LabVertex,
    uv1: [f32; 2],
    local_pos: [f32; 3],
}

/// Prepared source part in mesh space, with optional UV1 guaranteed to match vertex count.
struct PreparedPart {
    material: Arc<CpuMaterial>,
    vertices: Vec<LabVertex>,
    uv1: Vec<[f32; 2]>,
    has_uv1: bool,
    indices: Vec<u32>,
}

/// Precomputed rigid frame and mesh-space AABB for one [`PieceBox`].
struct PreparedBox {
    center: Vec3,
    half: Vec3,
    inv_rot: Quat,
    aabb_lo: [f32; 3],
    aabb_hi: [f32; 3],
}

impl PreparedBox {
    fn from_piece(bx: &PieceBox) -> Self {
        let rot = if bx.rotation.length_squared() > 1e-12 && bx.rotation.is_finite() {
            bx.rotation.normalize()
        } else {
            Quat::IDENTITY
        };
        let half = Vec3::new(
            sanitize_extent(bx.half_extents.x),
            sanitize_extent(bx.half_extents.y),
            sanitize_extent(bx.half_extents.z),
        );
        let (aabb_lo, aabb_hi) = if half.x.is_finite() && half.y.is_finite() && half.z.is_finite() {
            let ex = (rot * Vec3::X).abs() * half.x
                + (rot * Vec3::Y).abs() * half.y
                + (rot * Vec3::Z).abs() * half.z
                + Vec3::splat(FACE_EPS);
            ((bx.center - ex).to_array(), (bx.center + ex).to_array())
        } else {
            ([f32::NEG_INFINITY; 3], [f32::INFINITY; 3])
        };
        Self {
            center: bx.center,
            half,
            inv_rot: rot.conjugate(),
            aabb_lo,
            aabb_hi,
        }
    }

    #[inline]
    fn to_local(&self, p: [f32; 3]) -> [f32; 3] {
        (self.inv_rot * (Vec3::from_array(p) - self.center)).to_array()
    }

    #[inline]
    fn overlaps_aabb(&self, lo: [f32; 3], hi: [f32; 3]) -> bool {
        hi[0] >= self.aabb_lo[0]
            && lo[0] <= self.aabb_hi[0]
            && hi[1] >= self.aabb_lo[1]
            && lo[1] <= self.aabb_hi[1]
            && hi[2] >= self.aabb_lo[2]
            && lo[2] <= self.aabb_hi[2]
    }

    #[inline]
    fn local_inside(&self, lp: [f32; 3], eps: f32) -> bool {
        let h = self.half.to_array();
        (0..3).all(|axis| !h[axis].is_finite() || lp[axis].abs() <= h[axis] + eps)
    }

    #[inline]
    fn contains_point(&self, p: Vec3, eps: f32) -> bool {
        self.local_inside(self.to_local(p.to_array()), eps)
    }
}

fn sanitize_extent(v: f32) -> f32 {
    if v.is_nan() { 0.0 } else { v.max(0.0) }
}

/// Output buffer for one source material slice of one piece.
#[derive(Default)]
struct PieceSlice {
    vertices: Vec<LabVertex>,
    uv1: Vec<[f32; 2]>,
    indices: Vec<u32>,
}

fn prepare_parts(parts: &[BoxCutPart]) -> Vec<PreparedPart> {
    let mut out: Vec<PreparedPart> = Vec::new();
    for part in parts {
        if part.mesh.vertices.is_empty() || part.mesh.indices.len() < 3 {
            continue;
        }
        let has_uv1 = part
            .uv1
            .as_deref()
            .is_some_and(|uv1| uv1.len() == part.mesh.vertices.len());
        let slot = match out
            .iter()
            .position(|p| Arc::ptr_eq(&p.material, &part.material) && p.has_uv1 == has_uv1)
        {
            Some(slot) => slot,
            None => {
                out.push(PreparedPart {
                    material: Arc::clone(&part.material),
                    vertices: Vec::new(),
                    uv1: Vec::new(),
                    has_uv1,
                    indices: Vec::new(),
                });
                out.len() - 1
            }
        };
        let dst = &mut out[slot];
        let base = dst.vertices.len() as u32;
        let rot = if part.pre_rotation.length_squared() > 1e-12 && part.pre_rotation.is_finite() {
            part.pre_rotation.normalize()
        } else {
            Quat::IDENTITY
        };
        let at = part.pre_translation;
        let identity = rot == Quat::IDENTITY && at == Vec3::ZERO;
        if identity {
            dst.vertices.extend_from_slice(&part.mesh.vertices);
        } else {
            dst.vertices.extend(part.mesh.vertices.iter().map(|v| {
                let p = rot * Vec3::from_array(v.position) + at;
                let n = (rot * Vec3::from_array(v.normal)).normalize_or_zero();
                let t = (rot * Vec3::new(v.tangent[0], v.tangent[1], v.tangent[2])).normalize_or_zero();
                LabVertex {
                    position: p.to_array(),
                    normal: if n == Vec3::ZERO { v.normal } else { n.to_array() },
                    tangent: if t == Vec3::ZERO {
                        v.tangent
                    } else {
                        [t.x, t.y, t.z, v.tangent[3]]
                    },
                    ..*v
                }
            }));
        }
        if has_uv1 && let Some(src_uv1) = part.uv1.as_deref() {
            dst.uv1.extend_from_slice(src_uv1);
        }
        let (tris, _) = part.mesh.indices.as_chunks::<3>();
        let v_len = part.mesh.vertices.len() as u32;
        for tri in tris {
            if tri[0] < v_len && tri[1] < v_len && tri[2] < v_len {
                dst.indices
                    .extend_from_slice(&[base + tri[0], base + tri[1], base + tri[2]]);
            }
        }
    }
    out
}

fn lerp2(a: [f32; 2], b: [f32; 2], t: f32) -> [f32; 2] {
    [a[0] + (b[0] - a[0]) * t, a[1] + (b[1] - a[1]) * t]
}

fn lerp3(a: [f32; 3], b: [f32; 3], t: f32) -> [f32; 3] {
    [
        a[0] + (b[0] - a[0]) * t,
        a[1] + (b[1] - a[1]) * t,
        a[2] + (b[2] - a[2]) * t,
    ]
}

fn lerp4(a: [f32; 4], b: [f32; 4], t: f32) -> [f32; 4] {
    [
        a[0] + (b[0] - a[0]) * t,
        a[1] + (b[1] - a[1]) * t,
        a[2] + (b[2] - a[2]) * t,
        a[3] + (b[3] - a[3]) * t,
    ]
}

fn lerp_clip_vertex(a: &ClipVertex, b: &ClipVertex, t: f32) -> ClipVertex {
    let normal = Vec3::from_array(lerp3(a.vertex.normal, b.vertex.normal, t)).normalize_or_zero();
    let tan = Vec3::from_array(lerp3(
        [a.vertex.tangent[0], a.vertex.tangent[1], a.vertex.tangent[2]],
        [b.vertex.tangent[0], b.vertex.tangent[1], b.vertex.tangent[2]],
        t,
    ))
    .normalize_or_zero();
    let (joints, weights) = if a.vertex.joints == b.vertex.joints {
        (a.vertex.joints, lerp4(a.vertex.weights, b.vertex.weights, t))
    } else if t < 0.5 {
        (a.vertex.joints, a.vertex.weights)
    } else {
        (b.vertex.joints, b.vertex.weights)
    };
    ClipVertex {
        vertex: LabVertex {
            position: lerp3(a.vertex.position, b.vertex.position, t),
            normal: if normal == Vec3::ZERO {
                a.vertex.normal
            } else {
                normal.to_array()
            },
            uv: lerp2(a.vertex.uv, b.vertex.uv, t),
            tangent: if tan == Vec3::ZERO {
                a.vertex.tangent
            } else {
                [tan.x, tan.y, tan.z, a.vertex.tangent[3]]
            },
            color: lerp4(a.vertex.color, b.vertex.color, t),
            joints,
            weights,
        },
        uv1: lerp2(a.uv1, b.uv1, t),
        local_pos: lerp3(a.local_pos, b.local_pos, t),
    }
}

/// Sutherland-Hodgman against one axis plane in box-local space: keeps
/// `local_pos[axis] >= value` when `keep_above` is `true`, else `<= value`.
fn clip_plane(input: &[ClipVertex], out: &mut Vec<ClipVertex>, axis: usize, value: f32, keep_above: bool) {
    out.clear();
    if input.is_empty() {
        return;
    }
    let inside = |v: &ClipVertex| {
        if keep_above {
            v.local_pos[axis] >= value
        } else {
            v.local_pos[axis] <= value
        }
    };
    for i in 0..input.len() {
        let a = &input[i];
        let b = &input[(i + 1) % input.len()];
        let (ia, ib) = (inside(a), inside(b));
        if ia {
            out.push(*a);
        }
        if ia != ib {
            let den = b.local_pos[axis] - a.local_pos[axis];
            let t = if den.abs() < 1e-12 {
                0.0
            } else {
                ((value - a.local_pos[axis]) / den).clamp(0.0, 1.0)
            };
            out.push(lerp_clip_vertex(a, b, t));
        }
    }
}

/// Clips a triangle against all finite planes of `bx`, leaving the convex polygon in `poly_a`.
fn clip_triangle_to_box(
    tri: [ClipVertex; 3],
    bx: &PreparedBox,
    poly_a: &mut Vec<ClipVertex>,
    poly_b: &mut Vec<ClipVertex>,
) {
    poly_a.clear();
    poly_a.extend_from_slice(&tri);
    let h = bx.half.to_array();
    for (axis, &extent) in h.iter().enumerate() {
        if !extent.is_finite() {
            continue;
        }
        clip_plane(poly_a, poly_b, axis, -extent, true);
        std::mem::swap(poly_a, poly_b);
        if poly_a.len() < 3 {
            poly_a.clear();
            return;
        }
        clip_plane(poly_a, poly_b, axis, extent, false);
        std::mem::swap(poly_a, poly_b);
        if poly_a.len() < 3 {
            poly_a.clear();
            return;
        }
    }
    // Collapse consecutive coincident vertices so grazing edges do not emit zero-area slivers.
    poly_b.clear();
    for v in poly_a.iter() {
        let dup = poly_b.last().is_some_and(|prev| {
            Vec3::from_array(prev.vertex.position).distance_squared(Vec3::from_array(v.vertex.position))
                <= DEDUP_EPS_SQ
        });
        if !dup {
            poly_b.push(*v);
        }
    }
    if poly_b.len() > 1
        && Vec3::from_array(poly_b[0].vertex.position)
            .distance_squared(Vec3::from_array(poly_b[poly_b.len() - 1].vertex.position))
            <= DEDUP_EPS_SQ
    {
        poly_b.pop();
    }
    std::mem::swap(poly_a, poly_b);
}

/// True when every vertex of `poly` lies on one of `bx`'s six boundary planes.
fn poly_lies_on_box_face(poly: &[ClipVertex], bx: &PreparedBox) -> bool {
    let h = bx.half.to_array();
    (0..3).any(|axis| {
        let extent = h[axis];
        extent.is_finite()
            && (poly
                .iter()
                .all(|v| (v.local_pos[axis] - extent).abs() <= FACE_EPS)
                || poly
                    .iter()
                    .all(|v| (v.local_pos[axis] + extent).abs() <= FACE_EPS))
    })
}

/// Area-weighted centroid and doubled area of a convex polygon in mesh space.
fn polygon_area_and_centroid(poly: &[ClipVertex]) -> Option<(f32, Vec3)> {
    if poly.len() < 3 {
        return None;
    }
    let p0 = Vec3::from_array(poly[0].vertex.position);
    let mut area2_sum = 0.0_f32;
    let mut weighted_centroid = Vec3::ZERO;
    for k in 1..poly.len() - 1 {
        let p1 = Vec3::from_array(poly[k].vertex.position);
        let p2 = Vec3::from_array(poly[k + 1].vertex.position);
        let area2 = (p1 - p0).cross(p2 - p0).length();
        if area2 * area2 > MIN_AREA2_SQ {
            area2_sum += area2;
            weighted_centroid += (p0 + p1 + p2) * (area2 / 3.0);
        }
    }
    if area2_sum * area2_sum <= MIN_AREA2_SQ {
        None
    } else {
        Some((area2_sum, weighted_centroid / area2_sum))
    }
}

/// Clips all prepared parts against all boxes, preventing duplicate emission of triangles coplanar
/// on shared faces between adjacent boxes.
fn cut_all(prepared: &[PreparedPart], boxes: &[PreparedBox]) -> Vec<Vec<PieceSlice>> {
    let mut out: Vec<Vec<PieceSlice>> = (0..boxes.len())
        .map(|_| (0..prepared.len()).map(|_| PieceSlice::default()).collect())
        .collect();
    let mut poly_a: Vec<ClipVertex> = Vec::with_capacity(16);
    let mut poly_b: Vec<ClipVertex> = Vec::with_capacity(16);

    for (m, src) in prepared.iter().enumerate() {
        let mut remaps: Vec<Vec<u32>> = (0..boxes.len())
            .map(|_| vec![u32::MAX; src.vertices.len()])
            .collect();
        let (tris, _) = src.indices.as_chunks::<3>();
        for &tri in tris {
            let v0 = src.vertices[tri[0] as usize];
            let v1 = src.vertices[tri[1] as usize];
            let v2 = src.vertices[tri[2] as usize];
            let p0 = Vec3::from_array(v0.position);
            let p1 = Vec3::from_array(v1.position);
            let p2 = Vec3::from_array(v2.position);
            if (p1 - p0).cross(p2 - p0).length_squared() <= MIN_AREA2_SQ {
                continue;
            }
            let tri_lo = p0.min(p1).min(p2).to_array();
            let tri_hi = p0.max(p1).max(p2).to_array();
            let uv1_0 = if src.has_uv1 {
                src.uv1[tri[0] as usize]
            } else {
                [0.0; 2]
            };
            let uv1_1 = if src.has_uv1 {
                src.uv1[tri[1] as usize]
            } else {
                [0.0; 2]
            };
            let uv1_2 = if src.has_uv1 {
                src.uv1[tri[2] as usize]
            } else {
                [0.0; 2]
            };

            for (b, bx) in boxes.iter().enumerate() {
                if !bx.overlaps_aabb(tri_lo, tri_hi) {
                    continue;
                }
                let cv = [
                    ClipVertex {
                        vertex: v0,
                        uv1: uv1_0,
                        local_pos: bx.to_local(v0.position),
                    },
                    ClipVertex {
                        vertex: v1,
                        uv1: uv1_1,
                        local_pos: bx.to_local(v1.position),
                    },
                    ClipVertex {
                        vertex: v2,
                        uv1: uv1_2,
                        local_pos: bx.to_local(v2.position),
                    },
                ];
                let all_inside = cv.iter().all(|c| bx.local_inside(c.local_pos, 0.0));
                if all_inside {
                    if poly_lies_on_box_face(&cv, bx) {
                        let centroid = (p0 + p1 + p2) / 3.0;
                        if boxes[..b]
                            .iter()
                            .any(|prev| prev.contains_point(centroid, FACE_EPS))
                        {
                            continue;
                        }
                    }
                    let slice = &mut out[b][m];
                    let remap = &mut remaps[b];
                    for (k, &vi) in tri.iter().enumerate() {
                        let slot = &mut remap[vi as usize];
                        if *slot == u32::MAX {
                            *slot = slice.vertices.len() as u32;
                            slice.vertices.push(cv[k].vertex);
                            if src.has_uv1 {
                                slice.uv1.push(cv[k].uv1);
                            }
                        }
                        slice.indices.push(*slot);
                    }
                    continue;
                }

                clip_triangle_to_box(cv, bx, &mut poly_a, &mut poly_b);
                let Some((_, centroid)) = polygon_area_and_centroid(&poly_a) else {
                    continue;
                };
                if poly_lies_on_box_face(&poly_a, bx)
                    && boxes[..b]
                        .iter()
                        .any(|prev| prev.contains_point(centroid, FACE_EPS))
                {
                    continue;
                }
                let slice = &mut out[b][m];
                let base = slice.vertices.len() as u32;
                let p_base = Vec3::from_array(poly_a[0].vertex.position);
                slice.vertices.extend(poly_a.iter().map(|v| v.vertex));
                if src.has_uv1 {
                    slice.uv1.extend(poly_a.iter().map(|v| v.uv1));
                }
                for k in 1..poly_a.len() - 1 {
                    let pa = Vec3::from_array(poly_a[k].vertex.position);
                    let pb = Vec3::from_array(poly_a[k + 1].vertex.position);
                    if (pa - p_base).cross(pb - p_base).length_squared() > MIN_AREA2_SQ {
                        let k32 = k as u32;
                        slice
                            .indices
                            .extend_from_slice(&[base, base + k32, base + k32 + 1]);
                    }
                }
            }
        }
    }
    out
}

/// Borrows the `want` source triangles nearest `center` by centroid in deterministic order so a
/// piece whose box caught no geometry still draws a slice of the intact mesh.
fn nearest_slices(prepared: &[PreparedPart], center: Vec3, want: usize) -> Vec<PieceSlice> {
    if want == 0 {
        return prepared.iter().map(|_| PieceSlice::default()).collect();
    }
    let mut all: Vec<(f32, usize, usize)> = Vec::new();
    for (m, src) in prepared.iter().enumerate() {
        let (tris, _) = src.indices.as_chunks::<3>();
        for (t, tri) in tris.iter().enumerate() {
            let p0 = Vec3::from_array(src.vertices[tri[0] as usize].position);
            let p1 = Vec3::from_array(src.vertices[tri[1] as usize].position);
            let p2 = Vec3::from_array(src.vertices[tri[2] as usize].position);
            if (p1 - p0).cross(p2 - p0).length_squared() <= MIN_AREA2_SQ {
                continue;
            }
            let c = (p0 + p1 + p2) / 3.0;
            all.push((c.distance_squared(center), m, t));
        }
    }
    let keep = want.min(all.len());
    if keep == 0 {
        return prepared.iter().map(|_| PieceSlice::default()).collect();
    }
    // Total ordering on (distance_squared, part_index, tri_index) makes tie breaks bit-stable.
    all.select_nth_unstable_by(keep - 1, |a, b| {
        a.0.total_cmp(&b.0)
            .then_with(|| a.1.cmp(&b.1))
            .then_with(|| a.2.cmp(&b.2))
    });
    let chosen = &mut all[..keep];
    chosen.sort_unstable_by_key(|&(_, m, t)| (m, t));

    let mut out: Vec<PieceSlice> = prepared.iter().map(|_| PieceSlice::default()).collect();
    for &(_, m, t) in chosen.iter() {
        let src = &prepared[m];
        let slice = &mut out[m];
        let base_idx = t * 3;
        for &vi in &src.indices[base_idx..base_idx + 3] {
            slice.indices.push(slice.vertices.len() as u32);
            slice.vertices.push(src.vertices[vi as usize]);
            if src.has_uv1 {
                slice.uv1.push(src.uv1[vi as usize]);
            }
        }
    }
    out
}

/// Builds a [`BoxCutPiece`] (outer surface parts + reversed-winding inner shell) from its slices.
fn finish_piece(
    slices: Vec<PieceSlice>,
    prepared: &[PreparedPart],
    box_center: Vec3,
    options: &BoxCutOptions,
) -> BoxCutPiece {
    let shift = if options.recenter_to_box {
        box_center
    } else {
        Vec3::ZERO
    };
    let offset = if options.inner_shell_offset.is_finite() {
        options.inner_shell_offset.max(0.0)
    } else {
        DEFAULT_INNER_SHELL_OFFSET
    };

    let mut bounds_min = Vec3::splat(f32::INFINITY);
    let mut bounds_max = Vec3::splat(f32::NEG_INFINITY);
    let mut surface_parts = Vec::new();
    let mut inner_vertices = Vec::new();
    let mut inner_indices = Vec::new();
    let mut triangles = 0u64;

    for (m, mut slice) in slices.into_iter().enumerate() {
        if slice.indices.len() < 3 {
            continue;
        }
        if shift != Vec3::ZERO {
            for v in &mut slice.vertices {
                v.position = (Vec3::from_array(v.position) - shift).to_array();
            }
        }
        for v in &slice.vertices {
            let q = Vec3::from_array(v.position);
            bounds_min = bounds_min.min(q);
            bounds_max = bounds_max.max(q);
        }

        let inner_base = inner_vertices.len() as u32;
        inner_vertices.extend(slice.vertices.iter().map(|v| {
            let n = Vec3::from_array(v.normal).normalize_or_zero();
            LabVertex {
                position: (Vec3::from_array(v.position) - n * offset).to_array(),
                normal: (-n).to_array(),
                tangent: [-v.tangent[0], -v.tangent[1], -v.tangent[2], v.tangent[3]],
                color: [1.0, 1.0, 1.0, 1.0],
                ..*v
            }
        }));
        let (tris, _) = slice.indices.as_chunks::<3>();
        for tri in tris {
            inner_indices.extend_from_slice(&[inner_base + tri[0], inner_base + tri[2], inner_base + tri[1]]);
        }

        let part_tris = (slice.indices.len() / 3) as u64;
        triangles += part_tris * 2;
        let uv1 = if prepared[m].has_uv1 && slice.uv1.len() == slice.vertices.len() {
            Some(Arc::new(slice.uv1))
        } else {
            None
        };
        surface_parts.push(BoxCutSurfacePart {
            mesh: Arc::new(CpuMesh {
                vertices: slice.vertices,
                indices: slice.indices,
            }),
            material: Arc::clone(&prepared[m].material),
            uv1,
        });
    }

    let inner_shell = (!inner_indices.is_empty()).then(|| {
        Arc::new(CpuMesh {
            vertices: inner_vertices,
            indices: inner_indices,
        })
    });
    if bounds_min.x > bounds_max.x {
        bounds_min = Vec3::ZERO;
        bounds_max = Vec3::ZERO;
    }

    BoxCutPiece {
        surface_parts,
        inner_shell,
        bounds_min,
        bounds_max,
        triangles,
    }
}

/// Cuts an intact mesh (`parts`) into one chunk per [`PieceBox`] using [`BoxCutOptions::default`].
///
/// Returns `None` when `parts` contains no valid triangles or `boxes` is empty.
#[must_use]
pub fn cut_mesh(parts: &[BoxCutPart], boxes: &[PieceBox], lod: u8) -> Option<BoxCutSet> {
    cut_mesh_with_options(parts, boxes, lod, &BoxCutOptions::default())
}

/// Cuts an intact mesh (`parts`) into one chunk per [`PieceBox`] with explicit [`BoxCutOptions`].
///
/// Returns `None` when `parts` contains no valid triangles or `boxes` is empty.
#[must_use]
pub fn cut_mesh_with_options(
    parts: &[BoxCutPart],
    boxes: &[PieceBox],
    lod: u8,
    options: &BoxCutOptions,
) -> Option<BoxCutSet> {
    let _span = tracing::debug_span!(
        target: "regia_framework",
        "box_cut_mesh",
        parts = parts.len(),
        boxes = boxes.len(),
        lod,
    )
    .entered();

    if boxes.is_empty() {
        return None;
    }
    let prepared = prepare_parts(parts);
    if prepared.iter().all(|p| p.indices.len() < 3) {
        return None;
    }
    #[cfg(not(target_arch = "wasm32"))]
    let started = std::time::Instant::now();
    let prepared_boxes: Vec<PreparedBox> = boxes.iter().map(PreparedBox::from_piece).collect();
    let cuts = cut_all(&prepared, &prepared_boxes);

    let mut pieces = Vec::with_capacity(boxes.len());
    for (slices, bx) in cuts.into_iter().zip(boxes) {
        let empty = slices.iter().all(|s| s.indices.len() < 3);
        let slices = if empty {
            nearest_slices(&prepared, bx.center, options.nearest_fallback_tris)
        } else {
            slices
        };
        pieces.push(finish_piece(slices, &prepared, bx.center, options));
    }

    #[cfg(not(target_arch = "wasm32"))]
    let cut_ms = started.elapsed().as_secs_f32() * 1000.0;
    #[cfg(target_arch = "wasm32")]
    let cut_ms = 0.0;

    Some(BoxCutSet {
        pieces,
        lod,
        cut_material: Arc::clone(&options.cut_material),
        cut_ms,
    })
}

// ---------------------------------------------------------------------------
// Deterministic layout hash and cache key.

fn canon_f32_bits(v: f32) -> u32 {
    if v == 0.0 { 0 } else { v.to_bits() }
}

/// Deterministic 64-bit hash of a [`PieceBox`] slice, invariant under `-0.0` vs `+0.0` and
/// quaternion double-cover (`q` vs `-q`).
#[must_use]
pub fn hash_piece_boxes(boxes: &[PieceBox]) -> u64 {
    let mut hasher = blake3::Hasher::new();
    hasher.update(&(boxes.len() as u64).to_le_bytes());
    for bx in boxes {
        for v in [
            bx.center.x,
            bx.center.y,
            bx.center.z,
            bx.half_extents.x,
            bx.half_extents.y,
            bx.half_extents.z,
        ] {
            hasher.update(&canon_f32_bits(v).to_le_bytes());
        }
        let mut q = if bx.rotation.length_squared() > 1e-12 && bx.rotation.is_finite() {
            bx.rotation.normalize()
        } else {
            Quat::IDENTITY
        };
        let first_nonzero = [q.w, q.x, q.y, q.z].into_iter().find(|&c| c != 0.0);
        if first_nonzero.is_some_and(|c| c < 0.0) {
            q = -q;
        }
        for v in [q.x, q.y, q.z, q.w] {
            hasher.update(&canon_f32_bits(v).to_le_bytes());
        }
    }
    let hash = hasher.finalize();
    let bytes = hash.as_bytes();
    u64::from_le_bytes([
        bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5], bytes[6], bytes[7],
    ])
}

/// Cache key identifying a cut set: source identifier, LOD, and piece-box layout hash.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct BoxCutKey {
    /// Stable identifier for the intact source mesh.
    pub source: String,
    /// Source LOD index.
    pub lod: u8,
    /// Hash of the [`PieceBox`] slice ([`hash_piece_boxes`]).
    pub layout_hash: u64,
}

impl BoxCutKey {
    /// Builds a key from `source`, `lod`, and the layout hash of `boxes`.
    #[must_use]
    pub fn new(source: impl Into<String>, lod: u8, boxes: &[PieceBox]) -> Self {
        Self {
            source: source.into(),
            lod,
            layout_hash: hash_piece_boxes(boxes),
        }
    }
}

/// Runtime counters for [`BoxCutCache`] (reported by `destruction.box_cut_stats`).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct BoxCutStats {
    /// Finished cut sets currently resident in the cache.
    pub sets_cached: usize,
    /// Requests currently queued or running on the background worker.
    pub pending: usize,
    /// Total triangles across all cached sets (outer surface and inner shell).
    pub triangles: u64,
    /// Elapsed milliseconds of the most recently completed cut job.
    pub last_cut_ms: f32,
    /// Distinct renderer cache keys currently pinned by [`BoxCutCache::upload_ahead`].
    pub pinned_keys: usize,
    /// Mesh parts still waiting in the upload-ahead queue.
    pub pending_upload_parts: usize,
}

// ---------------------------------------------------------------------------
// Background worker and cache resource.

struct CutJob {
    key: BoxCutKey,
    parts: Vec<BoxCutPart>,
    boxes: Vec<PieceBox>,
    options: BoxCutOptions,
}

#[cfg(not(target_arch = "wasm32"))]
struct CutResult {
    key: BoxCutKey,
    set: Option<BoxCutSet>,
    cut_ms: f32,
}

struct CachedSet {
    set: Arc<BoxCutSet>,
    last_used_secs: f64,
}

struct PendingUpload {
    set_key: BoxCutKey,
    mesh_key: u64,
    material_key: u64,
    tris: u64,
}

/// Background worker and cache for runtime box-cut chunk sets.
///
/// Requests run on a single named background thread (`regia-box-cut` on native targets), keyed by
/// `(source, lod, layout_hash)`. [`Self::get`] is non-blocking. Unused sets are evicted after
/// [`Self::idle_seconds`], and [`Self::upload_ahead`] pins finished sets into
/// [`FrameRenderer::pin_keys`] under a per-frame triangle budget using [`regia_render::mesh_key`]
/// and [`regia_render::shading_model::material_key`].
#[derive(Resource)]
pub struct BoxCutCache {
    /// Idle duration (seconds) after which an unused cached set is dropped.
    pub idle_seconds: f32,
    /// Per-frame triangle budget used by the ECS update system for [`Self::upload_ahead`].
    pub upload_budget_tris: u64,
    sets: BTreeMap<BoxCutKey, CachedSet>,
    pending: BTreeSet<BoxCutKey>,
    asset_bindings: BTreeMap<BoxCutKey, Vec<String>>,
    upload_queue: VecDeque<PendingUpload>,
    pinned_by_set: BTreeMap<BoxCutKey, BTreeSet<u64>>,
    unpin_queue: Vec<u64>,
    clock_secs: f64,
    last_cut_ms: f32,
    #[cfg(not(target_arch = "wasm32"))]
    tx: Option<Mutex<mpsc::Sender<CutJob>>>,
    #[cfg(not(target_arch = "wasm32"))]
    rx: Option<Mutex<mpsc::Receiver<CutResult>>>,
}

impl Default for BoxCutCache {
    fn default() -> Self {
        Self::new()
    }
}

impl std::fmt::Debug for BoxCutCache {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BoxCutCache")
            .field("idle_seconds", &self.idle_seconds)
            .field("upload_budget_tris", &self.upload_budget_tris)
            .field("sets_cached", &self.sets.len())
            .field("pending", &self.pending.len())
            .field("clock_secs", &self.clock_secs)
            .field("last_cut_ms", &self.last_cut_ms)
            .finish()
    }
}

impl BoxCutCache {
    /// Creates an empty cache with [`DEFAULT_IDLE_SECONDS`] and [`DEFAULT_UPLOAD_BUDGET_TRIS`].
    #[must_use]
    pub fn new() -> Self {
        Self {
            idle_seconds: DEFAULT_IDLE_SECONDS,
            upload_budget_tris: DEFAULT_UPLOAD_BUDGET_TRIS,
            sets: BTreeMap::new(),
            pending: BTreeSet::new(),
            asset_bindings: BTreeMap::new(),
            upload_queue: VecDeque::new(),
            pinned_by_set: BTreeMap::new(),
            unpin_queue: Vec::new(),
            clock_secs: 0.0,
            last_cut_ms: 0.0,
            #[cfg(not(target_arch = "wasm32"))]
            tx: None,
            #[cfg(not(target_arch = "wasm32"))]
            rx: None,
        }
    }

    /// Sets the logical clock (seconds) used for idle-set eviction.
    pub fn set_clock(&mut self, seconds: f64) {
        if seconds.is_finite() && seconds >= 0.0 {
            self.clock_secs = seconds;
        }
    }

    /// Advances the logical clock by `delta_seconds`.
    pub fn advance_clock(&mut self, delta_seconds: f64) {
        if delta_seconds.is_finite() && delta_seconds > 0.0 {
            self.clock_secs += delta_seconds;
        }
    }

    /// Current logical clock value in seconds.
    #[must_use]
    pub fn clock(&self) -> f64 {
        self.clock_secs
    }

    /// Queues a box cut on the background worker with [`BoxCutOptions::default`].
    ///
    /// Deduplicates requests whose `(source, lod, layout_hash)` is already cached or pending.
    pub fn request(
        &mut self,
        source_key: impl Into<String>,
        lod: u8,
        parts: Vec<BoxCutPart>,
        boxes: Vec<PieceBox>,
    ) -> BoxCutKey {
        self.request_with_options(source_key, lod, parts, boxes, BoxCutOptions::default())
    }

    /// Queues a box cut with explicit [`BoxCutOptions`] on the background worker.
    pub fn request_with_options(
        &mut self,
        source_key: impl Into<String>,
        lod: u8,
        parts: Vec<BoxCutPart>,
        boxes: Vec<PieceBox>,
        options: BoxCutOptions,
    ) -> BoxCutKey {
        let key = BoxCutKey::new(source_key, lod, &boxes);
        if let Some(entry) = self.sets.get_mut(&key) {
            entry.last_used_secs = self.clock_secs;
            return key;
        }
        if self.pending.contains(&key) {
            return key;
        }
        self.dispatch_job(CutJob {
            key: key.clone(),
            parts,
            boxes,
            options,
        });
        key
    }

    /// Queues a box cut and binds it to `asset_name` so [`super::DestructionDrawPlugin`]
    /// automatically registers the finished set into [`super::DestructionMeshes::register_box_cut`]
    /// on the frame it lands.
    pub fn request_for_asset(
        &mut self,
        asset_name: impl Into<String>,
        source_key: impl Into<String>,
        lod: u8,
        parts: Vec<BoxCutPart>,
        boxes: Vec<PieceBox>,
    ) -> BoxCutKey {
        let asset_name = asset_name.into();
        let key = self.request(source_key, lod, parts, boxes);
        let names = self.asset_bindings.entry(key.clone()).or_default();
        if !names.contains(&asset_name) {
            names.push(asset_name);
        }
        key
    }

    /// Inserts an already-cut set into the cache and queues its parts for [`Self::upload_ahead`].
    pub fn insert_ready(&mut self, key: BoxCutKey, set: BoxCutSet) -> Arc<BoxCutSet> {
        self.last_cut_ms = set.cut_ms;
        self.pending.remove(&key);
        self.install_set(key, set)
    }

    /// Non-blocking drain of finished background jobs into the cache. Returns newly landed sets.
    pub fn drain(&mut self) -> Vec<(BoxCutKey, Arc<BoxCutSet>)> {
        #[cfg(target_arch = "wasm32")]
        {
            Vec::new()
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            let mut results = Vec::new();
            if let Some(rx) = self.rx.as_ref()
                && let Ok(rx) = rx.lock()
            {
                while let Ok(done) = rx.try_recv() {
                    results.push(done);
                }
            }
            let mut landed = Vec::with_capacity(results.len());
            for done in results {
                self.pending.remove(&done.key);
                self.last_cut_ms = done.cut_ms;
                if let Some(set) = done.set {
                    let arc = self.install_set(done.key.clone(), set);
                    landed.push((done.key, arc));
                } else {
                    self.asset_bindings.remove(&done.key);
                }
            }
            landed
        }
    }

    /// Non-blocking lookup of a cached set. Drains finished worker results first and refreshes the
    /// set's last-used timestamp.
    pub fn get(&mut self, key: &BoxCutKey) -> Option<Arc<BoxCutSet>> {
        let _ = self.drain();
        let entry = self.sets.get_mut(key)?;
        entry.last_used_secs = self.clock_secs;
        Some(Arc::clone(&entry.set))
    }

    /// Read-only lookup that does not drain the worker or refresh the idle timestamp.
    #[must_use]
    pub fn peek(&self, key: &BoxCutKey) -> Option<&Arc<BoxCutSet>> {
        self.sets.get(key).map(|entry| &entry.set)
    }

    /// Drops cached sets unused for at least [`Self::idle_seconds`] according to the current clock.
    /// Returns the number of evicted sets.
    pub fn evict_idle(&mut self) -> usize {
        if !self.idle_seconds.is_finite() || self.idle_seconds < 0.0 {
            return 0;
        }
        let limit = f64::from(self.idle_seconds);
        let now = self.clock_secs;
        let expired: Vec<BoxCutKey> = self
            .sets
            .iter()
            .filter(|(_, entry)| now - entry.last_used_secs >= limit)
            .map(|(key, _)| key.clone())
            .collect();
        if expired.is_empty() {
            return 0;
        }
        let expired_set: BTreeSet<BoxCutKey> = expired.iter().cloned().collect();
        for key in &expired {
            self.sets.remove(key);
            self.asset_bindings.remove(key);
        }
        self.upload_queue
            .retain(|item| !expired_set.contains(&item.set_key));

        let mut released_candidates = Vec::new();
        for key in &expired {
            if let Some(keys) = self.pinned_by_set.remove(key) {
                released_candidates.extend(keys);
            }
        }
        if !released_candidates.is_empty() {
            let still_pinned: BTreeSet<u64> = self
                .pinned_by_set
                .values()
                .flat_map(|keys| keys.iter().copied())
                .collect();
            for key in released_candidates {
                if !still_pinned.contains(&key) {
                    self.unpin_queue.push(key);
                }
            }
        }
        expired.len()
    }

    /// Pins up to `budget_tris_per_frame` triangles of finished box-cut sets into `renderer` using
    /// [`regia_render::mesh_key`] and [`regia_render::shading_model::material_key`], and unpins
    /// keys belonging to evicted sets. Returns the keys pinned during this call.
    pub fn upload_ahead(&mut self, renderer: &mut FrameRenderer, budget_tris_per_frame: u64) -> Vec<u64> {
        let _span = tracing::debug_span!(
            target: "regia_framework",
            "box_cut_upload_ahead",
            budget_tris = budget_tris_per_frame,
            queued_parts = self.upload_queue.len(),
            unpin_keys = self.unpin_queue.len(),
        )
        .entered();

        if !self.unpin_queue.is_empty() {
            renderer.unpin_keys(std::mem::take(&mut self.unpin_queue));
        }
        if budget_tris_per_frame == 0 || self.upload_queue.is_empty() {
            return Vec::new();
        }

        let mut pinned_now = BTreeSet::new();
        let mut tris_spent = 0u64;
        let mut took_any = false;

        while let Some(front) = self.upload_queue.front() {
            if took_any && tris_spent.saturating_add(front.tris) > budget_tris_per_frame {
                break;
            }
            let Some(item) = self.upload_queue.pop_front() else {
                break;
            };
            if !self.sets.contains_key(&item.set_key) {
                continue;
            }
            took_any = true;
            tris_spent = tris_spent.saturating_add(item.tris);
            let set_pins = self.pinned_by_set.entry(item.set_key).or_default();
            if item.mesh_key != 0 {
                set_pins.insert(item.mesh_key);
                pinned_now.insert(item.mesh_key);
            }
            if item.material_key != 0 {
                set_pins.insert(item.material_key);
                pinned_now.insert(item.material_key);
            }
        }

        let keys: Vec<u64> = pinned_now.into_iter().collect();
        if !keys.is_empty() {
            renderer.pin_keys(keys.iter().copied());
        }
        keys
    }

    /// Number of cut mesh parts still waiting to be pinned by [`Self::upload_ahead`].
    #[must_use]
    pub fn pending_upload_parts(&self) -> usize {
        self.upload_queue.len()
    }

    /// All renderer cache keys currently pinned by this cache.
    #[must_use]
    pub fn pinned_keys(&self) -> BTreeSet<u64> {
        self.pinned_by_set
            .values()
            .flat_map(|keys| keys.iter().copied())
            .collect()
    }

    /// Snapshot of cache counters for telemetry and the `destruction.box_cut_stats` agent method.
    #[must_use]
    pub fn stats(&self) -> BoxCutStats {
        let triangles = self.sets.values().map(|entry| entry.set.total_triangles()).sum();
        BoxCutStats {
            sets_cached: self.sets.len(),
            pending: self.pending.len(),
            triangles,
            last_cut_ms: self.last_cut_ms,
            pinned_keys: self.pinned_keys().len(),
            pending_upload_parts: self.upload_queue.len(),
        }
    }

    fn take_asset_bindings(&mut self, key: &BoxCutKey) -> Vec<String> {
        self.asset_bindings.remove(key).unwrap_or_default()
    }

    fn install_set(&mut self, key: BoxCutKey, set: BoxCutSet) -> Arc<BoxCutSet> {
        let arc = Arc::new(set);
        let cut_mat_key = regia_render::shading_model::material_key(&arc.cut_material);
        for piece in &arc.pieces {
            for part in &piece.surface_parts {
                self.upload_queue.push_back(PendingUpload {
                    set_key: key.clone(),
                    mesh_key: regia_render::mesh_key(&part.mesh),
                    material_key: regia_render::shading_model::material_key(&part.material),
                    tris: (part.mesh.indices.len() / 3) as u64,
                });
            }
            if let Some(inner) = &piece.inner_shell {
                self.upload_queue.push_back(PendingUpload {
                    set_key: key.clone(),
                    mesh_key: regia_render::mesh_key(inner),
                    material_key: cut_mat_key,
                    tris: (inner.indices.len() / 3) as u64,
                });
            }
        }
        self.sets.insert(
            key,
            CachedSet {
                set: Arc::clone(&arc),
                last_used_secs: self.clock_secs,
            },
        );
        arc
    }

    fn dispatch_job(&mut self, job: CutJob) {
        #[cfg(target_arch = "wasm32")]
        {
            let _span = tracing::debug_span!(
                target: "regia_framework",
                "box_cut_job",
                source = %job.key.source,
                lod = job.key.lod,
                boxes = job.boxes.len(),
            )
            .entered();
            if let Some(set) = cut_mesh_with_options(&job.parts, &job.boxes, job.key.lod, &job.options) {
                self.last_cut_ms = set.cut_ms;
                let _ = self.install_set(job.key, set);
            }
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            if self.tx.is_none() {
                let (job_tx, job_rx) = mpsc::channel::<CutJob>();
                let (done_tx, done_rx) = mpsc::channel::<CutResult>();
                let spawned = std::thread::Builder::new()
                    .name("regia-box-cut".into())
                    .spawn(move || {
                        for job in job_rx {
                            let _span = tracing::debug_span!(
                                target: "regia_framework",
                                "box_cut_job",
                                source = %job.key.source,
                                lod = job.key.lod,
                                boxes = job.boxes.len(),
                            )
                            .entered();
                            let started = std::time::Instant::now();
                            let set =
                                cut_mesh_with_options(&job.parts, &job.boxes, job.key.lod, &job.options);
                            let cut_ms = started.elapsed().as_secs_f32() * 1000.0;
                            let set = set.map(|mut s| {
                                s.cut_ms = cut_ms;
                                s
                            });
                            if done_tx
                                .send(CutResult {
                                    key: job.key,
                                    set,
                                    cut_ms,
                                })
                                .is_err()
                            {
                                return;
                            }
                        }
                    });
                if spawned.is_ok() {
                    self.tx = Some(Mutex::new(job_tx));
                    self.rx = Some(Mutex::new(done_rx));
                } else {
                    // Fallback to synchronous cut if the OS refuses to spawn a worker thread.
                    if let Some(set) =
                        cut_mesh_with_options(&job.parts, &job.boxes, job.key.lod, &job.options)
                    {
                        self.last_cut_ms = set.cut_ms;
                        let _ = self.install_set(job.key, set);
                    }
                    return;
                }
            }
            let key = job.key.clone();
            let sent = self
                .tx
                .as_ref()
                .and_then(|tx| tx.lock().ok())
                .is_some_and(|tx| tx.send(job).is_ok());
            if sent {
                self.pending.insert(key);
            } else {
                self.tx = None;
                self.rx = None;
            }
        }
    }
}

/// ECS update system installed by [`super::DestructionDrawPlugin`]: advances the cache clock,
/// drains finished cuts, registers asset-bound sets, evicts idle sets, and runs
/// [`BoxCutCache::upload_ahead`] against [`regia_render::RuntimeRenderer`].
pub(super) fn tick_box_cut_cache(
    time: Option<Res<Time>>,
    mut cache: ResMut<BoxCutCache>,
    mut meshes: ResMut<super::DestructionMeshes>,
    mut renderer: Option<ResMut<regia_render::RuntimeRenderer>>,
) {
    if let Some(time) = time {
        let elapsed = time.elapsed().as_secs_f64();
        if elapsed > cache.clock_secs {
            cache.clock_secs = elapsed;
        }
    }
    let landed = cache.drain();
    // Register any pre-bound sets (including synchronous completions on single-threaded targets).
    let ready_bound: Vec<(BoxCutKey, Arc<BoxCutSet>)> = cache
        .asset_bindings
        .keys()
        .filter_map(|k| cache.sets.get(k).map(|entry| (k.clone(), Arc::clone(&entry.set))))
        .collect();
    for (key, set) in landed.into_iter().chain(ready_bound) {
        for asset_name in cache.take_asset_bindings(&key) {
            meshes.register_box_cut(asset_name, (*set).clone());
        }
    }
    let _ = cache.evict_idle();
    if let Some(renderer) = renderer.as_deref_mut() {
        let budget = cache.upload_budget_tris;
        let _ = cache.upload_ahead(&mut renderer.0, budget);
    }
}
