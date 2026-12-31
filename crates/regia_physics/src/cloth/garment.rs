// SPDX-License-Identifier: MPL-2.0
//! The garment source format `.garment.ron` version 1 (`docs/formats/garment.md`, ADR-16642): a
//! character garment made of several cloth layers, with stitches between them, an optional
//! volumetric trim, body colliders, solver parameters and a LOD chain.
//!
//! This module reads, checks and writes the file. Rules that need the referenced meshes (vertex
//! ranges, dense map lengths, UV sets, vertex totals) are checked by [`build`], which makes the XPBD
//! solver.
//!
//! - [`GarmentSource::from_ron_str`] reads `format_version` first, so a newer file always answers
//!   `garment_unsupported_version`, then parses with every unknown field refused, then validates.
//! - [`GarmentSource::to_ron_string`] validates and writes the canonical text: every field in
//!   declaration order, maps in name order. Reading that text and writing it again gives the same
//!   bytes.
//!
//! [`MeshRef`], [`RenderMeshRef`], [`MapData`], [`ClothParams`] and [`ClothParamOverrides`] are the
//! `.cloth.ron` types. That format ignores unknown fields, so a garment reads them through the
//! stricter readers of the private `strict` module.

pub mod build;
pub mod intersect;
pub mod learned_drive;
pub mod lod;
mod strict;
mod validate;

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use super::asset::{
    ClothParamOverrides, ClothParams, MapData, MeshRef, RenderMeshRef, SelfCollisionSetting, StrainCapParams,
    TearSettings, WindSetting,
};

/// Version of the `.garment.ron` source format.
pub const GARMENT_FORMAT_VERSION: u32 = 1;
/// Most layers one garment may have.
pub const MAX_GARMENT_LAYERS: usize = 16;
/// Most entries in [`GarmentSource::stitches`], and in [`GarmentTetPart::attach_stitches`].
pub const MAX_GARMENT_STITCHES: usize = 65_535;
/// Most tetrahedra a [`GarmentTetPart`] may have.
pub const MAX_GARMENT_TETS: usize = 32_768;
/// Most body proxies and stand-ins together.
pub const MAX_GARMENT_COLLIDERS: usize = 64;
/// Most triangles the mesh of a [`BodyMeshCollider`] may have.
pub const MAX_BODY_MESH_TRIANGLES: usize = 16_384;
/// Most entries in [`GarmentSource::lods`].
pub const MAX_GARMENT_LODS: usize = 4;
/// Longest garment name in UTF-8 bytes.
pub const MAX_GARMENT_NAME_BYTES: usize = 128;
/// Longest layer name in UTF-8 bytes.
pub const MAX_LAYER_NAME_BYTES: usize = 64;
/// The vertex-map names a garment layer may use.
pub const GARMENT_MAP_NAMES: [&str; 10] = [
    "tri_ke", "tri_ka", "edge_ke", "density", "friction", "pin", "attach", "reach", "standoff", "sim_mix",
];

/// Why a `.garment.ron` was refused.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum GarmentError {
    /// The text does not parse, has an unknown field, or a value is out of range.
    #[error("garment asset: {reason}")]
    AssetInvalid {
        /// What is wrong.
        reason: String,
    },
    /// The file is newer than this build reads.
    #[error("garment asset: version {found} is newer than {supported}")]
    UnsupportedVersion {
        /// Version in the file.
        found: u32,
        /// Newest version this build reads.
        supported: u32,
    },
    /// The layer list is empty or too long, or a layer name is empty, too long or repeated.
    #[error("garment layer: {reason}")]
    BadLayer {
        /// What is wrong.
        reason: String,
    },
    /// A stitch names a missing layer, joins a vertex to itself, or is a weld that cannot be one.
    #[error("garment stitch: {reason}")]
    BadStitch {
        /// What is wrong.
        reason: String,
    },
    /// A UV pattern names a UV set that does not exist or has no usable scale.
    #[error("garment pattern: {reason}")]
    BadPattern {
        /// What is wrong.
        reason: String,
    },
    /// The garment has joint pins or stand-in colliders and was bound without a skeleton.
    #[error("garment bind: {reason}")]
    BindNoSkeleton {
        /// What needs the skeleton.
        reason: String,
    },
}

