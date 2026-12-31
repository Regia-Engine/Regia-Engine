// SPDX-License-Identifier: MPL-2.0
//! From a `.garment.ron` and its meshes to a [`ClothSolver`]: [`CookedGarment::cook`] resolves the
//! meshes, maps, stitches and rest shapes, [`CookedGarment::bind`] resolves the skeleton, and the
//! [`BoundGarment`] builds the XPBD solver and turns a body pose into its targets and colliders.
//!
//! The material constants of the file become constraints as follows (`docs/formats/garment.md` has
//! the units):
//!
//! | In the file | In the solver |
//! |---|---|
//! | `tri_ke`, `tri_ka` | one membrane constraint per triangle, exact for a plane-stress sheet |
//! | `edge_ke` | dihedral compliance `1 / (edge_ke · L_rest)` per hinge |
//! | `density` | mass, a third of each triangle's rest area per corner |
//! | `pin`, `joint_pins` | inverse mass 0, moved to the target |
//! | `attach`, `attach_slack`, `attach_damping` | the pose pull with compliance `1 / attach_stiffness` |
//! | `stitches` | distance constraints with compliance `1 / stiffness`, never torn |
//!
//! The compliances of `xpbd_fallback` multiply the derived ones. The mesh edges are in the solver as
//! links that only measure, which is what per-edge tearing and tethers read.
//!
//! Sources: Macklin, Müller, Chentanez 2016 (compliance as inverse stiffness); Grinspun, Hirani,
//! Desbrun, Schröder 2003 ("Discrete Shells", hinge energy per rest edge length). Original code.

use std::collections::{BTreeMap, BTreeSet};
use std::ops::Range;

use regia_core::math::{Affine3A, Isometry, Vec3};

use super::super::asset::{ClothParams, SimMeshInput, check_mesh, edge_wings, rest_dihedral};
use super::super::fabric::FabricLayer;
use super::super::flexure::{Flexure, FlexureMaterial, FlexureRest, fold_angle};
use super::super::learned::solver::{LearnedAttachment, LearnedVertexConstraint};
use super::super::learned::{
    LearnedEnergyMesh, LearnedHinge, LearnedStitch, LearnedTet, LearnedTriangle, LearnedVertex,
    signed_dihedral_angle_f64,
};
use super::super::maps::REACH_UNSET;
use super::super::membrane::{Membrane, MembraneMaterial, WovenMaterial};
use super::super::{ClothCollider, ClothError, ClothShape, ClothSolver, PoseMaps, PoseTarget};
use super::{
    BodyMeshCollider, GarmentError, GarmentLayerSource, GarmentSolverChoice, GarmentSource, GarmentTetPart,
    LearnedClothParams, ModelRef, PatternRestKind, RestDihedralMode, StandInAxis, StandInProxy, StandInShape,
    invalid,
};

/// Most welded vertices of all layers together.
pub const MAX_GARMENT_PARTICLES: usize = 65_535;
/// Smallest pattern area of a triangle, in m².
const MIN_PATTERN_AREA: f64 = 1e-10;
/// Mass of a vertex in no triangle, in kilograms (the value `.cloth.ron` cooks with).
const LONE_VERTEX_MASS: f32 = 1e-3;
/// Reach and standoff of a vertex that has none, where other vertices do.
const UNLIMITED: f32 = f32::MAX;

/// Values of the vertex maps a layer leaves out (`docs/formats/garment.md`).
const DEFAULT_TRI_KE: f32 = 10.0;
const DEFAULT_TRI_KA: f32 = 20.0;
const DEFAULT_EDGE_KE: f32 = 1e-3;
const DEFAULT_DENSITY: f32 = 0.2;

/// The value of the vertex map `name` where a layer does not set it; `None` for a name that is not in
/// [`GARMENT_MAP_NAMES`](super::GARMENT_MAP_NAMES).
#[must_use]
pub fn map_default(name: &str) -> Option<f32> {
    Some(match name {
        "tri_ke" => DEFAULT_TRI_KE,
        "tri_ka" => DEFAULT_TRI_KA,
        "edge_ke" => DEFAULT_EDGE_KE,
        "density" => DEFAULT_DENSITY,
        "friction" => DEFAULT_FRICTION,
        "pin" | "attach" => 0.0,
        "sim_mix" => 1.0,
        "reach" | "standoff" => REACH_UNSET,
        _ => return None,
    })
}

fn bad_stitch(reason: String) -> GarmentError {
    GarmentError::BadStitch { reason }
}

fn solver_error(what: &str) -> impl Fn(ClothError) -> GarmentError + '_ {
    move |e| invalid(format!("{what}: {e}"))
}

/// The joints a garment is bound to: names and inverse bind matrices, in the order the joint
/// indices of the sim meshes use.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct GarmentSkeleton {
    names: Vec<String>,
    inverse_binds: Vec<Affine3A>,
}

impl GarmentSkeleton {
    /// A skeleton of `(name, inverse bind matrix)` per joint.
    ///
    /// # Errors
    /// [`GarmentError::AssetInvalid`] for a repeated name or a matrix that is not finite or has no
    /// inverse.
    pub fn new(joints: Vec<(String, Affine3A)>) -> Result<Self, GarmentError> {
        let mut seen = BTreeSet::new();
        for (name, inverse_bind) in &joints {
            if !seen.insert(name.as_str()) {
                return Err(invalid(format!("two skeleton joints are named {name:?}")));
            }
            if !inverse_bind.is_finite() {
                return Err(invalid(format!(
                    "the inverse bind matrix of joint {name:?} is not finite"
                )));
            }
            if inverse_bind.matrix3.determinant() == 0.0 {
                return Err(invalid(format!(
                    "the inverse bind matrix of joint {name:?} has no inverse"
                )));
            }
        }
        let (names, inverse_binds) = joints.into_iter().unzip();
        Ok(Self { names, inverse_binds })
    }

    /// Number of joints.
    #[must_use]
    pub fn len(&self) -> usize {
        self.names.len()
    }

    /// Whether there is no joint.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.names.is_empty()
    }

    /// Joint names in joint order.
    #[must_use]
    pub fn names(&self) -> &[String] {
        &self.names
    }

    /// World matrix of every joint in the bind pose.
    #[must_use]
    pub fn bind_pose(&self) -> Vec<Affine3A> {
        self.inverse_binds.iter().map(Affine3A::inverse).collect()
    }

    fn index_of(&self, what: &str, joint: &str) -> Result<usize, GarmentError> {
        self.names.iter().position(|name| name == joint).ok_or_else(|| {
            invalid(format!(
                "{what} names joint {joint:?}, which the skeleton does not have"
            ))
        })
    }
}

/// Where the body is at one moment.
#[derive(Debug, Clone, PartialEq)]
pub struct BodyPose {
    /// World transform of the entity that owns the garment.
    pub root: Isometry,
    /// World matrix of every joint in the order of the [`GarmentSkeleton`]; not read without one.
    pub joints: Vec<Affine3A>,
}

impl Default for BodyPose {
    fn default() -> Self {
        Self {
            root: Isometry::IDENTITY,
            joints: Vec::new(),
        }
    }
}

/// Where a layer's vertices are among the particles.
#[derive(Debug, Clone, PartialEq, Eq)]
struct LayerSpan {
    name: String,
    /// Particle of each sim vertex (welded vertices share one).
    particles: Vec<usize>,
}

/// What moves a particle's target.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Follow {
    position: Vec3,
    normal: Vec3,
    joints: [u16; 4],
    /// Sums to 1; all 0 follows the root.
    weights: [f32; 4],
}

#[derive(Debug, Clone, Copy)]
struct Hinge {
    /// Index of its garment layer.
    layer: usize,
    ids: [usize; 4],
    angle: f32,
    compliance: f32,
}

#[derive(Debug, Clone, Copy)]
struct Edge {
    ids: [usize; 2],
    rest: f32,
}

#[derive(Debug, Clone, Copy)]
struct Stitch {
    ids: [usize; 2],
    rest: f32,
    compliance: f32,
}

/// Coulomb friction of a vertex without a `friction` map.
const DEFAULT_FRICTION: f32 = 0.6;
/// Height of a unit normal from which a triangle counts as lying flat.
const LEVEL_NORMAL: f32 = 0.95;
/// Smallest Poisson's ratio of a volumetric trim; the tetrahedron energy has no limit at 0.
const MIN_POISSONS_RATIO: f32 = 1.0e-3;

