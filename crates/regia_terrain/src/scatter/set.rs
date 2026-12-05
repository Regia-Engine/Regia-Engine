// SPDX-License-Identifier: MPL-2.0
//! `.scatter.ron` format v3: a seeded set of scatter *classes* (boulders, gravel, debris), each
//! with a weighted list of cooked glTF meshes, density rules (density map, procedural noise,
//! slope / altitude / layer mask filters, exclusion paths) and its look (tint, base blend,
//! contact AO, LOD bias, distance fade), plus where the set's placement cell grids are anchored
//! ([`ScatterPlacementOrigin`], v3).
//!
//! v1 files (one [`ScatterRule`] = one mesh) load through [`ScatterSet::from_ron`], which converts
//! them to a one-class set (`docs/formats/terrain.md` § 2, ADR-047). The v1 → v2 step changes
//! the shape of the file, so it runs at parse time; `regia upgrade-project` re-saves the result.
//! v2 → v3 (ADR-10530, KI-WD-040(a)) only adds the optional `placement_origin`: a v2 file reads as
//! [`ScatterPlacementOrigin::MapEdge`], the placement every earlier release used.

use serde::{Deserialize, Serialize};

use super::placement::{PlacementOrigin, WorldAnchor};
use super::{ScatterError, ScatterRule};
use crate::layers::{MAX_LAYERS, TerrainLayers};

/// Current version of the `.scatter.ron` format (v3: the stored `placement_origin`, ADR-10530).
pub const SCATTER_SET_VERSION: u32 = 3;

/// Version of the `.scatter.ron` set format before the stored placement origin (v0.1.x to
/// v0.7.x). It loads as a v3 set anchored at the map edge.
pub const SCATTER_SET_V2_VERSION: u32 = 2;

/// Version of the legacy single-rule format ([`ScatterRule`]).
pub const SCATTER_RULE_V1_VERSION: u32 = 1;

/// Version of the cooked (pak) scatter payload ([`ScatterSet::to_cooked`]). v2 (ADR-10530)
/// appends the set's placement origin to the postcard body; v1 payloads (a v2 set) still load,
/// anchored at the map edge.
pub const COOKED_SCATTER_VERSION: u32 = 2;

/// The cooked payload version before the stored placement origin (its body is a v2 set).
const COOKED_SCATTER_V1_VERSION: u32 = 1;

/// Type path of a cooked scatter set in the asset manifest.
pub const SCATTER_TYPE_PATH: &str = "regia_terrain::ScatterSet";

/// A whole map's scatter (`.scatter.ron`, format v3).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ScatterSet {
    /// Format version; loaders reject unknown versions.
    pub version: u32,
    /// Deterministic seed. The same seed, map and file give the same placement on every client.
    pub seed: u64,
    /// Scatter classes, each placed independently (its stream is keyed by the class name, so
    /// reordering classes does not move anything).
    pub classes: Vec<ScatterClass>,
    /// Where every class's placement cell grid is anchored (v3, ADR-10530). The runtime field,
    /// the forest query and the HLOD cook start from it, so a cooked level places its proxies
    /// where the drawn instances stand. Absent (every v2 file): [`ScatterPlacementOrigin::MapEdge`].
    #[serde(default)]
    pub placement_origin: ScatterPlacementOrigin,
}

/// The stored form of a set's [`PlacementOrigin`] (`.scatter.ron` v3, ADR-10530, KI-WD-040(a)).
///
/// ```ron
/// placement_origin: World(origin: (0.0, 0.0), altitude_range: Some((-12.0, 140.0))),
/// ```
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
pub enum ScatterPlacementOrigin {
    /// Cell `(0, 0)` starts at the map's -X/-Z corner (every placement before v3).
    #[default]
    MapEdge,
    /// Cells are counted from a fixed world point, so the instances inside a map stay where they
    /// are when the map grows by a backdrop ring or a low tier drops it ([`WorldAnchor`]).
    World {
        /// World XZ of the corner of cell `(0, 0)`, meters.
        origin: [f32; 2],
        /// The `[lowest, highest]` altitude the layer mask treats as the map's range; `None`
        /// reads the range of the map placed on ([`WorldAnchor::altitude_range`]).
        #[serde(default)]
        altitude_range: Option<[f32; 2]>,
    },
}

impl From<ScatterPlacementOrigin> for PlacementOrigin {
    fn from(stored: ScatterPlacementOrigin) -> Self {
        match stored {
            ScatterPlacementOrigin::MapEdge => Self::MapEdge,
            ScatterPlacementOrigin::World {
                origin,
                altitude_range,
            } => Self::World(WorldAnchor {
                origin,
                altitude_range,
            }),
        }
    }
}

impl From<PlacementOrigin> for ScatterPlacementOrigin {
    fn from(origin: PlacementOrigin) -> Self {
        match origin {
            PlacementOrigin::MapEdge => Self::MapEdge,
            PlacementOrigin::World(anchor) => Self::World {
                origin: anchor.origin,
                altitude_range: anchor.altitude_range,
            },
        }
    }
}

