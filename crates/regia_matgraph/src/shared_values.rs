// SPDX-License-Identifier: MPL-2.0
//! Runtime registry and ECS systems for project-wide shared material values (MAT-07, ADR-14897).
//!
//! Game code, the editor, and the agent protocol interact with [`SharedMaterialValues`] to
//! register `.matparams.ron` sets, update individual scalar/vector/color entries by name or
//! stable [`SharedEntryId`], and reset runtime overrides back to asset defaults.
//!
//! Each registered set carries a [`SharedParamScope`]:
//! - [`SharedParamScope::Project`]: persists across level reloads.
//! - [`SharedParamScope::Level`]: resets to asset defaults whenever [`LevelLoaded`] fires.
//!
//! Dirty sets are pushed to [`regia_render::FrameRenderer`] once per frame by
//! [`sync_shared_material_values`]. Frames with no value edits perform zero GPU uploads and
//! trigger no shader recompilation. Shared values are visual-only; deterministic gameplay
//! simulation must never read them back from the renderer.

use std::collections::{BTreeMap, HashSet};

use regia_app::prelude::*;
use regia_render::{FrameRenderer, RuntimeRenderer, SharedParamTableError};
use regia_scene::level::LevelLoaded;
use serde::{Deserialize, Serialize};

use crate::format::{Node, ParamRange, ParamValue, ValueType};
use crate::param_set::{MaterialParamSet, ParamSetError};

/// Reset timing of a registered shared material parameter set.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize, Reflect)]
#[reflect(Default)]
pub enum SharedParamScope {
    /// One live copy for the whole running game; keeps runtime values across level reloads.
    #[default]
    Project,
    /// Resets runtime overrides back to asset defaults whenever a level loads or reloads.
    Level,
}

impl SharedParamScope {
    /// Lowercase protocol name (`"project"` or `"level"`).
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Project => "project",
            Self::Level => "level",
        }
    }

    /// Parses `"project"` or `"level"`.
    #[must_use]
    pub fn parse(text: &str) -> Option<Self> {
        match text {
            "project" => Some(Self::Project),
            "level" => Some(Self::Level),
            _ => None,
        }
    }
}

/// Stable runtime identifier of one registered shared parameter set.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct SharedSetId(pub u32);

/// Stable runtime identifier of one entry inside a registered shared parameter set.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct SharedEntryId {
    /// Owning set identifier.
    pub set: SharedSetId,
    /// Zero-based slot index within the set.
    pub slot: u32,
}

/// Reflected component attaching a level-scoped `.matparams.ron` set to a level entity.
///
/// When the level loads or reloads, sets referenced by this component are registered with
/// [`SharedParamScope::Level`] and reset to their asset defaults.
#[derive(Component, Reflect, Clone, Debug, Default, PartialEq, Eq)]
#[reflect(Component, Default)]
pub struct LevelSharedParamSet {
    /// Project-relative path to a `.matparams.ron` asset (`assets/...`).
    #[reflect(@regia_ecs::attrs::AssetFilter("*.matparams.ron"))]
    pub path: String,
}

impl LevelSharedParamSet {
    /// Creates a level-scoped shared parameter set binding for `path`.
    #[must_use]
    pub fn new(path: impl Into<String>) -> Self {
        Self { path: path.into() }
    }
}