/// The rest data the learned solver uses in place of the XPBD constraints.
#[derive(Debug, Clone, Default)]
struct LearnedRest {
    triangles: Vec<LearnedTriangle>,
    hinges: Vec<LearnedHinge>,
    stitches: Vec<LearnedStitch>,
    tets: Vec<LearnedTet>,
    /// Per particle.
    friction: Vec<f32>,
}

/// The rest shape of one layer, from which [`CookedGarment::set_fabric`] derives its constraints.
#[derive(Debug, Clone)]
struct LayerRest {
    /// Its triangles in the garment.
    triangles: Range<usize>,
    /// Per triangle the corners in the plane in meters, with the weft along the first axis and the
    /// warp along the second.
    grain: Vec<[[f32; 2]; 3]>,
    /// Per triangle what it folds against, as [`FlexureRest::across`].
    across: Vec<[Option<(usize, usize, f32)>; 3]>,
    /// Its triangles in the learned mesh.
    learned: Range<usize>,
    /// The learned hinge of every inner edge, whether it has stiffness or not, with the width in
    /// meters over which it averages the curvature.
    hinges: Vec<(LearnedHinge, f32)>,
    /// Lowest and highest mass per area in kg/m².
    density: [f32; 2],
}

/// Stiffness ranges a cloth network was trained on. A garment outside them may diverge on the
/// learned solver, so `Auto` runs it on XPBD.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ModelDomain {
    /// Membrane shear stiffness `tri_ke` in N/m.
    pub tri_ke: [f32; 2],
    /// Membrane area stiffness `tri_ka` in N/m.
    pub tri_ka: [f32; 2],
    /// Bending stiffness `edge_ke` in N.
    pub edge_ke: [f32; 2],
    /// Mass per area in kg/m².
    pub density: [f32; 2],
    /// Pose attachment stiffness in N/m.
    pub attach_stiffness: [f32; 2],
}

impl Default for ModelDomain {
    /// The ranges of the training distribution. The weights file does not store them.
    fn default() -> Self {
        Self {
            tri_ke: [1.0, 1000.0],
            tri_ka: [2.0, 2000.0],
            edge_ke: [0.0, 0.1],
            density: [0.08, 0.8],
            attach_stiffness: [0.0, 5000.0],
        }
    }
}

/// What a triangle's children need when remeshed tearing splits it: its rest shape in the 2D pattern,
/// density, membrane material and layer index.
type TriangleMeta = ([[f32; 2]; 3], f32, Option<MembraneMaterial>, u8);

/// A garment with its LOD 0 meshes resolved, not yet bound to a skeleton.
#[derive(Debug, Clone)]
pub struct CookedGarment {
    names_skeleton: Option<String>,
    /// `collision.proxies` of the source.
    proxies: Vec<String>,
    body_mesh: Option<BodyMeshCollider>,
    params: ClothParams,
    attach_stiffness: f32,
    layers: Vec<LayerSpan>,
    follow: Vec<Follow>,
    uvs: Vec<[f32; 2]>,
    mass: Vec<f32>,
    /// Per layer.
    rests: Vec<LayerRest>,
    layer_of: Vec<u8>,
    layer_gap: Option<f32>,
    edges: Vec<Edge>,
    hinges: Vec<Hinge>,
    triangles: Vec<[usize; 3]>,
    /// Per triangle, for remeshed tearing.
    tri_meta: Vec<TriangleMeta>,
    membranes: Vec<Membrane>,
    /// Bending of the layers with a fabric; the others have hinges.
    flexures: Vec<Flexure>,
    stitches: Vec<Stitch>,
    pose_maps: PoseMaps,
    slack: Vec<f32>,
    damping: Vec<f32>,
    /// Particle and joint name.
    joint_pins: Vec<(usize, String)>,
    stand_ins: Vec<StandInProxy>,
    choice: GarmentSolverChoice,
    model: Option<ModelRef>,
    learned_params: LearnedClothParams,
    learned: LearnedRest,
    /// Particles from here on belong to the volumetric trim.
    trim_start: usize,
}

impl CookedGarment {
    /// Cooks LOD 0 of `source` for the XPBD solver. `meshes` holds the sim mesh of every layer in
    /// layer order, each with the UV set its `UvPattern` names as `uvs`, in the bind-pose model space
    /// of the skeleton. `skeleton` is the skeleton file the garment names, when it names one: its
    /// joint names are checked here.
    ///
    /// A volumetric trim (`tets`) is left out; [`Self::cook_with_trim`] takes its mesh. The
    /// `friction` map is only for the learned solver: an XPBD contact has the friction of its
    /// collider.
    ///
    /// # Errors
    /// What [`GarmentSource::validate`] answers, then [`GarmentError::AssetInvalid`] for a mesh or map
    /// that does not fit and for an unknown joint, [`GarmentError::BadPattern`] for a layer without
    /// usable pattern triangles and [`GarmentError::BadStitch`] for a stitch past its mesh.
    pub fn cook(
        source: &GarmentSource,
        meshes: &[SimMeshInput],
        skeleton: Option<&GarmentSkeleton>,
    ) -> Result<Self, GarmentError> {
        Self::cook_with_trim(source, meshes, None, skeleton)
    }

    /// [`Self::cook`] with the mesh the garment's `tets` index. Its vertices become particles after
    /// those of the layers: the learned solver runs the tetrahedra, and on XPBD the trim follows the
    /// skinned pose and holds the cloth stitched to it.
    ///
    /// # Errors
    /// As [`Self::cook`], and [`GarmentError::AssetInvalid`] for a tetrahedron past the mesh or
    /// without volume.
    pub fn cook_with_trim(
        source: &GarmentSource,
        meshes: &[SimMeshInput],
        trim: Option<&SimMeshInput>,
        skeleton: Option<&GarmentSkeleton>,
    ) -> Result<Self, GarmentError> {
        source.validate()?;
        if meshes.len() != source.layers.len() {
            return Err(invalid(format!(
                "{} sim meshes for {} layers",
                meshes.len(),
                source.layers.len()
            )));
        }
        let (spans, count) = weld(source, meshes)?;
        let mut cooked = Self {
            names_skeleton: source.skeleton.clone(),
            proxies: source.collision.proxies.clone(),
            body_mesh: source.collision.body_mesh.clone(),
            params: source.xpbd_fallback,
            attach_stiffness: source.learned_params.attach_stiffness,
            layers: spans,
            follow: Vec::with_capacity(count),
            uvs: Vec::with_capacity(count),
            mass: vec![0.0; count],
            rests: Vec::with_capacity(source.layers.len()),
            layer_of: Vec::with_capacity(count),
            layer_gap: None,
            edges: Vec::new(),
            hinges: Vec::new(),
            triangles: Vec::new(),
            tri_meta: Vec::new(),
            membranes: Vec::new(),
            flexures: Vec::new(),
            stitches: Vec::new(),
            pose_maps: PoseMaps::default(),
            slack: Vec::new(),
            damping: Vec::new(),
            joint_pins: Vec::new(),
            stand_ins: source.collision.stand_ins.clone(),
            choice: source.solver,
            model: source.model.clone(),
            learned_params: source.learned_params,
            learned: LearnedRest::default(),
            trim_start: count,
        };
        let mut binding = PoseBuilder::new(count);
        for (index, (layer, mesh)) in source.layers.iter().zip(meshes).enumerate() {
            cooked.layer(index, layer, mesh, &mut binding)?;
        }
        if let (Some(part), Some(mesh)) = (&source.tets, trim) {
            cooked.trim(part, mesh, &mut binding)?;
        }
        for mass in &mut cooked.mass {
            if *mass <= 0.0 {
                *mass = LONE_VERTEX_MASS;
            }
        }
        binding.finish(&mut cooked);
        if source
            .layers
            .iter()
            .any(|l| l.layer_index != source.layers[0].layer_index)
        {
            cooked.layer_gap = source.layers.iter().map(|l| l.layer_gap).reduce(f32::max);
        }
        for (i, stitch) in source.stitches.iter().enumerate() {
            let stiffness = stitch.stiffness_or_default(&source.learned_params);
            if stitch.weld || stiffness <= 0.0 {
                continue;
            }
            let ids = [
                cooked.layers[stitch.a_layer as usize].particles[stitch.a_vertex as usize],
                cooked.layers[stitch.b_layer as usize].particles[stitch.b_vertex as usize],
            ];
            if ids[0] == ids[1] {
                return Err(bad_stitch(format!("stitches[{i}] joins two welded vertices")));
            }
            cooked.stitch(ids, stitch.rest_length, stiffness);
        }
        if let (Some(part), true) = (&source.tets, cooked.trim_start < cooked.follow.len()) {
            for (i, stitch) in part.attach_stitches.iter().enumerate() {
                let stiffness = stitch.stiffness_or_default(&source.learned_params);
                if stiffness <= 0.0 {
                    continue;
                }
                let layer = &cooked.layers[stitch.a_layer as usize].particles;
                let (Some(&a), b) = (
                    layer.get(stitch.a_vertex as usize),
                    cooked.trim_start + stitch.b_vertex as usize,
                ) else {
                    return Err(bad_stitch(format!(
                        "tets.attach_stitches[{i}] names vertex {} of a layer with {}",
                        stitch.a_vertex,
                        layer.len()
                    )));
                };
                if b >= cooked.follow.len() {
                    return Err(bad_stitch(format!(
                        "tets.attach_stitches[{i}] names vertex {} of a trim with {}",
                        stitch.b_vertex,
                        cooked.follow.len() - cooked.trim_start
                    )));
                }
                cooked.stitch([a, b], stitch.rest_length, stiffness);
            }
        }
        if let (Some(_), Some(skeleton)) = (&source.skeleton, skeleton) {
            cooked.resolve_joints(skeleton)?;
        }
        Ok(cooked)
    }

