// SPDX-License-Identifier: MPL-2.0
//! Named effect inputs on a `.vfx.ron` v9 effect (ADR-15107).
//!
//! An effect declares inputs on [`crate::format::SystemModule::parameters`] and binds them to
//! module fields with [`crate::format::SystemModule::param_bindings`]. Each live copy keeps three
//! layers, highest first: a runtime write (never saved; dropped when the copy returns to the
//! pool), a placed override (saved with the level, ADR-15125), and the asset default. A write whose name or kind
//! no longer matches the asset is kept as an orphan: it is not applied, and it can be removed.
//!
//! Float writes clamp to the input's saved range. Non-finite writes are refused and the stored
//! value stays. Spawn and init targets are read when a particle is born; update and render targets
//! are read on every step.

use std::collections::BTreeMap;

use regia_scene::effect_inputs::{
    EffectInputOverrides, SavedEffectInput, SavedEffectInputKind, SavedEffectKey,
};

use crate::format::{
    ColorKey, EmitterDef, FloatKey, RangeDef, SpawnMode, VfxParamBinding, VfxParamDef, VfxParamValue,
    VfxSystemDef,
};
use crate::probe::apply_param_overrides;

/// Most named inputs one effect may declare.
pub const MAX_INPUTS: usize = 64;

/// Most keys on one curve input. Other curves in the file are not capped here.
pub const MAX_CURVE_KEYS: usize = 256;

/// Most bytes in an input name.
pub const MAX_NAME_LEN: usize = 64;

/// Float targets a binding may name. A spawn or init target is sampled when a particle is born.
pub const FLOAT_TARGETS: &[&str] = &[
    "spawn.rate",
    "spawn.count_scale",
    "spawn.burst",
    "init.size",
    "init.lifetime",
    "update.drag",
    "update.gravity_y",
    "render.alpha_scale",
    "render.emissive",
];

/// Color targets a binding may name.
pub const COLOR_TARGETS: &[&str] = &["init.color"];

/// Curve targets a binding may name.
pub const CURVE_TARGETS: &[&str] = &["update.size_over_life"];

/// Which simulation stage reads a bindable field.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InputStage {
    /// Read when a particle is spawned (`spawn.*`).
    Spawn,
    /// Read when a particle is born (`init.*`).
    Init,
    /// Read on every step (`update.*`).
    Update,
    /// Read on every step (`render.*`).
    Render,
}

impl InputStage {
    /// Stable name used by the agent (`spawn`, `init`, `update`, `render`).
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::Spawn => "spawn",
            Self::Init => "init",
            Self::Update => "update",
            Self::Render => "render",
        }
    }
}

/// Which override layer a stored value belongs to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OverrideLayer {
    /// A runtime write. Never saved. Cleared when the copy returns to the pool.
    Runtime,
    /// A per-copy override. Not part of the effect asset.
    Placed,
}

impl OverrideLayer {
    /// Stable name (`runtime` or `placed`).
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::Runtime => "runtime",
            Self::Placed => "placed",
        }
    }
}

/// Why an input write or authoring edit was refused. [`Self::code`] is the agent reason stem.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InputError {
    /// No input has that name.
    UnknownInput,
    /// The value's kind is not the input's kind, or the target does not take that kind.
    KindMismatch,
    /// A float, color channel, curve key or blend time is not finite.
    NonFinite,
    /// The effect already has [`MAX_INPUTS`] inputs, or a curve has more than [`MAX_CURVE_KEYS`] keys.
    TooMany,
    /// The name is empty, too long, uses a character outside the name set, or is already used.
    BadName,
    /// The field path is not bindable, or the emitter does not have that field in a writable form.
    BadTarget,
    /// A blend duration is negative, or an order carries no value.
    BadValue,
}

impl InputError {
    /// Lowercase reason stem (`unknown_input`, `kind_mismatch`, ...).
    #[must_use]
    pub fn code(self) -> &'static str {
        match self {
            Self::UnknownInput => "unknown_input",
            Self::KindMismatch => "kind_mismatch",
            Self::NonFinite => "non_finite",
            Self::TooMany => "too_many",
            Self::BadName => "bad_name",
            Self::BadTarget => "bad_target",
            Self::BadValue => "bad_value",
        }
    }

    /// A short explanation safe to show to an agent.
    #[must_use]
    pub fn message(self) -> &'static str {
        match self {
            Self::UnknownInput => "no effect input has that name",
            Self::KindMismatch => "the value kind does not match the effect input",
            Self::NonFinite => "effect input values must be finite",
            Self::TooMany => "the effect input cap was reached",
            Self::BadName => {
                "the effect input name is empty, too long, duplicate, or uses a disallowed character"
            }
            Self::BadTarget => "that field is not a bindable effect-input target",
            Self::BadValue => "the effect input value is missing or out of range",
        }
    }
}

/// An override that no longer matches an input by name and kind. It is stored and not applied.
#[derive(Clone, Debug, PartialEq)]
pub struct OrphanInput {
    /// The name the override was stored under.
    pub name: String,
    /// The stored value.
    pub value: VfxParamValue,
    /// Which layer it came from.
    pub layer: OverrideLayer,
}

/// One float blend toward `to` over `duration` seconds. The sample is linear in time.
#[derive(Clone, Debug, PartialEq)]
pub struct FloatBlend {
    /// Input name. The input must be a float.
    pub input: String,
    /// Value at elapsed 0, the resolved float when the blend started.
    pub from: f32,
    /// Value at elapsed == duration.
    pub to: f32,
    /// Length in seconds. Zero means the write lands immediately.
    pub duration: f32,
    /// Seconds advanced so far, clamped to `duration`.
    pub elapsed: f32,
}

impl FloatBlend {
    /// Linear sample. At `elapsed >= duration` the result is `to`.
    #[must_use]
    pub fn sample(&self) -> f32 {
        if self.duration <= 0.0 || self.elapsed >= self.duration {
            self.to
        } else {
            let t = self.elapsed / self.duration;
            self.from + (self.to - self.from) * t
        }
    }
}

/// One key on an input track. Float and color keys interpolate; a curve key is a whole value.
#[derive(Clone, Debug, PartialEq)]
pub struct InputTrackKey {
    /// Time in seconds along the track.
    pub t: f64,
    /// Value at `t`.
    pub value: VfxParamValue,
}

/// A logic or sequence order applied to the runtime layer.
#[derive(Clone, Debug, PartialEq)]
pub struct InputOrder {
    /// Input name.
    pub input: String,
    /// When true, the runtime layer (and a runtime orphan of this name) is cleared.
    pub clear: bool,
    /// A float write. An integer converted at the logic boundary arrives as a float.
    pub number: Option<f32>,
    /// A color write, linear RGBA.
    pub color: Option<[f32; 4]>,
    /// Blend length for a float write. Zero writes at once. Ignored for colors.
    pub blend_seconds: f32,
}

/// The three layers of one effect copy, plus orphans and in-flight float blends.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct EffectInputState {
    defaults: Vec<VfxParamDef>,
    runtime: BTreeMap<String, VfxParamValue>,
    placed: BTreeMap<String, VfxParamValue>,
    orphans: Vec<OrphanInput>,
    blends: Vec<FloatBlend>,
}

impl EffectInputState {
    /// Layers for `def`: defaults copied from the asset, no overrides.
    #[must_use]
    pub fn from_def(def: &VfxSystemDef) -> Self {
        Self {
            defaults: def.system.parameters.clone(),
            ..Self::default()
        }
    }

    /// Declared inputs, in file order.
    #[must_use]
    pub fn defaults(&self) -> &[VfxParamDef] {
        &self.defaults
    }

    /// The declared input named `name`.
    #[must_use]
    pub fn param(&self, name: &str) -> Option<&VfxParamDef> {
        self.defaults.iter().find(|p| p.name == name)
    }

    /// Runtime value, if that layer holds `name`.
    #[must_use]
    pub fn runtime(&self, name: &str) -> Option<&VfxParamValue> {
        self.runtime.get(name)
    }

    /// Placed override, if that layer holds `name`.
    #[must_use]
    pub fn placed(&self, name: &str) -> Option<&VfxParamValue> {
        self.placed.get(name)
    }

    /// A copy of the placed layer, for an undo snapshot.
    #[must_use]
    pub fn placed_snapshot(&self) -> BTreeMap<String, VfxParamValue> {
        self.placed.clone()
    }

    /// Orphans, in the order they were set aside.
    #[must_use]
    pub fn orphans(&self) -> &[OrphanInput] {
        &self.orphans
    }

    /// In-flight float blends.
    #[must_use]
    pub fn blends(&self) -> &[FloatBlend] {
        &self.blends
    }

