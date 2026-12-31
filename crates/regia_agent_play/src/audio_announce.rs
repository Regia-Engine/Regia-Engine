// SPDX-License-Identifier: MPL-2.0
//! `audio.announce`: play one announcer line, or the variation the simulation already chose
//! (book `agents/audio-announcer.md`, ADR-8010).

use regia_audio::{AnnounceOutcome, Audio};
use regia_ecs::prelude::*;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::protocol::{INVALID_PARAMS, NOT_FOUND, RpcError, UNSUPPORTED};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Params {
    bank: String,
    #[serde(default)]
    line_id: Option<u32>,
    #[serde(default)]
    cooldown_ms: Option<u32>,
    #[serde(default)]
    minimum_gap_ms: Option<u32>,
}

fn bad_params(detail: impl std::fmt::Display) -> RpcError {
    RpcError::new(
        INVALID_PARAMS,
        "audio_announce_bad_params",
        format!("bad `audio.announce` parameters: {detail}"),
        "pass { bank, line_id?, cooldown_ms?, minimum_gap_ms? }; bank is a string; indices and pacing are unsigned 32-bit integers",
    )
}

fn outcome_name(outcome: AnnounceOutcome) -> &'static str {
    match outcome {
        AnnounceOutcome::Started => "started",
        AnnounceOutcome::Preempted => "preempted",
        AnnounceOutcome::Queued => "queued",
        AnnounceOutcome::Rejected => "rejected",
    }
}

fn snapshot(audio: &Audio, bank: &str, requested: Option<u32>, outcome: AnnounceOutcome) -> Value {
    let playing = audio.announcer_line();
    let pacing = audio.announcer_pacing(bank);
    json!({
        "outcome": outcome_name(outcome),
        "bank": bank,
        "line_id": requested,
        "queued": audio.announcer_queued(),
        "cooldown_ms": u64::try_from(pacing.0.as_millis()).unwrap_or(u64::MAX),
        "minimum_gap_ms": u64::try_from(pacing.1.as_millis()).unwrap_or(u64::MAX),
        "gap_remaining_ms": pacing.2 * 1000.0,
        "playing_bank": playing.map(|(id, _)| id),
        "playing_line_id": playing.map(|(_, index)| index),
    })
}

/// `audio.announce { bank, line_id? }`.
///
/// # Errors
///
/// `audio_announce_bad_params` when `bank` is missing or a value has the wrong type.
/// `audio_announce_no_audio` when the app has no `Audio`.
/// `audio_announce_unknown_bank` when `bank` is not registered.
/// `audio_announce_bad_line` when `line_id` is outside that bank.
#[doc(hidden)]
pub fn announce(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let params: Params = match params {
        Value::Object(_) => serde_json::from_value(params.clone()).map_err(bad_params)?,
        _ => return Err(bad_params("expected an object")),
    };
    let Some(mut audio) = world.get_resource_mut::<Audio>() else {
        return Err(RpcError::new(
            UNSUPPORTED,
            "audio_announce_no_audio",
            "no audio in this app",
            "add regia_audio::AudioPlugin so audio.announce has a mixer",
        ));
    };
    let Some(len) = audio.announcer_bank_len(&params.bank) else {
        return Err(RpcError::new(
            NOT_FOUND,
            "audio_announce_unknown_bank",
            format!("no announcer bank `{}`", params.bank),
            "register the bank with Audio::register_announcer_bank before announcing it",
        ));
    };
    if let Some(line_id) = params.line_id {
        let in_bank = usize::try_from(line_id).is_ok_and(|index| index < len);
        if !in_bank {
            return Err(RpcError::new(
                INVALID_PARAMS,
                "audio_announce_bad_line",
                format!(
                    "line_id {line_id} is outside bank `{}` ({len} lines)",
                    params.bank
                ),
                "line_id is a zero-based index into the bank; omit it to let rotation pick",
            ));
        }
    }
    if let Some(ms) = params.cooldown_ms {
        audio.set_announcer_line_cooldown(&params.bank, std::time::Duration::from_millis(u64::from(ms)));
    }
    if let Some(ms) = params.minimum_gap_ms {
        audio.set_announcer_minimum_gap(std::time::Duration::from_millis(u64::from(ms)));
    }
    let outcome = match params.line_id {
        Some(line_id) => audio.announce_line(&params.bank, line_id),
        None => audio.announce(&params.bank),
    };
    Ok(snapshot(&audio, &params.bank, params.line_id, outcome))
}

#[cfg(test)]
mod tests {
    use super::*;
    use regia_audio::{AnnouncePriority, AnnouncerBank, SoundAsset, SoundClip};

    fn headless() -> Audio {
        Audio::new(&regia_audio::AudioSettings {
            headless: true,
            ..Default::default()
        })
    }

    fn clip() -> SoundAsset {
        SoundAsset::from_clip(&SoundClip::new(vec![0.2; 4_800], 48_000).expect("clip"))
    }

