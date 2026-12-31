// SPDX-License-Identifier: MPL-2.0
//! The dial registry. `set` only queues. `apply_pending` commits at a tick boundary.

use std::collections::{BTreeMap, BTreeSet};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use crate::dial::{Dial, DialKind, DialSpec, MAX_DIALS, TuneValue};
use crate::error::{self, TuneError};
use crate::format::{
    self, FilePresetKind, TuneFile, TuneFilePreset, check_preset_name, file_to_value, value_to_file,
};

pub use crate::format::SHIPPED_BASELINE_NAME;

const MAX_LOG: usize = 4096;
const MAX_CONTEXT: usize = 256;

/// Who queued a change. The journal stores this; the event stream does too.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TuneSource {
    /// In-game panel.
    Panel,
    /// Editor dock.
    Editor,
    /// Game agent server.
    Agent,
    /// Script host.
    Lua,
    /// A preset apply or the baseline.
    Preset,
    /// A dev session replaying a remote change. Nothing sends this yet.
    Net,
}

impl TuneSource {
    /// `panel`, `editor`, `agent`, `lua`, `preset` or `net`.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Panel => "panel",
            Self::Editor => "editor",
            Self::Agent => "agent",
            Self::Lua => "lua",
            Self::Preset => "preset",
            Self::Net => "net",
        }
    }

    /// Parses the tokens from [`TuneSource::as_str`].
    #[must_use]
    pub fn parse(text: &str) -> Option<Self> {
        match text {
            "panel" => Some(Self::Panel),
            "editor" => Some(Self::Editor),
            "agent" => Some(Self::Agent),
            "lua" => Some(Self::Lua),
            "preset" => Some(Self::Preset),
            "net" => Some(Self::Net),
            _ => None,
        }
    }
}

/// One committed change, without a wall clock, so a replay can re-apply it.
#[derive(Debug, Clone, PartialEq)]
pub struct TuneEvent {
    /// Sim tick the change landed on.
    pub tick: u64,
    /// Dial id.
    pub id: String,
    /// Live value before the commit.
    pub old: TuneValue,
    /// Live value after the commit.
    pub new: TuneValue,
    /// Who queued it.
    pub source: TuneSource,
}

/// A committed change plus the wall clock sampled once for that `apply_pending` call.
#[derive(Debug, Clone, PartialEq)]
pub struct JournalEntry {
    /// Sim tick the change landed on.
    pub tick: u64,
    /// Unix milliseconds from the set's clock. Tests inject a fixed clock.
    pub wall_unix_ms: u64,
    /// Dial id.
    pub id: String,
    /// Live value before the commit.
    pub old: TuneValue,
    /// Live value after the commit.
    pub new: TuneValue,
    /// Who queued it.
    pub source: TuneSource,
}

/// Shown value minus the shipped value. `value` is the shown side (pending, else live).
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum TuneDelta {
    /// Shown and shipped are the same bits.
    Unchanged,
    /// Float dial.
    F32 {
        /// Shipped value.
        shipped: f32,
        /// Shown value.
        value: f32,
        /// `value - shipped`, with `-0.0` rewritten as `+0.0`.
        delta: f32,
    },
    /// Integer dial. `delta` saturates to `i32`.
    I32 {
        /// Shipped value.
        shipped: i32,
        /// Shown value.
        value: i32,
        /// Saturated `value - shipped`.
        delta: i32,
    },
    /// Switch.
    Bool {
        /// Shipped value.
        shipped: bool,
        /// Shown value.
        value: bool,
    },
    /// Choice index.
    Choice {
        /// Shipped index.
        shipped: u32,
        /// Shown index.
        value: u32,
    },
    /// Multiplier.
    Multiplier {
        /// Shipped factor.
        shipped: f32,
        /// Shown factor.
        value: f32,
        /// `value - shipped`, with `-0.0` rewritten as `+0.0`.
        delta: f32,
    },
}

/// Where a preset came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PresetKind {
    /// Always present. Not stored in the file.
    ShippedBaseline,
    /// Shipped with the game data.
    Game,
    /// Saved while tuning.
    User,
}

impl PresetKind {
    /// `baseline`, `game` or `user`.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::ShippedBaseline => "baseline",
            Self::Game => "game",
            Self::User => "user",
        }
    }
}

/// A named partial value map.
#[derive(Debug, Clone, PartialEq)]
pub struct Preset {
    /// Display name.
    pub name: String,
    /// Short explanation. Empty for the baseline.
    pub note: String,
    /// Which list it belongs to.
    pub kind: PresetKind,
    /// Dial id to stored value.
    pub values: BTreeMap<String, TuneValue>,
}

#[derive(Clone)]
struct Pending {
    value: TuneValue,
    source: TuneSource,
}

/// Shipped baseline plus the live overlay.
///
/// [`TuneSet::get`] and [`TuneSet::read`] return the committed live value, which is what a sim
/// copies. [`TuneSet::shown`] returns the queued value when one exists, which is what a slider
/// draws. [`TuneSet::set`] never changes live values; [`TuneSet::apply_pending`] does, once per tick.
pub struct TuneSet {
    specs: Vec<DialSpec>,
    shipped: Vec<TuneValue>,
    live: Vec<TuneValue>,
    ids: BTreeMap<String, u32>,
    pending: Vec<Option<Pending>>,
    order: Vec<u32>,
    journal: Vec<JournalEntry>,
    events: Vec<TuneEvent>,
    game_presets: BTreeMap<String, Preset>,
    user_presets: BTreeMap<String, Preset>,
    generation: u64,
    live_edit: bool,
    /// When false, [`TuneSet::save_as_shipped`] returns `tune_shipped_pinned`.
    /// [`TuneSet::export_patch`] stays available. The caller always supplies the path.
    allow_save_as_shipped: bool,
    clock: fn() -> u64,
    context: String,
}

impl Default for TuneSet {
    fn default() -> Self {
        Self::new()
    }
}

impl TuneSet {
    /// Editing is on when this build has `debug_assertions` or the `dev` feature.
    #[must_use]
    pub fn new() -> Self {
        Self::with_live_edit(cfg!(any(debug_assertions, feature = "dev")))
    }

    /// `on == false` is the shipping default: loads still apply, edits return `tune_editing_locked`.
    #[must_use]
    pub fn with_live_edit(on: bool) -> Self {
        Self {
            specs: Vec::new(),
            shipped: Vec::new(),
            live: Vec::new(),
            ids: BTreeMap::new(),
            pending: Vec::new(),
            order: Vec::new(),
            journal: Vec::new(),
            events: Vec::new(),
            game_presets: BTreeMap::new(),
            user_presets: BTreeMap::new(),
            generation: 0,
            live_edit: on,
            allow_save_as_shipped: true,
            clock: wall_millis,
            context: String::new(),
        }
    }

