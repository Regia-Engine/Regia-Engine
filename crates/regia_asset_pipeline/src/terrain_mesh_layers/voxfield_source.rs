// SPDX-License-Identifier: MPL-2.0
//! The `.voxfield` file of a canonical `Volume` layer (ADR-13978, `docs/design/voxfield-volume-source.md`): read,
//! decoded, checked against the layer's `iso` and `cell_m`, and sampled as the mesher's signed-distance field.

use regia_terrain::mesh_layer::volume::VolumeLayerError;
use regia_terrain::volume_mesh::SdfField;
use regia_voxel_core::{DIST_ONE, VolumeSpec, Voxel, VoxelCoord, VoxelField};
use regia_world_geom::cook::CookError;

use super::MeshLayersCookError;

/// Whether a layer's `sdf` names a voxel field file (the suffix is case-sensitive).
pub(super) fn names_voxfield(sdf: &str) -> bool {
    sdf.ends_with(".voxfield")
}

/// The one volume of a decoded `.voxfield`, ready to mesh.
pub(super) struct VoxfieldVolume {
    field: VoxelField,
    spec: VolumeSpec,
    /// The world box, metres: the volume's lowest and highest lattice points.
    pub(super) bounds: [[f32; 3]; 2],
    /// The field's hash, the source's identity in the cook's input hash.
    pub(super) fingerprint: [u8; 32],
}

impl VoxfieldVolume {
    /// Reads the file `path` of layer `layer`. The layer's surface must be the field's zero set (`iso` 0) on the
    /// field's own lattice (`cell_m` equal to the voxel edge), so every mesher node falls on a stored voxel.
    pub(super) fn read(
        layer: &str,
        path: &str,
        iso: f32,
        cell_m: f32,
        read_file: &dyn Fn(&str) -> Result<Vec<u8>, String>,
    ) -> Result<VoxfieldVolume, MeshLayersCookError> {
        let bytes = read_file(path).map_err(|reason| CookError::InputMissing {
            path: path.to_owned(),
            reason,
        })?;
        let field = VoxelField::decode(&bytes).map_err(|error| MeshLayersCookError::Voxfield {
            layer: layer.to_owned(),
            path: path.to_owned(),
            error,
        })?;
        let grid_err = |detail: String| MeshLayersCookError::Volume {
            layer: layer.to_owned(),
            error: VolumeLayerError::Grid(format!("`{path}`: {detail}")),
        };
        let &[spec] = field.volumes() else {
            return Err(grid_err(format!(
                "a layer takes a file with one volume, this one has {}",
                field.volumes().len()
            )));
        };
        if iso != 0.0 {
            return Err(grid_err(format!("iso must be 0 for a voxel field, not {iso}")));
        }
        // Exact: every allowed voxel edge is a power of two in metres.
        if f64::from(cell_m) * 1000.0 != f64::from(spec.voxel_mm) {
            return Err(grid_err(format!(
                "cell_m must be the file's voxel edge, {} m, not {cell_m}",
                f64::from(spec.voxel_mm) / 1000.0
            )));
        }
        let (lo, hi) = spec.box_mm();
        let fingerprint = field.field_hash();
        Ok(VoxfieldVolume {
            field,
            spec,
            bounds: [lo, hi].map(|corner| corner.map(|mm| (mm as f64 / 1000.0) as f32)),
            fingerprint,
        })
    }

    /// The trilinear interpolant (spec 122 § 10.1) at `p`, metres, and its gradient. Outside the box it is the value
    /// at the nearest box point, with no slope along the axes on which `p` is outside.
    fn evaluate(&self, p: [f32; 3]) -> (f64, [f64; 3]) {
        let voxel_mm = f64::from(self.spec.voxel_mm);
        let points = self.spec.points();
        let mut base = [0_u16; 3];
        let mut frac = [0.0_f64; 3];
        let mut outside = [false; 3];
        for a in 0..3 {
            let u = (f64::from(p[a]) * 1000.0 - f64::from(self.spec.origin_mm[a])) / voxel_mm;
            let last = f64::from(points[a] - 1);
            outside[a] = !(0.0..=last).contains(&u);
            let inside = u.clamp(0.0, last);
            // The last cell holds the upper face; a volume has at least 8 points per axis.
            let cell = inside.floor().min(last - 1.0);
            base[a] = cell as u16;
            frac[a] = inside - cell;
        }
        let weight = |a: usize, bit: usize| if bit == 1 { frac[a] } else { 1.0 - frac[a] };
        let mut value = 0.0;
        let mut gradient = [0.0_f64; 3];
        for corner in 0..8_usize {
            let bit = [corner & 1, (corner >> 1) & 1, (corner >> 2) & 1];
            let at = [0, 1, 2].map(|a| base[a] + bit[a] as u16);
            // The corner is inside the volume, so the fallback is never taken.
            let voxel = self
                .field
                .voxel(VoxelCoord {
                    volume: self.spec.id,
                    x: at[0],
                    y: at[1],
                    z: at[2],
                })
                .unwrap_or(Voxel::AIR);
            let dist = f64::from(voxel.dist) / f64::from(DIST_ONE);
            let w = [0, 1, 2].map(|a| weight(a, bit[a]));
            value += dist * w[0] * w[1] * w[2];
            for (a, g) in gradient.iter_mut().enumerate() {
                let sign = if bit[a] == 1 { 1.0 } else { -1.0 };
                *g += sign * dist * w[(a + 1) % 3] * w[(a + 2) % 3];
            }
        }
        for a in 0..3 {
            if outside[a] {
                gradient[a] = 0.0;
            }
        }
        (value * voxel_mm / 1000.0, gradient)
    }
}

impl SdfField for VoxfieldVolume {
    fn sample(&self, p: [f32; 3]) -> f32 {
        self.evaluate(p).0 as f32
    }

    /// Analytic: voxels per voxel is metres per metre.
    fn gradient(&self, p: [f32; 3]) -> [f32; 3] {
        self.evaluate(p).1.map(|g| g as f32)
    }
}