impl ScatterPlacementOrigin {
    /// Checks the stored anchor: a finite origin, and a finite altitude range with low <= high.
    fn validate(&self) -> Result<(), ScatterError> {
        let Self::World {
            origin,
            altitude_range,
        } = self
        else {
            return Ok(());
        };
        if let Some(&value) = origin.iter().find(|v| !v.is_finite()) {
            return Err(ScatterError::BadParameter {
                field: "placement_origin.origin",
                value,
            });
        }
        if let Some([lo, hi]) = *altitude_range
            && !(lo.is_finite() && hi.is_finite() && lo <= hi)
        {
            return Err(ScatterError::BadParameter {
                field: "placement_origin.altitude_range",
                value: if lo.is_finite() { hi } else { lo },
            });
        }
        Ok(())
    }
}

/// The body of a cooked v1 payload: a v2 set, which has no placement origin.
#[derive(Deserialize)]
struct CookedSetV1 {
    seed: u64,
    classes: Vec<ScatterClass>,
}

/// One cooked glTF mesh a class may place.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ScatterMeshRef {
    /// Asset path of the glTF (`.glb`/`.gltf`). Authored LODs follow the glTF conventions
    /// (`_LOD0`, `_LOD1`, …); pivot at the centre of the base, +Y up, metres.
    pub mesh: String,
    /// Relative pick weight inside the class (> 0).
    #[serde(default = "one")]
    pub weight: f32,
    /// Minimum uniform scale.
    #[serde(default = "one")]
    pub min_scale: f32,
    /// Maximum uniform scale.
    #[serde(default = "one")]
    pub max_scale: f32,
    /// Size distribution exponent: scale = min + (max − min) · uᵇ. 1 is uniform; larger values
    /// make small instances common and big ones rare (natural talus).
    #[serde(default = "one")]
    pub scale_bias: f32,
}

fn one() -> f32 {
    1.0
}

/// An exclusion zone: a circle (one point) or a capsule chain along a path (two or more points,
/// e.g. a road centre line). Nothing of the class is placed within `radius` metres of it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ScatterExclusion {
    /// World XZ points, metres.
    pub points: Vec<[f32; 2]>,
    /// Clearance, metres.
    pub radius: f32,
}

impl ScatterExclusion {
    /// True when `(x, z)` is inside the zone.
    #[must_use]
    pub fn contains(&self, x: f32, z: f32) -> bool {
        let r2 = self.radius * self.radius;
        match self.points.as_slice() {
            [] => false,
            [p] => {
                let (dx, dz) = (x - p[0], z - p[1]);
                dx * dx + dz * dz <= r2
            }
            points => points
                .windows(2)
                .any(|w| segment_distance_sq([x, z], w[0], w[1]) <= r2),
        }
    }
}

fn segment_distance_sq(p: [f32; 2], a: [f32; 2], b: [f32; 2]) -> f32 {
    let ab = [b[0] - a[0], b[1] - a[1]];
    let ap = [p[0] - a[0], p[1] - a[1]];
    let len2 = ab[0] * ab[0] + ab[1] * ab[1];
    let t = if len2 > 0.0 {
        ((ap[0] * ab[0] + ap[1] * ab[1]) / len2).clamp(0.0, 1.0)
    } else {
        0.0
    };
    let d = [ap[0] - ab[0] * t, ap[1] - ab[1] * t];
    d[0] * d[0] + d[1] * d[1]
}

