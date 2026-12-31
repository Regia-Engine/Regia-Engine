// SPDX-License-Identifier: MIT-0
//! Pale sand beach sloping into sea water, with a swash strip, a rocky headland, loose pebbles
//! and driftwood (ADR-16534).
//!
//! The shot binary writes one PNG from [`CAMERA_EYE`] looking at [`CAMERA_TARGET`]. Sea density
//! is [`SEA_DENSITY`] (1025 kg/m³).

pub mod shallow;
pub mod tide;

use regia_render::{LabMaterial, LabVertex};
use regia_terrain::water_body::{AnalyticBed, RIM_EDGE_NEG_Z, SwashConfig};
use regia_terrain::{Swell, WaterBody, WaterLook};

/// Sea-water density, kg/m³.
pub const SEA_DENSITY: f32 = 1025.0;

/// Pale sand albedo.
pub const SAND_COLOR: [f32; 4] = [0.76, 0.70, 0.58, 1.0];

/// Dark rock on the headland.
pub const ROCK_COLOR: [f32; 4] = [0.32, 0.30, 0.27, 1.0];

/// Pebble albedo.
pub const PEBBLE_COLOR: [f32; 4] = [0.45, 0.42, 0.38, 1.0];

/// Driftwood albedo.
pub const WOOD_COLOR: [f32; 4] = [0.42, 0.32, 0.22, 1.0];

/// Eye of the 50 m lab pose, meters.
pub const CAMERA_EYE: [f32; 3] = [-35.0, 11.5, -34.0];

/// Look target of the 50 m lab pose, meters.
pub const CAMERA_TARGET: [f32; 3] = [0.0, 0.2, 1.0];

/// Swash steps warmed before the shot (1/60 s each).
pub const WARMUP_STEPS: u32 = 180;

/// Still-water level, meters.
pub const SEA_LEVEL: f32 = 0.0;

const IDENTITY: [[f32; 4]; 4] = [
    [1.0, 0.0, 0.0, 0.0],
    [0.0, 1.0, 0.0, 0.0],
    [0.0, 0.0, 1.0, 0.0],
    [0.0, 0.0, 0.0, 1.0],
];

/// Distance from [`CAMERA_EYE`] to [`CAMERA_TARGET`], meters.
#[must_use]
pub fn camera_distance_m() -> f32 {
    let d = [
        CAMERA_EYE[0] - CAMERA_TARGET[0],
        CAMERA_EYE[1] - CAMERA_TARGET[1],
        CAMERA_EYE[2] - CAMERA_TARGET[2],
    ];
    (d[0] * d[0] + d[1] * d[1] + d[2] * d[2]).sqrt()
}

/// Gentle 9% sand slope. The shoreline sits near z = 0.
#[must_use]
pub fn beach_bed(x: f32, z: f32) -> f32 {
    let cusp = 0.16 * (x * 0.09).sin() + 0.08 * (x * 0.21 + 0.7).cos();
    let shelf = if z < -18.0 {
        -1.62 + 0.03 * (z + 18.0)
    } else {
        0.09 * z
    };
    shelf + cusp * (1.0 - (z.abs() / 22.0).clamp(0.0, 1.0))
}

/// Swash strip on the beach, open toward the sea.
#[must_use]
pub fn beach_swash() -> SwashConfig {
    SwashConfig {
        origin: [0.0, 0.0],
        strip_size: [48.0, 18.0],
        cell_size: 0.5,
        sea_level: SEA_LEVEL,
        rim_width: 6.0,
        rim_edges: RIM_EDGE_NEG_Z,
        wave_amplitude: 0.42,
        wave_period: 6.0,
        wave_dir: [0.0, 1.0],
        foam_gain: 1.35,
        foam_life: 6.0,
        wet_dry_seconds: 240.0,
        ..SwashConfig::default()
    }
}

/// Analytic bed shared by the swash strip and the shot.
#[must_use]
pub fn beach_bed_source() -> AnalyticBed<fn(f32, f32) -> f32> {
    AnalyticBed::new(beach_bed)
}

/// Sea water at [`SEA_DENSITY`], sloping visual absorption over the sand.
#[must_use]
pub fn beach_sea() -> WaterBody {
    let mut look = WaterLook::ocean();
    look.absorption = [0.38, 0.06, 0.035];
    look.scattering = 0.10;
    look.scatter_color = [0.08, 0.34, 0.40];
    look.wet_darkening = 0.55;
    let mut sea = WaterBody::plane([0.0, SEA_LEVEL, -80.0], [220.0, 120.0], look);
    sea.swell = Some(Swell::open_sea([0.0, 1.0], 0.25, 6.0, 12));
    sea
}

