// SPDX-License-Identifier: MPL-2.0
//! Crowd placements as data: `.crowdplace.ron` v1 (registry `crowd-place`, `docs/formats/crowds.md` § 4).
//!
//! A placement lists generators (areas, splines, grids, formations) and single locators that a crowd is spawned
//! from. This module holds the file types, the checks that need no other file, and the canonical writer. It does
//! not generate points. Whether named files, scene splines and archetypes exist is checked when a placement is
//! evaluated.

use std::collections::BTreeMap;
use std::fmt;

use regia_animation::crowd_motion::CROWD_MOTION_SUFFIX;
use regia_asset::authored::{AuthoredError, AuthoredFormat};
use regia_core::schema::{join_field_lists, serde_field_names, serde_variant_names, serde_variant_shapes};
use serde::de::{Error as _, MapAccess, Visitor};
use serde::{Deserialize, Deserializer, Serialize};

/// The registry name of the format.
pub const CROWD_PLACE_FORMAT: &str = "crowd-place";
/// The `.crowdplace.ron` version this build reads and writes.
pub const CROWD_PLACE_FORMAT_VERSION: u32 = 1;
/// The file suffix.
pub const CROWD_PLACE_SUFFIX: &str = ".crowdplace.ron";

/// Most generators in a placement.
pub const MAX_GENERATORS: usize = 256;
/// Most locators in a placement.
pub const MAX_LOCATORS: usize = 4096;
/// Most agents one generator can ask for.
pub const MAX_GENERATOR_AGENTS: u32 = 100_000;
/// Most members of one formation.
pub const MAX_FORMATION_MEMBERS: u32 = 1024;
/// Most vertices in one polygon.
pub const MAX_POLYGON_VERTICES: usize = 1024;
/// Most polygon vertices over all generators.
pub const MAX_TOTAL_VERTICES: usize = 16_384;
/// Most control points on one inline spline.
pub const MAX_SPLINE_POINTS: usize = 4096;
/// Most entries in one weighted archetype pick.
pub const MAX_WEIGHTED_ARCHETYPES: usize = 64;
/// Most tags on one generator or locator, and the most role overrides on one formation.
pub const MAX_PLACE_TAGS: usize = 32;
/// The suffix of the brain files a placement can name. `regia_ai` owns that format and is not a dependency.
const BRAIN_SUFFIX: &str = ".crowdbrain.ron";
/// The suffix of the formation files a placement can name.
const FORMATION_SUFFIX: &str = ".formation.ron";

const FORMAT: AuthoredFormat = AuthoredFormat {
    name: CROWD_PLACE_FORMAT,
    version: CROWD_PLACE_FORMAT_VERSION,
    max_bytes: 8 << 20,
    version_code: "crowd_place_version",
    parse_code: "crowd_place_parse",
    invalid_code: "crowd_place_invalid",
};

/// Variants that are written with field names. [`positional_variant`] looks for the other spelling.
const NAMED_VARIANTS: [(&str, &str); 4] = [
    ("JitteredGrid", "JitteredGrid(cell_m: 2.0, jitter: 0.3)"),
    ("Ring", "Ring(radius: 4.0, spacing: 1.5)"),
    ("Line", "Line(spacing: 1.5, row_length: 8)"),
    ("Wedge", "Wedge(spacing: 1.5)"),
];

/// A `.crowdplace.ron` file. Every path is project-relative with `/` separators.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CrowdPlacementDef {
    /// [`CROWD_PLACE_FORMAT_VERSION`].
    pub format_version: u32,
    /// The placement's name.
    pub name: String,
    /// Root seed. The same seed gives the same crowd on every machine.
    #[serde(default = "default_seed")]
    pub seed: u64,
    /// The tier of entries that name none.
    #[serde(default)]
    pub default_tier: CrowdTierDef,
    /// What points are snapped to.
    #[serde(default)]
    pub snap_to: SnapModeDef,
    /// Smallest distance between two agents in meters, in `[0, 100]`.
    #[serde(default = "default_min_spacing")]
    pub min_spacing_m: f32,
    /// Steepest ground in degrees, in `[0, 89]`.
    #[serde(default = "default_max_slope")]
    pub max_slope_deg: f32,
    /// Lowest ground height.
    #[serde(default)]
    pub min_height_y: Option<f32>,
    /// Highest ground height.
    #[serde(default)]
    pub max_height_y: Option<f32>,
    /// Lowest and highest body scale; `0.1 <= lo <= hi <= 5`.
    #[serde(default = "default_scale_range")]
    pub scale_range: (f32, f32),
    /// Whether agents start their clips in step.
    #[serde(default)]
    pub sync_phase: bool,
    /// The `.crowdbrain.ron` of entries that name none.
    #[serde(default)]
    pub default_brain: Option<String>,
    /// The `.motiontree.ron` of entries that name none.
    #[serde(default)]
    pub default_motion_tree: Option<String>,
    /// Generators, evaluated in order.
    #[serde(default)]
    pub generators: Vec<CrowdGeneratorDef>,
    /// Single agents, placed after the generators.
    #[serde(default)]
    pub locators: Vec<CrowdLocatorDef>,
}

/// How an agent is simulated and replicated.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum CrowdTierDef {
    /// Part of the game state.
    Gameplay,
    /// Set dressing.
    #[default]
    Ambient,
}

/// What points are snapped to.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum SnapModeDef {
    /// The terrain height.
    #[default]
    Terrain,
    /// The navigation mesh.
    NavMesh,
    /// The deterministic navigation grid.
    DetGrid,
    /// Nothing: the authored height stays.
    None,
}

/// One generator.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CrowdGeneratorDef {
    /// An optional label.
    #[serde(default)]
    pub name: String,
    /// Whether the generator runs.
    #[serde(default = "yes")]
    pub enabled: bool,
    /// The tier. `None` takes the placement's.
    #[serde(default)]
    pub tier: Option<CrowdTierDef>,
    /// Which archetypes the agents use.
    pub archetype: ArchetypePickDef,
    /// The `.crowdbrain.ron`. `None` takes the placement's.
    #[serde(default)]
    pub brain: Option<String>,
    /// The `.motiontree.ron`. `None` takes the placement's.
    #[serde(default)]
    pub motion_tree: Option<String>,
    /// The action agents start with.
    #[serde(default)]
    pub initial_action: Option<String>,
    /// Tags given to every agent.
    #[serde(default)]
    pub tags: Vec<String>,
    /// Where the points come from.
    pub kind: GeneratorKindDef,
}

