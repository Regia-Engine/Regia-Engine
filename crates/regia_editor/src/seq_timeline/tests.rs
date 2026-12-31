// SPDX-License-Identifier: MPL-2.0
//! The acceptance of the sequencer timeline (ADR-7322): batch key edits across tracks through the
//! agent handlers and the pointer, one undo entry per gesture, paste into a second sequence,
//! markers through save, reload and CSV, a cut from a camera, the transport, and a 200-track
//! timeline drawn headless within a measured bound.

use regia_framework::sequencer::edit::timeline::still_shot;
use regia_framework::sequencer::{Ease, ScalarKey, Track, Vec3Key};

use super::*;
use crate::agent_ext::EditorProject;
use crate::command::undo_world;

fn code(e: RpcError) -> String {
    e.data
        .and_then(|d| d["code"].as_str().map(str::to_owned))
        .unwrap_or_default()
}

fn float_track(name: &str, keys: &[(f32, f32)]) -> Track {
    Track {
        name: name.into(),
        target: "ui".into(),
        property: name.into(),
        keys: Channel::Float(
            keys.iter()
                .map(|&(t, v)| ScalarKey::new(t, v, Ease::Bezier))
                .collect(),
        ),
        enabled: true,
        locked: false,
        folder: None,
        pre_extrap: Default::default(),
        post_extrap: Default::default(),
    }
}

fn vec3_track(name: &str, keys: &[(f32, [f32; 3])]) -> Track {
    Track {
        name: name.into(),
        target: "cube".into(),
        property: "transform.position".into(),
        keys: Channel::Vec3(
            keys.iter()
                .map(|&(t, v)| Vec3Key::new(t, v, Ease::Bezier))
                .collect(),
        ),
        enabled: true,
        locked: false,
        folder: None,
        pre_extrap: Default::default(),
        post_extrap: Default::default(),
    }
}

fn three_tracks() -> Sequence {
    Sequence {
        name: "shots".into(),
        fps: 30.0,
        tracks: vec![
            float_track("a", &[(0.0, 0.0), (1.0, 2.0), (2.0, 1.0)]),
            vec3_track(
                "b",
                &[(0.0, [0.0; 3]), (1.5, [1.0, 2.0, 3.0]), (3.0, [0.0, 4.0, 0.0])],
            ),
            float_track("c", &[(0.5, 1.0), (2.5, 3.0)]),
        ],
        ..Sequence::default()
    }
}

fn world_with(sequence: Sequence) -> (World, Entity) {
    let mut world = World::new();
    world.init_resource::<UndoStack>();
    let player = world.spawn(SequencePlayer::new(sequence)).id();
    (world, player)
}

fn sequence(world: &World, player: Entity) -> Sequence {
    world
        .get::<SequencePlayer>(player)
        .expect("player")
        .sequence()
        .clone()
}

fn depth(world: &World) -> usize {
    world.resource::<UndoStack>().undo_depth()
}

/// Acceptance: keys box-selected on three tracks move +0.5 s; every selected key moves +0.5 s,
/// the sampler agrees, and the move is one undo entry.
#[test]
fn box_selected_keys_on_three_tracks_move_half_a_second_as_one_undo_entry() {
    let (mut world, player) = world_with(three_tracks());
    let before = sequence(&world, player);
    let picked = seq_keys(
        &mut world,
        &json!({ "op": "select", "range": [0.4, 2.6], "tracks": [0, 1, 2] }),
    )
    .expect("box");
    let selection = picked["selection"].as_array().expect("list").clone();
    assert_eq!(selection.len(), 5, "1 s, 2 s of a; 1.5 s of b; 0.5 s, 2.5 s of c");
    let moved = seq_keys(&mut world, &json!({ "op": "move", "delta": 0.5 })).expect("move");
    let after = sequence(&world, player);
    for (old, new) in selection.iter().zip(moved["selection"].as_array().expect("list")) {
        let (t0, t1) = (old["time"].as_f64().expect("t"), new["time"].as_f64().expect("t"));
        assert_eq!(t1, t0 + 0.5, "{old} -> {new}");
    }
    // The sampler agrees: on c (both keys moved) the whole curve shifted.
    for step in 0..=12 {
        let t = 0.5 + step as f32 * 0.25;
        assert_eq!(
            after.tracks[2].keys.sample_component(t + 0.5, 0),
            before.tracks[2].keys.sample_component(t, 0),
            "c at {t}"
        );
    }
    assert_eq!(
        after.tracks[1].keys.sample(2.0),
        before.tracks[1].keys.sample(1.5),
        "b's moved key"
    );
    assert_eq!(depth(&world), 1, "one undo entry");
    assert!(undo_world(&mut world));
    assert_eq!(sequence(&world, player), before, "undo puts every key back");
}

/// Acceptance: scale x2 about the playhead (one undo entry); a refused scale changes nothing.
#[test]
fn keys_scale_twice_about_the_playhead() {
    let (mut world, player) = world_with(three_tracks());
    seq_transport(&mut world, &json!({ "op": "seek", "time": 1.0 })).expect("seek");
    let before = sequence(&world, player);
    seq_keys(&mut world, &json!({ "op": "select", "keys": [{ "track": "a", "index": 1 }, { "track": "a", "index": 2 }, { "track": 2, "index": 1 }] }))
        .expect("select");
    let scaled = seq_keys(&mut world, &json!({ "op": "scale", "factor": 2.0 })).expect("scale");
    let times: Vec<f64> = scaled["selection"]
        .as_array()
        .expect("list")
        .iter()
        .map(|k| k["time"].as_f64().expect("t"))
        .collect();
    assert_eq!(times, vec![1.0, 3.0, 4.0], "1 + (t - 1) * 2 for 1, 2 and 2.5");
    assert_eq!(depth(&world), 1);
    // The key at 0.5 s would go to 0 s and the one at 0 s to -1 s: refused, nothing changed.
    let keep = sequence(&world, player);
    let err = seq_keys(
        &mut world,
        &json!({ "op": "scale", "factor": 2.0, "keys": [{ "track": 0, "index": 0 }] }),
    )
    .expect_err("negative");
    assert_eq!(code(err), "seq_keys_out_of_range");
    assert_eq!(sequence(&world, player), keep);
    assert_eq!(depth(&world), 1, "a refused edit is no undo entry");
    assert!(undo_world(&mut world));
    assert_eq!(sequence(&world, player), before);
}

/// Acceptance: copied keys paste at the playhead of a second sequence.
#[test]
fn copied_keys_paste_into_a_second_sequence() {
    let (mut world, first) = world_with(three_tracks());
    let second = world
        .spawn(SequencePlayer::new(Sequence {
            tracks: vec![float_track("a", &[(0.0, 9.0)])],
            ..Sequence::default()
        }))
        .id();
    let copied = seq_keys(
        &mut world,
        &json!({
            "op": "copy",
            "player": first.to_bits(),
            "keys": [{ "track": 0, "index": 1 }, { "track": 0, "index": 2 }],
        }),
    )
    .expect("copy");
    assert_eq!(copied["clipboard"], json!(2));
    seq_transport(
        &mut world,
        &json!({ "op": "seek", "time": 0.0, "player": second.to_bits() }),
    )
    .expect("seek");
    let pasted = seq_keys(
        &mut world,
        &json!({ "op": "paste", "time": 3.0, "player": second.to_bits() }),
    );
    let pasted = pasted.expect("paste");
    assert_eq!(pasted["selection"].as_array().map(Vec::len), Some(2));
    let keys = key_times(&sequence(&world, second), 0);
    assert_eq!(keys, Some(vec![0.0, 3.0, 4.0]));
    assert_eq!(
        sequence(&world, second).tracks[0].keys.sample_component(3.0, 0),
        Some(2.0)
    );
    assert_eq!(sequence(&world, first), three_tracks(), "the source is unchanged");
    assert!(undo_world(&mut world));
    assert_eq!(key_times(&sequence(&world, second), 0), Some(vec![0.0]));
    // Pasting into a player without a matching track is refused with a code.
    let third = world
        .spawn(SequencePlayer::new(Sequence {
            tracks: vec![float_track("zzz", &[(0.0, 0.0)])],
            ..Sequence::default()
        }))
        .id();
    let err =
        seq_keys(&mut world, &json!({ "op": "paste", "player": third.to_bits() })).expect_err("no track");
    assert_eq!(code(err), "seq_keys_no_track");
}

/// Acceptance: marker add, move, rename, payload and delete round-trip through save and reload;
/// a CSV export then import is byte-equal; each edit is one undo entry.
#[test]
fn markers_round_trip_through_save_reload_and_csv() {
    let root = regia_test_utils::unique_temp_dir("seq_timeline_markers");
    std::fs::create_dir_all(root.join("cine")).expect("project dir");
    let (mut world, _) = world_with(three_tracks());
    world.insert_resource(EditorProject {
        root: Some(root.clone()),
    });
    seq_transport(&mut world, &json!({ "op": "seek", "time": 0.5 })).expect("seek");
    let added = seq_marker_edit(&mut world, &json!({ "op": "add" })).expect("add");
    assert_eq!(
        added["markers"][0],
        json!({ "name": "marker1", "time": 0.5, "payload": "" })
    );
    seq_marker_edit(&mut world, &json!({ "op": "add", "name": "gone", "time": 2.0 })).expect("add");
    seq_marker_edit(
        &mut world,
        &json!({ "op": "move", "marker": "marker1", "time": 1.25 }),
    )
    .expect("move");
    seq_marker_edit(
        &mut world,
        &json!({ "op": "rename", "marker": 0, "name": "door" }),
    )
    .expect("rename");
    seq_marker_edit(
        &mut world,
        &json!({ "op": "payload", "marker": "door", "payload": "play, \"creak\"" }),
    )
    .expect("payload");
    seq_marker_edit(&mut world, &json!({ "op": "delete", "marker": "gone" })).expect("delete");
    assert_eq!(depth(&world), 6, "one undo entry per edit");
    let err = seq_marker_edit(
        &mut world,
        &json!({ "op": "move", "marker": "door", "time": -1.0 }),
    )
    .expect_err("neg");
    assert_eq!(code(err), "seq_marker_invalid");
    let err = seq_marker_edit(
        &mut world,
        &json!({ "op": "rename", "marker": "nope", "name": "x" }),
    )
    .expect_err("nope");
    assert_eq!(code(err), "seq_marker_bad_index");
    // Save, reopen: the markers are what was edited.
    let call = |world: &mut World, name: &str, params: Value| {
        crate::seq_curve_panel::methods()
            .into_iter()
            .find(|(m, _)| m.name == name)
            .map(|(_, h)| h)
            .expect("method")(world, &params)
    };
    call(
        &mut world,
        "editor.seq_curve_save",
        json!({ "path": "cine/a.seq.ron" }),
    )
    .expect("save");
    let opened = call(
        &mut world,
        "editor.seq_curve_open",
        json!({ "path": "cine/a.seq.ron" }),
    )
    .expect("open");
    let reopened = opened["player"]
        .as_u64()
        .and_then(Entity::try_from_bits)
        .expect("player");
    let markers = sequence(&world, reopened).markers;
    assert_eq!(
        markers,
        vec![Marker {
            name: "door".into(),
            time: 1.25,
            payload: "play, \"creak\"".into(),
        }]
    );
    // Export to a file, import it into the reopened player, export again: byte-equal.
    let exported = seq_marker_edit(
        &mut world,
        &json!({ "op": "export_csv", "path": "cine/markers.csv" }),
    )
    .expect("export");
    let csv = exported["csv"].as_str().expect("text").to_string();
    assert_eq!(
        std::fs::read_to_string(root.join("cine/markers.csv")).ok(),
        Some(csv.clone())
    );
    seq_marker_edit(&mut world, &json!({ "op": "delete", "marker": "door" })).expect("delete");
    seq_marker_edit(
        &mut world,
        &json!({ "op": "import_csv", "path": "cine/markers.csv" }),
    )
    .expect("import");
    let again = seq_marker_edit(&mut world, &json!({ "op": "export_csv" })).expect("export");
    assert_eq!(again["csv"].as_str(), Some(csv.as_str()), "byte-equal");
    let err =
        seq_marker_edit(&mut world, &json!({ "op": "import_csv", "path": "../x.csv" })).expect_err("path");
    assert_eq!(code(err), "seq_marker_bad_path");
    let _ = std::fs::remove_dir_all(&root);
}

/// A cut at the playhead from a camera, on a player without a shot list, then on its own list;
/// one undo entry each.
#[test]
fn a_cut_from_the_camera_goes_into_the_players_shot_list() {
    let (mut world, player) = world_with(three_tracks());
    let camera = world
        .spawn((
            Transform::from_translation(regia_core::math::Vec3::new(4.0, 2.0, 0.0)),
            Camera::default(),
        ))
        .id();
    seq_transport(&mut world, &json!({ "op": "seek", "time": 1.0 })).expect("seek");
    let made = seq_cut_edit(&mut world, &json!({ "op": "add", "camera": camera.to_bits() })).expect("add");
    assert_eq!(made["cuts"]["host"], json!("player"));
    assert_eq!(made["cuts"]["cuts"], json!([1.0]));
    let shots = world
        .get::<SequencePlayer>(player)
        .and_then(|p| p.shots().cloned())
        .expect("a list");
    assert_eq!(shots.duration(), 3.0, "as long as the sequence");
    assert_eq!(shots.sample(1.0).map(|s| s.eye.to_array()), Some([4.0, 2.0, 0.0]));
    // The active camera (no `camera`, nothing selected) cuts again at 2 s; fade the new shot.
    seq_cut_edit(&mut world, &json!({ "op": "add", "time": 2.0 })).expect("add");
    let faded = seq_cut_edit(&mut world, &json!({ "op": "fade", "shot": 2, "fade_out": 0.5 })).expect("fade");
    assert_eq!(faded["cuts"]["shots"][2]["fade_out"], json!(0.5));
    let moved = seq_cut_edit(&mut world, &json!({ "op": "move", "cut": 0, "time": 0.5 })).expect("move");
    assert_eq!(moved["cuts"]["cuts"], json!([0.5, 2.0]));
    let err = seq_cut_edit(&mut world, &json!({ "op": "move", "cut": 0, "time": 2.5 })).expect_err("past");
    assert_eq!(code(err), "seq_cut_out_of_range");
    assert_eq!(depth(&world), 4);
    for _ in 0..4 {
        assert!(undo_world(&mut world));
    }
    assert!(
        world
            .get::<SequencePlayer>(player)
            .is_some_and(|p| p.shots().is_none()),
        "undo removes the list it made"
    );
}

#[test]
fn the_transport_plays_loops_its_range_steps_frames_and_shows_timecode() {
    let (mut world, player) = world_with(three_tracks());
    let time = |world: &World| world.get::<SequencePlayer>(player).expect("p").time();
    seq_transport(&mut world, &json!({ "op": "play" })).expect("play");
    seq_transport(&mut world, &json!({ "op": "tick", "dt": 0.5 })).expect("tick");
    assert_eq!(time(&world), 0.5);
    seq_transport(&mut world, &json!({ "op": "range", "in": 1.0, "out": 2.0 })).expect("range");
    seq_transport(&mut world, &json!({ "op": "loop", "on": true })).expect("loop");
    seq_transport(&mut world, &json!({ "op": "seek", "time": 1.75 })).expect("seek");
    seq_transport(&mut world, &json!({ "op": "tick", "dt": 0.5 })).expect("tick");
    assert_eq!(time(&world), 1.25, "wrapped inside the range");
    seq_transport(&mut world, &json!({ "op": "reverse" })).expect("reverse");
    seq_transport(&mut world, &json!({ "op": "tick", "dt": 0.5 })).expect("tick");
    assert_eq!(
        time(&world),
        1.75,
        "reverse wraps from the in point to the out point"
    );
    seq_transport(&mut world, &json!({ "op": "loop", "on": false })).expect("loop off");
    seq_transport(&mut world, &json!({ "op": "play" })).expect("play");
    let out = seq_transport(&mut world, &json!({ "op": "tick", "dt": 1.0 })).expect("tick");
    assert_eq!(out["time"], json!(2.0), "stops at the out point");
    assert_eq!(out["transport"]["playing"], json!(false));
    let step = seq_transport(&mut world, &json!({ "op": "step", "frames": -3 })).expect("step");
    assert_eq!(step["frame"], json!(57), "three frames back at 30 fps");
    assert_eq!(step["timecode"], json!("00:00:01:27"));
    seq_transport(&mut world, &json!({ "op": "display", "mode": "frames" })).expect("display");
    let home = seq_transport(&mut world, &json!({ "op": "home" })).expect("home");
    assert_eq!(home["time"], json!(1.0), "the range's start");
    let err = seq_transport(&mut world, &json!({ "op": "range", "in": 2.0, "out": 1.0 })).expect_err("bad");
    assert_eq!(code(err), "seq_transport_bad_range");
    seq_transport(&mut world, &json!({ "op": "range" })).expect("clear");
    let end = seq_transport(&mut world, &json!({ "op": "end" })).expect("end");
    assert_eq!(end["time"], json!(3.0), "the sequence's end without a range");
    let snap = seq_transport(&mut world, &json!({ "op": "snap", "on": false })).expect("snap");
    assert_eq!(snap["op"], json!("snap"));
    seq_transport(&mut world, &json!({ "op": "follow", "on": false })).expect("follow");
    assert!(!world.resource::<SeqTimeline>().snap);
    assert!(!world.resource::<SeqTimeline>().transport.follow);
    assert_eq!(depth(&world), 0, "the transport is never an undo entry");
    let state = seq_timeline_state(&mut world, &json!({})).expect("state");
    assert_eq!(state["rows"].as_array().map(Vec::len), Some(3));
    assert_eq!(state["transport"]["display"], json!("frames"));
    assert_eq!(
        state["transport"]["range"],
        json!(null),
        "the range is panel state only"
    );
    assert!(!sequence(&world, player).to_ron().expect("ron").contains("range"));
}

fn frame(
    ctx: &egui::Context,
    world: &mut World,
    events: Vec<egui::Event>,
    modifiers: egui::Modifiers,
) -> usize {
    let raw = egui::RawInput {
        screen_rect: Some(egui::Rect::from_min_size(
            egui::Pos2::ZERO,
            egui::vec2(1000.0, 700.0),
        )),
        events: std::iter::once(egui::Event::ModifiersChanged(modifiers))
            .chain(events)
            .collect(),
        ..Default::default()
    };
    let mut output = ctx.run_ui(raw, |ui| {
        egui::CentralPanel::default().show(ui, |ui| seq_timeline_panel(ui, world));
    });
    output.textures_delta.clear();
    output.shapes.len()
}

fn key_point(world: &World, key: KeyRef) -> egui::Pos2 {
    mark_point(world, MarkRef::Key(key))
}

fn mark_point(world: &World, mark: MarkRef) -> egui::Pos2 {
    world
        .resource::<SeqTimeline>()
        .key_points
        .iter()
        .find(|(m, _)| *m == mark)
        .map(|(_, p)| *p)
        .expect("the mark is drawn")
}

