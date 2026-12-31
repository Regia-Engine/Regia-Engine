// SPDX-License-Identifier: MPL-2.0
//! Painting color into a mesh's base color image (`book/agents/mesh-paint.md`).
//!
//! `editor.mesh_paint_texture` runs the vertex paint brush over the texels of the image a placed
//! mesh is drawn with. The image is the glTF material's base color texture, or the one of the
//! `.material.ron` the placement overrides it with; the painted image replaces the source (a
//! `.png` file, or the image stored inside the `.gltf`/`.glb`) as one undo step.
//!
//! Every texel under a triangle near the stroke takes the brush weight at the world position of its
//! center. Texels within two texels of a triangle take the weight of its nearest point, so
//! bilinear filtering does not show the old color along texture seams; a texel some other triangle
//! covers is never treated as such a border. Colors blend in linear space, as vertex paint does.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};

use glam::{Mat3, Mat4, Vec2, Vec3};
use image::{DynamicImage, ExtendedColorType, ImageEncoder, ImageFormat};
use regia_agent::protocol::RpcError;
use regia_agent::schema::{MethodSchema, ParamSchema, Permission};
use regia_asset::{MaterialAssetRon, TextureSlot};
use regia_core::math::{linear_to_srgb, srgb_to_linear};
use regia_ecs::prelude::*;
use regia_render::{CpuMesh, LabVertex, MeshSource};
use serde_json::{Value, json};

use crate::gltf_patch::{GltfPatch, ImageHome};
use crate::mesh_brush::Dab;
use crate::mesh_paint::{
    ENTITY_PARAM, PaintMode, PaintSettings, cell_of, lerp4, refresh, refused, settings_from, stroke_input,
    target_entity,
};
use crate::mesh_paint_source::{
    FileEdit, PaintFilesCommand, commit_files, is_gltf, load_staged, paint_root, project_relative, undo_depth,
};
use crate::mesh_source::{
    GltfSource, LoadedModel, MeshLibrary, project_root, resolve_asset_path, world_matrix,
};
use crate::viewport_agent::Handler;

/// How far outside a triangle texels are painted, in texels.
const GUTTER: f32 = 2.0;

/// The largest image side the brush accepts.
const MAX_SIDE: u32 = 8192;

/// How many texel tests one stroke may take, before it is refused.
const MAX_TEXEL_TESTS: u64 = 1 << 27;

fn unsupported(message: impl Into<String>, hint: &str) -> RpcError {
    refused("mesh_paint_texture_unsupported", message, hint)
}

fn no_texture(message: impl Into<String>) -> RpcError {
    refused(
        "mesh_paint_no_texture",
        message,
        "give the material a base color texture (a .png), or paint vertices with editor.mesh_paint_stroke",
    )
}

fn too_large() -> RpcError {
    unsupported(
        "the stroke covers too many texels for one step",
        "use a smaller radius or a shorter stroke",
    )
}

// ---------------------------------------------------------------------------------------------
// Which image a part is drawn with
// ---------------------------------------------------------------------------------------------

/// The image that colors a part.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum ImageAt {
    /// An image file.
    File(PathBuf),
    /// Image `image` stored inside the glTF at `path`.
    Gltf { path: PathBuf, image: usize },
}

/// One name for a file however a request spelled its path.
fn same_file(path: PathBuf) -> PathBuf {
    path.canonicalize().unwrap_or(path)
}

/// The base color image of a material document, or why it has none to paint.
fn material_image(project: Option<&Path>, slot: Option<&TextureSlot>) -> Result<ImageAt, String> {
    match slot {
        Some(TextureSlot::Path(path)) => Ok(ImageAt::File(same_file(resolve_asset_path(project, path)))),
        Some(TextureSlot::Asset(_)) => {
            Err("the material names its base color texture by asset id, not by path".into())
        }
        None => Err("the material has no base color texture".into()),
    }
}

/// The image of the material a placement overrides its model's materials with.
fn override_image(
    world: &World,
    owner: Entity,
    project: Option<&Path>,
    material: &str,
) -> Result<ImageAt, String> {
    let (name, bytes) = match regia_scene::entity_data::embedded_name(material) {
        Some(name) => {
            let text = regia_scene::entity_data::embedded_text(world, owner, material)
                .ok_or_else(|| format!("the entity has no embedded material {name}"))?;
            (name.to_string(), text.as_bytes().to_vec())
        }
        None => {
            let path = resolve_asset_path(project, material);
            let bytes = std::fs::read(&path).map_err(|err| format!("{material}: {err}"))?;
            (material.to_string(), bytes)
        }
    };
    if !name.to_ascii_lowercase().ends_with(".material.ron") {
        return Err(format!(
            "{name} is a material graph, which has no single base color image"
        ));
    }
    let asset = MaterialAssetRon::from_ron(&bytes).map_err(|err| format!("{name}: {err}"))?;
    material_image(project, asset.base.base_color_map.as_ref())
}

/// The images of a glTF model's parts, in [`crate::mesh_source::load_gltf_model`] part order.
fn gltf_images(full: &Path) -> Result<Vec<Result<ImageAt, String>>, String> {
    let source = GltfSource::open(full)?;
    let bytes = std::fs::read(full).map_err(|err| format!("{}: {err}", full.display()))?;
    let patch = GltfPatch::parse(&bytes)?;
    let part_image = |material: Option<usize>| -> Result<ImageAt, String> {
        let material = material.ok_or("the part has no material")?;
        let slot = source
            .authored
            .get(material)
            .and_then(|asset| asset.base.base_color_map.as_ref());
        let index = match slot {
            Some(TextureSlot::Path(path)) => path
                .strip_prefix("image/")
                .and_then(|index| index.parse::<usize>().ok()),
            _ => None,
        }
        .ok_or("the part's material has no base color texture")?;
        patch.base_color_mapping(material)?;
        Ok(match patch.image_home(index)? {
            ImageHome::Embedded => ImageAt::Gltf {
                path: same_file(full.to_path_buf()),
                image: index,
            },
            ImageHome::File(uri) => {
                let relative = regia_asset_pipeline::decode_gltf_uri(&uri)
                    .ok_or_else(|| format!("the image URI {uri} is not a file path"))?;
                let folder = full.parent().unwrap_or_else(|| Path::new(""));
                ImageAt::File(same_file(folder.join(relative)))
            }
        })
    };
    Ok(source
        .part_layouts()?
        .iter()
        .map(|layout| part_image(layout.material))
        .collect())
}

