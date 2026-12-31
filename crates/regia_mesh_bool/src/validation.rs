// SPDX-License-Identifier: MPL-2.0
//! Indexed topology and arithmetic-domain validation before and after the kernel.
use crate::{BoolError, FaceId, Mesh, MeshIssue, MeshIssueKind, MeshLocation};

#[derive(Clone, Copy)]
pub(crate) struct Edge {
    pub vertices: [u32; 2],
    pub triangle: u32,
    forward: bool,
}

pub(crate) fn face_id(mesh: &Mesh<'_>, triangle: usize) -> FaceId {
    FaceId {
        triangle: triangle as u32,
        face: mesh
            .source_ids
            .and_then(|ids| ids.get(triangle))
            .copied()
            .unwrap_or(triangle as u32),
    }
}

fn issue(mesh: &Mesh<'_>, kind: MeshIssueKind, faces: &[usize], vertices: Vec<u32>) -> MeshIssue {
    MeshIssue {
        kind,
        faces: faces.iter().map(|&f| face_id(mesh, f)).collect(),
        vertices,
    }
}

pub(crate) fn sub(a: [f64; 3], b: [f64; 3]) -> [f64; 3] {
    std::array::from_fn(|i| a[i] - b[i])
}
pub(crate) fn cross(a: [f64; 3], b: [f64; 3]) -> [f64; 3] {
    [
        a[1] * b[2] - a[2] * b[1],
        a[2] * b[0] - a[0] * b[2],
        a[0] * b[1] - a[1] * b[0],
    ]
}
pub(crate) fn dot(a: [f64; 3], b: [f64; 3]) -> f64 {
    (a[0] * b[0] + a[1] * b[1]) + a[2] * b[2]
}

fn fail(location: MeshLocation, issues: Vec<MeshIssue>) -> Result<(), BoolError> {
    if issues.is_empty() {
        Ok(())
    } else {
        Err(BoolError::InvalidMesh { location, issues })
    }
}

/// Check finite nondegenerate triangles, edge closure and orientation, vertex fans,
/// and positive total signed volume. Empty geometry is valid only with no positions.
///
/// Each indexed edge must have exactly two opposite incidences. This rejects
/// topological T-junctions; it does not certify absence of geometric self-intersection
/// or coincident disconnected surfaces. Coordinates must have magnitude at most
/// 1e70, and each face's squared normal must be finite and nonzero. Those bounds
/// protect arithmetic inside the backend; rescale extreme geometry before calling.
/// Errors include offending triangle indices and supplied application face IDs.
#[tracing::instrument(skip_all, fields(triangles = mesh.triangles.len()))]
pub fn verify_closed(mesh: &Mesh<'_>) -> Result<(), BoolError> {
    validate(mesh, MeshLocation::Standalone).map(|_| ())
}

