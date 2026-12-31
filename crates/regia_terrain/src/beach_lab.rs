// SPDX-License-Identifier: MPL-2.0
//! Beach lab runners (ADR-16534): a physics sidecar importer, a swash crater flood,
//! and a driftwood buoyancy roll.
//!
//! Sidecar hulls record a node name, triangle and vertex counts, and a volume. They do not
//! record vertex positions, so each hull becomes one sphere of the same volume,
//! `r = cbrt(3V / 4π)`, centered on the body origin. Overlapping hull volumes are left as
//! authored; spawn code must not try to separate them. Buoyancy uses [`Floater`] in sea water
//! ([`SEA_WATER_DENSITY`], 1025 kg/m³). The body's mass and center of mass stay the sidecar's.

use glam::{Quat, Vec3};
use regia_asset::collision_set::CollisionSphere;
use regia_asset::physics_sidecar::{
    PHYSICS_SIDECAR_FORMAT, SidecarDensityError, density_field, resolve_density,
};
use regia_asset::{
    COLLISION_SET_FORMAT_VERSION, CollisionProxyKind, CookedCollisionGeometry, CookedCollisionSet,
    CookedCollisionShape,
};
use serde_json::{Map, Value};
use thiserror::Error;

use crate::sampler::{TerrainMap, TerrainMapError};
use crate::transaction::{DeformOp, DeformRegion, DeformTxError, FalloffProfile, TerrainDeformation};
use crate::water_body::float::MAX_FLOAT_POINTS;
use crate::water_body::{
    FloatPoint, FloatPose, Floater, GRAVITY, SEA_WATER_DENSITY, SwashBedSource, SwashConfig, SwashError,
    SwashSim, WaterSurface, float_forces,
};

/// Sea-water density the beach lab assigns to every imported floater (kg/m³).
pub const BEACH_SEA_DENSITY: f32 = SEA_WATER_DENSITY;

/// Fixed steps of the crater-flood reference (`12 * 30` steps of `1/30` s).
pub const CRATER_FLOOD_STEPS: u32 = 12 * 30;

/// Step length of [`crater_flood`], seconds.
pub const CRATER_FLOOD_DT: f32 = 1.0 / 30.0;

/// Relative water-volume error allowed after the flood has run.
pub const CRATER_FLOOD_REL_TOLERANCE: f64 = 1.0e-4;

/// Relative water-volume error allowed across `sync_bed` itself.
pub const CRATER_SYNC_REL_TOLERANCE: f64 = 1.0e-7;

const DRIFTWOOD_FILES: &[(&str, &str)] = &[
    (
        "branch_a",
        include_str!("../data/beach/driftwood_branch_a_s1.physics.json"),
    ),
    (
        "branch_b",
        include_str!("../data/beach/driftwood_branch_b_s1.physics.json"),
    ),
    (
        "limb_stub",
        include_str!("../data/beach/driftwood_limb_stub_s1.physics.json"),
    ),
    (
        "limb_fork",
        include_str!("../data/beach/driftwood_limb_fork_s1.physics.json"),
    ),
    (
        "root_flare",
        include_str!("../data/beach/driftwood_root_flare_s1.physics.json"),
    ),
    (
        "log_short",
        include_str!("../data/beach/driftwood_log_short_s1.physics.json"),
    ),
];

const PEBBLE_FILE: &str = include_str!("../data/beach/beach_pebbles.physics.json");

/// Plan masses (kg) the driftwood sidecars are checked against, within 2 %.
pub const DRIFTWOOD_PLAN_MASS_KG: &[(&str, f32)] = &[
    ("branch_a", 0.32),
    ("branch_b", 1.11),
    ("limb_stub", 3.54),
    ("limb_fork", 9.28),
    ("root_flare", 34.05),
    ("log_short", 66.6),
];

