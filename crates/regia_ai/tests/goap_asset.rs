// SPDX-License-Identifier: MPL-2.0
//! `.goap.ron` (format `ai-goap` v1, gap BA-1): the file compiles to the planner code builds, bad files
//! are refused with named codes, and an agent on the file replans on the fixed step after a reload.
//! Fixed steps and seeded inputs only, no wall clock.

use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};

use regia_ai::Blackboard;
use regia_ai::goap::{Action, Goal, IntCmp, IntCondition, Plan, PlanError, PlanOptions, Planner, WorldState};
use regia_ai::goap_asset::{
    GOAP_FORMAT_VERSION, GoapDef, GoapDefError, GoapDefs, goap_migration_sources, goap_schema_fingerprint,
    migrate_goap_ron,
};
use regia_ai::goap_ecs::{GoapAgent, GoapPlugin, GoapSettings, GoapState, GoapStats, GoapStatus};
use regia_app::prelude::*;
use regia_asset::{AssetServer, AssetServerSettings, SourceAssetChanged, current_platform};

// -- The two code-built planners of the GOAP tests, and the same domains as files -------------------

/// The woodcutter of `goap.rs`'s unit tests (facts 0 has_axe, 1 has_wood, 2 has_table, 3
/// axe_available).
fn woodcutter_code() -> Planner {
    Planner::new(vec![
        Action::new("pick_up_axe", 1.0)
            .requires(3, true)
            .sets(0, true)
            .sets(3, false),
        Action::new("chop_tree", 2.0).requires(0, true).sets(1, true),
        Action::new("collect_sticks", 5.0).sets(1, true),
        Action::new("craft_table", 1.0).requires(1, true).sets(2, true),
    ])
}

const WOODCUTTER: &str = r#"(
    format_version: 1,
    name: "woodcutter",
    facts: [
        (name: "has_axe", kind: Bool),
        (name: "has_wood", kind: Bool),
        (name: "has_table", kind: Bool),
        (name: "axe_available", kind: Bool),
    ],
    actions: [
        (
            name: "pick_up_axe",
            cost: 1.0,
            requires: [Is("axe_available", true)],
            effects: [Set("has_axe", true), Set("axe_available", false)],
            leaf: Some("game::PickUpAxe"),
        ),
        (name: "chop_tree", cost: 2.0, requires: [Is("has_axe", true)], effects: [Set("has_wood", true)], leaf: Some("game::Chop")),
        (name: "collect_sticks", cost: 5.0, effects: [Set("has_wood", true)]),
        (name: "craft_table", cost: 1.0, requires: [Is("has_wood", true)], effects: [Set("has_table", true)]),
    ],
    goals: [(name: "table", priority: 1.0, conditions: [Is("has_table", true)])],
)"#;

/// The source domain of `tests/goap_fact_relabel.rs` (bool facts 0..=3, int facts 0 and 1).
fn relabel_code() -> Planner {
    Planner::new(vec![
        Action::new("prepare", 1.0)
            .requires(0, true)
            .requires_int(IntCondition::new(0, IntCmp::Ge, 2))
            .sets(1, true)
            .adds_int(1, 1),
        Action::new("finish", 1.0)
            .requires(1, true)
            .sets(2, true)
            .adds_int(1, 2),
        Action::new("shortcut", 9.0)
            .requires(0, true)
            .sets(2, true)
            .sets_int(1, 3),
        Action::new("wrong_gate", 0.1).requires(3, true).sets(2, true),
    ])
}

fn relabel_goal_code() -> Goal {
    Goal::new()
        .require(2, true)
        .require_int(IntCondition::new(1, IntCmp::Ge, 3))
}

const RELABEL: &str = r#"(
    format_version: 1,
    facts: [
        (name: "b0", kind: Bool),
        (name: "i0", kind: Int),
        (name: "b1", kind: Bool),
        (name: "b2", kind: Bool),
        (name: "i1", kind: Int),
        (name: "b3", kind: Bool),
    ],
    actions: [
        (name: "prepare", cost: 1.0, requires: [Is("b0", true), Int("i0", Ge, 2)], effects: [Set("b1", true), Add("i1", 1)]),
        (name: "finish", cost: 1.0, requires: [Is("b1", true)], effects: [Set("b2", true), Add("i1", 2)]),
        (name: "shortcut", cost: 9.0, requires: [Is("b0", true)], effects: [Set("b2", true), SetInt("i1", 3)]),
        (name: "wrong_gate", cost: 0.1, requires: [Is("b3", true)], effects: [Set("b2", true)]),
    ],
    goals: [(name: "done", conditions: [Is("b2", true), Int("i1", Ge, 3)])],
)"#;

