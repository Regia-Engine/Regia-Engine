// SPDX-License-Identifier: MPL-2.0
//! Per-instance vertex paint on placed meshes.
//!
//! A [`MeshPaint`] on a placed entity holds one color layer per drawn mesh part, in part
//! order. Each layer stores a packed RGBA8 color per vertex of the part's mesh. The layer
//! replaces the mesh's own vertex colors on that instance only: the shared mesh asset is
//! untouched, so two placements of one mesh can carry different paint.
//!
//! Colors are linear, like [`LabVertex::color`]. Eight bits per channel keeps the saved
//! component at four bytes of color per vertex; a paint tool blends in floating point and
//! quantizes once per stroke, so repeated strokes do not accumulate rounding.
//!
//! Next to each color a layer stores where the vertex was: its position on a 16-bit grid over the
//! layer's bounds and its normal in 16 bits. A cook reorders and splits vertices, and a source
//! file can be exported again, so [`resolve_paint`] finds each vertex's color by that sample when
//! the mesh is no longer the one painted. A layer no part matches is stale: it stays in the
//! component and is not drawn.
//!
//! [`sync_runtime_mesh_paint`] draws the paint in every world with [`crate::RenderPlugin`]; the
//! editor runs the same sync over its own resolved parts.
//!
//! The saved component is the embedded format `mesh-paint` (`docs/formats/mesh-paint-v1.md`).

mod sync;
mod transfer;

pub(crate) use sync::mesh_paint_in_use;
pub use sync::{MeshPaintReport, PaintStatus, PaintedPart, sync_mesh_paint_with, sync_runtime_mesh_paint};
pub use transfer::{AppliedLayer, ResolvedPaint, resolve_paint};

use regia_app::prelude::*;
use regia_core::math::Vec3;
use regia_scene::spawn::ReflectFormatVersion;

use crate::lab_frame::LabVertex;
use crate::runtime::CpuMesh;

/// The current version of the embedded format `mesh-paint`.
pub const MESH_PAINT_FORMAT_VERSION: u32 = 1;

/// Per-instance vertex colors for every drawn part of a placed mesh.
///
/// # Example
///
/// ```
/// use regia_render::mesh_paint::{MeshPaint, MeshPaintPart, pack_rgba8};
///
/// let paint = MeshPaint::new(vec![MeshPaintPart::filled(3, pack_rgba8([1.0, 0.0, 0.0, 1.0]))]);
/// assert_eq!(paint.paint_bytes(), 12);
/// ```
#[derive(Component, Reflect, Clone, Debug, PartialEq)]
#[reflect(Component, Default, Clone, FormatVersion)]
pub struct MeshPaint {
    /// The format version ([`MESH_PAINT_FORMAT_VERSION`]); `0` is a component saved before the
    /// field existed. Paint from a newer engine is kept and not drawn.
    pub format_version: u32,
    /// One layer per drawn part, in the part order of the resolved model. Missing trailing
    /// layers leave those parts unpainted.
    pub parts: Vec<MeshPaintPart>,
}

impl regia_scene::spawn::FormatVersion for MeshPaint {
    const CURRENT: u32 = MESH_PAINT_FORMAT_VERSION;
}

impl Default for MeshPaint {
    fn default() -> Self {
        Self::new(Vec::new())
    }
}

/// The painted vertex colors of one mesh part.
#[derive(Reflect, Clone, Debug, Default, PartialEq)]
#[reflect(Default, Clone)]
pub struct MeshPaintPart {
    /// The vertex count of the mesh this layer was painted on.
    pub vertex_count: u32,
    /// One packed linear RGBA8 color per vertex ([`pack_rgba8`]). Empty leaves the part
    /// unpainted.
    pub colors: Vec<u32>,
    /// The smallest corner of the painted vertices' bounds, in the mesh's own space.
    pub bounds_min: [f32; 3],
    /// The largest corner of the painted vertices' bounds, in the mesh's own space.
    pub bounds_max: [f32; 3],
    /// One packed position and normal per vertex, written by [`Self::key_to`]. Empty in paint
    /// saved before format version 1: such a layer fits a mesh by vertex count alone.
    pub samples: Vec<u64>,
}

