// SPDX-License-Identifier: MIT
// Portions ported from stephomi/sculptgl @ 8e45dafc0f7906e5238dfffc1a2df742bd25f29d (MIT), src/editing/SurfaceNets.js
// https://github.com/stephomi/sculptgl
// MIT License
//
// Copyright (c) 2019 Stéphane GINIER
//
// Permission is hereby granted, free of charge, to any person obtaining a copy
// of this software and associated documentation files (the "Software"), to deal
// in the Software without restriction, including without limitation the rights
// to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
// copies of the Software, and to permit persons to whom the Software is
// furnished to do so, subject to the following conditions:
//
// The above copyright notice and this permission notice shall be included in all
// copies or substantial portions of the Software.
//
// THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
// IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
// FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
// AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
// LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
// OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
// SOFTWARE.

use glam::{DVec3, Vec3};
use serde::{Deserialize, Serialize};

use crate::{Error, MAX_TRIANGLES, MAX_VERTICES, Mesh, bvh::Bvh};

const MAX_GRID_POINTS: usize = 2_000_000;

/// Measurements of a completed signed-distance surface-net remesh.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RemeshReport {
    /// Number of sampled signed-distance grid points.
    pub grid_points: usize,
    /// Object-space grid cell edge.
    pub voxel_size: f32,
    /// Input mesh's enclosed volume.
    pub input_volume: f64,
    /// Surface-net volume before correction.
    pub uncorrected_volume: f64,
    /// Final enclosed volume.
    pub output_volume: f64,
    /// Uniform scale around the surface centroid used to preserve volume.
    pub volume_scale: f64,
}

/// Mesh-to-SDF sampling uses BVH nearest triangles and oriented X-ray crossings.
#[tracing::instrument(skip_all)]
pub(crate) fn remesh(mesh: &Mesh, voxel: f32) -> Result<(Mesh, RemeshReport), Error> {
    if !voxel.is_finite() || !(1e-5..=1e5).contains(&voxel) {
        return Err(Error::InvalidInput("voxel size".into()));
    }
    if !mesh.is_closed() {
        return Err(Error::Topology(
            "voxel remesh requires a closed consistently oriented mesh".into(),
        ));
    }
    let input_volume = mesh.volume();
    if input_volume <= 1e-18 {
        return Err(Error::Topology("input volume is zero".into()));
    }
    let mut min = Vec3::splat(f32::INFINITY);
    let mut max = Vec3::splat(f32::NEG_INFINITY);
    for &p in &mesh.positions {
        min = min.min(Vec3::from_array(p));
        max = max.max(Vec3::from_array(p));
    }
    let origin = min - Vec3::splat(voxel * 2.125);
    let extent = (max - origin) / voxel + Vec3::splat(3.0);
    if extent.max_element() > 512.0 {
        return Err(Error::Limit("remesh grid axis exceeds 512 points".into()));
    }
    let dims = extent.to_array().map(|v| v.ceil() as usize);
    let count = dims[0] * dims[1] * dims[2];
    if count > MAX_GRID_POINTS {
        return Err(Error::Limit("remesh grid exceeds 2000000 points".into()));
    }
    let bvh = Bvh::faces(mesh);
    let mut field = vec![0.0; count];
    for z in 0..dims[2] {
        for y in 0..dims[1] {
            let py = origin.y + y as f32 * voxel;
            let pz = origin.z + z as f32 * voxel;
            let hits = ray_crossings(mesh, &bvh, py, pz);
            let mut next = 0;
            let mut winding = 0;
            for x in 0..dims[0] {
                let p = Vec3::new(origin.x + x as f32 * voxel, py, pz);
                while next < hits.len() && hits[next].0 <= p.x {
                    winding += hits[next].1;
                    next += 1;
                }
                let (closest, _) = bvh.closest(mesh, p);
                let d = p.distance(closest).max(voxel * 1e-6);
                field[index([x, y, z], dims)] = if winding != 0 { -d } else { d };
            }
        }
    }
    let mut output = surface_nets(&field, dims, origin, voxel)?;
    output.validate()?;
    if !output.is_closed() {
        return Err(Error::Topology(
            "voxel grid creates an ambiguous surface; reduce voxel size".into(),
        ));
    }
    let uncorrected_volume = output.volume();
    let scale = (input_volume / uncorrected_volume).cbrt();
    if !scale.is_finite() || !(0.9..=1.1).contains(&scale) {
        return Err(Error::Topology(
            "voxel grid loses too much detail; reduce voxel size".into(),
        ));
    }
    let center = output
        .positions
        .iter()
        .fold(DVec3::ZERO, |s, p| s + DVec3::from_array(p.map(f64::from)))
        / output.positions.len() as f64;
    for p in &mut output.positions {
        *p = (center + (DVec3::from_array(p.map(f64::from)) - center) * scale)
            .as_vec3()
            .to_array();
    }
    output.validate()?;
    let output_volume = output.volume();
    if (output_volume / input_volume - 1.0).abs() > 0.02 {
        return Err(Error::Topology(
            "volume correction exceeds the two-percent tolerance".into(),
        ));
    }
    Ok((
        output,
        RemeshReport {
            grid_points: count,
            voxel_size: voxel,
            input_volume,
            uncorrected_volume,
            output_volume,
            volume_scale: scale,
        },
    ))
}

