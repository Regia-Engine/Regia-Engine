// SPDX-License-Identifier: MPL-2.0
//! Spec 143 § 4.2 acceptance: kit components raise logic-graph events with their payload, and
//! `kit::` actions in rules change the game. Every test steps the fixed schedule by hand; no wall
//! clock.

use regia_ai::blackboard::{BbValue, Blackboard};
use regia_ai::logic::LogicWorldBlackboards;
use regia_ai::{AiPlugin, BtTaskRegistry, LogicGraph, LogicGraphDef, LogicInbox};
use regia_app::prelude::*;
use regia_core::math::Vec3;
use regia_kit::{
    KitFilter, KitGameState, KitHealth, KitInputMap, KitInventory, KitMoveInput, KitMover3d, KitPickup,
    KitPlayState, KitPlugin, KitSettings, KitShape, KitTrigger,
};
use regia_scene::Transform;

fn app() -> App {
    let mut app = App::new();
    app.add_plugins(MinimalPlugins);
    enable_fixed_step(&mut app, 60.0);
    app.add_plugins((AiPlugin, KitPlugin));
    app.update();
    app
}

fn step(app: &mut App, steps: usize) {
    for _ in 0..steps {
        app.world_mut().run_schedule(FixedUpdate);
        app.world_mut().clear_trackers();
    }
}

fn at(x: f32, y: f32, z: f32) -> Transform {
    Transform {
        translation: Vec3::new(x, y, z),
        ..Transform::IDENTITY
    }
}

/// A logic graph (format v3) of `rules` with its blackboard and inbox.
fn logic(app: &App, rules: &str) -> (LogicGraph, Blackboard, LogicInbox) {
    let text = format!("(format_version: 3, rules: [{rules}])");
    let def = LogicGraphDef::from_ron(&text).expect("definition parses");
    let graph = LogicGraph::compile(&def, app.world().resource::<BtTaskRegistry>()).expect("graph compiles");
    (graph, Blackboard::new(), LogicInbox::default())
}

fn board(app: &App, e: Entity, key: &str) -> Option<BbValue> {
    app.world().get::<Blackboard>(e).and_then(|b| b.get(key).cloned())
}

fn health(app: &App, e: Entity) -> f32 {
    app.world().get::<KitHealth>(e).map_or(f32::NAN, |h| h.current)
}

fn set_position(app: &mut App, e: Entity, p: Vec3) {
    if let Some(mut t) = app.world_mut().get_mut::<Transform>(e) {
        t.translation = p;
    }
}

#[test]
fn kit_trigger_raises_event_with_other() {
    let mut app = app();
    let player = app
        .world_mut()
        .spawn((at(5.0, 0.0, 0.0), KitInputMap::default(), KitHealth::new(100.0)))
        .id();
    // Not a player: the default filter ignores it although it stands inside.
    let bystander = app
        .world_mut()
        .spawn((at(0.0, 0.0, 0.0), KitHealth::new(100.0)))
        .id();
    let rules = r#"
        (name: "hurt", event: EntityEvent("trigger_enter"), actions: [
            (task: "kit::Damage", set: { "amount": Literal(Float(25.0)), "target": BbRef("event/other") }),
            (task: "logic::SetBlackboard", set: { "key": Literal(String("entered")), "value": BbRef("event/other") }),
        ]),
        (name: "bye", event: EntityEvent("trigger_exit"), actions: [
            (task: "logic::SetBlackboard", set: { "key": Literal(String("left")), "value": BbRef("event/other") }),
        ])"#;
    let graph = logic(&app, rules);
    let pad = app
        .world_mut()
        .spawn((
            at(0.0, 0.0, 0.0),
            KitTrigger::new(KitShape::Sphere { radius: 1.0 }, KitFilter::Player),
            graph,
        ))
        .id();

    step(&mut app, 3);
    assert_eq!(board(&app, pad, "entered"), None, "nobody entered yet");
    assert_eq!(health(&app, player), 100.0);

    set_position(&mut app, player, Vec3::new(0.5, 0.0, 0.0));
    step(&mut app, 1);
    assert_eq!(
        board(&app, pad, "entered"),
        Some(BbValue::Entity(player.to_bits())),
        "event/other is the player"
    );
    assert_eq!(health(&app, player), 75.0, "the rule acted on event/other");
    assert_eq!(
        health(&app, bystander),
        100.0,
        "the filter skipped the non-player"
    );

    // Staying inside raises nothing more.
    step(&mut app, 10);
    assert_eq!(health(&app, player), 75.0);

    set_position(&mut app, player, Vec3::new(4.0, 0.0, 0.0));
    step(&mut app, 1);
    assert_eq!(board(&app, pad, "left"), Some(BbValue::Entity(player.to_bits())));

    // A disabled trigger ignores the player coming back.
    regia_kit::api::set_trigger_enabled(app.world_mut(), pad, false);
    set_position(&mut app, player, Vec3::ZERO);
    step(&mut app, 2);
    assert_eq!(health(&app, player), 75.0);
}

