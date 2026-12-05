// SPDX-License-Identifier: MPL-2.0
//! Hover-hull tuning in the Vehicle Tuning panel (plan row mp-hover-tuning-panel, ADR-8685): the
//! hull, limits and flight forms, comment-keeping save, target bands, A/B probe runs, live Apply to a
//! running `DetHoverHull`, and the panel drawn headless. Counted fixed steps, no clock.

use std::path::Path;
use std::time::Duration;

use regia::framework::det_hover::{
    DetHoverHull, DetHoverId, DetHoverInput, DetHoverPlugin, DetHoverState, HoverHullAsset,
};
use regia_app::prelude::*;
use regia_detsim::hover::{FlightMode, HoverLimits, HoverParams};
use serde_json::{Value, json};

use super::*;

const HULL_PATH: &str = "assets/racer.hoverhull.ron";

fn project(tag: &str) -> std::path::PathBuf {
    let dir = regia_test_utils::unique_temp_dir(tag);
    std::fs::create_dir_all(dir.join("assets")).expect("assets dir");
    dir
}

fn world_with_project(dir: &Path) -> World {
    let mut world = World::new();
    world.insert_resource(crate::agent_ext::EditorProject {
        root: Some(dir.to_path_buf()),
    });
    world
}

fn reason(e: &RpcError) -> Option<String> {
    e.data
        .as_ref()
        .and_then(|d| d["reason"].as_str())
        .map(str::to_string)
}

fn call(world: &mut World, name: &str, params: Value) -> Result<Value, RpcError> {
    let list = methods();
    let handler = list
        .iter()
        .find(|(m, _)| m.name == name)
        .map(|(_, h)| *h)
        .unwrap_or_else(|| panic!("{name} is not registered"));
    handler(world, &params)
}

fn set(world: &mut World, field: &str, value: Value) -> Value {
    call(
        world,
        "editor.vehicle_tuning_set",
        json!({ "asset": "hoverhull", "field": field, "value": value }),
    )
    .unwrap_or_else(|e| panic!("set {field}: {e:?}"))
}

/// A hand-commented hull in the canonical layout, with a `limits` block, a flight mode and a note.
fn commented_hull() -> String {
    let asset = HoverHullAsset {
        format_version: 1,
        name: "racer".to_string(),
        params: HoverParams::DEFAULT_HULL,
        limits: Some(HoverLimits::DEFAULT),
        flight: Some("air_time".to_string()),
        notes: Some("artist note".to_string()),
    };
    let canonical = asset.to_ron().expect("canonical");
    let mut text = String::from("// racer hull: tuned by feel on the test track\n");
    for line in canonical.lines() {
        if line.trim_start().starts_with("max_forward_speed:") {
            text.push_str("        // top speed: keep under the track's 40 m/s\n");
        }
        if line.trim_start().starts_with("hop_apex_m:") {
            text.push_str("        // hop: clears a 2 m wall\n");
        }
        text.push_str(line);
        text.push('\n');
    }
    text
}

/// The row of `metric` in a run answer.
fn row<'a>(run: &'a Value, metric: &str) -> &'a Value {
    run["rows"]
        .as_array()
        .and_then(|rows| rows.iter().find(|r| r["metric"] == metric))
        .unwrap_or_else(|| panic!("no row {metric} in {run}"))
}