    /// Whether [`TuneSet::save_as_shipped`] may replace the baseline. The default is on.
    #[must_use]
    pub fn allow_save_as_shipped(&self) -> bool {
        self.allow_save_as_shipped
    }

    /// Turns [`TuneSet::save_as_shipped`] off when a game keeps its shipped numbers in code.
    /// [`TuneSet::export_patch`] and [`TuneSet::export_patch_to`] still write, and the path is
    /// the one the caller passes.
    pub fn set_allow_save_as_shipped(&mut self, allow: bool) {
        self.allow_save_as_shipped = allow;
    }

    /// True when a committed live value differs from shipped. A queued edit does not count
    /// until [`TuneSet::apply_pending`].
    #[must_use]
    pub fn is_tuned(&self) -> bool {
        self.live
            .iter()
            .zip(self.shipped.iter())
            .any(|(live, shipped)| !live.same_bits(shipped))
    }

    /// FNV-1a 64 of the committed values that differ from shipped, sorted by id.
    ///
    /// The result is `0` when [`TuneSet::is_tuned`] is false. Each differing dial contributes
    /// its UTF-8 id, a `0` byte, a kind byte (`1` f32, `2` i32, `3` bool, `4` choice, `5`
    /// multiplier), then the live payload in little-endian (`f32` bits with `-0` stored as
    /// `+0`, `i32`, one `0`/`1` byte, or `u32`). A hash that lands on `0` is returned as `1`.
    #[must_use]
    pub fn tune_fingerprint(&self) -> u64 {
        let mut order: Vec<usize> = (0..self.specs.len()).collect();
        order.sort_by(|&left, &right| self.specs[left].id.cmp(&self.specs[right].id));
        let mut hash = FNV_OFFSET;
        let mut changed = false;
        for index in order {
            if self.live[index].same_bits(&self.shipped[index]) {
                continue;
            }
            changed = true;
            fnv_bytes(&mut hash, self.specs[index].id.as_bytes());
            fnv_byte(&mut hash, 0);
            hash_live(&mut hash, &self.live[index]);
        }
        if !changed {
            0
        } else if hash == 0 {
            1
        } else {
            hash
        }
    }

    /// Replaces the wall clock used when a change is journaled. The default is Unix milliseconds.
    pub fn set_clock(&mut self, clock: fn() -> u64) {
        self.clock = clock;
    }

    /// Whether [`TuneSet::set`] and the other edit calls are accepted.
    #[must_use]
    pub fn live_edit(&self) -> bool {
        self.live_edit
    }

    /// Panel context, such as the weapon or vehicle that is active. Not an edit.
    #[must_use]
    pub fn context(&self) -> &str {
        &self.context
    }

    /// Sets the panel context. Empty is allowed. Control characters are refused.
    pub fn set_context(&mut self, context: impl Into<String>) -> Result<(), TuneError> {
        let context = context.into();
        if context.len() > MAX_CONTEXT || context.chars().any(char::is_control) {
            return Err(error::format_err(
                "context must be at most 256 bytes and have no control characters",
            ));
        }
        self.context = context;
        Ok(())
    }

    /// How many dials are registered.
    #[must_use]
    pub fn len(&self) -> usize {
        self.specs.len()
    }