/// Which archetypes a generator uses.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum ArchetypePickDef {
    /// This archetype.
    Single(String),
    /// A draw from archetypes with weights above 0.
    Weighted(Vec<(String, f32)>),
    /// A draw from the archetypes with this tag.
    ByTag(String),
}

/// Where a generator's points come from.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub enum GeneratorKindDef {
    /// Points inside a polygon.
    Area {
        /// XZ vertices of a polygon that does not cross itself. The last vertex joins the first.
        polygon: Vec<(f32, f32)>,
        /// How the points spread.
        #[serde(default)]
        sampling: AreaSamplingDef,
        /// Most points. `None` fills the polygon at `density_per_m2`.
        #[serde(default)]
        count: Option<u32>,
        /// Points per square meter. Above 0 when `count` is `None`.
        #[serde(default = "default_density")]
        density_per_m2: f32,
        /// An image that thins the points out.
        #[serde(default)]
        density_map: Option<DensityMapDef>,
        /// Which way agents face.
        #[serde(default)]
        facing: AreaFacingDef,
    },
    /// Points along a curve.
    Spline {
        /// The curve.
        source: SplineSourceDef,
        /// Distance along the curve in meters, above 0.
        #[serde(default = "default_spline_spacing")]
        spacing_m: f32,
        /// Number of points. `None` uses `spacing_m`.
        #[serde(default)]
        count: Option<u32>,
        /// Width of the band around the curve in meters, 0 or more.
        #[serde(default)]
        band_width_m: f32,
        /// Distance across the band in meters, above 0.
        #[serde(default = "default_spacing")]
        lateral_spacing_m: f32,
        /// Largest random offset in meters, 0 or more.
        #[serde(default)]
        jitter_m: f32,
        /// Length left out at the start in meters, 0 or more.
        #[serde(default)]
        start_m: f32,
        /// Length left out at the end in meters, 0 or more.
        #[serde(default)]
        end_m: f32,
        /// Which way agents face.
        #[serde(default)]
        facing: SplineFacingDef,
    },
    /// Rows and columns.
    Grid {
        /// The center of the grid.
        origin: (f32, f32, f32),
        /// Rotation in degrees.
        #[serde(default)]
        yaw_deg: f32,
        /// Rows, `1..=1000`.
        rows: u32,
        /// Columns, `1..=1000`; at most [`MAX_GENERATOR_AGENTS`] cells together.
        cols: u32,
        /// Distance between rows in meters, above 0.
        #[serde(default = "default_spacing")]
        row_spacing_m: f32,
        /// Distance between columns in meters, above 0.
        #[serde(default = "default_spacing")]
        col_spacing_m: f32,
        /// Largest random offset in meters, 0 or more.
        #[serde(default)]
        position_jitter_m: f32,
        /// Largest random turn in degrees, in `[0, 180]`.
        #[serde(default)]
        yaw_jitter_deg: f32,
        /// The chance that a cell is filled, in `[0, 1]`.
        #[serde(default = "one")]
        occupancy: f32,
    },
    /// The slots of a formation.
    Formation {
        /// The anchor's position.
        anchor: (f32, f32, f32),
        /// Rotation in degrees.
        #[serde(default)]
        yaw_deg: f32,
        /// The slots.
        source: FormationSourceDef,
        /// Members, `1..=1024`.
        member_count: u32,
        /// Archetypes by slot role. A role that is not listed uses the generator's archetype.
        #[serde(default, deserialize_with = "unique_map")]
        role_archetypes: BTreeMap<String, String>,
    },
}

/// How points spread inside a polygon.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub enum AreaSamplingDef {
    /// Poisson-disc sampling (Bridson).
    #[default]
    BridsonPoisson,
    /// One point per grid cell, moved by a random share of the cell.
    JitteredGrid {
        /// Cell side in meters, above 0.
        cell_m: f32,
        /// Share of the cell a point can move, in `[0, 1]`.
        jitter: f32,
    },
}

/// Which way the agents of an area face.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub enum AreaFacingDef {
    /// Any way.
    #[default]
    Random,
    /// This yaw in degrees.
    FixedYaw(f32),
    /// Toward a point.
    FacePoint((f32, f32, f32)),
    /// Down the slope.
    AlignSlopeDownhill,
}

/// An image that thins an area out. White keeps every point, black none.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DensityMapDef {
    /// The grayscale image.
    pub texture: String,
    /// The corner with the lowest X and Z. `None` for both corners uses the polygon's bounds.
    #[serde(default)]
    pub world_min_xz: Option<(f32, f32)>,
    /// The corner with the highest X and Z.
    #[serde(default)]
    pub world_max_xz: Option<(f32, f32)>,
    /// Whether black keeps and white removes.
    #[serde(default)]
    pub invert: bool,
}

/// The curve of a spline generator.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum SplineSourceDef {
    /// A spline entity of the scene, by name or GUID.
    SceneEntity(String),
    /// Control points in this file, at least two.
    Inline(Vec<SplineControlPointDef>),
}

/// One control point.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SplineControlPointDef {
    /// World position.
    pub position: (f32, f32, f32),
    /// Incoming tangent. `None` derives it from the neighbors.
    #[serde(default)]
    pub tangent_in: Option<(f32, f32, f32)>,
    /// Outgoing tangent. `None` derives it from the neighbors.
    #[serde(default)]
    pub tangent_out: Option<(f32, f32, f32)>,
}

/// Which way the agents of a spline face.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum SplineFacingDef {
    /// Along the curve.
    #[default]
    AlongTangent,
    /// Against the curve.
    OppositeTangent,
    /// To the left of the curve.
    LeftNormal,
    /// To the right of the curve.
    RightNormal,
    /// Any way.
    Random,
}

/// The slots of a formation generator.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub enum FormationSourceDef {
    /// A `.formation.ron` file.
    Asset(String),
    /// Rings around the anchor.
    Ring {
        /// Radius of the first ring in meters, above 0.
        radius: f32,
        /// Distance between members in meters, above 0.
        spacing: f32,
    },
    /// Rows behind the anchor.
    Line {
        /// Distance between members in meters, above 0.
        spacing: f32,
        /// Members in a row, `1..=1024`.
        row_length: u32,
    },
    /// Two arms behind the anchor.
    Wedge {
        /// Distance between members in meters, above 0.
        spacing: f32,
    },
}

