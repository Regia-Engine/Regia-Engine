// SPDX-License-Identifier: MPL-2.0
//! The web virtual-geometry quality gate (`docs/specs/147-web-virtual-geometry.md` § 6).
//!
//! A cluster cut is compared with the full LOD-0 mesh on images this file draws itself, on the CPU:
//! mean SSIM at least 0.98, and a mean PSNR of at least 35 dB over the views that differ. Beside
//! the images it counts object-space cracks between clusters, and it holds the bytes a page fetches
//! before its first frame to the demo's ceilings.
//!
//! No reference image is read or written, no GPU is needed, and nothing here depends on how long a
//! step takes. The rasterizer snaps vertices to a sub-pixel lattice and decides coverage in
//! integers, so each pixel belongs to exactly one triangle of a surface whatever the draw order.

use std::collections::{HashMap, HashSet};
use std::sync::OnceLock;

use glam::camera::rh::view::look_at_mat4;
use glam::{Mat4, Vec3};
use regia_asset_pipeline::{MeshletAttributes, MeshletSettings, build_meshlet_mesh_with_attributes};
use regia_render::visbuffer::{
    LodView, Meshlet, MeshletMesh, ROOT_ERROR, VisBufferSettings, WebvgDirectoryEntry, WebvgError,
    WebvgPackAttributes, decode_webvg_pack, decode_webvg_page, encode_webvg_pack, read_webvg_pack_directory,
    read_webvg_pack_header,
};
use regia_test_utils::golden::{psnr_rgb8, ssim_rgba8};
use regia_test_utils::temp::TempDir;

/// Lowest mean SSIM over the scripted views.
const MIN_MEAN_SSIM: f64 = 0.98;
/// Lowest mean PSNR in dB over the views that are not identical.
const MIN_MEAN_PSNR_DB: f64 = 35.0;

const WIDTH: u32 = 640;
const HEIGHT: u32 = 360;
const NEAR: f32 = 0.1;

// ---------------------------------------------------------------------------------------------
// Fixture
// ---------------------------------------------------------------------------------------------

/// A static triangle mesh with the attributes the cooker keeps faithful.
struct Source {
    positions: Vec<[f32; 3]>,
    normals: Vec<[f32; 3]>,
    uvs: Vec<[f32; 2]>,
    indices: Vec<u32>,
}

impl Source {
    /// An open heightfield of `n` × `n` quads, 0.1 units apart, with long hills and short ripples.
    /// Every position is unique, so a source index names one point of the surface.
    fn bumpy_grid(n: u32) -> Self {
        let mut mesh = Self {
            positions: Vec::new(),
            normals: Vec::new(),
            uvs: Vec::new(),
            indices: Vec::new(),
        };
        for z in 0..=n {
            for x in 0..=n {
                let (fx, fz) = (x as f32 * 0.1, z as f32 * 0.1);
                let ripple = fx * 3.1 + fz * 2.3;
                let height = 0.3 * (fx * 0.7).sin() * (fz * 0.5).cos() + 0.05 * ripple.sin();
                let slope_x = 0.21 * (fx * 0.7).cos() * (fz * 0.5).cos() + 0.155 * ripple.cos();
                let slope_z = -0.15 * (fx * 0.7).sin() * (fz * 0.5).sin() + 0.115 * ripple.cos();
                mesh.positions.push([fx, height, fz]);
                mesh.normals
                    .push(Vec3::new(-slope_x, 1.0, -slope_z).normalize().to_array());
                mesh.uvs.push([x as f32 / n as f32, z as f32 / n as f32]);
            }
        }
        for z in 0..n {
            for x in 0..n {
                let a = z * (n + 1) + x;
                mesh.indices
                    .extend_from_slice(&[a, a + n + 1, a + 1, a + 1, a + n + 1, a + n + 2]);
            }
        }
        mesh
    }

    fn cook(&self) -> MeshletMesh {
        let attributes = MeshletAttributes {
            normals: &self.normals,
            uvs: &self.uvs,
        };
        build_meshlet_mesh_with_attributes(
            &self.positions,
            Some(attributes),
            &self.indices,
            &MeshletSettings::default(),
        )
        .expect("the fixture cooks")
    }

    fn corner(&self, source: u32, position: [f32; 3]) -> Corner {
        Corner {
            source,
            position,
            normal: self.normals[source as usize],
        }
    }

    /// The source triangles, drawn without any clusters.
    fn triangles(&self) -> Vec<[Corner; 3]> {
        self.indices
            .as_chunks::<3>()
            .0
            .iter()
            .map(|t| t.map(|v| self.corner(v, self.positions[v as usize])))
            .collect()
    }

