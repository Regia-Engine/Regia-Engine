// SPDX-License-Identifier: MIT-0
//! `play.step` does not depend on the paused frames between steps (ADR-11492).
//!
//! An agent steps a paused game one frame at a time (`play.step`) and reads it between steps
//! (`play.expect`, `scene.get_entity`). How many paused, zero-time frames run between two steps
//! depends on how fast the client answers, so it is host timing. The stepped frames must come
//! out the same however many there were, or a stepped playtest is not reproducible
//! (third_person `agent_expect`'s foot-IK predicate, ADR-11459 item 11).
//!
//! The calls go through `regia_agent::call_local` from a `PreUpdate` system, where the server
//! dispatches them, so each step's dispatch frame is a paused frame exactly as over the socket.
//! Every frame's state is recorded in `Last` and compared bit for bit.

use std::path::Path;
use std::time::Duration;

use regia::prelude::*;
use regia_agent::LocalReply;
use regia_animation::components::JointGlobals;
use regia_animation::foot_ik::FootPlantReport;
use regia_core::math::Vec3;
use regia_framework::character::CharacterState;
use regia_scene::Transform;
use serde_json::{Value, json};
use third_person::ThirdPersonSample;
use third_person::anim::{RigOf, SolvedFoot};

/// Stepped frames per run: `agent_expect`'s stair walk, from x = -4 at walking speed past the
/// stair flight (x 10.6..12.8).
const STEPS: usize = 400;

/// A call for the `PreUpdate` dispatcher, and the replies it got.
#[derive(Resource, Default)]
struct Calls {
    pending: Option<(String, Value)>,
    replies: Vec<LocalReply>,
}

/// One frame's recorded state: named fields of raw `f32` bits.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Snapshot {
    frame: u64,
    stepped: bool,
    fields: Vec<(&'static str, Vec<u32>)>,
}

/// Every frame's [`Snapshot`], in order.
#[derive(Resource, Default)]
struct Recorded(Vec<Snapshot>);

/// Dispatches the pending call where the server does (`PreUpdate`, after `First` took the frame's
/// delta).
fn dispatch(world: &mut World) {
    let Some((method, params)) = world.resource_mut::<Calls>().pending.take() else {
        return;
    };
    let reply = regia_agent::call_local(world, &method, params, None);
    world.resource_mut::<Calls>().replies.push(reply);
}

fn bits(values: impl IntoIterator<Item = f32>) -> Vec<u32> {
    values.into_iter().map(f32::to_bits).collect()
}

fn transform_bits(t: &Transform) -> Vec<u32> {
    bits(
        t.translation
            .to_array()
            .into_iter()
            .chain(t.rotation.to_array())
            .chain(t.scale.to_array()),
    )
}

/// Records the player's character and its Fox rig: placement, controller state, the solved
/// pose, the foot planter's report and the published `SolvedFoot`.
fn record(world: &mut World) {
    let frame = world.resource::<Time>().frame_count();
    let stepped = !world.resource::<Time>().delta().is_zero();
    let mut rigs = world.query::<(Entity, &RigOf)>();
    let Some((rig, character)) = rigs
        .iter(world)
        .map(|(rig, of)| (rig, of.character))
        .min_by_key(|(rig, _)| *rig)
    else {
        return;
    };
    let mut fields = Vec::new();
    if let Some(t) = world.get::<Transform>(character) {
        fields.push(("character Transform", transform_bits(t)));
    }
    if let Some(state) = world.get::<CharacterState>(character) {
        fields.push((
            "CharacterState velocity, grounded",
            bits(
                state
                    .velocity
                    .to_array()
                    .into_iter()
                    .chain([f32::from(u8::from(state.grounded))]),
            ),
        ));
    }
    if let Some(t) = world.get::<Transform>(rig) {
        fields.push(("rig Transform", transform_bits(t)));
    }
    if let Some(globals) = world.get::<JointGlobals>(rig) {
        fields.push((
            "JointGlobals",
            bits(globals.globals.iter().flat_map(|m| m.to_cols_array())),
        ));
    }
    if let Some(report) = world.get::<FootPlantReport>(rig) {
        fields.push((
            "FootPlantReport",
            bits(
                [report.weight, report.pelvis_offset, report.max_slide]
                    .into_iter()
                    .chain(report.planted.iter().copied())
                    .chain(report.lock.iter().copied())
                    .chain(report.tilt_deg.iter().copied())
                    .chain(report.slide.iter().copied()),
            ),
        ));
    }
    if let Some(solved) = world.get::<SolvedFoot>(rig) {
        fields.push((
            "SolvedFoot",
            bits([solved.low_y, solved.high_y, solved.span, solved.pelvis_offset]),
        ));
    }
    world.resource_mut::<Recorded>().0.push(Snapshot {
        frame,
        stepped,
        fields,
    });
}