    fn stitch(&mut self, ids: [usize; 2], rest: f32, stiffness: f32) {
        self.stitches.push(Stitch {
            ids,
            rest,
            compliance: 1.0 / stiffness,
        });
        self.learned.stitches.push(LearnedStitch {
            u: ids[0] as u32,
            v: ids[1] as u32,
            rest_length: rest,
            stiffness,
        });
    }

    /// Appends the particles and tetrahedra of the volumetric trim.
    fn trim(
        &mut self,
        part: &GarmentTetPart,
        mesh: &SimMeshInput,
        binding: &mut PoseBuilder,
    ) -> Result<(), GarmentError> {
        let count = mesh.positions.len();
        let start = self.trim_start;
        if start + count > MAX_GARMENT_PARTICLES {
            return Err(invalid(format!(
                "the garment and its trim have {} vertices, the most is {MAX_GARMENT_PARTICLES}",
                start + count
            )));
        }
        if mesh.positions.iter().any(|p| !p.is_finite()) {
            return Err(invalid("the trim mesh has a position that is not finite"));
        }
        for (v, &position) in mesh.positions.iter().enumerate() {
            self.follow.push(Follow {
                position,
                normal: Vec3::ZERO,
                joints: mesh.joints.get(v).copied().unwrap_or_default(),
                weights: unit_sum(mesh.weights.get(v).copied().unwrap_or_default()),
            });
        }
        let layer = self.layer_of.iter().copied().max().unwrap_or(0);
        self.layer_of.resize(start + count, layer);
        self.uvs.resize(start + count, [0.0, 0.0]);
        self.mass.resize(start + count, 0.0);
        self.learned.friction.resize(start + count, DEFAULT_FRICTION);
        binding.trim(count);
        let nu = part.poissons_ratio.max(MIN_POISSONS_RATIO);
        for (t, tet) in part.tets.iter().enumerate() {
            if tet.iter().any(|&v| v as usize >= count) {
                return Err(invalid(format!(
                    "tets[{t}] names a vertex past the {count} of the trim mesh"
                )));
            }
            let mut rest = LearnedTet::from_rest_3d(*tet, &mesh.positions, part.youngs_modulus, nu)
                .ok_or_else(|| invalid(format!("tets[{t}] has no volume")))?;
            // Particle counts are at most MAX_GARMENT_PARTICLES, so they fit.
            rest.indices = tet.map(|v| v + start as u32);
            for &v in tet {
                self.mass[start + v as usize] += rest.rest_volume.abs() * part.density / 4.0;
            }
            self.learned.tets.push(rest);
        }
        Ok(())
    }

    fn layer(
        &mut self,
        index: usize,
        layer: &GarmentLayerSource,
        mesh: &SimMeshInput,
        binding: &mut PoseBuilder,
    ) -> Result<(), GarmentError> {
        let what = format!("layer {:?}", layer.name);
        let count = mesh.positions.len();
        let map = |name: &'static str, default: f32| match layer.maps.get(name) {
            Some(data) => data.expand(count, name).map_err(solver_error(&what)),
            None => Ok(vec![default; count]),
        };
        let particles = self.layers[index].particles.clone();
        // A welded vertex takes its placement from the first vertex of its group, which is the one
        // that added the particle.
        let normals = vertex_normals(mesh);
        for v in 0..count {
            if particles[v] == self.follow.len() {
                self.follow.push(Follow {
                    position: mesh.positions[v],
                    normal: normals[v],
                    joints: mesh.joints.get(v).copied().unwrap_or_default(),
                    weights: unit_sum(mesh.weights.get(v).copied().unwrap_or_default()),
                });
                let uv = mesh
                    .uvs
                    .get(v)
                    .copied()
                    .unwrap_or([mesh.positions[v].x, mesh.positions[v].y]);
                self.uvs.push(uv);
                self.layer_of.push(layer.layer_index);
            }
        }
        let friction = map("friction", DEFAULT_FRICTION)?;
        self.learned.friction.resize(self.follow.len(), 0.0);
        // Of welded vertices the roughest counts.
        for (&p, &value) in particles.iter().zip(&friction) {
            self.learned.friction[p] = self.learned.friction[p].max(value);
        }

        let (tri_ke, tri_ka) = (map("tri_ke", DEFAULT_TRI_KE)?, map("tri_ka", DEFAULT_TRI_KA)?);
        let (edge_ke, density) = (map("edge_ke", DEFAULT_EDGE_KE)?, map("density", DEFAULT_DENSITY)?);
        let mut range = [f32::INFINITY, f32::NEG_INFINITY];
        for &value in &density {
            range = [range[0].min(value), range[1].max(value)];
        }
        let first = self.triangles.len();
        let first_learned = self.learned.triangles.len();
        let mean = |values: &[f32], ids: &[u32]| {
            ids.iter().map(|&i| values[i as usize]).sum::<f32>() / ids.len() as f32
        };
        let patterns = rest_patterns(layer, mesh)?;
        // Rest length of each welded edge: the mean over the triangles that share it.
        let mut lengths: BTreeMap<(u32, u32), (f32, u32)> = BTreeMap::new();
        let mut welded = Vec::with_capacity(mesh.triangles.len());
        for (t, (corners, pattern)) in mesh.triangles.iter().zip(&patterns).enumerate() {
            let ids = corners.map(|i| particles[i as usize]);
            if ids[0] == ids[1] || ids[1] == ids[2] || ids[2] == ids[0] {
                return Err(bad_stitch(format!(
                    "{what}: a weld joins two corners of triangle {t}"
                )));
            }
            let area = pattern_area(pattern) as f32;
            for (&corner, &id) in corners.iter().zip(&ids) {
                self.mass[id] += area / 3.0 * density[corner as usize];
            }
            let triangle = self.triangles.len();
            self.triangles.push(ids);
            // Particle counts are at most MAX_GARMENT_PARTICLES, so they fit.
            let small = ids.map(|i| i as u32);
            for (a, b) in [(0, 1), (1, 2), (2, 0)] {
                let (u, v) = (pattern[b][0] - pattern[a][0], pattern[b][1] - pattern[a][1]);
                let entry = lengths
                    .entry((small[a].min(small[b]), small[a].max(small[b])))
                    .or_default();
                entry.0 += (u * u + v * v).sqrt();
                entry.1 += 1;
            }
            welded.push(small);
            let (ke, ka) = (mean(&tri_ke, corners), mean(&tri_ka, corners));
            let wide = pattern.map(|corner| corner.map(f64::from));
            self.learned.triangles.extend(LearnedTriangle::from_rest_2d(
                small,
                layer.layer_index,
                wide,
                ke,
                ka,
            ));
            let material = MembraneMaterial {
                ke,
                ka,
                stretch_scale: self.params.stretch_compliance,
                shear_scale: self.params.shear_compliance,
            };
            let tri_density = mean(&density, corners);
            self.tri_meta
                .push((*pattern, tri_density, Some(material), layer.layer_index));
            let membrane =
                Membrane::new(ids, triangle, *pattern, material).map_err(|e| GarmentError::BadPattern {
                    reason: format!("{what} triangle {t}: {e}"),
                })?;
            self.membranes.extend(membrane);
        }