    /// Edges of the mesh that only one triangle uses: its own rim, which has no neighbor to meet.
    fn open_border(&self) -> HashSet<(u32, u32)> {
        single_use_edges(self.indices.as_chunks::<3>().0)
    }

    /// Largest distance between a cluster edge and its neighbor's: `max(1e-6, 1e-4 * diagonal)` of
    /// the mesh's bounding box.
    fn crack_epsilon(&self) -> f32 {
        let (mut low, mut high) = (Vec3::MAX, Vec3::MIN);
        for p in &self.positions {
            low = low.min(Vec3::from_array(*p));
            high = high.max(Vec3::from_array(*p));
        }
        (1e-4 * (high - low).length()).max(1e-6)
    }
}

/// The demo mesh: 51,200 triangles over 16 × 16 units.
fn demo() -> &'static (Source, MeshletMesh) {
    static DEMO: OnceLock<(Source, MeshletMesh)> = OnceLock::new();
    DEMO.get_or_init(|| {
        let source = Source::bumpy_grid(160);
        let mesh = source.cook();
        (source, mesh)
    })
}

/// The demo mesh as `.vgpack` bytes, written to a scratch directory and read back as a host would.
fn demo_pack() -> &'static [u8] {
    static PACK: OnceLock<Vec<u8>> = OnceLock::new();
    PACK.get_or_init(|| {
        let (source, mesh) = demo();
        let attributes = WebvgPackAttributes {
            normals: Some(&source.normals),
            uvs: Some(&source.uvs),
            cavity: None,
        };
        let bytes = encode_webvg_pack(mesh, &source.positions, attributes).expect("the fixture packs");
        let dir = TempDir::new("webvg-quality");
        let path = dir.join("demo.vgpack");
        std::fs::write(&path, bytes).expect("write the demo pack");
        std::fs::read(&path).expect("read the demo pack")
    })
}

// ---------------------------------------------------------------------------------------------
// Cameras and cuts
// ---------------------------------------------------------------------------------------------

/// A fixed viewpoint.
struct Camera {
    name: &'static str,
    eye: [f32; 3],
    target: [f32; 3],
    fov_y_degrees: f32,
}

/// The scripted views of the demo mesh: along the ground, across a corner, and from above. The
/// first two see near and far ground at once, so their cuts mix levels.
const DEMO_CAMERAS: [Camera; 3] = [
    Camera {
        name: "ground",
        eye: [8.0, 1.8, 19.0],
        target: [8.0, 0.0, 6.0],
        fov_y_degrees: 55.0,
    },
    Camera {
        name: "corner",
        eye: [-1.0, 3.0, -1.0],
        target: [9.0, 0.0, 9.0],
        fov_y_degrees: 55.0,
    },
    Camera {
        name: "above",
        eye: [8.0, 22.0, 16.5],
        target: [8.0, 0.0, 8.0],
        fov_y_degrees: 45.0,
    },
];

impl Camera {
    fn view(&self) -> Mat4 {
        look_at_mat4(Vec3::from_array(self.eye), Vec3::from_array(self.target), Vec3::Y)
    }

    /// Distance in units at which one unit covers one pixel.
    fn pixels_per_unit(&self, height: u32) -> f32 {
        height as f32 / (2.0 * (0.5 * self.fov_y_degrees.to_radians()).tan())
    }

    /// The cut's view of the mesh, which sits at the origin unscaled.
    fn lod(&self, height: u32, threshold_px: f32) -> LodView {
        LodView {
            eye: self.eye,
            pixels_per_unit: self.pixels_per_unit(height),
            threshold_px,
            near: NEAR,
        }
    }
}

/// One vertex as a cluster draws it. Two clusters that share a source vertex hold separate copies,
/// as two decoded pages do, so one can be wrong while the other is right.
#[derive(Clone, Copy, Debug)]
struct Corner {
    source: u32,
    position: [f32; 3],
    normal: [f32; 3],
}

/// One drawn cluster.
#[derive(Clone, Debug)]
struct CutCluster {
    level: u32,
    corners: Vec<Corner>,
    triangles: Vec<[usize; 3]>,
}

impl CutCluster {
    /// `position` maps an entry of `vertices` (index, source vertex) to an object-space point.
    fn new(
        source: &Source,
        meshlet: &Meshlet,
        vertices: &[u32],
        triangles: &[u32],
        position: impl Fn(usize, u32) -> [f32; 3],
    ) -> Self {
        let first = meshlet.vertex_offset as usize;
        let start = meshlet.triangle_offset as usize;
        Self {
            level: meshlet.level,
            corners: (first..first + meshlet.vertex_count as usize)
                .map(|i| source.corner(vertices[i], position(i, vertices[i])))
                .collect(),
            triangles: triangles[start..start + meshlet.triangle_count as usize]
                .iter()
                .map(|&t| [0, 8, 16].map(|shift| ((t >> shift) & 0xff) as usize))
                .collect(),
        }
    }

