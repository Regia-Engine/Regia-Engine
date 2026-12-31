// SPDX-License-Identifier: MPL-2.0
//! Spec 102 § 13 P3 acceptance in the umbrella crate (ADR-7268): one logic graph per integration,
//! run through `AiPlugin` + `regia::logic_bridge::LogicBridgePlugin`. Fixed steps and counters only.
//!
//! Run: `cargo test -p regia --features logic,lua,net --test logic_integrations`.
#![cfg(feature = "logic")]

use regia::ai::logic::{LogicGraphStatus, LogicWorldBlackboards};
use regia::ai::{AiPlugin, BbValue, Blackboard, BtTaskRegistry, LogicGraph, LogicGraphDef, LogicInbox};
use regia::logic_bridge::LogicBridgePlugin;
use regia_app::prelude::*;

fn app() -> App {
    let mut app = App::new();
    app.add_plugins(MinimalPlugins)
        .add_plugins(AiPlugin)
        .add_plugins(LogicBridgePlugin);
    app
}

fn spawn(app: &mut App, text: &str) -> Entity {
    let def = LogicGraphDef::from_ron(text).expect("parses");
    let graph = LogicGraph::compile(&def, app.world().resource::<BtTaskRegistry>()).expect("compiles");
    app.world_mut()
        .spawn((graph, Blackboard::new(), LogicInbox::default()))
        .id()
}

fn step(app: &mut App) {
    app.world_mut().run_schedule(FixedUpdate);
}

fn emit(app: &mut App, e: Entity, name: &str) {
    app.world_mut()
        .get_mut::<LogicInbox>(e)
        .expect("inbox")
        .push(name);
}

fn fires(app: &App, e: Entity, rule: &str) -> u64 {
    app.world()
        .get::<LogicGraphStatus>(e)
        .and_then(|s| s.rules.iter().find(|r| r.name == rule).map(|r| r.fires))
        .expect("rule status")
}

fn local(app: &App, e: Entity, name: &str) -> Option<BbValue> {
    app.world()
        .get::<LogicGraph>(e)
        .and_then(|g| g.locals().get(name).cloned())
}

fn trace(app: &App, e: Entity) -> Vec<String> {
    app.world()
        .get::<LogicGraphStatus>(e)
        .map(|s| s.trace.clone())
        .unwrap_or_default()
}

// ---- P3.4 world scope, through the app ----------------------------------------------------------------------

#[test]
fn p3_4_world_scope_runs_through_the_ai_plugin() {
    let mut app = app();
    let a = spawn(
        &mut app,
        r#"(format_version: 1, world: ["gatehouse"], rules: [(name: "raise", event: EntityEvent("go"), actions: [
            (task: "logic::SetBlackboard", set: { "key": Literal(String("world/gatehouse/alarm")), "value": Literal(Bool(true)) })])])"#,
    );
    let b = spawn(
        &mut app,
        r#"(format_version: 1, world: ["gatehouse"], locals: [(name: "n", default: Int(0))], rules: [
            (name: "respond", event: BlackboardChanged(key: "world/gatehouse/alarm"), condition: Key("world/gatehouse/alarm"), actions: [
            (task: "logic::SetBlackboard", set: { "key": Literal(String("local/n")), "op": Literal(String("increment")) })])])"#,
    );
    step(&mut app);
    emit(&mut app, a, "go");
    step(&mut app);
    step(&mut app);
    assert_eq!(local(&app, b, "n"), Some(BbValue::Int(1)));
    assert_eq!(
        app.world()
            .resource::<LogicWorldBlackboards>()
            .get("gatehouse")
            .and_then(|g| g.get("alarm")),
        Some(&BbValue::Bool(true))
    );
}

// ---- P3 input actions ------------------------------------------------------------------------------------------

#[test]
fn p3_an_input_action_of_the_possessed_entity_raises_its_arm() {
    use regia::framework::player::PlayerController;
    use regia_input::{ActionKind, InputConfig, InputInjection, InputPlugin};
    let mut app = app();
    app.insert_resource(TimeUpdateStrategy::ManualDuration(
        std::time::Duration::from_millis(50),
    ))
    .add_plugins(InputPlugin::new(
        InputConfig::new().action("use", ActionKind::Button),
    ));
    let pawn = spawn(
        &mut app,
        r#"(format_version: 1, locals: [(name: "n", default: Int(0))], rules: [
            (name: "use", event: InputAction(action: "use"), actions: [
            (task: "logic::SetBlackboard", set: { "key": Literal(String("local/n")), "op": Literal(String("increment")) })])])"#,
    );
    // Another graph that no controller possesses never hears the action.
    let other = spawn(
        &mut app,
        r#"(format_version: 1, rules: [(name: "use", event: InputAction(action: "use"))])"#,
    );
    app.world_mut().spawn(PlayerController {
        player_index: 0,
        possessed: pawn,
        view_target: pawn,
        context_stack: Vec::new(),
    });
    app.update();
    // Held over frames 3 and 4 (several fixed steps): one press edge.
    app.world_mut()
        .resource_mut::<InputInjection>()
        .schedule("use", regia_core::math::Vec3::X, 3, 2);
    for _ in 0..6 {
        app.update();
    }
    assert_eq!(
        fires(&app, pawn, "use"),
        1,
        "one press, one event: {:?}",
        trace(&app, pawn)
    );
    assert_eq!(local(&app, pawn, "n"), Some(BbValue::Int(1)));
    assert_eq!(fires(&app, other, "use"), 0);
}

// ---- P3.1 sequencer, P3.2 audio (client) -----------------------------------------------------------------------

#[cfg(feature = "client")]
#[test]
fn p3_1_a_rule_starts_a_sequence_on_a_bound_target_and_its_markers_come_back() {
    use regia::framework::sequencer::{
        Binding, Sequence, SequenceBindings, SequenceLibrary, SequencePlayer, SequencerPlugin,
    };
    use regia::logic_bridge::LogicSequenceSource;
    use std::time::Duration;
    let mut app = app();
    app.add_plugins((
        regia_scene::ScenePlugin,
        regia_input::InputPlugin::new(regia_input::InputConfig::new()),
        SequencerPlugin,
    ))
    .insert_resource(TimeUpdateStrategy::ManualDuration(Duration::from_millis(100)));
    let sequence = Sequence::from_ron(
        r#"(version: 5, name: "door", markers: [(name: "creak", time: 0.15), (name: "slam", time: 0.35)])"#,
    )
    .expect("sequence parses");
    app.world_mut()
        .get_resource_or_init::<SequenceLibrary>()
        .insert("door.seq.ron", sequence);
    let door = app.world_mut().spawn_empty().id();
    let graph = spawn(
        &mut app,
        r#"(format_version: 1, locals: [(name: "creaks", default: Int(0))], rules: [
            (name: "open", event: EntityEvent("open"), actions: [
                (task: "logic::PlaySequence", set: { "sequence": Literal(String("door.seq.ron")), "target": BbRef("door"), "bind": Literal(String("door")) })]),
            (name: "creaked", event: OnSequenceMarker(sequence: "door.seq.ron", marker: "creak"), actions: [
                (task: "logic::SetBlackboard", set: { "key": Literal(String("local/creaks")), "op": Literal(String("increment")) })]),
            (name: "slammed", event: OnSequenceMarker(sequence: "door.seq.ron", marker: "slam")),
        ])"#,
    );
    app.world_mut()
        .get_mut::<Blackboard>(graph)
        .expect("bb")
        .insert("door", door);
    app.update();
    emit(&mut app, graph, "open");
    for _ in 0..12 {
        app.update();
    }
    let mut players = app
        .world_mut()
        .query::<(&SequencePlayer, &SequenceBindings, &LogicSequenceSource)>();
    let started: Vec<_> = players
        .iter(app.world())
        .map(|(_, b, s)| (b.get("door"), s.clone()))
        .collect();
    assert_eq!(started.len(), 1, "one player started");
    assert_eq!(started[0].0, Some(Binding::Entity(door)), "bound to the target");
    assert_eq!(started[0].1.graph, graph);
    assert_eq!(fires(&app, graph, "creaked"), 1, "{:?}", trace(&app, graph));
    assert_eq!(fires(&app, graph, "slammed"), 1, "{:?}", trace(&app, graph));
    assert_eq!(local(&app, graph, "creaks"), Some(BbValue::Int(1)));
}

