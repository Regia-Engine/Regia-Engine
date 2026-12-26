// SPDX-License-Identifier: MPL-2.0
//! Spec 143 § 4.5, ADR-15359: every corpus graph runs twice, interpreted and ejected, on the same
//! scripted world for 600 fixed steps, and the two worlds are compared after every step. The other
//! tests pin the generator's text: the same bytes on every run, the canonical layout, and user text
//! that stays inside comments and string literals.

use std::cell::Cell;
use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::path::PathBuf;

use regia_ai::logic::{Binding, LogicEvent, LogicEventPayload, LogicWorldBlackboards};
use regia_ai::state_tree::{Condition, Literal};
use regia_ai::{
    AiPlugin, AiTickBudget, AiTickStats, AiTickTier, BbValue, Blackboard, BtContext, BtTaskRegistry,
    LogicAuthority, LogicGraph, LogicInbox,
};
use regia_app::prelude::*;
use regia_core::math::Vec3;
use regia_ecs::ecs::entity_disabling::Disabled;
use regia_ecs::ecs::schedule::{ScheduleLabel, Schedules, SingleThreadedExecutor};
use regia_ecs::ecs::world::World;
use regia_eject_proof::corpus::{MARKER, ProofGraph, Rng, corpus};
use regia_eject_proof::generated::{GRAPHS, SOURCES};
use regia_eject_proof::tasks::{register_proof_tasks, registry};
use regia_kit::tasks::KIT_TASKS;
use regia_kit::{
    KitCountdowns, KitFilter, KitGameState, KitHealth, KitInputMap, KitInventory, KitMoveInput, KitMover3d,
    KitPlugin, KitSettings, KitShape, KitTrigger,
};
use regia_scene::Transform;
use regia_templates::logic_eject::{EjectOptions, eject_logic_graph};

/// Fixed steps per graph.
const STEPS: u64 = 600;
/// The fixed step, in seconds.
const DT: f32 = 1.0 / 60.0;
/// Corpus graphs with a golden source file, and the file of each.
const GOLDENS: [(&str, &str); 3] = [
    ("kit-trigger", "kit_trigger.rs.txt"),
    ("kit-flow", "kit_flow.rs.txt"),
    ("docs-example", "docs_example.rs.txt"),
];

thread_local! {
    /// Whether the authority check answers "no" for the worlds stepped on this thread.
    static NO_AUTHORITY: Cell<bool> = const { Cell::new(false) };
    /// How often the authority check answered "no" on this thread.
    static DENIED: Cell<u64> = const { Cell::new(0) };
}

/// The authority check both worlds of a run share: the script switches it per step.
fn proof_authority(_: Entity, _: &World) -> bool {
    if NO_AUTHORITY.with(Cell::get) {
        DENIED.with(|c| c.set(c.get() + 1));
        return false;
    }
    true
}

/// Which of the two worlds of a run.
#[derive(Clone, Copy)]
enum Side {
    Interpreted,
    Ejected,
}

/// The entities of a run's world.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Scene {
    graph: Entity,
    player: Entity,
    other: Entity,
    victim: Entity,
}

