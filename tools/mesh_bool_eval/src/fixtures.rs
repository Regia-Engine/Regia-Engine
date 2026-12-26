//! Small analytic solids and a subdivided hull timing fixture.
use crate::Mesh;
use std::collections::BTreeMap;

/// Analytic operands and expected union, difference, intersection volumes.
pub struct Case {
    /// Stable fixture name.
    pub name: &'static str,
    /// First operand.
    pub a: Mesh,
    /// Second operand.
    pub b: Mesh,
    /// Expected volumes in operation order.
    pub volumes: [f64; 3],
}

/// Make a closed box, sharing vertices by integer grid coordinates.
pub fn grid_box(lo: [f64; 3], hi: [f64; 3], steps: [u32; 3]) -> Mesh {
    let mut mesh = Mesh::default();
    let mut vertices = BTreeMap::new();
    for axis in 0..3 {
        let u = (axis + 1) % 3;
        let v = (axis + 2) % 3;
        for side in 0..2 {
            for j in 0..steps[v] {
                for i in 0..steps[u] {
                    let mut ids = [0; 4];
                    for (corner, (du, dv)) in [(0, 0), (1, 0), (1, 1), (0, 1)].into_iter().enumerate() {
                        let mut key = [0; 3];
                        key[axis] = side * steps[axis];
                        key[u] = i + du;
                        key[v] = j + dv;
                        ids[corner] = *vertices.entry(key).or_insert_with(|| {
                            let id = mesh.positions.len() as u32;
                            mesh.positions.push(std::array::from_fn(|k| {
                                lo[k] + (hi[k] - lo[k]) * f64::from(key[k]) / f64::from(steps[k])
                            }));
                            id
                        });
                    }
                    let [a, b, c, d] = ids;
                    let mut pair = [[a, b, c], [a, c, d]];
                    if side == 0 {
                        for t in &mut pair {
                            t.swap(1, 2);
                        }
                    }
                    mesh.triangles.extend(pair);
                    mesh.faces.extend([axis as u32 * 2 + side + 100; 2]);
                }
            }
        }
    }
    mesh
}

fn cube(lo: [f64; 3], hi: [f64; 3]) -> Mesh {
    grid_box(lo, hi, [1; 3])
}
fn box_volume(lo: [f64; 3], hi: [f64; 3]) -> f64 {
    (hi[0] - lo[0]) * (hi[1] - lo[1]) * (hi[2] - lo[2])
}
fn boxes(name: &'static str, a: ([f64; 3], [f64; 3]), b: ([f64; 3], [f64; 3])) -> Case {
    let va = box_volume(a.0, a.1);
    let vb = box_volume(b.0, b.1);
    let intersection = (0..3)
        .map(|k| (a.1[k].min(b.1[k]) - a.0[k].max(b.0[k])).max(0.))
        .product::<f64>();
    Case {
        name,
        a: cube(a.0, a.1),
        b: cube(b.0, b.1),
        volumes: [va + vb - intersection, va - intersection, intersection],
    }
}
fn append(a: &mut Mesh, b: &Mesh, reverse: bool) {
    let offset = a.positions.len() as u32;
    a.positions.extend_from_slice(&b.positions);
    a.triangles.extend(b.triangles.iter().map(|t| {
        let mut t = t.map(|i| i + offset);
        if reverse {
            t.swap(1, 2);
        }
        t
    }));
    a.faces.extend(b.faces.iter().map(|id| id + 1000));
}