    fn world_with_bank() -> World {
        let mut audio = headless();
        audio.register_announcer_bank(
            "callout",
            AnnouncerBank::new(vec![clip(), clip(), clip()], AnnouncePriority::High),
        );
        audio.register_announcer_bank("aside", AnnouncerBank::new(vec![clip()], AnnouncePriority::Low));
        let mut world = World::new();
        world.insert_resource(audio);
        world
    }

    #[test]
    fn host_duration_readback_saturates_instead_of_panicking() {
        let mut world = World::new();
        let mut audio = headless();
        audio.register_announcer_bank(
            "callout",
            AnnouncerBank::new(vec![clip()], AnnouncePriority::Normal),
        );
        audio.set_announcer_minimum_gap(std::time::Duration::MAX);
        audio.set_announcer_line_cooldown("callout", std::time::Duration::MAX);
        world.insert_resource(audio);
        let result = announce(&mut world, &json!({"bank":"callout"})).expect("announce");
        assert_eq!(result["minimum_gap_ms"], json!(u64::MAX));
        assert_eq!(result["cooldown_ms"], json!(u64::MAX));
    }

    #[test]
    fn pacing_parameters_are_applied_and_reported() {
        let mut world = World::new();
        let mut audio = headless();
        audio.register_announcer_bank(
            "callout",
            AnnouncerBank::new(vec![clip()], AnnouncePriority::Normal),
        );
        world.insert_resource(audio);
        let result = announce(
            &mut world,
            &json!({"bank":"callout", "cooldown_ms":2500, "minimum_gap_ms":300}),
        )
        .expect("announce");
        assert_eq!(result["cooldown_ms"], 2500);
        assert_eq!(result["minimum_gap_ms"], 300);
        assert_eq!(
            announce(&mut world, &json!({"bank":"callout"})).expect("duplicate")["outcome"],
            "rejected"
        );
    }

    #[test]
    fn empty_params_are_rejected_and_do_not_panic() {
        let mut world = World::new();
        world.insert_resource(headless());
        for bad in [
            json!({}),
            json!({ "bank": 1 }),
            json!({ "bank": "callout", "line_id": -1 }),
            json!({ "bank": "callout", "line_id": 1.5 }),
            json!({ "bank": "callout", "other": true }),
            json!(null),
        ] {
            let err = announce(&mut world, &bad).expect_err("bad params");
            assert_eq!(
                err.data.expect("data")["code"],
                json!("audio_announce_bad_params")
            );
        }
    }

    #[test]
    fn missing_audio_unknown_bank_and_a_bad_index_are_distinct() {
        let mut world = World::new();
        let err = announce(&mut world, &json!({ "bank": "callout", "line_id": 0 })).expect_err("no audio");
        assert_eq!(err.data.expect("data")["code"], json!("audio_announce_no_audio"));

        let mut world = world_with_bank();
        let err = announce(&mut world, &json!({ "bank": "nope" })).expect_err("unknown");
        assert_eq!(
            err.data.expect("data")["code"],
            json!("audio_announce_unknown_bank")
        );

        let err = announce(&mut world, &json!({ "bank": "callout", "line_id": 3 })).expect_err("range");
        assert_eq!(err.data.expect("data")["code"], json!("audio_announce_bad_line"));
        assert!(world.resource::<Audio>().announcer_line().is_none());
    }

    #[test]
    fn a_named_index_starts_and_a_busy_line_is_a_result() {
        let mut world = world_with_bank();
        let out = announce(&mut world, &json!({ "bank": "callout", "line_id": 1 })).expect("play");
        assert_eq!(out["outcome"], json!("started"));
        assert_eq!(out["line_id"], json!(1));
        assert_eq!(out["playing_bank"], json!("callout"));
        assert_eq!(out["playing_line_id"], json!(1));
        assert_eq!(world.resource::<Audio>().announcer_line(), Some(("callout", 1)));

        let busy = announce(&mut world, &json!({ "bank": "callout", "line_id": 0 })).expect("busy");
        assert_eq!(busy["outcome"], json!("rejected"));
        assert_eq!(busy["playing_line_id"], json!(1));

        let queued = announce(&mut world, &json!({ "bank": "aside", "line_id": 0 })).expect("queue");
        assert_eq!(queued["outcome"], json!("queued"));
        assert_eq!(queued["queued"], json!("aside"));
        assert_eq!(world.resource::<Audio>().announcer_line(), Some(("callout", 1)));
    }

    #[test]
    fn omitting_the_index_still_rotates() {
        let mut world = world_with_bank();
        let out = announce(&mut world, &json!({ "bank": "callout" })).expect("rotate");
        assert_eq!(out["outcome"], json!("started"));
        assert!(out["line_id"].is_null());
        let playing = out["playing_line_id"].as_u64().expect("a pick");
        assert!(playing < 3, "{playing}");
    }
}
