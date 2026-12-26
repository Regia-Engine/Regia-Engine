// SPDX-License-Identifier: MPL-2.0
//! Voice management: the registry of playing sounds, per-bus activity and virtualisation
//! (`docs/specs/16-audio.md` § 3).
//!
//! Every live sound is a [`VoiceEntry`]. Real entries own their kira handle; virtual entries
//! have given the handle up (they are too far away or the voice budget is exhausted) but keep a
//! time cursor so they can revive in place. [`VoiceManager`] is pure state — starting, stopping
//! and reviving kira handles is executed by [`crate::Audio`], which owns the backend.

use std::cmp::Ordering as CmpOrdering;
use std::collections::{HashMap, VecDeque};

use crate::id_hash::{IdMap, IdSet};
use std::sync::Arc;
#[cfg(test)]
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

/// Entry examinations performed by voice lookup and by one reconcile pass.
/// Compiled for unit tests only; release builds do not touch it.
#[cfg(test)]
static LOOKUP_PROBES: AtomicU64 = AtomicU64::new(0);

fn note_lookup(examined: u64) {
    #[cfg(test)]
    if examined > 0 {
        LOOKUP_PROBES.fetch_add(examined, Ordering::Relaxed);
    }
    #[cfg(not(test))]
    let _ = examined;
}

/// How many voice entries lookups have examined since the last [`reset_lookup_probes`].
#[cfg(test)]
#[must_use]
pub fn lookup_probes() -> u64 {
    LOOKUP_PROBES.load(Ordering::Relaxed)
}

/// Zeroes [`lookup_probes`].
#[cfg(test)]
pub fn reset_lookup_probes() {
    LOOKUP_PROBES.store(0, Ordering::Relaxed);
}

use regia_ecs::prelude::*;

use crate::sound::{PlaybackParams, SoundAsset};
use crate::spatial::gain_to_db;

/// Identifies one playing voice.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct SoundInstanceId(pub u64);

/// What a voice is for: drives ducking activity keys, stealing and debugging.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VoiceKind {
    /// A fire-and-forget one-shot (`play` / `play_at` / cue pick).
    OneShot,
    /// A looping sound attached to an entity's [`crate::spatial::AudioEmitter`].
    Emitter(Entity),
    /// A music stem or track.
    Music,
    /// An announcer voice line.
    Announcer,
    /// Voice-chat playback (exempt from the announcer duck).
    VoiceChat,
    /// One layer of a parametric patch.
    PatchLayer,
    /// Host-scheduled speech protected from budget virtualization until stopped or complete.
    ProtectedSpeech,
}

impl VoiceKind {
    /// The ducking activity key this voice contributes to (`"Voice"`, `"Announcer"`, or the bus).
    fn activity_key<'a>(&self, bus: &'a str) -> &'a str {
        match self {
            Self::Announcer => "Announcer",
            Self::VoiceChat => "Voice",
            _ => bus,
        }
    }
}

/// One voice scored for a reconcile pass. Reused so the budget decision does not scan by id.
#[derive(Clone, Copy)]
struct ScoredVoice {
    score: KeepScore,
    id: SoundInstanceId,
    real: bool,
    inaudible: bool,
    stopping: bool,
    /// Its last revive failed: it takes only a free slot, never a playing voice's.
    revive_failed: bool,
}

/// The budget's rank order, best first: failed revives last, then priority, then a playing
/// voice ahead of a waiting one, then level, then the older id.
fn rank_order(a: &ScoredVoice, b: &ScoredVoice) -> CmpOrdering {
    a.revive_failed
        .cmp(&b.revive_failed)
        .then_with(|| b.score.priority.total_cmp(&a.score.priority))
        .then_with(|| b.real.cmp(&a.real))
        .then_with(|| b.score.level.total_cmp(&a.score.level))
        .then_with(|| a.id.0.cmp(&b.id.0))
}

/// Fills `changed` with the voices whose state the budget changes (real and not kept, or
/// virtual and kept), in [`rank_order`], and returns how many voices are kept: the first
/// `limit` eligible (audible, not stopping) voices in that order. Reorders `ranked`.
fn rank_changes(ranked: &mut [ScoredVoice], changed: &mut Vec<ScoredVoice>, limit: usize) -> usize {
    let mut eligible = 0;
    let mut slot = 0;
    while slot < ranked.len() {
        if !ranked[slot].inaudible && !ranked[slot].stopping {
            ranked.swap(eligible, slot);
            eligible += 1;
        }
        slot += 1;
    }
    let kept = eligible.min(limit);
    if kept > 0 && eligible > kept {
        ranked[..eligible].select_nth_unstable_by(kept - 1, rank_order);
    }
    changed.clear();
    for (slot, voice) in ranked.iter().enumerate() {
        if voice.real != (slot < kept) {
            changed.push(*voice);
        }
    }
    changed.sort_unstable_by(rank_order);
    kept
}

/// How strongly the voice budget keeps a voice: priority first, then the audible level, which
/// only orders voices of equal priority.
#[derive(Clone, Copy, Debug, PartialEq, PartialOrd)]
struct KeepScore {
    priority: f64,
    level: f64,
}

impl KeepScore {
    #[cfg(test)]
    fn is_finite(self) -> bool {
        self.priority.is_finite() && self.level.is_finite()
    }

    fn total_cmp(&self, other: &Self) -> CmpOrdering {
        self.priority
            .total_cmp(&other.priority)
            .then_with(|| self.level.total_cmp(&other.level))
    }
}

/// One playing (or virtualised) voice.
pub struct VoiceEntry {
    /// Unique id of this voice.
    pub id: SoundInstanceId,
    /// What the voice is for.
    pub kind: VoiceKind,
    /// Bus it plays on (name).
    pub bus: Arc<str>,
    /// Cue name when this voice was started by a cue pick (for concurrency limits and stealing).
    pub cue: Option<Arc<str>>,
    /// The sound, kept so a virtualised voice can be revived.
    pub asset: SoundAsset,
    /// The parameters it was started with (revive re-uses them).
    pub params: PlaybackParams,
    /// Volume without spatialisation, dB.
    pub base_volume_db: f32,
    /// Current live emitter multiplier, separate from the authored playback pitch (neutral 1).
    pub emitter_pitch: f32,
    /// True once `Audio::set_voice_volume_db` set this voice's source level (ADR-11865): emitter
    /// syncs keep it instead of writing `AudioEmitter::volume_db` over it.
    pub host_volume: bool,
    /// True once `Audio::set_voice_pitch` set an absolute rate (ADR-11865): the live emitter
    /// multiplier no longer composes with it (Doppler still does, per frame).
    pub host_pitch: bool,
    /// True once `Audio::set_voice_pan` set the pan (ADR-11865): path frames send the host pan
    /// (`params.panning`) instead of the solved one.
    pub host_pan: bool,
    /// Spatial amplitude multiplier 0..1 (1 for 2D voices).
    pub gain: f32,
    /// Higher survives the voice budget better (announcer > music > sfx).
    pub priority: f32,
    /// The live kira handle; `None` while virtualised.
    pub instance: Option<crate::instance::SoundInstance>,
    /// The one-off filtered child track a filtered cue plays on, held so kira cannot remove the
    /// (`persist_until_sounds_finish`) track before the sound lands; dropped with the entry.
    pub filter_track: Option<kira::track::TrackHandle>,
    /// Playback cursor while virtualised, seconds.
    pub virtual_cursor_secs: f64,
    /// Age of the voice, seconds (steal-oldest ordering).
    pub age_secs: f64,
    /// True while the entry has been asked to stop (fade-out in progress).
    pub stopping: bool,
    /// True while the host paused the voice (`Audio::pause_voice`): a replay (emitter track
    /// rebuild) or a revive re-applies the pause, so an internal rebuild never un-pauses it.
    pub paused: bool,
    /// True while the gameplay pause holds the voice (`Audio::set_game_paused`, ADR-10105): like
    /// [`Self::paused`], but the pause owns it and resumes it when the game unpauses.
    pub held: bool,
}

