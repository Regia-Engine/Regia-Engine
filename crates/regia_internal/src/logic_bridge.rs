// SPDX-License-Identifier: MPL-2.0
//! Logic-graph integrations (`docs/specs/102-logic-graph.md` § 13 P3, ADR-7268): the tasks and
//! routes that connect `regia_ai`'s logic graphs to the sequencer, audio cues, input actions, Lua
//! mods and the net layer. They live in the umbrella crate because `regia_ai` depends on none of
//! those systems (and `regia_framework` cannot depend on `regia_ai`).
//!
//! Add [`LogicBridgePlugin`] after (or with) `regia_ai::AiPlugin`. With the features on, it
//! registers into the shared `BtTaskRegistry`:
//!
//! - `logic::PlaySequence` (`client`, presentation): starts the sequence `sequence` (a
//!   `SequenceLibrary` name, usually the `.seq.ron` project path) on a new player entity, binding
//!   `target` (an entity; default: the graph's entity) under the binding name `bind` (default
//!   `"target"`). Markers that player crosses come back to the graph as `OnSequenceMarker` events.
//!   A re-fire with the same sequence, binding and target restarts the player it started before
//!   instead of spawning another (ADR-10294).
//! - `logic::StopSequence` (`client`, presentation): stops the players this graph started for
//!   `sequence` (every one of its players without `sequence`) and despawns them; a player a host
//!   started and tagged with [`LogicSequenceSource`] is stopped, not despawned.
//! - `logic::SetEffectInput` (`client`, not presentation): writes `value` onto the runtime layer
//!   of effect input `input` on `target` (default: the graph's entity). `value` is a float, an
//!   integer whose magnitude is at most 2^24, or a `Vec3` stored as RGB with alpha 1. `blend_s`
//!   (a finite duration, default 0) linearly blends a float. A non-finite value, an empty name or
//!   the wrong type fails the action and inserts no order.
//! - `logic::ClearEffectInput` (`client`, not presentation): clears the runtime layer of `input`
//!   on `target` (default: the graph's entity).
//! - `logic::PlayCue` (`client`, presentation): plays the sound cue `cue` through `Audio::play_cue`
//!   (a registered cue name, or a `.cue.ron` path whose file stem is the name); with `target` (an
//!   entity) it follows that entity's emitter (`Audio::play_cue_on`, the entity's `AudioEmitter` or
//!   the default one), with `at` (a world position) it plays there (`Audio::play_cue_at`).
//! - `logic::CallLua` (`lua`, sim): calls global function `function` of Lua mod `mod` with the
//!   action's other `set` entries as a table; `false` fails the action, anything else succeeds, and
//!   a Lua error fails only the action (the mod stays enabled).
//!
//! and routes into `LogicInbox`es: sequence markers ([`LogicSequenceSource`]), bound input actions
//! of possessed entities (`PlayerController`) and of entities marked [`LogicInputListener`],
//! `regia.emit` events of Lua mods (to the event's
//! target, or to entities marked [`LogicModHost`]) and, per message type, applied net messages
//! (`LogicNetAppExt::add_logic_net_message`, `net`). With `net` it installs a `NetRole`-based
//! `LogicAuthority` (`net_logic_authority`).
//!
//! In every build it also registers the match-rules tasks (`rules::AddScore`, `rules::EndMatch`,
//! `rules::SetTeam`, `rules::SetSpawnEnabled`, `rules::LockObjective`) and routes the match
//! session's events into graphs as `match.<kind>` ([`rules`], audit gap GR-7.6).

pub mod rules;

use regia_ai::logic::{LogicEvent, input_action_event};
use regia_ai::{AiStep, BtTaskRegistry, LogicGraph, LogicInbox};
// Used only by the client and Lua tasks (`param` and the `client` / `lua` modules): a
// server-only build (`regia-server-logic` matrix row) has neither.
#[cfg(any(feature = "client", feature = "lua", feature = "luau"))]
use regia_ai::{BbValue, BtContext, BtStatus, BtTask};
use regia_app::prelude::*;

/// Registers the logic-graph integration tasks and routes (module docs).
#[derive(Debug, Default, Clone, Copy)]
pub struct LogicBridgePlugin;

impl Plugin for LogicBridgePlugin {
    fn build(&self, app: &mut App) {
        let registry = app.world_mut().get_resource_or_init::<BtTaskRegistry>();
        register_tasks(registry.into_inner());
        app.add_systems(
            FixedUpdate,
            route_input_actions
                .after(regia_input::InputSet::Evaluation)
                .before(AiStep),
        );
        app.add_systems(
            FixedUpdate,
            route_listener_input_actions
                .after(route_input_actions)
                .before(AiStep),
        );
        // The marker route reads `MarkerReached`, which exists without the sequencer plugin too (an
        // app that plays no sequence then never sends one).
        #[cfg(feature = "client")]
        app.add_message::<regia_framework::sequencer::MarkerReached>()
            .add_systems(
                PostUpdate,
                route_sequence_markers.after(regia_framework::sequencer::SequencerSet::Advance),
            );
        #[cfg(any(feature = "lua", feature = "luau"))]
        {
            app.init_resource::<LogicLuaUnrouted>();
            // In the drain set, so the route runs after the mods' fixed tick and graphs see a
            // tick's events on that tick under every executor.
            app.add_systems(
                FixedUpdate,
                route_lua_events
                    .in_set(regia_script_lua::LuaModsSet::DrainEmitted)
                    .before(AiStep),
            );
        }
        #[cfg(feature = "net")]
        app.insert_resource(regia_ai::LogicAuthority(net_logic_authority));
        // The logic step inserts the order; the drain applies it on the same fixed tick.
        #[cfg(feature = "client")]
        app.add_systems(
            FixedUpdate,
            regia_framework::effect_input_drive::drain_effect_input_orders.after(AiStep),
        );
        // Match events of the frame's fixed steps reach graphs on their next tick (GR-7.6). In
        // `PostUpdate`, like the marker route: no order against `AiStep` or a game's damage sets.
        app.add_message::<regia_framework::rules::MatchEvent>()
            .add_systems(PostUpdate, rules::route_match_events);
    }
}

