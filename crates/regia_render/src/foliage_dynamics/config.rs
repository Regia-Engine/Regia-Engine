// SPDX-License-Identifier: MPL-2.0
//! `config/foliage.ron` v1 (spec 141 § 11.2, § 15, `docs/formats/foliage-config.md`): the project's
//! foliage dynamics settings: the per-tier budgets of spec 141 § 15.1 (overridden by name), the
//! forced tier, the T1 distance and the T0 mode count, the trample classes (§ 6.4), resistance
//! (§ 6.5) and rustle (§ 6.6) settings, and `field_drives_sway` (§ 11.1). Every section is
//! present in v1 even where a later brief consumes it (contact, grass, feedback). A missing file is
//! the defaults (no change to a project). The loader reads `format_version` before the typed
//! parse, refuses unknown fields and validates the values.

use serde::{Deserialize, Serialize};

use super::MAX_PLANT_MODES;
use super::t0::T0_MAX_MODES;

/// The registry name of the format (`check-formats`, `regia upgrade-project`).
pub const FOLIAGE_CONFIG_FORMAT: &str = "foliage-config";

/// The current `config/foliage.ron` version. v1 is the first.
pub const FOLIAGE_CONFIG_FORMAT_VERSION: u32 = 1;

/// The project-relative path of the file.
pub const FOLIAGE_CONFIG_PATH: &str = "config/foliage.ron";

/// Largest text the loader reads.
const MAX_CONFIG_BYTES: usize = 1 << 20;

/// Why a `config/foliage.ron` was refused. [`FoliageConfigError::code`] is the stable code agents
/// and `regia upgrade-project` print.
#[derive(Debug, thiserror::Error, Clone, PartialEq)]
pub enum FoliageConfigError {
    /// No readable `format_version`.
    #[error("not a foliage config: {0}")]
    NotAConfig(String),
    /// A version this build does not read.
    #[error("foliage config format version {found}, this build reads {expected}")]
    Version {
        /// The file's version.
        found: u32,
        /// The version this build reads.
        expected: u32,
    },
    /// The text does not parse (syntax, an unknown field).
    #[error("foliage.ron: {0}")]
    Parse(String),
    /// A value out of range; the message names the field.
    #[error("foliage.ron: {0}")]
    Invalid(String),
    /// The file exists but could not be read.
    #[error("foliage.ron: {0}")]
    Io(String),
}

impl FoliageConfigError {
    /// The stable code: `foliage_config_invalid` (not a config, parse, invalid, IO) or
    /// `foliage_config_version`.
    pub fn code(&self) -> &'static str {
        match self {
            Self::Version { .. } => "foliage_config_version",
            _ => "foliage_config_invalid",
        }
    }
}

/// One tier's capacity (spec 141 § 15.1).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FoliageTierBudget {
    /// Tier name (`desktop_high`, `desktop_low`, `macos`, `steam_deck`, `ios`, `android`,
    /// `no_compute`, or a project's own).
    pub name: String,
    /// T1 plant slots (0: T0 only).
    pub t1_plants: u32,
    /// Modes a T1 plant integrates (≤ 16).
    pub t1_modes: u32,
    /// Bones the bone pass rebuilds per frame at most.
    pub bones: u32,
    /// T2 (contact) plant slots.
    pub t2_plants: u32,
    /// Pushers that move T1 plants.
    pub pushers: u32,
    /// Grass blades.
    pub grass_blades: u32,
    /// Trample window edge, texels.
    pub trample_texels: u32,
    /// Trample texel edge, metres.
    pub trample_texel_m: f32,
    /// Near wind volume cells `[x, y, z]` (`[0, 0, 0]`: analytic only).
    pub wind_volume: [u32; 3],
    /// Near wind volume cell edge, metres.
    pub wind_cell_m: f32,
    /// Refresh the near volume every second tick (time-interpolated).
    pub wind_every_second_tick: bool,
    /// GPU budget of all foliage-dynamics passes, ms (recorded, not enforced).
    pub gpu_ms: f32,
}

const fn tier_row(
    name: &'static str,
    t1: (u32, u32, u32),
    t2_pushers: (u32, u32),
    grass_blades: u32,
    trample: (u32, f32),
    wind: ([u32; 3], f32, bool),
    gpu_ms: f32,
) -> StaticTier {
    StaticTier {
        name,
        t1,
        t2_pushers,
        grass_blades,
        trample,
        wind,
        gpu_ms,
    }
}