        // Per edge the triangles on it, as (triangle in the layer, its edge).
        let mut sides: BTreeMap<(u32, u32), Vec<(usize, usize)>> = BTreeMap::new();
        for (t, small) in welded.iter().enumerate() {
            for (k, (a, b)) in [(0, 1), (1, 2), (2, 0)].into_iter().enumerate() {
                let key = (small[a].min(small[b]), small[a].max(small[b]));
                sides.entry(key).or_default().push((t, k));
            }
        }
        let mut across = vec![[None; 3]; welded.len()];
        let mut bends = Vec::new();

        let mut angles = BTreeMap::new();
        let mut default_angle = 0.0;
        if let RestDihedralMode::Authored {
            default_rad,
            overrides,
        } = &layer.rest_dihedrals
        {
            default_angle = default_rad.abs();
            for hinge in overrides {
                let of = |v: u32| {
                    particles
                        .get(v as usize)
                        .map(|&p| p as u32)
                        .ok_or_else(|| invalid(format!("{what} hinge edge names vertex {v} of {count}")))
                };
                let (a, b) = (of(hinge.edge.0)?, of(hinge.edge.1)?);
                angles.insert((a.min(b), a.max(b)), hinge.angle_rad.abs());
            }
        }
        // `edge_ke` of a particle: the value of the first vertex welded into it.
        let mut hinge_ke = BTreeMap::new();
        for (v, &p) in particles.iter().enumerate() {
            hinge_ke.entry(p as u32).or_insert(edge_ke[v]);
        }
        for (&(a, b), wings) in &edge_wings(&welded) {
            let (sum, uses) = lengths[&(a, b)];
            let rest = sum / uses as f32;
            self.edges.push(Edge {
                ids: [a as usize, b as usize],
                rest,
            });
            let authored = angles.remove(&(a, b));
            if wings.len() != 2 || wings[0] == wings[1] {
                if authored.is_some() {
                    return Err(invalid(format!(
                        "{what} gives an angle to an edge that is not between two triangles"
                    )));
                }
                continue;
            }
            let small = [a, b, wings[0], wings[1]];
            let ids = small.map(|i| i as usize);
            let edge_ke = small.iter().map(|i| hinge_ke[i]).sum::<f32>() / 4.0;
            let angle = match &layer.rest_dihedrals {
                RestDihedralMode::Flat => 0.0,
                RestDihedralMode::FromRestMesh => rest_dihedral(ids.map(|i| self.follow[i].position)),
                RestDihedralMode::Authored { .. } => authored.unwrap_or(default_angle),
            };
            // The magnitude of the rest angle, folded the way of the rest mesh.
            let signed = |fold: f32| match &layer.rest_dihedrals {
                RestDihedralMode::FromRestMesh => fold,
                _ => angle.copysign(fold),
            };
            let mut width = 0.0;
            if let [one, other] = sides[&(a, b)][..] {
                for ((t, k), (neighbor, j)) in [(one, other), (other, one)] {
                    let corner = |i: usize| welded[t][(k + i) % 3] as usize;
                    let wing = welded[neighbor][(j + 2) % 3] as usize;
                    let points = [corner(0), corner(1), corner(2), wing].map(|i| self.follow[i].position);
                    across[t][k] = Some((first + neighbor, wing, signed(fold_angle(points))));
                    width += pattern_area(&patterns[t]) as f32 / rest;
                }
            }
            // The learned energy has signed angles.
            let [xa, xb, x0, x1] = ids.map(|i| self.follow[i].position.as_dvec3());
            let fold = signed_dihedral_angle_f64(x0, x1, xa, xb).unwrap_or(0.0) as f32;
            let hinge = LearnedHinge {
                indices: [small[2], small[3], small[0], small[1]],
                rest_length: rest,
                rest_angle: signed(fold),
                edge_ke,
            };
            bends.push((hinge, width));
            let stiffness = edge_ke * rest;
            let compliance = self.params.bend_compliance / stiffness;
            if !compliance.is_finite() {
                continue;
            }
            self.hinges.push(Hinge {
                layer: index,
                ids,
                angle,
                compliance,
            });
        }
        if !angles.is_empty() {
            return Err(invalid(format!(
                "{what} gives an angle to an edge the sim mesh does not have"
            )));
        }

        let resisting = bends.iter().filter(|(hinge, _)| hinge.edge_ke > 0.0);
        self.learned.hinges.extend(resisting.map(|(hinge, _)| *hinge));
        self.rests.push(LayerRest {
            triangles: first..self.triangles.len(),
            grain: grain(layer, mesh, patterns),
            across,
            learned: first_learned..self.learned.triangles.len(),
            hinges: bends,
            density: range,
        });