#[test]
fn kit_damage_to_zero_raises_died() {
    let mut app = app();
    let victim_rules = r#"
        (name: "hit", event: EntityEvent("damaged"), actions: [
            (task: "logic::SetBlackboard", set: { "key": Literal(String("last_hit")), "value": BbRef("event/amount") }),
        ]),
        (name: "dead", event: EntityEvent("died"), condition: Compare(key: "entity/health", op: Le, value: 0.0), actions: [
            (task: "logic::SetBlackboard", set: { "key": Literal(String("killer")), "value": BbRef("event/other") }),
            (task: "logic::SetBlackboard", set: { "key": Literal(String("deaths")), "op": Literal(String("increment")) }),
            (task: "kit::AddLives", set: { "amount": Literal(Int(-1)) }),
        ])"#;
    let graph = logic(&app, victim_rules);
    let victim = app
        .world_mut()
        .spawn((at(0.0, 0.0, 0.0), KitHealth::new(30.0), graph))
        .id();
    let attacker_rules = r#"
        (name: "swing", event: Timer(every_ticks: 1), actions: [
            (task: "kit::Damage", set: { "amount": Literal(Float(10.0)), "target": BbRef("victim") }),
        ])"#;
    let (graph, mut attacker_board, inbox) = logic(&app, attacker_rules);
    attacker_board.insert("victim", BbValue::Entity(victim.to_bits()));
    let attacker = app.world_mut().spawn((graph, attacker_board, inbox)).id();

    step(&mut app, 2);
    assert_eq!(health(&app, victim), 10.0);
    assert_eq!(board(&app, victim, "last_hit"), Some(BbValue::Float(10.0)));
    assert_eq!(board(&app, victim, "killer"), None);

    step(&mut app, 2);
    assert_eq!(health(&app, victim), 0.0);
    assert_eq!(board(&app, victim, "health"), Some(BbValue::Float(0.0)));
    assert_eq!(
        board(&app, victim, "killer"),
        Some(BbValue::Entity(attacker.to_bits()))
    );

    // Dead takes no more damage and dies once.
    step(&mut app, 10);
    assert_eq!(board(&app, victim, "deaths"), Some(BbValue::Int(1)));
    assert_eq!(app.world().resource::<KitGameState>().lives, 2);

    // Healing a dead entity does nothing; setting health brings it back.
    assert!(!regia_kit::api::heal(app.world_mut(), victim, 5.0));
    assert!(regia_kit::api::set_health(app.world_mut(), victim, 30.0));
    step(&mut app, 1);
    assert!(health(&app, victim) < 30.0, "damage applies again after revival");
}