    /// No dials yet.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.specs.is_empty()
    }

    /// Registered specs, in registration order.
    #[must_use]
    pub fn specs(&self) -> &[DialSpec] {
        &self.specs
    }

    /// Bumps when live values, shipped values, or a load that clears a queue, actually change.
    #[must_use]
    pub fn generation(&self) -> u64 {
        self.generation
    }

    /// Queued edits that have not been committed.
    #[must_use]
    pub fn pending_count(&self) -> usize {
        self.order.len()
    }

    /// Spec for `id`.
    #[must_use]
    pub fn spec(&self, id: &str) -> Option<&DialSpec> {
        self.lookup(id).ok().map(|index| &self.specs[index])
    }

    /// Registers a float dial. The initial value is both the shipped and the live value.
    pub fn register_f32(&mut self, spec: DialSpec, initial: f32) -> Result<Dial<f32>, TuneError> {
        self.register_kind(spec, TuneValue::F32(initial), DialKindTag::F32)
    }

    /// Registers an integer dial.
    pub fn register_i32(&mut self, spec: DialSpec, initial: i32) -> Result<Dial<i32>, TuneError> {
        self.register_kind(spec, TuneValue::I32(initial), DialKindTag::I32)
    }

    /// Registers a switch.
    pub fn register_bool(&mut self, spec: DialSpec, initial: bool) -> Result<Dial<bool>, TuneError> {
        self.register_kind(spec, TuneValue::Bool(initial), DialKindTag::Bool)
    }

    /// Registers a choice. `initial` is a label index.
    pub fn register_choice(&mut self, spec: DialSpec, initial: u32) -> Result<Dial<u32>, TuneError> {
        self.register_kind(spec, TuneValue::Choice(initial), DialKindTag::Choice)
    }

    /// Registers a multiplier. The handle is [`Dial<f32>`], same as a float dial.
    pub fn register_multiplier(&mut self, spec: DialSpec, initial: f32) -> Result<Dial<f32>, TuneError> {
        self.register_kind(spec, TuneValue::Multiplier(initial), DialKindTag::Multiplier)
    }

    /// Live value. A sim reads this, not [`TuneSet::shown`].
    #[must_use]
    pub fn get(&self, id: &str) -> Option<TuneValue> {
        self.lookup(id).ok().map(|index| self.live[index].clone())
    }

    /// Queued value when one is waiting, otherwise the live value.
    #[must_use]
    pub fn shown(&self, id: &str) -> Option<TuneValue> {
        self.lookup(id).ok().map(|index| self.shown_at(index))
    }

    /// Whether `id` has a queued edit. `None` when the id is unknown.
    #[must_use]
    pub fn is_queued(&self, id: &str) -> Option<bool> {
        self.lookup(id).ok().map(|index| self.pending[index].is_some())
    }

    /// Shipped value.
    #[must_use]
    pub fn shipped(&self, id: &str) -> Option<TuneValue> {
        self.lookup(id).ok().map(|index| self.shipped[index].clone())
    }

    /// Live value through a [`Dial`] handle. Does not hash. A handle from another set reads as zero.
    #[must_use]
    pub fn read<T: DialRead>(&self, dial: Dial<T>) -> T {
        self.live
            .get(dial.index() as usize)
            .and_then(T::from_stored)
            .unwrap_or_else(T::absent)
    }

    /// 0..1 position of the shown value.
    #[must_use]
    pub fn norm_of(&self, id: &str) -> Option<f64> {
        let index = self.lookup(id).ok()?;
        let shown = self.shown_at(index);
        self.specs[index].to_norm(&shown).ok()
    }

    /// Queues `value`. The live value stays put until [`TuneSet::apply_pending`].
    ///
    /// A second queue for the same id replaces the first in place. A value that snaps to the
    /// current live value drops the queue entry instead.
    pub fn set(&mut self, id: &str, value: TuneValue, source: TuneSource) -> Result<(), TuneError> {
        self.ensure_edit()?;
        let index = self.lookup(id)?;
        let stored = self.specs[index].normalize_value(value)?;
        self.queue_value(index, stored, source);
        Ok(())
    }

    /// Commits the queue in order. One clock sample stamps every journal row from this call.
    /// Generation advances only when at least one live value changes.
    pub fn apply_pending(&mut self, tick: u64) {
        let _span = tracing::debug_span!("tune.apply_pending", tick).entered();
        if self.order.is_empty() {
            return;
        }
        let wall = (self.clock)();
        let order = std::mem::take(&mut self.order);
        let mut changed = false;
        for index_u in order {
            if self.commit_one(index_u, tick, wall) {
                changed = true;
            }
        }
        if changed {
            self.generation = self.generation.saturating_add(1);
        }
    }

    /// Events since the last drain, oldest first. At most 4096 are kept.
    pub fn drain_events(&mut self) -> Vec<TuneEvent> {
        std::mem::take(&mut self.events)
    }

    /// Committed changes, oldest first. At most 4096 are kept.
    #[must_use]
    pub fn journal(&self) -> &[JournalEntry] {
        &self.journal
    }

    /// How many shown values differ from shipped.
    #[must_use]
    pub fn changed_count(&self) -> usize {
        (0..self.specs.len()).filter(|index| self.differs(*index)).count()
    }

    /// Shown values in `group` that differ from shipped. An unknown group is `0`.
    #[must_use]
    pub fn changed_count_in(&self, group: &str) -> usize {
        self.specs
            .iter()
            .enumerate()
            .filter(|(index, spec)| spec.group == group && self.differs(*index))
            .count()
    }

    /// Every group name, sorted, with its changed count.
    #[must_use]
    pub fn groups(&self) -> Vec<(String, usize)> {
        let names: BTreeSet<String> = self.specs.iter().map(|spec| spec.group.clone()).collect();
        names
            .into_iter()
            .map(|name| {
                let changed = self.changed_count_in(&name);
                (name, changed)
            })
            .collect()
    }

    /// Shown minus shipped. `None` when `id` is unknown.
    #[must_use]
    pub fn delta(&self, id: &str) -> Option<TuneDelta> {
        let index = self.lookup(id).ok()?;
        Some(delta_of(
            &self.specs[index],
            &self.shipped[index],
            &self.shown_at(index),
        ))
    }

    /// Locale-independent delta label. Numeric zero has no plus sign (`0 m/s`, `0.00x`).
    /// An unchanged switch or choice is an empty string.
    #[must_use]
    pub fn delta_text(&self, id: &str) -> Option<String> {
        let index = self.lookup(id).ok()?;
        Some(delta_text_of(
            &self.specs[index],
            &self.shipped[index],
            &self.shown_at(index),
        ))
    }

    /// Queues the shipped value for one dial. Returns how many shown values moved (`0` or `1`).
    pub fn reset_id(&mut self, id: &str, source: TuneSource) -> Result<usize, TuneError> {
        self.ensure_edit()?;
        let index = self.lookup(id)?;
        Ok(usize::from(self.queue_shipped(index, source)))
    }

    /// Queues the shipped value for every dial in `group`. An unknown group returns `Ok(0)`.
    pub fn reset_group(&mut self, group: &str, source: TuneSource) -> Result<usize, TuneError> {
        self.ensure_edit()?;
        let indexes = self.indexes_in(group);
        if indexes.is_empty() {
            return Ok(0);
        }
        Ok(self.queue_many_shipped(&indexes, source))
    }

    /// Queues the shipped value for every dial that is not already showing it.
    pub fn reset_all(&mut self, source: TuneSource) -> Result<usize, TuneError> {
        self.ensure_edit()?;
        let indexes: Vec<usize> = (0..self.specs.len()).collect();
        Ok(self.queue_many_shipped(&indexes, source))
    }

    /// Baseline, then game presets by name, then user presets by name.
    #[must_use]
    pub fn presets(&self) -> Vec<Preset> {
        let mut out = Vec::new();
        out.push(self.baseline_preset());
        out.extend(self.game_presets.values().cloned());
        out.extend(self.user_presets.values().cloned());
        out
    }

    /// Queues the preset. The baseline queues a reset of every dial that differs.
    /// Nothing is queued when a listed value fails its kind check.
    pub fn apply_preset(&mut self, name: &str) -> Result<usize, TuneError> {
        self.ensure_edit()?;
        if name == SHIPPED_BASELINE_NAME {
            return self.reset_all(TuneSource::Preset);
        }
        let preset = self.find_preset(name)?.clone();
        let mut planned = Vec::with_capacity(preset.values.len());
        for (id, value) in &preset.values {
            let index = self.lookup(id)?;
            let stored = self.specs[index].normalize_value(value.clone())?;
            planned.push((index, stored));
        }
        let mut moved = 0;
        for (index, stored) in planned {
            if self.queue_value(index, stored, TuneSource::Preset) {
                moved += 1;
            }
        }
        Ok(moved)
    }

    /// Stores a user preset of the current live values. `only_changed` keeps dials that differ
    /// from shipped. An existing name is `tune_preset_exists`.
    pub fn save_user_preset(&mut self, name: &str, note: &str, only_changed: bool) -> Result<(), TuneError> {
        self.ensure_edit()?;
        check_preset_name(name)?;
        check_note(note)?;
        if self.game_presets.contains_key(name) || self.user_presets.contains_key(name) {
            return Err(error::preset_exists(name));
        }
        let mut values = BTreeMap::new();
        for (index, spec) in self.specs.iter().enumerate() {
            if only_changed && self.live[index].same_bits(&self.shipped[index]) {
                continue;
            }
            values.insert(spec.id.clone(), self.live[index].clone());
        }
        self.user_presets.insert(
            name.to_string(),
            Preset {
                name: name.to_string(),
                note: note.to_string(),
                kind: PresetKind::User,
                values,
            },
        );
        Ok(())
    }

    /// Replaces live and shipped from a file immediately. Allowed while editing is locked.
    /// Not journaled. Pending edits are dropped.
    pub fn load_shipped_str(&mut self, text: &str) -> Result<(), TuneError> {
        let file = format::parse_tune(text)?;
        self.apply_loaded(&file)
    }

    /// Reads `path` and applies it like [`TuneSet::load_shipped_str`]. Files over 1 MiB are refused
    /// before the read of the body.
    pub fn load_shipped_path(&mut self, path: &Path) -> Result<(), TuneError> {
        let text = read_limited(path)?;
        self.load_shipped_str(&text)
    }

    /// Queues dial values from a patch and adds user presets. A `game` preset in the patch is
    /// `tune_format`. Requires live editing.
    pub fn import_patch_str(&mut self, text: &str, source: TuneSource) -> Result<(), TuneError> {
        self.ensure_edit()?;
        let file = format::parse_tune(text)?;
        self.import_file(&file, source)
    }

    /// Canonical patch: live values that differ from shipped, plus user presets.
    pub fn export_patch(&self) -> Result<String, TuneError> {
        format::to_canonical(&self.snapshot(false))
    }

    /// Writes [`TuneSet::export_patch`] atomically. Does not require live editing and does not
    /// change shipped values.
    pub fn export_patch_to(&self, path: &Path) -> Result<(), TuneError> {
        let text = self.export_patch()?;
        atomic_replace(path, text.as_bytes(), false).map(|_| ())
    }

    /// Writes every live value plus game and user presets, then copies live onto shipped.
    /// Keeps a `.bak` of the previous file. Pending edits stay pending. `path` is the caller's.
    /// Returns `tune_shipped_pinned` when [`TuneSet::allow_save_as_shipped`] is off, and writes
    /// nothing in that case.
    pub fn save_as_shipped(&mut self, path: &Path) -> Result<Option<PathBuf>, TuneError> {
        if !self.allow_save_as_shipped {
            return Err(error::shipped_pinned());
        }
        self.ensure_edit()?;
        let text = format::to_canonical(&self.snapshot(true))?;
        let backup = atomic_replace(path, text.as_bytes(), true)?;
        let mut changed = false;
        for (live, shipped) in self.live.iter().zip(self.shipped.iter_mut()) {
            if !live.same_bits(shipped) {
                *shipped = live.clone();
                changed = true;
            }
        }
        if changed {
            self.generation = self.generation.saturating_add(1);
        }
        Ok(backup)
    }

    fn register_kind<T>(
        &mut self,
        spec: DialSpec,
        initial: TuneValue,
        tag: DialKindTag,
    ) -> Result<Dial<T>, TuneError> {
        if !tag.matches(&spec.kind) {
            return Err(error::kind_mismatch(&spec.id));
        }
        spec.validate()?;
        spec.check_initial(&initial)?;
        let stored = spec.normalize_value(initial)?;
        if self.specs.len() >= MAX_DIALS {
            return Err(error::out_of_range("a set holds at most 4096 dials"));
        }
        if self.ids.contains_key(&spec.id) {
            return Err(error::duplicate_id(&spec.id));
        }
        let index = u32::try_from(self.specs.len())
            .map_err(|_| error::out_of_range("a set holds at most 4096 dials"))?;
        self.ids.insert(spec.id.clone(), index);
        self.specs.push(spec);
        self.shipped.push(stored.clone());
        self.live.push(stored);
        self.pending.push(None);
        Ok(Dial::new(index))
    }

    fn ensure_edit(&self) -> Result<(), TuneError> {
        if self.live_edit {
            Ok(())
        } else {
            Err(error::editing_locked())
        }
    }

    fn lookup(&self, id: &str) -> Result<usize, TuneError> {
        self.ids
            .get(id)
            .map(|index| *index as usize)
            .ok_or_else(|| error::unknown_id(id))
    }

    fn shown_at(&self, index: usize) -> TuneValue {
        match &self.pending[index] {
            Some(pending) => pending.value.clone(),
            None => self.live[index].clone(),
        }
    }

    fn differs(&self, index: usize) -> bool {
        !self.shown_at(index).same_bits(&self.shipped[index])
    }

    fn queue_value(&mut self, index: usize, value: TuneValue, source: TuneSource) -> bool {
        let Some(index_u) = u32::try_from(index).ok() else {
            return false;
        };
        if value.same_bits(&self.live[index]) {
            let removed = self.pending[index].take().is_some();
            if removed {
                self.order.retain(|slot| *slot != index_u);
            }
            return removed;
        }
        if let Some(slot) = &mut self.pending[index]
            && slot.value.same_bits(&value)
        {
            slot.source = source;
            return false;
        }
        let is_new = self.pending[index].is_none();
        self.pending[index] = Some(Pending { value, source });
        if is_new {
            self.order.push(index_u);
        }
        true
    }

    fn queue_shipped(&mut self, index: usize, source: TuneSource) -> bool {
        let shipped = self.shipped[index].clone();
        self.queue_value(index, shipped, source)
    }

    fn queue_many_shipped(&mut self, indexes: &[usize], source: TuneSource) -> usize {
        let mut moved = 0;
        for index in indexes {
            if self.queue_shipped(*index, source) {
                moved += 1;
            }
        }
        moved
    }

    fn indexes_in(&self, group: &str) -> Vec<usize> {
        self.specs
            .iter()
            .enumerate()
            .filter(|(_, spec)| spec.group == group)
            .map(|(index, _)| index)
            .collect()
    }

    fn commit_one(&mut self, index_u: u32, tick: u64, wall: u64) -> bool {
        let Some(index) = usize::try_from(index_u).ok() else {
            return false;
        };
        let Some(pending) = self.pending.get_mut(index).and_then(Option::take) else {
            return false;
        };
        if pending.value.same_bits(&self.live[index]) {
            return false;
        }
        let old = self.live[index].clone();
        self.live[index] = pending.value.clone();
        let id = self.specs[index].id.clone();
        push_log(
            &mut self.journal,
            JournalEntry {
                tick,
                wall_unix_ms: wall,
                id: id.clone(),
                old: old.clone(),
                new: pending.value.clone(),
                source: pending.source,
            },
        );
        push_log(
            &mut self.events,
            TuneEvent {
                tick,
                id,
                old,
                new: pending.value,
                source: pending.source,
            },
        );
        true
    }

    fn baseline_preset(&self) -> Preset {
        let mut values = BTreeMap::new();
        for (spec, shipped) in self.specs.iter().zip(self.shipped.iter()) {
            values.insert(spec.id.clone(), shipped.clone());
        }
        Preset {
            name: SHIPPED_BASELINE_NAME.to_string(),
            note: String::new(),
            kind: PresetKind::ShippedBaseline,
            values,
        }
    }

    fn find_preset(&self, name: &str) -> Result<&Preset, TuneError> {
        match (self.game_presets.get(name), self.user_presets.get(name)) {
            (Some(_), Some(_)) => Err(error::preset_exists(name)),
            (Some(preset), None) | (None, Some(preset)) => Ok(preset),
            (None, None) => Err(error::preset_unknown(name)),
        }
    }

    fn apply_loaded(&mut self, file: &TuneFile) -> Result<(), TuneError> {
        let updates = self.read_dial_updates(&file.dials)?;
        let game = self.presets_of_kind(file, FilePresetKind::Game)?;
        let user = self.presets_of_kind(file, FilePresetKind::User)?;
        let mut changed = !self.order.is_empty();
        for (index, stored) in updates {
            if !self.live[index].same_bits(&stored) || !self.shipped[index].same_bits(&stored) {
                changed = true;
            }
            self.live[index] = stored.clone();
            self.shipped[index] = stored;
        }
        self.clear_pending();
        self.game_presets = game;
        self.user_presets = user;
        if changed {
            self.generation = self.generation.saturating_add(1);
        }
        Ok(())
    }

    fn import_file(&mut self, file: &TuneFile, source: TuneSource) -> Result<(), TuneError> {
        if file
            .presets
            .iter()
            .any(|preset| preset.kind == FilePresetKind::Game)
        {
            return Err(error::format_err("a patch cannot carry a game preset"));
        }
        let updates = self.read_dial_updates(&file.dials)?;
        let user = self.presets_of_kind(file, FilePresetKind::User)?;
        for name in user.keys() {
            if self.game_presets.contains_key(name) || self.user_presets.contains_key(name) {
                return Err(error::preset_exists(name));
            }
        }
        for (index, stored) in updates {
            self.queue_value(index, stored, source);
        }
        self.user_presets.extend(user);
        Ok(())
    }

    fn read_dial_updates(
        &self,
        dials: &BTreeMap<String, format::FileValue>,
    ) -> Result<Vec<(usize, TuneValue)>, TuneError> {
        let mut updates = Vec::with_capacity(dials.len());
        for (id, raw) in dials {
            let index = self.lookup(id)?;
            let stored = file_to_value(&self.specs[index], raw)?;
            updates.push((index, stored));
        }
        Ok(updates)
    }

    fn presets_of_kind(
        &self,
        file: &TuneFile,
        kind: FilePresetKind,
    ) -> Result<BTreeMap<String, Preset>, TuneError> {
        let mut out = BTreeMap::new();
        for preset in file.presets.iter().filter(|preset| preset.kind == kind) {
            out.insert(preset.name.clone(), self.preset_from_file(preset)?);
        }
        Ok(out)
    }

    fn preset_from_file(&self, preset: &TuneFilePreset) -> Result<Preset, TuneError> {
        let mut values = BTreeMap::new();
        for (id, raw) in &preset.values {
            let index = self.lookup(id)?;
            values.insert(id.clone(), file_to_value(&self.specs[index], raw)?);
        }
        Ok(Preset {
            name: preset.name.clone(),
            note: preset.note.clone(),
            kind: match preset.kind {
                FilePresetKind::Game => PresetKind::Game,
                FilePresetKind::User => PresetKind::User,
            },
            values,
        })
    }

    fn clear_pending(&mut self) {
        self.pending.fill(None);
        self.order.clear();
    }

    fn snapshot(&self, full: bool) -> TuneFile {
        let mut dials = BTreeMap::new();
        for (index, spec) in self.specs.iter().enumerate() {
            if !full && self.live[index].same_bits(&self.shipped[index]) {
                continue;
            }
            dials.insert(spec.id.clone(), value_to_file(&self.live[index]));
        }
        let mut presets = Vec::new();
        if full {
            for preset in self.game_presets.values() {
                presets.push(preset_to_file(preset));
            }
        }
        for preset in self.user_presets.values() {
            presets.push(preset_to_file(preset));
        }
        TuneFile { dials, presets }
    }
}