/// Shift-clicks build a selection on two rows, a pointer drag of a key moves the selection by
/// whole frames as one undo entry, and a box drag selects across rows.
#[test]
fn pointer_clicks_drags_and_a_box_select_and_move_keys_as_one_undo_entry() {
    let (mut world, player) = world_with(three_tracks());
    let ctx = egui::Context::default();
    let none = egui::Modifiers::NONE;
    frame(&ctx, &mut world, vec![], none);
    frame(&ctx, &mut world, vec![], none);
    let a1 = KeyRef { track: 0, index: 1 };
    let c1 = KeyRef { track: 2, index: 1 };
    let start = key_point(&world, a1);
    let press = |pos: egui::Pos2, pressed: bool, modifiers: egui::Modifiers| egui::Event::PointerButton {
        pos,
        button: egui::PointerButton::Primary,
        pressed,
        modifiers,
    };
    // Shift-click a1 and c1 into the selection.
    for key in [a1, c1] {
        let p = key_point(&world, key);
        let shift = egui::Modifiers::SHIFT;
        frame(
            &ctx,
            &mut world,
            vec![egui::Event::PointerMoved(p), press(p, true, shift)],
            shift,
        );
        frame(&ctx, &mut world, vec![press(p, false, shift)], shift);
    }
    assert_eq!(
        world.resource::<SeqTimeline>().selection,
        vec![MarkRef::Key(a1), MarkRef::Key(c1)]
    );
    // Drag a1 right by 50.7 points: 0.507 s at 100 points a second, snapped to 0.5 s (15 frames).
    let to = start + egui::vec2(50.7, 0.0);
    frame(
        &ctx,
        &mut world,
        vec![egui::Event::PointerMoved(start), press(start, true, none)],
        none,
    );
    for x in [10.0, 30.0, 50.7] {
        frame(
            &ctx,
            &mut world,
            vec![egui::Event::PointerMoved(start + egui::vec2(x, 0.0))],
            none,
        );
    }
    frame(&ctx, &mut world, vec![press(to, false, none)], none);
    let moved = sequence(&world, player);
    assert_eq!(key_times(&moved, 0), Some(vec![0.0, 1.5, 2.0]));
    assert_eq!(key_times(&moved, 2), Some(vec![0.5, 3.0]));
    assert_eq!(depth(&world), 1, "the whole drag is one undo entry");
    assert!(undo_world(&mut world));
    assert_eq!(sequence(&world, player), three_tracks());
    // A box drag from empty space selects every key it covers.
    frame(&ctx, &mut world, vec![], none);
    let a2 = key_point(&world, KeyRef { track: 0, index: 2 });
    let c0 = key_point(&world, KeyRef { track: 2, index: 0 });
    let from = egui::pos2(c0.x - 8.0, a2.y - 6.0);
    let corner = egui::pos2(a2.x + 8.0, c0.y + 6.0);
    frame(
        &ctx,
        &mut world,
        vec![egui::Event::PointerMoved(from), press(from, true, none)],
        none,
    );
    frame(&ctx, &mut world, vec![egui::Event::PointerMoved(corner)], none);
    frame(&ctx, &mut world, vec![press(corner, false, none)], none);
    let picked = world.resource::<SeqTimeline>().selection.clone();
    assert_eq!(
        picked,
        vec![
            MarkRef::Key(KeyRef { track: 0, index: 1 }),
            MarkRef::Key(KeyRef { track: 0, index: 2 }),
            MarkRef::Key(KeyRef { track: 1, index: 1 }),
            MarkRef::Key(KeyRef { track: 2, index: 0 }),
        ],
        "keys from 0.5 s to 2 s on the three rows"
    );
}

/// Acceptance: a 200-track timeline draws headless with a bounded amount of work: only the rows
/// in view are laid out and painted, so the shape count does not grow with the track count.
#[test]
fn a_200_track_timeline_draws_only_the_rows_in_view() {
    let many = |n: usize| Sequence {
        fps: 30.0,
        tracks: (0..n)
            .map(|i| {
                let keys: Vec<(f32, f32)> = (0..20).map(|k| (k as f32 * 0.25, (i + k) as f32)).collect();
                float_track(&format!("t{i:03}"), &keys)
            })
            .collect(),
        ..Sequence::default()
    };
    let ctx = egui::Context::default();
    let measure = |n: usize| {
        let (mut world, _) = world_with(many(n));
        frame(&ctx, &mut world, vec![], egui::Modifiers::NONE);
        let shapes = frame(&ctx, &mut world, vec![], egui::Modifiers::NONE);
        (world.resource::<SeqTimeline>().rows_drawn, shapes)
    };
    // 60 tracks already overflow the view; 200 must cost the same.
    let (rows_60, shapes_60) = measure(60);
    let (rows_200, shapes_200) = measure(200);
    eprintln!(
        "seq_timeline draw: 60 tracks -> {rows_60} rows, {shapes_60} shapes; 200 tracks -> {rows_200} rows, {shapes_200} shapes"
    );
    assert!(rows_60 < 60, "60 tracks overflow the view ({rows_60} rows drawn)");
    assert_eq!(
        rows_200, rows_60,
        "virtualized: the rows drawn are what fits the view"
    );
    // Measured bound (ADR-7322): 200 tracks paint what 60 do, within the ruler's few labels.
    assert!(
        shapes_200 <= shapes_60 + 16,
        "{shapes_200} shapes for 200 tracks vs {shapes_60} for 60"
    );
}

/// A player sequence with keys and markers past a shot list's cuts, plus that shot list, for the
/// ripple acceptance.
fn ripple_world() -> (World, Entity) {
    let mut sequence = three_tracks();
    sequence.tracks[0].keys = Channel::Float(vec![
        ScalarKey::new(0.5, 0.0, Ease::Bezier),
        ScalarKey::new(1.0, 2.0, Ease::Bezier),
        ScalarKey::new(4.5, 1.0, Ease::Bezier),
        ScalarKey::new(5.5, 3.0, Ease::Bezier),
    ]);
    sequence.markers = vec![
        Marker {
            name: "stays".into(),
            time: 3.4,
            payload: String::new(),
        },
        Marker {
            name: "late".into(),
            time: 5.0,
            payload: String::new(),
        },
    ];
    let (world, player) = world_with(sequence);
    (world, player)
}

fn ripple_shots(world: &mut World, player: Entity) {
    let pose = CutPose {
        position: [0.0, 1.0, 0.0],
        rotation: [0.0, 0.0, 0.0, 1.0],
        fov_degrees: 50.0,
    };
    let shots = regia_framework::shots::ShotSequence {
        shots: vec![
            still_shot("one", pose, 2.0),
            still_shot("two", pose, 2.0),
            still_shot("three", pose, 2.0),
        ],
        ..regia_framework::shots::ShotSequence::default()
    };
    if let Some(mut p) = world.get_mut::<SequencePlayer>(player) {
        p.set_shots(Some(shots));
    }
}

/// Acceptance (ripple edit): a rippling trim through the agent handler shifts the sequence's
/// later keys and markers and the shot list's later cut as one undo entry, and one undo restores
/// both. Without `ripple` the keys and markers do not move.
#[test]
fn a_ripple_trim_is_one_undo_entry_that_restores_the_sequence_and_the_shots() {
    let (mut world, player) = ripple_world();
    ripple_shots(&mut world, player);
    let (seq_before, shots_before) = (
        sequence(&world, player),
        world
            .get::<SequencePlayer>(player)
            .and_then(|p| p.shots().cloned())
            .expect("shots"),
    );
    let trimmed = seq_cut_edit(
        &mut world,
        &json!({ "op": "trim", "shot": 1, "duration": 1.5, "ripple": true }),
    )
    .expect("trim");
    assert_eq!(trimmed["cuts"]["cuts"], json!([2.0, 3.5]));
    assert_eq!(
        key_times(&sequence(&world, player), 0),
        Some(vec![0.5, 1.0, 4.0, 5.0])
    );
    assert_eq!(
        sequence(&world, player)
            .markers
            .iter()
            .map(|m| (m.name.as_str(), m.time))
            .collect::<Vec<_>>(),
        vec![("stays", 3.4), ("late", 4.5)],
    );
    assert_eq!(depth(&world), 1, "one undo entry for the whole ripple");
    assert!(undo_world(&mut world));
    assert_eq!(
        sequence(&world, player),
        seq_before,
        "undo restores the keys and markers"
    );
    assert_eq!(
        world
            .get::<SequencePlayer>(player)
            .and_then(|p| p.shots().cloned())
            .expect("shots"),
        shots_before,
        "undo restores the shot list"
    );
    // Without ripple (the base behavior): the later cut moves, the keys and markers do not.
    seq_cut_edit(&mut world, &json!({ "op": "trim", "shot": 1, "duration": 1.5 })).expect("trim");
    assert_eq!(
        key_times(&sequence(&world, player), 0),
        Some(vec![0.5, 1.0, 4.5, 5.5])
    );
    assert_eq!(sequence(&world, player).markers, seq_before.markers);
}

/// Acceptance (ripple edit): a rippling cut move keeps the second shot's clock, so the later cut
/// moves with it, and a rippling move that a refused key shift would break changes nothing.
#[test]
fn a_ripple_cut_move_shifts_the_later_cut_and_the_keys() {
    let (mut world, player) = ripple_world();
    ripple_shots(&mut world, player);
    let moved = seq_cut_edit(
        &mut world,
        &json!({ "op": "move", "cut": 0, "time": 2.5, "ripple": true }),
    )
    .expect("move");
    assert_eq!(moved["cuts"]["cuts"], json!([2.5, 4.5]), "both cuts move +0.5 s");
    assert_eq!(
        key_times(&sequence(&world, player), 0),
        Some(vec![0.5, 1.0, 5.0, 6.0])
    );
    assert_eq!(depth(&world), 1);
    assert!(undo_world(&mut world));
    assert_eq!(
        key_times(&sequence(&world, player), 0),
        Some(vec![0.5, 1.0, 4.5, 5.5])
    );
    // A ripple whose key shift would move a key below zero is refused; nothing changes at all.
    let (mut world, player) = world_with(Sequence {
        tracks: vec![float_track("a", &[(0.2, 0.0), (0.7, 1.0)])],
        ..Sequence::default()
    });
    ripple_shots(&mut world, player);
    // The shots are 2 + 2 + 2 s; shorten the first to 0.5 s so the cut sits at 0.5 s.
    seq_cut_edit(&mut world, &json!({ "op": "move", "cut": 0, "time": 0.5 })).expect("cut to 0.5 s");
    let keep = sequence(&world, player);
    let keep_shots = world
        .get::<SequencePlayer>(player)
        .and_then(|p| p.shots().cloned())
        .expect("shots");
    // Shot 1 (0.5..4.0 s) trimmed to 0.1 s: the 0.7 s key sits in the span the trim removes
    // (0.6..4.0 s), so the ripple is refused rather than reorder it.
    let err = seq_cut_edit(
        &mut world,
        &json!({ "op": "trim", "shot": 1, "duration": 0.1, "ripple": true }),
    )
    .expect_err("the 0.7 s key is in the removed span");
    assert_eq!(code(err), "seq_ripple_keys_in_span");
    assert_eq!(
        sequence(&world, player),
        keep,
        "the refused ripple changed nothing"
    );
    assert_eq!(
        world
            .get::<SequencePlayer>(player)
            .and_then(|p| p.shots().cloned()),
        Some(keep_shots)
    );
    assert_eq!(depth(&world), 1, "the refused ripple is no undo entry");
}

/// KI-AU-015: `drop_removed` resolves the shortening ripple the plain ripple refuses: the keys and
/// markers in the removed span go, everything after the edge shifts, one undo entry restores all.
#[test]
fn a_dropping_ripple_trim_resolves_what_the_plain_ripple_refuses() {
    let (mut world, player) = ripple_world();
    ripple_shots(&mut world, player);
    // A key (3.8 s) and the marker below sit in the span (3.5, 4.0] the trim below removes.
    let mut with_key = sequence(&world, player);
    with_key.tracks[0].keys = Channel::Float(vec![
        ScalarKey::new(0.5, 0.0, Ease::Bezier),
        ScalarKey::new(1.0, 2.0, Ease::Bezier),
        ScalarKey::new(3.8, 4.0, Ease::Bezier),
        ScalarKey::new(4.5, 1.0, Ease::Bezier),
        ScalarKey::new(5.5, 3.0, Ease::Bezier),
    ]);
    with_key.markers.push(Marker {
        name: "inside".into(),
        time: 3.7,
        payload: String::new(),
    });
    if let Some(mut p) = world.get_mut::<SequencePlayer>(player) {
        p.replace_sequence(with_key.clone());
    }
    let keep = sequence(&world, player);
    let trim = |world: &mut World, drop: Option<bool>| {
        let mut params = json!({ "op": "trim", "shot": 1, "duration": 1.5, "ripple": true });
        if let Some(drop) = drop {
            params["drop_removed"] = json!(drop);
        }
        seq_cut_edit(world, &params)
    };
    // Without it (and with it explicitly off) the ripple refuses and changes nothing.
    for drop in [None, Some(false)] {
        let err = trim(&mut world, drop).expect_err("the key is in the removed span");
        assert_eq!(code(err), "seq_ripple_keys_in_span");
        assert_eq!(sequence(&world, player), keep);
    }
    let depth_before = depth(&world);
    let done = trim(&mut world, Some(true)).expect("a dropping ripple");
    assert_eq!(done["cuts"]["cuts"], json!([2.0, 3.5]));
    let after = sequence(&world, player);
    assert_eq!(
        key_times(&after, 0),
        Some(vec![0.5, 1.0, 4.0, 5.0]),
        "3.8 s dropped, later keys shifted"
    );
    assert_eq!(
        after
            .markers
            .iter()
            .map(|m| (m.name.as_str(), m.time))
            .collect::<Vec<_>>(),
        vec![("stays", 3.4), ("late", 4.5)],
        "the marker in the span dropped, the later one shifted"
    );
    assert_eq!(
        depth(&world),
        depth_before + 1,
        "one undo entry for the whole edit"
    );
    assert!(
        !world.resource::<SeqTimeline>().ripple_drop,
        "an agent call leaves the toolbar's Drop alone"
    );
    assert!(undo_world(&mut world));
    assert_eq!(
        sequence(&world, player),
        keep,
        "undo brings the dropped key and marker back"
    );
}

/// Review of v08-ki-sequencer: `drop_removed` is documented as default false (the param schema
/// and `book/agents/seq-curve-panel.md`), and `ripple` already works that way: omitted means
/// false, and the call does not read the toolbar. With Drop checked, a call that leaves
/// `drop_removed` out must still refuse the shortening ripple. An explicit false does that
/// today; the omission does not.
#[test]
fn omitted_drop_removed_does_not_follow_the_toolbar() {
    let (mut world, player) = ripple_world();
    ripple_shots(&mut world, player);
    let mut with_key = sequence(&world, player);
    with_key.tracks[0].keys = Channel::Float(vec![
        ScalarKey::new(0.5, 0.0, Ease::Bezier),
        ScalarKey::new(1.0, 2.0, Ease::Bezier),
        ScalarKey::new(3.8, 4.0, Ease::Bezier),
        ScalarKey::new(4.5, 1.0, Ease::Bezier),
        ScalarKey::new(5.5, 3.0, Ease::Bezier),
    ]);
    if let Some(mut p) = world.get_mut::<SequencePlayer>(player) {
        p.replace_sequence(with_key);
    }
    let keep = sequence(&world, player);
    let timeline = SeqTimeline {
        ripple_drop: true,
        ..SeqTimeline::default()
    };
    world.insert_resource(timeline);
    // Explicit false still refuses while the checkbox stays on.
    let err = seq_cut_edit(
        &mut world,
        &json!({ "op": "trim", "shot": 1, "duration": 1.5, "ripple": true, "drop_removed": false }),
    )
    .expect_err("drop_removed false refuses");
    assert_eq!(code(err), "seq_ripple_keys_in_span");
    assert_eq!(sequence(&world, player), keep);
    assert!(world.resource::<SeqTimeline>().ripple_drop);
    // Omitted must be the same default, not the checkbox.
    let err = seq_cut_edit(
        &mut world,
        &json!({ "op": "trim", "shot": 1, "duration": 1.5, "ripple": true }),
    )
    .expect_err("omitted drop_removed is false even when Drop is checked");
    assert_eq!(code(err), "seq_ripple_keys_in_span");
    assert_eq!(
        sequence(&world, player),
        keep,
        "Drop checked must not delete keys a call did not ask to drop"
    );
    assert!(
        world.resource::<SeqTimeline>().ripple_drop,
        "the call leaves the toolbar's Drop alone"
    );
}

/// `stretch` defaults to false in the param schema and `book/agents/seq-curve-panel.md`: even
/// with Stretch checked on the toolbar, a scale that omits `stretch` keeps the section's rate.
#[test]
fn omitted_stretch_does_not_follow_the_toolbar() {
    let (mut world, player) = world_with(Sequence {
        tracks: vec![audio_track("music", &[(1.0, 2.0)])],
        ..Sequence::default()
    });
    let timeline = SeqTimeline {
        scale_stretch: true,
        ..SeqTimeline::default()
    };
    world.insert_resource(timeline);
    let ends = json!([
        { "track": "music", "index": 0, "end": "start" },
        { "track": "music", "index": 0, "end": "end" },
    ]);
    let rate = |world: &World| match &sequence(world, player).tracks[0].keys {
        Channel::Audio(list) => list[0].time_scale,
        _ => panic!("audio track"),
    };
    seq_keys(
        &mut world,
        &json!({ "op": "scale", "factor": 2.0, "pivot": 0.0, "stretch": false, "keys": ends }),
    )
    .expect("explicit stretch false");
    assert_eq!(rate(&world), 1.0, "stretch false keeps the rate");
    assert!(undo_world(&mut world));
    seq_keys(
        &mut world,
        &json!({ "op": "scale", "factor": 2.0, "pivot": 0.0, "keys": ends }),
    )
    .expect("omitted stretch");
    assert_eq!(
        rate(&world),
        1.0,
        "omitted stretch is false even when Stretch is checked"
    );
    assert!(
        world.resource::<SeqTimeline>().scale_stretch,
        "the call leaves the toolbar's Stretch alone"
    );
}

/// A player sequence with a keyed track and a clip section track, for the dope-sheet rows.
fn sections_world() -> (World, Entity) {
    let mut sequence = three_tracks();
    sequence.tracks.push(Track {
        name: "anim".into(),
        target: "rig".into(),
        property: String::new(),
        keys: Channel::Clip(vec![regia_framework::sequencer::ClipSection {
            clip: "walk".into(),
            start: 1.0,
            end: 3.0,
            offset: 0.0,
            speed: 1.0,
            looping: false,
            blend_in: 0.0,
            blend_out: 0.0,
            weight: 1.0,
        }]),
        enabled: true,
        locked: false,
        folder: None,
        pre_extrap: Default::default(),
        post_extrap: Default::default(),
    });
    world_with(sequence)
}