#[test]
fn kit_pickup_counts_items() {
    let mut app = app();
    let collector_rules = r#"
        (name: "got", event: EntityEvent("picked_up"), actions: [
            (task: "logic::SetBlackboard", set: { "key": Literal(String("from")), "value": BbRef("event/other") }),
            (task: "logic::SetBlackboard", set: { "key": Literal(String("amount")), "value": BbRef("event/amount") }),
        ]),
        (name: "rich", event: Timer(every_ticks: 1), condition: Compare(key: "entity/items/coin", op: Ge, value: 4.0), actions: [
            (task: "logic::SetBlackboard", set: { "key": Literal(String("rich")), "value": Literal(Bool(true)) }),
        ])"#;
    let graph = logic(&app, collector_rules);
    let collector = app
        .world_mut()
        .spawn((at(5.0, 0.0, 0.0), KitInventory::default(), graph))
        .id();
    let coin_rules = r#"
        (name: "taken", event: EntityEvent("collected"), actions: [
            (task: "logic::SetBlackboard", set: { "key": Literal(String("by")), "value": BbRef("event/other") }),
            (task: "kit::AddScore", set: { "amount": Literal(Int(5)) }),
        ])"#;
    let graph = logic(&app, coin_rules);
    let coin = app
        .world_mut()
        .spawn((at(0.0, 0.0, 0.0), KitPickup::new("coin", 2), graph))
        .id();
    let mut respawning = KitPickup::new("coin", 2);
    respawning.respawn_s = 0.5;
    let gem = app.world_mut().spawn((at(0.0, 0.0, 10.0), respawning)).id();

    step(&mut app, 2);
    assert_eq!(
        app.world()
            .get::<KitInventory>(collector)
            .map(|i| i.count("coin")),
        Some(0)
    );

    set_position(&mut app, collector, Vec3::new(0.3, 0.0, 0.0));
    step(&mut app, 1);
    let count = |app: &App| {
        app.world()
            .get::<KitInventory>(collector)
            .map_or(-1, |i| i.count("coin"))
    };
    assert_eq!(count(&app), 2);
    assert_eq!(
        board(&app, collector, "from"),
        Some(BbValue::Entity(coin.to_bits()))
    );
    assert_eq!(board(&app, collector, "amount"), Some(BbValue::Int(2)));
    assert_eq!(board(&app, collector, "items/coin"), Some(BbValue::Int(2)));
    assert_eq!(
        board(&app, coin, "by"),
        Some(BbValue::Entity(collector.to_bits()))
    );
    assert_eq!(app.world().resource::<KitGameState>().score, 5);
    let game_score = app
        .world()
        .resource::<LogicWorldBlackboards>()
        .get("game")
        .and_then(|b| b.get("score").cloned());
    assert_eq!(
        game_score,
        Some(BbValue::Int(5)),
        "world/game/score mirrors the score"
    );

    // A taken pickup without respawn stays taken.
    step(&mut app, 30);
    assert_eq!(count(&app), 2);
    assert_eq!(board(&app, collector, "rich"), None);

    // The respawning one comes back after its delay.
    set_position(&mut app, collector, Vec3::new(0.0, 0.0, 10.0));
    step(&mut app, 1);
    assert_eq!(count(&app), 4);
    assert_eq!(
        app.world().get::<KitPickup>(gem).map(|p| p.available),
        Some(false)
    );
    step(&mut app, 31);
    assert_eq!(count(&app), 6, "collected again once respawned");
    assert_eq!(board(&app, collector, "rich"), Some(BbValue::Bool(true)));

    assert_eq!(
        regia_kit::api::take_item(app.world_mut(), collector, "coin", 7),
        None
    );
    assert_eq!(
        regia_kit::api::take_item(app.world_mut(), collector, "coin", 6),
        Some(0)
    );
}