/// Whether any triangle of `mesh` spans an area of the texture.
fn has_texture_area(mesh: &CpuMesh) -> bool {
    mesh.indices.as_chunks::<3>().0.iter().any(|triangle| {
        let uv = triangle.map(|i| mesh.vertices.get(i as usize).map(|v| Vec2::from_array(v.uv)));
        matches!(uv, [Some(a), Some(b), Some(c)] if (b - a).perp_dot(c - a).abs() > 0.0)
    })
}

/// The image of every part of `model`, or why the part cannot be texture painted.
fn part_images(
    world: &World,
    owner: Entity,
    project: Option<&Path>,
    source: &MeshSource,
    model: &LoadedModel,
) -> Vec<Result<ImageAt, String>> {
    let count = model.parts.len();
    let full = resolve_asset_path(project, &source.mesh);
    let images = if !source.material.trim().is_empty() {
        vec![override_image(world, owner, project, &source.material); count]
    } else if source.mesh.starts_with("builtin:") || !is_gltf(&full) {
        vec![Err("the mesh is drawn with the default material, which has no texture".into()); count]
    } else {
        match gltf_images(&full) {
            Ok(images) if images.len() == count => images,
            Ok(_) => vec![Err("the model's parts do not match its glTF primitives".into()); count],
            Err(err) => vec![Err(err); count],
        }
    };
    images
        .into_iter()
        .zip(&model.parts)
        .map(|(image, part)| {
            if image.is_ok() && !has_texture_area(&part.mesh) {
                return Err("the part has no texture coordinates".into());
            }
            image
        })
        .collect()
}

// ---------------------------------------------------------------------------------------------
// Pixels
// ---------------------------------------------------------------------------------------------

/// A decoded 8-bit image being painted.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Canvas {
    width: u32,
    height: u32,
    /// RGBA8 texels, sRGB color and linear alpha.
    rgba: Vec<u8>,
    /// Whether the source image stores alpha.
    alpha: bool,
}

impl Canvas {
    /// Decodes a PNG, or a JPEG when `jpeg` allows one.
    fn decode(bytes: &[u8], name: &str, jpeg: bool) -> Result<Self, RpcError> {
        const HINT: &str = "save the image as an 8-bit PNG and point the material at it";
        let format = image::guess_format(bytes)
            .map_err(|err| unsupported(format!("{name} is not a readable image: {err}"), HINT))?;
        if format != ImageFormat::Png && !(jpeg && format == ImageFormat::Jpeg) {
            return Err(unsupported(
                format!("{name} is not a PNG, and painting would not keep its format"),
                HINT,
            ));
        }
        let decoded = image::load_from_memory_with_format(bytes, format)
            .map_err(|err| unsupported(format!("{name}: {err}"), HINT))?;
        if !matches!(
            decoded,
            DynamicImage::ImageLuma8(_)
                | DynamicImage::ImageLumaA8(_)
                | DynamicImage::ImageRgb8(_)
                | DynamicImage::ImageRgba8(_)
        ) {
            return Err(unsupported(
                format!("{name} has more than 8 bits per channel"),
                HINT,
            ));
        }
        let (width, height) = (decoded.width(), decoded.height());
        if width == 0 || height == 0 || width > MAX_SIDE || height > MAX_SIDE {
            return Err(unsupported(
                format!("{name} is {width}x{height}; the brush paints images up to {MAX_SIDE} texels a side"),
                "use a smaller base color image",
            ));
        }
        Ok(Self {
            width,
            height,
            alpha: decoded.color().has_alpha(),
            rgba: decoded.into_rgba8().into_raw(),
        })
    }

    /// Encodes the image as a PNG, without an alpha channel when the source had none and every
    /// texel is still opaque.
    fn png(&self) -> Result<Vec<u8>, RpcError> {
        let mut out = Vec::new();
        let encoder = image::codecs::png::PngEncoder::new(&mut out);
        let texels = self.rgba.as_chunks::<4>().0;
        let written = if self.alpha || texels.iter().any(|texel| texel[3] != 255) {
            encoder.write_image(&self.rgba, self.width, self.height, ExtendedColorType::Rgba8)
        } else {
            let rgb: Vec<u8> = texels.iter().flat_map(|&[r, g, b, _]| [r, g, b]).collect();
            encoder.write_image(&rgb, self.width, self.height, ExtendedColorType::Rgb8)
        };
        written.map_err(|err| unsupported(format!("the painted image could not be encoded: {err}"), ""))?;
        Ok(out)
    }

