// SPDX-License-Identifier: MPL-2.0
//! [`VideoCommands`] (specs/50 § 3.2): a system parameter that drives video players from gameplay
//! code the way the `video.*` agent methods do: `open`, `play`, `pause`, `seek`, `step`,
//! `set_rate`, `close` and `select_audio`. Every call acts at once on the player's session and
//! answers with the player's state or the [`MediaError`] the agent would see.
//!
//! ```
//! use regia_app::prelude::*;
//! use regia_media::commands::VideoCommands;
//! use regia_media::{PlayState, SeekMode};
//!
//! /// The player entity of the menu's attract loop.
//! #[derive(Resource)]
//! struct Attract(Entity);
//!
//! /// Opens the clip once, and plays it again from 0 whenever it ends.
//! fn attract_loop(mut video: VideoCommands, attract: Res<Attract>) {
//!     match video.state(attract.0) {
//!         Ok(PlayState::Closed) => {
//!             if let Err(e) = video.open(attract.0, "movies/attract.video.ron") {
//!                 tracing::warn!("attract clip: {e}");
//!             }
//!         }
//!         Ok(PlayState::Ended) => {
//!             let _ = video.seek(attract.0, 0.0, SeekMode::Accurate);
//!             let _ = video.play(attract.0);
//!         }
//!         _ => {}
//!     }
//! }
//! # let _ = attract_loop;
//! ```

use regia_audio::media_feed::MediaAudioRegistry;
use regia_ecs::ecs::system::SystemParam;
use regia_ecs::prelude::*;

use crate::container::TrackKind;
use crate::error::MediaError;
use crate::player::{ClockMode, PlayState, SeekMode};
use crate::plugin::{
    MediaFiles, MediaSettings, VideoPlayer, VideoPlayerState, open_clip, open_player_pooled,
};

/// Drives video players from a system (specs/50 § 3.2): open, play, pause, seek, step, set_rate,
/// close, select_audio. Needs [`crate::MediaPlugin`] (for [`MediaSettings`]).
///
/// A call on an entity without a [`VideoPlayer`] is [`MediaError::PlayerNotFound`]. The component
/// follows the calls that have a field (`source`, `rate`, `audio_track`), so the change detection
/// of `open_players` does not undo them on the next frame.
#[derive(SystemParam)]
pub struct VideoCommands<'w, 's> {
    players: Query<'w, 's, (Entity, &'static mut VideoPlayer, &'static mut VideoPlayerState)>,
    files: Option<Res<'w, MediaFiles>>,
    settings: Res<'w, MediaSettings>,
    audio: Option<ResMut<'w, MediaAudioRegistry>>,
}

fn not_found(entity: Entity) -> MediaError {
    MediaError::PlayerNotFound(entity.to_bits().to_string())
}

impl VideoCommands<'_, '_> {
    /// The player's machine state.
    ///
    /// # Errors
    /// `player_not_found`.
    pub fn state(&self, player: Entity) -> Result<PlayState, MediaError> {
        let (_, _, state) = self.players.get(player).map_err(|_| not_found(player))?;
        Ok(state.core().state())
    }

    /// Opens `source` (a `.video.ron`, `.videolist.ron` or media file) on `player` now, closing any
    /// session it had, under the open-player and decode-pool limits. With the component's
    /// `autoplay` it plays once the first picture is ready.
    ///
    /// # Errors
    /// `player_not_found`, or the open's refusal (`source_not_found`, `codec_patented`,
    /// `limit_exceeded`, ...): the player is then `Failed`.
    pub fn open(&mut self, player: Entity, source: &str) -> Result<PlayState, MediaError> {
        let (open, decoding) = self.counts(player);
        let default_files = MediaFiles::default();
        let files = self.files.as_deref().unwrap_or(&default_files);
        let (_, mut component, mut state) = self.players.get_mut(player).map_err(|_| not_found(player))?;
        component.source = source.to_string();
        open_player_pooled(
            player,
            &component,
            &mut state,
            files,
            &self.settings,
            (open, decoding),
            self.audio.as_deref_mut(),
        );
        let core = state.core_mut();
        match (core.state(), core.last_error()) {
            (PlayState::Failed, Some(err)) => Err(err.clone()),
            (now, _) => Ok(now),
        }
    }

    /// `play` (a play during `Opening` is remembered; from `Ended` it restarts at 0).
    ///
    /// # Errors
    /// `player_not_found`, `bad_state` (closed or failed).
    pub fn play(&mut self, player: Entity) -> Result<PlayState, MediaError> {
        self.with_core(player, |c| c.play())
    }

    /// `pause`.
    ///
    /// # Errors
    /// `player_not_found`, `bad_state` (closed, ended or failed).
    pub fn pause(&mut self, player: Entity) -> Result<PlayState, MediaError> {
        self.with_core(player, |c| c.pause())
    }

    /// `seek { time }` in seconds (negative clamps to 0, past the end to the last picture).
    ///
    /// # Errors
    /// `player_not_found`, `bad_state` (closed, opening or failed).
    pub fn seek(&mut self, player: Entity, time_s: f64, mode: SeekMode) -> Result<PlayState, MediaError> {
        self.with_core(player, |c| c.seek_time(time_s, mode))
    }