/// Failures from the sidecar importer and the beach-lab runners.
#[derive(Debug, Error)]
pub enum BeachLabError {
    /// The JSON is not a supported physics sidecar this importer can read.
    #[error("physics sidecar: {0}")]
    Sidecar(String),
    /// The swash strip rejected its configuration.
    #[error("swash: {0}")]
    Swash(#[from] SwashError),
    /// The heightfield could not be built.
    #[error("terrain map: {0}")]
    Map(#[from] TerrainMapError),
    /// The deformation transaction failed.
    #[error("deform: {0}")]
    Deform(#[from] DeformTxError),
}

/// One body read from a physics sidecar document.
#[derive(Debug, Clone)]
pub struct ImportedHullBody {
    /// Object key under `bodies`.
    pub name: String,
    /// Mass in kilograms. The file mass when present; otherwise `density * volume`.
    pub mass_kg: f32,
    /// Center of mass in the body frame, meters.
    pub center_of_mass: [f32; 3],
    /// Density in kg/m³: `mass / volume` when the file has a mass, otherwise its `density`.
    pub density: f32,
    /// Number of hull records in the sidecar.
    pub hull_count: u32,
    /// Body volume in cubic meters (the sidecar `volume`, not the sum of hull volumes).
    pub volume_m3: f32,
    /// Equivalent-volume spheres, one per hull, at the body origin.
    pub collision: CookedCollisionSet,
    /// The same spheres as a sea-water floater.
    pub floater: Floater,
    /// `true` when the file mass replaced `density * volume` because they disagreed by more than 5 %.
    pub mass_wins: bool,
    /// Human-readable notes. A mass-wins replacement is one of them.
    pub warnings: Vec<String>,
}

/// Driftwood and pebble bodies shipped with the beach lab.
#[derive(Debug, Clone)]
pub struct BundledSidecars {
    /// One entry per driftwood piece.
    pub driftwood: Vec<ImportedHullBody>,
    /// Pebble kit. Hulls may overlap if spawned together; callers assert values and do not settle them.
    pub pebbles: Vec<ImportedHullBody>,
}

/// Measured crater flood. Volumes are cubic meters of swash water, not excavated earth.
#[derive(Debug, Clone, Copy)]
pub struct CraterFloodReport {
    /// Water volume before the dig.
    pub volume_before_m3: f64,
    /// Water volume immediately after `sync_bed` (depth preserved).
    pub volume_after_sync_m3: f64,
    /// Water volume after [`CRATER_FLOOD_STEPS`] steps.
    pub volume_after_m3: f64,
    /// `|after - before| / before` across the flood steps.
    pub rel_error: f64,
    /// `|sync - before| / before` across the bed upload.
    pub sync_rel_error: f64,
    /// Water depth in the crater cell after the flood, meters.
    pub depth_m: f32,
    /// Wetness (`0..=1`) sampled in the flooded cell after the flood.
    pub wetness: f32,
    /// Deformation generation after the commit.
    pub generation: u64,
    /// `true` when the crater cell started dry.
    pub started_dry: bool,
    /// Bed height in the flooded cell after the dig, meters.
    pub bed_height_m: f32,
}

/// One driftwood piece after the buoyancy roll check.
#[derive(Debug, Clone, Copy)]
pub struct DriftwoodRoll {
    /// Sidecar body name.
    pub name_hash: u64,
    /// File mass, kilograms.
    pub mass_kg: f32,
    /// Center of mass in the body frame, meters.
    pub center_of_mass: [f32; 3],
    /// Hull count.
    pub hull_count: u32,
    /// Fully submerged buoyant force exceeds the weight.
    pub floats: bool,
    /// Four fixed rotations along the buoyancy torque lowered the center of mass.
    pub rolled: bool,
    /// World Y of the center of mass before the rotations.
    pub com_y_before: f32,
    /// World Y of the center of mass after the rotations.
    pub com_y_after: f32,
    /// Buoyancy torque about the center of mass, N·m.
    pub torque: [f32; 3],
    /// Upward force when every hull sphere is submerged, newtons.
    pub force_y: f32,
}

impl DriftwoodRoll {
    /// Stable label so logs can name the piece without storing the string twice.
    #[must_use]
    pub fn matches_name(&self, name: &str) -> bool {
        fnv1a(name) == self.name_hash
    }
}

/// Reads every body in a physics sidecar document.
///
/// Unknown fields are ignored. The density follows `regia_asset::physics_sidecar`, over the body's
/// `volume`: with a `mass`, the density is `mass / volume` (and a `density` more than 5 % away adds a
/// warning); without one, it is the `density` field.
///
/// # Errors
///
/// [`BeachLabError::Sidecar`] when the format, a required number, or a hull volume is unusable, when
/// a body has neither `mass` nor `density`, and when either is not a positive finite number.
pub fn import_physics_sidecar(json: &str) -> Result<Vec<ImportedHullBody>, BeachLabError> {
    let root: Value = serde_json::from_str(json).map_err(|err| BeachLabError::Sidecar(err.to_string()))?;
    let obj = as_object(&root, "sidecar")?;
    let format = as_str(field(obj, "format")?, "format")?;
    if format != PHYSICS_SIDECAR_FORMAT {
        return Err(BeachLabError::Sidecar(format!(
            "format {format:?} is not tincal-physics/1"
        )));
    }
    let bodies = as_object(field(obj, "bodies")?, "bodies")?;
    if bodies.is_empty() {
        return Err(BeachLabError::Sidecar("bodies is empty".into()));
    }
    let mut out = Vec::with_capacity(bodies.len());
    for (name, body) in bodies {
        out.push(import_body(name, body)?);
    }
    Ok(out)
}

/// Loads the driftwood pieces and the pebble kit embedded in this crate.
///
/// # Errors
///
/// [`BeachLabError::Sidecar`] if a bundled file no longer parses.
pub fn load_bundled_sidecars() -> Result<BundledSidecars, BeachLabError> {
    let mut driftwood = Vec::with_capacity(DRIFTWOOD_FILES.len());
    for (_, text) in DRIFTWOOD_FILES {
        driftwood.extend(import_physics_sidecar(text)?);
    }
    let pebbles = import_physics_sidecar(PEBBLE_FILE)?;
    Ok(BundledSidecars { driftwood, pebbles })
}

/// Digs a deformation crater beside a swash strip and lets the standing water run in.
///
/// The bed upload keeps each cell's water depth, so the volume change across `sync_bed` stays
/// under [`CRATER_SYNC_REL_TOLERANCE`]. The flood itself stays under [`CRATER_FLOOD_REL_TOLERANCE`].
///
/// # Errors
///
/// A map, transaction, or swash configuration error.
pub fn crater_flood() -> Result<CraterFloodReport, BeachLabError> {
    let _span = tracing::info_span!("beach_crater_flood").entered();
    let n = 65u32;
    let span = 32.0f32;
    let mut heights = Vec::with_capacity((n * n) as usize);
    for row in 0..n {
        let z = (row as f32 / (n - 1) as f32 - 0.5) * span;
        let h = if z < -1.0 {
            -0.6
        } else if z < 1.0 {
            -0.6 + (z + 1.0) * 0.425
        } else {
            0.25
        };
        for _ in 0..n {
            heights.push(h);
        }
    }
    // The commit clamp is [offset, offset + scale]. A 0..1 m range would pin the
    // bowl at sea level, because the shelf is already below 0.
    let mut map = TerrainMap::from_heights(n, n, heights, span, 8.0, -4.0)?;
    let cfg = SwashConfig {
        origin: [0.0, 0.0],
        strip_size: [28.0, 28.0],
        cell_size: 0.5,
        sea_level: 0.0,
        rim_width: 0.0,
        rim_edges: 0,
        manning: 0.0,
        ..SwashConfig::default()
    };
    let mut sim = SwashSim::new(cfg, &map)?;
    let volume_before_m3 = sim.total_volume();
    // Same bowl the swash crater-flood test fills: centre on the dry sand, the
    // measured cell one half-metre up the beach, still inside the bowl.
    let center = [0.0f32, 1.5];
    let sample_at = [0.0f32, 2.0];
    let center_grid = sim
        .config()
        .world_to_grid(sample_at[0], sample_at[1])
        .ok_or_else(|| BeachLabError::Sidecar("flood sample is outside the swash strip".into()))?;
    let [nx, nz] = sim.grid_size();
    let ix = center_grid[0].floor() as usize;
    let iz = center_grid[1].floor() as usize;
    if ix >= nx as usize || iz >= nz as usize {
        return Err(BeachLabError::Sidecar(
            "flood sample is outside the swash grid".into(),
        ));
    }
    let center_idx = iz * nx as usize + ix;
    let started_dry = sim.state()[center_idx][0] == 0.0;

    let mut deform = TerrainDeformation::new();
    let tx = deform.begin(DeformRegion::Circle {
        center,
        radius_m: 5.0,
    })?;
    deform.submit(
        tx,
        DeformOp::Crater {
            center,
            radius_m: 3.5,
            depth_m: 1.0,
            rim_height_m: 0.0,
            falloff: FalloffProfile::Quadratic,
        },
    )?;
    deform.commit_map(tx, &mut map)?;
    let bed = deform.bed_source(&map);
    let bed_height_m = bed.bed_height(sample_at[0], sample_at[1]);
    sim.sync_bed(&bed);
    let volume_after_sync_m3 = sim.total_volume();
    let sync_rel_error = relative_error(volume_before_m3, volume_after_sync_m3);

    for _ in 0..CRATER_FLOOD_STEPS {
        sim.step(CRATER_FLOOD_DT);
    }
    let depth_m = sim.state()[center_idx][0];
    let volume_after_m3 = sim.total_volume();
    let rel_error = relative_error(volume_before_m3, volume_after_m3);
    let wetness = sim
        .wetness_mask()
        .sample_cpu(sample_at[0], sample_at[1])
        .map(|sample| sample.wetness)
        .unwrap_or(0.0);
    Ok(CraterFloodReport {
        volume_before_m3,
        volume_after_sync_m3,
        volume_after_m3,
        rel_error,
        sync_rel_error,
        depth_m,
        wetness,
        generation: deform.generation(),
        started_dry,
        bed_height_m,
    })
}

/// Whether a flood report meets the beach-lab conservation and fill checks.
#[must_use]
pub fn crater_flood_ok(report: &CraterFloodReport) -> bool {
    report.started_dry
        && report.sync_rel_error < CRATER_SYNC_REL_TOLERANCE
        && report.rel_error < CRATER_FLOOD_REL_TOLERANCE
        && report.depth_m > 0.25
        && report.wetness > 0.0
        && report.generation >= 1
}

/// Fully submerges `root_flare` and `limb_fork` and rolls each along its buoyancy torque.
///
/// Weight acts at the center of mass, so it makes no torque. Buoyancy of the origin-centered
/// spheres acts at the origin. The torque is `(-COM) × (0, F, 0)`. Four rotations of 0.08 rad
/// along that axis must lower the center of mass.
///
/// # Errors
///
/// [`BeachLabError::Sidecar`] when either piece is missing from the bundled files.
pub fn driftwood_rolls() -> Result<Vec<DriftwoodRoll>, BeachLabError> {
    let bundled = load_bundled_sidecars()?;
    let mut out = Vec::with_capacity(2);
    for key in ["root_flare", "limb_fork"] {
        let body = bundled
            .driftwood
            .iter()
            .find(|body| body.name.contains(key))
            .ok_or_else(|| BeachLabError::Sidecar(format!("missing driftwood piece {key}")))?;
        out.push(roll_body(body));
    }
    Ok(out)
}

fn roll_body(body: &ImportedHullBody) -> DriftwoodRoll {
    let surface = submerged_surface();
    let pose = FloatPose {
        position: Vec3::ZERO,
        rotation: Quat::IDENTITY,
        center_of_mass: Vec3::from_array(body.center_of_mass),
        linear_velocity: Vec3::ZERO,
        angular_velocity: Vec3::ZERO,
    };
    let forces = float_forces(&body.floater, &pose, |_x, _z| Some(surface), GRAVITY);
    let weight = body.mass_kg * GRAVITY;
    let floats = forces.force[1] > weight && body.mass_kg / BEACH_SEA_DENSITY < body.volume_m3;
    let torque = Vec3::from_array(forces.torque);
    let mut rotation = Quat::IDENTITY;
    if torque.length() > 1.0e-6 {
        let step = Quat::from_axis_angle(torque.normalize(), 0.08);
        for _ in 0..4 {
            rotation = step * rotation;
        }
    }
    let com = Vec3::from_array(body.center_of_mass);
    let com_y_before = com.y;
    let com_y_after = (rotation * com).y;
    DriftwoodRoll {
        name_hash: fnv1a(&body.name),
        mass_kg: body.mass_kg,
        center_of_mass: body.center_of_mass,
        hull_count: body.hull_count,
        floats,
        rolled: com_y_after < com_y_before - 1.0e-6,
        com_y_before,
        com_y_after,
        torque: forces.torque,
        force_y: forces.force[1],
    }
}

fn submerged_surface() -> WaterSurface {
    WaterSurface {
        height: 100.0,
        normal: [0.0, 1.0, 0.0],
        velocity: [0.0; 3],
        crest_foam: 0.0,
        rest: [0.0, 0.0],
        miss: 0.0,
        depth: None,
        shore_distance: None,
        breaking: 0.0,
        shore_foam: 0.0,
    }
}

fn relative_error(before: f64, after: f64) -> f64 {
    if before.abs() < 1.0e-12 {
        return (after - before).abs();
    }
    (after - before).abs() / before.abs()
}

fn import_body(name: &str, body: &Value) -> Result<ImportedHullBody, BeachLabError> {
    let obj = as_object(body, name)?;
    let center_of_mass = read_vec3(field(obj, "center_of_mass")?, "center_of_mass")?;
    let volume_m3 = finite_f32(field(obj, "volume")?, "volume")?;
    if volume_m3 <= 0.0 {
        return Err(BeachLabError::Sidecar(format!("{name}: volume must be positive")));
    }
    let sidecar = |error: SidecarDensityError| BeachLabError::Sidecar(format!("{name}: {error}"));
    let mass = density_field(obj, "mass").map_err(sidecar)?;
    let authored = density_field(obj, "density").map_err(sidecar)?;
    let density = resolve_density(authored, mass, f64::from(volume_m3)).map_err(sidecar)?;
    let mass_kg = mass.map_or(density.kg_m3 * volume_m3, |mass| mass as f32);
    let mut warnings = Vec::new();
    if let (true, Some(mass), Some(authored)) = (density.disagrees, mass, authored) {
        warnings.push(format!(
            "{name}: mass {mass} and density*volume {} differ by more than 5 %; mass wins",
            authored * f64::from(volume_m3)
        ));
    }
    let hulls = as_array(field(obj, "hulls")?, "hulls")?;
    if hulls.is_empty() {
        return Err(BeachLabError::Sidecar(format!("{name}: hulls is empty")));
    }
    let mut shapes = Vec::with_capacity(hulls.len());
    let mut points = Vec::with_capacity(hulls.len());
    for (index, hull) in hulls.iter().enumerate() {
        let hull_obj = as_object(hull, "hull")?;
        let hull_volume = finite_f32(field(hull_obj, "volume")?, "hull.volume")?;
        if hull_volume <= 0.0 {
            return Err(BeachLabError::Sidecar(format!(
                "{name}: hull {index} volume must be positive"
            )));
        }
        let radius = ((3.0 * f64::from(hull_volume)) / (4.0 * std::f64::consts::PI)).cbrt() as f32;
        if !radius.is_finite() || radius <= 0.0 {
            return Err(BeachLabError::Sidecar(format!(
                "{name}: hull {index} radius is not finite"
            )));
        }
        let node = match hull_obj.get("node").and_then(Value::as_str) {
            Some(node) if !node.is_empty() => node.to_string(),
            _ => format!("hull_{index}"),
        };
        shapes.push(CookedCollisionShape {
            node,
            requested: CollisionProxyKind::Sphere,
            translation: [0.0; 3],
            rotation: [0.0, 0.0, 0.0, 1.0],
            geometry: CookedCollisionGeometry::Sphere(CollisionSphere { radius }),
        });
        points.push(FloatPoint {
            offset: [0.0; 3],
            radius,
        });
    }
    if points.len() > MAX_FLOAT_POINTS {
        warnings.push(format!(
            "{name}: floater keeps the first {} of {} hull spheres",
            MAX_FLOAT_POINTS,
            points.len()
        ));
        points.truncate(MAX_FLOAT_POINTS);
    }
    let floater = Floater {
        points,
        fluid_density: BEACH_SEA_DENSITY,
        linear_drag: 0.0,
        angular_drag: 0.0,
    };
    Ok(ImportedHullBody {
        name: name.to_string(),
        mass_kg,
        center_of_mass,
        density: density.kg_m3,
        hull_count: hulls.len() as u32,
        volume_m3,
        collision: CookedCollisionSet {
            format_version: COLLISION_SET_FORMAT_VERSION,
            shapes,
        },
        floater,
        mass_wins: density.disagrees,
        warnings,
    })
}

fn field<'a>(obj: &'a Map<String, Value>, key: &str) -> Result<&'a Value, BeachLabError> {
    obj.get(key)
        .ok_or_else(|| BeachLabError::Sidecar(format!("missing {key}")))
}

fn as_object<'a>(value: &'a Value, what: &str) -> Result<&'a Map<String, Value>, BeachLabError> {
    value
        .as_object()
        .ok_or_else(|| BeachLabError::Sidecar(format!("{what} must be an object")))
}

