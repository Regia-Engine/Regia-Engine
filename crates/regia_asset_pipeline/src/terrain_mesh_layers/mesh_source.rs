// SPDX-License-Identifier: MPL-2.0
//! `Gltf` and `Collision` sources of terrain mesh layers (spec 26 § 2a.9, ADR-10738).
//!
//! Both read a binary glTF in the map frame (world metres, no axis conversion, the cliff shells'
//! rule, ADR-8597). The layer's canonical triangles are:
//!
//! - `Gltf { node, collision_node }`: the subtree of `collision_node` when it is named, else the
//!   subtree of `node`, else the whole default scene (spec 26 § 2a.9: "without the node, LOD 0 is
//!   canonical");
//! - `Collision`: the whole default scene (the collision triangles are exported as glTF, spec 26
//!   § 2).
//!
//! A blocker of such a layer names, in its `passage` field, the glTF node that holds its plug
//! (its subtree). Plug subtrees are left out of the canonical triangles. Node transforms are
//! composed in `f64` from the root; a mirroring transform (negative determinant) flips the winding
//! back. Only `Triangles` primitives are read; any other mode is an error, as is a buffer outside
//! the binary chunk.
//!
//! **Mouths.** A boundary edge of the welded (millimetre) canonical mesh is an edge of exactly one
//! triangle. Boundary edges chain into loops (`regia_terrain::mesh_layer::volume::chain_loops`,
//! ADR-10071's rule); a loop whose every vertex lies within the layer's `max_stitch_gap_m` of the
//! LOD-0 ground is a mouth loop. The layer's `fills` take the mouth loops in `(z, x)` order, and a
//! loop's XZ polygon is the hole's footprint, as for a `Volume` layer's clip loops.

use std::collections::BTreeMap;

/// One canonical triangle in metres.
pub(super) type Tri = [[f32; 3]; 3];

/// The triangles a mesh source gives: the canonical ones and one list per plug node.
#[derive(Debug, Default)]
pub(super) struct MeshSourceTriangles {
    /// The canonical triangles, in scene order.
    pub canonical: Vec<Tri>,
    /// Per requested plug node, its subtree's triangles.
    pub plugs: Vec<Vec<Tri>>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Target {
    Skip,
    Canonical,
    Plug(usize),
}

type Mat = [[f64; 4]; 4];

const IDENTITY: Mat = [
    [1.0, 0.0, 0.0, 0.0],
    [0.0, 1.0, 0.0, 0.0],
    [0.0, 0.0, 1.0, 0.0],
    [0.0, 0.0, 0.0, 1.0],
];

/// `a * b`, both column-major (`m[column][row]`, glTF's layout).
fn mul(a: &Mat, b: &Mat) -> Mat {
    let mut out = [[0.0; 4]; 4];
    for (c, col) in out.iter_mut().enumerate() {
        for (r, v) in col.iter_mut().enumerate() {
            *v = (0..4).map(|k| a[k][r] * b[c][k]).sum();
        }
    }
    out
}

fn apply(m: &Mat, p: [f32; 3]) -> [f32; 3] {
    let p = p.map(f64::from);
    [0, 1, 2].map(|r| (m[0][r] * p[0] + m[1][r] * p[1] + m[2][r] * p[2] + m[3][r]) as f32)
}

/// The determinant of the upper 3x3.
fn det3(m: &Mat) -> f64 {
    m[0][0] * (m[1][1] * m[2][2] - m[2][1] * m[1][2]) - m[1][0] * (m[0][1] * m[2][2] - m[2][1] * m[0][2])
        + m[2][0] * (m[0][1] * m[1][2] - m[1][1] * m[0][2])
}

struct Walk<'a> {
    blob: Option<&'a [u8]>,
    canonical_node: Option<&'a str>,
    plug_nodes: &'a [&'a str],
    found: BTreeMap<&'a str, u32>,
    out: MeshSourceTriangles,
}