fn ray_crossings(mesh: &Mesh, bvh: &Bvh, y: f32, z: f32) -> Vec<(f32, i32)> {
    let mut hits = Vec::new();
    for f in bvh.x_ray_candidates(y, z) {
        let [a, b, c] = mesh.triangles[f as usize].map(|v| mesh.point(v).as_dvec3());
        let ab = b - a;
        let ac = c - a;
        let determinant = ab.y * ac.z - ab.z * ac.y;
        if determinant.abs() < 1e-20 {
            continue;
        }
        let dy = f64::from(y) - a.y;
        let dz = f64::from(z) - a.z;
        let u = (dy * ac.z - dz * ac.y) / determinant;
        let v = (ab.y * dz - ab.z * dy) / determinant;
        if u >= -1e-12 && v >= -1e-12 && u + v <= 1.0 + 1e-12 {
            hits.push((
                (a.x + u * ab.x + v * ac.x) as f32,
                if determinant > 0.0 { 1 } else { -1 },
            ));
        }
    }
    hits.sort_by(|a, b| a.0.total_cmp(&b.0).then(a.1.cmp(&b.1)));
    let mut merged: Vec<(f32, i32)> = Vec::new();
    for (x, sign) in hits {
        if let Some(last) = merged.last_mut()
            && (last.0 - x).abs() <= 1e-6 * x.abs().max(1.0)
        {
            last.1 += sign;
            continue;
        }
        merged.push((x, sign));
    }
    for (_, sign) in &mut merged {
        *sign = sign.signum();
    }
    merged
}

fn index(p: [usize; 3], dims: [usize; 3]) -> usize {
    p[0] + dims[0] * (p[1] + dims[1] * p[2])
}

fn surface_nets(field: &[f32], dims: [usize; 3], origin: Vec3, voxel: f32) -> Result<Mesh, Error> {
    let mut edges = Vec::with_capacity(12);
    for a in 0..8 {
        for bit in [1, 2, 4] {
            let b = a ^ bit;
            if a < b {
                edges.push((a, b));
            }
        }
    }
    let mut cells = vec![u32::MAX; field.len()];
    let mut mesh = Mesh {
        positions: Vec::new(),
        triangles: Vec::new(),
    };
    for z in 0..dims[2] - 1 {
        for y in 0..dims[1] - 1 {
            for x in 0..dims[0] - 1 {
                let p = [x, y, z];
                let values: [f32; 8] = std::array::from_fn(|i| {
                    field[index([x + (i & 1), y + ((i >> 1) & 1), z + ((i >> 2) & 1)], dims)]
                });
                let mask = values
                    .iter()
                    .enumerate()
                    .fold(0_u8, |s, (i, &v)| s | if v < 0.0 { 1 << i } else { 0 });
                if mask == 0 || mask == 255 {
                    continue;
                }
                let mut sum = Vec3::ZERO;
                let mut crossings = 0;
                for &(a, b) in &edges {
                    if (values[a] < 0.0) == (values[b] < 0.0) {
                        continue;
                    }
                    let t = values[a] / (values[a] - values[b]);
                    let pa = Vec3::new((a & 1) as f32, ((a >> 1) & 1) as f32, ((a >> 2) & 1) as f32);
                    let pb = Vec3::new((b & 1) as f32, ((b >> 1) & 1) as f32, ((b >> 2) & 1) as f32);
                    sum += pa + (pb - pa) * t;
                    crossings += 1;
                }
                let id = mesh.positions.len() as u32;
                cells[index(p, dims)] = id;
                mesh.positions.push(
                    (origin + (Vec3::new(x as f32, y as f32, z as f32) + sum / crossings as f32) * voxel)
                        .to_array(),
                );
                if mesh.positions.len() > MAX_VERTICES {
                    return Err(Error::Limit("remesh vertex count".into()));
                }
                for axis in 0..3 {
                    if (values[0] < 0.0) == (values[1 << axis] < 0.0) {
                        continue;
                    }
                    let u = (axis + 1) % 3;
                    let v = (axis + 2) % 3;
                    if p[u] == 0 || p[v] == 0 {
                        continue;
                    }
                    let mut pu = p;
                    pu[u] -= 1;
                    let mut pv = p;
                    pv[v] -= 1;
                    let mut puv = pu;
                    puv[v] -= 1;
                    let mut q = [
                        id,
                        cells[index(pu, dims)],
                        cells[index(puv, dims)],
                        cells[index(pv, dims)],
                    ];
                    if q.contains(&u32::MAX) {
                        return Err(Error::Topology("surface-net neighborhood is incomplete".into()));
                    }
                    if mask & 1 == 0 {
                        q.reverse();
                    }
                    mesh.triangles.extend([[q[0], q[1], q[2]], [q[0], q[2], q[3]]]);
                    if mesh.triangles.len() > MAX_TRIANGLES {
                        return Err(Error::Limit("remesh triangle count".into()));
                    }
                }
            }
        }
    }
    Ok(mesh)
}
