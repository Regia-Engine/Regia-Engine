// SPDX-License-Identifier: MPL-2.0
//! The scene entity reference action (ADR-14363): `scene.resolve_entity` looks up the live entity
//! whose `EntityGuid` is the `guid` parameter and writes it to the entity-blackboard key named by
//! `into`, so later actions bind the entity through an ordinary `BbRef`. This is how a logic graph
//! refers to a placed scene entity without a new saved shape (`docs/formats/logic-ron.md`).
//!
//! The lookup runs on every run of the action and keeps nothing between runs, so an entity that was
//! despawned and spawned again (a respawn, a level reload, a layer streamed back in) under the same
//! GUID resolves to its new id. When no live entity carries the GUID (deleted, not streamed in yet,
//! or the text is not a GUID) the action fails and removes `into`, so no stale id is left for the
//! actions after it; the warning is logged once per graph entity and GUID.

use std::collections::HashSet;

use regia_app::prelude::*;
use regia_core::id::Guid;
use regia_scene::components::EntityGuid;

use crate::blackboard::{BbValue, Blackboard};
use crate::task::{BtContext, BtStatus, BtTask};
use crate::tree::BtTaskRegistry;

/// The task path of the scene entity reference action.
pub const RESOLVE_ENTITY_TASK: &str = "scene.resolve_entity";

/// The most `(graph entity, GUID)` pairs [`ResolveEntityWarnings`] remembers; past it no further
/// warning is logged, so a graph that keeps naming new missing GUIDs cannot grow the set or flood
/// the log.
pub const MAX_RESOLVE_WARNINGS: usize = 4096;

/// The unresolved-GUID warnings already logged, keyed by graph entity and GUID text: the action
/// warns once per pair, not on every run.
#[derive(Resource, Debug, Default)]
pub struct ResolveEntityWarnings {
    seen: HashSet<(Entity, String)>,
    logged: u64,
}

impl ResolveEntityWarnings {
    /// How many warnings were logged so far.
    #[must_use]
    pub fn logged(&self) -> u64 {
        self.logged
    }

    /// Records the pair; `true` when it is new and a warning should be logged.
    fn first(&mut self, graph: Entity, guid: &str) -> bool {
        if self.seen.len() >= MAX_RESOLVE_WARNINGS {
            return false;
        }
        let fresh = self.seen.insert((graph, guid.to_string()));
        if fresh {
            self.logged += 1;
        }
        fresh
    }
}

/// The live entity carrying `guid`, if any.
#[must_use]
pub fn entity_by_guid(world: &mut World, guid: Guid) -> Option<Entity> {
    let mut query = world.query::<(Entity, &EntityGuid)>();
    query.iter(world).find_map(|(e, g)| (g.0 == guid).then_some(e))
}

/// The entity-blackboard key `into` names: a bare key or `entity/<key>`. Other scopes are refused
/// (the action writes the graph entity's own blackboard).
fn entity_key(into: &str) -> Option<&str> {
    let key = into.strip_prefix("entity/").unwrap_or(into);
    (!key.is_empty() && !key.contains('/')).then_some(key)
}

/// The `scene.resolve_entity` action (module docs).
#[derive(Debug, Default)]
pub struct ResolveEntity {
    guid: String,
    into: String,
}

impl ResolveEntity {
    fn warn_once(ctx: &mut BtContext<'_>, guid: &str, why: &str) {
        let graph = ctx.entity;
        let mut warnings = ctx.world.get_resource_or_init::<ResolveEntityWarnings>();
        if warnings.first(graph, guid) {
            tracing::warn!(?graph, guid, "scene.resolve_entity: {why}");
        }
    }
}

impl BtTask for ResolveEntity {
    fn logic_params(&mut self, params: &[(String, BbValue)]) {
        self.guid.clear();
        self.into.clear();
        for (k, v) in params {
            if let BbValue::String(s) = v {
                match k.as_str() {
                    "guid" => self.guid.clone_from(s),
                    "into" => self.into.clone_from(s),
                    _ => {}
                }
            }
        }
    }

