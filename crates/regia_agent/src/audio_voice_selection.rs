// SPDX-License-Identifier: MPL-2.0
//! Agent method for the parallel voice-selection counters (ADR-16274, ADR-16443):
//! `audio.voice_selection` reports candidates, scored, playing and stolen counts, plus the
//! active and culled counts, selection-only time, cap and worker count.
//!
//! Read-only. After [`regia_audio::Audio`] has reconciled, the four frame counts come from
//! that resource. Otherwise they come from [`regia_audio::voice_selection::VoiceSelectionReport`]
//! when one is recorded. A world with neither returns the counters zeroed and `"ran": false`.

use regia_app::prelude::*;
use regia_audio::voice_selection::VoiceSelectionReport;
use serde_json::{Value, json};

use crate::protocol::RpcError;

/// `audio.voice_selection`: voice counts for the latest frame (ADR-16274, ADR-16443).
pub fn voice_selection(world: &mut World, _params: &Value) -> Result<Value, RpcError> {
    let frame = world
        .get_resource::<regia_audio::Audio>()
        .map(|audio| audio.voice_frame_counts())
        .filter(|counts| counts.frame_ready);
    let report = world.get_resource::<VoiceSelectionReport>().copied();
    let ran = frame.is_some() || report.is_some();
    let (candidates, scored, playing, stolen) = if let Some(counts) = frame {
        (counts.candidates, counts.scored, counts.playing, counts.stolen)
    } else if let Some(report) = report {
        (
            report.stats.candidates,
            report.stats.scored,
            report.stats.playing,
            report.stats.stolen,
        )
    } else {
        (0, 0, 0, 0)
    };
    let (active, culled, selection_only_ns, cap, workers) = if let Some(report) = report {
        (
            report.stats.active,
            report.stats.culled,
            report.stats.selection_only_ns,
            report.cap,
            report.workers,
        )
    } else if frame.is_some() {
        (playing, candidates.saturating_sub(playing), 0, 0, 0)
    } else {
        (0, 0, 0, 0, 0)
    };
    Ok(json!({
        "ran": ran,
        "candidates": candidates,
        "scored": scored,
        "playing": playing,
        "stolen": stolen,
        "active": active,
        "culled": culled,
        "selection_only_ns": selection_only_ns,
        "cap": cap,
        "workers": workers,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use regia_audio::voice_selection::{VoiceSelectionReport, VoiceSelectionStats};

    #[test]
    fn voice_selection_is_zero_until_a_pass_is_recorded() {
        let mut world = World::new();
        let value = voice_selection(&mut world, &Value::Null).expect("read");
        assert_eq!(value["ran"], json!(false));
        assert_eq!(value["candidates"], json!(0));
        assert_eq!(value["scored"], json!(0));
        assert_eq!(value["playing"], json!(0));
        assert_eq!(value["stolen"], json!(0));
        assert_eq!(value["active"], json!(0));
        assert_eq!(value["culled"], json!(0));
        assert_eq!(value["selection_only_ns"], json!(0));
        assert_eq!(value["cap"], json!(0));
        assert_eq!(value["workers"], json!(0));
    }

    #[test]
    fn voice_selection_reports_the_recorded_pass() {
        let mut world = World::new();
        world.insert_resource(VoiceSelectionReport {
            stats: VoiceSelectionStats {
                candidates: 500,
                active: 32,
                culled: 468,
                selection_only_ns: 12_345,
                scored: 500,
                playing: 32,
                stolen: 20,
            },
            cap: 32,
            workers: 4,
        });
        let value = voice_selection(&mut world, &json!({})).expect("read");
        assert_eq!(value["ran"], json!(true));
        assert_eq!(value["candidates"], json!(500));
        assert_eq!(value["scored"], json!(500));
        assert_eq!(value["playing"], json!(32));
        assert_eq!(value["stolen"], json!(20));
        assert_eq!(value["active"], json!(32));
        assert_eq!(value["culled"], json!(468));
        assert_eq!(value["selection_only_ns"], json!(12_345));
        assert_eq!(value["cap"], json!(32));
        assert_eq!(value["workers"], json!(4));
    }

    #[test]
    fn voice_selection_prefers_reconciled_frame_counts() {
        let mut world = World::new();
        let mut audio = regia_audio::Audio::new(&regia_audio::AudioSettings {
            headless: true,
            ..regia_audio::AudioSettings::default()
        });
        audio.tick(1.0 / 60.0);
        let counts = audio.voice_frame_counts();
        assert!(counts.frame_ready);
        world.insert_resource(audio);
        world.insert_resource(VoiceSelectionReport {
            stats: VoiceSelectionStats {
                candidates: 500,
                active: 32,
                culled: 468,
                selection_only_ns: 12_345,
                scored: 500,
                playing: 32,
                stolen: 20,
            },
            cap: 32,
            workers: 4,
        });
        let value = voice_selection(&mut world, &json!({})).expect("read");
        assert_eq!(value["ran"], json!(true));
        assert_eq!(value["candidates"], json!(counts.candidates));
        assert_eq!(value["scored"], json!(counts.scored));
        assert_eq!(value["playing"], json!(counts.playing));
        assert_eq!(value["stolen"], json!(counts.stolen));
        assert_eq!(value["active"], json!(32));
        assert_eq!(value["culled"], json!(468));
        assert_eq!(value["cap"], json!(32));
        assert_eq!(value["workers"], json!(4));
        assert_eq!(value["selection_only_ns"], json!(12_345));
    }
}