    /// `seek { frame }` on a constant-frame-rate clip.
    ///
    /// # Errors
    /// `player_not_found`, `bad_state` (variable rate, or not open), `seek_out_of_range`.
    pub fn seek_frame(
        &mut self,
        player: Entity,
        frame: u64,
        mode: SeekMode,
    ) -> Result<PlayState, MediaError> {
        self.with_core(player, |c| c.seek_frame(frame, mode))
    }

    /// `step_frames(n)` on a paused or ready player: presents exactly `n` further pictures.
    ///
    /// # Errors
    /// `player_not_found`, `bad_state` (not paused or ready).
    pub fn step(&mut self, player: Entity, frames: u32) -> Result<PlayState, MediaError> {
        self.with_core(player, |c| c.step_frames(frames))
    }

    /// `set_rate`: `0.0` pauses, other rates must be in `0.25..=4.0`. The component's `rate`
    /// follows a played rate.
    ///
    /// # Errors
    /// `player_not_found`, `rate_unsupported`, `bad_state` (a `0.0` with nothing to pause).
    pub fn set_rate(&mut self, player: Entity, rate: f32) -> Result<PlayState, MediaError> {
        let now = self.with_core(player, |c| c.set_rate(rate))?;
        if rate > 0.0
            && let Ok((_, mut component, mut state)) = self.players.get_mut(player)
        {
            component.rate = rate;
            state.applied = Some((rate, component.loop_mode, component.clock));
        }
        Ok(now)
    }

    /// `close`: stops the session; the frame shows the clear color.
    ///
    /// # Errors
    /// `player_not_found`.
    pub fn close(&mut self, player: Entity) -> Result<PlayState, MediaError> {
        self.with_core(player, |c| {
            c.close();
            Ok(())
        })
    }

    /// `select_audio`: plays audio track `index` (an index from `MediaInfo::tracks`), or no audio
    /// with `None` (an `Audio` clock then switches to `Game`). An open player reopens at its
    /// current position and reports `TracksChanged`; a playlist keeps its entry.
    ///
    /// # Errors
    /// `player_not_found`, `track_not_found` (not an audio track of the open clip), or the
    /// reopen's refusal.
    pub fn select_audio(&mut self, player: Entity, index: Option<u32>) -> Result<PlayState, MediaError> {
        let (open, decoding) = self.counts(player);
        let default_files = MediaFiles::default();
        let files = self.files.as_deref().unwrap_or(&default_files);
        let (_, mut component, mut state) = self.players.get_mut(player).map_err(|_| not_found(player))?;
        if let Some(i) = index {
            let audio = state.core().info().is_some_and(|info| {
                info.tracks
                    .iter()
                    .any(|t| t.index == i && t.kind == TrackKind::Audio)
            });
            if !audio {
                return Err(MediaError::TrackNotFound(i));
            }
        }
        let (was_open, position) = {
            let core = state.core();
            (
                !matches!(core.state(), PlayState::Closed | PlayState::Failed),
                core.position(),
            )
        };
        state.set_audio_disabled(index.is_none());
        if index.is_none() && component.clock == ClockMode::Audio {
            component.clock = ClockMode::Game;
        }
        component.audio_track = index;
        if !was_open {
            return Ok(state.core().state());
        }
        // The reopen starts at the current position; the component keeps the game's initial seek.
        let mut at_position = component.clone();
        at_position.phase_offset = position;
        let same_list =
            state.playlist.is_some() && state.opened.as_deref() == Some(component.source.as_str());
        match state.playing.clone().filter(|_| same_list) {
            Some(entry) => {
                state.applied = Some((component.rate, component.loop_mode, component.clock));
                state.rgba = None;
                if let Err(err) = open_clip(
                    player,
                    &at_position,
                    &mut state,
                    files,
                    &self.settings,
                    self.audio.as_deref_mut(),
                    (&entry, position),
                ) {
                    state.core_mut().fail_open(err);
                }
            }
            None => open_player_pooled(
                player,
                &at_position,
                &mut state,
                files,
                &self.settings,
                (open, decoding),
                self.audio.as_deref_mut(),
            ),
        }
        let core = state.core_mut();
        match (core.state(), core.last_error().cloned()) {
            (PlayState::Failed, Some(err)) => Err(err),
            (now, _) => {
                core.note_tracks_changed();
                Ok(now)
            }
        }
    }

    /// (open players, players holding a decoder), both without `player`.
    fn counts(&self, player: Entity) -> (usize, usize) {
        let mut open = 0;
        let mut decoding = 0;
        for (e, _, state) in &self.players {
            if e == player {
                continue;
            }
            let core = state.core();
            open += usize::from(!matches!(core.state(), PlayState::Closed | PlayState::Failed));
            decoding += usize::from(core.holds_decoder());
        }
        (open, decoding)
    }

    fn with_core(
        &mut self,
        player: Entity,
        f: impl FnOnce(&mut crate::player::PlayerCore) -> Result<(), MediaError>,
    ) -> Result<PlayState, MediaError> {
        let (_, _, mut state) = self.players.get_mut(player).map_err(|_| not_found(player))?;
        let core = state.core_mut();
        f(core)?;
        Ok(core.state())
    }
}
