// SPDX-License-Identifier: MPL-2.0
//! The physics sidecar density field: one rule for a body's density, used by every reader.
//!
//! A `<model>.physics.json` file beside a glTF states the mass and density of the bodies whose
//! collision proxies the glTF holds. `regia_physics` reads it for `AuthoredCollision`, and
//! `regia_terrain` reads the same fields for the beach lab and for `physics.tincal_import`. All of
//! them take the density from [`resolve_density`], so one file gives one answer.
//!
//! The rule, with `density` in kg/m³, `mass` in kg and the volume in m³:
//!
//! | `mass` | `density` | Result |
//! |---|---|---|
//! | given | absent | `mass / volume` |
//! | given | given, at most 5 % apart | `mass / volume` |
//! | given | given, more than 5 % apart | `mass / volume`, and [`SidecarDensity::disagrees`] is set |
//! | absent | given | `density` |
//! | absent | absent | [`SidecarDensityError::Missing`] |
//!
//! A JSON `null` counts as absent. A zero, negative or non-finite `mass` or `density` is
//! [`SidecarDensityError::NotPositive`] even when the other field is usable.

use std::path::{Component, Path};

use serde_json::{Map, Value};

/// File name ending of a physics sidecar, in place of the model's extension.
pub const PHYSICS_SIDECAR_SUFFIX: &str = ".physics.json";

/// Value of the sidecar's `format` field.
pub const PHYSICS_SIDECAR_FORMAT: &str = "tincal-physics/1";

/// Share of the larger value by which `mass` and `density * volume` may differ before
/// [`SidecarDensity::disagrees`] is set.
pub const SIDECAR_DENSITY_GAP: f64 = 0.05;

/// Why a body's density could not be read.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum SidecarDensityError {
    /// Neither `density` nor `mass` is present.
    #[error("neither density nor mass is present")]
    Missing,
    /// The field is zero, negative, not finite, or outside what an `f32` holds.
    #[error("{0} is not a positive finite number")]
    NotPositive(&'static str),
    /// The field is present and is not a JSON number.
    #[error("{0} is not a number")]
    NotANumber(&'static str),
    /// `mass` is given and the volume to divide it by is not positive and finite.
    #[error("the volume is not positive, so mass gives no density")]
    Volume,
}

impl SidecarDensityError {
    /// Stable lowercase code.
    #[must_use]
    pub fn code(&self) -> &'static str {
        match self {
            Self::Missing => "physics_sidecar_density_missing",
            Self::NotPositive(_) => "physics_sidecar_density_not_positive",
            Self::NotANumber(_) => "physics_sidecar_density_not_a_number",
            Self::Volume => "physics_sidecar_volume",
        }
    }
}

/// A body's density after the rule of this module.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SidecarDensity {
    /// Density (kg/m³), positive and finite.
    pub kg_m3: f32,
    /// `|mass - density * volume|` over the larger of the two. Zero unless both fields are given.
    pub gap: f64,
    /// Both fields are given and `gap` is above [`SIDECAR_DENSITY_GAP`].
    pub disagrees: bool,
}

/// The density of a body from its two optional sidecar fields and the volume it displaces.
///
/// `volume` is read only when `mass` is given.
///
/// # Errors
/// See the table in the module documentation.
///
/// # Example
///
/// ```
/// use regia_asset::physics_sidecar::{SidecarDensityError, resolve_density};
///
/// assert_eq!(resolve_density(Some(400.0), None, 0.5).unwrap().kg_m3, 400.0);
/// // Mass wins, and the disagreement is reported.
/// let heavy = resolve_density(Some(400.0), Some(450.0), 0.5).unwrap();
/// assert_eq!((heavy.kg_m3, heavy.disagrees), (900.0, true));
/// assert_eq!(
///     resolve_density(Some(0.0), Some(450.0), 0.5),
///     Err(SidecarDensityError::NotPositive("density"))
/// );
/// ```
pub fn resolve_density(
    density: Option<f64>,
    mass: Option<f64>,
    volume: f64,
) -> Result<SidecarDensity, SidecarDensityError> {
    let usable = |value: Option<f64>, name: &'static str| match value {
        Some(v) if !(v.is_finite() && v > 0.0) => Err(SidecarDensityError::NotPositive(name)),
        other => Ok(other),
    };
    let mass = usable(mass, "mass")?;
    let density = usable(density, "density")?;
    let (value, source, gap) = match (mass, density) {
        (None, None) => return Err(SidecarDensityError::Missing),
        (None, Some(density)) => (density, "density", 0.0),
        (Some(mass), density) => {
            if !(volume.is_finite() && volume > 0.0) {
                return Err(SidecarDensityError::Volume);
            }
            let gap = density.map_or(0.0, |density| {
                let predicted = density * volume;
                (mass - predicted).abs() / mass.max(predicted)
            });
            (mass / volume, "mass", gap)
        }
    };
    let kg_m3 = value as f32;
    if !(kg_m3.is_finite() && kg_m3 > 0.0) {
        return Err(SidecarDensityError::NotPositive(source));
    }
    Ok(SidecarDensity {
        kg_m3,
        gap,
        disagrees: gap > SIDECAR_DENSITY_GAP,
    })
}

