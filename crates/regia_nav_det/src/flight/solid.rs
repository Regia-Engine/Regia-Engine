// SPDX-License-Identifier: MPL-2.0
//! Interior classification for closed collision components (ADR-17345).

use std::collections::BTreeMap;

type Triangle = [[i32; 3]; 3];

/// A closed edge-connected shell. Test components independently so intersecting solids unite.
#[derive(Debug)]
pub(super) struct Shell {
    min: [i64; 3],
    max: [i64; 3],
    faces: Vec<Triangle>,
}

fn edges([a, b, c]: Triangle) -> [([i32; 3], [i32; 3]); 3] {
    [(a, b), (b, c), (c, a)].map(|(u, v)| (u.min(v), u.max(v)))
}

/// Classify the whole input before binning. Even a tile with no surface triangles can be solid.
pub(super) fn closed_shells(triangles: &[Triangle]) -> Vec<Shell> {
    let mut incident = BTreeMap::<_, Vec<usize>>::new();
    for (i, &triangle) in triangles.iter().enumerate() {
        for edge in edges(triangle) {
            incident.entry(edge).or_default().push(i);
        }
    }
    let mut seen = vec![false; triangles.len()];
    let mut shells = Vec::new();
    let mut stack = Vec::new();
    for seed in 0..triangles.len() {
        if seen[seed] {
            continue;
        }
        seen[seed] = true;
        stack.push(seed);
        let mut closed = true;
        let mut shell = Shell {
            min: [i64::MAX; 3],
            max: [i64::MIN; 3],
            faces: Vec::new(),
        };
        while let Some(index) = stack.pop() {
            let triangle = triangles[index];
            for edge in edges(triangle) {
                let adjacent = &incident[&edge];
                // An open boundary or a non-manifold edge has no unambiguous interior.
                if adjacent.len() != 2 || edge.0 == edge.1 {
                    closed = false;
                    continue;
                }
                for &other in adjacent {
                    if !seen[other] {
                        seen[other] = true;
                        stack.push(other);
                    }
                }
            }
            for vertex in triangle {
                for (axis, v) in vertex.into_iter().enumerate() {
                    shell.min[axis] = shell.min[axis].min(i64::from(v));
                    shell.max[axis] = shell.max[axis].max(i64::from(v));
                }
            }
            if projected_area(triangle[0], triangle[1], triangle[2].map(i64::from)) != 0 {
                shell.faces.push(triangle);
            }
        }
        if closed && !shell.faces.is_empty() {
            shells.push(shell);
        }
    }
    shells
}

impl Shell {
    pub(super) fn overlaps(&self, lo: [i64; 3], hi: [i64; 3]) -> bool {
        (0..3).all(|k| self.min[k] < hi[k] && self.max[k] > lo[k])
    }

    pub(super) fn contains(&self, p: [i64; 3]) -> bool {
        if !(0..3).all(|k| self.min[k] < p[k] && p[k] < self.max[k]) {
            return false;
        }
        self.faces.iter().fold(false, |odd, &face| odd ^ crosses(face, p))
    }
}

/// Signed doubled area in the YZ projection of the positive X ray.
fn projected_area(a: [i32; 3], b: [i32; 3], p: [i64; 3]) -> i128 {
    let dy = i128::from(b[1]) - i128::from(a[1]);
    let dz = i128::from(b[2]) - i128::from(a[2]);
    dy * (i128::from(p[2]) - i128::from(a[2])) - dz * (i128::from(p[1]) - i128::from(a[1]))
}

fn crosses([a, mut b, mut c]: Triangle, p: [i64; 3]) -> bool {
    // Normalize projected winding. The half-open edge rule assigns a shared diagonal to
    // exactly one triangle and counts a tangential fold either twice or zero times.
    if projected_area(a, b, c.map(i64::from)) < 0 {
        std::mem::swap(&mut b, &mut c);
    }
    let mut distance = 0i128;
    for (u, v, opposite) in [(a, b, c), (b, c, a), (c, a, b)] {
        let weight = projected_area(u, v, p);
        if weight < 0 || (weight == 0 && (u[1], u[2]) >= (v[1], v[2])) {
            return false;
        }
        // Barycentric X distance times positive projected area, with no division.
        distance += weight * (i128::from(opposite[0]) - i128::from(p[0]));
    }
    distance > 0
}