        binding.layer(&what, layer, &particles)?;
        for pin in &layer.joint_pins {
            let particle = *particles.get(pin.vertex as usize).ok_or_else(|| {
                invalid(format!(
                    "{what} joint_pins names vertex {} of {count}",
                    pin.vertex
                ))
            })?;
            if let Some((_, other)) = self.joint_pins.iter().find(|(p, _)| *p == particle) {
                if *other != pin.joint {
                    return Err(invalid(format!(
                        "{what} pins welded vertices to the joints {other:?} and {:?}",
                        pin.joint
                    )));
                }
                continue;
            }
            self.joint_pins.push((particle, pin.joint.clone()));
        }
        Ok(())
    }

    /// Makes `layer` of `fabric`. Its mass, stretch, shear and bending come from the fabric's numbers
    /// and the rest shape of the triangles, in place of the layer's `density`, `tri_ke`, `tri_ka` and
    /// `edge_ke` maps; the compliances of `xpbd_fallback` still multiply the result. The warp runs along
    /// the second axis of the layer's pattern UVs. A layer whose rest shape is the mesh itself has it
    /// along the bind pose's height.
    ///
    /// The learned solver has isotropic sheets without hysteresis: it gets the closest one
    /// ([`FabricLayer::isotropic`]).
    ///
    /// # Errors
    /// [`GarmentError::AssetInvalid`] for a layer the garment does not have and for a value
    /// [`FabricLayer::validate`] refuses. Nothing changes then.
    pub fn set_fabric(&mut self, layer: &str, fabric: &FabricLayer) -> Result<(), GarmentError> {
        let index = self.layers.iter().position(|l| l.name == layer).ok_or_else(|| {
            let known: Vec<&str> = self.layers.iter().map(|l| l.name.as_str()).collect();
            invalid(format!(
                "no layer is named {layer:?} (known: {})",
                known.join(", ")
            ))
        })?;
        let what = format!("layer {layer:?}: fabric");
        fabric.validate().map_err(solver_error(&what))?;

        let rest = &self.rests[index];
        let sheet = &fabric.fabric;
        let woven = WovenMaterial {
            warp: sheet.stretch_warp,
            weft: sheet.stretch_weft,
            shear: sheet.shear,
            poisson: sheet.poisson,
            stretch_scale: self.params.stretch_compliance,
            shear_scale: self.params.shear_compliance,
        };
        let bend = FlexureMaterial {
            bending: fabric.bending(),
            friction: fabric.friction_moment(),
            scale: self.params.bend_compliance,
        };
        let density = fabric.density();
        let mut membranes = Vec::with_capacity(rest.grain.len());
        let mut flexures = Vec::with_capacity(rest.grain.len());
        let mut masses: BTreeMap<usize, f32> = BTreeMap::new();
        for ((triangle, pattern), across) in rest.triangles.clone().zip(&rest.grain).zip(&rest.across) {
            let ids = self.triangles[triangle];
            membranes.extend(Membrane::woven(ids, triangle, *pattern, woven).map_err(|e| {
                GarmentError::BadPattern {
                    reason: format!("{what}: {e}"),
                }
            })?);
            flexures.extend(Flexure::new(
                &FlexureRest {
                    ids,
                    triangle,
                    pattern: *pattern,
                    across: *across,
                },
                bend,
            ));
            for id in ids {
                *masses.entry(id).or_default() += pattern_area(pattern) as f32 / 3.0 * density;
            }
        }

        // The solver projects the constraints in this order: keep that of the triangles.
        let span = rest.triangles.clone();
        self.membranes.retain(|m| !span.contains(&m.triangle));
        self.membranes.extend(membranes);
        self.membranes.sort_by_key(|m| m.triangle);
        self.flexures.retain(|f| !span.contains(&f.triangle()));
        self.flexures.extend(flexures);
        self.flexures.sort_by_key(Flexure::triangle);
        self.hinges.retain(|h| h.layer != index);
        for (id, mass) in masses {
            self.mass[id] = mass;
        }

        let (ke, ka) = fabric.isotropic();
        for triangle in &mut self.learned.triangles[rest.learned.clone()] {
            triangle.mu = ke;
            triangle.bulk = ke + ka;
        }
        let rest = &mut self.rests[index];
        rest.density = [density; 2];
        for (hinge, width) in &mut rest.hinges {
            let edge_ke = fabric.bending() / *width;
            hinge.edge_ke = if edge_ke.is_finite() { edge_ke } else { 0.0 };
        }
        self.learned.hinges.clear();
        let all = self.rests.iter().flat_map(|rest| &rest.hinges);
        self.learned.hinges.extend(
            all.filter(|(hinge, _)| hinge.edge_ke > 0.0)
                .map(|(hinge, _)| *hinge),
        );
        Ok(())
    }

    /// Mass per layer in kg, by name. Welded vertices count for the layer they are in; a volumetric trim
    /// is left out.
    pub fn layer_masses(&self) -> impl Iterator<Item = (&str, f32)> + '_ {
        self.layers.iter().map(|layer| {
            let particles: BTreeSet<usize> = layer.particles.iter().copied().collect();
            (layer.name.as_str(), particles.iter().map(|&p| self.mass[p]).sum())
        })
    }

    /// Replaces the parameters of the learned solver, for a caller that tunes a garment while it runs. The
    /// stiffness of attachments and stitches stays as cooked.
    pub fn set_learned_params(&mut self, params: LearnedClothParams) {
        self.learned_params = params;
    }

    /// The parameters of the learned solver.
    #[must_use]
    pub fn learned_params(&self) -> &LearnedClothParams {
        &self.learned_params
    }

    /// Names of the body proxies the garment collides with; empty means every one.
    #[must_use]
    pub fn proxy_names(&self) -> &[String] {
        &self.proxies
    }

    /// The skinned mesh the garment collides with, when it names one.
    #[must_use]
    pub fn body_mesh(&self) -> Option<&BodyMeshCollider> {
        self.body_mesh.as_ref()
    }

    /// The solver the garment asks for.
    #[must_use]
    pub fn solver_choice(&self) -> GarmentSolverChoice {
        self.choice
    }

    /// The trained model the garment names.
    #[must_use]
    pub fn model(&self) -> Option<&ModelRef> {
        self.model.as_ref()
    }

    /// The joint of every joint pin and stand-in, in their order.
    fn resolve_joints(&self, skeleton: &GarmentSkeleton) -> Result<(Vec<usize>, Vec<usize>), GarmentError> {
        let pins = self
            .joint_pins
            .iter()
            .map(|(_, joint)| skeleton.index_of("joint_pins", joint))
            .collect::<Result<_, _>>()?;
        let stand_ins = self
            .stand_ins
            .iter()
            .map(|proxy| skeleton.index_of("stand_ins", &proxy.joint))
            .collect::<Result<_, _>>()?;
        Ok((pins, stand_ins))
    }

    /// Binds the garment. `skeleton` is the one the garment names, or the one of the entity that owns
    /// it when it names none; without either, the garment follows the entity's transform.
    ///
    /// # Errors
    /// [`GarmentError::BindNoSkeleton`] when there is no skeleton and the garment names one or has
    /// joint pins or stand-in colliders; [`GarmentError::AssetInvalid`] for a joint name or a joint
    /// index of a sim mesh the skeleton does not have.
    pub fn bind(self, skeleton: Option<GarmentSkeleton>) -> Result<BoundGarment, GarmentError> {
        let Some(skeleton) = skeleton else {
            let reason = if let Some(name) = &self.names_skeleton {
                format!("the garment uses the skeleton {name:?}, which was not given")
            } else if let Some((_, joint)) = self.joint_pins.first() {
                format!("joint_pins names joint {joint:?} and there is no skeleton")
            } else if let Some(proxy) = self.stand_ins.first() {
                format!("stand_ins names joint {:?} and there is no skeleton", proxy.joint)
            } else {
                return Ok(BoundGarment {
                    cooked: self,
                    skeleton: None,
                    pin_joints: Vec::new(),
                    stand_in_joints: Vec::new(),
                });
            };
            return Err(GarmentError::BindNoSkeleton { reason });
        };
        let (pin_joints, stand_in_joints) = self.resolve_joints(&skeleton)?;
        let joints = skeleton.len();
        for follow in &self.follow {
            for (&joint, &weight) in follow.joints.iter().zip(&follow.weights) {
                if weight > 0.0 && usize::from(joint) >= joints {
                    return Err(invalid(format!(
                        "a sim mesh is skinned to joint {joint} of a skeleton with {joints}"
                    )));
                }
            }
        }
        Ok(BoundGarment {
            cooked: self,
            skeleton: Some(skeleton),
            pin_joints,
            stand_in_joints,
        })
    }
}

/// A garment bound to its skeleton or to an entity transform.
#[derive(Debug, Clone)]
pub struct BoundGarment {
    cooked: CookedGarment,
    skeleton: Option<GarmentSkeleton>,
    pin_joints: Vec<usize>,
    stand_in_joints: Vec<usize>,
}

impl BoundGarment {
    /// Number of particles, which is the number of targets and positions.
    #[must_use]
    pub fn particle_count(&self) -> usize {
        self.cooked.follow.len()
    }

    /// The particle of every sim vertex of a layer, by layer name.
    #[must_use]
    pub fn layer_particles(&self, layer: &str) -> Option<&[usize]> {
        self.cooked
            .layers
            .iter()
            .find(|span| span.name == layer)
            .map(|span| span.particles.as_slice())
    }