impl GarmentError {
    /// The stable code of this error (lowercase ASCII and `_`), as listed in
    /// `docs/formats/garment.md`.
    #[must_use]
    pub fn code(&self) -> &'static str {
        match self {
            Self::AssetInvalid { .. } => "garment_asset_invalid",
            Self::UnsupportedVersion { .. } => "garment_unsupported_version",
            Self::BadLayer { .. } => "garment_bad_layer",
            Self::BadStitch { .. } => "garment_bad_stitch",
            Self::BadPattern { .. } => "garment_bad_pattern",
            Self::BindNoSkeleton { .. } => "garment_bind_no_skeleton",
        }
    }
}

fn invalid(reason: impl Into<String>) -> GarmentError {
    GarmentError::AssetInvalid {
        reason: reason.into(),
    }
}

/// Which solver simulates a garment.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum GarmentSolverChoice {
    /// The learned GPU solver where the device can run it, the XPBD fallback elsewhere.
    #[default]
    Auto,
    /// The learned GPU solver.
    LearnedGpu,
    /// The XPBD cloth solver.
    Xpbd,
    /// No simulation: the garment follows the skinned pose.
    Skinned,
}

impl GarmentSolverChoice {
    /// Whether this choice can run the learned solver, and so needs [`GarmentSource::model`].
    #[must_use]
    pub fn needs_model(self) -> bool {
        matches!(self, Self::Auto | Self::LearnedGpu)
    }
}

/// A trained cloth model file and its content hash.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModelRef {
    /// The model file, relative to the `.garment.ron`.
    pub path: String,
    /// BLAKE3 hash of the file, as 64 lowercase hexadecimal digits.
    pub blake3: String,
}

/// Where the rest shape of a layer's triangles comes from.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub enum PatternRestKind {
    /// The flat sewing pattern in a UV set.
    UvPattern {
        /// UV set of the sim mesh (0 or 1).
        uv_set: u8,
        /// Meters one UV unit measures (greater than 0).
        meters_per_uv: f32,
    },
    /// The 3D rest triangles, each flattened into its own plane.
    RestMesh3d,
}

/// The rest angle of one hinge.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HingeAngleOverride {
    /// The two sim vertices of the hinge edge, in either order.
    pub edge: (u32, u32),
    /// Rest dihedral angle in radians, in `(-pi, pi]`.
    pub angle_rad: f32,
}

/// The rest angle of a layer's hinges (interior edges).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub enum RestDihedralMode {
    /// Every hinge rests flat.
    Flat,
    /// Every hinge rests at its angle in the sim mesh.
    FromRestMesh,
    /// Every hinge rests at `default_rad` except the listed ones.
    Authored {
        /// Rest angle of every hinge not listed, in radians, in `(-pi, pi]`.
        default_rad: f32,
        /// Hinges with their own angle.
        #[serde(default)]
        overrides: Vec<HingeAngleOverride>,
    },
}

fn default_layer_gap() -> f32 {
    0.004
}

/// One cloth layer of a garment.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GarmentLayerSource {
    /// Name, unique within the garment.
    pub name: String,
    /// Order from the body outward: a higher index is farther out.
    pub layer_index: u8,
    /// The sim mesh.
    #[serde(deserialize_with = "strict::read")]
    pub sim_mesh: MeshRef,
    /// The visible section; `None` draws the sim mesh.
    #[serde(default, deserialize_with = "strict::read")]
    pub render_mesh: Option<RenderMeshRef>,
    /// Extra separation kept to the other layers, in meters.
    #[serde(default = "default_layer_gap")]
    pub layer_gap: f32,
    /// Rest shape of the triangles.
    pub pattern_rest: PatternRestKind,
    /// Rest angles of the hinges.
    pub rest_dihedrals: RestDihedralMode,
    /// Vertex maps by name ([`GARMENT_MAP_NAMES`]).
    #[serde(default, deserialize_with = "strict::read_maps")]
    pub maps: BTreeMap<String, MapData>,
    /// Distance in meters a soft-attached vertex may be from its target before the attachment
    /// pulls (0 or more).
    #[serde(default)]
    pub attach_slack: f32,
    /// Damping of the soft attachments in seconds (0 or more): the damping coefficient of a vertex
    /// is this times its attachment stiffness (stiffness-proportional Rayleigh damping), and it acts
    /// on the velocity relative to the target.
    #[serde(default)]
    pub attach_damping: f32,
    /// Vertices that follow one joint rigidly instead of the skinned pose. Each of them has `pin`
    /// 1 in [`Self::maps`].
    #[serde(default)]
    pub joint_pins: Vec<JointPinDef>,
}