/// One mesh in the lab shot.
pub struct LabPiece {
    /// Stable name (`sand`, `headland`, `pebble`, `driftwood`).
    pub name: &'static str,
    /// Vertices.
    pub vertices: Vec<LabVertex>,
    /// Triangle indices.
    pub indices: Vec<u32>,
    /// Lit material.
    pub material: LabMaterial,
    /// Column-major model matrix.
    pub model: [[f32; 4]; 4],
}

/// Sand, headland, a few pebble spheres and three driftwood boxes.
#[must_use]
pub fn lab_pieces() -> Vec<LabPiece> {
    lab_pieces_on(beach_bed, [160, 64])
}

/// [`lab_pieces`] with the sand at the heights `bed` and `cells` grid cells along X and Z.
fn lab_pieces_on(bed: fn(f32, f32) -> f32, cells: [u32; 2]) -> Vec<LabPiece> {
    let mut pieces = Vec::new();
    let (vertices, indices) = sand_mesh(bed, cells);
    pieces.push(LabPiece {
        name: "sand",
        vertices,
        indices,
        material: material(SAND_COLOR, 0.88),
        model: IDENTITY,
    });
    let (vertices, indices) = box_mesh([24.0, 3.8, 6.0], [8.0, 3.2, 10.0]);
    pieces.push(LabPiece {
        name: "headland",
        vertices,
        indices,
        material: material(ROCK_COLOR, 0.92),
        model: IDENTITY,
    });
    for x in [-6.0, -3.0, 0.0, 3.0, 6.0] {
        let y = beach_bed(x, 2.4) + 0.08;
        let (vertices, indices) = sphere_mesh([x, y, 2.4], 0.12, 5, 8);
        pieces.push(LabPiece {
            name: "pebble",
            vertices,
            indices,
            material: material(PEBBLE_COLOR, 0.72),
            model: IDENTITY,
        });
    }
    let logs = [
        ([8.0, 0.22, -1.2], [1.6, 0.16, 0.22]),
        ([4.5, 0.28, 0.4], [0.9, 0.2, 0.18]),
        ([11.0, 0.18, -2.4], [1.2, 0.14, 0.16]),
    ];
    for (center, half) in logs {
        let (vertices, indices) = box_mesh(center, half);
        pieces.push(LabPiece {
            name: "driftwood",
            vertices,
            indices,
            material: material(WOOD_COLOR, 0.8),
            model: IDENTITY,
        });
    }
    pieces
}

fn material(base_color: [f32; 4], roughness: f32) -> LabMaterial {
    LabMaterial {
        base_color,
        roughness,
        ..LabMaterial::EMPTY
    }
}

fn sand_mesh(bed: fn(f32, f32) -> f32, [nx, nz]: [u32; 2]) -> (Vec<LabVertex>, Vec<u32>) {
    let (x0, x1) = (-160.0f32, 160.0f32);
    let (z0, z1) = (-48.0f32, 48.0f32);
    let mut vertices = Vec::with_capacity(((nx + 1) * (nz + 1)) as usize);
    for j in 0..=nz {
        for i in 0..=nx {
            let x = x0 + (x1 - x0) * i as f32 / nx as f32;
            let z = z0 + (z1 - z0) * j as f32 / nz as f32;
            let e = 0.05;
            let dx = (bed(x + e, z) - bed(x - e, z)) / (2.0 * e);
            let dz = (bed(x, z + e) - bed(x, z - e)) / (2.0 * e);
            let len = (dx * dx + 1.0 + dz * dz).sqrt();
            vertices.push(LabVertex::from_pos_normal_uv(
                [x, bed(x, z), z],
                [-dx / len, 1.0 / len, -dz / len],
                [x * 0.1, z * 0.1],
            ));
        }
    }
    let mut indices = Vec::with_capacity((nx * nz * 6) as usize);
    let row = nx + 1;
    for j in 0..nz {
        for i in 0..nx {
            let a = j * row + i;
            indices.extend_from_slice(&[a, a + row, a + 1, a + 1, a + row, a + row + 1]);
        }
    }
    (vertices, indices)
}

fn add_face(vertices: &mut Vec<LabVertex>, indices: &mut Vec<u32>, corners: [[f32; 3]; 4], normal: [f32; 3]) {
    let base = vertices.len() as u32;
    for (slot, corner) in corners.iter().enumerate() {
        vertices.push(LabVertex::from_pos_normal_uv(
            *corner,
            normal,
            [slot as f32 * 0.25, 0.0],
        ));
    }
    indices.extend_from_slice(&[base, base + 1, base + 2, base, base + 2, base + 3]);
}