#[test]
fn kit_wait_and_countdown_run_on_fixed_steps() {
    let mut app = app();
    let rules = r#"
        (name: "go", event: Start, actions: [
            (task: "kit::StartCountdown", set: { "key": Literal(String("round")), "seconds": Literal(Float(0.5)) }),
            (task: "kit::Wait", set: { "seconds": Literal(Float(0.25)) }),
            (task: "logic::SetBlackboard", set: { "key": Literal(String("waited")), "value": Literal(Bool(true)) }),
        ]),
        (name: "done", event: EntityEvent("timer_done"), actions: [
            (task: "logic::SetBlackboard", set: { "key": Literal(String("timer")), "value": BbRef("event/value") }),
            (task: "kit::Win"),
        ]),
        (name: "won", event: EntityEvent("game_won"), actions: [
            (task: "logic::SetBlackboard", set: { "key": Literal(String("won")), "value": Literal(Bool(true)) }),
        ])"#;
    let graph = logic(&app, rules);
    let host = app.world_mut().spawn(graph).id();

    step(&mut app, 10);
    assert_eq!(board(&app, host, "waited"), None, "0.25 s is 15 steps");
    step(&mut app, 6);
    assert_eq!(board(&app, host, "waited"), Some(BbValue::Bool(true)));
    let remaining = app
        .world()
        .resource::<LogicWorldBlackboards>()
        .get("game")
        .and_then(|b| b.get("round").cloned());
    assert!(
        matches!(remaining, Some(BbValue::Float(r)) if r > 0.0 && r < 0.5),
        "{remaining:?}"
    );
    assert_eq!(board(&app, host, "timer"), None);

    step(&mut app, 20);
    assert_eq!(board(&app, host, "timer"), Some(BbValue::String("round".into())));
    step(&mut app, 2);
    assert_eq!(app.world().resource::<KitGameState>().state, KitPlayState::Won);
    assert_eq!(
        board(&app, host, "won"),
        Some(BbValue::Bool(true)),
        "a graph hears its own game_won"
    );
}

#[test]
fn kit_mover_lands_jumps_and_falls_out() {
    let mut app = app();
    app.world_mut().insert_resource(KitSettings {
        ground_plane: Some(0.0),
        fell_out_y: -20.0,
    });
    let rules = r#"
        (name: "land", event: EntityEvent("landed"), actions: [
            (task: "logic::SetBlackboard", set: { "key": Literal(String("landings")), "op": Literal(String("increment")) }),
        ]),
        (name: "jump", event: EntityEvent("jumped"), actions: [
            (task: "logic::SetBlackboard", set: { "key": Literal(String("jumps")), "op": Literal(String("increment")) }),
        ]),
        (name: "fell", event: EntityEvent("fell_out"), actions: [
            (task: "kit::Teleport", set: { "x": Literal(Float(0.0)), "y": Literal(Float(1.0)), "z": Literal(Float(0.0)) }),
        ])"#;
    let graph = logic(&app, rules);
    let mover = app
        .world_mut()
        .spawn((
            at(0.0, 2.0, 0.0),
            KitMover3d::default(),
            KitMoveInput::default(),
            graph,
        ))
        .id();
    step(&mut app, 60);
    assert_eq!(board(&app, mover, "landings"), Some(BbValue::Int(1)));
    assert_eq!(board(&app, mover, "grounded"), Some(BbValue::Bool(true)));

    if let Some(mut input) = app.world_mut().get_mut::<KitMoveInput>(mover) {
        input.jump = true;
        input.axis = regia_core::math::Vec2::new(0.0, 1.0);
    }
    step(&mut app, 1);
    if let Some(mut input) = app.world_mut().get_mut::<KitMoveInput>(mover) {
        input.jump = false;
    }
    step(&mut app, 90);
    assert_eq!(board(&app, mover, "jumps"), Some(BbValue::Int(1)));
    assert_eq!(board(&app, mover, "landings"), Some(BbValue::Int(2)));
    let z = app
        .world()
        .get::<Transform>(mover)
        .map_or(0.0, |t| t.translation.z);
    assert!(z.abs() > 1.0, "the mover walked: z = {z}");

    // Off the floor: no ground plane, it falls past fell_out_y and the rule teleports it back.
    app.world_mut().insert_resource(KitSettings {
        ground_plane: None,
        fell_out_y: -20.0,
    });
    step(&mut app, 120);
    let y = app
        .world()
        .get::<Transform>(mover)
        .map_or(f32::NAN, |t| t.translation.y);
    assert!(y > -20.0, "teleported back up: y = {y}");
}

/// One step's scripted move intents, one per mover.
type InputFrame = Vec<(f32, f32, bool)>;

/// Deterministic pseudo-random intents (an LCG; no wall clock, no OS randomness).
fn scripted_inputs(seed: u64, movers: usize, steps: usize) -> Vec<InputFrame> {
    let mut s = seed;
    let mut next = move || {
        s = s
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        (s >> 33) as u32
    };
    (0..steps)
        .map(|_| {
            (0..movers)
                .map(|_| {
                    let x = (next() % 3) as f32 - 1.0;
                    let y = (next() % 3) as f32 - 1.0;
                    (x, y, next() % 29 == 0)
                })
                .collect()
        })
        .collect()
}

