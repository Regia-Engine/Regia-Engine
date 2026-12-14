// SPDX-License-Identifier: MPL-2.0
//! The plant skeleton (spec 141 § 3.1): every source becomes branch polylines plus a vertex
//! assignment ([`RigBranches`]); [`build_rig`] then splits each branch so no bone is longer than a
//! quarter of its branch, merges the shortest collinear segments down to the bone budget, orders the
//! bones parent first and binds every vertex to one bone and a weight to that bone's parent.
//! Original code (ADR-10974).

use std::collections::BTreeMap;

use regia_procgen::plant::PlantSkeleton;
use regia_render::foliage_dynamics::{MAX_PLANT_BONES, PlantSourceBone, VertexBinding};

use super::{PlantDynCookError, PlantMeshInput, v3};

/// One branch: a polyline from its base (the joint with its parent branch) to its end.
#[derive(Clone, Debug, PartialEq)]
pub struct RigBranch {
    /// Points along the branch axis, base first (at least two distinct points).
    pub points: Vec<[f64; 3]>,
    /// Section radius at each point (same length as `points`), or empty when the radius comes
    /// from the vertices bound to each bone.
    pub radii: Vec<f64>,
    /// The parent branch, `None` for a root.
    pub parent: Option<usize>,
    /// The plant-export branch level `min(order, 3)` (`_WIND.x`), when the source has one.
    pub level: Option<u32>,
}

/// Which branch a vertex belongs to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VertexBranch {
    /// The branch, or `None` to take the nearest branch.
    pub branch: Option<usize>,
    /// A leaf or card vertex (bound rigidly with its leaf, never blended).
    pub leaf: bool,
}

/// A skeleton source reduced to branches (spec 141 § 3.1). Static-mesh auto-rigging (§ 9.1)
/// produces this type too, so its output goes through the same splitting, budget and binding.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct RigBranches {
    /// The branches.
    pub branches: Vec<RigBranch>,
    /// One entry per mesh vertex (empty for a skeleton with no mesh).
    pub vertices: Vec<VertexBranch>,
    /// Keep the branch points as the bone joints (an explicit skeleton): no quarter split, no
    /// merge.
    pub fixed_joints: bool,
}

/// One joint of a glTF skin, in the skin's joint order.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SkinJoint {
    /// The parent joint (index into the skin's joints), `None` for a root.
    pub parent: Option<usize>,
    /// The joint's rest position in mesh space.
    pub position: [f32; 3],
}

/// A bone of the built rig (geometry and binding only; physics is [`super::PhysicalRig`]'s).
#[derive(Clone, Debug, PartialEq)]
pub struct RigBone {
    /// The parent bone (lower index), `None` for a root.
    pub parent: Option<usize>,
    /// The branch the bone belongs to.
    pub branch: usize,
    /// The parent is the previous segment of the same branch (series-compliance hinge).
    pub continues_parent: bool,
    /// The joint at the base of the bone.
    pub pivot: [f64; 3],
    /// The bone's end.
    pub tip: [f64; 3],
    /// Section radius, meters.
    pub radius: f64,
    /// Leaf area carried, m².
    pub leaf_area: f64,
    /// Leaf area facing the wind (each leaf triangle weighted by the horizontal part of its
    /// normal), m².
    pub leaf_drag_area: f64,
    /// Drag-area-weighted sum of leaf triangle centroids (divide by `leaf_drag_area`).
    pub leaf_moment: [f64; 3],
    /// Largest distance of a leaf vertex bound to the bone from the bone segment, meters.
    pub leaf_envelope: f64,
}

impl RigBone {
    /// The bone length.
    pub fn length(&self) -> f64 {
        v3::len(v3::sub(self.tip, self.pivot))
    }
}

/// A built rig: bones parent first and the vertex binding.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct PlantRig {
    /// Bones, parent first.
    pub bones: Vec<RigBone>,
    /// One binding per mesh vertex.
    pub binding: Vec<VertexBinding>,
    /// Branch segments before the budget merge (one bone per segment when no merge ran).
    pub segments_before_merge: usize,
}