/// Twenty cases cover contact, cancellation, cavities and thin geometry.
pub fn cases() -> Vec<Case> {
    let unit = ([0.; 3], [1.; 3]);
    let mut out = vec![
        boxes("overlap", unit, ([0.25, 0.375, 0.5], [1.25, 1.375, 1.5])),
        boxes("coplanar_same", unit, ([0.5, 0., 0.], [1.5, 1., 1.])),
        boxes("coplanar_opposite", unit, ([1., 0.25, 0.25], [2., 0.75, 0.75])),
        boxes("touching_face", unit, ([1., 0., 0.], [2., 1., 1.])),
        boxes("touching_edge", unit, ([1., 1., 0.], [2., 2., 1.])),
        boxes("touching_vertex", unit, ([1.; 3], [2.; 3])),
        boxes("flush_cutter", unit, ([0.25, 0.25, 0.5], [0.75, 0.75, 1.])),
        boxes("nested", unit, ([0.25; 3], [0.75; 3])),
        boxes("disjoint", unit, ([2.; 3], [3.; 3])),
        boxes("identical", unit, unit),
        boxes("thin_sliver", unit, ([1. - 1e-7, 0., 0.], [2., 1., 1.])),
        boxes("through_hole", unit, ([0.25, 0.25, -1.], [0.75, 0.75, 2.])),
        boxes("cross_cut", unit, ([-1., 0.25, 0.25], [2., 0.75, 0.75])),
        boxes("small_scale", ([0.; 3], [1e-4; 3]), ([0.5e-4; 3], [1.5e-4; 3])),
        boxes(
            "translated",
            ([1e5; 3], [1e5 + 1.; 3]),
            ([1e5 + 0.25; 3], [1e5 + 1.25; 3]),
        ),
        boxes("retriangulated", unit, unit),
    ];
    out[15].b = grid_box([0.; 3], [1.; 3], [2, 3, 4]);
    let mut shell = cube([0.; 3], [3.; 3]);
    append(&mut shell, &cube([1.; 3], [2.; 3]), true);
    out.push(Case {
        name: "hollow_shell",
        a: shell,
        b: cube([1.25; 3], [1.75; 3]),
        volumes: [26.125, 26., 0.],
    });
    let mut islands = cube([0.; 3], [1.; 3]);
    append(&mut islands, &cube([2., 0., 0.], [3., 1., 1.]), false);
    out.push(Case {
        name: "disconnected",
        a: islands,
        b: cube([0.5, -0.5, -0.5], [2.5, 1.5, 1.5]),
        volumes: [9., 1., 1.],
    });
    let mut oblique = boxes("oblique", unit, ([0.25; 3], [1.25; 3]));
    // An exactly representable shear preserves volume while avoiding axis-aligned intersections.
    for mesh in [&mut oblique.a, &mut oblique.b] {
        for p in &mut mesh.positions {
            p[0] += 0.5 * p[1];
            p[2] += 0.25 * p[1];
        }
    }
    out.push(oblique);
    let mut diagonal = boxes("shared_diagonal", unit, ([0.5, 0.5, 0.], [1.5, 1.5, 1.]));
    diagonal.a = grid_box([0.; 3], [1.; 3], [2; 3]);
    out.push(diagonal);
    out
}

/// Two intersecting boxes with exactly 200,000 triangles per operand.
pub fn large() -> Case {
    Case {
        name: "hull_200k_pair",
        a: grid_box([0.; 3], [1.; 3], [100, 100, 200]),
        b: grid_box([0.25, 0.375, 0.5], [1.25, 1.375, 1.5], [100, 100, 200]),
        volumes: [1.765625, 0.765625, 0.234375],
    }
}

/// Additional nonparallel and oblique contact cases, beyond the fixed acceptance set.
pub fn extended() -> Vec<Case> {
    let tetra = Mesh {
        positions: vec![[0., 0., 0.], [1.5, 0., 0.], [0., 1.5, 0.], [0., 0., 1.5]],
        triangles: vec![[0, 2, 1], [0, 1, 3], [0, 3, 2], [1, 2, 3]],
        faces: vec![200, 201, 202, 203],
    };
    let mut output = vec![Case {
        name: "inclined_tetrahedron",
        a: cube([0.; 3], [1.; 3]),
        b: tetra,
        volumes: [1.0625, 0.5, 0.5],
    }];
    for mut case in cases() {
        // A rational orthogonal transform gives oblique planes without platform trigonometry.
        for mesh in [&mut case.a, &mut case.b] {
            for p in &mut mesh.positions {
                let [x, y, z] = *p;
                *p = [(3. * x - 4. * y) / 5., (4. * x + 3. * y) / 5., z];
            }
        }
        output.push(case);
    }
    output
}