impl VoiceEntry {
    /// Stops the live handle (if any) and keeps its playback position as the virtual cursor, so
    /// the voice revives in place instead of restarting.
    pub fn virtualise(&mut self) {
        if let Some(mut instance) = self.instance.take() {
            self.virtual_cursor_secs = instance.position().max(0.0);
            instance.stop(Duration::ZERO);
        }
    }

    /// The volume the voice should play at right now, in dB: its base volume, plus the asset's
    /// default volume and loudness gain (spec 16 § 2, ADR-1855; the same offsets its start data
    /// carried), plus the spatial gain. Every per-frame update sends this, so a positional or
    /// emitter voice keeps the asset's level (ADR-5926).
    pub fn effective_volume_db(&self) -> f32 {
        self.base_volume_db + self.asset.play_volume_offset_db() + gain_to_db(self.gain.clamp(0.0, 1.0))
    }

    /// The pitch before Doppler: authored pitch times the asset default and live emitter
    /// multiplier (ADR-10916). Virtual cursors apply the mixer rate guard to this product.
    /// After a host `Audio::set_voice_pitch` it is that absolute rate alone (ADR-11865).
    pub fn effective_pitch(&self) -> f32 {
        self.params.pitch * self.asset.default_pitch() * self.live_emitter_pitch()
    }

    /// The emitter multiplier that still composes with the voice's rate: 1 once the host set
    /// an absolute rate (ADR-11865).
    pub fn live_emitter_pitch(&self) -> f32 {
        if self.host_pitch { 1.0 } else { self.emitter_pitch }
    }

    /// True when the voice is silent enough to virtualise (below the audibility threshold).
    pub fn inaudible(&self, threshold_gain: f32) -> bool {
        // A NaN gain (a NaN transform upstream) is silent at the mixer: it must not hold a voice.
        self.stopping
            || (self.kind != VoiceKind::ProtectedSpeech
                && (self.gain.is_nan() || self.gain <= threshold_gain))
    }

    /// Sort score for the voice budget: higher keeps the voice. A NaN gain scores as silence
    /// (`total_cmp` would otherwise rank it above every real voice).
    fn keep_score(&self) -> KeepScore {
        if self.kind == VoiceKind::ProtectedSpeech {
            return KeepScore {
                priority: f64::INFINITY,
                level: f64::INFINITY,
            };
        }
        // Include authored/asset level as well as distance when importance is equal.
        let gain = crate::spatial::db_to_gain(self.effective_volume_db());
        let priority = if self.priority.is_finite() {
            self.priority.clamp(-1_000_000.0, 1_000_000.0)
        } else {
            voice_priority::NORMAL
        };
        KeepScore {
            priority: f64::from(priority),
            level: f64::from(gain),
        }
    }
}

/// Priority presets (spec § 3a priorities, applied to voices).
pub mod voice_priority {
    /// Ambient filler.
    pub const LOW: f32 = 0.0;
    /// Ordinary gameplay SFX.
    pub const NORMAL: f32 = 1.0;
    /// Music stems and announcers.
    pub const HIGH: f32 = 2.0;
    /// Duck-relevant voice chat and critical lines.
    pub const CRITICAL: f32 = 3.0;
}

/// Voice counts and the start-path counters (`Audio::voice_budget_stats`). The counters are cumulative
/// since the `Audio` was made; a reader diffs two readings for a per-frame rate.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct VoiceStats {
    /// Voices that own a mixer handle.
    pub real: usize,
    /// Virtualised voices (kept with a cursor, no mixer handle).
    pub virtual_voices: usize,
    /// The real-voice budget.
    pub limit: usize,
    /// Positional plays refused before any voice was made because no path could reach the
    /// listener (beyond the emitter's `max_distance` with no ground path).
    pub culled_inaudible: u64,
    /// Cue plays refused by the per-cue start limit for the current tick.
    pub rate_limited: u64,
    /// Starts that had to scan for a voice to virtualise (the budget was full).
    pub budget_scans: u64,
}

/// Actions the reconciler wants performed on kira handles.
#[derive(Default, Debug)]
pub struct ReconcileActions {
    /// Voices to virtualise (their handles should be stopped and dropped).
    pub virtualise: Vec<SoundInstanceId>,
    /// Virtual voices to bring back to life (play again, seek to the cursor, short fade-in).
    pub revive: Vec<SoundInstanceId>,
}

/// Default maximum number of source-captured voice lifecycle events buffered between drains.
pub const VOICE_EVENT_LOG_CAP: usize = 4096;

/// Lifecycle transition captured directly at [`VoiceManager`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VoiceLifecycleKind {
    /// The voice entered the registry.
    Start,
    /// The voice left the registry (completed, stopped, rolled back, or cleared).
    Stop,
}

/// One voice start or stop captured at the registry source.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VoiceLifecycleEvent {
    /// Monotonic 1-based sequence number within the current capture session.
    pub seq: u64,
    /// Whether the voice started or stopped.
    pub kind: VoiceLifecycleKind,
    /// The voice id.
    pub id: SoundInstanceId,
    /// Kind name (`one_shot`, `emitter`, `music`, `announcer`, `voice_chat`, `patch_layer`,
    /// `protected_speech`).
    pub voice_kind: &'static str,
    /// Bus name.
    pub bus: String,
    /// Cue name, when started from a cue pick.
    pub cue: Option<String>,
    /// Sound asset label.
    pub label: String,
}

/// Summary returned when draining source-captured voice lifecycle events.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct VoiceEventBatch {
    /// Events dropped by the bounded source ring before this drain because the consumer fell
    /// behind.
    pub dropped_events: u64,
}

fn push_lifecycle_event(
    log: &mut VecDeque<VoiceLifecycleEvent>,
    cap: usize,
    seq: &mut u64,
    dropped: &mut u64,
    kind: VoiceLifecycleKind,
    entry: &VoiceEntry,
) {
    *seq = seq.saturating_add(1);
    let cap = cap.max(1);
    while log.len() >= cap {
        log.pop_front();
        *dropped = dropped.saturating_add(1);
    }
    log.push_back(VoiceLifecycleEvent {
        seq: *seq,
        kind,
        id: entry.id,
        voice_kind: crate::audio::voice_kind_name(&entry.kind),
        bus: entry.bus.to_string(),
        cue: entry.cue.as_ref().map(ToString::to_string),
        label: entry.asset.label().to_string(),
    });
}

fn voice_finished(entry: &VoiceEntry) -> bool {
    if let Some(instance) = &entry.instance {
        return instance.is_stopped();
    }
    // A virtual voice survives until its content runs out. Empty sounds never loop.
    let duration = entry.asset.duration_secs();
    entry.stopping
        || !((entry.params.loop_region.is_some() && duration != 0.0) || entry.virtual_cursor_secs < duration)
}

/// Per-frame voice counts from [`VoiceManager::reconcile`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct VoiceFrameCounts {
    /// Voices submitted to reconcile.
    pub candidates: usize,
    /// Voices scored this frame. Reconcile scores every candidate.
    pub scored: usize,
    /// Audible voices that kept a slot, including virtual voices that will revive.
    pub playing: usize,
    /// Real audible voices that lost their slot to the cap.
    pub stolen: usize,
    /// True after reconcile. False before the first one, and on a tick that skipped it.
    pub frame_ready: bool,
}