/// Branches of a spec 68 plant export: every branch axis of the skeleton (`Plant::axes`) becomes a
/// branch whose polyline is the axis's attachment point then its nodes (the polyline the export
/// meshes), and every vertex is assigned by its `_WIND_PIVOT` (the base of its branch) and, for
/// bark, its `_WIND.x` branch level; siblings that share a pivot are told apart by distance. A leaf
/// vertex (`_WIND.w > 0.5`) is assigned with its leaf (the triangle-connected leaf vertices).
///
/// # Errors
///
/// [`PlantDynCookError::Input`] when the wind arrays do not match the vertex count or the
/// skeleton has no branch.
pub fn branches_from_plant_export(
    skeleton: &PlantSkeleton,
    mesh: &PlantMeshInput,
    wind: &[[f32; 4]],
    wind_pivot: &[[f32; 3]],
) -> Result<RigBranches, PlantDynCookError> {
    let nv = mesh.positions.len();
    if wind.len() != nv || wind_pivot.len() != nv {
        return Err(PlantDynCookError::Input(format!(
            "{nv} vertices but {} _WIND and {} _WIND_PIVOT values",
            wind.len(),
            wind_pivot.len()
        )));
    }
    let mut branches = Vec::new();
    for plant in &skeleton.plants {
        let axes = plant.axes();
        // The axis that holds each node, to find a lateral's parent axis.
        let mut node_axis = vec![usize::MAX; plant.nodes.len()];
        let first = branches.len();
        for (a, axis) in axes.iter().enumerate() {
            for &n in &axis.nodes {
                if let Some(slot) = node_axis.get_mut(n) {
                    *slot = first + a;
                }
            }
        }
        for axis in &axes {
            let mut points = Vec::with_capacity(axis.nodes.len() + 1);
            let mut radii = Vec::with_capacity(axis.nodes.len() + 1);
            let mut parent = None;
            if let Some(att) = axis.attach
                && let Some(node) = plant.nodes.get(att)
            {
                points.push(node.position);
                radii.push(plant.nodes[axis.nodes[0]].radius);
                parent = node_axis.get(att).copied().filter(|&p| p != usize::MAX);
            }
            for &n in &axis.nodes {
                points.push(plant.nodes[n].position);
                radii.push(plant.nodes[n].radius);
            }
            let level = plant.nodes[axis.nodes[0]].order.min(3);
            branches.push(RigBranch {
                points,
                radii,
                parent,
                level: Some(level),
            });
        }
    }
    if branches.is_empty() {
        return Err(PlantDynCookError::Input(
            "the plant skeleton has no branch".into(),
        ));
    }
    // Candidate branches by pivot (the polyline base, as the export writes `_WIND_PIVOT`): every
    // branch whose base is within 0.1 mm, found once per distinct pivot.
    let mut by_pivot: BTreeMap<[u32; 3], Vec<usize>> = BTreeMap::new();
    for p in wind_pivot {
        let bits = p.map(f32::to_bits);
        if by_pivot.contains_key(&bits) {
            continue;
        }
        let pf = p.map(f64::from);
        let list = (0..branches.len())
            .filter(|&b| v3::len(v3::sub(branches[b].points[0], pf)) < 1e-4)
            .collect();
        by_pivot.insert(bits, list);
    }
    let pivot_of = |v: usize| wind_pivot[v].map(f32::to_bits);
    let leaf_flag: Vec<bool> = (0..nv)
        .map(|v| wind[v][3] > 0.5 || mesh.leaf.get(v).copied().unwrap_or(false))
        .collect();
    let mut vertices = vec![
        VertexBranch {
            branch: None,
            leaf: false
        };
        nv
    ];
    for (v, slot) in vertices.iter_mut().enumerate() {
        if leaf_flag[v] {
            continue;
        }
        let level = wind[v][0].round() as i64;
        let pos = mesh.positions[v].map(f64::from);
        let cands = by_pivot.get(&pivot_of(v)).map(Vec::as_slice).unwrap_or(&[]);
        let best = cands
            .iter()
            .filter(|&&b| branches[b].level.is_none_or(|l| i64::from(l) == level))
            .map(|&b| (project(&branches[b].points, pos).1, b))
            .min_by(|a, b| a.0.total_cmp(&b.0).then(a.1.cmp(&b.1)));
        *slot = VertexBranch {
            branch: best.map(|(_, b)| b),
            leaf: false,
        };
    }
    // Leaves: one branch per triangle-connected leaf, by its centroid and the pivots it carries.
    for comp in leaf_components(mesh, &leaf_flag) {
        let centroid = centroid_of(mesh, &comp);
        let mut cands: Vec<usize> = Vec::new();
        for &v in &comp {
            if let Some(list) = by_pivot.get(&pivot_of(v)) {
                for &b in list {
                    if !cands.contains(&b) {
                        cands.push(b);
                    }
                }
            }
        }
        let best = cands
            .iter()
            .map(|&b| (project(&branches[b].points, centroid).1, b))
            .min_by(|a, b| a.0.total_cmp(&b.0).then(a.1.cmp(&b.1)))
            .map(|(_, b)| b);
        for &v in &comp {
            vertices[v] = VertexBranch {
                branch: best,
                leaf: true,
            };
        }
    }
    Ok(RigBranches {
        branches,
        vertices,
        fixed_joints: false,
    })
}

