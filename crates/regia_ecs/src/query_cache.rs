// SPDX-License-Identifier: MPL-2.0
//! Query states kept across frames for exclusive systems (ADR-10801).
//!
//! `World::query` and `World::query_filtered` build a new [`QueryState`] on every call: the
//! component access sets (a few heap allocations each) and a match against every archetype of the
//! world. An exclusive system that calls them every frame pays that every frame, even when nothing
//! matches; the idle `DefaultPlugins` frame made about 770 of its 1,570 heap allocations there
//! (procgen and UI systems, ADR-10801). [`with_query`] keeps one state per query type in the
//! world's [`QueryStateCache`] resource and lends it to the caller, so the state is built once per
//! archetype generation instead of once per call.
//!
//! A kept state gives the same results, in the same order, as a fresh one. A state is only lent
//! again while the world's archetype generation is the one it was built at: then the world has
//! exactly the archetypes the state matched when it was new, and a fresh `QueryState::new` would
//! list the same tables in the same order (it walks the same unchanged component index). Once an
//! archetype is added, the next call builds a fresh state instead of appending the new archetype to
//! the old one, because appending would visit storages in a different order than a fresh query
//! (which some call sites observe through `iter().next()`), and the `*_manual` methods would miss the
//! new archetype. Iteration reads the world's current change ticks, so `Changed`/`Added` filters see
//! exactly what `World::query` would. The idle frame adds no archetypes, so it reuses every state.

use std::any::{Any, TypeId};
use std::collections::HashMap;

use bevy_ecs::archetype::ArchetypeGeneration;
use bevy_ecs::prelude::*;
use bevy_ecs::query::{QueryData, QueryFilter, QueryState};

/// The kept query states of one world, by query type (`D`, `F`). [`with_query`] keeps states only
/// in a world that has this resource: a plugin whose systems call it inserts it at build time
/// (`app.init_resource::<QueryStateCache>()`), so the resource never appears mid-frame (a new
/// resource takes an entity index, which `Entities::len` counts). Without it, [`with_query`] builds a
/// fresh state per call, as `World::query` does.
#[derive(Resource, Default)]
pub struct QueryStateCache {
    /// Each kept state with the world's archetype generation at the moment it was built fresh.
    states: HashMap<TypeId, (ArchetypeGeneration, Box<dyn Any + Send + Sync>)>,
}

impl QueryStateCache {
    /// Kept states.
    #[must_use]
    pub fn len(&self) -> usize {
        self.states.len()
    }

    /// Whether no state is kept yet.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.states.is_empty()
    }
}