/// One authored agent.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CrowdLocatorDef {
    /// An optional label.
    #[serde(default)]
    pub name: String,
    /// World position.
    pub position: (f32, f32, f32),
    /// Yaw in degrees.
    #[serde(default)]
    pub yaw_deg: f32,
    /// The archetype.
    pub archetype: String,
    /// The tier. `None` takes the placement's.
    #[serde(default)]
    pub tier: Option<CrowdTierDef>,
    /// The `.crowdbrain.ron`. `None` takes the placement's.
    #[serde(default)]
    pub brain: Option<String>,
    /// The `.motiontree.ron`. `None` takes the placement's.
    #[serde(default)]
    pub motion_tree: Option<String>,
    /// The action the agent starts with.
    #[serde(default)]
    pub initial_action: Option<String>,
    /// The role of the smart-object slot the agent claims.
    #[serde(default)]
    pub smart_object_role: Option<String>,
    /// Tags given to the agent.
    #[serde(default)]
    pub tags: Vec<String>,
    /// Whether the agent stays although another one is closer than `min_spacing_m`.
    #[serde(default)]
    pub ignore_spacing: bool,
}

fn default_seed() -> u64 {
    1
}

fn default_min_spacing() -> f32 {
    0.75
}

fn default_max_slope() -> f32 {
    35.0
}

fn default_scale_range() -> (f32, f32) {
    (0.95, 1.05)
}

fn default_density() -> f32 {
    0.25
}

fn default_spline_spacing() -> f32 {
    2.0
}

fn default_spacing() -> f32 {
    1.5
}

fn yes() -> bool {
    true
}

fn one() -> f32 {
    1.0
}

/// Reads a map and refuses a repeated key. The standard map would keep the last value without a word.
fn unique_map<'de, D: Deserializer<'de>>(deserializer: D) -> Result<BTreeMap<String, String>, D::Error> {
    struct UniqueMap;
    impl<'de> Visitor<'de> for UniqueMap {
        type Value = BTreeMap<String, String>;

        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("a map of role names to archetype names")
        }

        fn visit_map<A: MapAccess<'de>>(self, mut access: A) -> Result<Self::Value, A::Error> {
            let mut map = BTreeMap::new();
            while let Some((key, value)) = access.next_entry::<String, String>()? {
                if map.contains_key(&key) {
                    return Err(A::Error::custom(format!("duplicate key {key:?}")));
                }
                map.insert(key, value);
            }
            Ok(map)
        }
    }
    deserializer.deserialize_map(UniqueMap)
}

impl CrowdPlacementDef {
    /// Reads and validates a `.crowdplace.ron` text.
    ///
    /// # Errors
    /// `crowd_place_version`, `crowd_place_parse` or `crowd_place_invalid`. `JitteredGrid`, `Ring`, `Line` and
    /// `Wedge` without field names are `crowd_place_invalid`, and the message shows the accepted spelling.
    pub fn from_ron(text: &str) -> Result<Self, AuthoredError> {
        let def: Self = FORMAT.read(text).map_err(|error| match error {
            AuthoredError::Parse { .. } => positional_variant(text).unwrap_or(error),
            other => other,
        })?;
        def.validate()?;
        Ok(def)
    }

    /// The canonical text. Reading it back gives an equal value and writing that gives the same bytes.
    ///
    /// # Errors
    /// The error [`Self::validate`] reports: an invalid value is not written.
    pub fn to_ron_string(&self) -> Result<String, AuthoredError> {
        self.validate()?;
        FORMAT.write(self)
    }

    /// Checks every rule of `docs/formats/crowds.md` § 4.3.
    ///
    /// # Errors
    /// `crowd_place_version` or `crowd_place_invalid` with the path of the refused field.
    pub fn validate(&self) -> Result<(), AuthoredError> {
        FORMAT.check_version_number(self.format_version)?;
        FORMAT.check_name("name", &self.name)?;
        FORMAT.check_range("min_spacing_m", self.min_spacing_m, 0.0, 100.0)?;
        FORMAT.check_range("max_slope_deg", self.max_slope_deg, 0.0, 89.0)?;
        for (at, height) in [
            ("min_height_y", self.min_height_y),
            ("max_height_y", self.max_height_y),
        ] {
            if let Some(height) = height {
                FORMAT.check_finite(at, height)?;
            }
        }
        if let (Some(lo), Some(hi)) = (self.min_height_y, self.max_height_y)
            && lo > hi
        {
            return Err(FORMAT.invalid("max_height_y", "must not be below min_height_y"));
        }
        FORMAT.check_range("scale_range.0", self.scale_range.0, 0.1, 5.0)?;
        FORMAT.check_range("scale_range.1", self.scale_range.1, self.scale_range.0, 5.0)?;
        check_files(
            "default_brain",
            self.default_brain.as_deref(),
            "default_motion_tree",
            self.default_motion_tree.as_deref(),
        )?;
        FORMAT.check_count("generators", self.generators.len(), 0, MAX_GENERATORS)?;
        FORMAT.check_count("locators", self.locators.len(), 0, MAX_LOCATORS)?;
        let vertices = self.generators.iter().map(|g| match &g.kind {
            GeneratorKindDef::Area { polygon, .. } => polygon.len(),
            _ => 0,
        });
        FORMAT.check_count(
            "generators (polygon vertices)",
            vertices.sum(),
            0,
            MAX_TOTAL_VERTICES,
        )?;
        for (index, generator) in self.generators.iter().enumerate() {
            generator.validate(&format!("generators[{index}]"))?;
        }
        for (index, locator) in self.locators.iter().enumerate() {
            locator.validate(&format!("locators[{index}]"))?;
        }
        Ok(())
    }
}

impl CrowdGeneratorDef {
    fn validate(&self, at: &str) -> Result<(), AuthoredError> {
        FORMAT.check_label(&format!("{at}.name"), &self.name)?;
        let pick = format!("{at}.archetype");
        match &self.archetype {
            ArchetypePickDef::Single(name) | ArchetypePickDef::ByTag(name) => {
                FORMAT.check_name(&pick, name)?;
            }
            ArchetypePickDef::Weighted(entries) => {
                FORMAT.check_count(&pick, entries.len(), 1, MAX_WEIGHTED_ARCHETYPES)?;
                FORMAT.check_unique_names(entries.iter().map(|(name, _)| name.as_str()), |i| {
                    format!("{pick}[{i}].0")
                })?;
                for (index, (_, weight)) in entries.iter().enumerate() {
                    FORMAT.check_positive(&format!("{pick}[{index}].1"), *weight)?;
                }
            }
        }
        check_agent(
            at,
            self.brain.as_deref(),
            self.motion_tree.as_deref(),
            self.initial_action.as_deref(),
            &self.tags,
        )?;
        self.kind.validate(&format!("{at}.kind"))
    }
}

