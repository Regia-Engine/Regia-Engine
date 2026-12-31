// SPDX-License-Identifier: MPL-2.0
//! SEQ-08 and editor SEQ-07 integration tests: shot section thumbnails, on-demand refresh,
//! per-shot stale tracking, preferences, derived-data atomic PNG caching, sequence/shot file
//! immutability, active-take rendering, missing-camera handling, and editor effect-track agent
//! methods.

use regia_app::prelude::*;
use regia_editor::agent_ext::EditorProject;
use regia_editor::command::UndoStack;
use regia_editor::editor_prefs::{EditorPreferences, PREFS, PrefValue};
use regia_editor::seq_curve_panel::SeqCurvePanel;
use regia_editor::seq_sections;
use regia_editor::seq_timeline::shot_thumbs::{
    SHOT_THUMB_SIZE_PREF, SHOT_THUMBS_PREF, ShotThumbSize, cut_row_height, derived_cache_dir,
};
use regia_editor::seq_timeline::{self, CUT_ROW, SeqTimeline, state_json};
use regia_editor::seq_tracks;
use regia_framework::sequencer::{Channel, CurveExtrap, Ease, ScalarKey, Sequence, SequencePlayer, Track};
use regia_framework::shots::{
    CameraPath, Ease as ShotEase, LookAt, PathInterp, PathKey, SHOT_SEQUENCE_FORMAT_VERSION,
    ScalarKey as ShotScalarKey, Shot, ShotCamera, ShotSequence, ShotTake, Track as ShotTrack,
};
use regia_scene::Transform;
use serde_json::{Value, json};

fn call_method(
    methods: &[(
        regia_agent::schema::MethodSchema,
        regia_editor::viewport_agent::Handler,
    )],
    world: &mut World,
    name: &str,
    params: Value,
) -> Result<Value, regia_agent::protocol::RpcError> {
    let handler = methods
        .iter()
        .find(|(s, _)| s.name == name)
        .unwrap_or_else(|| panic!("method `{name}` not registered"))
        .1;
    handler(world, &params)
}