/// Runs `f` with the world and this world's kept [`QueryState`] for `D` filtered by `F`, building
/// it on the first call. The same as `f(world, &mut world.query_filtered::<D, F>())`, without
/// rebuilding the state each call. In a world without a [`QueryStateCache`] it is exactly that.
///
/// The kept state is reused only while the world's archetype generation is the one it was built at
/// (no archetype added since); otherwise this call builds a fresh state and keeps that one. So the
/// state `f` gets always matches what `world.query_filtered::<D, F>()` would return at this point:
/// the same matched storages in the same order, and the `*_manual` methods see every archetype.
///
/// A nested call for the same query type inside `f` builds its own state for that call.
pub fn with_query<D, F, R>(world: &mut World, f: impl FnOnce(&mut World, &mut QueryState<D, F>) -> R) -> R
where
    D: QueryData + 'static,
    F: QueryFilter + 'static,
{
    let key = TypeId::of::<QueryState<D, F>>();
    let generation = world.archetypes().generation();
    let Some(mut cache) = world.get_resource_mut::<QueryStateCache>() else {
        let mut state = world.query_filtered::<D, F>();
        return f(world, &mut state);
    };
    let kept = cache
        .states
        .remove(&key)
        .filter(|(built_at, _)| *built_at == generation)
        .and_then(|(_, state)| state.downcast::<QueryState<D, F>>().ok());
    let (built_at, mut state) = match kept {
        Some(state) => (generation, state),
        // Building the state can register the query's components, never an archetype, but read
        // the generation after it anyway: it is the one the fresh state matched up to.
        None => {
            let state = Box::new(world.query_filtered::<D, F>());
            (world.archetypes().generation(), state)
        }
    };
    let out = f(world, &mut state);
    if let Some(mut cache) = world.get_resource_mut::<QueryStateCache>() {
        cache.states.insert(key, (built_at, state));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Component, Default)]
    struct A(u32);
    #[derive(Component, Default)]
    struct B;

    fn sum(world: &mut World) -> u32 {
        with_query::<&A, Without<B>, _>(world, |world, q| q.iter(world).map(|a| a.0).sum())
    }

    fn cached_world() -> World {
        let mut world = World::new();
        world.init_resource::<QueryStateCache>();
        world
    }

    #[test]
    fn without_the_cache_resource_nothing_is_kept_or_inserted() {
        let mut world = World::new();
        world.spawn(A(2));
        let indices = world.entities().len();
        assert_eq!(sum(&mut world), 2);
        assert!(!world.contains_resource::<QueryStateCache>());
        assert_eq!(world.entities().len(), indices, "no resource entity appeared");
    }

    #[test]
    fn a_kept_state_sees_new_entities_and_archetypes_as_a_fresh_query_does() {
        let mut world = cached_world();
        world.spawn(A(1));
        assert_eq!(sum(&mut world), 1);
        assert_eq!(world.resource::<QueryStateCache>().len(), 1);
        // A new archetype (A + B is filtered out, A alone is matched) and a new entity.
        world.spawn((A(10), B));
        world.spawn(A(100));
        assert_eq!(sum(&mut world), 101);
        let fresh: u32 = world
            .query_filtered::<&A, Without<B>>()
            .iter(&world)
            .map(|a| a.0)
            .sum();
        assert_eq!(fresh, 101);
        assert_eq!(
            world.resource::<QueryStateCache>().len(),
            1,
            "one state per query type"
        );
    }

    #[test]
    fn the_kept_state_is_lent_again_while_no_archetype_is_added() {
        let mut world = cached_world();
        world.spawn(A(1));
        let address = |world: &mut World| {
            with_query::<&A, Without<B>, _>(world, |_, q| core::ptr::from_mut(q) as usize)
        };
        let first = address(&mut world);
        // A new entity in a matched archetype adds no archetype: the same state is lent.
        world.spawn(A(2));
        assert_eq!(address(&mut world), first, "the state built once is reused");
        assert_eq!(sum(&mut world), 3);
        // A new archetype: the next call builds a fresh state, which then is kept in turn.
        world.spawn((A(10), B));
        assert_eq!(sum(&mut world), 3);
        let rebuilt = address(&mut world);
        assert_eq!(address(&mut world), rebuilt, "the rebuilt state is kept");
        assert_eq!(world.resource::<QueryStateCache>().len(), 1);
    }

    #[test]
    fn changed_filters_read_the_world_ticks_like_a_fresh_query() {
        let mut world = cached_world();
        let e = world.spawn(A(1)).id();
        let changed =
            |world: &mut World| with_query::<Entity, Changed<A>, _>(world, |world, q| q.iter(world).count());
        let fresh = |world: &mut World| world.query_filtered::<Entity, Changed<A>>().iter(world).count();
        assert_eq!((changed(&mut world), fresh(&mut world)), (1, 1));
        world.clear_trackers();
        assert_eq!((changed(&mut world), fresh(&mut world)), (0, 0));
        if let Some(mut a) = world.entity_mut(e).get_mut::<A>() {
            a.0 = 2;
        }
        assert_eq!((changed(&mut world), fresh(&mut world)), (1, 1));
    }

    #[test]
    fn a_nested_call_of_the_same_type_builds_its_own_state() {
        let mut world = cached_world();
        world.spawn(A(3));
        let total = with_query::<&A, Without<B>, _>(&mut world, |world, q| {
            let outer: u32 = q.iter(world).map(|a| a.0).sum();
            outer + sum(world)
        });
        assert_eq!(total, 6);
        assert_eq!(world.resource::<QueryStateCache>().len(), 1);
    }

    // `QueryState::new` (what `World::query` / `query_filtered` call) matches every archetype
    // before it returns, so `iter_manual` on a fresh state sees archetypes added since the
    // previous frame. A kept state is handed out as-is. `iter` / `iter_mut` refresh it; the
    // manual methods do not. `with_query` documents the same results as `query_filtered`.
    #[test]
    fn a_kept_state_manual_iter_sees_archetypes_added_after_it_was_built() {
        #[derive(Component)]
        struct Extra;
        let mut world = cached_world();
        world.spawn(A(1));
        let first = with_query::<&A, (), _>(&mut world, |world, q| {
            q.iter_manual(world).map(|a| a.0).sum::<u32>()
        });
        assert_eq!(first, 1);
        world.spawn((A(10), Extra));
        let cached = with_query::<&A, (), _>(&mut world, |world, q| {
            q.iter_manual(world).map(|a| a.0).sum::<u32>()
        });
        let fresh: u32 = world.query::<&A>().iter_manual(&world).map(|a| a.0).sum();
        assert_eq!(fresh, 11, "a fresh manual iter sees the new archetype");
        assert_eq!(
            cached, fresh,
            "a kept manual iter must see archetypes added since the state was cached"
        );
    }

    // Each new table component is its own table. Updating the kept state between spawns appends
    // that table. A fresh query walks the component index in hash order and can list a later
    // table first. `terrain_entity` and the repaint width both take `iter().next()` from a kept
    // state, so this is the order those call sites observe.
    #[test]
    fn a_kept_iter_matches_a_fresh_query_order_after_new_archetypes() {
        macro_rules! grow {
            ($world:ident, $($marker:ident = $value:expr),* $(,)?) => {{
                $(
                    {
                        #[derive(Component)]
                        struct $marker;
                        $world.spawn((A($value), $marker));
                        let _: usize =
                            with_query::<&A, (), _>(&mut $world, |world, q| q.iter(world).count());
                    }
                )*
            }};
        }
        let mut world = cached_world();
        world.spawn(A(0));
        let warm: Vec<u32> =
            with_query::<&A, (), _>(&mut world, |world, q| q.iter(world).map(|a| a.0).collect());
        assert_eq!(warm, vec![0]);
        grow!(
            world,
            T1 = 1,
            T2 = 2,
            T3 = 3,
            T4 = 4,
            T5 = 5,
            T6 = 6,
            T7 = 7,
            T8 = 8,
            T9 = 9,
            T10 = 10,
            T11 = 11,
            T12 = 12
        );
        let cached: Vec<u32> =
            with_query::<&A, (), _>(&mut world, |world, q| q.iter(world).map(|a| a.0).collect());
        let fresh: Vec<u32> = world.query::<&A>().iter(&world).map(|a| a.0).collect();
        let mut cached_members = cached.clone();
        let mut fresh_members = fresh.clone();
        cached_members.sort_unstable();
        fresh_members.sort_unstable();
        assert_eq!(
            cached_members, fresh_members,
            "a kept iter must see every archetype a fresh query sees"
        );
        assert_eq!(
            cached, fresh,
            "a kept iter must visit entities in the same order as a fresh query"
        );
    }
}
