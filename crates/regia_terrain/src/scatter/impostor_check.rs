// SPDX-License-Identifier: MPL-2.0
//! Mesh-to-impostor handoff scores (ADR-16493).
//!
//! For one stand-in tree the check bakes an octahedral card, then draws the full mesh and the
//! impostor from the same perspective rays. The mesh is a closest-hit ray cast. The impostor is
//! the three-capture blend of `imp_surface` / `imp_tap` in `gpu/impostor.wgsl` (mip 0, white draw
//! tint, each part's base colour baked into the card). Both are shaded with one directional key
//! and composited on the same background, then scored with LDR-FLIP
//! ([`regia_render::compare::flip`]).
//!
//! The pictures are the capture error of that reconstruction. They are not a terrain forward
//! frame: no cascaded shadows, no atmosphere, no dither. The runtime hand-over is a dither
//! (`imp_dither_discard`); the cross-fade score composites the two pictures with the linear band
//! `imp_band`, which bounds a pop when the pictures differ.
//!
//! [`ImpostorSettings::default`] stays grid 8. [`grid_study`] reports grids 8, 10, 12 and 16 and
//! [`recommend_hero`] proposes a hero override. It does not write the default.

use regia_core::glam::Vec3;
use regia_render::{LabMaterial, LabVertex};

use super::forest::stress::{ForestSpec, StandinTree, standin_tree};
use super::impostor::{
    ImpostorCard, ImpostorPart, ImpostorSettings, ImpostorSource, bake_cards, bake_plant_card, capture_basis,
    hemi_oct_decode, hemi_oct_encode, mapped_normal, sample_texture, srgb_to_linear as texel_to_linear,
};
use super::impostor_import::ImportedImpostor;

/// Stand-in trees the check draws. Canopy kinds use [`ForestSpec::default`]'s canopy fade;
/// the shrub uses the understory fade.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SampleTree {
    /// [`StandinTree::broadleaf`].
    Broadleaf,
    /// [`StandinTree::conifer`].
    Conifer,
    /// [`StandinTree::bush`], the understory shrub.
    Shrub,
}

impl SampleTree {
    /// Broadleaf, conifer, shrub.
    #[must_use]
    pub fn all() -> [Self; 3] {
        [Self::Broadleaf, Self::Conifer, Self::Shrub]
    }

    /// Stable name (`broadleaf`, `conifer`, `shrub`).
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::Broadleaf => "broadleaf",
            Self::Conifer => "conifer",
            Self::Shrub => "shrub",
        }
    }

    /// Parses [`Self::name`], or `None`.
    #[must_use]
    pub fn parse(name: &str) -> Option<Self> {
        match name {
            "broadleaf" => Some(Self::Broadleaf),
            "conifer" => Some(Self::Conifer),
            "shrub" => Some(Self::Shrub),
            _ => None,
        }
    }
}

/// How the three-tap lookup is moved before the cell is chosen.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CaptureShift {
    /// The view direction's own three captures.
    None,
    /// One cell toward +X on the octahedral grid, clamped to the grid. A wrong capture.
    OneCellX,
}

/// What one score call bakes and draws.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CheckRequest {
    /// Captures per side, clamped to 2..=16 by [`ImpostorSettings::sanitized`].
    pub grid: u32,
    /// Pixels per capture, clamped to a power of two in 8..=128.
    pub cell: u32,
    /// Square image side, clamped to 8..=128.
    pub image_side: u32,
    /// Capture lookup.
    pub shift: CaptureShift,
}

impl Default for CheckRequest {
    fn default() -> Self {
        Self {
            grid: ImpostorSettings::default().grid,
            cell: ImpostorSettings::default().cell,
            image_side: IMAGE_SIDE,
            shift: CaptureShift::None,
        }
    }
}

/// Side of the gated pictures, pixels.
pub const IMAGE_SIDE: u32 = 64;

/// View directions in one switch set.
pub const VIEW_COUNT: usize = 12;

/// Steps of the moving-camera cross-fade (fixed; not a wall-clock budget).
pub const CROSSFADE_STEPS: u32 = 32;

/// LDR-FLIP mean the gated pictures must stay under.
///
/// The worst view of the three stand-in trees, at the fade start and the fade end, measured
/// for grid 8 / cell 32 / a 64² picture, plus a margin. The shrub's low-elevation view scored
/// 0.0426; 0.050 leaves that margin and still sits under the shrub's one-cell shift (0.0785).
/// A conifer's shift (0.0125) stays under this cap, so the broken-capture check is per tree:
/// [`SHIFT_FLIP_MARGIN`]. ADR-16493 records the measurement.
pub const SWITCH_FLIP_MEAN_BOUND: f32 = 0.050;

/// Extra FLIP mean a one-cell capture shift must add, on that same tree.
///
/// The smallest measured gap is the conifer (0.00788 to 0.01248). 0.003 sits inside every
/// tree's gap.
pub const SHIFT_FLIP_MARGIN: f32 = 0.003;

/// Loosest per-tree luminance cap. The gate is [`crossfade_luma_step_bound`].
pub const CROSSFADE_LUMA_STEP_BOUND: f32 = 0.000_007_4;

/// Largest per-step change of coverage (blended alpha at least 0.5) across [`CROSSFADE_STEPS`].
///
/// The measured step is two pixels of a 64² picture (0.000488) for both the linear band and
/// the hard cut: the silhouettes agree, so a hard cut does not move coverage further.
pub const CROSSFADE_COVERAGE_STEP_BOUND: f32 = 0.001;

/// Grid the engine keeps. [`grid_study`] does not change it.
pub const PROPOSED_DEFAULT_GRID: u32 = 8;

/// Hero grid when [`recommend_hero`] says 12 is worth the atlas. `None` keeps every tree on 8.
///
/// Grid 12's worst switch FLIP is 0.0301 against grid 8's 0.0416 (a 28% drop) and the three
/// atlases are 2.25 times as large, inside the 20% / 3× rule.
pub const HERO_GRID: Option<u32> = Some(12);

/// `true` after [`SWITCH_FLIP_MEAN_BOUND`] was set from a measured run (ADR-16493).
pub const BOUNDS_MEASURED: bool = true;

/// Per-tree cap on the cross-fade's largest luminance step.
///
/// Each value sits between that tree's linear-band step and its hard-cut step on a 64²
/// picture at the reference field of view. Frame-mean steps are small because a stand-in
/// covers only a few pixels at the fade distance.
#[must_use]
pub fn crossfade_luma_step_bound(tree: SampleTree) -> f32 {
    match tree {
        SampleTree::Broadleaf => 0.000_006_4,
        SampleTree::Conifer => 0.000_007_4,
        SampleTree::Shrub => 0.000_003_2,
    }
}

/// When grid 12 is a hero override, and when every tree stays on grid 8.
pub const HERO_RULE: &str = "Grid 12 is a hero override when its worst switch FLIP is at least \
20% below grid 8 and its atlas is at most 3 times grid 8. Otherwise every tree stays on grid 8.";

/// Relative drop in worst FLIP (grid 8 minus grid 12, over grid 8) required before a hero override.
pub const HERO_FLIP_DROP: f32 = 0.20;

/// Atlas bytes of grid 12 over grid 8 must stay at or under this for a hero override.
pub const HERO_MEMORY_RATIO: f32 = 3.0;

/// Grids the study bakes. 12 is 144 views.
pub const STUDY_GRIDS: [u32; 4] = [8, 10, 12, 16];