fn app(project: &Path) -> App {
    let mut app = App::new();
    app.insert_resource(regia_framework::prelude::GameFlowSettings {
        skip_main_menu: true,
        ..Default::default()
    })
    .insert_resource(third_person::SampleDataDir(project.join(".data")));
    app.add_plugins((MinimalPlugins, ThirdPersonSample))
        .add_plugins(regia_agent::AgentPlugin)
        .insert_resource(regia_agent::AgentSettings {
            project_dir: Some(project.to_path_buf()),
        })
        .insert_resource(TimeUpdateStrategy::ManualDuration(Duration::from_millis(16)))
        .init_resource::<Calls>()
        .init_resource::<Recorded>()
        .add_systems(PreUpdate, dispatch)
        .add_systems(Last, record);
    app.finish_plugins();
    app
}

/// Sends `method` in the next frame's `PreUpdate` and runs frames until it answers.
fn call(app: &mut App, method: &str, params: Value) -> Value {
    app.world_mut().resource_mut::<Calls>().pending = Some((method.to_owned(), params));
    app.update();
    let reply = app
        .world_mut()
        .resource_mut::<Calls>()
        .replies
        .pop()
        .unwrap_or_else(|| panic!("{method} was not dispatched"));
    let result = match reply {
        LocalReply::Done(result) => result,
        LocalReply::Pending(receiver) => {
            let mut frames = 0;
            loop {
                if let Ok(response) = receiver.try_recv() {
                    break match (response.result, response.error) {
                        (Some(value), None) => Ok(value),
                        (_, error) => panic!("{method}: {error:?}"),
                    };
                }
                assert!(frames < 20_000, "{method} never answered");
                app.update();
                frames += 1;
            }
        }
    };
    result.unwrap_or_else(|error| panic!("{method}: {error:?}"))
}

/// How the run steps through its [`STEPS`] frames.
#[derive(Debug, Clone, Copy)]
enum Stepping {
    /// One `play.step` of every frame: no paused frame between the stepped ones.
    OneCall,
    /// One `play.step {"frames": 1}` per frame, with this many paused frames before each (on
    /// top of the step's own dispatch frame).
    PerFrame(usize),
}

/// Runs the sample into play, pauses it, puts the character at the foot of the stair walk and
/// walks it +X over the flight under `stepping`. Returns the recorded stepped and paused
/// frames from the pause on.
fn run(stepping: Stepping) -> Vec<Snapshot> {
    run_from(stepping, 90, -4.0)
}

