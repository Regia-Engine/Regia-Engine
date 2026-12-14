// SPDX-License-Identifier: MPL-2.0
//! Breakpoints in every build profile (spec 102 § 9, ADR-13195): `LogicGraphDebug` and the tick
//! system's use of it are compiled into release builds too, so a rule or event breakpoint pauses a
//! release-built game and step / resume continue it. These tests run under `cargo test --release`
//! as well as in the dev profile. Fixed steps only.

use super::*;
use crate::blackboard::Blackboard;
use crate::tree::BtTaskRegistry;

const GRAPH: &str = r#"(format_version: 1, seed: 1,
    locals: [(name: "n", default: Int(0))],
    rules: [
      (name: "count", event: Timer(every_ticks: 2), actions: [(task: "logic::SetBlackboard", set: { "key": Literal(String("local/n")), "op": Literal(String("increment")) })]),
      (name: "door", event: EntityEvent("open"), actions: [(task: "logic::SetBlackboard", set: { "key": Literal(String("local/n")), "value": Literal(Int(100)) })]),
    ])"#;

fn spawn(world: &mut World) -> Entity {
    let def = LogicGraphDef::from_ron(GRAPH).expect("parses");
    let graph = LogicGraph::compile(&def, &BtTaskRegistry::default()).expect("compiles");
    world
        .spawn((graph, Blackboard::new(), LogicInbox::default()))
        .id()
}

fn ticks(world: &World, e: Entity) -> u64 {
    world.get::<LogicGraph>(e).expect("graph").ticks()
}

fn paused(world: &World, e: Entity) -> bool {
    world.get::<LogicGraph>(e).expect("graph").is_paused()
}

/// A rule breakpoint pauses the graph at the end of the tick the rule fires; ticks then stop until
/// a step (one more tick) or a resume. Fails to compile where `LogicGraphDebug` exists in debug
/// builds only.
#[test]
fn a_rule_breakpoint_pauses_and_steps_in_every_build_profile() {
    let mut world = World::new();
    let e = spawn(&mut world);
    world.entity_mut(e).insert(LogicGraphDebug {
        pause_on_rule: vec!["count".into()],
        ..LogicGraphDebug::default()
    });
    for _ in 0..8 {
        tick_logic_graphs(&mut world);
        if paused(&world, e) {
            break;
        }
    }
    assert!(paused(&world, e), "the breakpoint on `count` paused the graph");
    let at = ticks(&world, e);
    let status = world.get::<LogicGraphStatus>(e).expect("status");
    assert!(
        status.trace.iter().any(|l| l.contains("breakpoint rule count")),
        "{:?}",
        status.trace
    );
    // Paused: further ticks do nothing.
    for _ in 0..3 {
        tick_logic_graphs(&mut world);
    }
    assert_eq!(ticks(&world, e), at);
    // Step: exactly one more tick, then paused again.
    world.get_mut::<LogicGraph>(e).expect("graph").step();
    tick_logic_graphs(&mut world);
    assert_eq!(ticks(&world, e), at + 1);
    assert!(paused(&world, e));
    // Continue: the breakpoint cleared, the graph runs on.
    world.entity_mut(e).insert(LogicGraphDebug::default());
    world.get_mut::<LogicGraph>(e).expect("graph").resume();
    for _ in 0..4 {
        tick_logic_graphs(&mut world);
    }
    assert!(!paused(&world, e));
    assert_eq!(ticks(&world, e), at + 5);
}

/// An event breakpoint pauses at the end of the tick the inbox event arrives.
#[test]
fn an_event_breakpoint_pauses_in_every_build_profile() {
    let mut world = World::new();
    let e = spawn(&mut world);
    world.entity_mut(e).insert(LogicGraphDebug {
        pause_on_event: vec!["open".into()],
        ..LogicGraphDebug::default()
    });
    tick_logic_graphs(&mut world);
    assert!(!paused(&world, e));
    world.get_mut::<LogicInbox>(e).expect("inbox").push("open");
    tick_logic_graphs(&mut world);
    assert!(paused(&world, e), "the event breakpoint paused the graph");
}

/// The fingerprint is equal for equal definitions and changes with the text.
#[test]
fn equal_definitions_share_a_fingerprint() {
    let a = LogicGraphDef::from_ron(GRAPH).expect("parses");
    let b = LogicGraphDef::from_ron(GRAPH).expect("parses");
    assert_eq!(a.fingerprint(), b.fingerprint());
    assert_ne!(a.fingerprint(), 0);
    let c = LogicGraphDef::from_ron(&GRAPH.replace("every_ticks: 2", "every_ticks: 3")).expect("parses");
    assert_ne!(a.fingerprint(), c.fingerprint());
}