/// Directional key, not yet normalised. Shade is `0.18 + 0.82 * max(n · light, 0)`.
pub const KEY_LIGHT: [f32; 3] = [0.35, 0.75, 0.25];

/// Display-encoded background, sRGB.
pub const BACKGROUND_SRGB: [f32; 3] = [0.18, 0.20, 0.17];

/// The bounding-sphere diameter fills this fraction of the picture height.
const FRAME_FILL: f32 = 0.72;

/// One of the twelve directions.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ViewDir {
    /// From the sphere centre toward the camera, object space, unit length.
    pub direction: [f32; 3],
    /// Triangle centroid between three captures of `grid` (equal barycentric weights).
    pub between: bool,
    /// Near the hemi-octahedral horizon.
    pub low_elevation: bool,
}

/// Twelve directions for `grid`: four capture centres, four between-capture centroids, four
/// low-elevation horizons.
#[must_use]
pub fn switch_views(grid: u32) -> [ViewDir; VIEW_COUNT] {
    let g = grid.clamp(2, 16) as f32;
    let room = (g - 2.0).max(0.0);
    let mid = (room * 0.5).floor();
    let at = |x: f32, y: f32, between: bool, low: bool| ViewDir {
        direction: direction_at_g(x, y, g),
        between,
        low_elevation: low,
    };
    let low = |e: [f32; 2]| ViewDir {
        direction: hemi_oct_decode(e),
        between: false,
        low_elevation: true,
    };
    [
        at(mid, mid, false, false),
        at(0.0, mid, false, false),
        at(mid, 0.0, false, false),
        at(room, room, false, false),
        at(mid + 2.0 / 3.0, mid + 1.0 / 3.0, true, false),
        at(1.0 / 3.0, mid + 2.0 / 3.0, true, false),
        at(room + 2.0 / 3.0, 1.0 / 3.0, true, false),
        at(room * 0.5 + 2.0 / 3.0, room * 0.5 + 1.0 / 3.0, true, false),
        low([0.92, 0.05]),
        low([-0.88, 0.12]),
        low([0.15, -0.93]),
        low([0.98, 0.02]),
    ]
}

/// Barycentric weights of the three taps and their cell coordinates `(i, j)`.
#[must_use]
pub fn blend_weights(direction: [f32; 3], grid: u32, shift: CaptureShift) -> ([f32; 3], [[u32; 2]; 3]) {
    let g = oct_g(direction, grid.max(1) as f32, shift);
    let i0 = [g[0].floor(), g[1].floor()];
    let f = [g[0] - i0[0], g[1] - i0[1]];
    let i1 = [
        (i0[0] + 1.0).min(grid.max(1) as f32 - 1.0),
        (i0[1] + 1.0).min(grid.max(1) as f32 - 1.0),
    ];
    let (cb, w) = if f[1] > f[0] {
        ([i0[0], i1[1]], [1.0 - f[1], f[1] - f[0], f[0]])
    } else {
        ([i1[0], i0[1]], [1.0 - f[0], f[0] - f[1], f[1]])
    };
    let cell = |x: f32, y: f32| [x.max(0.0) as u32, y.max(0.0) as u32];
    (w, [cell(i0[0], i0[1]), cell(cb[0], cb[1]), cell(i1[0], i1[1])])
}

/// One shaded triangle of a stand-in (LOD 0).
#[derive(Clone, Copy, Debug)]
pub struct ShadeTri {
    /// Object-space positions.
    pub p: [[f32; 3]; 3],
    /// Vertex normals.
    pub n: [[f32; 3]; 3],
    /// Linear albedo per corner: the part's base colour times the vertex colour.
    pub colour: [[f32; 3]; 3],
    /// Texture coordinates per corner.
    pub uv: [[f32; 2]; 3],
    /// Tangents per corner (xyz and handedness).
    pub tangent: [[f32; 4]; 3],
    /// Index into [`BakedTree::surfaces`], or `None` for a plain colour.
    pub surface: Option<u32>,
}

/// One material slot of a plant's full mesh.
#[derive(Clone, Debug)]
pub struct PlantSlotMesh {
    /// Vertices, plant space (Y up, foot at the origin).
    pub vertices: Vec<LabVertex>,
    /// Triangle list into `vertices`.
    pub indices: Vec<u32>,
    /// The slot's material: base colour factor, textures and alpha mask.
    pub material: LabMaterial,
}

/// Bounds of [`TRIS_PER_CLUSTER`] triangles in a row, so a ray skips the ones it cannot reach.
#[derive(Clone, Copy, Debug)]
struct Cluster {
    lo: Vec3,
    hi: Vec3,
}

/// Triangles per ray-cast cluster. A generator writes a branch or a leaf cluster in one run, so
/// neighbours in the list are neighbours in space.
const TRIS_PER_CLUSTER: usize = 32;

/// Depth steps of a shifted capture lookup (`IMP_PARALLAX_STEPS` in `gpu/impostor.wgsl`).
const PARALLAX_STEPS: u32 = 2;

/// A baked tree and the triangles the mesh picture ray-casts.
#[derive(Clone, Debug)]
pub struct BakedTree {
    /// Which stand-in, or `None` for a plant.
    pub tree: Option<SampleTree>,
    /// Sphere centre height.
    pub centre_y: f32,
    /// Sphere radius.
    pub radius: f32,
    /// Mesh fade start, metres (impostor share 0).
    pub fade_start_m: f32,
    /// Mesh fade end, metres (impostor share 1). The switch distance.
    pub fade_end_m: f32,
    /// The card. Empty when the mesh had no LOD 0.
    pub card: ImpostorCard,
    /// LOD 0 triangles.
    pub tris: Vec<ShadeTri>,
    /// Sanitized grid.
    pub grid: u32,
    /// Sanitized cell.
    pub cell: u32,
    /// Wall time of [`bake_cards`] for this one card, seconds. Reported, never asserted.
    pub bake_secs: f32,
    /// Materials the triangles name.
    pub surfaces: Vec<LabMaterial>,
    /// Whether each capture lookup is moved by its stored depth, as an imported atlas draws.
    pub parallax: bool,
    /// Rays per pixel side of the mesh picture. One for the stand-ins; a plant's leaves are smaller
    /// than a pixel at the switch, where one ray would score its own aliasing.
    pub mesh_rays: u32,
    /// Ray-cast bounds of `tris`, [`TRIS_PER_CLUSTER`] at a time.
    clusters: Vec<Cluster>,
}

impl BakedTree {
    /// The stand-in's name, or `plant`.
    #[must_use]
    pub fn name(&self) -> &'static str {
        self.tree.map_or("plant", SampleTree::name)
    }

    /// GPU bytes of the card's albedo and normal-depth mips.
    #[must_use]
    pub fn atlas_bytes(&self) -> usize {
        self.card
            .albedo
            .iter()
            .chain(&self.card.normal_depth)
            .map(Vec::len)
            .sum()
    }
}