#[cfg(feature = "client")]
#[test]
fn p3_2_play_cue_plays_the_named_cue_through_the_cue_path() {
    use regia::audio::{Audio, AudioSettings, CueEntry, SoundAsset, SoundClip, SoundCue};
    let mut app = app();
    let mut audio = Audio::new(&AudioSettings {
        headless: true,
        ..Default::default()
    });
    let clip = SoundClip::new(vec![0.1_f32; 4800], 48_000).expect("clip");
    audio.register_cue(SoundCue::new(
        "creak",
        vec![CueEntry {
            asset: SoundAsset::from_clip(&clip),
            weight: 1.0,
        }],
    ));
    app.insert_resource(audio);
    let graph = spawn(
        &mut app,
        r#"(format_version: 1, rules: [
            (name: "by_path", event: EntityEvent("a"), actions: [(task: "logic::PlayCue", set: { "cue": Literal(String("audio/door/creak.cue.ron")) })]),
            (name: "by_name", event: EntityEvent("b"), actions: [(task: "logic::PlayCue", set: { "cue": Literal(String("creak")) })]),
            (name: "missing", event: EntityEvent("c"), actions: [(task: "logic::PlayCue", set: { "cue": Literal(String("nothing")) })]),
        ])"#,
    );
    step(&mut app);
    let before = app.world().resource::<Audio>().played_count();
    emit(&mut app, graph, "a");
    emit(&mut app, graph, "b");
    emit(&mut app, graph, "c");
    step(&mut app);
    assert_eq!(app.world().resource::<Audio>().played_count(), before + 2);
    let failed: Vec<String> = trace(&app, graph)
        .into_iter()
        .filter(|l| l.contains("action_failed"))
        .collect();
    assert_eq!(failed.len(), 1, "{failed:?}");
    assert!(failed[0].contains("missing 0 logic::PlayCue"), "{failed:?}");
    let registry = app.world().resource::<BtTaskRegistry>();
    assert!(registry.is_presentation("logic::PlayCue"));
    assert!(registry.is_presentation("logic::PlaySequence"));
}

// ---- P3.3 Lua ---------------------------------------------------------------------------------------------------

#[cfg(any(feature = "lua", feature = "luau"))]
mod lua {
    use super::*;
    use regia::logic_bridge::{LogicLuaUnrouted, LogicModHost};
    use regia::lua::{EcsModWorld, LuaLimits, LuaMods, ModFiles, ModStatus};

    const MAIN: &str = r#"
        function door(args)
            regia.emit("door_called", args.speed * 2)
            if args.speed > 5 then return false end
            return true
        end
        function boom(args) error("kaboom") end
        function ping(args)
            regia.emit("pinged", 1, args.who)
            regia.emit("mine", 2)
            regia.emit("stray", 3, args.nobody)
        end
    "#;

    fn lua_app() -> App {
        let mut app = app();
        let files = ModFiles::from_map([
            (
                "luamod.ron",
                r#"(format_version: 1, id: "doors", name: "Doors", version: "1.0.0", entry: "main.lua", api_version: 1)"#,
            ),
            ("main.lua", MAIN),
        ]);
        let mut mods = LuaMods::new(7, LuaLimits::default());
        mods.load(files, &mut EcsModWorld::new(app.world_mut()))
            .expect("the mod loads");
        app.insert_resource(mods);
        app
    }

    #[test]
    fn p3_3_call_lua_passes_its_set_map_and_a_lua_error_fails_only_the_action() {
        let mut app = lua_app();
        let graph = spawn(
            &mut app,
            r#"(format_version: 1, locals: [(name: "after", default: Int(0))], rules: [
                (name: "slow", event: EntityEvent("slow"), actions: [
                    (task: "logic::CallLua", set: { "mod": Literal(String("doors")), "function": Literal(String("door")), "speed": Literal(Int(2)) }),
                    (task: "logic::SetBlackboard", set: { "key": Literal(String("local/after")), "op": Literal(String("increment")) })]),
                (name: "fast", event: EntityEvent("fast"), actions: [
                    (task: "logic::CallLua", set: { "mod": Literal(String("doors")), "function": Literal(String("door")), "speed": Literal(Int(9)) }),
                    (task: "logic::SetBlackboard", set: { "key": Literal(String("local/after")), "op": Literal(String("increment")) })]),
                (name: "boom", event: EntityEvent("boom"), actions: [
                    (task: "logic::CallLua", set: { "mod": Literal(String("doors")), "function": Literal(String("boom")) })]),
            ])"#,
        );
        step(&mut app);
        emit(&mut app, graph, "slow");
        emit(&mut app, graph, "fast");
        emit(&mut app, graph, "boom");
        step(&mut app);
        assert_eq!(
            local(&app, graph, "after"),
            Some(BbValue::Int(1)),
            "true succeeds, false fails"
        );
        let lines = trace(&app, graph);
        assert!(
            lines
                .iter()
                .any(|l| l.contains("action_failed fast 0 logic::CallLua")),
            "{lines:?}"
        );
        assert!(
            lines
                .iter()
                .any(|l| l.contains("action_failed boom 0 logic::CallLua")),
            "{lines:?}"
        );
        let mods = app.world().resource::<LuaMods>();
        assert_eq!(
            mods.get("doors").map(|m| m.status().clone()),
            Some(ModStatus::Active),
            "a Lua error leaves the mod enabled"
        );
        // The set map reached Lua as a table: the emitted value is speed * 2 (drained by the route
        // into the unrouted list, as no graph hosts the mod).
        step(&mut app);
        let unrouted = app.world().resource::<LogicLuaUnrouted>();
        let values: Vec<_> = unrouted
            .events
            .iter()
            .filter(|e| e.name == "door_called")
            .map(|e| e.value.clone())
            .collect();
        assert_eq!(
            values,
            [
                regia::lua::ScriptValue::Number(4.0),
                regia::lua::ScriptValue::Number(18.0)
            ]
        );
        // The graph still runs.
        emit(&mut app, graph, "slow");
        step(&mut app);
        assert_eq!(fires(&app, graph, "slow"), 2);
    }

    #[test]
    fn p3_3_regia_emit_with_a_target_reaches_that_graph_and_without_one_the_mod_host() {
        let mut app = lua_app();
        let target = spawn(
            &mut app,
            r#"(format_version: 1, rules: [(name: "pinged", event: EntityEvent("pinged"))])"#,
        );
        let host = spawn(
            &mut app,
            r#"(format_version: 1, rules: [(name: "mine", event: EntityEvent("mine")), (name: "pinged", event: EntityEvent("pinged"))])"#,
        );
        app.world_mut().entity_mut(host).insert(LogicModHost {
            mod_id: "doors".into(),
        });
        let caller = spawn(
            &mut app,
            r#"(format_version: 1, rules: [(name: "call", event: EntityEvent("go"), actions: [
                (task: "logic::CallLua", set: { "mod": Literal(String("doors")), "function": Literal(String("ping")), "who": BbRef("who"), "nobody": BbRef("nobody") })])])"#,
        );
        app.world_mut()
            .get_mut::<Blackboard>(caller)
            .expect("bb")
            .insert("who", target);
        // An entity without a logic graph: an event aimed at it is kept for the game.
        let nobody = app.world_mut().spawn_empty().id();
        app.world_mut()
            .get_mut::<Blackboard>(caller)
            .expect("bb")
            .insert("nobody", nobody);
        step(&mut app);
        emit(&mut app, caller, "go");
        step(&mut app); // the call emits; the route drains before the next AI step
        step(&mut app);
        assert_eq!(fires(&app, target, "pinged"), 1, "targeted");
        assert_eq!(
            fires(&app, host, "pinged"),
            0,
            "a targeted event goes to its target only"
        );
        assert_eq!(fires(&app, host, "mine"), 1, "untargeted: the mod's host entity");
        let unrouted = app.world().resource::<LogicLuaUnrouted>();
        assert!(
            unrouted
                .events
                .iter()
                .all(|e| e.name != "mine" && e.name != "pinged")
        );
        assert!(
            unrouted
                .events
                .iter()
                .any(|e| e.name == "stray" && e.target == Some(nobody.to_bits())),
            "an event aimed at an entity without a graph stays for the game"
        );
        // ADR-7268 addendum (intended v1 behaviour): only the event name crosses into the inbox —
        // the routed values (1, 2) are dropped, not written to any blackboard. The mod's Lua state
        // stays the source of truth; the game reads a value with `LuaMods::call_function` or from
        // `LogicLuaUnrouted` (unrouted events keep theirs, asserted above).
        let target_bb = app.world().get::<Blackboard>(target).expect("bb");
        assert!(
            target_bb.try_get_int("pinged").is_none() && target_bb.try_get_float("pinged").is_none(),
            "a routed Lua event stamps no payload key into the target blackboard"
        );
        let host_bb = app.world().get::<Blackboard>(host).expect("bb");
        assert!(
            host_bb.try_get_int("mine").is_none() && host_bb.try_get_float("mine").is_none(),
            "an untargeted routed Lua event stamps no payload key either"
        );
    }
}