/// One scripted input, applied to both worlds before a step.
enum Op {
    Event(String, Option<LogicEventPayload>),
    Board(&'static str, BbValue),
    Level(&'static str, BbValue),
    PlayerInside(bool),
    KitPause(bool),
    NoAuthority(bool),
    GraphPause,
    GraphStep,
    GraphResume,
    Reload(usize),
}

/// A world with the logic and kit plugins on a 60 Hz fixed step. With `budget`, logic graphs tick on
/// a cadence of four steps, so most ticks are deferred and cover several steps.
fn app(budget: bool) -> App {
    let mut app = App::new();
    app.add_plugins(MinimalPlugins);
    enable_fixed_step(&mut app, 60.0);
    app.add_plugins((AiPlugin, KitPlugin));
    app.update();
    // One thread, one order: the multi-threaded executor may run unordered systems either way round.
    let label = FixedUpdate.intern();
    if let Some(schedule) = app.world_mut().resource_mut::<Schedules>().get_mut(label) {
        schedule.set_executor(SingleThreadedExecutor::new());
    }
    let mut tasks = app.world_mut().resource_mut::<BtTaskRegistry>();
    register_proof_tasks(&mut tasks);
    app.world_mut().insert_resource(LogicAuthority(proof_authority));
    app.world_mut().insert_resource(KitSettings {
        ground_plane: Some(0.0),
        fell_out_y: -20.0,
    });
    if budget {
        app.world_mut().insert_resource(AiTickBudget {
            enabled: true,
            max_trees_per_step: 0,
            tiers: vec![AiTickTier {
                max_distance: f32::MAX,
                cadence_steps: 4,
                max_trees_per_step: 0,
            }],
            focus: None,
        });
    }
    app
}

fn at(x: f32, y: f32, z: f32) -> Transform {
    Transform {
        translation: Vec3::new(x, y, z),
        ..Transform::IDENTITY
    }
}

/// Builds corpus graph `index` for `side`.
fn build(side: Side, world: &World, graphs: &[ProofGraph], index: usize) -> LogicGraph {
    let registry = world.resource::<BtTaskRegistry>();
    let name = &graphs[index].name;
    match side {
        Side::Interpreted => LogicGraph::compile(&graphs[index].def, registry)
            .unwrap_or_else(|e| panic!("{name}: does not compile: {e}")),
        Side::Ejected => GRAPHS[index](registry)
            .unwrap_or_else(|e| panic!("{name}: the ejected module does not build its graph: {e}")),
    }
}

/// Spawns the scene around `graph`; the spawn order is fixed, so both worlds give the same ids.
fn scene(app: &mut App, graph: LogicGraph) -> Scene {
    let world = app.world_mut();
    let player = world
        .spawn((
            at(30.0, 0.0, 30.0),
            KitInputMap::default(),
            KitHealth::new(100.0),
            KitInventory::default(),
            LogicInbox::default(),
        ))
        .id();
    let other = world
        .spawn((at(0.0, 0.0, 5.0), KitHealth::new(40.0), LogicInbox::default()))
        .id();
    let victim = world
        .spawn((at(8.0, 0.0, 8.0), KitHealth::new(30.0), LogicInbox::default()))
        .id();
    let mut board = Blackboard::new();
    board.insert("hp", 50.0_f32);
    board.insert("heat", 0.0_f32);
    board.insert("n", 0_i64);
    board.insert("ammo", 5_i64);
    board.insert("flag", false);
    board.insert("armed", true);
    board.insert("label", "none");
    board.insert("evt", "ping");
    board.insert("slot", "n");
    board.insert("bonus", 1_i64);
    board.insert("player", player);
    board.insert("other", other);
    board.insert("victim", victim);
    board.insert("door_ref", other);
    let graph = world
        .spawn((
            at(0.0, 2.0, 0.0),
            KitMover3d::default(),
            KitMoveInput::default(),
            KitHealth::new(100.0),
            KitInventory::default(),
            KitTrigger::new(KitShape::Sphere { radius: 2.0 }, KitFilter::Player),
            graph,
            board,
            LogicInbox::default(),
        ))
        .id();
    Scene {
        graph,
        player,
        other,
        victim,
    }
}

/// The scripted inputs of one graph's run: one sequence, applied to both worlds.
struct Script {
    rng: Rng,
    names: Vec<String>,
    index: usize,
    total: usize,
    inside: bool,
}

impl Script {
    fn new(graphs: &[ProofGraph], index: usize) -> Self {
        let def = &graphs[index].def;
        let mut names: Vec<String> = def
            .rules
            .iter()
            .filter_map(|rule| rule.event.inbox_name())
            .collect();
        names.extend(["ping", "pong", "hit", "tick2", "noise"].map(String::from));
        Self {
            rng: Rng(def.seed ^ (index as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15)),
            names,
            index,
            total: graphs.len(),
            inside: false,
        }
    }

    /// Fills `ops` with the inputs of `step`.
    fn ops(&mut self, step: u64, scene: &Scene, ops: &mut Vec<Op>) {
        ops.clear();
        let cross = self.index % 4 == 1;
        match step {
            150 => ops.push(Op::KitPause(true)),
            170 => ops.push(Op::KitPause(false)),
            200 => ops.push(Op::NoAuthority(true)),
            230 => ops.push(Op::NoAuthority(false)),
            250 => ops.push(Op::GraphPause),
            255 => ops.push(Op::GraphStep),
            262 => ops.push(Op::GraphResume),
            300 if cross => ops.push(Op::Reload((self.index + 1) % self.total)),
            330 if cross => ops.push(Op::Reload(self.index)),
            450 => ops.push(Op::Reload(self.index)),
            _ => {}
        }
        // Two bursts past the inbox limit of one tick; otherwise a few events now and then.
        let burst = if step == 100 || step == 400 {
            70 + self.rng.below(31)
        } else {
            0
        };
        let few = if self.rng.chance(35) {
            1 + self.rng.below(3)
        } else {
            0
        };
        for _ in 0..burst + few {
            let name = self.names[self.rng.below(self.names.len() as u64) as usize].clone();
            let payload = match self.rng.below(5) {
                0 => Some(LogicEventPayload::other(scene.other)),
                1 => Some(LogicEventPayload {
                    amount: Some(BbValue::Float(2.5)),
                    ..LogicEventPayload::default()
                }),
                2 => Some(LogicEventPayload {
                    other: Some(scene.player),
                    amount: Some(BbValue::Int(3)),
                    value: Some(BbValue::String("red".to_string())),
                }),
                _ => None,
            };
            // The events that end a game come late, so most of a run plays.
            if name.ends_with("_late") && step < 380 {
                continue;
            }
            ops.push(Op::Event(name, payload));
        }
        if self.rng.chance(15) {
            let (key, value) = self.board_write();
            ops.push(Op::Board(key, value));
        }
        if self.rng.chance(4) {
            let write = match self.rng.below(3) {
                0 => ("wave", BbValue::Int(self.rng.below(5) as i64)),
                1 => (
                    "tag",
                    BbValue::String(self.rng.pick(&["red", "none", ""]).to_string()),
                ),
                _ => ("temp", BbValue::Float(self.rng.below(8) as f32 * 0.5)),
            };
            ops.push(Op::Level(write.0, write.1));
        }
        if self.rng.chance(3) {
            self.inside = !self.inside;
            ops.push(Op::PlayerInside(self.inside));
        }
    }

    /// One write to the graph entity's board: mostly of the key's usual type, sometimes not.
    fn board_write(&mut self) -> (&'static str, BbValue) {
        match self.rng.below(10) {
            0 => ("hp", BbValue::Float(self.rng.below(120) as f32)),
            1 => ("heat", BbValue::Float(self.rng.below(9) as f32 * 0.25)),
            2 => ("n", BbValue::Int(self.rng.below(7) as i64 - 2)),
            3 => ("flag", BbValue::Bool(self.rng.chance(50))),
            4 => ("armed", BbValue::Bool(self.rng.chance(50))),
            5 => (
                "label",
                BbValue::String(self.rng.pick(&["none", "red", "ping", ""]).to_string()),
            ),
            6 => ("locked", BbValue::Bool(self.rng.chance(50))),
            7 => (
                "evt",
                match self.rng.below(4) {
                    0 => BbValue::Int(3),
                    1 => BbValue::String(String::new()),
                    2 => BbValue::from("pong"),
                    _ => BbValue::from("ping"),
                },
            ),
            8 => (
                "slot",
                match self.rng.below(7) {
                    0 => BbValue::Int(7),
                    1 => BbValue::from("bad/key"),
                    2 => BbValue::from("event/name"),
                    3 => BbValue::from("hp"),
                    4 => BbValue::from("local/acc"),
                    5 => BbValue::from("world/level/wave"),
                    _ => BbValue::from("n"),
                },
            ),
            _ => (
                "bonus",
                match self.rng.below(6) {
                    0 => BbValue::Float(0.5),
                    1 => BbValue::from("x"),
                    2 => BbValue::Bool(true),
                    3 => BbValue::Int(2),
                    _ => BbValue::Int(1),
                },
            ),
        }
    }
}

/// Applies one scripted input to a world.
fn apply(world: &mut World, scene: &Scene, side: Side, graphs: &[ProofGraph], op: &Op) {
    match op {
        Op::Event(name, payload) => {
            if let Some(mut inbox) = world.get_mut::<LogicInbox>(scene.graph) {
                match payload {
                    Some(payload) => inbox.push_with(name.clone(), payload.clone()),
                    None => inbox.push(name.clone()),
                }
            }
        }
        Op::Board(key, value) => {
            if let Some(mut board) = world.get_mut::<Blackboard>(scene.graph) {
                board.insert(*key, value.clone());
            }
        }
        Op::Level(key, value) => {
            let mut boards = world.get_resource_or_init::<LogicWorldBlackboards>();
            boards.board_mut("level").insert(*key, value.clone());
        }
        Op::PlayerInside(inside) => {
            let to = if *inside {
                Vec3::new(0.5, 0.0, 0.0)
            } else {
                Vec3::new(30.0, 0.0, 30.0)
            };
            if let Some(mut transform) = world.get_mut::<Transform>(scene.player) {
                transform.translation = to;
            }
        }
        Op::KitPause(paused) => {
            let _ = regia_kit::api::pause(world, *paused);
        }
        Op::NoAuthority(off) => NO_AUTHORITY.with(|c| c.set(*off)),
        Op::GraphPause | Op::GraphStep | Op::GraphResume => {
            if let Some(mut graph) = world.get_mut::<LogicGraph>(scene.graph) {
                match op {
                    Op::GraphPause => graph.pause(),
                    Op::GraphStep => graph.step(),
                    _ => graph.resume(),
                }
            }
        }
        Op::Reload(index) => {
            let next = build(side, world, graphs, *index);
            let taken = world
                .get_entity_mut(scene.graph)
                .ok()
                .and_then(|mut e| e.take::<LogicGraph>());
            if let Some(mut graph) = taken {
                let mut ctx = BtContext {
                    world: &mut *world,
                    entity: scene.graph,
                    dt: DT,
                };
                let _ = graph.reload(next, &mut ctx);
                if let Ok(mut entity) = world.get_entity_mut(scene.graph) {
                    entity.insert(graph);
                }
            }
        }
    }
}

fn write_board(prefix: &str, board: &Blackboard, out: &mut String) {
    for (key, value) in &board.values {
        let _ = writeln!(out, "{prefix}/{key:?} = {value:?}");
    }
    let _ = writeln!(out, "{prefix} writes = {:?}", board.writes);
}

/// Writes everything the two worlds must agree on, one `key = value` line each. The inboxes of the
/// entities without a graph hold the events sent to them this step, in order; they are emptied
/// here.
fn dump(world: &mut World, scene: &Scene, out: &mut String) {
    out.clear();
    match world.get::<LogicGraph>(scene.graph) {
        Some(graph) => {
            let _ = writeln!(out, "graph ticks = {}", graph.ticks());
            let _ = writeln!(out, "graph started = {}", graph.is_started());
            let _ = writeln!(out, "graph paused = {}", graph.is_paused());
            let _ = writeln!(out, "graph evaluations = {}", graph.evaluations_last_tick());
            let _ = writeln!(out, "graph next timer = {:?}", graph.steps_until_timer());
            for (name, fires, matches, last, cooldown, running) in graph.rule_stats() {
                let _ = writeln!(
                    out,
                    "rule {name:?} = fires {fires} matches {matches} last {last:?} cooldown {cooldown} running \
                     {running}"
                );
            }
            write_board("local", graph.locals(), out);
            let mut line = String::new();
            for i in 0..graph.trace_len() {
                line.clear();
                graph.write_trace_line(i, &mut line);
                let _ = writeln!(out, "trace {i} = {line:?}");
            }
        }
        None => out.push_str("graph = missing\n"),
    }
    if let Some(board) = world.get::<Blackboard>(scene.graph) {
        write_board("entity", board, out);
    }
    if let Some(boards) = world.get_resource::<LogicWorldBlackboards>() {
        for (name, board) in &boards.boards {
            write_board(&format!("world/{name}"), board, out);
        }
    }
    let _ = writeln!(out, "game = {:?}", world.get_resource::<KitGameState>());
    let _ = writeln!(out, "countdowns = {:?}", world.get_resource::<KitCountdowns>());
    let _ = writeln!(out, "ai ticks = {:?}", world.get_resource::<AiTickStats>());
    let entities = [
        ("graph", scene.graph),
        ("player", scene.player),
        ("other", scene.other),
        ("victim", scene.victim),
    ];
    for (name, entity) in entities {
        let _ = writeln!(out, "{name} inbox = {:?}", world.get::<LogicInbox>(entity));
        let _ = writeln!(out, "{name} health = {:?}", world.get::<KitHealth>(entity));
        let _ = writeln!(out, "{name} inventory = {:?}", world.get::<KitInventory>(entity));
        let _ = writeln!(out, "{name} transform = {:?}", world.get::<Transform>(entity));
        let _ = writeln!(out, "{name} mover = {:?}", world.get::<KitMover3d>(entity));
        let _ = writeln!(out, "{name} move input = {:?}", world.get::<KitMoveInput>(entity));
        let _ = writeln!(out, "{name} input map = {:?}", world.get::<KitInputMap>(entity));
        let _ = writeln!(out, "{name} trigger = {:?}", world.get::<KitTrigger>(entity));
        let _ = writeln!(
            out,
            "{name} disabled = {}",
            world.get::<Disabled>(entity).is_some()
        );
        if entity != scene.graph
            && let Some(mut inbox) = world.get_mut::<LogicInbox>(entity)
        {
            inbox.events.clear();
            inbox.payloads.clear();
        }
    }
}

/// The first line the two dumps disagree on, with its key.
fn first_difference(interpreted: &str, ejected: &str) -> String {
    let (mut left, mut right) = (interpreted.lines(), ejected.lines());
    loop {
        match (left.next(), right.next()) {
            (None, None) => return "no differing line".to_string(),
            (l, r) if l == r => {}
            (l, r) => {
                let key = l.or(r).and_then(|line| line.split(" = ").next()).unwrap_or("");
                return format!(
                    "key `{key}`\n  interpreted: {}\n  ejected:     {}",
                    l.unwrap_or("<no line>"),
                    r.unwrap_or("<no line>")
                );
            }
        }
    }
}

/// What a run exercised.
#[derive(Default)]
struct Seen {
    fired: bool,
    running: bool,
    overflowed: bool,
    deferred: bool,
    denied: u64,
}

/// Steps corpus graph `index` in both worlds; the error names the first divergence. Every third
/// graph runs under a tick budget. `tamper` names a step before which only the ejected world gets
/// one extra board write: the control that a single differing value is reported.
fn run_graph(graphs: &[ProofGraph], index: usize, tamper: Option<u64>) -> Result<Seen, String> {
    let proof = &graphs[index];
    let budget = index % 3 == 2;
    NO_AUTHORITY.with(|c| c.set(false));
    let denied_before = DENIED.with(Cell::get);
    let mut sides = [Side::Interpreted, Side::Ejected].map(|side| {
        let mut app = app(budget);
        let graph = build(side, app.world(), graphs, index);
        let scene = scene(&mut app, graph);
        (side, app, scene)
    });
    if sides[0].2 != sides[1].2 {
        return Err(format!(
            "{}: the two worlds gave different entity ids",
            proof.name
        ));
    }
    let mut script = Script::new(graphs, index);
    let mut ops = Vec::new();
    let (mut interpreted, mut ejected) = (String::new(), String::new());
    let mut seen = Seen::default();
    for step in 0..STEPS {
        script.ops(step, &sides[0].2, &mut ops);
        for (side, app, scene) in &mut sides {
            for op in &ops {
                apply(app.world_mut(), scene, *side, graphs, op);
            }
            if tamper == Some(step) && matches!(side, Side::Ejected) {
                let extra = Op::Board("tampered", BbValue::Int(1));
                apply(app.world_mut(), scene, *side, graphs, &extra);
            }
            app.world_mut().run_schedule(FixedUpdate);
            app.world_mut().clear_trackers();
        }
        let [left, right] = &mut sides;
        dump(left.1.world_mut(), &left.2, &mut interpreted);
        dump(right.1.world_mut(), &right.2, &mut ejected);
        if interpreted != ejected {
            return Err(format!(
                "{} (corpus graph {index}, seed {}): step {step}: {}",
                proof.name,
                proof.def.seed,
                first_difference(&interpreted, &ejected)
            ));
        }
        seen.overflowed |= interpreted.contains("inbox_overflow");
        if let Some(graph) = left.1.world().get::<LogicGraph>(left.2.graph) {
            for (_, fires, _, _, _, running) in graph.rule_stats() {
                seen.fired |= fires > 0;
                seen.running |= running;
            }
        }
    }
    NO_AUTHORITY.with(|c| c.set(false));
    seen.denied = DENIED.with(Cell::get) - denied_before;
    // Under the budget the graph ran on fewer steps than passed.
    let stats = sides[0].1.world().get_resource::<AiTickStats>();
    seen.deferred = budget && stats.is_some_and(|stats| stats.ticks_total < STEPS);
    Ok(seen)
}

/// The control for the differential run: one board write that only the ejected world gets is
/// reported, at its step.
#[test]
fn differential_run_reports_a_tampered_world() {
    let graphs = corpus();
    assert!(
        run_graph(&graphs, 0, None).is_ok(),
        "the untampered run of the same graph diverges"
    );
    let Err(report) = run_graph(&graphs, 0, Some(37)) else {
        panic!("a run with one tampered write was not reported");
    };
    assert!(
        report.contains("step 37") && report.contains("tampered"),
        "the report was: {report}"
    );
}

#[test]
fn eject_differential_corpus() {
    let graphs = corpus();
    assert_eq!(
        graphs.len(),
        GRAPHS.len(),
        "the build script ejected another corpus"
    );
    let workers = std::thread::available_parallelism()
        .map_or(4, usize::from)
        .min(16);
    let results: Vec<Result<Seen, String>> = std::thread::scope(|scope| {
        let handles: Vec<_> = (0..workers)
            .map(|worker| {
                let graphs = &graphs;
                scope.spawn(move || {
                    (worker..graphs.len())
                        .step_by(workers)
                        .map(|index| run_graph(graphs, index, None))
                        .collect::<Vec<_>>()
                })
            })
            .collect();
        handles
            .into_iter()
            .flat_map(|handle| {
                handle
                    .join()
                    .unwrap_or_else(|_| vec![Err("a corpus thread panicked".to_string())])
            })
            .collect()
    });
    let mut failures = Vec::new();
    let mut total = Seen::default();
    for result in results {
        match result {
            Ok(seen) => {
                total.fired |= seen.fired;
                total.running |= seen.running;
                total.overflowed |= seen.overflowed;
                total.deferred |= seen.deferred;
                total.denied += seen.denied;
            }
            Err(failure) => failures.push(failure),
        }
    }
    assert!(
        failures.is_empty(),
        "{} of {} graphs diverged:\n{}",
        failures.len(),
        graphs.len(),
        failures.join("\n")
    );
    assert!(total.fired, "no rule fired in the whole corpus");
    assert!(
        total.running,
        "no action chain was seen suspended in the whole corpus"
    );
    assert!(total.overflowed, "no inbox overflowed in the whole corpus");
    assert!(total.denied > 0, "the authority check never answered no");
    assert!(
        total.deferred,
        "the tick budget deferred no graph tick in the whole corpus"
    );
}

fn walk(condition: &Condition, seen: &mut BTreeSet<String>) {
    match condition {
        Condition::Always => seen.insert("cond always".to_string()),
        Condition::Key(_) => seen.insert("cond key".to_string()),
        Condition::Has(_) => seen.insert("cond has".to_string()),
        Condition::Compare { op, .. } => seen.insert(format!("cond compare {op:?}")),
        Condition::Text { .. } => seen.insert("cond text".to_string()),
        Condition::Not(inner) => {
            walk(inner, seen);
            seen.insert("cond not".to_string())
        }
        Condition::All(list) | Condition::Any(list) => {
            for inner in list {
                walk(inner, seen);
            }
            let form = if matches!(condition, Condition::All(_)) {
                "cond all"
            } else {
                "cond any"
            };
            seen.insert(form.to_string())
        }
    };
}

fn check_corpus(graphs: &[ProofGraph]) -> Result<(), String> {
    if graphs.iter().filter(|g| g.name.starts_with("syn-")).count() < 200 {
        return Err("the corpus needs at least 200 synthetic graphs".to_string());
    }
    let mut seen = BTreeSet::new();
    for graph in graphs {
        let mut priorities = BTreeSet::new();
        for rule in &graph.def.rules {
            let event = match &rule.event {
                LogicEvent::Start => "event start",
                LogicEvent::Timer { jitter_ticks: 0, .. } => "event timer",
                LogicEvent::Timer { .. } => "event timer jitter",
                LogicEvent::BlackboardChanged { .. } => "event changed",
                LogicEvent::EntityEvent(_) => "event named",
                LogicEvent::OnSequenceMarker { .. } => "event marker",
                LogicEvent::OnNetMessage { .. } => "event net",
                LogicEvent::InputAction { .. } => "event input",
            };
            seen.insert(event.to_string());
            if rule.cooldown_ticks > 0 {
                seen.insert("cooldown".to_string());
            }
            if !priorities.insert(rule.priority) {
                seen.insert("priority tie".to_string());
            }
            walk(&rule.condition, &mut seen);
            if rule.actions.len() > 1 {
                seen.insert("chain".to_string());
            }
            for action in &rule.actions {
                seen.insert(action.task.clone());
                if action.task == "logic::SetBlackboard" {
                    let op = match action.set.get("op") {
                        Some(Binding::Literal(Literal::String(op))) => op.as_str(),
                        _ => "set",
                    };
                    seen.insert(format!("op {op}"));
                }
            }
        }
        if priorities.len() > 1 {
            seen.insert("priority order".to_string());
        }
    }
    let forms = [
        "event start",
        "event timer",
        "event timer jitter",
        "event changed",
        "event named",
        "event marker",
        "event net",
        "event input",
        "cooldown",
        "priority tie",
        "priority order",
        "chain",
        "cond always",
        "cond key",
        "cond has",
        "cond compare Lt",
        "cond compare Le",
        "cond compare Eq",
        "cond compare Ne",
        "cond compare Ge",
        "cond compare Gt",
        "cond text",
        "cond not",
        "cond all",
        "cond any",
        "op set",
        "op increment",
        "op append",
        "logic::SetBlackboard",
        "logic::EmitEvent",
        "logic::EnableEntity",
        "logic::DisableEntity",
        "proof::Count",
        "proof::Flash",
        "proof::Fail",
        "game::OpenDoor",
    ];
    for form in forms.iter().chain(KIT_TASKS.iter()) {
        if !seen.contains(*form) {
            return Err(format!("no corpus graph uses `{form}`"));
        }
    }
    Ok(())
}

#[test]
fn corpus_covers_every_form() {
    check_corpus(&corpus()).expect("the corpus covers every required form");
}

/// Removing one event form must fail even when the synthetic graph count is unchanged.
#[test]
fn corpus_coverage_rejects_missing_graphs_and_event_forms() {
    assert_eq!(
        check_corpus(&[]).expect_err("the empty corpus must be rejected"),
        "the corpus needs at least 200 synthetic graphs"
    );
    let mut graphs = corpus();
    assert!(check_corpus(&graphs).is_ok());
    for graph in &mut graphs {
        for rule in &mut graph.def.rules {
            if rule.event == LogicEvent::Start {
                rule.event = LogicEvent::EntityEvent("coverage_control".to_string());
            }
        }
    }
    assert_eq!(
        check_corpus(&graphs).expect_err("the missing Start form must be rejected"),
        "no corpus graph uses `event start`"
    );
}

fn golden_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/golden")
}

/// The golden source of `name`. With `EJECT_PROOF_BLESS` set, the generated source is written as
/// the golden first; the change is then reviewed as a diff of the golden file.
fn golden_text(graphs: &[ProofGraph], name: &str, file: &str) -> (usize, String) {
    let index = graphs
        .iter()
        .position(|g| g.name == name)
        .unwrap_or_else(|| panic!("no corpus graph {name}"));
    let path = golden_dir().join(file);
    if std::env::var_os("EJECT_PROOF_BLESS").is_some() {
        // Both golden checks can run concurrently, so readers must see a complete source file.
        std::fs::create_dir_all(golden_dir())
            .and_then(|()| regia_test_utils::write_atomic(&path, SOURCES[index].as_bytes()))
            .unwrap_or_else(|e| panic!("cannot write {}: {e}", path.display()));
    }
    let text = std::fs::read_to_string(&path).unwrap_or_else(|e| {
        panic!(
            "cannot read {}: {e} (EJECT_PROOF_BLESS=1 writes the goldens)",
            path.display()
        )
    });
    (index, text)
}

fn check_source(name: &str, source: &str, expected: &str) -> Result<(), String> {
    if source == expected {
        Ok(())
    } else {
        Err(format!("{name}: source bytes differ"))
    }
}

#[test]
fn eject_repeated_and_reordered_sources_match() {
    let graphs = corpus();
    let registry = registry();
    let eject = |index: usize| -> String {
        let graph = &graphs[index];
        let compiled =
            LogicGraph::compile(&graph.def, &registry).unwrap_or_else(|e| panic!("{}: {e}", graph.name));
        let options = EjectOptions {
            label: graph.label.clone(),
        };
        eject_logic_graph(&compiled, &registry, &options)
            .unwrap_or_else(|e| panic!("{}: {e}", graph.name))
            .source
    };
    // In the build script's order, then backwards, each graph twice in a row.
    for index in (0..graphs.len()).chain((0..graphs.len()).rev()) {
        let name = &graphs[index].name;
        let source = eject(index);
        check_source(name, &source, SOURCES[index]).expect("same bytes as the build script");
        check_source(name, &source, &eject(index)).expect("same bytes on a second run");
    }
}

#[test]
fn source_comparison_rejects_one_changed_byte() {
    assert!(check_source("control", SOURCES[0], SOURCES[0]).is_ok());
    let mut altered = SOURCES[0].to_string();
    altered.push(' ');
    assert_eq!(
        check_source("control", &altered, SOURCES[0]).expect_err("the changed byte must be rejected"),
        "control: source bytes differ"
    );
}

#[test]
fn eject_is_deterministic() {
    eject_repeated_and_reordered_sources_match();
    let graphs = corpus();
    for (name, file) in GOLDENS {
        let (index, golden) = golden_text(&graphs, name, file);
        assert!(
            golden == SOURCES[index],
            "{name}: the generated source differs from tests/golden/{file}"
        );
    }
}

/// Runs `rustfmt --check` with the workspace configuration over `sources`, each written as a file;
/// the error is rustfmt's report.
fn rustfmt_report(tag: &str, sources: &[(String, &str)]) -> Result<(), String> {
    let dir = regia_test_utils::unique_temp_dir(tag);
    std::fs::create_dir_all(&dir).unwrap_or_else(|e| panic!("cannot create {}: {e}", dir.display()));
    let mut files = Vec::new();
    for (name, source) in sources {
        let file = dir.join(format!("{name}.rs"));
        std::fs::write(&file, source).unwrap_or_else(|e| panic!("cannot write {}: {e}", file.display()));
        files.push(file);
    }
    let config = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../rustfmt.toml");
    let output = std::process::Command::new("rustfmt")
        .arg("--check")
        .arg("--edition")
        .arg("2024")
        .arg("--config-path")
        .arg(config)
        .args(&files)
        .output()
        .unwrap_or_else(|e| panic!("cannot run rustfmt: {e}"));
    let _ = std::fs::remove_dir_all(&dir);
    let report: String = String::from_utf8_lossy(&output.stdout)
        .chars()
        .chain(String::from_utf8_lossy(&output.stderr).chars())
        .take(6000)
        .collect();
    if output.status.success() {
        Ok(())
    } else {
        Err(report)
    }
}

/// Fails when rustfmt would change one of `sources`.
fn rustfmt_check(tag: &str, sources: &[(String, &str)]) {
    if let Err(report) = rustfmt_report(tag, sources) {
        panic!("rustfmt would change the generated source:\n{report}");
    }
}

/// The control for the two layout tests: a source in another layout is reported.
#[test]
fn rustfmt_check_reports_another_layout() {
    let report = rustfmt_report(
        "eject-layout-control",
        &[("control".to_string(), "fn  control( ){}\n")],
    );
    assert!(report.is_err(), "rustfmt accepted a source in another layout");
}

/// The control for the inert-text test: the marker counts as code only outside comments and string
/// literals.
#[test]
fn code_only_sees_text_that_became_code() {
    let inert = format!("/// {MARKER}\nconst S0: &str = \"{MARKER} \\\" {MARKER}\"; // {MARKER}\n");
    assert_eq!(
        words(&code_only(&inert)).filter(|word| *word == MARKER).count(),
        0
    );
    let escaped = format!("{inert}pub fn {MARKER}() {{}}\n");
    assert_eq!(
        words(&code_only(&escaped)).filter(|word| *word == MARKER).count(),
        1
    );
}

#[test]
fn eject_golden_is_rustfmt_clean() {
    let graphs = corpus();
    let goldens: Vec<(String, String)> = GOLDENS
        .iter()
        .map(|(name, file)| (name.replace('-', "_"), golden_text(&graphs, name, file).1))
        .collect();
    let sources: Vec<(String, &str)> = goldens
        .iter()
        .map(|(name, text)| (name.clone(), text.as_str()))
        .collect();
    rustfmt_check("eject-golden", &sources);
}

#[test]
fn eject_corpus_is_rustfmt_clean() {
    let sources: Vec<(String, &str)> = SOURCES
        .iter()
        .enumerate()
        .map(|(i, source)| (format!("g{i}"), *source))
        .collect();
    rustfmt_check("eject-corpus", &sources);
}

/// The code of a generated module: line comments removed, every string literal emptied. The
/// generator writes no block comment, raw string or character literal; the test checks that.
fn code_only(source: &str) -> String {
    let mut out = String::new();
    let mut chars = source.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '/' if chars.peek() == Some(&'/') => {
                for c in chars.by_ref() {
                    if c == '\n' {
                        out.push('\n');
                        break;
                    }
                }
            }
            '"' => {
                out.push_str("\"\"");
                while let Some(c) = chars.next() {
                    match c {
                        '\\' => {
                            chars.next();
                        }
                        '"' => break,
                        _ => {}
                    }
                }
            }
            c => out.push(c),
        }
    }
    out
}