    /// Resolved value: an active blend, else runtime, else placed, else the asset default.
    /// Orphans are not resolved.
    #[must_use]
    pub fn resolved(&self, name: &str) -> Option<VfxParamValue> {
        if let Some(blend) = self.blends.iter().find(|b| b.input == name) {
            return Some(VfxParamValue::Float(blend.sample()));
        }
        if let Some(value) = self.runtime.get(name) {
            return Some(value.clone());
        }
        if let Some(value) = self.placed.get(name) {
            return Some(value.clone());
        }
        self.param(name).map(|p| p.default.clone())
    }

    /// Writes `value` on the runtime layer. A non-finite value or a kind mismatch leaves the
    /// stored value as it was. An in-flight blend of this input is cancelled.
    ///
    /// # Errors
    ///
    /// [`InputError::UnknownInput`], [`InputError::KindMismatch`], [`InputError::NonFinite`],
    /// [`InputError::TooMany`].
    pub fn set_runtime(&mut self, name: &str, value: VfxParamValue) -> Result<(), InputError> {
        self.store(OverrideLayer::Runtime, name, value)
    }

    /// Writes `value` on the placed layer. See [`Self::set_runtime`] for the refusal rules.
    ///
    /// # Errors
    ///
    /// [`InputError::UnknownInput`], [`InputError::KindMismatch`], [`InputError::NonFinite`],
    /// [`InputError::TooMany`].
    pub fn set_placed(&mut self, name: &str, value: VfxParamValue) -> Result<(), InputError> {
        self.store(OverrideLayer::Placed, name, value)
    }

    /// Drops the runtime value of `name`. Clearing a known input that has no runtime value
    /// succeeds. A runtime orphan of that name is removed.
    ///
    /// # Errors
    ///
    /// [`InputError::UnknownInput`] when neither the asset nor a runtime orphan has `name`.
    pub fn clear_runtime(&mut self, name: &str) -> Result<(), InputError> {
        self.clear_layer(OverrideLayer::Runtime, name)
    }

    /// Drops the placed value of `name`. A placed orphan of that name is removed.
    ///
    /// # Errors
    ///
    /// [`InputError::UnknownInput`] when neither the asset nor a placed orphan has `name`.
    pub fn clear_placed(&mut self, name: &str) -> Result<(), InputError> {
        self.clear_layer(OverrideLayer::Placed, name)
    }

    /// Drops every runtime value, runtime orphan and in-flight blend. Placed overrides stay.
    /// A pooled copy calls this so the next user starts from the asset (or its placed override).
    pub fn clear_all_runtime(&mut self) {
        self.runtime.clear();
        self.blends.clear();
        self.orphans.retain(|o| o.layer != OverrideLayer::Runtime);
    }

    /// Removes every orphan named `name`.
    ///
    /// # Errors
    ///
    /// [`InputError::UnknownInput`] when no orphan has that name.
    pub fn clear_orphan(&mut self, name: &str) -> Result<(), InputError> {
        let before = self.orphans.len();
        self.orphans.retain(|o| o.name != name);
        if self.orphans.len() == before {
            Err(InputError::UnknownInput)
        } else {
            Ok(())
        }
    }

    /// Replaces the placed layer. Used by undo of a placed edit. Values are not re-checked.
    pub fn restore_placed(&mut self, placed: BTreeMap<String, VfxParamValue>) {
        self.placed = placed;
    }

    /// Replaces the orphan list. Used by undo of a clear.
    pub fn restore_orphans(&mut self, orphans: Vec<OrphanInput>) {
        self.orphans = orphans;
    }

    /// Starts a linear blend of float input `name` from its resolved value to `to`.
    /// `duration == 0` writes `to` at once. A direct [`Self::set_runtime`] cancels the blend.
    ///
    /// # Errors
    ///
    /// [`InputError::UnknownInput`], [`InputError::KindMismatch`], [`InputError::NonFinite`],
    /// [`InputError::BadValue`] when `duration` is negative.
    pub fn begin_blend(&mut self, name: &str, to: f32, duration: f32) -> Result<(), InputError> {
        if !to.is_finite() || !duration.is_finite() {
            return Err(InputError::NonFinite);
        }
        if duration < 0.0 {
            return Err(InputError::BadValue);
        }
        let (range, from) = {
            let def = self.param(name).ok_or(InputError::UnknownInput)?;
            if !matches!(def.default, VfxParamValue::Float(_)) {
                return Err(InputError::KindMismatch);
            }
            let from = match self.resolved(name) {
                Some(VfxParamValue::Float(v)) => v,
                _ => return Err(InputError::KindMismatch),
            };
            (def.range, from)
        };
        let to = clamp_float(range, to);
        self.blends.retain(|b| b.input != name);
        if duration == 0.0 {
            self.runtime.insert(name.to_owned(), VfxParamValue::Float(to));
            return Ok(());
        }
        self.blends.push(FloatBlend {
            input: name.to_owned(),
            from,
            to,
            duration,
            elapsed: 0.0,
        });
        Ok(())
    }

    /// Advances every blend by `dt` seconds and writes the sample onto the runtime layer.
    /// A blend that reaches its duration is removed after the final sample (`to`) is stored.
    /// A non-finite or negative `dt` is ignored.
    pub fn advance_blends(&mut self, dt: f32) {
        if !dt.is_finite() || dt < 0.0 || self.blends.is_empty() {
            return;
        }
        // One pass: the sample is stored before the finished blend is dropped, and the name
        // clone is the map key. A side vector of samples would allocate again every step.
        for index in 0..self.blends.len() {
            self.blends[index].elapsed = (self.blends[index].elapsed + dt).min(self.blends[index].duration);
            let value = self.blends[index].sample();
            let name = self.blends[index].input.clone();
            self.runtime.insert(name, VfxParamValue::Float(value));
        }
        self.blends.retain(|b| b.elapsed < b.duration);
    }

    /// Points the defaults at `def`, keeping overrides whose name and kind still match.
    /// A single rename (one name gone, one name added, same kind) moves the override keys.
    /// Anything else that no longer matches becomes an orphan. An orphan that matches again
    /// returns to its layer, so undoing a delete restores the override.
    pub fn reload_asset(&mut self, def: &VfxSystemDef) {
        let old_names: Vec<String> = self.defaults.iter().map(|p| p.name.clone()).collect();
        let new_names: Vec<String> = def.system.parameters.iter().map(|p| p.name.clone()).collect();
        let removed: Vec<&str> = old_names
            .iter()
            .filter(|n| !new_names.iter().any(|m| m == *n))
            .map(String::as_str)
            .collect();
        let added: Vec<&str> = new_names
            .iter()
            .filter(|n| !old_names.iter().any(|m| m == *n))
            .map(String::as_str)
            .collect();
        if removed.len() == 1 && added.len() == 1 {
            let from = removed[0];
            let to = added[0];
            let old_kind = self.param(from).map(|p| kind_tag(&p.default));
            let new_kind = def
                .system
                .parameters
                .iter()
                .find(|p| p.name == to)
                .map(|p| kind_tag(&p.default));
            if old_kind == new_kind {
                self.rename_keys(from, to);
            }
        }
        self.defaults = def.system.parameters.clone();
        self.reclassify();
    }

    /// [`Self::reload_asset`], or a full clear of overrides when `clear_overrides` is set.
    pub fn switch_asset(&mut self, def: &VfxSystemDef, clear_overrides: bool) {
        if clear_overrides {
            self.runtime.clear();
            self.placed.clear();
            self.orphans.clear();
            self.blends.clear();
            self.defaults = def.system.parameters.clone();
            return;
        }
        self.reload_asset(def);
    }

    /// A copy of `def` with runtime and placed overrides written through the bindings.
    /// Asset defaults are not written again, so an input with no override leaves the literal.
    /// Active blends count as runtime float overrides.
    ///
    /// Copies the effect and builds override maps. A sequence step calls this once per live
    /// effect, which can pass 0.1 ms when the effect carries many emitters or curve keys.
    #[must_use]
    pub fn apply_to_def(&self, def: &VfxSystemDef) -> VfxSystemDef {
        let _span = tracing::debug_span!(target: "regia_vfx", "effect_input_resolve").entered();
        let mut floats = BTreeMap::new();
        let mut colors = BTreeMap::new();
        let mut curves: BTreeMap<String, Vec<FloatKey>> = BTreeMap::new();
        for (name, value) in &self.placed {
            push_override(&mut floats, &mut colors, &mut curves, name, value);
        }
        for (name, value) in &self.runtime {
            push_override(&mut floats, &mut colors, &mut curves, name, value);
        }
        for blend in &self.blends {
            floats.insert(blend.input.clone(), blend.sample());
        }
        let mut out = apply_param_overrides(def, &floats, &colors);
        apply_curves(&mut out, &curves);
        out
    }