    /// Mass per layer in kg, by name, as [`CookedGarment::layer_masses`].
    pub fn layer_masses(&self) -> impl Iterator<Item = (&str, f32)> + '_ {
        self.cooked.layer_masses()
    }

    /// Clones every `(layer_name, particle_indices)` entry so a preview can track split-added
    /// particles per layer.
    pub(in crate::cloth) fn layer_names_and_particles(&self) -> Vec<(String, Vec<usize>)> {
        self.cooked
            .layers
            .iter()
            .map(|span| (span.name.clone(), span.particles.clone()))
            .collect()
    }
    /// Triangles as particle indices, layer after layer.
    #[must_use]
    pub fn triangles(&self) -> &[[usize; 3]] {
        &self.cooked.triangles
    }

    /// The skeleton in use.
    #[must_use]
    pub fn skeleton(&self) -> Option<&GarmentSkeleton> {
        self.skeleton.as_ref()
    }

    /// The solver the garment asks for.
    #[must_use]
    pub fn solver_choice(&self) -> GarmentSolverChoice {
        self.cooked.choice
    }

    /// The network weights the garment names.
    #[must_use]
    pub fn model(&self) -> Option<&ModelRef> {
        self.cooked.model.as_ref()
    }

    /// Parameters of the learned solver.
    #[must_use]
    pub fn learned_params(&self) -> &LearnedClothParams {
        &self.cooked.learned_params
    }

    /// Rest position of every particle in the skeleton's bind space.
    pub fn rest_positions(&self) -> impl ExactSizeIterator<Item = Vec3> + '_ {
        self.cooked.follow.iter().map(|follow| follow.position)
    }

    /// First particle of the volumetric trim; the particle count without one.
    #[must_use]
    pub fn trim_start(&self) -> usize {
        self.cooked.trim_start
    }

    /// Surface friction of every particle, from the `friction` maps.
    #[must_use]
    pub fn friction(&self) -> &[f32] {
        &self.cooked.learned.friction
    }

    /// The skinned mesh the garment collides with, when it names one.
    #[must_use]
    pub fn body_mesh(&self) -> Option<&BodyMeshCollider> {
        self.cooked.body_mesh.as_ref()
    }

    /// Particle pairs held together by a stitch.
    pub fn stitched(&self) -> impl Iterator<Item = [usize; 2]> + '_ {
        self.cooked.stitches.iter().map(|stitch| stitch.ids)
    }

    /// For every particle of this garment the particle of `from` nearest to it in the bind pose, on
    /// the same layer when `from` has that layer. A tie goes to the lower index. This maps the state of
    /// one LOD of a garment onto another.
    #[must_use]
    pub fn nearest_rest(&self, from: &BoundGarment) -> Vec<u32> {
        let (new, old) = (&self.cooked, &from.cooked);
        let mut by_layer: BTreeMap<u8, Vec<usize>> = BTreeMap::new();
        for (i, &layer) in old.layer_of.iter().enumerate() {
            by_layer.entry(layer).or_default().push(i);
        }
        let every: Vec<usize> = (0..old.follow.len()).collect();
        new.follow
            .iter()
            .zip(&new.layer_of)
            .map(|(follow, layer)| {
                let candidates = by_layer.get(layer).unwrap_or(&every);
                let mut best = (f32::INFINITY, 0);
                for &i in candidates {
                    let distance = old.follow[i].position.distance_squared(follow.position);
                    if distance < best.0 {
                        best = (distance, i);
                    }
                }
                best.1 as u32
            })
            .collect()
    }

    /// The triangles of a skinned mesh at `pose`, moved `offset` meters out along the vertex normals.
    ///
    /// # Errors
    /// As [`Self::pose_targets`]; [`ClothError::NonFinite`] also for a mesh skinned to a joint the
    /// skeleton does not have.
    pub(in crate::cloth) fn skinned_triangles(
        &self,
        mesh: &SimMeshInput,
        pose: &BodyPose,
        offset: f32,
    ) -> Result<Vec<[Vec3; 3]>, ClothError> {
        let palette = self.palette(pose)?;
        let root = Affine3A::from_rotation_translation(pose.root.rotation, pose.root.translation);
        let mut points = Vec::with_capacity(mesh.positions.len());
        for (i, &position) in mesh.positions.iter().enumerate() {
            let matrix = match (mesh.joints.get(i), mesh.weights.get(i)) {
                (Some(joints), Some(weights)) if !palette.is_empty() && *weights != [0.0; 4] => {
                    if joints
                        .iter()
                        .zip(weights)
                        .any(|(&joint, &w)| w > 0.0 && usize::from(joint) >= palette.len())
                    {
                        return Err(ClothError::NonFinite {
                            what: "body_mesh joint",
                        });
                    }
                    blend_weights(&palette, joints, weights)
                }
                _ => root,
            };
            points.push(matrix.transform_point3(position));
        }
        let mut normals = vec![Vec3::ZERO; points.len()];
        let corners = |t: &[u32; 3]| t.map(|i| i as usize);
        for t in &mesh.triangles {
            let [a, b, c] = corners(t);
            let normal = (points[b] - points[a]).cross(points[c] - points[a]);
            for i in [a, b, c] {
                normals[i] += normal;
            }
        }
        for (point, normal) in points.iter_mut().zip(&normals) {
            *point += normal.normalize_or_zero() * offset;
        }
        Ok(mesh
            .triangles
            .iter()
            .map(|t| corners(t).map(|i| points[i]))
            .collect())
    }

    /// Whether a particle is moved by the pose alone.
    fn pinned(&self) -> Vec<bool> {
        let c = &self.cooked;
        let mut pinned = vec![false; c.follow.len()];
        for (pin, &reach) in pinned.iter_mut().zip(&c.pose_maps.reach) {
            *pin = reach == 0.0;
        }
        for &(particle, _) in &c.joint_pins {
            pinned[particle] = true;
        }
        // The trim is only held by its stitches on the learned solver.
        pinned[c.trim_start..].fill(false);
        pinned
    }

    /// The garment as the learned solver's potential, in particle order.
    #[must_use]
    pub fn learned_mesh(&self) -> LearnedEnergyMesh {
        let c = &self.cooked;
        let vertices = self
            .pinned()
            .into_iter()
            .enumerate()
            .map(|(i, pin)| LearnedVertex {
                mass: c.mass[i],
                attach: c.pose_maps.pose_pull.get(i).copied().unwrap_or(0.0),
                contact_radius: c.learned_params.contact_radius,
                friction: c.learned.friction[i],
                pin,
                layer: c.layer_of[i],
            })
            .collect();
        LearnedEnergyMesh {
            vertices,
            triangles: c.learned.triangles.clone(),
            hinges: c.learned.hinges.clone(),
            stitches: c.learned.stitches.clone(),
            tets: c.learned.tets.clone(),
        }
    }

    /// Whether the pose normals bound any particle.
    pub(in crate::cloth) fn has_standoff(&self) -> bool {
        !self.cooked.pose_maps.standoff.is_empty()
    }

    /// Slack and damper of every particle's attachment; empty when no layer has either.
    #[must_use]
    pub fn learned_attachments(&self) -> Vec<LearnedAttachment> {
        let c = &self.cooked;
        if c.slack.is_empty() && c.damping.is_empty() {
            return Vec::new();
        }
        (0..c.follow.len())
            .map(|i| LearnedAttachment {
                slack: c.slack.get(i).copied().unwrap_or(0.0),
                damping: c.damping.get(i).copied().unwrap_or(0.0),
            })
            .collect()
    }

    /// Reach and stand-off of every particle around `targets`.
    #[must_use]
    pub fn learned_constraints(&self, targets: &[PoseTarget]) -> Vec<LearnedVertexConstraint> {
        let maps = &self.cooked.pose_maps;
        let bound = |map: &[f32], i: usize| map.get(i).copied().filter(|&v| v < UNLIMITED);
        targets
            .iter()
            .enumerate()
            .map(|(i, target)| LearnedVertexConstraint {
                reach: bound(&maps.reach, i).filter(|_| i < self.cooked.trim_start),
                standoff: bound(&maps.standoff, i).map(|v| v.max(0.0)),
                normal: target.normal,
            })
            .collect()
    }

    /// The first stiffness of the garment that is outside `domain`, in words; `None` inside it.
    #[must_use]
    pub fn outside_domain(&self, domain: &ModelDomain) -> Option<String> {
        let learned = &self.cooked.learned;
        let outside = |[low, high]: [f32; 2], value: f32| !(low..=high).contains(&value);
        // A triangle stores the bulk term `tri_ka + tri_ke`.
        for t in &learned.triangles {
            for (name, range, value) in [
                ("tri_ke", domain.tri_ke, t.mu),
                ("tri_ka", domain.tri_ka, t.bulk - t.mu),
            ] {
                // One part in 10,000 for the sum above.
                let slop = 1.0e-4 * t.bulk.abs();
                if outside([range[0] - slop, range[1] + slop], value) {
                    return Some(format!(
                        "{name} {value} N/m, the model covers {} to {}",
                        range[0], range[1]
                    ));
                }
            }
        }
        if let Some(hinge) = learned.hinges.iter().find(|h| outside(domain.edge_ke, h.edge_ke)) {
            return Some(format!(
                "edge_ke {} N, the model covers {} to {}",
                hinge.edge_ke, domain.edge_ke[0], domain.edge_ke[1]
            ));
        }
        if let Some(value) = self
            .cooked
            .rests
            .iter()
            .flat_map(|rest| rest.density)
            .find(|&v| outside(domain.density, v))
        {
            return Some(format!(
                "density {value} kg/m^2, the model covers {} to {}",
                domain.density[0], domain.density[1]
            ));
        }
        let attach = self.cooked.attach_stiffness;
        (!self.cooked.pose_maps.pose_pull.is_empty() && outside(domain.attach_stiffness, attach)).then(|| {
            format!(
                "attach_stiffness {attach} N/m, the model covers {} to {}",
                domain.attach_stiffness[0], domain.attach_stiffness[1]
            )
        })
    }

    /// Writes the target of every particle at `pose`: the skinned rest position, or the rigid motion
    /// of its joint for a joint pin.
    ///
    /// # Errors
    /// [`ClothError::PoseSizeMismatch`] when the pose does not have one matrix per joint;
    /// [`ClothError::NonFinite`] for a matrix that is not finite. `out` is empty then.
    pub fn pose_targets(&self, pose: &BodyPose, out: &mut Vec<PoseTarget>) -> Result<(), ClothError> {
        out.clear();
        let palette = self.palette(pose)?;
        let root = Affine3A::from_rotation_translation(pose.root.rotation, pose.root.translation);
        out.extend(self.cooked.follow.iter().map(|follow| {
            let matrix = if palette.is_empty() || follow.weights == [0.0; 4] {
                root
            } else {
                blend(&palette, follow)
            };
            place(&matrix, follow)
        }));
        for (&(particle, _), &joint) in self.cooked.joint_pins.iter().zip(&self.pin_joints) {
            out[particle] = place(&palette[joint], &self.cooked.follow[particle]);
        }
        Ok(())
    }

    /// `joint_world * inverse_bind` per joint; empty without a skeleton.
    fn palette(&self, pose: &BodyPose) -> Result<Vec<Affine3A>, ClothError> {
        if !pose.root.translation.is_finite() || !pose.root.rotation.is_finite() {
            return Err(ClothError::NonFinite { what: "root" });
        }
        let Some(skeleton) = &self.skeleton else {
            return Ok(Vec::new());
        };
        if pose.joints.len() != skeleton.len() {
            return Err(ClothError::PoseSizeMismatch {
                len: pose.joints.len(),
                expected: skeleton.len(),
            });
        }
        if pose.joints.iter().any(|m| !m.is_finite()) {
            return Err(ClothError::NonFinite { what: "joint" });
        }
        Ok(pose
            .joints
            .iter()
            .zip(&skeleton.inverse_binds)
            .map(|(world, inverse_bind)| *world * *inverse_bind)
            .collect())
    }

    /// Writes the garment's stand-in colliders at `pose`.
    ///
    /// # Errors
    /// As [`Self::pose_targets`].
    pub fn stand_in_colliders(
        &self,
        pose: &BodyPose,
        out: &mut Vec<ClothCollider>,
    ) -> Result<(), ClothError> {
        out.clear();
        self.palette(pose)?;
        for (proxy, &joint) in self.cooked.stand_ins.iter().zip(&self.stand_in_joints) {
            out.push(collider_at(proxy, &pose.joints[joint]));
        }
        Ok(())
    }

    /// Builds the solver at fixed step `time_step`, with every particle on its target at `pose` and
    /// the stand-in colliders added first.
    ///
    /// # Errors
    /// [`GarmentError::AssetInvalid`] with the solver's error.
    pub fn build_solver(&self, time_step: f32, pose: &BodyPose) -> Result<ClothSolver, GarmentError> {
        let c = &self.cooked;
        let fail = solver_error("solver");
        let mut solver = ClothSolver::new(c.params.config(time_step)).map_err(&fail)?;
        let mut tuning = c.params.tuning();
        // No stiffness: the pull has an infinite compliance, which the maps express as no pull.
        tuning.pull_compliance = if c.attach_stiffness > 0.0 {
            1.0 / c.attach_stiffness
        } else {
            0.0
        };
        let mut targets = Vec::new();
        self.pose_targets(pose, &mut targets).map_err(&fail)?;
        for (target, mass) in targets.iter().zip(&c.mass) {
            solver
                .add_particle(target.position, 1.0 / mass.max(1e-9))
                .map_err(&fail)?;
        }
        solver.set_uvs(&c.uvs).map_err(&fail)?;
        for edge in &c.edges {
            solver
                .add_measured_edge(edge.ids[0], edge.ids[1], edge.rest)
                .map_err(&fail)?;
        }
        for stitch in &c.stitches {
            solver
                .add_stitch(stitch.ids[0], stitch.ids[1], stitch.rest, stitch.compliance)
                .map_err(&fail)?;
        }
        for hinge in &c.hinges {
            solver
                .add_bend_at(hinge.ids, hinge.angle, hinge.compliance)
                .map_err(&fail)?;
        }
        for (&tri, &(pat, dens, mat, layer)) in c.triangles.iter().zip(&c.tri_meta) {
            solver
                .add_triangle_with_meta(tri, pat, dens, mat, layer)
                .map_err(&fail)?;
        }
        for membrane in &c.membranes {
            solver.add_membrane(*membrane).map_err(&fail)?;
        }
        for flexure in &c.flexures {
            solver.add_flexure(*flexure).map_err(&fail)?;
        }
        solver.set_layers(&c.layer_of).map_err(&fail)?;
        solver.set_layer_gap(c.layer_gap).map_err(&fail)?;
        solver.set_pose_maps(c.pose_maps.clone()).map_err(&fail)?;
        solver
            .set_attachment(c.slack.clone(), c.damping.clone())
            .map_err(&fail)?;
        solver.set_tuning(tuning).map_err(&fail)?;
        let mut colliders = Vec::new();
        self.stand_in_colliders(pose, &mut colliders).map_err(&fail)?;
        for collider in colliders {
            solver.add_collider(collider).map_err(&fail)?;
        }
        solver.set_pose_targets(&targets, &targets).map_err(&fail)?;
        Ok(solver)
    }
}