impl CrowdLocatorDef {
    fn validate(&self, at: &str) -> Result<(), AuthoredError> {
        FORMAT.check_label(&format!("{at}.name"), &self.name)?;
        check_point(&format!("{at}.position"), self.position)?;
        FORMAT.check_finite(&format!("{at}.yaw_deg"), self.yaw_deg)?;
        FORMAT.check_name(&format!("{at}.archetype"), &self.archetype)?;
        if let Some(role) = &self.smart_object_role {
            FORMAT.check_name(&format!("{at}.smart_object_role"), role)?;
        }
        check_agent(
            at,
            self.brain.as_deref(),
            self.motion_tree.as_deref(),
            self.initial_action.as_deref(),
            &self.tags,
        )
    }
}

impl GeneratorKindDef {
    fn validate(&self, at: &str) -> Result<(), AuthoredError> {
        match self {
            Self::Area {
                polygon,
                sampling,
                count,
                density_per_m2,
                density_map,
                facing,
            } => {
                let area = check_polygon(&format!("{at}.polygon"), polygon)?;
                if let AreaSamplingDef::JitteredGrid { cell_m, jitter } = sampling {
                    FORMAT.check_positive(&format!("{at}.sampling.cell_m"), *cell_m)?;
                    FORMAT.check_range(&format!("{at}.sampling.jitter"), *jitter, 0.0, 1.0)?;
                }
                check_agents(&format!("{at}.count"), *count)?;
                let density = format!("{at}.density_per_m2");
                FORMAT.check_range(&density, *density_per_m2, 0.0, f32::MAX)?;
                if count.is_none() {
                    FORMAT.check_positive(&density, *density_per_m2)?;
                    if area * f64::from(*density_per_m2) > f64::from(MAX_GENERATOR_AGENTS) {
                        return Err(FORMAT.invalid(
                            density,
                            format!("fills the polygon with more than {MAX_GENERATOR_AGENTS} agents"),
                        ));
                    }
                }
                if let Some(map) = density_map {
                    map.validate(&format!("{at}.density_map"))?;
                }
                match facing {
                    AreaFacingDef::Random | AreaFacingDef::AlignSlopeDownhill => Ok(()),
                    AreaFacingDef::FixedYaw(yaw) => FORMAT.check_finite(&format!("{at}.facing"), *yaw),
                    AreaFacingDef::FacePoint(point) => check_point(&format!("{at}.facing"), *point),
                }
            }
            Self::Spline {
                source,
                spacing_m,
                count,
                band_width_m,
                lateral_spacing_m,
                jitter_m,
                start_m,
                end_m,
                facing: _,
            } => {
                source.validate(&format!("{at}.source"))?;
                FORMAT.check_positive(&format!("{at}.spacing_m"), *spacing_m)?;
                FORMAT.check_positive(&format!("{at}.lateral_spacing_m"), *lateral_spacing_m)?;
                check_agents(&format!("{at}.count"), *count)?;
                for (field, value) in [
                    ("band_width_m", band_width_m),
                    ("jitter_m", jitter_m),
                    ("start_m", start_m),
                    ("end_m", end_m),
                ] {
                    FORMAT.check_range(&format!("{at}.{field}"), *value, 0.0, f32::MAX)?;
                }
                Ok(())
            }
            Self::Grid {
                origin,
                yaw_deg,
                rows,
                cols,
                row_spacing_m,
                col_spacing_m,
                position_jitter_m,
                yaw_jitter_deg,
                occupancy,
            } => {
                check_point(&format!("{at}.origin"), *origin)?;
                FORMAT.check_finite(&format!("{at}.yaw_deg"), *yaw_deg)?;
                check_u32(&format!("{at}.rows"), *rows, 1000)?;
                check_u32(&format!("{at}.cols"), *cols, 1000)?;
                check_u32(&format!("{at} (rows * cols)"), rows * cols, MAX_GENERATOR_AGENTS)?;
                FORMAT.check_positive(&format!("{at}.row_spacing_m"), *row_spacing_m)?;
                FORMAT.check_positive(&format!("{at}.col_spacing_m"), *col_spacing_m)?;
                FORMAT.check_range(
                    &format!("{at}.position_jitter_m"),
                    *position_jitter_m,
                    0.0,
                    f32::MAX,
                )?;
                FORMAT.check_range(&format!("{at}.yaw_jitter_deg"), *yaw_jitter_deg, 0.0, 180.0)?;
                FORMAT.check_range(&format!("{at}.occupancy"), *occupancy, 0.0, 1.0)
            }
            Self::Formation {
                anchor,
                yaw_deg,
                source,
                member_count,
                role_archetypes,
            } => {
                check_point(&format!("{at}.anchor"), *anchor)?;
                FORMAT.check_finite(&format!("{at}.yaw_deg"), *yaw_deg)?;
                source.validate(&format!("{at}.source"))?;
                check_u32(
                    &format!("{at}.member_count"),
                    *member_count,
                    MAX_FORMATION_MEMBERS,
                )?;
                let roles = format!("{at}.role_archetypes");
                FORMAT.check_count(&roles, role_archetypes.len(), 0, MAX_PLACE_TAGS)?;
                for (role, archetype) in role_archetypes {
                    FORMAT.check_name(&roles, role)?;
                    FORMAT.check_name(&format!("{roles}[{role:?}]"), archetype)?;
                }
                Ok(())
            }
        }
    }
}

impl SplineSourceDef {
    fn validate(&self, at: &str) -> Result<(), AuthoredError> {
        let points = match self {
            Self::SceneEntity(name) => return FORMAT.check_name(at, name),
            Self::Inline(points) => points,
        };
        FORMAT.check_count(at, points.len(), 2, MAX_SPLINE_POINTS)?;
        for (index, point) in points.iter().enumerate() {
            check_point(&format!("{at}[{index}].position"), point.position)?;
            if let Some(tangent) = point.tangent_in {
                check_point(&format!("{at}[{index}].tangent_in"), tangent)?;
            }
            if let Some(tangent) = point.tangent_out {
                check_point(&format!("{at}[{index}].tangent_out"), tangent)?;
            }
        }
        Ok(())
    }
}