/// Registers the integration tasks of the enabled features into `registry`, marking the
/// presentation ones (what [`LogicBridgePlugin`] does at build).
pub fn register_tasks(registry: &mut BtTaskRegistry) {
    #[cfg(feature = "client")]
    {
        registry.register_factory(PLAY_SEQUENCE, || Box::new(PlaySequence::default()));
        registry.mark_presentation(PLAY_SEQUENCE);
        registry.register_factory(STOP_SEQUENCE, || Box::new(StopSequence::default()));
        registry.mark_presentation(STOP_SEQUENCE);
        registry.register_factory(PLAY_CUE, || Box::new(PlayCue::default()));
        registry.mark_presentation(PLAY_CUE);
        registry.register_factory(SET_EFFECT_INPUT, || Box::new(SetEffectInput::default()));
        registry.register_factory(CLEAR_EFFECT_INPUT, || Box::new(ClearEffectInput::default()));
    }
    #[cfg(any(feature = "lua", feature = "luau"))]
    registry.register_factory(CALL_LUA, || Box::new(CallLua::default()));
    rules::register(registry);
}

/// The task path of the sequence action.
pub const PLAY_SEQUENCE: &str = "logic::PlaySequence";
/// The task path of the sequence stop action.
pub const STOP_SEQUENCE: &str = "logic::StopSequence";
/// The task path of the sound-cue action.
pub const PLAY_CUE: &str = "logic::PlayCue";
/// The task path that writes one effect input on the runtime layer.
pub const SET_EFFECT_INPUT: &str = "logic::SetEffectInput";
/// The task path that clears one effect input's runtime layer.
pub const CLEAR_EFFECT_INPUT: &str = "logic::ClearEffectInput";
/// The task path of the Lua call action.
pub const CALL_LUA: &str = "logic::CallLua";

#[cfg(any(feature = "client", feature = "lua", feature = "luau"))]
fn param<'a>(params: &'a [(String, BbValue)], key: &str) -> Option<&'a BbValue> {
    params.iter().find(|(k, _)| k == key).map(|(_, v)| v)
}

#[cfg(any(feature = "client", feature = "lua", feature = "luau"))]
fn param_str<'a>(params: &'a [(String, BbValue)], key: &str) -> Option<&'a str> {
    match param(params, key) {
        Some(BbValue::String(s)) if !s.is_empty() => Some(s),
        _ => None,
    }
}

// ---- input actions -----------------------------------------------------------------------------------

/// Marks an entity whose logic graph hears a local player's input actions without being possessed
/// (a level, HUD or menu graph): its `InputAction` arms fire when player `player_index` just pressed
/// the action on the fixed step, as on a possessed entity (ADR-10294).
#[derive(Component, Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct LogicInputListener {
    /// The local player whose actions this entity hears.
    pub player_index: u8,
}

/// `FixedUpdate`, after input evaluation and before the AI step: for every `PlayerController`, the
/// possessed entity's logic graph gets `input_action:<action>` for each of its `InputAction` arms
/// whose action was just pressed on this fixed step by that controller's player (spec 102 § 4.1).
/// An entity is "locally controlled" here when a local `PlayerController` possesses it.
pub fn route_input_actions(
    controllers: Query<&regia_framework::player::PlayerController>,
    actions: Option<Res<regia_input::Actions>>,
    mut graphs: Query<(&LogicGraph, Option<&mut LogicInbox>)>,
    mut commands: Commands,
) {
    let Some(actions) = actions else {
        return;
    };
    let _span = tracing::debug_span!(target: "regia::logic", "route_input_actions").entered();
    for controller in &controllers {
        let Ok((graph, inbox)) = graphs.get_mut(controller.possessed) else {
            continue;
        };
        let fired = pressed_input_arms(graph, actions.player(controller.player_index));
        deliver_input_events(controller.possessed, fired, inbox, &mut commands);
    }
}