/// Branches of a glTF skin: a joint's main continuation is its child with the most descendants
/// (the lowest index on a tie); every other child starts a lateral branch. A branch's polyline is
/// its joints' positions, extended past the last joint by the reach of the vertices weighted to it
/// (at least half the previous segment). A vertex goes to the branch of its largest-weight joint.
///
/// # Errors
///
/// [`PlantDynCookError::Input`] when the per-vertex arrays do not match, a joint index or parent is
/// out of range, or the skin has no joint.
pub fn branches_from_skin(
    joints: &[SkinJoint],
    mesh: &PlantMeshInput,
    vertex_joints: &[[u16; 4]],
    vertex_weights: &[[f32; 4]],
) -> Result<RigBranches, PlantDynCookError> {
    let nj = joints.len();
    let nv = mesh.positions.len();
    if nj == 0 {
        return Err(PlantDynCookError::Input("the skin has no joint".into()));
    }
    if vertex_joints.len() != nv || vertex_weights.len() != nv {
        return Err(PlantDynCookError::Input(format!(
            "{nv} vertices but {} JOINTS_0 and {} WEIGHTS_0 entries",
            vertex_joints.len(),
            vertex_weights.len()
        )));
    }
    let mut children = vec![Vec::new(); nj];
    for (j, joint) in joints.iter().enumerate() {
        if let Some(p) = joint.parent {
            if p >= nj || p == j {
                return Err(PlantDynCookError::Input(format!("joint {j} has parent {p}")));
            }
            children[p].push(j);
        }
    }
    // Descendant counts (iterative, joints need not be ordered).
    let mut order = Vec::with_capacity(nj);
    let mut stack: Vec<usize> = (0..nj).filter(|&j| joints[j].parent.is_none()).collect();
    stack.reverse();
    while let Some(j) = stack.pop() {
        order.push(j);
        for &c in children[j].iter().rev() {
            stack.push(c);
        }
    }
    if order.len() != nj {
        return Err(PlantDynCookError::Input("the skin's joints form a cycle".into()));
    }
    let mut desc = vec![0usize; nj];
    for &j in order.iter().rev() {
        desc[j] = children[j].iter().map(|&c| desc[c] + 1).sum();
    }
    let main_child = |j: usize| -> Option<usize> {
        children[j]
            .iter()
            .copied()
            .max_by(|&a, &b| desc[a].cmp(&desc[b]).then(b.cmp(&a)))
    };
    // Dominant joint of every vertex.
    let mut dominant = vec![usize::MAX; nv];
    for (v, dom) in dominant.iter_mut().enumerate() {
        let (mut best, mut w) = (usize::MAX, 0.0f32);
        for (&j, &wt) in vertex_joints[v].iter().zip(&vertex_weights[v]) {
            if wt > w {
                if usize::from(j) >= nj {
                    return Err(PlantDynCookError::Input(format!(
                        "vertex {v} names joint {j} of {nj}"
                    )));
                }
                best = usize::from(j);
                w = wt;
            }
        }
        *dom = best;
    }
    let pos = |j: usize| joints[j].position.map(f64::from);
    let mut has_vertices = vec![false; nj];
    for &d in &dominant {
        if let Some(h) = has_vertices.get_mut(d) {
            *h = true;
        }
    }
    let mut joint_branch = vec![usize::MAX; nj];
    let mut branches: Vec<RigBranch> = Vec::new();
    for &start in &order {
        let starts = match joints[start].parent {
            None => true,
            Some(p) => main_child(p) != Some(start),
        };
        if !starts {
            continue;
        }
        let b = branches.len();
        let mut chain = vec![start];
        let mut cur = start;
        while let Some(c) = main_child(cur) {
            chain.push(c);
            cur = c;
        }
        let mut points: Vec<[f64; 3]> = Vec::new();
        let parent = joints[start].parent.map(|p| joint_branch[p]);
        if let Some(p) = joints[start].parent {
            points.push(pos(p));
        }
        points.extend(chain.iter().map(|&j| pos(j)));
        // The last segment of the chain with a length; joints placed on their parent (helper or
        // socket joints) add none.
        let segment = points.windows(2).rev().find_map(|w| {
            let d = v3::sub(w[1], w[0]);
            let l = v3::len(d);
            (l > 1e-6).then(|| (v3::scale(d, 1.0 / l), l))
        });
        if let Some(pb) = parent
            && segment.is_none()
            && !chain.iter().any(|&j| has_vertices[j])
        {
            // A lateral of zero length that no vertex follows bends nothing: its joints join
            // the parent's branch, so laterals hanging off them attach there.
            for &j in &chain {
                joint_branch[j] = pb;
            }
            continue;
        }
        for &j in &chain {
            joint_branch[j] = b;
        }
        // Extend past the last joint by the reach of its vertices along the last direction. A
        // lone root joint reaches along +Y; a chain of joints without length reaches toward its
        // vertices' centroid (+Y when they sit on it).
        let last = *chain.last().unwrap_or(&start);
        let (dir, prev) = segment.unwrap_or_else(|| {
            let mine: Vec<usize> = (0..nv).filter(|&v| dominant[v] == last).collect();
            let towards = v3::normalize(v3::sub(centroid_of(mesh, &mine), pos(last)));
            let dir = if points.len() < 2 || mine.is_empty() || v3::len(towards) < 0.5 {
                [0.0, 1.0, 0.0]
            } else {
                towards
            };
            (dir, 0.1)
        });
        let reach = (0..nv)
            .filter(|&v| dominant[v] == last)
            .map(|v| v3::dot(v3::sub(mesh.positions[v].map(f64::from), pos(last)), dir))
            .fold(0.5 * prev, f64::max);
        points.push(v3::add(pos(last), v3::scale(dir, reach.max(1e-3))));
        branches.push(RigBranch {
            points,
            radii: Vec::new(),
            parent: parent.filter(|&p| p != usize::MAX),
            level: None,
        });
    }
    let vertices = (0..nv)
        .map(|v| VertexBranch {
            branch: joint_branch
                .get(dominant[v])
                .copied()
                .filter(|&b| b != usize::MAX),
            leaf: mesh.leaf.get(v).copied().unwrap_or(false),
        })
        .collect();
    Ok(RigBranches {
        branches,
        vertices,
        fixed_joints: false,
    })
}