/// FNV-1a over the bits of every kit-visible number, in spawn order.
fn state_hash(app: &App, entities: &[Entity]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    let mut put = |v: u64| {
        for b in v.to_le_bytes() {
            h ^= u64::from(b);
            h = h.wrapping_mul(0x0100_0000_01b3);
        }
    };
    let world = app.world();
    for &e in entities {
        if let Some(t) = world.get::<Transform>(e) {
            for c in t.translation.to_array() {
                put(u64::from(c.to_bits()));
            }
        }
        if let Some(m) = world.get::<KitMover3d>(e) {
            for c in m.velocity.to_array() {
                put(u64::from(c.to_bits()));
            }
            put(u64::from(m.grounded));
        }
        if let Some(hp) = world.get::<KitHealth>(e) {
            put(u64::from(hp.current.to_bits()));
        }
        if let Some(inv) = world.get::<KitInventory>(e) {
            put(inv.count("coin") as u64);
        }
        if let Some(p) = world.get::<KitPickup>(e) {
            put(u64::from(p.available));
        }
    }
    let game = world.resource::<KitGameState>();
    put(game.score as u64);
    put(game.lives as u64);
    h
}

/// Runs the scripted scene: eight movers walk a floor with coins, hazards and a scoring pad; returns
/// the per-step state hashes.
fn scripted_run(inputs: &[InputFrame]) -> Vec<u64> {
    let mut app = app();
    app.world_mut().insert_resource(KitSettings {
        ground_plane: Some(0.0),
        fell_out_y: -20.0,
    });
    let movers = inputs.first().map_or(0, Vec::len);
    let mut entities = Vec::new();
    let mut mover_ids = Vec::new();
    for i in 0..movers {
        let e = app
            .world_mut()
            .spawn((
                at(i as f32 * 1.5, 1.0, 0.0),
                KitMover3d::default(),
                KitMoveInput::default(),
                KitHealth::new(100.0).with_invulnerability(0.5),
                KitInventory::default(),
            ))
            .id();
        mover_ids.push(e);
        entities.push(e);
    }
    for i in 0..12 {
        let x = (i % 4) as f32 * 2.5 - 2.0;
        let z = (i / 4) as f32 * 2.5 - 2.5;
        let mut coin = KitPickup::new("coin", 1);
        coin.respawn_s = 1.0;
        entities.push(app.world_mut().spawn((at(x, 0.5, z), coin)).id());
    }
    for i in 0..3 {
        entities.push(
            app.world_mut()
                .spawn((
                    at(i as f32 * 4.0 - 4.0, 0.5, 3.0),
                    regia_kit::KitHitbox {
                        shape: KitShape::Sphere { radius: 1.0 },
                    },
                    regia_kit::KitDamageOnTouch::default(),
                ))
                .id(),
        );
    }
    let pad_rules = r#"
        (name: "score", event: EntityEvent("trigger_enter"), actions: [
            (task: "kit::AddScore", set: { "amount": Literal(Int(1)) }),
            (task: "kit::Launch", set: { "target": BbRef("event/other"), "y": Literal(Float(6.0)) }),
        ])"#;
    let graph = logic(&app, pad_rules);
    entities.push(
        app.world_mut()
            .spawn((
                at(0.0, 0.0, -3.0),
                KitTrigger::new(KitShape::Sphere { radius: 1.5 }, KitFilter::Team(0)),
                graph,
            ))
            .id(),
    );

    let mut trace = Vec::with_capacity(inputs.len());
    for frame in inputs {
        for (&e, &(x, y, jump)) in mover_ids.iter().zip(frame) {
            if let Some(mut input) = app.world_mut().get_mut::<KitMoveInput>(e) {
                input.axis = regia_core::math::Vec2::new(x, y);
                input.jump = jump;
            }
        }
        step(&mut app, 1);
        trace.push(state_hash(&app, &entities));
    }
    trace
}