/// Value stored behind a [`Dial`] handle.
pub trait DialRead: Sized {
    /// Reads this type out of a stored value.
    fn from_stored(value: &TuneValue) -> Option<Self>;
    /// Used when the handle does not point at a value of this type.
    fn absent() -> Self;
}

impl DialRead for f32 {
    fn from_stored(value: &TuneValue) -> Option<Self> {
        value.as_f32()
    }

    fn absent() -> Self {
        0.0
    }
}

impl DialRead for i32 {
    fn from_stored(value: &TuneValue) -> Option<Self> {
        match value {
            TuneValue::I32(v) => Some(*v),
            _ => None,
        }
    }

    fn absent() -> Self {
        0
    }
}

impl DialRead for bool {
    fn from_stored(value: &TuneValue) -> Option<Self> {
        match value {
            TuneValue::Bool(v) => Some(*v),
            _ => None,
        }
    }

    fn absent() -> Self {
        false
    }
}

impl DialRead for u32 {
    fn from_stored(value: &TuneValue) -> Option<Self> {
        match value {
            TuneValue::Choice(v) => Some(*v),
            _ => None,
        }
    }

    fn absent() -> Self {
        0
    }
}

#[derive(Clone, Copy)]
enum DialKindTag {
    F32,
    I32,
    Bool,
    Choice,
    Multiplier,
}