/// A small deterministic generator (SplitMix64).
struct Rng(u64);

impl Rng {
    fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }
}

fn no_cache() -> PlanOptions {
    PlanOptions {
        use_cache: false,
        ..PlanOptions::default()
    }
}

/// Everything a plan says, comparable: each step's (action index, name, cost bits), the total cost bits and
/// the nodes expanded.
type Outcome = Result<(Vec<(usize, String, u32)>, u32, usize), PlanError>;

/// Everything a plan says, comparable.
fn outcome(result: &Result<Plan, PlanError>) -> Outcome {
    result.as_ref().map_err(|e| *e).map(|plan| {
        (
            plan.steps()
                .iter()
                .map(|s| (s.action_index, s.name.clone(), s.cost.to_bits()))
                .collect(),
            plan.total_cost().to_bits(),
            plan.nodes_expanded(),
        )
    })
}

#[test]
fn goap_ron_compiles_to_the_same_plans_as_code() {
    // The woodcutter: four booleans, so 50 seeded states cover the space several times over.
    let def = GoapDef::from_ron(WOODCUTTER).expect("woodcutter parses");
    let (planner, facts) = def.compile().expect("compiles");
    assert_eq!(
        facts.bool_names(),
        ["has_axe", "has_wood", "has_table", "axe_available"]
    );
    let asset = def.compile_asset().expect("compiles");
    let goal = asset.goal("table").expect("goal").goal.clone();
    assert_eq!(goal, Goal::new().require(2, true));
    let code = woodcutter_code();
    let mut rng = Rng(0x60a9);
    for _ in 0..50 {
        let bits = rng.next_u64();
        let start = WorldState::from_parts([bits & 0xf, 0], [0; 16]);
        let a = outcome(&planner.plan(&start, &goal, &no_cache()));
        let b = outcome(&code.plan(&start, &goal, &no_cache()));
        assert_eq!(a, b, "start {start:?}");
    }

    // The relabel domain: facts interleaved in the file, so index assignment by kind is exercised.
    let def = GoapDef::from_ron(RELABEL).expect("relabel parses");
    let (planner, facts) = def.compile().expect("compiles");
    assert_eq!(facts.bool_names(), ["b0", "b1", "b2", "b3"]);
    assert_eq!(facts.int_names(), ["i0", "i1"]);
    let asset = def.compile_asset().expect("compiles");
    let goal = asset.goal("done").expect("goal").goal.clone();
    assert_eq!(goal, relabel_goal_code());
    let code = relabel_code();
    let mut rng = Rng(0x7e1a);
    let mut planned = 0;
    for _ in 0..50 {
        let bits = rng.next_u64();
        let i0 = (rng.next_u64() % 6) as i32 - 1;
        let i1 = (rng.next_u64() % 6) as i32 - 1;
        let mut ints = [0; 16];
        ints[0] = i0;
        ints[1] = i1;
        let start = WorldState::from_parts([bits & 0xf, 0], ints);
        let a = outcome(&planner.plan(&start, &goal, &no_cache()));
        let b = outcome(&code.plan(&start, &goal, &no_cache()));
        planned += usize::from(a.is_ok());
        assert_eq!(a, b, "start {start:?}");
    }
    assert!(
        planned > 10,
        "the seeds reach the goal often enough to compare plans ({planned})"
    );

    // The leaves follow the actions.
    let woodcutter = GoapDef::from_ron(WOODCUTTER)
        .expect("parses")
        .compile_asset()
        .expect("compiles");
    assert_eq!(woodcutter.leaf(0), Some("game::PickUpAxe"));
    assert_eq!(woodcutter.leaf(2), None);
}