/// One scatter class: what to place, where, how densely and how it looks.
///
/// Every field but `name` and `meshes` has a default, so a generator may emit only what it changes.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ScatterClass {
    /// Class name (unique in the set; seeds the class's random stream).
    pub name: String,
    /// Weighted meshes; at least one.
    pub meshes: Vec<ScatterMeshRef>,
    /// Placement cell size, metres. Determinism is per cell.
    pub cell_size: f32,
    /// Expected candidates per cell before filters (the fraction is a probability).
    pub density: f32,
    /// Optional density map: a grayscale PNG (8- or 16-bit) covering the whole terrain with the
    /// heightfield's mapping (column → +X, row → +Z); white keeps every candidate, black none.
    pub density_map: Option<String>,
    /// Feature size of the procedural density noise, metres (0 = off).
    pub noise_scale: f32,
    /// How strongly the noise thins the density (0 = off, 1 = bare patches).
    pub noise_amount: f32,
    /// Minimum slope, radians from up.
    pub slope_min: f32,
    /// Maximum slope, radians from up.
    pub slope_max: f32,
    /// Altitude band, metres.
    pub height_min: f32,
    /// Altitude band, metres.
    pub height_max: f32,
    /// Terrain layers the class grows on: bit *i* = layer *i*; 0 = any layer.
    pub layer_mask: u8,
    /// Minimum summed weight of the masked layers.
    pub layer_min_weight: f32,
    /// Skip terrain holes (tunnel entrances).
    pub avoid_holes: bool,
    /// Exclusion zones (roads, pads, set pieces).
    pub exclusions: Vec<ScatterExclusion>,
    /// Yaw is uniform in `0..yaw_jitter` radians.
    pub yaw_jitter: f32,
    /// How far the instance's up axis follows the ground normal (0 = upright, 1 = normal).
    pub align_to_normal: f32,
    /// Cap on the tilt from vertical, radians.
    pub tilt_max: f32,
    /// Random extra tilt, radians (natural toppled look).
    pub tilt_jitter: f32,
    /// Fraction of the mesh height buried below the ground (plus the slope residual).
    pub sink: f32,
    /// Linear multiplier on the mesh base colour.
    pub tint: [f32; 3],
    /// ± brightness variation between instances (0..=0.5).
    pub tint_jitter: f32,
    /// Linear colour the bottom of each instance blends toward (the terrain layer it sits in).
    pub base_tint: [f32; 3],
    /// Fraction of the mesh height the base blend covers (0 = off).
    pub base_blend: f32,
    /// Darkening of the terrain under each instance (0 = off, 1 = black core).
    pub contact_ao: f32,
    /// Contact shadow radius as a multiple of the instance footprint radius.
    pub contact_radius: f32,
    /// Multiplier on projected size before LOD selection (> 1 keeps detail longer).
    pub lod_bias: f32,
    /// Distance where instances start shrinking out, metres.
    pub fade_start: f32,
    /// Distance where instances are gone, metres.
    pub fade_end: f32,
    /// Instances cast sun and local-light shadows. Casters are drawn only into the shadow
    /// pages their footprint touches and into at most two sun cascades (the one that holds
    /// them and the next).
    pub cast_shadows: bool,
    /// Coarsest LOD that still casts (0..=3); coarser instances (a pixel or two on screen)
    /// cast nothing.
    pub shadow_max_lod: u8,
    /// Instances farther than this from the camera cast nothing, metres (0 = up to `fade_end`).
    pub shadow_distance: f32,
}

impl Default for ScatterClass {
    fn default() -> Self {
        Self {
            name: "rocks".into(),
            meshes: Vec::new(),
            cell_size: 8.0,
            density: 1.0,
            density_map: None,
            noise_scale: 0.0,
            noise_amount: 0.0,
            slope_min: 0.0,
            slope_max: 0.9,
            height_min: -100_000.0,
            height_max: 100_000.0,
            layer_mask: 0,
            layer_min_weight: 0.3,
            avoid_holes: true,
            exclusions: Vec::new(),
            yaw_jitter: std::f32::consts::TAU,
            align_to_normal: 0.6,
            tilt_max: 0.6,
            tilt_jitter: 0.12,
            sink: 0.15,
            tint: [1.0, 1.0, 1.0],
            tint_jitter: 0.15,
            base_tint: [0.5, 0.5, 0.5],
            base_blend: 0.0,
            contact_ao: 0.55,
            contact_radius: 1.6,
            lod_bias: 1.0,
            fade_start: 250.0,
            fade_end: 320.0,
            cast_shadows: true,
            shadow_max_lod: 3,
            shadow_distance: 0.0,
        }
    }
}

impl Default for ScatterSet {
    fn default() -> Self {
        Self {
            version: SCATTER_SET_VERSION,
            seed: 2747,
            classes: Vec::new(),
            placement_origin: ScatterPlacementOrigin::MapEdge,
        }
    }
}

impl ScatterSet {
    /// Converts a v1 rule into a one-class set that places the same mesh with the same filters
    /// (anchored at the map edge, as v1 placed).
    #[must_use]
    pub fn from_v1(rule: &ScatterRule) -> Self {
        let class = ScatterClass {
            name: "rocks".into(),
            meshes: vec![ScatterMeshRef {
                mesh: rule.mesh.clone(),
                weight: 1.0,
                min_scale: rule.min_scale,
                max_scale: rule.max_scale,
                scale_bias: 1.0,
            }],
            cell_size: rule.cell_size,
            density: rule.instances_per_cell,
            slope_min: 0.0,
            slope_max: rule.slope_max,
            height_min: rule.height_min,
            height_max: rule.height_max,
            layer_mask: rule
                .layer_index
                .map_or(0, |i| 1u8.checked_shl(u32::from(i)).unwrap_or(0)),
            layer_min_weight: rule.layer_min_weight,
            avoid_holes: rule.avoid_holes,
            yaw_jitter: rule.yaw_jitter_radians,
            align_to_normal: if rule.align_to_normal { 1.0 } else { 0.0 },
            tilt_max: rule.tilt_max_radians,
            tilt_jitter: 0.0,
            sink: 0.0,
            tint_jitter: 0.0,
            contact_ao: 0.0,
            fade_start: rule.fade_start_distance,
            fade_end: rule.fade_end_distance,
            ..ScatterClass::default()
        };
        Self {
            version: SCATTER_SET_VERSION,
            seed: rule.seed,
            classes: vec![class],
            placement_origin: ScatterPlacementOrigin::MapEdge,
        }
    }