    fn store(&mut self, layer: OverrideLayer, name: &str, value: VfxParamValue) -> Result<(), InputError> {
        let range = {
            let def = self.param(name).ok_or(InputError::UnknownInput)?;
            if kind_tag(&def.default) != kind_tag(&value) {
                return Err(InputError::KindMismatch);
            }
            def.range
        };
        let value = check_value(range, value)?;
        self.blends.retain(|b| b.input != name);
        match layer {
            OverrideLayer::Runtime => {
                self.runtime.insert(name.to_owned(), value);
            }
            OverrideLayer::Placed => {
                self.placed.insert(name.to_owned(), value);
            }
        }
        Ok(())
    }

    fn clear_layer(&mut self, layer: OverrideLayer, name: &str) -> Result<(), InputError> {
        if layer == OverrideLayer::Runtime {
            self.blends.retain(|b| b.input != name);
        }
        let removed = match layer {
            OverrideLayer::Runtime => self.runtime.remove(name).is_some(),
            OverrideLayer::Placed => self.placed.remove(name).is_some(),
        };
        let before = self.orphans.len();
        self.orphans.retain(|o| !(o.name == name && o.layer == layer));
        let removed_orphan = self.orphans.len() != before;
        if removed || removed_orphan || self.param(name).is_some() {
            Ok(())
        } else {
            Err(InputError::UnknownInput)
        }
    }

    fn rename_keys(&mut self, from: &str, to: &str) {
        if let Some(value) = self.runtime.remove(from) {
            self.runtime.insert(to.to_owned(), value);
        }
        if let Some(value) = self.placed.remove(from) {
            self.placed.insert(to.to_owned(), value);
        }
        for orphan in &mut self.orphans {
            if orphan.name == from {
                orphan.name = to.to_owned();
            }
        }
        for blend in &mut self.blends {
            if blend.input == from {
                blend.input = to.to_owned();
            }
        }
    }

    fn reclassify(&mut self) {
        let runtime = std::mem::take(&mut self.runtime);
        for (name, value) in runtime {
            if self.matches(&name, &value) {
                self.runtime.insert(name, value);
            } else {
                self.orphans.push(OrphanInput {
                    name,
                    value,
                    layer: OverrideLayer::Runtime,
                });
            }
        }
        let placed = std::mem::take(&mut self.placed);
        for (name, value) in placed {
            if self.matches(&name, &value) {
                self.placed.insert(name, value);
            } else {
                self.orphans.push(OrphanInput {
                    name,
                    value,
                    layer: OverrideLayer::Placed,
                });
            }
        }
        let orphans = std::mem::take(&mut self.orphans);
        for orphan in orphans {
            if self.matches(&orphan.name, &orphan.value) {
                match orphan.layer {
                    OverrideLayer::Runtime => {
                        self.runtime.entry(orphan.name).or_insert(orphan.value);
                    }
                    OverrideLayer::Placed => {
                        self.placed.entry(orphan.name).or_insert(orphan.value);
                    }
                }
            } else {
                self.orphans.push(orphan);
            }
        }
        let defaults = &self.defaults;
        self.blends.retain(|b| {
            defaults
                .iter()
                .any(|p| p.name == b.input && matches!(p.default, VfxParamValue::Float(_)))
        });
        self.reclamp_stored();
    }

    /// Pulls stored floats and in-flight blend ends back inside the current saved range.
    /// An asset reload can shrink a range under a value that was legal when it was written.
    fn reclamp_stored(&mut self) {
        for index in 0..self.defaults.len() {
            let name = self.defaults[index].name.clone();
            let range = self.defaults[index].range;
            if let Some(VfxParamValue::Float(value)) = self.runtime.get_mut(&name) {
                *value = clamp_float(range, *value);
            }
            if let Some(VfxParamValue::Float(value)) = self.placed.get_mut(&name) {
                *value = clamp_float(range, *value);
            }
            for blend in &mut self.blends {
                if blend.input == name {
                    blend.from = clamp_float(range, blend.from);
                    blend.to = clamp_float(range, blend.to);
                }
            }
        }
    }

    fn matches(&self, name: &str, value: &VfxParamValue) -> bool {
        self.param(name)
            .is_some_and(|p| kind_tag(&p.default) == kind_tag(value))
    }
}

/// The placed layer and the placed orphans, in name order. Runtime values are left out.
#[must_use]
pub fn saved_overrides(state: &EffectInputState) -> EffectInputOverrides {
    let mut applied: Vec<SavedEffectInput> = state
        .placed
        .iter()
        .map(|(name, value)| saved_input(name, value))
        .collect();
    applied.sort_by(|a, b| a.name.cmp(&b.name));
    let mut orphans: Vec<SavedEffectInput> = state
        .orphans
        .iter()
        .filter(|orphan| orphan.layer == OverrideLayer::Placed)
        .map(|orphan| saved_input(&orphan.name, &orphan.value))
        .collect();
    orphans.sort_by(|a, b| a.name.cmp(&b.name));
    EffectInputOverrides { applied, orphans }
}

/// A fresh state for `def` with `saved` placed on it.
///
/// Applied rows that still match an input land on the placed layer. A row whose input was
/// removed, or whose kind changed, is an orphan and is not applied. An orphan that matches the
/// asset again returns to the placed layer. Runtime values are not in `saved`.
#[must_use]
pub fn load_saved_overrides(def: &VfxSystemDef, saved: &EffectInputOverrides) -> EffectInputState {
    let mut state = EffectInputState::from_def(def);
    let mut placed = BTreeMap::new();
    for input in &saved.applied {
        if let Some(value) = saved_to_value(input) {
            placed.insert(input.name.clone(), value);
        }
    }
    state.restore_placed(placed);
    let orphans = saved
        .orphans
        .iter()
        .filter_map(|input| {
            saved_to_value(input).map(|value| OrphanInput {
                name: input.name.clone(),
                value,
                layer: OverrideLayer::Placed,
            })
        })
        .collect();
    state.restore_orphans(orphans);
    state.reload_asset(def);
    state
}

fn saved_input(name: &str, value: &VfxParamValue) -> SavedEffectInput {
    match value {
        VfxParamValue::Float(number) => SavedEffectInput {
            name: name.to_owned(),
            kind: SavedEffectInputKind::Float,
            number: *number,
            color: [0.0; 4],
            curve: Vec::new(),
        },
        VfxParamValue::Color(color) => SavedEffectInput {
            name: name.to_owned(),
            kind: SavedEffectInputKind::Color,
            number: 0.0,
            color: *color,
            curve: Vec::new(),
        },
        VfxParamValue::Curve(keys) => SavedEffectInput {
            name: name.to_owned(),
            kind: SavedEffectInputKind::Curve,
            number: 0.0,
            color: [0.0; 4],
            curve: keys
                .iter()
                .map(|key| SavedEffectKey { t: key.t, v: key.v })
                .collect(),
        },
    }
}

fn saved_to_value(input: &SavedEffectInput) -> Option<VfxParamValue> {
    match input.kind {
        SavedEffectInputKind::Float => input
            .number
            .is_finite()
            .then_some(VfxParamValue::Float(input.number)),
        SavedEffectInputKind::Color => input
            .color
            .iter()
            .all(|channel| channel.is_finite())
            .then_some(VfxParamValue::Color(input.color)),
        SavedEffectInputKind::Curve => {
            if input
                .curve
                .iter()
                .all(|key| key.t.is_finite() && key.v.is_finite())
            {
                Some(VfxParamValue::Curve(
                    input
                        .curve
                        .iter()
                        .map(|key| FloatKey { t: key.t, v: key.v })
                        .collect(),
                ))
            } else {
                None
            }
        }
    }
}

/// Applies `orders` to the runtime layer, in order. Stops at the first refusal; earlier orders
/// in the slice have already landed. A refusal does not change the value that order named.
///
/// # Errors
///
/// The first [`InputError`] from a set, blend or clear.
pub fn apply_orders(state: &mut EffectInputState, orders: &[InputOrder]) -> Result<(), InputError> {
    for order in orders {
        apply_order(state, order)?;
    }
    Ok(())
}

fn apply_order(state: &mut EffectInputState, order: &InputOrder) -> Result<(), InputError> {
    if order.clear {
        return state.clear_runtime(&order.input);
    }
    if !order.blend_seconds.is_finite() {
        return Err(InputError::NonFinite);
    }
    let kind = kind_tag(&state.param(&order.input).ok_or(InputError::UnknownInput)?.default);
    match kind {
        0 => {
            let number = order.number.ok_or(InputError::KindMismatch)?;
            if order.blend_seconds > 0.0 {
                state.begin_blend(&order.input, number, order.blend_seconds)
            } else if order.blend_seconds < 0.0 {
                Err(InputError::BadValue)
            } else {
                state.set_runtime(&order.input, VfxParamValue::Float(number))
            }
        }
        1 => {
            let color = order.color.ok_or(InputError::KindMismatch)?;
            state.set_runtime(&order.input, VfxParamValue::Color(color))
        }
        _ => Err(InputError::KindMismatch),
    }
}

