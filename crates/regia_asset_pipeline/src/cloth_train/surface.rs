// SPDX-License-Identifier: MPL-2.0
//! Triangle meshes around capsule shapes, for the garment generator.
//!
//! A garment layer is the surface at a fixed distance around a smooth union of capsules. The surface is
//! extracted with naive surface nets (Gibson, "Constrained Elastic Surface Nets", 1998): one vertex per
//! grid cell that the surface crosses, one quad per crossed grid edge. The vertices are then evened out
//! along the surface and moved back onto it.

use std::collections::BTreeMap;

use regia_core::glam::DVec3;

/// Triangle list with positions.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Surface {
    /// Vertex positions.
    pub positions: Vec<DVec3>,
    /// Vertex indices, counterclockwise seen from outside.
    pub triangles: Vec<[u32; 3]>,
}

/// Polynomial smooth minimum; `k` is the width of the blend in meters.
pub fn smooth_min(a: f64, b: f64, k: f64) -> f64 {
    let h = (k - (a - b).abs()).max(0.0) / k;
    a.min(b) - 0.25 * h * h * k
}

/// Gradient of `field` at `p`, normalized.
fn normal(field: &impl Fn(DVec3) -> f64, p: DVec3) -> DVec3 {
    let h = 1e-4;
    let slope = |axis: DVec3| field(p + axis * h) - field(p - axis * h);
    DVec3::new(slope(DVec3::X), slope(DVec3::Y), slope(DVec3::Z)).normalize_or(DVec3::Y)
}

/// Extracts the zero surface of `field` inside the box from `low` to `high` with cells of size `cell`.
pub fn extract(field: &impl Fn(DVec3) -> f64, low: DVec3, high: DVec3, cell: f64) -> Surface {
    let dims = ((high - low) / cell).ceil().max(DVec3::ONE);
    let size = [dims.x as usize + 1, dims.y as usize + 1, dims.z as usize + 1];
    let index = |c: [usize; 3]| (c[2] * size[1] + c[1]) * size[0] + c[0];
    let corner = |c: [usize; 3]| low + DVec3::new(c[0] as f64, c[1] as f64, c[2] as f64) * cell;
    let mut values = Vec::with_capacity(size[0] * size[1] * size[2]);
    for z in 0..size[2] {
        for y in 0..size[1] {
            for x in 0..size[0] {
                values.push(field(corner([x, y, z])));
            }
        }
    }

    let mut surface = Surface::default();
    let mut cell_vertex: BTreeMap<usize, u32> = BTreeMap::new();
    for z in 0..size[2] - 1 {
        for y in 0..size[1] - 1 {
            for x in 0..size[0] - 1 {
                if let Some(p) = cell_point(&values, &index, &corner, [x, y, z]) {
                    cell_vertex.insert(index([x, y, z]), surface.positions.len() as u32);
                    surface.positions.push(p);
                }
            }
        }
    }

    for z in 0..size[2] - 1 {
        for y in 0..size[1] - 1 {
            for x in 0..size[0] - 1 {
                let at = [x, y, z];
                for axis in 0..3 {
                    let (u, v) = ((axis + 1) % 3, (axis + 2) % 3);
                    if at[u] == 0 || at[v] == 0 {
                        continue;
                    }
                    let mut end = at;
                    end[axis] += 1;
                    let inside = values[index(at)] < 0.0;
                    if inside == (values[index(end)] < 0.0) {
                        continue;
                    }
                    let around = |du: usize, dv: usize| {
                        let mut c = at;
                        c[u] -= du;
                        c[v] -= dv;
                        cell_vertex.get(&index(c)).copied()
                    };
                    if let (Some(a), Some(b), Some(c), Some(d)) =
                        (around(1, 1), around(0, 1), around(0, 0), around(1, 0))
                    {
                        // The field grows along the axis when the start is inside: the quad then faces it.
                        push_quad(&mut surface, if inside { [a, b, c, d] } else { [a, d, c, b] });
                    }
                }
            }
        }
    }
    surface
}

/// Mean of the surface crossings on the edges of one cell.
fn cell_point(
    values: &[f64],
    index: &impl Fn([usize; 3]) -> usize,
    corner: &impl Fn([usize; 3]) -> DVec3,
    at: [usize; 3],
) -> Option<DVec3> {
    let mut sum = DVec3::ZERO;
    let mut count = 0.0;
    for bits in 0..8_usize {
        let c = [
            at[0] + (bits & 1),
            at[1] + (bits >> 1 & 1),
            at[2] + (bits >> 2 & 1),
        ];
        for axis in 0..3 {
            if bits >> axis & 1 == 1 {
                continue;
            }
            let mut d = c;
            d[axis] += 1;
            let (a, b) = (values[index(c)], values[index(d)]);
            if (a < 0.0) != (b < 0.0) {
                sum += corner(c).lerp(corner(d), a / (a - b));
                count += 1.0;
            }
        }
    }
    (count > 0.0).then(|| sum / count)
}

