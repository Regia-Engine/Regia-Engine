// SPDX-License-Identifier: MIT-0
//! The DSP graph end to end (`docs/specs/130-audio-dsp-graph.md` § 12, M5): an agent builds a
//! wind LFO on the `Ambience` bus's low-pass through the editor's agent methods, saves it and
//! auditions it; the lab loads the saved file through the runtime, renders the same take with the
//! same hash, and its bus level counter moves on fixed steps. A patch edit, save and reload
//! repeats the comparison.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::path::{Path, PathBuf};
use std::time::Duration;

use audio_lab::AudioLabPlugin;
use audio_lab::dsp_page::{DSP_PAGE_BUS, DspPage, DspPagePlugin, project_bus_layout, render_dsp_page};
use regia::prelude::*;
use regia_agent::protocol::Request;
use regia_agent::server::Inbound;
use regia_audio::{Audio, AudioSettings};
use serde_json::{Value, json};

/// `Ambience` carries a 4 kHz low-pass for the wind to move; `Music` is a dry sibling.
const LAYOUT: &str = r#"(buses: [
    (name: "Master"),
    (name: "Music", parent: Some("Master")),
    (name: "Ambience", parent: Some("Master"), volume_db: -6.0,
     effects: [LowPass(cutoff_hz: 4000.0, resonance: 0.0)]),
])"#;

/// Three seconds at 48 kHz: 180 fixed steps of 800 frames.
const TAKE_FRAMES: usize = 144_000;

/// Lab frames per run (16 ms fixed steps).
const LAB_FRAMES: u64 = 120;

fn project() -> PathBuf {
    let root = regia_test_utils::unique_temp_dir("agent_wind_on_ambience");
    std::fs::create_dir_all(root.join("config")).expect("config dir");
    regia_test_utils::write_atomic(&root.join("config/audio.ron"), LAYOUT.as_bytes()).expect("audio.ron");
    root
}

/// The editor side: the real agent dispatcher with the editor's methods and an edit-world mixer
/// on the project's bus tree.
fn editor_app(root: &Path) -> App {
    let mut app = App::new();
    app.add_plugins(MinimalPlugins)
        .add_plugins(regia_scene::ScenePlugin);
    app.insert_resource(regia_agent::AgentSettings {
        project_dir: Some(root.to_path_buf()),
    });
    app.add_plugins(regia_agent::AgentPlugin);
    app.insert_resource(regia_editor::agent_ext::EditorProject {
        root: Some(root.to_path_buf()),
    });
    app.insert_resource(Audio::new(&AudioSettings {
        headless: true,
        buses: project_bus_layout(root).expect("layout"),
        ..AudioSettings::default()
    }));
    regia_editor::agent_ext::install(app.world_mut());
    app.finish_plugins();
    app.update();
    app
}

/// One request through the dispatcher's inbox, answered within the frame.
fn call(app: &mut App, method: &str, params: Value) -> Value {
    let (inbox, requests) = crossbeam_channel::unbounded();
    let (reply, answer) = crossbeam_channel::bounded(1);
    app.world_mut().insert_resource(regia_agent::AgentInbox(requests));
    inbox
        .send(Inbound {
            request: Request {
                jsonrpc: "2.0".into(),
                id: Some(json!(1)),
                method: method.into(),
                params,
            },
            reply,
        })
        .expect("inbox");
    app.update();
    let response = answer.try_recv().expect("reply within frame");
    assert!(response.error.is_none(), "{method}: {:?}", response.error);
    response.result.expect("result")
}

/// The lab side: the headless lab on fixed 16 ms steps with the DSP page for the project.
fn lab_app(root: &Path) -> App {
    let mut app = App::new();
    app.add_plugins(MinimalPlugins)
        .insert_resource(TimeUpdateStrategy::ManualDuration(Duration::from_millis(16)))
        .insert_resource(AudioSettings {
            headless: true,
            buses: project_bus_layout(root).expect("layout"),
            ..AudioSettings::default()
        })
        .add_plugins(AudioLabPlugin { auto_advance: false })
        .add_plugins(DspPagePlugin {
            root: root.to_path_buf(),
        });
    app
}

fn run(app: &mut App, frames: u64) {
    for _ in 0..frames {
        app.update();
    }
}

fn audition(editor: &mut App) -> String {
    let report = call(
        editor,
        "editor.dsp_audition",
        json!({ "frames": TAKE_FRAMES, "bus": DSP_PAGE_BUS, "probe": "sine_440" }),
    );
    assert_eq!(report["steps"], 180, "{report}");
    assert_eq!(report["step_frames"], 800, "{report}");
    report["hash"].as_str().expect("audition hash").to_owned()
}

/// The windowed order: `regia::DefaultPlugins` installs `AudioPlugin` and the default
/// `DspGraphPlugin` before the lab's plugins, so the page's own `DspGraphPlugin` is skipped as a
/// duplicate. The page still points the installed graph runtime at its project.
#[test]
fn dsp_page_on_default_audio_plugins() {
    let root = project();
    let mut app = App::new();
    app.add_plugins(MinimalPlugins)
        .insert_resource(TimeUpdateStrategy::ManualDuration(Duration::from_millis(16)))
        .insert_resource(AudioSettings {
            headless: true,
            buses: project_bus_layout(&root).expect("layout"),
            ..AudioSettings::default()
        })
        .add_plugins(regia_audio::AudioPlugin)
        .add_plugins(regia_audio::DspGraphPlugin::default())
        .add_plugins(AudioLabPlugin { auto_advance: false })
        .add_plugins(DspPagePlugin {
            root: root.to_path_buf(),
        });
    assert_eq!(
        app.world().resource::<regia_audio::dsp::DspGraphSource>().path,
        root.join(regia_audio::dsp_graph::DSP_GRAPH_PATH)
    );
    run(&mut app, 3);
    assert_eq!(
        app.world().resource::<Audio>().dsp_state().path,
        Some(
            root.join(regia_audio::dsp_graph::DSP_GRAPH_PATH)
                .display()
                .to_string()
        )
    );
    std::fs::remove_dir_all(root).expect("cleanup");
}