    /// Blends the stroke in by `cover` (one weight per texel) and returns how many texels changed.
    fn paint(&mut self, cover: &[f32], settings: &PaintSettings, target: [f32; 4]) -> usize {
        let mut changed = 0;
        for (texel, &weight) in self.rgba.as_chunks_mut::<4>().0.iter_mut().zip(cover) {
            let t = (weight * settings.strength).clamp(0.0, 1.0);
            if t <= 0.0 {
                continue;
            }
            let start = std::array::from_fn(|i| {
                let value = f32::from(texel[i]) / 255.0;
                if i < 3 { srgb_to_linear(value) } else { value }
            });
            let mixed = lerp4(start, target, t, settings.channels);
            let next: [u8; 4] = std::array::from_fn(|i| {
                if !settings.channels[i] {
                    return texel[i];
                }
                let value = if i < 3 { linear_to_srgb(mixed[i]) } else { mixed[i] };
                (value.clamp(0.0, 1.0) * 255.0).round() as u8
            });
            changed += usize::from(next != *texel);
            *texel = next;
        }
        changed
    }
}

// ---------------------------------------------------------------------------------------------
// The brush over texels
// ---------------------------------------------------------------------------------------------

/// The dabs of a stroke, found by world position.
struct DabGrid<'a> {
    dabs: &'a [Dab],
    cell: f32,
    /// Every dab whose footprint can reach into the cell, in stroke order.
    cells: HashMap<(i32, i32, i32), Vec<u32>>,
    /// Bounds of all footprints.
    min: Vec3,
    max: Vec3,
}

impl<'a> DabGrid<'a> {
    fn new(dabs: &'a [Dab]) -> Self {
        let usable = |dab: &Dab| dab.radius.is_finite() && dab.radius > 0.0 && dab.position.is_finite();
        let cell = dabs
            .iter()
            .filter(|dab| usable(dab))
            .map(|dab| dab.radius)
            .fold(0.0f32, f32::max);
        let mut grid = Self {
            dabs,
            cell,
            cells: HashMap::new(),
            min: Vec3::INFINITY,
            max: Vec3::NEG_INFINITY,
        };
        for (index, dab) in dabs.iter().enumerate().filter(|(_, dab)| usable(dab)) {
            grid.min = grid.min.min(dab.position - dab.radius);
            grid.max = grid.max.max(dab.position + dab.radius);
            let (x, y, z) = cell_of(dab.position, cell);
            for dx in -1..=1 {
                for dy in -1..=1 {
                    for dz in -1..=1 {
                        let key = (x.saturating_add(dx), y.saturating_add(dy), z.saturating_add(dz));
                        grid.cells
                            .entry(key)
                            .or_default()
                            .push(u32::try_from(index).unwrap_or(u32::MAX));
                    }
                }
            }
        }
        grid
    }

    /// The stroke's coverage at a world position: each dab adds `(1 - c) * weight`.
    fn cover(&self, at: Vec3) -> f32 {
        if !at.is_finite() || at.cmplt(self.min).any() || at.cmpgt(self.max).any() {
            return 0.0;
        }
        let Some(near) = self.cells.get(&cell_of(at, self.cell)) else {
            return 0.0;
        };
        near.iter()
            .filter_map(|&index| self.dabs.get(index as usize))
            .fold(0.0f32, |cover, dab| {
                let weight = dab.weight(at.distance(dab.position));
                if weight > 0.0 {
                    cover + (1.0 - cover) * weight.min(1.0)
                } else {
                    cover
                }
            })
    }
}

/// A triangle in the world and on the image.
#[derive(Clone, Copy)]
struct Triangle {
    world: [Vec3; 3],
    normal: [Vec3; 3],
    /// Texel coordinates; they repeat with the image size.
    texel: [Vec2; 3],
}

impl Triangle {
    /// The triangle at `indices`, or `None` when it has no area on the image.
    fn read(mesh: &CpuMesh, indices: [u32; 3], frame: &Frame, size: Vec2) -> Option<Self> {
        let mut out = Self {
            world: [Vec3::ZERO; 3],
            normal: [Vec3::ZERO; 3],
            texel: [Vec2::ZERO; 3],
        };
        for (corner, &index) in indices.iter().enumerate() {
            let vertex = mesh.vertices.get(index as usize)?;
            out.world[corner] = frame.matrix.transform_point3(Vec3::from_array(vertex.position));
            out.normal[corner] = (frame.normals * Vec3::from_array(vertex.normal)).normalize_or_zero();
            out.texel[corner] = Vec2::from_array(vertex.uv) * size;
        }
        let area = (out.texel[1] - out.texel[0]).perp_dot(out.texel[2] - out.texel[0]);
        let finite = out.world.iter().all(|p| p.is_finite()) && out.texel.iter().all(|p| p.is_finite());
        (finite && area.is_finite() && area != 0.0).then_some(out)
    }

    fn near(&self, grid: &DabGrid<'_>) -> bool {
        let [a, b, c] = self.world;
        a.min(b).min(c).cmple(grid.max).all() && a.max(b).max(c).cmpge(grid.min).all()
    }

    /// Barycentric weights of a texel position; all are nonnegative inside the triangle.
    fn weights(&self, at: Vec2) -> [f32; 3] {
        let [a, b, c] = self.texel;
        let area = (b - a).perp_dot(c - a);
        let v = (at - a).perp_dot(c - a) / area;
        let w = (b - a).perp_dot(at - a) / area;
        [1.0 - v - w, v, w]
    }

    /// Weights of the triangle's point nearest to a texel position outside it, and the distance.
    fn nearest(&self, at: Vec2) -> ([f32; 3], f32) {
        let mut best = ([1.0, 0.0, 0.0], f32::INFINITY);
        for edge in 0..3 {
            let (from, to) = (edge, (edge + 1) % 3);
            let along = self.texel[to] - self.texel[from];
            let length = along.length_squared();
            let t = if length > 0.0 {
                ((at - self.texel[from]).dot(along) / length).clamp(0.0, 1.0)
            } else {
                0.0
            };
            let distance = at.distance(self.texel[from] + along * t);
            if distance < best.1 {
                let mut weights = [0.0; 3];
                weights[from] = 1.0 - t;
                weights[to] = t;
                best = (weights, distance);
            }
        }
        best
    }