/// `FixedUpdate`, right after [`route_input_actions`]: the graph of every entity marked
/// [`LogicInputListener`] gets `input_action:<action>` for its `InputAction` arms that its player
/// just pressed, as a possessed entity's graph does (ADR-10294). An entity a controller of the same
/// player possesses already heard the press there and is skipped, so it hears each press once.
/// Listeners are visited in entity order.
pub fn route_listener_input_actions(
    controllers: Query<&regia_framework::player::PlayerController>,
    listeners: Query<(Entity, &LogicInputListener)>,
    actions: Option<Res<regia_input::Actions>>,
    mut graphs: Query<(&LogicGraph, Option<&mut LogicInbox>)>,
    mut order: Local<Vec<(Entity, u8)>>,
    mut commands: Commands,
) {
    let Some(actions) = actions else {
        return;
    };
    let _span = tracing::debug_span!(target: "regia::logic", "route_listener_input_actions").entered();
    order.clear();
    order.extend(listeners.iter().map(|(e, l)| (e, l.player_index)));
    order.sort_unstable();
    for &(entity, player_index) in order.iter() {
        if controllers
            .iter()
            .any(|c| c.possessed == entity && c.player_index == player_index)
        {
            continue;
        }
        let Ok((graph, inbox)) = graphs.get_mut(entity) else {
            continue;
        };
        let fired = pressed_input_arms(graph, actions.player(player_index));
        deliver_input_events(entity, fired, inbox, &mut commands);
    }
}

/// The inbox events of `graph`'s `InputAction` arms whose action `player` just pressed, each once.
fn pressed_input_arms(graph: &LogicGraph, player: &regia_input::PlayerActions) -> Vec<String> {
    let mut fired: Vec<String> = Vec::new();
    for rule in &graph.def().rules {
        if let LogicEvent::InputAction { action } = &rule.event
            && player.states.get(action).is_some_and(|s| s.just_pressed())
        {
            let name = input_action_event(action);
            // Two rules on one action raise it once.
            if !fired.contains(&name) {
                fired.push(name);
            }
        }
    }
    fired
}

/// Appends `fired` to `entity`'s inbox, or gives it one.
fn deliver_input_events(
    entity: Entity,
    fired: Vec<String>,
    inbox: Option<Mut<'_, LogicInbox>>,
    commands: &mut Commands,
) {
    if fired.is_empty() {
        return;
    }
    match inbox {
        Some(mut inbox) => inbox.events.extend(fired),
        None => {
            commands.entity(entity).insert(LogicInbox {
                events: fired,
                ..LogicInbox::default()
            });
        }
    }
}

// ---- sequencer and audio (client) ----------------------------------------------------------------------

/// On a sequence player entity: the logic graph that started it and the sequence name it was started
/// with. Markers the player crosses reach `graph` (and every bound target with a logic graph) as
/// `sequence_marker:<sequence>#<marker>`. `logic::PlaySequence` adds it; a host that starts a
/// sequence itself can add it too.
#[derive(Component, Debug, Clone, PartialEq, Eq)]
pub struct LogicSequenceSource {
    /// The graph entity to notify.
    pub graph: Entity,
    /// The sequence name the graph's `OnSequenceMarker` arms name.
    pub sequence: String,
}

#[cfg(feature = "client")]
mod client {
    use super::*;
    use regia_framework::sequencer::{
        Binding, MarkerReached, SequenceBindings, SequenceLibrary, SequencePlayer,
    };

    /// `logic::PlaySequence` (module docs).
    #[derive(Default)]
    pub(super) struct PlaySequence {
        params: Vec<(String, BbValue)>,
    }

    impl BtTask for PlaySequence {
        fn tick(&mut self, ctx: &mut BtContext<'_>) -> BtStatus {
            let Some(name) = param_str(&self.params, "sequence") else {
                tracing::warn!(target: "regia::logic", "logic::PlaySequence needs a sequence name");
                return BtStatus::Failure;
            };
            let target = match param(&self.params, "target") {
                None => ctx.entity,
                Some(BbValue::Entity(bits)) => match Entity::try_from_bits(*bits) {
                    Some(e) if ctx.world.get_entity(e).is_ok() => e,
                    _ => return BtStatus::Failure,
                },
                Some(_) => return BtStatus::Failure,
            };
            let bind = param_str(&self.params, "bind").unwrap_or("target").to_string();
            let Some(sequence) = ctx
                .world
                .get_resource::<SequenceLibrary>()
                .and_then(|library| library.get(name))
                .cloned()
            else {
                tracing::warn!(target: "regia::logic", sequence = name, "logic::PlaySequence: no such sequence in the SequenceLibrary");
                return BtStatus::Failure;
            };
            // A re-fire restarts the player this graph started with the same sequence, binding and
            // target (picking up the library's current sequence) instead of spawning another, so a
            // rule that fires again and again keeps one player per target.
            let mut owned = ctx
                .world
                .query_filtered::<(Entity, &LogicSequenceSource, &SequenceBindings), With<LogicOwnedPlayer>>(
                );
            let existing = owned
                .iter(ctx.world)
                .filter(|(_, source, bindings)| {
                    source.graph == ctx.entity
                        && source.sequence == name
                        && bindings.get(&bind) == Some(Binding::Entity(target))
                })
                .map(|(e, _, _)| e)
                .min();
            let mut player = SequencePlayer::new(sequence);
            player.play();
            if let Some(existing) = existing {
                ctx.world.entity_mut(existing).insert(player);
                return BtStatus::Success;
            }
            ctx.world.spawn((
                player,
                SequenceBindings::default().with(bind, Binding::Entity(target)),
                LogicSequenceSource {
                    graph: ctx.entity,
                    sequence: name.to_string(),
                },
                LogicOwnedPlayer,
            ));
            BtStatus::Success
        }