#[test]
fn agent_wind_on_ambience() {
    let root = project();

    // No graph yet: the lab's page counts nothing and the runtime take refuses.
    let mut lab = lab_app(&root);
    run(&mut lab, 10);
    assert_eq!(lab.world().resource::<DspPage>().steps, 0);
    assert_eq!(lab.world().resource::<DspPage>().bus_level_moves, 0);
    assert_eq!(
        render_dsp_page(&root, TAKE_FRAMES).expect_err("no graph").code(),
        "dsp_page_graph_off"
    );

    // The agent builds the wind on Ambience, saves and auditions it.
    let mut editor = editor_app(&root);
    call(&mut editor, "editor.dsp_new", json!({}));
    let edited = call(
        &mut editor,
        "editor.dsp_edit",
        json!({ "ops": [
            { "op": "add_modulator", "name": "wind", "kind": "lfo",
              "fields": { "shape": "sine", "rate_hz": 0.11 } },
            { "op": "add_modulation", "target": { "kind": "bus_filter_cutoff", "bus": "Ambience" },
              "from": "wind", "amount": 2200.0, "curve": [[-1.0, 0.2], [1.0, 1.8]] },
        ] }),
    );
    assert_eq!(edited["changed"], true, "{edited}");
    let saved = call(&mut editor, "editor.dsp_save", json!({}));
    let graph_hash = saved["graph_hash"].as_str().expect("graph_hash").to_owned();
    assert!(root.join("config/audio_graph.ron").is_file(), "{saved}");
    let heard = audition(&mut editor);

    // The lab loads the saved file: same graph hash, a counter that moves on fixed steps.
    let mut lab = lab_app(&root);
    run(&mut lab, LAB_FRAMES);
    let state = lab.world().resource::<Audio>().dsp_state();
    assert!(state.loaded, "{:?}", state.load);
    assert_eq!(state.graph_hash.as_deref(), Some(graph_hash.as_str()));
    let page = lab.world().resource::<DspPage>().clone();
    assert_eq!(page.steps, LAB_FRAMES, "one count per fixed frame once loaded");
    assert!(
        page.bus_level_moves > 0 && page.bus_level_moves <= page.steps,
        "the wind moves the Ambience values: {} moves in {} steps",
        page.bus_level_moves,
        page.steps
    );
    let before = page.bus_level_moves;
    run(&mut lab, LAB_FRAMES);
    assert!(lab.world().resource::<DspPage>().bus_level_moves > before);

    // The runtime take of the saved file is the audition, sample for sample.
    let take = render_dsp_page(&root, TAKE_FRAMES).expect("runtime take");
    assert_eq!(take.steps, 180);
    assert_eq!(
        format!("{:016x}", take.hash),
        heard,
        "audition and runtime hashes"
    );
    assert_eq!(take.state.graph_hash.as_deref(), Some(graph_hash.as_str()));
    assert!(take.bus_level_moves > 0, "{take:?}");

    // A patch edit: the wind's depth drops; save, audition, reload in the lab.
    call(
        &mut editor,
        "editor.dsp_edit",
        json!({ "ops": [{ "op": "set_amount", "index": 0, "amount": 1000.0 }] }),
    );
    let resaved = call(&mut editor, "editor.dsp_save", json!({}));
    let graph_hash_2 = resaved["graph_hash"].as_str().expect("graph_hash").to_owned();
    assert_ne!(graph_hash_2, graph_hash);
    let heard_2 = audition(&mut editor);
    assert_ne!(heard_2, heard, "the edit changes the audition");

    let reload = lab.world_mut().resource_mut::<Audio>().dsp_reload();
    assert!(
        matches!(reload, regia_audio::DspLoad::Loaded { .. }),
        "{reload:?}"
    );
    assert_eq!(
        lab.world().resource::<Audio>().dsp_state().graph_hash.as_deref(),
        Some(graph_hash_2.as_str())
    );
    let before = lab.world().resource::<DspPage>().bus_level_moves;
    run(&mut lab, LAB_FRAMES);
    assert!(lab.world().resource::<DspPage>().bus_level_moves > before);

    let take_2 = render_dsp_page(&root, TAKE_FRAMES).expect("runtime take after the edit");
    assert_eq!(
        format!("{:016x}", take_2.hash),
        heard_2,
        "audition and runtime hashes after the edit"
    );
    println!(
        "agent_wind_on_ambience: graph {graph_hash} -> {graph_hash_2}; hash {heard} -> {heard_2}; lab moves {} in {} steps; take moves {}",
        lab.world().resource::<DspPage>().bus_level_moves,
        lab.world().resource::<DspPage>().steps,
        take.bus_level_moves
    );
    std::fs::remove_dir_all(root).expect("cleanup");
}