/// A vertex held rigidly by one joint: its target is
/// `joint_world * joint_bind_inverse * rest_position`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct JointPinDef {
    /// Vertex of the layer's sim mesh.
    pub vertex: u32,
    /// Name of the joint in the garment's skeleton.
    pub joint: String,
}

/// A pair of vertices held together.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StitchDef {
    /// Index into [`GarmentSource::layers`] of the first vertex.
    pub a_layer: u32,
    /// First vertex, an index into that layer's sim mesh.
    pub a_vertex: u32,
    /// Index into [`GarmentSource::layers`] of the second vertex. In
    /// [`GarmentTetPart::attach_stitches`] this is the number of layers, which names the tet part.
    pub b_layer: u32,
    /// Second vertex, an index into that layer's sim mesh or into the tet mesh.
    pub b_vertex: u32,
    /// Rest length in meters.
    pub rest_length: f32,
    /// Spring stiffness in N/m; `None` (absent in the file) uses
    /// [`LearnedClothParams::stitch_stiffness`]. A plain number in the file, without `Some`.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        serialize_with = "strict::write_plain",
        deserialize_with = "strict::read_plain"
    )]
    pub stiffness: Option<f32>,
    /// Merge the two vertices into one instead of joining them with a spring. Needs a rest length
    /// of 0 and both vertices in the same layer.
    #[serde(default)]
    pub weld: bool,
}

impl StitchDef {
    /// The stiffness of this stitch under `params`.
    #[must_use]
    pub fn stiffness_or_default(&self, params: &LearnedClothParams) -> f32 {
        self.stiffness.unwrap_or(params.stitch_stiffness)
    }
}

fn default_youngs_modulus() -> f32 {
    100_000.0
}

fn default_poissons_ratio() -> f32 {
    0.45
}

/// A volumetric trim or pad made of tetrahedra.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GarmentTetPart {
    /// The mesh whose vertices the tetrahedra use.
    #[serde(deserialize_with = "strict::read")]
    pub source: MeshRef,
    /// Four different vertex indices per tetrahedron.
    pub tets: Vec<[u32; 4]>,
    /// Young's modulus in pascals (greater than 0).
    #[serde(default = "default_youngs_modulus")]
    pub youngs_modulus: f32,
    /// Poisson's ratio (at least 0, less than 0.499).
    #[serde(default = "default_poissons_ratio")]
    pub poissons_ratio: f32,
    /// Density in kg/m³ (greater than 0).
    pub density: f32,
    /// Springs that hold the part to the layers: the `a` side is a layer vertex, `b_layer` is the
    /// number of layers and `b_vertex` is a vertex of [`Self::source`]. Never a weld.
    #[serde(default)]
    pub attach_stitches: Vec<StitchDef>,
}

/// A coordinate axis of a joint.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum StandInAxis {
    /// The X axis.
    X,
    /// The Y axis.
    Y,
    /// The Z axis.
    Z,
}

/// The shape of a [`StandInProxy`].
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub enum StandInShape {
    /// A sphere.
    Sphere {
        /// Radius in meters (greater than 0).
        radius: f32,
    },
    /// A capsule.
    Capsule {
        /// Half the length of the cylindrical part, in meters.
        half_height: f32,
        /// Radius in meters (greater than 0).
        radius: f32,
        /// The joint axis the capsule lies along.
        axis: StandInAxis,
    },
}