/// Bakes one stand-in at `grid` and `cell` (sanitized). The engine default is untouched.
#[must_use]
pub fn bake_sample(tree: SampleTree, grid: u32, cell: u32) -> BakedTree {
    let _span = tracing::info_span!("impostor_switch_bake", tree = tree.name(), grid, cell).entered();
    let settings = ImpostorSettings {
        grid,
        cell,
        ..ImpostorSettings::default()
    }
    .sanitized();
    let standin = match tree {
        SampleTree::Broadleaf => StandinTree::broadleaf(),
        SampleTree::Conifer => StandinTree::conifer(),
        SampleTree::Shrub => StandinTree::bush(),
    };
    let fade = fade_of(tree);
    let asset = standin_tree(&standin);
    let Some(baked) = bake_asset(tree, &asset, &settings, fade) else {
        return BakedTree {
            tree: Some(tree),
            centre_y: 1.0,
            radius: 1.0,
            fade_start_m: fade[0],
            fade_end_m: fade[1],
            card: ImpostorCard {
                centre_y: 1.0,
                radius: 1.0,
                albedo: Vec::new(),
                normal_depth: Vec::new(),
            },
            tris: Vec::new(),
            grid: settings.grid,
            cell: settings.cell,
            bake_secs: 0.0,
            surfaces: Vec::new(),
            parallax: false,
            mesh_rays: 1,
            clusters: Vec::new(),
        };
    };
    baked
}

/// Camera for one framed picture. The sphere's diameter fills 0.72 of the height.
#[derive(Clone, Copy, Debug)]
pub struct ViewFrame {
    /// Camera position, object space.
    pub eye: [f32; 3],
    /// From the sphere centre toward the camera, unit length.
    pub forward: [f32; 3],
    /// Camera right.
    pub right: [f32; 3],
    /// Camera up.
    pub up: [f32; 3],
    /// Half the frame height in object space, at the sphere centre.
    pub half: f32,
    /// Pixels per degree of this framing.
    pub ppd: f32,
}

/// The camera [`render_pair`] uses for `direction` at `distance_m`.
#[must_use]
pub fn view_frame(baked: &BakedTree, direction: [f32; 3], distance_m: f32, image_side: u32) -> ViewFrame {
    let side = image_side.clamp(8, 128);
    let half = baked.radius / FRAME_FILL;
    let forward = Vec3::from_array(direction).normalize_or(Vec3::Y);
    let (right, up, _) = capture_basis(forward.to_array());
    let centre = Vec3::new(0.0, baked.centre_y, 0.0);
    let eye = centre + forward * distance_m.max(1.0e-3);
    ViewFrame {
        eye: eye.to_array(),
        forward: forward.to_array(),
        right,
        up,
        half,
        ppd: framed_ppd(half, distance_m, side),
    }
}

/// Display-encoded mesh and impostor pictures, row-major RGB in 0..=1.
#[derive(Clone, Debug)]
pub struct PairImages {
    /// The ray-cast mesh.
    pub mesh: Vec<[f32; 3]>,
    /// The three-tap impostor.
    pub impostor: Vec<[f32; 3]>,
    /// Pixels per degree of this framing (FLIP's viewing distance).
    pub ppd: f32,
}

/// Draws one view at `distance_m`. The sphere's diameter fills 0.72 of the height.
#[must_use]
pub fn render_pair(
    baked: &BakedTree,
    direction: [f32; 3],
    distance_m: f32,
    image_side: u32,
    shift: CaptureShift,
) -> PairImages {
    let side = image_side.clamp(8, 128);
    let frame = view_frame(baked, direction, distance_m, side);
    let mut mesh = Vec::with_capacity((side as usize) * (side as usize));
    let mut impostor = Vec::with_capacity(mesh.capacity());
    for py in 0..side {
        for px in 0..side {
            let (eye, dir) = pixel_from_frame(baked, &frame, side, px, py);
            mesh.push(mesh_pixel(baked, &frame, side, px, py));
            impostor.push(shade_impostor(baked, eye, dir, shift));
        }
    }
    PairImages {
        mesh,
        impostor,
        ppd: frame.ppd,
    }
}

/// FLIP mean of one pair (mesh is the reference).
#[must_use]
pub fn pair_flip(pair: &PairImages, side: u32) -> f32 {
    regia_render::compare::flip(&pair.mesh, &pair.impostor, side, side, pair.ppd).mean
}

/// One view's FLIP mean.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ViewFlip {
    /// LDR-FLIP mean.
    pub flip_mean: f32,
    /// Distance the picture was drawn at.
    pub distance_m: f32,
    /// [`ViewDir::between`].
    pub between: bool,
    /// [`ViewDir::low_elevation`].
    pub low_elevation: bool,
}

/// Both fade distances, every switch view.
#[derive(Clone, Debug)]
pub struct TreeCheck {
    /// The stand-in, or `None` for a plant.
    pub tree: Option<SampleTree>,
    /// Sanitized grid.
    pub grid: u32,
    /// Sanitized cell.
    pub cell: u32,
    /// Fade start.
    pub fade_start_m: f32,
    /// Fade end (the switch).
    pub fade_end_m: f32,
    /// Card bytes.
    pub atlas_bytes: usize,
    /// Bake wall time, seconds.
    pub bake_secs: f32,
    /// Pictures at the fade start.
    pub at_fade_start: Vec<ViewFlip>,
    /// Pictures at the fade end.
    pub at_fade_end: Vec<ViewFlip>,
}

impl TreeCheck {
    /// Worst FLIP mean at the switch (fade end).
    #[must_use]
    pub fn worst_switch_flip(&self) -> f32 {
        worst_mean(&self.at_fade_end)
    }

    /// Worst FLIP mean at either fade distance.
    #[must_use]
    pub fn worst_flip(&self) -> f32 {
        self.worst_switch_flip().max(worst_mean(&self.at_fade_start))
    }
}

/// Bakes `tree` and scores every switch view at both fade distances.
#[must_use]
pub fn check_tree(tree: SampleTree, request: &CheckRequest) -> TreeCheck {
    check_baked(&bake_sample(tree, request.grid, request.cell), request)
}

/// Scores every switch view of `baked` at both fade distances. The request's grid and cell are
/// the caller's bake settings and are not read here.
#[must_use]
pub fn check_baked(baked: &BakedTree, request: &CheckRequest) -> TreeCheck {
    let _span = tracing::info_span!("impostor_switch_check", tree = baked.name()).entered();
    let side = request.image_side.clamp(8, 128);
    let views = switch_views(baked.grid);
    let score_at = |distance: f32| -> Vec<ViewFlip> {
        views
            .iter()
            .map(|view| {
                let pair = render_pair(baked, view.direction, distance, side, request.shift);
                ViewFlip {
                    flip_mean: pair_flip(&pair, side),
                    distance_m: distance,
                    between: view.between,
                    low_elevation: view.low_elevation,
                }
            })
            .collect()
    };
    TreeCheck {
        tree: baked.tree,
        grid: baked.grid,
        cell: baked.cell,
        fade_start_m: baked.fade_start_m,
        fade_end_m: baked.fade_end_m,
        atlas_bytes: baked.atlas_bytes(),
        bake_secs: baked.bake_secs,
        at_fade_start: score_at(baked.fade_start_m),
        at_fade_end: score_at(baked.fade_end_m),
    }
}

/// How the cross-fade mixes the two pictures.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FadeBlend {
    /// Linear `imp_band`: 0 at the fade start, 1 at the fade end.
    Linear,
    /// Impostor share 0 for the first half of the steps and 1 after. A hard pop.
    HardMidpoint,
}

/// Per-step change of the moving camera.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CrossfadeCheck {
    /// Largest absolute change of mean linear luminance between steps.
    pub max_luminance_step: f32,
    /// Largest absolute change of coverage between steps.
    pub max_coverage_step: f32,
    /// Steps that were drawn, including both ends.
    pub steps: u32,
}

/// Cross-fade from the fade end to the fade start. The heading slews from a between-capture
/// view to a low-elevation view. `steps` is clamped to 2..=64.
#[must_use]
pub fn check_crossfade(
    tree: SampleTree,
    request: &CheckRequest,
    blend: FadeBlend,
    steps: u32,
) -> CrossfadeCheck {
    let baked = bake_sample(tree, request.grid, request.cell);
    crossfade_baked(&baked, request, blend, steps)
}

