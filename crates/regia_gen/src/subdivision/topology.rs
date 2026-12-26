// SPDX-License-Identifier: MPL-2.0
//! Stable polygon adjacency, face-varying charts and uniform refinement.

use super::*;

pub(super) struct Cage {
    pub positions: Vec<Point>,
    pub faces: Vec<Vec<usize>>,
    pub materials: Vec<u32>,
    pub edges: BTreeMap<(usize, usize), f64>,
    pub corners: Vec<f64>,
}
pub(super) struct Edge {
    pub vertices: [usize; 2],
    pub faces: Vec<usize>,
}
pub(super) struct Topology {
    pub edges: Vec<Edge>,
    pub face_edges: Vec<Vec<usize>>,
    pub vertex_edges: Vec<Vec<usize>>,
    pub vertex_faces: Vec<Vec<(usize, usize)>>,
}

impl Topology {
    pub fn new(cage: &Cage) -> Result<Self, GenError> {
        let mut edge_ids = BTreeMap::new();
        let mut edges: Vec<Edge> = Vec::new();
        let mut face_edges = Vec::with_capacity(cage.faces.len());
        let mut vertex_edges = vec![Vec::new(); cage.positions.len()];
        let mut vertex_faces = vec![Vec::new(); cage.positions.len()];
        let mut directed = BTreeSet::new();
        for (fi, face) in cage.faces.iter().enumerate() {
            if face.len() < 3 || face.iter().copied().collect::<BTreeSet<_>>().len() != face.len() {
                return Err(invalid(
                    "subdivision faces must have at least three distinct vertices",
                ));
            }
            let mut row = Vec::with_capacity(face.len());
            for (ki, &a) in face.iter().enumerate() {
                let b = face[(ki + 1) % face.len()];
                if a >= cage.positions.len() || b >= cage.positions.len() || !directed.insert((a, b)) {
                    return Err(invalid("subdivision requires consistently wound manifold edges"));
                }
                let next = edges.len();
                let ei = *edge_ids.entry(key(a, b)).or_insert_with(|| {
                    edges.push(Edge {
                        vertices: [a, b],
                        faces: Vec::new(),
                    });
                    vertex_edges[a].push(next);
                    vertex_edges[b].push(next);
                    next
                });
                edges[ei].faces.push(fi);
                if edges[ei].faces.len() > 2 {
                    return Err(invalid("non-manifold subdivision edge"));
                }
                vertex_faces[a].push((fi, ki));
                row.push(ei);
            }
            face_edges.push(row);
        }
        let result = Self {
            edges,
            face_edges,
            vertex_edges,
            vertex_faces,
        };
        for (v, faces) in result.vertex_faces.iter().enumerate() {
            if !faces.is_empty() {
                result.ring(cage, v)?;
            }
        }
        Ok(result)
    }

    // Each face links its outgoing neighbor to its incoming neighbor around the vertex.
    pub fn ring(&self, cage: &Cage, v: usize) -> Result<Vec<(usize, usize)>, GenError> {
        let corners = &self.vertex_faces[v];
        let mut links = BTreeMap::new();
        let mut incoming = BTreeSet::new();
        for &(fi, ki) in corners {
            let face = &cage.faces[fi];
            let next = face[(ki + 1) % face.len()];
            let prev = face[(ki + face.len() - 1) % face.len()];
            links.insert(next, (prev, fi, ki));
            incoming.insert(prev);
        }
        let Some(&fallback) = links.keys().next() else {
            return Ok(Vec::new());
        };
        let start = links
            .keys()
            .copied()
            .find(|a| !incoming.contains(a))
            .unwrap_or(fallback);
        let mut next = start;
        let mut result = Vec::with_capacity(corners.len());
        let mut seen = BTreeSet::new();
        while let Some(&(prev, fi, ki)) = links.get(&next) {
            if !seen.insert(next) {
                break;
            }
            result.push((fi, ki));
            next = prev;
        }
        if result.len() != corners.len() {
            return Err(invalid("disconnected subdivision vertex fan"));
        }
        let boundary_edges = self.vertex_edges[v]
            .iter()
            .filter(|&&ei| self.edges[ei].faces.len() == 1)
            .count();
        if (boundary_edges == 0 && next != start) || (boundary_edges != 0 && boundary_edges != 2) {
            return Err(invalid("non-manifold subdivision vertex boundary"));
        }
        Ok(result)
    }
}

