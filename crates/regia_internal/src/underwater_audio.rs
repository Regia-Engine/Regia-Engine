// SPDX-License-Identifier: MPL-2.0
//! The mix follows the camera under water (ADR-14838). `regia_audio` does not know the
//! renderer's [`WaterCamera`] flag, so this system switches the underwater snapshot
//! ([`regia_audio::UnderwaterAudio`]) on it, on the same tick the flag flips.
//! [`DefaultPlugins`](crate::DefaultPlugins) installs it.

use regia_app::prelude::*;
use regia_audio::{Audio, UnderwaterAudio, apply_underwater};
use regia_render::WaterCamera;

/// Installs [`switch_underwater_audio`] after the flag is decided and before the audio sync.
#[derive(Default)]
pub struct UnderwaterAudioPlugin;

impl Plugin for UnderwaterAudioPlugin {
    fn build(&self, app: &mut App) {
        app.init_resource::<UnderwaterAudio>().add_systems(
            PostUpdate,
            switch_underwater_audio
                .in_set(PostUpdateSet::AudioSync)
                .after(regia_render::underwater_optics::update_water_camera)
                .before(regia_audio::audio_sync),
        );
    }
}

/// `PostUpdate`/`AudioSync` system: pushes the underwater snapshot while [`WaterCamera`] says
/// the camera is under water and takes it off when it is not. Idempotent per tick, so a
/// snapshot popped by game code comes back on the next tick while the camera stays under.
#[tracing::instrument(target = "regia", skip_all, level = "trace")]
pub fn switch_underwater_audio(
    water: Option<Res<WaterCamera>>,
    mix: Option<Res<UnderwaterAudio>>,
    audio: Option<ResMut<Audio>>,
) {
    let (Some(water), Some(mix), Some(mut audio)) = (water, mix, audio) else {
        return;
    };
    let underwater = water.is_underwater() && mix.enabled;
    if underwater == audio.snapshot_pushed(&mix.snapshot) {
        return;
    }
    apply_underwater(&mut audio, &mix, underwater);
}
