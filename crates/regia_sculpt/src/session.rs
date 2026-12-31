// SPDX-License-Identifier: MPL-2.0
use std::collections::BTreeMap;

use glam::Vec3;
use serde::{Deserialize, Serialize};

use crate::{
    Brush, BrushKind, DetailSize, Error, Mesh, RemeshReport, Sample,
    brush::{KernelPoint, deform},
    bvh::{Bounds, Bvh, closest_triangle, face_bounds},
    mesh::adjacency,
    multires::{self, Level},
    remesh, topology,
    undo::Snapshot,
};

const MAX_STAMPS_PER_SAMPLE: usize = 4096;
const MAX_UNDO_BYTES: usize = 128 * 1024 * 1024;
const MAX_UNDO_ENTRIES: usize = 256;

/// Work performed by one explicit sample, including any spacing-generated stamps.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct StrokeReport {
    /// Number of brush stamps after spacing resampling.
    pub stamps: usize,
    /// Number of changed vertex writes; a vertex can be counted at several stamps.
    pub changed_vertices: usize,
    /// Number of edges split by adaptive topology.
    pub split_edges: usize,
    /// Number of safely collapsed edges.
    pub collapsed_edges: usize,
    /// Edges outside the detail band after safe topology operations; inspect before accepting.
    pub unresolved_edges: usize,
}

/// Current sculpt-session facts. Hash and volume are computed only on explicit request.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Stats {
    /// Current level vertex count.
    pub vertices: usize,
    /// Current level triangle count.
    pub triangles: usize,
    /// Active zero-based subdivision level.
    pub level: usize,
    /// Number of stored levels.
    pub levels: usize,
    /// Whether a stroke is active.
    pub stroke_active: bool,
    /// Number of completed undo entries.
    pub undo_entries: usize,
    /// Snapshot payload bytes in changed-node and structural undo records, excluding containers.
    pub undo_bytes: usize,
    /// Changed storage nodes in the active stroke, or zero between strokes.
    pub changed_nodes: usize,
    /// BLAKE3 of current mesh positions, triangles and masks in fixed little-endian order.
    pub hash: String,
    /// Current enclosed absolute signed volume.
    pub volume: f64,
}

#[derive(Clone, Debug)]
struct Active {
    brush: Brush,
    snapshot: Snapshot,
    previous: Option<Sample>,
    distance: f64,
    pending_delta: Vec3,
    grab: Option<Vec<(u32, f32, Vec3)>>,
}

#[derive(Debug)]
enum History {
    Nodes {
        level: usize,
        snapshots: Vec<(usize, Snapshot)>,
    },
    Structure {
        level: usize,
        levels: Vec<Level>,
    },
}

impl History {
    fn bytes(&self) -> usize {
        match self {
            Self::Nodes { snapshots, .. } => snapshots.iter().map(|(_, s)| s.bytes()).sum(),
            Self::Structure { levels, .. } => levels
                .iter()
                .map(|l| {
                    l.mesh.positions.len() * 16
                        + l.mesh.triangles.len() * 12
                        + l.parents.len() * 8
                        + l.displacement.len() * 12
                })
                .sum(),
        }
    }
}

/// Owned CPU sculpt session. Mutation uses begin/stroke/end; topology-changing operations require
/// an idle session. The host receives meshes by reference or clones them for rendering/export.
#[derive(Debug)]
pub struct Sculpt {
    levels: Vec<Level>,
    level: usize,
    vertices: Bvh,
    faces: Bvh,
    incident: Vec<Vec<u32>>,
    active: Option<Active>,
    history: Vec<History>,
}

impl Sculpt {
    /// Validate a mesh, initialize unmasked vertices and build both query BVHs.
    #[tracing::instrument(skip_all)]
    pub fn new(mesh: Mesh) -> Result<Self, Error> {
        mesh.validate()?;
        let vertices = Bvh::vertices(&mesh);
        let faces = Bvh::faces(&mesh);
        let incident = adjacency(&mesh);
        Ok(Self {
            levels: vec![Level::base(mesh)],
            level: 0,
            vertices,
            faces,
            incident,
            active: None,
            history: Vec::new(),
        })
    }

    /// The currently selected subdivision mesh.
    pub fn mesh(&self) -> &Mesh {
        &self.levels[self.level].mesh
    }

    /// Per-vertex protected fraction, in `[0, 1]` (one means fully protected).
    pub fn masks(&self) -> &[f32] {
        &self.levels[self.level].masks
    }

    /// Whether a stroke is active, without scanning mesh data.
    pub fn stroke_active(&self) -> bool {
        self.active.is_some()
    }