/// A body collider written in the garment, for a skeleton without body proxies.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StandInProxy {
    /// Name of the skeleton joint it follows.
    pub joint: String,
    /// The shape.
    pub shape: StandInShape,
    /// Center in the joint's space, in meters.
    pub offset: (f32, f32, f32),
    /// Coulomb friction coefficient (0..=2).
    pub friction: f32,
}

/// A skinned mesh the garment collides with.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BodyMeshCollider {
    /// The mesh.
    #[serde(deserialize_with = "strict::read")]
    pub mesh: MeshRef,
    /// Distance kept to the mesh surface, in meters.
    pub contact_radius: f32,
    /// Coulomb friction coefficient (0..=2).
    pub friction: f32,
}

/// What a garment collides with on the body.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct GarmentCollision {
    /// Names of body proxies on the skeleton; empty uses every proxy under the same skinned root.
    pub proxies: Vec<String>,
    /// Colliders written in the garment.
    pub stand_ins: Vec<StandInProxy>,
    /// Optional skinned collision mesh.
    pub body_mesh: Option<BodyMeshCollider>,
}

/// Parameters of the learned GPU solver. Every field has a default, so a file lists only what it
/// changes.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct LearnedClothParams {
    /// Substep size in seconds (1e-4..=1/30).
    pub dt: f32,
    /// Substeps per 60 Hz frame (1..=16).
    pub substeps: u32,
    /// Iterations per substep (1..=30).
    pub iterations: u32,
    /// Fewest iterations the GPU budget may cut a substep to (1..=`iterations`).
    pub min_iterations: u32,
    /// Whether steps are truncated so that surfaces cannot pass through each other.
    pub dat: bool,
    /// Distance searched for contacts, in meters (1e-3..=0.2).
    pub query_radius: f32,
    /// Fraction of the safe distance a truncated step may use (0.1..=0.99).
    pub gamma: f32,
    /// Half thickness of a cloth surface in meters (1e-4..=0.05).
    pub contact_radius: f32,
    /// Contact penalty stiffness in N/m (greater than 0).
    pub contact_stiffness: f32,
    /// Tangential speed below which friction is smoothed, in m/s (1e-5..=1).
    pub friction_eps: f32,
    /// Stiffness in N/m of a soft attachment whose `attach` map value is 1.
    pub attach_stiffness: f32,
    /// Stiffness in N/m of a stitch that gives none.
    pub stitch_stiffness: f32,
    /// Velocity damping in 1/s (0..=20).
    pub damping: f32,
    /// Scales gravity (-4..=4).
    pub gravity_scale: f32,
    /// Scales wind (0..=10).
    pub wind_scale: f32,
    /// Root inertia kept (0..=1).
    pub inertia_scale: f32,
    /// Root jump, in meters, that resets the garment to its pose (greater than 0).
    pub teleport_distance: f32,
    /// Distance in meters beyond which the learned solver hands over to XPBD (greater than 0).
    pub learned_max_distance: f32,
    /// Most substeps in one late frame (1..=32).
    pub max_substeps_per_frame: u32,
}

impl Default for LearnedClothParams {
    fn default() -> Self {
        Self {
            dt: 1.0 / 300.0,
            substeps: 5,
            iterations: 10,
            min_iterations: 5,
            dat: true,
            query_radius: 0.02,
            gamma: 0.85,
            contact_radius: 0.002,
            contact_stiffness: 1000.0,
            friction_eps: 0.01,
            attach_stiffness: 500.0,
            stitch_stiffness: 1000.0,
            damping: 0.1,
            gravity_scale: 1.0,
            wind_scale: 1.0,
            inertia_scale: 1.0,
            teleport_distance: 2.0,
            learned_max_distance: 15.0,
            max_substeps_per_frame: 10,
        }
    }
}

impl LearnedClothParams {
    /// These parameters with a LOD's overrides applied.
    #[must_use]
    pub fn with_overrides(mut self, overrides: &LearnedLodOverrides) -> Self {
        let LearnedLodOverrides {
            dt,
            substeps,
            iterations,
            min_iterations,
            dat,
        } = *overrides;
        self.dt = dt.unwrap_or(self.dt);
        self.substeps = substeps.unwrap_or(self.substeps);
        self.iterations = iterations.unwrap_or(self.iterations);
        self.min_iterations = min_iterations.unwrap_or(self.min_iterations);
        self.dat = dat.unwrap_or(self.dat);
        self
    }
}