    /// Validates the set against an optional layer stack.
    ///
    /// # Errors
    ///
    /// See [`ScatterError`].
    pub fn validate(&self, layers: Option<&TerrainLayers>) -> Result<(), ScatterError> {
        if self.version != SCATTER_SET_VERSION {
            return Err(ScatterError::BadVersion {
                found: self.version,
                expected: SCATTER_SET_VERSION,
            });
        }
        self.placement_origin.validate()?;
        let mut names = std::collections::HashSet::new();
        for class in &self.classes {
            if !names.insert(class.name.as_str()) {
                return Err(ScatterError::Class {
                    class: class.name.clone(),
                    reason: "duplicate class name".into(),
                });
            }
            class.validate(layers)?;
        }
        Ok(())
    }

    /// Serialises to a RON string.
    ///
    /// # Errors
    ///
    /// See [`ScatterSet::validate`] and [`crate::TerrainError::RonSer`].
    pub fn to_ron(&self) -> Result<String, crate::TerrainError> {
        self.validate(None)?;
        // `\n` on every OS (ron's default is `\r\n` on Windows), so files match across hosts.
        Ok(ron::ser::to_string_pretty(self, regia_core::ron_pretty())?)
    }

    /// Parses and validates a `.scatter.ron` of any supported version: v1 converts to a one-class
    /// set, v2 reads with [`ScatterPlacementOrigin::MapEdge`], and both come back at v3.
    ///
    /// # Errors
    ///
    /// A newer version is rejected before the body is parsed (clear "upgrade the engine" error);
    /// otherwise see [`ScatterSet::validate`] and [`crate::TerrainError::Ron`].
    pub fn from_ron(text: &str, layers: Option<&TerrainLayers>) -> Result<Self, crate::TerrainError> {
        let version = regia_core::version::peek_ron_version(text).map_err(|e| {
            crate::TerrainError::InvalidScatter(ScatterError::Migration(format!("bad version: {e}")))
        })?;
        let set = match version {
            SCATTER_RULE_V1_VERSION => Self::from_v1(&ScatterRule::from_ron(text, layers)?),
            // v2 → v3 adds only the optional origin (serde default `MapEdge`): read, then stamp.
            SCATTER_SET_V2_VERSION => Self {
                version: SCATTER_SET_VERSION,
                ..ron::from_str::<Self>(text)?
            },
            SCATTER_SET_VERSION => ron::from_str::<Self>(text)?,
            found => {
                return Err(crate::TerrainError::InvalidScatter(ScatterError::BadVersion {
                    found,
                    expected: SCATTER_SET_VERSION,
                }));
            }
        };
        set.validate(layers)?;
        Ok(set)
    }

    /// The cooked form `regia cook` writes into a pak: a little-endian `u32` cooked-format
    /// version ([`COOKED_SCATTER_VERSION`]) then the postcard-encoded v3 set (placement origin
    /// last).
    ///
    /// # Errors
    ///
    /// [`ScatterError::Migration`] when encoding fails (not expected for a valid set).
    pub fn to_cooked(&self) -> Result<Vec<u8>, ScatterError> {
        let mut out = COOKED_SCATTER_VERSION.to_le_bytes().to_vec();
        let body =
            postcard::to_allocvec(self).map_err(|e| ScatterError::Migration(format!("postcard: {e}")))?;
        out.extend(body);
        Ok(out)
    }

    /// Loads the cooked form, rejecting an unknown cooked version and re-validating the set. A
    /// cooked v1 payload (a v2 set, from a pak cooked before ADR-10530) loads anchored at the map
    /// edge.
    ///
    /// # Errors
    ///
    /// [`ScatterError::BadVersion`] for another cooked version, [`ScatterError::Migration`] for a
    /// truncated or corrupt payload, and the [`ScatterSet::validate`] errors.
    pub fn from_cooked(bytes: &[u8], layers: Option<&TerrainLayers>) -> Result<Self, ScatterError> {
        let (head, body) = bytes
            .split_first_chunk::<4>()
            .ok_or_else(|| ScatterError::Migration("cooked scatter is shorter than its header".into()))?;
        let corrupt = |e: postcard::Error| ScatterError::Migration(format!("cooked scatter: {e}"));
        let set = match u32::from_le_bytes(*head) {
            COOKED_SCATTER_VERSION => postcard::from_bytes::<Self>(body).map_err(corrupt)?,
            COOKED_SCATTER_V1_VERSION => {
                // The postcard body is `(version, seed, classes)` of a v2 set; the leading
                // version word must say so.
                let (version, rest) = postcard::take_from_bytes::<u32>(body).map_err(corrupt)?;
                if version != SCATTER_SET_V2_VERSION {
                    return Err(ScatterError::BadVersion {
                        found: version,
                        expected: SCATTER_SET_V2_VERSION,
                    });
                }
                let old: CookedSetV1 = postcard::from_bytes(rest).map_err(corrupt)?;
                Self {
                    version: SCATTER_SET_VERSION,
                    seed: old.seed,
                    classes: old.classes,
                    placement_origin: ScatterPlacementOrigin::MapEdge,
                }
            }
            found => {
                return Err(ScatterError::BadVersion {
                    found,
                    expected: COOKED_SCATTER_VERSION,
                });
            }
        };
        set.validate(layers)?;
        Ok(set)
    }