/// The collider of a proxy on a joint at `joint_world`. The joint's scale moves its ends and leaves
/// its radius.
pub(in crate::cloth) fn collider_at(proxy: &StandInProxy, joint_world: &Affine3A) -> ClothCollider {
    let center = Vec3::new(proxy.offset.0, proxy.offset.1, proxy.offset.2);
    let shape = match proxy.shape {
        StandInShape::Sphere { radius } => ClothShape::Sphere {
            center: joint_world.transform_point3(center),
            radius,
        },
        StandInShape::Capsule {
            half_height,
            radius,
            axis,
        } => {
            let half = half_height
                * match axis {
                    StandInAxis::X => Vec3::X,
                    StandInAxis::Y => Vec3::Y,
                    StandInAxis::Z => Vec3::Z,
                };
            ClothShape::Capsule {
                a: joint_world.transform_point3(center - half),
                b: joint_world.transform_point3(center + half),
                radius,
            }
        }
    };
    ClothCollider {
        shape,
        friction: proxy.friction,
    }
}

/// Assigns a particle to every vertex: vertices joined by welds share one, in order of the lowest
/// vertex. Checks the meshes and the vertex range of every stitch on the way.
fn weld(source: &GarmentSource, meshes: &[SimMeshInput]) -> Result<(Vec<LayerSpan>, usize), GarmentError> {
    let mut parents: Vec<Vec<usize>> = Vec::with_capacity(meshes.len());
    for (layer, mesh) in source.layers.iter().zip(meshes) {
        let what = format!("layer {:?}", layer.name);
        check_mesh(mesh, &what).map_err(|e| invalid(e.to_string()))?;
        parents.push((0..mesh.positions.len()).collect());
    }
    fn root(parent: &mut [usize], mut v: usize) -> usize {
        while parent[v] != v {
            parent[v] = parent[parent[v]];
            v = parent[v];
        }
        v
    }
    for (i, stitch) in source.stitches.iter().enumerate() {
        for (layer, vertex) in [
            (stitch.a_layer, stitch.a_vertex),
            (stitch.b_layer, stitch.b_vertex),
        ] {
            let count = meshes[layer as usize].positions.len();
            if vertex as usize >= count {
                return Err(bad_stitch(format!(
                    "stitches[{i}] names vertex {vertex} of a layer with {count}"
                )));
            }
        }
        if stitch.weld {
            let parent = &mut parents[stitch.a_layer as usize];
            let a = root(parent, stitch.a_vertex as usize);
            let b = root(parent, stitch.b_vertex as usize);
            // The lower vertex is always the root, so the result does not depend on stitch order.
            parent[a.max(b)] = a.min(b);
        }
    }
    let mut count = 0;
    let mut spans = Vec::with_capacity(parents.len());
    for (layer, mut parent) in source.layers.iter().zip(parents) {
        let mut particles = Vec::with_capacity(parent.len());
        for v in 0..parent.len() {
            let first = root(&mut parent, v);
            if first == v {
                particles.push(count);
                count += 1;
            } else {
                particles.push(particles[first]);
            }
        }
        spans.push(LayerSpan {
            name: layer.name.clone(),
            particles,
        });
    }
    if count > MAX_GARMENT_PARTICLES {
        return Err(invalid(format!(
            "the layers have {count} welded vertices, the most is {MAX_GARMENT_PARTICLES}"
        )));
    }
    Ok((spans, count))
}