/// Acceptance: a `.hoverhull.ron` opens with its `params`, `limits` and flight mode as forms by
/// dotted path (each number with its unit and validator range), one undo step per edit, and saves
/// as v1 through the comment-keeping merge: the hand comments survive and the file reloads as the
/// edited hull.
#[test]
fn vehicle_tuning_opens_a_hoverhull_and_saves_it_with_comments() {
    let dir = project("vt-hover-comments");
    let mut world = world_with_project(&dir);
    let source = commented_hull();
    std::fs::write(dir.join(HULL_PATH), &source).expect("hull file");
    let v = call(
        &mut world,
        "editor.vehicle_tuning_open",
        json!({ "path": HULL_PATH }),
    )
    .expect("open");
    assert_eq!(v["opened"], "hoverhull");
    let hull = &v["hoverhull"];
    assert_eq!(hull["name"], "racer");
    assert_eq!(hull["flight"], "air_time");
    assert_eq!(hull["notes"], "artist note");
    assert_eq!(
        hull["limits"]["hop_apex_m"],
        f64::from(HoverLimits::DEFAULT.hop_apex_m)
    );
    assert_eq!(
        v["hover"]["pinned"]["digest"], hull["digest"],
        "the opened hull is pinned as A"
    );

    // The form rows: every params and limits number, with its unit and range.
    let state = call(
        &mut world,
        "editor.vehicle_tuning_state",
        json!({ "plots": true }),
    )
    .expect("state");
    let fields = state["hoverhull"]["fields"].as_array().expect("fields");
    assert_eq!(
        fields.len(),
        HoverParams::FIELD_RANGES.len() + HoverLimits::FIELD_RANGES.len()
    );
    let speed = fields
        .iter()
        .find(|f| f["path"] == "params.max_forward_speed")
        .expect("max_forward_speed row");
    assert_eq!(speed["unit"], "m/s");
    assert_eq!(speed["min"], 0.0);
    assert_eq!(speed["max"], 1000.0);
    assert!(fields.iter().all(|f| f["unit"] != ""), "every field has a unit");

    // One undo step per edit, over params, limits, flight and a band.
    set(&mut world, "params.max_forward_speed", json!(36.0));
    set(&mut world, "limits.hop_apex_m", json!(2.5));
    set(&mut world, "flight", json!("clamped"));
    let v = set(&mut world, "bands.accel.top_speed_m_s", json!([30.0, 40.0]));
    assert_eq!(v["hoverhull"]["undo_depth"], 4);
    assert_eq!(v["hoverhull"]["dirty"], true);
    assert_eq!(v["hoverhull"]["notes"], "artist note", "the free text is kept");
    assert_eq!(
        v["hoverhull"]["bands"]["accel.top_speed_m_s"],
        json!({ "min": 30.0, "max": 40.0 })
    );
    // A refused value changes nothing and names its field and code.
    let refused = call(
        &mut world,
        "editor.vehicle_tuning_set",
        json!({ "asset": "hoverhull", "field": "limits.hop_land_keep", "value": 3.0 }),
    )
    .expect_err("hop_land_keep above 1");
    assert_eq!(reason(&refused).as_deref(), Some("out_of_range"));
    let bad_flight = call(
        &mut world,
        "editor.vehicle_tuning_set",
        json!({ "asset": "hoverhull", "field": "flight", "value": "glide" }),
    )
    .expect_err("no such flight mode");
    assert_eq!(reason(&bad_flight).as_deref(), Some("bad_flight"));
    let bad_band = call(
        &mut world,
        "editor.vehicle_tuning_set",
        json!({ "asset": "hoverhull", "field": "bands.accel.lap_time", "value": [1.0, 2.0] }),
    )
    .expect_err("not a measured number");
    assert_eq!(reason(&bad_band).as_deref(), Some("vehicle_tuning_bad_band"));
    let inverted = call(
        &mut world,
        "editor.vehicle_tuning_set",
        json!({ "asset": "hoverhull", "field": "bands.hop.hop_apex_m", "value": [3.0, 1.0] }),
    )
    .expect_err("min above max");
    assert_eq!(reason(&inverted).as_deref(), Some("vehicle_tuning_bad_band"));
    let v = call(&mut world, "editor.vehicle_tuning_state", Value::Null).expect("state");
    assert_eq!(v["hoverhull"]["undo_depth"], 4, "refusals add no step");

    let saved = call(
        &mut world,
        "editor.vehicle_tuning_save",
        json!({ "asset": "hoverhull" }),
    )
    .expect("save");
    assert_eq!(saved["comments_kept"], true, "{saved}");
    let text = std::fs::read_to_string(dir.join(HULL_PATH)).expect("saved file");
    for comment in [
        "// racer hull: tuned by feel on the test track",
        "// top speed: keep under the track's 40 m/s",
        "// hop: clears a 2 m wall",
    ] {
        assert!(text.contains(comment), "{comment} kept:\n{text}");
    }
    let back = HoverHullAsset::from_ron(&text).expect("reload");
    assert_eq!(back.format_version, 1);
    assert_eq!(back.params.max_forward_speed, 36.0);
    assert_eq!(back.limits.map(|l| l.hop_apex_m), Some(2.5));
    assert_eq!(back.flight.as_deref(), Some("clamped"));
    let notes = back.notes.clone().unwrap_or_default();
    assert!(notes.starts_with("artist note"), "{notes}");
    let v = call(&mut world, "editor.vehicle_tuning_state", Value::Null).expect("state");
    assert_eq!(v["hoverhull"]["dirty"], false, "saved");
    // The bands came back from the file's notes.
    let mut again = world_with_project(&dir);
    let v = call(
        &mut again,
        "editor.vehicle_tuning_open",
        json!({ "path": HULL_PATH }),
    )
    .expect("reopen");
    assert_eq!(v["hoverhull"]["notes"], "artist note");
    assert_eq!(
        v["hoverhull"]["bands"]["accel.top_speed_m_s"],
        json!({ "min": 30.0, "max": 40.0 })
    );

    // Undo walks back one edit at a time; `limits: null` hands the limits to the host.
    let v = call(
        &mut world,
        "editor.vehicle_tuning_undo",
        json!({ "asset": "hoverhull" }),
    )
    .expect("undo");
    assert!(v["hoverhull"]["bands"].as_object().is_some_and(|b| b.is_empty()));
    assert_eq!(v["hoverhull"]["flight"], "clamped");
    let v = set(&mut world, "limits", Value::Null);
    assert!(v["hoverhull"]["limits"].is_null());
    let _ = std::fs::remove_dir_all(&dir);
}