/// Adds a quad as two triangles, split along its shorter diagonal.
fn push_quad(surface: &mut Surface, [a, b, c, d]: [u32; 4]) {
    let p = |i: u32| surface.positions[i as usize];
    if p(a).distance_squared(p(c)) <= p(b).distance_squared(p(d)) {
        surface.triangles.extend([[a, b, c], [a, c, d]]);
    } else {
        surface.triangles.extend([[a, b, d], [b, c, d]]);
    }
}

/// Neighbor lists of a triangle mesh, sorted.
pub fn neighbors(vertex_count: usize, triangles: &[[u32; 3]]) -> Vec<Vec<u32>> {
    let mut lists = vec![Vec::new(); vertex_count];
    for t in triangles {
        for k in 0..3 {
            lists[t[k] as usize].extend([t[(k + 1) % 3], t[(k + 2) % 3]]);
        }
    }
    for list in &mut lists {
        list.sort_unstable();
        list.dedup();
    }
    lists
}

/// Evens out the vertices along the surface and keeps them on the zero surface of `field`.
pub fn relax(surface: &mut Surface, field: &impl Fn(DVec3) -> f64, rounds: usize) {
    let lists = neighbors(surface.positions.len(), &surface.triangles);
    for _ in 0..rounds {
        let old = surface.positions.clone();
        for (i, p) in surface.positions.iter_mut().enumerate() {
            if lists[i].is_empty() {
                continue;
            }
            let sum: DVec3 = lists[i].iter().map(|&j| old[j as usize]).sum();
            let step = sum / lists[i].len() as f64 - *p;
            let n = normal(field, *p);
            *p += 0.5 * (step - n * step.dot(n));
            for _ in 0..2 {
                *p -= normal(field, *p) * field(*p);
            }
        }
    }
}

/// Removes every triangle for which `keep` is false, then every loose piece of less than a tenth of the
/// remaining vertices.
pub fn cut(surface: &Surface, keep: &impl Fn([DVec3; 3]) -> bool) -> Surface {
    let mut triangles: Vec<[u32; 3]> = surface
        .triangles
        .iter()
        .filter(|t| keep(t.map(|i| surface.positions[i as usize])))
        .copied()
        .collect();
    let lists = neighbors(surface.positions.len(), &triangles);
    let mut piece = vec![usize::MAX; lists.len()];
    let mut sizes = Vec::new();
    for start in 0..lists.len() {
        if piece[start] != usize::MAX || lists[start].is_empty() {
            continue;
        }
        let id = sizes.len();
        let mut stack = vec![start];
        let mut size = 0_usize;
        piece[start] = id;
        while let Some(i) = stack.pop() {
            size += 1;
            for &j in &lists[i] {
                if piece[j as usize] == usize::MAX {
                    piece[j as usize] = id;
                    stack.push(j as usize);
                }
            }
        }
        sizes.push(size);
    }
    let total: usize = sizes.iter().sum();
    triangles.retain(|t| sizes[piece[t[0] as usize]] * 10 >= total);

    let mut remap = vec![u32::MAX; surface.positions.len()];
    let mut result = Surface::default();
    for t in triangles {
        result.triangles.push(t.map(|i| {
            let slot = &mut remap[i as usize];
            if *slot == u32::MAX {
                *slot = result.positions.len() as u32;
                result.positions.push(surface.positions[i as usize]);
            }
            *slot
        }));
    }
    result
}

/// Edges that belong to one triangle, as sorted vertex pairs, and hinges `[a, b, u, v]` of the edges that
/// belong to two: `u`-`v` is the edge as the triangle of `a` runs through it.
pub fn edges(triangles: &[[u32; 3]]) -> (Vec<[u32; 2]>, Vec<[u32; 4]>) {
    let mut map: BTreeMap<[u32; 2], Vec<[u32; 3]>> = BTreeMap::new();
    for t in triangles {
        for k in 0..3 {
            let (u, v, opposite) = (t[k], t[(k + 1) % 3], t[(k + 2) % 3]);
            map.entry([u.min(v), u.max(v)])
                .or_default()
                .push([u, v, opposite]);
        }
    }
    let mut boundary = Vec::new();
    let mut hinges = Vec::new();
    for (edge, uses) in map {
        match uses[..] {
            [_] => boundary.push(edge),
            [first, second] => hinges.push([first[2], second[2], first[0], first[1]]),
            _ => {}
        }
    }
    (boundary, hinges)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sphere_is_closed_and_faces_outward() {
        let field = |p: DVec3| p.length() - 0.3;
        let mut s = extract(&field, DVec3::splat(-0.41), DVec3::splat(0.41), 0.1);
        relax(&mut s, &field, 6);
        assert!(s.positions.len() > 50);
        let (boundary, hinges) = edges(&s.triangles);
        assert!(boundary.is_empty());
        assert_eq!(hinges.len() * 2, s.triangles.len() * 3);
        for t in &s.triangles {
            let [a, b, c] = t.map(|i| s.positions[i as usize]);
            assert!((b - a).cross(c - a).dot(a + b + c) > 0.0);
        }
        for p in &s.positions {
            assert!(field(*p).abs() < 1e-6);
        }
        let half = cut(&s, &|t| t.iter().all(|p| p.y > 0.0));
        assert!(half.positions.len() * 3 < s.positions.len() * 2);
        assert!(!edges(&half.triangles).0.is_empty());
    }
}