/// Errors returned by [`SharedMaterialValues`] operations.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum SharedValueError {
    /// No registered set matches the given key.
    #[error("unknown shared material value set `{0}`")]
    UnknownSet(String),
    /// The set exists but has no entry with the given name.
    #[error("unknown shared material value `{entry}` in set `{set}`")]
    UnknownEntry {
        /// Set key.
        set: String,
        /// Entry name.
        entry: String,
    },
    /// No live entry corresponds to the given [`SharedEntryId`].
    #[error("unknown shared material value entry id ({}, slot {})", .0.set.0, .0.slot)]
    UnknownEntryId(SharedEntryId),
    /// Caller supplied a value whose component type does not match the entry's declared type.
    #[error("type mismatch for shared material value `{set}.{entry}`: expected {expected:?}, got {got:?}")]
    TypeMismatch {
        /// Set key.
        set: String,
        /// Entry name.
        entry: String,
        /// Declared value type.
        expected: ValueType,
        /// Supplied value type.
        got: ValueType,
    },
    /// Value contained NaN or infinity.
    #[error("shared material value `{set}.{entry}` must be finite")]
    NonFinite {
        /// Set key.
        set: String,
        /// Entry name.
        entry: String,
    },
    /// The `.matparams.ron` asset failed validation.
    #[error("invalid shared parameter set: {0}")]
    InvalidSet(String),
    /// The renderer's 16 KiB shared-parameter uniform table is full.
    #[error(transparent)]
    TableFull(#[from] SharedParamTableError),
}

impl From<ParamSetError> for SharedValueError {
    fn from(err: ParamSetError) -> Self {
        Self::InvalidSet(err.to_string())
    }
}

/// Summary of one registered set returned by [`SharedMaterialValues::list_sets`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SharedSetSummary {
    /// Stable runtime set identifier.
    pub id: SharedSetId,
    /// Canonical key (project-relative `.matparams.ron` path or set name).
    pub key: String,
    /// Display name from the asset.
    pub name: String,
    /// Reset scope.
    pub scope: SharedParamScope,
    /// Number of entries in the set.
    pub entry_count: usize,
    /// Monotonic edit counter for this set.
    pub revision: u64,
}

/// Snapshot of one entry inside a registered set.
#[derive(Clone, Debug, PartialEq)]
pub struct SharedEntrySnapshot {
    /// Entry name.
    pub name: String,
    /// Zero-based slot index.
    pub slot: usize,
    /// Current runtime value.
    pub value: ParamValue,
    /// Declared default value from the asset.
    pub default_value: ParamValue,
    /// True when runtime value has been overridden away from default.
    pub overridden: bool,
    /// Optional editor category.
    pub category: String,
    /// Optional editor tooltip.
    pub tooltip: String,
    /// Optional clamping range.
    pub range: Option<ParamRange>,
}

struct LiveSet {
    id: SharedSetId,
    key: String,
    scope: SharedParamScope,
    asset: MaterialParamSet,
    live: Vec<ParamValue>,
    overridden: Vec<bool>,
    name_to_slot: BTreeMap<String, usize>,
    dirty: bool,
    revision: u64,
}

impl LiveSet {
    fn packed_vec4s(&self) -> Vec<[f32; 4]> {
        self.live.iter().map(|v| v.to_vec4()).collect()
    }
}

/// World resource holding live project-wide and level-scoped shared material values.
#[derive(Resource, Default)]
pub struct SharedMaterialValues {
    sets: BTreeMap<String, LiveSet>,
    id_to_key: BTreeMap<SharedSetId, String>,
    removed_keys: Vec<String>,
    next_id: u32,
    logged_unknown_sets: HashSet<String>,
    logged_unknown_entries: HashSet<(String, String)>,
}

