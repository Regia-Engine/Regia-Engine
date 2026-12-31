// SPDX-License-Identifier: MPL-2.0
//! `audio.rt_stats` (`book/agents/audio-rt-stats.md`): real-time callback counters.
//!
//! A world without [`regia_audio::Audio`] returns `UNSUPPORTED` (`F0013`).

use regia_ecs::prelude::*;
use serde_json::{Value, json};

use crate::audio_mix::require_audio;
use crate::protocol::RpcError;

/// `audio.rt_stats`: misses, fades, callback allocations and callback entries, and the output
/// device's open requests.
///
/// Read-only. The four callback counters only increase. They are process-wide, so a second call in
/// the same process is greater than or equal to the first. `device` belongs to this world's output.
#[doc(hidden)]
pub fn rt_stats(world: &mut World, _params: &Value) -> Result<Value, RpcError> {
    require_audio(world)?;
    let stats = regia_audio::rt_stats();
    let device = world.resource::<regia_audio::Audio>().output_device_opens();
    Ok(json!({
        "misses": stats.misses,
        "fades": stats.fades,
        "callback_allocs": stats.callback_allocs,
        "callbacks": stats.callbacks,
        "device": {
            "generation": device.generation,
            "requests": device.requests,
            "cancelled": device.cancelled,
        },
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rt_stats_reads_the_device_generation() {
        let mut world = World::new();
        let settings = regia_audio::AudioSettings {
            headless: true,
            ..regia_audio::AudioSettings::default()
        };
        world.insert_resource(regia_audio::Audio::new(&settings));
        let out = rt_stats(&mut world, &Value::Null).expect("audio is present");
        let opens = world.resource::<regia_audio::Audio>().output_device_opens();
        assert_eq!(
            out["device"]["generation"].as_u64(),
            Some(opens.generation),
            "{out}"
        );
        assert_eq!(
            out["device"],
            json!({ "generation": 0, "requests": 0, "cancelled": 0 })
        );
    }

    #[test]
    fn rt_stats_without_audio_is_f0013() {
        let mut world = World::new();
        let error = rt_stats(&mut world, &Value::Null).expect_err("no audio");
        let code = error
            .data
            .as_ref()
            .and_then(|data| data["code"].as_str())
            .unwrap_or("");
        assert_eq!(code, "F0013");
    }
}
