// SPDX-License-Identifier: MPL-2.0
use std::collections::BTreeMap;

use glam::{DVec3, Vec3};
use serde::{Deserialize, Serialize};

use crate::{Error, MAX_TRIANGLES, MAX_VERTICES};

/// Indexed triangle mesh in object-space units. Vertices shared by faces share a sculpt mask.
/// UV seams and material assignments belong to the host and are not reconstructed by remeshing.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Mesh {
    /// Finite positions, with each component in `[-1e6, 1e6]`.
    pub positions: Vec<[f32; 3]>,
    /// Counterclockwise triangles, with three distinct valid vertex indices.
    pub triangles: Vec<[u32; 3]>,
}

impl Mesh {
    /// Check allocation bounds, indices, finite coordinates and nonzero triangle area.
    pub fn validate(&self) -> Result<(), Error> {
        if self.positions.len() > MAX_VERTICES || self.triangles.len() > MAX_TRIANGLES {
            return Err(Error::Limit("mesh size".into()));
        }
        if self.positions.len() < 3 || self.triangles.is_empty() {
            return Err(Error::InvalidInput("mesh is empty".into()));
        }
        if self
            .positions
            .iter()
            .flatten()
            .any(|x| !x.is_finite() || x.abs() > 1e6)
        {
            return Err(Error::InvalidInput(
                "position is non-finite or outside +/-1e6".into(),
            ));
        }
        for t in &self.triangles {
            if t.iter().any(|&i| i as usize >= self.positions.len())
                || t[0] == t[1]
                || t[1] == t[2]
                || t[2] == t[0]
            {
                return Err(Error::InvalidInput("triangle indices".into()));
            }
            let [a, b, c] = t.map(|i| self.point(i));
            if (b - a).cross(c - a).length_squared() <= 1e-24 {
                return Err(Error::InvalidInput("zero-area triangle".into()));
            }
        }
        Ok(())
    }

    /// Generate a closed sphere with `2 * longitude * (latitude - 1)` triangles.
    /// Latitude counts pole-to-pole segments; longitude must be at least three, latitude at least two.
    #[tracing::instrument(skip_all)]
    pub fn uv_sphere(longitude: u32, latitude: u32, radius: f32) -> Result<Self, Error> {
        if longitude < 3 || latitude < 2 || !radius.is_finite() || radius <= 0.0 || radius > 1e5 {
            return Err(Error::InvalidInput("sphere subdivisions or radius".into()));
        }
        let count = u64::from(longitude) * u64::from(latitude - 1);
        if count + 2 > MAX_VERTICES as u64 || count * 2 > MAX_TRIANGLES as u64 {
            return Err(Error::Limit("sphere subdivisions".into()));
        }
        let mut positions = Vec::with_capacity(count as usize + 2);
        positions.push([0.0, radius, 0.0]);
        for y in 1..latitude {
            let theta = std::f64::consts::PI * f64::from(y) / f64::from(latitude);
            let (s, c) = theta.sin_cos();
            for x in 0..longitude {
                let phi = std::f64::consts::TAU * f64::from(x) / f64::from(longitude);
                let (sp, cp) = phi.sin_cos();
                positions.push([
                    (s * cp) as f32 * radius,
                    c as f32 * radius,
                    (s * sp) as f32 * radius,
                ]);
            }
        }
        let bottom = positions.len() as u32;
        positions.push([0.0, -radius, 0.0]);
        let mut triangles = Vec::with_capacity(count as usize * 2);
        for x in 0..longitude {
            let next = (x + 1) % longitude;
            triangles.push([0, 1 + next, 1 + x]);
            for y in 0..latitude - 2 {
                let a = 1 + y * longitude + x;
                let b = 1 + y * longitude + next;
                let c = a + longitude;
                let d = b + longitude;
                triangles.extend([[a, b, c], [b, d, c]]);
            }
            let row = 1 + (latitude - 2) * longitude;
            triangles.push([row + x, row + next, bottom]);
        }
        let mesh = Self { positions, triangles };
        mesh.validate()?;
        Ok(mesh)
    }

    /// Absolute enclosed signed-tetrahedron volume, accumulated in f64 about the first vertex.
    pub fn volume(&self) -> f64 {
        let Some(&origin) = self.positions.first() else {
            return 0.0;
        };
        let origin = DVec3::from_array(origin.map(f64::from));
        let mut sum = 0.0;
        for t in &self.triangles {
            let [Some(a), Some(b), Some(c)] = t.map(|i| self.positions.get(i as usize)) else {
                return 0.0;
            };
            let a = DVec3::from_array(a.map(f64::from)) - origin;
            let b = DVec3::from_array(b.map(f64::from)) - origin;
            let c = DVec3::from_array(c.map(f64::from)) - origin;
            sum += a.dot(b.cross(c));
        }
        (sum / 6.0).abs()
    }

    /// Whether every edge has exactly two incident faces with opposite orientation.
    pub fn is_closed(&self) -> bool {
        if self.validate().is_err() {
            return false;
        }
        let mut edges = BTreeMap::<(u32, u32), (u32, i32)>::new();
        for &[a, b, c] in &self.triangles {
            for (u, v) in [(a, b), (b, c), (c, a)] {
                let entry = edges.entry(edge(u, v)).or_default();
                entry.0 += 1;
                entry.1 += if u < v { 1 } else { -1 };
            }
        }
        edges.values().all(|&v| v == (2, 0))
    }

    /// Minimum and maximum triangle-edge length, or `(0, 0)` for an invalid mesh.
    pub fn edge_bounds(&self) -> (f32, f32) {
        if self.validate().is_err() {
            return (0.0, 0.0);
        }
        let mut min = f32::INFINITY;
        let mut max = 0.0_f32;
        for &[a, b, c] in &self.triangles {
            for (u, v) in [(a, b), (b, c), (c, a)] {
                let d = self.point(u).distance(self.point(v));
                min = min.min(d);
                max = max.max(d);
            }
        }
        (min, max)
    }

    pub(crate) fn point(&self, i: u32) -> Vec3 {
        Vec3::from_array(self.positions[i as usize])
    }

    pub(crate) fn face_normal(&self, i: usize) -> Vec3 {
        let [a, b, c] = self.triangles[i].map(|v| self.point(v));
        (b - a).cross(c - a)
    }
}

pub(crate) fn edge(a: u32, b: u32) -> (u32, u32) {
    (a.min(b), a.max(b))
}

pub(crate) fn adjacency(mesh: &Mesh) -> Vec<Vec<u32>> {
    let mut out = vec![Vec::new(); mesh.positions.len()];
    for (i, t) in mesh.triangles.iter().enumerate() {
        for &v in t {
            out[v as usize].push(i as u32);
        }
    }
    out
}
