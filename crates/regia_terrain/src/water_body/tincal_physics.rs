// SPDX-License-Identifier: MPL-2.0
//! Density sidecar import (ADR-16500): mass and density beside a collision set.
//!
//! A collision set (format v1) stores geometry only. This importer does not write one and does
//! not bump that format. The mapping is:
//!
//! - each hull whose `node` starts with `collision_` is a convex proxy; the vertices are the
//!   glTF node of the same name, not this sidecar
//! - `shape_density` is the density a `regia_phys_core` `ShapeDef` would store (this crate does
//!   not depend on that type)
//! - `motion: dynamic` sets `asleep_at_spawn`
//! - when hull volumes are present and positive, the collider volume is their sum; the body
//!   `volume` (the render mesh) is recorded and is not used for the density
//!
//! Mass given: `shape_density = mass / collider volume`. Density only: `shape_density` is that
//! density. Both given and more than 5 % apart (`|mass − density * volume| / max(mass, density *
//! volume) > 0.05`): a warning, and the mass still wins. Mass also wins when they agree. Unknown
//! object fields are ignored.

use serde_json::Value;

use super::float::SEA_WATER_DENSITY;

/// Relative gap above which mass and density are reported as disagreeing.
pub const MASS_DENSITY_GAP: f64 = 0.05;

/// Warning code when mass and `density * collider volume` differ by more than [`MASS_DENSITY_GAP`].
pub const WARN_MASS_DENSITY: &str = "tincal_mass_density_disagree";

/// Why [`import_str`] refused a document.
#[derive(Debug, Clone, PartialEq)]
pub enum TincalError {
    /// The text is not a JSON object, or `format` is not the sidecar format.
    Format(String),
    /// A body is missing a required field or has a field of the wrong kind.
    Body {
        /// Body name from the sidecar.
        name: String,
        /// What was wrong with the body.
        detail: String,
    },
    /// Mass is set and the collider volume is not a positive finite number.
    Volume {
        /// Body name from the sidecar.
        name: String,
    },
    /// Density or mass is present and not a positive finite number, or neither is present.
    Density {
        /// Body name from the sidecar.
        name: String,
    },
}

impl std::fmt::Display for TincalError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Format(detail) => write!(f, "tincal-physics format: {detail}"),
            Self::Body { name, detail } => write!(f, "body {name}: {detail}"),
            Self::Volume { name } => write!(f, "body {name}: collider volume is not positive"),
            Self::Density { name } => write!(f, "body {name}: density or mass is not usable"),
        }
    }
}

impl std::error::Error for TincalError {}

/// One warning on a body. `code` is [`WARN_MASS_DENSITY`] for a mass/density gap.
#[derive(Debug, Clone, PartialEq)]
pub struct ImportWarning {
    /// Body name.
    pub body: String,
    /// Stable code (`tincal_mass_density_disagree`).
    pub code: &'static str,
    /// What disagreed.
    pub message: String,
}

/// One convex proxy named by a hull entry.
#[derive(Debug, Clone, PartialEq)]
pub struct ImportedHull {
    /// glTF node name.
    pub node: String,
    /// Triangle count from the sidecar (`0` when the field is absent).
    pub triangles: u32,
    /// Vertex count from the sidecar (`0` when the field is absent).
    pub vertices: u32,
    /// Hull volume (m³). Not positive volumes are omitted from the collider sum.
    pub volume: f64,
    /// `convex` when `node` starts with `collision_`.
    pub proxy: &'static str,
}

/// One imported body and the density a shape definition would store.
#[derive(Debug, Clone, PartialEq)]
pub struct ImportedBody {
    /// Object key.
    pub name: String,
    /// Authored mass (kg), when the sidecar has one.
    pub mass: Option<f64>,
    /// Authored density (kg/m³), when the sidecar has one.
    pub authored_density: Option<f64>,
    /// Density for the shape (kg/m³): mass over collider volume when mass is set, otherwise
    /// the authored density.
    pub shape_density: f32,
    /// Sum of positive hull volumes (m³).
    pub collider_volume: f64,
    /// Body `volume` (m³), the render mesh when `volume_source` is `mesh`.
    pub mesh_volume: Option<f64>,
    /// Center of mass in the body's frame (m). Missing values are the origin.
    pub center_of_mass: [f64; 3],
    /// `motion` string, empty when absent.
    pub motion: String,
    /// `true` when `motion` is `dynamic`.
    pub asleep_at_spawn: bool,
    /// `mass_source` when present.
    pub mass_source: Option<String>,
    /// `material` when present.
    pub material: Option<String>,
    /// Hull proxies.
    pub hulls: Vec<ImportedHull>,
    /// Warnings for this body.
    pub warnings: Vec<ImportWarning>,
}