// ---- P3.5 networking ---------------------------------------------------------------------------------------------

#[cfg(feature = "net")]
mod net {
    use super::*;
    use regia::logic_bridge::{net_logic_authority, route_net_messages};
    use regia::net::{NetRole, NetTick};

    /// The graph text uses the client-only `logic::PlayCue`, so this test needs `client` as well
    /// as `net` (a server-only `net` build registers no `PlayCue` and `spawn` fails with
    /// `unknown_task`; ADR-7268, review fixrev8).
    #[cfg(all(feature = "net", feature = "client"))]
    #[test]
    fn p3_5_on_a_proxy_sim_actions_skip_and_presentation_actions_run() {
        let mut app = app();
        // The plugin installed the NetRole-based authority.
        assert!(app.world().contains_resource::<regia::ai::LogicAuthority>());
        let text = r#"(format_version: 1, locals: [(name: "n", default: Int(0))], rules: [
            (name: "hit", event: EntityEvent("hit"), actions: [
                (task: "logic::SetBlackboard", set: { "key": Literal(String("local/n")), "op": Literal(String("increment")) }),
                (task: "logic::PlayCue", set: { "cue": Literal(String("creak")) })])])"#;
        let authority = spawn(&mut app, text);
        let proxy = spawn(&mut app, text);
        let local_only = spawn(&mut app, text);
        app.world_mut().entity_mut(authority).insert(NetRole::Authority);
        app.world_mut().entity_mut(proxy).insert(NetRole::Proxy);
        assert!(net_logic_authority(authority, app.world()));
        assert!(!net_logic_authority(proxy, app.world()));
        assert!(net_logic_authority(local_only, app.world()), "no role: local");
        step(&mut app);
        for e in [authority, proxy, local_only] {
            emit(&mut app, e, "hit");
        }
        step(&mut app);
        assert_eq!(local(&app, authority, "n"), Some(BbValue::Int(1)));
        assert_eq!(
            local(&app, proxy, "n"),
            Some(BbValue::Int(0)),
            "a proxy skips the sim action"
        );
        assert_eq!(local(&app, local_only, "n"), Some(BbValue::Int(1)));
        // The presentation action ran on the proxy too: without an `Audio` resource it fails, which
        // the trace records (a skipped action would leave no line).
        #[cfg(feature = "client")]
        for e in [authority, proxy] {
            assert!(
                trace(&app, e)
                    .iter()
                    .any(|l| l.contains("action_failed hit 1 logic::PlayCue")),
                "{:?}",
                trace(&app, e)
            );
        }
    }

    /// A test message (spec 70 § 6): the door bell, with the stable id `Ring`.
    #[derive(Debug, Clone, PartialEq, regia_net::Replicate)]
    struct Ring {
        loud: bool,
    }
    impl regia_net::NetMessage for Ring {
        const DIRECTION: regia_net::Direction = regia_net::Direction::ToServer;
        fn message_id() -> &'static str {
            "Ring"
        }
    }
    impl regia_net::ToServerMessage for Ring {}

    /// Ticks every logic graph of `world` once (the harness has no `App`, so no `AiPlugin`): the
    /// inbox moves into the graph, then one tick of one fixed step.
    fn tick_graphs(world: &mut World) {
        let mut query = world.query_filtered::<Entity, With<LogicGraph>>();
        let entities: Vec<Entity> = query.iter(world).collect();
        for e in entities {
            let Some(mut graph) = world.entity_mut(e).take::<LogicGraph>() else {
                continue;
            };
            let events = world
                .get_mut::<LogicInbox>(e)
                .map(|mut inbox| std::mem::take(&mut inbox.events))
                .unwrap_or_default();
            for event in events {
                graph.send_event(event);
            }
            let mut ctx = regia::ai::BtContext {
                world,
                entity: e,
                dt: 1.0 / 60.0,
            };
            graph.tick(&mut ctx, 1);
            world.entity_mut(e).insert(graph);
        }
    }

    /// Spec 70 § 10 test 1's harness: offline and listen-host runs of one graph that reacts to a
    /// net message give the same trace, tick by tick.
    #[test]
    fn p3_5_graph_traces_match_offline_and_on_the_listen_host() {
        use regia_ecs::ecs::system::RunSystemOnce;
        use regia_net::testing::LoopbackHub;
        use regia_net::{NetMode, NetSender, Replicated};
        fn setup(world: &mut World) {
            regia_net::message::register_net_message::<Ring>(world);
        }
        fn run(mode: NetMode) -> Vec<String> {
            let mut hub = LoopbackHub::new(mode, 7, setup);
            if mode == NetMode::ListenServer {
                hub.add_client();
            }
            let registry = {
                let mut r = BtTaskRegistry::default();
                regia::logic_bridge::register_tasks(&mut r);
                r
            };
            let def = LogicGraphDef::from_ron(
                r#"(format_version: 1, locals: [(name: "n", default: Int(0))], rules: [
                    (name: "rang", event: OnNetMessage(message: "Ring"), condition: Compare(key: "net_message_tick", op: Gt, value: 0.0), actions: [
                    (task: "logic::SetBlackboard", set: { "key": Literal(String("local/n")), "op": Literal(String("increment")) })])])"#,
            )
            .expect("parses");
            let graph = LogicGraph::compile(&def, &registry).expect("compiles");
            let s = &mut hub.server;
            s.gameplay
                .add_systems((route_net_messages::<Ring>, tick_graphs).chain());
            let door = s
                .world
                .spawn((
                    Replicated::default(),
                    graph,
                    Blackboard::new(),
                    LogicInbox::default(),
                ))
                .id();
            for step in 0..12 {
                if step == 3 || step == 7 {
                    hub.server
                        .world
                        .run_system_once(move |mut net: NetSender| {
                            net.send_to_server(door, Ring { loud: step == 7 })
                        })
                        .expect("system runs")
                        .expect("host rings");
                }
                hub.step();
            }
            hub.server
                .world
                .get::<LogicGraph>(door)
                .map(|g| g.trace().collect())
                .unwrap_or_default()
        }
        let offline = run(NetMode::Offline);
        let listen = run(NetMode::ListenServer);
        let fired: Vec<&String> = offline
            .iter()
            .filter(|l| l.contains("rule_matched rang"))
            .collect();
        assert_eq!(fired.len(), 2, "{offline:?}");
        assert_eq!(offline, listen, "the same packets give the same graph trace");
    }

    #[test]
    fn p3_5_applied_net_messages_reach_the_target_graph_in_application_order() {
        use regia::net::NetMessages;
        use regia::net::message::Received;
        use regia::net::session::PeerId;
        let run = |order: &[(u32, bool)]| -> (Vec<String>, i64) {
            let mut world = World::new();
            let registry = {
                let mut r = BtTaskRegistry::default();
                regia::logic_bridge::register_tasks(&mut r);
                r
            };
            let def = LogicGraphDef::from_ron(
                r#"(format_version: 1, locals: [(name: "n", default: Int(0))], rules: [
                    (name: "rang", event: OnNetMessage(message: "Ring"), actions: [
                    (task: "logic::SetBlackboard", set: { "key": Literal(String("local/n")), "op": Literal(String("increment")) })])])"#,
            )
            .expect("parses");
            let graph = LogicGraph::compile(&def, &registry).expect("compiles");
            let door = world
                .spawn((graph, Blackboard::new(), LogicInbox::default()))
                .id();
            let mut messages = NetMessages::<Ring>::default();
            for &(tick, loud) in order {
                messages.push(Received {
                    msg: Ring { loud },
                    target: Some(door),
                    from: PeerId(1),
                    sent_tick: NetTick(tick),
                    late: false,
                });
            }
            world.insert_resource(messages);
            route_net_messages::<Ring>(&mut world);
            let inbox = world.get::<LogicInbox>(door).expect("inbox").events.clone();
            let tick = world
                .get::<Blackboard>(door)
                .expect("bb")
                .get_int("net_message_tick");
            (inbox, tick)
        };
        let (inbox, tick) = run(&[(3, false), (5, true)]);
        assert_eq!(inbox, ["net_message:Ring", "net_message:Ring"]);
        assert_eq!(
            tick, 5,
            "the last applied message's tick, written before the events"
        );
        assert_eq!(
            run(&[(3, false), (5, true)]),
            run(&[(3, false), (5, true)]),
            "same packets, same result"
        );
    }

    /// KI-GP-028: the logic net route over a dedicated server plus a real client. The graphs
    /// above run the message route offline or on a listen-server host, or call
    /// `route_net_messages` directly on an already-populated `NetMessages` resource. Here the
    /// `Ring` message travels the harness transport the way a shipped client sends it: a client
    /// owns the replicated door, sends a `ToServer` `Ring` targeting it, and the dedicated
    /// server's gameplay route delivers `net_message:Ring` into the door's graph inbox, where the
    /// `OnNetMessage` rule fires. In-process, seeded, virtual time (`LoopbackHub::new` seed, fixed
    /// `hub.step()` ticks; no wall clock).
    #[test]
    fn logic_net_route_dedicated_server_and_client() {
        use regia::net::{NetId, NetMode, NetOwner, NetSender, Replicated};
        use regia_ecs::ecs::system::RunSystemOnce;
        use regia_net::testing::LoopbackHub;

        let mut hub = LoopbackHub::new(NetMode::DedicatedServer, 0xd474a2c1, |world| {
            regia_net::message::register_net_message::<Ring>(world);
        });
        let client = hub.add_client();
        let peer = hub.clients[client].peer;
        let registry = {
            let mut r = BtTaskRegistry::default();
            regia::logic_bridge::register_tasks(&mut r);
            r
        };
        let def = LogicGraphDef::from_ron(
            r#"(format_version: 1, locals: [(name: "n", default: Int(0))], rules: [
                (name: "rang", event: OnNetMessage(message: "Ring"), actions: [
                (task: "logic::SetBlackboard", set: { "key": Literal(String("local/n")), "op": Literal(String("increment")) })])])"#,
        )
        .expect("parses");
        let graph = LogicGraph::compile(&def, &registry).expect("compiles");
        // The graph is authoritative on the dedicated server; the client rings the door it owns.
        hub.server
            .gameplay
            .add_systems((route_net_messages::<Ring>, tick_graphs).chain());
        let door = hub
            .server
            .world
            .spawn((
                Replicated::default(),
                NetOwner(peer),
                graph,
                Blackboard::new(),
                LogicInbox::default(),
            ))
            .id();
        hub.run(4); // replicate the door to the client.
        let door_on_client = hub.clients[client]
            .world
            .resource::<regia::net::runtime::NetEntities>()
            .entity(
                hub.server
                    .world
                    .get::<NetId>(door)
                    .copied()
                    .expect("the door is replicated"),
            )
            .expect("the client sees its door");
        // The client rings once; the datagram reaches the dedicated server and the graph reacts.
        hub.clients[client]
            .world
            .run_system_once(move |mut net: NetSender| {
                net.send_to_server(door_on_client, Ring { loud: true })
            })
            .expect("system runs")
            .expect("the client sends Ring");
        hub.run(3);
        assert_eq!(
            server_local(&hub, door),
            Some(BbValue::Int(1)),
            "the server's graph heard the client's net_message:Ring"
        );
        // A second ring in a later step arrives in message order (a pure function of the packets).
        hub.clients[client]
            .world
            .run_system_once(move |mut net: NetSender| {
                net.send_to_server(door_on_client, Ring { loud: false })
            })
            .expect("system runs")
            .expect("the client rings again");
        hub.run(3);
        assert_eq!(server_local(&hub, door), Some(BbValue::Int(2)));
    }

    /// The `n` local of `door`'s graph on the hub server, after its gameplay route ticked it.
    fn server_local(hub: &regia_net::testing::LoopbackHub, door: Entity) -> Option<BbValue> {
        hub.server
            .world
            .get::<LogicGraph>(door)
            .and_then(|g| g.locals().get("n").cloned())
    }
}

