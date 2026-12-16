// SPDX-License-Identifier: MPL-2.0
//! The live readout beside a transform drag: the distance moved, the angle turned or the scale
//! factor, in the project's display units, marked when snapping set the value.
//!
//! The project's length unit is `[editor] length_unit` in `Regia.toml` (`mm`, `cm`, `m`, `km`,
//! `in`, `ft`, `yd`, `mi`; meters when the key is absent or unknown). Scene lengths stay in meters:
//! the unit only changes how the readout prints them.

use std::path::{Path, PathBuf};

use super::GizmoMode;
use regia_core::math::{Quat, Vec3};
use regia_ecs::prelude::*;
use serde_json::{Value, json};

/// The `Regia.toml` table that holds the editor's project display settings.
pub const EDITOR_TABLE: &str = "editor";
/// The `[editor]` key that names the length unit the readout uses.
pub const LENGTH_UNIT_KEY: &str = "length_unit";

/// A length unit the readout can print distances in.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum LengthUnit {
    /// Millimeters.
    Millimeters,
    /// Centimeters.
    Centimeters,
    /// Meters, the scene's own unit.
    #[default]
    Meters,
    /// Kilometers.
    Kilometers,
    /// Inches.
    Inches,
    /// Feet.
    Feet,
    /// Yards.
    Yards,
    /// Miles.
    Miles,
}

impl LengthUnit {
    /// Every unit, in the order a picker lists them.
    pub const ALL: [Self; 8] = [
        Self::Millimeters,
        Self::Centimeters,
        Self::Meters,
        Self::Kilometers,
        Self::Inches,
        Self::Feet,
        Self::Yards,
        Self::Miles,
    ];

    /// The symbol `Regia.toml` stores and the readout prints.
    #[must_use]
    pub const fn symbol(self) -> &'static str {
        match self {
            Self::Millimeters => "mm",
            Self::Centimeters => "cm",
            Self::Meters => "m",
            Self::Kilometers => "km",
            Self::Inches => "in",
            Self::Feet => "ft",
            Self::Yards => "yd",
            Self::Miles => "mi",
        }
    }

    /// The unit a symbol names (`None` for an unknown symbol).
    #[must_use]
    pub fn from_symbol(symbol: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|unit| unit.symbol() == symbol)
    }

    /// Meters in one of this unit, from the inspector's expression unit table, so a typed
    /// `3 ft` and a readout in feet agree.
    #[must_use]
    pub fn meters(self) -> f64 {
        crate::inspector::expr::unit(self.symbol()).map_or(1.0, |unit| unit.factor)
    }

    /// Decimal places that keep about a millimeter of precision in this unit.
    #[must_use]
    pub const fn decimals(self) -> usize {
        match self {
            Self::Millimeters => 1,
            Self::Centimeters | Self::Inches => 2,
            Self::Meters | Self::Feet | Self::Yards => 3,
            Self::Kilometers => 4,
            Self::Miles => 5,
        }
    }
}

/// The project's display units (a world resource; meters when absent).
#[derive(Resource, Clone, Debug, Default, PartialEq)]
pub struct DisplayUnits {
    /// The unit distances print in.
    pub length: LengthUnit,
    /// The project root and manifest revision the value was read from.
    source: Option<(PathBuf, u64)>,
}

impl DisplayUnits {
    /// Units with `length` and no project source.
    #[must_use]
    pub fn with_length(length: LengthUnit) -> Self {
        Self { length, source: None }
    }
}

/// The length unit a parsed `Regia.toml` names (meters when it names none or an unknown one).
#[must_use]
pub fn manifest_length_unit(manifest: &toml::Table) -> LengthUnit {
    manifest
        .get(EDITOR_TABLE)
        .and_then(|table| table.get(LENGTH_UNIT_KEY))
        .and_then(toml::Value::as_str)
        .and_then(LengthUnit::from_symbol)
        .unwrap_or_default()
}

/// The length unit of the project at `root` (meters when `Regia.toml` is missing or unreadable).
#[must_use]
pub fn project_length_unit(root: &Path) -> LengthUnit {
    std::fs::read_to_string(crate::project_settings::manifest_path(root))
        .ok()
        .and_then(|text| toml::from_str::<toml::Table>(&text).ok())
        .map_or_else(LengthUnit::default, |manifest| manifest_length_unit(&manifest))
}