    /// Texel bounds of the triangle.
    fn bounds(&self) -> (Vec2, Vec2) {
        let [a, b, c] = self.texel;
        (a.min(b).min(c), a.max(b).max(c))
    }

    /// Texel bounds of the part of the triangle the dabs can reach: a texture that repeats many
    /// times over a large face is only visited under the brush.
    fn reached(&self, grid: &DabGrid<'_>) -> Option<(Vec2, Vec2)> {
        let (low, high) = self.bounds();
        let [a, b, c] = self.world;
        let (e1, e2) = (b - a, c - a);
        let (d11, d12, d22) = (e1.dot(e1), e1.dot(e2), e2.dot(e2));
        let det = d11 * d22 - d12 * d12;
        if det.is_nan() || det <= f32::EPSILON * d11 * d22 {
            return Some((low, high));
        }
        // Rows of the inverse Gram matrix give the dual edge vectors: the world gradients of the
        // second and third barycentric weights.
        let g1 = (e1 * d22 - e2 * d12) / det;
        let g2 = (e2 * d11 - e1 * d12) / det;
        let (t1, t2) = (self.texel[1] - self.texel[0], self.texel[2] - self.texel[0]);
        let spread = Vec2::new((g1 * t1.x + g2 * t2.x).length(), (g1 * t1.y + g2 * t2.y).length());
        let (tri_min, tri_max) = (a.min(b).min(c), a.max(b).max(c));
        let mut reached: Option<(Vec2, Vec2)> = None;
        for dab in grid.dabs {
            let clear = (dab.position + dab.radius).cmplt(tri_min).any()
                || (dab.position - dab.radius).cmpgt(tri_max).any();
            if clear || !(dab.radius.is_finite() && dab.radius > 0.0) {
                continue;
            }
            let offset = dab.position - a;
            let center = self.texel[0] + t1 * g1.dot(offset) + t2 * g2.dot(offset);
            let reach = spread * dab.radius;
            let (min, max) = reached.unwrap_or((Vec2::INFINITY, Vec2::NEG_INFINITY));
            reached = Some((min.min(center - reach), max.max(center + reach)));
        }
        let (min, max) = reached?;
        let (min, max) = (min.max(low), max.min(high));
        min.cmple(max).all().then_some((min, max))
    }

    fn at(corners: &[Vec3; 3], weights: [f32; 3]) -> Vec3 {
        corners[0] * weights[0] + corners[1] * weights[1] + corners[2] * weights[2]
    }
}

/// Where the painted mesh stands and which side the stroke sees.
struct Frame {
    matrix: Mat4,
    /// Takes object-space normals to the world.
    normals: Mat3,
    /// The view direction; surfaces facing away from it are not painted.
    facing: Option<Vec3>,
}

impl Frame {
    fn new(matrix: Mat4, facing: Option<Vec3>) -> Self {
        let linear = Mat3::from_mat4(matrix);
        let normals = if linear.determinant().abs() > 1e-12 {
            linear.inverse().transpose()
        } else {
            linear
        };
        Self {
            matrix,
            normals,
            facing,
        }
    }
}

/// Calls `visit` with the center and the wrapped texel index of every texel of an image of
/// `width` x `height` in `min..=max` (texel coordinates), counting each against `tests`. Returns
/// `false` when the count passes `limit`.
fn each_texel(
    (min, max): (Vec2, Vec2),
    (width, height): (u32, u32),
    tests: &mut u64,
    limit: u64,
    mut visit: impl FnMut(Vec2, usize),
) -> bool {
    // A center `i + 0.5` lies in `min..=max` for `i` from `ceil(min - 0.5)` to `floor(max - 0.5)`.
    let (from, to) = ((min - 0.5).ceil(), (max - 0.5).floor());
    if from.cmpgt(to).any() {
        return true;
    }
    let count = f64::from(to.x - from.x + 1.0) * f64::from(to.y - from.y + 1.0);
    // Past 2^23 a float no longer holds texel centers.
    let exact = from.abs().max(to.abs()).max_element() < 8_388_608.0;
    if !exact || count > limit.saturating_sub(*tests) as f64 {
        return false;
    }
    *tests += count as u64;
    let (columns, rows) = (i64::from(width), i64::from(height));
    for y in from.y as i64..=to.y as i64 {
        let row = y.rem_euclid(rows) * columns;
        for x in from.x as i64..=to.x as i64 {
            let index = row + x.rem_euclid(columns);
            visit(
                Vec2::new(x as f32 + 0.5, y as f32 + 0.5),
                usize::try_from(index).unwrap_or(usize::MAX),
            );
        }
    }
    true
}

/// Rounding room for the inside test, in barycentric weight: a texel center on a shared edge must
/// not fall between its two triangles.
const EDGE: f32 = -1e-5;