/// Samples `keys` at time `t`. Float and color keys interpolate linearly between neighbours.
/// A curve key is taken whole from the latest key at or before `t` (the first key, before it).
/// An empty track or a non-finite `t` returns `None`. Keys need not be sorted.
#[must_use]
pub fn sample_track(keys: &[InputTrackKey], t: f64) -> Option<VfxParamValue> {
    if keys.is_empty() || !t.is_finite() {
        return None;
    }
    let mut order: Vec<usize> = (0..keys.len()).collect();
    order.sort_by(|&a, &b| keys[a].t.total_cmp(&keys[b].t));
    let first = &keys[order[0]];
    if t <= first.t {
        return Some(first.value.clone());
    }
    let last = &keys[*order.last()?];
    if t >= last.t {
        return Some(last.value.clone());
    }
    let mut prev = first;
    for &index in &order[1..] {
        let next = &keys[index];
        if t <= next.t {
            return Some(interpolate(&prev.value, prev.t, &next.value, next.t, t));
        }
        prev = next;
    }
    Some(last.value.clone())
}

fn interpolate(left: &VfxParamValue, lt: f64, right: &VfxParamValue, rt: f64, t: f64) -> VfxParamValue {
    let span = rt - lt;
    let u = if span.abs() < 1e-12 {
        1.0
    } else {
        ((t - lt) / span) as f32
    };
    let u = u.clamp(0.0, 1.0);
    match (left, right) {
        (VfxParamValue::Float(a), VfxParamValue::Float(b)) => VfxParamValue::Float(a + (b - a) * u),
        (VfxParamValue::Color(a), VfxParamValue::Color(b)) => {
            let mut out = [0.0; 4];
            for i in 0..4 {
                out[i] = a[i] + (b[i] - a[i]) * u;
            }
            VfxParamValue::Color(out)
        }
        // A curve, or a kind change, steps: the left value holds until the next key.
        _ => left.clone(),
    }
}

/// Whether `name` is an input name: a letter or `_`, then letters, digits or `_`, at most
/// [`MAX_NAME_LEN`] bytes.
#[must_use]
pub fn input_name_ok(name: &str) -> bool {
    let bytes = name.as_bytes();
    if bytes.is_empty() || bytes.len() > MAX_NAME_LEN {
        return false;
    }
    let first = bytes[0];
    if !first.is_ascii_alphabetic() && first != b'_' {
        return false;
    }
    bytes.iter().all(|c| c.is_ascii_alphanumeric() || *c == b'_')
}

/// Whether `target` is a field an input can drive.
#[must_use]
pub fn target_known(target: &str) -> bool {
    FLOAT_TARGETS.contains(&target) || COLOR_TARGETS.contains(&target) || CURVE_TARGETS.contains(&target)
}

/// Whether `value`'s kind may drive `target`.
#[must_use]
pub fn target_accepts(value: &VfxParamValue, target: &str) -> bool {
    match value {
        VfxParamValue::Float(_) => FLOAT_TARGETS.contains(&target),
        VfxParamValue::Color(_) => COLOR_TARGETS.contains(&target),
        VfxParamValue::Curve(_) => CURVE_TARGETS.contains(&target),
    }
}

/// The stage that reads `target`, when `target` is bindable.
#[must_use]
pub fn target_stage(target: &str) -> Option<InputStage> {
    match target {
        "spawn.rate" | "spawn.count_scale" | "spawn.burst" => Some(InputStage::Spawn),
        "init.size" | "init.lifetime" | "init.color" => Some(InputStage::Init),
        "update.drag" | "update.gravity_y" | "update.size_over_life" => Some(InputStage::Update),
        "render.alpha_scale" | "render.emissive" => Some(InputStage::Render),
        _ => None,
    }
}

/// Declares `name` from the current literal of `target` on `emitter` and binds it.
/// `emitter` empty reads the first emitter and binds every emitter.
/// The literal stays; the default equals the value that was read.
///
/// # Errors
///
/// [`InputError::BadName`], [`InputError::TooMany`], [`InputError::BadTarget`],
/// [`InputError::NonFinite`], [`InputError::TooMany`] for a curve past [`MAX_CURVE_KEYS`].
pub fn promote_field(
    def: &mut VfxSystemDef,
    emitter: &str,
    target: &str,
    name: &str,
) -> Result<(), InputError> {
    if !input_name_ok(name) || def.system.parameters.iter().any(|p| p.name == name) {
        return Err(InputError::BadName);
    }
    if def.system.parameters.len() >= MAX_INPUTS {
        return Err(InputError::TooMany);
    }
    if !target_known(target) {
        return Err(InputError::BadTarget);
    }
    let source = if emitter.is_empty() {
        def.emitters.first().ok_or(InputError::BadTarget)?
    } else {
        def.emitters
            .iter()
            .find(|e| e.name == emitter)
            .ok_or(InputError::BadTarget)?
    };
    let value = read_field(source, target)?;
    if let VfxParamValue::Curve(keys) = &value
        && keys.len() > MAX_CURVE_KEYS
    {
        return Err(InputError::TooMany);
    }
    def.system.parameters.push(VfxParamDef {
        name: name.to_owned(),
        default: value,
        range: None,
    });
    def.system.param_bindings.push(VfxParamBinding {
        param: name.to_owned(),
        emitter: emitter.to_owned(),
        target: target.to_owned(),
    });
    Ok(())
}

/// Binds an existing input to `target` on `emitter` (empty means every emitter).
///
/// # Errors
///
/// [`InputError::UnknownInput`], [`InputError::BadTarget`], [`InputError::KindMismatch`].
pub fn bind_input(
    def: &mut VfxSystemDef,
    param: &str,
    emitter: &str,
    target: &str,
) -> Result<(), InputError> {
    let declared = def
        .system
        .parameters
        .iter()
        .find(|p| p.name == param)
        .ok_or(InputError::UnknownInput)?;
    if !target_accepts(&declared.default, target) {
        return Err(InputError::KindMismatch);
    }
    if !emitter.is_empty() && def.emitters.iter().all(|e| e.name != emitter) {
        return Err(InputError::BadTarget);
    }
    if def
        .system
        .param_bindings
        .iter()
        .any(|b| b.param == param && b.emitter == emitter && b.target == target)
    {
        return Ok(());
    }
    def.system.param_bindings.push(VfxParamBinding {
        param: param.to_owned(),
        emitter: emitter.to_owned(),
        target: target.to_owned(),
    });
    Ok(())
}

/// Renames input `from` to `to` and rewrites every binding that names it.
///
/// # Errors
///
/// [`InputError::UnknownInput`], [`InputError::BadName`].
pub fn rename_input(def: &mut VfxSystemDef, from: &str, to: &str) -> Result<(), InputError> {
    if from == to {
        if def.system.parameters.iter().any(|p| p.name == from) {
            return Ok(());
        }
        return Err(InputError::UnknownInput);
    }
    if !input_name_ok(to) || def.system.parameters.iter().any(|p| p.name == to) {
        return Err(InputError::BadName);
    }
    let param = def
        .system
        .parameters
        .iter_mut()
        .find(|p| p.name == from)
        .ok_or(InputError::UnknownInput)?;
    param.name = to.to_owned();
    for binding in &mut def.system.param_bindings {
        if binding.param == from {
            binding.param = to.to_owned();
        }
    }
    Ok(())
}

/// Removes input `name`. Each binding is replaced by a literal equal to the input's default,
/// then the binding is dropped.
///
/// # Errors
///
/// [`InputError::UnknownInput`], [`InputError::BadTarget`] when a binding's field cannot take
/// the default.
pub fn delete_input(def: &mut VfxSystemDef, name: &str) -> Result<(), InputError> {
    let index = def
        .system
        .parameters
        .iter()
        .position(|p| p.name == name)
        .ok_or(InputError::UnknownInput)?;
    let default = def.system.parameters[index].default.clone();
    let bindings: Vec<VfxParamBinding> = def
        .system
        .param_bindings
        .iter()
        .filter(|b| b.param == name)
        .cloned()
        .collect();
    for binding in &bindings {
        for emitter in &mut def.emitters {
            if !binding.emitter.is_empty() && emitter.name != binding.emitter {
                continue;
            }
            write_literal(emitter, &binding.target, &default)?;
        }
    }
    def.system.param_bindings.retain(|b| b.param != name);
    def.system.parameters.remove(index);
    Ok(())
}

