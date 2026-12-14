// SPDX-License-Identifier: MPL-2.0
//! Data-driven animation notify actions (ADR-11403).
//!
//! Maps are a separate asset family; clip and montage formats stay unchanged. Cosmetics
//! execute locally after propagation. Gameplay events queue until an authoritative fixed step.
mod runtime;
pub use runtime::*;

use regia_ecs::prelude::*;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, VecDeque};
use std::sync::Arc;

/// Current `.notifymap.ron` version.
pub const NOTIFY_MAP_VERSION: u32 = 1;
/// Maximum authored rows per map.
pub const MAX_NOTIFY_ROWS: usize = 256;

/// An engine action; variant order is the budget/counter order.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub enum NotifyAction {
    /// Play a registered sound (or cue); `footstep_bank` delegates to the surface bank.
    Sound {
        /// Sound, cue, or reserved bank event name.
        event: String,
        /// Optional per-play bus override for registered sounds or cues.
        bus: Option<String>,
    },
    /// Spawn a pooled particle system.
    Vfx {
        /// Registered system name.
        system: String,
        /// Follow the rig/socket until the instance finishes.
        attach: bool,
    },
    /// Project a registered decal preset down onto physics geometry.
    Decal {
        /// Prefab name in the VFX `DecalLibrary`.
        decal: String,
        /// Maximum downward projection distance, meters.
        project_down_m: f32,
    },
    /// Emit a named camera shake with spatial attenuation.
    CameraShake {
        /// Built-in noise preset name.
        preset: String,
        /// Radius in meters.
        radius: f32,
    },
    /// Re-emit the original payload as an authoritative fixed-step event.
    Event {
        /// Gameplay event name.
        name: String,
    },
}
impl NotifyAction {
    /// Index in cap and counter arrays: sound, VFX, decal, shake, event.
    #[must_use]
    pub fn kind(&self) -> usize {
        match self {
            Self::Sound { .. } => 0,
            Self::Vfx { .. } => 1,
            Self::Decal { .. } => 2,
            Self::CameraShake { .. } => 3,
            Self::Event { .. } => 4,
        }
    }
}
/// One matching row, evaluated in authored order.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NotifyRow {
    /// Exact name or prefix ending in one `*`.
    pub r#match: String,
    /// Action to execute.
    pub action: NotifyAction,
    /// Bone name, absent for the rig origin.
    #[serde(default)]
    pub socket: Option<String>,
    /// Local offset from the rig or bone origin, meters.
    #[serde(default)]
    pub offset: [f32; 3],
    /// Minimum interval between accepted actions on this entity/row, seconds.
    #[serde(default)]
    pub cooldown: f32,
    /// Cosmetic distance limit from `NotifyView` (or animation LOD camera).
    #[serde(default)]
    pub max_distance: Option<f32>,
    /// Maximum crowd LOD tier (inclusive).
    #[serde(default)]
    pub lod_max: Option<usize>,
}
impl NotifyRow {
    /// A row with no filters, no socket, and zero offset.
    #[must_use]
    pub fn new(pattern: impl Into<String>, action: NotifyAction) -> Self {
        Self {
            r#match: pattern.into(),
            action,
            socket: None,
            offset: [0.0; 3],
            cooldown: 0.0,
            max_distance: None,
            lod_max: None,
        }
    }
    /// Whether the row accepts a notify name (case sensitive).
    #[must_use]
    pub fn matches(&self, name: &str) -> bool {
        self.r#match
            .strip_suffix('*')
            .map_or_else(|| name == self.r#match, |prefix| name.starts_with(prefix))
    }
}
/// A separate versioned notify binding asset; no existing animation format changes.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NotifyMap {
    /// Content-family version (required on disk).
    pub format_version: u32,
    /// Bindings in dispatch order; several may match one notify.
    pub rows: Vec<NotifyRow>,
}
/// Parse, version, validation, or editing failure.
#[derive(Debug, thiserror::Error)]
#[error("notify_map_invalid: {0}")]
pub struct NotifyMapError(
    /// Human-readable validation detail.
    pub String,
);
fn check_version(version: u32) -> Result<(), NotifyMapError> {
    if version == NOTIFY_MAP_VERSION {
        return Ok(());
    }
    let hint = if version > NOTIFY_MAP_VERSION {
        "upgrade the engine"
    } else {
        "no migrator for this version"
    };
    Err(NotifyMapError(format!(
        "unsupported format_version {version}; expected {NOTIFY_MAP_VERSION}; {hint}"
    )))
}
impl NotifyMap {
    /// A version-1 table, validated when installed or serialized.
    #[must_use]
    pub fn new(rows: Vec<NotifyRow>) -> Self {
        Self {
            format_version: NOTIFY_MAP_VERSION,
            rows,
        }
    }
    /// Validate without mutating the document.
    pub fn validate(&self) -> Result<(), NotifyMapError> {
        let fail = |s: &str| NotifyMapError(s.into());
        check_version(self.format_version)?;
        if self.rows.len() > MAX_NOTIFY_ROWS {
            return Err(fail("more than 256 rows"));
        }
        for row in &self.rows {
            let pattern = row.r#match.strip_suffix('*').unwrap_or(&row.r#match);
            if row.r#match.is_empty() || pattern.contains('*') || row.r#match.len() > 256 {
                return Err(fail("match must be an exact name or trailing-star prefix"));
            }
            let name = match &row.action {
                NotifyAction::Sound { event, bus } => {
                    if (event == "footstep_bank" && bus.is_some())
                        || bus.as_ref().is_some_and(|b| b.is_empty() || b.len() > 256)
                    {
                        return Err(fail("invalid sound bus"));
                    }
                    event
                }
                NotifyAction::Vfx { system, .. } => system,
                NotifyAction::Decal {
                    decal,
                    project_down_m,
                } => {
                    if !project_down_m.is_finite() || *project_down_m <= 0.0 {
                        return Err(fail("project_down_m must be finite and positive"));
                    }
                    decal
                }
                NotifyAction::CameraShake { preset, radius } => {
                    if !radius.is_finite() || *radius <= 0.0 {
                        return Err(fail("radius must be finite and positive"));
                    }
                    preset
                }
                NotifyAction::Event { name } => {
                    if row.lod_max.is_some()
                        || row.max_distance.is_some()
                        || row.socket.is_some()
                        || row.offset != [0.0; 3]
                    {
                        return Err(fail(
                            "Event rows cannot depend on presentation filters or sockets",
                        ));
                    }
                    name
                }
            };
            if name.is_empty()
                || name.len() > 256
                || row.socket.as_ref().is_some_and(|s| s.is_empty() || s.len() > 256)
            {
                return Err(fail("invalid action or socket name"));
            }
            if !row.offset.iter().all(|v| v.is_finite())
                || !row.cooldown.is_finite()
                || row.cooldown < 0.0
                || row.max_distance.is_some_and(|v| !v.is_finite() || v < 0.0)
            {
                return Err(fail(
                    "offset, cooldown and distance must be finite and nonnegative where applicable",
                ));
            }
        }
        Ok(())
    }
    /// Parse bounded, untrusted RON and validate it.
    pub fn from_ron(text: &str) -> Result<Self, NotifyMapError> {
        if text.len() > 256 * 1024 {
            return Err(NotifyMapError("document exceeds 256 KiB".into()));
        }
        if let Ok(version) = regia_core::version::peek_ron_version(text) {
            check_version(version)?;
        }
        let map: Self = ron::from_str(text).map_err(|e| NotifyMapError(e.to_string()))?;
        map.validate()?;
        Ok(map)
    }
    /// Serialize a validated map.
    pub fn to_ron(&self) -> Result<String, NotifyMapError> {
        self.validate()?;
        let text = ron::ser::to_string_pretty(self, regia_core::ron_pretty())
            .map_err(|e| NotifyMapError(e.to_string()))?;
        if text.len() > 256 * 1024 {
            return Err(NotifyMapError("serialized document exceeds 256 KiB".into()));
        }
        Ok(text)
    }
}
/// A character's map selection; absent means the project default.
#[derive(Component, Reflect, Clone, Debug, Default, PartialEq, Eq)]
#[reflect(Component, Default)]
pub struct NotifyBindings {
    /// Name/path registered in `NotifyMaps`.
    pub map: String,
}
/// An explicit LOD tier for characters outside the crowd system; crowd membership takes priority.
#[derive(Component, Reflect, Clone, Copy, Debug, Default)]
#[reflect(Component, Default)]
pub struct NotifyLod(
    /// Current tier, zero for the nearest tier.
    pub usize,
);
/// Loaded maps with bounded per-map undo journals.
#[derive(Resource, Default)]
pub struct NotifyMaps {
    /// Project map for characters without `NotifyBindings`.
    pub default: Option<String>,
    entries: BTreeMap<String, (u64, Arc<NotifyMap>)>,
    undo: BTreeMap<String, VecDeque<Arc<NotifyMap>>>,
    revision: u64,
}
impl NotifyMaps {
    /// Register a validated map atomically; existing map is retained for up to 16 undo steps.
    pub fn insert(&mut self, name: impl Into<String>, map: NotifyMap) -> Result<(), NotifyMapError> {
        map.validate()?;
        let name = name.into();
        if name.is_empty() || name.len() > 1024 {
            return Err(NotifyMapError("invalid map name".into()));
        }
        self.revision = self.revision.wrapping_add(1);
        if let Some((_, old)) = self.entries.insert(name.clone(), (self.revision, Arc::new(map))) {
            let undo = self.undo.entry(name).or_default();
            if undo.len() == 16 {
                undo.pop_front();
            }
            undo.push_back(old);
        }
        Ok(())
    }
    /// Unregister a map and its runtime undo history. Clears the default if it names this map.
    pub fn remove(&mut self, name: &str) {
        self.entries.remove(name);
        self.undo.remove(name);
        if self.default.as_deref() == Some(name) {
            self.default = None;
        }
    }
    /// Loaded map by name.
    #[must_use]
    pub fn get(&self, name: &str) -> Option<&NotifyMap> {
        self.entries.get(name).map(|(_, map)| map.as_ref())
    }
    /// Registered names in lexical order.
    pub fn names(&self) -> impl Iterator<Item = &str> {
        self.entries.keys().map(String::as_str)
    }
    /// Restore the previous validated map, without creating a redo entry.
    pub fn undo(&mut self, name: &str) -> Result<(), NotifyMapError> {
        let old = self
            .undo
            .get_mut(name)
            .and_then(VecDeque::pop_back)
            .ok_or_else(|| NotifyMapError("no undo history".into()))?;
        self.revision = self.revision.wrapping_add(1);
        self.entries.insert(name.into(), (self.revision, old));
        Ok(())
    }
}
/// Schema identity including nested row fields and every action payload.
#[must_use]
pub fn notify_map_schema_fingerprint() -> String {
    use regia_core::schema::{
        join_field_lists, serde_field_names, serde_variant_names, serde_variant_shapes,
    };
    join_field_lists(&[
        serde_field_names::<NotifyMap>(),
        serde_field_names::<NotifyRow>(),
        serde_variant_names::<NotifyAction>(),
        serde_variant_shapes::<NotifyAction>(),
    ])
}