/// Reads one optional number of a sidecar body: `None` when it is absent or `null`.
///
/// # Errors
/// [`SidecarDensityError::NotANumber`] for any other JSON type. The value's range is checked by
/// [`resolve_density`].
pub fn density_field(
    body: &Map<String, Value>,
    name: &'static str,
) -> Result<Option<f64>, SidecarDensityError> {
    match body.get(name) {
        None | Some(Value::Null) => Ok(None),
        Some(value) => value
            .as_f64()
            .map(Some)
            .ok_or(SidecarDensityError::NotANumber(name)),
    }
}

/// Why a sidecar file gave no density for a model.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum PhysicsSidecarError {
    /// The file exists and could not be read.
    #[error("{0}")]
    Read(String),
    /// The text is not JSON, or `format` or `bodies` is not what this reader takes.
    #[error("{0}")]
    Format(String),
    /// The file holds several bodies and none is named after the model.
    #[error("{0}")]
    Body(String),
    /// The body's density could not be read.
    #[error("{body}: {error}")]
    Density {
        /// Body name in the sidecar.
        body: String,
        /// What was wrong.
        error: SidecarDensityError,
    },
}

impl PhysicsSidecarError {
    /// Stable lowercase code.
    #[must_use]
    pub fn code(&self) -> &'static str {
        match self {
            Self::Read(_) => "physics_sidecar_read",
            Self::Format(_) => "physics_sidecar_format",
            Self::Body(_) => "physics_sidecar_body",
            Self::Density { error, .. } => error.code(),
        }
    }
}

/// The density of the model named `stem` from sidecar text, for collision shapes that enclose
/// `volume` m³. A file with one body is that model's whatever the body is called; with several,
/// the body named `stem` is taken.
///
/// # Errors
/// [`PhysicsSidecarError`], never a fallback density.
pub fn model_density(text: &str, stem: &str, volume: f64) -> Result<SidecarDensity, PhysicsSidecarError> {
    let format = |message: &str| PhysicsSidecarError::Format(message.to_string());
    let root: Value = serde_json::from_str(text).map_err(|e| format(&format!("json: {e}")))?;
    if root.get("format").and_then(Value::as_str) != Some(PHYSICS_SIDECAR_FORMAT) {
        return Err(format(&format!("format is not {PHYSICS_SIDECAR_FORMAT}")));
    }
    let bodies = root
        .get("bodies")
        .and_then(Value::as_object)
        .ok_or_else(|| format("bodies is not an object"))?;
    let (name, body) = if bodies.len() == 1 {
        bodies.iter().next()
    } else {
        bodies.get_key_value(stem)
    }
    .ok_or_else(|| PhysicsSidecarError::Body(format!("{} bodies and none is named {stem}", bodies.len())))?;
    let density = |error| PhysicsSidecarError::Density {
        body: name.clone(),
        error,
    };
    let body = body
        .as_object()
        .ok_or_else(|| format(&format!("body {name} is not an object")))?;
    let mass = density_field(body, "mass").map_err(density)?;
    let authored = density_field(body, "density").map_err(density)?;
    resolve_density(authored, mass, volume).map_err(density)
}