/// Acceptance (section rows): the state lists the section track as a row with its spans; a
/// box-select over a key row and a section row picks the key and the section's start; a pointer
/// drag moves both +0.5 s as one undo entry that undo restores.
#[test]
fn a_box_select_and_drag_moves_a_key_and_a_section_start_together() {
    let (mut world, player) = sections_world();
    let ctx = egui::Context::default();
    let none = egui::Modifiers::NONE;
    frame(&ctx, &mut world, vec![], none);
    frame(&ctx, &mut world, vec![], none);
    // The section track is a row whose start and end are marks.
    let state = seq_timeline_state(&mut world, &json!({})).expect("state");
    let rows = state["rows"].as_array().expect("rows");
    assert_eq!(rows.len(), 4, "three keyed tracks and the clip track");
    assert_eq!(rows[3]["kind"], json!("Clip"));
    assert_eq!(
        rows[3]["sections"],
        json!([{ "index": 0, "start": 1.0, "end": 3.0, "label": "walk" }]),
    );
    // Box-select the 1.5 s key of `b` (row 1) and the walk start at 1 s (row 3): the box spans
    // those rows and only those times, so it picks one key mark and one section mark.
    let b1 = mark_point(&world, MarkRef::Key(KeyRef { track: 1, index: 1 }));
    let walk_start = mark_point(
        &world,
        MarkRef::SectionEnd {
            track: 3,
            index: 0,
            end: false,
        },
    );
    let from = egui::pos2(walk_start.x - 4.0, b1.y - 6.0);
    let corner = egui::pos2(b1.x + 4.0, walk_start.y + 6.0);
    let press = |pos: egui::Pos2, pressed: bool, modifiers: egui::Modifiers| egui::Event::PointerButton {
        pos,
        button: egui::PointerButton::Primary,
        pressed,
        modifiers,
    };
    frame(
        &ctx,
        &mut world,
        vec![egui::Event::PointerMoved(from), press(from, true, none)],
        none,
    );
    frame(&ctx, &mut world, vec![egui::Event::PointerMoved(corner)], none);
    frame(&ctx, &mut world, vec![press(corner, false, none)], none);
    assert_eq!(
        world.resource::<SeqTimeline>().selection,
        vec![
            MarkRef::Key(KeyRef { track: 1, index: 1 }),
            MarkRef::SectionEnd {
                track: 3,
                index: 0,
                end: false
            },
        ],
        "the key and the section start are marks of one selection"
    );
    // Drag the key +0.5 s: both marks move (the section start trims).
    let before = sequence(&world, player);
    let start = mark_point(&world, MarkRef::Key(KeyRef { track: 1, index: 1 }));
    let to = start + egui::vec2(50.7, 0.0);
    frame(
        &ctx,
        &mut world,
        vec![egui::Event::PointerMoved(start), press(start, true, none)],
        none,
    );
    for x in [10.0, 50.7] {
        frame(
            &ctx,
            &mut world,
            vec![egui::Event::PointerMoved(start + egui::vec2(x, 0.0))],
            none,
        );
    }
    frame(&ctx, &mut world, vec![press(to, false, none)], none);
    let moved = sequence(&world, player);
    // Track `b` keys 0, 1.5 and 3 s: only the selected 1.5 s key moves.
    assert_eq!(
        key_times(&moved, 1),
        Some(vec![0.0, 2.0, 3.0]),
        "the key moved +0.5 s"
    );
    let Channel::Clip(sections) = &moved.tracks[3].keys else {
        unreachable!()
    };
    assert_eq!(
        (sections[0].start, sections[0].end),
        (1.5, 3.0),
        "the section start moved +0.5 s"
    );
    assert_eq!(depth(&world), 1, "the whole drag is one undo entry");
    assert!(undo_world(&mut world));
    assert_eq!(sequence(&world, player), before, "undo puts both marks back");
}

/// Acceptance (section rows): a move that would overlap two sections is refused with a code and
/// changes nothing, through the agent handler.
#[test]
fn an_overlapping_section_move_is_refused_with_a_code() {
    let (mut world, player) = sections_world();
    // Two sections: walk 1..3, run 4..6.
    let mut seq = sequence(&world, player);
    if let Channel::Clip(sections) = &mut seq.tracks[3].keys {
        sections.push(regia_framework::sequencer::ClipSection {
            clip: "run".into(),
            start: 4.0,
            end: 6.0,
            offset: 0.0,
            speed: 1.0,
            looping: false,
            blend_in: 0.0,
            blend_out: 0.0,
            weight: 1.0,
        });
    }
    if let Some(mut p) = world.get_mut::<SequencePlayer>(player) {
        p.replace_sequence(seq);
    }
    let keep = sequence(&world, player);
    // Move the whole walk section (both ends) onto the run section.
    let err = seq_keys(
        &mut world,
        &json!({
            "op": "move",
            "delta": 1.5,
            "keys": [
                { "track": "anim", "index": 0, "end": "start" },
                { "track": "anim", "index": 0, "end": "end" },
            ],
        }),
    )
    .expect_err("overlap");
    assert_eq!(code(err), "seq_section_overlap");
    assert_eq!(sequence(&world, player), keep, "the refused move changed nothing");
    assert_eq!(depth(&world), 0);
    // The section refs are documented shapes: a move through them selects the moved marks.
    let moved = seq_keys(
        &mut world,
        &json!({
            "op": "move",
            "delta": 0.5,
            "keys": [{ "track": "anim", "index": 0, "end": "start" }],
        }),
    )
    .expect("move the start");
    assert_eq!(
        moved["selection"],
        json!([{ "track": 3, "name": "anim", "index": 0, "end": "start", "time": 1.5 }]),
    );
}

/// Acceptance (synthetic input): each transport shortcut, pressed while the pointer is over the
/// timeline and no text field has focus, changes the transport exactly as its agent op does on a
/// twin world.
#[test]
fn keyboard_shortcuts_match_their_agent_ops_on_a_twin_world() {
    let key = |key: egui::Key| egui::Event::Key {
        key,
        physical_key: None,
        pressed: true,
        repeat: false,
        modifiers: egui::Modifiers::NONE,
    };
    let transport_of = |world: &World, player: Entity| {
        let timeline = world.resource::<SeqTimeline>();
        let time = world.get::<SequencePlayer>(player).expect("p").time();
        (
            timeline.transport.playing,
            timeline.transport.rate,
            (time * 10_000.0).round() as i64,
        )
    };
    // Each case starts both worlds at the same seek, then presses the key on one and runs the
    // agent op on the other.
    for (seek, key_event, op) in [
        (0.0, key(egui::Key::Space), json!({ "op": "toggle" })),
        (1.0, key(egui::Key::Space), json!({ "op": "toggle" })),
        (0.0, key(egui::Key::J), json!({ "op": "reverse" })),
        (1.0, key(egui::Key::K), json!({ "op": "pause" })),
        (0.0, key(egui::Key::L), json!({ "op": "play" })),
        (1.0, key(egui::Key::Home), json!({ "op": "home" })),
        (1.0, key(egui::Key::End), json!({ "op": "end" })),
        (1.0, key(egui::Key::Comma), json!({ "op": "step", "frames": -1 })),
        (1.0, key(egui::Key::Period), json!({ "op": "step", "frames": 1 })),
    ] {
        let (mut keys_world, keys_player) = world_with(three_tracks());
        let (mut twin_world, twin_player) = world_with(three_tracks());
        for world in [&mut keys_world, &mut twin_world] {
            let _ = seq_transport(world, &json!({ "op": "seek", "time": seek }));
        }
        let ctx = egui::Context::default();
        frame(&ctx, &mut keys_world, vec![], egui::Modifiers::NONE);
        frame(&ctx, &mut keys_world, vec![], egui::Modifiers::NONE);
        let hover = key_point(&keys_world, KeyRef { track: 0, index: 1 });
        frame(
            &ctx,
            &mut keys_world,
            vec![egui::Event::PointerMoved(hover), key_event],
            egui::Modifiers::NONE,
        );
        seq_transport(&mut twin_world, &op).expect("agent op");
        assert_eq!(
            transport_of(&keys_world, keys_player),
            transport_of(&twin_world, twin_player),
            "key {op} from {seek} s"
        );
    }
}

/// Acceptance (synthetic input): the Delete, copy and paste shortcuts do to the keys what
/// `editor.seq_keys` does on a twin world.
#[test]
fn delete_copy_and_paste_shortcuts_match_their_agent_ops() {
    // Delete: both worlds select the 1 s key of `a`, one presses Delete.
    let (mut keys_world, keys_player) = world_with(three_tracks());
    let (mut twin_world, twin_player) = world_with(three_tracks());
    for world in [&mut keys_world, &mut twin_world] {
        seq_keys(
            world,
            &json!({ "op": "select", "keys": [{ "track": "a", "index": 1 }] }),
        )
        .expect("select");
    }
    let ctx = egui::Context::default();
    frame(&ctx, &mut keys_world, vec![], egui::Modifiers::NONE);
    frame(&ctx, &mut keys_world, vec![], egui::Modifiers::NONE);
    let hover = key_point(&keys_world, KeyRef { track: 0, index: 0 });
    frame(
        &ctx,
        &mut keys_world,
        vec![
            egui::Event::PointerMoved(hover),
            egui::Event::Key {
                key: egui::Key::Delete,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::NONE,
            },
        ],
        egui::Modifiers::NONE,
    );
    seq_keys(&mut twin_world, &json!({ "op": "delete" })).expect("delete");
    assert_eq!(
        sequence(&keys_world, keys_player),
        sequence(&twin_world, twin_player)
    );
    // Copy and paste at the playhead: the shortcuts use the panel's clipboard.
    for world in [&mut keys_world, &mut twin_world] {
        let _ = seq_transport(world, &json!({ "op": "seek", "time": 0.0 }));
        seq_keys(
            world,
            &json!({ "op": "select", "keys": [{ "track": "a", "index": 1 }] }),
        )
        .expect("select");
    }
    frame(&ctx, &mut keys_world, vec![], egui::Modifiers::NONE);
    let hover = key_point(&keys_world, KeyRef { track: 0, index: 0 });
    frame(
        &ctx,
        &mut keys_world,
        vec![egui::Event::PointerMoved(hover), egui::Event::Copy],
        egui::Modifiers::NONE,
    );
    assert_eq!(
        keys_world
            .resource::<SeqTimeline>()
            .clipboard
            .as_ref()
            .map_or(0, KeyClip::len),
        1
    );
    frame(&ctx, &mut keys_world, vec![], egui::Modifiers::NONE);
    frame(
        &ctx,
        &mut keys_world,
        vec![
            egui::Event::PointerMoved(hover),
            egui::Event::Paste(String::new()),
        ],
        egui::Modifiers::NONE,
    );
    seq_keys(&mut twin_world, &json!({ "op": "copy" })).expect("copy");
    seq_keys(&mut twin_world, &json!({ "op": "paste", "time": 0.0 })).expect("paste");
    assert_eq!(
        sequence(&keys_world, keys_player),
        sequence(&twin_world, twin_player)
    );
}

/// Acceptance (synthetic input): with a text field focused, the timeline keys do nothing.
#[test]
fn keyboard_shortcuts_do_nothing_while_a_text_field_has_focus() {
    let (mut world, player) = world_with(three_tracks());
    let ctx = egui::Context::default();
    frame(&ctx, &mut world, vec![], egui::Modifiers::NONE);
    frame(&ctx, &mut world, vec![], egui::Modifiers::NONE);
    // Tab through the focusable widgets until a text edit holds the focus (the marker CSV path
    // field is always drawn).
    let mut focused = false;
    for _ in 0..40 {
        frame(
            &ctx,
            &mut world,
            vec![egui::Event::Key {
                key: egui::Key::Tab,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::NONE,
            }],
            egui::Modifiers::NONE,
        );
        if ctx.text_edit_focused() {
            focused = true;
            break;
        }
    }
    assert!(focused, "Tab reached a text field of the timeline");
    let hover = key_point(&world, KeyRef { track: 0, index: 0 });
    let before = world.get::<SequencePlayer>(player).expect("p").time();
    frame(
        &ctx,
        &mut world,
        vec![
            egui::Event::PointerMoved(hover),
            egui::Event::Key {
                key: egui::Key::Space,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::NONE,
            },
        ],
        egui::Modifiers::NONE,
    );
    assert!(
        !world.resource::<SeqTimeline>().transport.playing,
        "Space did not start the transport"
    );
    assert_eq!(world.get::<SequencePlayer>(player).expect("p").time(), before);
}

/// Acceptance (synthetic input): an Alt-drag on a key scales the selection about the playhead
/// exactly as `editor.seq_keys { op: scale }` does on a twin world.
#[test]
fn an_alt_drag_scales_the_keys_like_the_agent_op() {
    let (mut drag_world, drag_player) = world_with(three_tracks());
    let (mut twin_world, twin_player) = world_with(three_tracks());
    for world in [&mut drag_world, &mut twin_world] {
        seq_transport(world, &json!({ "op": "seek", "time": 1.0 })).expect("seek");
        seq_keys(
            world,
            &json!({ "op": "select", "keys": [{ "track": 2, "index": 1 }] }),
        )
        .expect("select the 2.5 s key of c");
    }
    let ctx = egui::Context::default();
    frame(&ctx, &mut drag_world, vec![], egui::Modifiers::NONE);
    frame(&ctx, &mut drag_world, vec![], egui::Modifiers::NONE);
    let start = key_point(&drag_world, KeyRef { track: 2, index: 1 });
    let alt = egui::Modifiers::ALT;
    let press = |pos: egui::Pos2, pressed: bool| egui::Event::PointerButton {
        pos,
        button: egui::PointerButton::Primary,
        pressed,
        modifiers: alt,
    };
    // Drag right by 50 points at 100 points a second: the factor about the 1 s playhead is
    // (3.0 - 1.0) / (2.5 - 1.0).
    let to = start + egui::vec2(50.0, 0.0);
    frame(
        &ctx,
        &mut drag_world,
        vec![egui::Event::PointerMoved(start), press(start, true)],
        alt,
    );
    frame(&ctx, &mut drag_world, vec![egui::Event::PointerMoved(to)], alt);
    frame(&ctx, &mut drag_world, vec![press(to, false)], alt);
    seq_keys(
        &mut twin_world,
        &json!({ "op": "scale", "factor": 4.0 / 3.0, "pivot": 1.0 }),
    )
    .expect("scale");
    assert_eq!(
        sequence(&drag_world, drag_player),
        sequence(&twin_world, twin_player),
        "the Alt-drag scaled like the agent op"
    );
    assert_eq!(depth(&drag_world), 1, "one undo entry");
}

// ---------------------------------------------------------------- ripple and cut edits

/// ADR-8730 on `SeqRippleEdit`: a rippling cut edit on the `ShotPlayer`'s list
/// belongs to the shot-list document it was made on. After another `.shots.ron` is opened, undo
/// of that ripple does nothing: the old list never lands in the new document.
#[test]
fn a_ripple_undo_after_opening_another_shot_list_leaves_that_list_alone() {
    let root = regia_test_utils::unique_temp_dir("seq-ripple-generation");
    std::fs::create_dir_all(root.join("assets")).expect("dir");
    let (a, b) = ("assets/cine/a.shots.ron", "assets/cine/b.shots.ron");
    for rel in [a, b] {
        crate::content::create_asset(&root, crate::content::NewAssetKind::ShotList, rel).expect("shot list");
    }
    let (mut world, player) = world_with(Sequence {
        fps: 30.0,
        tracks: vec![float_track("a", &[(0.5, 0.0), (5.5, 1.0)])],
        ..Sequence::default()
    });
    world.insert_resource(EditorProject {
        root: Some(root.clone()),
    });
    world.insert_resource(ShotPlayer::default());
    crate::shot_document::open_shot_list(&mut world, a, false).expect("open a");
    // The player has no list of its own, so the cut row edits the ShotPlayer's (document A).
    let trimmed = seq_cut_edit(
        &mut world,
        &json!({ "op": "trim", "shot": 0, "duration": 4.0, "ripple": true }),
    )
    .expect("ripple trim");
    assert_eq!(trimmed["cuts"]["host"], "shot_player", "{trimmed}");
    assert_eq!(key_times(&sequence(&world, player), 0), Some(vec![0.5, 4.5]));
    assert_eq!(depth(&world), 1);
    // Open B over the edited A (discarding A's edit), then undo the ripple.
    crate::shot_document::open_shot_list(&mut world, b, true).expect("open b");
    let opened = world.resource::<ShotPlayer>().sequence().cloned();
    undo_world(&mut world);
    assert_eq!(
        world.resource::<ShotPlayer>().sequence().cloned(),
        opened,
        "undo of a ripple made on A leaves B alone"
    );
    assert_eq!(crate::shot_document::path(&world).as_deref(), Some(b));
    let _ = std::fs::remove_dir_all(&root);
}

/// A moving shot: its camera path goes from x 0 to x 10 over its duration (linear), so a trim
/// past a key changes the path (the trimmed path ends with a key at the cut).
fn moving_shot(name: &str, duration: f32) -> regia_framework::shots::Shot {
    let pose = CutPose {
        position: [0.0, 1.0, 0.0],
        rotation: [0.0, 0.0, 0.0, 1.0],
        fov_degrees: 50.0,
    };
    let mut shot = still_shot(name, pose, duration);
    shot.camera.path.keys = vec![
        regia_framework::shots::PathKey {
            time: 0.0,
            position: [0.0, 1.0, 0.0],
        },
        regia_framework::shots::PathKey {
            time: duration,
            position: [10.0, 1.0, 0.0],
        },
    ];
    shot
}

/// The screen point of time `t` on the cut row (as last drawn).
fn cut_point(world: &World, t: f32) -> egui::Pos2 {
    let timeline = world.resource::<SeqTimeline>();
    let (row, left) = timeline.cut_row.expect("the cut row is drawn");
    egui::pos2(timeline.view.x(left, t), row.center().y)
}

/// A rippling cut drag re-applies to the state at the press,
/// so one drag is one ripple whatever the mouse speed. Dragging cut 0 from 2 s to 1.5 s and back
/// to 2 s ends where it started: the first shot's moving path is whole (an incremental drag
/// would have cut it at 1.5 s), the later key is back at 2.5 s, and the drag is one undo entry.
#[test]
fn a_ripple_cut_drag_away_and_back_is_one_ripple_from_the_press() {
    let (mut world, player) = world_with(Sequence {
        fps: 30.0,
        tracks: vec![float_track("a", &[(0.5, 0.0), (2.5, 1.0)])],
        ..Sequence::default()
    });
    let shots = regia_framework::shots::ShotSequence {
        shots: vec![moving_shot("one", 2.0), moving_shot("two", 2.0)],
        ..regia_framework::shots::ShotSequence::default()
    };
    if let Some(mut p) = world.get_mut::<SequencePlayer>(player) {
        p.set_shots(Some(shots.clone()));
    }
    let ctx = egui::Context::default();
    let none = egui::Modifiers::NONE;
    frame(&ctx, &mut world, vec![], none);
    world.resource_mut::<SeqTimeline>().ripple = true;
    frame(&ctx, &mut world, vec![], none);
    let press = |pos: egui::Pos2, pressed: bool| egui::Event::PointerButton {
        pos,
        button: egui::PointerButton::Primary,
        pressed,
        modifiers: egui::Modifiers::NONE,
    };
    let at = cut_point(&world, 2.0);
    let left = cut_point(&world, 1.5);
    frame(
        &ctx,
        &mut world,
        vec![egui::Event::PointerMoved(at), press(at, true)],
        none,
    );
    frame(
        &ctx,
        &mut world,
        vec![egui::Event::PointerMoved(at + egui::vec2(-20.0, 0.0))],
        none,
    );
    frame(&ctx, &mut world, vec![egui::Event::PointerMoved(left)], none);
    let mid = world
        .get::<SequencePlayer>(player)
        .and_then(|p| p.shots().cloned())
        .expect("shots");
    assert_eq!(
        regia_framework::sequencer::edit::timeline::cut_times(&mid),
        vec![1.5]
    );
    assert_eq!(key_times(&sequence(&world, player), 0), Some(vec![0.5, 2.0]));
    frame(&ctx, &mut world, vec![egui::Event::PointerMoved(at)], none);
    frame(&ctx, &mut world, vec![press(at, false)], none);
    assert_eq!(
        world
            .get::<SequencePlayer>(player)
            .and_then(|p| p.shots().cloned()),
        Some(shots),
        "back at the press point: the shot list is the one the drag started from"
    );
    assert_eq!(key_times(&sequence(&world, player), 0), Some(vec![0.5, 2.5]));
    assert_eq!(depth(&world), 1, "the whole drag is one undo entry");
}