/// Paint this engine cannot read.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum MeshPaintError {
    /// The component's `format_version` is newer than the engine's.
    #[error("mesh paint format_version {found} is newer than this engine's {MESH_PAINT_FORMAT_VERSION}")]
    NewerVersion {
        /// The version found.
        found: u32,
    },
}

/// Which orientation the drawn meshes have, for paint on a mesh that looks the same after a half
/// turn about Y. A cook turns models by 180° about Y so they face -Z (`Forward::Convert`, the
/// default); the editor draws the source file as it is. Insert [`PaintFrame::Source`] in a game
/// that loads models without that turn.
#[derive(Resource, Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PaintFrame {
    /// Meshes are drawn as their source file stores them.
    Source,
    /// Meshes come from a cook that turned them to face -Z.
    #[default]
    Cooked,
}

/// The bounds of the mesh's finite positions (zero for none).
fn vertex_bounds(mesh: &CpuMesh) -> ([f32; 3], [f32; 3]) {
    let mut bounds: Option<(Vec3, Vec3)> = None;
    for vertex in &mesh.vertices {
        let at = Vec3::from_array(vertex.position);
        if at.is_finite() {
            bounds = Some(bounds.map_or((at, at), |(min, max)| (min.min(at), max.max(at))));
        }
    }
    let (min, max) = bounds.unwrap_or_default();
    // Adding zero turns -0.0 into 0.0, so equal bounds are saved as equal text.
    ((min + Vec3::ZERO).to_array(), (max + Vec3::ZERO).to_array())
}

/// A vertex as a sample: three 16-bit grid coordinates inside the bounds in the low 48 bits, then
/// the octahedral normal in two signed bytes.
fn sample_of(vertex: &LabVertex, min: [f32; 3], max: [f32; 3]) -> u64 {
    let mut packed = 0u64;
    for axis in 0..3 {
        let extent = max[axis] - min[axis];
        let at = if extent > 0.0 {
            ((vertex.position[axis] - min[axis]) / extent).clamp(0.0, 1.0)
        } else {
            0.0
        };
        // A NaN casts to zero.
        packed |= u64::from((at * 65535.0).round() as u16) << (axis * 16);
    }
    // Octahedral mapping (Cigolle et al. 2014, "Survey of Efficient Representations for
    // Independent Unit Vectors").
    let normal = Vec3::from_array(vertex.normal);
    let length = normal.abs().element_sum();
    let (mut u, mut v) = if length.is_finite() && length > 0.0 {
        (normal.x / length, normal.y / length)
    } else {
        (0.0, 0.0)
    };
    if normal.z < 0.0 {
        (u, v) = ((1.0 - v.abs()).copysign(u), (1.0 - u.abs()).copysign(v));
    }
    let byte = |value: f32| u64::from((value.clamp(-1.0, 1.0) * 127.0).round() as i8 as u8);
    packed | byte(u) << 48 | byte(v) << 56
}

/// The unit normal of a sample.
fn sample_normal(sample: u64) -> Vec3 {
    let byte = |shift: u32| f32::from((sample >> shift) as u8 as i8) / 127.0;
    let (u, v) = (byte(48), byte(56));
    let z = 1.0 - u.abs() - v.abs();
    let fold = (-z).max(0.0);
    Vec3::new(u - fold.copysign(u), v - fold.copysign(v), z).normalize_or_zero()
}

impl MeshPaintPart {
    /// A layer of `vertex_count` vertices all set to `color` (packed), without samples: it fits
    /// any mesh with that many vertices until [`Self::key_to`] ties it to one.
    #[must_use]
    pub fn filled(vertex_count: u32, color: u32) -> Self {
        Self {
            vertex_count,
            colors: vec![color; vertex_count as usize],
            ..Self::default()
        }
    }

    /// A layer of `colors` (packed) for the vertices of `mesh`, with their samples.
    #[must_use]
    pub fn painted(mesh: &CpuMesh, colors: Vec<u32>) -> Self {
        let mut layer = Self {
            vertex_count: u32::try_from(colors.len()).unwrap_or(u32::MAX),
            colors,
            ..Self::default()
        };
        layer.key_to(mesh);
        layer
    }