impl Cage {
    pub fn from_edit_mesh(
        mesh: &EditMesh,
        opts: &SubdivisionOptions,
    ) -> Result<(Self, Option<Self>), GenError> {
        let conn = connectivity(mesh)?;
        if conn.faces.is_empty() || conn.degenerate_triangles != 0 || conn.non_manifold_edges != 0 {
            return Err(invalid(
                "subdivision requires nonempty, nondegenerate manifold faces",
            ));
        }
        let mut positions = vec![[0.; 3]; conn.welded_count];
        for (&v, &p) in conn.welded.iter().zip(&mesh.positions) {
            positions[v as usize] = p.map(f64::from);
        }
        let mut original_faces = Vec::new();
        let mut materials = Vec::new();
        let mut triangles_by_face = vec![Vec::new(); conn.faces.len()];
        for (ti, &fi) in conn.face_of.iter().enumerate() {
            triangles_by_face[fi as usize].push(ti);
        }
        for (fi, face) in conn.faces.iter().enumerate() {
            let mut uv_at_vertex = BTreeMap::new();
            let mut diagonal_seam = false;
            if !mesh.uvs.is_empty() && face.len() == 4 {
                for &ti in &triangles_by_face[fi] {
                    for &v in &mesh.triangles[ti] {
                        let uv = mesh.uvs[v as usize];
                        if let Some(previous) = uv_at_vertex.insert(conn.welded[v as usize], uv)
                            && previous != uv
                        {
                            diagonal_seam = true;
                        }
                    }
                }
            }
            // A seam inside a candidate quad belongs to the control topology too.
            if diagonal_seam {
                for &ti in &triangles_by_face[fi] {
                    original_faces.push(mesh.triangles[ti].map(|v| v as usize).to_vec());
                    materials.push(mesh.materials[ti]);
                }
            } else {
                original_faces.push(
                    face.iter()
                        .map(|&h| mesh.triangles[(h / 3) as usize][(h % 3) as usize] as usize)
                        .collect(),
                );
                materials.push(mesh.materials[(face[0] / 3) as usize]);
            }
        }
        let faces: Vec<Vec<usize>> = original_faces
            .iter()
            .map(|f| f.iter().map(|&v| conn.welded[v] as usize).collect())
            .collect();
        let mut cage = Self {
            corners: vec![0.; positions.len()],
            positions,
            faces,
            materials,
            edges: BTreeMap::new(),
        };
        let topo = Topology::new(&cage)?;
        let valid_edges: BTreeSet<_> = topo
            .edges
            .iter()
            .map(|e| key(e.vertices[0], e.vertices[1]))
            .collect();
        for e in &opts.edges {
            let s = sharpness(e.sharpness)?;
            let a = conn
                .welded
                .get(e.vertices[0] as usize)
                .ok_or_else(|| invalid("crease vertex is out of range"))?;
            let b = conn
                .welded
                .get(e.vertices[1] as usize)
                .ok_or_else(|| invalid("crease vertex is out of range"))?;
            let edge = key(*a as usize, *b as usize);
            if !valid_edges.contains(&edge) {
                return Err(invalid("crease must name a control-polygon edge"));
            }
            let entry = cage.edges.entry(edge).or_insert(0.);
            *entry = entry.max(s);
        }
        for c in &opts.vertices {
            let s = sharpness(c.sharpness)?;
            let v = *conn
                .welded
                .get(c.vertex as usize)
                .ok_or_else(|| invalid("corner vertex is out of range"))? as usize;
            if topo.vertex_faces[v].is_empty() {
                return Err(invalid("corner vertex is not used by a face"));
            }
            cage.corners[v] = cage.corners[v].max(s);
        }
        let uv = if mesh.uvs.is_empty() {
            None
        } else {
            Some(cage.uv_chart(&topo, &original_faces, &mesh.uvs)?)
        };
        Ok((cage, uv))
    }

    fn uv_chart(&self, topo: &Topology, source: &[Vec<usize>], uvs: &[[f32; 2]]) -> Result<Self, GenError> {
        let offsets: Vec<usize> = self
            .faces
            .iter()
            .scan(0, |offset, f| {
                let old = *offset;
                *offset += f.len();
                Some(old)
            })
            .collect();
        let count: usize = self.faces.iter().map(Vec::len).sum();
        let mut parent: Vec<usize> = (0..count).collect();
        fn root(parent: &[usize], mut a: usize) -> usize {
            while parent[a] != a {
                a = parent[a];
            }
            a
        }
        for edge in &topo.edges {
            if let [f0, f1] = edge.faces.as_slice() {
                let corner = |fi: usize, v: usize| self.faces[fi].iter().position(|&a| a == v);
                let [a, b] = edge.vertices;
                let (Some(a0), Some(b0), Some(a1), Some(b1)) =
                    (corner(*f0, a), corner(*f0, b), corner(*f1, a), corner(*f1, b))
                else {
                    return Err(invalid("UV chart edge has no face corner"));
                };
                if uvs[source[*f0][a0]] == uvs[source[*f1][a1]]
                    && uvs[source[*f0][b0]] == uvs[source[*f1][b1]]
                {
                    for (c0, c1) in [(a0, a1), (b0, b1)] {
                        let r0 = root(&parent, offsets[*f0] + c0);
                        let r1 = root(&parent, offsets[*f1] + c1);
                        parent[r0.max(r1)] = r0.min(r1);
                    }
                }
            }
        }
        let mut ids = BTreeMap::new();
        let mut positions = Vec::new();
        let mut faces = Vec::with_capacity(self.faces.len());
        for (fi, face) in source.iter().enumerate() {
            let mut row = Vec::new();
            for (ki, &v) in face.iter().enumerate() {
                let id = root(&parent, offsets[fi] + ki);
                let next = positions.len();
                let vi = *ids.entry(id).or_insert_with(|| {
                    positions.push([f64::from(uvs[v][0]), f64::from(uvs[v][1]), 0.]);
                    next
                });
                row.push(vi);
            }
            faces.push(row);
        }
        Ok(Self {
            corners: vec![0.; positions.len()],
            positions,
            faces,
            materials: self.materials.clone(),
            edges: BTreeMap::new(),
        })
    }