/// Farthest a continuing bone's pivot may sit from its parent's tip, meters.
const EXPLICIT_JOINT_TOLERANCE_M: f64 = 1e-3;

/// Branches of an explicit skeleton (`.plantdyn.ron` `skeleton`): bones sharing a `branch` id form
/// one branch; the joints are kept as written. Vertices go to the nearest branch.
///
/// # Errors
///
/// [`PlantDynCookError::Input`] for an empty skeleton or a bone whose branch does not continue its
/// parent's chain: its parent must be the branch's last bone so far, and its pivot must lie at
/// that bone's tip (within 1 mm). A second bone on one branch id hanging off an earlier bone is a
/// fork; it needs its own branch id.
pub fn branches_from_explicit(
    bones: &[PlantSourceBone],
    mesh: &PlantMeshInput,
) -> Result<RigBranches, PlantDynCookError> {
    if bones.is_empty() {
        return Err(PlantDynCookError::Input("the explicit skeleton is empty".into()));
    }
    let mut ids: BTreeMap<u16, usize> = BTreeMap::new();
    let mut branches: Vec<RigBranch> = Vec::new();
    // The last bone of every branch so far, by branch index.
    let mut last_bone: Vec<usize> = Vec::new();
    for (i, bone) in bones.iter().enumerate() {
        let parent = bone
            .parent
            .and_then(|p| bones.get(usize::from(p)).map(|pb| (usize::from(p), pb)));
        let parent_branch = parent.map(|(_, pb)| pb.branch);
        match ids.get(&bone.branch) {
            Some(&b) => {
                if parent_branch != Some(bone.branch) {
                    return Err(PlantDynCookError::Input(format!(
                        "bone {i} continues branch {} but its parent is not on it",
                        bone.branch
                    )));
                }
                if let Some((p, pb)) = parent {
                    if p != last_bone[b] {
                        return Err(PlantDynCookError::Input(format!(
                            "bone {i} forks off bone {p} in the middle of branch {}; a fork needs \
                             its own branch id",
                            bone.branch
                        )));
                    }
                    let gap = v3::len(v3::sub(bone.pivot.map(f64::from), pb.tip.map(f64::from)));
                    if gap.is_nan() || gap > EXPLICIT_JOINT_TOLERANCE_M {
                        return Err(PlantDynCookError::Input(format!(
                            "bone {i}'s pivot is {gap} m from its parent's tip on branch {}",
                            bone.branch
                        )));
                    }
                }
                branches[b].points.push(bone.tip.map(f64::from));
                branches[b].radii.push(f64::from(bone.radius_m));
                last_bone[b] = i;
            }
            None => {
                let b = branches.len();
                ids.insert(bone.branch, b);
                last_bone.push(i);
                branches.push(RigBranch {
                    points: vec![bone.pivot.map(f64::from), bone.tip.map(f64::from)],
                    radii: vec![f64::from(bone.radius_m); 2],
                    parent: parent_branch.and_then(|pb| ids.get(&pb).copied()),
                    level: None,
                });
            }
        }
    }
    let vertices = (0..mesh.positions.len())
        .map(|v| VertexBranch {
            branch: None,
            leaf: mesh.leaf.get(v).copied().unwrap_or(false),
        })
        .collect();
    Ok(RigBranches {
        branches,
        vertices,
        fixed_joints: true,
    })
}