    /// A layer holding the mesh's own vertex colors, quantized: the starting point of a paint
    /// stroke on an unpainted part.
    #[must_use]
    pub fn from_mesh(mesh: &CpuMesh) -> Self {
        Self::painted(mesh, mesh.vertices.iter().map(|v| pack_rgba8(v.color)).collect())
    }

    /// Stores where the vertices of `mesh` are, so the layer finds them again in a cooked or
    /// re-exported mesh. Returns `false`, changing nothing, when the layer has no color for every
    /// vertex of `mesh`.
    pub fn key_to(&mut self, mesh: &CpuMesh) -> bool {
        if self.colors.is_empty()
            || self.colors.len() != self.vertex_count as usize
            || self.colors.len() != mesh.vertices.len()
        {
            return false;
        }
        let (min, max) = vertex_bounds(mesh);
        (self.bounds_min, self.bounds_max) = (min, max);
        self.samples = mesh
            .vertices
            .iter()
            .map(|vertex| sample_of(vertex, min, max))
            .collect();
        true
    }

    /// Whether the layer stores where its vertices are ([`Self::key_to`]).
    #[must_use]
    pub fn is_keyed(&self) -> bool {
        !self.samples.is_empty()
    }

    /// Whether the counts agree and the bounds are finite and ordered. A layer that is not
    /// consistent is never drawn.
    #[must_use]
    pub fn is_consistent(&self) -> bool {
        self.colors.len() == self.vertex_count as usize
            && (self.samples.is_empty() || self.samples.len() == self.colors.len())
            && self
                .bounds_min
                .iter()
                .zip(&self.bounds_max)
                .all(|(min, max)| min.is_finite() && max.is_finite() && min <= max)
    }

    /// The stored position of vertex `index`.
    fn sample_position(&self, index: usize) -> Vec3 {
        let sample = self.samples[index];
        Vec3::from_array(std::array::from_fn(|axis| {
            let at = f32::from((sample >> (axis * 16)) as u16) / 65535.0;
            self.bounds_min[axis] + at * (self.bounds_max[axis] - self.bounds_min[axis])
        }))
    }

    /// Whether `mesh` is the mesh this layer was painted on, so color `i` belongs to vertex `i`:
    /// the counts agree and, in a layer with samples, every vertex has its sample's position and
    /// normal. A mesh that does not fit may still match by position ([`resolve_paint`]).
    #[must_use]
    pub fn fits(&self, mesh: &CpuMesh) -> bool {
        if self.colors.is_empty() || !self.is_consistent() || self.colors.len() != mesh.vertices.len() {
            return false;
        }
        !self.is_keyed()
            || (vertex_bounds(mesh) == (self.bounds_min, self.bounds_max)
                && mesh
                    .vertices
                    .iter()
                    .zip(&self.samples)
                    .all(|(vertex, &sample)| sample_of(vertex, self.bounds_min, self.bounds_max) == sample))
    }

    /// Whether the layer has colors but `mesh` is not the mesh they were painted on.
    #[must_use]
    pub fn is_stale(&self, mesh: &CpuMesh) -> bool {
        !self.colors.is_empty() && !self.fits(mesh)
    }
}

impl MeshPaint {
    /// Paint of the current format version.
    #[must_use]
    pub fn new(parts: Vec<MeshPaintPart>) -> Self {
        Self {
            format_version: MESH_PAINT_FORMAT_VERSION,
            parts,
        }
    }

    /// Brings data written by an older engine up to [`MESH_PAINT_FORMAT_VERSION`]: `0` (no
    /// `format_version` and no samples) becomes 1. Its layers keep fitting by vertex count until
    /// the editor resolves the mesh and stores the samples.
    ///
    /// # Errors
    /// [`MeshPaintError::NewerVersion`] for data from a newer engine.
    pub fn migrate(mut self) -> Result<Self, MeshPaintError> {
        match self.format_version {
            0 => {
                self.format_version = MESH_PAINT_FORMAT_VERSION;
                Ok(self)
            }
            MESH_PAINT_FORMAT_VERSION => Ok(self),
            found => Err(MeshPaintError::NewerVersion { found }),
        }
    }