/// A parsed density sidecar. Bodies are sorted by name.
#[derive(Debug, Clone, PartialEq)]
pub struct ImportedPhysics {
    /// Bodies.
    pub bodies: Vec<ImportedBody>,
    /// Every body's warnings, in body order.
    pub warnings: Vec<ImportWarning>,
}

/// Parses a density sidecar.
pub fn import_str(text: &str) -> Result<ImportedPhysics, TincalError> {
    let value: Value =
        serde_json::from_str(text).map_err(|err| TincalError::Format(format!("json: {err}")))?;
    import_value(&value)
}

/// Parses a JSON value already decoded as a document.
pub fn import_value(value: &Value) -> Result<ImportedPhysics, TincalError> {
    let Some(root) = value.as_object() else {
        return Err(TincalError::Format("document is not an object".into()));
    };
    match root.get("format").and_then(Value::as_str) {
        Some("tincal-physics/1") => {}
        Some(other) => {
            return Err(TincalError::Format(format!("format is {other}")));
        }
        None => return Err(TincalError::Format("format is missing".into())),
    }
    let Some(bodies) = root.get("bodies").and_then(Value::as_object) else {
        return Err(TincalError::Body {
            name: String::new(),
            detail: "bodies is not an object".into(),
        });
    };
    let mut names: Vec<&String> = bodies.keys().collect();
    names.sort();
    let mut imported = Vec::with_capacity(names.len());
    for name in names {
        let body = &bodies[name];
        imported.push(import_body(name, body)?);
    }
    let warnings = imported.iter().flat_map(|body| body.warnings.clone()).collect();
    Ok(ImportedPhysics {
        bodies: imported,
        warnings,
    })
}

fn import_body(name: &str, value: &Value) -> Result<ImportedBody, TincalError> {
    let Some(body) = value.as_object() else {
        return Err(TincalError::Body {
            name: name.into(),
            detail: "body is not an object".into(),
        });
    };
    let mass = optional_positive(body.get("mass"), name, "mass")?;
    let authored_density = optional_positive(body.get("density"), name, "density")?;
    let mesh_volume = optional_finite(body.get("volume"), name, "volume")?;
    let center_of_mass = match body.get("center_of_mass") {
        None | Some(Value::Null) => [0.0; 3],
        Some(value) => read_vec3(value, name, "center_of_mass")?,
    };
    let motion = match body.get("motion") {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(text)) => text.clone(),
        Some(_) => {
            return Err(TincalError::Body {
                name: name.into(),
                detail: "motion is not a string".into(),
            });
        }
    };
    let mass_source = optional_string(body.get("mass_source"));
    let material = optional_string(body.get("material"));
    let hulls_value = body.get("hulls").unwrap_or(&Value::Null);
    let hulls = import_hulls(name, hulls_value)?;
    let collider_volume: f64 = hulls
        .iter()
        .filter(|h| h.volume > 0.0 && h.volume.is_finite())
        .map(|h| h.volume)
        .sum();
    if mass.is_none() && authored_density.is_none() {
        return Err(TincalError::Density { name: name.into() });
    }
    let shape_density = if let Some(mass) = mass {
        if !(collider_volume.is_finite() && collider_volume > 0.0) {
            return Err(TincalError::Volume { name: name.into() });
        }
        let density = mass / collider_volume;
        let as_f32 = density as f32;
        if !as_f32.is_finite() || as_f32 <= 0.0 {
            return Err(TincalError::Density { name: name.into() });
        }
        as_f32
    } else {
        let density = authored_density.unwrap_or(0.0);
        let as_f32 = density as f32;
        if !as_f32.is_finite() || as_f32 <= 0.0 {
            return Err(TincalError::Density { name: name.into() });
        }
        as_f32
    };
    let mut warnings = Vec::new();
    if let (Some(mass), Some(density)) = (mass, authored_density)
        && collider_volume > 0.0
    {
        let predicted = density * collider_volume;
        let gap = (mass - predicted).abs() / mass.max(predicted);
        if gap > MASS_DENSITY_GAP {
            warnings.push(ImportWarning {
                body: name.into(),
                code: WARN_MASS_DENSITY,
                message: format!(
                    "mass {mass} and density {density} differ by {gap:.3} of the larger; mass wins"
                ),
            });
        }
    }
    Ok(ImportedBody {
        name: name.into(),
        mass,
        authored_density,
        shape_density,
        collider_volume,
        mesh_volume,
        center_of_mass,
        asleep_at_spawn: motion == "dynamic",
        motion,
        mass_source,
        material,
        hulls,
        warnings,
    })
}