/// Nearest point of polyline `pts` to `p`: `(arc length, squared distance)`.
pub(crate) fn project(pts: &[[f64; 3]], p: [f64; 3]) -> (f64, f64) {
    let mut best = (0.0, f64::INFINITY);
    let mut u0 = 0.0;
    for w in pts.windows(2) {
        let d = v3::sub(w[1], w[0]);
        let len2 = v3::dot(d, d);
        let len = len2.sqrt();
        let t = if len2 > 0.0 {
            (v3::dot(v3::sub(p, w[0]), d) / len2).clamp(0.0, 1.0)
        } else {
            0.0
        };
        let q = v3::add(w[0], v3::scale(d, t));
        let dist2 = v3::dot(v3::sub(p, q), v3::sub(p, q));
        if dist2 < best.1 {
            best = (u0 + t * len, dist2);
        }
        u0 += len;
    }
    best
}

/// Squared distance from `p` to the segment `a..b`.
pub(crate) fn segment_dist2(a: [f64; 3], b: [f64; 3], p: [f64; 3]) -> f64 {
    project(&[a, b], p).1
}

/// Triangle-connected components of the leaf vertices, each sorted, in order of their lowest vertex.
fn leaf_components(mesh: &PlantMeshInput, leaf: &[bool]) -> Vec<Vec<usize>> {
    let n = mesh.positions.len();
    let mut parent: Vec<usize> = (0..n).collect();
    fn find(parent: &mut [usize], mut x: usize) -> usize {
        while parent[x] != x {
            parent[x] = parent[parent[x]];
            x = parent[x];
        }
        x
    }
    for t in mesh.indices.as_chunks::<3>().0 {
        let [a, b, c] = t.map(|i| i as usize);
        if a >= n || b >= n || c >= n || !(leaf[a] && leaf[b] && leaf[c]) {
            continue;
        }
        for (x, y) in [(a, b), (b, c)] {
            let (rx, ry) = (find(&mut parent, x), find(&mut parent, y));
            if rx != ry {
                parent[rx.max(ry)] = rx.min(ry);
            }
        }
    }
    let mut comps: BTreeMap<usize, Vec<usize>> = BTreeMap::new();
    for (v, &is_leaf) in leaf.iter().enumerate().take(n) {
        if is_leaf {
            let r = find(&mut parent, v);
            comps.entry(r).or_default().push(v);
        }
    }
    comps.into_values().collect()
}

fn centroid_of(mesh: &PlantMeshInput, verts: &[usize]) -> [f64; 3] {
    let mut c = [0.0; 3];
    for &v in verts {
        c = v3::add(c, mesh.positions[v].map(f64::from));
    }
    v3::scale(c, 1.0 / verts.len().max(1) as f64)
}

/// Removes consecutive points closer than 1 µm (and their radii).
fn dedupe(points: &mut Vec<[f64; 3]>, radii: &mut Vec<f64>) {
    let has_radii = radii.len() == points.len();
    let mut keep_p = Vec::with_capacity(points.len());
    let mut keep_r = Vec::with_capacity(radii.len());
    for (i, p) in points.iter().enumerate() {
        if keep_p
            .last()
            .is_some_and(|q: &[f64; 3]| v3::len(v3::sub(*p, *q)) < 1e-6)
        {
            continue;
        }
        keep_p.push(*p);
        if has_radii {
            keep_r.push(radii[i]);
        }
    }
    *points = keep_p;
    *radii = keep_r;
}