/// A compile-time tier row ([`DEFAULT_TIERS`]).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct StaticTier {
    /// Tier name.
    pub name: &'static str,
    /// `(t1_plants, t1_modes, bones)`.
    pub t1: (u32, u32, u32),
    /// `(t2_plants, pushers)`.
    pub t2_pushers: (u32, u32),
    /// Grass blades.
    pub grass_blades: u32,
    /// `(trample_texels, trample_texel_m)`.
    pub trample: (u32, f32),
    /// `(wind_volume, wind_cell_m, wind_every_second_tick)`.
    pub wind: ([u32; 3], f32, bool),
    /// GPU ms budget.
    pub gpu_ms: f32,
}

impl StaticTier {
    /// The row as a [`FoliageTierBudget`].
    pub fn budget(&self) -> FoliageTierBudget {
        FoliageTierBudget {
            name: self.name.to_owned(),
            t1_plants: self.t1.0,
            t1_modes: self.t1.1,
            bones: self.t1.2,
            t2_plants: self.t2_pushers.0,
            pushers: self.t2_pushers.1,
            grass_blades: self.grass_blades,
            trample_texels: self.trample.0,
            trample_texel_m: self.trample.1,
            wind_volume: self.wind.0,
            wind_cell_m: self.wind.1,
            wind_every_second_tick: self.wind.2,
            gpu_ms: self.gpu_ms,
        }
    }
}

/// The tiers of spec 141 § 15.1.
pub const DEFAULT_TIERS: &[StaticTier] = &[
    tier_row(
        "desktop_high",
        (65_536, 16, 1 << 20),
        (1_024, 64),
        4 << 20,
        (512, 0.125),
        ([128, 32, 128], 2.0, false),
        0.35,
    ),
    tier_row(
        "desktop_low",
        (16_384, 8, 256 << 10),
        (256, 32),
        1 << 20,
        (256, 0.25),
        ([64, 16, 64], 4.0, false),
        0.40,
    ),
    tier_row(
        "macos",
        (16_384, 8, 256 << 10),
        (256, 32),
        1 << 20,
        (256, 0.25),
        ([64, 16, 64], 4.0, false),
        0.40,
    ),
    tier_row(
        "steam_deck",
        (8_192, 8, 64 << 10),
        (128, 16),
        512 << 10,
        (256, 0.25),
        ([64, 16, 64], 4.0, true),
        0.50,
    ),
    tier_row(
        "ios",
        (4_096, 4, 32 << 10),
        (64, 8),
        256 << 10,
        (128, 0.25),
        ([32, 8, 32], 4.0, true),
        0.50,
    ),
    tier_row(
        "android",
        (2_048, 4, 16 << 10),
        (32, 8),
        128 << 10,
        (128, 0.25),
        ([32, 8, 32], 4.0, true),
        0.60,
    ),
    tier_row(
        "no_compute",
        (0, 0, 0),
        (0, 0),
        0,
        (0, 0.25),
        ([0, 0, 0], 4.0, false),
        0.0,
    ),
];

/// The default tier row named `name`.
pub fn default_tier(name: &str) -> Option<FoliageTierBudget> {
    DEFAULT_TIERS
        .iter()
        .find(|t| t.name == name)
        .map(StaticTier::budget)
}

/// A grass trample class (spec 141 § 6.4).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TrampleClass {
    /// Class name (`lawn`, `meadow`, `tall_grass`, `crushed`, or a project's own).
    pub name: String,
    /// How long a stamped blade stays bent, seconds.
    pub hold_s: f32,
    /// The spring-back time after the hold, seconds.
    pub recovery_s: f32,
}

/// Resistance settings (spec 141 § 6.5).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct ResistanceSettings {
    /// Vegetation slows characters.
    pub characters: bool,
    /// Bodies heavier than this are not slowed, kg.
    pub bodies_max_kg: f32,
    /// The speed cap per vegetation class (`1 − min(cap, r · density)`), fractions 0..1.
    pub caps: Vec<ResistanceCap>,
}

/// One class's resistance cap.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ResistanceCap {
    /// Vegetation class (`lawn`, `tall_grass`, `dense_shrub`, ...).
    pub class: String,
    /// Largest speed reduction, 0..1.
    pub cap: f32,
}

impl Default for ResistanceSettings {
    fn default() -> Self {
        Self {
            characters: true,
            bodies_max_kg: 2000.0,
            caps: [("lawn", 0.0), ("tall_grass", 0.10), ("dense_shrub", 0.40)]
                .into_iter()
                .map(|(class, cap)| ResistanceCap {
                    class: class.to_owned(),
                    cap,
                })
                .collect(),
        }
    }
}

/// Rustle audio settings (spec 141 § 6.6).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct RustleSettings {
    /// Contacts emit rustle events.
    pub enabled: bool,
    /// Rustle voices.
    pub voices: u32,
    /// Events per plant per second while a contact moves, at most.
    pub max_rate_hz: f32,
}