/// A cut edit without ripple is an "Edit sequence cuts" entry
/// with no sequence snapshot, even when the panel has a player; a rippling one is a ripple entry.
#[test]
fn only_a_rippling_cut_edit_records_a_ripple_entry() {
    let (mut world, player) = ripple_world();
    ripple_shots(&mut world, player);
    seq_cut_edit(&mut world, &json!({ "op": "trim", "shot": 1, "duration": 1.5 })).expect("trim");
    let stack = world.resource::<UndoStack>();
    assert_eq!(stack.next_undo().as_deref(), Some("Edit sequence cuts"));
    assert!(
        stack
            .top()
            .is_some_and(|c| downcast_to::<SeqCutsEdit>(c).is_some()),
        "a plain cut edit snapshots the shot list only"
    );
    seq_cut_edit(
        &mut world,
        &json!({ "op": "trim", "shot": 1, "duration": 2.0, "ripple": true }),
    )
    .expect("ripple trim");
    let stack = world.resource::<UndoStack>();
    assert_eq!(stack.next_undo().as_deref(), Some("Ripple sequence cuts"));
}

/// A flat audio track with one `chime` section per span.
fn audio_track(name: &str, spans: &[(f32, f32)]) -> Track {
    Track {
        name: name.into(),
        target: String::new(),
        property: String::new(),
        keys: Channel::Audio(
            spans
                .iter()
                .map(|&(a, b)| regia_framework::sequencer::AudioSection::new("chime", a, b))
                .collect(),
        ),
        enabled: true,
        locked: false,
        folder: None,
        pre_extrap: Default::default(),
        post_extrap: Default::default(),
    }
}

/// Section spans of the track named `name`, as `(start, end)` pairs.
fn spans_named(world: &World, player: Entity, name: &str) -> Vec<(f32, f32)> {
    let sequence = sequence(world, player);
    let track = sequence.tracks.iter().find(|t| t.name == name).expect("track");
    regia_framework::sequencer::sections::section_spans(&track.keys)
        .unwrap_or_default()
        .iter()
        .map(|s| (s.start, s.end))
        .collect()
}

/// A rippling trim through the agent handler moves a later sound section with the
/// keys, in the same undo entry.
#[test]
fn a_ripple_trim_moves_a_later_section_with_the_keys() {
    let (mut world, player) = ripple_world();
    if let Some(mut p) = world.get_mut::<SequencePlayer>(player) {
        let mut s = p.sequence().clone();
        s.tracks.push(audio_track("music", &[(0.5, 1.5), (4.2, 5.2)]));
        p.replace_sequence(s);
    }
    ripple_shots(&mut world, player);
    let before = sequence(&world, player);
    seq_cut_edit(
        &mut world,
        &json!({ "op": "trim", "shot": 1, "duration": 1.5, "ripple": true }),
    )
    .expect("trim");
    let music = spans_named(&world, player, "music");
    assert_eq!(music[0], (0.5, 1.5), "an earlier section stays");
    assert!(
        (music[1].0 - 3.7).abs() < 1.0e-5 && (music[1].1 - 4.7).abs() < 1.0e-5,
        "the later section moves 0.5 s earlier: {music:?}"
    );
    assert_eq!(depth(&world), 1);
    assert!(undo_world(&mut world));
    assert_eq!(sequence(&world, player), before);
}

/// `editor.seq_keys` op `scale` scales a selection of keys and section ends about the
/// pivot (a section's start and end both scale; its content stays on the clock from its new
/// start), as one undo entry.
#[test]
fn a_scale_through_the_handler_scales_section_spans_with_keys() {
    let (mut world, player) = world_with(Sequence {
        tracks: vec![
            float_track("a", &[(0.0, 0.0), (1.0, 1.0), (3.0, 2.0)]),
            audio_track("music", &[(1.0, 2.0)]),
        ],
        ..Sequence::default()
    });
    let before = sequence(&world, player);
    let out = seq_keys(
        &mut world,
        &json!({ "op": "scale", "factor": 2.0, "pivot": 0.0, "keys": [
            { "track": "a", "index": 1 },
            { "track": "music", "index": 0, "end": "start" },
            { "track": "music", "index": 0, "end": "end" },
        ] }),
    )
    .expect("scale with section ends");
    assert_eq!(key_times(&sequence(&world, player), 0), Some(vec![0.0, 2.0, 3.0]));
    assert_eq!(spans_named(&world, player, "music"), vec![(2.0, 4.0)], "{out}");
    assert_eq!(out["selection"].as_array().map(Vec::len), Some(3), "{out}");
    assert_eq!(depth(&world), 1);
    assert!(undo_world(&mut world));
    assert_eq!(sequence(&world, player), before);
}

/// KI-AU-015: `stretch: true` on op `scale` keeps a whole section's content (its time scale follows
/// the new length) where the plain scale keeps the rate; the toolbar's Stretch is left alone, and
/// one undo restores the sequence.
#[test]
fn a_stretching_scale_through_the_handler_keeps_the_sections_content() {
    let (mut world, player) = world_with(Sequence {
        tracks: vec![audio_track("music", &[(1.0, 2.0)])],
        ..Sequence::default()
    });
    let before = sequence(&world, player);
    let rate = |world: &World| match &sequence(world, player).tracks[0].keys {
        Channel::Audio(list) => list[0].time_scale,
        _ => panic!("audio track"),
    };
    let ends = json!([
        { "track": "music", "index": 0, "end": "start" },
        { "track": "music", "index": 0, "end": "end" },
    ]);
    seq_keys(
        &mut world,
        &json!({ "op": "scale", "factor": 2.0, "pivot": 0.0, "keys": ends }),
    )
    .expect("plain scale");
    assert_eq!(rate(&world), 1.0, "the plain scale keeps the rate");
    assert!(undo_world(&mut world));
    seq_keys(
        &mut world,
        &json!({ "op": "scale", "factor": 2.0, "pivot": 0.0, "stretch": true, "keys": ends }),
    )
    .expect("stretching scale");
    assert_eq!(spans_named(&world, player, "music"), vec![(2.0, 4.0)]);
    assert_eq!(
        rate(&world),
        0.5,
        "twice as long plays the same sound at half the rate"
    );
    assert!(
        !world.resource::<SeqTimeline>().scale_stretch,
        "the toolbar's Stretch is untouched"
    );
    assert!(undo_world(&mut world));
    assert_eq!(sequence(&world, player), before);
}

/// `editor.seq_keys` ops `copy` and `paste` carry section spans with keys: a copied
/// section (any of its ends selected) pastes whole at the paste time, relative to the earliest
/// copied mark, into the track of the same name, as one undo entry.
#[test]
fn copy_and_paste_through_the_handler_carry_sections_with_keys() {
    let (mut world, player) = world_with(Sequence {
        tracks: vec![
            float_track("a", &[(0.0, 0.0), (1.0, 1.0), (3.0, 2.0)]),
            audio_track("music", &[(1.0, 2.0)]),
        ],
        ..Sequence::default()
    });
    let copied = seq_keys(
        &mut world,
        &json!({ "op": "copy", "keys": [
            { "track": "a", "index": 1 },
            { "track": "music", "index": 0, "end": "start" },
        ] }),
    )
    .expect("copy with a section end");
    assert_eq!(copied["clipboard"], json!(2), "a key and a section: {copied}");
    let before = sequence(&world, player);
    let pasted = seq_keys(&mut world, &json!({ "op": "paste", "time": 4.0 })).expect("paste");
    assert_eq!(
        key_times(&sequence(&world, player), 0),
        Some(vec![0.0, 1.0, 3.0, 4.0])
    );
    assert_eq!(
        spans_named(&world, player, "music"),
        vec![(1.0, 2.0), (4.0, 5.0)],
        "{pasted}"
    );
    assert_eq!(pasted["selection"].as_array().map(Vec::len), Some(3), "{pasted}");
    assert_eq!(depth(&world), 1);
    assert!(undo_world(&mut world));
    assert_eq!(sequence(&world, player), before);
}

fn event_track(name: &str, keys: &[(f32, &str)]) -> Track {
    Track {
        name: name.into(),
        target: String::new(),
        property: String::new(),
        keys: Channel::Event(
            keys.iter()
                .map(|&(t, e)| regia_framework::sequencer::EventKey::new(t, e))
                .collect(),
        ),
        enabled: true,
        locked: false,
        folder: None,
        pre_extrap: Default::default(),
        post_extrap: Default::default(),
    }
}

fn events_named(world: &World, player: Entity, name: &str) -> Vec<(f32, String)> {
    let sequence = sequence(world, player);
    let track = sequence.tracks.iter().find(|t| t.name == name).expect("track");
    match &track.keys {
        Channel::Event(keys) => keys.iter().map(|k| (k.time, k.event.clone())).collect(),
        other => panic!("{name} is a {} track", other.kind()),
    }
}

/// ADR-8628: an event track (sequence v6) is a dope-sheet row in `editor.seq_timeline_state` with
/// its key times; `editor.seq_keys` box-selects its keys, copies them and pastes them at a time
/// (each pasted event after the keys already there, one undo entry), and a rippling trim through
/// `editor.seq_cut_edit` moves its later keys with the other keys.
#[test]
fn event_keys_select_copy_paste_and_ripple_through_the_handlers() {
    let (mut world, player) = ripple_world();
    if let Some(mut p) = world.get_mut::<SequencePlayer>(player) {
        let mut s = p.sequence().clone();
        s.tracks
            .push(event_track("cues", &[(1.0, "door"), (4.5, "light")]));
        p.replace_sequence(s);
    }
    let cues = sequence(&world, player).tracks.len() - 1;
    let state = seq_timeline_state(&mut world, &json!({})).expect("state");
    let row = state["rows"]
        .as_array()
        .expect("rows")
        .iter()
        .find(|r| r["name"] == "cues")
        .cloned();
    assert_eq!(
        row.as_ref().map(|r| (r["kind"].clone(), r["keys"].clone())),
        Some((json!("Event"), json!([1.0, 4.5]))),
        "the event track is a row with its keys: {state}"
    );

    let picked = seq_keys(
        &mut world,
        &json!({ "op": "select", "range": [0.9, 1.1], "tracks": [cues] }),
    )
    .expect("box select");
    assert_eq!(
        picked["selection"].as_array().map(Vec::len),
        Some(1),
        "the box picks `door`: {picked}"
    );
    let copied = seq_keys(&mut world, &json!({ "op": "copy" })).expect("copy");
    assert_eq!(copied["clipboard"], json!(1), "{copied}");
    let before = sequence(&world, player);
    let pasted = seq_keys(&mut world, &json!({ "op": "paste", "time": 4.5 })).expect("paste");
    assert_eq!(
        events_named(&world, player, "cues"),
        [
            (1.0, "door".to_string()),
            (4.5, "light".to_string()),
            (4.5, "door".to_string())
        ],
        "pasted after `light`, which was at 4.5 s first: {pasted}"
    );
    assert_eq!(depth(&world), 1, "one undo entry");
    assert!(undo_world(&mut world));
    assert_eq!(sequence(&world, player), before);

    // A rippling trim of the middle shot (2..4 s to 1.5 s) moves the event after 4 s with the keys.
    ripple_shots(&mut world, player);
    seq_cut_edit(
        &mut world,
        &json!({ "op": "trim", "shot": 1, "duration": 1.5, "ripple": true }),
    )
    .expect("trim");
    assert_eq!(
        events_named(&world, player, "cues"),
        [(1.0, "door".to_string()), (4.0, "light".to_string())],
        "the later event moves 0.5 s earlier, the earlier one stays"
    );
}

fn track_a_times(world: &World, player: Entity) -> Vec<f32> {
    key_times(&sequence(world, player), 0).expect("track a")
}

fn marks_frame(
    ctx: &egui::Context,
    world: &mut World,
    events: Vec<egui::Event>,
) -> egui::accesskit::TreeUpdate {
    crate::canvas_keys::test_input::frame(ctx, [1000.0, 700.0], events, |ui| {
        egui::CentralPanel::default().show(ui, |ui| seq_timeline_panel(ui, world));
    })
}

/// KI-AU-012 (ADR-10283): the dope sheet's painted header and rows are named canvases, and the
/// marks list moves a key by three frames with Right x3 (three undo entries, the `editor.seq_keys`
/// path) and ten frames with Shift+Right, with keys only; Delete removes a key, undo takes each
/// press back.
#[test]
fn the_marks_list_moves_and_deletes_a_key_by_keyboard() {
    use crate::canvas_keys::test_input::{focused_name, key, labels_of, tab_to};
    use egui::{Key, Modifiers};
    let (mut world, player) = world_with(three_tracks());
    world.insert_resource(SeqCurvePanel::default());
    let ctx = egui::Context::default();
    marks_frame(&ctx, &mut world, vec![]);
    let first = marks_frame(&ctx, &mut world, vec![]);
    let canvases = labels_of(&first, egui::accesskit::Role::Canvas);
    assert!(
        canvases
            .iter()
            .any(|l| l.starts_with("Timeline ruler, markers and cuts")),
        "{canvases:?}"
    );
    assert!(
        canvases.iter().any(|l| l == "a (Float) dope sheet row"),
        "{canvases:?}"
    );
    let size = [1000.0, 700.0];
    tab_to(&ctx, size, "a timeline key 1 at 1.000 s", false, 200, |ui| {
        egui::CentralPanel::default().show(ui, |ui| seq_timeline_panel(ui, &mut world));
    });
    for _ in 0..3 {
        marks_frame(&ctx, &mut world, vec![key(Key::ArrowRight, Modifiers::NONE)]);
    }
    let moved = marks_frame(&ctx, &mut world, vec![]);
    assert_eq!(depth(&world), 3, "one undo entry per press");
    let t = track_a_times(&world, player)[1];
    assert!((t - 1.1).abs() < 1e-4, "three frames at 30 fps: {t}");
    assert_eq!(
        focused_name(&moved).as_deref(),
        Some("a timeline key 1 at 1.100 s"),
        "the focus stays on the key"
    );
    marks_frame(&ctx, &mut world, vec![key(Key::ArrowRight, Modifiers::SHIFT)]);
    let t = track_a_times(&world, player)[1];
    assert!(
        (t - (1.1 + 10.0 / 30.0)).abs() < 1e-4,
        "ten frames with Shift: {t}"
    );
    assert_eq!(depth(&world), 4);
    for _ in 0..4 {
        assert!(undo_world(&mut world));
    }
    assert_eq!(track_a_times(&world, player)[1], 1.0);
    marks_frame(&ctx, &mut world, vec![]);
    marks_frame(&ctx, &mut world, vec![key(Key::Delete, Modifiers::NONE)]);
    assert_eq!(track_a_times(&world, player).len(), 2);
}

/// Track names expose the authoring commands through Shift+F10, with one global undo entry.
#[test]
fn timeline_track_name_menu_has_keyboard_commands_and_undo() {
    use crate::canvas_keys::test_input::{frame, key, labels_of, tab_to};
    use egui::{Key, Modifiers};
    let (mut world, player) = world_with(three_tracks());
    let ctx = egui::Context::default();
    let size = [1000.0, 1600.0];
    let draw = |ui: &mut egui::Ui, world: &mut World| {
        egui::CentralPanel::default().show(ui, |ui| seq_timeline_panel(ui, world));
    };
    frame(&ctx, size, vec![], |ui| draw(ui, &mut world));
    tab_to(&ctx, size, "a (Float)", false, 160, |ui| draw(ui, &mut world));
    let tree = frame(&ctx, size, vec![key(Key::F10, Modifiers::SHIFT)], |ui| {
        draw(ui, &mut world)
    });
    let buttons = labels_of(&tree, egui::accesskit::Role::Button);
    for item in [
        "Duplicate",
        "Delete",
        "Lock",
        "Mute",
        "Solo",
        "Move down",
        "Select all keys",
        "Key at playhead",
    ] {
        assert!(buttons.iter().any(|b| b == item), "missing {item}: {buttons:?}");
    }
    let labels: Vec<_> = tree.nodes.iter().filter_map(|(_, n)| n.label()).collect();
    assert!(labels.contains(&"Rename track"), "{labels:?}");
    assert!(labels.contains(&"Rebind track"), "{labels:?}");
    tab_to(&ctx, size, "Mute", false, 30, |ui| draw(ui, &mut world));
    frame(&ctx, size, vec![key(Key::Enter, Modifiers::NONE)], |ui| {
        draw(ui, &mut world)
    });
    assert!(!sequence(&world, player).tracks[0].enabled);
    assert_eq!(depth(&world), 1);
    assert!(undo_world(&mut world));
    assert!(sequence(&world, player).tracks[0].enabled);
}

#[test]
fn exact_time_parser_checks_frames_timecode_and_numeric_edges() {
    for (text, fps, display, expected) in [
        ("1.25", 30.0, TimeDisplay::Timecode, 1.25),
        ("45", 30.0, TimeDisplay::Frames, 1.5),
        (" 1.25s ", 30.0, TimeDisplay::Frames, 1.25),
        ("00:01:00:00", 29.97, TimeDisplay::Timecode, 1800.0 / 29.97),
    ] {
        assert_eq!(parse_time_text(text, fps, display).expect(text), expected);
    }
    for text in [
        "",
        "NaN",
        "inf",
        "-1",
        "1.2f",
        "00:00:00:30",
        "00:60:00:00",
        "1e300s",
        "1:2",
        "18446744073709551616:00:00:00",
    ] {
        assert_eq!(
            parse_time_text(text, 30.0, TimeDisplay::Timecode)
                .expect_err(text)
                .code,
            "seq_time_bad_text"
        );
    }
    assert!(parse_time_text("1s", 0.0, TimeDisplay::Timecode).is_err());
}