/// Reads the project's units when the project or the manifest revision changed since the last
/// read; one file read per manifest write, none on other frames.
pub fn sync_project_units(world: &mut World, root: Option<&Path>) {
    let Some(root) = root else {
        return;
    };
    let revision = crate::closure_settings::manifest_revision();
    if world
        .get_resource::<DisplayUnits>()
        .and_then(|units| units.source.as_ref())
        .is_some_and(|(source, seen)| source == root && *seen == revision)
    {
        return;
    }
    world.insert_resource(DisplayUnits {
        length: project_length_unit(root),
        source: Some((root.to_path_buf(), revision)),
    });
}

/// What a readout measures.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReadoutKind {
    /// Distance moved, in the display length unit.
    Distance,
    /// Angle turned, in degrees.
    Angle,
    /// Scale factor.
    Factor,
}

impl ReadoutKind {
    /// The agent protocol name.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Distance => "distance",
            Self::Angle => "angle",
            Self::Factor => "factor",
        }
    }
}

/// One frame's readout.
#[derive(Clone, Debug, PartialEq)]
pub struct DragReadout {
    /// What the value measures.
    pub kind: ReadoutKind,
    /// The value in `unit`: a distance, degrees, or a factor.
    pub value: f64,
    /// The unit symbol (`m`, `ft`, `°`; empty for a factor).
    pub unit: &'static str,
    /// Decimal places the text prints.
    pub decimals: usize,
    /// Whether snapping set the value.
    pub snapped: bool,
}

impl DragReadout {
    /// Measures a step. `motion` is the world translation in meters for a move and the rotation
    /// vector in radians for a turn; `scale` holds the factors for a scale, and the factor
    /// furthest from one is shown.
    #[must_use]
    pub fn measure(
        mode: GizmoMode,
        motion: Vec3,
        scale: Vec3,
        snapped: bool,
        length: LengthUnit,
    ) -> Option<Self> {
        let (kind, value, unit, decimals) = match mode {
            GizmoMode::Translate => (
                ReadoutKind::Distance,
                f64::from(motion.length()) / length.meters(),
                length.symbol(),
                length.decimals(),
            ),
            GizmoMode::Rotate => (
                ReadoutKind::Angle,
                f64::from(motion.length().to_degrees()),
                "°",
                1,
            ),
            GizmoMode::Scale => {
                let factor = scale.to_array().into_iter().fold(1.0_f32, |best, factor| {
                    if (factor - 1.0).abs() > (best - 1.0).abs() {
                        factor
                    } else {
                        best
                    }
                });
                (ReadoutKind::Factor, f64::from(factor), "", 3)
            }
            GizmoMode::Select | GizmoMode::Combined => return None,
        };
        value.is_finite().then_some(Self {
            kind,
            value,
            unit,
            decimals,
            snapped,
        })
    }

    /// The readout of a rotation step (its angle, not its axis).
    #[must_use]
    pub fn of_rotation(rotation: Quat, snapped: bool) -> Option<Self> {
        let (axis, angle) = rotation.normalize().to_axis_angle();
        let angle = if angle > std::f32::consts::PI {
            std::f32::consts::TAU - angle
        } else {
            angle
        };
        Self::measure(
            GizmoMode::Rotate,
            axis * angle,
            Vec3::ONE,
            snapped,
            LengthUnit::Meters,
        )
    }

    /// The value with its unit, as the viewport shows it.
    #[must_use]
    pub fn text(&self) -> String {
        let value = format!("{:.*}", self.decimals, self.value);
        let text = match self.kind {
            ReadoutKind::Distance => tr!(
                "ed-viewport-readout-distance",
                "Moved { $value } { $unit }",
                value = value,
                unit = self.unit
            ),
            ReadoutKind::Angle => tr!("ed-viewport-readout-angle", "Turned { $value }°", value = value),
            ReadoutKind::Factor => tr!("ed-viewport-readout-factor", "Scale ×{ $value }", value = value),
        };
        if self.snapped {
            tr!(
                "ed-viewport-readout-snapped",
                "{ $readout } (snapped)",
                readout = text
            )
        } else {
            text
        }
    }

    /// The agent protocol form.
    #[must_use]
    pub fn to_json(&self) -> Value {
        json!({
            "kind": self.kind.name(),
            "value": self.value,
            "unit": self.unit,
            "snapped": self.snapped,
            "text": self.text(),
        })
    }
}

