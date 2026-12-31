// SPDX-License-Identifier: MPL-2.0
//! Geometry operators composed from EditMesh kernels and bounded mesh constructions.

use super::{BooleanOp, Field, Geometry, GeometryValue as V, GraphError as E, MAX_ELEMENTS, NodeOp};
use crate::edit::{self, EditMesh};
use regia_core::math::det;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

type Inputs<'a> = BTreeMap<&'a str, Arc<V>>;
fn invalid(message: &str) -> E {
    E::Invalid(message.into())
}
fn budget(positions: usize, triangles: usize) -> Result<(), E> {
    if positions > MAX_ELEMENTS || triangles > MAX_ELEMENTS {
        Err(E::Limit("operation output size".into()))
    } else {
        Ok(())
    }
}
fn mesh<'a>(inputs: &'a Inputs<'_>, name: &str) -> Result<&'a Geometry, E> {
    match inputs.get(name).map(AsRef::as_ref) {
        Some(V::Mesh(g)) => Ok(g),
        _ => Err(invalid("missing mesh input")),
    }
}
fn field<'a>(inputs: &'a Inputs<'_>) -> Result<&'a Field, E> {
    match inputs.get("field").map(AsRef::as_ref) {
        Some(V::Field(f)) => Ok(f),
        _ => Err(invalid("missing field input")),
    }
}
fn scalar(inputs: &Inputs<'_>, name: &str, default: f32) -> Result<f32, E> {
    match inputs.get(name).map(AsRef::as_ref) {
        Some(V::Float(v)) => Ok(*v),
        None => Ok(default),
        _ => Err(invalid("expected scalar")),
    }
}
fn count(inputs: &Inputs<'_>, default: u32) -> Result<usize, E> {
    let n = match inputs.get("count").map(AsRef::as_ref) {
        Some(V::Int(v)) => usize::try_from(*v).map_err(|_| invalid("negative count"))?,
        None => default as usize,
        _ => return Err(invalid("expected integer count")),
    };
    budget(n, 0)?;
    Ok(n)
}
fn selected(mesh: &EditMesh, faces: &[u32]) -> Result<Vec<u32>, E> {
    let selected = if faces.is_empty() {
        (0..mesh.triangles.len() as u32).collect()
    } else {
        faces.to_vec()
    };
    if selected.iter().any(|&f| f as usize >= mesh.triangles.len()) {
        return Err(invalid("face index out of range"));
    }
    Ok(selected)
}
fn converted(cpu: crate::CpuMesh) -> Result<V, E> {
    Ok(V::Mesh(Geometry::plain(EditMesh::from_cpu_mesh(&cpu, 0)?)))
}