    pub fn refine(
        &self,
        boundary: BoundaryRule,
        linear_boundary: bool,
        linear_all: bool,
    ) -> Result<Self, GenError> {
        let child_faces: usize = self.faces.iter().map(Vec::len).sum();
        checked_count(child_faces.saturating_mul(4))?;
        let topo = Topology::new(self)?;
        let nv = self.positions.len();
        let ne = topo.edges.len();
        let face_points: Vec<Point> = self
            .faces
            .iter()
            .map(|f| average(f.iter().map(|&v| self.positions[v]), f.len()))
            .collect();
        let mut positions = Vec::with_capacity(nv + ne + self.faces.len());
        let mut corners = Vec::with_capacity(positions.capacity());
        for (v, &p) in self.positions.iter().enumerate() {
            let vf = &topo.vertex_faces[v];
            let ve = &topo.vertex_edges[v];
            if vf.is_empty() {
                positions.push(p);
                corners.push(0.);
                continue;
            }
            let boundary_vertex = ve.iter().any(|&ei| topo.edges[ei].faces.len() == 1);
            let corner = if boundary_vertex
                && (linear_boundary || (boundary == BoundaryRule::EdgesAndCorners && vf.len() == 1))
            {
                f64::INFINITY
            } else {
                self.corners[v]
            };
            let n = vf.len() as f64;
            let faces = average(vf.iter().map(|&(f, _)| face_points[f]), vf.len());
            let mut neighbors = Vec::with_capacity(ve.len());
            let mut creases = Vec::with_capacity(ve.len());
            for &ei in ve {
                let edge = &topo.edges[ei];
                let [a, b] = edge.vertices;
                neighbors.push(self.positions[if a == v { b } else { a }]);
                creases.push(if edge.faces.len() == 1 {
                    f64::INFINITY
                } else {
                    *self.edges.get(&key(a, b)).unwrap_or(&0.)
                });
            }
            let midpoint = average(
                neighbors.iter().copied().map(|q| mul(add(p, q), 0.5)),
                neighbors.len(),
            );
            let smooth = mul(add(add(faces, mul(midpoint, 2.)), mul(p, n - 3.)), 1. / n);
            positions.push(if linear_all {
                p
            } else {
                rules::vertex_point(p, smooth, corner, &neighbors, &creases)
            });
            corners.push(rules::decay(corner));
        }
        let mut edges = BTreeMap::new();
        for (ei, edge) in topo.edges.iter().enumerate() {
            let [a, b] = edge.vertices;
            let s = *self.edges.get(&key(a, b)).unwrap_or(&0.);
            let midpoint = mul(add(self.positions[a], self.positions[b]), 0.5);
            let point = if edge.faces.len() == 1 || linear_all {
                midpoint
            } else {
                let smooth = mul(
                    add(
                        add(self.positions[a], self.positions[b]),
                        add(face_points[edge.faces[0]], face_points[edge.faces[1]]),
                    ),
                    0.25,
                );
                let blend = s.clamp(0., 1.);
                add(mul(smooth, 1. - blend), mul(midpoint, blend))
            };
            positions.push(point);
            corners.push(0.);
            let child = rules::decay(s);
            if child > 0. {
                edges.insert(key(a, nv + ei), child);
                edges.insert(key(b, nv + ei), child);
            }
        }
        positions.extend(face_points);
        corners.resize(positions.len(), 0.);
        let mut faces = Vec::with_capacity(child_faces);
        let mut materials = Vec::with_capacity(child_faces);
        for (fi, face) in self.faces.iter().enumerate() {
            for (ki, &v) in face.iter().enumerate() {
                faces.push(vec![
                    v,
                    nv + topo.face_edges[fi][ki],
                    nv + ne + fi,
                    nv + topo.face_edges[fi][(ki + face.len() - 1) % face.len()],
                ]);
                materials.push(self.materials[fi]);
            }
        }
        Ok(Self {
            positions,
            faces,
            materials,
            edges,
            corners,
        })
    }
}