fn box_mesh(center: [f32; 3], half: [f32; 3]) -> (Vec<LabVertex>, Vec<u32>) {
    let (cx, cy, cz) = (center[0], center[1], center[2]);
    let (x, y, z) = (half[0], half[1], half[2]);
    let mut vertices = Vec::with_capacity(24);
    let mut indices = Vec::with_capacity(36);
    add_face(
        &mut vertices,
        &mut indices,
        [
            [cx + x, cy - y, cz - z],
            [cx + x, cy + y, cz - z],
            [cx + x, cy + y, cz + z],
            [cx + x, cy - y, cz + z],
        ],
        [1.0, 0.0, 0.0],
    );
    add_face(
        &mut vertices,
        &mut indices,
        [
            [cx - x, cy - y, cz + z],
            [cx - x, cy + y, cz + z],
            [cx - x, cy + y, cz - z],
            [cx - x, cy - y, cz - z],
        ],
        [-1.0, 0.0, 0.0],
    );
    add_face(
        &mut vertices,
        &mut indices,
        [
            [cx - x, cy + y, cz - z],
            [cx + x, cy + y, cz - z],
            [cx + x, cy + y, cz + z],
            [cx - x, cy + y, cz + z],
        ],
        [0.0, 1.0, 0.0],
    );
    add_face(
        &mut vertices,
        &mut indices,
        [
            [cx - x, cy - y, cz + z],
            [cx + x, cy - y, cz + z],
            [cx + x, cy - y, cz - z],
            [cx - x, cy - y, cz - z],
        ],
        [0.0, -1.0, 0.0],
    );
    add_face(
        &mut vertices,
        &mut indices,
        [
            [cx + x, cy - y, cz + z],
            [cx + x, cy + y, cz + z],
            [cx - x, cy + y, cz + z],
            [cx - x, cy - y, cz + z],
        ],
        [0.0, 0.0, 1.0],
    );
    add_face(
        &mut vertices,
        &mut indices,
        [
            [cx - x, cy - y, cz - z],
            [cx - x, cy + y, cz - z],
            [cx + x, cy + y, cz - z],
            [cx + x, cy - y, cz - z],
        ],
        [0.0, 0.0, -1.0],
    );
    (vertices, indices)
}

fn sphere_mesh(center: [f32; 3], radius: f32, stacks: u32, slices: u32) -> (Vec<LabVertex>, Vec<u32>) {
    let stacks = stacks.max(2);
    let slices = slices.max(3);
    let mut vertices = Vec::new();
    let mut indices = Vec::new();
    for stack in 0..stacks {
        let v0 = stack as f32 / stacks as f32;
        let v1 = (stack + 1) as f32 / stacks as f32;
        let phi0 = v0 * std::f32::consts::PI;
        let phi1 = v1 * std::f32::consts::PI;
        for slice in 0..slices {
            let u0 = slice as f32 / slices as f32;
            let u1 = (slice + 1) as f32 / slices as f32;
            let theta0 = u0 * std::f32::consts::TAU;
            let theta1 = u1 * std::f32::consts::TAU;
            let corners = [(phi0, theta0), (phi1, theta0), (phi1, theta1), (phi0, theta1)];
            let base = vertices.len() as u32;
            for (phi, theta) in corners {
                let normal = [phi.sin() * theta.cos(), phi.cos(), phi.sin() * theta.sin()];
                vertices.push(LabVertex::from_pos_normal_uv(
                    [
                        center[0] + radius * normal[0],
                        center[1] + radius * normal[1],
                        center[2] + radius * normal[2],
                    ],
                    normal,
                    [theta / std::f32::consts::TAU, phi / std::f32::consts::PI],
                ));
            }
            indices.extend_from_slice(&[base, base + 1, base + 2, base, base + 2, base + 3]);
        }
    }
    (vertices, indices)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]
    use super::*;

    #[test]
    fn the_lab_is_a_50m_pale_sand_beach() {
        let distance = camera_distance_m();
        assert!((49.0..52.0).contains(&distance), "{distance}");
        assert!((SEA_DENSITY - 1025.0).abs() < f32::EPSILON);
        let pieces = lab_pieces();
        let sand = pieces.iter().find(|piece| piece.name == "sand").expect("sand");
        assert_eq!(sand.material.base_color, SAND_COLOR);
        assert!(pieces.iter().any(|piece| piece.name == "headland"));
        assert!(pieces.iter().any(|piece| piece.name == "pebble"));
        assert!(pieces.iter().any(|piece| piece.name == "driftwood"));
        assert!(beach_bed(0.0, 10.0) > beach_bed(0.0, -10.0));
        let cfg = beach_swash();
        assert!((cfg.sea_level - SEA_LEVEL).abs() < f32::EPSILON);
    }
}