impl<'a> Walk<'a> {
    fn node(&mut self, node: &gltf::Node<'_>, parent: &Mat, mut target: Target) -> Result<(), String> {
        let local = node.transform().matrix().map(|c| c.map(f64::from));
        let world = mul(parent, &local);
        if let Some(name) = node.name() {
            if let Some(i) = self.plug_nodes.iter().position(|p| *p == name) {
                *self.found.entry(self.plug_nodes[i]).or_default() += 1;
                target = Target::Plug(i);
            } else if let Some(c) = self.canonical_node.filter(|c| *c == name) {
                *self.found.entry(c).or_default() += 1;
                target = Target::Canonical;
            }
        }
        if target != Target::Skip
            && let Some(mesh) = node.mesh()
        {
            let tris = self.mesh(&mesh, &world)?;
            match target {
                Target::Canonical => self.out.canonical.extend(tris),
                Target::Plug(i) => self.out.plugs[i].extend(tris),
                Target::Skip => {}
            }
        }
        for child in node.children() {
            self.node(&child, &world, target)?;
        }
        Ok(())
    }

    fn mesh(&self, mesh: &gltf::Mesh<'_>, world: &Mat) -> Result<Vec<Tri>, String> {
        let flip = det3(world) < 0.0;
        let mut out = Vec::new();
        for prim in mesh.primitives() {
            if prim.mode() != gltf::mesh::Mode::Triangles {
                return Err(format!(
                    "mesh {} has a {:?} primitive; only triangles are read",
                    mesh.index(),
                    prim.mode()
                ));
            }
            let blob = self.blob;
            let reader = prim.reader(|b| match b.source() {
                gltf::buffer::Source::Bin => blob,
                gltf::buffer::Source::Uri(_) => None,
            });
            let Some(read) = reader.read_positions() else {
                return Err(format!(
                    "mesh {} has no positions in the binary chunk (write a .glb)",
                    mesh.index()
                ));
            };
            let positions: Vec<[f32; 3]> = read.map(|p| apply(world, p)).collect();
            let count = positions.len() as u32;
            let indices: Vec<u32> = match reader.read_indices() {
                Some(i) => i.into_u32().collect(),
                None => (0..count).collect(),
            };
            for t in indices.as_chunks::<3>().0 {
                let Some(v) = t
                    .iter()
                    .map(|&i| positions.get(i as usize).copied())
                    .collect::<Option<Vec<[f32; 3]>>>()
                else {
                    return Err(format!("mesh {} has an index out of range", mesh.index()));
                };
                out.push(if flip {
                    [v[0], v[2], v[1]]
                } else {
                    [v[0], v[1], v[2]]
                });
            }
        }
        Ok(out)
    }
}

/// Reads the canonical and plug triangles of a binary glTF (module docs). `canonical_node`
/// `None` takes the whole default scene less the plug subtrees.
///
/// # Errors
///
/// A text that names what is wrong: the file does not parse, a named node is missing or used
/// twice, a primitive is not triangles or reads outside the binary chunk.
pub(super) fn read_glb_triangles(
    bytes: &[u8],
    canonical_node: Option<&str>,
    plug_nodes: &[&str],
) -> Result<MeshSourceTriangles, String> {
    if canonical_node.is_some_and(|c| plug_nodes.contains(&c)) {
        return Err("a plug node is also the canonical node".to_owned());
    }
    let gltf = gltf::Gltf::from_slice(bytes).map_err(|e| format!("not a binary glTF: {e}"))?;
    let scene = gltf
        .document
        .default_scene()
        .or_else(|| gltf.document.scenes().next())
        .ok_or_else(|| "the glTF has no scene".to_owned())?;
    let mut walk = Walk {
        blob: gltf.blob.as_deref(),
        canonical_node,
        plug_nodes,
        found: BTreeMap::new(),
        out: MeshSourceTriangles {
            canonical: Vec::new(),
            plugs: vec![Vec::new(); plug_nodes.len()],
        },
    };
    let root = if canonical_node.is_some() {
        Target::Skip
    } else {
        Target::Canonical
    };
    for node in scene.nodes() {
        walk.node(&node, &IDENTITY, root)?;
    }
    for name in canonical_node.iter().chain(plug_nodes) {
        match walk.found.get(name).copied().unwrap_or(0) {
            0 => return Err(format!("no node `{name}` in the default scene")),
            1 => {}
            n => return Err(format!("{n} nodes are named `{name}`")),
        }
    }
    Ok(walk.out)
}