pub(super) fn run(op: &NodeOp, inputs: &Inputs<'_>) -> Result<V, E> {
    let _span = tracing::trace_span!("geometry_graph.node", kind = op.kind()).entered();
    match op {
        NodeOp::Grid { size, cells } => {
            if size.iter().any(|v| *v <= 0.0) || cells.contains(&0) {
                return Err(invalid("positive grid size and cells required"));
            }
            let [x, y] = cells.map(|v| v as usize);
            budget(
                x.saturating_add(1).saturating_mul(y.saturating_add(1)),
                x.saturating_mul(y).saturating_mul(2),
            )?;
            let mut g = EditMesh::default();
            for row in 0..=y {
                for col in 0..=x {
                    let uv = [col as f32 / x as f32, row as f32 / y as f32];
                    g.positions
                        .push([(uv[0] - 0.5) * size[0], (uv[1] - 0.5) * size[1], 0.0]);
                    g.uvs.push(uv);
                }
            }
            for row in 0..y {
                for col in 0..x {
                    let a = (row * (x + 1) + col) as u32;
                    let b = a + (x + 1) as u32;
                    g.triangles.extend([[a, a + 1, b + 1], [a, b + 1, b]]);
                    g.materials.extend([0, 0]);
                }
            }
            Ok(V::Mesh(Geometry::plain(g)))
        }
        NodeOp::Cube { size } => converted(crate::rounded_box(
            &crate::Frame::xyz(),
            size.map(|v| v * 0.5),
            0.0,
            1,
            1.0,
        )?),
        NodeOp::Sphere {
            radius,
            segments,
            rings,
        } => {
            let radius = scalar(inputs, "radius", *radius)?;
            if radius <= 0.0 || *rings < 2 || *segments < 3 || *rings > 512 || *segments > 512 {
                return Err(invalid(
                    "sphere needs positive radius, 2..=512 rings and 3..=512 segments",
                ));
            }
            budget(
                2 * *rings as usize * (*segments as usize + 1),
                2 * *rings as usize * *segments as usize,
            )?;
            let mut profile = Vec::new();
            for i in 0..=*rings {
                let (s, c) = det::sin_cos(std::f32::consts::PI * i as f32 / *rings as f32);
                profile.push([if i == 0 || i == *rings { 0.0 } else { radius * s }, -radius * c]);
            }
            converted(crate::lathe(
                &profile,
                &crate::LatheOptions { segments: *segments },
            )?)
        }
        NodeOp::Cylinder { radius, depth, sides } => converted(crate::cylinder(
            &crate::Frame::xyz(),
            &crate::CylinderOptions {
                radius: *radius,
                length: *depth,
                sides: *sides,
                bottom_cap: true,
                ..Default::default()
            },
        )?),
        NodeOp::Line { start, end, segments } => {
            if *segments == 0 {
                return Err(invalid("line needs at least one segment"));
            }
            budget((*segments as usize).saturating_add(1), 0)?;
            Ok(V::Curve(
                (0..=*segments)
                    .map(|i| {
                        let t = i as f32 / *segments as f32;
                        std::array::from_fn(|k| start[k] + (end[k] - start[k]) * t)
                    })
                    .collect(),
            ))
        }
        NodeOp::Transform {
            translation,
            rotation,
            scale,
        } => {
            let translation = match inputs.get("translation").map(AsRef::as_ref) {
                Some(V::Vector(v)) => *v,
                _ => *translation,
            };
            let mut g = mesh(inputs, "mesh")?.clone();
            if scale.contains(&0.0) {
                return Err(invalid("transform scale must be nonzero"));
            }
            let [(sx, cx), (sy, cy), (sz, cz)] = rotation.map(det::sin_cos);
            for p in &mut g.mesh.positions {
                let [x, y, z] = std::array::from_fn(|k| p[k] * scale[k]);
                let [y, z] = [y * cx - z * sx, y * sx + z * cx];
                let [x, z] = [x * cy + z * sy, -x * sy + z * cy];
                *p = [
                    x * cz - y * sz + translation[0],
                    x * sz + y * cz + translation[1],
                    z + translation[2],
                ];
            }
            if scale.iter().filter(|v| **v < 0.0).count() % 2 == 1 {
                for tri in &mut g.mesh.triangles {
                    tri.swap(1, 2);
                }
            }
            Ok(V::Mesh(g))
        }
        NodeOp::Merge => Ok(V::Mesh(merge(mesh(inputs, "a")?, mesh(inputs, "b")?)?)),
        NodeOp::Extrude { faces, offset } => {
            let g = mesh(inputs, "mesh")?;
            let faces = selected(&g.mesh, faces)?;
            budget(
                g.mesh
                    .positions
                    .len()
                    .saturating_add(faces.len().saturating_mul(9)),
                g.mesh
                    .triangles
                    .len()
                    .saturating_add(faces.len().saturating_mul(6)),
            )?;
            Ok(V::Mesh(Geometry::plain(edit::extrude_faces(
                &g.mesh, &faces, *offset, None,
            )?)))
        }
        NodeOp::Inset { faces, fraction } => {
            let g = mesh(inputs, "mesh")?;
            if !(*fraction > 0.0 && *fraction < 1.0) {
                return Err(invalid("inset fraction must be between zero and one"));
            }
            let faces: BTreeSet<_> = selected(&g.mesh, faces)?.into_iter().collect();
            budget(
                g.mesh.positions.len().saturating_add(3 * faces.len()),
                g.mesh.triangles.len().saturating_add(6 * faces.len()),
            )?;
            let mut out = g.mesh.clone();
            out.triangles.clear();
            out.materials.clear();
            for (i, tri) in g.mesh.triangles.iter().enumerate() {
                let material = g.mesh.materials[i];
                if !faces.contains(&(i as u32)) {
                    out.triangles.push(*tri);
                    out.materials.push(material);
                    continue;
                }
                let points = tri.map(|v| g.mesh.positions[v as usize]);
                let center: [f32; 3] =
                    std::array::from_fn(|k| ((points[0][k] + points[1][k]) + points[2][k]) / 3.0);
                let base = out.positions.len() as u32;
                for (j, p) in points.iter().enumerate() {
                    out.positions
                        .push(std::array::from_fn(|k| p[k] + (center[k] - p[k]) * fraction));
                    if !g.mesh.uvs.is_empty() {
                        let uv = g.mesh.uvs[tri[j] as usize];
                        let c: [f32; 2] = std::array::from_fn(|k| {
                            (g.mesh.uvs[tri[0] as usize][k]
                                + g.mesh.uvs[tri[1] as usize][k]
                                + g.mesh.uvs[tri[2] as usize][k])
                                / 3.0
                        });
                        out.uvs
                            .push(std::array::from_fn(|k| uv[k] + (c[k] - uv[k]) * fraction));
                    }
                }
                out.triangles.push([base, base + 1, base + 2]);
                out.materials.push(material);
                for j in 0..3 {
                    let k = (j + 1) % 3;
                    out.triangles.extend([
                        [tri[j], tri[k], base + k as u32],
                        [tri[j], base + k as u32, base + j as u32],
                    ]);
                    out.materials.extend([material; 2]);
                }
            }
            Ok(V::Mesh(Geometry::plain(out)))
        }
        NodeOp::Bevel {
            edges,
            width,
            segments,
        } => {
            let g = mesh(inputs, "mesh")?;
            budget(
                g.mesh
                    .positions
                    .len()
                    .saturating_add(edges.len().saturating_mul(*segments as usize).saturating_mul(32)),
                g.mesh
                    .triangles
                    .len()
                    .saturating_mul(8)
                    .saturating_mul(*segments as usize),
            )?;
            let pairs: Vec<_> = edges.iter().map(|e| (e[0], e[1])).collect();
            Ok(V::Mesh(Geometry::plain(edit::bevel_edges(
                &g.mesh, &pairs, *width, *segments, None,
            )?)))
        }
        NodeOp::Subdivide { levels } => {
            let mut g = mesh(inputs, "mesh")?.clone();
            for _ in 0..*levels {
                g = subdivide(&g)?;
            }
            Ok(V::Mesh(g))
        }
        NodeOp::Boolean { operation } => {
            let a = mesh(inputs, "a")?.mesh.to_cpu_mesh();
            let b = mesh(inputs, "b")?.mesh.to_cpu_mesh();
            converted(match operation {
                BooleanOp::Union => crate::union(&a, &b)?,
                BooleanOp::Difference => crate::difference(&a, &b)?,
                BooleanOp::Intersection => crate::intersection(&a, &b)?,
            })
        }
        NodeOp::Scatter { count: n, seed } => Ok(V::Points(scatter(
            &mesh(inputs, "mesh")?.mesh,
            count(inputs, *n)?,
            *seed,
        )?)),
        NodeOp::Instance => {
            let points = match inputs.get("points").map(AsRef::as_ref) {
                Some(V::Points(p)) => p,
                _ => return Err(invalid("missing points input")),
            };
            Ok(V::Mesh(copies(mesh(inputs, "mesh")?, points)?))
        }
        NodeOp::SetPosition { offset } => {
            let g = mesh(inputs, "mesh")?;
            let values = sample_field(field(inputs)?, g)?;
            let mut result = g.clone();
            for (p, v) in result.mesh.positions.iter_mut().zip(values) {
                *p = if *offset {
                    std::array::from_fn(|k| p[k] + v[k])
                } else {
                    v
                };
            }
            Ok(V::Mesh(result))
        }
        NodeOp::NoiseField {
            seed,
            frequency,
            amplitude,
        } => {
            if *frequency <= 0.0 {
                return Err(invalid("noise frequency must be positive"));
            }
            Ok(V::Field(Field::Noise {
                seed: *seed,
                frequency: *frequency,
                amplitude: *amplitude,
            }))
        }
        NodeOp::PositionField => Ok(V::Field(Field::Position)),
        NodeOp::ConstantField { value } => Ok(V::Field(Field::Constant(*value))),
        NodeOp::Float { value } => Ok(V::Float(*value)),
        NodeOp::Vector { value } => Ok(V::Vector(*value)),
        NodeOp::Int { value } => Ok(V::Int(*value)),
        NodeOp::Bool { value } => Ok(V::Bool(*value)),
        NodeOp::Add => Ok(V::Float(scalar(inputs, "a", 0.0)? + scalar(inputs, "b", 0.0)?)),
        NodeOp::Multiply => Ok(V::Float(scalar(inputs, "a", 0.0)? * scalar(inputs, "b", 0.0)?)),
        NodeOp::Compare => Ok(V::Bool(scalar(inputs, "a", 0.0)? < scalar(inputs, "b", 0.0)?)),
        NodeOp::AttributeSet { name } => {
            let g = mesh(inputs, "mesh")?;
            let values = sample_field(field(inputs)?, g)?;
            let mut out = g.clone();
            out.attributes.insert(name.clone(), values);
            Ok(V::Mesh(out))
        }
        NodeOp::AttributeGet { name } => Ok(V::Field(Field::Attribute(name.clone()))),
        NodeOp::Delete { faces } => {
            let g = mesh(inputs, "mesh")?;
            if matches!(inputs.get("selection").map(AsRef::as_ref), Some(V::Bool(false))) {
                return Ok(V::Mesh(g.clone()));
            }
            let faces = selected(&g.mesh, faces)?;
            if faces.iter().copied().collect::<BTreeSet<_>>().len() == g.mesh.triangles.len() {
                return Ok(V::Mesh(Geometry::default()));
            }
            Ok(V::Mesh(Geometry::plain(edit::delete(
                &g.mesh,
                &edit::DeleteSelection::Faces(faces),
            )?)))
        }
        NodeOp::Mirror {
            axis,
            offset,
            keep_original,
        } => {
            let g = mesh(inputs, "mesh")?;
            let mut reflected = g.clone();
            for p in &mut reflected.mesh.positions {
                p[*axis as usize] = 2.0 * offset - p[*axis as usize];
            }
            for tri in &mut reflected.mesh.triangles {
                tri.swap(1, 2);
            }
            Ok(V::Mesh(if *keep_original {
                merge(g, &reflected)?
            } else {
                reflected
            }))
        }
        NodeOp::Array { count: n, offset } => {
            let n = count(inputs, *n)?;
            let g = mesh(inputs, "mesh")?;
            budget(
                g.mesh.positions.len().saturating_mul(n),
                g.mesh.triangles.len().saturating_mul(n),
            )?;
            let points: Vec<_> = (0..n).map(|i| offset.map(|v| v * i as f32)).collect();
            Ok(V::Mesh(copies(g, &points)?))
        }
        NodeOp::CurveToMesh { radius, sides } => {
            let points = match inputs.get("curve").map(AsRef::as_ref) {
                Some(V::Curve(v)) => v,
                _ => return Err(invalid("missing curve")),
            };
            budget(
                points.len().saturating_mul((*sides as usize).saturating_add(1)),
                points.len().saturating_mul(*sides as usize).saturating_mul(2),
            )?;
            converted(crate::tube(
                points,
                &crate::TubeOptions {
                    radius: *radius,
                    sides: *sides,
                    steps_per_segment: 1,
                    tile: 1.0,
                },
            )?)
        }
        NodeOp::Output => Ok(V::Mesh(mesh(inputs, "mesh")?.clone())),
    }
}