impl FormationSourceDef {
    fn validate(&self, at: &str) -> Result<(), AuthoredError> {
        let spacing = match self {
            Self::Asset(path) => return FORMAT.check_project_path(at, path, FORMATION_SUFFIX),
            Self::Ring { radius, spacing } => {
                FORMAT.check_positive(&format!("{at}.radius"), *radius)?;
                spacing
            }
            Self::Line { spacing, row_length } => {
                check_u32(&format!("{at}.row_length"), *row_length, MAX_FORMATION_MEMBERS)?;
                spacing
            }
            Self::Wedge { spacing } => spacing,
        };
        FORMAT.check_positive(&format!("{at}.spacing"), *spacing)
    }
}

impl DensityMapDef {
    fn validate(&self, at: &str) -> Result<(), AuthoredError> {
        FORMAT.check_project_path(&format!("{at}.texture"), &self.texture, "")?;
        match (self.world_min_xz, self.world_max_xz) {
            (None, None) => Ok(()),
            (Some(min), Some(max)) => {
                for value in [min.0, min.1, max.0, max.1] {
                    FORMAT.check_finite(&format!("{at}.world_min_xz and world_max_xz"), value)?;
                }
                if min.0 < max.0 && min.1 < max.1 {
                    return Ok(());
                }
                Err(FORMAT.invalid(format!("{at}.world_max_xz"), "must be above world_min_xz"))
            }
            _ => Err(FORMAT.invalid(at, "give both world_min_xz and world_max_xz, or neither")),
        }
    }
}

fn check_point(at: &str, point: (f32, f32, f32)) -> Result<(), AuthoredError> {
    FORMAT.check_finite(&format!("{at}.0"), point.0)?;
    FORMAT.check_finite(&format!("{at}.1"), point.1)?;
    FORMAT.check_finite(&format!("{at}.2"), point.2)
}

fn check_u32(at: &str, value: u32, most: u32) -> Result<(), AuthoredError> {
    if value == 0 || value > most {
        return Err(FORMAT.invalid(at, format!("{value} is outside 1..={most}")));
    }
    Ok(())
}

fn check_agents(at: &str, count: Option<u32>) -> Result<(), AuthoredError> {
    count.map_or(Ok(()), |count| check_u32(at, count, MAX_GENERATOR_AGENTS))
}

fn check_files(
    brain_at: &str,
    brain: Option<&str>,
    tree_at: &str,
    tree: Option<&str>,
) -> Result<(), AuthoredError> {
    if let Some(brain) = brain {
        FORMAT.check_project_path(brain_at, brain, BRAIN_SUFFIX)?;
    }
    if let Some(tree) = tree {
        FORMAT.check_project_path(tree_at, tree, CROWD_MOTION_SUFFIX)?;
    }
    Ok(())
}

fn check_agent(
    at: &str,
    brain: Option<&str>,
    tree: Option<&str>,
    action: Option<&str>,
    tags: &[String],
) -> Result<(), AuthoredError> {
    check_files(&format!("{at}.brain"), brain, &format!("{at}.motion_tree"), tree)?;
    if let Some(action) = action {
        FORMAT.check_name(&format!("{at}.initial_action"), action)?;
    }
    FORMAT.check_count(&format!("{at}.tags"), tags.len(), 0, MAX_PLACE_TAGS)?;
    FORMAT.check_unique_names(tags.iter().map(String::as_str), |i| format!("{at}.tags[{i}]"))
}

/// Checks that `polygon` is simple and returns its area in square meters.
///
/// Every pair of edges is tested with orientation signs in `f64`. `f32` coordinates have 24-bit mantissas, so
/// one product is exact; a sum of products can still round, which can only misjudge edges that nearly touch.
fn check_polygon(at: &str, polygon: &[(f32, f32)]) -> Result<f64, AuthoredError> {
    FORMAT.check_count(at, polygon.len(), 3, MAX_POLYGON_VERTICES)?;
    for (index, vertex) in polygon.iter().enumerate() {
        FORMAT.check_finite(&format!("{at}[{index}].0"), vertex.0)?;
        FORMAT.check_finite(&format!("{at}[{index}].1"), vertex.1)?;
    }
    let points: Vec<(f64, f64)> = polygon
        .iter()
        .map(|&(x, z)| (f64::from(x), f64::from(z)))
        .collect();
    let count = points.len();
    let next = |i: usize| (i + 1) % count;
    // Before the edge tests: an outline that repeats its first vertex at the end also has edges that touch.
    if let Some(i) = (0..count).find(|&i| points[i] == points[next(i)]) {
        return Err(FORMAT.invalid(
            format!("{at}[{}]", next(i)),
            "repeats the vertex before it; the last vertex joins the first by itself",
        ));
    }
    for i in 0..count {
        let (a, b) = (points[i], points[next(i)]);
        let c = points[next(next(i))];
        let turns_back = orient(a, b, c) == 0.0 && dot(a, b, c) > 0.0;
        if turns_back {
            return Err(FORMAT.invalid(format!("{at}[{}]", next(i)), "the outline turns back on itself"));
        }
        for j in i + 2..count {
            if next(j) != i && segments_touch(a, b, points[j], points[next(j)]) {
                return Err(FORMAT.invalid(at, format!("edges {i} and {j} cross or touch")));
            }
        }
    }
    let origin = points[0];
    let doubled: f64 = (1..count - 1)
        .map(|i| orient(origin, points[i], points[i + 1]))
        .sum();
    let area = doubled.abs() * 0.5;
    if area > 0.0 {
        return Ok(area);
    }
    Err(FORMAT.invalid(at, "has no area"))
}

/// Twice the signed area of the triangle `a`, `b`, `c`.
fn orient(a: (f64, f64), b: (f64, f64), c: (f64, f64)) -> f64 {
    (b.0 - a.0) * (c.1 - a.1) - (b.1 - a.1) * (c.0 - a.0)
}

/// The dot product of `a - b` and `c - b`: positive when the outline folds back at `b`.
fn dot(a: (f64, f64), b: (f64, f64), c: (f64, f64)) -> f64 {
    (a.0 - b.0) * (c.0 - b.0) + (a.1 - b.1) * (c.1 - b.1)
}

