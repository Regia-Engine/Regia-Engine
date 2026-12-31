// SPDX-License-Identifier: MPL-2.0
//! Time-stretched voices (ADR-2721): a decoded sound played at a pitch-preserving rate that may
//! change while it plays ([`crate::TimeStretchSoundData`]).

use std::sync::Arc;

use super::Audio;
use crate::{
    AudioError, DEFAULT_SCRUB_FADE_SECS, ShuttleHandle, ShuttleSoundData, ShuttleVoiceInfo, SoundAsset,
    SoundClip, TimeStretchHandle, TimeStretchSoundData, check_rate, check_shuttle_speed, scrub_window,
};

/// The time-stretched and shuttle voices of an [`Audio`].
#[derive(Default)]
pub(crate) struct StretchState {
    next_id: u64,
    voices: Vec<StretchVoice>,
    shuttle_voices: Vec<ShuttleVoice>,
}

struct StretchVoice {
    id: u64,
    label: String,
    bus: String,
    handle: TimeStretchHandle,
}

struct ShuttleVoice {
    id: u64,
    label: String,
    bus: String,
    preserve_pitch: bool,
    handle: ShuttleHandle,
}

/// One time-stretched voice (`audio.time_stretch_probe`).
#[derive(Clone, Debug, PartialEq, serde::Serialize)]
pub struct TimeStretchVoiceInfo {
    /// The voice id.
    pub id: u64,
    /// The sound's label.
    pub label: String,
    /// The bus it plays on.
    pub bus: String,
    /// The rate now.
    pub rate: f32,
    /// The input position, seconds.
    pub position_secs: f64,
    /// WSOLA hops produced (0 while it has stayed at rate 1).
    pub hops: u64,
}

impl Audio {
    /// Plays `asset` on `bus` at `rate` (0.5..=2) without changing its pitch; returns the voice
    /// id for [`Audio::set_time_stretch_rate`] and [`Audio::stop_time_stretched`]. The sound is
    /// decoded into memory and brought to the output rate here. These voices are not counted by
    /// the voice limit or ducking (a handful of dialogue or music lines, not effects).
    ///
    /// # Errors
    /// [`AudioError::UnknownBus`]; [`AudioError::Invalid`] starting with the
    /// [`crate::TimeStretchError::code`] for a bad rate or an empty sound; a decode error.
    pub fn play_time_stretched(
        &mut self,
        asset: &SoundAsset,
        bus: &str,
        rate: f32,
        looping: bool,
        volume_db: f32,
    ) -> Result<u64, AudioError> {
        let rate = check_rate(rate).map_err(|e| AudioError::Invalid(format!("{}: {e}", e.code())))?;
        if !self.buses.contains(bus) {
            return Err(AudioError::UnknownBus(bus.to_string()));
        }
        let decoded = asset.decode_to_memory()?;
        let (frames, source_rate) = decoded
            .static_frames()
            .ok_or_else(|| AudioError::load(asset.label(), "no decoded frames"))?;
        let output_rate = self
            .mixdown()
            .map_or(self.output_sample_rate, |job| job.sample_rate);
        let frames: Arc<[kira::Frame]> = if source_rate == output_rate {
            Arc::from(frames)
        } else {
            let left: Vec<f32> = frames.iter().map(|f| f.left).collect();
            let right: Vec<f32> = frames.iter().map(|f| f.right).collect();
            let left = crate::resample_sinc(&left, source_rate, output_rate);
            let right = crate::resample_sinc(&right, source_rate, output_rate);
            left.iter()
                .zip(&right)
                .map(|(l, r)| kira::Frame { left: *l, right: *r })
                .collect()
        };
        let gain = crate::spatial::db_to_gain(crate::bus::finite_db(volume_db + asset.loudness_gain_db()));
        let data = TimeStretchSoundData::new(frames, output_rate, rate, looping, gain)
            .map_err(|e| AudioError::Invalid(format!("{}: {e}", e.code())))?;
        let track = self
            .buses
            .track(bus)
            .ok_or_else(|| AudioError::UnknownBus(bus.to_string()))?;
        let handle = track
            .play(data)
            .map_err(|e| AudioError::PlayFailed(format!("{e:?}")))?;
        self.stretch.next_id += 1;
        let id = self.stretch.next_id;
        self.stretch.voices.push(StretchVoice {
            id,
            label: asset.label().to_string(),
            bus: bus.to_string(),
            handle,
        });
        Ok(id)
    }