impl Default for RustleSettings {
    fn default() -> Self {
        Self {
            enabled: true,
            voices: 8,
            max_rate_hz: 4.0,
        }
    }
}

/// `config/foliage.ron` v1.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct FoliageConfig {
    /// Always [`FOLIAGE_CONFIG_FORMAT_VERSION`] when written.
    pub format_version: u32,
    /// Force this tier (by name) instead of the device's.
    pub tier: Option<String>,
    /// Tier rows that replace the default row of the same name, or add one.
    pub tiers: Vec<FoliageTierBudget>,
    /// Plants beyond this camera distance stay T0, metres.
    pub t1_distance_m: f32,
    /// Modes T0 evaluates (≤ 4).
    pub t0_modes: u32,
    /// Grass trample classes.
    pub trample_classes: Vec<TrampleClass>,
    /// Resistance.
    pub resistance: ResistanceSettings,
    /// Rustle audio.
    pub rustle: RustleSettings,
    /// `FoliageSway` materials read the wind field's mean at the view instead of the scene wind
    /// (spec 141 § 11.1, ADR-14802; `foliage_dynamics::field_sway`). Default off, so existing
    /// projects draw as before.
    pub field_drives_sway: bool,
}

impl Default for FoliageConfig {
    fn default() -> Self {
        Self {
            format_version: FOLIAGE_CONFIG_FORMAT_VERSION,
            tier: None,
            tiers: Vec::new(),
            t1_distance_m: 120.0,
            t0_modes: T0_MAX_MODES as u32,
            trample_classes: [
                ("lawn", 0.5, 1.5),
                ("meadow", 2.0, 8.0),
                ("tall_grass", 5.0, 30.0),
                ("crushed", 30.0, 120.0),
            ]
            .into_iter()
            .map(|(name, hold_s, recovery_s)| TrampleClass {
                name: name.to_owned(),
                hold_s,
                recovery_s,
            })
            .collect(),
            resistance: ResistanceSettings::default(),
            rustle: RustleSettings::default(),
            field_drives_sway: false,
        }
    }
}

impl FoliageConfig {
    /// Parses and validates a `config/foliage.ron` text.
    ///
    /// # Errors
    ///
    /// [`FoliageConfigError`]: `NotAConfig`, `Version`, `Parse` or `Invalid`.
    pub fn from_ron_str(text: &str) -> Result<Self, FoliageConfigError> {
        if text.len() > MAX_CONFIG_BYTES {
            return Err(FoliageConfigError::Invalid(format!(
                "text is {} bytes, at most {MAX_CONFIG_BYTES}",
                text.len()
            )));
        }
        let version = regia_core::version::peek_ron_version(text).map_err(FoliageConfigError::NotAConfig)?;
        if version != FOLIAGE_CONFIG_FORMAT_VERSION {
            return Err(FoliageConfigError::Version {
                found: version,
                expected: FOLIAGE_CONFIG_FORMAT_VERSION,
            });
        }
        let doc: Self = ron::from_str(text).map_err(|e| FoliageConfigError::Parse(e.to_string()))?;
        doc.validate()?;
        Ok(doc)
    }

    /// Reads `<project>/config/foliage.ron`; a missing file is the defaults.
    ///
    /// # Errors
    ///
    /// [`FoliageConfigError::Io`] when the file exists but cannot be read, or a parse error.
    pub fn load(project_root: &std::path::Path) -> Result<Self, FoliageConfigError> {
        let path = project_root.join(FOLIAGE_CONFIG_PATH);
        match std::fs::read_to_string(&path) {
            Ok(text) => Self::from_ron_str(&text),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(FoliageConfigError::Io(format!("{}: {e}", path.display()))),
        }
    }

    /// The canonical text (every field written, fixed order).
    ///
    /// # Errors
    ///
    /// [`FoliageConfigError::Parse`] when serialization fails.
    pub fn to_ron_string(&self) -> Result<String, FoliageConfigError> {
        let mut doc = self.clone();
        doc.format_version = FOLIAGE_CONFIG_FORMAT_VERSION;
        ron::ser::to_string_pretty(&doc, regia_core::ron_pretty())
            .map_err(|e| FoliageConfigError::Parse(e.to_string()))
    }