/// [`check_crossfade`] of a tree that is already baked.
#[must_use]
pub fn crossfade_baked(
    baked: &BakedTree,
    request: &CheckRequest,
    blend: FadeBlend,
    steps: u32,
) -> CrossfadeCheck {
    let _span = tracing::info_span!("impostor_switch_crossfade", tree = baked.name()).entered();
    let steps = steps.clamp(2, 64);
    let views = switch_views(baked.grid);
    let from = views
        .iter()
        .find(|v| v.between)
        .map(|v| v.direction)
        .unwrap_or(views[0].direction);
    let to = views
        .iter()
        .find(|v| v.low_elevation)
        .map(|v| v.direction)
        .unwrap_or(views[0].direction);
    let mut prev_luma: Option<f32> = None;
    let mut prev_cover: Option<f32> = None;
    let mut max_luma = 0.0f32;
    let mut max_cover = 0.0f32;
    let side = request.image_side.clamp(8, 128);
    let fov = ImpostorSettings::default().reference_fov_y;
    let tan_half = (fov * 0.5).tan();
    for step in 0..steps {
        let t = step as f32 / (steps - 1) as f32;
        let distance = baked.fade_end_m + (baked.fade_start_m - baked.fade_end_m) * t;
        let band = match blend {
            FadeBlend::Linear => impostor_band(distance, baked.fade_start_m, baked.fade_end_m),
            FadeBlend::HardMidpoint => {
                if step * 2 < steps {
                    0.0
                } else {
                    1.0
                }
            }
        };
        let direction = slerp_dir(Vec3::from_array(from), Vec3::from_array(to), t).to_array();
        let (luma, cover) = frame_stats(baked, direction, distance, side, tan_half, band, request.shift);
        if let Some(prev) = prev_luma {
            max_luma = max_luma.max((luma - prev).abs());
        }
        if let Some(prev) = prev_cover {
            max_cover = max_cover.max((cover - prev).abs());
        }
        prev_luma = Some(luma);
        prev_cover = Some(cover);
    }
    CrossfadeCheck {
        max_luminance_step: max_luma,
        max_coverage_step: max_cover,
        steps,
    }
}

/// One grid of the study, at the switch distance, worst view across the three trees.
#[derive(Clone, Debug, PartialEq)]
pub struct GridStudyRow {
    /// Captures per side.
    pub grid: u32,
    /// `grid * grid` views in the atlas.
    pub views: u32,
    /// Worst FLIP mean at the switch.
    pub worst_flip_mean: f32,
    /// Per tree, that tree's worst switch FLIP.
    pub flip_by_tree: [(SampleTree, f32); 3],
    /// Sum of the three cards' mip bytes.
    pub atlas_bytes: usize,
    /// Sum of the three bake wall times, seconds.
    pub bake_secs: f32,
}

/// Grids [`STUDY_GRIDS`] at the default cell and [`IMAGE_SIDE`], switch distance only.
#[derive(Clone, Debug)]
pub struct GridStudy {
    /// One row per studied grid.
    pub rows: Vec<GridStudyRow>,
    /// Always [`PROPOSED_DEFAULT_GRID`].
    pub recommended_default: u32,
    /// [`recommend_hero`] of `rows`.
    pub hero_grid: Option<u32>,
}

/// Bakes the study. Does not change [`ImpostorSettings::default`].
#[must_use]
pub fn grid_study() -> GridStudy {
    let cell = ImpostorSettings::default().cell;
    let rows: Vec<GridStudyRow> = STUDY_GRIDS
        .iter()
        .copied()
        .map(|grid| study_row(grid, cell))
        .collect();
    let hero_grid = recommend_hero(&rows);
    GridStudy {
        rows,
        recommended_default: PROPOSED_DEFAULT_GRID,
        hero_grid,
    }
}

/// `Some(12)` when grid 12's worst FLIP is at least [`HERO_FLIP_DROP`] below grid 8 and its
/// atlas is at most [`HERO_MEMORY_RATIO`] times as large. Otherwise `None`.
#[must_use]
pub fn recommend_hero(rows: &[GridStudyRow]) -> Option<u32> {
    let row8 = rows.iter().find(|r| r.grid == 8)?;
    let row12 = rows.iter().find(|r| r.grid == 12)?;
    if row8.worst_flip_mean <= 1e-6 || row8.atlas_bytes == 0 {
        return None;
    }
    let drop = (row8.worst_flip_mean - row12.worst_flip_mean) / row8.worst_flip_mean;
    let ratio = row12.atlas_bytes as f32 / row8.atlas_bytes as f32;
    if drop >= HERO_FLIP_DROP && ratio <= HERO_MEMORY_RATIO {
        Some(12)
    } else {
        None
    }
}

fn study_row(grid: u32, cell: u32) -> GridStudyRow {
    let mut flip_by_tree = [(SampleTree::Broadleaf, 0.0f32); 3];
    let mut atlas_bytes = 0usize;
    let mut bake_secs = 0.0f32;
    let mut worst = 0.0f32;
    for (slot, tree) in SampleTree::all().into_iter().enumerate() {
        let baked = bake_sample(tree, grid, cell);
        let flip = worst_switch_of(&baked, CaptureShift::None);
        flip_by_tree[slot] = (tree, flip);
        worst = worst.max(flip);
        atlas_bytes += baked.atlas_bytes();
        bake_secs += baked.bake_secs;
    }
    GridStudyRow {
        grid,
        views: grid * grid,
        worst_flip_mean: worst,
        flip_by_tree,
        atlas_bytes,
        bake_secs,
    }
}

/// Worst FLIP mean over the switch views at the fade end, at [`IMAGE_SIDE`].
#[must_use]
pub fn worst_switch_of(baked: &BakedTree, shift: CaptureShift) -> f32 {
    let views = switch_views(baked.grid);
    let flips = regia_core::tasks::scope(|scope| {
        for view in &views {
            scope.spawn(async move {
                let pair = render_pair(baked, view.direction, baked.fade_end_m, IMAGE_SIDE, shift);
                pair_flip(&pair, IMAGE_SIDE)
            });
        }
    });
    flips.into_iter().fold(0.0, f32::max)
}

fn worst_mean(views: &[ViewFlip]) -> f32 {
    views.iter().fold(0.0f32, |w, v| w.max(v.flip_mean))
}

fn fade_of(tree: SampleTree) -> [f32; 2] {
    let spec = ForestSpec::default();
    match tree {
        SampleTree::Broadleaf | SampleTree::Conifer => spec.canopy_fade_m,
        SampleTree::Shrub => spec.understory_fade_m,
    }
}