    fn drawn(&self) -> impl Iterator<Item = [Corner; 3]> + '_ {
        self.triangles.iter().map(|t| t.map(|c| self.corners[c]))
    }
}

/// The clusters of `mesh` that `view` draws, at the source positions.
fn native_cut(source: &Source, mesh: &MeshletMesh, view: &LodView) -> Vec<CutCluster> {
    native_clusters(source, mesh, |m| view.selects(m))
}

/// The coarsest cut `mesh` has: its root clusters.
fn root_cut(source: &Source, mesh: &MeshletMesh) -> Vec<CutCluster> {
    native_clusters(source, mesh, |m| m.parent_error == ROOT_ERROR)
}

fn native_clusters(source: &Source, mesh: &MeshletMesh, drawn: impl Fn(&Meshlet) -> bool) -> Vec<CutCluster> {
    mesh.meshlets
        .iter()
        .filter(|m| drawn(m))
        .map(|m| {
            CutCluster::new(source, m, &mesh.vertices, &mesh.triangles, |_, v| {
                source.positions[v as usize]
            })
        })
        .collect()
}

fn cut_triangles(cut: &[CutCluster]) -> Vec<[Corner; 3]> {
    cut.iter().flat_map(CutCluster::drawn).collect()
}

fn levels(cut: &[CutCluster]) -> HashSet<u32> {
    cut.iter().map(|c| c.level).collect()
}

// ---------------------------------------------------------------------------------------------
// CPU rasterizer
// ---------------------------------------------------------------------------------------------

/// Sub-pixel steps per pixel.
const SUBPIXEL: i64 = 256;
const BACKGROUND: [u8; 4] = [28, 36, 58, 255];

#[derive(Clone, Copy)]
struct Projected {
    x: i64,
    y: i64,
    inverse_w: f64,
    corner: Corner,
}

/// Twice the signed area of `a`, `b` and the point (`x`, `y`); exact on the sub-pixel lattice.
fn edge(a: Projected, b: Projected, x: i64, y: i64) -> i64 {
    (b.x - a.x) * (y - a.y) - (b.y - a.y) * (x - a.x)
}

/// The top-left rule for a triangle of positive [`edge`] area with y down: a pixel center exactly
/// on an edge belongs to one of the two triangles that share it.
fn covers(a: Projected, b: Projected, value: i64) -> bool {
    value > 0 || (value == 0 && (b.y < a.y || (b.y == a.y && b.x > a.x)))
}

fn shade(position: Vec3, normal: Vec3) -> [u8; 4] {
    let normal = normal.normalize_or_zero();
    let key = normal.dot(Vec3::new(0.48, 0.6, 0.64)).max(0.0);
    let fill = normal.dot(Vec3::new(-0.8, 0.6, 0.0)).max(0.0);
    let pattern = 0.62 + 0.18 * (position.x * 1.3).sin() * (position.z * 1.1).cos();
    let light = Vec3::new(0.10, 0.12, 0.16) + key * Vec3::new(0.95, 0.88, 0.76) + fill * Vec3::splat(0.12);
    let color = (light * pattern * Vec3::new(1.0, 0.94, 0.82)).clamp(Vec3::ZERO, Vec3::ONE);
    let [r, g, b] = color.to_array().map(|c| (c.sqrt() * 255.0).round() as u8);
    [r, g, b, 255]
}