// ---- One graph, every integration, through the agent dispatcher ------------------------------------------------

#[cfg(all(
    feature = "agent",
    feature = "client",
    any(feature = "lua", feature = "luau"),
    feature = "net"
))]
mod dispatcher {
    use super::*;
    use crossbeam_channel::Sender;
    use regia::agent::protocol::Request;
    use regia::agent::server::Inbound;
    use regia::audio::{Audio, AudioSettings, CueEntry, SoundAsset, SoundClip, SoundCue};
    use regia::framework::sequencer::{Sequence, SequenceLibrary};
    use regia::logic_bridge::LogicSequenceSource;
    use regia::lua::{EcsModWorld, LuaLimits, LuaMods, ModFiles};
    use serde_json::{Value, json};

    struct Client {
        app: App,
        inbox: Sender<Inbound>,
        next_id: u64,
    }

    impl Client {
        fn new() -> Self {
            let mut app = App::new();
            app.add_plugins(MinimalPlugins)
                .add_plugins(regia_scene::ScenePlugin)
                .add_plugins(regia_input::InputPlugin::new(regia_input::InputConfig::new()))
                .add_plugins(regia::agent::AgentPlugin)
                .add_plugins(AiPlugin)
                .add_plugins(LogicBridgePlugin)
                .add_plugins(regia::framework::sequencer::SequencerPlugin)
                .insert_resource(TimeUpdateStrategy::ManualDuration(
                    std::time::Duration::from_millis(50),
                ));
            app.finish_plugins();
            app.update();
            let (inbox, requests) = crossbeam_channel::unbounded::<Inbound>();
            app.world_mut()
                .insert_resource(regia::agent::AgentInbox(requests));
            let mut permissions = regia::agent::AgentPermissions::default();
            permissions.config.rate_limit_per_second = 10_000;
            app.world_mut().insert_resource(permissions);
            Self {
                app,
                inbox,
                next_id: 0,
            }
        }