/// A drag over a limits number is one undo step however many frames it lasts.
#[test]
fn a_hover_drag_is_one_undo_step() {
    let dir = project("vt-hover-drag");
    let mut world = world_with_project(&dir);
    call(
        &mut world,
        "editor.vehicle_tuning_open",
        json!({ "path": HULL_PATH, "create": true }),
    )
    .expect("create");
    let mut panel = world.resource_mut::<VehicleTuning>();
    let doc = &mut panel.others.hoverhull;
    for apex in [2.1, 2.2, 2.3, 2.4] {
        doc.set("limits.hop_apex_m", json!(apex), true).expect("drag");
    }
    doc.end_drag();
    doc.set("params.ride_height", json!(1.7), false).expect("edit");
    assert_eq!(doc.undo.len(), 2, "the drag and the edit");
    assert!(doc.undo());
    assert!(doc.undo());
    assert_eq!(
        doc.current().expect("open").limits,
        None,
        "back to the file's (no block)"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// Acceptance: raising `max_forward_speed` raises B's measured top speed, while the pinned A column
/// does not change; the bands judge each column, and `pin_a` makes the edited hull the new A.
#[test]
fn a_field_edit_changes_the_probe_numbers() {
    let dir = project("vt-hover-probe");
    let mut world = world_with_project(&dir);
    call(
        &mut world,
        "editor.vehicle_tuning_open",
        json!({ "path": HULL_PATH, "create": true }),
    )
    .expect("create");
    let first = call(
        &mut world,
        "editor.vehicle_tuning_run",
        json!({ "asset": "hoverhull", "script": "accel" }),
    )
    .expect("run before");
    let before = &first["runs"][0];
    assert_eq!(before["script"], "accel");
    let top_a0 = row(before, "accel.top_speed_m_s")["a"].as_f64().expect("a top");
    let top_b0 = row(before, "accel.top_speed_m_s")["b"].as_f64().expect("b top");
    assert_eq!(top_a0, top_b0, "unedited: A and B are the same hull");
    assert_eq!(first["pinned_digest"], first["edited_digest"]);

    let cap = HoverParams::DEFAULT_HULL.max_forward_speed + 15.0;
    set(&mut world, "params.max_forward_speed", json!(cap));
    set(
        &mut world,
        "bands.accel.top_speed_m_s",
        json!([top_b0 + 5.0, null]),
    );
    let second = call(
        &mut world,
        "editor.vehicle_tuning_run",
        json!({ "asset": "hoverhull", "script": "accel", "label": "faster" }),
    )
    .expect("run after");
    let after = &second["runs"][0];
    assert_eq!(after["label"], "faster");
    let speed = row(after, "accel.top_speed_m_s");
    let top_a1 = speed["a"].as_f64().expect("a top");
    let top_b1 = speed["b"].as_f64().expect("b top");
    assert_eq!(top_a1, top_a0, "the A column does not change");
    assert!(top_b1 > top_b0 + 5.0, "top speed rose: {top_b0} -> {top_b1}");
    assert_eq!(speed["a_in_band"], false);
    assert_eq!(speed["b_in_band"], true);
    assert!(speed["delta"].as_f64().is_some_and(|d| d > 5.0));
    assert_ne!(second["pinned_digest"], second["edited_digest"]);

    // The state shows both runs against the band as it is now, and their traces with `plots`.
    let state = call(
        &mut world,
        "editor.vehicle_tuning_state",
        json!({ "plots": true }),
    )
    .expect("state");
    let runs = state["hover"]["runs"].as_array().expect("runs");
    assert_eq!(runs.len(), 2);
    assert_eq!(row(&runs[0], "accel.top_speed_m_s")["b_in_band"], false);
    let trace_b = runs[1]["trace_b"].as_array().expect("trace");
    assert!(
        !trace_b.is_empty() && trace_b.len() <= 361,
        "thinned to 360 samples and the last"
    );
    let peak = trace_b
        .iter()
        .filter_map(|s| s["speed"].as_f64())
        .fold(0.0_f64, f64::max);
    assert!(peak > top_b0, "the trace shows the faster drive");

    // `pin_a`: the edited hull becomes A, and A and B agree again.
    let pinned = call(
        &mut world,
        "editor.vehicle_tuning_run",
        json!({ "asset": "hoverhull", "script": "accel", "pin_a": true }),
    )
    .expect("pin");
    let speed = row(&pinned["runs"][0], "accel.top_speed_m_s");
    assert_eq!(speed["a"], speed["b"]);
    assert_eq!(speed["a"].as_f64(), Some(top_b1));

    // `all` runs every probe script and the feel rig, one run each.
    let all = call(
        &mut world,
        "editor.vehicle_tuning_run",
        json!({ "asset": "hoverhull" }),
    )
    .expect("all");
    let names: Vec<&str> = all["runs"]
        .as_array()
        .expect("runs")
        .iter()
        .filter_map(|r| r["script"].as_str())
        .collect();
    assert_eq!(names, ["accel", "brake", "turn", "hop", "crest", "feel"]);
    let feel = &all["runs"][5];
    assert!(
        row(feel, "feel.cruise_m_s")["b"]
            .as_f64()
            .is_some_and(|c| (c - f64::from(cap)).abs() < 1e-3)
    );
    let bad = call(
        &mut world,
        "editor.vehicle_tuning_run",
        json!({ "asset": "hoverhull", "script": "skidpad" }),
    )
    .expect_err("not a hover script");
    assert_eq!(reason(&bad).as_deref(), Some("vehicle_tuning_bad_script"));
    let _ = std::fs::remove_dir_all(&dir);
}

const FRAME_60: Duration = Duration::from_nanos(16_666_667);

/// Acceptance: Apply writes the edited hull into a `DetHoverHull` already stepping in a play world at
/// the editor's next pump: the same entity, its state untouched by the Apply, and from then on it
/// steps the new numbers (it runs past the old speed cap) without a respawn.
#[test]
fn apply_reaches_a_running_det_hover_hull_without_respawn() {
    let dir = project("vt-hover-apply");
    let mut world = world_with_project(&dir);
    call(
        &mut world,
        "editor.vehicle_tuning_open",
        json!({ "path": HULL_PATH, "create": true }),
    )
    .expect("create");
    let not_playing = call(
        &mut world,
        "editor.vehicle_tuning_apply",
        json!({ "asset": "hoverhull" }),
    )
    .expect_err("no play session");
    assert_eq!(
        reason(&not_playing).as_deref(),
        Some("vehicle_tuning_not_playing")
    );

    // The play world: one hull on the plugin, full throttle, stepped by fixed ticks.
    let mut app = App::new();
    app.add_plugins(DetHoverPlugin);
    enable_fixed_step(&mut app, 60.0);
    app.insert_resource(TimeUpdateStrategy::ManualDuration(FRAME_60));
    let old = HoverParams::DEFAULT_HULL;
    let entity = app
        .world_mut()
        .spawn((
            DetHoverHull::new(old, HoverLimits::DEFAULT, FlightMode::AirTime),
            DetHoverId(1),
            DetHoverState::at_rest([0.0, 0.0, 0.0], 0.0, &old),
            DetHoverInput {
                throttle: 1.0,
                ..DetHoverInput::default()
            },
        ))
        .id();
    for _ in 0..600 {
        app.update();
    }
    let fwd = |app: &App| {
        let s = app.world().get::<DetHoverState>(entity).expect("state").0;
        s.state.velocity[2]
    };
    let before = app.world().get::<DetHoverState>(entity).expect("state").0;
    assert!(before.pos[2] > 10.0, "the hull is running: {before:?}");
    assert!(fwd(&app) <= old.max_forward_speed + 1e-3, "held by the old cap");

    let cap = old.max_forward_speed * 2.0;
    set(&mut world, "params.max_forward_speed", json!(cap));
    set(&mut world, "flight", json!("clamped"));
    world.insert_resource(crate::pie::PieStatus {
        mode: Some(crate::pie::PlayMode::Playing),
        ..Default::default()
    });
    let queued = call(
        &mut world,
        "editor.vehicle_tuning_apply",
        json!({ "asset": "hoverhull" }),
    )
    .expect("queue");
    assert_eq!(queued["queued"], true);
    assert_eq!(queued["asset"], "hoverhull");
    {
        let mut panel = world.resource_mut::<VehicleTuning>();
        pump_world(&mut panel, Some(app.world_mut()));
    }
    let state = call(&mut world, "editor.vehicle_tuning_state", Value::Null).expect("state");
    let answer = &state["hover"]["last_apply"];
    assert_eq!(answer["ok"], true, "{answer}");
    assert_eq!(answer["answer"]["entity"], entity.to_bits());
    assert_eq!(answer["answer"]["respawned"], false);
    assert_eq!(answer["answer"]["limits"], "kept", "the file has no limits block");
    assert_eq!(state["hover"]["apply_pending"], false);

    let hull = *app.world().get::<DetHoverHull>(entity).expect("hull");
    assert_eq!(hull.params.max_forward_speed, cap);
    assert_eq!(hull.flight, FlightMode::Clamped);
    assert_eq!(hull.limits, HoverLimits::DEFAULT);
    let applied = app.world().get::<DetHoverState>(entity).expect("state").0;
    assert_eq!(
        format!("{applied:?}"),
        format!("{before:?}"),
        "the Apply moved nothing"
    );
    let mut hulls = app.world_mut().query::<&DetHoverHull>();
    assert_eq!(hulls.iter(app.world()).count(), 1, "no second hull");

    for _ in 0..1800 {
        app.update();
    }
    let later = app.world().get::<DetHoverState>(entity).expect("state").0;
    assert!(later.pos[2] > before.pos[2], "it carried on from where it was");
    assert!(
        fwd(&app) > old.max_forward_speed + 1.0,
        "it steps the new cap: {} m/s",
        fwd(&app)
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// The headless panel through the agent: open, set, run and save a hull, then draw the panel with
/// its forms, A/B table and plots for a few frames; drawing changes nothing.
#[test]
fn the_hover_section_draws_headless_through_the_agent() {
    let dir = project("vt-hover-panel");
    let mut world = world_with_project(&dir);
    call(
        &mut world,
        "editor.vehicle_tuning_open",
        json!({ "path": HULL_PATH, "create": true }),
    )
    .expect("open");
    set(&mut world, "params.thrust_accel", json!(18.0));
    set(&mut world, "bands.turn.turn_radius_m", json!([null, 40.0]));
    call(
        &mut world,
        "editor.vehicle_tuning_run",
        json!({ "asset": "hoverhull", "script": "turn" }),
    )
    .expect("run");
    let saved = call(
        &mut world,
        "editor.vehicle_tuning_save",
        json!({ "asset": "hoverhull" }),
    )
    .expect("save");
    assert_eq!(saved["written"], HULL_PATH);

    let ctx = egui::Context::default();
    for _ in 0..3 {
        let raw = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(640.0, 1400.0),
            )),
            ..Default::default()
        };
        let mut output = ctx.run_ui(raw, |ui| {
            crate::vehicle_tuning_panel::vehicle_tuning_panel(ui, &mut world)
        });
        output.textures_delta.clear();
        assert!(!ctx.tessellate(output.shapes, output.pixels_per_point).is_empty());
    }
    let state = call(&mut world, "editor.vehicle_tuning_state", Value::Null).expect("state");
    assert_eq!(state["hoverhull"]["undo_depth"], 2, "drawing changes nothing");
    assert_eq!(state["hoverhull"]["dirty"], false);
    assert_eq!(
        state["hover"]["runs"].as_array().map(Vec::len),
        Some(1),
        "drawing runs nothing"
    );
    assert_eq!(
        row(&state["hover"]["runs"][0], "turn.turn_radius_m")["band"],
        json!({ "min": null, "max": 40.0 })
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// The guard the hover section's Run, Pin and Apply buttons go through: egui may draw one editor
/// frame's UI twice, and a click seen in both passes acts once (`cumulative_frame_nr`).
#[test]
fn hover_panel_actions_run_once_per_frame() {
    let mut hover = hover::HoverTuning::default();
    assert!(hover.once(41));
    assert!(!hover.once(41), "the same frame drawn again acts once");
    assert!(hover.once(42));
    // Drawn twice in one frame with a run recorded: the second pass adds nothing.
    let hull = HoverHullAsset {
        format_version: 1,
        name: "g".to_string(),
        params: HoverParams::DEFAULT_HULL,
        limits: None,
        flight: None,
        notes: None,
    };
    for _ in 0..2 {
        if hover.once(43) {
            hover.run(
                &hull,
                &[hover::HoverScript::Probe(
                    regia::framework::det_hover::probe::ProbeScript::Hop,
                )],
                None,
            );
        }
    }
    assert_eq!(hover.runs.len(), 1);
}

/// Bands round-trip through the notes text exactly, beside the free text, and a note without a
/// bands block has none.
#[test]
fn hover_bands_round_trip_through_notes() {
    let mut bands = std::collections::BTreeMap::new();
    bands.insert(
        "accel.time_to_90_s".to_string(),
        hover::Band {
            min: None,
            max: Some(4.25),
        },
    );
    bands.insert(
        "feel.slide_keep".to_string(),
        hover::Band {
            min: Some(0.1),
            max: Some(0.7),
        },
    );
    let notes = hover::join_notes("line one\nline two", &bands).expect("notes");
    assert!(notes.contains(hover::BANDS_HEADER));
    let (text, back) = hover::split_notes(Some(&notes));
    assert_eq!(text, "line one\nline two");
    assert_eq!(back, bands);
    assert_eq!(hover::split_notes(Some("just a note")).1.len(), 0);
    assert_eq!(hover::join_notes("", &std::collections::BTreeMap::new()), None);
    for key in bands.keys() {
        assert!(hover::is_band_key(key));
    }
    assert!(!hover::is_band_key("accel.stop_time_s"));
}

/// The user's own note may contain the `[tuning bands]` line, and a line the parser does not
/// understand must still be in the file after a round trip. Setting `notes` to the text `state`
/// reports (the free text before the header) and saving is that round trip: the prose, a malformed
/// line and a hostile extra-dot range are the user's, and none of them may disappear or be reread
/// as a different band. `split_notes` must not panic on the hostile lines.
#[test]
fn user_notes_that_look_like_the_bands_block_survive_a_round_trip() {
    let user = "\
artist note

[tuning bands]
these are my words, not a machine block
accel.top_speed_m_s = 30 .. 40
accel.time_to_90_s = 1...5
brake.stop_time_s = nan .. 1
feel.slide_keep = no .. 1
= 1 .. 2
";
    // Hostile and malformed lines are not a panic by themselves.
    let _ = hover::split_notes(Some(user));
    let dir = project("vt-hover-notes-keep");
    let mut world = world_with_project(&dir);
    let asset = HoverHullAsset {
        format_version: 1,
        name: "racer".to_string(),
        params: HoverParams::DEFAULT_HULL,
        limits: None,
        flight: None,
        notes: Some(user.to_string()),
    };
    std::fs::write(dir.join(HULL_PATH), asset.to_ron().expect("hull text")).expect("hull file");
    call(
        &mut world,
        "editor.vehicle_tuning_open",
        json!({ "path": HULL_PATH }),
    )
    .expect("open");
    let state = call(&mut world, "editor.vehicle_tuning_state", Value::Null).expect("state");
    let shown = state["hoverhull"]["notes"].as_str().unwrap_or("").to_string();
    // What an agent writes back after reading `state`: the free text it was shown.
    set(&mut world, "notes", json!(shown));
    call(
        &mut world,
        "editor.vehicle_tuning_save",
        json!({ "asset": "hoverhull" }),
    )
    .expect("save");
    let text = std::fs::read_to_string(dir.join(HULL_PATH)).expect("saved");
    let back = HoverHullAsset::from_ron(&text).expect("reload");
    let notes = back.notes.unwrap_or_default();
    assert!(
        notes.contains("these are my words, not a machine block"),
        "the user's own text after the header was dropped:\n{notes}"
    );
    assert!(
        notes.contains("1...5"),
        "a malformed range was rewritten as a different band:\n{notes}"
    );
    assert!(
        notes.contains("no .. 1"),
        "a line that is not a band was dropped:\n{notes}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// `number_row` treated the frame a drag starts as the end of a drag, and `apply_edits` ran
/// `end_drag` after `set`. `DragValue` senses click and drag, so that frame is also the first
/// frame the value moves. The rest of the gesture must still be the same undo step.
///
/// The frames go through the panel's own frame step (`apply_edits` with the frame's
/// `DragMarks`), which is where the step was closed: the review's first version called
/// `set`/`end_drag` on the document in the old panel's order, and a document that merged that
/// sequence would also merge two separate drags of one field (ADR-8722).
#[test]
fn a_drag_that_moves_on_its_start_frame_is_one_undo_step() {
    use crate::vehicle_tuning_panel::{DragMarks, apply_edits};
    let dir = project("vt-hover-drag-start");
    let mut world = world_with_project(&dir);
    call(
        &mut world,
        "editor.vehicle_tuning_open",
        json!({ "path": HULL_PATH, "create": true }),
    )
    .expect("create");
    let mut panel = world.resource_mut::<VehicleTuning>();
    let doc = &mut panel.others.hoverhull;
    // Start frame: the value changed and the drag started (the widget is being dragged).
    let start = DragMarks {
        stopped: false,
        dragging: true,
    };
    apply_edits(
        doc,
        vec![("limits.hop_apex_m".to_string(), json!(2.1), true)],
        start,
    );
    // Later frame of the same gesture, released at the end (`drag_stopped`).
    let stop = DragMarks {
        stopped: true,
        dragging: false,
    };
    apply_edits(
        doc,
        vec![("limits.hop_apex_m".to_string(), json!(2.4), true)],
        stop,
    );
    assert_eq!(
        doc.undo.len(),
        1,
        "one drag was split: the start frame closed the step, so the rest began another"
    );
    assert!(doc.undo(), "the drag undoes");
    assert_eq!(
        doc.current().expect("open").limits,
        None,
        "one undo restores the file's limits"
    );
    assert_eq!(doc.redo.len(), 1, "the drag redoes as one step");
    let _ = std::fs::remove_dir_all(&dir);
}

/// The hostile notes of the review, with CRLF line endings, a well-formed band written loosely
/// and an inverted band: opening and saving, and setting `notes` to the text `state` shows, leave
/// the saved file byte for byte (ADR-8722).
#[test]
fn hostile_notes_keep_the_file_bytes_through_open_set_and_save() {
    let user = "artist note  \r\n\r\n[tuning bands]\r\nthese are my words, not a machine block\r\naccel.top_speed_m_s = 30 .. 40\r\naccel.time_to_90_s = 1...5\r\nbrake.stop_time_s = nan .. 1\r\nhop.hop_apex_m = 3 .. 2\r\n= 1 .. 2\r\n";
    let dir = project("vt-hover-notes-bytes");
    let mut world = world_with_project(&dir);
    let asset = HoverHullAsset {
        format_version: 1,
        name: "racer".to_string(),
        params: HoverParams::DEFAULT_HULL,
        limits: None,
        flight: None,
        notes: Some(user.to_string()),
    };
    let file = asset.to_ron().expect("hull text");
    std::fs::write(dir.join(HULL_PATH), &file).expect("hull file");
    let save = |world: &mut World| {
        call(
            world,
            "editor.vehicle_tuning_save",
            json!({ "asset": "hoverhull" }),
        )
        .expect("save");
        std::fs::read_to_string(dir.join(HULL_PATH)).expect("saved")
    };
    call(
        &mut world,
        "editor.vehicle_tuning_open",
        json!({ "path": HULL_PATH }),
    )
    .expect("open");
    assert_eq!(save(&mut world), file, "open + save changed the file");
    let state = call(&mut world, "editor.vehicle_tuning_state", Value::Null).expect("state");
    let hull = &state["hoverhull"];
    assert_eq!(hull["notes"], "artist note");
    // Only the well-formed band is a band; the rest is listed as kept.
    let bands = hull["bands"].as_object().expect("bands");
    assert_eq!(bands.len(), 1, "{bands:?}");
    assert_eq!(bands["accel.top_speed_m_s"]["min"], 30.0);
    let unread: Vec<&str> = hull["bands_unread"]
        .as_array()
        .expect("bands_unread")
        .iter()
        .filter_map(Value::as_str)
        .collect();
    assert_eq!(
        unread,
        [
            "these are my words, not a machine block",
            "accel.time_to_90_s = 1...5",
            "brake.stop_time_s = nan .. 1",
            "hop.hop_apex_m = 3 .. 2",
            "= 1 .. 2",
        ]
    );
    let shown = hull["notes"].as_str().unwrap_or("").to_string();
    set(&mut world, "notes", json!(shown));
    assert_eq!(save(&mut world), file, "setting the shown notes changed the file");
    let _ = std::fs::remove_dir_all(&dir);
}

/// A band edit rewrites only the band's own line: the prose, a malformed line, an inverted range
/// and the line endings stay; a new band goes after the last band line; clearing it gives the notes
/// back byte for byte; a malformed line of the same key is never taken for the band.
#[test]
fn a_band_edit_changes_only_its_own_line() {
    let user = "artist note\r\n\r\n[tuning bands]\r\nmy words\r\naccel.top_speed_m_s = 30 .. 40\r\naccel.time_to_90_s = 1...5\r\nhop.hop_apex_m = 3 .. 2\r\n";
    let dir = project("vt-hover-band-line");
    let mut world = world_with_project(&dir);
    let asset = HoverHullAsset {
        format_version: 1,
        name: "racer".to_string(),
        params: HoverParams::DEFAULT_HULL,
        limits: None,
        flight: None,
        notes: Some(user.to_string()),
    };
    std::fs::write(dir.join(HULL_PATH), asset.to_ron().expect("hull text")).expect("hull file");
    call(
        &mut world,
        "editor.vehicle_tuning_open",
        json!({ "path": HULL_PATH }),
    )
    .expect("open");
    let notes = |world: &mut World| {
        let panel = world.resource::<VehicleTuning>();
        let doc = &panel.others.hoverhull;
        doc.current().expect("open").notes.clone().unwrap_or_default()
    };
    // Rewrite the existing band in place.
    set(&mut world, "bands.accel.top_speed_m_s", json!([32.0, 40.0]));
    assert_eq!(
        notes(&mut world),
        user.replace(
            "accel.top_speed_m_s = 30 .. 40",
            "accel.top_speed_m_s = 32.0 .. 40.0"
        )
    );
    // A key whose only line is malformed gets a new band line; the malformed line stays.
    set(&mut world, "bands.accel.time_to_90_s", json!([null, 5.0]));
    let with_new = notes(&mut world);
    assert_eq!(
        with_new,
        user.replace(
            "accel.top_speed_m_s = 30 .. 40\r\n",
            "accel.top_speed_m_s = 32.0 .. 40.0\r\naccel.time_to_90_s =  .. 5.0\r\n"
        )
    );
    // Clearing it removes exactly that line.
    set(&mut world, "bands.accel.time_to_90_s", Value::Null);
    assert_eq!(
        notes(&mut world),
        user.replace(
            "accel.top_speed_m_s = 30 .. 40",
            "accel.top_speed_m_s = 32.0 .. 40.0"
        )
    );
    // Setting a band to the value it has changes nothing (no rewrite into canonical form).
    let before = notes(&mut world);
    set(&mut world, "bands.accel.top_speed_m_s", json!([32.0, 40.0]));
    assert_eq!(notes(&mut world), before);
    // Clearing the last band keeps the block: its other lines are the user's.
    set(&mut world, "bands.accel.top_speed_m_s", Value::Null);
    let cleared = notes(&mut world);
    assert!(cleared.contains("my words\r\n") && cleared.contains("1...5") && cleared.contains("3 .. 2"));
    assert!(!cleared.contains("top_speed"));
    // A free-text edit keeps the block byte for byte.
    set(&mut world, "notes", json!("new prose"));
    let edited = notes(&mut world);
    let block_at = cleared.find("[tuning bands]").expect("block");
    let edited_at = edited.find("[tuning bands]").expect("block");
    assert_eq!(&edited[edited_at..], &cleared[block_at..]);
    assert!(
        edited.starts_with("new prose\r\n\r\n[tuning bands]"),
        "{edited:?}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// The strict band form: a measured key, plain finite numbers, at least one end, min ≤ max; the
/// first line of a key counts; a band added to plain notes and cleared again gives the notes back.
#[test]
fn only_strict_band_lines_are_bands() {
    let (text, bands) = hover::split_notes(Some(
        "prose\n[tuning bands]\naccel.time_to_90_s = 1...5\naccel.top_speed_m_s = .5 .. 1\nbrake.stop_time_s = 1. .. 2\nhop.hop_apex_m = 1e0 .. 2E+0\nhop.hop_air_s = 0.5 ..\nhop.hop_air_s = 0.1 .. 0.2\nhop.nope = 1 .. 2\ncrest.crest_air_s = ..\ncrest.crest_peak_m = inf .. 1\n",
    ));
    assert_eq!(text, "prose");
    let keys: Vec<&str> = bands.keys().map(String::as_str).collect();
    assert_eq!(keys, ["hop.hop_air_s", "hop.hop_apex_m"]);
    assert_eq!(
        bands["hop.hop_air_s"],
        hover::Band {
            min: Some(0.5),
            max: None
        },
        "the first line of a key counts"
    );
    assert_eq!(
        hover::unread_band_lines(Some(
            "x\n[tuning bands]\n\nhop.hop_air_s = 1 .. 2\nhop.hop_air_s = 3 .. 4\n"
        )),
        ["hop.hop_air_s = 3 .. 4"]
    );
    // Plain notes: add a band, clear it, and the notes are back.
    let dir = project("vt-hover-band-plain");
    let mut world = world_with_project(&dir);
    let asset = HoverHullAsset {
        format_version: 1,
        name: "racer".to_string(),
        params: HoverParams::DEFAULT_HULL,
        limits: None,
        flight: None,
        notes: Some("just a note".to_string()),
    };
    std::fs::write(dir.join(HULL_PATH), asset.to_ron().expect("hull text")).expect("hull file");
    call(
        &mut world,
        "editor.vehicle_tuning_open",
        json!({ "path": HULL_PATH }),
    )
    .expect("open");
    let v = set(&mut world, "bands.hop.hop_apex_m", json!([1.5, 2.5]));
    assert_eq!(v["hoverhull"]["bands"]["hop.hop_apex_m"]["max"], 2.5);
    set(&mut world, "bands.hop.hop_apex_m", Value::Null);
    let panel = world.resource::<VehicleTuning>();
    let notes = panel.others.hoverhull.current().expect("open").notes.clone();
    assert_eq!(notes.as_deref(), Some("just a note"));
    let _ = std::fs::remove_dir_all(&dir);
}

/// Two drags of one field are two undo steps through the panel's frame step, and a drag whose stop
/// the panel never drew (the section closed mid-drag) is closed by the next frame with no drag in
/// progress.
#[test]
fn panel_frames_split_drags_at_their_ends_only() {
    use crate::vehicle_tuning_panel::{DragMarks, apply_edits};
    let dir = project("vt-hover-drag-frames");
    let mut world = world_with_project(&dir);
    call(
        &mut world,
        "editor.vehicle_tuning_open",
        json!({ "path": HULL_PATH, "create": true }),
    )
    .expect("create");
    let mut panel = world.resource_mut::<VehicleTuning>();
    let doc = &mut panel.others.hoverhull;
    let field = "limits.hop_apex_m";
    let moving = DragMarks {
        stopped: false,
        dragging: true,
    };
    let stop = DragMarks {
        stopped: true,
        dragging: false,
    };
    let idle = DragMarks::default();
    let edit = |v: f64| vec![(field.to_string(), json!(v), true)];
    // Drag 1: start frame moves, two more frames, then the stop frame without a move.
    apply_edits(doc, edit(2.1), moving);
    apply_edits(doc, edit(2.2), moving);
    apply_edits(doc, edit(2.3), moving);
    apply_edits(doc, Vec::new(), stop);
    assert_eq!(doc.undo.len(), 1, "drag 1");
    // Drag 2 of the same field.
    apply_edits(doc, edit(2.5), moving);
    apply_edits(doc, edit(2.6), stop);
    assert_eq!(doc.undo.len(), 2, "drag 2 is its own step");
    // Drag 3 loses its stop frame; the next frame has no drag in progress.
    apply_edits(doc, edit(2.7), moving);
    apply_edits(doc, Vec::new(), idle);
    apply_edits(doc, edit(2.8), moving);
    apply_edits(doc, Vec::new(), stop);
    assert_eq!(doc.undo.len(), 4, "a lost stop still ends the drag");
    // A frame drawn twice (egui's second pass) on the start frame does not split the step.
    apply_edits(doc, edit(2.9), moving);
    apply_edits(doc, edit(3.0), moving);
    apply_edits(doc, Vec::new(), stop);
    assert_eq!(doc.undo.len(), 5);
    let _ = std::fs::remove_dir_all(&dir);
}