#[tracing::instrument(skip_all, fields(?location, triangles = mesh.triangles.len()))]
pub(crate) fn validate(mesh: &Mesh<'_>, location: MeshLocation) -> Result<Vec<Edge>, BoolError> {
    let mut issues = Vec::new();
    if mesh.positions.len() > u32::MAX as usize || mesh.triangles.len() > (i32::MAX as usize) / 3 {
        return Err(BoolError::InvalidMesh {
            location,
            issues: vec![issue(mesh, MeshIssueKind::IndexCapacity, &[], vec![])],
        });
    }
    if let Some(ids) = mesh.source_ids
        && ids.len() != mesh.triangles.len()
    {
        issues.push(issue(mesh, MeshIssueKind::SourceCount, &[], vec![]));
    }
    if mesh.triangles.is_empty() && !mesh.positions.is_empty() {
        issues.push(issue(mesh, MeshIssueKind::EmptyGeometry, &[], vec![]));
    }
    let mut bad_vertices = vec![None; mesh.positions.len()];
    for (i, p) in mesh.positions.iter().enumerate() {
        bad_vertices[i] = if p.iter().any(|x| !x.is_finite()) {
            Some(MeshIssueKind::NonFinite)
        } else if p.iter().any(|x| x.abs() > 1e70) {
            Some(MeshIssueKind::NumericRange)
        } else {
            None
        };
    }
    let mut used = vec![false; mesh.positions.len()];
    for (f, t) in mesh.triangles.iter().enumerate() {
        if t.iter().any(|&v| v as usize >= mesh.positions.len()) {
            issues.push(issue(mesh, MeshIssueKind::InvalidIndex, &[f], t.to_vec()));
            continue;
        }
        let mut bad = false;
        for &v in t {
            used[v as usize] = true;
            if let Some(kind) = bad_vertices[v as usize] {
                issues.push(issue(mesh, kind, &[f], vec![v]));
                bad = true;
            }
        }
        if bad {
            continue;
        }
        let [a, b, c] = t.map(|v| mesh.positions[v as usize]);
        let n = cross(sub(b, a), sub(c, a));
        let length_squared = dot(n, n);
        if n == [0.; 3] || t[0] == t[1] || t[0] == t[2] || t[1] == t[2] {
            issues.push(issue(mesh, MeshIssueKind::Degenerate, &[f], t.to_vec()));
        } else if !length_squared.is_finite() || length_squared == 0. {
            issues.push(issue(mesh, MeshIssueKind::NumericRange, &[f], t.to_vec()));
        }
    }
    for (v, kind) in bad_vertices.into_iter().enumerate() {
        if !used[v]
            && let Some(kind) = kind
        {
            issues.push(issue(mesh, kind, &[], vec![v as u32]));
        }
    }
    fail(location, issues)?;
    let mut edges = Vec::with_capacity(mesh.triangles.len() * 3);
    for (f, &[a, b, c]) in mesh.triangles.iter().enumerate() {
        for (u, v) in [(a, b), (b, c), (c, a)] {
            edges.push(Edge {
                vertices: [u.min(v), u.max(v)],
                triangle: f as u32,
                forward: u < v,
            });
        }
    }
    edges.sort_by_key(|e| (e.vertices, e.triangle));
    let mut issues = Vec::new();
    let mut neighbors = vec![[u32::MAX; 3]; mesh.triangles.len()];
    let mut neighbor_counts = vec![0; mesh.triangles.len()];
    let mut at = 0;
    while at < edges.len() {
        let mut end = at + 1;
        while end < edges.len() && edges[end].vertices == edges[at].vertices {
            end += 1;
        }
        let group = &edges[at..end];
        let kind = match group.len() {
            1 => Some(MeshIssueKind::OpenEdge),
            2 if group[0].forward == group[1].forward => Some(MeshIssueKind::InconsistentWinding),
            2 => None,
            _ => Some(MeshIssueKind::NonManifoldEdge),
        };
        if let Some(kind) = kind {
            issues.push(issue(
                mesh,
                kind,
                &group.iter().map(|e| e.triangle as usize).collect::<Vec<_>>(),
                group[0].vertices.to_vec(),
            ));
        } else {
            for (a, b) in [
                (group[0].triangle, group[1].triangle),
                (group[1].triangle, group[0].triangle),
            ] {
                neighbors[a as usize][neighbor_counts[a as usize]] = b;
                neighbor_counts[a as usize] += 1;
            }
        }
        at = end;
    }
    fail(location, issues)?;
    // One connected face fan per indexed vertex excludes bow-tie vertices.
    let mut incidents = vec![Vec::new(); mesh.positions.len()];
    for (f, t) in mesh.triangles.iter().enumerate() {
        for &v in t {
            incidents[v as usize].push(f as u32);
        }
    }
    let mut visited = vec![u32::MAX; mesh.triangles.len()];
    let mut stack = Vec::new();
    let mut issues = Vec::new();
    for (v, faces) in incidents.iter().enumerate() {
        let Some(&first) = faces.first() else {
            continue;
        };
        stack.push(first);
        let mut count = 0;
        while let Some(f) = stack.pop() {
            if visited[f as usize] == v as u32 {
                continue;
            }
            visited[f as usize] = v as u32;
            count += 1;
            for &next in &neighbors[f as usize] {
                if mesh.triangles[next as usize].contains(&(v as u32)) && visited[next as usize] != v as u32 {
                    stack.push(next);
                }
            }
        }
        if count != faces.len() {
            issues.push(issue(
                mesh,
                MeshIssueKind::NonManifoldVertex,
                &faces.iter().map(|&f| f as usize).collect::<Vec<_>>(),
                vec![v as u32],
            ));
        }
    }
    fail(location, issues)?;
    if let Some(t) = mesh.triangles.first() {
        let origin = mesh.positions[t[0] as usize];
        let mut volume = 0.;
        let mut correction = 0.;
        for t in mesh.triangles {
            let [a, b, c] = t.map(|v| sub(mesh.positions[v as usize], origin));
            let term = dot(a, cross(b, c)) - correction;
            let next = volume + term;
            correction = (next - volume) - term;
            volume = next;
        }
        if !volume.is_finite() || volume <= 0. {
            return Err(BoolError::InvalidMesh {
                location,
                issues: vec![issue(
                    mesh,
                    if volume.is_finite() {
                        MeshIssueKind::NonPositiveVolume
                    } else {
                        MeshIssueKind::NumericRange
                    },
                    &(0..mesh.triangles.len()).collect::<Vec<_>>(),
                    vec![],
                )],
            });
        }
    }
    Ok(edges)
}