/// The learned-solver parameters a LOD may override.
#[derive(Debug, Clone, Copy, PartialEq, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct LearnedLodOverrides {
    /// Substep size in seconds.
    pub dt: Option<f32>,
    /// Substeps per 60 Hz frame.
    pub substeps: Option<u32>,
    /// Iterations per substep.
    pub iterations: Option<u32>,
    /// Fewest iterations the GPU budget may cut a substep to.
    pub min_iterations: Option<u32>,
    /// Whether steps are truncated so that surfaces cannot pass through each other.
    pub dat: Option<bool>,
}

/// Coarser meshes for one layer at a LOD.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GarmentLodLayerRef {
    /// Name of the layer in [`GarmentSource::layers`].
    pub name: String,
    /// The coarser sim mesh.
    #[serde(deserialize_with = "strict::read")]
    pub sim_mesh: MeshRef,
    /// The coarser visible section; `None` keeps the layer's own.
    #[serde(default, deserialize_with = "strict::read")]
    pub render_mesh: Option<RenderMeshRef>,
}

/// One LOD of a garment (LOD 1 and up; LOD 0 is the garment itself).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GarmentLodSource {
    /// Distance in meters from which this LOD is used.
    pub distance_m: f32,
    /// The solver at this LOD.
    pub preferred_solver: GarmentSolverChoice,
    /// Layers with a coarser mesh; a layer not listed keeps its LOD 0 meshes. Empty when
    /// `preferred_solver` is [`GarmentSolverChoice::Skinned`].
    #[serde(default)]
    pub layers: Vec<GarmentLodLayerRef>,
    /// Overrides on [`GarmentSource::xpbd_fallback`].
    #[serde(default, deserialize_with = "strict::read")]
    pub xpbd_overrides: ClothParamOverrides,
    /// Overrides on [`GarmentSource::learned_params`].
    #[serde(default)]
    pub learned_overrides: LearnedLodOverrides,
}

/// A `.garment.ron` source file.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GarmentSource {
    /// Must be at most [`GARMENT_FORMAT_VERSION`].
    pub format_version: u32,
    /// Asset name.
    pub name: String,
    /// The skeleton the garment is skinned to. `None` uses the skeleton of the entity that owns the
    /// garment, or that entity's transform when it has none.
    #[serde(default)]
    pub skeleton: Option<String>,
    /// The solver.
    #[serde(default)]
    pub solver: GarmentSolverChoice,
    /// The trained model; needed by every solver choice that can run the learned solver.
    #[serde(default)]
    pub model: Option<ModelRef>,
    /// The cloth layers.
    pub layers: Vec<GarmentLayerSource>,
    /// Vertex pairs held together, within a layer or between two.
    #[serde(default)]
    pub stitches: Vec<StitchDef>,
    /// Optional volumetric part.
    #[serde(default)]
    pub tets: Option<GarmentTetPart>,
    /// Body colliders.
    #[serde(default)]
    pub collision: GarmentCollision,
    /// Parameters of the learned solver.
    #[serde(default)]
    pub learned_params: LearnedClothParams,
    /// Parameters of the XPBD solver. The stretch, shear and bend compliances multiply the ones the
    /// vertex maps give, and are 1 when absent ([`default_xpbd_fallback`]). `pull_compliance`,
    /// `density` and `friction` are not read: `attach_stiffness`, the `density` map and the colliders
    /// give those.
    #[serde(default = "default_xpbd_fallback", deserialize_with = "strict::read")]
    pub xpbd_fallback: ClothParams,
    /// LOD 1 and up, nearest first.
    #[serde(default)]
    pub lods: Vec<GarmentLodSource>,
}