/// The registry of live voices and the virtualisation policy.
pub struct VoiceManager {
    /// All live voices, real and virtual.
    pub entries: Vec<VoiceEntry>,
    /// Slot of each id, kept exact by every change made through this type. A public edit of
    /// `entries` that leaves the counts apart, or a stale slot, falls back to a scan.
    index: IdMap<SoundInstanceId, usize>,
    /// Real-voice counts by activity key. Keys stay after they hit zero so the next frame
    /// does not allocate them again.
    activity: HashMap<String, u32>,
    /// Reconcile scratch. Capacity sticks across frames.
    ranked: Vec<ScoredVoice>,
    /// Virtual voices whose last revive failed ([`Self::note_revive_failed`]).
    revive_failed: IdSet<SoundInstanceId>,
    /// Reconcile scratch for the voices changing state, sorted into rank order before they are
    /// reported. Capacity sticks across frames.
    changed: Vec<ScoredVoice>,
    /// Upper bound on the real-voice count: exact after a reconcile, a recount or a budget scan,
    /// raised by every start and revive in between, never lowered by a virtualise. While it is
    /// within the limit a new voice needs no budget scan.
    real_bound: usize,
    /// Over-budget victim scans run since the manager was made.
    budget_scans: u64,
    next_id: u64,
    limit: usize,
    threshold_gain: f32,
    /// Counts from the latest [`Self::reconcile`].
    frame_counts: VoiceFrameCounts,
    event_log_enabled: bool,
    event_log_cap: usize,
    event_log_seq: u64,
    event_log_dropped: u64,
    event_log: VecDeque<VoiceLifecycleEvent>,
    stop_logged: IdSet<SoundInstanceId>,
}

impl VoiceManager {
    /// A manager allowing `limit` real voices, virtualising anything quieter than
    /// `threshold_gain` amplitude.
    pub fn new(limit: usize, threshold_gain: f32) -> Self {
        Self {
            entries: Vec::new(),
            index: IdMap::default(),
            activity: HashMap::new(),
            ranked: Vec::new(),
            revive_failed: IdSet::default(),
            changed: Vec::new(),
            real_bound: 0,
            budget_scans: 0,
            next_id: 1,
            limit: limit.max(1),
            threshold_gain,
            frame_counts: VoiceFrameCounts::default(),
            event_log_enabled: false,
            event_log_cap: VOICE_EVENT_LOG_CAP,
            event_log_seq: 0,
            event_log_dropped: 0,
            event_log: VecDeque::new(),
            stop_logged: IdSet::default(),
        }
    }

    /// Enables or disables source-side lifecycle event recording, clearing any buffered events and
    /// counters.
    pub(crate) fn set_event_log(&mut self, enabled: bool) {
        self.event_log_enabled = enabled;
        self.event_log.clear();
        self.stop_logged.clear();
        self.event_log_seq = 0;
        self.event_log_dropped = 0;
    }

    /// True while source-side lifecycle event recording is active.
    #[must_use]
    pub(crate) fn event_log_enabled(&self) -> bool {
        self.event_log_enabled
    }

    /// Records visible completions before a later host operation can log another stop.
    pub(crate) fn note_finished_events(&mut self) {
        if !self.event_log_enabled {
            return;
        }
        let _span = tracing::trace_span!("voice_log_completions").entered();
        for entry in &self.entries {
            if voice_finished(entry) && self.stop_logged.insert(entry.id) {
                push_lifecycle_event(
                    &mut self.event_log,
                    self.event_log_cap,
                    &mut self.event_log_seq,
                    &mut self.event_log_dropped,
                    VoiceLifecycleKind::Stop,
                    entry,
                );
            }
        }
    }

    /// Sets the bounded capacity of the source-side lifecycle event ring (clamped to at least 1).
    pub(crate) fn set_event_log_capacity(&mut self, cap: usize) {
        let cap = cap.max(1);
        self.event_log_cap = cap;
        while self.event_log.len() > cap {
            self.event_log.pop_front();
            self.event_log_dropped = self.event_log_dropped.saturating_add(1);
        }
    }

    /// Records an explicit stop transition in causal order (called when `Audio::stop_voice` marks
    /// a voice stopping) so subsequent pruning does not emit a duplicate stop.
    pub(crate) fn note_stopping(&mut self, id: SoundInstanceId) {
        if !self.event_log_enabled {
            return;
        }
        let Some(slot) = self
            .index
            .get(&id)
            .copied()
            .filter(|&slot| self.entries.get(slot).is_some_and(|e| e.id == id))
            .or_else(|| self.entries.iter().position(|e| e.id == id))
        else {
            return;
        };
        if self.stop_logged.insert(id) {
            let entry = &self.entries[slot];
            push_lifecycle_event(
                &mut self.event_log,
                self.event_log_cap,
                &mut self.event_log_seq,
                &mut self.event_log_dropped,
                VoiceLifecycleKind::Stop,
                entry,
            );
        }
    }

    /// Prunes finished/stopping voices and drains all buffered lifecycle events into `out`,
    /// oldest first, returning how many overflowed since the previous drain.
    pub(crate) fn drain_events(&mut self, out: &mut Vec<VoiceLifecycleEvent>) -> VoiceEventBatch {
        self.prune_finished();
        out.extend(self.event_log.drain(..));
        VoiceEventBatch {
            dropped_events: std::mem::take(&mut self.event_log_dropped),
        }
    }

    /// Drops every voice and its index. Activity keys stay, at zero.
    pub(crate) fn clear(&mut self) {
        if self.event_log_enabled {
            for entry in &self.entries {
                if !self.stop_logged.remove(&entry.id) {
                    push_lifecycle_event(
                        &mut self.event_log,
                        self.event_log_cap,
                        &mut self.event_log_seq,
                        &mut self.event_log_dropped,
                        VoiceLifecycleKind::Stop,
                        entry,
                    );
                }
            }
        }
        self.stop_logged.clear();
        self.entries.clear();
        self.index.clear();
        self.real_bound = 0;
        for count in self.activity.values_mut() {
            *count = 0;
        }
    }

    /// Keeps persistent ownership after every mixer handle has been detached.
    pub(crate) fn retain_for_output_resume<S: std::hash::BuildHasher>(
        &mut self,
        ids: &std::collections::HashSet<SoundInstanceId, S>,
    ) {
        let VoiceManager {
            entries,
            event_log_enabled,
            event_log_cap,
            event_log_seq,
            event_log_dropped,
            event_log,
            stop_logged,
            ..
        } = self;
        let log_on = *event_log_enabled;
        let cap = *event_log_cap;
        entries.retain(|entry| {
            let keep = ids.contains(&entry.id) && !entry.stopping;
            if !keep && log_on && !stop_logged.remove(&entry.id) {
                push_lifecycle_event(
                    event_log,
                    cap,
                    event_log_seq,
                    event_log_dropped,
                    VoiceLifecycleKind::Stop,
                    entry,
                );
            }
            keep
        });
        self.reindex();
        self.recount_real();
        for count in self.activity.values_mut() {
            *count = 0;
        }
    }

    /// The activity counts from the last [`Self::tick_state`].
    pub(crate) fn activity(&self) -> &HashMap<String, u32> {
        &self.activity
    }