        fn logic_params(&mut self, params: &[(String, BbValue)]) {
            self.params.clear();
            self.params.extend_from_slice(params);
        }
    }

    /// On a sequence player `logic::PlaySequence` spawned: the bridge owns it, so a re-fire may
    /// restart it and `logic::StopSequence` may despawn it.
    #[derive(Component, Debug, Clone, Copy, PartialEq, Eq)]
    pub(super) struct LogicOwnedPlayer;

    /// `logic::StopSequence` (module docs).
    #[derive(Default)]
    pub(super) struct StopSequence {
        params: Vec<(String, BbValue)>,
    }

    impl BtTask for StopSequence {
        fn tick(&mut self, ctx: &mut BtContext<'_>) -> BtStatus {
            let name = match param(&self.params, "sequence") {
                None => None,
                Some(BbValue::String(s)) if !s.is_empty() => Some(s.as_str()),
                Some(_) => {
                    tracing::warn!(target: "regia::logic", "logic::StopSequence: `sequence` must be a non-empty string");
                    return BtStatus::Failure;
                }
            };
            let mut sources = ctx
                .world
                .query::<(Entity, &LogicSequenceSource, Has<LogicOwnedPlayer>)>();
            let mut found: Vec<(Entity, bool)> = sources
                .iter(ctx.world)
                .filter(|(_, source, _)| {
                    source.graph == ctx.entity && name.is_none_or(|n| source.sequence == n)
                })
                .map(|(e, _, owned)| (e, owned))
                .collect();
            found.sort_unstable();
            for (player, owned) in found {
                if let Some(mut p) = ctx.world.get_mut::<SequencePlayer>(player) {
                    p.stop();
                }
                if owned {
                    ctx.world.despawn(player);
                }
            }
            // Nothing to stop is not a failure: the rule's intent (no such sequence playing) holds.
            BtStatus::Success
        }

        fn logic_params(&mut self, params: &[(String, BbValue)]) {
            self.params.clear();
            self.params.extend_from_slice(params);
        }
    }

    /// `logic::PlayCue` (module docs).
    #[derive(Default)]
    pub(super) struct PlayCue {
        params: Vec<(String, BbValue)>,
    }

    /// Where `logic::PlayCue` plays its cue.
    enum CuePlace {
        Flat,
        At(regia_core::math::Vec3, regia_audio::AudioEmitter),
        On(Entity, regia_audio::AudioEmitter),
    }

    /// `a/b/creak.cue.ron` → `creak`.
    fn cue_stem(path: &str) -> &str {
        let file = path.rsplit(['/', '\\']).next().unwrap_or(path);
        file.strip_suffix(".cue.ron").unwrap_or(file)
    }

    impl BtTask for PlayCue {
        fn tick(&mut self, ctx: &mut BtContext<'_>) -> BtStatus {
            let Some(cue) = param_str(&self.params, "cue") else {
                tracing::warn!(target: "regia::logic", "logic::PlayCue needs a cue");
                return BtStatus::Failure;
            };
            // Where it plays: on a target entity's emitter, at a position, or flat.
            let place = match (param(&self.params, "target"), param(&self.params, "at")) {
                (Some(BbValue::Entity(bits)), _) => match Entity::try_from_bits(*bits) {
                    Some(e) if ctx.world.get_entity(e).is_ok() => {
                        let emitter = ctx
                            .world
                            .get::<regia_audio::AudioEmitter>(e)
                            .cloned()
                            .unwrap_or_default();
                        CuePlace::On(e, emitter)
                    }
                    _ => {
                        tracing::warn!(target: "regia::logic", cue, "logic::PlayCue: `target` is not a live entity");
                        return BtStatus::Failure;
                    }
                },
                (Some(_), _) => {
                    tracing::warn!(target: "regia::logic", cue, "logic::PlayCue: `target` must be an entity");
                    return BtStatus::Failure;
                }
                (None, Some(BbValue::Vec3(at))) => CuePlace::At(*at, regia_audio::AudioEmitter::default()),
                (None, Some(_)) => {
                    tracing::warn!(target: "regia::logic", cue, "logic::PlayCue: `at` must be a Vec3");
                    return BtStatus::Failure;
                }
                (None, None) => CuePlace::Flat,
            };
            let Some(mut audio) = ctx.world.get_resource_mut::<regia_audio::Audio>() else {
                return BtStatus::Failure;
            };
            let mut play = |name: &str| match &place {
                CuePlace::Flat => audio.play_cue(name),
                CuePlace::At(at, emitter) => audio.play_cue_at(name, *at, emitter),
                CuePlace::On(e, emitter) => audio.play_cue_on(name, *e, emitter),
            };
            let result = match play(cue) {
                Err(regia_audio::AudioError::UnknownEntry(_)) if cue_stem(cue) != cue => play(cue_stem(cue)),
                other => other,
            };
            match result {
                // A play refused by the cue's cooldown or voice limit is still a success.
                Ok(_) => BtStatus::Success,
                Err(error) => {
                    tracing::warn!(target: "regia::logic", cue, %error, "logic::PlayCue failed");
                    BtStatus::Failure
                }
            }
        }

        fn logic_params(&mut self, params: &[(String, BbValue)]) {
            self.params.clear();
            self.params.extend_from_slice(params);
        }
    }

