// SPDX-License-Identifier: MPL-2.0
//! Spatial acoustics through the dispatcher (ADR-11235, `book/agents/audio-acoustics.md`):
//! `audio.acoustics_set` installs a creek valley with a boulder and a cave, `audio.acoustics_probe`
//! hears a point and a line behind the boulder and the room deep in the cave,
//! `audio.set_extended_source` turns an emitter into the creek, and `audio.acoustics_info` reports
//! what the running system did, within its budget.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::time::Duration;

use regia_agent::{LocalReply, call_local};
use regia_app::{App, TimeUpdateStrategy};
use regia_audio::{AcousticsPlugin, AudioEmitter, AudioListener, AudioPlugin, AudioSettings};
use regia_core::math::Vec3;
use regia_scene::{ScenePlugin, Transform};
use serde_json::{Value, json};

fn app() -> App {
    let mut app = App::new();
    app.insert_resource(AudioSettings {
        headless: true,
        ..Default::default()
    });
    app.insert_resource(TimeUpdateStrategy::ManualDuration(Duration::from_secs_f64(
        1.0 / 60.0,
    )));
    app.add_plugins((ScenePlugin, AudioPlugin, AcousticsPlugin));
    app
}

fn call(app: &mut App, method: &str, params: Value) -> Value {
    match call_local(app.world_mut(), method, params, Some("acoustics-test")) {
        LocalReply::Done(Ok(value)) => value,
        reply => panic!("{method}: {reply:?}"),
    }
}

fn call_err(app: &mut App, method: &str, params: Value) -> String {
    match call_local(app.world_mut(), method, params, Some("acoustics-test")) {
        LocalReply::Done(Err(e)) => format!("{e:?}"),
        reply => panic!("{method} should fail: {reply:?}"),
    }
}

fn scene() -> Value {
    json!([
        { "kind": "ground", "material": "earth" },
        { "kind": "sphere", "center": [0, 1, 2.5], "radius": 1.6, "material": "rock" },
        { "kind": "cave", "center": [0, 2, 22], "half_extents": [3, 2, 8], "wall": 3, "open": "-z", "material": "wet_rock" }
    ])
}

fn f(v: &Value, path: &[&str]) -> f64 {
    let mut cur = v;
    for p in path {
        cur = &cur[*p];
    }
    cur.as_f64().unwrap_or_else(|| panic!("{path:?} in {v}"))
}