/// Draws `triangles` as tightly packed RGBA8 with a depth test, perspective-correct normals and a
/// fixed light. The camera keeps the whole mesh in front of the near plane, so nothing is clipped.
fn raster(triangles: &[[Corner; 3]], camera: &Camera, width: u32, height: u32) -> Vec<u8> {
    let view = camera.view();
    let scale = camera.pixels_per_unit(height);
    let project = |corner: Corner| {
        let v = view.transform_point3(Vec3::from_array(corner.position));
        assert!(v.z < -NEAR, "{}: a vertex is behind the near plane", camera.name);
        let inverse_w = 1.0 / f64::from(-v.z);
        let snap = |half: u32, offset: f64| {
            ((f64::from(half) * 0.5 + offset * f64::from(scale) * inverse_w) * SUBPIXEL as f64).round() as i64
        };
        Projected {
            x: snap(width, f64::from(v.x)),
            y: snap(height, -f64::from(v.y)),
            inverse_w,
            corner,
        }
    };
    let mut pixels = BACKGROUND.repeat((width * height) as usize);
    let mut depth = vec![0.0f64; (width * height) as usize];
    for triangle in triangles {
        let mut t = triangle.map(project);
        // A cluster may store a triangle rotated; one starting corner gives one rounding.
        let first = (0..3).min_by_key(|&i| t[i].corner.source).unwrap_or(0);
        t.rotate_left(first);
        if edge(t[0], t[1], t[2].x, t[2].y) < 0 {
            t.swap(1, 2);
        }
        let [a, b, c] = t;
        let area = edge(a, b, c.x, c.y);
        if area == 0 {
            continue;
        }
        let range = |v: [i64; 3], size: u32| {
            let low = v[0].min(v[1]).min(v[2]).div_euclid(SUBPIXEL).max(0);
            let high = v[0]
                .max(v[1])
                .max(v[2])
                .div_euclid(SUBPIXEL)
                .min(i64::from(size) - 1);
            low..=high
        };
        for py in range([a.y, b.y, c.y], height) {
            for px in range([a.x, b.x, c.x], width) {
                let (x, y) = (px * SUBPIXEL + SUBPIXEL / 2, py * SUBPIXEL + SUBPIXEL / 2);
                let (ea, eb, ec) = (edge(b, c, x, y), edge(c, a, x, y), edge(a, b, x, y));
                if !(covers(b, c, ea) && covers(c, a, eb) && covers(a, b, ec)) {
                    continue;
                }
                let weights = [(ea, a), (eb, b), (ec, c)]
                    .map(|(e, p)| (e as f64 / area as f64 * p.inverse_w, p.corner));
                let inverse_w: f64 = weights.iter().map(|(w, _)| w).sum();
                let at = (py * i64::from(width) + px) as usize;
                if inverse_w <= depth[at] {
                    continue;
                }
                depth[at] = inverse_w;
                let (mut position, mut normal) = (Vec3::ZERO, Vec3::ZERO);
                for (w, corner) in weights {
                    let w = (w / inverse_w) as f32;
                    position += w * Vec3::from_array(corner.position);
                    normal += w * Vec3::from_array(corner.normal);
                }
                pixels[at * 4..at * 4 + 4].copy_from_slice(&shade(position, normal));
            }
        }
    }
    pixels
}

/// Why a frame cannot carry a comparison: little of it is mesh, or the mesh is one flat color.
/// Two empty frames match whatever the cut does.
fn frame_problem(pixels: &[u8]) -> Option<String> {
    let texels = pixels.as_chunks::<4>().0;
    let mesh: Vec<u8> = texels
        .iter()
        .filter(|p| **p != BACKGROUND)
        .map(|p| p[1])
        .collect();
    if mesh.len() * 4 < texels.len() {
        return Some(format!(
            "the mesh covers {} of {} pixels",
            mesh.len(),
            texels.len()
        ));
    }
    let (low, high) = mesh.iter().fold((255, 0), |(l, h), &g| (g.min(l), g.max(h)));
    (high - low < 64).then(|| format!("the mesh is nearly flat: green {low}..={high}"))
}

// ---------------------------------------------------------------------------------------------
// The image bars
// ---------------------------------------------------------------------------------------------

#[derive(Debug, PartialEq)]
struct ImageReport {
    mean_ssim: f64,
    /// Mean over the views that differ; `None` when every view is identical.
    mean_psnr_db: Option<f64>,
}

/// Holds (LOD 0, cut) image pairs to the SSIM and PSNR bars.
fn judge_images(views: &[(Vec<u8>, Vec<u8>)], width: u32, height: u32) -> Result<ImageReport, String> {
    if views.is_empty() {
        return Err("no views".into());
    }
    let mut ssim_sum = 0.0;
    let mut finite = Vec::new();
    for (index, (full, cut)) in views.iter().enumerate() {
        let psnr = psnr_rgb8(cut, full).ok_or_else(|| format!("view {index}: image sizes differ"))?;
        if psnr.is_finite() {
            finite.push(psnr);
        }
        ssim_sum += ssim_rgba8(cut, full, width, height).map_err(|e| format!("view {index}: {e}"))?;
    }
    let report = ImageReport {
        mean_ssim: ssim_sum / views.len() as f64,
        mean_psnr_db: (!finite.is_empty()).then(|| finite.iter().sum::<f64>() / finite.len() as f64),
    };
    if report.mean_ssim.is_nan() || report.mean_ssim < MIN_MEAN_SSIM {
        return Err(format!("mean SSIM below {MIN_MEAN_SSIM}: {report:?}"));
    }
    if report.mean_psnr_db.is_some_and(|db| db < MIN_MEAN_PSNR_DB) {
        return Err(format!("mean PSNR below {MIN_MEAN_PSNR_DB} dB: {report:?}"));
    }
    Ok(report)
}