/// Arc length of every point of a polyline.
fn arc(points: &[[f64; 3]]) -> Vec<f64> {
    let mut u = Vec::with_capacity(points.len());
    let mut acc = 0.0;
    u.push(0.0);
    for w in points.windows(2) {
        acc += v3::len(v3::sub(w[1], w[0]));
        u.push(acc);
    }
    u
}

/// The point at arc length `u` and the radius there.
fn at_arc(points: &[[f64; 3]], radii: &[f64], us: &[f64], u: f64) -> ([f64; 3], Option<f64>) {
    let last = points.len() - 1;
    let i = us.partition_point(|x| *x <= u).clamp(1, last);
    let (u0, u1) = (us[i - 1], us[i]);
    let t = if u1 > u0 {
        ((u - u0) / (u1 - u0)).clamp(0.0, 1.0)
    } else {
        0.0
    };
    let p = v3::add(points[i - 1], v3::scale(v3::sub(points[i], points[i - 1]), t));
    let r = (radii.len() == points.len()).then(|| radii[i - 1] + (radii[i] - radii[i - 1]) * t);
    (p, r)
}

/// Builds bones from branches (spec 141 § 3.1) and binds the vertices of `mesh`.
///
/// # Errors
///
/// [`PlantDynCookError::Input`] for a branch with fewer than two distinct points or a parent that
/// is not another branch; [`PlantDynCookError::RigTooLarge`] when more than [`MAX_PLANT_BONES`]
/// bones remain after the merge.
pub fn build_rig(
    src: &RigBranches,
    mesh: &PlantMeshInput,
    bone_budget: usize,
) -> Result<PlantRig, PlantDynCookError> {
    let _span = tracing::trace_span!("plant_dynamics::build_rig", branches = src.branches.len()).entered();
    let nbr = src.branches.len();
    // Parent-first branch order.
    let mut order: Vec<usize> = Vec::with_capacity(nbr);
    let mut placed = vec![false; nbr];
    while order.len() < nbr {
        let before = order.len();
        for (b, br) in src.branches.iter().enumerate() {
            if placed[b] {
                continue;
            }
            let ready = match br.parent {
                None => true,
                Some(p) if p < nbr && p != b => placed[p],
                Some(p) => {
                    return Err(PlantDynCookError::Input(format!("branch {b} has parent {p}")));
                }
            };
            if ready {
                placed[b] = true;
                order.push(b);
            }
        }
        if order.len() == before {
            return Err(PlantDynCookError::Input(
                "the branches' parents form a cycle".into(),
            ));
        }
    }
    let mut points: Vec<Vec<[f64; 3]>> = Vec::with_capacity(nbr);
    let mut radii: Vec<Vec<f64>> = Vec::with_capacity(nbr);
    for (b, br) in src.branches.iter().enumerate() {
        let (mut p, mut r) = (br.points.clone(), br.radii.clone());
        dedupe(&mut p, &mut r);
        if p.len() < 2 {
            return Err(PlantDynCookError::Input(format!(
                "branch {b} has fewer than two distinct points"
            )));
        }
        points.push(p);
        radii.push(r);
    }
    let us: Vec<Vec<f64>> = points.iter().map(|p| arc(p)).collect();
    let total: Vec<f64> = us.iter().map(|u| *u.last().unwrap_or(&0.0)).collect();
    // Breakpoints (arc lengths) per branch: the points, then the quarter split.
    let mut breaks: Vec<Vec<f64>> = Vec::with_capacity(nbr);
    for (b, u) in us.iter().enumerate() {
        if src.fixed_joints {
            breaks.push(u.clone());
            continue;
        }
        let quarter = 0.25 * total[b];
        let mut out = vec![0.0];
        for w in u.windows(2) {
            let len = w[1] - w[0];
            let pieces = (len / quarter - 1e-9).ceil().max(1.0) as usize;
            for k in 1..=pieces {
                out.push(w[0] + len * k as f64 / pieces as f64);
            }
        }
        breaks.push(out);
    }
    let segments_before_merge: usize = breaks.iter().map(|b| b.len() - 1).sum();
    // Merge to the budget: drop the interior breakpoint whose two segments are shortest together,
    // nearly collinear (< 20°) and no longer than a quarter of the branch.
    if !src.fixed_joints {
        let mut count = segments_before_merge;
        while count > bone_budget {
            let mut best: Option<(f64, usize, usize)> = None;
            for (b, br) in breaks.iter().enumerate() {
                for i in 1..br.len().saturating_sub(1) {
                    let combined = br[i + 1] - br[i - 1];
                    if combined > 0.25 * total[b] + 1e-9 {
                        continue;
                    }
                    let (p0, _) = at_arc(&points[b], &radii[b], &us[b], br[i - 1]);
                    let (p1, _) = at_arc(&points[b], &radii[b], &us[b], br[i]);
                    let (p2, _) = at_arc(&points[b], &radii[b], &us[b], br[i + 1]);
                    let d1 = v3::normalize(v3::sub(p1, p0));
                    let d2 = v3::normalize(v3::sub(p2, p1));
                    if v3::dot(d1, d2) < 20f64.to_radians().cos() {
                        continue;
                    }
                    if best.is_none_or(|(c, _, _)| combined < c) {
                        best = Some((combined, b, i));
                    }
                }
            }
            let Some((_, b, i)) = best else {
                break;
            };
            breaks[b].remove(i);
            count -= 1;
        }
    }
    let bone_total: usize = breaks.iter().map(|b| b.len() - 1).sum();
    if bone_total > MAX_PLANT_BONES {
        return Err(PlantDynCookError::RigTooLarge { bones: bone_total });
    }
    // Bones, branch by branch in parent-first order.
    let mut bones: Vec<RigBone> = Vec::with_capacity(bone_total);
    let mut branch_bones: Vec<Vec<usize>> = vec![Vec::new(); nbr];
    for &b in &order {
        let attach = src.branches[b].parent.map(|p| {
            let (u, _) = project(&points[p], points[b][0]);
            let list = &branch_bones[p];
            // The parent's bone whose span holds the attachment (the lower one at a joint).
            let k = breaks[p].partition_point(|x| *x < u - 1e-9).clamp(1, list.len());
            list[k - 1]
        });
        for w in breaks[b].windows(2) {
            let (pivot, r0) = at_arc(&points[b], &radii[b], &us[b], w[0]);
            let (tip, _) = at_arc(&points[b], &radii[b], &us[b], w[1]);
            let (_, rmid) = at_arc(&points[b], &radii[b], &us[b], 0.5 * (w[0] + w[1]));
            let prev = branch_bones[b].last().copied();
            let parent = prev.or(attach);
            bones.push(RigBone {
                parent,
                branch: b,
                continues_parent: prev.is_some(),
                pivot,
                tip,
                radius: rmid.or(r0).unwrap_or(0.0),
                leaf_area: 0.0,
                leaf_drag_area: 0.0,
                leaf_moment: [0.0; 3],
                leaf_envelope: 0.0,
            });
            branch_bones[b].push(bones.len() - 1);
        }
    }
    let binding = bind_vertices(src, mesh, &points, &breaks, &branch_bones, &mut bones);
    Ok(PlantRig {
        bones,
        binding,
        segments_before_merge,
    })
}