/// Replaces the default of input `name` when the kind matches. A float is clamped to the range.
///
/// # Errors
///
/// [`InputError::UnknownInput`], [`InputError::KindMismatch`], [`InputError::NonFinite`],
/// [`InputError::TooMany`].
pub fn set_default(def: &mut VfxSystemDef, name: &str, value: VfxParamValue) -> Result<(), InputError> {
    let (index, range) = {
        let param = def
            .system
            .parameters
            .iter()
            .find(|p| p.name == name)
            .ok_or(InputError::UnknownInput)?;
        if kind_tag(&param.default) != kind_tag(&value) {
            return Err(InputError::KindMismatch);
        }
        (
            def.system
                .parameters
                .iter()
                .position(|p| p.name == name)
                .ok_or(InputError::UnknownInput)?,
            param.range,
        )
    };
    let value = check_value(range, value)?;
    def.system.parameters[index].default = value;
    Ok(())
}

fn check_value(range: Option<RangeDef>, value: VfxParamValue) -> Result<VfxParamValue, InputError> {
    match value {
        VfxParamValue::Float(v) => {
            if !v.is_finite() {
                return Err(InputError::NonFinite);
            }
            Ok(VfxParamValue::Float(clamp_float(range, v)))
        }
        VfxParamValue::Color(c) => {
            if c.iter().any(|channel| !channel.is_finite()) {
                return Err(InputError::NonFinite);
            }
            Ok(VfxParamValue::Color(c))
        }
        VfxParamValue::Curve(keys) => {
            if keys.len() > MAX_CURVE_KEYS {
                return Err(InputError::TooMany);
            }
            if keys.iter().any(|k| !k.t.is_finite() || !k.v.is_finite()) {
                return Err(InputError::NonFinite);
            }
            Ok(VfxParamValue::Curve(keys))
        }
    }
}

pub(crate) fn clamp_float(range: Option<RangeDef>, v: f32) -> f32 {
    // `f32::clamp` panics when the ends are inverted or non-finite. A saved range is checked
    // at load; a hand-built definition can still carry one, and a write must not abort.
    let Some(range) = range else {
        return v;
    };
    if !range.min.is_finite() || !range.max.is_finite() {
        return v;
    }
    let (lo, hi) = if range.min <= range.max {
        (range.min, range.max)
    } else {
        (range.max, range.min)
    };
    v.clamp(lo, hi)
}

fn kind_tag(value: &VfxParamValue) -> u8 {
    match value {
        VfxParamValue::Float(_) => 0,
        VfxParamValue::Color(_) => 1,
        VfxParamValue::Curve(_) => 2,
    }
}

fn push_override(
    floats: &mut BTreeMap<String, f32>,
    colors: &mut BTreeMap<String, [f32; 4]>,
    curves: &mut BTreeMap<String, Vec<FloatKey>>,
    name: &str,
    value: &VfxParamValue,
) {
    match value {
        VfxParamValue::Float(v) => {
            floats.insert(name.to_owned(), *v);
        }
        VfxParamValue::Color(c) => {
            colors.insert(name.to_owned(), *c);
        }
        VfxParamValue::Curve(keys) => {
            curves.insert(name.to_owned(), keys.clone());
        }
    }
}

fn apply_curves(out: &mut VfxSystemDef, curves: &BTreeMap<String, Vec<FloatKey>>) {
    if curves.is_empty() {
        return;
    }
    let bindings = out.system.param_bindings.clone();
    for binding in &bindings {
        if binding.target != "update.size_over_life" {
            continue;
        }
        let Some(keys) = curves.get(&binding.param) else {
            continue;
        };
        for emitter in &mut out.emitters {
            if !binding.emitter.is_empty() && emitter.name != binding.emitter {
                continue;
            }
            emitter.update.size_over_life = keys.clone();
        }
    }
}

fn read_field(emitter: &EmitterDef, target: &str) -> Result<VfxParamValue, InputError> {
    match target {
        "spawn.rate" => match emitter.spawn.mode {
            SpawnMode::Rate(rate) => finite_float(rate),
            _ => Err(InputError::BadTarget),
        },
        "spawn.count_scale" => finite_float(emitter.spawn.count_scale),
        "spawn.burst" => match emitter.spawn.mode {
            SpawnMode::Burst(count) => Ok(VfxParamValue::Float(count as f32)),
            _ => Err(InputError::BadTarget),
        },
        "init.size" => finite_float(emitter.init.size.min),
        "init.lifetime" => finite_float(emitter.spawn.lifetime.min),
        "init.color" => {
            let color = emitter
                .init
                .color
                .first()
                .and_then(|key| crate::format::parse_color(&key.color).ok())
                .unwrap_or([1.0, 1.0, 1.0, 1.0]);
            Ok(VfxParamValue::Color(color))
        }
        "update.drag" => finite_float(emitter.update.drag),
        "update.gravity_y" => finite_float(emitter.update.gravity.1),
        "update.size_over_life" => Ok(VfxParamValue::Curve(emitter.update.size_over_life.clone())),
        "render.alpha_scale" => finite_float(emitter.render.alpha_scale),
        "render.emissive" => finite_float(emitter.render.emissive),
        _ => Err(InputError::BadTarget),
    }
}

fn finite_float(v: f32) -> Result<VfxParamValue, InputError> {
    if v.is_finite() {
        Ok(VfxParamValue::Float(v))
    } else {
        Err(InputError::NonFinite)
    }
}

fn write_literal(emitter: &mut EmitterDef, target: &str, value: &VfxParamValue) -> Result<(), InputError> {
    match (target, value) {
        ("spawn.rate", VfxParamValue::Float(v)) => {
            if let SpawnMode::Rate(rate) = &mut emitter.spawn.mode {
                *rate = v.max(0.0);
                Ok(())
            } else {
                Err(InputError::BadTarget)
            }
        }
        ("spawn.count_scale", VfxParamValue::Float(v)) => {
            emitter.spawn.count_scale = v.max(0.0);
            Ok(())
        }
        ("spawn.burst", VfxParamValue::Float(v)) => {
            if let SpawnMode::Burst(count) = &mut emitter.spawn.mode {
                *count = burst_count(*v);
                Ok(())
            } else {
                Err(InputError::BadTarget)
            }
        }
        ("init.size", VfxParamValue::Float(v)) => {
            emitter.init.size = RangeDef::from(v.max(1.0e-4));
            Ok(())
        }
        ("init.lifetime", VfxParamValue::Float(v)) => {
            emitter.spawn.lifetime = RangeDef::from(v.max(1.0e-4));
            Ok(())
        }
        ("init.color", VfxParamValue::Color(c)) => {
            emitter.init.color = vec![ColorKey {
                t: 0.0,
                color: rgba_hex(*c),
            }];
            Ok(())
        }
        ("update.drag", VfxParamValue::Float(v)) => {
            emitter.update.drag = v.max(0.0);
            Ok(())
        }
        ("update.gravity_y", VfxParamValue::Float(v)) => {
            emitter.update.gravity.1 = *v;
            Ok(())
        }
        ("update.size_over_life", VfxParamValue::Curve(keys)) => {
            emitter.update.size_over_life = keys.clone();
            Ok(())
        }
        ("render.alpha_scale", VfxParamValue::Float(v)) => {
            emitter.render.alpha_scale = v.max(0.0);
            Ok(())
        }
        ("render.emissive", VfxParamValue::Float(v)) => {
            emitter.render.emissive = v.max(0.0);
            Ok(())
        }
        _ => Err(InputError::KindMismatch),
    }
}

fn burst_count(v: f32) -> u32 {
    if !v.is_finite() || v <= 0.0 {
        0
    } else if v >= u32::MAX as f32 {
        u32::MAX
    } else {
        v.round() as u32
    }
}

fn rgba_hex(c: [f32; 4]) -> String {
    format!(
        "#{:02x}{:02x}{:02x}{:02x}",
        channel_byte(c[0]),
        channel_byte(c[1]),
        channel_byte(c[2]),
        channel_byte(c[3]),
    )
}