impl DialKindTag {
    fn matches(self, kind: &DialKind) -> bool {
        matches!(
            (self, kind),
            (Self::F32, DialKind::F32)
                | (Self::I32, DialKind::I32)
                | (Self::Bool, DialKind::Bool)
                | (Self::Choice, DialKind::Choice { .. })
                | (Self::Multiplier, DialKind::Multiplier)
        )
    }
}

fn wall_millis() -> u64 {
    match SystemTime::now().duration_since(SystemTime::UNIX_EPOCH) {
        Ok(duration) => u64::try_from(duration.as_millis()).unwrap_or(u64::MAX),
        Err(_) => 0,
    }
}

fn push_log<T>(buf: &mut Vec<T>, item: T) {
    if buf.len() == MAX_LOG {
        buf.remove(0);
    }
    buf.push(item);
}

fn check_note(note: &str) -> Result<(), TuneError> {
    if note.len() > crate::dial::MAX_NOTE_LEN {
        return Err(error::format_err("preset note is longer than 512 bytes"));
    }
    if note
        .chars()
        .any(|ch| ch.is_control() && ch != '\n' && ch != '\r' && ch != '\t')
    {
        return Err(error::format_err("preset note contains a control character"));
    }
    Ok(())
}

fn delta_of(_spec: &DialSpec, shipped: &TuneValue, shown: &TuneValue) -> TuneDelta {
    if shipped.same_bits(shown) {
        return TuneDelta::Unchanged;
    }
    match (shipped, shown) {
        (TuneValue::F32(shipped), TuneValue::F32(value)) => TuneDelta::F32 {
            shipped: *shipped,
            value: *value,
            delta: canonical_f32(*value - *shipped),
        },
        (TuneValue::I32(shipped), TuneValue::I32(value)) => TuneDelta::I32 {
            shipped: *shipped,
            value: *value,
            delta: saturating_i32_delta(*shipped, *value),
        },
        (TuneValue::Bool(shipped), TuneValue::Bool(value)) => TuneDelta::Bool {
            shipped: *shipped,
            value: *value,
        },
        (TuneValue::Choice(shipped), TuneValue::Choice(value)) => TuneDelta::Choice {
            shipped: *shipped,
            value: *value,
        },
        (TuneValue::Multiplier(shipped), TuneValue::Multiplier(value)) => TuneDelta::Multiplier {
            shipped: *shipped,
            value: *value,
            delta: canonical_f32(*value - *shipped),
        },
        _ => TuneDelta::Unchanged,
    }
}