    /// Whether this engine can read the paint (it is not newer than the engine's format).
    #[must_use]
    pub fn is_supported(&self) -> bool {
        self.format_version <= MESH_PAINT_FORMAT_VERSION
    }

    /// Bytes of vertex colors: four per painted vertex.
    #[must_use]
    pub fn paint_bytes(&self) -> usize {
        self.parts
            .iter()
            .map(|part| part.colors.len() * std::mem::size_of::<u32>())
            .sum()
    }

    /// Indices of the layers that hold colors.
    fn painted_layers(&self) -> impl Iterator<Item = usize> + '_ {
        self.parts
            .iter()
            .enumerate()
            .filter(|(_, layer)| !layer.colors.is_empty())
            .map(|(index, _)| index)
    }
}

/// The `from` versions of the `mesh-paint` migration steps (`0`: no `format_version`).
#[must_use]
pub fn mesh_paint_migration_sources() -> Vec<u32> {
    vec![0]
}

/// The serialized shape of [`MeshPaint`] for `cargo xtask check-formats` (entry `mesh-paint`):
/// every reflected field (name and type), in declaration order.
#[must_use]
pub fn mesh_paint_schema_fingerprint() -> String {
    use regia_ecs::reflect::Typed;
    let mut out = String::new();
    crate::post_volumes::struct_fields(&mut out, "MeshPaint", MeshPaint::type_info());
    crate::post_volumes::struct_fields(&mut out, "MeshPaintPart", MeshPaintPart::type_info());
    out
}

/// Registers the reflected types a scene file needs ([`MeshPaint`]); `RenderPlugin` does the same.
pub fn register_mesh_paint_types(registry: &mut regia_ecs::reflect::TypeRegistry) {
    registry.register::<MeshPaint>();
}

/// Packs a linear color into RGBA8 (red in the low byte). Channels are clamped to `0..=1`;
/// non-finite channels become zero.
#[must_use]
pub fn pack_rgba8(color: [f32; 4]) -> u32 {
    color.iter().enumerate().fold(0u32, |packed, (channel, value)| {
        let value = if value.is_finite() {
            value.clamp(0.0, 1.0)
        } else {
            0.0
        };
        packed | (((value * 255.0).round() as u32) << (channel * 8))
    })
}

/// Unpacks an RGBA8 color written by [`pack_rgba8`].
#[must_use]
pub fn unpack_rgba8(packed: u32) -> [f32; 4] {
    std::array::from_fn(|channel| ((packed >> (channel * 8)) & 0xFF) as f32 / 255.0)
}

/// A copy of `base` with the layer's colors in place of its vertex colors, or `None` when `base`
/// is not the mesh the layer was painted on ([`MeshPaintPart::fits`]).
#[must_use]
pub fn apply_paint(base: &CpuMesh, layer: &MeshPaintPart) -> Option<CpuMesh> {
    layer.fits(base).then(|| with_colors(base, &layer.colors))
}