/// The boundary loops of the welded millimetre mesh that lie on the ground (module docs), each as
/// metre points in `chain_loops`' order, and the number of boundary chains that do not close.
pub(super) fn mouth_loops(
    triangles: &[[[i32; 3]; 3]],
    ground: &dyn Fn(f64, f64) -> f64,
    within_m: f64,
) -> (Vec<Vec<[f32; 3]>>, u32) {
    // Undirected edge -> how many triangles use it.
    let mut edges: BTreeMap<([i32; 3], [i32; 3]), u32> = BTreeMap::new();
    for t in triangles {
        if t[0] == t[1] || t[1] == t[2] || t[0] == t[2] {
            continue;
        }
        for e in 0..3 {
            let (a, b) = (t[e], t[(e + 1) % 3]);
            *edges.entry(if a <= b { (a, b) } else { (b, a) }).or_default() += 1;
        }
    }
    let m = |p: [i32; 3]| p.map(|c| c as f32 / 1000.0);
    let segments: Vec<[[f32; 3]; 2]> = edges
        .iter()
        .filter(|(_, n)| **n == 1)
        .map(|((a, b), _)| [m(*a), m(*b)])
        .collect();
    let (loops, open) = regia_terrain::mesh_layer::volume::chain_loops(&segments);
    let on_ground = |l: &Vec<[f32; 3]>| {
        l.iter().all(|p| {
            let g = ground(f64::from(p[0]), f64::from(p[2]));
            (f64::from(p[1]) - g).abs() <= within_m
        })
    };
    (loops.into_iter().filter(on_ground).collect(), open)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn transforms_compose_and_mirrors_keep_the_winding() {
        let t = [
            [1.0, 0.0, 0.0, 0.0],
            [0.0, 1.0, 0.0, 0.0],
            [0.0, 0.0, 1.0, 0.0],
            [2.0, 3.0, 4.0, 1.0],
        ];
        let s = [
            [-1.0, 0.0, 0.0, 0.0],
            [0.0, 1.0, 0.0, 0.0],
            [0.0, 0.0, 1.0, 0.0],
            [0.0, 0.0, 0.0, 1.0],
        ];
        let ts = mul(&t, &s);
        assert_eq!(apply(&ts, [1.0, 1.0, 1.0]), [1.0, 4.0, 5.0]);
        assert!(det3(&ts) < 0.0);
        assert!(det3(&t) > 0.0);
    }

    #[test]
    fn an_open_box_rim_on_the_ground_is_one_mouth_loop() {
        // A 2 m square pit: floor at -2 m, four walls up to the ground at 0, open top.
        let c = |x: i32, y: i32, z: i32| [x * 1000, y * 1000, z * 1000];
        let quad = |a, b, c2, d| [[a, b, c2], [a, c2, d]];
        let mut tris = Vec::new();
        tris.extend(quad(c(0, -2, 0), c(0, -2, 2), c(2, -2, 2), c(2, -2, 0)));
        tris.extend(quad(c(0, -2, 0), c(2, -2, 0), c(2, 0, 0), c(0, 0, 0)));
        tris.extend(quad(c(2, -2, 0), c(2, -2, 2), c(2, 0, 2), c(2, 0, 0)));
        tris.extend(quad(c(2, -2, 2), c(0, -2, 2), c(0, 0, 2), c(2, 0, 2)));
        tris.extend(quad(c(0, -2, 2), c(0, -2, 0), c(0, 0, 0), c(0, 0, 2)));
        let (loops, open) = mouth_loops(&tris, &|_, _| 0.0, 0.01);
        assert_eq!(open, 0);
        assert_eq!(loops.len(), 1);
        assert!(loops[0].iter().all(|p| p[1] == 0.0), "{:?}", loops[0]);
        // With the ground 1 m lower the rim is off it: no mouth loop.
        let (loops, _) = mouth_loops(&tris, &|_, _| -1.0, 0.01);
        assert!(loops.is_empty());
    }
}