        fn call(&mut self, method: &str, params: Value) -> Value {
            self.next_id += 1;
            let (reply, answer) = crossbeam_channel::bounded(1);
            let request = Request {
                jsonrpc: "2.0".into(),
                id: Some(json!(self.next_id)),
                method: method.into(),
                params: params.clone(),
            };
            self.inbox.send(Inbound { request, reply }).expect("inbox open");
            self.app.update();
            let response = answer
                .try_recv()
                .expect("the dispatcher answers within the frame");
            match (response.result, response.error) {
                (Some(value), None) => value,
                (_, error) => panic!("{method} {params}: {error:?}"),
            }
        }
    }

    /// Every phase-3 integration in one graph: a world board, a presentation sequence and cue, a Lua
    /// call, and the sequence-marker, input and net arms.
    const GRAPH: &str = r#"(format_version: 1, world: ["gatehouse"], locals: [(name: "marks", default: Int(0)), (name: "net", default: Int(0)), (name: "input", default: Int(0))], rules: [
        (name: "open", event: EntityEvent("open"), actions: [
            (task: "logic::PlaySequence", set: { "sequence": Literal(String("door.seq.ron")) }),
            (task: "logic::PlayCue", set: { "cue": Literal(String("audio/creak.cue.ron")) }),
            (task: "logic::CallLua", set: { "mod": Literal(String("doors")), "function": Literal(String("opened")), "speed": Literal(Int(3)), "self": BbRef("me") }),
            (task: "logic::SetBlackboard", set: { "key": Literal(String("world/gatehouse/open")), "value": Literal(Bool(true)) })]),
        (name: "marker", event: OnSequenceMarker(sequence: "door.seq.ron", marker: "creak"), actions: [
            (task: "logic::SetBlackboard", set: { "key": Literal(String("local/marks")), "op": Literal(String("increment")) })]),
        (name: "lua_said", event: EntityEvent("lua_opened")),
        (name: "rang", event: OnNetMessage(message: "Ring"), actions: [
            (task: "logic::SetBlackboard", set: { "key": Literal(String("local/net")), "op": Literal(String("increment")) })]),
        (name: "used", event: InputAction(action: "use"), actions: [
            (task: "logic::SetBlackboard", set: { "key": Literal(String("local/input")), "op": Literal(String("increment")) })]),
        (name: "alarm", event: BlackboardChanged(key: "world/gatehouse/alarm"), condition: Key("world/gatehouse/alarm")),
    ])"#;

    #[test]
    fn p3_a_graph_using_each_integration_runs_through_the_dispatcher() {
        let mut client = Client::new();
        let world = client.app.world_mut();
        world.get_resource_or_init::<SequenceLibrary>().insert(
            "door.seq.ron",
            Sequence::from_ron(r#"(version: 5, name: "door", markers: [(name: "creak", time: 0.1)])"#)
                .expect("sequence"),
        );
        let mut audio = Audio::new(&AudioSettings {
            headless: true,
            ..Default::default()
        });
        let clip = SoundClip::new(vec![0.1_f32; 4800], 48_000).expect("clip");
        audio.register_cue(SoundCue::new(
            "creak",
            vec![CueEntry {
                asset: SoundAsset::from_clip(&clip),
                weight: 1.0,
            }],
        ));
        world.insert_resource(audio);
        let mut mods = LuaMods::new(7, LuaLimits::default());
        mods.load(
            ModFiles::from_map([
                (
                    "luamod.ron",
                    r#"(format_version: 1, id: "doors", name: "Doors", version: "1.0.0", entry: "main.lua", api_version: 1)"#,
                ),
                (
                    "main.lua",
                    "function opened(args) regia.emit('lua_opened', args.speed, args.self) return true end",
                ),
            ]),
            &mut EcsModWorld::new(world),
        )
        .expect("mod loads");
        world.insert_resource(mods);

        // Compile through the agent, then spawn the graph (a host does that, as with scene loads).
        let compiled = client.call("logic.compile", json!({ "text": GRAPH }));
        assert_eq!(compiled["ok"], true, "{compiled}");
        let e = spawn(&mut client.app, GRAPH);
        // The Lua function targets its event back at the graph through `args.self`.
        client
            .app
            .world_mut()
            .get_mut::<Blackboard>(e)
            .expect("bb")
            .insert("me", e);
        let bits = e.to_bits();
        let played_before = client.app.world().resource::<Audio>().played_count();

        client.call("logic.emit", json!({ "entity": bits, "event": "open" }));
        for _ in 0..8 {
            client.app.update();
        }
        // The net and input arms through their inbox spellings (the bridges are tested above).
        client.call(
            "logic.emit",
            json!({ "entity": bits, "event": "net_message:Ring" }),
        );
        client.call(
            "logic.emit",
            json!({ "entity": bits, "event": "input_action:use" }),
        );
        client.call(
            "logic.world_set",
            json!({ "board": "gatehouse", "key": "alarm", "value": true }),
        );
        for _ in 0..3 {
            client.app.update();
        }
        let status = client.call("logic.status", json!({ "entity": bits }));
        let fires = |name: &str| {
            status["rules"]
                .as_array()
                .and_then(|r| r.iter().find(|r| r["name"] == name))
                .map(|r| r["fires"].clone())
                .unwrap_or_default()
        };
        assert_eq!(fires("open"), 1, "{status}");
        assert_eq!(fires("marker"), 1, "the sequence's marker came back: {status}");
        assert_eq!(
            fires("lua_said"),
            1,
            "the Lua call's targeted emit came back: {status}"
        );
        assert_eq!(fires("rang"), 1, "{status}");
        assert_eq!(fires("used"), 1, "{status}");
        assert_eq!(
            fires("alarm"),
            1,
            "the agent's world write woke the watch: {status}"
        );
        assert_eq!(status["locals"]["marks"], 1);
        assert_eq!(status["world"]["gatehouse/open"], true);
        assert_eq!(status["world"]["gatehouse/alarm"], true);
        let boards = client.call("logic.world", json!({ "board": "gatehouse" }));
        assert_eq!(boards["boards"]["gatehouse"]["open"], true);
        assert_eq!(
            client.app.world().resource::<Audio>().played_count(),
            played_before + 1,
            "the cue played once"
        );
        let mut players = client.app.world_mut().query::<&LogicSequenceSource>();
        assert_eq!(players.iter(client.app.world()).count(), 1);
        assert!(
            !status["trace"].as_array().is_some_and(|t| t
                .iter()
                .any(|l| l.as_str().is_some_and(|l| l.contains("action_failed")))),
            "{status}"
        );
    }
}