#[test]
fn kit_scripted_runs_and_replay_match() {
    let inputs = scripted_inputs(7, 8, 600);
    let first = scripted_run(&inputs);
    let second = scripted_run(&scripted_inputs(7, 8, 600));
    assert_eq!(first, second, "two runs of the same script");
    // The replay feeds the recorded log back.
    let log: Vec<InputFrame> = inputs.clone();
    let replay = scripted_run(&log);
    assert_eq!(first, replay, "replay of the recorded inputs");
    // The hash sees the game: another script diverges.
    let other = scripted_run(&scripted_inputs(8, 8, 600));
    assert_ne!(first.last(), other.last());
}

// ---- Movement against colliders ----

fn physics_app() -> App {
    let mut app = App::new();
    app.add_plugins(MinimalPlugins);
    enable_fixed_step(&mut app, 60.0);
    app.add_plugins((
        regia_scene::ScenePlugin,
        regia_physics::PhysicsPlugin,
        AiPlugin,
        KitPlugin,
    ));
    app.update();
    app
}

/// A static slab 0.1 m thick whose top is at `top`.
fn slab(app: &mut App, x: f32, top: f32) {
    app.world_mut().spawn((
        at(x, top - 0.05, 0.0),
        regia_physics::RigidBody::static_body(),
        regia_physics::Collider {
            shape: regia_physics::ColliderShape::Box {
                half_extents: Vec3::new(2.0, 0.05, 2.0),
            },
            ..regia_physics::Collider::default()
        },
    ));
}

fn mover(app: &App, e: Entity) -> KitMover3d {
    app.world().get::<KitMover3d>(e).expect("mover").clone()
}

fn position(app: &App, e: Entity) -> Vec3 {
    app.world().get::<Transform>(e).expect("transform").translation
}

#[test]
fn a_fast_fall_lands_on_a_thin_floor() {
    let mut app = physics_app();
    slab(&mut app, 0.0, 0.0);
    step(&mut app, 3);
    // From 0.7 m a step per second a hundred times: 1 m to 3 m per step.
    for speed in [60.0, 120.0, 180.0] {
        for height in [0.7, 1.3, 2.9, 20.1] {
            let e = app
                .world_mut()
                .spawn((
                    at(0.0, height, 0.0),
                    KitMover3d {
                        velocity: Vec3::new(0.0, -speed, 0.0),
                        ..KitMover3d::default()
                    },
                ))
                .id();
            step(&mut app, 30);
            let y = position(&app, e).y;
            assert!(y.abs() < 1e-3, "{speed} m/s from {height} m ended at {y}");
            assert!(mover(&app, e).grounded);
            app.world_mut().despawn(e);
        }
    }
}

/// A fast fall lands on what was under the feet, not on a shelf that was above them.
#[test]
fn a_fast_fall_is_not_lifted_onto_a_shelf_it_started_below() {
    let mut app = physics_app();
    slab(&mut app, 0.0, 1.0);
    slab(&mut app, 0.0, -10.0);
    step(&mut app, 3);
    let e = app
        .world_mut()
        .spawn((
            at(0.0, 0.7, 0.0),
            KitMover3d {
                velocity: Vec3::new(0.0, -60.0, 0.0),
                ..KitMover3d::default()
            },
        ))
        .id();
    step(&mut app, 30);
    let y = position(&app, e).y;
    assert!((y + 10.0).abs() < 1e-3, "landed at {y}");
}