    /// `PostUpdate`, after the sequencer advanced: every `MarkerReached` of a player that carries a
    /// [`LogicSequenceSource`] is pushed into the inbox of its graph and of every bound target that
    /// has a logic graph, as `sequence_marker:<sequence>#<marker>`.
    pub fn route_sequence_markers(
        mut markers: MessageReader<MarkerReached>,
        players: Query<(
            &LogicSequenceSource,
            Option<&SequencePlayer>,
            Option<&SequenceBindings>,
        )>,
        mut inboxes: Query<Option<&mut LogicInbox>, With<LogicGraph>>,
        mut commands: Commands,
    ) {
        for marker in markers.read() {
            let Ok((source, player, bindings)) = players.get(marker.player) else {
                continue;
            };
            let event = regia_ai::logic::sequence_marker_event(&source.sequence, &marker.name);
            // The source graph, then every entity bound to the player (by an entity binding, or a
            // target the player resolved this frame), each once.
            let mut targets = vec![source.graph];
            let bound = bindings
                .into_iter()
                .flat_map(SequenceBindings::iter)
                .filter_map(|(_, binding)| match binding {
                    Binding::Entity(e) => Some(e),
                    Binding::Guid(_) => None,
                })
                .chain(
                    player
                        .into_iter()
                        .flat_map(|p| p.target_entities().values().copied()),
                );
            for e in bound {
                if !targets.contains(&e) {
                    targets.push(e);
                }
            }
            for target in targets {
                match inboxes.get_mut(target) {
                    Ok(Some(mut inbox)) => inbox.events.push(event.clone()),
                    Ok(None) => {
                        commands.entity(target).insert(LogicInbox {
                            events: vec![event.clone()],
                            ..LogicInbox::default()
                        });
                    }
                    Err(_) => {}
                }
            }
        }
    }

    /// Largest integer magnitude stored as an exact f32 (2^24).
    const INT_EXACT: i64 = 16_777_216;

    /// `logic::SetEffectInput` (module docs). Not presentation: the order is a document of the
    /// running copy, applied by the client drain.
    #[derive(Default)]
    pub(super) struct SetEffectInput {
        params: Vec<(String, BbValue)>,
    }

    /// `logic::ClearEffectInput` (module docs).
    #[derive(Default)]
    pub(super) struct ClearEffectInput {
        params: Vec<(String, BbValue)>,
    }

    fn effect_target(ctx: &BtContext<'_>, params: &[(String, BbValue)]) -> Option<Entity> {
        match param(params, "target") {
            None => Some(ctx.entity),
            Some(BbValue::Entity(bits)) => match Entity::try_from_bits(*bits) {
                Some(entity) if ctx.world.get_entity(entity).is_ok() => Some(entity),
                _ => None,
            },
            Some(_) => None,
        }
    }

    fn push_effect_order(
        ctx: &mut BtContext<'_>,
        target: Entity,
        order: regia_framework::effect_input_drive::EffectInputOrder,
    ) -> BtStatus {
        if let Some(mut orders) = ctx
            .world
            .get_mut::<regia_framework::effect_input_drive::EffectInputOrders>(target)
        {
            orders.pending.push(order);
            return BtStatus::Success;
        }
        ctx.world
            .entity_mut(target)
            .insert(regia_framework::effect_input_drive::EffectInputOrders { pending: vec![order] });
        BtStatus::Success
    }

    impl BtTask for SetEffectInput {
        fn tick(&mut self, ctx: &mut BtContext<'_>) -> BtStatus {
            let Some(input) = param_str(&self.params, "input") else {
                tracing::warn!(target: "regia::logic", "logic::SetEffectInput needs an input name");
                return BtStatus::Failure;
            };
            let Some(target) = effect_target(ctx, &self.params) else {
                tracing::warn!(target: "regia::logic", "logic::SetEffectInput: `target` is not a live entity");
                return BtStatus::Failure;
            };
            let (number, color) = match param(&self.params, "value") {
                Some(BbValue::Float(value)) if value.is_finite() => (Some(*value), None),
                Some(BbValue::Int(value)) if value.unsigned_abs() <= INT_EXACT as u64 => {
                    (Some(*value as f32), None)
                }
                Some(BbValue::Vec3(rgb)) if rgb.x.is_finite() && rgb.y.is_finite() && rgb.z.is_finite() => {
                    (None, Some([rgb.x, rgb.y, rgb.z, 1.0]))
                }
                _ => {
                    tracing::warn!(target: "regia::logic", "logic::SetEffectInput: `value` must be a finite float, an integer within 2^24, or a Vec3");
                    return BtStatus::Failure;
                }
            };
            let blend_seconds = match param(&self.params, "blend_s") {
                None => 0.0,
                Some(BbValue::Float(value)) if value.is_finite() && *value >= 0.0 => *value,
                _ => {
                    tracing::warn!(target: "regia::logic", "logic::SetEffectInput: `blend_s` must be a finite duration >= 0");
                    return BtStatus::Failure;
                }
            };
            push_effect_order(
                ctx,
                target,
                regia_framework::effect_input_drive::EffectInputOrder {
                    input: input.to_owned(),
                    clear: false,
                    number,
                    color,
                    blend_seconds,
                },
            )
        }

        fn logic_params(&mut self, params: &[(String, BbValue)]) {
            self.params.clear();
            self.params.extend_from_slice(params);
        }
    }

