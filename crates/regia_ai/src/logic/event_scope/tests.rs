// SPDX-License-Identifier: MPL-2.0
//! `.logic.ron` v3 (ADR-15292, spec 143 § 4.3): the read-only `event/` scope. A payload pushed with
//! [`LogicInbox::push_with`] is what `event/other`, `event/amount`, `event/value` and `event/name`
//! read in the rule it fires; a chain keeps the payload it started with; writes and watches are
//! compile errors; every older file in the repo reads as v3 unchanged. Fixed steps only.

use std::path::{Path, PathBuf};

use super::*;
use crate::blackboard::Blackboard;
use crate::task::{BtContext, BtStatus, BtTask, BtTaskRegistration};
use crate::tree::BtTaskRegistry;

/// `test::Wait3`: `Running` for two ticks, then `Success`.
#[derive(Default)]
struct Wait3 {
    ticks: u32,
}
impl BtTask for Wait3 {
    fn reset(&mut self, _ctx: &mut BtContext<'_>) {
        self.ticks = 0;
    }
    fn tick(&mut self, _ctx: &mut BtContext<'_>) -> BtStatus {
        self.ticks += 1;
        if self.ticks >= 3 {
            BtStatus::Success
        } else {
            BtStatus::Running
        }
    }
}
impl BtTaskRegistration for Wait3 {
    fn construct() -> Box<dyn BtTask> {
        Box::new(Self::default())
    }
    fn task_type_path() -> &'static str {
        "test::Wait3"
    }
}

fn registry() -> BtTaskRegistry {
    let mut r = BtTaskRegistry::default();
    r.register::<Wait3>();
    r
}

fn compile(text: &str) -> Result<LogicGraph, LogicGraphError> {
    LogicGraph::compile(&LogicGraphDef::from_ron(text)?, &registry())
}

fn reason(text: &str) -> &'static str {
    match compile(text) {
        Ok(_) => "ok",
        Err(e) => e.reason(),
    }
}

fn graph_text(rules: &str) -> String {
    format!(
        "(format_version: 3, locals: [(name: \"amt\", default: Int(0)), (name: \"name\", default: String(\"\"))], rules: [{rules}])"
    )
}

fn spawn(world: &mut World, text: &str) -> Entity {
    let graph = compile(text).expect("compiles");
    world
        .spawn((graph, Blackboard::new(), LogicInbox::default()))
        .id()
}

fn local(world: &World, e: Entity, name: &str) -> Option<BbValue> {
    world
        .get::<LogicGraph>(e)
        .and_then(|g| g.locals().get(name).cloned())
}

fn inbox(world: &World, e: Entity) -> Vec<String> {
    world
        .get::<LogicInbox>(e)
        .map(|i| i.events.clone())
        .unwrap_or_default()
}

#[test]
fn event_other_binding_resolves() {
    let mut world = World::new();
    let player = world.spawn(LogicInbox::default()).id();
    let coin = spawn(
        &mut world,
        &graph_text(
            r#"(name: "collect", event: EntityEvent("trigger_enter"), condition: Has("event/other"), actions: [
                (task: "logic::SetBlackboard", set: { "key": Literal(String("local/amt")), "value": BbRef("event/amount") }),
                (task: "logic::SetBlackboard", set: { "key": Literal(String("local/name")), "value": BbRef("event/name") }),
                (task: "logic::EmitEvent", set: { "event": Literal(String("collected")), "target": BbRef("event/other") }),
            ])"#,
        ),
    );
    world.get_mut::<LogicInbox>(coin).expect("inbox").push_with(
        "trigger_enter",
        LogicEventPayload {
            other: Some(player),
            amount: Some(BbValue::Int(5)),
            value: None,
        },
    );
    tick_logic_graphs(&mut world);
    assert_eq!(inbox(&world, player), vec!["collected".to_string()]);
    assert_eq!(local(&world, coin, "amt"), Some(BbValue::Int(5)));
    assert_eq!(
        local(&world, coin, "name"),
        Some(BbValue::String("trigger_enter".into()))
    );

    // The same event without a payload: `event/other` is unset, so the guard rejects it.
    world.get_mut::<LogicInbox>(player).expect("inbox").events.clear();
    world
        .get_mut::<LogicInbox>(coin)
        .expect("inbox")
        .push("trigger_enter");
    tick_logic_graphs(&mut world);
    assert!(inbox(&world, player).is_empty(), "no payload, no other party");
}