/// Binds every vertex (spec 141 § 3.1) and fills the bones' leaf data and vertex-derived radii.
fn bind_vertices(
    src: &RigBranches,
    mesh: &PlantMeshInput,
    points: &[Vec<[f64; 3]>],
    breaks: &[Vec<f64>],
    branch_bones: &[Vec<usize>],
    bones: &mut [RigBone],
) -> Vec<VertexBinding> {
    let nv = mesh.positions.len();
    let mut binding = vec![
        VertexBinding {
            bone: 0,
            parent_weight: 0
        };
        nv
    ];
    let nearest_branch = |p: [f64; 3]| -> usize {
        (0..points.len())
            .map(|b| (project(&points[b], p).1, b))
            .min_by(|a, b| a.0.total_cmp(&b.0).then(a.1.cmp(&b.1)))
            .map_or(0, |(_, b)| b)
    };
    let mut radius_sum = vec![0.0f64; bones.len()];
    let mut radius_n = vec![0usize; bones.len()];
    let leaf_of = |v: usize| src.vertices.get(v).is_some_and(|a| a.leaf);
    for (v, slot) in binding.iter_mut().enumerate() {
        if leaf_of(v) {
            continue;
        }
        let p = mesh.positions[v].map(f64::from);
        let b = src
            .vertices
            .get(v)
            .and_then(|a| a.branch)
            .filter(|&b| b < points.len())
            .unwrap_or_else(|| nearest_branch(p));
        let (u, d2) = project(&points[b], p);
        let br = &breaks[b];
        let list = &branch_bones[b];
        let k = br.partition_point(|x| *x <= u).clamp(1, list.len());
        let mut bone = list[k - 1];
        let (u0, u1) = (br[k - 1], br[k]);
        let len_of = |i: usize| bones[i].length();
        let mut w = 0.0;
        let next = list.get(k).copied();
        let h_next = next.map(|c| 0.25 * len_of(c).min(len_of(bone)));
        if let (Some(c), Some(h)) = (next, h_next)
            && u >= u1 - h
        {
            // Blend zone below the joint with the next segment: the next bone, mostly parent.
            let s = u - u1;
            bone = c;
            w = (h - s) / (2.0 * h);
        } else if let Some(par) = bones[bone].parent {
            let h = 0.25 * len_of(par).min(len_of(bone));
            let s = u - u0;
            if s < h && h > 0.0 {
                w = if bones[bone].continues_parent {
                    (h - s) / (2.0 * h)
                } else {
                    1.0 - s / h
                };
            }
        }
        *slot = VertexBinding {
            bone: bone as u16,
            parent_weight: (w.clamp(0.0, 1.0) * 255.0).round() as u8,
        };
        radius_sum[bone] += d2.sqrt();
        radius_n[bone] += 1;
    }
    // Leaves: per triangle-connected leaf, the nearest bone of its branch, rigid.
    let leaf_flags: Vec<bool> = (0..nv).map(leaf_of).collect();
    for comp in leaf_components(mesh, &leaf_flags) {
        let c = centroid_of(mesh, &comp);
        let cand_branch = src
            .vertices
            .get(comp[0])
            .and_then(|a| a.branch)
            .filter(|&b| b < points.len());
        let pool: Vec<usize> = match cand_branch {
            Some(b) => branch_bones[b].clone(),
            None => (0..bones.len()).collect(),
        };
        let bone = pool
            .iter()
            .map(|&i| (segment_dist2(bones[i].pivot, bones[i].tip, c), i))
            .min_by(|a, b| a.0.total_cmp(&b.0).then(a.1.cmp(&b.1)))
            .map_or(0, |(_, i)| i);
        for &v in &comp {
            binding[v] = VertexBinding {
                bone: bone as u16,
                parent_weight: 0,
            };
            let d = segment_dist2(
                bones[bone].pivot,
                bones[bone].tip,
                mesh.positions[v].map(f64::from),
            )
            .sqrt();
            bones[bone].leaf_envelope = bones[bone].leaf_envelope.max(d);
        }
    }
    // Leaf area per bone from the leaf triangles (area to the bone of the first vertex).
    for t in mesh.indices.as_chunks::<3>().0 {
        let [a, b, c] = t.map(|i| i as usize);
        if a >= nv || b >= nv || c >= nv || !(leaf_flags[a] && leaf_flags[b] && leaf_flags[c]) {
            continue;
        }
        let (pa, pb, pc) = (
            mesh.positions[a].map(f64::from),
            mesh.positions[b].map(f64::from),
            mesh.positions[c].map(f64::from),
        );
        let n = v3::cross(v3::sub(pb, pa), v3::sub(pc, pa));
        let twice = v3::len(n);
        if twice <= 0.0 {
            continue;
        }
        let area = 0.5 * twice;
        let unit = v3::scale(n, 1.0 / twice);
        // The part of the leaf facing a horizontal wind: the horizontal component of its normal.
        let facing = (unit[0] * unit[0] + unit[2] * unit[2]).sqrt();
        let bone = usize::from(binding[a].bone);
        let centroid = v3::scale(v3::add(v3::add(pa, pb), pc), 1.0 / 3.0);
        let rb = &mut bones[bone];
        rb.leaf_area += area;
        rb.leaf_drag_area += area * facing;
        rb.leaf_moment = v3::add(rb.leaf_moment, v3::scale(centroid, area * facing));
    }
    // Radii from the vertices where the branch carried none (a skin, the auto-rig).
    let mut radii: Vec<f64> = bones.iter().map(|b| b.radius).collect();
    for (i, bone) in bones.iter().enumerate() {
        if bone.radius > 0.0 {
            continue;
        }
        let from_verts = (radius_n[i] > 0).then(|| radius_sum[i] / radius_n[i] as f64);
        let from_parent = bone.parent.map(|p| 0.7 * radii[p]);
        radii[i] = from_verts
            .or(from_parent)
            .unwrap_or(0.01 * bone.length())
            .max(1e-4);
    }
    for (bone, r) in bones.iter_mut().zip(radii) {
        bone.radius = r;
    }
    binding
}