    /// Parameters held by the active stroke, or `None` between strokes.
    pub fn active_brush(&self) -> Option<&Brush> {
        self.active.as_ref().map(|active| &active.brush)
    }

    /// Number of stored subdivision levels without scanning mesh data.
    pub fn level_count(&self) -> usize {
        self.levels.len()
    }

    /// Object-space displacement relative to interpolated parent vertices at the given level.
    /// The base level has an empty displacement slice.
    /// Values describe the last committed hierarchy until the active stroke successfully ends.
    pub fn displacement(&self, level: usize) -> Result<&[[f32; 3]], Error> {
        self.levels
            .get(level)
            .map(|l| l.displacement.as_slice())
            .ok_or_else(|| Error::InvalidInput("level does not exist".into()))
    }

    /// Start a stroke with fixed parameters; returns an error if another stroke is active.
    pub fn begin(&mut self, brush: Brush) -> Result<(), Error> {
        self.idle()?;
        brush.validate()?;
        if brush.detail.is_some() && self.levels.len() > 1 {
            return Err(Error::State(
                "dyntopo requires a single level; remesh to reset levels".into(),
            ));
        }
        self.active = Some(Active {
            brush,
            snapshot: Snapshot::new(self.mesh()),
            previous: None,
            distance: 0.0,
            pending_delta: Vec3::ZERO,
            grab: None,
        });
        Ok(())
    }

    /// Apply an explicit sample. Spacing inserts linearly interpolated stamps in input order.
    /// Invalid or over-budget input leaves the mesh and stroke progression unchanged.
    #[tracing::instrument(skip_all)]
    pub fn stroke(&mut self, sample: Sample) -> Result<StrokeReport, Error> {
        sample.validate()?;
        let Some(mut active) = self.active.take() else {
            return Err(Error::State("begin a stroke first".into()));
        };
        let planned = stamps(&active, sample);
        let (samples, distance, pending_delta) = match planned {
            Ok(value) => value,
            Err(error) => {
                self.active = Some(active);
                return Err(error);
            }
        };
        let mut report = StrokeReport::default();
        let mut call_snapshot = Snapshot::new(self.mesh());
        let old_grab = active.grab.clone();
        let old_snapshot = active.snapshot.clone();
        for stamp in samples {
            if let Err(error) = self.stamp(&mut active, stamp, &mut call_snapshot, &mut report) {
                let level = &mut self.levels[self.level];
                call_snapshot.restore(&mut level.mesh, &mut level.masks);
                active.grab = old_grab;
                active.snapshot = old_snapshot;
                self.rebuild();
                self.active = Some(active);
                return Err(error);
            }
        }
        active.previous = Some(sample);
        active.distance = distance;
        active.pending_delta = pending_delta;
        self.active = Some(active);
        Ok(report)
    }

