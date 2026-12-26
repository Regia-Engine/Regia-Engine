// SPDX-License-Identifier: MPL-2.0
//! A small glTF tree with ten `collision_capsule_*` proxies: four trunk rings, and branches whose
//! capsules sit under tilted, scaled and nested branch nodes. The expected world capsules are
//! computed here in `f64` straight from the node tree, without the importer's matrix code.

/// A quaternion, `[x, y, z, w]`.
pub type Quat64 = [f64; 4];

/// A capsule proxy mesh, in its node's frame: centred on the origin, along the local `axis`.
#[derive(Clone, Copy)]
pub struct ProxyCapsule {
    /// 0 = X, 1 = Y, 2 = Z.
    pub axis: usize,
    /// Half length of the straight part.
    pub half_height: f64,
    pub radius: f64,
}

/// What a node draws or stands for.
#[derive(Clone, Copy)]
pub enum Shape {
    Empty,
    /// A drawn square pole along local Y from 0 to `.1`, half width `.0`.
    Wood(f64, f64),
    Proxy(ProxyCapsule),
}

/// One node of the fixture tree.
#[derive(Clone)]
pub struct PlantNode {
    pub name: &'static str,
    pub translation: [f64; 3],
    pub rotation: Quat64,
    pub scale: [f64; 3],
    pub shape: Shape,
    pub children: Vec<PlantNode>,
}

/// Where a proxy must end up: the two ends of its segment and its radius.
#[derive(Clone, Copy, Debug)]
pub struct WorldCapsule {
    pub node: &'static str,
    pub a: [f64; 3],
    pub b: [f64; 3],
    pub radius: f64,
}

impl WorldCapsule {
    pub fn middle(&self) -> [f64; 3] {
        [0, 1, 2].map(|k| 0.5 * (self.a[k] + self.b[k]))
    }

    /// Unit direction from `a` to `b`.
    pub fn direction(&self) -> [f64; 3] {
        let d = sub(self.b, self.a);
        let l = dot(d, d).sqrt();
        d.map(|v| v / l)
    }

    /// The capsule moved by `map` (a rigid motion with a uniform `scale`).
    pub fn mapped(&self, map: impl Fn([f64; 3]) -> [f64; 3], scale: f64) -> Self {
        Self {
            a: map(self.a),
            b: map(self.b),
            radius: self.radius * scale,
            ..*self
        }
    }
}

pub fn sub(a: [f64; 3], b: [f64; 3]) -> [f64; 3] {
    [a[0] - b[0], a[1] - b[1], a[2] - b[2]]
}

pub fn dot(a: [f64; 3], b: [f64; 3]) -> f64 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}

/// Distance between the segments `p0..p1` and `q0..q1`, by golden-section search over the first
/// (the distance to a segment is convex along a line).
pub fn segment_distance(p0: [f64; 3], p1: [f64; 3], q0: [f64; 3], q1: [f64; 3]) -> f64 {
    let point = |t: f64| [0, 1, 2].map(|k| p0[k] + (p1[k] - p0[k]) * t);
    let to_q = |p: [f64; 3]| {
        let d = sub(q1, q0);
        let t = (dot(sub(p, q0), d) / dot(d, d).max(1e-12)).clamp(0.0, 1.0);
        let e = sub(p, [0, 1, 2].map(|k| q0[k] + d[k] * t));
        dot(e, e).sqrt()
    };
    let (mut lo, mut hi) = (0.0, 1.0);
    let g = 0.618_033_988_749_894_9;
    for _ in 0..90 {
        let (m, n) = (hi - g * (hi - lo), lo + g * (hi - lo));
        if to_q(point(m)) <= to_q(point(n)) {
            hi = n;
        } else {
            lo = m;
        }
    }
    to_q(point(0.5 * (lo + hi)))
}

/// The rotation of `degrees` about the coordinate axis `axis`.
pub fn turn(axis: usize, degrees: f64) -> Quat64 {
    let half = degrees.to_radians() * 0.5;
    let mut q = [0.0, 0.0, 0.0, half.cos()];
    q[axis] = half.sin();
    q
}