fn import_hulls(name: &str, value: &Value) -> Result<Vec<ImportedHull>, TincalError> {
    if value.is_null() {
        return Ok(Vec::new());
    }
    let Some(list) = value.as_array() else {
        return Err(TincalError::Body {
            name: name.into(),
            detail: "hulls is not an array".into(),
        });
    };
    let mut hulls = Vec::with_capacity(list.len());
    for (index, entry) in list.iter().enumerate() {
        let Some(obj) = entry.as_object() else {
            return Err(TincalError::Body {
                name: name.into(),
                detail: format!("hull {index} is not an object"),
            });
        };
        let Some(node) = obj.get("node").and_then(Value::as_str) else {
            return Err(TincalError::Body {
                name: name.into(),
                detail: format!("hull {index} has no node"),
            });
        };
        let volume = match obj.get("volume") {
            None | Some(Value::Null) => 0.0,
            Some(value) => optional_finite(Some(value), name, "hull volume")?.unwrap_or(0.0),
        };
        hulls.push(ImportedHull {
            node: node.to_string(),
            triangles: optional_u32(obj.get("triangles")),
            vertices: optional_u32(obj.get("vertices")),
            volume,
            proxy: if node.starts_with("collision_") {
                "convex"
            } else {
                "other"
            },
        });
    }
    Ok(hulls)
}

fn optional_positive(value: Option<&Value>, name: &str, field: &str) -> Result<Option<f64>, TincalError> {
    match value {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Number(number)) => match number.as_f64() {
            Some(n) if n.is_finite() && n > 0.0 => Ok(Some(n)),
            _ => Err(TincalError::Density { name: name.into() }),
        },
        Some(_) => Err(TincalError::Body {
            name: name.into(),
            detail: format!("{field} is not a number"),
        }),
    }
}

fn optional_finite(value: Option<&Value>, name: &str, field: &str) -> Result<Option<f64>, TincalError> {
    match value {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Number(number)) => number
            .as_f64()
            .filter(|n| n.is_finite())
            .map(Some)
            .ok_or_else(|| TincalError::Body {
                name: name.into(),
                detail: format!("{field} is not finite"),
            }),
        Some(_) => Err(TincalError::Body {
            name: name.into(),
            detail: format!("{field} is not a number"),
        }),
    }
}

fn optional_string(value: Option<&Value>) -> Option<String> {
    value.and_then(Value::as_str).map(str::to_string)
}

fn optional_u32(value: Option<&Value>) -> u32 {
    value
        .and_then(Value::as_u64)
        .and_then(|n| u32::try_from(n).ok())
        .unwrap_or(0)
}

fn read_vec3(value: &Value, name: &str, field: &str) -> Result<[f64; 3], TincalError> {
    let Some(list) = value.as_array() else {
        return Err(TincalError::Body {
            name: name.into(),
            detail: format!("{field} is not an array"),
        });
    };
    if list.len() != 3 {
        return Err(TincalError::Body {
            name: name.into(),
            detail: format!("{field} needs 3 numbers"),
        });
    }
    let mut out = [0.0; 3];
    for (slot, item) in out.iter_mut().zip(list) {
        let Some(number) = item.as_f64().filter(|n| n.is_finite()) else {
            return Err(TincalError::Body {
                name: name.into(),
                detail: format!("{field} has a non-finite component"),
            });
        };
        *slot = number;
    }
    Ok(out)
}