    fn stamp(
        &mut self,
        active: &mut Active,
        sample: Sample,
        call_snapshot: &mut Snapshot,
        report: &mut StrokeReport,
    ) -> Result<(), Error> {
        let brush = &active.brush;
        let selected = if brush.kind == BrushKind::Grab {
            if active.grab.is_none() {
                active.grab = Some(self.select(brush, sample));
            }
            active.grab.clone().unwrap_or_default()
        } else {
            self.select(brush, sample)
        };
        let mut contributions = BTreeMap::<u32, Vec<(Vec3, f32, f32)>>::new();
        for (id, weight, reflection) in selected {
            let position = self.mesh().point(id);
            let mirrored = reflect_sample(sample, reflection);
            let mut normal = Vec3::ZERO;
            let mut neighbors = Vec::new();
            if matches!(brush.kind, BrushKind::Inflate | BrushKind::Smooth) {
                for &f in &self.incident[id as usize] {
                    normal += self.mesh().face_normal(f as usize);
                    if brush.kind == BrushKind::Smooth {
                        for v in self.mesh().triangles[f as usize] {
                            if v != id {
                                neighbors.push(v);
                            }
                        }
                    }
                }
            }
            neighbors.sort_unstable();
            neighbors.dedup();
            let smooth = if neighbors.is_empty() {
                position
            } else {
                neighbors
                    .iter()
                    .fold(Vec3::ZERO, |sum, &v| sum + self.mesh().point(v))
                    / neighbors.len() as f32
            };
            let (p, mask) = deform(
                brush,
                mirrored,
                KernelPoint {
                    position,
                    normal: normal.normalize_or_zero(),
                    smooth,
                    weight,
                    mask: self.masks()[id as usize],
                },
            );
            if !p.is_finite() || p.abs().max_element() > 1e6 {
                return Err(Error::InvalidInput("stroke moves a vertex outside +/-1e6".into()));
            }
            contributions.entry(id).or_default().push((p, mask, weight));
        }
        let mut changes = Vec::with_capacity(contributions.len());
        for (id, values) in contributions {
            let position = self.mesh().point(id);
            let old_mask = self.masks()[id as usize];
            let (p, mask) = if values.len() == 1 {
                (values[0].0, values[0].1)
            } else {
                let mut delta = Vec3::ZERO;
                let mut mask_delta = 0.0;
                let mut total_weight = 0.0;
                let mut max_weight = 0.0_f32;
                for (p, mask, weight) in values {
                    delta += p - position;
                    mask_delta += mask - old_mask;
                    total_weight += weight;
                    max_weight = max_weight.max(weight);
                }
                let scale = max_weight / total_weight;
                (
                    position + delta * scale,
                    (old_mask + mask_delta * scale).clamp(0.0, 1.0),
                )
            };
            // Each reflection passed this check above; their blend can still reach further than any of them.
            if !p.is_finite() || p.abs().max_element() > 1e6 {
                return Err(Error::InvalidInput("stroke moves a vertex outside +/-1e6".into()));
            }
            if p != position || mask != old_mask {
                changes.push((id, p.to_array(), mask));
            }
        }
        let level = &mut self.levels[self.level];
        for &(id, p, mask) in &changes {
            active.snapshot.vertex(&level.mesh, &level.masks, id as usize);
            call_snapshot.vertex(&level.mesh, &level.masks, id as usize);
            level.mesh.positions[id as usize] = p;
            level.masks[id as usize] = mask;
        }
        let mut changed_faces = Vec::new();
        for &(v, _, _) in &changes {
            changed_faces.extend_from_slice(&self.incident[v as usize]);
        }
        changed_faces.sort_unstable();
        changed_faces.dedup();
        if changed_faces
            .iter()
            .any(|&f| level.mesh.face_normal(f as usize).length_squared() <= 1e-24)
        {
            return Err(Error::Topology("brush would create a zero-area triangle".into()));
        }
        let ids: Vec<_> = changes.iter().map(|c| c.0).collect();
        self.vertices
            .refit(&ids, |i| Bounds::point(Vec3::from_array(level.mesh.positions[i])));
        self.faces.refit(&changed_faces, |i| face_bounds(&level.mesh, i));
        report.changed_vertices += changes.len();
        report.stamps += 1;
        if let Some(detail) = brush.detail {
            let detail = match detail {
                DetailSize::World(d) => d,
                DetailSize::Screen(d) => d * sample.world_per_pixel,
            };
            for reflection in brush.symmetry.reflections() {
                let center = Vec3::from_array(sample.center) * reflection;
                let level = &mut self.levels[self.level];
                let (mesh, masks, result) =
                    topology::adapt(&level.mesh, &level.masks, center, brush.radius, detail)?;
                active
                    .snapshot
                    .difference(&level.mesh, &level.masks, &mesh, &masks);
                call_snapshot.difference(&level.mesh, &level.masks, &mesh, &masks);
                level.mesh = mesh;
                level.masks = masks;
                report.split_edges += result.split;
                report.collapsed_edges += result.collapsed;
                report.unresolved_edges += result.unresolved;
            }
            self.rebuild();
        }
        Ok(())
    }

    fn select(&self, brush: &Brush, sample: Sample) -> Vec<(u32, f32, Vec3)> {
        let mut selected = Vec::new();
        for reflection in brush.symmetry.reflections() {
            let center = Vec3::from_array(sample.center) * reflection;
            for id in self.vertices.query(center, brush.radius) {
                let distance = self.mesh().point(id).distance(center) / brush.radius;
                let weight = brush.falloff.weight(distance);
                if weight > 0.0 {
                    selected.push((id, weight, reflection));
                }
            }
        }
        selected.sort_by_key(|entry| entry.0);
        selected
    }

    /// Complete the stroke, propagate level edits and retain one undo transaction.
    #[tracing::instrument(skip_all)]
    pub fn end(&mut self) -> Result<(), Error> {
        let active = self
            .active
            .take()
            .ok_or_else(|| Error::State("no active stroke".into()))?;
        let mut snapshots = if self.levels.len() > 1 {
            multires::propagate(&mut self.levels, self.level, &active.snapshot)
        } else {
            Vec::new()
        };
        if self.levels.len() > 1 {
            if let Some(error) = self.levels.iter().find_map(|level| level.mesh.validate().err()) {
                for (i, snapshot) in snapshots {
                    let level = &mut self.levels[i];
                    snapshot.restore(&mut level.mesh, &mut level.masks);
                }
                self.active = Some(active);
                return Err(Error::Topology(format!("multires propagation: {error}")));
            }
            multires::refresh_details(&mut self.levels);
        }
        snapshots.push((self.level, active.snapshot));
        self.push_history(History::Nodes {
            level: self.level,
            snapshots,
        });
        Ok(())
    }