/// `a · b` (first `b`, then `a`).
pub fn mul(a: Quat64, b: Quat64) -> Quat64 {
    let [ax, ay, az, aw] = a;
    let [bx, by, bz, bw] = b;
    [
        aw * bx + ax * bw + ay * bz - az * by,
        aw * by - ax * bz + ay * bw + az * bx,
        aw * bz + ax * by - ay * bx + az * bw,
        aw * bw - ax * bx - ay * by - az * bz,
    ]
}

/// `v` turned by the unit quaternion `q`.
pub fn rotate(q: Quat64, v: [f64; 3]) -> [f64; 3] {
    let p = mul(mul(q, [v[0], v[1], v[2], 0.0]), [-q[0], -q[1], -q[2], q[3]]);
    [p[0], p[1], p[2]]
}

const UPRIGHT: Quat64 = [0.0, 0.0, 0.0, 1.0];

fn capsule(
    name: &'static str,
    translation: [f64; 3],
    rotation: Quat64,
    axis: usize,
    half_height: f64,
    radius: f64,
) -> PlantNode {
    PlantNode {
        name,
        translation,
        rotation,
        scale: [1.0; 3],
        shape: Shape::Proxy(ProxyCapsule {
            axis,
            half_height,
            radius,
        }),
        children: Vec::new(),
    }
}

/// The fixture: a 6 m tree. The low branch leaves the trunk at 3 m and the high one at 4.6 m, both
/// toward +X, so there is open air between them.
pub fn plant() -> PlantNode {
    let twig = PlantNode {
        name: "Twig_high",
        translation: [0.0, 2.2, 0.0],
        rotation: turn(0, 40.0),
        scale: [0.5; 3],
        shape: Shape::Wood(0.04, 2.0),
        // Along local X and sideways on the twig: the longest axis is not always Y.
        children: vec![capsule(
            "collision_capsule_high_twig",
            [0.0, 1.0, 0.0],
            turn(2, 90.0),
            0,
            0.8,
            0.1,
        )],
    };
    let low = PlantNode {
        name: "Branch_low",
        translation: [0.1, 3.0, 0.0],
        rotation: turn(2, -80.0),
        scale: [0.5; 3],
        shape: Shape::Wood(0.1, 5.0),
        children: vec![
            capsule("collision_capsule_low_0", [0.0, 1.0, 0.0], UPRIGHT, 1, 0.7, 0.2),
            capsule(
                "collision_capsule_low_1",
                [0.0, 2.8, 0.1],
                turn(0, 9.0),
                1,
                0.7,
                0.16,
            ),
            capsule(
                "collision_capsule_low_2",
                [0.1, 4.6, 0.3],
                turn(2, -7.0),
                1,
                0.7,
                0.12,
            ),
        ],
    };
    let mut squashed = capsule(
        "collision_capsule_high_1",
        [0.0, 1.7, 0.0],
        turn(0, -5.0),
        1,
        0.5,
        0.2,
    );
    // One unit proxy stretched to size on its own node, as exporters do.
    squashed.scale = [0.4, 0.9, 0.4];
    let high = PlantNode {
        name: "Branch_high",
        translation: [0.1, 4.6, 0.0],
        rotation: mul(turn(1, 25.0), turn(2, -65.0)),
        scale: [0.8; 3],
        shape: Shape::Empty,
        children: vec![
            capsule("collision_capsule_high_0", [0.0, 0.6, 0.0], UPRIGHT, 1, 0.5, 0.1),
            squashed,
            twig,
        ],
    };
    PlantNode {
        name: "Trunk",
        translation: [0.0; 3],
        rotation: UPRIGHT,
        scale: [1.0; 3],
        shape: Shape::Wood(0.18, 6.0),
        children: vec![
            capsule(
                "collision_capsule_trunk_0",
                [0.0, 0.8, 0.0],
                turn(2, 3.0),
                1,
                0.6,
                0.22,
            ),
            capsule(
                "collision_capsule_trunk_1",
                [0.0, 2.2, 0.0],
                turn(0, 4.0),
                1,
                0.6,
                0.2,
            ),
            capsule(
                "collision_capsule_trunk_2",
                [0.0, 3.6, 0.0],
                turn(2, -4.0),
                1,
                0.6,
                0.18,
            ),
            capsule(
                "collision_capsule_trunk_3",
                [0.0, 5.0, 0.0],
                turn(0, -3.0),
                1,
                0.6,
                0.16,
            ),
            low,
            high,
        ],
    }
}