fn bake_asset(
    tree: SampleTree,
    asset: &super::field::ScatterMeshAsset,
    settings: &ImpostorSettings,
    fade: [f32; 2],
) -> Option<BakedTree> {
    let trunk = asset.lods.first()?;
    let crown_part = asset.parts.first()?;
    let crown = crown_part.lods.first()?;
    let (centre_y, radius) = sphere(
        trunk
            .vertices
            .iter()
            .chain(crown.vertices.iter())
            .map(|v| v.position),
    );
    let trunk_colour = rgb(asset.material.base_color);
    let crown_colour = rgb(crown_part.material.base_color);
    let started = std::time::Instant::now();
    let mut cards = bake_cards(
        &[ImpostorSource {
            parts: vec![
                ImpostorPart {
                    vertices: &trunk.vertices,
                    indices: &trunk.indices,
                    material: &asset.material,
                    colour: trunk_colour,
                },
                ImpostorPart {
                    vertices: &crown.vertices,
                    indices: &crown.indices,
                    material: &crown_part.material,
                    colour: crown_colour,
                },
            ],
            centre_y,
            radius,
        }],
        settings,
    );
    let bake_secs = started.elapsed().as_secs_f32();
    let card = cards.pop()?;
    let mut tris = Vec::new();
    push_tris(&mut tris, &trunk.vertices, &trunk.indices, trunk_colour);
    push_tris(&mut tris, &crown.vertices, &crown.indices, crown_colour);
    Some(BakedTree {
        tree: Some(tree),
        centre_y,
        radius,
        fade_start_m: fade[0],
        fade_end_m: fade[1].max(fade[0] + 1.0e-3),
        card,
        clusters: clusters_of(&tris),
        tris,
        grid: settings.grid,
        cell: settings.cell,
        bake_secs,
        surfaces: Vec::new(),
        parallax: false,
        mesh_rays: 1,
    })
}

/// A plant file that a check cannot use.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error("{message}")]
pub struct PlantLoadError {
    /// Stable lowercase code.
    pub code: &'static str,
    /// The impostor header field at fault, when the header is.
    pub field: Option<&'static str>,
    /// What is wrong.
    pub message: String,
}

/// A plant file's full mesh, one entry per slot, and the atlas it carries.
pub type LoadedPlant = (Vec<PlantSlotMesh>, Option<ImportedImpostor>);

/// Bakes a plant's captures from its full mesh with its own materials, as the exporter does.
/// `fade` is the cross-fade band in metres. `None` when the plant has no finite vertex.
#[must_use]
pub fn bake_plant(slots: &[PlantSlotMesh], grid: u32, cell: u32, fade: [f32; 2]) -> Option<BakedTree> {
    let settings = ImpostorSettings {
        grid,
        cell,
        ..ImpostorSettings::default()
    }
    .sanitized();
    let (centre_y, radius) = plant_sphere(slots)?;
    let started = std::time::Instant::now();
    let card = bake_plant_card(&plant_source(slots, centre_y, radius), &settings);
    let bake_secs = started.elapsed().as_secs_f32();
    Some(plant_tree(slots, card, &settings, fade, bake_secs))
}

/// Capture grids an exported plant may get, in the order they are tried: the engine's default, then
/// the hero grid at 2.25 times the memory.
pub const PLANT_GRIDS: [u32; 2] = [PROPOSED_DEFAULT_GRID, 12];

/// [`bake_plant`] at the first of [`PLANT_GRIDS`] whose worst view at the end of `fade` stays within
/// [`SWITCH_FLIP_MEAN_BOUND`], with that score. A low, wide plant fails at grid 8: seen from the ground
/// its nearest captures look down 11 degrees and show crown that the mesh hides. When no grid is
/// within the bound, the one with the lower score is returned.
#[must_use]
pub fn bake_plant_in_bound(slots: &[PlantSlotMesh], cell: u32, fade: [f32; 2]) -> Option<(BakedTree, f32)> {
    let mut best: Option<(BakedTree, f32)> = None;
    for grid in PLANT_GRIDS {
        let tree = bake_plant(slots, grid, cell, fade)?;
        let flip = worst_switch_of(&tree, CaptureShift::None);
        if best.as_ref().is_none_or(|(_, low)| flip < *low) {
            best = Some((tree, flip));
        }
        if flip <= SWITCH_FLIP_MEAN_BOUND {
            break;
        }
    }
    best
}

/// A plant drawn from the atlas its model file carries, against its full mesh.
#[must_use]
pub fn imported_plant(slots: &[PlantSlotMesh], atlas: &ImportedImpostor, fade: [f32; 2]) -> BakedTree {
    plant_tree(slots, atlas.card.clone(), &atlas.extras.settings(), fade, 0.0)
}

/// Bounding sphere `(centre height, radius)` around the plant's own axis, or `None` for a plant
/// with no vertex or one that is not finite.
#[must_use]
pub fn plant_sphere(slots: &[PlantSlotMesh]) -> Option<(f32, f32)> {
    let mut points = slots
        .iter()
        .flat_map(|slot| slot.vertices.iter().map(|v| v.position))
        .peekable();
    points.peek()?;
    if points.clone().flatten().any(|v| !v.is_finite()) {
        return None;
    }
    let (centre_y, radius) = sphere(points);
    (centre_y.is_finite() && radius.is_finite()).then_some((centre_y, radius.max(0.01)))
}

/// The bake input of a plant: one part per slot, with the slot's textures and base colour.
#[must_use]
pub fn plant_source(slots: &[PlantSlotMesh], centre_y: f32, radius: f32) -> ImpostorSource<'_> {
    ImpostorSource {
        parts: slots
            .iter()
            .map(|slot| ImpostorPart {
                vertices: &slot.vertices,
                indices: &slot.indices,
                material: &slot.material,
                colour: rgb(slot.material.base_color),
            })
            .collect(),
        centre_y,
        radius,
    }
}

fn plant_tree(
    slots: &[PlantSlotMesh],
    card: ImpostorCard,
    settings: &ImpostorSettings,
    fade: [f32; 2],
    bake_secs: f32,
) -> BakedTree {
    let mut tris = Vec::new();
    for (k, slot) in slots.iter().enumerate() {
        let first = tris.len();
        push_tris(
            &mut tris,
            &slot.vertices,
            &slot.indices,
            rgb(slot.material.base_color),
        );
        for tri in &mut tris[first..] {
            tri.surface = Some(k as u32);
        }
    }
    BakedTree {
        tree: None,
        centre_y: card.centre_y,
        radius: card.radius,
        fade_start_m: fade[0],
        fade_end_m: fade[1].max(fade[0] + 1.0e-3),
        card,
        clusters: clusters_of(&tris),
        tris,
        grid: settings.grid,
        cell: settings.cell,
        bake_secs,
        surfaces: slots.iter().map(|slot| slot.material.clone()).collect(),
        parallax: true,
        mesh_rays: 3,
    }
}

fn clusters_of(tris: &[ShadeTri]) -> Vec<Cluster> {
    tris.chunks(TRIS_PER_CLUSTER)
        .map(|run| {
            let mut c = Cluster {
                lo: Vec3::INFINITY,
                hi: Vec3::NEG_INFINITY,
            };
            for p in run.iter().flat_map(|t| t.p) {
                c.lo = c.lo.min(Vec3::from_array(p));
                c.hi = c.hi.max(Vec3::from_array(p));
            }
            c
        })
        .collect()
}

fn push_tris(out: &mut Vec<ShadeTri>, vertices: &[LabVertex], indices: &[u32], colour: [f32; 3]) {
    for tri in indices.as_chunks::<3>().0 {
        let Some(a) = vertices.get(tri[0] as usize) else {
            continue;
        };
        let Some(b) = vertices.get(tri[1] as usize) else {
            continue;
        };
        let Some(c) = vertices.get(tri[2] as usize) else {
            continue;
        };
        out.push(ShadeTri {
            p: [a.position, b.position, c.position],
            n: [a.normal, b.normal, c.normal],
            colour: [a, b, c].map(|v| [0, 1, 2].map(|k| colour[k] * v.color[k])),
            uv: [a.uv, b.uv, c.uv],
            tangent: [a.tangent, b.tangent, c.tangent],
            surface: None,
        });
    }
}