fn delta_text_of(spec: &DialSpec, shipped: &TuneValue, shown: &TuneValue) -> String {
    match (shipped, shown) {
        (TuneValue::F32(shipped), TuneValue::F32(value)) => {
            signed_number(canonical_f32(*value - *shipped), &spec.unit)
        }
        (TuneValue::I32(shipped), TuneValue::I32(value)) => {
            signed_i32(saturating_i32_delta(*shipped, *value), &spec.unit)
        }
        (TuneValue::Multiplier(shipped), TuneValue::Multiplier(value)) => {
            signed_multiplier(canonical_f32(*value - *shipped))
        }
        (TuneValue::Bool(shipped), TuneValue::Bool(value)) => {
            if shipped == value {
                String::new()
            } else if *value {
                "on".to_string()
            } else {
                "off".to_string()
            }
        }
        (TuneValue::Choice(shipped), TuneValue::Choice(value)) => {
            if shipped == value {
                String::new()
            } else {
                spec.kind
                    .labels()
                    .get(usize::try_from(*value).unwrap_or(usize::MAX))
                    .cloned()
                    .unwrap_or_default()
            }
        }
        _ => String::new(),
    }
}

fn canonical_f32(v: f32) -> f32 {
    if v.to_bits() == (-0.0f32).to_bits() {
        0.0
    } else {
        v
    }
}

fn saturating_i32_delta(shipped: i32, value: i32) -> i32 {
    let wide = i64::from(value) - i64::from(shipped);
    i32::try_from(wide).unwrap_or(if wide < 0 { i32::MIN } else { i32::MAX })
}

fn signed_number(delta: f32, unit: &str) -> String {
    let text = format!("{delta}");
    with_sign(
        text,
        delta.to_bits() == 0.0f32.to_bits(),
        delta.is_sign_negative(),
        unit,
    )
}

fn signed_i32(delta: i32, unit: &str) -> String {
    let text = format!("{delta}");
    with_sign(text, delta == 0, delta < 0, unit)
}

fn with_sign(text: String, zero: bool, negative: bool, unit: &str) -> String {
    let mut out = String::new();
    if !zero && !negative {
        out.push('+');
    }
    out.push_str(&text);
    if !unit.is_empty() {
        out.push(' ');
        out.push_str(unit);
    }
    out
}

fn signed_multiplier(delta: f32) -> String {
    if delta.to_bits() == 0.0f32.to_bits() {
        "0.00x".to_string()
    } else {
        format!("{delta:+.2}x")
    }
}

fn read_limited(path: &Path) -> Result<String, TuneError> {
    let meta =
        std::fs::metadata(path).map_err(|err| error::io_err(format!("reading {}: {err}", path.display())))?;
    if meta.len() > u64::try_from(format::MAX_TUNE_BYTES).unwrap_or(u64::MAX) {
        return Err(error::format_err("tune file is larger than 1 MiB"));
    }
    std::fs::read_to_string(path).map_err(|err| error::io_err(format!("reading {}: {err}", path.display())))
}

fn atomic_replace(path: &Path, bytes: &[u8], keep_bak: bool) -> Result<Option<PathBuf>, TuneError> {
    let parent = match path.parent() {
        Some(dir) if !dir.as_os_str().is_empty() => dir,
        _ => Path::new("."),
    };
    let file_name = path
        .file_name()
        .ok_or_else(|| error::io_err("tune path has no file name"))?;
    let tmp = parent.join(tmp_name(file_name));
    write_synced(&tmp, bytes)?;
    let backup = if keep_bak {
        backup_previous(path, &tmp)?
    } else {
        None
    };
    match std::fs::rename(&tmp, path) {
        Ok(()) => Ok(backup),
        Err(err) => {
            let _ = std::fs::remove_file(&tmp);
            Err(error::io_err(format!("replacing {}: {err}", path.display())))
        }
    }
}

fn backup_previous(path: &Path, tmp: &Path) -> Result<Option<PathBuf>, TuneError> {
    match std::fs::read(path) {
        Ok(old) => {
            let bak = backup_path(path);
            if let Err(err) = write_synced(&bak, &old) {
                let _ = std::fs::remove_file(tmp);
                return Err(err);
            }
            Ok(Some(bak))
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) => {
            let _ = std::fs::remove_file(tmp);
            Err(error::io_err(format!("reading {}: {err}", path.display())))
        }
    }
}

fn backup_path(path: &Path) -> PathBuf {
    let mut name = path.as_os_str().to_os_string();
    name.push(".bak");
    PathBuf::from(name)
}

fn tmp_name(file_name: &std::ffi::OsStr) -> std::ffi::OsString {
    static N: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let mut name = std::ffi::OsString::from(".");
    name.push(file_name);
    name.push(format!(".{}.{n}.tmp", std::process::id()));
    name
}