fn words(code: &str) -> impl Iterator<Item = &str> {
    code.split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
        .filter(|word| !word.is_empty())
}

#[test]
fn eject_hostile_text_is_inert() {
    /// Words that start an item or widen what one may do.
    const ITEM_WORDS: [&str; 14] = [
        "fn",
        "struct",
        "enum",
        "union",
        "trait",
        "impl",
        "mod",
        "use",
        "static",
        "extern",
        "unsafe",
        "macro_rules",
        "type",
        "pub",
    ];
    let graphs = corpus();
    let code_of = |name: &str| -> (String, String) {
        let index = graphs
            .iter()
            .position(|g| g.name == name)
            .unwrap_or_else(|| panic!("no corpus graph {name}"));
        (SOURCES[index].to_string(), code_only(SOURCES[index]))
    };
    let pairs = [
        ("hostile-0", "twin-text"),
        ("hostile-1", "twin-text"),
        ("hostile-2", "twin-text"),
        ("hostile-3", "twin-text"),
        ("hostile-names", "twin-names"),
    ];
    for (hostile, twin) in pairs {
        let (source, code) = code_of(hostile);
        let (_, plain) = code_of(twin);
        // The texts are in the module, so the checks below are not vacuous.
        assert!(
            source.contains(MARKER),
            "{hostile}: the hostile text is not in the source"
        );
        // Outside comments and string literals the module is printable ASCII.
        assert!(
            code.chars().all(|c| c == '\n' || (' '..='~').contains(&c)),
            "{hostile}: a control or non-ASCII character outside comments and strings"
        );
        // Nothing the stripping above does not understand: no block comment, raw string or
        // character literal (an apostrophe only starts the anonymous lifetime).
        assert!(
            !code.contains("/*") && !code.contains("r#"),
            "{hostile}: a block comment or raw string"
        );
        for (at, _) in code.match_indices('\'') {
            assert!(
                code[at..].starts_with("'_"),
                "{hostile}: an apostrophe that is not `'_`"
            );
        }
        assert!(
            words(&code).all(|word| word != MARKER),
            "{hostile}: the marker became code"
        );
        // The same items as the graph of the same shape with plain texts.
        for item in ITEM_WORDS {
            let count = |code: &str| words(code).filter(|word| *word == item).count();
            assert_eq!(
                count(&code),
                count(&plain),
                "{hostile}: another number of `{item}` than {twin}"
            );
        }
        for line in code.lines() {
            let line = line.trim();
            // Attributes: the two the generator writes.
            if line.contains('#') {
                assert!(
                    line == "#[rustfmt::skip]" || line == "#![allow(clippy::approx_constant)]",
                    "{hostile}: unexpected attribute line `{line}`"
                );
            }
            // Constants: the hoisted strings.
            if words(line).any(|word| word == "const") {
                let ok = line
                    .strip_prefix("const S")
                    .and_then(|rest| rest.strip_suffix(": &str = \"\";"))
                    .is_some_and(|digits| !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()));
                assert!(ok, "{hostile}: unexpected constant line `{line}`");
            }
        }
    }
}