    /// Adds one to `key`, inserting it the first time.
    pub(crate) fn bump_activity(&mut self, key: &str) {
        self.bump_activity_by(key, 1);
    }

    /// Raises `key`'s activity count by `n` (no key allocation when the key is already there).
    pub(crate) fn bump_activity_by(&mut self, key: &str, n: u32) {
        if let Some(count) = self.activity.get_mut(key) {
            *count += n;
        } else {
            self.activity.insert(key.to_string(), n);
        }
    }

    /// The maximum number of real voices.
    pub fn limit(&self) -> usize {
        self.limit
    }

    /// Registers a new voice and returns its id.
    pub fn push(&mut self, mut entry: VoiceEntry) -> SoundInstanceId {
        let id = SoundInstanceId(self.next_id);
        self.next_id += 1;
        entry.id = id;
        if entry.instance.is_some() {
            self.real_bound += 1;
        }
        if self.event_log_enabled {
            push_lifecycle_event(
                &mut self.event_log,
                self.event_log_cap,
                &mut self.event_log_seq,
                &mut self.event_log_dropped,
                VoiceLifecycleKind::Start,
                &entry,
            );
        }
        let slot = self.entries.len();
        self.entries.push(entry);
        self.index.insert(id, slot);
        id
    }

    /// Removes a voice outright, returning its entry. Used when a request that already
    /// registered voices fails: the rollback stops and drops them.
    pub fn remove(&mut self, id: SoundInstanceId) -> Option<VoiceEntry> {
        let slot = self.entries.iter().position(|e| e.id == id)?;
        let entry = self.entries.swap_remove(slot);
        self.index.remove(&id);
        // `swap_remove` moved the last entry into the freed slot.
        if let Some(moved) = self.entries.get(slot)
            && let Some(moved_slot) = self.index.get_mut(&moved.id)
        {
            *moved_slot = slot;
        }
        if self.event_log_enabled && !self.stop_logged.remove(&entry.id) {
            push_lifecycle_event(
                &mut self.event_log,
                self.event_log_cap,
                &mut self.event_log_seq,
                &mut self.event_log_dropped,
                VoiceLifecycleKind::Stop,
                &entry,
            );
        }
        Some(entry)
    }

    /// The worst-scoring real voice to virtualise when the budget is over-committed, or `None`
    /// while within the limit. Called when a voice starts so a burst inside one frame cannot
    /// exceed the limit even transiently.
    pub fn over_budget_victim(&self) -> Option<SoundInstanceId> {
        let real = self.entries.iter().filter(|e| e.instance.is_some()).count();
        if real <= self.limit {
            return None;
        }
        self.entries
            .iter()
            .filter(|e| e.instance.is_some() && e.kind != VoiceKind::ProtectedSpeech)
            .min_by(|a, b| {
                b.inaudible(self.threshold_gain)
                    .cmp(&a.inaudible(self.threshold_gain))
                    .then_with(|| a.keep_score().total_cmp(&b.keep_score()))
            })
            .map(|e| e.id)
    }

    /// Virtualises the worst-scoring real voices until the real count is within the limit (the
    /// [`Self::over_budget_victim`] order, one victim at a time). Skips the scan outright while
    /// the real-voice upper bound is within the limit, so a start below the budget costs O(1).
    pub(crate) fn enforce_budget(&mut self) {
        if self.real_bound <= self.limit {
            return;
        }
        self.budget_scans += 1;
        let (mut real, mut victim) = self.real_count_and_victim();
        while real > self.limit {
            let Some(id) = victim else {
                break;
            };
            if let Some(entry) = self.get_mut(id) {
                entry.virtualise();
            }
            // Virtualising takes the voice's handle, so one fewer real voice; a second victim is
            // searched only while still over the limit.
            (real, victim) = if real - 1 > self.limit {
                self.real_count_and_victim()
            } else {
                (real - 1, None)
            };
        }
        self.real_bound = real;
    }

    /// The real-voice count and the [`Self::over_budget_victim`] candidate in one pass: the first
    /// real, unprotected voice in entry order that no later one beats (inaudible before audible,
    /// then the lowest keep score). Each voice's score is computed at most once.
    fn real_count_and_victim(&self) -> (usize, Option<SoundInstanceId>) {
        let threshold = self.threshold_gain;
        let mut real = 0usize;
        // The best candidate so far: its id, inaudibility and (lazily) its keep score.
        let mut best: Option<(&VoiceEntry, bool, Option<KeepScore>)> = None;
        for entry in &self.entries {
            if entry.instance.is_none() {
                continue;
            }
            real += 1;
            if entry.kind == VoiceKind::ProtectedSpeech {
                continue;
            }
            let inaudible = entry.inaudible(threshold);
            let Some((current, current_inaudible, current_score)) = best.as_mut() else {
                best = Some((entry, inaudible, None));
                continue;
            };
            // The `over_budget_victim` comparator with `current` as the earlier element: a later
            // voice replaces it only when strictly better as a victim (ties keep the first).
            let replace = match inaudible.cmp(current_inaudible) {
                CmpOrdering::Greater => true,
                CmpOrdering::Less => false,
                CmpOrdering::Equal => {
                    let current_score = *current_score.get_or_insert_with(|| current.keep_score());
                    let score = entry.keep_score();
                    if current_score.total_cmp(&score) == CmpOrdering::Greater {
                        best = Some((entry, inaudible, Some(score)));
                    }
                    false
                }
            };
            if replace {
                best = Some((entry, inaudible, None));
            }
        }
        (real, best.map(|(entry, ..)| entry.id))
    }

    /// Sets the real-voice upper bound to the exact count.
    pub(crate) fn recount_real(&mut self) {
        self.real_bound = self.real_count();
    }

    /// Over-budget victim scans run so far (`enforce_budget` past its bound check).
    pub fn budget_scans(&self) -> u64 {
        self.budget_scans
    }

    /// How many voices currently own a kira handle.
    pub fn real_count(&self) -> usize {
        self.entries.iter().filter(|e| e.instance.is_some()).count()
    }

    /// How many voices are virtualised.
    pub fn virtual_count(&self) -> usize {
        self.entries.iter().filter(|e| e.instance.is_none()).count()
    }

    /// A voice by id.
    pub fn get(&self, id: SoundInstanceId) -> Option<&VoiceEntry> {
        match self.index.get(&id) {
            Some(&slot) if self.entries.get(slot).is_some_and(|entry| entry.id == id) => {
                note_lookup(1);
                return Some(&self.entries[slot]);
            }
            None if self.index_covers_entries() => return None,
            _ => {}
        }
        let mut seen = 0u64;
        let found = self.entries.iter().find(|entry| {
            seen += 1;
            entry.id == id
        });
        note_lookup(if found.is_some() {
            seen
        } else {
            self.entries.len() as u64
        });
        found
    }

    /// A voice by id, mutably.
    pub fn get_mut(&mut self, id: SoundInstanceId) -> Option<&mut VoiceEntry> {
        match self.index.get(&id) {
            Some(&slot) if self.entries.get(slot).is_some_and(|entry| entry.id == id) => {
                note_lookup(1);
                return Some(&mut self.entries[slot]);
            }
            None if self.index_covers_entries() => return None,
            _ => {}
        }
        let len = self.entries.len() as u64;
        let mut seen = 0u64;
        let found = self.entries.iter_mut().find(|entry| {
            seen += 1;
            entry.id == id
        });
        note_lookup(if found.is_some() { seen } else { len });
        found
    }

    fn reindex(&mut self) {
        self.index.clear();
        for (slot, entry) in self.entries.iter().enumerate() {
            self.index.insert(entry.id, slot);
        }
    }