    impl BtTask for ClearEffectInput {
        fn tick(&mut self, ctx: &mut BtContext<'_>) -> BtStatus {
            let Some(input) = param_str(&self.params, "input") else {
                tracing::warn!(target: "regia::logic", "logic::ClearEffectInput needs an input name");
                return BtStatus::Failure;
            };
            let Some(target) = effect_target(ctx, &self.params) else {
                tracing::warn!(target: "regia::logic", "logic::ClearEffectInput: `target` is not a live entity");
                return BtStatus::Failure;
            };
            push_effect_order(
                ctx,
                target,
                regia_framework::effect_input_drive::EffectInputOrder {
                    input: input.to_owned(),
                    clear: true,
                    number: None,
                    color: None,
                    blend_seconds: 0.0,
                },
            )
        }

        fn logic_params(&mut self, params: &[(String, BbValue)]) {
            self.params.clear();
            self.params.extend_from_slice(params);
        }
    }

    #[cfg(test)]
    mod tests {
        use regia_ai::{BbValue, BtContext, BtStatus, BtTask};
        use regia_app::prelude::*;
        use regia_framework::effect_input_drive::EffectInputOrders;

        #[test]
        fn a_cue_path_reduces_to_its_name() {
            assert_eq!(super::cue_stem("audio/door/creak.cue.ron"), "creak");
            assert_eq!(super::cue_stem("creak"), "creak");
        }

        #[test]
        fn logic_set_effect_input_pushes_an_order() {
            let mut world = World::new();
            let entity = world.spawn_empty().id();
            let mut task = super::SetEffectInput::default();
            task.logic_params(&[
                ("input".into(), BbValue::String("rate".into())),
                ("value".into(), BbValue::Int(3)),
                ("blend_s".into(), BbValue::Float(0.5)),
            ]);
            let status = task.tick(&mut BtContext {
                world: &mut world,
                entity,
                dt: 0.0,
            });
            assert_eq!(status, BtStatus::Success);
            let orders = world.get::<EffectInputOrders>(entity).expect("orders");
            assert_eq!(orders.pending.len(), 1);
            assert_eq!(orders.pending[0].input, "rate");
            assert_eq!(orders.pending[0].number, Some(3.0));
            assert!((orders.pending[0].blend_seconds - 0.5).abs() < 1e-6);
            assert!(!orders.pending[0].clear);

            let mut color = super::SetEffectInput::default();
            color.logic_params(&[
                ("input".into(), BbValue::String("tint".into())),
                (
                    "value".into(),
                    BbValue::Vec3(regia_core::math::Vec3::new(0.2, 0.4, 0.6)),
                ),
            ]);
            assert_eq!(
                color.tick(&mut BtContext {
                    world: &mut world,
                    entity,
                    dt: 0.0,
                }),
                BtStatus::Success
            );
            let orders = world.get::<EffectInputOrders>(entity).expect("orders");
            assert_eq!(orders.pending[1].color, Some([0.2, 0.4, 0.6, 1.0]));

            let mut clear = super::ClearEffectInput::default();
            clear.logic_params(&[("input".into(), BbValue::String("rate".into()))]);
            assert_eq!(
                clear.tick(&mut BtContext {
                    world: &mut world,
                    entity,
                    dt: 0.0,
                }),
                BtStatus::Success
            );
            let orders = world.get::<EffectInputOrders>(entity).expect("orders");
            assert!(orders.pending[2].clear);
        }

        #[test]
        fn logic_set_effect_input_refuses_non_finite() {
            let mut world = World::new();
            let entity = world.spawn_empty().id();
            let mut task = super::SetEffectInput::default();
            task.logic_params(&[
                ("input".into(), BbValue::String("rate".into())),
                ("value".into(), BbValue::Float(f32::NAN)),
            ]);
            assert_eq!(
                task.tick(&mut BtContext {
                    world: &mut world,
                    entity,
                    dt: 0.0,
                }),
                BtStatus::Failure
            );
            assert!(world.get::<EffectInputOrders>(entity).is_none());

            task.logic_params(&[
                ("input".into(), BbValue::String("rate".into())),
                ("value".into(), BbValue::Int(16_777_217)),
            ]);
            assert_eq!(
                task.tick(&mut BtContext {
                    world: &mut world,
                    entity,
                    dt: 0.0,
                }),
                BtStatus::Failure
            );
            assert!(world.get::<EffectInputOrders>(entity).is_none());

            for value in [16_777_216_i64, -16_777_216] {
                task.logic_params(&[
                    ("input".into(), BbValue::String("rate".into())),
                    ("value".into(), BbValue::Int(value)),
                ]);
                assert_eq!(
                    task.tick(&mut BtContext {
                        world: &mut world,
                        entity,
                        dt: 0.0,
                    }),
                    BtStatus::Success,
                    "{value}"
                );
                let orders = world.get::<EffectInputOrders>(entity).expect("orders");
                assert_eq!(orders.pending.last().expect("order").number, Some(value as f32));
            }
            task.logic_params(&[
                ("input".into(), BbValue::String("rate".into())),
                ("value".into(), BbValue::Int(-16_777_217)),
            ]);
            assert_eq!(
                task.tick(&mut BtContext {
                    world: &mut world,
                    entity,
                    dt: 0.0,
                }),
                BtStatus::Failure
            );
            task.logic_params(&[
                ("input".into(), BbValue::String("tint".into())),
                (
                    "value".into(),
                    BbValue::Vec3(regia_core::math::Vec3::new(0.0, f32::NAN, 1.0)),
                ),
            ]);
            let before = world
                .get::<EffectInputOrders>(entity)
                .expect("orders")
                .pending
                .len();
            assert_eq!(
                task.tick(&mut BtContext {
                    world: &mut world,
                    entity,
                    dt: 0.0,
                }),
                BtStatus::Failure
            );
            assert_eq!(
                world
                    .get::<EffectInputOrders>(entity)
                    .expect("orders")
                    .pending
                    .len(),
                before
            );
        }
    }
}