/// The stroke's weight for every texel of a `width` x `height` image that `meshes` are drawn with,
/// or `None` when the stroke would visit too many texels.
fn texel_cover(
    meshes: &[&CpuMesh],
    grid: &DabGrid<'_>,
    frame: &Frame,
    (width, height): (u32, u32),
) -> Option<Vec<f32>> {
    let size = Vec2::new(width as f32, height as f32);
    let triangles = || {
        meshes.iter().flat_map(|mesh| {
            mesh.indices
                .as_chunks::<3>()
                .0
                .iter()
                .filter_map(|&indices| Triangle::read(mesh, indices, frame, size))
        })
    };
    let weigh = |triangle: &Triangle, weights: [f32; 3]| {
        if let Some(view) = frame.facing
            && Triangle::at(&triangle.normal, weights).dot(-view) <= 0.0
        {
            return 0.0;
        }
        grid.cover(Triangle::at(&triangle.world, weights))
    };
    let mut cover = vec![0.0f32; width as usize * height as usize];
    // Texels outside every triangle so far: distance to the nearest one and its weight there.
    let mut gutter: HashMap<usize, (f32, f32)> = HashMap::new();
    let mut tests = 0u64;
    for triangle in triangles().filter(|triangle| triangle.near(grid)) {
        let Some((min, max)) = triangle.reached(grid) else {
            continue;
        };
        let bounds = (min - GUTTER, max + GUTTER);
        let done = each_texel(
            bounds,
            (width, height),
            &mut tests,
            MAX_TEXEL_TESTS,
            |at, index| {
                let weights = triangle.weights(at);
                if weights.iter().all(|&w| w >= EDGE) {
                    if let Some(texel) = cover.get_mut(index) {
                        *texel = texel.max(weigh(&triangle, weights));
                    }
                    return;
                }
                let (weights, distance) = triangle.nearest(at);
                if distance <= GUTTER {
                    let known = gutter
                        .get(&index)
                        .map_or(f32::INFINITY, |&(distance, _)| distance);
                    if distance < known {
                        gutter.insert(index, (distance, weigh(&triangle, weights)));
                    }
                }
            },
        );
        if !done {
            return None;
        }
    }
    // A border texel of one triangle that lies inside another, near the stroke or not, belongs to
    // the other. When the check would take too long the borders stay unpainted.
    gutter.retain(|_, (_, weight)| *weight > 0.0);
    if !gutter.is_empty() {
        let limit = tests.saturating_add(MAX_TEXEL_TESTS);
        for triangle in triangles() {
            let done = each_texel(
                triangle.bounds(),
                (width, height),
                &mut tests,
                limit,
                |at, index| {
                    if gutter.contains_key(&index) && triangle.weights(at).iter().all(|&w| w >= EDGE) {
                        gutter.remove(&index);
                    }
                },
            );
            if !done {
                gutter.clear();
            }
            if gutter.is_empty() {
                break;
            }
        }
    }
    for (index, (_, weight)) in gutter {
        if let Some(texel) = cover.get_mut(index) {
            *texel = weight;
        }
    }
    Some(cover)
}

/// Whether a dab reaches the bounds of any triangle of `mesh`.
fn reaches(mesh: &CpuMesh, grid: &DabGrid<'_>, frame: &Frame) -> bool {
    mesh.indices.as_chunks::<3>().0.iter().any(|triangle| {
        let corners = triangle.map(|i| {
            mesh.vertices
                .get(i as usize)
                .map(|v| frame.matrix.transform_point3(Vec3::from_array(v.position)))
        });
        matches!(corners, [Some(a), Some(b), Some(c)]
            if a.min(b).min(c).cmple(grid.max).all() && a.max(b).max(c).cmpge(grid.min).all())
    })
}

// ---------------------------------------------------------------------------------------------
// The method
// ---------------------------------------------------------------------------------------------

/// The stroke settings and the color it paints toward.
fn texture_settings(params: &Value) -> Result<(PaintSettings, [f32; 4]), RpcError> {
    let mut settings = settings_from(params)?;
    if params.get("channels").is_none_or(Value::is_null) {
        settings.channels = [true, true, true, false];
    }
    let target = match settings.mode {
        PaintMode::Color => settings.color,
        PaintMode::Erase => settings.erase_color.ok_or_else(|| {
            refused(
                "mesh_paint_bad_settings",
                "erasing a texture needs `erase_color`: the image does not keep what was under the paint",
                "pass erase_color, or undo the strokes",
            )
        })?,
        PaintMode::Weight { .. } => {
            return Err(refused(
                "mesh_paint_bad_settings",
                "weight painting works on vertices only",
                "mode color or erase",
            ));
        }
    };
    Ok((settings, target))
}

/// One painted image.
struct Painted {
    at: ImageAt,
    canvas: Canvas,
    texels: usize,
}

/// The glTF files with painted images inside, by path: original bytes and the edited document.
type Patches = BTreeMap<PathBuf, (Vec<u8>, GltfPatch)>;

/// The file edits of the painted images. Every new file is read back first: it must hold exactly
/// the painted texels, and a glTF must still load with the same geometry.
fn file_edits(
    root: &Path,
    library: &MeshLibrary,
    painted: &[Painted],
    originals: &BTreeMap<PathBuf, Vec<u8>>,
    patches: Patches,
) -> Result<Vec<FileEdit>, RpcError> {
    let failed = |path: &Path, err: &dyn std::fmt::Display| {
        refused(
            "mesh_paint_write_failed",
            format!(
                "{}: the painted file did not read back: {err}",
                project_relative(root, path)
            ),
            "the source was not changed",
        )
    };
    let mut files = Vec::new();
    for image in painted {
        let ImageAt::File(path) = &image.at else { continue };
        let after = image.canvas.png()?;
        let back = Canvas::decode(&after, "the painted image", false)?;
        if back.rgba != image.canvas.rgba {
            return Err(failed(path, &"its texels differ"));
        }
        files.push(FileEdit {
            full: path.clone(),
            rel: project_relative(root, path),
            before: originals.get(path).cloned().unwrap_or_default(),
            after,
        });
    }
    for (path, (before, mut patch)) in patches {
        let after = patch.encode().map_err(|err| failed(&path, &err))?;
        let mut written = GltfPatch::parse(&after).map_err(|err| failed(&path, &err))?;
        for image in painted {
            let ImageAt::Gltf {
                path: of,
                image: index,
            } = &image.at
            else {
                continue;
            };
            if *of != path {
                continue;
            }
            let bytes = written.image_bytes(*index).map_err(|err| failed(&path, &err))?;
            if Canvas::decode(&bytes, "the painted image", false)?.rgba != image.canvas.rgba {
                return Err(failed(&path, &"its texels differ"));
            }
        }
        let old = load_staged(&path, &before, library).map_err(|err| failed(&path, &err))?;
        let new = load_staged(&path, &after, library).map_err(|err| failed(&path, &err))?;
        let same = old.parts.len() == new.parts.len()
            && old
                .parts
                .iter()
                .zip(&new.parts)
                .all(|(a, b)| same_mesh(&a.mesh, &b.mesh));
        if !same {
            return Err(failed(&path, &"its geometry differs"));
        }
        files.push(FileEdit {
            rel: project_relative(root, &path),
            full: path,
            before,
            after,
        });
    }
    Ok(files)
}

