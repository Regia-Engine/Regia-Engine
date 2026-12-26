// SPDX-License-Identifier: MPL-2.0
//! Session analysis hooks for tools: a per-voice snapshot, a debug mute that overrides every
//! per-frame volume write, and the final-mix analysis tap (oscilloscope and spectrum input).
//!
//! None of this changes what a shipped game hears unless a tool turns it on: the voice list is a
//! read, the debug-mute set starts empty, and the analysis tap is off by default (its main-track
//! effect then does one relaxed atomic load per block).

use std::time::Duration;

use super::Audio;
use crate::voices::{SoundInstanceId, VoiceKind};
pub use crate::voices::{VOICE_EVENT_LOG_CAP, VoiceEventBatch, VoiceLifecycleEvent, VoiceLifecycleKind};

/// One live voice as tools see it ([`Audio::voice_list`]).
#[derive(Clone, Debug, PartialEq)]
pub struct VoiceInfo {
    /// The voice id.
    pub id: SoundInstanceId,
    /// Kind name (`one_shot`, `emitter`, `music`, `announcer`, `voice_chat`, `patch_layer`).
    pub kind: &'static str,
    /// The bus it plays on.
    pub bus: String,
    /// The cue that started it, when one did.
    pub cue: Option<String>,
    /// The sound asset's label (its path or name).
    pub label: String,
    /// The volume the voice plays at before any debug mute, in dB.
    pub volume_db: f32,
    /// True while the voice holds a mixer handle (false: virtualized).
    pub real: bool,
    /// Seconds since the voice started.
    pub age_secs: f64,
    /// True while [`Audio::set_voice_debug_mute`] silences it.
    pub debug_muted: bool,
}

/// The kind name [`VoiceInfo::kind`] reports.
#[must_use]
pub fn voice_kind_name(kind: &VoiceKind) -> &'static str {
    match kind {
        VoiceKind::OneShot => "one_shot",
        VoiceKind::Emitter(_) => "emitter",
        VoiceKind::Music => "music",
        VoiceKind::Announcer => "announcer",
        VoiceKind::VoiceChat => "voice_chat",
        VoiceKind::PatchLayer => "patch_layer",
        VoiceKind::ProtectedSpeech => "protected_speech",
    }
}

impl Audio {
    /// Every live voice, in registry order, for tools and debugging. Costs one pass over the
    /// voice registry (bounded by the voice limit plus virtual voices).
    #[must_use]
    pub fn voice_list(&self) -> Vec<VoiceInfo> {
        self.voices
            .entries
            .iter()
            .map(|e| VoiceInfo {
                id: e.id,
                kind: voice_kind_name(&e.kind),
                bus: e.bus.to_string(),
                cue: e.cue.as_ref().map(ToString::to_string),
                label: e.asset.label().to_string(),
                volume_db: e.effective_volume_db(),
                real: e.instance.is_some(),
                age_secs: e.age_secs,
                debug_muted: self.debug_muted.contains(&e.id),
            })
            .collect()
    }

    /// Silences (or restores) one voice for listening tests, without touching its authored
    /// volume. The mute is re-applied at the end of every [`Self::tick`], after every per-frame
    /// volume write, so emitters, revives and propagation cannot lift it. Unmuting restores the
    /// voice's current effective volume. Returns false for an unknown voice id.
    pub fn set_voice_debug_mute(&mut self, id: SoundInstanceId, muted: bool) -> bool {
        let Some(entry) = self.voices.get_mut(id) else {
            self.debug_muted.remove(&id);
            return false;
        };
        if muted {
            self.debug_muted.insert(id);
            if let Some(instance) = entry.instance.as_mut() {
                instance.set_volume_db(crate::bus::MUTE_DB, Duration::ZERO);
            }
        } else if self.debug_muted.remove(&id) {
            let db = entry.effective_volume_db();
            if let Some(instance) = entry.instance.as_mut() {
                instance.set_volume_db(db, Duration::ZERO);
            }
        }
        true
    }

    /// True while [`Self::set_voice_debug_mute`] silences `id`.
    #[must_use]
    pub fn voice_debug_muted(&self, id: SoundInstanceId) -> bool {
        self.debug_muted.contains(&id)
    }

    /// Lifts every debug mute (restoring each voice's effective volume).
    pub fn clear_voice_debug_mutes(&mut self) {
        let ids: Vec<SoundInstanceId> = self.debug_muted.iter().copied().collect();
        for id in ids {
            self.set_voice_debug_mute(id, false);
        }
        self.debug_muted.clear();
    }