#[test]
fn exact_time_fields_commit_once_and_escape_cancels() {
    use crate::canvas_keys::test_input::{frame, key, tab_to};
    use egui::{Key, Modifiers};
    let (mut world, player) = world_with(three_tracks());
    seq_keys(&mut world, &json!({"op":"select","keys":[{"track":0,"index":1}]})).expect("select");
    let ctx = egui::Context::default();
    let size = [1000.0, 1600.0];
    let draw = |ui: &mut egui::Ui, world: &mut World| {
        egui::CentralPanel::default().show(ui, |ui| seq_timeline_panel(ui, world));
    };
    frame(&ctx, size, vec![], |ui| draw(ui, &mut world));
    tab_to(&ctx, size, "Playhead time", false, 160, |ui| draw(ui, &mut world));
    frame(
        &ctx,
        size,
        vec![
            key(Key::A, Modifiers::COMMAND),
            egui::Event::Text("45f".into()),
            key(Key::Enter, Modifiers::NONE),
        ],
        |ui| draw(ui, &mut world),
    );
    assert_eq!(world.get::<SequencePlayer>(player).expect("player").time(), 1.5);
    assert_eq!(depth(&world), 0);
    tab_to(&ctx, size, "Key time", false, 160, |ui| draw(ui, &mut world));
    frame(
        &ctx,
        size,
        vec![
            key(Key::A, Modifiers::COMMAND),
            egui::Event::Text("1.25s".into()),
            key(Key::Enter, Modifiers::NONE),
        ],
        |ui| draw(ui, &mut world),
    );
    assert_eq!(
        key_times(&sequence(&world, player), 0).expect("times"),
        vec![0.0, 1.25, 2.0]
    );
    assert_eq!(depth(&world), 1);
    frame(&ctx, size, vec![], |ui| draw(ui, &mut world));
    frame(&ctx, size, vec![], |ui| draw(ui, &mut world));
    assert_eq!(depth(&world), 1, "commits once");
    tab_to(&ctx, size, "Key time", false, 160, |ui| draw(ui, &mut world));
    frame(
        &ctx,
        size,
        vec![
            key(Key::A, Modifiers::COMMAND),
            egui::Event::Text("1.75s".into()),
            key(Key::Escape, Modifiers::NONE),
        ],
        |ui| draw(ui, &mut world),
    );
    frame(&ctx, size, vec![], |ui| draw(ui, &mut world));
    assert_eq!(
        key_times(&sequence(&world, player), 0).expect("times"),
        vec![0.0, 1.25, 2.0]
    );
    assert_eq!(depth(&world), 1, "Escape cancels");
    assert!(undo_world(&mut world));
    assert_eq!(
        key_times(&sequence(&world, player), 0).expect("times"),
        vec![0.0, 1.0, 2.0]
    );
}

#[test]
fn exact_time_preserves_absolute_bits_reorders_and_refuses_collision_or_lock() {
    let (mut world, player) = world_with(Sequence {
        tracks: vec![float_track("late", &[(0.0, 1.0), (1.0, 2.0), (1000.0, 3.0)])],
        ..Sequence::default()
    });
    let out = seq_keys(
        &mut world,
        &json!({"op":"set_time", "text":"0.1s", "keys":[{"track":0,"index":2}]}),
    )
    .expect("exact move");
    assert_eq!(
        key_times(&sequence(&world, player), 0).expect("times"),
        vec![0.0, 0.1, 1.0]
    );
    assert_eq!(out["selection"][0]["index"], json!(1));
    assert_eq!(out["selection"][0]["time"], json!(0.1_f32));
    assert_eq!(depth(&world), 1);
    let before = sequence(&world, player);
    let err = seq_keys(&mut world, &json!({"op":"set_time", "text":"1s"})).expect_err("collision");
    assert_eq!(code(err), "seq_keys_time_taken");
    assert_eq!(sequence(&world, player), before);
    assert_eq!(depth(&world), 1);
    assert!(undo_world(&mut world));
    assert_eq!(
        key_times(&sequence(&world, player), 0).expect("times"),
        vec![0.0, 1.0, 1000.0]
    );
    world
        .get_mut::<SequencePlayer>(player)
        .expect("player")
        .replace_sequence(Sequence {
            tracks: vec![Track {
                locked: true,
                ..float_track("late", &[(0.0, 1.0), (1000.0, 3.0)])
            }],
            ..Sequence::default()
        });
    let err = seq_keys(
        &mut world,
        &json!({"op":"set_time", "time":1.0,"keys":[{"track":0,"index":1}]}),
    )
    .expect_err("locked");
    assert_eq!(code(err), "seq_track_locked");
    assert_eq!(depth(&world), 0);
}

#[test]
fn timeline_track_name_opens_commands_on_secondary_click() {
    use crate::canvas_keys::test_input::{frame, labels_of};
    let (mut world, _) = world_with(three_tracks());
    let ctx = egui::Context::default();
    let size = [1000.0, 1600.0];
    let draw = |ui: &mut egui::Ui, world: &mut World| {
        egui::CentralPanel::default().show(ui, |ui| seq_timeline_panel(ui, world));
    };
    let tree = frame(&ctx, size, vec![], |ui| draw(ui, &mut world));
    let rect = tree
        .nodes
        .iter()
        .find_map(|(_, node)| {
            if node.label() == Some("a (Float)") {
                node.bounds()
            } else {
                None
            }
        })
        .expect("track name bounds");
    let pos = egui::pos2(
        ((rect.x0 + rect.x1) * 0.5) as f32,
        ((rect.y0 + rect.y1) * 0.5) as f32,
    );
    let pointer = |pos, button, pressed, modifiers| egui::Event::PointerButton {
        pos,
        button,
        pressed,
        modifiers,
    };
    frame(
        &ctx,
        size,
        vec![
            egui::Event::PointerMoved(pos),
            pointer(pos, egui::PointerButton::Secondary, true, egui::Modifiers::NONE),
        ],
        |ui| draw(ui, &mut world),
    );
    let tree = frame(
        &ctx,
        size,
        vec![pointer(
            pos,
            egui::PointerButton::Secondary,
            false,
            egui::Modifiers::NONE,
        )],
        |ui| draw(ui, &mut world),
    );
    let buttons = labels_of(&tree, egui::accesskit::Role::Button);
    assert!(
        buttons.iter().any(|label| label == "Key at playhead"),
        "{buttons:?}"
    );
    assert!(buttons.iter().any(|label| label == "Mute"), "{buttons:?}");
}

#[test]
fn timeline_track_menu_keyboard_reaches_virtualized_last_track() {
    use crate::canvas_keys::test_input::{focused_name, frame, key, labels_of, tab_to};
    use egui::{Key, Modifiers};
    let (mut world, player) = world_with(Sequence {
        tracks: (0..200)
            .map(|index| float_track(&format!("t{index:03}"), &[(0.0, 0.0)]))
            .collect(),
        ..Sequence::default()
    });
    let ctx = egui::Context::default();
    let size = [1000.0, 1600.0];
    let draw = |ui: &mut egui::Ui, world: &mut World| {
        egui::CentralPanel::default().show(ui, |ui| seq_timeline_panel(ui, world));
    };
    frame(&ctx, size, vec![], |ui| draw(ui, &mut world));
    tab_to(&ctx, size, "t000 (Float)", false, 160, |ui| draw(ui, &mut world));
    frame(&ctx, size, vec![key(Key::End, Modifiers::NONE)], |ui| {
        draw(ui, &mut world)
    });
    let tree = frame(&ctx, size, vec![], |ui| draw(ui, &mut world));
    assert_eq!(focused_name(&tree).as_deref(), Some("t199 (Float)"));
    assert!(world.resource::<SeqTimeline>().rows_drawn < 200);
    let tree = frame(&ctx, size, vec![key(Key::F10, Modifiers::SHIFT)], |ui| {
        draw(ui, &mut world)
    });
    assert!(
        labels_of(&tree, egui::accesskit::Role::Button)
            .iter()
            .any(|label| label == "Mute")
    );
    tab_to(&ctx, size, "Mute", false, 30, |ui| draw(ui, &mut world));
    frame(&ctx, size, vec![key(Key::Enter, Modifiers::NONE)], |ui| {
        draw(ui, &mut world)
    });
    let seq = sequence(&world, player);
    assert!(!seq.tracks[199].enabled);
    assert!(seq.tracks[0].enabled);
    assert_eq!(depth(&world), 1);
}

#[test]
fn timeline_track_names_follow_themed_font_height_without_overlap() {
    use crate::canvas_keys::test_input::frame;
    let (mut world, _) = world_with(three_tracks());
    let ctx = egui::Context::default();
    ctx.all_styles_mut(|style| {
        for role in [egui::TextStyle::Body, egui::TextStyle::Button] {
            if let Some(font) = style.text_styles.get_mut(&role) {
                font.size = 32.0;
            }
        }
    });
    let tree = frame(&ctx, [1000.0, 1800.0], vec![], |ui| {
        egui::CentralPanel::default().show(ui, |ui| seq_timeline_panel(ui, &mut world));
    });
    let bounds = |label| {
        tree.nodes
            .iter()
            .find_map(|(_, node)| {
                if node.label() == Some(label) {
                    node.bounds()
                } else {
                    None
                }
            })
            .expect("named track control")
    };
    let (a, b) = (bounds("a (Float)"), bounds("b (Vec3)"));
    assert!(
        a.y1 - a.y0 >= 32.0,
        "the themed text fits the name control: {a:?}"
    );
    assert!(a.y1 <= b.y0, "adjacent track names do not overlap: {a:?} {b:?}");
}

#[test]
fn timeline_track_name_controls_leave_zero_time_keys_selectable() {
    for spacing in [0.0, 8.0] {
        let (mut world, _) = world_with(three_tracks());
        let ctx = egui::Context::default();
        ctx.all_styles_mut(|style| style.spacing.item_spacing.x = spacing);
        frame(&ctx, &mut world, vec![], egui::Modifiers::NONE);
        frame(&ctx, &mut world, vec![], egui::Modifiers::NONE);
        let key = KeyRef { track: 0, index: 0 };
        let pos = key_point(&world, key);
        let press = |pressed| egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        };
        frame(
            &ctx,
            &mut world,
            vec![egui::Event::PointerMoved(pos), press(true)],
            egui::Modifiers::NONE,
        );
        frame(&ctx, &mut world, vec![press(false)], egui::Modifiers::NONE);
        assert_eq!(
            world.resource::<SeqTimeline>().selection,
            vec![MarkRef::Key(key)],
            "spacing {spacing}"
        );
        assert_eq!(depth(&world), 0, "selection stays off history");
    }
}

fn close(a: &[f32], b: &[f32]) -> bool {
    a.len() == b.len() && a.iter().zip(b).all(|(x, y)| (x - y).abs() < 1e-4)
}

fn with_marker(mut sequence: Sequence) -> Sequence {
    sequence.markers.push(Marker {
        name: "door".into(),
        time: 1.0,
        payload: String::new(),
    });
    sequence
}

/// A crop sets the explicit length and leaves every time alone; a stretch scales keys and markers
/// about 0 so the content ends at the new end; an end that is not positive, or a stretch of an
/// empty sequence, is refused.
#[test]
fn resizing_a_sequence_crops_the_length_or_stretches_every_time() {
    let origin = with_marker(three_tracks());
    assert!((origin.duration() - 3.0).abs() < 1e-6);
    let cropped = resize_sequence(&origin, 2.0, false).expect("crop");
    assert_eq!(cropped.length, Some(2.0));
    assert!((cropped.duration() - 2.0).abs() < 1e-6);
    assert_eq!(cropped.tracks, origin.tracks, "a crop moves no key");
    let stretched = resize_sequence(&origin, 6.0, true).expect("stretch");
    assert_eq!(stretched.length, None, "no explicit length to keep");
    assert!(close(&key_times(&stretched, 0).expect("a"), &[0.0, 2.0, 4.0]));
    assert!(close(&key_times(&stretched, 1).expect("b"), &[0.0, 3.0, 6.0]));
    assert!(close(&key_times(&stretched, 2).expect("c"), &[1.0, 5.0]));
    assert!((stretched.markers[0].time - 2.0).abs() < 1e-4);
    assert!((stretched.duration() - 6.0).abs() < 1e-4);
    // A stretch of a cropped sequence scales by its explicit length and keeps one at the end.
    let again = resize_sequence(&cropped, 4.0, true).expect("stretch cropped");
    assert_eq!(again.length, Some(4.0));
    assert!(close(&key_times(&again, 0).expect("a"), &[0.0, 2.0, 4.0]));
    for bad in [0.0, -1.0, f32::NAN, f32::INFINITY] {
        let err = resize_sequence(&origin, bad, false).expect_err("bad end");
        assert_eq!(err.code, "seq_length_bad");
    }
    let err = resize_sequence(&Sequence::default(), 2.0, true).expect_err("empty");
    assert_eq!(err.code, "seq_length_bad");
}

/// Stretching a sequence with no tracks scales its markers and duration without failing on an
/// empty key mark list.
#[test]
fn stretching_a_marker_only_sequence_scales_markers_and_duration() {
    let origin = with_marker(Sequence::default());
    assert!((origin.duration() - 1.0).abs() < 1e-6);
    let stretched = resize_sequence(&origin, 2.0, true).expect("stretch marker-only sequence");
    assert!((stretched.markers[0].time - 2.0).abs() < 1e-4);
    assert!((stretched.duration() - 2.0).abs() < 1e-4);
    assert_eq!(stretched.length, None);
}

/// Stretching a spawnable-only sequence scales its spawnable range and preserves an explicit
/// length when set.
#[test]
fn stretching_a_spawnable_only_sequence_scales_range_and_duration() {
    let mut origin = Sequence::default();
    let mut spawnable = regia_framework::sequencer::Spawnable::new("hero", "hero.prefab.ron", 0.25);
    spawnable.end = Some(1.0);
    origin.spawnables.push(spawnable);
    assert!((origin.duration() - 1.0).abs() < 1e-6);

    let stretched = resize_sequence(&origin, 2.0, true).expect("stretch spawnable-only sequence");
    assert!((stretched.spawnables[0].start - 0.5).abs() < 1e-4);
    assert_eq!(stretched.spawnables[0].end, Some(2.0));
    assert!((stretched.duration() - 2.0).abs() < 1e-4);

    let mut explicit = origin.clone();
    explicit.length = Some(1.0);
    let stretched_explicit = resize_sequence(&explicit, 3.0, true).expect("stretch explicit length");
    assert_eq!(stretched_explicit.length, Some(3.0));
    assert!((stretched_explicit.spawnables[0].start - 0.75).abs() < 1e-4);
    assert_eq!(stretched_explicit.spawnables[0].end, Some(3.0));
}

/// `editor.seq_length`: an end crops, `stretch` scales, no end clears the saved length; each is
/// one undo entry and undo restores the sequence; a bad end or a stretch without an end is
/// refused without an undo entry. The first edit goes through the installed method table.
#[test]
fn seq_length_crops_stretches_and_clears_through_the_handler() {
    let (mut world, player) = world_with(with_marker(three_tracks()));
    let (_, installed) = crate::agent_ext::all_methods()
        .into_iter()
        .find(|(schema, _)| schema.name == "editor.seq_length")
        .expect("editor.seq_length is installed");
    let cropped = installed(&mut world, &json!({ "end": 2.0 })).expect("crop");
    assert_eq!(cropped["length"], json!(2.0));
    assert_eq!(cropped["duration"], json!(2.0));
    assert_eq!(cropped["player"], json!(player.to_bits()));
    assert_eq!(track_a_times(&world, player), vec![0.0, 1.0, 2.0]);
    let stretched = seq_length(&mut world, &json!({ "end": 4.0, "stretch": true })).expect("stretch");
    assert_eq!(stretched["length"], json!(4.0));
    assert!(close(&track_a_times(&world, player), &[0.0, 2.0, 4.0]));
    assert!((sequence(&world, player).markers[0].time - 2.0).abs() < 1e-4);
    let cleared = seq_length(&mut world, &json!({})).expect("clear");
    assert_eq!(cleared["length"], Value::Null);
    let derived = cleared["duration"].as_f64().expect("duration");
    assert!(
        (derived - 6.0).abs() < 1e-4,
        "the stretched content ends at 6 s, got {derived}"
    );
    assert_eq!(depth(&world), 3, "one undo entry per edit");
    let err = seq_length(&mut world, &json!({ "end": -1.0 })).expect_err("negative");
    assert_eq!(code(err), "seq_length_bad");
    seq_length(&mut world, &json!({ "stretch": true })).expect_err("stretch without end");
    assert_eq!(depth(&world), 3, "a refused edit adds no undo entry");
    for _ in 0..3 {
        assert!(undo_world(&mut world));
    }
    assert_eq!(sequence(&world, player), with_marker(three_tracks()));
}

/// Three keyed tracks, a music track, an empty float track, and `cube` bound to a selectable
/// entity, for the filter acceptance.
fn filter_world() -> (World, Entity, Entity) {
    let mut sequence = three_tracks();
    sequence.tracks.push(audio_track("music", &[(0.0, 2.0)]));
    sequence.tracks.push(float_track("empty", &[]));
    let (mut world, player) = world_with(sequence);
    let cube = world.spawn(regia_scene::prelude::Transform::default()).id();
    let mut table = regia_framework::sequencer::SequenceBindings::default();
    table.bind("cube", regia_framework::sequencer::Binding::Entity(cube));
    world.entity_mut(player).insert(table);
    world.init_resource::<crate::selection::Selection>();
    (world, player, cube)
}

fn shown(out: &Value) -> Vec<u64> {
    out["tracks"]
        .as_array()
        .expect("tracks")
        .iter()
        .filter_map(|t| t["track"].as_u64())
        .collect()
}

/// The tracks whose keys or section ends the last frame drew.
fn drawn_tracks(world: &World) -> BTreeSet<usize> {
    world
        .resource::<SeqTimeline>()
        .key_points
        .iter()
        .map(|(m, _)| match m {
            MarkRef::Key(k) => k.track,
            MarkRef::SectionEnd { track, .. } => *track,
        })
        .collect()
}

/// SEQ-02: the filter narrows the track list by name or binding, by kind, to keyed tracks and to
/// the selected entities' tracks; the sequence bytes and the undo stack never change.
#[test]
fn the_track_filter_narrows_the_rows_without_changing_the_sequence() {
    let (mut world, player, cube) = filter_world();
    let before = sequence(&world, player).to_ron().expect("ron");
    let edits = depth(&world);
    let filter = |world: &mut World, params: Value| filter::seq_track_filter(world, &params).expect("filter");

    let out = filter(&mut world, json!({ "text": "CUB" }));
    assert_eq!(shown(&out), [1], "the binding name matches, case-insensitively");
    assert_eq!(out["total"], json!(5));
    let out = filter(&mut world, json!({ "text": "", "kinds": ["float"] }));
    assert_eq!(shown(&out), [0, 2, 4]);
    let out = filter(&mut world, json!({ "kinds": ["transform", "audio"] }));
    assert_eq!(
        shown(&out),
        [1, 3],
        "a vec3 track on transform.* is a transform track"
    );
    assert_eq!(out["filter"]["kinds"], json!(["transform", "audio"]));
    let out = filter(&mut world, json!({ "clear": true, "keyed_only": true }));
    assert_eq!(shown(&out), [0, 1, 2, 3], "the empty track is hidden");
    let out = filter(&mut world, json!({ "clear": true, "selected_only": true }));
    assert!(shown(&out).is_empty(), "nothing is selected");
    world
        .resource_mut::<crate::selection::Selection>()
        .select_only(&[cube]);
    let out = filter(&mut world, json!({}));
    assert_eq!(shown(&out), [1], "the selected cube's track");
    // A selected key shows its track too.
    world
        .resource_mut::<SeqTimeline>()
        .selection
        .push(MarkRef::Key(KeyRef { track: 2, index: 0 }));
    assert_eq!(shown(&filter(&mut world, json!({}))), [1, 2]);

    for kind in ["fade", "nope"] {
        let e = filter::seq_track_filter(&mut world, &json!({ "kinds": [kind] })).expect_err("refused");
        assert_eq!(code(e), "seq_filter_bad_kind");
    }
    assert_eq!(sequence(&world, player).to_ron().expect("ron"), before);
    assert_eq!(
        depth(&world),
        edits,
        "the filter is view state, never an undo entry"
    );
}