fn err_code(err: regia_agent::protocol::RpcError) -> String {
    err.data
        .as_ref()
        .and_then(|d| d.get("code"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string()
}

fn two_shots() -> ShotSequence {
    let cam = |x: f32, fov: f32| ShotCamera {
        path: CameraPath {
            interp: PathInterp::Linear,
            keys: vec![PathKey {
                time: 0.0,
                position: [x, 2.0, 6.0],
            }],
            look_at: LookAt::Point([0.0, 0.5, 0.0]),
        },
        fov: ShotTrack(vec![ShotScalarKey {
            time: 0.0,
            value: fov,
            ease: ShotEase::Linear,
        }]),
        roll: ShotTrack::default(),
        dof: None,
        rotation: Vec::new(),
    };
    ShotSequence {
        version: SHOT_SEQUENCE_FORMAT_VERSION,
        name: "two_shots".into(),
        fps: 30.0,
        shots: vec![
            Shot {
                name: "shot_1".into(),
                duration: 2.0,
                camera: cam(-3.0, 45.0),
                fade_in: 0.0,
                fade_out: 0.0,
                fade_color: [0.0; 3],
                takes: vec![ShotTake {
                    name: "alt_wide".into(),
                    duration: None,
                    camera: cam(4.0, 85.0),
                }],
                active_take: None,
            },
            Shot {
                name: "shot_2".into(),
                duration: 2.0,
                camera: cam(3.0, 50.0),
                fade_in: 0.0,
                fade_out: 0.0,
                fade_color: [0.0; 3],
                takes: Vec::new(),
                active_take: None,
            },
        ],
    }
}

fn sequence_with_keys_in_both_shots() -> Sequence {
    Sequence {
        name: "cine_thumbs".into(),
        fps: 30.0,
        tracks: vec![Track {
            name: "intensity".into(),
            target: "lamp".into(),
            property: "light.intensity".into(),
            keys: Channel::Float(vec![
                ScalarKey::new(0.5, 1.0, Ease::Linear),
                ScalarKey::new(3.0, 2.0, Ease::Linear),
            ]),
            enabled: true,
            locked: false,
            folder: None,
            pre_extrap: CurveExtrap::Hold,
            post_extrap: CurveExtrap::Hold,
        }],
        ..Sequence::default()
    }
}

/// SEQ-08: preferences, cut-row sizing, refresh-all, derived-data disk cache, sequence/shot file
/// immutability, selective stale invalidation on shot 2 edit (AC #9), playhead refresh, pinned
/// frame, active take refresh, missing camera handling, and disk-cache hit on reload.
#[test]
fn seq08_shot_thumbnails_refresh_and_stale_tracking() {
    assert!(PREFS.iter().any(|p| p.key == SHOT_THUMBS_PREF));
    assert!(PREFS.iter().any(|p| p.key == SHOT_THUMB_SIZE_PREF));

    // Display size and draw-off toggle shrink/grow the row height.
    assert_eq!(cut_row_height(false, ShotThumbSize::Large, true), CUT_ROW);
    assert_eq!(cut_row_height(true, ShotThumbSize::Medium, false), CUT_ROW);
    assert!(
        ShotThumbSize::Small.row_height() < ShotThumbSize::Medium.row_height()
            && ShotThumbSize::Medium.row_height() < ShotThumbSize::Large.row_height()
    );

    let root = regia_test_utils::unique_temp_dir("seq08_shot_thumbs");
    let seq_file = root.join("assets/cine/intro.seq.ron");
    let shots_file = root.join("assets/cine/intro.shots.ron");
    std::fs::create_dir_all(seq_file.parent().expect("parent")).expect("mkdir");

    let seq = sequence_with_keys_in_both_shots();
    let shots = two_shots();
    let seq_ron_before = seq.to_ron().expect("seq ron");
    let shots_ron_before = shots.to_ron().expect("shots ron");
    std::fs::write(&seq_file, &seq_ron_before).expect("write seq");
    std::fs::write(&shots_file, &shots_ron_before).expect("write shots");

    let mut world = World::new();
    world.insert_resource(EditorProject {
        root: Some(root.clone()),
    });
    world.init_resource::<EditorPreferences>();
    world.init_resource::<UndoStack>();
    world.init_resource::<SeqCurvePanel>();
    world.init_resource::<SeqTimeline>();
    world.spawn(Transform::from_translation(regia_core::math::Vec3::new(
        0.0, 1.0, 0.0,
    )));

    let mut player = SequencePlayer::new(seq);
    player.set_shots(Some(shots));
    let player_entity = world.spawn(player).id();

    let methods = seq_timeline::methods();

    // Before refresh: both shots report thumbnail.status == "none".
    let initial = {
        let panel = world.remove_resource::<SeqCurvePanel>().expect("panel");
        let timeline = world.remove_resource::<SeqTimeline>().expect("timeline");
        let state = state_json(&mut world, &panel, &timeline, None);
        world.insert_resource(panel);
        world.insert_resource(timeline);
        state
    };
    assert_eq!(initial["shot_thumbnails"]["enabled"], json!(true));
    assert_eq!(initial["shot_thumbnails"]["size"], json!("medium"));
    assert_eq!(initial["cuts"]["shots"][0]["thumbnail"]["status"], json!("none"));
    assert_eq!(initial["cuts"]["shots"][1]["thumbnail"]["status"], json!("none"));

    // Acceptance #9: refresh-all renders one thumbnail per shot; files and undo stack stay untouched.
    let refreshed = call_method(
        &methods,
        &mut world,
        "editor.seq_shot_thumbs",
        json!({ "op": "refresh", "all": true }),
    )
    .expect("refresh all");
    assert_eq!(refreshed["renders"], json!(2));
    assert_eq!(refreshed["shots"][0]["thumbnail"]["status"], json!("current"));
    assert_eq!(refreshed["shots"][1]["thumbnail"]["status"], json!("current"));
    assert_eq!(refreshed["shots"][0]["thumbnail"]["cached_on_disk"], json!(true));
    assert_eq!(refreshed["shots"][1]["thumbnail"]["cached_on_disk"], json!(true));
    assert!(refreshed["shots"][0]["thumbnail"]["image_hash"].is_string());
    assert!(refreshed["shots"][1]["thumbnail"]["image_hash"].is_string());
    assert_ne!(
        refreshed["shots"][0]["thumbnail"]["image_hash"], refreshed["shots"][1]["thumbnail"]["image_hash"],
        "distinct camera positions produce distinct thumbnails"
    );

    // Derived-data folder holds the cached PNGs; sequence and shot files are byte-identical.
    let cache_dir = derived_cache_dir(&root);
    let png_count = std::fs::read_dir(&cache_dir)
        .expect("cache dir exists")
        .filter_map(Result::ok)
        .filter(|e| e.path().extension().is_some_and(|ext| ext == "png"))
        .count();
    assert_eq!(png_count, 2, "one cached PNG per shot in derived-data folder");
    assert_eq!(
        std::fs::read_to_string(&seq_file).expect("read seq"),
        seq_ron_before,
        "sequence file must be unchanged by thumbnail refresh"
    );
    assert_eq!(
        std::fs::read_to_string(&shots_file).expect("read shots"),
        shots_ron_before,
        "shots file must be unchanged by thumbnail refresh"
    );
    assert_eq!(
        world.resource::<UndoStack>().undo_depth(),
        0,
        "thumbnail refresh pushes no undo entry"
    );

    // Acceptance #9: editing a key inside shot 2 marks ONLY shot 2 stale (shot 1 stays current).
    {
        let mut p = world.get_mut::<SequencePlayer>(player_entity).expect("player");
        let mut edited = p.sequence().clone();
        if let Channel::Float(ref mut keys) = edited.tracks[0].keys {
            keys[1].value = 9.5; // t = 3.0 s, strictly inside shot 2 (2..4 s)
        }
        p.replace_sequence(edited);
    }
    let after_edit = call_method(
        &methods,
        &mut world,
        "editor.seq_shot_thumbs",
        json!({ "op": "state" }),
    )
    .expect("state after edit");
    assert_eq!(
        after_edit["shots"][0]["thumbnail"]["status"],
        json!("current"),
        "shot 1 must stay current when editing a key inside shot 2"
    );
    assert_eq!(
        after_edit["shots"][1]["thumbnail"]["status"],
        json!("stale"),
        "shot 2 must become stale when editing a key inside shot 2"
    );

    // Refresh shot 2 at playhead: refused when playhead is outside shot 2, succeeds when inside.
    {
        let mut p = world.get_mut::<SequencePlayer>(player_entity).expect("player");
        p.seek(0.5); // inside shot 1, outside shot 2
    }
    let outside_err = call_method(
        &methods,
        &mut world,
        "editor.seq_shot_thumbs",
        json!({ "op": "refresh", "shot": "shot_2", "use_playhead": true }),
    )
    .expect_err("playhead outside shot_2");
    assert_eq!(err_code(outside_err), "seq_thumb_playhead_outside");

    {
        let mut p = world.get_mut::<SequencePlayer>(player_entity).expect("player");
        p.seek(2.5); // 0.5 s into shot 2 => frame 15 at 30 fps
    }
    let at_playhead = call_method(
        &methods,
        &mut world,
        "editor.seq_shot_thumbs",
        json!({ "op": "refresh", "shot": "shot_2", "use_playhead": true }),
    )
    .expect("refresh at playhead");
    assert_eq!(at_playhead["shots"][1]["thumbnail"]["status"], json!("current"));
    assert_eq!(at_playhead["shots"][1]["thumbnail"]["frame"], json!(15));
    assert_eq!(at_playhead["shots"][1]["thumbnail"]["pinned_frame"], json!(15));

    // Pinning and resetting frame.
    let pinned = call_method(
        &methods,
        &mut world,
        "editor.seq_shot_thumbs",
        json!({ "op": "pin_frame", "shot": 0, "frame": 10 }),
    )
    .expect("pin frame");
    assert_eq!(pinned["shots"][0]["thumbnail"]["pinned_frame"], json!(10));
    assert_eq!(pinned["shots"][0]["thumbnail"]["status"], json!("stale"));
    call_method(
        &methods,
        &mut world,
        "editor.seq_shot_thumbs",
        json!({ "op": "pin_frame", "shot": 0, "frame": null }),
    )
    .expect("reset pin");

    // Switching active_take on shot 1 marks shot 1 stale and renders a new image on refresh.
    let hash_before_take = refreshed["shots"][0]["thumbnail"]["image_hash"].clone();
    {
        let mut p = world.get_mut::<SequencePlayer>(player_entity).expect("player");
        let mut s = p.shots().expect("shots").clone();
        s.shots[0].active_take = Some("alt_wide".into());
        p.set_shots(Some(s));
    }
    let stale_take = call_method(
        &methods,
        &mut world,
        "editor.seq_shot_thumbs",
        json!({ "op": "state" }),
    )
    .expect("state after take switch");
    assert_eq!(stale_take["shots"][0]["thumbnail"]["status"], json!("stale"));
    let refreshed_take = call_method(
        &methods,
        &mut world,
        "editor.seq_shot_thumbs",
        json!({ "op": "refresh", "shot": 0 }),
    )
    .expect("refresh after take switch");
    assert_eq!(
        refreshed_take["shots"][0]["thumbnail"]["status"],
        json!("current")
    );
    assert_ne!(
        refreshed_take["shots"][0]["thumbnail"]["image_hash"], hash_before_take,
        "active take camera must produce a different rendered thumbnail"
    );

    // Disk cache hit when memory cache is cleared.
    world.resource_mut::<SeqTimeline>().shot_thumbs = Default::default();
    let from_disk = call_method(
        &methods,
        &mut world,
        "editor.seq_shot_thumbs",
        json!({ "op": "refresh", "shot": 0 }),
    )
    .expect("refresh from disk cache");
    assert_eq!(from_disk["disk_hits"], json!(1));
    assert_eq!(from_disk["renders"], json!(0));
    assert_eq!(from_disk["shots"][0]["thumbnail"]["source"], json!("disk"));

    // Preferences via `editor.seq_shot_thumbs { op: "prefs" }`.
    let prefs_out = call_method(
        &methods,
        &mut world,
        "editor.seq_shot_thumbs",
        json!({ "op": "prefs", "enabled": false, "size": "large" }),
    )
    .expect("set prefs");
    assert_eq!(prefs_out["enabled"], json!(false));
    assert_eq!(prefs_out["size"], json!("large"));
    assert_eq!(prefs_out["row_height"], json!(CUT_ROW));
    assert_eq!(
        world.resource::<EditorPreferences>().get(SHOT_THUMBS_PREF),
        Some(PrefValue::Bool(false))
    );
    assert_eq!(
        world.resource::<EditorPreferences>().get(SHOT_THUMB_SIZE_PREF),
        Some(PrefValue::Text("large".into()))
    );

    // Missing camera leaves thumbnail stale without panicking.
    {
        let mut p = world.get_mut::<SequencePlayer>(player_entity).expect("player");
        let mut s = p.shots().expect("shots").clone();
        s.shots[1].camera.path.keys.clear();
        p.set_shots(Some(s));
    }
    let missing_cam = call_method(
        &methods,
        &mut world,
        "editor.seq_shot_thumbs",
        json!({ "op": "refresh", "shot": 1 }),
    )
    .expect("missing camera handled gracefully");
    assert_eq!(
        missing_cam["shots"][1]["thumbnail"]["camera_missing"],
        json!(true)
    );
    assert_eq!(missing_cam["shots"][1]["thumbnail"]["status"], json!("stale"));
}

/// SEQ-07 editor agent surface: adding an effect track, filtering by `effect`, editing/refusing
/// overlapping sections, setting seed & params, and querying `editor.seq_effect_state` for
/// deterministic scrub results and 600-step cap reporting.
#[test]
fn seq07_editor_effect_track_agent_and_filter() {
    let mut world = World::new();
    world.init_resource::<UndoStack>();
    world.init_resource::<SeqCurvePanel>();
    world.init_resource::<SeqTimeline>();
    world.init_resource::<seq_tracks::SeqAuthoring>();

    let seq = Sequence {
        name: "fx_test".into(),
        fps: 30.0,
        ..Sequence::default()
    };
    world.spawn(SequencePlayer::new(seq));

    let track_methods = seq_tracks::methods();
    let section_methods = seq_sections::methods();
    let timeline_methods = seq_timeline::methods();

    // Add an effect track using built-in showcase effect `sparks`.
    call_method(
        &track_methods,
        &mut world,
        "editor.seq_track_edit",
        json!({
            "op": "add",
            "kind": "effect",
            "name": "fx_sparks",
            "asset": "sparks",
            "time": 0.0,
            "end": 25.0
        }),
    )
    .expect("add effect track");

    // Filter by kind `effect`.
    let filtered = call_method(
        &timeline_methods,
        &mut world,
        "editor.seq_track_filter",
        json!({ "kinds": ["effect"] }),
    )
    .expect("filter by effect");
    assert_eq!(filtered["shown"], json!(1));
    assert_eq!(filtered["tracks"][0]["kind"], json!("effect"));

    // Overlap refusal through `editor.seq_section_edit`.
    let overlap_err = call_method(
        &section_methods,
        &mut world,
        "editor.seq_section_edit",
        json!({
            "track": "fx_sparks",
            "op": "add",
            "section": { "effect": "sparks", "start": 5.0, "end": 10.0 }
        }),
    )
    .expect_err("overlap refused");
    assert_eq!(err_code(overlap_err), "seq_section_overlap");

    // Pin explicit seed.
    call_method(
        &section_methods,
        &mut world,
        "editor.seq_section_edit",
        json!({ "track": "fx_sparks", "op": "effect_seed", "index": 0, "seed": 4242 }),
    )
    .expect("pin seed");

    // Deterministic scrub via `editor.seq_effect_state`: t=0 -> 1.5, t=3.0 -> 1.5, t=1.49 -> 1.5.
    call_method(
        &timeline_methods,
        &mut world,
        "editor.seq_effect_state",
        json!({ "time": 0.0 }),
    )
    .expect("eval 0");
    let a = call_method(
        &timeline_methods,
        &mut world,
        "editor.seq_effect_state",
        json!({ "time": 1.5 }),
    )
    .expect("eval 1.5 from 0");
    call_method(
        &timeline_methods,
        &mut world,
        "editor.seq_effect_state",
        json!({ "time": 3.0 }),
    )
    .expect("eval 3.0");
    let b = call_method(
        &timeline_methods,
        &mut world,
        "editor.seq_effect_state",
        json!({ "time": 1.5 }),
    )
    .expect("eval 1.5 from 3.0");
    call_method(
        &timeline_methods,
        &mut world,
        "editor.seq_effect_state",
        json!({ "time": 1.49 }),
    )
    .expect("eval 1.49");
    let c = call_method(
        &timeline_methods,
        &mut world,
        "editor.seq_effect_state",
        json!({ "time": 1.5 }),
    )
    .expect("eval 1.5 from 1.49");

    assert_eq!(a["effects"][0]["seed"], json!(4242));
    assert!(a["effects"][0]["live_particles"].as_u64().unwrap_or(0) > 0);
    assert_eq!(
        a["effects"][0]["live_particles"],
        b["effects"][0]["live_particles"]
    );
    assert_eq!(
        a["effects"][0]["live_particles"],
        c["effects"][0]["live_particles"]
    );
    assert_eq!(a["effects"][0]["state_hash"], b["effects"][0]["state_hash"]);
    assert_eq!(a["effects"][0]["state_hash"], c["effects"][0]["state_hash"]);

    // 600-step cap interactively at t=24.0 (720 steps) vs uncapped.
    let capped = call_method(
        &timeline_methods,
        &mut world,
        "editor.seq_effect_state",
        json!({ "time": 24.0, "uncapped": false }),
    )
    .expect("eval 24 capped");
    assert_eq!(capped["effects"][0]["capped"], json!(true));
    let uncapped = call_method(
        &timeline_methods,
        &mut world,
        "editor.seq_effect_state",
        json!({ "time": 24.0, "uncapped": true }),
    )
    .expect("eval 24 uncapped");
    assert_eq!(uncapped["effects"][0]["capped"], json!(false));
}