    /// Whether the index holds one slot per entry. Every structural change inside this type keeps
    /// it exact, so an id missing from it is not live; only a caller that pushed or removed through
    /// the public `entries` field leaves the counts apart, and lookups then fall back to a scan.
    fn index_covers_entries(&self) -> bool {
        self.index.len() == self.entries.len()
    }

    /// Removes finished voices, advances ages and (unpaused) virtual cursors by `dt`, and returns the
    /// per-source activity counts for ducking.
    ///
    /// The returned map is a clone of the counts `tick_state` keeps. The frame path
    /// uses `tick_state` so a steady mix does not clone it.
    pub fn tick(&mut self, dt: f64) -> HashMap<String, u32> {
        self.tick_state(dt);
        self.activity.clone()
    }

    /// [`Self::tick`] without cloning the activity map.
    pub(crate) fn tick_state(&mut self, dt: f64) {
        for entry in &mut self.entries {
            // A voice the gameplay pause holds does not age either (ADR-10105).
            if entry.held {
                continue;
            }
            entry.age_secs += dt;
            // A paused voice holds its place while virtual too (`pause_voice`: never heard again
            // until `resume_voice`), so it is neither pruned nor revived later in the sound.
            if entry.instance.is_none() && !entry.paused {
                // The cursor is in asset time: playback consumes `effective_pitch` asset
                // seconds per wall second (params.pitch × asset default × emitter pitch;
                // Doppler remains the propagation stage, ADR-10916). Preserve the invalid-rate
                // cursor hold; finite rates use the mixer cap and reverse playback does not
                // advance this cursor (ADR-10963).
                let pitch = entry.effective_pitch();
                if pitch.is_finite() {
                    entry.virtual_cursor_secs += dt * crate::sound::safe_playback_rate(pitch).max(0.0);
                }
            }
        }
        self.prune_finished();

        let VoiceManager {
            entries, activity, ..
        } = self;
        for count in activity.values_mut() {
            *count = 0;
        }
        for entry in entries.iter() {
            if entry.instance.is_none() {
                continue;
            }
            let key = entry.kind.activity_key(&entry.bus);
            if let Some(count) = activity.get_mut(key) {
                *count += 1;
            } else {
                activity.insert(key.to_string(), 1);
            }
        }
    }

    /// Retires finished/stopped voices without advancing time, including between host starts.
    pub(crate) fn prune_finished(&mut self) {
        // The first slot a removal shifts; entries before it keep their slots.
        let mut first_removed = usize::MAX;
        let mut slot = 0usize;
        let VoiceManager {
            entries,
            index,
            event_log_enabled,
            event_log_cap,
            event_log_seq,
            event_log_dropped,
            event_log,
            stop_logged,
            ..
        } = self;
        let log_on = *event_log_enabled;
        let cap = *event_log_cap;
        entries.retain(|entry| {
            let keep = !voice_finished(entry);
            if !keep {
                first_removed = first_removed.min(slot);
                index.remove(&entry.id);
                if log_on && !stop_logged.remove(&entry.id) {
                    push_lifecycle_event(
                        event_log,
                        cap,
                        event_log_seq,
                        event_log_dropped,
                        VoiceLifecycleKind::Stop,
                        entry,
                    );
                }
            }
            slot += 1;
            keep
        });
        if first_removed != usize::MAX {
            if !self.index_covers_entries() {
                self.reindex();
                return;
            }
            for (slot, entry) in self.entries.iter().enumerate().skip(first_removed) {
                if let Some(at) = self.index.get_mut(&entry.id) {
                    *at = slot;
                }
            }
        }
    }

    /// Records that `id`'s revive failed: until one succeeds it revives only into a free slot,
    /// so it does not cut a playing voice every tick. True the first time (the caller logs once).
    pub(crate) fn note_revive_failed(&mut self, id: SoundInstanceId) -> bool {
        self.revive_failed.insert(id)
    }

    /// Records that `id` revived.
    pub(crate) fn note_revived(&mut self, id: SoundInstanceId) {
        self.revive_failed.remove(&id);
        self.real_bound += 1;
    }

    /// Decides which voices to virtualise and which to revive. Pure: no kira calls.
    ///
    /// Scores each voice once. It does not look voices up again while it sorts.
    pub fn reconcile(&mut self) -> ReconcileActions {
        let mut actions = ReconcileActions::default();
        let threshold = self.threshold_gain;
        note_lookup(self.entries.len() as u64);
        {
            let VoiceManager {
                entries,
                ranked,
                revive_failed,
                index,
                ..
            } = self;
            if !revive_failed.is_empty() {
                revive_failed.retain(|id| index.contains_key(id));
            }
            ranked.clear();
            for entry in entries.iter() {
                let real = entry.instance.is_some();
                ranked.push(ScoredVoice {
                    score: entry.keep_score(),
                    id: entry.id,
                    real,
                    inaudible: entry.inaudible(threshold),
                    stopping: entry.stopping,
                    revive_failed: !real && revive_failed.contains(&entry.id),
                });
            }
        }

        // Rank real and virtual entries together so a priority change can displace a lower
        // priority real voice. Within one priority a playing voice stays ahead of a waiting one
        // whatever their levels (a swap is a hard cut), and level orders the rest. A voice whose
        // revive failed ranks last, so it takes only a slot nothing else wants.
        //
        // The kept set is the first `limit` eligible voices (audible, not stopping) in that
        // order. The order is total (ids are unique), so a selection finds the same set as a
        // full sort in linear time; only the voices that change state are sorted, to report
        // them in rank order.
        let limit = self.limit;
        let VoiceManager { ranked, changed, .. } = self;
        let kept = rank_changes(ranked, changed, limit);
        let mut dropped = 0;
        let mut stolen = 0;
        for voice in changed.iter() {
            if voice.real {
                dropped += 1;
                if !voice.inaudible && !voice.stopping {
                    stolen += 1;
                }
                actions.virtualise.push(voice.id);
            } else {
                actions.revive.push(voice.id);
            }
        }
        // The real voices right now: the kept ones that are already playing plus the dropped
        // ones. A revive raises the bound itself ([`Self::note_revived`]).
        self.real_bound = kept - actions.revive.len() + dropped;
        let submitted = self.ranked.len();
        self.frame_counts = VoiceFrameCounts {
            candidates: submitted,
            scored: submitted,
            playing: kept,
            stolen,
            frame_ready: true,
        };

        actions
    }

    /// Counts from the latest [`Self::reconcile`].
    #[must_use]
    pub fn frame_counts(&self) -> VoiceFrameCounts {
        self.frame_counts
    }

    /// A tick that did not reconcile: the previous counts are not this frame's.
    pub(crate) fn note_reconcile_skipped(&mut self) {
        self.frame_counts.frame_ready = false;
    }

    /// Counts live (real) voices started from cue `cue`.
    pub fn cue_active(&self, cue: &str) -> usize {
        self.entries
            .iter()
            .filter(|e| e.instance.is_some() && e.cue.as_deref() == Some(cue))
            .count()
    }

    /// The id of the oldest live voice of cue `cue` (steal policy `Oldest`).
    pub fn oldest_of_cue(&self, cue: &str) -> Option<SoundInstanceId> {
        self.entries
            .iter()
            .filter(|e| e.cue.as_deref() == Some(cue) && e.instance.is_some())
            .max_by(|a, b| a.age_secs.total_cmp(&b.age_secs))
            .map(|e| e.id)
    }