/// The [`GarmentSource::xpbd_fallback`] of a file that gives none: the `.cloth.ron` defaults with
/// every compliance multiplier at 1, which leaves the stiffness of the vertex maps as written.
#[must_use]
pub fn default_xpbd_fallback() -> ClothParams {
    ClothParams {
        stretch_compliance: 1.0,
        shear_compliance: 1.0,
        bend_compliance: 1.0,
        ..ClothParams::default()
    }
}

/// The version field alone, read before the typed parse.
#[derive(Deserialize)]
struct VersionOnly {
    format_version: u32,
}

impl GarmentSource {
    /// Parses and validates a `.garment.ron`.
    ///
    /// # Errors
    /// [`GarmentError::UnsupportedVersion`] for a newer file, [`GarmentError::AssetInvalid`] for a
    /// parse error or an unknown field, otherwise what [`Self::validate`] answers.
    pub fn from_ron_str(text: &str) -> Result<Self, GarmentError> {
        let probe: VersionOnly = ron::from_str(text).map_err(|e| invalid(format!("format_version: {e}")))?;
        validate::version(probe.format_version)?;
        let source: Self = ron::from_str(text).map_err(|e| invalid(e.to_string()))?;
        source.validate()?;
        Ok(source)
    }

    /// The canonical text of this garment.
    ///
    /// # Errors
    /// What [`Self::validate`] answers, so a written file always loads, or
    /// [`GarmentError::AssetInvalid`] when serialization fails.
    pub fn to_ron_string(&self) -> Result<String, GarmentError> {
        self.validate()?;
        ron::ser::to_string_pretty(self, regia_core::ron_pretty()).map_err(|e| invalid(e.to_string()))
    }

    /// Checks every rule that does not need the referenced files.
    ///
    /// # Errors
    /// The first broken rule.
    pub fn validate(&self) -> Result<(), GarmentError> {
        validate::garment(self)
    }
}

/// The serde field names, variant names and variant payloads of the `.garment.ron` format, for the
/// format-change check.
#[must_use]
pub fn garment_schema_fingerprint() -> String {
    use regia_core::schema::{
        join_field_lists, serde_field_names, serde_variant_names, serde_variant_shapes,
    };
    join_field_lists(&[
        serde_field_names::<GarmentSource>(),
        serde_field_names::<ModelRef>(),
        serde_field_names::<GarmentLayerSource>(),
        serde_field_names::<JointPinDef>(),
        serde_field_names::<MeshRef>(),
        serde_field_names::<RenderMeshRef>(),
        serde_field_names::<HingeAngleOverride>(),
        serde_field_names::<StitchDef>(),
        serde_field_names::<GarmentTetPart>(),
        serde_field_names::<GarmentCollision>(),
        serde_field_names::<StandInProxy>(),
        serde_field_names::<BodyMeshCollider>(),
        serde_field_names::<LearnedClothParams>(),
        serde_field_names::<ClothParams>(),
        serde_field_names::<StrainCapParams>(),
        serde_field_names::<TearSettings>(),
        serde_field_names::<GarmentLodSource>(),
        serde_field_names::<GarmentLodLayerRef>(),
        serde_field_names::<ClothParamOverrides>(),
        serde_field_names::<LearnedLodOverrides>(),
        serde_variant_names::<GarmentSolverChoice>(),
        serde_variant_names::<StandInAxis>(),
        serde_variant_names::<PatternRestKind>(),
        serde_variant_shapes::<PatternRestKind>(),
        serde_variant_names::<RestDihedralMode>(),
        serde_variant_shapes::<RestDihedralMode>(),
        serde_variant_names::<StandInShape>(),
        serde_variant_shapes::<StandInShape>(),
        serde_variant_names::<MapData>(),
        serde_variant_shapes::<MapData>(),
        serde_variant_names::<SelfCollisionSetting>(),
        serde_variant_shapes::<SelfCollisionSetting>(),
        serde_variant_names::<WindSetting>(),
        serde_variant_shapes::<WindSetting>(),
        GARMENT_MAP_NAMES.iter().map(|name| (*name).to_owned()).collect(),
    ])
}

/// The older versions a migrator reads: none, version 1 is the first.
#[must_use]
pub fn garment_migration_sources() -> Vec<u32> {
    Vec::new()
}