    fn tick(&mut self, ctx: &mut BtContext<'_>) -> BtStatus {
        let _span = tracing::trace_span!("logic.resolve_entity").entered();
        let Some(key) = entity_key(&self.into).map(str::to_string) else {
            let guid = self.guid.clone();
            Self::warn_once(ctx, &guid, "`into` is not an entity-blackboard key");
            return BtStatus::Failure;
        };
        let found = self
            .guid
            .parse::<Guid>()
            .ok()
            .filter(|g| !g.is_nil())
            .and_then(|g| entity_by_guid(ctx.world, g));
        match found {
            Some(target) => {
                let graph = ctx.entity;
                if ctx.world.get::<Blackboard>(graph).is_none()
                    && let Ok(mut e) = ctx.world.get_entity_mut(graph)
                {
                    e.insert(Blackboard::new());
                }
                match ctx.blackboard_mut() {
                    Some(mut bb) => {
                        bb.insert(key, BbValue::Entity(target.to_bits()));
                        BtStatus::Success
                    }
                    None => BtStatus::Failure,
                }
            }
            None => {
                if let Some(mut bb) = ctx.blackboard_mut() {
                    bb.remove(&key);
                }
                let guid = self.guid.clone();
                Self::warn_once(ctx, &guid, "no live entity carries this GUID");
                BtStatus::Failure
            }
        }
    }
}