/// [`run`] with `warmup` free frames before the pause and the walk starting at x = `start_x`.
fn run_from(stepping: Stepping, warmup: usize, start_x: f32) -> Vec<Snapshot> {
    let project = regia_test_utils::unique_temp_dir("tp-paused-frames");
    // One mutating `play.step` per frame is faster than the default budget of 50 a second.
    let config = project.join(".regia");
    std::fs::create_dir_all(&config).expect("agent config dir");
    std::fs::write(config.join("agent.toml"), "rate_limit_per_second = 10000\n").expect("agent.toml");
    let mut app = app(&project);
    // Into play: the level, the Fox rig, the character on the ground. A fixed count of fixed
    // frames, the same in every run.
    for _ in 0..warmup {
        app.update();
    }
    let mut rigs = app.world_mut().query_filtered::<Entity, With<RigOf>>();
    assert!(
        rigs.iter(app.world()).next().is_some(),
        "Fox rig missing: cook assets/Fox.glb (see third_person::assets)"
    );
    call(&mut app, "play.pause", json!({}));
    // The stair walk of `agent_expect`, set directly between frames (the same writes its
    // `place_on_ground` makes over the protocol).
    let character = {
        let mut q = app.world_mut().query::<&RigOf>();
        q.iter(app.world()).map(|of| of.character).min().expect("a rig")
    };
    if let Some(mut state) = app.world_mut().get_mut::<CharacterState>(character) {
        state.velocity = Vec3::ZERO;
        state.jump_buffer_time_left = 0.0;
        state.coyote_time_left = 0.0;
    }
    if let Some(mut t) = app.world_mut().get_mut::<Transform>(character) {
        t.translation = Vec3::new(start_x, 1.05, 0.0);
    }
    app.world_mut()
        .get_resource_or_insert_with(third_person::input::ActionKeys::default)
        .held
        .insert("KeyD".to_owned());
    app.world_mut().resource_mut::<Recorded>().0.clear();
    match stepping {
        Stepping::OneCall => {
            call(&mut app, "play.step", json!({ "frames": STEPS }));
        }
        Stepping::PerFrame(paused) => {
            for _ in 0..STEPS {
                for _ in 0..paused {
                    app.update();
                }
                call(&mut app, "play.step", json!({ "frames": 1 }));
            }
        }
    }
    let recorded = std::mem::take(&mut app.world_mut().resource_mut::<Recorded>().0);
    drop(app);
    let _ = std::fs::remove_dir_all(&project);
    recorded
}

/// The stepped frames' states, numbered from 1.
fn stepped(recorded: &[Snapshot]) -> Vec<&Snapshot> {
    recorded.iter().filter(|s| s.stepped).collect()
}

/// The first field that differs between two runs' stepped frames, as a message.
fn first_difference(label: &str, reference: &[&Snapshot], run: &[&Snapshot]) -> Option<String> {
    if reference.len() != run.len() {
        return Some(format!(
            "{label}: {} stepped frames, the reference ran {}",
            run.len(),
            reference.len()
        ));
    }
    for (step, (a, b)) in reference.iter().zip(run).enumerate() {
        if a.fields.len() != b.fields.len() {
            return Some(format!(
                "{label}: stepped frame {}: different fields recorded",
                step + 1
            ));
        }
        for ((name, want), (_, got)) in a.fields.iter().zip(&b.fields) {
            if want != got {
                let at = want.iter().zip(got).position(|(x, y)| x != y).unwrap_or(0);
                return Some(format!(
                    "{label}: stepped frame {} ({name}[{at}]): {} vs the reference's {}",
                    step + 1,
                    got.get(at).map_or(f32::NAN, |b| f32::from_bits(*b)),
                    want.get(at).map_or(f32::NAN, |b| f32::from_bits(*b)),
                ));
            }
        }
    }
    None
}

/// One `play.step` of [`STEPS`] frames and the same frames as one-frame steps with 0, 1 and 4
/// paused frames before each are the same stepped frames, bit for bit (ADR-11492). Failed on the
/// lane's earlier heads: at stepped frame 2 (`JointGlobals`) while a paused frame re-planned the
/// feet, at stepped frame 3 while the next plan read the paused frame's re-evaluated joints.
#[test]
fn stepped_frames_do_not_depend_on_the_paused_frames_between_them() {
    paused_frame_checks(false);
}

/// The residual of ADR-11492, ignored until it is fixed: a paused frame re-evaluates the Fox's
/// graph at zero time and shows a transition's first blend a frame early (`JointGlobals` on the
/// paused frame differ from the step before it, though the next step does not), and the walk never
/// meets `agent_expect`'s flight predicate (the hind legs swing across the window).
#[test]
#[ignore = "ADR-11492 residual: a paused frame's zero-time evaluation shows a transition early; agent_expect's flight predicate"]
fn a_paused_frame_shows_the_step_it_follows_and_the_walk_meets_the_flight_predicate() {
    paused_frame_checks(true);
}