/// SEQ-02: the timeline draws only the rows the filter shows, and clearing it brings them back.
#[test]
fn the_timeline_draws_only_the_filtered_rows() {
    let (mut world, player, _) = filter_world();
    let before = sequence(&world, player).to_ron().expect("ron");
    let ctx = egui::Context::default();
    frame(&ctx, &mut world, vec![], egui::Modifiers::NONE);
    assert!(
        drawn_tracks(&world).is_superset(&BTreeSet::from([0, 1, 2, 3])),
        "every keyed track is drawn"
    );
    filter::seq_track_filter(&mut world, &json!({ "kinds": ["float"] })).expect("filter");
    frame(&ctx, &mut world, vec![], egui::Modifiers::NONE);
    assert_eq!(
        drawn_tracks(&world),
        BTreeSet::from([0, 2]),
        "only the float tracks' keys are drawn"
    );
    filter::seq_track_filter(&mut world, &json!({ "text": "c" })).expect("filter");
    frame(&ctx, &mut world, vec![], egui::Modifiers::NONE);
    assert_eq!(drawn_tracks(&world), BTreeSet::from([2]));
    filter::seq_track_filter(&mut world, &json!({ "clear": true })).expect("clear");
    frame(&ctx, &mut world, vec![], egui::Modifiers::NONE);
    assert!(drawn_tracks(&world).is_superset(&BTreeSet::from([0, 1, 2, 3])));
    assert_eq!(sequence(&world, player).to_ron().expect("ron"), before);
}

fn ramp(frames: usize) -> Vec<f32> {
    (0..frames)
        .map(|i| {
            if i.is_multiple_of(2) {
                i as f32 / frames as f32
            } else {
                -(i as f32) / frames as f32
            }
        })
        .collect()
}

/// SEQ-03: the pyramid's range over any span equals the brute-force min and max of the samples.
#[test]
fn waveform_peaks_match_the_samples_at_every_level() {
    let samples = ramp(48_000);
    let peaks = waveform::WavePeaks::from_mono(&samples, 48_000);
    assert_eq!(peaks.frames, 48_000);
    assert!((peaks.duration() - 1.0).abs() < 1e-9);
    assert!(peaks.level_count() > 8, "{} levels", peaks.level_count());
    for (from, to) in [(0.0, 1.0), (0.25, 0.5), (0.1, 0.1013), (0.9, 2.0)] {
        let (lo, hi) = peaks.range(from, to).expect("inside the sound");
        let extreme = |a: usize, b: usize| {
            samples[a..b]
                .iter()
                .fold((f32::MAX, f32::MIN), |(l, h), s| (l.min(*s), h.max(*s)))
        };
        let a = (from * 48_000.0) as usize;
        let b = ((to.min(1.0) * 48_000.0) as usize).min(samples.len());
        let exact = extreme(a, b);
        assert!(
            lo <= exact.0 && hi >= exact.1,
            "{from}..{to}: {lo},{hi} vs {exact:?}"
        );
        // The level read has blocks no longer than the span, so it reaches at most one span (or
        // one finest block) past each end.
        let reach = (b - a) + waveform::BLOCK;
        let wide = extreme(a.saturating_sub(reach), (b + reach).min(samples.len()));
        assert!(
            lo >= wide.0 && hi <= wide.1,
            "{from}..{to}: {lo},{hi} vs {wide:?}"
        );
    }
    assert_eq!(peaks.range(1.5, 2.0), None, "past the end");
    assert_eq!(peaks.range(0.5, 0.5), None, "an empty span");
    let flat = waveform::WavePeaks::from_interleaved(&[0.5, -0.5, f32::NAN, 0.0], 2, 8_000);
    assert_eq!(flat.frames, 2);
    assert_eq!(
        flat.range(0.0, 1.0),
        Some((0.0, 0.0)),
        "stereo mixdown, a non-finite sample is silence"
    );
}

/// SEQ-03: a section's columns follow the zoom (twice the pixels per second, twice the columns)
/// and its offset and time scale, and stop at the end of the sound.
#[test]
fn waveform_columns_scale_with_zoom() {
    let peaks = waveform::WavePeaks::from_mono(&ramp(48_000), 48_000);
    let section = regia_framework::sequencer::AudioSection::new("chime", 1.0, 3.0);
    let columns = |pps: f32| {
        let view = TimeView {
            start: 0.0,
            pixels_per_second: pps,
        };
        waveform::section_columns(&peaks, &section, &view, 10.0, (0.0, 10_000.0), 1.0)
    };
    let (near, far) = (columns(200.0), columns(100.0));
    // The sound is 1 s long, the section 2 s: columns stop where the sound ends.
    assert_eq!(near.len(), 200);
    assert_eq!(far.len(), 100);
    assert!((near[0].x - 210.0).abs() < 1e-3, "the section starts at 1 s");
    assert!(
        near.iter()
            .all(|c| c.min <= c.max && (-1.0..=1.0).contains(&c.min))
    );
    let mut offset = section.clone();
    offset.offset = 0.5;
    let view = TimeView {
        start: 0.0,
        pixels_per_second: 100.0,
    };
    assert_eq!(
        waveform::section_columns(&peaks, &offset, &view, 0.0, (0.0, 10_000.0), 1.0).len(),
        50,
        "half the sound is left after a 0.5 s offset"
    );
    // A clip narrower than the section draws only what is in view.
    assert_eq!(
        waveform::section_columns(&peaks, &section, &view, 0.0, (120.0, 140.0), 1.0).len(),
        20
    );
}

/// SEQ-03: drawing audio rows decodes each sound once and keeps it while the zoom changes; the
/// agent method reads the same cache and its column count follows the zoom.
#[test]
fn the_waveform_cache_decodes_each_sound_once_and_follows_the_zoom() {
    let mut seq = three_tracks();
    seq.tracks.push(audio_track("music", &[(0.0, 1.0), (2.0, 3.0)]));
    let mut spatial_section = regia_framework::sequencer::AudioSection::new("chime", 1.0, 2.0);
    spatial_section.spatial = Some(regia_framework::sequencer::AudioSpatial::new(
        regia_framework::sequencer::SoundSource::Position([1.0, 2.0, 3.0]),
    ));
    seq.tracks.push(Track {
        name: "spatial_music".into(),
        target: "emitter".into(),
        property: String::new(),
        keys: Channel::Audio(vec![spatial_section]),
        enabled: true,
        locked: false,
        folder: None,
        pre_extrap: Default::default(),
        post_extrap: Default::default(),
    });
    assert_eq!(
        track_kind(&seq.tracks[4]),
        regia_framework::sequencer::edit::tracks::TrackKind::SpatialAudio
    );
    let (mut world, player) = world_with(seq);
    let before = sequence(&world, player).to_ron().expect("ron");
    let ctx = egui::Context::default();
    frame(&ctx, &mut world, vec![], egui::Modifiers::NONE);
    // The edit world has no sound "chime": it is looked up once and drawn without a waveform.
    let decodes = world.resource::<SeqTimeline>().waveforms.decodes;
    assert_eq!(decodes, 1, "one lookup for the one sound three sections use");
    for _ in 0..3 {
        frame(&ctx, &mut world, vec![], egui::Modifiers::NONE);
    }
    assert_eq!(world.resource::<SeqTimeline>().waveforms.decodes, 1);
    let e = waveform::seq_waveform(&mut world, &json!({ "track": "music" })).expect_err("no sound");
    assert_eq!(code(e), "seq_waveform_no_sound");

    world
        .resource_mut::<SeqTimeline>()
        .waveforms
        .insert("chime", waveform::WavePeaks::from_mono(&ramp(48_000), 48_000));
    world.resource_mut::<SeqTimeline>().view.pixels_per_second = 100.0;
    let out =
        waveform::seq_waveform(&mut world, &json!({ "track": "music", "section": 1 })).expect("waveform");
    assert_eq!(out["cached"], json!(true));
    assert_eq!(out["columns"], json!(100));
    assert_eq!(out["peaks"].as_array().map(Vec::len), Some(100));
    world.resource_mut::<SeqTimeline>().view.pixels_per_second = 400.0;
    let out = waveform::seq_waveform(&mut world, &json!({ "track": "music", "max_columns": 300 }))
        .expect("waveform");
    assert_eq!(out["columns"], json!(400));
    assert_eq!(out["truncated"], json!(true));
    assert_eq!(out["peaks"].as_array().map(Vec::len), Some(300));
    let spatial_out = waveform::seq_waveform(
        &mut world,
        &json!({ "track": "spatial_music", "max_columns": 500 }),
    )
    .expect("spatial waveform");
    assert_eq!(spatial_out["cached"], json!(true));
    assert_eq!(spatial_out["columns"], json!(400));
    assert_eq!(spatial_out["peaks"].as_array().map(Vec::len), Some(400));
    frame(&ctx, &mut world, vec![], egui::Modifiers::NONE);
    assert_eq!(
        world.resource::<SeqTimeline>().waveforms.decodes,
        1,
        "zooming never decodes again"
    );

    for (params, want) in [
        (json!({ "track": "a" }), "seq_waveform_not_audio"),
        (json!({ "track": "nope" }), "seq_waveform_bad_track"),
        (
            json!({ "track": "music", "section": 2 }),
            "seq_waveform_bad_section",
        ),
    ] {
        assert_eq!(
            code(waveform::seq_waveform(&mut world, &params).expect_err("refused")),
            want
        );
    }
    assert!(waveform::seq_waveform(&mut world, &json!({ "track": "music", "max_columns": 0 })).is_err());
    assert_eq!(sequence(&world, player).to_ron().expect("ron"), before);
}

/// SEQ-03: a sound the edit world holds is decoded off the frame: the frame queues it and
/// starts a worker, the result lands in the cache, and later frames draw it without decoding
/// again.
#[test]
fn the_waveform_cache_decodes_a_loaded_sound_on_a_worker() {
    let mut seq = three_tracks();
    seq.tracks.push(audio_track("music", &[(0.0, 1.0)]));
    let (mut world, _player) = world_with(seq);
    let clip = regia_audio::SoundClip::new(ramp(48_000), 48_000).expect("clip");
    let mut sounds = regia_audio::SoundAssets::default();
    sounds.add("chime", regia_audio::SoundAsset::from_clip(&clip));
    world.insert_resource(sounds);
    let ctx = egui::Context::default();
    frame(&ctx, &mut world, vec![], egui::Modifiers::NONE);
    {
        let waves = &mut world.resource_mut::<SeqTimeline>().waveforms;
        assert_eq!(waves.decodes, 0, "the frame never decodes");
        assert_eq!(waves.queued(), 1, "the sound is on the worker");
        assert!(waves.wait_pending());
        assert_eq!(waves.decodes, 1);
        assert!(waves.contains("chime"));
    }
    let peaks = world
        .resource_mut::<SeqTimeline>()
        .waveforms
        .get_or_queue("chime")
        .expect("decoded");
    assert_eq!(peaks.frames, 48_000);
    assert_eq!(
        peaks.range(0.0, 1.0),
        Some((-(47_999.0 / 48_000.0), 47_998.0 / 48_000.0))
    );
    for _ in 0..3 {
        frame(&ctx, &mut world, vec![], egui::Modifiers::NONE);
    }
    let waves = &world.resource::<SeqTimeline>().waveforms;
    assert_eq!(waves.decodes, 1);
    assert_eq!(waves.queued(), 0);
}

/// The frame that stores the only queued sound still asks for another frame: the rows of this
/// frame already drew while the sound was pending, so the next frame is the one that paints the
/// peaks. The call after that finds an empty queue and stops.
#[test]
fn a_landed_waveform_still_requests_the_frame_that_draws_it() {
    let peaks = waveform::WavePeaks::from_mono(&ramp(8_000), 8_000);
    let track = audio_track("music", &[(0.0, 1.0)]);
    let view = TimeView {
        start: 0.0,
        pixels_per_second: 100.0,
    };
    let mut cache = waveform::WaveCache::default();
    assert_eq!(
        painted_waveform_shapes(&mut cache, &track, &view),
        0,
        "the row draws nothing while the sound is still queued"
    );
    assert_eq!(cache.queued(), 1);
    cache.plant_ready_reply("chime", Some(peaks));
    let world = World::new();
    assert!(
        cache.decode_next(&world),
        "storing the only sound still needs the frame that draws the peaks"
    );
    assert!(
        painted_waveform_shapes(&mut cache, &track, &view) > 0,
        "the following draw reads the stored peaks"
    );
    let stored = cache.get_or_queue("chime").expect("stored peaks");
    assert_eq!(stored.frames, 8_000);
    assert!(
        !cache.decode_next(&world),
        "the frame after the peaks are stored has nothing left to decode"
    );
}

/// Columns `draw_track` would paint for `track` at `view`, as the number of egui shapes that draw adds.
fn painted_waveform_shapes(cache: &mut waveform::WaveCache, track: &Track, view: &TimeView) -> usize {
    let ctx = egui::Context::default();
    let raw = egui::RawInput {
        screen_rect: Some(egui::Rect::from_min_size(
            egui::Pos2::ZERO,
            egui::vec2(1000.0, 80.0),
        )),
        ..Default::default()
    };
    let mut output = ctx.run_ui(raw, |ui| {
        let rect = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1000.0, 40.0));
        waveform::draw_track(ui.painter(), rect, 0.0, view, track, cache, egui::Color32::WHITE);
    });
    // The context allocates a font atlas. Dropping an unapplied delta panics.
    output.textures_delta.clear();
    output.shapes.len()
}

/// SEQ-01: an Outliner entity dragged over the rows shows the drop time; released there it binds
/// with transform keys at that time, as one undo entry.
#[test]
fn an_outliner_entity_dropped_on_the_rows_binds_at_the_drop_time() {
    let (mut world, player) = world_with(three_tracks());
    let lamp = world
        .spawn((
            regia_scene::prelude::Transform::default(),
            regia_scene::components::Name::new("Lamp"),
        ))
        .id();
    let before = sequence(&world, player).to_ron().expect("ron");
    let ctx = egui::Context::default();
    frame(&ctx, &mut world, vec![], egui::Modifiers::NONE);
    let at = key_point(&world, KeyRef { track: 1, index: 1 });
    let edits = depth(&world);
    egui::DragAndDrop::set_payload(
        &ctx,
        crate::dnd::EntityDrag {
            entity: lamp.to_bits(),
        },
    );
    frame(
        &ctx,
        &mut world,
        vec![egui::Event::PointerMoved(at)],
        egui::Modifiers::NONE,
    );
    let (time, refusal) = world
        .resource::<SeqTimeline>()
        .drop_hover
        .clone()
        .expect("the drop time shows while the entity hovers");
    assert!(
        (time - 1.5).abs() < 1e-4,
        "the drop time is under the pointer: {time}"
    );
    assert_eq!(refusal, None);
    assert_eq!(depth(&world), edits, "hovering changes nothing");
    frame(
        &ctx,
        &mut world,
        vec![egui::Event::PointerButton {
            pos: at,
            button: egui::PointerButton::Primary,
            pressed: false,
            modifiers: egui::Modifiers::NONE,
        }],
        egui::Modifiers::NONE,
    );
    assert_eq!(depth(&world), edits + 1, "one undo entry");
    let after = sequence(&world, player);
    let lamp_tracks: Vec<_> = after.tracks.iter().filter(|t| t.target == "Lamp").collect();
    assert_eq!(lamp_tracks.len(), 3, "position, rotation and scale");
    assert!(lamp_tracks.iter().all(|t| t.keys.len() == 1));
    assert!(
        world
            .get::<regia_framework::sequencer::SequenceBindings>(player)
            .and_then(|t| t.get("Lamp"))
            .is_some()
    );
    assert!(undo_world(&mut world));
    assert_eq!(sequence(&world, player).to_ron().expect("ron"), before);

    // A Content Browser prefab dropped on the rows spawns and keys at the drop time as one undo.
    egui::DragAndDrop::set_payload(
        &ctx,
        crate::dnd::ContentDrag {
            path: "props/crate.prefab.ron".into(),
            kind: crate::dnd::kind_of_path("props/crate.prefab.ron"),
        },
    );
    frame(
        &ctx,
        &mut world,
        vec![egui::Event::PointerMoved(at)],
        egui::Modifiers::NONE,
    );
    let (time, refusal) = world
        .resource::<SeqTimeline>()
        .drop_hover
        .clone()
        .expect("prefab hover shows drop time");
    assert!((time - 1.5).abs() < 1e-4, "prefab drop time: {time}");
    assert_eq!(refusal, None);
    frame(
        &ctx,
        &mut world,
        vec![egui::Event::PointerButton {
            pos: at,
            button: egui::PointerButton::Primary,
            pressed: false,
            modifiers: egui::Modifiers::NONE,
        }],
        egui::Modifiers::NONE,
    );
    assert_eq!(depth(&world), edits + 1, "one undo entry for prefab drop");
    let after_prefab = sequence(&world, player);
    assert!(
        after_prefab
            .spawnables
            .iter()
            .any(|s| s.binding == "crate" && s.prefab == "props/crate.prefab.ron")
    );
    assert_eq!(
        after_prefab.tracks.iter().filter(|t| t.target == "crate").count(),
        3
    );
    assert!(undo_world(&mut world));
    assert_eq!(sequence(&world, player).to_ron().expect("ron"), before);

    // A texture is refused while it hovers, and a release binds nothing.
    egui::DragAndDrop::set_payload(
        &ctx,
        crate::dnd::ContentDrag {
            path: "assets/A.png".into(),
            kind: crate::dnd::kind_of_path("assets/A.png"),
        },
    );
    frame(
        &ctx,
        &mut world,
        vec![egui::Event::PointerMoved(at)],
        egui::Modifiers::NONE,
    );
    assert!(
        world
            .resource::<SeqTimeline>()
            .drop_hover
            .as_ref()
            .is_some_and(|(_, refusal)| refusal.is_some())
    );
    frame(
        &ctx,
        &mut world,
        vec![egui::Event::PointerButton {
            pos: at,
            button: egui::PointerButton::Primary,
            pressed: false,
            modifiers: egui::Modifiers::NONE,
        }],
        egui::Modifiers::NONE,
    );
    assert_eq!(sequence(&world, player).to_ron().expect("ron"), before);
}

#[test]
fn filter_and_waveform_wire_names_reach_their_handlers() {
    let (mut world, _, _) = filter_world();
    world.init_resource::<SeqTimeline>();
    world
        .resource_mut::<SeqTimeline>()
        .waveforms
        .insert("chime", waveform::WavePeaks::from_mono(&ramp(48_000), 48_000));
    let list = methods();
    let call = |world: &mut World, name: &str, params: Value| {
        let (_, handler) = list
            .iter()
            .find(|(schema, _)| schema.name == name)
            .unwrap_or_else(|| panic!("missing method {name}"));
        handler(world, &params).expect(name)
    };
    let filtered = call(
        &mut world,
        "editor.seq_track_filter",
        json!({ "kinds": ["audio"] }),
    );
    assert_eq!(shown(&filtered), [3]);
    let wave = call(&mut world, "editor.seq_waveform", json!({ "track": "music" }));
    assert_eq!(wave["sound"], json!("chime"));
}

/// The timeline's key row and the curve key list must not share one accessible name.
#[test]
fn kib_editor_accessible_controls_timeline_key_name_differs_from_the_keys_list() {
    let sequence = three_tracks();
    let mark = MarkRef::Key(KeyRef { track: 0, index: 1 });
    let timeline = super::mark_row_name(&sequence, mark);
    let list = crate::seq_curve_panel::key_row_name("a", 1, 1.0);
    assert_ne!(
        timeline, list,
        "the timeline mark and the keys list repeat one accessible name"
    );
    let lower = timeline.to_ascii_lowercase();
    assert!(
        lower.contains("timeline") || lower.contains("mark"),
        "the timeline row names the surface it belongs to: {timeline}"
    );
    assert!(list.contains("key"), "the keys list keeps the key name: {list}");
}