/// Every proxy of `root` in the file's frame, in the order a depth-first walk meets them.
pub fn world_capsules(root: &PlantNode) -> Vec<WorldCapsule> {
    fn walk(
        node: &PlantNode,
        to_world: &dyn Fn([f64; 3]) -> [f64; 3],
        scale: f64,
        out: &mut Vec<WorldCapsule>,
    ) {
        let local = |p: [f64; 3]| {
            let scaled = [0, 1, 2].map(|k| p[k] * node.scale[k]);
            let turned = rotate(node.rotation, scaled);
            to_world([0, 1, 2].map(|k| turned[k] + node.translation[k]))
        };
        if let Shape::Proxy(c) = node.shape {
            // The proxy's radius follows the cross scale; the end caps keep that radius, so the
            // straight part takes the rest of the stretched length.
            let across = node.scale[(c.axis + 1) % 3];
            let along = node.scale[c.axis];
            let radius = c.radius * across;
            let half = (c.half_height + c.radius) * along - radius;
            let mut end = [0.0; 3];
            end[c.axis] = half / along;
            out.push(WorldCapsule {
                node: node.name,
                a: local(end.map(|v: f64| -v)),
                b: local(end),
                radius: radius * scale,
            });
        }
        for child in &node.children {
            // Only a leaf may scale unevenly: a rotated child of such a node would be sheared.
            assert!(node.scale.iter().all(|s| *s == node.scale[0]), "{}", node.name);
            walk(child, &local, scale * node.scale[0], out);
        }
    }
    let mut out = Vec::new();
    walk(root, &|p| p, 1.0, &mut out);
    out
}

/// A capsule proxy as a mesh: a ring of four vertices at each end of the straight part and a tip
/// at each pole, so its longest half extent and its radius are exact.
fn proxy_mesh(c: ProxyCapsule) -> (Vec<[f32; 3]>, Vec<u16>) {
    let (u, v) = ((c.axis + 1) % 3, (c.axis + 2) % 3);
    let mut positions = Vec::new();
    for end in [-1.0, 1.0] {
        for (du, dv) in [(1.0, 0.0), (0.0, 1.0), (-1.0, 0.0), (0.0, -1.0)] {
            let mut p = [0.0f32; 3];
            p[c.axis] = (end * c.half_height) as f32;
            p[u] = (du * c.radius) as f32;
            p[v] = (dv * c.radius) as f32;
            positions.push(p);
        }
    }
    for end in [-1.0, 1.0] {
        let mut p = [0.0f32; 3];
        p[c.axis] = (end * (c.half_height + c.radius)) as f32;
        positions.push(p);
    }
    let mut indices = Vec::new();
    for i in 0..4u16 {
        let j = (i + 1) % 4;
        indices.extend([i, j, 4 + j, i, 4 + j, 4 + i, 8, j, i, 9, 4 + i, 4 + j]);
    }
    (positions, indices)
}

fn wood_mesh(half: f64, length: f64) -> (Vec<[f32; 3]>, Vec<u16>) {
    let (h, l) = (half as f32, length as f32);
    let positions = [0.0, l]
        .into_iter()
        .flat_map(|y| [[-h, y, -h], [h, y, -h], [h, y, h], [-h, y, h]])
        .collect();
    let mut indices = vec![0, 1, 2, 0, 2, 3, 4, 6, 5, 4, 7, 6];
    for i in 0..4u16 {
        let j = (i + 1) % 4;
        indices.extend([i, 4 + i, 4 + j, i, 4 + j, j]);
    }
    (positions, indices)
}

#[derive(Default)]
struct Writer {
    bin: Vec<u8>,
    views: Vec<String>,
    accessors: Vec<String>,
    meshes: Vec<String>,
    nodes: Vec<String>,
}