fn sphere(points: impl Iterator<Item = [f32; 3]>) -> (f32, f32) {
    let pts: Vec<[f32; 3]> = points.collect();
    let mut min_y = f32::INFINITY;
    let mut max_y = f32::NEG_INFINITY;
    for p in &pts {
        min_y = min_y.min(p[1]);
        max_y = max_y.max(p[1]);
    }
    if !min_y.is_finite() {
        return (1.0, 1.0);
    }
    let centre_y = (min_y + max_y) * 0.5;
    let mut radius = 1.0e-3f32;
    for p in &pts {
        let dy = p[1] - centre_y;
        let d = (p[0] * p[0] + dy * dy + p[2] * p[2]).sqrt();
        radius = radius.max(d);
    }
    (centre_y, radius)
}

fn rgb(c: [f32; 4]) -> [f32; 3] {
    [c[0], c[1], c[2]]
}

fn direction_at_g(gx: f32, gy: f32, grid: f32) -> [f32; 3] {
    let g = grid.max(1.0);
    hemi_oct_decode([(gx + 0.5) / g * 2.0 - 1.0, (gy + 0.5) / g * 2.0 - 1.0])
}

fn oct_g(direction: [f32; 3], grid: f32, shift: CaptureShift) -> [f32; 2] {
    let e = hemi_oct_encode(direction);
    let mut g = [
        ((e[0] * 0.5 + 0.5) * grid - 0.5).clamp(0.0, grid - 1.0),
        ((e[1] * 0.5 + 0.5) * grid - 0.5).clamp(0.0, grid - 1.0),
    ];
    if shift == CaptureShift::OneCellX {
        g[0] = (g[0] + 1.0).clamp(0.0, grid - 1.0);
    }
    g
}

fn framed_ppd(half_height: f32, distance: f32, side: u32) -> f32 {
    let tan_half = half_height / distance.max(1.0e-3);
    let fov_deg = 2.0 * tan_half.atan().to_degrees();
    side as f32 / fov_deg.max(1.0e-3)
}

/// Mesh colour of a pixel: the mean of its rays in linear light.
fn mesh_pixel(baked: &BakedTree, frame: &ViewFrame, side: u32, px: u32, py: u32) -> [f32; 3] {
    let rays = baked.mesh_rays.max(1);
    if rays == 1 {
        let (eye, dir) = pixel_from_frame(baked, frame, side, px, py);
        return shade_mesh(baked, eye, dir);
    }
    let mut sum = [0.0f32; 3];
    for sy in 0..rays {
        for sx in 0..rays {
            let (eye, dir) = pixel_from_frame(baked, frame, side * rays, px * rays + sx, py * rays + sy);
            let c = shade_mesh(baked, eye, dir);
            for (s, c) in sum.iter_mut().zip(c) {
                *s += srgb_to_linear(c);
            }
        }
    }
    encode(sum.map(|s| s / (rays * rays) as f32))
}

fn pixel_from_frame(baked: &BakedTree, frame: &ViewFrame, side: u32, px: u32, py: u32) -> (Vec3, Vec3) {
    let right = Vec3::from_array(frame.right);
    let up = Vec3::from_array(frame.up);
    let forward = Vec3::from_array(frame.forward);
    let centre = Vec3::new(0.0, baked.centre_y, 0.0);
    let eye = Vec3::from_array(frame.eye);
    let n = side.max(1) as f32;
    let ndc_x = ((px as f32 + 0.5) / n) * 2.0 - 1.0;
    let ndc_y = 1.0 - ((py as f32 + 0.5) / n) * 2.0;
    let point = centre + right * (ndc_x * frame.half) + up * (ndc_y * frame.half);
    let dir = (point - eye).normalize_or(-forward);
    (eye, dir)
}

fn pixel_ray(
    baked: &BakedTree,
    direction: [f32; 3],
    distance: f32,
    half: f32,
    side: u32,
    px: u32,
    py: u32,
) -> (Vec3, Vec3) {
    let forward = Vec3::from_array(direction).normalize_or(Vec3::Y);
    let (right, up, _) = capture_basis(forward.to_array());
    let centre = Vec3::new(0.0, baked.centre_y, 0.0);
    let eye = centre + forward * distance.max(1.0e-3);
    let frame = ViewFrame {
        eye: eye.to_array(),
        forward: forward.to_array(),
        right,
        up,
        half,
        ppd: 1.0,
    };
    pixel_from_frame(baked, &frame, side, px, py)
}

fn shade_mesh(baked: &BakedTree, eye: Vec3, dir: Vec3) -> [f32; 3] {
    let Some((colour, normal)) = closest_hit(baked, eye, dir) else {
        return BACKGROUND_SRGB;
    };
    encode(shade_linear(colour, normal))
}

fn shade_impostor(baked: &BakedTree, eye: Vec3, dir: Vec3, shift: CaptureShift) -> [f32; 3] {
    let Some((albedo, alpha, normal)) = impostor_tap(baked, eye, dir, shift) else {
        return BACKGROUND_SRGB;
    };
    let lin = shade_linear(albedo, normal);
    let bg = BACKGROUND_SRGB.map(srgb_to_linear);
    let a = alpha.clamp(0.0, 1.0);
    encode([
        lin[0] * a + bg[0] * (1.0 - a),
        lin[1] * a + bg[1] * (1.0 - a),
        lin[2] * a + bg[2] * (1.0 - a),
    ])
}

fn closest_hit(baked: &BakedTree, eye: Vec3, dir: Vec3) -> Option<([f32; 3], Vec3)> {
    let centre = Vec3::new(0.0, baked.centre_y, 0.0);
    if !ray_hits_sphere(eye, dir, centre, baked.radius * 1.05) {
        return None;
    }
    let mut best_t = f32::INFINITY;
    let mut best: Option<([f32; 3], Vec3)> = None;
    let inv = dir.recip();
    for (tris, bounds) in baked.tris.chunks(TRIS_PER_CLUSTER).zip(&baked.clusters) {
        if !ray_hits_box(eye, inv, bounds, best_t) {
            continue;
        }
        for tri in tris {
            let Some((t, w)) = ray_triangle(eye, dir, tri).filter(|(t, _)| *t < best_t) else {
                continue;
            };
            let Some(hit) = shade_hit(baked, tri, w) else {
                continue;
            };
            best_t = t;
            best = Some(hit);
        }
    }
    best
}

/// Albedo and normal of `tri` at barycentric `w`, or `None` in a hole of its alpha mask.
fn shade_hit(baked: &BakedTree, tri: &ShadeTri, w: [f32; 3]) -> Option<([f32; 3], Vec3)> {
    let mut colour = [0, 1, 2].map(|k| (0..3).map(|c| tri.colour[c][k] * w[c]).sum::<f32>());
    let n = Vec3::from_array(tri.n[0]) * w[0]
        + Vec3::from_array(tri.n[1]) * w[1]
        + Vec3::from_array(tri.n[2]) * w[2];
    let mut n = n.normalize_or(Vec3::Y);
    if let Some(material) = tri.surface.and_then(|k| baked.surfaces.get(k as usize)) {
        let uv = [0, 1].map(|k| (0..3).map(|c| tri.uv[c][k] * w[c]).sum::<f32>());
        if let Some(map) = &material.albedo {
            let texel = sample_texture(map, uv);
            if material.alpha_mode == regia_render::ALPHA_MASK
                && texel[3] * material.base_color[3] < material.alpha_cutoff
            {
                return None;
            }
            colour = [0, 1, 2].map(|k| colour[k] * texel_to_linear(texel[k]));
        }
        let tangent = [0, 1, 2, 3].map(|k| (0..3).map(|c| tri.tangent[c][k] * w[c]).sum::<f32>());
        n = mapped_normal(material, n, tangent, uv);
    }
    Some((colour, n))
}

