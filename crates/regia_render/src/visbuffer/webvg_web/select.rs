// SPDX-License-Identifier: MPL-2.0
//! Cluster selection for the web visibility path, on the CPU.
//!
//! The native path selects in `vis_cull.wgsl`, which binds nine storage buffers; a WebGPU core
//! device grants eight per stage (spec 147 § 5.2). The web path makes the same choices here and
//! uploads the two lists the rasters read.
//!
//! # The cut over a partly streamed pack
//!
//! A page holds clusters of one LOD level (`lod_band`, 0 the finest) and pages arrive coarse to
//! fine. The **floor** is the finest level `F` such that every root page and every page of level
//! `F` and coarser is resident ([`residency_floor`]). The selection reads only root clusters and
//! clusters of level `F` and coarser. The cook builds level `n + 1` from groups of level `n`
//! clusters, so the clusters whose finer replacements are missing are the ones at level `1..=F`,
//! and with `T` the largest `lod_error` among them ([`floor_error`]):
//!
//! - a cluster with `parent_error <= T` is skipped (the cluster it would replace is drawn),
//! - a cluster with `lod_error <= T` is on the floor's cut: only its parent test decides,
//! - every other cluster takes the full test, drawn when its own projected error is at or below
//!   the threshold and its parent's is above it.
//!
//! That is the object-space cut at `T` under the view's cut, the rule `residency.rs` applies to
//! native residency bands: errors do not shrink toward the root, so the clusters kept form one
//! cover of the surface with no cluster drawn together with its replacement.

use regia_core::glam::{Mat4, Vec3, Vec4, Vec4Swizzles as _};

use super::super::meshlet::Meshlet;
use super::super::webvg_stream::WebvgStreamDirectoryEntry;

/// A parent error at or above this marks a root cluster (`ROOT` in `vis_cull.wgsl`).
pub const WEBVG_ROOT_ERROR: f32 = 3.0e38;

/// Projected size in pixels up to which a cluster takes the compute raster
/// (`MAX_SOFTWARE_PX`, ADR-1887).
pub const WEBVG_MAX_SOFTWARE_PX: f32 = 64.0;

/// The view a selection is made for.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct WebvgView {
    /// World to clip, column-major, depth 0 at the near plane.
    pub view_proj: [[f32; 4]; 4],
    /// Eye position in world space.
    pub eye: [f32; 3],
    /// Target size in pixels.
    pub screen: [f32; 2],
    /// Focal length in pixels: half the target height over the tangent of half the vertical
    /// field of view.
    pub focal_px: f32,
    /// Near plane distance.
    pub near: f32,
    /// A cluster is fine enough when its error projects to this many pixels or fewer.
    pub error_threshold_px: f32,
    /// Largest projected size, in pixels, of a cluster the compute raster takes; capped at
    /// [`WEBVG_MAX_SOFTWARE_PX`]. 0 sends every cluster to the hardware raster.
    pub max_software_px: f32,
}

/// The pack's placement in the world.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct WebvgInstance {
    /// Object to world, column-major.
    pub model: [[f32; 4]; 4],
    /// The largest axis scale of `model`: object-space errors and radii grow by it.
    pub scale: f32,
}

impl Default for WebvgInstance {
    fn default() -> Self {
        Self {
            model: Mat4::IDENTITY.to_cols_array_2d(),
            scale: 1.0,
        }
    }
}

/// One selection's result.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct WebvgSelection {
    /// Clusters the hardware raster draws, as indices into the pack's cluster table.
    pub hardware: Vec<u32>,
    /// Clusters the compute raster draws.
    pub software: Vec<u32>,
    /// A cluster on the floor's cut is coarser than the view asks for: the next finer level
    /// would be drawn if it were resident.
    pub wants_finer: bool,
}

/// The finest level `F` such that every root page and every page of level `F` and coarser is
/// resident; `band_count` when only the root pages are. `None` when a root page is missing:
/// nothing can be drawn.
#[must_use]
pub fn residency_floor(
    directory: &[WebvgStreamDirectoryEntry],
    band_count: u32,
    resident: impl Fn(u32) -> bool,
) -> Option<u32> {
    if directory
        .iter()
        .any(|entry| entry.is_root() && !resident(entry.page_id))
    {
        return None;
    }
    let mut floor = band_count;
    for band in (0..band_count).rev() {
        let complete = directory
            .iter()
            .filter(|entry| !entry.is_root() && entry.lod_band == band)
            .all(|entry| resident(entry.page_id));
        if !complete {
            break;
        }
        floor = band;
    }
    Some(floor)
}

fn is_root(meshlet: &Meshlet) -> bool {
    meshlet.parent_error.is_nan() || meshlet.parent_error >= WEBVG_ROOT_ERROR
}

fn own_error(meshlet: &Meshlet) -> f32 {
    if meshlet.lod_error.is_finite() {
        meshlet.lod_error
    } else {
        0.0
    }
}