#[test]
fn a_chain_reads_the_payload_it_started_with() {
    let mut world = World::new();
    let first = world.spawn(LogicInbox::default()).id();
    let second = world.spawn(LogicInbox::default()).id();
    let e = spawn(
        &mut world,
        &graph_text(
            r#"(name: "slow", event: EntityEvent("hit"), actions: [
                (task: "test::Wait3"),
                (task: "logic::EmitEvent", set: { "event": Literal(String("got")), "target": BbRef("event/other") }),
            ]),
            (name: "noise", event: EntityEvent("noise"), condition: Has("event/other"))"#,
        ),
    );
    world
        .get_mut::<LogicInbox>(e)
        .expect("inbox")
        .push_with("hit", LogicEventPayload::other(first));
    tick_logic_graphs(&mut world);
    // A later firing with another party fills the event board before the chain resumes.
    world
        .get_mut::<LogicInbox>(e)
        .expect("inbox")
        .push_with("noise", LogicEventPayload::other(second));
    tick_logic_graphs(&mut world);
    tick_logic_graphs(&mut world);
    assert_eq!(inbox(&world, first), vec!["got".to_string()]);
    assert!(inbox(&world, second).is_empty());
}

#[test]
fn the_event_scope_is_read_only_and_closed() {
    let set_other = graph_text(
        r#"(name: "w", event: Start, actions: [(task: "logic::SetBlackboard", set: { "key": Literal(String("event/other")), "value": Literal(Int(1)) })])"#,
    );
    assert_eq!(reason(&set_other), "bad_value");
    let watch = graph_text(r#"(name: "w", event: BlackboardChanged(key: "event/amount"))"#);
    assert_eq!(reason(&watch), "bad_value");
    let unknown = graph_text(r#"(name: "w", event: Start, condition: Has("event/bogus"))"#);
    assert_eq!(reason(&unknown), "unknown_scope");
    for key in EVENT_KEYS {
        let read = graph_text(&format!(
            r#"(name: "r", event: Start, condition: Has("event/{key}"))"#
        ));
        assert_eq!(reason(&read), "ok", "{key}");
    }

    // A computed key that lands in the event scope fails at run time, not with a write.
    let mut world = World::new();
    let e = spawn(
        &mut world,
        &graph_text(
            r#"(name: "w", event: Start, actions: [(task: "logic::SetBlackboard", set: { "key": BbRef("path"), "value": Literal(Int(1)) })])"#,
        ),
    );
    world
        .get_mut::<Blackboard>(e)
        .expect("bb")
        .insert("path", "event/amount");
    tick_logic_graphs(&mut world);
    let status = world.get::<LogicGraphStatus>(e).expect("status");
    assert!(
        status.trace.iter().any(|l| l.contains("read-only")),
        "{:?}",
        status.trace
    );
}

/// Every `.logic.ron` the repo holds (the format corpus and any `*.logic.ron` under the crates,
/// samples and templates), with its text.
fn repo_logic_files() -> Vec<(PathBuf, String)> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let mut out = Vec::new();
    let corpus = root.join("crates/regia_agent/tests/fixtures/format-corpus/logic");
    let mut stack: Vec<PathBuf> = ["crates", "samples", "templates", "starter", "assets"]
        .iter()
        .map(|d| root.join(d))
        .collect();
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let name = entry.file_name().to_string_lossy().into_owned();
            if path.is_dir() {
                if name != "target" && !name.starts_with('.') {
                    stack.push(path);
                }
                continue;
            }
            let in_corpus = path.parent() == Some(corpus.as_path()) && name != "index.ron";
            if (name.ends_with(".logic.ron") || in_corpus)
                && let Ok(text) = std::fs::read_to_string(&path)
            {
                out.push((path, text));
            }
        }
    }
    out.sort();
    out
}

#[test]
fn logic_v1_migrates_identity() {
    assert_eq!(LOGIC_FORMAT_VERSION, 3);
    assert_eq!(logic_migration_sources(), vec![1, 2]);
    let files = repo_logic_files();
    let mut versions = std::collections::BTreeSet::new();
    for (path, text) in &files {
        let def = LogicGraphDef::from_ron(text).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
        assert_eq!(def.format_version, LOGIC_FORMAT_VERSION, "{}", path.display());
        let header: u32 = text
            .split("format_version:")
            .nth(1)
            .and_then(|rest| rest.trim_start().split(|c: char| !c.is_ascii_digit()).next())
            .and_then(|n| n.parse().ok())
            .unwrap_or_else(|| panic!("{}: no format_version", path.display()));
        versions.insert(header);
        // Identity: the migrated body writes back and reads to the same definition.
        let written = def.to_ron().expect("writes");
        let again = LogicGraphDef::from_ron(&written).expect("reads back");
        assert_eq!(def, again, "{}", path.display());
        // The compiled graphs agree: same definition and the same rule order.
        let tasks = def
            .rules
            .iter()
            .flat_map(|r| r.actions.iter().map(|a| a.task.as_str()));
        let reg = known_task_registry(tasks);
        let a = LogicGraph::compile(&def, &reg).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
        let b = LogicGraph::compile(&again, &reg).expect("compiles");
        assert_eq!(a.def(), b.def(), "{}", path.display());
        assert_eq!(
            a.rule_order().collect::<Vec<_>>(),
            b.rule_order().collect::<Vec<_>>(),
            "{}",
            path.display()
        );
    }
    for v in [1, 2, 3] {
        assert!(versions.contains(&v), "no v{v} file in {versions:?}");
    }
}