#[cfg(feature = "client")]
pub use client::route_sequence_markers;
#[cfg(feature = "client")]
use client::{ClearEffectInput, PlayCue, PlaySequence, SetEffectInput, StopSequence};

// ---- Lua ---------------------------------------------------------------------------------------------------

/// Marks an entity as a Lua mod's own: `regia.emit(name, value)` without a target from mod `mod_id`
/// reaches this entity's logic graph (spec 102 § 4.4). Mods have no entity of their own, so a game
/// that wants untargeted emits in a graph names one with this component.
#[derive(Component, Debug, Clone, PartialEq, Eq)]
pub struct LogicModHost {
    /// The mod whose untargeted events this entity receives.
    pub mod_id: String,
}

/// The most events `LogicLuaUnrouted` (feature `lua`) keeps (the oldest go first).
pub const MAX_LOGIC_LUA_UNROUTED: usize = 1024;

/// `regia.emit` events the Lua route drained but no graph took (no target and no matching
/// [`LogicModHost`], or a target without a logic graph): kept for the game, newest last, at most
/// [`MAX_LOGIC_LUA_UNROUTED`].
#[cfg(any(feature = "lua", feature = "luau"))]
#[derive(Resource, Debug, Default)]
pub struct LogicLuaUnrouted {
    /// The events, oldest first.
    pub events: Vec<regia_script_lua::EmittedEvent>,
}

#[cfg(any(feature = "lua", feature = "luau"))]
mod lua {
    use super::*;
    use regia_script_lua::{EcsModWorld, LuaMods, ScriptValue};

    /// `logic::CallLua` (module docs).
    #[derive(Default)]
    pub(super) struct CallLua {
        params: Vec<(String, BbValue)>,
    }

    fn script_value(value: &BbValue) -> ScriptValue {
        match value {
            BbValue::Bool(b) => ScriptValue::Bool(*b),
            BbValue::Int(i) => ScriptValue::Number(*i as f64),
            BbValue::Float(f) => ScriptValue::Number(f64::from(*f)),
            BbValue::String(s) => ScriptValue::String(s.clone()),
            BbValue::Vec3(v) => ScriptValue::Vec3(v.to_array()),
            BbValue::Entity(bits) => ScriptValue::Entity(*bits),
        }
    }

    impl BtTask for CallLua {
        fn tick(&mut self, ctx: &mut BtContext<'_>) -> BtStatus {
            let (Some(mod_id), Some(function)) = (
                param_str(&self.params, "mod"),
                param_str(&self.params, "function"),
            ) else {
                tracing::warn!(target: "regia::logic", "logic::CallLua needs `mod` and `function`");
                return BtStatus::Failure;
            };
            let table: std::collections::BTreeMap<String, ScriptValue> = self
                .params
                .iter()
                .filter(|(k, _)| k != "mod" && k != "function")
                .map(|(k, v)| (k.clone(), script_value(v)))
                .collect();
            if !ctx.world.contains_resource::<LuaMods>() {
                return BtStatus::Failure;
            }
            let result = ctx.world.resource_scope::<LuaMods, _>(|world, mut mods| {
                mods.call_function(
                    &mut EcsModWorld::new(world),
                    mod_id,
                    function,
                    ScriptValue::Map(table),
                )
            });
            match result {
                Ok(ScriptValue::Bool(false)) => BtStatus::Failure,
                Ok(_) => BtStatus::Success,
                Err(error) => {
                    tracing::warn!(target: "regia::logic", mod_id, function, %error, "logic::CallLua failed");
                    BtStatus::Failure
                }
            }
        }

        fn logic_params(&mut self, params: &[(String, BbValue)]) {
            self.params.clear();
            self.params.extend_from_slice(params);
        }
    }