#[test]
#[ignore = "builds the engine crates again in a scratch game crate; run by hand with --ignored"]
fn ejected_crate_builds() {
    let graphs = corpus();
    let index = graphs
        .iter()
        .position(|g| g.name == "kit-trigger")
        .expect("the corpus has kit-trigger");
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
    let root = root
        .canonicalize()
        .unwrap_or_else(|e| panic!("no workspace root: {e}"));
    let dir = regia_test_utils::unique_temp_dir("ejected-crate");
    let manifest = format!(
        "[package]\nname = \"ejected_game\"\nversion = \"0.0.0\"\nedition = \"2024\"\n\n[workspace]\n\n\
         [dependencies]\nregia_ai = {{ path = {:?}, default-features = false }}\nregia_kit = {{ path = {:?} }}\n",
        root.join("crates/regia_ai"),
        root.join("crates/regia_kit")
    );
    let lib = "#![deny(warnings, missing_docs, unsafe_code)]\n//! A scratch game crate holding one ejected graph.\n\n/// Ejected logic \
               graphs.\npub mod logic {\n    /// Trigger behavior.\n    pub mod door;\n}\n";
    let write = |path: &str, text: &str| {
        let file = dir.join(path);
        std::fs::write(&file, text).unwrap_or_else(|e| panic!("cannot write {}: {e}", file.display()));
    };
    std::fs::create_dir_all(dir.join("src/logic"))
        .unwrap_or_else(|e| panic!("cannot create {}: {e}", dir.display()));
    write("Cargo.toml", &manifest);
    write("src/lib.rs", lib);
    write("src/logic/door.rs", SOURCES[index]);
    std::fs::copy(root.join("Cargo.lock"), dir.join("Cargo.lock"))
        .unwrap_or_else(|e| panic!("cannot copy the workspace lock file: {e}"));
    let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
    // Reuse the outer target: cargo releases its build lock before test execution.
    let target = std::env::var_os("CARGO_TARGET_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| root.join("target"));
    let check = || {
        std::process::Command::new(&cargo)
            .arg("check")
            .arg("--offline")
            .arg("--manifest-path")
            .arg(dir.join("Cargo.toml"))
            .env("CARGO_TARGET_DIR", &target)
            .output()
            .unwrap_or_else(|e| panic!("cannot run cargo: {e}"))
    };
    let output = check();
    let report = String::from_utf8_lossy(&output.stderr).into_owned();
    if !output.status.success() {
        let _ = std::fs::remove_dir_all(&dir);
        panic!("the scratch game crate does not build:\n{report}");
    }
    write(
        "src/logic/door.rs",
        &format!(
            "{}\ncompile_error!(\"eject_negative_control\");\n",
            SOURCES[index]
        ),
    );
    let rejected = check();
    let _ = std::fs::remove_dir_all(&dir);
    assert!(
        !rejected.status.success(),
        "the build accepted injected invalid code"
    );
    assert!(String::from_utf8_lossy(&rejected.stderr).contains("eject_negative_control"));
}

/// Not covered: no gallery template logic graph exists yet; the kit's own test graphs and the spec
/// example stand in for them in the corpus.
#[test]
#[ignore = "not covered: needs the gallery template graphs, which do not exist yet"]
fn eject_differential_gallery_templates() {
    panic!("add every gallery template graph to `corpus()` and delete this test");
}

/// Not covered: the run state of a graph is in no save, so a load starts an ejected graph again as
/// it starts an interpreted one; no test loads a save in the middle of a suspended chain.
#[test]
#[ignore = "not covered: needs a save and a load of both worlds in the middle of a suspended chain"]
fn ejected_graph_restarts_after_a_load() {
    panic!("save and load both worlds in the middle of a chain and compare the dumps");
}

/// Not covered: a game hot reload leaves the program of a live ejected graph in the old library; the
/// registration seam has to build the graph again from the new one.
#[test]
#[ignore = "not covered: needs the registration seam of the eject command and a game hot reload"]
fn ejected_graph_is_rebuilt_on_game_hot_reload() {
    panic!("reload the game library and check that the graph runs the new module");
}

/// A kept reload must preserve both a task's remaining ticks and its firing payload, including
/// a reload between the two representations. A second event cannot replace that payload.
#[test]
fn eject_reload_preserves_task_and_firing_payload() {
    let graphs = corpus();
    let index = graphs
        .iter()
        .position(|g| g.name == "reload-snapshot")
        .expect("fixture");
    let reordered = graphs
        .iter()
        .position(|g| g.name == "reload-reordered")
        .expect("reordered fixture");
    for (old_index, new_index) in [(index, index), (index, reordered), (reordered, index)] {
        for old in [Side::Interpreted, Side::Ejected] {
            for new in [Side::Interpreted, Side::Ejected] {
                let mut app = app(false);
                let graph = build(old, app.world(), &graphs, old_index);
                let scene = scene(&mut app, graph);
                apply(
                    app.world_mut(),
                    &scene,
                    old,
                    &graphs,
                    &Op::Event("hold".into(), Some(LogicEventPayload::other(scene.other))),
                );
                app.world_mut().run_schedule(FixedUpdate);
                assert!(
                    app.world()
                        .get::<LogicGraph>(scene.graph)
                        .expect("graph")
                        .rule_stats()
                        .any(|r| r.5)
                );
                apply(app.world_mut(), &scene, new, &graphs, &Op::Reload(new_index));
                apply(
                    app.world_mut(),
                    &scene,
                    new,
                    &graphs,
                    &Op::Event("hold".into(), Some(LogicEventPayload::other(scene.player))),
                );
                app.world_mut().run_schedule(FixedUpdate);
                app.world_mut().run_schedule(FixedUpdate);
                let board = app.world().get::<Blackboard>(scene.graph).expect("board");
                assert_eq!(board.try_get_int("resets"), Some(1), "reload reset the task");
                assert_eq!(board.try_get_int("counted"), Some(1), "reload lost task progress");
                assert_eq!(
                    board.get("captured"),
                    Some(&BbValue::Entity(scene.other.to_bits())),
                    "reload lost the firing snapshot"
                );
            }
        }
    }
}

/// The corpus reads its own copy of the documented example, so the crate packages alone. The copy
/// holds the same bytes as the page the format docs show.
#[test]
fn docs_example_fixture_matches_the_documented_file() {
    let docs = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../docs/formats/logic.example.ron");
    let documented = std::fs::read_to_string(&docs).expect("docs/formats/logic.example.ron reads");
    assert_eq!(documented, include_str!("../fixtures/logic.example.ron"));
}