// ---- KI-GP-027 part 1 (ADR-10294): sequencer, audio and input nodes ------------------------------------------

/// The action templates the editor palette lists (`regia_ai::logic::INTEGRATION_ACTIONS`) are the
/// tasks this bridge registers, with the same presentation flag.
#[cfg(feature = "client")]
#[test]
fn ki_gp_027_the_palette_templates_match_the_registered_integration_tasks() {
    use regia::logic_bridge::{PLAY_CUE, PLAY_SEQUENCE, STOP_SEQUENCE};
    let app = app();
    let registry = app.world().resource::<BtTaskRegistry>();
    let templates = regia::ai::logic::INTEGRATION_ACTIONS;
    for template in &templates {
        assert!(
            registry.task_paths().any(|p| p == template.task),
            "{} is registered",
            template.task
        );
        assert_eq!(
            registry.is_presentation(template.task),
            template.presentation,
            "{}",
            template.task
        );
    }
    for path in [PLAY_SEQUENCE, STOP_SEQUENCE, PLAY_CUE] {
        assert!(
            templates.iter().any(|t| t.task == path),
            "{path} has a palette template"
        );
    }
}

#[cfg(feature = "client")]
fn sequencer_app() -> App {
    use regia::framework::sequencer::{Sequence, SequenceLibrary, SequencerPlugin};
    let mut app = app();
    app.add_plugins((
        regia_scene::ScenePlugin,
        regia_input::InputPlugin::new(regia_input::InputConfig::new()),
        SequencerPlugin,
    ))
    .insert_resource(TimeUpdateStrategy::ManualDuration(
        std::time::Duration::from_millis(100),
    ));
    let sequence =
        Sequence::from_ron(r#"(version: 5, name: "door", markers: [(name: "creak", time: 0.15)])"#)
            .expect("sequence parses");
    app.world_mut()
        .get_resource_or_init::<SequenceLibrary>()
        .insert("door.seq.ron", sequence);
    app
}

#[cfg(feature = "client")]
const SEQUENCE_GRAPH: &str = r#"(format_version: 1, rules: [
    (name: "open", event: EntityEvent("open"), actions: [
        (task: "logic::PlaySequence", set: { "sequence": Literal(String("door.seq.ron")), "target": BbRef("door"), "bind": Literal(String("door")) })]),
    (name: "open_other", event: EntityEvent("open_other"), actions: [
        (task: "logic::PlaySequence", set: { "sequence": Literal(String("door.seq.ron")), "target": BbRef("other"), "bind": Literal(String("door")) })]),
    (name: "creaked", event: OnSequenceMarker(sequence: "door.seq.ron", marker: "creak")),
    (name: "stop", event: EntityEvent("stop"), actions: [
        (task: "logic::StopSequence", set: { "sequence": Literal(String("door.seq.ron")) })]),
    (name: "stop_all", event: EntityEvent("stop_all"), actions: [(task: "logic::StopSequence")]),
    (name: "stop_bad", event: EntityEvent("stop_bad"), actions: [
        (task: "logic::StopSequence", set: { "sequence": Literal(Int(3)) })]),
])"#;

#[cfg(feature = "client")]
fn players(app: &mut App) -> Vec<Entity> {
    use regia::framework::sequencer::SequencePlayer;
    use regia::logic_bridge::LogicSequenceSource;
    let mut q = app
        .world_mut()
        .query_filtered::<Entity, (With<SequencePlayer>, With<LogicSequenceSource>)>();
    let mut out: Vec<Entity> = q.iter(app.world()).collect();
    out.sort();
    out
}

/// A rule that fires `PlaySequence` again restarts the player it started for that target (one
/// player per target, its markers come back once per play); `StopSequence` stops and despawns the
/// players the graph started, by name or all, and a bad name fails the action only.
#[cfg(feature = "client")]
#[test]
fn ki_gp_027_a_refire_restarts_its_player_and_stop_sequence_despawns_it() {
    use regia::framework::sequencer::{Binding, SequenceBindings, SequencePlayer};
    use regia::logic_bridge::LogicSequenceSource;
    let mut app = sequencer_app();
    let door = app.world_mut().spawn_empty().id();
    let other = app.world_mut().spawn_empty().id();
    let graph = spawn(&mut app, SEQUENCE_GRAPH);
    {
        let mut bb = app.world_mut().get_mut::<Blackboard>(graph).expect("bb");
        bb.insert("door", door);
        bb.insert("other", other);
    }
    app.update();
    for _ in 0..3 {
        emit(&mut app, graph, "open");
        for _ in 0..4 {
            app.update();
        }
    }
    assert_eq!(fires(&app, graph, "open"), 3);
    assert_eq!(players(&mut app).len(), 1, "three fires, one player");
    assert_eq!(
        fires(&app, graph, "creaked"),
        3,
        "each play crossed the marker: {:?}",
        trace(&app, graph)
    );
    // Another target is another player.
    emit(&mut app, graph, "open_other");
    app.update();
    app.update();
    assert_eq!(players(&mut app).len(), 2);
    // A player a host started and tagged is stopped, never despawned.
    let mut hosted_player = SequencePlayer::new(
        app.world()
            .resource::<regia::framework::sequencer::SequenceLibrary>()
            .get("door.seq.ron")
            .expect("seq")
            .clone(),
    );
    hosted_player.play();
    let hosted = app
        .world_mut()
        .spawn((
            hosted_player,
            SequenceBindings::default().with("door", Binding::Entity(door)),
            LogicSequenceSource {
                graph,
                sequence: "door.seq.ron".into(),
            },
        ))
        .id();
    emit(&mut app, graph, "stop");
    app.update();
    app.update();
    assert_eq!(
        players(&mut app),
        vec![hosted],
        "the graph's own players are gone"
    );
    assert_eq!(
        app.world()
            .get::<SequencePlayer>(hosted)
            .expect("hosted player")
            .status(),
        regia::framework::sequencer::PlaybackStatus::Stopped,
        "the hosted player was stopped"
    );
    emit(&mut app, graph, "stop_all");
    emit(&mut app, graph, "stop_bad");
    app.update();
    app.update();
    let failed: Vec<String> = trace(&app, graph)
        .into_iter()
        .filter(|l| l.contains("action_failed"))
        .collect();
    assert_eq!(failed.len(), 1, "{failed:?}");
    assert!(failed[0].contains("stop_bad 0 logic::StopSequence"), "{failed:?}");
    assert!(
        app.world()
            .resource::<BtTaskRegistry>()
            .is_presentation("logic::StopSequence")
    );
}