    /// `FixedUpdate`, before the AI step: drains `LuaMods`' emitted events into logic-graph inboxes:
    /// a targeted event to its target, an untargeted one to every [`LogicModHost`] of its mod.
    /// Events no graph takes go to [`LogicLuaUnrouted`].
    ///
    /// Only the event *name* crosses into the inbox: the inbox stays plain strings (spec 102 § 4.1),
    /// so the emitted `value` is dropped here and no blackboard key is written (contrast the net
    /// arm's `net_message_tick`). This is the intended v1 behaviour (ADR-7268 addendum): the mod's
    /// Lua state stays the source of truth — the game reads a value with `LuaMods::call_function`
    /// or from `LogicLuaUnrouted` (unrouted events keep their value) and writes it where graph
    /// conditions read it, and a graph can call back into the mod with `logic::CallLua`.
    pub fn route_lua_events(world: &mut World, mut hosts: Local<Vec<(Entity, String)>>) {
        let Some(mut mods) = world.get_resource_mut::<LuaMods>() else {
            return;
        };
        if mods.emitted_held() == 0 {
            return;
        }
        let _span = tracing::debug_span!(target: "regia::logic", "route_lua_events").entered();
        let events = mods.drain_emitted();
        hosts.clear();
        let mut query = world.query::<(Entity, &LogicModHost)>();
        hosts.extend(query.iter(world).map(|(e, h)| (e, h.mod_id.clone())));
        hosts.sort();
        let mut unrouted = Vec::new();
        for event in events {
            let mut targets: Vec<Entity> = match event.target {
                Some(bits) => Entity::try_from_bits(bits).into_iter().collect(),
                None => hosts
                    .iter()
                    .filter(|(_, m)| *m == event.mod_id)
                    .map(|(e, _)| *e)
                    .collect(),
            };
            targets.retain(|&e| world.get::<LogicGraph>(e).is_some());
            if targets.is_empty() {
                unrouted.push(event);
                continue;
            }
            for target in targets {
                let Ok(mut entity) = world.get_entity_mut(target) else {
                    continue;
                };
                match entity.get_mut::<LogicInbox>() {
                    Some(mut inbox) => inbox.events.push(event.name.clone()),
                    None => {
                        entity.insert(LogicInbox {
                            events: vec![event.name.clone()],
                            ..LogicInbox::default()
                        });
                    }
                }
            }
        }
        if !unrouted.is_empty() {
            let mut kept = world.get_resource_or_init::<LogicLuaUnrouted>();
            kept.events.extend(unrouted);
            let excess = kept.events.len().saturating_sub(MAX_LOGIC_LUA_UNROUTED);
            kept.events.drain(..excess);
        }
    }
}

#[cfg(any(feature = "lua", feature = "luau"))]
use lua::CallLua;
#[cfg(any(feature = "lua", feature = "luau"))]
pub use lua::route_lua_events;

// ---- net ---------------------------------------------------------------------------------------------------

/// The `NetRole`-based logic authority (spec 102 § 8): an entity without a `NetRole` is local
/// (authoritative); with one, `regia_net::has_authority` decides (`Authority` and `Local` run sim
/// actions; `Predicted` and `Proxy` run presentation actions only). [`LogicBridgePlugin`] installs it
/// with the `net` feature.
#[cfg(feature = "net")]
pub fn net_logic_authority(entity: Entity, world: &World) -> bool {
    world
        .get::<regia_net::NetRole>(entity)
        .is_none_or(regia_net::has_authority)
}

/// Routes one net message type into logic graphs.
#[cfg(feature = "net")]
pub trait LogicNetAppExt {
    /// Every `M` applied at `NetSet::Apply` whose target entity has a logic graph pushes
    /// `net_message:<M::message_id()>` into its inbox, in application order (the order of
    /// `NetMessages<M>`, a pure function of the packets received), and writes the sender's tick into
    /// the target's blackboard under `net_message_tick` first (the payload convention of spec 102
    /// § 4.1). Runs in `FixedUpdate` after `NetSet::Apply` and before the AI step.
    fn add_logic_net_message<M: regia_net::NetMessage>(&mut self) -> &mut Self;
}

#[cfg(feature = "net")]
impl LogicNetAppExt for App {
    fn add_logic_net_message<M: regia_net::NetMessage>(&mut self) -> &mut Self {
        self.add_systems(
            FixedUpdate,
            route_net_messages::<M>
                .after(regia_net::NetSet::Apply)
                .before(AiStep),
        )
    }
}

/// The route [`LogicNetAppExt::add_logic_net_message`] installs (exclusive, so a host can also run
/// it in its own schedule, such as the spec 70 harness's gameplay schedule).
#[cfg(feature = "net")]
pub fn route_net_messages<M: regia_net::NetMessage>(world: &mut World) {
    let Some(messages) = world.get_resource::<regia_net::message::NetMessages<M>>() else {
        return;
    };
    if messages.is_empty() {
        return;
    }
    let _span = tracing::debug_span!(target: "regia::logic", "route_net_messages", message = M::message_id())
        .entered();
    let delivered: Vec<(Entity, u32)> = messages
        .iter()
        .filter_map(|m| Some((m.target?, m.sent_tick.0)))
        .collect();
    let event = regia_ai::logic::net_message_event(M::message_id());
    for (target, tick) in delivered {
        if world.get::<LogicGraph>(target).is_none() {
            continue;
        }
        let Ok(mut entity) = world.get_entity_mut(target) else {
            continue;
        };
        match entity.get_mut::<regia_ai::Blackboard>() {
            Some(mut bb) => {
                bb.insert("net_message_tick", i64::from(tick));
            }
            None => {
                let mut bb = regia_ai::Blackboard::new();
                bb.insert("net_message_tick", i64::from(tick));
                entity.insert(bb);
            }
        }
        match entity.get_mut::<LogicInbox>() {
            Some(mut inbox) => inbox.events.push(event.clone()),
            None => {
                entity.insert(LogicInbox {
                    events: vec![event.clone()],
                    ..LogicInbox::default()
                });
            }
        }
    }
}