    /// Every mesh path the set references, deduplicated, in first-use order.
    #[must_use]
    pub fn mesh_paths(&self) -> Vec<&str> {
        let mut out: Vec<&str> = Vec::new();
        for class in &self.classes {
            for mesh in &class.meshes {
                if !out.contains(&mesh.mesh.as_str()) {
                    out.push(mesh.mesh.as_str());
                }
            }
        }
        out
    }

    /// Every density-map path the set references, deduplicated.
    #[must_use]
    pub fn density_map_paths(&self) -> Vec<&str> {
        let mut out: Vec<&str> = Vec::new();
        for path in self.classes.iter().filter_map(|c| c.density_map.as_deref()) {
            if !out.contains(&path) {
                out.push(path);
            }
        }
        out
    }
}

impl ScatterClass {
    /// Validates one class.
    ///
    /// # Errors
    ///
    /// [`ScatterError::Class`] naming the class and the bad field.
    pub fn validate(&self, layers: Option<&TerrainLayers>) -> Result<(), ScatterError> {
        let bad = |reason: String| ScatterError::Class {
            class: self.name.clone(),
            reason,
        };
        if self.name.is_empty() {
            return Err(bad("empty class name".into()));
        }
        if self.meshes.is_empty() {
            return Err(bad("no meshes".into()));
        }
        for mesh in &self.meshes {
            let ok = !mesh.mesh.is_empty()
                && mesh.weight.is_finite()
                && mesh.weight > 0.0
                && mesh.min_scale.is_finite()
                && mesh.min_scale > 0.0
                && mesh.max_scale.is_finite()
                && mesh.max_scale >= mesh.min_scale
                && mesh.scale_bias.is_finite()
                && mesh.scale_bias > 0.0;
            if !ok {
                return Err(bad(format!(
                    "mesh '{}' needs a path, weight > 0, 0 < min_scale <= max_scale, scale_bias > 0",
                    mesh.mesh
                )));
            }
        }
        for (field, value) in [
            ("density", self.density),
            ("noise_scale", self.noise_scale),
            ("noise_amount", self.noise_amount),
            ("slope_min", self.slope_min),
            ("slope_max", self.slope_max),
            ("layer_min_weight", self.layer_min_weight),
            ("yaw_jitter", self.yaw_jitter),
            ("align_to_normal", self.align_to_normal),
            ("tilt_max", self.tilt_max),
            ("tilt_jitter", self.tilt_jitter),
            ("sink", self.sink),
            ("tint_jitter", self.tint_jitter),
            ("base_blend", self.base_blend),
            ("contact_ao", self.contact_ao),
            ("contact_radius", self.contact_radius),
            ("lod_bias", self.lod_bias),
            ("fade_start", self.fade_start),
            ("fade_end", self.fade_end),
            ("shadow_distance", self.shadow_distance),
        ] {
            if !value.is_finite() || value < 0.0 {
                return Err(bad(format!("{field} = {value} must be finite and >= 0")));
            }
        }
        if !(self.cell_size.is_finite() && self.cell_size >= 0.25) {
            return Err(bad(format!("cell_size = {} must be >= 0.25 m", self.cell_size)));
        }
        if self.density > 64.0 {
            return Err(bad(format!("density = {} exceeds 64 per cell", self.density)));
        }
        if self.slope_max < self.slope_min {
            return Err(bad("slope_max < slope_min".into()));
        }
        if !(self.height_min.is_finite() && self.height_max.is_finite()) || self.height_max < self.height_min
        {
            return Err(bad(
                "height band must be finite with height_min <= height_max".into()
            ));
        }
        for (field, value) in [
            ("noise_amount", self.noise_amount),
            ("align_to_normal", self.align_to_normal),
            ("sink", self.sink),
            ("base_blend", self.base_blend),
            ("contact_ao", self.contact_ao),
        ] {
            if value > 1.0 {
                return Err(bad(format!("{field} = {value} must be <= 1")));
            }
        }
        if self.tint_jitter > 0.5 {
            return Err(bad(format!("tint_jitter = {} must be <= 0.5", self.tint_jitter)));
        }
        if self.fade_end < self.fade_start {
            return Err(bad("fade_end < fade_start".into()));
        }
        if self.shadow_max_lod > 3 {
            return Err(bad(format!(
                "shadow_max_lod = {} must be 0..=3",
                self.shadow_max_lod
            )));
        }
        for colour in [self.tint, self.base_tint] {
            if colour.iter().any(|c| !c.is_finite() || *c < 0.0 || *c > 4.0) {
                return Err(bad(format!("color {colour:?} must be linear 0..=4")));
            }
        }
        for zone in &self.exclusions {
            if zone.points.is_empty()
                || !zone.radius.is_finite()
                || zone.radius < 0.0
                || zone.points.iter().flatten().any(|v| !v.is_finite())
            {
                return Err(bad(
                    "exclusion needs at least one finite point and radius >= 0".into()
                ));
            }
        }
        if let Some(path) = &self.density_map
            && path.is_empty()
        {
            return Err(bad("empty density_map path".into()));
        }
        if let Some(layers) = layers {
            let count = layers.count().min(MAX_LAYERS);
            let allowed = if count >= 8 { u8::MAX } else { (1u8 << count) - 1 };
            if self.layer_mask & !allowed != 0 {
                return Err(ScatterError::BadLayerIndex {
                    index: (7 - (self.layer_mask & !allowed).leading_zeros()) as u8,
                    count: layers.count(),
                });
            }
        }
        Ok(())
    }
}