impl Writer {
    fn mesh(&mut self, (positions, indices): (Vec<[f32; 3]>, Vec<u16>)) -> usize {
        let (mut lo, mut hi) = ([f32::MAX; 3], [f32::MIN; 3]);
        let start = self.bin.len();
        for p in &positions {
            for k in 0..3 {
                lo[k] = lo[k].min(p[k]);
                hi[k] = hi[k].max(p[k]);
                self.bin.extend_from_slice(&p[k].to_le_bytes());
            }
        }
        self.view(start, 34962);
        self.accessors.push(format!(
            r#"{{"bufferView":{},"componentType":5126,"count":{},"type":"VEC3","min":{lo:?},"max":{hi:?}}}"#,
            self.views.len() - 1,
            positions.len(),
        ));
        let start = self.bin.len();
        for i in &indices {
            self.bin.extend_from_slice(&i.to_le_bytes());
        }
        self.view(start, 34963);
        self.accessors.push(format!(
            r#"{{"bufferView":{},"componentType":5123,"count":{},"type":"SCALAR"}}"#,
            self.views.len() - 1,
            indices.len()
        ));
        self.meshes.push(format!(
            r#"{{"primitives":[{{"attributes":{{"POSITION":{}}},"indices":{},"mode":4}}]}}"#,
            self.accessors.len() - 2,
            self.accessors.len() - 1
        ));
        self.meshes.len() - 1
    }

    fn view(&mut self, start: usize, target: u32) {
        self.views.push(format!(
            r#"{{"buffer":0,"byteOffset":{start},"byteLength":{},"target":{target}}}"#,
            self.bin.len() - start
        ));
        while !self.bin.len().is_multiple_of(4) {
            self.bin.push(0);
        }
    }

    /// Writes `node` after its children and returns its index.
    fn node(&mut self, node: &PlantNode) -> usize {
        let children: Vec<usize> = node.children.iter().map(|c| self.node(c)).collect();
        let mut entry = format!(
            r#""name":"{}","translation":{:?},"rotation":{:?},"scale":{:?}"#,
            node.name, node.translation, node.rotation, node.scale
        );
        let mesh = match node.shape {
            Shape::Empty => None,
            Shape::Wood(half, length) => Some(wood_mesh(half, length)),
            Shape::Proxy(c) => Some(proxy_mesh(c)),
        };
        if let Some(mesh) = mesh {
            let index = self.mesh(mesh);
            entry.push_str(&format!(r#","mesh":{index}"#));
        }
        if !children.is_empty() {
            entry.push_str(&format!(r#","children":{children:?}"#));
        }
        self.nodes.push(format!("{{{entry}}}"));
        self.nodes.len() - 1
    }
}

/// `root` as a GLB 2.0.
pub fn plant_glb(root: &PlantNode) -> Vec<u8> {
    let mut w = Writer::default();
    let scene = w.node(root);
    let mut json = format!(
        r#"{{"asset":{{"version":"2.0"}},"scene":0,"scenes":[{{"nodes":[{scene}]}}],"nodes":[{}],"meshes":[{}],"accessors":[{}],"bufferViews":[{}],"buffers":[{{"byteLength":{}}}]}}"#,
        w.nodes.join(","),
        w.meshes.join(","),
        w.accessors.join(","),
        w.views.join(","),
        w.bin.len()
    )
    .into_bytes();
    while !json.len().is_multiple_of(4) {
        json.push(b' ');
    }
    let mut out = Vec::new();
    out.extend_from_slice(b"glTF");
    out.extend_from_slice(&2u32.to_le_bytes());
    out.extend_from_slice(&((12 + 8 + json.len() + 8 + w.bin.len()) as u32).to_le_bytes());
    out.extend_from_slice(&(json.len() as u32).to_le_bytes());
    out.extend_from_slice(b"JSON");
    out.extend_from_slice(&json);
    out.extend_from_slice(&(w.bin.len() as u32).to_le_bytes());
    out.extend_from_slice(b"BIN\0");
    out.extend_from_slice(&w.bin);
    out
}