fn channel_byte(v: f32) -> u8 {
    (v.clamp(0.0, 1.0) * 255.0).round() as u8
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::format::{
        InitModule, RangeDef, RenderModule, ShapeDef, SpawnMode, SpawnModule, UpdateModule,
        VFX_FORMAT_VERSION, VelocityDef, VfxParamBinding, VfxParamDef, VfxSystemDef,
    };
    use crate::probe::{DeterministicEffectSim, ProbeSettings};
    use regia_core::math::Vec3;

    fn emitter(name: &str, rate: f32) -> EmitterDef {
        EmitterDef {
            name: name.to_owned(),
            delay: 0.0,
            duration: None,
            spawn: SpawnModule {
                mode: SpawnMode::Rate(rate),
                lifetime: RangeDef { min: 1.0, max: 1.0 },
                count_scale: 1.0,
            },
            init: InitModule {
                shape: ShapeDef::Point,
                velocity: VelocityDef {
                    mode: crate::format::VelocityMode::Directional {
                        dir: (0.0, 1.0, 0.0),
                        spread: 0.0,
                        speed: RangeDef::from(1.0),
                    },
                    inherit: 0.0,
                },
                size: RangeDef::from(0.2),
                rotation: RangeDef::default(),
                spin: RangeDef::default(),
                color: vec![ColorKey {
                    t: 0.0,
                    color: "#ffffffff".into(),
                }],
            },
            update: UpdateModule::default(),
            render: RenderModule::default(),
        }
    }

    fn effect() -> VfxSystemDef {
        let mut def = VfxSystemDef {
            version: VFX_FORMAT_VERSION,
            name: "fountain".into(),
            system: crate::format::SystemModule::default(),
            emitters: vec![
                emitter("main", 10.0),
                emitter("sparks", 4.0),
                emitter("glow", 2.0),
            ],
        };
        def.system.parameters.push(VfxParamDef {
            name: "rate".into(),
            default: VfxParamValue::Float(10.0),
            range: Some(RangeDef { min: 0.0, max: 40.0 }),
        });
        def.system.parameters.push(VfxParamDef {
            name: "tint".into(),
            default: VfxParamValue::Color([1.0, 1.0, 1.0, 1.0]),
            range: None,
        });
        def.system.parameters.push(VfxParamDef {
            name: "scale_curve".into(),
            default: VfxParamValue::Curve(vec![FloatKey { t: 0.0, v: 1.0 }, FloatKey { t: 1.0, v: 0.5 }]),
            range: None,
        });
        def.system.param_bindings.push(VfxParamBinding {
            param: "rate".into(),
            emitter: "main".into(),
            target: "spawn.rate".into(),
        });
        def.system.param_bindings.push(VfxParamBinding {
            param: "tint".into(),
            emitter: String::new(),
            target: "init.color".into(),
        });
        def.system.param_bindings.push(VfxParamBinding {
            param: "scale_curve".into(),
            emitter: "main".into(),
            target: "update.size_over_life".into(),
        });
        def.validate().expect("fixture");
        def
    }

    fn float_of(state: &EffectInputState, name: &str) -> f32 {
        match state.resolved(name) {
            Some(VfxParamValue::Float(v)) => v,
            other => panic!("expected float, got {other:?}"),
        }
    }

    #[test]
    fn effect_inputs_runtime_beats_placed_beats_default() {
        let def = effect();
        let mut state = EffectInputState::from_def(&def);
        assert!((float_of(&state, "rate") - 10.0).abs() < 1e-6);
        state
            .set_placed("rate", VfxParamValue::Float(4.0))
            .expect("input write");
        assert!((float_of(&state, "rate") - 4.0).abs() < 1e-6);
        state
            .set_runtime("rate", VfxParamValue::Float(7.0))
            .expect("input write");
        assert!((float_of(&state, "rate") - 7.0).abs() < 1e-6);
        state.clear_runtime("rate").expect("input write");
        assert!((float_of(&state, "rate") - 4.0).abs() < 1e-6);
        state.clear_placed("rate").expect("input write");
        assert!((float_of(&state, "rate") - 10.0).abs() < 1e-6);
        let applied = state.apply_to_def(&def);
        assert!(matches!(applied.emitters[0].spawn.mode, SpawnMode::Rate(r) if (r - 10.0).abs() < 1e-6));
    }

    #[test]
    fn effect_inputs_orphan_kept_not_applied() {
        let def = effect();
        let mut state = EffectInputState::from_def(&def);
        state
            .set_placed("rate", VfxParamValue::Float(6.0))
            .expect("input write");
        let mut gone = def.clone();
        delete_input(&mut gone, "rate").expect("input write");
        state.reload_asset(&gone);
        assert!(state.placed("rate").is_none());
        assert!(
            state
                .orphans()
                .iter()
                .any(|o| o.name == "rate" && o.layer == OverrideLayer::Placed)
        );
        let applied = state.apply_to_def(&gone);
        assert!(matches!(applied.emitters[0].spawn.mode, SpawnMode::Rate(r) if (r - 10.0).abs() < 1e-6));
        state.clear_orphan("rate").expect("input write");
        assert!(state.orphans().is_empty());
        state
            .set_placed("tint", VfxParamValue::Color([0.2, 0.3, 0.4, 1.0]))
            .expect("input write");
        let mut renamed = gone;
        rename_input(&mut renamed, "tint", "hue").expect("input write");
        state.reload_asset(&renamed);
        assert!(state.placed("hue").is_some());
        assert!(state.placed("tint").is_none());
    }

    #[test]
    fn effect_inputs_blend_is_linear() {
        let def = effect();
        let mut state = EffectInputState::from_def(&def);
        state.begin_blend("rate", 20.0, 1.0).expect("input write");
        state.advance_blends(0.25);
        assert!((float_of(&state, "rate") - 12.5).abs() < 1e-4);
        state.advance_blends(0.25);
        assert!((float_of(&state, "rate") - 15.0).abs() < 1e-4);
        state.advance_blends(0.5);
        assert!((float_of(&state, "rate") - 20.0).abs() < 1e-4);
        assert!(state.blends().is_empty());
        assert!(matches!(state.runtime("rate"), Some(VfxParamValue::Float(v)) if (v - 20.0).abs() < 1e-4));
    }

    #[test]
    fn effect_inputs_reject_bad_writes() {
        let def = effect();
        let mut state = EffectInputState::from_def(&def);
        state
            .set_placed("rate", VfxParamValue::Float(3.0))
            .expect("input write");
        assert_eq!(
            state.set_runtime("rate", VfxParamValue::Color([1.0, 0.0, 0.0, 1.0])),
            Err(InputError::KindMismatch)
        );
        assert_eq!(
            state.set_runtime("missing", VfxParamValue::Float(1.0)),
            Err(InputError::UnknownInput)
        );
        assert_eq!(
            state.set_runtime("rate", VfxParamValue::Float(f32::NAN)),
            Err(InputError::NonFinite)
        );
        assert!((float_of(&state, "rate") - 3.0).abs() < 1e-6);
        state
            .set_runtime("rate", VfxParamValue::Float(100.0))
            .expect("input write");
        assert!((float_of(&state, "rate") - 40.0).abs() < 1e-6);
        assert_eq!(state.begin_blend("tint", 1.0, 1.0), Err(InputError::KindMismatch));
        assert!((float_of(&state, "rate") - 40.0).abs() < 1e-6);
        let mut inverted = def.clone();
        inverted.system.parameters[0].range = Some(RangeDef { min: 40.0, max: 0.0 });
        let mut state = EffectInputState::from_def(&inverted);
        state
            .set_runtime("rate", VfxParamValue::Float(100.0))
            .expect("input write");
        assert!((float_of(&state, "rate") - 40.0).abs() < 1e-6);
        let mut non_finite_range = def.clone();
        non_finite_range.system.parameters[0].range = Some(RangeDef {
            min: f32::NAN,
            max: 10.0,
        });
        let mut state = EffectInputState::from_def(&non_finite_range);
        state
            .set_runtime("rate", VfxParamValue::Float(3.0))
            .expect("input write");
        assert!((float_of(&state, "rate") - 3.0).abs() < 1e-6);
    }

    #[test]
    fn effect_inputs_reload_reclamps_to_the_new_range() {
        let def = effect();
        let mut state = EffectInputState::from_def(&def);
        state
            .set_runtime("rate", VfxParamValue::Float(30.0))
            .expect("input write");
        state.begin_blend("rate", 36.0, 1.0).expect("input write");
        state.advance_blends(0.5);
        let mut tight = def.clone();
        tight.system.parameters[0].range = Some(RangeDef { min: 0.0, max: 12.0 });
        state.reload_asset(&tight);
        assert!(float_of(&state, "rate") <= 12.0 + 1e-4);
        match state.runtime("rate") {
            Some(VfxParamValue::Float(v)) => assert!(*v <= 12.0 + 1e-4),
            other => panic!("expected float, got {other:?}"),
        }
        let blend = state.blends().iter().find(|b| b.input == "rate").expect("blend");
        assert!(blend.to <= 12.0 + 1e-4);
        assert!(blend.from <= 12.0 + 1e-4);
    }

    #[test]
    fn effect_inputs_pool_clear_drops_runtime() {
        let def = effect();
        let mut state = EffectInputState::from_def(&def);
        state
            .set_placed("rate", VfxParamValue::Float(2.0))
            .expect("input write");
        state
            .set_runtime("rate", VfxParamValue::Float(9.0))
            .expect("input write");
        state.begin_blend("rate", 30.0, 1.0).expect("input write");
        state.clear_all_runtime();
        assert!(state.runtime("rate").is_none());
        assert!(state.blends().is_empty());
        assert!((float_of(&state, "rate") - 2.0).abs() < 1e-6);
        state.clear_placed("rate").expect("input write");
        assert!((float_of(&state, "rate") - 10.0).abs() < 1e-6);
        let fresh = EffectInputState::from_def(&def);
        assert!((float_of(&fresh, "rate") - 10.0).abs() < 1e-6);
    }

    #[test]
    fn effect_inputs_promote_rename_delete() {
        let mut def = effect();
        def.system.parameters.clear();
        def.system.param_bindings.clear();
        promote_field(&mut def, "main", "spawn.rate", "rate").expect("input write");
        assert_eq!(def.system.parameters.len(), 1);
        assert!(
            matches!(def.system.parameters[0].default, VfxParamValue::Float(v) if (v - 10.0).abs() < 1e-6)
        );
        bind_input(&mut def, "rate", "sparks", "spawn.rate").expect("input write");
        bind_input(&mut def, "rate", "glow", "spawn.rate").expect("input write");
        assert_eq!(def.system.param_bindings.len(), 3);
        rename_input(&mut def, "rate", "spawn_rate").expect("input write");
        assert!(def.system.param_bindings.iter().all(|b| b.param == "spawn_rate"));
        def.validate().expect("input write");
        delete_input(&mut def, "spawn_rate").expect("input write");
        assert!(def.system.parameters.is_empty());
        assert!(def.system.param_bindings.is_empty());
        for emitter in &def.emitters {
            assert!(matches!(emitter.spawn.mode, SpawnMode::Rate(r) if (r - 10.0).abs() < 1e-6));
        }
        def.validate().expect("input write");
        assert_eq!(
            promote_field(&mut def, "main", "render.mesh", "mesh"),
            Err(InputError::BadTarget)
        );
        assert_eq!(
            promote_field(&mut def, "main", "spawn.rate", "1rate"),
            Err(InputError::BadName)
        );
    }

    #[test]
    fn effect_inputs_stage_rule_on_probe() {
        let def = effect();
        let settings = ProbeSettings {
            dt: 1.0 / 60.0,
            ground: None,
            seed: 1,
            ..ProbeSettings::default()
        };
        let origin = Vec3::ZERO;
        let forward = Vec3::Z;
        let mut sim = DeterministicEffectSim::new(&def, settings, origin, forward);
        for _ in 0..8 {
            sim.step(&def, origin, forward);
        }
        let before = sim.particle_readback();
        let main_before: Vec<_> = before.iter().filter(|p| p.emitter == 0).collect();
        assert!(main_before.iter().any(|p| p.age > settings.dt));
        assert!(main_before.iter().all(|p| (p.size - 0.2).abs() < 1e-4));
        promote_is_size(&def);
        let sized_def = sized(&def);
        let mut state = EffectInputState::from_def(&sized_def);
        state
            .set_runtime("size", VfxParamValue::Float(0.8))
            .expect("input write");
        let driven = state.apply_to_def(&sized_def);
        // Rate 10 at 1/60 leaves a fractional accumulator, so a birth can take a few fixed steps.
        let mut saw_birth = false;
        for _ in 0..8 {
            sim.step(&driven, origin, forward);
            let after = sim.particle_readback();
            let old: Vec<_> = after
                .iter()
                .filter(|p| p.emitter == 0 && p.age > settings.dt + 1e-4)
                .collect();
            let born: Vec<_> = after
                .iter()
                .filter(|p| p.emitter == 0 && p.age <= settings.dt + 1e-4)
                .collect();
            if born.is_empty() {
                continue;
            }
            assert!(!old.is_empty());
            assert!(old.iter().all(|p| (p.size - 0.2).abs() < 1e-3));
            assert!(born.iter().all(|p| (p.size - 0.8).abs() < 1e-3));
            let speed_before: f32 = old.iter().map(|p| p.speed).sum::<f32>() / old.len() as f32;
            let mut drag = EffectInputState::from_def(&driven);
            drag.set_runtime("drag", VfxParamValue::Float(30.0))
                .expect("input write");
            let dragged = drag.apply_to_def(&driven);
            sim.step(&dragged, origin, forward);
            let slowed = sim.particle_readback();
            let still: Vec<_> = slowed
                .iter()
                .filter(|p| p.emitter == 0 && p.age > settings.dt * 2.0)
                .collect();
            assert!(!still.is_empty());
            let speed_after: f32 = still.iter().map(|p| p.speed).sum::<f32>() / still.len() as f32;
            assert!(speed_after < speed_before);
            saw_birth = true;
            break;
        }
        assert!(saw_birth);
    }

    fn sized(def: &VfxSystemDef) -> VfxSystemDef {
        let mut out = def.clone();
        out.system.parameters.push(VfxParamDef {
            name: "size".into(),
            default: VfxParamValue::Float(0.2),
            range: None,
        });
        out.system.parameters.push(VfxParamDef {
            name: "drag".into(),
            default: VfxParamValue::Float(0.0),
            range: Some(RangeDef { min: 0.0, max: 100.0 }),
        });
        out.system.param_bindings.push(VfxParamBinding {
            param: "size".into(),
            emitter: "main".into(),
            target: "init.size".into(),
        });
        out.system.param_bindings.push(VfxParamBinding {
            param: "drag".into(),
            emitter: String::new(),
            target: "update.drag".into(),
        });
        out
    }

    fn promote_is_size(def: &VfxSystemDef) {
        let mut copy = def.clone();
        promote_field(&mut copy, "main", "init.size", "size").expect("input write");
        assert!(
            matches!(copy.system.parameters.last().expect("input write").default, VfxParamValue::Float(v) if (v - 0.2).abs() < 1e-6)
        );
    }

    #[test]
    fn effect_inputs_scrub_hash_matches() {
        let def = effect();
        let mut state = EffectInputState::from_def(&def);
        state
            .set_runtime("rate", VfxParamValue::Float(12.0))
            .expect("input write");
        let driven = state.apply_to_def(&def);
        let settings = ProbeSettings {
            dt: 1.0 / 60.0,
            ground: None,
            seed: 3,
            ..ProbeSettings::default()
        };
        let origin = Vec3::new(1.0, 0.0, 0.0);
        let forward = Vec3::Z;
        let run = |steps: u32| {
            let mut sim = DeterministicEffectSim::new(&driven, settings, origin, forward);
            for _ in 0..steps {
                sim.step(&driven, origin, forward);
            }
            (sim.state_hash(), sim.live_particles())
        };
        let from_start = run(120);
        let _other_time = run(40);
        let from_other = run(120);
        assert_eq!(from_start, from_other);
        assert!(from_start.1 > 0);
    }

    #[test]
    fn effect_inputs_two_instances_resolve_independently() {
        let def = effect();
        let mut a = EffectInputState::from_def(&def);
        let mut b = EffectInputState::from_def(&def);
        a.set_placed("tint", VfxParamValue::Color([1.0, 0.0, 0.0, 1.0]))
            .expect("input write");
        b.set_placed("tint", VfxParamValue::Color([0.0, 0.0, 1.0, 1.0]))
            .expect("input write");
        let da = a.apply_to_def(&def);
        let db = b.apply_to_def(&def);
        assert_ne!(da.emitters[0].init.color, db.emitters[0].init.color);
        assert_eq!(a.resolved("rate"), b.resolved("rate"));
    }

    #[test]
    fn effect_inputs_track_and_orders() {
        let keys = [
            InputTrackKey {
                t: 0.0,
                value: VfxParamValue::Float(0.0),
            },
            InputTrackKey {
                t: 1.0,
                value: VfxParamValue::Float(10.0),
            },
        ];
        match sample_track(&keys, 0.25) {
            Some(VfxParamValue::Float(v)) => assert!((v - 2.5).abs() < 1e-4),
            other => panic!("{other:?}"),
        }
        let colors = [
            InputTrackKey {
                t: 0.0,
                value: VfxParamValue::Color([0.0, 0.0, 0.0, 1.0]),
            },
            InputTrackKey {
                t: 1.0,
                value: VfxParamValue::Color([1.0, 0.0, 0.0, 1.0]),
            },
        ];
        match sample_track(&colors, 0.5) {
            Some(VfxParamValue::Color(c)) => assert!((c[0] - 0.5).abs() < 1e-4),
            other => panic!("{other:?}"),
        }
        let curve = VfxParamValue::Curve(vec![FloatKey { t: 0.0, v: 1.0 }]);
        let curves = [
            InputTrackKey {
                t: 0.0,
                value: curve.clone(),
            },
            InputTrackKey {
                t: 1.0,
                value: VfxParamValue::Curve(vec![FloatKey { t: 0.0, v: 2.0 }]),
            },
        ];
        assert_eq!(sample_track(&curves, 0.4), Some(curve));
        let def = effect();
        let mut state = EffectInputState::from_def(&def);
        apply_orders(
            &mut state,
            &[InputOrder {
                input: "rate".into(),
                clear: false,
                number: Some(5.0),
                color: None,
                blend_seconds: 0.0,
            }],
        )
        .expect("input write");
        assert!((float_of(&state, "rate") - 5.0).abs() < 1e-6);
        apply_orders(
            &mut state,
            &[InputOrder {
                input: "tint".into(),
                clear: false,
                number: Some(1.0),
                color: None,
                blend_seconds: 0.0,
            }],
        )
        .expect_err("kind mismatch");
        assert!(matches!(state.resolved("tint"), Some(VfxParamValue::Color(c)) if c == [1.0, 1.0, 1.0, 1.0]));
        apply_orders(
            &mut state,
            &[InputOrder {
                input: "rate".into(),
                clear: true,
                number: None,
                color: None,
                blend_seconds: 0.0,
            }],
        )
        .expect("input write");
        assert!((float_of(&state, "rate") - 10.0).abs() < 1e-6);
    }

    #[test]
    fn effect_inputs_asset_switch_keeps_matching_kind() {
        let def = effect();
        let mut state = EffectInputState::from_def(&def);
        state
            .set_placed("rate", VfxParamValue::Float(8.0))
            .expect("input write");
        state
            .set_runtime("tint", VfxParamValue::Color([0.1, 0.2, 0.3, 1.0]))
            .expect("input write");
        let mut next = def.clone();
        next.system.parameters.retain(|p| p.name != "tint");
        next.system.param_bindings.retain(|b| b.param != "tint");
        state.switch_asset(&next, false);
        assert!(state.placed("rate").is_some());
        assert!(state.runtime("tint").is_none());
        assert!(state.orphans().iter().any(|o| o.name == "tint"));
        state.switch_asset(&def, true);
        assert!(state.placed("rate").is_none());
        assert!(state.orphans().is_empty());
        assert!((float_of(&state, "rate") - 10.0).abs() < 1e-6);
    }

    #[test]
    fn effect_inputs_curve_override_reaches_the_field() {
        let def = effect();
        let mut state = EffectInputState::from_def(&def);
        let curve = vec![FloatKey { t: 0.0, v: 2.0 }, FloatKey { t: 1.0, v: 0.25 }];
        state
            .set_runtime("scale_curve", VfxParamValue::Curve(curve.clone()))
            .expect("input write");
        let applied = state.apply_to_def(&def);
        assert_eq!(applied.emitters[0].update.size_over_life, curve);
        assert!(applied.emitters[1].update.size_over_life.is_empty());
    }

    #[test]
    fn effect_inputs_burst_and_lifetime_reach_the_field() {
        let mut def = effect();
        def.emitters[0].spawn.mode = SpawnMode::Burst(4);
        def.system.parameters.push(VfxParamDef {
            name: "burst".into(),
            default: VfxParamValue::Float(4.0),
            range: Some(RangeDef { min: 0.0, max: 64.0 }),
        });
        def.system.parameters.push(VfxParamDef {
            name: "life".into(),
            default: VfxParamValue::Float(1.0),
            range: Some(RangeDef { min: 0.0, max: 8.0 }),
        });
        def.system.param_bindings.push(VfxParamBinding {
            param: "burst".into(),
            emitter: "main".into(),
            target: "spawn.burst".into(),
        });
        def.system.param_bindings.push(VfxParamBinding {
            param: "life".into(),
            emitter: "main".into(),
            target: "init.lifetime".into(),
        });
        def.validate().expect("fixture");
        let mut state = EffectInputState::from_def(&def);
        state
            .set_runtime("burst", VfxParamValue::Float(12.4))
            .expect("input write");
        state
            .set_runtime("life", VfxParamValue::Float(2.5))
            .expect("input write");
        let applied = state.apply_to_def(&def);
        assert!(matches!(applied.emitters[0].spawn.mode, SpawnMode::Burst(12)));
        assert!((applied.emitters[0].spawn.lifetime.min - 2.5).abs() < 1e-6);
        assert!((applied.emitters[0].spawn.lifetime.max - 2.5).abs() < 1e-6);
        assert!(matches!(applied.emitters[1].spawn.mode, SpawnMode::Rate(_)));
    }

    #[test]
    fn effect_input_overrides_two_copies_save_reload_and_resolve() {
        let def = effect();
        let mut red = EffectInputState::from_def(&def);
        red.set_placed("tint", VfxParamValue::Color([1.0, 0.0, 0.0, 1.0]))
            .expect("red");
        red.set_runtime("rate", VfxParamValue::Float(3.0))
            .expect("runtime is not saved");
        let mut blue = EffectInputState::from_def(&def);
        blue.set_placed("tint", VfxParamValue::Color([0.0, 0.0, 1.0, 1.0]))
            .expect("blue");
        let saved_red = saved_overrides(&red);
        assert!(
            saved_red.applied.iter().all(|row| row.name != "rate"),
            "a runtime write is not part of the saved copy"
        );
        let mut level = regia_scene::effect_inputs::LevelEffectInputs::default();
        level.copies.push(regia_scene::effect_inputs::PlacedEffectCopy {
            id: 1,
            asset: "vfx/fountain.vfx.ron".into(),
            overrides: saved_red,
        });
        level.copies.push(regia_scene::effect_inputs::PlacedEffectCopy {
            id: 2,
            asset: "vfx/fountain.vfx.ron".into(),
            overrides: saved_overrides(&blue),
        });
        let mut scene = regia_scene::format::SceneFile::new();
        level.write_to(&mut scene).expect("write");
        let text = scene.to_ron_string().expect("save");
        let loaded_file = regia_scene::format::SceneFile::from_ron_str(&text).expect("reload");
        let loaded = regia_scene::effect_inputs::LevelEffectInputs::from_scene(&loaded_file)
            .expect("present")
            .expect("parses");
        assert_eq!(loaded, level);
        let a = load_saved_overrides(&def, &loaded.copies[0].overrides);
        let b = load_saved_overrides(&def, &loaded.copies[1].overrides);
        assert!(matches!(a.resolved("tint"), Some(VfxParamValue::Color(c)) if c == [1.0, 0.0, 0.0, 1.0]));
        assert!(matches!(b.resolved("tint"), Some(VfxParamValue::Color(c)) if c == [0.0, 0.0, 1.0, 1.0]));
        assert!((float_of(&a, "rate") - 10.0).abs() < 1e-6);
        assert!((float_of(&b, "rate") - 10.0).abs() < 1e-6);
        let da = a.apply_to_def(&def);
        let db = b.apply_to_def(&def);
        assert_ne!(da.emitters[0].init.color, db.emitters[0].init.color);
        assert_eq!(da.emitters[0].spawn.mode, db.emitters[0].spawn.mode);
    }

    #[test]
    fn effect_input_orphan_saved_unchanged_and_not_applied() {
        let def = effect();
        let mut state = EffectInputState::from_def(&def);
        state
            .set_placed("rate", VfxParamValue::Float(7.0))
            .expect("placed");
        state
            .set_runtime("tint", VfxParamValue::Color([0.2, 0.3, 0.4, 1.0]))
            .expect("runtime");
        let saved = saved_overrides(&state);
        assert_eq!(saved.applied.len(), 1);
        assert_eq!(saved.applied[0].name, "rate");
        assert!((saved.applied[0].number - 7.0).abs() < 1e-6);
        assert!(saved.orphans.is_empty());
        assert!(saved.applied.iter().all(|row| row.name != "tint"));
        let mut dropped = def.clone();
        dropped.system.parameters.retain(|param| param.name != "rate");
        dropped
            .system
            .param_bindings
            .retain(|binding| binding.param != "rate");
        dropped.validate().expect("asset without rate");
        let loaded = load_saved_overrides(&dropped, &saved);
        assert!(loaded.placed("rate").is_none());
        let orphan = loaded
            .orphans()
            .iter()
            .find(|row| row.name == "rate")
            .expect("orphan kept");
        assert!(matches!(orphan.value, VfxParamValue::Float(v) if (v - 7.0).abs() < 1e-6));
        assert_eq!(orphan.layer, OverrideLayer::Placed);
        let applied = loaded.apply_to_def(&dropped);
        assert!(matches!(
            applied.emitters[0].spawn.mode,
            SpawnMode::Rate(rate) if (rate - 10.0).abs() < 1e-6
        ));
        let again = saved_overrides(&loaded);
        assert!(again.applied.iter().all(|row| row.name != "rate"));
        assert_eq!(again.orphans.len(), 1);
        assert_eq!(again.orphans[0].name, "rate");
        assert!((again.orphans[0].number - 7.0).abs() < 1e-6);
        let restored = load_saved_overrides(&def, &again);
        assert!(matches!(
            restored.placed("rate"),
            Some(VfxParamValue::Float(v)) if (v - 7.0).abs() < 1e-6
        ));
        assert!(restored.orphans().iter().all(|row| row.name != "rate"));
    }
}