/// Registers [`RESOLVE_ENTITY_TASK`] (what [`crate::AiPlugin`] does). It is a sim action: a peer
/// without authority skips it, like every action that writes the blackboard.
pub fn register_resolve_entity(registry: &mut BtTaskRegistry) {
    registry.register_factory(RESOLVE_ENTITY_TASK, || Box::new(ResolveEntity::default()));
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::logic::{LogicGraph, LogicGraphDef, LogicGraphStatus, LogicInbox};

    const GUID: &str = "67e55044-10b1-426f-9247-bb680e5fe0c8";

    fn guid() -> Guid {
        GUID.parse().expect("guid")
    }

    fn registry() -> BtTaskRegistry {
        let mut r = BtTaskRegistry::default();
        register_resolve_entity(&mut r);
        r
    }

    /// One rule per event: `resolve` runs the action, `use` disables the entity the key holds.
    fn graph_text(guid: &str) -> String {
        format!(
            r#"(format_version: 1, rules: [
    (name: "resolve", event: EntityEvent("resolve"), actions: [
        (task: "scene.resolve_entity", set: {{ "guid": Literal(String("{guid}")), "into": Literal(String("door")) }}),
        (task: "logic::SetBlackboard", set: {{ "key": Literal(String("after")), "value": Literal(Bool(true)) }}),
    ]),
    (name: "use", event: EntityEvent("use"), actions: [
        (task: "logic::DisableEntity", set: {{ "target": BbRef("door") }}),
    ]),
])"#
        )
    }

    fn spawn_graph(world: &mut World, guid: &str) -> Entity {
        let def = LogicGraphDef::from_ron(&graph_text(guid)).expect("parses");
        let graph = LogicGraph::compile(&def, &registry()).expect("compiles");
        world
            .spawn((graph, Blackboard::new(), LogicInbox::default()))
            .id()
    }

    fn run(world: &mut World, graph: Entity, event: &str) {
        world.get_mut::<LogicInbox>(graph).expect("inbox").push(event);
        crate::logic::tick_logic_graphs(world);
    }

    fn door(world: &World, graph: Entity) -> Option<BbValue> {
        world
            .get::<Blackboard>(graph)
            .and_then(|b| b.get("door").cloned())
    }

    fn trace(world: &World, graph: Entity) -> Vec<String> {
        world
            .get::<LogicGraphStatus>(graph)
            .map(|s| s.trace.to_vec())
            .unwrap_or_default()
    }

    #[test]
    fn log07_resolve_entity_writes_the_entity_and_succeeds() {
        let mut world = World::new();
        let target = world.spawn(EntityGuid(guid())).id();
        let graph = spawn_graph(&mut world, GUID);
        run(&mut world, graph, "resolve");
        assert_eq!(door(&world, graph), Some(BbValue::Entity(target.to_bits())));
        let after = world
            .get::<Blackboard>(graph)
            .and_then(|b| b.get("after").cloned());
        assert_eq!(after, Some(BbValue::Bool(true)), "the chain continued");
    }

    #[test]
    fn log07_resolve_entity_unresolved_fails_and_clears_the_key() {
        let mut world = World::new();
        let graph = spawn_graph(&mut world, GUID);
        world
            .get_mut::<Blackboard>(graph)
            .expect("bb")
            .insert("door", BbValue::Entity(12));
        run(&mut world, graph, "resolve");
        assert_eq!(door(&world, graph), None, "no stale entity is left");
        let after = world
            .get::<Blackboard>(graph)
            .and_then(|b| b.get("after").cloned());
        assert_eq!(after, None, "the failed action stopped the chain");
        assert!(
            trace(&world, graph).iter().any(|l| l.contains("action_failed")),
            "{:?}",
            trace(&world, graph)
        );
    }

    #[test]
    fn log07_resolve_entity_warns_once_per_graph_and_guid() {
        let mut world = World::new();
        let a = spawn_graph(&mut world, GUID);
        let b = spawn_graph(&mut world, GUID);
        for _ in 0..3 {
            run(&mut world, a, "resolve");
        }
        assert_eq!(world.resource::<ResolveEntityWarnings>().logged(), 1);
        run(&mut world, b, "resolve");
        assert_eq!(
            world.resource::<ResolveEntityWarnings>().logged(),
            2,
            "another graph instance warns once too"
        );
        let c = spawn_graph(&mut world, "not-a-guid");
        run(&mut world, c, "resolve");
        run(&mut world, c, "resolve");
        assert_eq!(world.resource::<ResolveEntityWarnings>().logged(), 3);
    }

    #[test]
    fn log07_resolve_entity_re_resolves_a_respawned_entity() {
        let mut world = World::new();
        let first = world.spawn(EntityGuid(guid())).id();
        let graph = spawn_graph(&mut world, GUID);
        run(&mut world, graph, "resolve");
        assert_eq!(door(&world, graph), Some(BbValue::Entity(first.to_bits())));
        world.despawn(first);
        let second = world.spawn(EntityGuid(guid())).id();
        assert_ne!(first, second);
        run(&mut world, graph, "resolve");
        assert_eq!(door(&world, graph), Some(BbValue::Entity(second.to_bits())));
    }

    /// An entity deleted after it was resolved: the key still holds the old id until the action runs
    /// again, and the entity-target path (`logic::DisableEntity` here) fails that action with "not
    /// a live entity" instead of touching another entity.
    #[test]
    fn log07_resolved_entity_deleted_later_fails_the_target_action() {
        let mut world = World::new();
        let target = world.spawn(EntityGuid(guid())).id();
        let graph = spawn_graph(&mut world, GUID);
        run(&mut world, graph, "resolve");
        world.despawn(target);
        run(&mut world, graph, "use");
        let lines = trace(&world, graph);
        assert!(
            lines.iter().any(|l| l.contains("is not a live entity")),
            "{lines:?}"
        );
        run(&mut world, graph, "resolve");
        assert_eq!(door(&world, graph), None, "a fresh run clears the key");
    }

    #[test]
    fn log07_resolve_entity_refuses_a_non_entity_scope() {
        assert_eq!(entity_key("door"), Some("door"));
        assert_eq!(entity_key("entity/door"), Some("door"));
        assert_eq!(entity_key("local/door"), None);
        assert_eq!(entity_key("world/b/door"), None);
        assert_eq!(entity_key(""), None);
    }
}
