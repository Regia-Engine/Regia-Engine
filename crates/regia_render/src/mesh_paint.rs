// SPDX-License-Identifier: MPL-2.0
//! Per-instance vertex paint on placed meshes.
//!
//! A [`MeshPaint`] on a placed entity holds one color layer per drawn mesh part, in part
//! order. Each layer stores a packed RGBA8 color per vertex of the part's mesh. The layer
//! replaces the mesh's own vertex colors on that instance only: the shared mesh asset is
//! untouched, so two placements of one mesh can carry different paint. A layer whose vertex
//! count no longer matches its mesh (the asset was re-exported with a different topology) is
//! stale and is ignored rather than applied to the wrong vertices.
//!
//! Colors are linear, like [`LabVertex::color`]. Eight bits per channel keeps the saved
//! component at four bytes per vertex; a paint tool blends in floating point and quantizes
//! once per stroke, so repeated strokes do not accumulate rounding.

use regia_app::prelude::*;

use crate::lab_frame::LabVertex;
use crate::runtime::CpuMesh;

/// Per-instance vertex colors for every drawn part of a placed mesh.
///
/// # Example
///
/// ```
/// use regia_render::mesh_paint::{MeshPaint, MeshPaintPart, pack_rgba8};
///
/// let paint = MeshPaint {
///     parts: vec![MeshPaintPart::filled(3, pack_rgba8([1.0, 0.0, 0.0, 1.0]))],
/// };
/// assert_eq!(paint.paint_bytes(), 12);
/// ```
#[derive(Component, Reflect, Clone, Debug, Default, PartialEq, Eq)]
#[reflect(Component, Default, Clone)]
pub struct MeshPaint {
    /// One layer per drawn part, in the part order of the resolved model. Missing trailing
    /// layers leave those parts unpainted.
    pub parts: Vec<MeshPaintPart>,
}

/// The painted vertex colors of one mesh part.
#[derive(Reflect, Clone, Debug, Default, PartialEq, Eq)]
#[reflect(Default, Clone)]
pub struct MeshPaintPart {
    /// The vertex count of the mesh this layer was painted on. A mesh with another count makes
    /// the layer stale.
    pub vertex_count: u32,
    /// One packed linear RGBA8 color per vertex ([`pack_rgba8`]). Empty leaves the part
    /// unpainted.
    pub colors: Vec<u32>,
}

impl MeshPaintPart {
    /// A layer of `vertex_count` vertices all set to `color` (packed).
    #[must_use]
    pub fn filled(vertex_count: u32, color: u32) -> Self {
        Self {
            vertex_count,
            colors: vec![color; vertex_count as usize],
        }
    }

    /// A layer holding the mesh's own vertex colors, quantized: the starting point of a paint
    /// stroke on an unpainted part.
    #[must_use]
    pub fn from_mesh(mesh: &CpuMesh) -> Self {
        Self {
            vertex_count: u32::try_from(mesh.vertices.len()).unwrap_or(u32::MAX),
            colors: mesh.vertices.iter().map(|v| pack_rgba8(v.color)).collect(),
        }
    }

    /// Whether the layer carries colors for `mesh` (counts agree and the layer is not empty).
    #[must_use]
    pub fn fits(&self, mesh: &CpuMesh) -> bool {
        !self.colors.is_empty()
            && self.colors.len() == self.vertex_count as usize
            && self.colors.len() == mesh.vertices.len()
    }

    /// Whether the layer has colors but they no longer match `mesh`.
    #[must_use]
    pub fn is_stale(&self, mesh: &CpuMesh) -> bool {
        !self.colors.is_empty() && !self.fits(mesh)
    }
}

impl MeshPaint {
    /// Bytes of saved paint: four per stored vertex color.
    #[must_use]
    pub fn paint_bytes(&self) -> usize {
        self.parts
            .iter()
            .map(|part| part.colors.len() * std::mem::size_of::<u32>())
            .sum()
    }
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

/// A copy of `base` with the layer's colors in place of its vertex colors, or `None` when the
/// layer does not fit the mesh (empty or stale).
#[must_use]
pub fn apply_paint(base: &CpuMesh, layer: &MeshPaintPart) -> Option<CpuMesh> {
    if !layer.fits(base) {
        return None;
    }
    let vertices = base
        .vertices
        .iter()
        .zip(&layer.colors)
        .map(|(vertex, &color)| LabVertex {
            color: unpack_rgba8(color),
            ..*vertex
        })
        .collect();
    Some(CpuMesh {
        vertices,
        indices: base.indices.clone(),
    })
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
}