#[cfg(feature = "client")]
fn cue_audio() -> regia::audio::Audio {
    use regia::audio::{Audio, AudioSettings, CueEntry, SoundAsset, SoundClip, SoundCue};
    let mut audio = Audio::new(&AudioSettings {
        headless: true,
        ..Default::default()
    });
    let clip = SoundClip::new(vec![0.1_f32; 48_000], 48_000).expect("clip");
    audio.register_cue(SoundCue::new(
        "creak",
        vec![CueEntry {
            asset: SoundAsset::from_clip(&clip),
            weight: 1.0,
        }],
    ));
    audio
}

/// `PlayCue` with `target` follows that entity's emitter (the entity gains a voice), with `at`
/// plays at a position, and a `target` that is no entity or a dead one fails the action only.
#[cfg(feature = "client")]
#[test]
fn ki_gp_027_play_cue_follows_a_target_or_plays_at_a_position() {
    use regia::audio::Audio;
    let mut app = app();
    app.insert_resource(cue_audio());
    let speaker = app.world_mut().spawn_empty().id();
    let gone = app.world_mut().spawn_empty().id();
    app.world_mut().despawn(gone);
    let graph = spawn(
        &mut app,
        r#"(format_version: 1, rules: [
            (name: "on", event: EntityEvent("on"), actions: [(task: "logic::PlayCue", set: { "cue": Literal(String("audio/creak.cue.ron")), "target": BbRef("speaker") })]),
            (name: "at", event: EntityEvent("at"), actions: [(task: "logic::PlayCue", set: { "cue": Literal(String("creak")), "at": BbRef("spot") })]),
            (name: "bad_target", event: EntityEvent("bad_target"), actions: [(task: "logic::PlayCue", set: { "cue": Literal(String("creak")), "target": Literal(Int(4)) })]),
            (name: "dead_target", event: EntityEvent("dead_target"), actions: [(task: "logic::PlayCue", set: { "cue": Literal(String("creak")), "target": BbRef("gone") })]),
            (name: "bad_at", event: EntityEvent("bad_at"), actions: [(task: "logic::PlayCue", set: { "cue": Literal(String("creak")), "at": Literal(Bool(true)) })]),
        ])"#,
    );
    {
        let mut bb = app.world_mut().get_mut::<Blackboard>(graph).expect("bb");
        bb.insert("speaker", speaker);
        bb.insert("gone", gone);
        bb.insert("spot", regia_core::math::Vec3::new(1.0, 0.0, -2.0));
    }
    step(&mut app);
    let voices_on = |app: &App| {
        app.world()
            .resource::<Audio>()
            .emitter_status()
            .into_iter()
            .find(|s| s.entity == speaker)
            .map_or(0, |s| s.voices)
    };
    assert_eq!(voices_on(&app), 0);
    emit(&mut app, graph, "on");
    step(&mut app);
    assert_eq!(voices_on(&app), 1, "the cue follows the speaker's emitter");
    for name in ["at", "bad_target", "dead_target", "bad_at"] {
        emit(&mut app, graph, name);
    }
    step(&mut app);
    let failed: Vec<String> = trace(&app, graph)
        .into_iter()
        .filter(|l| l.contains("action_failed"))
        .collect();
    assert_eq!(failed.len(), 3, "{failed:?}");
    for rule in ["bad_target", "dead_target", "bad_at"] {
        assert!(
            failed
                .iter()
                .any(|l| l.contains(&format!("{rule} 0 logic::PlayCue"))),
            "{rule}: {failed:?}"
        );
    }
    assert_eq!(fires(&app, graph, "at"), 1);
}

/// A graph on an entity marked `LogicInputListener` hears its player's input actions without being
/// possessed; another player's listener does not; an entity both possessed and listening hears one
/// event per press.
#[test]
fn ki_gp_027_an_input_listener_hears_its_player_without_being_possessed() {
    use regia::framework::player::PlayerController;
    use regia::logic_bridge::LogicInputListener;
    use regia_input::{ActionKind, InputConfig, InputInjection, InputPlugin};
    let mut app = app();
    app.insert_resource(TimeUpdateStrategy::ManualDuration(
        std::time::Duration::from_millis(50),
    ))
    .add_plugins(InputPlugin::new(
        InputConfig::new().action("use", ActionKind::Button),
    ));
    let graph = r#"(format_version: 1, rules: [(name: "use", event: InputAction(action: "use"))])"#;
    let level = spawn(&mut app, graph);
    let second_player = spawn(&mut app, graph);
    let pawn = spawn(&mut app, graph);
    app.world_mut()
        .entity_mut(level)
        .insert(LogicInputListener { player_index: 0 });
    app.world_mut()
        .entity_mut(second_player)
        .insert(LogicInputListener { player_index: 1 });
    app.world_mut()
        .entity_mut(pawn)
        .insert(LogicInputListener { player_index: 0 });
    app.world_mut().spawn(PlayerController {
        player_index: 0,
        possessed: pawn,
        view_target: pawn,
        context_stack: Vec::new(),
    });
    app.update();
    app.world_mut()
        .resource_mut::<InputInjection>()
        .schedule("use", regia_core::math::Vec3::X, 3, 2);
    for _ in 0..6 {
        app.update();
    }
    assert_eq!(fires(&app, level, "use"), 1, "{:?}", trace(&app, level));
    assert_eq!(fires(&app, second_player, "use"), 0);
    assert_eq!(fires(&app, pawn, "use"), 1, "possessed and listening: one event");
    let received = trace(&app, pawn)
        .into_iter()
        .filter(|l| l.contains("event_received") && l.contains("input_action:use"))
        .count();
    assert_eq!(received, 1, "{:?}", trace(&app, pawn));
}

// ---- KI-GP-027 part 1: each integration through the agent dispatcher -------------------------------------------

#[cfg(all(feature = "agent", feature = "client"))]
mod agent_checks {
    use super::*;
    use crossbeam_channel::Sender;
    use regia::agent::protocol::Request;
    use regia::agent::server::Inbound;
    use regia::framework::player::PlayerController;
    use regia::framework::sequencer::{Sequence, SequenceLibrary};
    use serde_json::{Value, json};

    struct Client {
        app: App,
        inbox: Sender<Inbound>,
        next_id: u64,
    }

    impl Client {
        fn new() -> Self {
            let mut app = App::new();
            app.add_plugins(MinimalPlugins)
                .add_plugins(regia_scene::ScenePlugin)
                .add_plugins(regia_input::InputPlugin::new(
                    regia_input::InputConfig::new().action("use", regia_input::ActionKind::Button),
                ))
                .add_plugins(regia::agent::AgentPlugin)
                .add_plugins(AiPlugin)
                .add_plugins(LogicBridgePlugin)
                .add_plugins(regia::framework::sequencer::SequencerPlugin)
                .insert_resource(TimeUpdateStrategy::ManualDuration(
                    std::time::Duration::from_millis(50),
                ));
            app.finish_plugins();
            app.update();
            let (inbox, requests) = crossbeam_channel::unbounded::<Inbound>();
            app.world_mut()
                .insert_resource(regia::agent::AgentInbox(requests));
            let mut permissions = regia::agent::AgentPermissions::default();
            permissions.config.rate_limit_per_second = 10_000;
            app.world_mut().insert_resource(permissions);
            Self {
                app,
                inbox,
                next_id: 0,
            }
        }