/// Whether the closed segments `ab` and `cd` share a point.
fn segments_touch(a: (f64, f64), b: (f64, f64), c: (f64, f64), d: (f64, f64)) -> bool {
    let inside = |p: (f64, f64), q: (f64, f64), r: (f64, f64)| {
        r.0 >= p.0.min(q.0) && r.0 <= p.0.max(q.0) && r.1 >= p.1.min(q.1) && r.1 <= p.1.max(q.1)
    };
    let (c_side, d_side) = (orient(a, b, c), orient(a, b, d));
    let (a_side, b_side) = (orient(c, d, a), orient(c, d, b));
    let splits = |p: f64, q: f64| (p > 0.0 && q < 0.0) || (p < 0.0 && q > 0.0);
    (splits(c_side, d_side) && splits(a_side, b_side))
        || (c_side == 0.0 && inside(a, b, c))
        || (d_side == 0.0 && inside(a, b, d))
        || (a_side == 0.0 && inside(c, d, a))
        || (b_side == 0.0 && inside(c, d, b))
}

/// Finds a [`NAMED_VARIANTS`] entry written without field names, outside strings and comments.
///
/// The parser refuses that spelling with a message about its own grammar; this names the accepted one.
fn positional_variant(text: &str) -> Option<AuthoredError> {
    let mut rest = text;
    while let Some(first) = rest.chars().next() {
        if let Some(quoted) = rest.strip_prefix('"') {
            rest = after_string(quoted);
        } else if rest.starts_with("//") {
            rest = rest.find('\n').map_or("", |end| &rest[end..]);
        } else if let Some(comment) = rest.strip_prefix("/*") {
            rest = comment.find("*/").map_or("", |end| &comment[end + 2..]);
        } else if is_word(first) {
            let end = rest.find(|c| !is_word(c)).unwrap_or(rest.len());
            let (word, after) = rest.split_at(end);
            rest = after;
            let named = NAMED_VARIANTS.iter().find(|(name, _)| *name == word);
            if let (Some((name, spelling)), Some(body)) = (named, after.trim_start().strip_prefix('(')) {
                let value = body.trim_start().chars().next();
                if value.is_some_and(|c| c.is_ascii_digit() || matches!(c, '-' | '+' | '.' | '(')) {
                    return Some(FORMAT.invalid(*name, format!("write the field names: {spelling}")));
                }
            }
        } else {
            rest = &rest[first.len_utf8()..];
        }
    }
    None
}