/// The selection reads `meshlet` at `floor`: a root, or a cluster of the floor's level or coarser.
#[must_use]
pub fn in_floor_set(meshlet: &Meshlet, floor: u32) -> bool {
    is_root(meshlet) || meshlet.level >= floor
}

/// The object-space error `T` of the floor's cut: the largest `lod_error` among the clusters of
/// the floor set at level `1..=floor`, whose finer replacements are not all resident. Negative
/// infinity at floor 0, where nothing is missing.
#[must_use]
pub fn floor_error<'a>(clusters: impl IntoIterator<Item = &'a Meshlet>, floor: u32) -> f32 {
    clusters
        .into_iter()
        .filter(|m| in_floor_set(m, floor) && m.level >= 1 && m.level <= floor)
        .map(own_error)
        .fold(f32::NEG_INFINITY, f32::max)
}

/// The four side planes and the near plane of `view_proj`, pointing inward, as `(normal, d)`
/// with unnormalized normals. The far plane is left out: a view may place it at infinity.
fn frustum_planes(view_proj: &Mat4) -> [Vec4; 5] {
    let (x, y, z, w) = (
        view_proj.row(0),
        view_proj.row(1),
        view_proj.row(2),
        view_proj.row(3),
    );
    [w + x, w - x, w + y, w - y, z]
}

fn outside(planes: &[Vec4; 5], center: Vec3, radius: f32) -> bool {
    planes
        .iter()
        .any(|plane| plane.xyz().dot(center) + plane.w < -radius * plane.xyz().length())
}

struct Projection {
    model: Mat4,
    scale: f32,
    eye: Vec3,
    focal_px: f32,
    near: f32,
}

impl Projection {
    /// World-space centre and radius of an object-space sphere.
    fn world(&self, sphere: [f32; 4]) -> (Vec3, f32) {
        (
            self.model
                .transform_point3(Vec3::new(sphere[0], sphere[1], sphere[2])),
            sphere[3] * self.scale,
        )
    }

    /// `projected_error` of `vis_cull.wgsl`: `error` at the sphere's nearest point, in pixels.
    fn pixels(&self, sphere: [f32; 4], error: f32) -> f32 {
        let (center, radius) = self.world(sphere);
        error * self.scale * self.focal_px / (center.distance(self.eye) - radius).max(self.near)
    }
}

/// `takes_software` of `vis_cull.wgsl`: the cluster is wholly in front of the near plane and its
/// bounding sphere, stretched by its distance from the view axis, projects to `max_px` or fewer.
fn takes_software(view: &WebvgView, view_proj: &Mat4, center: Vec3, radius: f32, max_px: f32) -> bool {
    if max_px <= 0.0 {
        return false;
    }
    let clip = *view_proj * center.extend(1.0);
    let nearest = clip.w - radius;
    if nearest <= view.near {
        return false;
    }
    let k = view.focal_px;
    let off_axis = Vec3::new(
        0.5 * view.screen[0] * clip.x / (clip.w * k),
        0.5 * view.screen[1] * clip.y / (clip.w * k),
        0.0,
    );
    let stretch = 1.0 + off_axis.length_squared();
    2.0 * radius * k * stretch / nearest <= max_px
}

/// Selects the clusters `view` draws from `clusters` (pack cluster index and record, the resident
/// ones in any order) at residency `floor`. The lists keep the input order.
#[must_use]
pub fn select_clusters(
    clusters: &[(u32, Meshlet)],
    floor: u32,
    instance: &WebvgInstance,
    view: &WebvgView,
) -> WebvgSelection {
    let _span = tracing::trace_span!("webvg_select", clusters = clusters.len(), floor).entered();
    let view_proj = Mat4::from_cols_array_2d(&view.view_proj);
    let planes = frustum_planes(&view_proj);
    let projection = Projection {
        model: Mat4::from_cols_array_2d(&instance.model),
        scale: instance.scale,
        eye: Vec3::from_array(view.eye),
        focal_px: view.focal_px,
        near: view.near,
    };
    let cut_error = floor_error(clusters.iter().map(|(_, m)| m), floor);
    let threshold = view.error_threshold_px;
    let max_px = view.max_software_px.min(WEBVG_MAX_SOFTWARE_PX);
    let mut selection = WebvgSelection::default();
    for (index, meshlet) in clusters {
        if !in_floor_set(meshlet, floor) {
            continue;
        }
        let root = is_root(meshlet);
        if !root && meshlet.parent_error <= cut_error {
            continue;
        }
        let parent_above = root || projection.pixels(meshlet.parent, meshlet.parent_error) > threshold;
        if !parent_above {
            continue;
        }
        let own = own_error(meshlet);
        let own_above = projection.pixels(meshlet.lod, own) > threshold;
        let on_floor = own <= cut_error;
        if own_above && !on_floor {
            continue;
        }
        let (center, radius) = projection.world(meshlet.bounds);
        if outside(&planes, center, radius) {
            continue;
        }
        selection.wants_finer |= own_above;
        if takes_software(view, &view_proj, center, radius, max_px) {
            selection.software.push(*index);
        } else {
            selection.hardware.push(*index);
        }
    }
    selection
}