fn call_seq_method(world: &mut World, name: &str, params: Value) -> Result<Value, RpcError> {
    let mut all = crate::seq_tracks::methods();
    all.extend(methods());
    let (_, handler) = all
        .into_iter()
        .find(|(schema, _)| schema.name == name)
        .unwrap_or_else(|| panic!("missing method {name}"));
    handler(world, &params)
}

fn synth_test_database() -> (
    regia_animation::motion_matching::MotionDatabase,
    regia_animation::skeleton::Skeleton,
    Vec<regia_animation::AnimationClip>,
) {
    use regia_animation::clip::{AnimationClip, JointTrack, TrackCurve};
    use regia_animation::motion_matching::{
        ClipAnnotation, ContactSettings, FeatureSchema, MotionClip, MotionDatabase, PoseJoint, TagTable,
    };
    use regia_animation::pose::translated;
    use regia_animation::skeleton::Skeleton;
    use regia_core::math::{Quat, Vec3};

    let skeleton = Skeleton::from_local_bind(
        vec!["root".into(), "foot_l".into(), "foot_r".into(), "head".into()],
        vec![None, Some(0), Some(0), Some(0)],
        vec![
            translated(Vec3::ZERO),
            translated(Vec3::new(-0.1, 0.0, 0.0)),
            translated(Vec3::new(0.1, 0.0, 0.0)),
            translated(Vec3::new(0.0, 1.6, 0.0)),
        ],
    )
    .expect("skeleton");

    let make_clip = |name: &str, speed: f32, head_y: f32| -> AnimationClip {
        let duration = 1.0;
        let times: Vec<f32> = (0..=60).map(|k| k as f32 / 60.0).collect();
        let mut clip = AnimationClip::empty(name, duration);
        clip.tracks.push(JointTrack {
            joint: 0,
            translations: TrackCurve::Animated {
                times: times.clone(),
                values: times.iter().map(|&t| Vec3::new(0.0, 0.0, speed * t)).collect(),
                exact_rotation: false,
            },
            rotations: TrackCurve::Static(Quat::IDENTITY),
            scales: TrackCurve::Static(Vec3::ONE),
        });
        for (joint, x, offset) in [(1u32, -0.1f32, 0.0f32), (2, 0.1, 0.5)] {
            clip.tracks.push(JointTrack {
                joint,
                translations: TrackCurve::Animated {
                    times: times.clone(),
                    values: times
                        .iter()
                        .map(|&t| {
                            let phase = (t + offset).rem_euclid(1.0);
                            let start = t - phase;
                            let pin = |s: f32| speed * (s + 0.25);
                            let z = if phase < 0.5 {
                                pin(start)
                            } else {
                                let u = (phase - 0.5) / 0.5;
                                pin(start) + (pin(start + 1.0) - pin(start)) * u
                            };
                            Vec3::new(x, 0.0, z - speed * t)
                        })
                        .collect(),
                    exact_rotation: false,
                },
                rotations: TrackCurve::Static(Quat::IDENTITY),
                scales: TrackCurve::Static(Vec3::ONE),
            });
        }
        clip.tracks.push(JointTrack {
            joint: 3,
            translations: TrackCurve::Static(Vec3::new(0.0, head_y, 0.0)),
            rotations: TrackCurve::Static(Quat::IDENTITY),
            scales: TrackCurve::Static(Vec3::ONE),
        });
        clip
    };

    let clips = vec![
        make_clip("idle", 0.0, 1.6),
        make_clip("walk", 1.5, 1.6),
        make_clip("run", 4.0, 1.5),
        make_clip("crouch_walk", 1.0, 0.9),
    ];
    let mut schema = FeatureSchema::new(0, vec![1, 2]);
    schema.pose_joints = vec![PoseJoint {
        joint: 3,
        position: true,
        velocity: false,
        weight: 1.0,
    }];
    schema.contacts = Some(ContactSettings::default());
    let sources: Vec<MotionClip<'_>> = clips
        .iter()
        .map(|clip| MotionClip { clip, looping: true })
        .collect();
    let mut db = MotionDatabase::build(&skeleton, &sources, schema).expect("db");
    let tags = TagTable::new(vec!["walk".into(), "run".into(), "crouch".into()]).expect("tags");
    let annotations = vec![
        ClipAnnotation {
            tags: 0,
            spans: Vec::new(),
        },
        ClipAnnotation {
            tags: 1 << 0,
            spans: Vec::new(),
        },
        ClipAnnotation {
            tags: 1 << 1,
            spans: Vec::new(),
        },
        ClipAnnotation {
            tags: 1 << 2,
            spans: Vec::new(),
        },
    ];
    db.annotate(tags, &annotations).expect("annotate");
    (db, skeleton, clips)
}

#[test]
fn kib_sequence_path_authoring_lane_and_state_exposed_on_timeline() {
    let (mut world, player) = world_with(Sequence {
        name: "intro".into(),
        fps: 30.0,
        ..Sequence::default()
    });
    let added = call_seq_method(
        &mut world,
        "editor.seq_track_edit",
        json!({
            "op": "add",
            "kind": "path",
            "name": "hero_path",
            "binding": "hero",
            "time": 0.0,
            "end": 4.0,
            "value": [0.0, 0.0, 6.0],
        }),
    )
    .expect("add path track");
    assert_eq!(added["applied"], json!(true));
    let seq = sequence(&world, player);
    assert_eq!(seq.tracks.len(), 1);
    assert_eq!(seq.tracks[0].property, "anim.synth_path");

    let state = call_seq_method(&mut world, "editor.seq_timeline_state", json!({})).expect("timeline state");
    assert_eq!(state["rows"][0]["path_lane"], json!(true));
    let lanes = state["path_lanes"].as_array().expect("path_lanes");
    assert_eq!(lanes.len(), 1);
    assert_eq!(lanes[0]["track"], json!("hero_path"));

    let path_state = call_seq_method(
        &mut world,
        "editor.seq_track_edit",
        json!({ "op": "path", "action": "state", "track": "hero_path" }),
    )
    .expect("path state");
    let verbs: Vec<&str> = path_state["verb_table"]["entries"]
        .as_array()
        .expect("verb entries")
        .iter()
        .filter_map(|e| e["verb"].as_str())
        .collect();
    assert!(verbs.contains(&"walk"));
    assert!(verbs.contains(&"run"));
    assert!(verbs.contains(&"crouch"));
    assert!(verbs.contains(&"turn"));

    // Drawing the timeline with a path track lane renders without panic.
    let ctx = egui::Context::default();
    frame(&ctx, &mut world, Vec::new(), egui::Modifiers::NONE);
}

#[test]
fn kib_sequence_path_authoring_speed_profile_verb_table_and_undo_roundtrip() {
    let (mut world, _player) = world_with(Sequence {
        name: "intro".into(),
        fps: 30.0,
        ..Sequence::default()
    });
    call_seq_method(
        &mut world,
        "editor.seq_track_edit",
        json!({ "op": "add", "kind": "path", "name": "hero_path", "binding": "hero" }),
    )
    .expect("add path track");

    let d0 = depth(&world);
    call_seq_method(
        &mut world,
        "editor.seq_track_edit",
        json!({
            "op": "path",
            "action": "set_speed_profile",
            "track": "hero_path",
            "value": [
                { "progress": 0.0, "speed": 1.2 },
                { "progress": 0.5, "speed": 2.0 },
                { "progress": 1.0, "speed": 1.2 },
            ],
        }),
    )
    .expect("set speed profile");
    assert_eq!(depth(&world), d0 + 1);

    // Invalid non-monotonic speed profile is refused and leaves state + undo unchanged.
    let bad_speed = call_seq_method(
        &mut world,
        "editor.seq_track_edit",
        json!({
            "op": "path",
            "action": "set_speed_profile",
            "track": "hero_path",
            "value": [
                { "progress": 0.5, "speed": 1.5 },
                { "progress": 0.2, "speed": 1.5 },
            ],
        }),
    )
    .expect_err("non-monotonic speed profile must be refused");
    assert_eq!(code(bad_speed), "synth_bad_speed_profile");
    assert_eq!(depth(&world), d0 + 1);

    // Typed verb table mutation + unknown verb refusal + undo/redo.
    call_seq_method(
        &mut world,
        "editor.seq_track_edit",
        json!({
            "op": "path",
            "action": "set_verb",
            "track": "hero_path",
            "name": "sneak",
            "payload": "crouch",
            "value": 0.9,
        }),
    )
    .expect("set verb");
    assert_eq!(depth(&world), d0 + 2);

    call_seq_method(
        &mut world,
        "editor.seq_track_edit",
        json!({
            "op": "path",
            "action": "add_verb_cue",
            "track": "hero_path",
            "time": 2.0,
            "name": "sneak",
        }),
    )
    .expect("add verb cue");
    assert_eq!(depth(&world), d0 + 3);

    let bad_cue = call_seq_method(
        &mut world,
        "editor.seq_track_edit",
        json!({
            "op": "path",
            "action": "add_verb_cue",
            "track": "hero_path",
            "time": 2.5,
            "name": "teleport",
        }),
    )
    .expect_err("unknown verb must be refused");
    assert_eq!(code(bad_cue), "synth_unknown_verb");
    assert_eq!(depth(&world), d0 + 3);

    assert!(undo_world(&mut world));
    let after_undo = call_seq_method(
        &mut world,
        "editor.seq_track_edit",
        json!({ "op": "path", "action": "state", "track": "hero_path" }),
    )
    .expect("state after undo");
    assert_eq!(after_undo["verbs"], json!([]));

    assert!(crate::command::redo_world(&mut world));
    let after_redo = call_seq_method(
        &mut world,
        "editor.seq_track_edit",
        json!({ "op": "path", "action": "state", "track": "hero_path" }),
    )
    .expect("state after redo");
    assert_eq!(after_redo["verbs"].as_array().map(Vec::len), Some(1));
    assert_eq!(after_redo["verbs"][0]["verb"], json!("sneak"));
}

#[test]
fn kib_sequence_path_authoring_saved_constraint_asset_roundtrip_and_refusal() {
    let project = regia_test_utils::unique_temp_dir("kib-seq-path-constraint");
    let (mut world, player) = world_with(Sequence {
        name: "intro".into(),
        fps: 30.0,
        ..Sequence::default()
    });
    world.insert_resource(EditorProject {
        root: Some(project.clone()),
    });
    call_seq_method(
        &mut world,
        "editor.seq_track_edit",
        json!({
            "op": "add",
            "kind": "path",
            "name": "hero_path",
            "binding": "hero",
            "time": 0.0,
            "end": 4.0,
            "value": [0.0, 0.0, 6.0],
        }),
    )
    .expect("add path track");
    call_seq_method(
        &mut world,
        "editor.seq_track_edit",
        json!({
            "op": "path",
            "action": "set_config",
            "track": "hero_path",
            "asset": "anim/hero.motiondb.ron",
            "name": "hero_intro",
            "value": { "seed": 42, "settings": { "beam_width": 6 } },
        }),
    )
    .expect("set config");
    call_seq_method(
        &mut world,
        "editor.seq_track_edit",
        json!({
            "op": "path",
            "action": "set_speed_profile",
            "track": "hero_path",
            "value": [{ "progress": 0.0, "speed": 1.5 }, { "progress": 1.0, "speed": 1.5 }],
        }),
    )
    .expect("set speed profile");
    call_seq_method(
        &mut world,
        "editor.seq_track_edit",
        json!({
            "op": "path",
            "action": "add_verb_cue",
            "track": "hero_path",
            "time": 2.0,
            "name": "crouch",
        }),
    )
    .expect("add verb cue");

    // Path traversal is refused without writing.
    let escape = call_seq_method(
        &mut world,
        "editor.seq_track_edit",
        json!({
            "op": "path",
            "action": "save_constraint",
            "track": "hero_path",
            "asset": "../escape.synth.ron",
        }),
    )
    .expect_err("escape path");
    assert_eq!(code(escape), "seq_path_bad_path");

    // Valid save writes the .synth.ron file atomically.
    call_seq_method(
        &mut world,
        "editor.seq_track_edit",
        json!({
            "op": "path",
            "action": "save_constraint",
            "track": "hero_path",
            "asset": "anim/synth/hero_intro.synth.ron",
        }),
    )
    .expect("save constraint");
    let saved_file = project.join("anim/synth/hero_intro.synth.ron");
    assert!(saved_file.is_file(), "constraint file written");

    // Mutate state, then reload from disk as one undo entry.
    call_seq_method(
        &mut world,
        "editor.seq_track_edit",
        json!({ "op": "path", "action": "set_speed_profile", "track": "hero_path", "value": [] }),
    )
    .expect("clear speed");
    let before_load_depth = depth(&world);
    call_seq_method(
        &mut world,
        "editor.seq_track_edit",
        json!({
            "op": "path",
            "action": "load_constraint",
            "track": "hero_path",
            "asset": "anim/synth/hero_intro.synth.ron",
        }),
    )
    .expect("load constraint");
    assert_eq!(depth(&world), before_load_depth + 1);
    let loaded = call_seq_method(
        &mut world,
        "editor.seq_track_edit",
        json!({ "op": "path", "action": "state", "track": "hero_path" }),
    )
    .expect("state");
    assert_eq!(loaded["seed"], json!(42));
    assert_eq!(
        loaded["speed_profile"]["points"].as_array().map(Vec::len),
        Some(2)
    );
    assert_eq!(loaded["verbs"][0]["verb"], json!("crouch"));
    assert_eq!(sequence(&world, player).tracks[0].name, "hero_path");

    // Corrupt version file is refused without mutating live state.
    std::fs::write(
        project.join("anim/synth/bad_ver.synth.ron"),
        "(version: 99, name: \"bad\", database: \"anim/hero.motiondb.ron\")",
    )
    .expect("write bad version");
    let bad_ver = call_seq_method(
        &mut world,
        "editor.seq_track_edit",
        json!({
            "op": "path",
            "action": "load_constraint",
            "track": "hero_path",
            "asset": "anim/synth/bad_ver.synth.ron",
        }),
    )
    .expect_err("bad version");
    assert_eq!(code(bad_ver), "synth_constraint_version");
    assert_eq!(depth(&world), before_load_depth + 1);

    let _ = std::fs::remove_dir_all(&project);
}

#[test]
fn kib_sequence_path_authoring_runtime_synthesis_preview_and_cooked_output() {
    use regia_animation::motion_matching::{LoadedMotionDatabase, MotionDatabases};

    let project = regia_test_utils::unique_temp_dir("kib-seq-path-synth");
    let (mut world, _player) = world_with(Sequence {
        name: "intro".into(),
        fps: 30.0,
        ..Sequence::default()
    });
    world.insert_resource(EditorProject {
        root: Some(project.clone()),
    });
    let (db, skeleton, clips) = synth_test_database();
    let mut dbs = MotionDatabases::default();
    dbs.insert(
        "anim/hero.motiondb.ron",
        LoadedMotionDatabase::built(db, skeleton, clips),
    );
    world.insert_resource(dbs);

    call_seq_method(
        &mut world,
        "editor.seq_track_edit",
        json!({
            "op": "add",
            "kind": "path",
            "name": "hero_path",
            "binding": "hero",
            "time": 1.0,
            "end": 5.0,
            "value": [0.0, 0.0, 6.0],
        }),
    )
    .expect("add path track");
    call_seq_method(
        &mut world,
        "editor.seq_track_edit",
        json!({
            "op": "path",
            "action": "set_config",
            "track": "hero_path",
            "asset": "anim/hero.motiondb.ron",
            "name": "hero_walk",
        }),
    )
    .expect("set config");
    call_seq_method(
        &mut world,
        "editor.seq_track_edit",
        json!({
            "op": "path",
            "action": "set_speed_profile",
            "track": "hero_path",
            "value": [{ "progress": 0.0, "speed": 1.5 }, { "progress": 1.0, "speed": 1.5 }],
        }),
    )
    .expect("set speed");
    call_seq_method(
        &mut world,
        "editor.seq_track_edit",
        json!({
            "op": "path",
            "action": "add_verb_cue",
            "track": "hero_path",
            "time": 2.0,
            "name": "crouch",
        }),
    )
    .expect("add crouch cue");

    let preview = call_seq_method(
        &mut world,
        "editor.seq_track_edit",
        json!({ "op": "path", "action": "preview", "track": "hero_path" }),
    )
    .expect("preview");
    assert_eq!(preview["written"], json!(false));
    assert_eq!(preview["path_offset"], json!(1.0));
    assert!(
        preview["report"]["max_path_error"]
            .as_f64()
            .is_some_and(|e| e <= 0.05),
        "{preview}"
    );
    assert_eq!(preview["report"]["key_poses"][0]["reached"], json!(true));
    assert!(!project.join("anim/synth/hero_walk.cooked").exists());

    let synth = call_seq_method(
        &mut world,
        "editor.seq_track_edit",
        json!({
            "op": "path",
            "action": "synthesize",
            "track": "hero_path",
            "payload": "anim/synth/hero_walk.cooked",
        }),
    )
    .expect("synthesize");
    assert_eq!(synth["written"], json!(true));
    let cooked_bytes = std::fs::read(project.join("anim/synth/hero_walk.cooked")).expect("cooked clip");
    let (_, cooked_clip) = regia_animation::cooked::load_cooked_clip(&cooked_bytes).expect("decode cooked");
    assert_eq!(cooked_clip.name, "hero_walk");
    assert!((cooked_clip.duration - 4.0).abs() < 1e-4);

    // An infeasible speed profile (25 m/s vs db top speed 4 m/s) refuses cleanly without writing.
    call_seq_method(
        &mut world,
        "editor.seq_track_edit",
        json!({
            "op": "path",
            "action": "set_speed_profile",
            "track": "hero_path",
            "value": [{ "progress": 0.0, "speed": 25.0 }, { "progress": 1.0, "speed": 25.0 }],
        }),
    )
    .expect("set fast speed");
    let infeasible = call_seq_method(
        &mut world,
        "editor.seq_track_edit",
        json!({
            "op": "path",
            "action": "synthesize",
            "track": "hero_path",
            "payload": "anim/synth/too_fast.cooked",
        }),
    )
    .expect_err("infeasible speed must refuse");
    assert_eq!(code(infeasible), "synth_infeasible");
    assert!(!project.join("anim/synth/too_fast.cooked").exists());

    let _ = std::fs::remove_dir_all(&project);
}

fn state_of(world: &mut World, params: Value) -> Value {
    seq_timeline_state(world, &params).expect("state")
}