/// Whether two meshes hold the same bits in every vertex and index.
fn same_mesh(a: &CpuMesh, b: &CpuMesh) -> bool {
    a.indices == b.indices
        && a.vertices.len() == b.vertices.len()
        && a.vertices
            .iter()
            .zip(&b.vertices)
            .all(|(a, b)| a.joints == b.joints && vertex_bits(a).eq(vertex_bits(b)))
}

/// The bits of a vertex's float attributes, in field order.
fn vertex_bits(vertex: &LabVertex) -> impl Iterator<Item = u32> + '_ {
    vertex
        .position
        .iter()
        .chain(&vertex.normal)
        .chain(&vertex.uv)
        .chain(&vertex.tangent)
        .chain(&vertex.color)
        .chain(&vertex.weights)
        .map(|value| value.to_bits())
}

/// `editor.mesh_paint_texture`.
fn mesh_paint_texture_method(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let _span = tracing::info_span!(target: "regia_editor", "mesh_paint_texture").entered();
    let (settings, target) = texture_settings(params)?;
    let owner = target_entity(world, params)?;
    refresh(world);
    let source = world
        .get::<MeshSource>(owner)
        .cloned()
        .ok_or_else(|| no_texture("the entity draws no model file, so there is no image to paint"))?;
    let project = project_root(world);
    let root = same_file(paint_root(world));
    let library = world
        .get_resource::<MeshLibrary>()
        .cloned()
        .ok_or_else(|| no_texture("the editor has no mesh library"))?;
    let model = library
        .model(project.as_deref(), &source.mesh)
        .map_err(no_texture)?;
    let images = part_images(world, owner, project.as_deref(), &source, &model);
    if images.iter().all(Result::is_err) {
        let reason = images.into_iter().find_map(Result::err);
        return Err(no_texture(
            reason.unwrap_or_else(|| "the model has no parts".into()),
        ));
    }
    let input = stroke_input(world, params, owner, &settings)?;
    let grid = DabGrid::new(&input.dabs);
    let facing = input.facing.filter(|_| !settings.backfaces);
    let frame = Frame::new(world_matrix(world, owner).unwrap_or(Mat4::IDENTITY), facing);

    // A stroke reaches an image through any part drawn with it.
    let mut reached: BTreeMap<ImageAt, bool> = BTreeMap::new();
    let mut skipped = Vec::new();
    let mut missed_reason = None;
    for (index, (image, part)) in images.iter().zip(&model.parts).enumerate() {
        let hit = reaches(&part.mesh, &grid, &frame);
        match image {
            Ok(at) => *reached.entry(at.clone()).or_default() |= hit,
            Err(reason) if hit => {
                missed_reason.get_or_insert_with(|| reason.clone());
                skipped.push(json!({ "part": index, "reason": reason }));
            }
            Err(_) => {}
        }
    }
    reached.retain(|_, hit| *hit);
    if let (true, Some(reason)) = (reached.is_empty(), missed_reason) {
        return Err(no_texture(reason));
    }

    let mut originals = BTreeMap::new();
    let mut patches = Patches::new();
    let mut painted = Vec::new();
    for at in reached.into_keys() {
        let path = match &at {
            ImageAt::File(path) | ImageAt::Gltf { path, .. } => path.clone(),
        };
        regia_agent::req_path::check_derived(&root, "entity", &path)?;
        let rel = project_relative(&root, &path);
        let read =
            |hint: &str| std::fs::read(&path).map_err(|err| unsupported(format!("{rel}: {err}"), hint));
        let mut canvas = match &at {
            ImageAt::File(_) => {
                let bytes = read("restore the image file the material names")?;
                let canvas = Canvas::decode(&bytes, &rel, false)?;
                originals.insert(path.clone(), bytes);
                canvas
            }
            ImageAt::Gltf { image, .. } => {
                let problem =
                    |err: String| unsupported(format!("{rel}: {err}"), "store the image as a .png file");
                if !patches.contains_key(&path) {
                    let bytes = read("restore the model file")?;
                    let patch = GltfPatch::parse(&bytes).map_err(problem)?;
                    patches.insert(path.clone(), (bytes, patch));
                }
                let bytes = patches
                    .get_mut(&path)
                    .ok_or_else(|| "the model is not open".to_string())
                    .and_then(|(_, patch)| patch.image_bytes(*image))
                    .map_err(problem)?;
                Canvas::decode(&bytes, &rel, true)?
            }
        };
        let meshes: Vec<&CpuMesh> = images
            .iter()
            .zip(&model.parts)
            .filter(|(image, _)| image.as_ref().is_ok_and(|image| *image == at))
            .map(|(_, part)| &*part.mesh)
            .collect();
        let cover =
            texel_cover(&meshes, &grid, &frame, (canvas.width, canvas.height)).ok_or_else(too_large)?;
        let texels = canvas.paint(&cover, &settings, target);
        if texels == 0 {
            continue;
        }
        if let ImageAt::Gltf { image, .. } = &at
            && let Some((_, patch)) = patches.get_mut(&path)
        {
            patch
                .set_image_png(*image, &canvas.png()?)
                .map_err(|err| unsupported(format!("{rel}: {err}"), "store the image as a .png file"))?;
        }
        painted.push(Painted { at, canvas, texels });
    }
    patches.retain(|path, _| {
        painted
            .iter()
            .any(|image| matches!(&image.at, ImageAt::Gltf { path: of, .. } if of == path))
    });
    let textures: Vec<Value> = painted
        .iter()
        .map(|image| {
            let (path, index) = match &image.at {
                ImageAt::File(path) => (path, None),
                ImageAt::Gltf { path, image } => (path, Some(*image)),
            };
            json!({
                "path": project_relative(&root, path),
                "image": index,
                "texels": image.texels,
                "width": image.canvas.width,
                "height": image.canvas.height,
            })
        })
        .collect();
    let changed = !painted.is_empty();
    if changed {
        let files = file_edits(&root, &library, &painted, &originals, patches)?;
        commit_files(world, PaintFilesCommand::new("Paint texture", owner, files, None))?;
    }
    Ok(json!({
        "entity": owner.to_bits(),
        "hits": input.hits,
        "misses": input.misses,
        "dabs": input.dabs.len(),
        "changed": changed,
        "textures": textures,
        "skipped": skipped,
        "undo_depth": undo_depth(world),
    }))
}