/// Writes `path` anew. Both names it is used for (the backup and the temporary file) can be guessed,
/// so an entry already there is removed, never written through: a link in a project could lead
/// anywhere.
fn write_synced(path: &Path, bytes: &[u8]) -> Result<(), TuneError> {
    match std::fs::remove_file(path) {
        Err(err) if err.kind() != std::io::ErrorKind::NotFound => {
            return Err(error::io_err(format!("replacing {}: {err}", path.display())));
        }
        _ => {}
    }
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
        .map_err(|err| error::io_err(format!("writing {}: {err}", path.display())))?;
    if let Err(err) = file.write_all(bytes).and_then(|()| file.sync_all()) {
        drop(file);
        let _ = std::fs::remove_file(path);
        return Err(error::io_err(format!("writing {}: {err}", path.display())));
    }
    Ok(())
}

const FNV_OFFSET: u64 = 0xcbf29ce484222325;
const FNV_PRIME: u64 = 0x00000100000001B3;

fn fnv_byte(hash: &mut u64, byte: u8) {
    *hash ^= u64::from(byte);
    *hash = hash.wrapping_mul(FNV_PRIME);
}

fn fnv_bytes(hash: &mut u64, bytes: &[u8]) {
    for byte in bytes {
        fnv_byte(hash, *byte);
    }
}

fn hash_live(hash: &mut u64, value: &TuneValue) {
    match value {
        TuneValue::F32(value) => {
            fnv_byte(hash, 1);
            fnv_bytes(hash, &canonical_f32(*value).to_bits().to_le_bytes());
        }
        TuneValue::I32(value) => {
            fnv_byte(hash, 2);
            fnv_bytes(hash, &value.to_le_bytes());
        }
        TuneValue::Bool(value) => {
            fnv_byte(hash, 3);
            fnv_byte(hash, u8::from(*value));
        }
        TuneValue::Choice(value) => {
            fnv_byte(hash, 4);
            fnv_bytes(hash, &value.to_le_bytes());
        }
        TuneValue::Multiplier(value) => {
            fnv_byte(hash, 5);
            fnv_bytes(hash, &canonical_f32(*value).to_bits().to_le_bytes());
        }
    }
}