/// The runs and comparisons behind both tests; `strict` adds the residual checks.
fn paused_frame_checks(strict: bool) {
    // The stair walk needs the Fox rig: cook it before the runs (exclusive across processes).
    third_person::assets::ensure_cooked()
        .expect("Fox.glb (set REGIA_KHRONOS_ASSETS or allow the one-time download)");
    let reference = run(Stepping::OneCall);
    let reference_steps = stepped(&reference);
    assert_eq!(reference_steps.len(), STEPS, "one call stepped {STEPS} frames");

    // The control: the harness itself repeats. Without it a difference below proves nothing.
    let again = run(Stepping::OneCall);
    assert_eq!(
        first_difference("the same run again", &reference_steps, &stepped(&again)),
        None
    );

    // The walk reaches the flight with the feet planted on two steps: the predicate
    // `agent_expect` steps for (x in 10.6..12.8, y >= 1.55, SolvedFoot.span >= 0.15).
    let field = |s: &Snapshot, name: &str, at: usize| {
        s.fields
            .iter()
            .find(|(n, _)| *n == name)
            .and_then(|(_, v)| v.get(at))
            .map_or(f32::NAN, |b| f32::from_bits(*b))
    };
    let mut on_the_flight = None;
    let (mut furthest, mut best_span, mut window) = (f32::MIN, 0.0f32, (0usize, f32::MAX, 0.0f32));
    for (step, s) in reference_steps.iter().enumerate() {
        let (x, y, span) = (
            field(s, "character Transform", 0),
            field(s, "character Transform", 1),
            field(s, "SolvedFoot", 2),
        );
        furthest = furthest.max(x);
        best_span = best_span.max(span);
        if (10.6..12.8).contains(&x) {
            window = (window.0 + 1, window.1.min(y), window.2.max(span));
            if y >= 1.55 && span >= 0.15 && on_the_flight.is_none() {
                on_the_flight = Some(step + 1);
            }
        }
    }
    let flight = format!(
        "reference walk: furthest x {furthest}, {} stepped frames in x 10.6..12.8 (lowest y {}, best span {}), \
         best span anywhere {best_span}, the predicate first held on stepped frame {on_the_flight:?}",
        window.0, window.1, window.2
    );
    eprintln!("{flight}");
    // `TP_PAUSED_FRAMES_TRACE=1` prints the reference walk around the flight, one row a frame.
    if std::env::var_os("TP_PAUSED_FRAMES_TRACE").is_some() {
        for (step, s) in reference_steps.iter().enumerate() {
            let x = field(s, "character Transform", 0);
            if (8.5..13.5).contains(&x) {
                let report: Vec<f32> = (0..11).map(|i| field(s, "FootPlantReport", i)).collect();
                eprintln!(
                    "trace {} x {x:.3} y {:.3} span {:.3} low {:.3} high {:.3} weight {:.3} pelvis {:.3} planted {:?}",
                    step + 1,
                    field(s, "character Transform", 1),
                    field(s, "SolvedFoot", 2),
                    field(s, "SolvedFoot", 0),
                    field(s, "SolvedFoot", 1),
                    report[0],
                    report[1],
                    &report[3..7],
                );
            }
        }
    }

    let mut failures = Vec::new();
    if strict && on_the_flight.is_none() {
        failures.push(format!(
            "the stepped walk never plants two feet on the flight: {flight}"
        ));
    }
    for paused in [0usize, 1, 4] {
        let recorded = run(Stepping::PerFrame(paused));
        if let Some(difference) = first_difference(
            &format!("play.step per frame, {paused} paused frame(s) before each"),
            &reference_steps,
            &stepped(&recorded),
        ) {
            failures.push(difference);
        }
        // A paused frame shows what the stepped frame before it left.
        if !strict {
            continue;
        }
        let mut last_stepped: Option<&Snapshot> = None;
        for snapshot in &recorded {
            if snapshot.stepped {
                last_stepped = Some(snapshot);
            } else if let Some(before) = last_stepped
                && before.fields != snapshot.fields
            {
                let name = before
                    .fields
                    .iter()
                    .zip(&snapshot.fields)
                    .find(|(a, b)| a != b)
                    .map_or("the field list", |((name, _), _)| *name);
                failures.push(format!(
                    "{paused} paused frame(s): paused frame {} changed {name} (stepped frame {} before it)",
                    snapshot.frame, before.frame
                ));
                break;
            }
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// The first stepped frame (1-based) on which `agent_expect`'s flight predicate holds.
fn flight_frame(steps: &[&Snapshot]) -> Option<usize> {
    let at = |s: &Snapshot, name: &str, i: usize| {
        s.fields
            .iter()
            .find(|(n, _)| *n == name)
            .and_then(|(_, v)| v.get(i))
            .map_or(f32::NAN, |b| f32::from_bits(*b))
    };
    steps
        .iter()
        .position(|s| {
            let (x, y, span) = (
                at(s, "character Transform", 0),
                at(s, "character Transform", 1),
                at(s, "SolvedFoot", 2),
            );
            (10.6..12.8).contains(&x) && y >= 1.55 && span >= 0.15
        })
        .map(|i| i + 1)
}

/// Diagnostic (run with `--ignored --nocapture`): whether the stair walk depends on what ran
/// before the pause, and where `agent_expect`'s flight predicate holds for other start points.
#[test]
#[ignore = "diagnostic scan, prints a table"]
fn stair_walk_scan() {
    third_person::assets::ensure_cooked()
        .expect("Fox.glb (set REGIA_KHRONOS_ASSETS or allow the one-time download)");
    let base = run_from(Stepping::OneCall, 90, -4.0);
    for warmup in [97, 113, 150] {
        let other = run_from(Stepping::OneCall, warmup, -4.0);
        eprintln!(
            "scan warmup {warmup}: {:?}",
            first_difference("warm-up", &stepped(&base), &stepped(&other))
        );
    }
    for tenth in -60..=-20 {
        let start = tenth as f32 / 10.0;
        let walk = run_from(Stepping::OneCall, 90, start);
        eprintln!(
            "scan start x {start:.1}: flight predicate on stepped frame {:?}",
            flight_frame(&stepped(&walk))
        );
    }
}

/// Diagnostic (run with `--ignored --nocapture`): where `agent_expect`'s flight predicate holds
/// on its own walk (start x = -4) as the two host-timed inputs vary: the paused frames between
/// one-frame steps, and the free frames before the pause (the unpaused part of `agent_expect`
/// before its stair walk). One `matrix` row per run. On a tree where stepping depends on the
/// paused frames, the first block's rows differ; the second block shows what the pre-pause history
/// alone does to the predicate.
#[test]
#[ignore = "diagnostic matrix, prints a table"]
fn flight_predicate_matrix() {
    third_person::assets::ensure_cooked()
        .expect("Fox.glb (set REGIA_KHRONOS_ASSETS or allow the one-time download)");
    let reference = run_from(Stepping::OneCall, 90, -4.0);
    eprintln!(
        "matrix warmup 90 one call: flight predicate on stepped frame {:?}",
        flight_frame(&stepped(&reference))
    );
    for paused in [0usize, 1, 2, 3, 4, 6] {
        let walk = run_from(Stepping::PerFrame(paused), 90, -4.0);
        eprintln!(
            "matrix warmup 90 per frame {paused} paused: flight predicate on stepped frame {:?}; {:?}",
            flight_frame(&stepped(&walk)),
            first_difference("vs one call", &stepped(&reference), &stepped(&walk))
        );
    }
    for warmup in [60usize, 75, 97, 113, 131, 150, 200, 260] {
        let walk = run_from(Stepping::OneCall, warmup, -4.0);
        eprintln!(
            "matrix warmup {warmup} one call: flight predicate on stepped frame {:?}",
            flight_frame(&stepped(&walk))
        );
    }
}