/// Reads the sidecar of the model at `mesh` (`assets/props/log.glb` reads
/// `assets/props/log.physics.json`, through the project's overlay roots). `Ok(None)` when there is
/// no such file, or `mesh` is not a plain path under `assets/`.
///
/// The file is read from disk. Desktop and iOS packages ship it beside the pak; an Android package
/// has no loose files, so a model has no sidecar there.
///
/// # Errors
/// [`PhysicsSidecarError`] when the file exists and gives no density.
pub fn load_model_density(
    server: &crate::AssetServer,
    mesh: &str,
    volume: f64,
) -> Result<Option<SidecarDensity>, PhysicsSidecarError> {
    let mesh = mesh.replace('\\', "/");
    let Some(rel) = mesh.strip_prefix("assets/").map(Path::new) else {
        return Ok(None);
    };
    let Some(stem) = rel.file_stem().and_then(|s| s.to_str()) else {
        return Ok(None);
    };
    if rel.components().any(|c| !matches!(c, Component::Normal(_))) {
        return Ok(None);
    }
    let sidecar = rel.with_file_name(format!("{stem}{PHYSICS_SIDECAR_SUFFIX}"));
    let Some(sidecar) = sidecar.to_str() else {
        return Ok(None);
    };
    let file = server.source_path(&sidecar.replace('\\', "/"));
    let text = match std::fs::read_to_string(&file) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(PhysicsSidecarError::Read(format!("{}: {e}", file.display()))),
    };
    model_density(&text, stem, volume).map(Some)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sidecar(fields: &str) -> String {
        format!(r#"{{"format":"{PHYSICS_SIDECAR_FORMAT}","bodies":{{"a":{{{fields}}}}}}}"#)
    }

    fn code(fields: &str) -> &'static str {
        model_density(&sidecar(fields), "a", 0.5)
            .expect_err(fields)
            .code()
    }

    #[test]
    fn mass_wins_and_a_gap_is_reported() {
        let agree = resolve_density(Some(500.0), Some(255.0), 0.5).expect("agree");
        assert_eq!((agree.kg_m3, agree.disagrees), (510.0, false));
        let apart = resolve_density(Some(500.0), Some(300.0), 0.5).expect("apart");
        assert_eq!((apart.kg_m3, apart.disagrees), (600.0, true));
        assert_eq!(
            resolve_density(None, Some(200.0), 0.5).expect("mass").kg_m3,
            400.0
        );
        assert_eq!(
            resolve_density(None, Some(200.0), 0.0),
            Err(SidecarDensityError::Volume)
        );
    }

    #[test]
    fn unusable_values_are_named() {
        for bad in [
            0.0,
            -0.0,
            -1.0,
            f64::NAN,
            f64::INFINITY,
            f64::NEG_INFINITY,
            1.0e39,
            1.0e-60,
        ] {
            assert_eq!(
                resolve_density(Some(bad), None, 0.5),
                Err(SidecarDensityError::NotPositive("density")),
                "{bad}"
            );
            assert_eq!(
                resolve_density(Some(400.0), Some(bad), 0.5),
                Err(SidecarDensityError::NotPositive("mass")),
                "{bad}"
            );
        }
        assert_eq!(
            resolve_density(None, None, 0.5),
            Err(SidecarDensityError::Missing)
        );
    }

    #[test]
    fn text_errors_have_codes() {
        assert_eq!(code(""), "physics_sidecar_density_missing");
        assert_eq!(code(r#""density":null"#), "physics_sidecar_density_missing");
        assert_eq!(code(r#""density":0"#), "physics_sidecar_density_not_positive");
        assert_eq!(code(r#""density":-400"#), "physics_sidecar_density_not_positive");
        assert_eq!(code(r#""density":"400""#), "physics_sidecar_density_not_a_number");
        assert_eq!(code(r#""density":NaN"#), "physics_sidecar_format");
        assert_eq!(
            model_density("{}", "a", 0.5).expect_err("format").code(),
            "physics_sidecar_format"
        );
    }

    #[test]
    fn several_bodies_need_the_models_name() {
        let text = format!(
            r#"{{"format":"{PHYSICS_SIDECAR_FORMAT}","bodies":{{"a":{{"density":400}},"b":{{"density":900}}}}}}"#
        );
        assert_eq!(model_density(&text, "b", 1.0).expect("named").kg_m3, 900.0);
        assert_eq!(
            model_density(&text, "c", 1.0).expect_err("unnamed").code(),
            "physics_sidecar_body"
        );
    }
}
