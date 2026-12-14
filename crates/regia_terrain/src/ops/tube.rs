// SPDX-License-Identifier: MPL-2.0
//! Seeded rough-walled open tube mesh along a centerline (ADR-12145).
//! The mesh is a presentation shell; callers own collision and self-intersection checks.

use super::{OpError, require};
use regia_core::math::{Rng, Vec3, detmath::det_sin_cos};
use serde::{Deserialize, Serialize};

/// Open-ended tube settings, in meters. Consecutive path points must differ.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TubeParams {
    /// Centerline samples, 2..=4096 points in world XYZ.
    pub path: Vec<[f32; 3]>,
    /// Nominal radius, finite and positive.
    pub radius_m: f32,
    /// Vertices per ring, 3..=128; total vertices at most 65536.
    pub sides: u32,
    /// Fractional radial roughness, 0..=0.5.
    pub roughness: f32,
    /// Integer noise seed.
    pub seed: u64,
}

/// Triangle mesh of a tube wall, with inward-facing winding and smooth vertex normals.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct TubeMesh {
    /// World-space positions, one ring per path point; no duplicate seam vertex.
    pub positions: Vec<[f32; 3]>,
    /// Inward normals accumulated from adjacent triangle faces.
    pub normals: Vec<[f32; 3]>,
    /// Counterclockwise inward-facing triangle indices. Ends remain open.
    pub indices: Vec<u32>,
}

/// Sweep rough rings along a centerline using projection of the previous ring's radial axis
/// onto the new tangent plane to avoid arbitrary axis flips. The first frame uses the world
/// axis least aligned with the tangent. Randomness uses Regia's seeded integer stream.
///
/// # Errors
/// `op_bad_param` for invalid bounds, repeated points, reversing tangents, overflow or collapsed
/// geometry. Self-intersecting paths are not detected.
pub fn lava_tube(params: &TubeParams) -> Result<TubeMesh, OpError> {
    require(
        (2..=4096).contains(&params.path.len())
            && (3..=128).contains(&params.sides)
            && params.path.len() * params.sides as usize <= 65536,
        "tube",
        "need 2..4096 path points, 3..128 sides, at most 65536 vertices",
    )?;
    require(
        params.radius_m.is_finite()
            && params.radius_m > 0.
            && params.roughness.is_finite()
            && (0.0..=0.5).contains(&params.roughness)
            && params.path.iter().flatten().all(|x| x.is_finite()),
        "tube",
        "need finite path/radius and roughness in [0,0.5]",
    )?;
    let _span = tracing::info_span!("terrain.lava_tube", rings = params.path.len()).entered();
    let points: Vec<Vec3> = params.path.iter().copied().map(Vec3::from_array).collect();
    require(
        points
            .windows(2)
            .all(|p| (p[1] - p[0]).length_squared().is_finite() && (p[1] - p[0]).length_squared() > 1e-12),
        "path",
        "consecutive points must differ by more than a micrometer",
    )?;
    let mut rng = Rng::new(params.seed);
    let mut previous: Option<Vec3> = None;
    let mut positions = Vec::with_capacity(points.len() * params.sides as usize);
    for (i, &point) in points.iter().enumerate() {
        let before = if i == 0 {
            points[1] - point
        } else {
            point - points[i - 1]
        }
        .normalize();
        let after = if i + 1 == points.len() {
            before
        } else {
            (points[i + 1] - point).normalize()
        };
        let tangent = before + after;
        require(
            tangent.length_squared() > 1e-8,
            "path",
            "must not reverse direction at a ring",
        )?;
        let tangent = tangent.normalize();
        let least_axis = [Vec3::X, Vec3::Y, Vec3::Z]
            .into_iter()
            .min_by(|a, b| a.dot(tangent).abs().total_cmp(&b.dot(tangent).abs()))
            .unwrap_or(Vec3::X);
        let project = |v: Vec3| v - tangent * v.dot(tangent);
        let projected = project(previous.unwrap_or(least_axis));
        let u = if projected.length_squared() > 1e-8 {
            projected.normalize()
        } else {
            project(least_axis).normalize()
        };
        let v = tangent.cross(u);
        previous = Some(u);
        for side in 0..params.sides {
            let angle = side as f32 / params.sides as f32 * std::f32::consts::TAU;
            let (s, c) = det_sin_cos(angle);
            let radius = params.radius_m * (1. + params.roughness * (rng.f32() * 2. - 1.));
            let vertex = point + (u * c + v * s) * radius;
            require(vertex.is_finite(), "tube", "generated position overflow")?;
            positions.push(vertex.to_array());
        }
    }
    let mut indices = Vec::with_capacity((points.len() - 1) * params.sides as usize * 6);
    for ring in 0..points.len() as u32 - 1 {
        for side in 0..params.sides {
            let a = ring * params.sides + side;
            let b = ring * params.sides + (side + 1) % params.sides;
            let c = a + params.sides;
            let d = b + params.sides;
            indices.extend_from_slice(&[a, c, b, b, c, d]);
        }
    }
    let mut normals = vec![Vec3::ZERO; positions.len()];
    let (triangles, _) = indices.as_chunks::<3>();
    for &[a, b, c] in triangles {
        let [pa, pb, pc] = [a, b, c].map(|i| Vec3::from_array(positions[i as usize]));
        let n = (pb - pa).cross(pc - pa);
        require(
            n.is_finite() && n.length_squared() > 1e-20,
            "tube",
            "collapsed or overflowing triangle",
        )?;
        for i in [a, b, c] {
            normals[i as usize] += n;
        }
    }
    require(
        normals
            .iter()
            .all(|n| n.is_finite() && n.length_squared().is_finite() && n.length_squared() > 1e-20),
        "tube",
        "collapsed vertex normal",
    )?;
    Ok(TubeMesh {
        positions,
        normals: normals.into_iter().map(|n| n.normalize().to_array()).collect(),
        indices,
    })
}