const fn param(name: &'static str, kind: &'static str, description: &'static str) -> ParamSchema {
    ParamSchema {
        name,
        kind,
        required: false,
        description,
    }
}

/// Parameters of `editor.mesh_paint_texture`.
const PARAMS: &[ParamSchema] = &[
    ENTITY_PARAM,
    param(
        "pixels",
        "array",
        "Ordered pane pixels [[x, y], ...] picked onto the mesh (front faces only unless backfaces). Pass this or points.",
    ),
    param(
        "points",
        "array",
        "Ordered world-space brush centers [[x, y, z], ...]. Pass this or pixels.",
    ),
    param(
        "pressures",
        "array",
        "Pen pressure 0..=1 per input point (default 1).",
    ),
    param(
        "direction",
        "array",
        "With points: the view direction [x, y, z] used to skip surfaces facing away.",
    ),
    param("mode", "string", "color (default) or erase (needs erase_color)."),
    param(
        "color",
        "array",
        "Paint color [r, g, b(, a)] linear 0..=1. Default white.",
    ),
    param("erase_color", "array", "Erase color [r, g, b(, a)] linear 0..=1."),
    param(
        "swap",
        "boolean",
        "Exchange the paint and erase colors for this stroke.",
    ),
    param(
        "channels",
        "string",
        "Channels the stroke writes, some of \"rgba\" (default rgb).",
    ),
    param("radius", "number", "Brush radius in meters (default 0.25)."),
    param("falloff", "string", "linear, smooth (default) or hard."),
    param(
        "spacing",
        "number",
        "Dab spacing in meters (default a quarter of the radius; 0 dabs only at the points).",
    ),
    param(
        "strength",
        "number",
        "How far one stroke moves a texel toward the target, 0..=1 (default 1).",
    ),
    param(
        "flow",
        "number",
        "How fast coverage builds per dab, 0..=1 (default 1).",
    ),
    param(
        "backfaces",
        "boolean",
        "Also paint faces turned away from the view (default false).",
    ),
    param(
        "view",
        "string",
        "With pixels: pane camera perspective (default), top, front or side.",
    ),
    param(
        "width",
        "number",
        "With pixels: pane width in pixels. Default 640.",
    ),
    param(
        "height",
        "number",
        "With pixels: pane height in pixels. Default 480.",
    ),
];