    /// The id of the quietest live voice of cue `cue` (steal policy `Quietest`).
    pub fn quietest_of_cue(&self, cue: &str) -> Option<SoundInstanceId> {
        self.entries
            .iter()
            .filter(|e| e.cue.as_deref() == Some(cue) && e.instance.is_some())
            .min_by(|a, b| a.effective_volume_db().total_cmp(&b.effective_volume_db()))
            .map(|e| e.id)
    }

    /// Every registered voice, real and virtual, oldest first.
    pub(crate) fn iter(&self) -> impl Iterator<Item = &VoiceEntry> {
        self.entries.iter()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::clip::SoundClip;
    use crate::sound::SoundAsset;

    fn asset(duration_secs: f64) -> SoundAsset {
        let samples = (duration_secs * 48_000.0) as usize;
        let clip = SoundClip::new(vec![0.2; samples.max(1)], 48_000).expect("clip");
        SoundAsset::from_clip(&clip)
    }

    fn entry(id: u64, gain: f32) -> VoiceEntry {
        VoiceEntry {
            id: SoundInstanceId(id),
            kind: VoiceKind::OneShot,
            bus: "Sfx".into(),
            cue: None,
            asset: asset(10.0),
            params: PlaybackParams::default(),
            base_volume_db: 0.0,
            emitter_pitch: 1.0,
            host_volume: false,
            host_pitch: false,
            host_pan: false,
            gain,
            priority: voice_priority::NORMAL,
            instance: None,
            filter_track: None,
            virtual_cursor_secs: 0.0,
            age_secs: 0.0,
            stopping: false,
            paused: false,
            held: false,
        }
    }

    /// The full-sort budget walk the selection replaces: rank everything, keep the first
    /// `limit` eligible voices, report the changes in rank order.
    fn reference_changes(ranked: &[ScoredVoice], limit: usize) -> (Vec<u64>, Vec<u64>) {
        let mut sorted = ranked.to_vec();
        sorted.sort_unstable_by(rank_order);
        let (mut virtualise, mut revive) = (Vec::new(), Vec::new());
        let mut kept = 0;
        for voice in &sorted {
            let keep = !voice.inaudible && !voice.stopping && kept < limit;
            if keep {
                kept += 1;
            }
            if voice.real && !keep {
                virtualise.push(voice.id.0);
            }
            if !voice.real && keep {
                revive.push(voice.id.0);
            }
        }
        (virtualise, revive)
    }

    /// The linear selection keeps the same voices as the full sort and reports the same
    /// changes in the same order, on random sets with ties in priority and level.
    #[test]
    fn budget_selection_matches_the_full_sort() {
        let mut state = 0x2545_F491_4F6C_DD1D_u64;
        let mut next = move || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };
        for case in 0..400 {
            let count = (next() % 300) as usize;
            let limit = 1 + (next() % 80) as usize;
            let mut ranked: Vec<ScoredVoice> = (0..count)
                .map(|i| {
                    let bits = next();
                    ScoredVoice {
                        score: KeepScore {
                            priority: f64::from((bits % 4) as u8),
                            level: f64::from(((bits >> 8) % 6) as u8) * 0.25,
                        },
                        id: SoundInstanceId(1 + (i as u64) * 3),
                        real: (bits >> 16) % 3 == 0,
                        inaudible: (bits >> 20) % 5 == 0,
                        stopping: (bits >> 24) % 11 == 0,
                        revive_failed: (bits >> 28) % 13 == 0,
                    }
                })
                .collect();
            let expected = reference_changes(&ranked, limit);
            let mut changed = Vec::new();
            let kept = rank_changes(&mut ranked, &mut changed, limit);
            let virtualise: Vec<u64> = changed.iter().filter(|v| v.real).map(|v| v.id.0).collect();
            let revive: Vec<u64> = changed.iter().filter(|v| !v.real).map(|v| v.id.0).collect();
            assert_eq!(
                (virtualise, revive),
                expected,
                "case {case}: {count} voices, limit {limit}"
            );
            let eligible = ranked.iter().filter(|v| !v.inaudible && !v.stopping).count();
            assert_eq!(kept, eligible.min(limit), "case {case}");
        }
    }

    /// Real voices started on a headless mixer, for budget tests that need kira handles.
    fn real_entries(count: usize) -> Vec<VoiceEntry> {
        let mut audio = crate::Audio::new(&crate::AudioSettings {
            headless: true,
            voice_limit: Some(count + 1),
            ..crate::AudioSettings::default()
        });
        let sound = asset(10.0);
        for _ in 0..count {
            audio
                .start_asset(&sound, PlaybackParams::default())
                .expect("headless start");
        }
        std::mem::take(&mut audio.voices.entries)
    }

    /// Every id maps to its entry's slot and the index holds nothing else.
    fn assert_index_exact(manager: &VoiceManager) {
        assert_eq!(manager.index.len(), manager.entries.len());
        for (slot, entry) in manager.entries.iter().enumerate() {
            assert_eq!(manager.index.get(&entry.id), Some(&slot), "{:?}", entry.id);
        }
    }

    /// A random mix of real and virtual voices with tied priorities and levels, some inaudible,
    /// stopping or protected, in random order.
    fn random_budget_set(next: &mut impl FnMut() -> u64, reals: Vec<VoiceEntry>) -> Vec<VoiceEntry> {
        let mut voices: Vec<VoiceEntry> = reals
            .into_iter()
            .chain((0..(next() % 12)).map(|i| entry(i, 1.0)))
            .collect();
        for voice in &mut voices {
            let bits = next();
            voice.gain = [0.0, 0.0005, 0.25, 0.5, 1.0, f32::NAN][(bits % 6) as usize];
            voice.priority = f32::from(((bits >> 8) % 3) as u8);
            voice.base_volume_db = -f32::from(((bits >> 16) % 3) as u8) * 6.0;
            voice.stopping = (bits >> 24).is_multiple_of(11);
            if (bits >> 32).is_multiple_of(13) {
                voice.kind = VoiceKind::ProtectedSpeech;
            }
        }
        for i in (1..voices.len()).rev() {
            voices.swap(i, (next() % (i as u64 + 1)) as usize);
        }
        voices
    }