        fn call(&mut self, method: &str, params: Value) -> Value {
            self.next_id += 1;
            let (reply, answer) = crossbeam_channel::bounded(1);
            let request = Request {
                jsonrpc: "2.0".into(),
                id: Some(json!(self.next_id)),
                method: method.into(),
                params: params.clone(),
            };
            self.inbox.send(Inbound { request, reply }).expect("inbox open");
            self.app.update();
            let response = answer
                .try_recv()
                .expect("the dispatcher answers within the frame");
            match (response.result, response.error) {
                (Some(value), None) => value,
                (_, error) => panic!("{method} {params}: {error:?}"),
            }
        }

        fn fires(&mut self, entity: Entity, rule: &str) -> Value {
            let status = self.call("logic.status", json!({ "entity": entity.to_bits() }));
            status["rules"]
                .as_array()
                .and_then(|r| r.iter().find(|r| r["name"] == rule))
                .map(|r| r["fires"].clone())
                .unwrap_or_default()
        }

        fn failed(&mut self, entity: Entity) -> Vec<String> {
            let status = self.call("logic.status", json!({ "entity": entity.to_bits() }));
            status["trace"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .filter(|l| l.contains("action_failed"))
                .map(str::to_string)
                .collect()
        }
    }

    /// Input: the agent presses `use` with `play.inject_input`; the possessed pawn's graph and a
    /// listening level graph fire their `InputAction` arms through the real input route.
    #[test]
    fn ki_gp_027_agent_input_action_through_inject_input() {
        let mut client = Client::new();
        let graph = r#"(format_version: 1, rules: [(name: "use", event: InputAction(action: "use"))])"#;
        assert_eq!(client.call("logic.compile", json!({ "text": graph }))["ok"], true);
        let pawn = spawn(&mut client.app, graph);
        let level = spawn(&mut client.app, graph);
        client
            .app
            .world_mut()
            .entity_mut(level)
            .insert(regia::logic_bridge::LogicInputListener { player_index: 0 });
        client.app.world_mut().spawn(PlayerController {
            player_index: 0,
            possessed: pawn,
            view_target: pawn,
            context_stack: Vec::new(),
        });
        client.app.update();
        client.call(
            "play.inject_input",
            json!({ "actions": [{ "action": "use", "value": 1, "duration_frames": 2 }] }),
        );
        for _ in 0..4 {
            client.app.update();
        }
        assert_eq!(client.fires(pawn, "use"), 1);
        assert_eq!(client.fires(level, "use"), 1);
    }

    /// Sequencer: `logic.emit` starts the door sequence twice (one player, two marker events) and
    /// stops it (the player is gone); `logic.status` shows each step.
    #[test]
    fn ki_gp_027_agent_sequence_play_marker_and_stop() {
        let mut client = Client::new();
        client
            .app
            .world_mut()
            .get_resource_or_init::<SequenceLibrary>()
            .insert(
                "door.seq.ron",
                Sequence::from_ron(r#"(version: 5, name: "door", markers: [(name: "creak", time: 0.1)])"#)
                    .expect("sequence"),
            );
        let text = SEQUENCE_GRAPH;
        assert_eq!(client.call("logic.compile", json!({ "text": text }))["ok"], true);
        let door = client.app.world_mut().spawn_empty().id();
        let graph = spawn(&mut client.app, text);
        client
            .app
            .world_mut()
            .get_mut::<Blackboard>(graph)
            .expect("bb")
            .insert("door", door);
        let bits = graph.to_bits();
        for _ in 0..2 {
            client.call("logic.emit", json!({ "entity": bits, "event": "open" }));
            for _ in 0..6 {
                client.app.update();
            }
        }
        assert_eq!(client.fires(graph, "open"), 2);
        assert_eq!(client.fires(graph, "creaked"), 2, "a marker per play");
        assert_eq!(players(&mut client.app).len(), 1);
        client.call("logic.emit", json!({ "entity": bits, "event": "stop" }));
        client.app.update();
        client.app.update();
        assert_eq!(client.fires(graph, "stop"), 1);
        assert!(players(&mut client.app).is_empty());
        assert!(client.failed(graph).is_empty());
    }

    /// Audio: `logic.emit` plays a cue on a speaker entity; `audio.list_emitters` shows the voice on
    /// that emitter and `logic.status` shows the action succeeded.
    #[test]
    fn ki_gp_027_agent_play_cue_on_an_emitter() {
        let mut client = Client::new();
        client.app.world_mut().insert_resource(cue_audio());
        let speaker = client
            .app
            .world_mut()
            .spawn(regia::audio::AudioEmitter::default())
            .id();
        let text = r#"(format_version: 1, rules: [(name: "creak", event: EntityEvent("creak"), actions: [
            (task: "logic::PlayCue", set: { "cue": Literal(String("creak")), "target": BbRef("speaker") })])])"#;
        assert_eq!(client.call("logic.compile", json!({ "text": text }))["ok"], true);
        let graph = spawn(&mut client.app, text);
        client
            .app
            .world_mut()
            .get_mut::<Blackboard>(graph)
            .expect("bb")
            .insert("speaker", speaker);
        let voices = |client: &mut Client| {
            let listed = client.call("audio.list_emitters", json!({}));
            listed["emitters"]
                .as_array()
                .and_then(|e| e.iter().find(|e| e["entity"] == speaker.to_bits()))
                .map(|e| e["voices"].clone())
                .unwrap_or_default()
        };
        assert_eq!(voices(&mut client), 0);
        client.call(
            "logic.emit",
            json!({ "entity": graph.to_bits(), "event": "creak" }),
        );
        client.app.update();
        assert_eq!(client.fires(graph, "creak"), 1);
        assert_eq!(voices(&mut client), 1, "the cue plays on the speaker");
        assert!(client.failed(graph).is_empty());
    }
}

/// KI-ED-077: every task path `AiPlugin` and the bridge register is one the editor knows without
/// running them (a built-in, an integration template or `regia_ai::logic::ENGINE_TASKS`), and every
/// `ENGINE_TASKS` path is registered.
#[cfg(all(feature = "client", any(feature = "lua", feature = "luau")))]
#[test]
fn ki_ed_077_the_editor_task_list_matches_the_registered_bridge_tasks() {
    use regia::ai::logic::{BUILTIN_TASKS, ENGINE_TASKS, INTEGRATION_ACTIONS};
    let app = app();
    let registry = app.world().resource::<BtTaskRegistry>();
    for path in registry.task_paths() {
        let known = BUILTIN_TASKS.contains(&path)
            || INTEGRATION_ACTIONS.iter().any(|t| t.task == path)
            || ENGINE_TASKS.iter().any(|(t, _)| *t == path);
        assert!(known, "{path} is registered but the editor does not list it");
    }
    for (path, _) in ENGINE_TASKS {
        assert!(registry.task_paths().any(|p| p == path), "{path} is registered");
    }
}