#[test]
fn goal_weights_and_priorities_compile_like_code() {
    let def = GoapDef::from_ron(
        r#"(
    format_version: 1,
    facts: [(name: "a", kind: Bool), (name: "n", kind: Int)],
    actions: [(name: "x", cost: 1.0, effects: [Set("a", true)])],
    goals: [
        (name: "low", priority: 1.0, conditions: [Is("a", true)]),
        (name: "high", priority: 5.0, conditions: [Is("a", true), Int("n", Gt, 2)], weights: {"a": 2.5, "n": 3.0}),
    ],
)"#,
    )
    .expect("parses");
    let asset = def.compile_asset().expect("compiles");
    let expected = Goal::new()
        .require(0, true)
        .with_weight(0, 2.5)
        .require_int_weighted(IntCondition::new(0, IntCmp::Gt, 2), 3.0);
    assert_eq!(asset.goal("high").expect("high").goal, expected);
    assert_eq!(
        asset.pick_goal(&WorldState::new()),
        Some(1),
        "the higher priority wins"
    );
    assert_eq!(
        asset.pick_goal(&WorldState::new().with_int(0, 3)),
        Some(1),
        "a is still false"
    );
    assert_eq!(
        asset.pick_goal(&WorldState::new().with(0, true).with_int(0, 3)),
        None
    );
    let state = asset
        .state_from(&[("a".into(), 1), ("n".into(), 7)])
        .expect("known facts");
    assert!(state.get(0));
    assert_eq!(state.get_int(0), 7);
    assert_eq!(
        asset.state_from(&[("nope".into(), 1)]).map_err(|e| e.code()),
        Err("unknown_fact")
    );
}

fn code_of(text: &str) -> &'static str {
    match GoapDef::from_ron(text) {
        Ok(def) => panic!("accepted: {def:?}"),
        Err(e) => e.code(),
    }
}

fn file(facts: &str, actions: &str, goals: &str) -> String {
    format!("(format_version: 1, facts: [{facts}], actions: [{actions}], goals: [{goals}])")
}