fn preset_to_file(preset: &Preset) -> TuneFilePreset {
    let kind = match preset.kind {
        PresetKind::User => FilePresetKind::User,
        PresetKind::Game | PresetKind::ShippedBaseline => FilePresetKind::Game,
    };
    TuneFilePreset {
        name: preset.name.clone(),
        kind,
        note: preset.note.clone(),
        values: preset
            .values
            .iter()
            .map(|(id, value)| (id.clone(), value_to_file(value)))
            .collect(),
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    use super::*;
    use crate::dial::{DialKind, DialScale, DialSpec, TuneValue};
    use crate::error::TuneError;

    fn zero_clock() -> u64 {
        0
    }

    fn must<T>(result: Result<T, TuneError>) -> T {
        match result {
            Ok(value) => value,
            Err(err) => panic!("{err}"),
        }
    }

    fn scratch() -> PathBuf {
        static N: AtomicU64 = AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "regia-tune-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        match std::fs::create_dir_all(&path) {
            Ok(()) => path,
            Err(err) => panic!("temp dir: {err}"),
        }
    }

    fn speed_set() -> TuneSet {
        let mut set = TuneSet::with_live_edit(true);
        set.set_clock(zero_clock);
        let spec = DialSpec::new("weapon.sidearm.speed", "GUN", DialKind::F32)
            .label("Bullet speed")
            .range(50.0, 1500.0)
            .step(10.0)
            .unit("m/s");
        must(set.register_f32(spec, 100.0));
        set
    }

    #[test]
    fn queue_commits_on_the_tick_and_journals_the_source() {
        let mut set = speed_set();
        must(set.set("weapon.sidearm.speed", TuneValue::F32(400.0), TuneSource::Panel));
        assert_eq!(
            set.get("weapon.sidearm.speed")
                .and_then(|v| v.as_f32())
                .map(f32::to_bits),
            Some(100.0f32.to_bits())
        );
        assert_eq!(
            set.shown("weapon.sidearm.speed")
                .and_then(|v| v.as_f32())
                .map(f32::to_bits),
            Some(400.0f32.to_bits())
        );
        assert_eq!(
            set.delta_text("weapon.sidearm.speed").as_deref(),
            Some("+300 m/s")
        );
        assert_eq!(set.changed_count(), 1);
        assert_eq!(set.changed_count_in("GUN"), 1);
        assert_eq!(set.changed_count_in("CAM"), 0);
        assert_eq!(set.generation(), 0);
        set.apply_pending(4);
        assert_eq!(set.generation(), 1);
        assert_eq!(set.journal().len(), 1);
        assert_eq!(set.journal()[0].tick, 4);
        assert_eq!(set.journal()[0].wall_unix_ms, 0);
        assert_eq!(set.journal()[0].source, TuneSource::Panel);
        assert_eq!(
            set.get("weapon.sidearm.speed")
                .and_then(|v| v.as_f32())
                .map(f32::to_bits),
            Some(400.0f32.to_bits())
        );
        let events = set.drain_events();
        assert_eq!(events.len(), 1);
        assert!(events[0].old.same_bits(&TuneValue::F32(100.0)));
        set.apply_pending(5);
        assert_eq!(set.generation(), 1);
    }

    #[test]
    fn reset_and_presets_queue_until_the_tick() {
        let mut set = speed_set();
        must(set.set("weapon.sidearm.speed", TuneValue::F32(400.0), TuneSource::Agent));
        set.apply_pending(1);
        assert_eq!(must(set.reset_id("weapon.sidearm.speed", TuneSource::Panel)), 1);
        assert_eq!(
            set.shown("weapon.sidearm.speed")
                .and_then(|v| v.as_f32())
                .map(f32::to_bits),
            Some(100.0f32.to_bits())
        );
        set.apply_pending(2);
        assert!(
            set.get("weapon.sidearm.speed")
                .unwrap_or(TuneValue::F32(0.0))
                .same_bits(&TuneValue::F32(100.0))
        );
        must(set.set("weapon.sidearm.speed", TuneValue::F32(200.0), TuneSource::Agent));
        set.apply_pending(3);
        must(set.save_user_preset("arcade", "snappier", true));
        assert_eq!(set.presets().len(), 2);
        assert_eq!(set.presets()[0].kind, PresetKind::ShippedBaseline);
        assert_eq!(set.presets()[1].name, "arcade");
        must(set.apply_preset(SHIPPED_BASELINE_NAME));
        set.apply_pending(4);
        assert!(
            set.get("weapon.sidearm.speed")
                .unwrap_or(TuneValue::F32(0.0))
                .same_bits(&TuneValue::F32(100.0))
        );
        assert_eq!(
            set.journal().last().map(|row| row.source),
            Some(TuneSource::Preset)
        );
        assert_eq!(must(set.reset_group("NOPE", TuneSource::Panel)), 0);
        match set.set("missing", TuneValue::F32(1.0), TuneSource::Panel) {
            Err(err) => assert_eq!(err.code(), "tune_unknown_id"),
            Ok(()) => panic!("unknown id must fail"),
        }
    }

    #[test]
    fn locked_edits_fail_and_shipped_data_still_loads() {
        let mut set = TuneSet::with_live_edit(false);
        set.set_clock(zero_clock);
        let spec = DialSpec::new("cam.fov", "CAM", DialKind::F32)
            .range(10.0, 1000.0)
            .step(10.0)
            .scale(DialScale::Log);
        must(set.register_f32(spec, 60.0));
        match set.set("cam.fov", TuneValue::F32(90.0), TuneSource::Panel) {
            Err(err) => assert_eq!(err.code(), "tune_editing_locked"),
            Ok(()) => panic!("locked edit must fail"),
        }
        let file = "(\n    format: \"regia-tune\",\n    version: 1,\n    dials: [\n        (id: \"cam.fov\", value: 90),\n    ],\n    presets: [\n    ],\n)\n";
        must(set.load_shipped_str(file));
        assert_eq!(
            set.get("cam.fov").and_then(|v| v.as_f32()).map(f32::to_bits),
            Some(90.0f32.to_bits())
        );
        assert_eq!(set.changed_count(), 0);
    }

    #[test]
    fn save_round_trip_is_byte_identical_and_keeps_a_backup() {
        let dir = scratch();
        let path = dir.join("gun.tune.ron");
        let mut set = speed_set();
        let first = must(set.save_as_shipped(&path));
        assert!(first.is_none());
        must(set.set("weapon.sidearm.speed", TuneValue::F32(400.0), TuneSource::Editor));
        set.apply_pending(1);
        let backup = must(set.save_as_shipped(&path));
        let backup = match backup {
            Some(path) => path,
            None => panic!("second save keeps a backup"),
        };
        let saved = match std::fs::read_to_string(&path) {
            Ok(text) => text,
            Err(err) => panic!("{err}"),
        };
        let again = must(crate::canonical_from_text(&saved));
        assert_eq!(saved, again);
        assert_eq!(set.changed_count(), 0);
        let old = match std::fs::read_to_string(&backup) {
            Ok(text) => text,
            Err(err) => panic!("{err}"),
        };
        assert!(old.contains("value: 100"));
        assert!(saved.contains("value: 400"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn multiplier_delta_uses_two_decimals() {
        let mut set = TuneSet::with_live_edit(true);
        let spec = DialSpec::new("weapon.sidearm.kick", "GUN", DialKind::Multiplier).range(0.1, 4.0);
        must(set.register_multiplier(spec, 1.0));
        must(set.set(
            "weapon.sidearm.kick",
            TuneValue::Multiplier(1.1),
            TuneSource::Panel,
        ));
        assert_eq!(set.delta_text("weapon.sidearm.kick").as_deref(), Some("+0.10x"));
        set.apply_pending(1);
        let patch = must(set.export_patch());
        assert!(patch.contains("value: 1.1"), "{patch}");
        assert!(!patch.contains("kind: \"game\""));
    }

    #[test]
    fn a_loaded_unit_dial_keeps_that_baseline_and_a_pinned_set_only_exports() {
        let mut set = TuneSet::with_live_edit(true);
        set.set_clock(zero_clock);
        let hover = DialSpec::new("vehicle.hover.accel", "HOVER", DialKind::F32).range(0.0, 40.0);
        let pilot = DialSpec::new("pilot.turn", "PILOT", DialKind::F32).range(0.0, 8.0);
        must(set.register_f32(hover, 6.0));
        must(set.register_f32(pilot, 1.5));
        let loaded = 250.0f32;
        let weapon = DialSpec::new("unit.sidearm.weapon.speed", "GUN", DialKind::F32)
            .label("Bullet speed")
            .range(50.0, 1500.0)
            .step(10.0)
            .unit("m/s");
        must(set.register_f32(weapon, loaded));
        assert_eq!(
            set.shipped("unit.sidearm.weapon.speed")
                .and_then(|value| value.as_f32())
                .map(f32::to_bits),
            Some(loaded.to_bits())
        );
        assert!(!set.is_tuned());
        assert_eq!(set.tune_fingerprint(), 0);
        must(set.set(
            "unit.sidearm.weapon.speed",
            TuneValue::F32(400.0),
            TuneSource::Panel,
        ));
        assert!(!set.is_tuned());
        assert_eq!(set.tune_fingerprint(), 0);
        set.apply_pending(2);
        assert!(set.is_tuned());
        let fingerprint = set.tune_fingerprint();
        assert_ne!(fingerprint, 0);

        let mut reversed = TuneSet::with_live_edit(true);
        let weapon = DialSpec::new("unit.sidearm.weapon.speed", "GUN", DialKind::F32)
            .range(50.0, 1500.0)
            .step(10.0);
        let hover = DialSpec::new("vehicle.hover.accel", "HOVER", DialKind::F32).range(0.0, 40.0);
        must(reversed.register_f32(weapon, loaded));
        must(reversed.register_f32(hover, 6.0));
        must(reversed.set(
            "unit.sidearm.weapon.speed",
            TuneValue::F32(400.0),
            TuneSource::Panel,
        ));
        reversed.apply_pending(2);
        assert_eq!(reversed.tune_fingerprint(), fingerprint);

        set.set_allow_save_as_shipped(false);
        assert!(!set.allow_save_as_shipped());
        let dir = scratch();
        let shipped_path = dir.join("feel.tune.ron");
        let refused = match set.save_as_shipped(&shipped_path) {
            Ok(path) => panic!("pinned save wrote {path:?}"),
            Err(err) => err,
        };
        assert_eq!(refused.code(), "tune_shipped_pinned");
        assert!(!shipped_path.exists());
        let patch_path = dir.join("dev-settings").join("feel.tune.ron");
        match std::fs::create_dir_all(patch_path.parent().unwrap_or(&dir)) {
            Ok(()) => {}
            Err(err) => panic!("{err}"),
        }
        must(set.export_patch_to(&patch_path));
        assert!(patch_path.is_file());
        let patch = must(set.export_patch());
        assert!(patch.contains("unit.sidearm.weapon.speed"), "{patch}");
        assert!(!patch.contains("vehicle.hover.accel"), "{patch}");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