    /// Changes a time-stretched voice's rate (0.5..=2); the next WSOLA hop uses it.
    ///
    /// # Errors
    /// [`AudioError::UnknownEntry`] for an unknown or finished voice; [`AudioError::Invalid`] for
    /// a bad rate (`stretch_rate`).
    pub fn set_time_stretch_rate(&mut self, id: u64, rate: f32) -> Result<(), AudioError> {
        let voice = self
            .stretch
            .voices
            .iter()
            .find(|v| v.id == id)
            .ok_or_else(|| AudioError::UnknownEntry(format!("time-stretch voice {id}")))?;
        voice
            .handle
            .set_rate(rate)
            .map_err(|e| AudioError::Invalid(format!("{}: {e}", e.code())))
    }

    /// Stops a time-stretched voice with a short declick fade. False for an unknown voice.
    pub fn stop_time_stretched(&mut self, id: u64) -> bool {
        match self.stretch.voices.iter().find(|v| v.id == id) {
            Some(voice) => {
                voice.handle.stop();
                true
            }
            None => false,
        }
    }

    /// The playing time-stretched voices (finished ones are dropped by [`Audio::tick`]).
    pub fn time_stretch_voices(&self) -> Vec<TimeStretchVoiceInfo> {
        self.stretch
            .voices
            .iter()
            .map(|v| TimeStretchVoiceInfo {
                id: v.id,
                label: v.label.clone(),
                bus: v.bus.clone(),
                rate: v.handle.rate(),
                position_secs: v.handle.position_secs(),
                hops: v.handle.hops(),
            })
            .collect()
    }

    /// Plays `asset` on `bus` at signed shuttle `speed` (`-4..=4`, `0` starts paused) from
    /// `start_secs`, optionally preserving pitch with WSOLA (ADR-16853).
    ///
    /// # Errors
    /// [`AudioError::UnknownBus`], [`AudioError::Invalid`] for an out-of-range speed or empty
    /// sound, or a decode/playback error.
    pub fn play_shuttle(
        &mut self,
        asset: &SoundAsset,
        bus: &str,
        start_secs: f64,
        speed: f32,
        preserve_pitch: bool,
        volume_db: f32,
    ) -> Result<u64, AudioError> {
        let speed = if speed == 0.0 {
            0.0
        } else {
            check_shuttle_speed(speed).map_err(|e| AudioError::Invalid(format!("{}: {e}", e.code())))?
        };
        if !self.buses.contains(bus) {
            return Err(AudioError::UnknownBus(bus.to_string()));
        }
        let decoded = asset.decode_to_memory()?;
        let (frames, source_rate) = decoded
            .static_frames()
            .ok_or_else(|| AudioError::load(asset.label(), "no decoded frames"))?;
        let output_rate = self
            .mixdown()
            .map_or(self.output_sample_rate, |job| job.sample_rate);
        let frames: Arc<[kira::Frame]> = if source_rate == output_rate {
            Arc::from(frames)
        } else {
            let left: Vec<f32> = frames.iter().map(|f| f.left).collect();
            let right: Vec<f32> = frames.iter().map(|f| f.right).collect();
            let left = crate::resample_sinc(&left, source_rate, output_rate);
            let right = crate::resample_sinc(&right, source_rate, output_rate);
            left.iter()
                .zip(&right)
                .map(|(l, r)| kira::Frame { left: *l, right: *r })
                .collect()
        };
        let start_frame = if start_secs.is_finite() {
            (start_secs.max(0.0) * f64::from(output_rate))
                .round()
                .min(frames.len() as f64) as usize
        } else {
            0
        };
        let gain = crate::spatial::db_to_gain(crate::bus::finite_db(volume_db + asset.loudness_gain_db()));
        let data = ShuttleSoundData::new(frames, output_rate, start_frame, speed, preserve_pitch, gain)
            .map_err(|e| AudioError::Invalid(format!("{}: {e}", e.code())))?;
        let track = self
            .buses
            .track(bus)
            .ok_or_else(|| AudioError::UnknownBus(bus.to_string()))?;
        let handle = track
            .play(data)
            .map_err(|e| AudioError::PlayFailed(format!("{e:?}")))?;
        self.stretch.next_id += 1;
        let id = self.stretch.next_id;
        self.stretch.shuttle_voices.push(ShuttleVoice {
            id,
            label: asset.label().to_string(),
            bus: bus.to_string(),
            preserve_pitch,
            handle,
        });
        Ok(id)
    }