impl SharedMaterialValues {
    /// Creates an empty registry.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Registers (or replaces) a shared parameter set under `key` with the given `scope`.
    ///
    /// Preserves existing runtime overrides for entries that keep their name and type when
    /// updating an already-registered set.
    ///
    /// # Errors
    ///
    /// Returns [`SharedValueError::InvalidSet`] if `asset.validate()` fails.
    pub fn register_set(
        &mut self,
        key: impl Into<String>,
        asset: MaterialParamSet,
        scope: SharedParamScope,
    ) -> Result<SharedSetId, SharedValueError> {
        asset.validate()?;
        let key = key.into();
        let mut name_to_slot = BTreeMap::new();
        for (slot, decl) in asset.params.iter().enumerate() {
            name_to_slot.insert(decl.name.clone(), slot);
        }

        if let Some(existing) = self.sets.get_mut(&key) {
            let mut live = Vec::with_capacity(asset.params.len());
            let mut overridden = Vec::with_capacity(asset.params.len());
            for decl in &asset.params {
                if let Some(&old_slot) = existing.name_to_slot.get(&decl.name)
                    && old_slot < existing.live.len()
                    && existing.overridden[old_slot]
                    && existing.live[old_slot].value_type() == decl.value.value_type()
                {
                    live.push(existing.live[old_slot]);
                    overridden.push(true);
                } else {
                    live.push(decl.value);
                    overridden.push(false);
                }
            }
            existing.scope = scope;
            existing.asset = asset;
            existing.live = live;
            existing.overridden = overridden;
            existing.name_to_slot = name_to_slot;
            existing.dirty = true;
            existing.revision = existing.revision.wrapping_add(1);
            return Ok(existing.id);
        }

        self.next_id = self.next_id.wrapping_add(1);
        let id = SharedSetId(self.next_id);
        let live: Vec<ParamValue> = asset.params.iter().map(|p| p.value).collect();
        let overridden = vec![false; live.len()];
        self.id_to_key.insert(id, key.clone());
        self.sets.insert(
            key.clone(),
            LiveSet {
                id,
                key,
                scope,
                asset,
                live,
                overridden,
                name_to_slot,
                dirty: true,
                revision: 1,
            },
        );
        Ok(id)
    }

    /// Updates a registered set's defaults from an edited asset (editor live edit).
    ///
    /// Entries without runtime overrides immediately adopt the new default value and mark the
    /// set dirty for the next frame's GPU upload, without recompiling any material graph.
    ///
    /// # Errors
    ///
    /// Returns [`SharedValueError::InvalidSet`] or [`SharedValueError::UnknownSet`].
    pub fn apply_asset_defaults(
        &mut self,
        key: &str,
        asset: MaterialParamSet,
    ) -> Result<(), SharedValueError> {
        let Some(scope) = self.scope(key) else {
            return Err(SharedValueError::UnknownSet(key.to_string()));
        };
        self.register_set(key, asset, scope)?;
        Ok(())
    }

    /// Renames an entry in-place while preserving its slot index, [`SharedEntryId`], and live
    /// runtime value.
    ///
    /// # Errors
    ///
    /// Returns [`SharedValueError::UnknownSet`], [`SharedValueError::UnknownEntry`], or
    /// [`SharedValueError::InvalidSet`] if `new_name` is empty or already exists in the set.
    pub fn rename_entry_live(
        &mut self,
        set: &str,
        old_name: &str,
        new_name: &str,
    ) -> Result<(), SharedValueError> {
        if new_name.is_empty() {
            return Err(SharedValueError::InvalidSet(
                "parameter name must not be empty".into(),
            ));
        }
        let Some(live_set) = self.sets.get_mut(set) else {
            return Err(SharedValueError::UnknownSet(set.to_string()));
        };
        let Some(&slot) = live_set.name_to_slot.get(old_name) else {
            return Err(SharedValueError::UnknownEntry {
                set: set.to_string(),
                entry: old_name.to_string(),
            });
        };
        if old_name == new_name {
            return Ok(());
        }
        if live_set.name_to_slot.contains_key(new_name) {
            return Err(SharedValueError::InvalidSet(format!(
                "duplicate parameter `{new_name}`"
            )));
        }
        live_set.name_to_slot.remove(old_name);
        live_set.name_to_slot.insert(new_name.to_string(), slot);
        if let Some(decl) = live_set.asset.params.get_mut(slot) {
            decl.name = new_name.to_string();
        }
        live_set.revision = live_set.revision.wrapping_add(1);
        Ok(())
    }

    /// Changes the reset scope (`Project` or `Level`) of an already-registered set.
    ///
    /// # Errors
    ///
    /// Returns [`SharedValueError::UnknownSet`] if `key` is not registered.
    pub fn set_scope(&mut self, key: &str, scope: SharedParamScope) -> Result<(), SharedValueError> {
        let Some(live_set) = self.sets.get_mut(key) else {
            return Err(SharedValueError::UnknownSet(key.to_string()));
        };
        live_set.scope = scope;
        Ok(())
    }