    /// End-of-tick pass: drops ended voices from the debug-mute set and re-asserts the mute on
    /// the rest (a revive or a per-frame volume write this tick replaced the handle's volume).
    pub(super) fn reassert_debug_mutes(&mut self) {
        if self.debug_muted.is_empty() {
            return;
        }
        let voices = &mut self.voices;
        self.debug_muted.retain(|id| {
            let Some(entry) = voices.get_mut(*id) else {
                return false;
            };
            if let Some(instance) = entry.instance.as_mut() {
                instance.set_volume_db(crate::bus::MUTE_DB, Duration::ZERO);
            }
            true
        });
    }

    /// Turns the final-mix analysis tap on or off. Independent of the voice-chat echo reference
    /// tap ([`Self::set_echo_reference_tap`]): each has its own ring and enable flag. Off flushes
    /// queued samples.
    pub fn set_analysis_tap(&self, enabled: bool) {
        self.backend.set_analysis_tap(enabled);
    }

    /// True while the analysis tap records the final mix.
    #[must_use]
    pub fn analysis_tap_enabled(&self) -> bool {
        self.backend.analysis_tap_enabled()
    }

    /// Drains newly rendered mono final-mix samples (post bus tree, post limiter) from the
    /// analysis tap into `out`. Returns `None` when nothing is queued or during a render-out
    /// mixdown. The ring holds [`crate::ECHO_TAP_CAPACITY`] samples; a slower reader loses the
    /// overflow and the batch reports it in `dropped_samples`.
    pub fn drain_analysis_tap(&self, out: &mut Vec<f32>) -> Option<crate::EchoTapBatch> {
        self.backend.drain_analysis_tap(out)
    }

    /// Turns source-side voice lifecycle event capture on or off. Off by default (zero per-voice
    /// cost for shipped games); enabling prunes already-finished voices first and starts a fresh
    /// bounded FIFO ring ([`VOICE_EVENT_LOG_CAP`]); disabling clears the ring.
    pub fn set_voice_event_log(&mut self, enabled: bool) {
        if enabled {
            self.voices.prune_finished();
        }
        self.voices.set_event_log(enabled);
    }

    /// True while source-side voice lifecycle event capture is active.
    #[must_use]
    pub fn voice_event_log_enabled(&self) -> bool {
        self.voices.event_log_enabled()
    }

    /// Sets the bounded capacity of the source-side voice lifecycle event ring (at least 1).
    pub fn set_voice_event_log_capacity(&mut self, cap: usize) {
        self.voices.set_event_log_capacity(cap);
    }

    /// Prunes finished voices and drains source-captured voice lifecycle events into `out` in
    /// exact causal order. Returns the number of events dropped by ring overflow since the
    /// previous drain.
    pub fn drain_voice_events(&mut self, out: &mut Vec<VoiceLifecycleEvent>) -> VoiceEventBatch {
        self.voices.drain_events(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{AudioSettings, PlaybackParams, SoundAsset};

    fn tone() -> SoundAsset {
        let clip = crate::SoundClip::new(vec![0.1; 48_000], 48_000).expect("clip");
        SoundAsset::from_clip(&clip)
    }

    #[test]
    fn the_voice_list_reports_each_live_voice() {
        let mut audio = Audio::new(&AudioSettings {
            headless: true,
            ..AudioSettings::default()
        });
        assert!(audio.voice_list().is_empty());
        let params = PlaybackParams {
            bus: Some("World".into()),
            ..PlaybackParams::default()
        };
        let id = audio.start_asset(&tone(), params).expect("voice");
        let list = audio.voice_list();
        assert_eq!(list.len(), 1);
        let voice = &list[0];
        assert_eq!(voice.id, id);
        assert_eq!(voice.kind, "one_shot");
        assert_eq!(voice.bus, "World");
        assert_eq!(voice.cue, None);
        assert!(voice.real);
        assert!(!voice.debug_muted);
        assert!(voice.volume_db.is_finite());
    }

    #[test]
    fn every_kind_has_a_snake_case_name() {
        for (kind, name) in [
            (VoiceKind::OneShot, "one_shot"),
            (VoiceKind::Music, "music"),
            (VoiceKind::Announcer, "announcer"),
            (VoiceKind::VoiceChat, "voice_chat"),
            (VoiceKind::PatchLayer, "patch_layer"),
            (VoiceKind::ProtectedSpeech, "protected_speech"),
        ] {
            assert_eq!(voice_kind_name(&kind), name);
        }
    }
}