    /// Updates the signed speed of a playing shuttle voice (`0.0` pauses; nonzero `0.25..=4.0`).
    ///
    /// # Errors
    /// [`AudioError::UnknownEntry`] for an unknown or finished voice; [`AudioError::Invalid`] for
    /// an out-of-range speed.
    pub fn set_shuttle_speed(&mut self, id: u64, speed: f32) -> Result<(), AudioError> {
        let voice = self
            .stretch
            .shuttle_voices
            .iter()
            .find(|v| v.id == id)
            .ok_or_else(|| AudioError::UnknownEntry(format!("shuttle voice {id}")))?;
        voice
            .handle
            .set_speed(speed)
            .map_err(|e| AudioError::Invalid(format!("{}: {e}", e.code())))
    }

    /// Stops a shuttle voice with a declick fade. Returns `false` if unknown.
    pub fn stop_shuttle(&mut self, id: u64) -> bool {
        match self.stretch.shuttle_voices.iter().find(|v| v.id == id) {
            Some(voice) => {
                voice.handle.stop();
                true
            }
            None => false,
        }
    }

    /// Active shuttle voices (finished ones are dropped by [`Audio::tick`]).
    pub fn shuttle_voices(&self) -> Vec<ShuttleVoiceInfo> {
        self.stretch
            .shuttle_voices
            .iter()
            .map(|v| ShuttleVoiceInfo {
                id: v.id,
                label: v.label.clone(),
                bus: v.bus.clone(),
                speed: v.handle.speed(),
                preserve_pitch: v.preserve_pitch,
                position_secs: v.handle.position_secs(),
                hops: v.handle.hops(),
            })
            .collect()
    }

    /// Plays one declicked scrub window from `asset` on `bus` at `cursor_secs` (forward or
    /// reverse).
    ///
    /// # Errors
    /// [`AudioError::UnknownBus`], [`AudioError::Invalid`] for invalid window parameters, or a
    /// decode/playback error.
    pub fn play_scrub_grain(
        &mut self,
        asset: &SoundAsset,
        bus: &str,
        cursor_secs: f64,
        window_secs: f32,
        reverse: bool,
        volume_db: f32,
    ) -> Result<(), AudioError> {
        if !self.buses.contains(bus) {
            return Err(AudioError::UnknownBus(bus.to_string()));
        }
        let decoded = asset.decode_to_memory()?;
        let (frames, source_rate) = decoded
            .static_frames()
            .ok_or_else(|| AudioError::load(asset.label(), "no decoded frames"))?;
        let mono: Vec<f32> = frames.iter().map(|f| (f.left + f.right) * 0.5).collect();
        let cursor_frame = if cursor_secs.is_finite() {
            (cursor_secs.max(0.0) * f64::from(source_rate))
                .round()
                .min(mono.len() as f64) as usize
        } else {
            0
        };
        let grain = scrub_window(
            &mono,
            1,
            source_rate,
            cursor_frame,
            window_secs,
            DEFAULT_SCRUB_FADE_SECS,
            reverse,
        )
        .map_err(|e| AudioError::Invalid(format!("{}: {e}", e.code())))?;
        let clip = SoundClip::new(grain, source_rate)
            .map_err(|e| AudioError::Invalid(format!("shuttle_empty: {e}")))?;
        let grain_asset = SoundAsset::from_clip(&clip);
        let params = crate::PlaybackParams {
            bus: Some(bus.to_string()),
            volume_db: crate::bus::finite_db(volume_db + asset.loudness_gain_db()),
            ..crate::PlaybackParams::default()
        };
        self.play_asset(&grain_asset, params)?;
        Ok(())
    }

    /// Drops finished time-stretched and shuttle voices (once a frame).
    pub(crate) fn tick_stretch(&mut self) {
        self.stretch.voices.retain(|v| !v.handle.finished());
        self.stretch.shuttle_voices.retain(|v| !v.handle.finished());
    }

    /// The bus rebuild ended every time-stretched and shuttle voice.
    pub(crate) fn reset_stretch_after_rebuild(&mut self) {
        self.stretch.voices.clear();
        self.stretch.shuttle_voices.clear();
    }
}