/// Snaps `motion` to the tool's step from `settings`. Returns the motion and whether a step applied.
#[must_use]
pub fn snap_motion(mode: GizmoMode, settings: &super::GizmoState, motion: Vec3) -> (Vec3, bool) {
    let step = match mode {
        GizmoMode::Translate => settings.snap_distance,
        GizmoMode::Rotate => settings.snap_angle_deg.to_radians(),
        GizmoMode::Scale => settings.snap_scale,
        GizmoMode::Select | GizmoMode::Combined => 0.0,
    };
    if step.is_finite() && step > 0.0 {
        ((motion / step).round() * step, true)
    } else {
        (motion, false)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn giz_02_readout_measures_each_tool_in_display_units() {
        let moved = DragReadout::measure(
            GizmoMode::Translate,
            Vec3::new(3.0, 4.0, 0.0),
            Vec3::ONE,
            false,
            LengthUnit::Meters,
        )
        .expect("move readout");
        assert_eq!(moved.kind, ReadoutKind::Distance);
        assert!((moved.value - 5.0).abs() < 1e-6);
        assert_eq!(moved.text(), "Moved 5.000 m");

        let feet = DragReadout::measure(
            GizmoMode::Translate,
            Vec3::X * 0.3048,
            Vec3::ONE,
            true,
            LengthUnit::Feet,
        )
        .expect("move readout in feet");
        assert!((feet.value - 1.0).abs() < 1e-6);
        assert_eq!(feet.unit, "ft");
        assert_eq!(feet.text(), "Moved 1.000 ft (snapped)");

        let centimeters = DragReadout::measure(
            GizmoMode::Translate,
            Vec3::Y * 2.0,
            Vec3::ONE,
            false,
            LengthUnit::Centimeters,
        )
        .expect("move readout in centimeters");
        assert_eq!(centimeters.text(), "Moved 200.00 cm");

        let turned = DragReadout::measure(
            GizmoMode::Rotate,
            Vec3::Z * std::f32::consts::FRAC_PI_2,
            Vec3::ONE,
            false,
            LengthUnit::Feet,
        )
        .expect("rotate readout");
        assert_eq!(turned.kind, ReadoutKind::Angle);
        assert_eq!(turned.text(), "Turned 90.0°");
        let quat = DragReadout::of_rotation(Quat::from_rotation_y(-std::f32::consts::FRAC_PI_4), true)
            .expect("rotation readout");
        assert_eq!(quat.text(), "Turned 45.0° (snapped)");

        let scaled = DragReadout::measure(
            GizmoMode::Scale,
            Vec3::ZERO,
            Vec3::new(1.0, 0.25, 1.5),
            false,
            LengthUnit::Meters,
        )
        .expect("scale readout");
        assert_eq!(scaled.kind, ReadoutKind::Factor);
        assert_eq!(scaled.text(), "Scale ×0.250");
        assert!(
            DragReadout::measure(GizmoMode::Select, Vec3::X, Vec3::ONE, false, LengthUnit::Meters).is_none()
        );
    }

    #[test]
    fn giz_02_project_length_unit_reads_regia_toml() {
        let manifest: toml::Table = toml::from_str("[editor]\nlength_unit = \"ft\"\n").expect("toml");
        assert_eq!(manifest_length_unit(&manifest), LengthUnit::Feet);
        let unknown: toml::Table = toml::from_str("[editor]\nlength_unit = \"furlong\"\n").expect("toml");
        assert_eq!(manifest_length_unit(&unknown), LengthUnit::Meters);
        assert_eq!(manifest_length_unit(&toml::Table::new()), LengthUnit::Meters);
        for unit in LengthUnit::ALL {
            assert_eq!(LengthUnit::from_symbol(unit.symbol()), Some(unit));
            assert!(unit.meters() > 0.0, "{unit:?} converts");
        }

        let dir = regia_test_utils::unique_temp_dir("giz02-units");
        std::fs::create_dir_all(&dir).expect("temp project");
        std::fs::write(
            dir.join("Regia.toml"),
            "[project]\nname = \"x\"\n[editor]\nlength_unit = \"cm\"\n",
        )
        .expect("manifest");
        let mut world = World::new();
        sync_project_units(&mut world, Some(&dir));
        assert_eq!(world.resource::<DisplayUnits>().length, LengthUnit::Centimeters);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn giz_02_snap_motion_reports_the_step() {
        let settings = super::super::GizmoState {
            snap_distance: 0.5,
            ..super::super::GizmoState::default()
        };
        let (motion, snapped) = snap_motion(GizmoMode::Translate, &settings, Vec3::new(1.3, 0.0, 0.0));
        assert!(snapped);
        assert!((motion.x - 1.5).abs() < 1e-6);
        let off = super::super::GizmoState {
            snap_distance: 0.0,
            ..settings
        };
        assert_eq!(
            snap_motion(GizmoMode::Translate, &off, Vec3::X * 1.3),
            (Vec3::X * 1.3, false)
        );
    }
}