/// The texture paint method with its handler.
#[must_use]
pub fn methods() -> Vec<(MethodSchema, Handler)> {
    vec![(
        MethodSchema {
            name: "editor.mesh_paint_texture",
            tool: "editor_mesh_paint_texture",
            description: "Paint one brush stroke into the base color image a placed mesh is drawn with: the .png file its material names, or the image inside its .gltf/.glb. Everything that uses the image shows the stroke. One undo step; a stroke that changes no texel writes nothing",
            params: PARAMS,
            result: "{ entity, hits, misses, dabs, changed, textures: [{ path, image, texels, width, height }], skipped: [{ part, reason }], undo_depth }",
            mutating: true,
            permission: Permission::EditScene,
        },
        mesh_paint_texture_method as Handler,
    )]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mesh_brush::Falloff;

    /// A 1 m quad facing +Z whose texture coordinates span `u` and `v`.
    fn quad(u: [f32; 2], v: [f32; 2]) -> CpuMesh {
        let vertex = |x: usize, y: usize| {
            LabVertex::from_pos_normal_uv([x as f32, y as f32, 0.0], [0.0, 0.0, 1.0], [u[x], v[y]])
        };
        CpuMesh {
            vertices: vec![vertex(0, 0), vertex(1, 0), vertex(1, 1), vertex(0, 1)],
            indices: vec![0, 1, 2, 0, 2, 3],
        }
    }

    fn dab(at: [f32; 3], radius: f32) -> Dab {
        Dab {
            position: Vec3::from_array(at),
            radius,
            falloff: Falloff::Hard,
            strength: 1.0,
        }
    }

    fn cover(meshes: &[&CpuMesh], dabs: &[Dab], view: Option<Vec3>, size: u32) -> Vec<f32> {
        let frame = Frame::new(Mat4::IDENTITY, view);
        texel_cover(meshes, &DabGrid::new(dabs), &frame, (size, size)).expect("within the limit")
    }

    #[test]
    fn kib_vertex_paint_persistence_texels_take_the_weight_at_their_world_position() {
        let mesh = quad([0.0, 1.0], [0.0, 1.0]);
        let cover = cover(&[&mesh], &[dab([0.5, 0.5, 0.0], 0.2)], None, 64);
        for y in 0..64 {
            for x in 0..64 {
                let at = Vec2::new(x as f32 + 0.5, y as f32 + 0.5) / 64.0;
                let distance = at.distance(Vec2::splat(0.5));
                let painted = cover[y * 64 + x] > 0.0;
                if (distance - 0.2).abs() > 1e-3 {
                    assert_eq!(painted, distance < 0.2, "texel {x},{y}");
                }
            }
        }
    }

    #[test]
    fn kib_vertex_paint_persistence_surfaces_facing_away_keep_their_texels() {
        let mesh = quad([0.0, 1.0], [0.0, 1.0]);
        let dabs = [dab([0.5, 0.5, 0.0], 0.2)];
        assert!(
            cover(&[&mesh], &dabs, Some(Vec3::NEG_Z), 32)
                .iter()
                .any(|&c| c > 0.0)
        );
        assert!(
            cover(&[&mesh], &dabs, Some(Vec3::Z), 32)
                .iter()
                .all(|&c| c == 0.0)
        );
    }

    #[test]
    fn kib_vertex_paint_persistence_borders_are_painted_unless_another_triangle_owns_them() {
        // The quad fills the left half of the image; its right edge is a texture seam.
        let left = quad([0.0, 0.5], [0.0, 1.0]);
        let dabs = [dab([1.0, 0.5, 0.0], 0.3)];
        let alone = cover(&[&left], &dabs, None, 32);
        let row = 16 * 32;
        assert!(alone[row + 15] > 0.0, "inside the seam");
        assert!(
            alone[row + 16] > 0.0 && alone[row + 17] > 0.0,
            "two border texels"
        );
        assert_eq!(alone[row + 18], 0.0, "no farther");
        // A second island 10 m away owns the texels right of the seam.
        let mut right = quad([0.5, 1.0], [0.0, 1.0]);
        for vertex in &mut right.vertices {
            vertex.position[0] += 10.0;
        }
        let shared = cover(&[&left, &right], &dabs, None, 32);
        assert!(shared[row + 15] > 0.0);
        assert_eq!(shared[row + 16], 0.0, "the other island keeps its texel");
    }

    #[test]
    fn kib_vertex_paint_persistence_repeating_textures_wrap() {
        // Eight repeats across the quad, starting at negative coordinates.
        let mesh = quad([-4.0, 4.0], [-4.0, 4.0]);
        let one = cover(&[&mesh], &[dab([0.5625, 0.5625, 0.0], 0.02)], None, 16);
        // 0.5625 m is 0.5 repeats past the center: texel 8 of 16.
        assert!(one[8 * 16 + 8] > 0.0);
        assert_eq!(one[0], 0.0);
        // Only the texels under the brush count: a million repeats stay within the limit.
        let dense = quad([0.0, 4096.0], [0.0, 4096.0]);
        let grid = [dab([0.0, 0.0, 0.0], 1e-4)];
        assert!(cover(&[&dense], &grid, None, 1024).iter().any(|&c| c > 0.0));
        let frame = Frame::new(Mat4::IDENTITY, None);
        let wide = [dab([0.5, 0.5, 0.0], 1.0)];
        assert!(texel_cover(&[&dense], &DabGrid::new(&wide), &frame, (1024, 1024)).is_none());
    }

    #[test]
    fn kib_vertex_paint_persistence_unpainted_channels_and_texels_stay_exact() {
        let original: Vec<u8> = (0u8..=255).collect();
        let mut canvas = Canvas {
            width: 8,
            height: 8,
            rgba: original.clone(),
            alpha: true,
        };
        let settings = PaintSettings {
            channels: [true, false, false, false],
            ..PaintSettings::default()
        };
        let mut weights = vec![0.0; 64];
        weights[3] = 1.0;
        assert_eq!(canvas.paint(&weights, &settings, [1.0; 4]), 1);
        let mut expected = original;
        expected[12] = 255;
        assert_eq!(canvas.rgba, expected);
        let png = canvas.png().expect("encoded");
        assert_eq!(Canvas::decode(&png, "test", false).expect("decoded"), canvas);
        // Painting the same color again changes nothing.
        assert_eq!(canvas.paint(&weights, &settings, [1.0; 4]), 0);
    }

    #[test]
    fn kib_vertex_paint_persistence_images_that_would_lose_data_are_refused() {
        let code = |error: RpcError| error.data.expect("data")["code"].clone();
        let mut deep = Vec::new();
        image::codecs::png::PngEncoder::new(&mut deep)
            .write_image(&[0; 6], 1, 1, ExtendedColorType::Rgb16)
            .expect("16-bit fixture");
        for (bytes, what) in [(deep, "16-bit"), (b"no image".to_vec(), "not an image")] {
            let error = Canvas::decode(&bytes, "test.png", true).expect_err(what);
            assert_eq!(code(error), "mesh_paint_texture_unsupported", "{what}");
        }
        let mut jpeg = Vec::new();
        image::codecs::jpeg::JpegEncoder::new(&mut jpeg)
            .write_image(&[200; 3], 1, 1, ExtendedColorType::Rgb8)
            .expect("jpeg fixture");
        assert!(Canvas::decode(&jpeg, "embedded", true).is_ok());
        let error = Canvas::decode(&jpeg, "photo.jpg", false).expect_err("a JPEG file");
        assert_eq!(code(error), "mesh_paint_texture_unsupported");
    }
}