/// Acceptance: `from` / `to` return that window only, with the index of each key, and a section
/// that reaches into the window whole.
#[test]
fn a_time_window_returns_only_what_is_inside_it() {
    let (mut world, player) = sections_world();
    {
        let mut player = world.get_mut::<SequencePlayer>(player).expect("player");
        let mut sequence = player.sequence().clone();
        sequence.markers = [("early", 0.25), ("inside", 1.75), ("late", 2.75)]
            .into_iter()
            .map(|(name, time)| regia_framework::sequencer::Marker {
                name: name.into(),
                time,
                payload: String::new(),
            })
            .collect();
        *player = SequencePlayer::new(sequence);
    }
    seq_keys(
        &mut world,
        &json!({ "op": "select", "keys": [{ "track": "a", "index": 0 }, { "track": "a", "index": 2 }] }),
    )
    .expect("select");
    let whole = state_of(&mut world, json!({}));
    assert_eq!(whole["window"], Value::Null, "no window asked for");
    assert_eq!(whole["rows"][0]["keys"], json!([0.0, 1.0, 2.0]));
    assert_eq!(whole["rows"][0]["key_indexes"], Value::Null);

    let part = state_of(&mut world, json!({ "from": 1.5, "to": 2.5 }));
    assert_eq!(part["window"], json!({ "from": 1.5, "to": 2.5 }));
    let rows = part["rows"].as_array().expect("rows");
    assert_eq!(rows.len(), 4, "every track keeps its row");
    assert_eq!(rows[0]["keys"], json!([2.0]));
    assert_eq!(rows[0]["key_indexes"], json!([2]));
    assert_eq!(rows[0]["key_count"], 3, "how many the track has");
    assert_eq!(rows[1]["keys"], json!([1.5]), "the ends are inside");
    assert_eq!(rows[2]["keys"], json!([2.5]));
    assert_eq!(rows[2]["key_indexes"], json!([1]));
    assert_eq!(rows[3]["sections"][0]["start"], 1.0);
    assert_eq!(rows[3]["sections"][0]["end"], 3.0);
    let names: Vec<&str> = part["markers"]
        .as_array()
        .expect("markers")
        .iter()
        .filter_map(|m| m["name"].as_str())
        .collect();
    assert_eq!(names, ["inside"]);
    assert_eq!(part["selection"].as_array().map(Vec::len), Some(1));
    assert_eq!(part["selection"][0]["index"], 2);
    assert_eq!(part["duration"], whole["duration"]);

    // One end open, and a window past everything.
    let head = state_of(&mut world, json!({ "to": 0.5 }));
    assert_eq!(head["window"], json!({ "from": null, "to": 0.5 }));
    assert_eq!(head["rows"][0]["keys"], json!([0.0]));
    assert_eq!(head["rows"][3]["sections"], json!([]));
    let past = state_of(&mut world, json!({ "from": 100.0 }));
    assert!(
        past["rows"]
            .as_array()
            .expect("rows")
            .iter()
            .all(|row| row["keys"] == json!([]) && row["sections"] == json!([])),
        "{past}"
    );
    for bad in [json!({ "from": 2.0, "to": 1.0 }), json!({ "from": "now" })] {
        let err = seq_timeline_state(&mut world, &bad).expect_err("refused");
        assert_eq!(err.code, regia_agent::protocol::INVALID_PARAMS, "{bad}");
    }
}

/// `editor.scroll_view` moves the timeline's tracks and time, and leaves the key selection as it is.
#[test]
fn scrolling_the_timeline_keeps_the_selection() {
    let tracks = (0..80)
        .map(|i| float_track(&format!("t{i}"), &[(0.0, 0.0), (120.0, 1.0)]))
        .collect();
    let (mut world, _) = world_with(Sequence {
        name: "long".into(),
        fps: 30.0,
        tracks,
        ..Sequence::default()
    });
    seq_keys(
        &mut world,
        &json!({ "op": "select", "keys": [{ "track": 3, "index": 0 }] }),
    )
    .expect("select");
    let ctx = egui::Context::default();
    let draw = |world: &mut World| {
        for _ in 0..3 {
            frame(&ctx, world, vec![], egui::Modifiers::NONE);
        }
    };
    draw(&mut world);
    let scroll = |world: &mut World, params: Value| {
        let (_, handler) = view_scroll::methods().remove(0);
        handler(world, &params).expect("scroll")
    };
    let start = scroll(&mut world, json!({ "view": "sequence_timeline" }));
    assert_eq!((&start["x"], &start["y"]), (&json!(0.0), &json!(0.0)));
    assert!(start["max_x"].as_f64() > Some(300.0), "{start}");
    assert!(start["max_y"].as_f64() > Some(300.0), "{start}");
    let selected = state_of(&mut world, json!({}))["selection"].clone();
    assert_eq!(selected.as_array().map(Vec::len), Some(1));

    let asked = scroll(
        &mut world,
        json!({ "view": "sequence_timeline", "x": 200, "y": 250 }),
    );
    assert_eq!(asked["queued"], true);
    draw(&mut world);
    let now = scroll(&mut world, json!({ "view": "sequence_timeline" }));
    assert_eq!(now["queued"], false, "applied");
    assert!((now["x"].as_f64().expect("x") - 200.0).abs() < 0.5, "{now}");
    assert!((now["y"].as_f64().expect("y") - 250.0).abs() < 0.5, "{now}");
    assert_eq!(state_of(&mut world, json!({}))["selection"], selected);
}

/// Acceptance: the waveform of a resampled clip matches the native source peaks and RMS
/// (not sinc-resampled playback overshoot), writes its disk cache atomically, and discards and
/// rebuilds a truncated cache file on read.
#[test]
fn resampled_clip_waveform_matches_source_peaks_and_discards_truncated_cache() {
    let dir = regia_test_utils::unique_temp_dir("seq_waveform_source_cache");
    let wav_path = dir.join("step_22k.wav");
    let source_rate = 22_050_u32;
    let source_frames = source_rate as usize;
    // Square wave at +/-0.8: source peak is exactly 0.8 and source RMS is 0.8, whereas sinc
    // resampling to 48 kHz overshoots past 0.85 due to Gibbs ringing.
    let source_samples: Vec<f32> = (0..source_frames)
        .map(|i| if (i / 32).is_multiple_of(2) { 0.8 } else { -0.8 })
        .collect();
    regia_audio::save_wav_f32_atomic(&wav_path, &source_samples, 1, source_rate)
        .expect("write 22.05 kHz source wav");

    // Confirm sinc resampling to 48 kHz playback rate does distort peak levels.
    let resampled_playback = regia_audio::resample_sinc(&source_samples, source_rate, 48_000);
    let playback_peak = resampled_playback
        .iter()
        .copied()
        .map(f32::abs)
        .fold(0.0_f32, f32::max);
    assert!(
        playback_peak > 0.85,
        "resampled playback should overshoot source peak 0.8 (got {playback_peak})"
    );

    let mut seq = three_tracks();
    seq.tracks.push(audio_track("music", &[(0.0, 1.0)]));
    if let Channel::Audio(sections) = &mut seq.tracks[3].keys {
        sections[0].sound = "step_22k.wav".into();
    }
    let (mut world, _player) = world_with(seq);
    world.insert_resource(crate::agent_ext::EditorProject {
        root: Some(dir.clone()),
    });

    // 1. Decode from source file through WaveCache: matches native 22_050 Hz source levels.
    let peaks = {
        let mut cache = waveform::WaveCache::default();
        let peaks = cache.load(&world, "step_22k.wav").expect("source peaks");
        assert_eq!(peaks.sample_rate, source_rate);
        assert_eq!(peaks.frames, source_frames);
        let (lo, hi) = peaks.range(0.0, 1.0).expect("range");
        assert!((lo - (-0.8)).abs() < 1.0e-5, "source min: {lo}");
        assert!((hi - 0.8).abs() < 1.0e-5, "source max: {hi}");
        let rms = peaks.rms_range(0.0, 1.0).expect("rms");
        assert!((rms - 0.8).abs() < 1.0e-4, "source rms: {rms}");
        assert_eq!(cache.cache_hits(), 0);
        assert_eq!(cache.cache_discards(), 0);
        peaks
    };

    // 2. Verify streaming SoundAsset also uses native source rate (not hardcoded 48 kHz).
    let streaming = regia_audio::SoundAsset::from_file_streaming(wav_path.to_string_lossy().into_owned())
        .expect("streaming asset");
    let stream_peaks = waveform::WavePeaks::from_source_asset(&streaming).expect("stream peaks");
    assert_eq!(stream_peaks.sample_rate, source_rate);
    assert_eq!(stream_peaks.range(0.0, 1.0), peaks.range(0.0, 1.0));

    // 3. Truncate the on-disk cache file and verify a fresh cache detects, discards and rebuilds.
    let cache_path = waveform::WaveCache::default()
        .cache_path_for(&world, "step_22k.wav")
        .expect("cache path");
    assert!(cache_path.is_file(), "atomic cache file was written");
    let full_bytes = std::fs::read(&cache_path).expect("read cache");
    assert!(full_bytes.len() > 64);
    std::fs::write(&cache_path, &full_bytes[..50]).expect("truncate cache");

    let mut after_trunc = waveform::WaveCache::default();
    let rebuilt = after_trunc
        .load(&world, "step_22k.wav")
        .expect("rebuilt after truncation");
    assert_eq!(after_trunc.cache_discards(), 1, "truncated cache discarded");
    assert_eq!(after_trunc.cache_hits(), 0);
    assert_eq!(rebuilt.range(0.0, 1.0), Some((-0.8, 0.8)));
    assert_eq!(
        std::fs::read(&cache_path).expect("rebuilt cache").len(),
        full_bytes.len(),
        "rebuilt cache has complete length"
    );

    // 4. Subsequent load hits the rebuilt atomic cache without re-decoding.
    let mut cached_read = waveform::WaveCache::default();
    let hit = cached_read.load(&world, "step_22k.wav").expect("cache hit");
    assert_eq!(cached_read.cache_hits(), 1);
    assert_eq!(cached_read.cache_discards(), 0);
    assert_eq!(hit.range(0.0, 1.0), Some((-0.8, 0.8)));

    let _ = std::fs::remove_dir_all(&dir);
}

/// Acceptance: a corrupt audio decode settles into an explicit error state within a bounded
/// number of steps instead of spinning, and a stalled worker settles deterministically at the
/// poll bound.
#[test]
fn decode_failure_settles_into_error_state_within_bounded_steps() {
    let dir = regia_test_utils::unique_temp_dir("seq_waveform_error_settle");
    std::fs::write(dir.join("corrupt.wav"), b"not a valid audio container").expect("corrupt file");

    let mut seq = three_tracks();
    seq.tracks.push(audio_track("music", &[(0.0, 1.0)]));
    if let Channel::Audio(sections) = &mut seq.tracks[3].keys {
        sections[0].sound = "corrupt.wav".into();
    }
    let (mut world, _player) = world_with(seq);
    world.insert_resource(crate::agent_ext::EditorProject {
        root: Some(dir.clone()),
    });
    world.init_resource::<SeqTimeline>();

    // Queue and run worker decode on corrupt file.
    {
        let cache = &mut world.resource_mut::<SeqTimeline>().waveforms;
        assert!(cache.get_or_queue("corrupt.wav").is_none());
        assert_eq!(cache.state("corrupt.wav"), Some(waveform::WaveState::Pending));
    }
    let started = {
        let mut cache = std::mem::take(&mut world.resource_mut::<SeqTimeline>().waveforms);
        let busy = cache.decode_next(&world);
        assert!(busy, "worker started");
        assert!(cache.wait_pending(), "worker finished");
        let settled = cache.state("corrupt.wav");
        assert!(
            matches!(settled, Some(waveform::WaveState::Failed(ref msg)) if !msg.is_empty()),
            "corrupt file must settle into Failed: {settled:?}"
        );
        assert_eq!(cache.decodes, 1);
        // Subsequent get_or_queue + decode_next do not spin or re-queue.
        assert!(cache.get_or_queue("corrupt.wav").is_none());
        assert!(!cache.decode_next(&world));
        assert_eq!(cache.decodes, 1);
        world.resource_mut::<SeqTimeline>().waveforms = cache;
        true
    };
    assert!(started);

    // Drawing a settled failed section paints the error bar instead of spinning blank.
    let track = {
        let mut t = audio_track("music", &[(0.0, 1.0)]);
        if let Channel::Audio(sections) = &mut t.keys {
            sections[0].sound = "corrupt.wav".into();
        }
        t
    };
    let view = TimeView {
        start: 0.0,
        pixels_per_second: 100.0,
    };
    let shapes = {
        let mut cache = std::mem::take(&mut world.resource_mut::<SeqTimeline>().waveforms);
        let n = painted_waveform_shapes(&mut cache, &track, &view);
        world.resource_mut::<SeqTimeline>().waveforms = cache;
        n
    };
    assert!(shapes > 0, "settled error renders an error indicator");

    // Agent surface reports settled failure when allow_error is true.
    let err_report = waveform::seq_waveform(&mut world, &json!({ "track": "music", "allow_error": true }))
        .expect("allow_error returns structured failure");
    assert_eq!(err_report["status"], json!("failed"));
    assert_eq!(err_report["settled"], json!(true));
    assert!(err_report["error"].as_str().is_some_and(|s| !s.is_empty()));

    // Deterministic bounded timeout settle for a stalled worker (no wall-clock sleep).
    let mut stalled = waveform::WaveCache::default();
    stalled.set_max_pending_polls(Some(3));
    stalled.plant_stalled_pending("hung.wav");
    assert_eq!(stalled.state("hung.wav"), Some(waveform::WaveState::Pending));
    assert!(stalled.decode_next(&world)); // poll 1
    assert_eq!(stalled.state("hung.wav"), Some(waveform::WaveState::Pending));
    assert!(stalled.decode_next(&world)); // poll 2
    assert_eq!(stalled.state("hung.wav"), Some(waveform::WaveState::Pending));
    assert!(stalled.decode_next(&world)); // poll 3 -> settles
    assert_eq!(
        stalled.state("hung.wav"),
        Some(waveform::WaveState::Failed("waveform decode timed out".into()))
    );
    assert!(!stalled.decode_next(&world), "settled timeout stops spinning");

    let _ = std::fs::remove_dir_all(&dir);
}

/// J/K/L shuttle keys step forward and reverse speeds (`1x -> 2x -> 4x`, `-1x -> -2x -> -4x`,
/// K pauses) and `editor.seq_transport` supports the `shuttle` operation.
#[test]
fn jkl_shuttle_steps_forward_and_reverse_speeds_and_transport_shuttle_op() {
    let (mut world, _player) = world_with(three_tracks());
    let out = seq_transport(&mut world, &json!({ "op": "play" })).expect("L1");
    assert_eq!(out["transport"]["rate"], json!(1.0));
    let out = seq_transport(&mut world, &json!({ "op": "play" })).expect("L2");
    assert_eq!(out["transport"]["rate"], json!(2.0));
    let out = seq_transport(&mut world, &json!({ "op": "play" })).expect("L3");
    assert_eq!(out["transport"]["rate"], json!(4.0));
    let out = seq_transport(&mut world, &json!({ "op": "pause" })).expect("K");
    assert_eq!(out["transport"]["playing"], json!(false));
    let out = seq_transport(&mut world, &json!({ "op": "reverse" })).expect("J1");
    assert_eq!(out["transport"]["rate"], json!(-1.0));
    let out = seq_transport(&mut world, &json!({ "op": "reverse" })).expect("J2");
    assert_eq!(out["transport"]["rate"], json!(-2.0));
    let out = seq_transport(&mut world, &json!({ "op": "reverse" })).expect("J3");
    assert_eq!(out["transport"]["rate"], json!(-4.0));

    let out = seq_transport(&mut world, &json!({ "op": "shuttle", "speed": 2.0 })).expect("shuttle 2x");
    assert_eq!(out["transport"]["rate"], json!(2.0));
    assert_eq!(out["transport"]["playing"], json!(true));
    let out = seq_transport(&mut world, &json!({ "op": "shuttle", "speed": 0.0 })).expect("shuttle pause");
    assert_eq!(out["transport"]["playing"], json!(false));
    let err =
        seq_transport(&mut world, &json!({ "op": "shuttle", "speed": 8.0 })).expect_err("speed out of range");
    assert_eq!(code(err), "seq_transport_bad_speed");
}

/// Clicks the text field that `find` picks, replaces its text with `typed` one character per
/// frame, and presses Enter.
fn type_into_field(
    ctx: &egui::Context,
    world: &mut World,
    typed: &str,
    find: impl Fn(&egui::accesskit::Node) -> bool,
) {
    use crate::canvas_keys::test_input::{frame, key, text};
    use egui::{Key, Modifiers};
    let size = [1200.0, 1600.0];
    let mut step = |events: Vec<egui::Event>| {
        frame(ctx, size, events, |ui| {
            egui::CentralPanel::default().show(ui, |ui| seq_timeline_panel(ui, world));
        })
    };
    step(vec![]);
    let tree = step(vec![]);
    let rect = tree
        .nodes
        .iter()
        .filter(|(_, n)| find(n))
        .find_map(|(_, n)| n.bounds())
        .expect("the field is drawn");
    let pos = egui::pos2(
        ((rect.x0 + rect.x1) / 2.0) as f32,
        ((rect.y0 + rect.y1) / 2.0) as f32,
    );
    step(vec![egui::Event::PointerMoved(pos)]);
    for pressed in [true, false] {
        step(vec![egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: Modifiers::NONE,
        }]);
    }
    step(vec![key(Key::A, Modifiers::COMMAND)]);
    for c in typed.chars() {
        step(vec![text(&c.to_string())]);
    }
    step(vec![]);
    step(vec![key(Key::Enter, Modifiers::NONE)]);
    step(vec![]);
}

/// The marker's name and payload fields keep what is typed across frames; Enter writes it as one
/// undo entry.
#[test]
fn marker_name_and_payload_fields_keep_the_typed_text() {
    let (mut world, player) = world_with(with_marker(three_tracks()));
    let before = sequence(&world, player).markers[0].clone();
    world.insert_resource(SeqTimeline {
        marker: Some(0),
        ..SeqTimeline::default()
    });
    let ctx = egui::Context::default();
    type_into_field(&ctx, &mut world, "cue", |n| n.label() == Some("Marker name"));
    assert_eq!(sequence(&world, player).markers[0].name, "cue");
    assert_eq!(depth(&world), 1);
    type_into_field(&ctx, &mut world, "boom", |n| n.label() == Some("Marker payload"));
    assert_eq!(sequence(&world, player).markers[0].payload, "boom");
    assert_eq!(depth(&world), 2);
    assert!(undo_world(&mut world) && undo_world(&mut world));
    assert_eq!(sequence(&world, player).markers[0], before);
}

/// The path section's database, clip and constraint asset fields keep what is typed across frames;
/// Enter writes it to the lane.
#[test]
fn path_section_text_fields_keep_the_typed_text() {
    let (mut world, player) = world_with(Sequence {
        name: "intro".into(),
        fps: 30.0,
        ..Sequence::default()
    });
    call_seq_method(
        &mut world,
        "editor.seq_track_edit",
        json!({
            "op": "add", "kind": "path", "name": "hero_path", "binding": "hero",
            "time": 0.0, "end": 4.0, "value": [0.0, 0.0, 6.0],
        }),
    )
    .expect("add path track");
    let ctx = egui::Context::default();
    let lane = |world: &World| {
        world
            .resource::<path_lane::SeqPathAuthoring>()
            .lane_or_default(player, "hero_path")
    };
    for (hint, typed) in [
        ("anim/hero.motiondb.ron", "anim/b.motiondb.ron"),
        ("synth", "stroll"),
        ("anim/synth/path.synth.ron", "anim/p.synth.ron"),
    ] {
        type_into_field(&ctx, &mut world, typed, |n| n.placeholder() == Some(hint));
    }
    let lane = lane(&world);
    assert_eq!(lane.asset.database, "anim/b.motiondb.ron");
    assert_eq!(lane.asset.name, "stroll");
    assert_eq!(lane.constraint_path, "anim/p.synth.ron");
}