/// The rest triangles of a layer in the plane, in meters.
fn rest_patterns(
    layer: &GarmentLayerSource,
    mesh: &SimMeshInput,
) -> Result<Vec<[[f32; 2]; 3]>, GarmentError> {
    let bad = |reason: String| GarmentError::BadPattern {
        reason: format!("layer {:?}: {reason}", layer.name),
    };
    let flatten = |t: &[u32; 3]| match layer.pattern_rest {
        PatternRestKind::UvPattern { meters_per_uv, .. } => {
            t.map(|i| mesh.uvs[i as usize].map(|v| v * meters_per_uv))
        }
        PatternRestKind::RestMesh3d => {
            let [a, b, c] = t.map(|i| mesh.positions[i as usize]);
            let (ab, ac) = (b - a, c - a);
            let base = ab.length();
            if base <= f32::EPSILON {
                return [[0.0; 2]; 3];
            }
            let along = ac.dot(ab) / base;
            [[0.0; 2], [base, 0.0], [along, ab.cross(ac).length() / base]]
        }
    };
    if let PatternRestKind::UvPattern { uv_set, .. } = layer.pattern_rest
        && mesh.uvs.is_empty()
        && !mesh.triangles.is_empty()
    {
        return Err(bad(format!("the sim mesh has no UV set {uv_set}")));
    }
    mesh.triangles
        .iter()
        .enumerate()
        .map(|(t, corners)| {
            let pattern = flatten(corners);
            // Written so that a NaN fails.
            let usable = pattern_area(&pattern) >= MIN_PATTERN_AREA;
            if usable {
                Ok(pattern)
            } else {
                Err(bad(format!("the pattern of triangle {t} has no area")))
            }
        })
        .collect()
}

/// The rest triangles with the warp along the second axis. Pattern UVs are drawn that way. A triangle
/// of the rest mesh is turned so that its second axis points up, or along Z where it lies flat.
fn grain(
    layer: &GarmentLayerSource,
    mesh: &SimMeshInput,
    mut patterns: Vec<[[f32; 2]; 3]>,
) -> Vec<[[f32; 2]; 3]> {
    if layer.pattern_rest != PatternRestKind::RestMesh3d {
        return patterns;
    }
    for (corners, pattern) in mesh.triangles.iter().zip(&mut patterns) {
        let [a, b, c] = corners.map(|i| mesh.positions[i as usize]);
        // The axes `rest_patterns` measured along.
        let x = (b - a).normalize_or_zero();
        let normal = x.cross(c - a).normalize_or_zero();
        let y = normal.cross(x);
        let up = if normal.y.abs() < LEVEL_NORMAL {
            Vec3::Y
        } else {
            Vec3::Z
        };
        let (s, t) = (up.dot(x), up.dot(y));
        let length = (s * s + t * t).sqrt();
        if length <= f32::EPSILON {
            continue;
        }
        let (s, t) = (s / length, t / length);
        *pattern = pattern.map(|[u, v]| [u * t - v * s, u * s + v * t]);
    }
    patterns
}

fn pattern_area(p: &[[f32; 2]; 3]) -> f64 {
    let at = |i: usize, k: usize| f64::from(p[i][k]) - f64::from(p[0][k]);
    0.5 * (at(1, 0) * at(2, 1) - at(1, 1) * at(2, 0)).abs()
}

/// Area-weighted unit normals of a mesh; zero for a vertex in no triangle.
fn vertex_normals(mesh: &SimMeshInput) -> Vec<Vec3> {
    let mut normals = vec![Vec3::ZERO; mesh.positions.len()];
    for t in &mesh.triangles {
        let [a, b, c] = t.map(|i| mesh.positions[i as usize]);
        let normal = (b - a).cross(c - a);
        for &i in t {
            normals[i as usize] += normal;
        }
    }
    for normal in &mut normals {
        *normal = normal.try_normalize().unwrap_or(Vec3::ZERO);
    }
    normals
}

/// `weights` scaled to a sum of 1, or all 0 when they have no usable sum.
fn unit_sum(weights: [f32; 4]) -> [f32; 4] {
    let sum: f32 = weights.iter().sum();
    if weights.iter().all(|&w| w >= 0.0) && sum > 0.0 && sum.is_finite() {
        weights.map(|w| w / sum)
    } else {
        [0.0; 4]
    }
}

fn blend(palette: &[Affine3A], follow: &Follow) -> Affine3A {
    blend_weights(palette, &follow.joints, &follow.weights)
}

fn blend_weights(palette: &[Affine3A], joints: &[u16; 4], weights: &[f32; 4]) -> Affine3A {
    let mut matrix = Affine3A::ZERO;
    for (&joint, &weight) in joints.iter().zip(weights) {
        if weight > 0.0 {
            let m = &palette[usize::from(joint)];
            matrix.matrix3 += m.matrix3 * weight;
            matrix.translation += m.translation * weight;
        }
    }
    matrix
}

fn place(matrix: &Affine3A, follow: &Follow) -> PoseTarget {
    PoseTarget {
        position: matrix.transform_point3(follow.position),
        normal: matrix
            .transform_vector3(follow.normal)
            .try_normalize()
            .unwrap_or(Vec3::ZERO),
    }
}

/// Collects the pose maps of the layers; a map no layer uses stays empty.
struct PoseBuilder {
    reach: Vec<f32>,
    standoff: Vec<f32>,
    pull: Vec<f32>,
    sim_mix: Vec<f32>,
    slack: Vec<f32>,
    damping: Vec<f32>,
}

impl PoseBuilder {
    fn new(count: usize) -> Self {
        Self {
            reach: vec![UNLIMITED; count],
            standoff: vec![UNLIMITED; count],
            pull: vec![0.0; count],
            sim_mix: vec![1.0; count],
            slack: vec![0.0; count],
            damping: vec![0.0; count],
        }
    }

    fn layer(
        &mut self,
        what: &str,
        layer: &GarmentLayerSource,
        particles: &[usize],
    ) -> Result<(), GarmentError> {
        let count = particles.len();
        // Of welded vertices the strongest hold counts: the largest pull, the smallest reach.
        let read = |name: &'static str, into: &mut [f32], pick: fn(f32, f32) -> f32| {
            if let Some(data) = layer.maps.get(name) {
                let values = data.expand(count, name).map_err(solver_error(what))?;
                for (&p, v) in particles.iter().zip(values) {
                    into[p] = pick(into[p], v);
                }
            }
            Ok::<(), GarmentError>(())
        };
        read("reach", &mut self.reach, f32::min)?;
        read("standoff", &mut self.standoff, f32::min)?;
        read("attach", &mut self.pull, f32::max)?;
        read("sim_mix", &mut self.sim_mix, f32::min)?;
        read(
            "pin",
            &mut self.reach,
            |reach, pin| if pin > 0.0 { 0.0 } else { reach },
        )?;
        for &p in particles {
            self.slack[p] = layer.attach_slack;
            self.damping[p] = layer.attach_damping;
        }
        Ok(())
    }

    /// Adds `count` particles that only follow the pose.
    fn trim(&mut self, count: usize) {
        let len = self.reach.len() + count;
        self.reach.resize(len, 0.0);
        self.standoff.resize(len, UNLIMITED);
        self.pull.resize(len, 0.0);
        self.sim_mix.resize(len, 1.0);
        self.slack.resize(len, 0.0);
        self.damping.resize(len, 0.0);
    }

    fn finish(mut self, cooked: &mut CookedGarment) {
        if cooked.attach_stiffness <= 0.0 {
            self.pull.fill(0.0);
        }
        let used = |values: Vec<f32>, unused: f32| {
            if values.iter().all(|v| v.to_bits() == unused.to_bits()) {
                Vec::new()
            } else {
                values
            }
        };
        cooked.pose_maps = PoseMaps {
            reach: used(self.reach, UNLIMITED),
            standoff: used(self.standoff, UNLIMITED),
            pose_pull: used(self.pull, 0.0),
            sim_mix: used(self.sim_mix, 1.0),
            mass_scale: Vec::new(),
        };
        cooked.slack = used(self.slack, 0.0);
        cooked.damping = used(self.damping, 0.0);
    }
}