fn as_array<'a>(value: &'a Value, what: &str) -> Result<&'a Vec<Value>, BeachLabError> {
    value
        .as_array()
        .ok_or_else(|| BeachLabError::Sidecar(format!("{what} must be an array")))
}

fn as_str<'a>(value: &'a Value, what: &str) -> Result<&'a str, BeachLabError> {
    value
        .as_str()
        .ok_or_else(|| BeachLabError::Sidecar(format!("{what} must be a string")))
}

fn finite_f32(value: &Value, what: &str) -> Result<f32, BeachLabError> {
    let number = value
        .as_f64()
        .ok_or_else(|| BeachLabError::Sidecar(format!("{what} must be a number")))?;
    let out = number as f32;
    if !out.is_finite() {
        return Err(BeachLabError::Sidecar(format!("{what} must be finite")));
    }
    Ok(out)
}

fn read_vec3(value: &Value, what: &str) -> Result<[f32; 3], BeachLabError> {
    let items = as_array(value, what)?;
    if items.len() != 3 {
        return Err(BeachLabError::Sidecar(format!("{what} must have 3 numbers")));
    }
    Ok([
        finite_f32(&items[0], what)?,
        finite_f32(&items[1], what)?,
        finite_f32(&items[2], what)?,
    ])
}

fn fnv1a(text: &str) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    for byte in text.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]
    use super::*;

    #[test]
    fn bundled_sidecars_match_mass_com_and_hull_count() {
        let bundled = load_bundled_sidecars().expect("sidecars");
        assert_eq!(bundled.driftwood.len(), 6);
        assert_eq!(bundled.pebbles.len(), 12);
        for (key, plan) in DRIFTWOOD_PLAN_MASS_KG {
            let body = bundled
                .driftwood
                .iter()
                .find(|body| body.name.contains(key))
                .unwrap_or_else(|| panic!("missing {key}"));
            let rel = (body.mass_kg - plan).abs() / plan;
            assert!(rel < 0.02, "{key} mass {} vs plan {plan}", body.mass_kg);
            assert!(!body.mass_wins, "{key} mass and density agree");
            assert!(body.warnings.is_empty(), "{key} warnings {:?}", body.warnings);
            assert_eq!(body.floater.fluid_density, BEACH_SEA_DENSITY);
            assert_eq!(body.collision.format_version, COLLISION_SET_FORMAT_VERSION);
            assert_eq!(body.collision.shapes.len(), body.hull_count as usize);
            assert!(body.center_of_mass.iter().all(|c| c.is_finite()));
            body.floater
                .validate()
                .unwrap_or_else(|err| panic!("{key}: {err}"));
        }
        let root = bundled
            .driftwood
            .iter()
            .find(|body| body.name.contains("root_flare"))
            .expect("root");
        assert_eq!(root.hull_count, 2);
        assert!((root.center_of_mass[0] + 0.305_929_54).abs() < 1.0e-5);
        let fork = bundled
            .driftwood
            .iter()
            .find(|body| body.name.contains("limb_fork"))
            .expect("fork");
        assert_eq!(fork.hull_count, 4);
        assert!((fork.mass_kg - 9.278_992).abs() < 1.0e-4);
        let pebble = bundled
            .pebbles
            .iter()
            .find(|body| body.name == "beach_pebbles_0")
            .expect("pebble 0");
        assert_eq!(pebble.hull_count, 1);
        assert!((pebble.density - 2650.0).abs() < 1.0e-3);
        assert!((pebble.mass_kg - 0.006_803_561).abs() < 1.0e-6);
        assert!(pebble.center_of_mass.iter().all(|c| c.is_finite()));
    }

    #[test]
    fn mass_wins_when_density_disagrees_and_unknown_fields_are_kept() {
        let json = r#"{
            "format": "tincal-physics/1",
            "vendor_tag": "lab",
            "bodies": {
                "odd": {
                    "center_of_mass": [0.1, 0.2, 0.0],
                    "density": 500.0,
                    "mass": 2.0,
                    "volume": 0.001,
                    "note": "ignored",
                    "hulls": [{ "node": "h", "volume": 0.001, "triangles": 4 }]
                }
            }
        }"#;
        let bodies = import_physics_sidecar(json).expect("import");
        assert_eq!(bodies.len(), 1);
        assert!(bodies[0].mass_wins);
        assert!((bodies[0].mass_kg - 2.0).abs() < 1.0e-6);
        assert!((bodies[0].density - 2000.0).abs() < 1.0e-3);
        assert_eq!(bodies[0].warnings.len(), 1);
        assert_eq!(bodies[0].hull_count, 1);
    }

    #[test]
    fn deform_edit_bounds_follow_the_commit() {
        let mut map = TerrainMap::from_heights(8, 8, vec![1.0; 64], 16.0, 1.0, 0.0).expect("map");
        let mut deform = TerrainDeformation::new();
        assert!(!deform.edit_intersects_swash([-2.0, -2.0, 2.0, 2.0]));
        let tx = deform.begin(DeformRegion::Full).expect("begin");
        deform
            .submit(
                tx,
                DeformOp::Dig {
                    center: [0.0, 0.0],
                    radius_m: 4.0,
                    depth_m: 0.4,
                    falloff: FalloffProfile::Flat,
                },
            )
            .expect("submit");
        // Samples on this 8×8, 16 m map sit about 2.3 m apart, so the disc has to
        // reach the four around the origin or the dirty rect stays empty.
        let commit = deform.commit_map(tx, &mut map).expect("commit");
        assert!(commit.samples_changed > 0);
        assert!(deform.generation() >= 1);
        assert!(deform.edit_intersects_swash([-8.0, -8.0, 8.0, 8.0]));
        assert!(!deform.edit_intersects_swash([20.0, 20.0, 24.0, 24.0]));
        let bed = deform.bed_source(&map);
        assert!(bed.bed_height(0.0, 0.0) < 0.9);
        assert_eq!(bed.bed_revision(), deform.generation());
    }
}