    /// Cancel an active stroke and restore the changed storage nodes.
    #[tracing::instrument(skip_all)]
    pub fn cancel(&mut self) -> Result<(), Error> {
        let active = self
            .active
            .take()
            .ok_or_else(|| Error::State("no active stroke".into()))?;
        let level = &mut self.levels[self.level];
        active.snapshot.restore(&mut level.mesh, &mut level.masks);
        self.rebuild();
        Ok(())
    }

    /// Undo the most recent completed stroke or structural operation.
    #[tracing::instrument(skip_all)]
    pub fn undo(&mut self) -> Result<(), Error> {
        self.idle()?;
        match self
            .history
            .pop()
            .ok_or_else(|| Error::State("undo history is empty".into()))?
        {
            History::Nodes { level, snapshots } => {
                for (i, snapshot) in snapshots {
                    let l = &mut self.levels[i];
                    snapshot.restore(&mut l.mesh, &mut l.masks);
                }
                self.level = level;
                multires::refresh_details(&mut self.levels);
            }
            History::Structure { level, levels } => {
                self.level = level;
                self.levels = levels;
            }
        }
        self.rebuild();
        Ok(())
    }

    /// Add an interpolatory subdivision level above the finest stored level and select it.
    #[tracing::instrument(skip_all)]
    pub fn subdivide(&mut self) -> Result<(), Error> {
        self.idle()?;
        if self.level + 1 != self.levels.len() {
            return Err(Error::State("select the finest level before subdividing".into()));
        }
        if self.levels.len() >= 8 {
            return Err(Error::Limit("at most eight subdivision levels".into()));
        }
        let next = multires::subdivide(&self.levels[self.level])?;
        next.mesh
            .validate()
            .map_err(|error| Error::Topology(format!("subdivision: {error}")))?;
        self.push_history(History::Structure {
            level: self.level,
            levels: self.levels.clone(),
        });
        self.levels.push(next);
        self.level += 1;
        self.rebuild();
        Ok(())
    }

    /// Select an existing subdivision level without recomputing untouched positions.
    #[tracing::instrument(skip_all)]
    pub fn set_level(&mut self, level: usize) -> Result<(), Error> {
        self.idle()?;
        if level >= self.levels.len() {
            return Err(Error::InvalidInput("level does not exist".into()));
        }
        if level != self.level {
            self.level = level;
            self.rebuild();
        }
        Ok(())
    }

    /// Reconstruct a closed mesh through a signed-distance grid and surface nets. On success,
    /// discard subdivision levels, reset masks and retain the previous structure for undo.
    #[tracing::instrument(skip_all)]
    pub fn remesh(&mut self, voxel_size: f32) -> Result<RemeshReport, Error> {
        self.idle()?;
        let (mesh, report) = remesh::remesh(self.mesh(), voxel_size)?;
        let old = std::mem::replace(&mut self.levels, vec![Level::base(mesh)]);
        self.push_history(History::Structure {
            level: self.level,
            levels: old,
        });
        self.level = 0;
        self.rebuild();
        Ok(report)
    }

    /// Query vertices inside an object-space sphere, sorted by vertex index.
    #[tracing::instrument(skip_all)]
    pub fn query_vertices(&self, center: [f32; 3], radius: f32) -> Result<Vec<u32>, Error> {
        let center = validate_query(center, radius)?;
        Ok(self
            .vertices
            .query(center, radius)
            .into_iter()
            .filter(|&v| self.mesh().point(v).distance_squared(center) <= radius * radius)
            .collect())
    }

    /// Query triangles intersecting an object-space sphere, sorted by face index.
    #[tracing::instrument(skip_all)]
    pub fn query_faces(&self, center: [f32; 3], radius: f32) -> Result<Vec<u32>, Error> {
        let center = validate_query(center, radius)?;
        Ok(self
            .faces
            .query(center, radius)
            .into_iter()
            .filter(|&f| {
                closest_triangle(
                    center,
                    self.mesh().triangles[f as usize].map(|v| self.mesh().point(v)),
                )
                .distance_squared(center)
                    <= radius * radius
            })
            .collect())
    }