#[test]
fn bad_goap_assets_are_refused_with_named_errors() {
    let b = r#"(name: "a", kind: Bool)"#;
    let i = r#"(name: "n", kind: Int)"#;
    let ok = r#"(name: "x", cost: 1.0, effects: [Set("a", true)])"#;
    // Sanity: the base file is valid.
    GoapDef::from_ron(&file(&format!("{b}, {i}"), ok, "")).expect("the base is valid");

    let cases: Vec<(String, &str)> = vec![
        ("( not ron".into(), "parse"),
        ("(format_version: 1, facts: 3)".into(), "parse"),
        // A typo never silently drops a list: unknown fields are refused.
        (
            file(b, r#"(name: "x", cost: 1.0, requirs: [Is("a", true)])"#, ""),
            "parse",
        ),
        (
            file(b, r#"(name: "x", cost: 1.0, requires: [Is("ghost", true)])"#, ""),
            "unknown_fact",
        ),
        (
            file(b, r#"(name: "x", cost: 1.0, effects: [Add("ghost", 1)])"#, ""),
            "unknown_fact",
        ),
        (
            file(b, ok, r#"(name: "g", conditions: [Is("ghost", true)])"#),
            "unknown_fact",
        ),
        (
            file(
                &format!("{b}, {i}"),
                r#"(name: "x", cost: 1.0, effects: [Set("n", true)])"#,
                "",
            ),
            "fact_kind_mismatch",
        ),
        (
            file(
                &format!("{b}, {i}"),
                r#"(name: "x", cost: 1.0, requires: [Int("a", Ge, 1)])"#,
                "",
            ),
            "fact_kind_mismatch",
        ),
        (file(&format!("{b}, {b}"), ok, ""), "duplicate_name"),
        (file(b, &format!("{ok}, {ok}"), ""), "duplicate_name"),
        (
            file(
                b,
                ok,
                r#"(name: "g", conditions: []), (name: "g", conditions: [])"#,
            ),
            "duplicate_name",
        ),
        (file(r#"(name: "", kind: Bool)"#, "", ""), "empty_name"),
        (file(b, r#"(name: "", cost: 1.0)"#, ""), "empty_name"),
        (
            file(b, r#"(name: "x", cost: 1.0, leaf: Some(""))"#, ""),
            "empty_name",
        ),
        (file(b, ok, r#"(name: "", conditions: [])"#), "empty_name"),
        (file(b, r#"(name: "x", cost: -1.0)"#, ""), "bad_cost"),
        (file(b, r#"(name: "x", cost: NaN)"#, ""), "bad_cost"),
        (file(b, r#"(name: "x", cost: inf)"#, ""), "bad_cost"),
        (
            file(b, ok, r#"(name: "g", priority: NaN, conditions: [])"#),
            "bad_priority",
        ),
        (
            file(
                b,
                ok,
                r#"(name: "g", conditions: [Is("a", true)], weights: {"a": 0.0})"#,
            ),
            "bad_weight",
        ),
        (
            file(
                &format!("{b}, {i}"),
                ok,
                r#"(name: "g", conditions: [Is("a", true)], weights: {"n": 2.0})"#,
            ),
            "bad_weight",
        ),
        (
            file(
                b,
                r#"(name: "x", cost: 1.0, requires: [Is("a", true), Is("a", false)])"#,
                "",
            ),
            "conflicting_condition",
        ),
        (
            file(
                b,
                r#"(name: "x", cost: 1.0, effects: [Set("a", true), Set("a", false)])"#,
                "",
            ),
            "conflicting_condition",
        ),
        ("(format_version: 0)".into(), "unsupported_version"),
        (
            "(format_version: 2, facts: [], actions: [], goals: [])".into(),
            "newer_version",
        ),
    ];
    for (text, expected) in &cases {
        assert_eq!(code_of(text), *expected, "{text}");
    }

    // Over the caps: 129 booleans, 17 integers, 257 actions, 65 goals; the caps themselves load.
    let many_facts = |n: usize, kind: &str| {
        (0..n)
            .map(|k| format!("(name: \"f{k}\", kind: {kind})"))
            .collect::<Vec<_>>()
            .join(", ")
    };
    let many_actions = |n: usize| {
        (0..n)
            .map(|k| format!("(name: \"a{k}\", cost: 1.0)"))
            .collect::<Vec<_>>()
            .join(", ")
    };
    let many_goals = |n: usize| {
        (0..n)
            .map(|k| format!("(name: \"g{k}\")"))
            .collect::<Vec<_>>()
            .join(", ")
    };
    GoapDef::from_ron(&file(&many_facts(128, "Bool"), "", "")).expect("128 booleans fit");
    GoapDef::from_ron(&file(&many_facts(16, "Int"), "", "")).expect("16 integers fit");
    GoapDef::from_ron(&file("", &many_actions(256), &many_goals(64))).expect("256 actions and 64 goals fit");
    assert_eq!(code_of(&file(&many_facts(129, "Bool"), "", "")), "too_many");
    assert_eq!(code_of(&file(&many_facts(17, "Int"), "", "")), "too_many");
    assert_eq!(code_of(&file("", &many_actions(257), "")), "too_many");
    assert_eq!(code_of(&file("", "", &many_goals(65))), "too_many");

    // Messages name what is wrong.
    let err = GoapDef::from_ron(&file(
        b,
        r#"(name: "x", cost: 1.0, requires: [Is("ghost", true)])"#,
        "",
    ))
    .expect_err("unknown");
    assert!(
        matches!(&err, GoapDefError::UnknownFact { owner, fact } if owner == "action `x`" && fact == "ghost"),
        "{err:?}"
    );
    assert!(err.to_string().contains("ghost"));
}

#[test]
fn newer_version_is_refused() {
    let newer = "(format_version: 2, facts: [], actions: [], goals: [], future_field: 1)";
    assert!(matches!(
        GoapDef::from_ron(newer),
        Err(GoapDefError::NewerVersion {
            found: 2,
            supported: GOAP_FORMAT_VERSION
        })
    ));
    assert!(matches!(
        GoapDef::parse_unchecked(newer),
        Err(GoapDefError::NewerVersion { .. })
    ));
    assert_eq!(
        migrate_goap_ron(newer).map_err(|e| e.code()),
        Err("newer_version")
    );
    assert_eq!(
        migrate_goap_ron(WOODCUTTER).as_deref(),
        Ok(WOODCUTTER),
        "v1 is current"
    );
    assert!(goap_migration_sources().is_empty());
    let fingerprint = goap_schema_fingerprint();
    for field in [
        "format_version",
        "facts",
        "actions",
        "goals",
        "requires",
        "effects",
        "leaf",
        "priority",
        "weights",
    ] {
        assert!(fingerprint.contains(field), "{field} in {fingerprint}");
    }
}

#[test]
fn the_canonical_text_is_a_fixed_point() {
    for text in [WOODCUTTER, RELABEL] {
        let def = GoapDef::from_ron(text).expect("parses");
        let once = def.to_ron().expect("writes");
        let back = GoapDef::from_ron(&once).expect("reads its own text");
        assert_eq!(back, def);
        assert_eq!(back.to_ron().expect("writes"), once);
    }
}

// -- Hot reload --------------------------------------------------------------------------------------

/// A fresh directory for this process and call (`regia_test_utils::unique_temp_dir` would pull the whole
/// engine into this crate's test build).
fn unique_temp_dir(tag: &str) -> std::path::PathBuf {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let n = NEXT.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("regia-{tag}-{}-{n}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create the temp dir");
    dir
}

fn write_atomic(path: &Path, text: &str) {
    let temp = path.with_extension("tmp");
    std::fs::write(&temp, text).expect("write");
    std::fs::rename(&temp, path).expect("rename");
}

fn project(tag: &str) -> (App, std::path::PathBuf) {
    let root = unique_temp_dir(tag);
    std::fs::create_dir_all(root.join("assets/ai")).expect("dir");
    let server = AssetServer::open(AssetServerSettings {
        project_root: root.clone(),
        platform: current_platform(),
        content_dir: None,
    })
    .expect("open");
    let mut app = App::new();
    app.add_plugins((MinimalPlugins, GoapPlugin));
    regia_app::enable_fixed_step(&mut app, 60.0);
    app.insert_resource(server);
    app.add_message::<SourceAssetChanged>();
    (app, root)
}

/// Runs frames until `n` more fixed steps have run.
fn step(app: &mut App, n: u64) {
    let goal = app.world().resource::<GoapStats>().tick + n;
    for _ in 0..(n + 2) * 64 {
        if app.world().resource::<GoapStats>().tick >= goal {
            return;
        }
        app.update();
    }
    panic!("goap did not reach tick {goal}");
}

fn status(app: &App, agent: Entity) -> GoapStatus {
    app.world().get::<GoapStatus>(agent).expect("status").clone()
}

/// The woodcutter with the axe route taken away: chopping now costs more than gathering sticks.
fn without_the_axe_route() -> String {
    WOODCUTTER.replace("cost: 2.0", "cost: 20.0")
}

#[test]
fn hot_reload_replans_on_the_next_tick() {
    let (mut app, root) = project("goap-asset");
    app.insert_resource(GoapSettings {
        plan_latency_ticks: 4,
        ..GoapSettings::default()
    });
    let file = root.join("assets/ai/wood.goap.ron");
    write_atomic(&file, WOODCUTTER);
    let mut board = Blackboard::new();
    board.insert("axe_available", true);
    let agent = app
        .world_mut()
        .spawn((GoapAgent::from_path("ai/wood.goap.ron", ""), board))
        .id();

    // The first fixed step binds the file and starts a search; the plan lands after the latency.
    step(&mut app, 1);
    assert_eq!(
        status(&app, agent).plans_started,
        1,
        "bound and searching on the first step"
    );
    step(&mut app, 4);
    let first = status(&app, agent);
    assert_eq!(first.state, GoapState::Executing);
    assert_eq!(first.steps, ["pick_up_axe", "chop_tree", "craft_table"]);
    {
        let goap = app.world().get::<GoapAgent>(agent).expect("agent");
        assert_eq!(goap.generation(), 1);
        assert_eq!(goap.current_leaf(), Some("game::PickUpAxe"));
    }

    // Edit the file. The next frame rebinds; the next fixed step starts the new search.
    write_atomic(&file, &without_the_axe_route());
    app.world_mut()
        .write_message(SourceAssetChanged::new(file.clone()));
    let started = app.world().resource::<GoapStats>().plans_started_total;
    step(&mut app, 1);
    let after = status(&app, agent);
    assert_eq!(
        app.world().resource::<GoapStats>().plans_started_total,
        started + 1,
        "exactly one search, on the step after the reload"
    );
    assert_eq!(after.plans_started, 2);
    assert_eq!(after.replans, 1);
    assert_eq!(after.state, GoapState::Planning, "the old plan was dropped");
    assert_eq!(
        app.world().get::<GoapAgent>(agent).expect("agent").generation(),
        2
    );
    step(&mut app, 4);
    assert_eq!(status(&app, agent).steps, ["collect_sticks", "craft_table"]);

    // A broken edit keeps the running asset and says why; nothing replans.
    write_atomic(&file, "( not ron");
    app.world_mut()
        .write_message(SourceAssetChanged::new(file.clone()));
    let started = app.world().resource::<GoapStats>().plans_started_total;
    step(&mut app, 2);
    assert_eq!(app.world().resource::<GoapStats>().plans_started_total, started);
    assert_eq!(status(&app, agent).steps, ["collect_sticks", "craft_table"]);
    let error = app
        .world()
        .resource::<GoapDefs>()
        .slot("ai/wood.goap.ron")
        .and_then(|slot| slot.error.clone())
        .expect("the failure is recorded");
    assert_eq!(error.reason, "parse");

    // A file that compiles but breaks a rule is refused the same way, with its code.
    write_atomic(&file, &WOODCUTTER.replace("cost: 5.0", "cost: -5.0"));
    app.world_mut().write_message(SourceAssetChanged::new(file));
    step(&mut app, 1);
    let slot = app
        .world()
        .resource::<GoapDefs>()
        .slot("ai/wood.goap.ron")
        .cloned()
        .expect("slot");
    assert_eq!(slot.error.map(|e| e.reason), Some("bad_cost"));
    assert_eq!(slot.generation, 2, "still the second generation");
    std::fs::remove_dir_all(&root).ok();
}

#[test]
fn an_agent_without_a_goal_name_works_toward_the_highest_priority_goal() {
    let (mut app, root) = project("goap-priority");
    let text = WOODCUTTER.replace(
        r#"goals: [(name: "table", priority: 1.0, conditions: [Is("has_table", true)])]"#,
        r#"goals: [
        (name: "table", priority: 1.0, conditions: [Is("has_table", true)]),
        (name: "armed", priority: 5.0, conditions: [Is("has_axe", true)]),
    ]"#,
    );
    write_atomic(&root.join("assets/ai/two.goap.ron"), &text);
    let mut board = Blackboard::new();
    board.insert("axe_available", true);
    let agent = app
        .world_mut()
        .spawn((GoapAgent::from_path("ai/two.goap.ron", ""), board))
        .id();
    step(&mut app, 3);
    assert_eq!(status(&app, agent).steps, ["pick_up_axe"], "armed first");
    // Arm the agent: the next goal is the table.
    app.world_mut()
        .get_mut::<Blackboard>(agent)
        .expect("board")
        .insert("has_axe", true);
    step(&mut app, 3);
    assert_eq!(status(&app, agent).steps, ["chop_tree", "craft_table"]);

    // A named goal is followed whatever the priorities say; an unknown name plans nothing.
    let named = app
        .world_mut()
        .spawn((GoapAgent::from_path("ai/two.goap.ron", "table"), {
            let mut board = Blackboard::new();
            board.insert("axe_available", true);
            board
        }))
        .id();
    let missing = app
        .world_mut()
        .spawn((GoapAgent::from_path("ai/missing.goap.ron", ""), Blackboard::new()))
        .id();
    step(&mut app, 3);
    assert_eq!(
        status(&app, named).steps,
        ["pick_up_axe", "chop_tree", "craft_table"]
    );
    assert_eq!(status(&app, missing).plans_started, 0, "nothing to plan with");
    assert_eq!(
        app.world()
            .resource::<GoapDefs>()
            .slot("ai/missing.goap.ron")
            .and_then(|s| s.error.as_ref().map(|e| e.reason)),
        Some("definition_not_found")
    );
    std::fs::remove_dir_all(&root).ok();
}