#[test]
fn the_acoustics_methods_hear_a_boulder_a_creek_and_a_cave() {
    let mut app = app();
    let set = call(
        &mut app,
        "audio.acoustics_set",
        json!({ "tier": "desktop", "primitives": scene() }),
    );
    assert_eq!(set["geometry"], json!(true));
    assert_eq!(
        set["primitives"],
        json!(7),
        "ground, boulder and the cave's five slabs"
    );

    // A point behind the boulder: far darker, edges found, not silenced.
    let point = call(
        &mut app,
        "audio.acoustics_probe",
        json!({ "listener": [0, 1.7, 5], "emitter": [0, 0.3, 0] }),
    );
    let lo = f(&point, &["occlusion", "band_db", "250"]);
    let hi = f(&point, &["occlusion", "band_db", "4000"]);
    assert!(hi < lo - 5.0 && lo > -20.0, "{point}");
    assert!(f(&point, &["occlusion", "edges"]) >= 2.0, "{point}");
    assert!(point["occlusion_queries"].as_u64().unwrap() > 0);

    // The creek as a line: partly hidden, wide.
    let line = call(
        &mut app,
        "audio.acoustics_probe",
        json!({ "listener": [0, 1.7, 5], "line": [[-30, 0.3, 0], [30, 0.3, 0]] }),
    );
    let blocked = f(&line, &["occlusion", "fraction_blocked"]);
    assert!(blocked > 0.0 && blocked < 1.0, "{line}");
    assert!(f(&line, &["extended", "spread"]) > 0.3, "{line}");
    assert!(
        f(&line, &["occlusion", "band_db", "250"]) > lo,
        "a line keeps more than the hidden point"
    );

    // Deep in the cave: enclosed, long decay, wet-rock reflections.
    let deep = call(
        &mut app,
        "audio.acoustics_probe",
        json!({ "listener": [0, 1.7, 28], "emitter": [1, 1.5, 24] }),
    );
    assert!(f(&deep, &["room", "enclosure"]) > 0.8, "{deep}");
    assert_eq!(deep["room"]["dominant_material"], json!("wet_rock"));
    assert!(!deep["early_reflections"].as_array().unwrap().is_empty());
    let outside = call(
        &mut app,
        "audio.acoustics_probe",
        json!({ "listener": [0, 1.7, -5], "emitter": [1, 1.5, -2] }),
    );
    assert!(f(&outside, &["room", "enclosure"]) < 0.2, "{outside}");

    // An emitter becomes the creek; the running system hears it within the budget.
    app.world_mut().spawn((
        AudioListener::default(),
        Transform::from_translation(Vec3::new(0.0, 1.7, 5.0)),
    ));
    let creek = app
        .world_mut()
        .spawn((
            AudioEmitter {
                occlusion: true,
                max_distance: 80.0,
                ..AudioEmitter::default()
            },
            Transform::default(),
        ))
        .id();
    let ext = call(
        &mut app,
        "audio.set_extended_source",
        json!({ "entity": creek.to_bits(), "line": [[-30, 0.3, 0], [0, 0.3, 0.5], [30, 0.3, 0]] }),
    );
    assert!((ext["length_m"].as_f64().unwrap() - 60.0).abs() < 0.1, "{ext}");
    for _ in 0..30 {
        app.update();
    }
    let info = call(&mut app, "audio.acoustics_info", json!({}));
    assert_eq!(info["installed"], json!(true));
    assert_eq!(info["tier"], json!("desktop"));
    let rows = info["extended"].as_array().unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["entity"], json!(creek.to_bits()));
    let occ = info["occlusion"].as_array().unwrap();
    assert_eq!(occ.len(), 1, "{info}");
    assert!(
        info["frame"]["occlusion_queries"].as_u64().unwrap()
            <= info["budget"]["queries_per_frame"].as_u64().unwrap()
    );

    // Remove: a point again.
    let removed = call(
        &mut app,
        "audio.set_extended_source",
        json!({ "entity": creek.to_bits(), "remove": true }),
    );
    assert_eq!(removed["removed"], json!(true));

    // Off: nothing runs.
    call(&mut app, "audio.acoustics_set", json!({ "tier": "off" }));
    app.update();
    let info = call(&mut app, "audio.acoustics_info", json!({}));
    assert_eq!(info["frame"]["occlusion_queries"], json!(0));
}

#[test]
fn bad_parameters_are_refused_with_their_reasons() {
    let mut app = app();
    assert!(call_err(&mut app, "audio.acoustics_set", json!({ "tier": "console" })).contains("tier"));
    assert!(
        call_err(
            &mut app,
            "audio.acoustics_set",
            json!({ "primitives": [{ "kind": "sphere", "center": [0, 0, 0], "radius": 1, "material": "lava" }] })
        )
        .contains("material")
    );
    assert!(
        call_err(
            &mut app,
            "audio.acoustics_probe",
            json!({ "listener": [0, 0, 0] })
        )
        .contains("emitter")
    );
    assert!(
        call_err(
            &mut app,
            "audio.acoustics_probe",
            json!({ "listener": [0, 0, 0], "line": [[0, 0, 0]] })
        )
        .contains("line")
    );
    let lonely = app.world_mut().spawn(Transform::default()).id();
    assert!(
        call_err(
            &mut app,
            "audio.set_extended_source",
            json!({ "entity": lonely.to_bits(), "line": [[0, 0, 0], [1, 0, 0]] })
        )
        .contains("AudioEmitter")
    );
}