/// Slab test against a cluster's bounds, up to distance `far`.
fn ray_hits_box(eye: Vec3, inv: Vec3, bounds: &Cluster, far: f32) -> bool {
    // The pad keeps a flat cluster (every triangle in one plane) hittable.
    let pad = Vec3::splat(1.0e-4);
    let a = (bounds.lo - pad - eye) * inv;
    let b = (bounds.hi + pad - eye) * inv;
    let near = a.min(b).max_element();
    let exit = a.max(b).min_element();
    // A NaN (an axis-parallel ray on a slab face) must not reject the cluster.
    !(near > exit || exit < 0.0 || near > far)
}

fn ray_hits_sphere(eye: Vec3, dir: Vec3, centre: Vec3, radius: f32) -> bool {
    let oc = eye - centre;
    let b = oc.dot(dir);
    let c = oc.dot(oc) - radius * radius;
    let disc = b * b - c;
    if disc < 0.0 {
        return false;
    }
    let t1 = -b + disc.sqrt();
    t1 > 1.0e-4
}

fn ray_triangle(eye: Vec3, dir: Vec3, tri: &ShadeTri) -> Option<(f32, [f32; 3])> {
    let v0 = Vec3::from_array(tri.p[0]);
    let e1 = Vec3::from_array(tri.p[1]) - v0;
    let e2 = Vec3::from_array(tri.p[2]) - v0;
    let p = dir.cross(e2);
    let det = e1.dot(p);
    if det.abs() < 1.0e-8 {
        return None;
    }
    let inv = 1.0 / det;
    let tvec = eye - v0;
    let u = tvec.dot(p) * inv;
    if !(0.0..=1.0).contains(&u) {
        return None;
    }
    let q = tvec.cross(e1);
    let v = dir.dot(q) * inv;
    if v < 0.0 || u + v > 1.0 {
        return None;
    }
    let t = e2.dot(q) * inv;
    if t <= 1.0e-4 {
        return None;
    }
    Some((t, [1.0 - u - v, u, v]))
}

fn impostor_tap(
    baked: &BakedTree,
    eye: Vec3,
    dir: Vec3,
    shift: CaptureShift,
) -> Option<([f32; 3], f32, Vec3)> {
    let albedo = baked.card.albedo.first()?;
    let normal = baked.card.normal_depth.first()?;
    let grid = baked.grid.max(1);
    let centre = Vec3::new(0.0, baked.centre_y, 0.0);
    let mut view = eye - centre;
    view.y = view.y.max(0.0);
    if view.length_squared() < 1.0e-10 {
        view = Vec3::Y;
    }
    let view = view.normalize();
    let (w, cells) = blend_weights(view.to_array(), grid, shift);
    let taps = [
        tap_cell(baked, albedo, normal, eye, dir, cells[0]),
        tap_cell(baked, albedo, normal, eye, dir, cells[1]),
        tap_cell(baked, albedo, normal, eye, dir, cells[2]),
    ];
    let wa = w[0] * taps[0].1;
    let wb = w[1] * taps[1].1;
    let wc = w[2] * taps[2].1;
    let alpha = wa + wb + wc;
    if alpha < 1.0e-4 {
        return None;
    }
    let inv = 1.0 / alpha;
    let albedo = [
        (taps[0].0[0] * wa + taps[1].0[0] * wb + taps[2].0[0] * wc) * inv,
        (taps[0].0[1] * wa + taps[1].0[1] * wb + taps[2].0[1] * wc) * inv,
        (taps[0].0[2] * wa + taps[1].0[2] * wb + taps[2].0[2] * wc) * inv,
    ];
    let n = (taps[0].2 * wa + taps[1].2 * wb + taps[2].2 * wc).normalize_or(Vec3::Y);
    Some((albedo, alpha.min(1.0), n))
}

fn tap_cell(
    baked: &BakedTree,
    albedo: &[u8],
    normal: &[u8],
    eye: Vec3,
    dir: Vec3,
    cell_ij: [u32; 2],
) -> ([f32; 3], f32, Vec3) {
    let grid = baked.grid.max(1) as f32;
    let e = [
        (cell_ij[0] as f32 + 0.5) / grid * 2.0 - 1.0,
        (cell_ij[1] as f32 + 0.5) / grid * 2.0 - 1.0,
    ];
    let df = Vec3::from_array(hemi_oct_decode(e));
    let (rf, _, _) = capture_basis(df.to_array());
    let rf = Vec3::from_array(rf);
    let uf = df.cross(rf);
    let centre = Vec3::new(0.0, baked.centre_y, 0.0);
    let denom = dir.dot(df);
    let t = if denom.abs() > 1.0e-6 {
        (centre - eye).dot(df) / denom
    } else {
        0.0
    };
    let r0 = baked.radius.max(1.0e-4);
    let texels = baked.cell.max(1) as f32;
    let half = 0.5 / texels;
    let side = baked.grid.saturating_mul(baked.cell).max(1);
    let uv_at = |t: f32| -> [f32; 2] {
        let local = eye + dir * t - centre;
        [local.dot(rf) / r0 * 0.5 + 0.5, -local.dot(uf) / r0 * 0.5 + 0.5]
    };
    let atlas_at = |uv: [f32; 2]| -> [f32; 2] {
        [0, 1].map(|k| (cell_ij[k] as f32 + uv[k].clamp(half, 1.0 - half)) / grid)
    };
    let mut uv = uv_at(t);
    if baked.parallax && denom.abs() > 0.1 {
        for _ in 0..PARALLAX_STEPS {
            let h = sample_bilinear(normal, side, atlas_at(uv), false)[3];
            uv = uv_at(t + h * r0 / denom);
        }
    }
    let inside = uv.iter().all(|v| (0.0..=1.0).contains(v));
    let st = atlas_at(uv);
    let a = sample_bilinear(albedo, side, st, true);
    let nd = sample_bilinear(normal, side, st, false);
    let alpha = if inside { a[3] } else { 0.0 };
    ([a[0], a[1], a[2]], alpha, Vec3::new(nd[0], nd[1], nd[2]))
}

fn sample_bilinear(img: &[u8], side: u32, st: [f32; 2], albedo: bool) -> [f32; 4] {
    let n = side as usize;
    if n == 0 || img.len() < n * n * 4 {
        return [0.0; 4];
    }
    let x = (st[0] * side as f32 - 0.5).clamp(0.0, side as f32 - 1.0);
    let y = (st[1] * side as f32 - 0.5).clamp(0.0, side as f32 - 1.0);
    let x0 = x.floor() as usize;
    let y0 = y.floor() as usize;
    let x1 = (x0 + 1).min(n - 1);
    let y1 = (y0 + 1).min(n - 1);
    let fx = x - x0 as f32;
    let fy = y - y0 as f32;
    let decode = |tx: usize, ty: usize| -> [f32; 4] {
        let o = (ty * n + tx) * 4;
        let b = |k: usize| f32::from(img[o + k]) / 255.0;
        if albedo {
            [
                srgb_to_linear(b(0)) * 2.0,
                srgb_to_linear(b(1)) * 2.0,
                srgb_to_linear(b(2)) * 2.0,
                b(3),
            ]
        } else {
            [
                b(0) * 2.0 - 1.0,
                b(1) * 2.0 - 1.0,
                b(2) * 2.0 - 1.0,
                b(3) * 2.0 - 1.0,
            ]
        }
    };
    let a = decode(x0, y0);
    let b = decode(x1, y0);
    let c = decode(x0, y1);
    let d = decode(x1, y1);
    std::array::from_fn(|k| {
        let top = a[k] + (b[k] - a[k]) * fx;
        let bottom = c[k] + (d[k] - c[k]) * fx;
        top + (bottom - top) * fy
    })
}