    /// Returns the reset scope of `key`, if registered.
    #[must_use]
    pub fn scope(&self, key: &str) -> Option<SharedParamScope> {
        self.sets.get(key).map(|s| s.scope)
    }

    /// Returns the stable [`SharedEntryId`] for `(set, entry)`.
    ///
    /// # Errors
    ///
    /// Returns [`SharedValueError::UnknownSet`] or [`SharedValueError::UnknownEntry`].
    pub fn entry_id(&self, set: &str, entry: &str) -> Result<SharedEntryId, SharedValueError> {
        let Some(live_set) = self.sets.get(set) else {
            return Err(SharedValueError::UnknownSet(set.to_string()));
        };
        let Some(&slot) = live_set.name_to_slot.get(entry) else {
            return Err(SharedValueError::UnknownEntry {
                set: set.to_string(),
                entry: entry.to_string(),
            });
        };
        Ok(SharedEntryId {
            set: live_set.id,
            slot: u32::try_from(slot).unwrap_or(0),
        })
    }

    /// Sets one runtime entry by set key and entry name.
    ///
    /// Unknown set or entry names return an error without panicking and log a warning once per
    /// name. Type mismatches (for example passing a scalar to a color/vec4 entry) and non-finite
    /// floats are rejected with an error.
    ///
    /// # Errors
    ///
    /// Returns [`SharedValueError`].
    pub fn set(&mut self, set: &str, entry: &str, value: ParamValue) -> Result<(), SharedValueError> {
        if !value.is_finite() {
            return Err(SharedValueError::NonFinite {
                set: set.to_string(),
                entry: entry.to_string(),
            });
        }
        let Some(live_set) = self.sets.get_mut(set) else {
            if self.logged_unknown_sets.insert(set.to_string()) {
                tracing::warn!(
                    target: "regia_matgraph",
                    set,
                    "attempted to set entry on unknown shared material value set"
                );
            }
            return Err(SharedValueError::UnknownSet(set.to_string()));
        };
        let Some(&slot) = live_set.name_to_slot.get(entry) else {
            let pair = (set.to_string(), entry.to_string());
            if self.logged_unknown_entries.insert(pair) {
                tracing::warn!(
                    target: "regia_matgraph",
                    set,
                    entry,
                    "attempted to set unknown entry on shared material value set"
                );
            }
            return Err(SharedValueError::UnknownEntry {
                set: set.to_string(),
                entry: entry.to_string(),
            });
        };
        let expected = live_set.asset.params[slot].value.value_type();
        let got = value.value_type();
        if expected != got {
            return Err(SharedValueError::TypeMismatch {
                set: set.to_string(),
                entry: entry.to_string(),
                expected,
                got,
            });
        }
        let coerced = coerce_color_variant(live_set.asset.params[slot].value, value);
        if live_set.live[slot].to_vec4().map(f32::to_bits) != coerced.to_vec4().map(f32::to_bits) {
            live_set.live[slot] = coerced;
            live_set.dirty = true;
            live_set.revision = live_set.revision.wrapping_add(1);
        }
        live_set.overridden[slot] = true;
        Ok(())
    }

    /// Sets one runtime entry by its stable [`SharedEntryId`].
    ///
    /// # Errors
    ///
    /// Returns [`SharedValueError`].
    pub fn set_by_id(&mut self, id: SharedEntryId, value: ParamValue) -> Result<(), SharedValueError> {
        let Some(key) = self.id_to_key.get(&id.set).cloned() else {
            return Err(SharedValueError::UnknownEntryId(id));
        };
        let Some(live_set) = self.sets.get_mut(&key) else {
            return Err(SharedValueError::UnknownEntryId(id));
        };
        let slot = id.slot as usize;
        let Some(decl) = live_set.asset.params.get(slot) else {
            return Err(SharedValueError::UnknownEntryId(id));
        };
        if !value.is_finite() {
            return Err(SharedValueError::NonFinite {
                set: key,
                entry: decl.name.clone(),
            });
        }
        let expected = decl.value.value_type();
        let got = value.value_type();
        if expected != got {
            return Err(SharedValueError::TypeMismatch {
                set: key,
                entry: decl.name.clone(),
                expected,
                got,
            });
        }
        let coerced = coerce_color_variant(decl.value, value);
        if live_set.live[slot].to_vec4().map(f32::to_bits) != coerced.to_vec4().map(f32::to_bits) {
            live_set.live[slot] = coerced;
            live_set.dirty = true;
            live_set.revision = live_set.revision.wrapping_add(1);
        }
        live_set.overridden[slot] = true;
        Ok(())
    }