    /// Current mesh and mask byte hash. This scans the mesh; do not include it in a frame budget.
    #[tracing::instrument(skip_all)]
    pub fn hash(&self) -> String {
        let mut h = blake3::Hasher::new();
        h.update(&(self.mesh().positions.len() as u64).to_le_bytes());
        h.update(&(self.mesh().triangles.len() as u64).to_le_bytes());
        for p in &self.mesh().positions {
            for x in p {
                h.update(&x.to_bits().to_le_bytes());
            }
        }
        for t in &self.mesh().triangles {
            for i in t {
                h.update(&i.to_le_bytes());
            }
        }
        for m in self.masks() {
            h.update(&m.to_bits().to_le_bytes());
        }
        h.finalize().to_hex().to_string()
    }

    /// Inspect counts, state, undo memory, hash and volume.
    #[tracing::instrument(skip_all)]
    pub fn stats(&self) -> Stats {
        Stats {
            vertices: self.mesh().positions.len(),
            triangles: self.mesh().triangles.len(),
            level: self.level,
            levels: self.levels.len(),
            stroke_active: self.active.is_some(),
            undo_entries: self.history.len(),
            undo_bytes: self.history.iter().map(History::bytes).sum(),
            changed_nodes: self.active.as_ref().map_or(0, |a| a.snapshot.nodes()),
            hash: self.hash(),
            volume: self.mesh().volume(),
        }
    }

    fn idle(&self) -> Result<(), Error> {
        if self.active.is_some() {
            Err(Error::State("end or cancel the active stroke first".into()))
        } else {
            Ok(())
        }
    }
    fn rebuild(&mut self) {
        self.vertices = Bvh::vertices(self.mesh());
        self.faces = Bvh::faces(self.mesh());
        self.incident = adjacency(self.mesh());
    }
    fn push_history(&mut self, history: History) {
        self.history.push(history);
        while self.history.len() > 1
            && (self.history.len() > MAX_UNDO_ENTRIES
                || self.history.iter().map(History::bytes).sum::<usize>() > MAX_UNDO_BYTES)
        {
            self.history.remove(0);
        }
    }
}

fn validate_query(center: [f32; 3], radius: f32) -> Result<Vec3, Error> {
    if center.iter().any(|x| !x.is_finite() || x.abs() > 1e6)
        || !radius.is_finite()
        || !(0.0..=1e5).contains(&radius)
    {
        return Err(Error::InvalidInput("query sphere".into()));
    }
    Ok(Vec3::from_array(center))
}

fn reflect_sample(mut sample: Sample, reflection: Vec3) -> Sample {
    sample.center = (Vec3::from_array(sample.center) * reflection).to_array();
    sample.normal = (Vec3::from_array(sample.normal) * reflection).to_array();
    sample.delta = (Vec3::from_array(sample.delta) * reflection).to_array();
    sample
}

fn stamps(active: &Active, sample: Sample) -> Result<(Vec<Sample>, f64, Vec3), Error> {
    let Some(previous) = active.previous else {
        return Ok((vec![sample], 0.0, Vec3::ZERO));
    };
    if active.brush.spacing == 0.0 {
        return Ok((vec![sample], 0.0, Vec3::ZERO));
    }
    let from = Vec3::from_array(previous.center).as_dvec3();
    let to = Vec3::from_array(sample.center).as_dvec3();
    let length = from.distance(to);
    let spacing = f64::from(active.brush.radius) * f64::from(active.brush.spacing);
    let count = ((active.distance + length) / spacing).floor() as usize;
    if count > MAX_STAMPS_PER_SAMPLE {
        return Err(Error::Limit(
            "sample produces more than 4096 spaced stamps".into(),
        ));
    }
    let mut out = Vec::with_capacity(count);
    let delta = Vec3::from_array(sample.delta);
    let mut applied = Vec3::ZERO;
    for i in 0..count {
        let t = ((spacing * (i + 1) as f64 - active.distance) / length).clamp(0.0, 1.0) as f32;
        let mut stamp = sample;
        stamp.center = from.lerp(to, f64::from(t)).as_vec3().to_array();
        let normal = Vec3::from_array(previous.normal).lerp(Vec3::from_array(sample.normal), t);
        stamp.normal = normal
            .try_normalize()
            .unwrap_or(Vec3::from_array(sample.normal).normalize())
            .to_array();
        stamp.pressure = previous.pressure + (sample.pressure - previous.pressure) * t;
        stamp.world_per_pixel =
            previous.world_per_pixel + (sample.world_per_pixel - previous.world_per_pixel) * t;
        let motion = active.pending_delta + delta * t;
        stamp.delta = (motion - applied).to_array();
        applied = motion;
        out.push(stamp);
    }
    Ok((
        out,
        active.distance + length - count as f64 * spacing,
        active.pending_delta + delta - applied,
    ))
}