fn merge(a: &Geometry, b: &Geometry) -> Result<Geometry, E> {
    budget(
        a.mesh.positions.len().saturating_add(b.mesh.positions.len()),
        a.mesh.triangles.len().saturating_add(b.mesh.triangles.len()),
    )?;
    let mut out = a.clone();
    let base = out.mesh.positions.len() as u32;
    out.mesh.positions.extend_from_slice(&b.mesh.positions);
    if !a.mesh.uvs.is_empty() || !b.mesh.uvs.is_empty() {
        out.mesh.uvs.resize(a.mesh.positions.len(), [0.0; 2]);
        if b.mesh.uvs.is_empty() {
            out.mesh.uvs.resize(out.mesh.positions.len(), [0.0; 2]);
        } else {
            out.mesh.uvs.extend_from_slice(&b.mesh.uvs);
        }
    }
    out.mesh
        .triangles
        .extend(b.mesh.triangles.iter().map(|tri| tri.map(|i| i + base)));
    out.mesh.materials.extend_from_slice(&b.mesh.materials);
    out.attributes.retain(|name, values| {
        if let Some(other) = b.attributes.get(name) {
            values.extend_from_slice(other);
            true
        } else {
            false
        }
    });
    Ok(out)
}
fn copies(g: &Geometry, points: &[[f32; 3]]) -> Result<Geometry, E> {
    budget(
        g.mesh.positions.len().saturating_mul(points.len()),
        g.mesh.triangles.len().saturating_mul(points.len()),
    )?;
    let mut out = Geometry {
        attributes: g.attributes.keys().map(|key| (key.clone(), Vec::new())).collect(),
        ..Default::default()
    };
    for point in points {
        let base = out.mesh.positions.len() as u32;
        out.mesh.positions.extend(
            g.mesh
                .positions
                .iter()
                .map(|p| std::array::from_fn(|k| p[k] + point[k])),
        );
        out.mesh.uvs.extend_from_slice(&g.mesh.uvs);
        out.mesh
            .triangles
            .extend(g.mesh.triangles.iter().map(|tri| tri.map(|i| i + base)));
        out.mesh.materials.extend_from_slice(&g.mesh.materials);
        for (name, values) in &mut out.attributes {
            values.extend_from_slice(&g.attributes[name]);
        }
    }
    Ok(out)
}
fn subdivide(g: &Geometry) -> Result<Geometry, E> {
    budget(
        g.mesh
            .positions
            .len()
            .saturating_add(g.mesh.triangles.len().saturating_mul(3)),
        g.mesh.triangles.len().saturating_mul(4),
    )?;
    let mut out = g.clone();
    out.mesh.triangles.clear();
    out.mesh.materials.clear();
    for (index, &[a, b, c]) in g.mesh.triangles.iter().enumerate() {
        let start = out.mesh.positions.len() as u32;
        for (u, v) in [(a, b), (b, c), (c, a)] {
            out.mesh.positions.push(std::array::from_fn(|k| {
                (g.mesh.positions[u as usize][k] + g.mesh.positions[v as usize][k]) * 0.5
            }));
            if !g.mesh.uvs.is_empty() {
                out.mesh.uvs.push(std::array::from_fn(|k| {
                    (g.mesh.uvs[u as usize][k] + g.mesh.uvs[v as usize][k]) * 0.5
                }));
            }
            for (name, values) in &mut out.attributes {
                let src = &g.attributes[name];
                values.push(std::array::from_fn(|k| {
                    (src[u as usize][k] + src[v as usize][k]) * 0.5
                }));
            }
        }
        let [ab, bc, ca] = [start, start + 1, start + 2];
        out.mesh
            .triangles
            .extend([[a, ab, ca], [ab, b, bc], [ca, bc, c], [ab, bc, ca]]);
        out.mesh.materials.extend([g.mesh.materials[index]; 4]);
    }
    Ok(out)
}
fn random(seed: &mut u64) -> f64 {
    *seed = crate::noise::mix64(*seed);
    ((*seed >> 11) as f64) * (1.0 / 9_007_199_254_740_992.0)
}
fn scatter(mesh: &EditMesh, count: usize, seed: u64) -> Result<Vec<[f32; 3]>, E> {
    if count == 0 {
        return Ok(vec![]);
    }
    let mut total = 0.0f64;
    let mut cumulative = Vec::new();
    for tri in &mesh.triangles {
        let [a, b, c] = tri.map(|i| mesh.positions[i as usize].map(f64::from));
        let u: [f64; 3] = std::array::from_fn(|k| b[k] - a[k]);
        let v: [f64; 3] = std::array::from_fn(|k| c[k] - a[k]);
        let n = [
            u[1] * v[2] - u[2] * v[1],
            u[2] * v[0] - u[0] * v[2],
            u[0] * v[1] - u[1] * v[0],
        ];
        total += ((n[0] * n[0] + n[1] * n[1]) + n[2] * n[2]).sqrt() * 0.5;
        cumulative.push(total);
    }
    if total <= 0.0 || !total.is_finite() {
        return Err(invalid("scatter requires positive finite surface area"));
    }
    let mut state = seed;
    let mut points = Vec::with_capacity(count);
    for _ in 0..count {
        let area = random(&mut state) * total;
        let index = cumulative
            .partition_point(|v| *v <= area)
            .min(mesh.triangles.len() - 1);
        let [a, b, c] = mesh.triangles[index].map(|i| mesh.positions[i as usize]);
        let root = random(&mut state).sqrt();
        let t = random(&mut state);
        let weights = [1.0 - root, root * (1.0 - t), root * t];
        points.push(std::array::from_fn(|k| {
            ((f64::from(a[k]) * weights[0] + f64::from(b[k]) * weights[1]) + f64::from(c[k]) * weights[2])
                as f32
        }));
    }
    Ok(points)
}
fn sample_field(field: &Field, g: &Geometry) -> Result<Vec<[f32; 3]>, E> {
    match field {
        Field::Position => Ok(g.mesh.positions.clone()),
        Field::Constant(v) => Ok(vec![*v; g.mesh.positions.len()]),
        Field::Attribute(name) => g
            .attributes
            .get(name)
            .cloned()
            .ok_or_else(|| invalid("point attribute is missing")),
        Field::Noise {
            seed,
            frequency,
            amplitude,
        } => g
            .mesh
            .positions
            .iter()
            .map(|p| {
                let q = p.map(|v| f64::from(v) * f64::from(*frequency));
                if q.iter().any(|v| !v.is_finite() || v.abs() > 1_000_000_000.0) {
                    return Err(invalid("noise coordinate outside supported range"));
                }
                Ok(std::array::from_fn(|channel| {
                    noise(q, seed.wrapping_add(channel as u64)) * amplitude[channel]
                }))
            })
            .collect(),
    }
}
fn noise(p: [f64; 3], seed: u64) -> f32 {
    let base = p.map(|v| v.floor() as i64);
    let t: [f64; 3] = std::array::from_fn(|k| {
        let v = p[k] - base[k] as f64;
        v * v * v * (v * (v * 6.0 - 15.0) + 10.0)
    });
    let mut values = [0.0; 8];
    for (i, value) in values.iter_mut().enumerate() {
        let mut h = seed;
        for (axis, b) in base.iter().enumerate() {
            h = crate::noise::mix64(h ^ crate::noise::mix64(b.wrapping_add(((i >> axis) & 1) as i64) as u64));
        }
        *value = (h >> 11) as f64 * (1.0 / 9_007_199_254_740_992.0) * 2.0 - 1.0;
    }
    let lerp = |a: f64, b: f64, t: f64| a + (b - a) * t;
    let a = lerp(
        lerp(values[0], values[1], t[0]),
        lerp(values[2], values[3], t[0]),
        t[1],
    );
    let b = lerp(
        lerp(values[4], values[5], t[0]),
        lerp(values[6], values[7], t[0]),
        t[1],
    );
    lerp(a, b, t[2]) as f32
}