/// `true` when `density` is below sea water, so a body of that density floats.
#[must_use]
pub fn floats_in_sea(density: f32) -> bool {
    density.is_finite() && density > 0.0 && density < SEA_WATER_DENSITY
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::water_body::GRAVITY;
    use crate::water_body::hull_water::{
        HullFloatBody, HullFloatState, HullMesh, HullWaterPlane, box_equilibrium_y, hull_float_step,
        hull_float_steps, rotated_offset_y, solid_box_inv_inertia,
    };

    fn load(text: &str) -> ImportedPhysics {
        import_str(text).expect("sidecar")
    }

    fn only(doc: ImportedPhysics) -> ImportedBody {
        assert_eq!(doc.bodies.len(), 1);
        doc.bodies.into_iter().next().expect("one body")
    }

    fn assert_stated_mass(body: &ImportedBody, stated: f64) {
        let mass = body.mass.expect("mass");
        assert!(
            (mass - stated).abs() < 0.05,
            "{} mass {mass} is not near {stated}",
            body.name
        );
    }

    #[test]
    fn cobble_and_boulder_take_mass_without_a_warning() {
        let cobble = only(load(include_str!(
            "../../tests/data/tincal/cobble_a.physics.json"
        )));
        assert_eq!(cobble.name, "cobble_a");
        assert_stated_mass(&cobble, 1.2963935238985274);
        let cobble_mass = cobble.mass.expect("cobble mass");
        assert!((cobble_mass - 1.2963935238985274).abs() < 1.0e-9);
        assert_eq!(cobble.authored_density, Some(2650.0));
        assert!(cobble.warnings.is_empty(), "{:?}", cobble.warnings);
        let from_mass = (cobble_mass / cobble.collider_volume) as f32;
        assert_eq!(cobble.shape_density.to_bits(), from_mass.to_bits());
        assert!(cobble.shape_density > 2100.0);
        assert!(cobble.asleep_at_spawn);
        assert_eq!(cobble.hulls[0].proxy, "convex");
        assert!(cobble.mesh_volume.expect("mesh volume") > cobble.collider_volume);

        let boulder = only(load(include_str!(
            "../../tests/data/tincal/boulder_b.physics.json"
        )));
        assert_eq!(boulder.name, "boulder_b");
        assert!(boulder.warnings.is_empty(), "{:?}", boulder.warnings);
        assert!(boulder.shape_density > 2100.0);
        assert!((boulder.mass.expect("boulder mass") - 12142.588131010303).abs() < 1.0e-4);
    }

    #[test]
    fn driftwood_masses_match_and_warn_because_the_hull_volume_is_not_the_mesh() {
        let cases: &[(&str, &str, f64)] = &[
            (
                "branch_a",
                include_str!("../../tests/data/tincal/driftwood_branch_a_s1.physics.json"),
                0.32,
            ),
            (
                "branch_b",
                include_str!("../../tests/data/tincal/driftwood_branch_b_s1.physics.json"),
                1.11,
            ),
            (
                "limb_stub",
                include_str!("../../tests/data/tincal/driftwood_limb_stub_s1.physics.json"),
                3.54,
            ),
            (
                "limb_fork",
                include_str!("../../tests/data/tincal/driftwood_limb_fork_s1.physics.json"),
                9.28,
            ),
            (
                "root_flare",
                include_str!("../../tests/data/tincal/driftwood_root_flare_s1.physics.json"),
                34.05,
            ),
            (
                "log_short",
                include_str!("../../tests/data/tincal/driftwood_log_short_s1.physics.json"),
                66.6,
            ),
        ];
        for (label, text, stated) in cases {
            let body = only(load(text));
            assert!(body.name.contains(label), "{}", body.name);
            assert_stated_mass(&body, *stated);
            let raw: serde_json::Value = serde_json::from_str(text).expect("json");
            let json_mass = raw["bodies"]
                .as_object()
                .and_then(|map| map.values().next())
                .and_then(|body| body.get("mass"))
                .and_then(serde_json::Value::as_f64)
                .expect("mass");
            assert_eq!(body.mass.expect("mass").to_bits(), json_mass.to_bits());
            assert_eq!(body.authored_density, Some(500.0));
            assert!(
                body.warnings.iter().any(|w| w.code == WARN_MASS_DENSITY),
                "{label} {:?}",
                body.warnings
            );
            assert!(
                floats_in_sea(body.shape_density),
                "{label} density {}",
                body.shape_density
            );
            assert_eq!(body.mass_source.as_deref(), Some("density"));
        }
    }

    #[test]
    fn beach_pebbles_are_read_and_not_settled() {
        let doc = load(include_str!("../../tests/data/tincal/beach_pebbles.physics.json"));
        assert_eq!(doc.bodies.len(), 12);
        for body in &doc.bodies {
            let mass = body.mass.expect("pebble mass");
            assert_eq!(body.authored_density, Some(2650.0));
            assert!(mass > 0.0);
            assert!(
                body.shape_density > 2100.0,
                "{} {}",
                body.name,
                body.shape_density
            );
            assert!(!floats_in_sea(body.shape_density));
            let predicted = 2650.0 * body.collider_volume;
            let gap = (mass - predicted).abs() / mass.max(predicted);
            let warned = body.warnings.iter().any(|w| w.code == WARN_MASS_DENSITY);
            assert_eq!(warned, gap > MASS_DENSITY_GAP, "{} gap {gap}", body.name);
        }
        // The kit's hulls overlap at spawn. This test does not call `hull_float_step` on it.
        let _ = SEA_WATER_DENSITY;
    }

    #[test]
    fn a_hollow_shell_keeps_its_mass_over_the_material_density() {
        let body = only(load(include_str!(
            "../../tests/data/tincal/hollow_shell.physics.json"
        )));
        assert_eq!(body.material.as_deref(), Some("shell"));
        assert_eq!(body.mass_source.as_deref(), Some("hollow"));
        assert_eq!(body.authored_density, Some(2700.0));
        assert!((body.mass.expect("shell mass") - 0.18).abs() < 1.0e-12);
        assert!((body.collider_volume - 0.0004).abs() < 1.0e-15);
        assert!((f64::from(body.shape_density) - 450.0).abs() < 1.0e-3);
        assert!(body.warnings.iter().any(|w| w.code == WARN_MASS_DENSITY));
        assert!(floats_in_sea(body.shape_density));
        assert_eq!(body.hulls[0].proxy, "convex");
        let solid = 2700.0_f32;
        assert!(!floats_in_sea(solid));
    }

    #[test]
    fn unknown_fields_are_accepted_and_density_alone_is_the_shape_density() {
        let text = r#"{
            "format": "tincal-physics/1",
            "notes_unknown": {"keep": true},
            "bodies": {
                "pebble": {
                    "density": 2650.0,
                    "future_proxy": "ignored",
                    "hulls": [{
                        "node": "collision_pebble",
                        "volume": 0.001,
                        "scatter_count_per_m2": 4,
                        "surface": "wet"
                    }]
                }
            }
        }"#;
        let body = only(load(text));
        assert!(body.mass.is_none());
        assert_eq!(body.shape_density.to_bits(), 2650.0_f32.to_bits());
        assert!(body.warnings.is_empty());
    }

    #[test]
    fn a_bad_format_and_a_mass_without_volume_are_errors() {
        assert!(matches!(
            import_str(r#"{"format":"other","bodies":{}}"#),
            Err(TincalError::Format(_))
        ));
        let err = import_str(
            r#"{"format":"tincal-physics/1","bodies":{"a":{"mass":1.0,"hulls":[{"node":"collision_a"}]}}}"#,
        );
        assert!(matches!(err, Err(TincalError::Volume { .. })), "{err:?}");
    }

    fn sea_body(mass: f32, inv: [f32; 3], com: [f32; 3]) -> HullFloatBody {
        HullFloatBody {
            fluid_density: SEA_WATER_DENSITY,
            mass,
            inv_inertia: inv,
            center_of_mass: com,
            gravity: GRAVITY,
        }
    }

    fn sea_box(half: [f32; 3], density: f32, com: [f32; 3], y0: f32, steps: u32) -> HullFloatState {
        let hull = HullMesh::box_centered(half).expect("box");
        let mass = density * hull.volume();
        let inv = solid_box_inv_inertia(half, mass, com);
        hull_float_steps(
            std::slice::from_ref(&hull),
            HullFloatState::at([0.0, y0, 0.0]),
            &HullWaterPlane::flat(0.0),
            &sea_body(mass, inv, com),
            1.0 / 60.0,
            steps,
        )
    }

    fn body_named<'a>(doc: &'a ImportedPhysics, needle: &str) -> &'a ImportedBody {
        doc.bodies
            .iter()
            .find(|body| body.name.contains(needle))
            .expect(needle)
    }

    #[test]
    fn driftwood_floats_rocks_and_a_pebble_sink_and_the_shell_matches_its_mass() {
        let branch = only(load(include_str!(
            "../../tests/data/tincal/driftwood_branch_a_s1.physics.json"
        )));
        let log = only(load(include_str!(
            "../../tests/data/tincal/driftwood_log_short_s1.physics.json"
        )));
        for (label, density, hy) in [
            ("branch_a", branch.shape_density, 0.08_f32),
            ("log_short", log.shape_density, 0.2),
        ] {
            let eq = box_equilibrium_y(hy, density, SEA_WATER_DENSITY);
            let end = sea_box([0.25, hy, 0.1], density, [0.0; 3], eq + 0.05, 900);
            assert!(
                (end.position[1] - eq).abs() < 0.1,
                "{label} y {} eq {eq} dens {density}",
                end.position[1]
            );
            assert!(end.linear_velocity[1].abs() < 0.4, "{label} {end:?}");
        }
        let cobble = only(load(include_str!(
            "../../tests/data/tincal/cobble_a.physics.json"
        )));
        let boulder = only(load(include_str!(
            "../../tests/data/tincal/boulder_b.physics.json"
        )));
        let pebbles = load(include_str!("../../tests/data/tincal/beach_pebbles.physics.json"));
        let pebble = body_named(&pebbles, "beach_pebbles_0");
        for (label, density) in [
            ("cobble", cobble.shape_density),
            ("boulder", boulder.shape_density),
            ("pebble", pebble.shape_density),
        ] {
            let end = sea_box([0.15, 0.08, 0.08], density, [0.0; 3], 0.2, 180);
            assert!(end.position[1] < -1.0, "{label} {end:?}");
            assert!(end.linear_velocity[1] < 0.0, "{label} {end:?}");
        }
        let shell = only(load(include_str!(
            "../../tests/data/tincal/hollow_shell.physics.json"
        )));
        let hy = 0.05_f32;
        let eq = box_equilibrium_y(hy, shell.shape_density, SEA_WATER_DENSITY);
        let floated = sea_box([0.08, hy, 0.06], shell.shape_density, [0.0; 3], eq, 600);
        assert!(
            (floated.position[1] - eq).abs() < 0.04,
            "shell used density {} y {} eq {eq}",
            shell.shape_density,
            floated.position[1]
        );
        let solid = sea_box([0.08, hy, 0.06], 2700.0, [0.0; 3], 0.05, 180);
        assert!(solid.position[1] < -0.5, "a solid 2700 shell sinks: {solid:?}");
    }

    #[test]
    fn root_flare_and_limb_fork_roll_toward_the_offset_center_of_mass() {
        for (file, needle) in [
            (
                include_str!("../../tests/data/tincal/driftwood_root_flare_s1.physics.json"),
                "root_flare",
            ),
            (
                include_str!("../../tests/data/tincal/driftwood_limb_fork_s1.physics.json"),
                "limb_fork",
            ),
        ] {
            let body = only(load(file));
            assert!(body.name.contains(needle));
            let com = body.center_of_mass.map(|c| c as f32);
            let half = [com[0].abs() + 0.05, com[1].abs() + 0.05, com[2].abs() + 0.05];
            let hull = HullMesh::box_centered(half).expect("box");
            let mass = body.shape_density * hull.volume();
            let inv = solid_box_inv_inertia(half, mass, com);
            let y0 = box_equilibrium_y(half[1], body.shape_density, SEA_WATER_DENSITY);
            let mut state = HullFloatState::at([0.0, y0, 0.0]);
            let start_y = rotated_offset_y(state.rotation, com);
            assert!(start_y > 0.0, "{needle} starts with the com above the origin");
            let mut lowest = start_y;
            let mut settled = false;
            for _ in 0..8_000 {
                state = hull_float_step(
                    std::slice::from_ref(&hull),
                    state,
                    &HullWaterPlane::flat(0.0),
                    &sea_body(mass, inv, com),
                    1.0 / 60.0,
                );
                let cy = rotated_offset_y(state.rotation, com);
                lowest = lowest.min(cy);
                if cy < -0.02 {
                    settled = true;
                    break;
                }
            }
            assert!(
                settled,
                "{needle} com world y never went below the origin (lowest {lowest}, final {:?})",
                state.position
            );
        }
    }
}