/// The versions a migration step leaves (`from` side) for `cargo xtask check-formats`: v1 → v2
/// is the parse-time conversion in [`ScatterSet::from_ron`], and v2 → v3 (ADR-10530) reads a v2
/// set with the default placement origin there too.
pub fn scatter_migration_sources() -> Vec<u32> {
    vec![SCATTER_RULE_V1_VERSION, SCATTER_SET_V2_VERSION]
}

/// The serde field-list fingerprint of the `.scatter.ron` format: the root set, then every nested
/// struct, then the stored placement origin's variants and their fields (hashed by
/// `cargo xtask check-formats`).
pub fn scatter_schema_fingerprint() -> String {
    use regia_core::schema::{
        join_field_lists, serde_field_names, serde_variant_names, serde_variant_shapes,
    };
    join_field_lists(&[
        serde_field_names::<ScatterSet>(),
        serde_field_names::<ScatterClass>(),
        serde_field_names::<ScatterMeshRef>(),
        serde_field_names::<ScatterExclusion>(),
        serde_variant_names::<ScatterPlacementOrigin>(),
        serde_variant_shapes::<ScatterPlacementOrigin>(),
    ])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn class() -> ScatterClass {
        ScatterClass {
            meshes: vec![ScatterMeshRef {
                mesh: "props/rock_a.glb".into(),
                weight: 1.0,
                min_scale: 0.5,
                max_scale: 2.0,
                scale_bias: 2.0,
            }],
            ..ScatterClass::default()
        }
    }

    #[test]
    fn v2_round_trips() {
        let set = ScatterSet {
            classes: vec![class()],
            ..ScatterSet::default()
        };
        let text = set.to_ron().expect("save");
        assert_eq!(ScatterSet::from_ron(&text, None).expect("load"), set);
    }

    #[test]
    fn minimal_class_uses_defaults() {
        let text = r#"ScatterSet(version: 2, seed: 9, classes: [
            ScatterClass(name: "gravel", meshes: [ScatterMeshRef(mesh: "rock.glb")]),
        ])"#;
        let set = ScatterSet::from_ron(text, None).expect("minimal file");
        let gravel = &set.classes[0];
        assert_eq!(gravel.meshes[0].weight, 1.0);
        assert_eq!(gravel.cell_size, ScatterClass::default().cell_size);
    }

    #[test]
    fn v1_converts_to_one_class() {
        let rule = ScatterRule {
            layer_index: Some(2),
            align_to_normal: true,
            ..ScatterRule::default()
        };
        let text = rule.to_ron().expect("v1 text");
        let set = ScatterSet::from_ron(&text, None).expect("v1 loads as v2");
        assert_eq!(set.version, SCATTER_SET_VERSION);
        assert_eq!(set.seed, rule.seed);
        let class = &set.classes[0];
        assert_eq!(class.meshes[0].mesh, rule.mesh);
        assert_eq!(class.layer_mask, 0b100);
        assert_eq!(class.align_to_normal, 1.0);
        assert_eq!(class.density, rule.instances_per_cell);
    }

    #[test]
    fn cooked_round_trip_and_rejections() {
        let set = ScatterSet {
            classes: vec![ScatterClass {
                density_map: Some("maps/rocks.png".into()),
                exclusions: vec![ScatterExclusion {
                    points: vec![[1.0, 2.0], [3.0, 4.0]],
                    radius: 5.0,
                }],
                ..class()
            }],
            ..ScatterSet::default()
        };
        let bytes = set.to_cooked().expect("cook");
        assert_eq!(ScatterSet::from_cooked(&bytes, None).expect("load"), set);
        let mut newer = bytes.clone();
        newer[0] = 9;
        assert!(matches!(
            ScatterSet::from_cooked(&newer, None),
            Err(ScatterError::BadVersion { found: 9, .. })
        ));
        assert!(ScatterSet::from_cooked(&bytes[..2], None).is_err());
        assert!(ScatterSet::from_cooked(&bytes[..bytes.len() / 2], None).is_err());
    }

    #[test]
    fn newer_version_is_rejected_before_parsing() {
        let err = ScatterSet::from_ron("(version: 4)", None).expect_err("v4");
        assert!(err.to_string().contains("version 4"), "{err}");
    }

    fn world_anchored() -> ScatterSet {
        ScatterSet {
            classes: vec![class()],
            placement_origin: ScatterPlacementOrigin::World {
                origin: [6.0, -10.0],
                altitude_range: Some([-12.5, 140.0]),
            },
            ..ScatterSet::default()
        }
    }

    /// ADR-10530: the format is v3, and a v2 file (no `placement_origin`) reads as a map-edge set
    /// at v3 with every other field as written; saving it writes v3 with the origin spelled out.
    #[test]
    fn v2_file_reads_as_map_edge_at_v3() {
        assert_eq!(SCATTER_SET_VERSION, 3);
        assert_eq!(SCATTER_SET_V2_VERSION, 2);
        let v2 = r#"ScatterSet(version: 2, seed: 9, classes: [
            ScatterClass(name: "gravel", cell_size: 4.0, meshes: [ScatterMeshRef(mesh: "rock.glb")]),
        ])"#;
        let set = ScatterSet::from_ron(v2, None).expect("v2 loads");
        assert_eq!(set.version, SCATTER_SET_VERSION);
        assert_eq!(set.placement_origin, ScatterPlacementOrigin::MapEdge);
        assert_eq!(
            PlacementOrigin::from(set.placement_origin),
            PlacementOrigin::MapEdge
        );
        assert_eq!((set.seed, set.classes[0].cell_size), (9, 4.0));
        let saved = set.to_ron().expect("save");
        assert_eq!(regia_core::version::peek_ron_version(&saved).expect("version"), 3);
        assert!(saved.contains("placement_origin: MapEdge"), "{saved}");
        // Migrating is idempotent: the saved v3 text loads to the same set and saves the same text.
        let again = ScatterSet::from_ron(&saved, None).expect("v3 loads");
        assert_eq!(again, set);
        assert_eq!(again.to_ron().expect("save"), saved);
        assert_eq!(scatter_migration_sources(), vec![1, 2]);
    }

    /// ADR-10530: a world-anchored v3 set keeps its origin and altitude range through RON and the
    /// cooked form, and converts to the runtime [`PlacementOrigin`] both ways.
    #[test]
    fn world_anchored_set_round_trips_origin_and_altitude_range() {
        let set = world_anchored();
        let text = set.to_ron().expect("save");
        assert!(
            text.contains("World(") && text.contains("altitude_range: Some("),
            "{text}"
        );
        assert_eq!(ScatterSet::from_ron(&text, None).expect("load"), set);
        let cooked = ScatterSet::from_cooked(&set.to_cooked().expect("cook"), None).expect("load");
        assert_eq!(cooked, set);
        let runtime = PlacementOrigin::from(cooked.placement_origin);
        assert_eq!(
            runtime,
            PlacementOrigin::World(WorldAnchor {
                origin: [6.0, -10.0],
                altitude_range: Some([-12.5, 140.0]),
            })
        );
        assert_eq!(ScatterPlacementOrigin::from(runtime), set.placement_origin);
        // The altitude range may be left out: the anchor then reads the map's own range.
        let short = r#"ScatterSet(version: 3, seed: 9, placement_origin: World(origin: (1.0, 2.0)), classes: [
            ScatterClass(name: "gravel", meshes: [ScatterMeshRef(mesh: "rock.glb")]),
        ])"#;
        let loaded = ScatterSet::from_ron(short, None).expect("short world origin");
        assert_eq!(
            PlacementOrigin::from(loaded.placement_origin),
            PlacementOrigin::World(WorldAnchor::at([1.0, 2.0]))
        );
    }

    /// A v3 file whose version word says 4 is refused with the crate's newer-version error.
    #[test]
    fn a_v3_file_patched_to_v4_is_refused() {
        let text = world_anchored().to_ron().expect("save");
        let newer = text.replacen("version: 3", "version: 4", 1);
        assert_ne!(newer, text);
        let err = ScatterSet::from_ron(&newer, None).expect_err("v4");
        assert!(
            matches!(
                err,
                crate::TerrainError::InvalidScatter(ScatterError::BadVersion {
                    found: 4,
                    expected: 3
                })
            ),
            "{err}"
        );
        assert!(err.to_string().contains("version 4"), "{err}");
    }

    /// A pak cooked before ADR-10530 holds cooked v1: the postcard body of a v2 set. It still
    /// loads, anchored at the map edge, and a v1 header over a body that is not a v2 set is refused.
    #[test]
    fn cooked_v1_payload_loads_as_map_edge() {
        #[derive(Serialize)]
        struct V2Body<'a> {
            version: u32,
            seed: u64,
            classes: &'a [ScatterClass],
        }
        let classes = vec![class()];
        let v1 = |version: u32| {
            let mut out = 1u32.to_le_bytes().to_vec();
            out.extend(
                postcard::to_allocvec(&V2Body {
                    version,
                    seed: 31,
                    classes: &classes,
                })
                .expect("encode"),
            );
            out
        };
        let set = ScatterSet::from_cooked(&v1(2), None).expect("cooked v1 loads");
        assert_eq!(
            set,
            ScatterSet {
                seed: 31,
                classes: classes.clone(),
                ..ScatterSet::default()
            }
        );
        assert_eq!(set.version, SCATTER_SET_VERSION);
        assert!(matches!(
            ScatterSet::from_cooked(&v1(5), None),
            Err(ScatterError::BadVersion {
                found: 5,
                expected: 2
            })
        ));
        // The current cooked form is v2, and a v1 body is not a v2 one.
        let current = world_anchored().to_cooked().expect("cook");
        assert_eq!(current[..4], COOKED_SCATTER_VERSION.to_le_bytes());
        assert_eq!(COOKED_SCATTER_VERSION, 2);
        let mut relabelled = v1(2);
        relabelled[..4].copy_from_slice(&COOKED_SCATTER_VERSION.to_le_bytes());
        assert!(ScatterSet::from_cooked(&relabelled, None).is_err());
    }

    #[test]
    fn bad_world_anchors_are_rejected() {
        for origin in [
            ScatterPlacementOrigin::World {
                origin: [f32::NAN, 0.0],
                altitude_range: None,
            },
            ScatterPlacementOrigin::World {
                origin: [0.0, f32::INFINITY],
                altitude_range: None,
            },
            ScatterPlacementOrigin::World {
                origin: [0.0, 0.0],
                altitude_range: Some([10.0, -10.0]),
            },
            ScatterPlacementOrigin::World {
                origin: [0.0, 0.0],
                altitude_range: Some([f32::NAN, 1.0]),
            },
        ] {
            let set = ScatterSet {
                placement_origin: origin,
                ..world_anchored()
            };
            let err = set.validate(None).expect_err("invalid anchor");
            assert!(err.to_string().contains("placement_origin"), "{err}");
        }
    }

    /// The fingerprint `cargo xtask check-formats` hashes sees the stored origin's variants and
    /// the fields of its `World` variant.
    #[test]
    fn schema_fingerprint_covers_the_placement_origin() {
        let fp = scatter_schema_fingerprint();
        for needle in ["placement_origin", "MapEdge", "World", "altitude_range"] {
            assert!(fp.contains(needle), "{needle} missing from {fp}");
        }
    }

    #[test]
    fn bad_classes_are_rejected_with_their_name() {
        for broken in [
            ScatterClass {
                meshes: Vec::new(),
                ..class()
            },
            ScatterClass {
                density: f32::NAN,
                ..class()
            },
            ScatterClass {
                fade_end: 1.0,
                fade_start: 2.0,
                ..class()
            },
            ScatterClass { sink: 1.5, ..class() },
        ] {
            let err = broken.validate(None).expect_err("invalid");
            assert!(err.to_string().contains("rocks"), "{err}");
        }
        let dup = ScatterSet {
            classes: vec![class(), class()],
            ..ScatterSet::default()
        };
        assert!(dup.validate(None).is_err());
    }

    #[test]
    fn layer_mask_is_checked_against_the_stack() {
        let layers = TerrainLayers::default();
        let masked = ScatterClass {
            layer_mask: 0b10,
            ..class()
        };
        assert!(matches!(
            masked.validate(Some(&layers)),
            Err(ScatterError::BadLayerIndex { index: 1, count: 1 })
        ));
    }

    #[test]
    fn exclusion_circle_and_path() {
        let circle = ScatterExclusion {
            points: vec![[0.0, 0.0]],
            radius: 2.0,
        };
        assert!(circle.contains(1.0, 1.0));
        assert!(!circle.contains(2.0, 2.0));
        let road = ScatterExclusion {
            points: vec![[0.0, 0.0], [10.0, 0.0], [10.0, 10.0]],
            radius: 1.0,
        };
        assert!(road.contains(5.0, 0.5));
        assert!(road.contains(10.5, 5.0));
        assert!(!road.contains(5.0, 5.0));
    }
}