fn is_word(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

/// The text after the closing quote of a string whose opening quote is already gone.
fn after_string(text: &str) -> &str {
    let mut escaped = false;
    for (index, c) in text.char_indices() {
        match c {
            _ if escaped => escaped = false,
            '\\' => escaped = true,
            '"' => return &text[index + 1..],
            _ => {}
        }
    }
    ""
}

/// Older versions a loader can read. Version 1 is the first, so there are none.
#[must_use]
pub fn crowd_place_migration_sources() -> Vec<u32> {
    Vec::new()
}

/// Migrates a `.crowdplace.ron` text to the current version. Version 1 text comes back unchanged.
///
/// # Errors
/// `crowd_place_version` for every other version, `crowd_place_parse` when there is no version.
pub fn migrate_crowd_place_ron(text: &str) -> Result<String, AuthoredError> {
    FORMAT.check_version(text)?;
    Ok(text.to_owned())
}

/// The shape of the format, hashed by `cargo xtask check-formats`.
#[must_use]
pub fn crowd_place_schema_fingerprint() -> String {
    join_field_lists(&[
        serde_field_names::<CrowdPlacementDef>(),
        serde_field_names::<CrowdGeneratorDef>(),
        serde_field_names::<DensityMapDef>(),
        serde_field_names::<SplineControlPointDef>(),
        serde_field_names::<CrowdLocatorDef>(),
        serde_variant_names::<CrowdTierDef>(),
        serde_variant_names::<SnapModeDef>(),
        serde_variant_names::<ArchetypePickDef>(),
        serde_variant_shapes::<ArchetypePickDef>(),
        serde_variant_names::<GeneratorKindDef>(),
        serde_variant_shapes::<GeneratorKindDef>(),
        serde_variant_names::<AreaSamplingDef>(),
        serde_variant_shapes::<AreaSamplingDef>(),
        serde_variant_names::<AreaFacingDef>(),
        serde_variant_shapes::<AreaFacingDef>(),
        serde_variant_names::<SplineSourceDef>(),
        serde_variant_shapes::<SplineSourceDef>(),
        serde_variant_names::<SplineFacingDef>(),
        serde_variant_names::<FormationSourceDef>(),
        serde_variant_shapes::<FormationSourceDef>(),
    ])
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = r#"(
    format_version: 1,
    name: "plaza",
    default_brain: Some("ai/walker.crowdbrain.ron"),
    generators: [
        (
            archetype: Weighted([("civilian_a", 3.0), ("civilian_b", 2.0)]),
            kind: Area(
                polygon: [(-40.0, -20.0), (-10.0, -20.0), (-10.0, 20.0), (-40.0, 20.0)],
                sampling: JitteredGrid(cell_m: 2.0, jitter: 0.3),
                density_map: Some((texture: "maps/plaza.png")),
                facing: FacePoint((0.0, 0.0, 0.0)),
            ),
        ),
        (
            archetype: ByTag("walker"),
            kind: Spline(source: Inline([(position: (0.0, 0.0, 0.0)), (position: (9.0, 0.0, 0.0))])),
        ),
        (archetype: Single("clerk"), kind: Grid(origin: (5.0, 0.0, 5.0), rows: 4, cols: 6)),
        (
            archetype: Single("trooper"),
            kind: Formation(
                anchor: (0.0, 0.0, 20.0),
                source: Ring(radius: 4.0, spacing: 1.5),
                member_count: 32,
                role_archetypes: { "officer": "troop_officer", "medic": "troop_medic" },
            ),
        ),
    ],
    locators: [(position: (4.5, 0.0, -2.0), archetype: "crew", initial_action: Some("sit"))],
)"#;
    const POLYGON: &str = "[(-40.0, -20.0), (-10.0, -20.0), (-10.0, 20.0), (-40.0, 20.0)]";
    const RING: &str = "Ring(radius: 4.0, spacing: 1.5)";

    fn load(from: &str, to: &str) -> Result<CrowdPlacementDef, AuthoredError> {
        assert!(SAMPLE.contains(from), "{from} is not in the sample");
        CrowdPlacementDef::from_ron(&SAMPLE.replacen(from, to, 1))
    }

    /// Replaces `from` by `to` in the sample and checks that the result is refused at `path`.
    fn refused(from: &str, to: &str, path: &str) {
        match load(from, to) {
            Err(AuthoredError::Invalid {
                code, path: found, ..
            }) => {
                assert_eq!((code, found.as_str()), ("crowd_place_invalid", path), "{to}");
            }
            other => panic!("{to}: {other:?}"),
        }
    }

    #[test]
    fn a_written_placement_reads_back_and_writes_the_same_bytes() {
        let placement = CrowdPlacementDef::from_ron(SAMPLE).expect("the sample loads");
        let text = placement.to_ron_string().expect("writes");
        let back = CrowdPlacementDef::from_ron(&text).expect("the written text loads");
        assert_eq!(back, placement);
        assert_eq!(back.to_ron_string().expect("writes"), text);
        assert!(
            text.find("\"medic\"") < text.find("\"officer\""),
            "map keys are sorted"
        );
        assert_eq!(migrate_crowd_place_ron(SAMPLE).expect("version 1"), SAMPLE);
    }

    #[test]
    fn left_out_fields_take_the_documented_defaults() {
        let placement = CrowdPlacementDef::from_ron("(format_version: 1, name: \"empty\")").expect("loads");
        assert_eq!(placement.seed, 1);
        assert_eq!(placement.default_tier, CrowdTierDef::Ambient);
        assert_eq!(placement.snap_to, SnapModeDef::Terrain);
        assert_eq!((placement.min_spacing_m, placement.max_slope_deg), (0.75, 35.0));
        assert_eq!(
            (placement.scale_range, placement.sync_phase),
            ((0.95, 1.05), false)
        );
        let placement = CrowdPlacementDef::from_ron(SAMPLE).expect("the sample loads");
        assert!(placement.generators[0].enabled && placement.generators[0].tier.is_none());
        assert_eq!(
            placement.generators[1].kind,
            GeneratorKindDef::Spline {
                source: SplineSourceDef::Inline(vec![
                    SplineControlPointDef {
                        position: (0.0, 0.0, 0.0),
                        tangent_in: None,
                        tangent_out: None
                    },
                    SplineControlPointDef {
                        position: (9.0, 0.0, 0.0),
                        tangent_in: None,
                        tangent_out: None
                    },
                ]),
                spacing_m: 2.0,
                count: None,
                band_width_m: 0.0,
                lateral_spacing_m: 1.5,
                jitter_m: 0.0,
                start_m: 0.0,
                end_m: 0.0,
                facing: SplineFacingDef::AlongTangent,
            }
        );
        assert_eq!(
            placement.generators[2].kind,
            GeneratorKindDef::Grid {
                origin: (5.0, 0.0, 5.0),
                yaw_deg: 0.0,
                rows: 4,
                cols: 6,
                row_spacing_m: 1.5,
                col_spacing_m: 1.5,
                position_jitter_m: 0.0,
                yaw_jitter_deg: 0.0,
                occupancy: 1.0,
            }
        );
    }

    #[test]
    fn version_and_shape_errors_have_their_own_codes() {
        let code = |from: &str, to: &str| load(from, to).map_err(|e| e.code());
        assert_eq!(
            code("format_version: 1", "format_version: 2"),
            Err("crowd_place_version")
        );
        assert_eq!(
            code("name: \"plaza\"", "name: \"plaza\", size: 3"),
            Err("crowd_place_parse")
        );
        assert_eq!(code("rows: 4", "rows: 4, layers: 2"), Err("crowd_place_parse"));
        assert_eq!(code("rows: 4", "rows: -4"), Err("crowd_place_parse"));
        assert_eq!(
            code("\"medic\": \"troop_medic\"", "\"officer\": \"b\""),
            Err("crowd_place_parse")
        );
        assert!(migrate_crowd_place_ron("(format_version: 2)").is_err());
    }

    #[test]
    fn shape_variants_need_their_field_names() {
        for (from, to, name) in [
            (RING, "Ring(4.0, 1.5)", "Ring"),
            (RING, "Line(1.5, 8)", "Line"),
            (RING, "Wedge ( -1.5 )", "Wedge"),
            (
                "JitteredGrid(cell_m: 2.0, jitter: 0.3)",
                "JitteredGrid(2.0, 0.3)",
                "JitteredGrid",
            ),
        ] {
            refused(from, to, name);
            let message = load(from, to).expect_err(to).to_string();
            assert!(message.contains(": 1.5)") || message.contains(": 8)") || message.contains(": 0.3)"));
        }
        for source in [
            RING,
            "Line(spacing: 1.5, row_length: 8)",
            "Wedge(spacing: 1.5)",
            "Asset(\"ai/platoon.formation.ron\")",
        ] {
            assert!(load(RING, source).is_ok(), "{source}");
        }
        // The spelling inside a string or a comment is not a value, so the parser's own error stays.
        let error = load("name: \"plaza\",", "nam: \"Ring(4.0)\", // Ring(4.0)").expect_err("unknown field");
        assert_eq!(error.code(), "crowd_place_parse");
        assert!(load("name: \"plaza\"", "name: \"Ring(4.0) \\\" Line(1.5)\"").is_ok());
    }

    #[test]
    fn a_polygon_must_be_simple_and_have_an_area() {
        let at = "generators[0].kind.polygon";
        refused(POLYGON, "[(0.0, 0.0), (1.0, 0.0)]", at);
        refused(POLYGON, "[(0.0, 0.0), (4.0, 4.0), (4.0, 0.0), (0.0, 4.0)]", at);
        refused(
            POLYGON,
            "[(0.0, 0.0), (4.0, 0.0), (4.0, 4.0), (2.0, 0.0), (0.0, 4.0)]",
            at,
        );
        let vertex = |i: usize| format!("generators[0].kind.polygon[{i}]");
        refused(POLYGON, "[(0.0, 0.0), (1.0, 0.0), (2.0, 0.0)]", &vertex(2));
        refused(
            POLYGON,
            "[(0.0, 0.0), (0.0, 0.0), (1.0, 0.0), (1.0, 1.0)]",
            &vertex(1),
        );
        refused(
            POLYGON,
            "[(0.0, 0.0), (1.0, 0.0), (1.0, 1.0), (0.0, 0.0)]",
            &vertex(0),
        );
        refused(
            POLYGON,
            "[(0.0, 0.0), (4.0, 0.0), (2.0, 0.0), (2.0, 4.0)]",
            &vertex(1),
        );
        refused(
            POLYGON,
            "[(0.0, 0.0), (inf, 0.0), (1.0, 1.0)]",
            "generators[0].kind.polygon[1].0",
        );
        for fine in [
            "[(0.0, 0.0), (1.0, 0.0), (0.0, 1.0)]",
            "[(0.0, 0.0), (0.0, 1.0), (1.0, 0.0)]",
            "[(0.0, 0.0), (2.0, 0.0), (4.0, 0.0), (4.0, 4.0), (2.0, 1.0), (0.0, 4.0)]",
        ] {
            assert!(load(POLYGON, fine).is_ok(), "{fine}");
        }
        let square = [(0.0, 0.0), (3.0, 0.0), (3.0, 2.0), (0.0, 2.0)];
        assert_eq!(check_polygon("p", &square), Ok(6.0));
    }

    #[test]
    fn values_out_of_range_are_refused_at_their_path() {
        let top = |field: &str| format!("name: \"plaza\", {field}");
        let name = "name: \"plaza\"";
        refused(name, "name: \"\"", "name");
        refused(name, &top("min_spacing_m: -0.1"), "min_spacing_m");
        refused(name, &top("max_slope_deg: 90.0"), "max_slope_deg");
        refused(name, &top("scale_range: (0.05, 1.0)"), "scale_range.0");
        refused(name, &top("scale_range: (1.2, 1.0)"), "scale_range.1");
        refused(name, &top("max_height_y: Some(NaN)"), "max_height_y");
        refused(
            name,
            &top("min_height_y: Some(2.0), max_height_y: Some(1.0)"),
            "max_height_y",
        );
        refused(
            name,
            &top("default_motion_tree: Some(\"a.ron\")"),
            "default_motion_tree",
        );
        refused(
            "ai/walker.crowdbrain.ron",
            "C:/walker.crowdbrain.ron",
            "default_brain",
        );

        refused(
            "(\"civilian_a\", 3.0)",
            "(\"civilian_a\", 0.0)",
            "generators[0].archetype[0].1",
        );
        refused(
            "(\"civilian_a\", 3.0)",
            "(\"civilian_b\", 3.0)",
            "generators[0].archetype[1].0",
        );
        refused(
            "[(\"civilian_a\", 3.0), (\"civilian_b\", 2.0)]",
            "[]",
            "generators[0].archetype",
        );
        refused("cell_m: 2.0", "cell_m: 0.0", "generators[0].kind.sampling.cell_m");
        refused("jitter: 0.3", "jitter: 1.3", "generators[0].kind.sampling.jitter");
        refused(
            "(texture: \"maps/plaza.png\")",
            "(texture: \"maps/plaza.png\", world_min_xz: Some((0.0, 0.0)))",
            "generators[0].kind.density_map",
        );
        let area = "facing: FacePoint((0.0, 0.0, 0.0))";
        refused(area, "density_per_m2: 0.0", "generators[0].kind.density_per_m2");
        refused(area, "density_per_m2: 100.0", "generators[0].kind.density_per_m2");
        refused(area, "count: Some(0)", "generators[0].kind.count");
        assert!(load(area, "count: Some(5), density_per_m2: 0.0").is_ok());
        refused(
            "Inline([(position: (0.0, 0.0, 0.0)), (position: (9.0, 0.0, 0.0))])",
            "Inline([(position: (0.0, 0.0, 0.0))])",
            "generators[1].kind.source",
        );
        let end = "(position: (9.0, 0.0, 0.0))])";
        let spline = |field: &str| format!("{end}, {field}");
        refused(end, &spline("spacing_m: 0.0"), "generators[1].kind.spacing_m");
        refused(end, &spline("end_m: -1.0"), "generators[1].kind.end_m");
        refused("rows: 4", "rows: 0", "generators[2].kind.rows");
        refused(
            "rows: 4, cols: 6",
            "rows: 1000, cols: 101",
            "generators[2].kind (rows * cols)",
        );
        refused(
            "cols: 6",
            "cols: 6, occupancy: 1.1",
            "generators[2].kind.occupancy",
        );
        refused(
            "member_count: 32",
            "member_count: 0",
            "generators[3].kind.member_count",
        );
        refused(
            "member_count: 32",
            "member_count: 1025",
            "generators[3].kind.member_count",
        );
        refused("radius: 4.0", "radius: 0.0", "generators[3].kind.source.radius");
        refused(RING, "Asset(\"ai/platoon.ron\")", "generators[3].kind.source");
        refused("archetype: \"crew\"", "archetype: \"\"", "locators[0].archetype");
        refused("(4.5, 0.0, -2.0)", "(4.5, 0.0, inf)", "locators[0].position.2");
        refused(
            "archetype: \"crew\"",
            "archetype: \"crew\", tags: [\"a\", \"a\"]",
            "locators[0].tags[1]",
        );
    }

    #[test]
    fn list_lengths_have_limits() {
        let base = CrowdPlacementDef::from_ron(SAMPLE).expect("the sample loads");
        let path = |placement: &CrowdPlacementDef| match placement.validate() {
            Err(AuthoredError::Invalid { path, .. }) => path,
            other => panic!("{other:?}"),
        };
        let mut placement = base.clone();
        placement.generators = vec![base.generators[2].clone(); MAX_GENERATORS];
        placement.locators = vec![base.locators[0].clone(); MAX_LOCATORS];
        assert_eq!(placement.validate(), Ok(()));
        placement.locators.push(base.locators[0].clone());
        assert_eq!(path(&placement), "locators");
        placement.generators.push(base.generators[2].clone());
        assert_eq!(path(&placement), "generators");

        // A convex outline with the most vertices one polygon can have, in 17 generators.
        let polygon: Vec<(f32, f32)> = (0..MAX_POLYGON_VERTICES)
            .map(|i| {
                let turn = i as f32 / MAX_POLYGON_VERTICES as f32 * std::f32::consts::TAU;
                (100.0 * turn.cos(), 100.0 * turn.sin())
            })
            .collect();
        let mut wide = base.generators[0].clone();
        if let GeneratorKindDef::Area { polygon: slot, .. } = &mut wide.kind {
            *slot = polygon;
        }
        let mut placement = base;
        placement.generators = vec![wide.clone(); 16];
        assert_eq!(placement.validate(), Ok(()));
        placement.generators.push(wide);
        assert_eq!(path(&placement), "generators (polygon vertices)");
    }
}