fn shade_linear(albedo: [f32; 3], normal: Vec3) -> [f32; 3] {
    let light = Vec3::from_array(KEY_LIGHT).normalize_or(Vec3::Y);
    let shade = 0.18 + 0.82 * normal.dot(light).max(0.0);
    [albedo[0] * shade, albedo[1] * shade, albedo[2] * shade]
}

fn encode(linear: [f32; 3]) -> [f32; 3] {
    linear.map(linear_to_srgb)
}

fn frame_stats(
    baked: &BakedTree,
    direction: [f32; 3],
    distance: f32,
    side: u32,
    tan_half: f32,
    band: f32,
    shift: CaptureShift,
) -> (f32, f32) {
    let half = distance.max(1.0e-3) * tan_half;
    let mut luma = 0.0f32;
    let mut covered = 0u32;
    let pixels = side.saturating_mul(side).max(1);
    for py in 0..side {
        for px in 0..side {
            let (eye, dir) = pixel_ray(baked, direction, distance, half, side, px, py);
            let mesh_hit = closest_hit(baked, eye, dir);
            let imp = impostor_tap(baked, eye, dir, shift);
            let mesh_a = if mesh_hit.is_some() { 1.0 } else { 0.0 };
            let imp_a = imp.map_or(0.0, |t| t.1.clamp(0.0, 1.0));
            let alpha = mesh_a * (1.0 - band) + imp_a * band;
            if alpha >= 0.5 {
                covered += 1;
            }
            let mesh_lin = mesh_hit.map_or_else(
                || BACKGROUND_SRGB.map(srgb_to_linear),
                |(c, n)| shade_linear(c, n),
            );
            let imp_lin = match imp {
                Some((albedo, a, n)) => {
                    let lin = shade_linear(albedo, n);
                    let bg = BACKGROUND_SRGB.map(srgb_to_linear);
                    [
                        lin[0] * a + bg[0] * (1.0 - a),
                        lin[1] * a + bg[1] * (1.0 - a),
                        lin[2] * a + bg[2] * (1.0 - a),
                    ]
                }
                None => BACKGROUND_SRGB.map(srgb_to_linear),
            };
            let rgb = [
                mesh_lin[0] * (1.0 - band) + imp_lin[0] * band,
                mesh_lin[1] * (1.0 - band) + imp_lin[1] * band,
                mesh_lin[2] * (1.0 - band) + imp_lin[2] * band,
            ];
            luma += 0.2126 * rgb[0] + 0.7152 * rgb[1] + 0.0722 * rgb[2];
        }
    }
    (luma / pixels as f32, covered as f32 / pixels as f32)
}

fn impostor_band(distance: f32, start: f32, end: f32) -> f32 {
    ((distance - start) / (end - start).max(1.0e-3)).clamp(0.0, 1.0)
}

fn slerp_dir(a: Vec3, b: Vec3, t: f32) -> Vec3 {
    let a = a.normalize_or(Vec3::Y);
    let b = b.normalize_or(Vec3::Y);
    let dot = a.dot(b).clamp(-1.0, 1.0);
    let omega = dot.acos();
    if omega < 1.0e-4 {
        return a;
    }
    let s = omega.sin().max(1.0e-6);
    ((a * ((1.0 - t) * omega).sin() + b * (t * omega).sin()) / s).normalize_or(a)
}

fn srgb_to_linear(c: f32) -> f32 {
    if c <= 0.040_45 {
        c / 12.92
    } else {
        ((c + 0.055) / 1.055).powf(2.4)
    }
}

fn linear_to_srgb(c: f32) -> f32 {
    let c = c.clamp(0.0, 1.0);
    if c <= 0.003_130_8 {
        c * 12.92
    } else {
        1.055 * c.powf(1.0 / 2.4) - 0.055
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_engine_default_grid_stays_eight() {
        assert_eq!(ImpostorSettings::default().grid, 8);
        assert_eq!(PROPOSED_DEFAULT_GRID, 8);
    }

    #[test]
    fn switch_views_include_between_and_low() {
        let views = switch_views(8);
        assert_eq!(views.len(), VIEW_COUNT);
        assert_eq!(views.iter().filter(|v| v.between).count(), 4);
        assert_eq!(views.iter().filter(|v| v.low_elevation).count(), 4);
        for view in views.iter().filter(|v| v.between) {
            let (w, _) = blend_weights(view.direction, 8, CaptureShift::None);
            for weight in w {
                assert!(
                    (weight - 1.0 / 3.0).abs() < 1.0e-3,
                    "{w:?} from {:?}",
                    view.direction
                );
            }
        }
        for view in views.iter().filter(|v| v.low_elevation) {
            assert!(view.direction[1] < 0.35, "{:?}", view.direction);
        }
    }

    #[test]
    fn one_cell_shift_changes_an_interior_tap() {
        let views = switch_views(8);
        let mut dir = views[0].direction;
        let mut saw = false;
        for view in views {
            if view.between {
                dir = view.direction;
                saw = true;
                break;
            }
        }
        assert!(saw, "a between-capture view is part of the set");
        let (_, a) = blend_weights(dir, 8, CaptureShift::None);
        let (_, b) = blend_weights(dir, 8, CaptureShift::OneCellX);
        assert_ne!(a, b);
    }

    #[test]
    fn a_shifted_capture_scores_worse_on_the_conifer() {
        // Cell 32 and a 48² picture: an 8² capture is too coarse for a one-cell
        // shift to move the FLIP mean by more than the match error.
        let request = CheckRequest {
            grid: 4,
            cell: 32,
            image_side: 48,
            shift: CaptureShift::None,
        };
        let good = check_tree(SampleTree::Conifer, &request);
        let bad = check_tree(
            SampleTree::Conifer,
            &CheckRequest {
                shift: CaptureShift::OneCellX,
                ..request
            },
        );
        assert!(
            bad.worst_switch_flip() > good.worst_switch_flip() + SHIFT_FLIP_MARGIN,
            "true {} shifted {}",
            good.worst_switch_flip(),
            bad.worst_switch_flip()
        );
    }

    #[test]
    fn a_hard_cut_steps_more_than_the_linear_band() {
        // A 16² picture at the 50° reference FOV puts every shrub sample between
        // pixel centres (the crown is about 1.4 m; the nearest sample is metres
        // off axis), so both bands report a zero step.
        let request = CheckRequest {
            grid: 4,
            cell: 8,
            image_side: 64,
            shift: CaptureShift::None,
        };
        let smooth = check_crossfade(SampleTree::Shrub, &request, FadeBlend::Linear, 8);
        let hard = check_crossfade(SampleTree::Shrub, &request, FadeBlend::HardMidpoint, 8);
        assert!(
            hard.max_luminance_step > smooth.max_luminance_step,
            "smooth luma {} cover {} hard luma {} cover {}",
            smooth.max_luminance_step,
            smooth.max_coverage_step,
            hard.max_luminance_step,
            hard.max_coverage_step
        );
    }
}