    /// The one-pass scan names the same victim as `over_budget_victim`, and a start over the
    /// limit virtualises that victim, on random sets of real kira voices.
    #[test]
    fn budget_scan_matches_over_budget_victim() {
        let mut state = 0x9E37_79B9_7F4A_7C15_u64;
        let mut next = move || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };
        for case in 0..60 {
            let reals = real_entries(4 + (next() % 10) as usize);
            let mut voices = random_budget_set(&mut next, reals);
            let Some(last) = voices.pop() else {
                continue;
            };
            let mut manager = VoiceManager::new(voices.len() + 2, 0.001);
            for voice in voices {
                manager.push(voice);
            }
            manager.limit = 1 + (next() % 6) as usize;
            let (real, victim) = manager.real_count_and_victim();
            assert_eq!(real, manager.real_count(), "case {case}: real count");
            if real > manager.limit {
                assert_eq!(victim, manager.over_budget_victim(), "case {case}: scan victim");
            }
            manager.recount_real();
            manager.prune_finished();
            manager.push(last);
            let expected = manager.over_budget_victim();
            let real_before = manager.real_count();
            manager.enforce_budget();
            assert_index_exact(&manager);
            match expected {
                Some(victim) => {
                    let entry = manager.get(victim).expect("victim stays registered");
                    assert!(entry.instance.is_none(), "case {case}: {victim:?} virtualised");
                    assert!(manager.real_count() < real_before, "case {case}");
                }
                None => assert_eq!(manager.real_count(), real_before, "case {case}"),
            }
            assert!(
                manager.real_count() <= manager.limit
                    || manager
                        .entries
                        .iter()
                        .filter(|e| e.instance.is_some())
                        .all(|e| e.kind == VoiceKind::ProtectedSpeech),
                "case {case}: within the limit unless only protected voices remain"
            );
        }
    }

    /// The index names every entry's slot after pushes, removals, prunes and retains.
    #[test]
    fn voice_index_stays_exact_through_removals() {
        let mut manager = VoiceManager::new(4, 0.001);
        let ids: Vec<SoundInstanceId> = (0..12).map(|i| manager.push(entry(i, 1.0))).collect();
        assert_index_exact(&manager);
        manager.remove(ids[3]);
        manager.remove(ids[11]);
        assert_index_exact(&manager);
        assert!(manager.get(ids[3]).is_none(), "a removed id is a miss");
        for id in [ids[0], ids[5], ids[6]] {
            if let Some(entry) = manager.get_mut(id) {
                entry.virtual_cursor_secs = 20.0; // past the 10 s content
            }
        }
        manager.prune_finished();
        assert_index_exact(&manager);
        assert!(manager.get(ids[5]).is_none(), "a pruned id is a miss");
        assert!(manager.get(ids[7]).is_some());
        let keep: std::collections::HashSet<SoundInstanceId> = [ids[1], ids[8]].into_iter().collect();
        manager.retain_for_output_resume(&keep);
        assert_index_exact(&manager);
        assert_eq!(manager.entries.len(), 2);
    }

    /// The budget scan runs only once the real-voice bound passes the limit; virtual voices
    /// never trigger it.
    #[test]
    fn budget_scans_wait_for_the_real_bound() {
        let mut manager = VoiceManager::new(2, 0.001);
        for id in 0..10 {
            manager.push(entry(id, 1.0));
            manager.enforce_budget();
        }
        assert_eq!(manager.budget_scans(), 0, "virtual voices never fill the budget");
        manager.note_revived(SoundInstanceId(1));
        manager.note_revived(SoundInstanceId(2));
        manager.enforce_budget();
        assert_eq!(manager.budget_scans(), 0, "at the limit, not over it");
        manager.note_revived(SoundInstanceId(3));
        manager.enforce_budget();
        assert_eq!(manager.budget_scans(), 1, "past the bound, one exact scan");
        manager.enforce_budget();
        assert_eq!(
            manager.budget_scans(),
            1,
            "the scan reset the bound to the exact count"
        );
    }

    /// The level is a tie-break inside one priority (`keep_score`), but its term is not bounded
    /// under the priority step: a voice at +48 dB (`MAX_VOICE_DB`) scores 251 on level, so a
    /// priority 0.2 higher (`Audio::set_voice_priority` takes any finite value) loses the slot.
    #[test]
    fn review_b_level_never_outranks_a_higher_priority() {
        let mut manager = VoiceManager::new(1, 0.001);
        let mut loud = entry(1, 1.0);
        loud.base_volume_db = 48.0;
        loud.priority = 1.0;
        manager.push(loud);
        let mut important = entry(2, 1.0);
        important.priority = 1.2;
        let id = manager.push(important);
        assert_eq!(manager.reconcile().revive, vec![id]);
    }

    /// A virtual voice whose revive failed yields its claim: the slot goes to the next voice,
    /// and it takes a slot again only when one is free; a successful revive clears the mark.
    #[test]
    fn a_failed_revive_does_not_keep_its_claim_on_the_slot() {
        let mut manager = VoiceManager::new(1, 0.001);
        let mut high = entry(1, 1.0);
        high.priority = 2.0;
        let high = manager.push(high);
        let low = manager.push(entry(2, 1.0));
        assert_eq!(manager.reconcile().revive, vec![high]);
        assert!(manager.note_revive_failed(high));
        assert!(!manager.note_revive_failed(high), "reported once");
        assert_eq!(manager.reconcile().revive, vec![low]);
        manager.remove(low);
        assert_eq!(
            manager.reconcile().revive,
            vec![high],
            "a free slot is still taken"
        );
        manager.note_revived(high);
        manager.push(entry(3, 1.0));
        assert_eq!(manager.reconcile().revive, vec![high]);
    }

    #[test]
    fn virtual_cursor_advances_at_the_effective_pitch() {
        // The real playback rate is params.pitch × the asset's default pitch (ADR-5926): a
        // virtualised voice of a 0.5×-pitched asset must advance its cursor at half the wall
        // rate, or it is pruned (and revives) a factor too early.
        let mut manager = VoiceManager::new(64, 0.0);
        let mut pitched = entry(1, 1.0);
        pitched.asset =
            SoundAsset::from_clip(&crate::clip::SoundClip::new(vec![0.2; 480_000], 48_000).expect("clip"))
                .with_default_pitch(0.5);
        pitched.params.pitch = 1.5;
        manager.push(pitched);
        let _ = manager.tick(1.0);
        assert!(
            (manager.entries[0].virtual_cursor_secs - 0.75).abs() < 1e-9,
            "cursor advanced at 1.5 × 0.5: {}",
            manager.entries[0].virtual_cursor_secs
        );
    }

    #[test]
    fn virtual_cursor_bounds_finite_rates_and_holds_invalid_rates() {
        for (pitch, expected) in [
            (128.0, 16.0),
            (f32::NAN, 0.0),
            (f32::INFINITY, 0.0),
            (f32::NEG_INFINITY, 0.0),
            (-128.0, 0.0),
            (0.0, 0.0),
        ] {
            let mut manager = VoiceManager::new(64, 0.0);
            let mut voice = entry(1, 1.0);
            voice.params.pitch = pitch;
            voice.params.loop_region = Some(crate::LoopRegion {
                start_secs: 0.0,
                end_secs: None,
            });
            let id = manager.push(voice);
            manager.tick_state(0.25);
            assert_eq!(
                manager.get(id).expect("loop survives").virtual_cursor_secs,
                expected,
                "rate {pitch}"
            );
        }
    }

    /// A paused voice that virtualises keeps its place. Its
    /// virtual cursor advanced while paused, so it was pruned once the cursor passed its length
    /// (or revived later in the sound), against `pause_voice`'s "never heard again until
    /// `resume_voice`".
    #[test]
    fn a_paused_virtual_voice_keeps_its_cursor() {
        let mut manager = VoiceManager::new(64, 0.0);
        let mut paused = entry(1, 1.0);
        paused.paused = true;
        paused.virtual_cursor_secs = 2.0;
        manager.push(paused);
        for _ in 0..20 {
            let _ = manager.tick(1.0);
        }
        let entry = manager
            .get(SoundInstanceId(1))
            .expect("a paused voice is not pruned");
        assert_eq!(entry.virtual_cursor_secs, 2.0, "the cursor holds while paused");
        assert_eq!(entry.age_secs, 20.0, "its age still counts");
    }

    #[test]
    fn below_threshold_entries_never_revive() {
        // Kira handles cannot be constructed without a manager, so the pure paths are tested
        // here and real-handle behaviour in `tests/acceptance.rs` through the offline backend.
        let mut manager = VoiceManager::new(64, 0.01);
        manager.push(entry(1, 0.0));
        manager.push(entry(2, 0.001));
        let actions = manager.reconcile();
        assert!(actions.revive.is_empty(), "inaudible voices never revive");
        assert!(actions.virtualise.is_empty(), "already virtual");
    }

    #[test]
    fn finished_voices_are_pruned_by_cursor() {
        let mut manager = VoiceManager::new(64, 0.01);
        // A short one-shot that runs out while virtual.
        manager.push(entry(1, 1.0));
        manager.entries[0].virtual_cursor_secs = 20.0; // past its 10 s duration
        let _ = manager.tick(0.016);
        assert!(manager.entries.is_empty(), "the finished one-shot is pruned");

        // Looping virtual voices survive.
        let mut looping = entry(2, 1.0);
        looping.params.loop_region = Some(crate::sound::LoopRegion {
            start_secs: 0.0,
            end_secs: None,
        });
        manager.push(looping);
        let _ = manager.tick(0.016);
        assert_eq!(manager.entries.len(), 1);
    }

    #[test]
    fn virtual_cursor_advances_at_the_playback_rate() {
        let mut manager = VoiceManager::new(64, 0.01);
        let mut slow = entry(1, 1.0);
        slow.params.pitch = 0.5;
        let mut fast = entry(2, 1.0);
        fast.params.pitch = 2.0;
        let mut nan = entry(3, 1.0);
        nan.params.pitch = f32::NAN;
        manager.push(slow);
        manager.push(fast);
        manager.push(nan);
        let _ = manager.tick(2.0);
        let cursor = |m: &VoiceManager, id: u64| m.get(SoundInstanceId(id)).map(|e| e.virtual_cursor_secs);
        assert_eq!(cursor(&manager, 1), Some(1.0));
        assert_eq!(cursor(&manager, 2), Some(4.0));
        assert_eq!(cursor(&manager, 3), Some(0.0));
    }

    #[test]
    fn slow_virtual_one_shot_outlives_wall_time_duration() {
        let mut manager = VoiceManager::new(64, 0.01);
        let mut slow = entry(1, 1.0); // 10 s asset
        slow.params.pitch = 0.5;
        manager.push(slow);
        let _ = manager.tick(12.0); // 6 asset seconds consumed
        assert_eq!(manager.entries.len(), 1, "half-rate playback is not done at 12 s");
        let _ = manager.tick(10.0); // 11 asset seconds
        assert!(manager.entries.is_empty());
    }

    #[test]
    fn effective_volume_combines_base_and_gain() {
        let mut e = entry(1, 0.5);
        e.base_volume_db = -6.0;
        assert!(
            (e.effective_volume_db() - (-12.0206)).abs() < 0.01,
            "-6 dB + half amplitude (≈ -6.02 dB), got {}",
            e.effective_volume_db()
        );
        e.gain = 0.0;
        assert!(e.effective_volume_db() < -99.0);
        assert!(e.inaudible(0.01));
        e.gain = 0.5;
        e.stopping = true;
        assert!(e.inaudible(0.01), "stopping voices are virtualization candidates");
    }

    #[test]
    fn voice_lookup_stays_linear_in_virtual_loops() {
        let mut manager = VoiceManager::new(64, 0.01);
        let mut ids = Vec::new();
        for i in 0..48 {
            let mut voice = entry(i, 1.0);
            voice.params.loop_region = Some(crate::sound::LoopRegion {
                start_secs: 0.0,
                end_secs: None,
            });
            ids.push(manager.push(voice));
        }
        reset_lookup_probes();
        for id in ids {
            assert!(manager.get(id).is_some());
        }
        let probes = lookup_probes();
        assert!(
            probes <= 48 * 2,
            "48 lookups examined {probes} entries; an index examines one slot each"
        );

        let mut crowded = VoiceManager::new(8, 0.0);
        for i in 0..64 {
            let mut voice = entry(i, 1.0);
            voice.params.loop_region = Some(crate::sound::LoopRegion {
                start_secs: 0.0,
                end_secs: None,
            });
            crowded.push(voice);
        }
        reset_lookup_probes();
        let actions = crowded.reconcile();
        assert_eq!(actions.revive.len(), 8, "the budget revives eight voices");
        let probes = lookup_probes();
        assert!(
            probes <= 64 * 8,
            "reconciling 64 virtual voices examined {probes} entries"
        );
    }

    #[test]
    fn activity_keys_separate_announcer_and_voice_chat_from_buses() {
        assert_eq!(VoiceKind::Announcer.activity_key("Voice"), "Announcer");
        assert_eq!(VoiceKind::VoiceChat.activity_key("Voice"), "Voice");
        assert_eq!(VoiceKind::OneShot.activity_key("World"), "World");
        assert_eq!(VoiceKind::Emitter(Entity::PLACEHOLDER).activity_key("Ui"), "Ui");
    }

    #[test]
    fn cue_queries_need_real_voices() {
        // Without a backend there are no real voices, so steal queries find nothing; the
        // with-handles behaviour (oldest/quietest of a cue) is covered by the integration tests.
        let mut manager = VoiceManager::new(64, 0.01);
        let mut a = entry(1, 0.9);
        a.cue = Some("hit".into());
        a.age_secs = 5.0;
        manager.push(a);
        assert_eq!(manager.oldest_of_cue("hit"), None);
        assert_eq!(manager.quietest_of_cue("hit"), None);
        assert_eq!(manager.cue_active("hit"), 0);
    }

    #[test]
    fn a_nan_gain_is_inaudible_and_scores_as_silence() {
        let nan = entry(1, f32::NAN);
        assert!(nan.inaudible(0.01), "NaN never holds a real voice");
        assert_eq!(nan.keep_score(), entry(2, 0.0).keep_score());
        assert!(nan.keep_score() < entry(3, 0.5).keep_score());
        // A NaN voice never revives either.
        let mut manager = VoiceManager::new(64, 0.01);
        manager.push(nan);
        assert!(manager.reconcile().revive.is_empty());
    }
    #[test]
    fn protected_voice_reserves_budget_ahead_of_any_numeric_priority() {
        let mut manager = VoiceManager::new(1, 0.01);
        let mut ordinary = entry(1, 1.0);
        ordinary.priority = 1_000_000.0;
        let ordinary_id = manager.push(ordinary);
        let mut protected = entry(2, 0.0);
        protected.kind = VoiceKind::ProtectedSpeech;
        let protected_id = manager.push(protected);
        assert_eq!(manager.reconcile().revive, vec![protected_id]);
        assert_ne!(ordinary_id, protected_id);
        manager.get_mut(protected_id).expect("entry").stopping = true;
        assert_eq!(manager.reconcile().revive, vec![ordinary_id]);
    }

    #[test]
    fn invalid_numeric_priorities_never_outrank_protected_speech() {
        for priority in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY, f32::MAX] {
            let mut ordinary = entry(1, 1.0);
            ordinary.priority = priority;
            assert!(ordinary.keep_score().is_finite());
        }
    }
    #[test]
    fn equal_priority_orders_authored_level_and_distance_together() {
        let mut manager = VoiceManager::new(1, 0.001);
        let mut quiet_near = entry(1, 1.0);
        quiet_near.base_volume_db = -20.0;
        manager.push(quiet_near);
        let louder_far = manager.push(entry(2, 0.5));
        assert_eq!(manager.reconcile().revive, vec![louder_far]);
    }
    #[test]
    fn equal_large_priorities_still_rank_by_audible_level() {
        let mut manager = VoiceManager::new(1, 0.001);
        let mut quiet = entry(1, 0.1);
        quiet.priority = 1_000_000.0;
        manager.push(quiet);
        let mut loud = entry(2, 1.0);
        loud.priority = 1_000_000.0;
        let loud_id = manager.push(loud);
        assert_eq!(manager.reconcile().revive, vec![loud_id]);
    }
}