    /// Reads the current runtime value of `(set, entry)`.
    ///
    /// # Errors
    ///
    /// Returns [`SharedValueError::UnknownSet`] or [`SharedValueError::UnknownEntry`].
    pub fn get(&self, set: &str, entry: &str) -> Result<ParamValue, SharedValueError> {
        let Some(live_set) = self.sets.get(set) else {
            return Err(SharedValueError::UnknownSet(set.to_string()));
        };
        let Some(&slot) = live_set.name_to_slot.get(entry) else {
            return Err(SharedValueError::UnknownEntry {
                set: set.to_string(),
                entry: entry.to_string(),
            });
        };
        Ok(live_set.live[slot])
    }

    /// Returns a snapshot of every entry in `set`, in slot order.
    ///
    /// # Errors
    ///
    /// Returns [`SharedValueError::UnknownSet`] if `set` is not registered.
    pub fn entries(&self, set: &str) -> Result<Vec<SharedEntrySnapshot>, SharedValueError> {
        let Some(live_set) = self.sets.get(set) else {
            return Err(SharedValueError::UnknownSet(set.to_string()));
        };
        Ok(live_set
            .asset
            .params
            .iter()
            .enumerate()
            .map(|(slot, decl)| SharedEntrySnapshot {
                name: decl.name.clone(),
                slot,
                value: live_set.live[slot],
                default_value: decl.value,
                overridden: live_set.overridden[slot],
                category: decl.category.clone(),
                tooltip: decl.tooltip.clone(),
                range: decl.range,
            })
            .collect())
    }

    /// Returns the declared [`MaterialParamSet`] asset for `key`, if registered.
    #[must_use]
    pub fn asset(&self, key: &str) -> Option<&MaterialParamSet> {
        self.sets.get(key).map(|s| &s.asset)
    }

    /// Resets every entry of `set` back to its declared asset default.
    ///
    /// # Errors
    ///
    /// Returns [`SharedValueError::UnknownSet`] if `set` is not registered.
    pub fn reset_set(&mut self, set: &str) -> Result<(), SharedValueError> {
        let Some(live_set) = self.sets.get_mut(set) else {
            return Err(SharedValueError::UnknownSet(set.to_string()));
        };
        let mut changed = false;
        for (slot, decl) in live_set.asset.params.iter().enumerate() {
            if live_set.live[slot].to_vec4().map(f32::to_bits) != decl.value.to_vec4().map(f32::to_bits) {
                live_set.live[slot] = decl.value;
                changed = true;
            }
            live_set.overridden[slot] = false;
        }
        if changed {
            live_set.dirty = true;
            live_set.revision = live_set.revision.wrapping_add(1);
        }
        Ok(())
    }

    /// Resets every [`SharedParamScope::Level`] set to its declared defaults; leaves
    /// [`SharedParamScope::Project`] sets untouched. Returns the number of level-scoped sets reset.
    pub fn reset_level_sets(&mut self) -> usize {
        let mut count = 0usize;
        for live_set in self.sets.values_mut() {
            if live_set.scope != SharedParamScope::Level {
                continue;
            }
            count += 1;
            let mut changed = false;
            for (slot, decl) in live_set.asset.params.iter().enumerate() {
                if live_set.live[slot].to_vec4().map(f32::to_bits) != decl.value.to_vec4().map(f32::to_bits) {
                    live_set.live[slot] = decl.value;
                    changed = true;
                }
                live_set.overridden[slot] = false;
            }
            if changed {
                live_set.dirty = true;
                live_set.revision = live_set.revision.wrapping_add(1);
            }
        }
        count
    }