// ---------------------------------------------------------------------------------------------
// The crack count
// ---------------------------------------------------------------------------------------------

/// Undirected edges that exactly one triangle uses.
fn single_use_edges(triangles: &[[u32; 3]]) -> HashSet<(u32, u32)> {
    let mut uses: HashMap<(u32, u32), u32> = HashMap::new();
    for t in triangles {
        for (a, b) in [(t[0], t[1]), (t[1], t[2]), (t[2], t[0])] {
            *uses.entry((a.min(b), a.max(b))).or_default() += 1;
        }
    }
    uses.into_iter()
        .filter(|(_, n)| *n == 1)
        .map(|(e, _)| e)
        .collect()
}

fn distance_to_segment(p: Vec3, a: Vec3, b: Vec3) -> f32 {
    let ab = b - a;
    let length_squared = ab.length_squared();
    let t = if length_squared > 0.0 {
        ((p - a).dot(ab) / length_squared).clamp(0.0, 1.0)
    } else {
        0.0
    };
    p.distance(a + t * ab)
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct CrackReport {
    /// Cluster boundary edges checked (the mesh's own rim is left out).
    edges: usize,
    /// Those that meet a cluster of another level.
    cross_level: usize,
    /// Those that no other cluster's boundary meets.
    cracks: usize,
}

/// Counts the cluster boundary edges with no neighbor: no boundary edge of another drawn cluster
/// has both of this edge's endpoints within `epsilon`. The search is by position, not by vertex
/// index, so it sees the surface that is drawn. An edge that meets nothing has no neighbor level to
/// read, so it counts whatever its level; that also catches a hole and a T-junction, where a long
/// edge meets two short ones.
fn count_cracks(cut: &[CutCluster], open_border: &HashSet<(u32, u32)>, epsilon: f32) -> CrackReport {
    struct Edge {
        cluster: usize,
        ends: [Vec3; 2],
    }
    let mut edges = Vec::new();
    for (cluster, c) in cut.iter().enumerate() {
        let by_source: HashMap<u32, Vec3> = c
            .corners
            .iter()
            .map(|v| (v.source, Vec3::from_array(v.position)))
            .collect();
        let triangles: Vec<[u32; 3]> = c.drawn().map(|t| t.map(|v| v.source)).collect();
        edges.extend(
            single_use_edges(&triangles)
                .into_iter()
                .filter(|e| !open_border.contains(e))
                .map(|(a, b)| Edge {
                    cluster,
                    ends: [by_source[&a], by_source[&b]],
                }),
        );
    }
    // Cells at least as long as the longest edge: an edge spans few of them.
    let cell_size = edges
        .iter()
        .map(|e| e.ends[0].distance(e.ends[1]))
        .fold(4.0 * epsilon, f32::max);
    let cell = |p: Vec3| (p / cell_size).floor().as_ivec3();
    let mut cells: HashMap<glam::IVec3, Vec<usize>> = HashMap::new();
    for (index, e) in edges.iter().enumerate() {
        let low = cell(e.ends[0].min(e.ends[1]) - epsilon);
        let high = cell(e.ends[0].max(e.ends[1]) + epsilon);
        for x in low.x..=high.x {
            for y in low.y..=high.y {
                for z in low.z..=high.z {
                    cells.entry(glam::IVec3::new(x, y, z)).or_default().push(index);
                }
            }
        }
    }
    let mut report = CrackReport {
        edges: edges.len(),
        ..CrackReport::default()
    };
    for e in &edges {
        let mut meets = false;
        let mut meets_other_level = false;
        for &other in cells.get(&cell(e.ends[0])).into_iter().flatten() {
            let f = &edges[other];
            if f.cluster != e.cluster
                && e.ends
                    .iter()
                    .all(|&p| distance_to_segment(p, f.ends[0], f.ends[1]) <= epsilon)
            {
                meets = true;
                meets_other_level |= cut[f.cluster].level != cut[e.cluster].level;
            }
        }
        report.cracks += usize::from(!meets);
        report.cross_level += usize::from(meets_other_level);
    }
    report
}

// ---------------------------------------------------------------------------------------------
// The byte budget
// ---------------------------------------------------------------------------------------------

/// No tier may fetch more than this before the first frame.
const HARD_CEILING_BYTES: u64 = 25_165_824;

/// What one class of device may fetch and hold for the demo.
struct Tier {
    first_view_bytes: u64,
    arena_bytes: u64,
}

const LAPTOP: Tier = Tier {
    first_view_bytes: 8_388_608,
    arena_bytes: 32 << 20,
};
const PHONE: Tier = Tier {
    first_view_bytes: 6_291_456,
    arena_bytes: 16 << 20,
};

/// Page arena slot size (spec 147 § 4.3).
const ARENA_SLOT_BYTES: u64 = 4096;

#[derive(Debug, PartialEq, Eq)]
enum OverBudget {
    /// Above the tier's own ceiling.
    Tier,
    /// Above the ceiling of every tier.
    Hard,
}

fn check_first_view(prefix_bytes: u64, tier: &Tier) -> Result<(), OverBudget> {
    if prefix_bytes > HARD_CEILING_BYTES {
        Err(OverBudget::Hard)
    } else if prefix_bytes > tier.first_view_bytes {
        Err(OverBudget::Tier)
    } else {
        Ok(())
    }
}

/// The directory entries of the pages a host fetches before its first frame, and the length of the
/// file prefix (header and whole directory included) that holds them.
fn first_view(pack: &[u8]) -> Result<(Vec<WebvgDirectoryEntry>, u64), WebvgError> {
    let header = read_webvg_pack_header(pack)?;
    let mut entries = read_webvg_pack_directory(pack, &header)?;
    entries.truncate(header.first_view_pages as usize);
    let prefix = entries
        .iter()
        .map(|e| e.payload_file_offset + u64::from(e.payload_length))
        .max()
        .unwrap_or(header.payload_offset);
    Ok((entries, prefix))
}

// ---------------------------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------------------------

/// Draws every scripted view of the demo mesh whole and as `cut`, and returns the image pairs.
fn demo_views(cut: impl Fn(&Camera) -> Vec<CutCluster>) -> Vec<(Vec<u8>, Vec<u8>)> {
    let (source, _) = demo();
    let full = source.triangles();
    DEMO_CAMERAS
        .iter()
        .map(|camera| {
            let image = raster(&full, camera, WIDTH, HEIGHT);
            if let Some(problem) = frame_problem(&image) {
                panic!("{}: {problem}", camera.name);
            }
            let drawn = raster(&cut_triangles(&cut(camera)), camera, WIDTH, HEIGHT);
            eprintln!(
                "{}: SSIM {:.5}, PSNR {:.2} dB",
                camera.name,
                ssim_rgba8(&drawn, &image, WIDTH, HEIGHT).expect("equal sizes"),
                psnr_rgb8(&drawn, &image).expect("equal sizes"),
            );
            (image, drawn)
        })
        .collect()
}

/// Checks that `cut` is crack-free and is a real reduction, and returns its crack report.
fn check_demo_cut(name: &str, cut: &[CutCluster]) -> CrackReport {
    let (source, _) = demo();
    let report = count_cracks(cut, &source.open_border(), source.crack_epsilon());
    let triangles: usize = cut.iter().map(|c| c.triangles.len()).sum();
    let full = source.indices.len() / 3;
    eprintln!(
        "{name}: {triangles} of {full} triangles, {} levels, {report:?}",
        levels(cut).len()
    );
    assert!(triangles < full, "{name}: the cut simplifies nothing");
    assert_eq!(report.cracks, 0, "{name}: {report:?}");
    report
}

fn default_threshold_px() -> f32 {
    VisBufferSettings::default().lod_threshold_px
}

/// Q1: a cut of full detail draws the same pixels as the source triangles, and a cut that mixes
/// levels has no crack.
#[test]
fn q1_identical_images_pass_and_a_locked_border_cut_has_no_crack() {
    let source = Source::bumpy_grid(48);
    let mesh = source.cook();
    let camera = Camera {
        name: "q1",
        eye: [2.4, 2.2, 6.5],
        target: [2.4, 0.0, 2.4],
        fov_y_degrees: 50.0,
    };
    // Nothing simplified has an error of zero pixels, so this cut is level 0.
    let finest = native_cut(&source, &mesh, &camera.lod(64, 0.0));
    assert_eq!(levels(&finest), HashSet::from([0]));
    let full = raster(&source.triangles(), &camera, 64, 64);
    let drawn = raster(&cut_triangles(&finest), &camera, 64, 64);
    assert_eq!(frame_problem(&full), None);
    assert_eq!(psnr_rgb8(&drawn, &full), Some(f64::INFINITY));
    let report = judge_images(&[(full, drawn)], 64, 64).expect("identical images pass");
    assert_eq!(report.mean_psnr_db, None, "an identical view is not averaged");

    let (source, mesh) = demo();
    let mixed = native_cut(source, mesh, &DEMO_CAMERAS[0].lod(HEIGHT, default_threshold_px()));
    let cracks = count_cracks(&mixed, &source.open_border(), source.crack_epsilon());
    assert!(
        cracks.cross_level > 0,
        "the cut has no level change to check: {cracks:?}"
    );
    assert_eq!(cracks.cracks, 0, "{cracks:?}");
}

/// Q2: one cluster's copy of a shared vertex moves off its neighbor.
#[test]
fn q2_a_moved_boundary_vertex_is_a_crack() {
    let (source, mesh) = demo();
    let border = source.open_border();
    let epsilon = source.crack_epsilon();
    let mut cut = native_cut(source, mesh, &DEMO_CAMERAS[0].lod(HEIGHT, default_threshold_px()));
    // A vertex two clusters of different levels share, away from the mesh's rim.
    let rim: HashSet<u32> = border.iter().flat_map(|&(a, b)| [a, b]).collect();
    let mut first_level: HashMap<u32, u32> = HashMap::new();
    let mut shared = None;
    for (c, cluster) in cut.iter().enumerate() {
        for (v, corner) in cluster.corners.iter().enumerate() {
            let level = *first_level.entry(corner.source).or_insert(cluster.level);
            if level != cluster.level && !rim.contains(&corner.source) {
                shared = Some((c, v));
            }
        }
    }
    let (c, v) = shared.expect("clusters of two levels share a vertex");
    let height = cut[c].corners[v].position[1];
    let mut cracks_at = |offset: f32| {
        cut[c].corners[v].position[1] = height + offset;
        count_cracks(&cut, &border, epsilon).cracks
    };
    assert_eq!(cracks_at(0.0), 0);
    assert_eq!(cracks_at(0.5 * epsilon), 0, "inside the tolerance");
    assert!(cracks_at(4.0 * epsilon) >= 1, "past the tolerance");
    assert!(
        cracks_at(f32::NAN) >= 1,
        "a vertex that is not a number meets nothing"
    );
    assert_eq!(cracks_at(0.0), 0, "restored");
}

/// The crack count sees a hole, and an edge split on one side only.
#[test]
fn a_missing_cluster_and_a_t_junction_are_cracks() {
    let (source, mesh) = demo();
    let mut cut = native_cut(source, mesh, &DEMO_CAMERAS[0].lod(HEIGHT, default_threshold_px()));
    cut.pop();
    assert!(count_cracks(&cut, &source.open_border(), source.crack_epsilon()).cracks > 0);

    // Two triangles meet along 0-1; the lower side is split at 4, which is on the line.
    let corner = |source: u32, x: f32, z: f32| Corner {
        source,
        position: [x, 0.0, z],
        normal: [0.0, 1.0, 0.0],
    };
    let upper = CutCluster {
        level: 1,
        corners: vec![corner(0, 0.0, 0.0), corner(1, 2.0, 0.0), corner(2, 1.0, 1.0)],
        triangles: vec![[0, 1, 2]],
    };
    let whole = CutCluster {
        level: 0,
        corners: vec![corner(0, 0.0, 0.0), corner(1, 2.0, 0.0), corner(3, 1.0, -1.0)],
        triangles: vec![[0, 2, 1]],
    };
    let mut split = whole.clone();
    split.corners.push(corner(4, 1.0, 0.0));
    split.triangles = vec![[0, 2, 3], [3, 2, 1]];
    let rim = HashSet::from([(0, 2), (1, 2), (0, 3), (1, 3)]);
    let cracks = |lower: CutCluster| count_cracks(&[upper.clone(), lower], &rim, 1e-4);
    assert_eq!(
        cracks(whole),
        CrackReport {
            edges: 2,
            cross_level: 2,
            cracks: 0
        }
    );
    assert_eq!(cracks(split).cracks, 1, "the long edge meets two halves");
}

/// Q3: the ceilings on the bytes fetched before the first frame.
#[test]
fn q3_first_view_byte_ceilings() {
    for tier in [&LAPTOP, &PHONE] {
        assert_eq!(check_first_view(25_165_825, tier), Err(OverBudget::Hard));
        assert_eq!(check_first_view(25_165_824, tier), Err(OverBudget::Tier));
        assert_eq!(check_first_view(6_291_456, tier), Ok(()));
    }
    assert_eq!(check_first_view(8_388_608, &LAPTOP), Ok(()));
    assert_eq!(check_first_view(8_388_608, &PHONE), Err(OverBudget::Tier));
    assert_eq!(check_first_view(8_388_609, &LAPTOP), Err(OverBudget::Tier));
    assert_eq!(check_first_view(6_291_457, &PHONE), Err(OverBudget::Tier));
}

/// Q3 on a real pack: the prefix alone holds a whole coarse cut, and it fits both tiers.
#[test]
fn q3_the_demo_pack_first_view_is_a_whole_cut_inside_the_budget() {
    let (source, _) = demo();
    let pack = demo_pack();
    let (entries, prefix) = first_view(pack).expect("a valid pack");
    let arena: u64 = entries
        .iter()
        .map(|e| u64::from(e.decoded_bytes).next_multiple_of(ARENA_SLOT_BYTES))
        .sum();
    eprintln!(
        "demo pack: {} bytes, first view {prefix} bytes in {} page(s), {arena} arena bytes",
        pack.len(),
        entries.len()
    );
    assert!((prefix as usize) < pack.len(), "the first view is the whole pack");
    for tier in [&LAPTOP, &PHONE] {
        assert_eq!(check_first_view(prefix, tier), Ok(()));
        assert!(arena <= tier.arena_bytes);
    }

    let fetched = &pack[..prefix as usize];
    let mut cut = Vec::new();
    for entry in &entries {
        let start = entry.payload_file_offset as usize;
        let page = decode_webvg_page(&fetched[start..start + entry.payload_length as usize])
            .expect("the page decodes from the prefix");
        cut.extend(page.meshlets.iter().map(|m| {
            CutCluster::new(source, m, &page.vertices, &page.triangles, |i, _| {
                page.positions[i]
            })
        }));
    }
    check_demo_cut("first view", &cut);
}

/// Q4: the native cut of the demo mesh against its source triangles.
#[test]
fn q4_the_demo_cut_matches_full_detail() {
    let (source, mesh) = demo();
    let cut = |camera: &Camera| native_cut(source, mesh, &camera.lod(HEIGHT, default_threshold_px()));
    let cross_level: usize = DEMO_CAMERAS
        .iter()
        .map(|camera| check_demo_cut(camera.name, &cut(camera)).cross_level)
        .sum();
    assert!(cross_level > 0, "no view meets a level change");
    let report = judge_images(&demo_views(cut), WIDTH, HEIGHT).expect("the cut meets the bars");
    eprintln!("native cut: {report:?}");
}

/// Q4 through the pack: the same cuts, drawn from the positions the page codec returns.
#[test]
fn q4_the_demo_pack_cut_matches_full_detail() {
    let (source, _) = demo();
    let pack = decode_webvg_pack(demo_pack()).expect("the demo pack decodes");
    let cut = |camera: &Camera| -> Vec<CutCluster> {
        let view = camera.lod(HEIGHT, default_threshold_px());
        pack.pages
            .iter()
            .flat_map(|page| {
                page.meshlets.iter().filter(|m| view.selects(m)).map(|m| {
                    CutCluster::new(source, m, &page.vertices, &page.triangles, |i, _| {
                        page.positions[i]
                    })
                })
            })
            .collect()
    };
    for camera in &DEMO_CAMERAS {
        check_demo_cut(camera.name, &cut(camera));
    }
    let report = judge_images(&demo_views(cut), WIDTH, HEIGHT).expect("the pack's cut meets the bars");
    eprintln!("pack cut: {report:?}");
}

/// The image bars refuse a cut that is too coarse for its view: the root clusters, drawn up close. A large
/// pixel threshold does not give such a cut. A cluster's error also counts normal and texture coordinate
/// distortion, so its nominal pixel error is far above what the image shows.
#[test]
fn a_cut_that_is_too_coarse_fails_the_image_bars() {
    let (source, mesh) = demo();
    let views = demo_views(|_| root_cut(source, mesh));
    let failure = judge_images(&views, WIDTH, HEIGHT).expect_err("the coarsest cut is visibly wrong");
    eprintln!("coarse cut: {failure}");
}

/// How identical and mismatched views count.
#[test]
fn identical_views_are_left_out_of_the_mean_and_mismatched_ones_fail() {
    let gray = |v: u8| [v, v, v, 255].repeat(64 * 64);
    // One step on every channel is 20 log10(255) = 48.13 dB.
    let report = judge_images(&[(gray(100), gray(100)), (gray(100), gray(101))], 64, 64).expect("close");
    let db = report.mean_psnr_db.expect("one view differs");
    assert!((db - 48.13).abs() < 0.01, "{db}");
    assert!(judge_images(&[(gray(100), gray(100)[4..].to_vec())], 64, 64).is_err());
    assert!(judge_images(&[], 64, 64).is_err());
}