    /// Checks every value's range; the message names the field.
    ///
    /// # Errors
    ///
    /// [`FoliageConfigError::Invalid`].
    pub fn validate(&self) -> Result<(), FoliageConfigError> {
        let bad = |m: String| Err(FoliageConfigError::Invalid(m));
        let pos = |v: f32| v.is_finite() && v > 0.0;
        if let Some(t) = &self.tier
            && t.is_empty()
        {
            return bad("tier: empty name".into());
        }
        for (i, t) in self.tiers.iter().enumerate() {
            let at = format!("tiers[{i}] ({})", t.name);
            if t.name.is_empty() || t.name.len() > 64 {
                return bad(format!("{at}: name must be 1-64 bytes"));
            }
            if t.t1_modes as usize > MAX_PLANT_MODES {
                return bad(format!("{at}: t1_modes {} > {MAX_PLANT_MODES}", t.t1_modes));
            }
            if t.t1_plants > 1 << 22 || t.bones > 1 << 24 || t.t2_plants > 1 << 16 || t.pushers > 1024 {
                return bad(format!("{at}: a count is out of range"));
            }
            if t.trample_texels > 4096 || !pos(t.trample_texel_m) || !pos(t.wind_cell_m) {
                return bad(format!("{at}: trample or wind cell size out of range"));
            }
            if t.wind_volume.iter().any(|c| *c > 512) {
                return bad(format!("{at}: wind_volume edge > 512"));
            }
            if !(t.gpu_ms.is_finite() && t.gpu_ms >= 0.0) {
                return bad(format!("{at}: gpu_ms"));
            }
        }
        if !(self.t1_distance_m.is_finite() && (0.0..=10_000.0).contains(&self.t1_distance_m)) {
            return bad("t1_distance_m: 0..=10000".into());
        }
        if self.t0_modes as usize > T0_MAX_MODES {
            return bad(format!("t0_modes: at most {T0_MAX_MODES}"));
        }
        for (i, c) in self.trample_classes.iter().enumerate() {
            if c.name.is_empty() || !(c.hold_s.is_finite() && c.hold_s >= 0.0) || !pos(c.recovery_s) {
                return bad(format!("trample_classes[{i}]: name, hold_s >= 0, recovery_s > 0"));
            }
        }
        if !(self.resistance.bodies_max_kg.is_finite() && self.resistance.bodies_max_kg >= 0.0) {
            return bad("resistance.bodies_max_kg".into());
        }
        for (i, c) in self.resistance.caps.iter().enumerate() {
            if c.class.is_empty() || !(c.cap.is_finite() && (0.0..=1.0).contains(&c.cap)) {
                return bad(format!("resistance.caps[{i}]: class and cap 0..=1"));
            }
        }
        if self.rustle.voices > 64 || !(self.rustle.max_rate_hz.is_finite() && self.rustle.max_rate_hz >= 0.0)
        {
            return bad("rustle: voices <= 64, max_rate_hz >= 0".into());
        }
        Ok(())
    }

    /// The budget of tier `name`: the project's row if it has one, else the default row.
    pub fn budget(&self, name: &str) -> Option<FoliageTierBudget> {
        self.tiers
            .iter()
            .find(|t| t.name == name)
            .cloned()
            .or_else(|| default_tier(name))
    }

    /// The tier in effect for a device whose default tier is `device_tier`.
    pub fn effective_tier<'a>(&'a self, device_tier: &'a str) -> &'a str {
        self.tier.as_deref().unwrap_or(device_tier)
    }
}

/// The `regia upgrade-project` probe: `Ok(Some(version))` for a RON document with a
/// `format_version`, `Ok(None)` otherwise.
///
/// # Errors
///
/// Never; the signature matches the registry's probe.
pub fn foliage_config_file_version(text: &str) -> Result<Option<u32>, String> {
    Ok(regia_core::version::peek_ron_version(text).ok())
}

/// The serde shape of `config/foliage.ron` (`check-formats` row `foliage-config`).
pub fn foliage_config_schema_fingerprint() -> String {
    use regia_core::schema::{join_field_lists, serde_field_names};
    join_field_lists(&[
        serde_field_names::<FoliageConfig>(),
        serde_field_names::<FoliageTierBudget>(),
        serde_field_names::<TrampleClass>(),
        serde_field_names::<ResistanceSettings>(),
        serde_field_names::<ResistanceCap>(),
        serde_field_names::<RustleSettings>(),
    ])
}

/// The `from` versions with a migration step: none (v1 is the first version).
pub fn foliage_config_migration_sources() -> Vec<u32> {
    Vec::new()
}

/// The `regia upgrade-project` check of a `config/foliage.ron` at version `from`: v1 must load;
/// any other version is `no migrator from foliage.ron v<from>`. Nothing is rewritten.
///
/// # Errors
///
/// The refusal message, prefixed with the error code for a v1 file that does not load.
pub fn check_foliage_config(text: &str, from: u32) -> Result<(), String> {
    if from != FOLIAGE_CONFIG_FORMAT_VERSION {
        return Err(format!("no migrator from foliage.ron v{from}"));
    }
    FoliageConfig::from_ron_str(text)
        .map(|_| ())
        .map_err(|e| format!("{}: {e}", e.code()))
}