    /// Removes `key` from the live registry and schedules its removal from the renderer.
    pub fn remove_set(&mut self, key: &str) -> bool {
        let Some(removed) = self.sets.remove(key) else {
            return false;
        };
        self.id_to_key.remove(&removed.id);
        self.removed_keys.push(key.to_string());
        true
    }

    /// Lists all registered sets in deterministic key order.
    #[must_use]
    pub fn list_sets(&self) -> Vec<SharedSetSummary> {
        self.sets
            .values()
            .map(|s| SharedSetSummary {
                id: s.id,
                key: s.key.clone(),
                name: s.asset.name.clone(),
                scope: s.scope,
                entry_count: s.asset.params.len(),
                revision: s.revision,
            })
            .collect()
    }

    /// Clones every registered [`MaterialParamSet`] keyed by set path/name for graph compilation.
    #[must_use]
    pub fn param_sets_map(&self) -> BTreeMap<String, MaterialParamSet> {
        self.sets
            .iter()
            .map(|(k, v)| (k.clone(), v.asset.clone()))
            .collect()
    }

    /// Pushes only dirty sets and pending removals to `renderer`.
    ///
    /// Returns the number of dirty sets written. Steady frames with no edits do zero work.
    ///
    /// # Errors
    ///
    /// Returns [`SharedValueError::TableFull`] if the renderer's shared parameter table cannot
    /// fit a newly registered set.
    pub fn sync_to_renderer(&mut self, renderer: &mut FrameRenderer) -> Result<usize, SharedValueError> {
        for removed in self.removed_keys.drain(..) {
            renderer.remove_shared_param_set(&removed);
        }
        let mut synced = 0usize;
        for live_set in self.sets.values_mut() {
            if !live_set.dirty {
                continue;
            }
            let packed = live_set.packed_vec4s();
            renderer.set_shared_param_set(&live_set.key, &packed)?;
            live_set.dirty = false;
            synced += 1;
        }
        Ok(synced)
    }
}

/// Keeps `ParamValue::Color` when the declared parameter is `Color` and caller passed `Vec3`.
fn coerce_color_variant(declared: ParamValue, incoming: ParamValue) -> ParamValue {
    match (declared, incoming) {
        (ParamValue::Color(_), ParamValue::Vec3(rgb)) => ParamValue::Color(rgb),
        _ => incoming,
    }
}

/// Converts a [`ParamValue`] into the matching constant [`Node`] for `ty` (used when replacing a
/// deleted shared parameter with its last default value).
#[must_use]
pub fn param_value_to_constant_node(value: ParamValue, ty: ValueType) -> Node {
    let v = value.to_vec4();
    match ty {
        ValueType::Float => Node::Float(v[0]),
        ValueType::Vec2 => Node::Vec2([v[0], v[1]]),
        ValueType::Vec3 => Node::Vec3([v[0], v[1], v[2]]),
        ValueType::Vec4 => Node::Vec4(v),
    }
}

/// `PostUpdate`: resets every [`SharedParamScope::Level`] set back to its asset defaults when a
/// level loads or reloads ([`LevelLoaded`]).
pub fn reset_level_shared_values(
    mut shared: ResMut<SharedMaterialValues>,
    mut loaded: MessageReader<LevelLoaded>,
) {
    if loaded.read().count() > 0 {
        shared.reset_level_sets();
    }
}

/// `PostUpdate`: pushes dirty shared material parameter sets into [`RuntimeRenderer`].
#[tracing::instrument(skip_all)]
pub fn sync_shared_material_values(
    mut shared: ResMut<SharedMaterialValues>,
    renderer: Option<ResMut<RuntimeRenderer>>,
) {
    let Some(mut renderer) = renderer else {
        return;
    };
    if let Err(err) = shared.sync_to_renderer(&mut renderer.0) {
        tracing::warn!(target: "regia_matgraph", %err, "shared material values sync failed");
    }
}