/// A copy of `base` with `colors` (packed, one per vertex) in place of its vertex colors.
#[must_use]
pub fn with_colors(base: &CpuMesh, colors: &[u32]) -> CpuMesh {
    let mut vertices = base.vertices.clone();
    for (vertex, &color) in vertices.iter_mut().zip(colors) {
        vertex.color = unpack_rgba8(color);
    }
    CpuMesh {
        vertices,
        indices: base.indices.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn triangle() -> CpuMesh {
        let vertex = |x: f32| LabVertex::from_pos_normal_uv([x, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0]);
        CpuMesh {
            vertices: vec![vertex(0.0), vertex(1.0), vertex(2.0)],
            indices: vec![0, 1, 2],
        }
    }

    #[test]
    fn wld05_packed_colors_round_trip_and_clamp() {
        let color = [1.0, 0.5, 0.0, 0.25];
        let back = unpack_rgba8(pack_rgba8(color));
        for (a, b) in color.iter().zip(back) {
            assert!((a - b).abs() <= 0.5 / 255.0 + 1e-6, "{a} vs {b}");
        }
        assert_eq!(pack_rgba8([2.0, -1.0, f32::NAN, 1.0]), 0xFF00_00FF);
    }

    #[test]
    fn wld05_paint_applies_per_instance_and_ignores_stale_layers() {
        let base = triangle();
        let red = pack_rgba8([1.0, 0.0, 0.0, 1.0]);
        let layer = MeshPaintPart::filled(3, red);
        let painted = apply_paint(&base, &layer).expect("layer fits");
        assert!(painted.vertices.iter().all(|v| v.color == [1.0, 0.0, 0.0, 1.0]));
        assert_eq!(painted.vertices[2].position, base.vertices[2].position);
        assert_eq!(
            base.vertices[0].color, [1.0; 4],
            "the shared mesh keeps its colors"
        );
        let stale = MeshPaintPart::filled(4, red);
        assert!(stale.is_stale(&base));
        assert!(apply_paint(&base, &stale).is_none());
        assert!(apply_paint(&base, &MeshPaintPart::default()).is_none());
        assert_eq!(MeshPaintPart::from_mesh(&base).colors, vec![u32::MAX; 3]);
    }

    /// A 5x5 grid of vertices in the XY plane facing +Z, every vertex at its own position. `order`
    /// maps the written slot to the grid index, so the same surface can be written in another
    /// vertex order.
    fn grid(order: impl Fn(usize) -> usize) -> CpuMesh {
        let slots: Vec<usize> = (0..25).map(order).collect();
        let slot_of = |index: usize| slots.iter().position(|&at| at == index).expect("a permutation") as u32;
        let mut indices = Vec::new();
        for y in 0..4 {
            for x in 0..4 {
                let at = y * 5 + x;
                for index in [at, at + 1, at + 6, at, at + 6, at + 5] {
                    indices.push(slot_of(index));
                }
            }
        }
        CpuMesh {
            vertices: slots
                .iter()
                .map(|&at| {
                    let (x, y) = ((at % 5) as f32 * 0.25, (at / 5) as f32 * 0.25);
                    LabVertex::from_pos_normal_uv([x, y, 0.0], [0.0, 0.0, 1.0], [x, y])
                })
                .collect(),
            indices,
        }
    }

    /// The color the test paint gives a grid position: a different one for every vertex.
    fn grid_color(position: [f32; 3]) -> [f32; 4] {
        unpack_rgba8(pack_rgba8([position[0], position[1], 0.0, 1.0]))
    }

    /// [`grid_color`] painted onto every vertex of `mesh`.
    fn grid_paint(mesh: &CpuMesh) -> MeshPaintPart {
        let mut layer = MeshPaintPart::from_mesh(mesh);
        for (color, vertex) in layer.colors.iter_mut().zip(&mesh.vertices) {
            *color = pack_rgba8(grid_color(vertex.position));
        }
        layer
    }

    fn paint_of(parts: Vec<MeshPaintPart>) -> MeshPaint {
        MeshPaint::new(parts)
    }

    fn runtime_app() -> App {
        let mut app = App::new();
        app.add_plugins(MinimalPlugins)
            .add_plugins(crate::RenderPlugin { headless: true });
        app
    }

    fn renderer(mesh: &std::sync::Arc<CpuMesh>) -> crate::MeshRenderer {
        crate::MeshRenderer::new(
            std::sync::Arc::clone(mesh),
            std::sync::Arc::new(crate::LabMaterial::default()),
        )
    }

    fn placed(
        mesh: &std::sync::Arc<CpuMesh>,
    ) -> (
        regia_scene::Transform,
        regia_scene::GlobalTransform,
        crate::MeshRenderer,
    ) {
        (
            regia_scene::Transform::default(),
            regia_scene::GlobalTransform::default(),
            renderer(mesh),
        )
    }

    fn drawn(app: &App, entity: Entity) -> std::sync::Arc<CpuMesh> {
        std::sync::Arc::clone(
            &app.world()
                .get::<crate::MeshRenderer>(entity)
                .expect("renderer")
                .mesh,
        )
    }

    #[test]
    fn kib_vertex_paint_persistence_runtime_draws_and_restores_the_paint() {
        let mut app = runtime_app();
        let shared = std::sync::Arc::new(grid(|i| i));
        let painted = app
            .world_mut()
            .spawn((placed(&shared), paint_of(vec![grid_paint(&shared)])))
            .id();
        let plain = app.world_mut().spawn(placed(&shared)).id();
        app.update();
        let frame = app.world().resource::<crate::ExtractedFrame>();
        assert_eq!(frame.meshes.len(), 2);
        let extracted = frame
            .meshes
            .iter()
            .filter(|mesh| {
                mesh.mesh
                    .vertices
                    .iter()
                    .all(|v| v.color == grid_color(v.position))
            })
            .count();
        assert_eq!(extracted, 1, "the painted instance is extracted with its paint");
        assert!(
            std::sync::Arc::ptr_eq(&drawn(&app, plain), &shared),
            "the other instance keeps the shared mesh"
        );
        let first = drawn(&app, painted);
        app.update();
        assert!(
            std::sync::Arc::ptr_eq(&drawn(&app, painted), &first),
            "an unchanged paint is not applied again"
        );
        app.world_mut().entity_mut(painted).remove::<MeshPaint>();
        app.update();
        assert!(
            std::sync::Arc::ptr_eq(&drawn(&app, painted), &shared),
            "removing the paint draws the shared mesh again"
        );
    }

    #[test]
    fn kib_vertex_paint_persistence_runtime_paints_every_model_part() {
        let mut app = runtime_app();
        let (front, back) = (std::sync::Arc::new(grid(|i| i)), std::sync::Arc::new(triangle()));
        let blue = pack_rgba8([0.0, 0.0, 1.0, 1.0]);
        let owner = app
            .world_mut()
            .spawn((
                placed(&front),
                paint_of(vec![grid_paint(&front), MeshPaintPart::filled(3, blue)]),
            ))
            .id();
        let part = app
            .world_mut()
            .spawn((placed(&back), crate::lightmap::MeshPartOf { owner, part: 1 }))
            .id();
        app.update();
        let first = drawn(&app, owner);
        assert!(first.vertices.iter().all(|v| v.color == grid_color(v.position)));
        assert!(
            drawn(&app, part)
                .vertices
                .iter()
                .all(|v| v.color == [0.0, 0.0, 1.0, 1.0]),
            "part 1 draws layer 1 of its owner"
        );
    }

    #[test]
    fn kib_vertex_paint_persistence_runtime_follows_a_replaced_source() {
        let mut app = runtime_app();
        let first = std::sync::Arc::new(grid(|i| i));
        let entity = app
            .world_mut()
            .spawn((placed(&first), paint_of(vec![grid_paint(&first)])))
            .id();
        app.update();
        // The same surface exported again with another vertex order, then without its last row.
        let reordered = std::sync::Arc::new(grid(|i| (i * 7 + 3) % 25));
        app.world_mut()
            .get_mut::<crate::MeshRenderer>(entity)
            .expect("renderer")
            .mesh = reordered;
        app.update();
        let now = drawn(&app, entity);
        for vertex in &now.vertices {
            assert_eq!(
                vertex.color,
                grid_color(vertex.position),
                "at {:?}",
                vertex.position
            );
        }
        let mut cut = grid(|i| i);
        cut.vertices.truncate(20);
        cut.indices.retain(|&index| index < 20);
        cut.indices.truncate(3 * 4 * 2 * 3);
        app.world_mut()
            .get_mut::<crate::MeshRenderer>(entity)
            .expect("renderer")
            .mesh = std::sync::Arc::new(cut);
        app.update();
        let now = drawn(&app, entity);
        assert_eq!(now.vertices.len(), 20);
        for vertex in &now.vertices {
            assert_eq!(
                vertex.color,
                grid_color(vertex.position),
                "at {:?}",
                vertex.position
            );
        }
    }

    #[test]
    fn kib_vertex_paint_persistence_frame_decides_for_a_symmetric_mesh() {
        // Centered on the Y axis, the grid coincides with its own half turn.
        let centered = |order: fn(usize) -> usize| {
            let mut mesh = grid(order);
            for vertex in &mut mesh.vertices {
                vertex.position[0] -= 0.5;
            }
            mesh
        };
        let color = |x: f32, y: f32| grid_color([x + 0.5, y, 0.0]);
        let source = centered(|i| i);
        let mut layer = MeshPaintPart::from_mesh(&source);
        for (packed, vertex) in layer.colors.iter_mut().zip(&source.vertices) {
            *packed = pack_rgba8(color(vertex.position[0], vertex.position[1]));
        }
        let paint = paint_of(vec![layer]);
        let other = centered(|i| (i * 7 + 3) % 25);
        for (frame, side) in [(PaintFrame::Cooked, -1.0), (PaintFrame::Source, 1.0)] {
            let resolved = resolve_paint(&paint, &[(0, &other)], frame);
            assert!(resolved.stale.is_empty());
            let applied = resolved.parts[0].as_ref().expect("the grid matches");
            assert!(applied.moved);
            for (packed, vertex) in applied.colors.iter().zip(&other.vertices) {
                let [x, y, _] = vertex.position;
                assert_eq!(unpack_rgba8(*packed), color(side * x, y), "{frame:?} at {x},{y}");
            }
        }
    }

    #[test]
    fn kib_vertex_paint_persistence_unmatched_paint_is_kept_and_reported() {
        let mut app = runtime_app();
        let painted = grid(|i| i);
        // Another surface with the same vertex count: a count match alone must not paint it.
        let mut far = grid(|i| i);
        for (at, vertex) in far.vertices.iter_mut().enumerate() {
            vertex.position = [10.0 + at as f32 * 0.37, 5.0, 3.0];
        }
        let far = std::sync::Arc::new(far);
        let paint = paint_of(vec![grid_paint(&painted)]);
        let entity = app.world_mut().spawn((placed(&far), paint.clone())).id();
        app.update();
        assert!(std::sync::Arc::ptr_eq(&drawn(&app, entity), &far));
        assert_eq!(app.world().get::<MeshPaint>(entity), Some(&paint));
        let status = app.world().resource::<MeshPaintReport>().owners[&entity].clone();
        assert_eq!((status.exact, status.moved, status.stale), (0, 0, vec![0]));
        // The painted mesh comes back: so does its paint.
        app.world_mut()
            .get_mut::<crate::MeshRenderer>(entity)
            .expect("renderer")
            .mesh = std::sync::Arc::new(painted);
        app.update();
        let now = drawn(&app, entity);
        assert!(now.vertices.iter().all(|v| v.color == grid_color(v.position)));
        let status = app.world().resource::<MeshPaintReport>().owners[&entity].clone();
        assert_eq!((status.exact, status.moved, status.stale), (1, 0, vec![]));
    }

    #[test]
    fn kib_vertex_paint_persistence_newer_paint_is_kept_and_not_drawn() {
        let mut app = runtime_app();
        let shared = std::sync::Arc::new(grid(|i| i));
        let mut paint = paint_of(vec![grid_paint(&shared)]);
        paint.format_version = MESH_PAINT_FORMAT_VERSION + 1;
        assert_eq!(
            paint.clone().migrate(),
            Err(MeshPaintError::NewerVersion {
                found: MESH_PAINT_FORMAT_VERSION + 1
            })
        );
        let entity = app.world_mut().spawn((placed(&shared), paint.clone())).id();
        app.update();
        assert!(std::sync::Arc::ptr_eq(&drawn(&app, entity), &shared));
        assert_eq!(app.world().get::<MeshPaint>(entity), Some(&paint));
    }

    #[test]
    fn kib_vertex_paint_persistence_levels_can_store_the_paint() {
        use regia_ecs::reflect::{AppTypeRegistry, ReflectComponent};
        let mut app = App::new();
        crate::runtime::register_render_types(&mut app);
        let registry = app.world().resource::<AppTypeRegistry>().read();
        let registration = registry
            .get_with_type_path("regia_render::mesh_paint::MeshPaint")
            .expect("a game world decodes the saved paint");
        assert!(registration.data::<ReflectComponent>().is_some());
        assert!(registration.data::<ReflectDefault>().is_some());
    }
}