/// The kit reads the actions evaluated in the same fixed step, in every plugin order.
#[test]
fn the_kit_reads_the_input_of_the_same_step() {
    use regia_input::prelude::*;
    for kit_first in [true, false] {
        let mut app = App::new();
        app.add_plugins(MinimalPlugins);
        enable_fixed_step(&mut app, 60.0);
        let config = InputConfig::new()
            .action("Move", ActionKind::Axis2D)
            .action("Jump", ActionKind::Button);
        let input = InputPlugin::new(config).with_devices(false);
        if kit_first {
            app.add_plugins((AiPlugin, KitPlugin, input));
        } else {
            app.add_plugins((input, AiPlugin, KitPlugin));
        }
        let e = app
            .world_mut()
            .spawn((at(0.0, 0.0, 0.0), KitInputMap::default()))
            .id();
        app.update();
        for (frame, value) in [1.0, -1.0, 0.0, 1.0].into_iter().enumerate() {
            let mut injection = app.world_mut().resource_mut::<regia_input::InputInjection>();
            injection.hold("Move", Vec3::new(value, 0.0, 0.0));
            injection.hold("Jump", Vec3::new(value.max(0.0), 0.0, 0.0));
            step(&mut app, 1);
            let read = app.world().get::<KitMoveInput>(e).copied().expect("move input");
            assert_eq!(
                (read.axis.x, read.jump),
                (value, value > 0.0),
                "step {frame}, kit added first: {kit_first}"
            );
        }
    }
}

/// `kit::Launch` throws the mover in the launch direction until it lands; walking adds to it, and
/// the walk after the landing is the plain walk.
#[test]
fn a_launch_keeps_its_horizontal_part_until_the_landing() {
    let mut app = app();
    app.insert_resource(KitSettings {
        ground_plane: Some(0.0),
        ..KitSettings::default()
    });
    let e = app
        .world_mut()
        .spawn((at(0.0, 0.0, 0.0), KitMover3d::default(), KitMoveInput::default()))
        .id();
    step(&mut app, 2);
    assert!(mover(&app, e).grounded);
    assert!(regia_kit::api::launch(
        app.world_mut(),
        e,
        Vec3::new(4.0, 5.0, 0.0)
    ));
    step(&mut app, 10);
    let velocity = mover(&app, e).velocity;
    assert_eq!((velocity.x, velocity.z), (4.0, 0.0));
    assert!((position(&app, e).x - 40.0 / 60.0).abs() < 1e-4);
    // Steering in the air adds the walk speed to it, a second launch adds to the first.
    if let Some(mut input) = app.world_mut().get_mut::<KitMoveInput>(e) {
        input.axis = regia_core::math::Vec2::new(0.0, 1.0);
    }
    assert!(regia_kit::api::launch(
        app.world_mut(),
        e,
        Vec3::new(1.0, 0.0, 0.0)
    ));
    step(&mut app, 1);
    let velocity = mover(&app, e).velocity;
    assert_eq!((velocity.x, velocity.z), (5.0, -5.0));
    step(&mut app, 60);
    assert!(mover(&app, e).grounded);
    let velocity = mover(&app, e).velocity;
    assert_eq!(
        (velocity.x, velocity.z),
        (0.0, -5.0),
        "the plain walk after the landing"
    );
    // A teleport ends a launch.
    assert!(regia_kit::api::launch(
        app.world_mut(),
        e,
        Vec3::new(4.0, 5.0, 0.0)
    ));
    assert!(regia_kit::api::teleport(
        app.world_mut(),
        e,
        Vec3::new(0.0, 3.0, 0.0)
    ));
    step(&mut app, 1);
    assert_eq!(mover(&app, e).velocity.x, 0.0);
}

/// `fell_out` compares the feet, wherever the entity's origin is on the body.
#[test]
fn fell_out_is_measured_at_the_feet() {
    let mut app = app();
    app.insert_resource(KitSettings {
        ground_plane: None,
        fell_out_y: 0.0,
    });
    let spawn = |app: &mut App, y: f32| {
        let mover = KitMover3d {
            foot_offset: 1.0,
            gravity: 0.0,
            ..KitMover3d::default()
        };
        app.world_mut().spawn((at(0.0, y, 0.0), mover)).id()
    };
    let (above, below) = (spawn(&mut app, 1.1), spawn(&mut app, 0.9));
    step(&mut app, 1);
    assert!(!mover(&app, above).fell_out);
    assert!(mover(&app, below).fell_out, "the feet are at -0.1");
    // Back only when the feet are.
    set_position(&mut app, below, Vec3::new(0.0, 0.95, 0.0));
    step(&mut app, 1);
    assert!(mover(&app, below).fell_out);
    set_position(&mut app, below, Vec3::new(0.0, 1.0, 0.0));
    step(&mut app, 1);
    assert!(!mover(&app, below).fell_out);
}
