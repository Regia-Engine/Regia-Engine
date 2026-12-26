// SPDX-License-Identifier: MPL-2.0
//! Pins the single-threaded order of systems that share data (ADR-16559, ADR-16664).
//!
//! [`pin_deterministic_order`] stores one fixed list of short names on a schedule. When the
//! schedule is built, the pass walks the current topological order and keeps the systems whose
//! short names match that list, in order. If the live sequence differs, it adds nothing: a later
//! `.before` that moves one of these systems leaves the schedule ambiguous instead of forcing the
//! old order. When the sequence matches, the pass computes the needed strict edges on a local
//! clone of the dependency DAG first:
//!
//! - every conflicting pair in the list that has no path yet (`earlier -> later`),
//! - any barrier-segment (`ApplyDeferred` / exclusive) or main-lane (`Commands` / `!Send`) edge
//!   among listed systems needed to prevent Tarjan's topological sort from moving a system across
//!   a sync point or swapping deferred/non-Send execution order (both are already serialized by
//!   `DeterministicParallelExecutor`, so these edges cost zero parallelism).
//!
//! Before mutating the schedule graph, the pass verifies that every swapped pair between the
//! original topological order and the new topological order is observationally commutative
//! (pairwise access-compatible, neither is a barrier, not both main-lane, and no run-condition
//! conflict). Only then are the edges applied to the real graph; if any observable order would
//! move, the graph is left untouched with no `remove_edge` side effects. A system whose name is
//! not in the list is skipped, so a new system that shares data stays ambiguous and refuses the
//! schedule again.
//!
//! Another set of systems (a Cargo feature, a platform) can make bevy pick another order for systems
//! that no edge orders. [`pin_deterministic_order_recorded`] takes one list per such set and uses the
//! first that equals the live sequence.

use std::any::TypeId;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::ops::{Deref, Index};

use regia_ecs::ecs::component::ComponentId;
use regia_ecs::ecs::query::AccessConflicts;
use regia_ecs::ecs::schedule::graph::{DagGroups, DiGraph};
use regia_ecs::ecs::schedule::{
    ApplyDeferred, FlattenedDependencies, NodeId, Schedule, ScheduleBuildError, ScheduleBuildPass,
    ScheduleGraph, SystemKey, SystemSetKey,
};
use regia_ecs::ecs::system::SystemAccess;
use regia_ecs::prelude::*;

/// The set of systems in one system set, as [`ScheduleBuildPass::collapse_set`] receives it.
///
/// Spelled through [`DagGroups`] so this crate does not name `indexmap` directly.
type SetSystems =
    <<DagGroups<SystemSetKey, SystemKey> as Deref>::Target as Index<&'static SystemSetKey>>::Output;

/// Marker set configured when a pin is installed on an already built schedule, so that it rebuilds
/// and runs the pass. The set has no members and no edges, so it does not order any system by
/// itself. It is still a graph node, and bevy flattens sets with `swap_remove`, so one more set can
/// change which topological order bevy picks for unordered systems. A schedule that has not been
/// built yet needs no marker and gets none.
#[derive(SystemSet, Debug, Clone, PartialEq, Eq, Hash)]
struct DetPinRebuild;

/// Build pass that adds ordering edges for the matching short-name list plus an optional allowlist
/// of feature-gated engine systems.
#[derive(Debug)]
struct DetPinPass {
    /// Lists of required short names in a single-threaded order, duplicates included. The first
    /// list that equals the live order is used.
    recorded: Vec<&'static [&'static str]>,
    /// Known optional-feature engine system short names that may appear under extra Cargo features
    /// (such as `net`, `dcc-feed`, or `frame-gen` in workspace builds). Each present system is
    /// pinned at its live single-threaded position; unknown systems are still skipped.
    optional: &'static [&'static str],
}

/// Orders the named systems of `schedule` so each conflicting pair keeps this order.
///
/// `names` is the single-threaded executable order of the systems that share data, including a
/// repeated short name when two systems share it. The pass adds an edge only between a pair that
/// conflicts and has no path yet, plus any barrier-segment or main-lane stabilization edge
/// needed to keep sync points and deferred buffers in their original relative order. Non-conflicting
/// `Send` systems inside the same barrier segment get no extra edge, so they can still run in
/// parallel waves. If the schedule's live order of these names differs, a listed name is missing,
/// or any observable order (conflicting pair, barrier segment, deferred/non-Send order, or
/// run-condition conflict) would change, the pass leaves the schedule graph untouched.
///
/// Call it before the schedule's first build: the order bevy picks is then the same as without the
/// pin. On a schedule that is already built, installing the pin configures an empty marker set to
/// force a rebuild. That extra set can move unordered systems, and the pass then finds a different
/// live order and adds nothing. Calling it again on the same schedule replaces the previous list.
pub fn pin_deterministic_order(schedule: &mut Schedule, names: &'static [&'static str]) {
    pin_deterministic_order_with_optional(schedule, names, &[]);
}

/// Like [`pin_deterministic_order`], plus an explicit allowlist of feature-gated engine system
/// short names (`optional`) that may be compiled in by optional Cargo features or workspace
/// feature unification.
///
/// Every name in `names` must still appear in exact order; any name in `optional` that is present
/// in the live schedule is included at its single-threaded topological position so its conflicts
/// keep single-threaded order too. Systems in neither list are skipped, so newly added systems
/// that share data remain ambiguous.
pub fn pin_deterministic_order_with_optional(
    schedule: &mut Schedule,
    names: &'static [&'static str],
    optional: &'static [&'static str],
) {
    install(schedule, vec![names], optional);
}

/// Like [`pin_deterministic_order_with_optional`] with several recorded orders of the same schedule,
/// one per set of systems that makes bevy pick a different order (Cargo features, platforms).
///
/// The first list whose names equal the live single-threaded order is used, so the pin never moves a
/// system. When no list equals it, nothing is added and the schedule stays ambiguous.
pub fn pin_deterministic_order_recorded(
    schedule: &mut Schedule,
    recorded: &'static [&'static [&'static str]],
    optional: &'static [&'static str],
) {
    install(schedule, recorded.to_vec(), optional);
}

/// Adds the pass, or replaces the one already on `schedule`.
fn install(
    schedule: &mut Schedule,
    recorded: Vec<&'static [&'static str]>,
    optional: &'static [&'static str],
) {
    if recorded.iter().all(|names| names.len() + optional.len() < 2) {
        return;
    }
    schedule.add_build_pass(DetPinPass { recorded, optional });
    if !schedule.is_changed() {
        schedule.configure_sets(DetPinRebuild);
    }
}

impl ScheduleBuildPass for DetPinPass {
    type EdgeOptions = ();

    fn add_dependency(&mut self, _from: NodeId, _to: NodeId, _options: Option<&Self::EdgeOptions>) {}

    fn collapse_set(
        &mut self,
        _set: SystemSetKey,
        _systems: &SetSystems,
        _dependency_flattening: &DiGraph<NodeId>,
    ) -> impl Iterator<Item = (NodeId, NodeId)> {
        core::iter::empty()
    }

    fn build(
        &mut self,
        world: &mut World,
        graph: &mut ScheduleGraph,
        mut flat: FlattenedDependencies<'_>,
    ) -> Result<(), ScheduleBuildError> {
        let before = match flat.toposort() {
            Ok(order) => order.to_vec(),
            Err(_) => return Ok(()),
        };
        let Some(matched) = self
            .recorded
            .iter()
            .find_map(|names| match_names(graph, &before, names, self.optional))
        else {
            return Ok(());
        };
        let ignored = world
            .get_resource::<Schedules>()
            .map(|schedules| schedules.ignored_scheduling_ambiguities.clone())
            .unwrap_or_default();
        let unordered = match flat.analyze() {
            Ok(analysis) => analysis.disconnected().iter().copied().collect::<HashSet<_>>(),
            Err(_) => return Ok(()),
        };

        let matched_set: HashSet<SystemKey> = matched.iter().copied().collect();
        let cond_access = collect_condition_accesses(graph);

        // Compute and verify every edge on a local clone first so a rejected pin never mutates
        // `flat` (no `remove_edge` / `swap_remove` adjacency perturbation).
        let mut trial = (*flat).clone();
        let mut edges = Vec::new();
        let mut seen = HashSet::new();
        let mut push_edge = |trial: &mut regia_ecs::ecs::schedule::graph::Dag<SystemKey>,
                             earlier: SystemKey,
                             later: SystemKey| {
            if seen.insert((earlier, later)) {
                trial.add_edge(earlier, later);
                edges.push((earlier, later));
            }
        };

        for (left, &earlier) in matched.iter().enumerate() {
            for &later in &matched[left + 1..] {
                let no_path = unordered.contains(&(earlier, later)) || unordered.contains(&(later, earlier));
                if no_path && pair_conflicts(graph, earlier, later, &ignored) {
                    push_edge(&mut trial, earlier, later);
                }
            }
        }

        // Stabilize barrier segments (`ApplyDeferred` / exclusive) and main-lane (`Commands` /
        // `!Send`) relative order among matched systems when Tarjan's DFS swaps them after new
        // edges are added. Every added edge goes strictly forward in `before`, so the DAG remains
        // acyclic and the loop terminates.
        let max_iters = before.len().max(1);
        for _ in 0..max_iters {
            let Ok(after) = trial.toposort() else {
                return Ok(());
            };
            let pos_after: HashMap<SystemKey, usize> =
                after.iter().enumerate().map(|(i, &k)| (k, i)).collect();
            let mut to_add = Vec::new();
            for (left, &earlier) in before.iter().enumerate() {
                let Some(&after_earlier) = pos_after.get(&earlier) else {
                    continue;
                };
                for &later in &before[left + 1..] {
                    let Some(&after_later) = pos_after.get(&later) else {
                        continue;
                    };
                    if after_earlier < after_later {
                        continue;
                    }
                    // `earlier` and `later` swapped in `after`. Stabilize if the swap would
                    // disturb an observable invariant and only touches matched systems or
                    // `ApplyDeferred` sync points (so unmatched systems never gain hidden edges).
                    if must_keep_relative_order(graph, earlier, later, &cond_access, &ignored)
                        && can_pin_pair(graph, earlier, later, &matched_set)
                    {
                        to_add.push((earlier, later));
                    }
                }
            }
            if to_add.is_empty() {
                break;
            }
            for (earlier, later) in to_add {
                push_edge(&mut trial, earlier, later);
            }
        }

        let Ok(after) = trial.toposort() else {
            return Ok(());
        };
        if !preserves_observables(graph, &before, after, &cond_access, &ignored) {
            return Ok(());
        }

        for (earlier, later) in edges {
            flat.add_edge(earlier, later);
        }
        Ok(())
    }
}

/// Whether `key` is an [`ApplyDeferred`] sync point.
fn is_apply_deferred(graph: &ScheduleGraph, key: SystemKey) -> bool {
    graph
        .systems
        .get(key)
        .is_some_and(|s| s.system_type() == TypeId::of::<ApplyDeferred>())
}

/// Whether `key` is a segment barrier (`ApplyDeferred` or exclusive `&mut World` access).
fn is_barrier(graph: &ScheduleGraph, key: SystemKey) -> bool {
    graph
        .systems
        .get(key)
        .is_some_and(|s| s.system_type() == TypeId::of::<ApplyDeferred>() || s.access().is_exclusive())
}

/// Whether `key` must run on the main lane (`Commands`/deferred buffers or `!Send`).
fn is_main_lane(graph: &ScheduleGraph, key: SystemKey) -> bool {
    graph
        .systems
        .get(key)
        .is_some_and(|s| s.has_deferred() || !s.is_send())
}

/// Whether we may add a stabilization edge between `earlier` and `later` without silencing an
/// ambiguity involving a newly added (unmatched) system.
fn can_pin_pair(
    graph: &ScheduleGraph,
    earlier: SystemKey,
    later: SystemKey,
    matched_set: &HashSet<SystemKey>,
) -> bool {
    let ok = |k| matched_set.contains(&k) || is_apply_deferred(graph, k);
    ok(earlier) && ok(later)
}

/// Collects every system's effective run-condition accesses (system-level plus ancestor sets).
fn collect_condition_accesses<'a>(graph: &'a ScheduleGraph) -> HashMap<SystemKey, Vec<&'a SystemAccess>> {
    let mut out: HashMap<SystemKey, Vec<&'a SystemAccess>> = HashMap::new();
    for (key, _, conditions) in graph.systems.iter() {
        if !conditions.is_empty() {
            out.entry(key)
                .or_default()
                .extend(conditions.iter().map(|c| &c.access));
        }
    }
    let hierarchy = graph.hierarchy().graph();
    for (set_key, _, conditions) in graph.system_sets.iter() {
        if conditions.is_empty() {
            continue;
        }
        let mut stack = vec![NodeId::Set(set_key)];
        let mut visited = HashSet::new();
        while let Some(node) = stack.pop() {
            if !visited.insert(node) {
                continue;
            }
            for child in hierarchy.neighbors(node) {
                match child {
                    NodeId::System(sys_key) => {
                        out.entry(sys_key)
                            .or_default()
                            .extend(conditions.iter().map(|c| &c.access));
                    }
                    NodeId::Set(_) => stack.push(child),
                }
            }
        }
    }
    out
}

/// Whether swapping `earlier` and `later` could change observable world state or command timing.
fn must_keep_relative_order(
    graph: &ScheduleGraph,
    earlier: SystemKey,
    later: SystemKey,
    cond_access: &HashMap<SystemKey, Vec<&SystemAccess>>,
    ignored: &BTreeSet<ComponentId>,
) -> bool {
    // Crossing any barrier (`ApplyDeferred` or exclusive system) changes which deferred buffers
    // have been flushed or which exclusive world mutation is visible.
    if is_barrier(graph, earlier) || is_barrier(graph, later) {
        return true;
    }
    // Two main-lane systems (`Commands`/deferred or `!Send`) must keep their relative order so
    // entity allocation and command application match the single-threaded run.
    if is_main_lane(graph, earlier) && is_main_lane(graph, later) {
        return true;
    }
    if pair_conflicts(graph, earlier, later, ignored) {
        return true;
    }
    condition_conflicts(graph, earlier, later, cond_access, ignored)
}

/// Whether any run condition on `a` conflicts with `b`'s access, or vice versa.
fn condition_conflicts(
    graph: &ScheduleGraph,
    a: SystemKey,
    b: SystemKey,
    cond_access: &HashMap<SystemKey, Vec<&SystemAccess>>,
    ignored: &BTreeSet<ComponentId>,
) -> bool {
    let (Some(left), Some(right)) = (graph.systems.get(a), graph.systems.get(b)) else {
        return false;
    };
    if let Some(conds) = cond_access.get(&a)
        && conds
            .iter()
            .any(|cond| access_conflicts(cond, right.access(), ignored))
    {
        return true;
    }
    if let Some(conds) = cond_access.get(&b)
        && conds
            .iter()
            .any(|cond| access_conflicts(left.access(), cond, ignored))
    {
        return true;
    }
    false
}

/// Verifies that every pair whose relative order changed between `before` and `after` commutes
/// completely (no barrier crossing, no main-lane swap, no data or condition conflict).
fn preserves_observables(
    graph: &ScheduleGraph,
    before: &[SystemKey],
    after: &[SystemKey],
    cond_access: &HashMap<SystemKey, Vec<&SystemAccess>>,
    ignored: &BTreeSet<ComponentId>,
) -> bool {
    if before.len() != after.len() {
        return false;
    }
    let pos_after: HashMap<SystemKey, usize> = after.iter().enumerate().map(|(i, &k)| (k, i)).collect();
    for (left, &earlier) in before.iter().enumerate() {
        let Some(&after_earlier) = pos_after.get(&earlier) else {
            return false;
        };
        for &later in &before[left + 1..] {
            let Some(&after_later) = pos_after.get(&later) else {
                return false;
            };
            if after_earlier > after_later
                && must_keep_relative_order(graph, earlier, later, cond_access, ignored)
            {
                return false;
            }
        }
    }
    true
}

/// Systems in `order` whose short names equal `names` in exact order, interleaved with any present
/// system from `optional` at its live single-threaded position, or `None` when `names` differs.
fn match_names(
    graph: &ScheduleGraph,
    order: &[SystemKey],
    names: &[&str],
    optional: &[&str],
) -> Option<Vec<SystemKey>> {
    let listed: HashSet<&str> = names.iter().copied().collect();
    let opt: HashSet<&str> = optional.iter().copied().collect();
    let mut matched = Vec::with_capacity(names.len() + optional.len());
    let mut next = 0;
    for &key in order {
        let Some(system) = graph.systems.get(key) else {
            continue;
        };
        let short = system.system().name().shortname().to_string();
        if next < names.len() && short == names[next] {
            matched.push(key);
            next += 1;
        } else if listed.contains(short.as_str()) {
            return None;
        } else if opt.contains(short.as_str()) {
            matched.push(key);
        }
    }
    if next == names.len() { Some(matched) } else { None }
}

/// Whether two [`SystemAccess`] descriptors conflict outside `ignored`.
fn access_conflicts(
    access_a: &SystemAccess,
    access_b: &SystemAccess,
    ignored: &BTreeSet<ComponentId>,
) -> bool {
    if access_a.is_exclusive() || access_b.is_exclusive() {
        return true;
    }
    if access_a.is_compatible(access_b) {
        return false;
    }
    match access_a.get_conflicts(access_b) {
        AccessConflicts::All => true,
        AccessConflicts::Individual(ids) => ids.iter().any(|id| !ignored.contains(&id)),
    }
}

/// Whether bevy would report this pair as ambiguous when it has no ordering path.
///
/// An exclusive system conflicts with every other system, including one that touches nothing.
/// A shared-access pair conflicts on the components `get_conflicts` names, except ids in
/// `ignored`. That is the same filter as `Systems::get_conflicting_systems`.
fn pair_conflicts(
    graph: &ScheduleGraph,
    earlier: SystemKey,
    later: SystemKey,
    ignored: &BTreeSet<ComponentId>,
) -> bool {
    let (Some(left), Some(right)) = (graph.systems.get(earlier), graph.systems.get(later)) else {
        return false;
    };
    access_conflicts(left.access(), right.access(), ignored)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::prelude::*;

    #[derive(Resource, Default)]
    struct Shared(u32);

    fn bump_one(mut shared: ResMut<Shared>) {
        shared.0 = shared.0.wrapping_add(1);
    }

    fn bump_two(mut shared: ResMut<Shared>) {
        shared.0 = shared.0.wrapping_add(1);
    }

    fn bump_three(mut shared: ResMut<Shared>) {
        shared.0 = shared.0.wrapping_add(1);
    }

    fn system_names(app: &mut App) -> Vec<String> {
        app.world_mut().schedule_scope(Update, |world, schedule| {
            schedule.initialize(world).expect("schedule builds");
            schedule
                .systems()
                .expect("schedule initialized")
                .map(|(_, system)| system.name().shortname().to_string())
                .collect()
        })
    }

    fn conflicting_names(app: &App) -> Vec<(String, String)> {
        let schedule = app.world().resource::<Schedules>().get(Update).expect("Update");
        let systems = schedule.systems().expect("systems");
        let named: std::collections::HashMap<_, _> = systems
            .map(|(key, system)| (key, system.name().shortname().to_string()))
            .collect();
        schedule
            .graph()
            .conflicting_systems()
            .iter()
            .map(|(a, b, _)| {
                (
                    named.get(a).cloned().unwrap_or_default(),
                    named.get(b).cloned().unwrap_or_default(),
                )
            })
            .collect()
    }

    #[test]
    fn a_matching_pin_orders_the_pair_and_keeps_the_system_order() {
        let mut app = App::new();
        app.init_resource::<Shared>();
        app.add_systems(Update, (bump_one, bump_two));
        let before = system_names(&mut app);
        let slice: &'static [&str] = match (
            before.iter().find(|n| *n == "bump_one"),
            before.iter().position(|n| n == "bump_one"),
            before.iter().position(|n| n == "bump_two"),
        ) {
            (Some(_), Some(i), Some(j)) if i < j => &["bump_one", "bump_two"],
            (Some(_), Some(i), Some(j)) if i > j => &["bump_two", "bump_one"],
            _ => panic!("expected both systems, got {before:?}"),
        };
        app.world_mut().schedule_scope(Update, |_world, schedule| {
            pin_deterministic_order(schedule, slice);
        });
        let after = system_names(&mut app);
        assert_eq!(after, before, "pin changed the single-threaded order");
        assert!(
            conflicting_names(&app).is_empty(),
            "pair still ambiguous: {:?}",
            conflicting_names(&app)
        );
    }

    #[test]
    fn a_pin_that_disagrees_with_the_live_order_adds_no_edge() {
        let mut app = App::new();
        app.init_resource::<Shared>();
        app.add_systems(Update, (bump_one, bump_two));
        let before = system_names(&mut app);
        let slice: &'static [&str] = match (
            before.iter().position(|n| n == "bump_one"),
            before.iter().position(|n| n == "bump_two"),
        ) {
            (Some(i), Some(j)) if i < j => &["bump_two", "bump_one"],
            (Some(i), Some(j)) if i > j => &["bump_one", "bump_two"],
            _ => panic!("expected both systems, got {before:?}"),
        };
        app.world_mut().schedule_scope(Update, |_world, schedule| {
            pin_deterministic_order(schedule, slice);
        });
        let after = system_names(&mut app);
        assert_eq!(after, before);
        assert!(
            !conflicting_names(&app).is_empty(),
            "a disagreeing pin must leave the pair ambiguous"
        );
    }

    #[test]
    fn the_recorded_order_that_equals_the_live_one_is_pinned() {
        const ONE_FIRST: &[&str] = &["bump_one", "bump_two"];
        const TWO_FIRST: &[&str] = &["bump_two", "bump_one"];
        for recorded in [&[ONE_FIRST, TWO_FIRST], &[TWO_FIRST, ONE_FIRST]] {
            let mut app = App::new();
            app.init_resource::<Shared>();
            app.add_systems(Update, (bump_one, bump_two));
            let before = system_names(&mut app);
            app.world_mut().schedule_scope(Update, |_world, schedule| {
                pin_deterministic_order_recorded(schedule, recorded, &[]);
            });
            assert_eq!(system_names(&mut app), before, "the pin moved a system");
            assert!(
                conflicting_names(&app).is_empty(),
                "{:?}",
                conflicting_names(&app)
            );
        }
    }

    #[test]
    fn a_system_missing_from_the_pin_stays_ambiguous() {
        let mut app = App::new();
        app.init_resource::<Shared>();
        app.add_systems(Update, (bump_one, bump_two, bump_three));
        let before = system_names(&mut app);
        let pinned: Vec<&str> = before
            .iter()
            .filter(|name| *name == "bump_one" || *name == "bump_two")
            .map(String::as_str)
            .collect();
        assert_eq!(pinned.len(), 2, "{before:?}");
        // The list has to be 'static. Both orders are spelled out; pick the live one.
        let slice: &'static [&str] = if pinned == ["bump_one", "bump_two"] {
            &["bump_one", "bump_two"]
        } else if pinned == ["bump_two", "bump_one"] {
            &["bump_two", "bump_one"]
        } else {
            panic!("unexpected order {pinned:?}");
        };
        app.world_mut().schedule_scope(Update, |_world, schedule| {
            pin_deterministic_order(schedule, slice);
        });
        let after = system_names(&mut app);
        assert_eq!(after, before, "pin changed the single-threaded order");
        let pairs = conflicting_names(&app);
        assert!(
            pairs.iter().all(|(a, b)| {
                let between_pinned =
                    (a == "bump_one" && b == "bump_two") || (a == "bump_two" && b == "bump_one");
                !between_pinned
            }),
            "the pinned pair should be ordered, got {pairs:?}"
        );
        assert!(
            pairs.iter().any(|(a, b)| a == "bump_three" || b == "bump_three"),
            "bump_three must stay ambiguous, got {pairs:?}"
        );
    }

    #[derive(Component, Clone, Copy)]
    struct Tag(u8);

    #[derive(Resource, Default)]
    struct Trace(Vec<&'static str>);

    #[derive(Resource, Default)]
    struct LaneA(u64);

    #[derive(Resource, Default)]
    struct LaneB(u64);

    #[derive(Resource, Default)]
    struct SeenCount(usize);

    fn world_begin(world: &mut World) {
        world.resource_mut::<Trace>().0.push("world_begin");
    }

    fn world_end(world: &mut World) {
        world.resource_mut::<Trace>().0.push("world_end");
    }

    fn spawn_a(mut commands: Commands) {
        commands.spawn(Tag(1));
    }

    fn spawn_b(mut commands: Commands) {
        commands.spawn(Tag(2));
    }

    fn read_spawned(q: Query<&Tag>, mut seen: ResMut<SeenCount>) {
        seen.0 = q.iter().count();
    }

    fn indep_a(mut a: ResMut<LaneA>) {
        a.0 = a.0.wrapping_add(3);
    }

    fn indep_b(mut b: ResMut<LaneB>) {
        b.0 = b.0.wrapping_add(7);
    }

    fn trace_one(mut trace: ResMut<Trace>) {
        trace.0.push("trace_one");
    }

    fn trace_two(mut trace: ResMut<Trace>) {
        trace.0.push("trace_two");
    }

    fn build_complex_app() -> App {
        let mut app = App::new();
        app.init_resource::<Trace>()
            .init_resource::<LaneA>()
            .init_resource::<LaneB>()
            .init_resource::<SeenCount>();
        // Explicit `spawn_a -> read_spawned` forces `AutoInsertApplyDeferredPass` to insert an
        // `ApplyDeferred` sync point; `world_begin` and `world_end` are exclusive barriers that
        // conflict with every other system; `indep_a` and `indep_b` are disjoint `Send` systems.
        app.add_systems(
            Update,
            (
                world_begin,
                spawn_a,
                spawn_b,
                read_spawned.after(spawn_a),
                indep_a,
                indep_b,
                trace_one,
                trace_two,
                world_end,
            ),
        );
        app
    }

    /// The system trace, both lane counters, the seen count and the sorted tagged entities.
    type ComplexState = (Vec<&'static str>, u64, u64, usize, Vec<(u64, u8)>);

    fn snapshot_complex(app: &mut App) -> ComplexState {
        let world = app.world_mut();
        let trace = world.resource::<Trace>().0.clone();
        let a = world.resource::<LaneA>().0;
        let b = world.resource::<LaneB>().0;
        let seen = world.resource::<SeenCount>().0;
        let mut q = world.query::<(Entity, &Tag)>();
        let mut entities: Vec<(u64, u8)> = q.iter(world).map(|(e, t)| (e.to_bits(), t.0)).collect();
        entities.sort_unstable();
        (trace, a, b, seen, entities)
    }

    #[test]
    fn exclusive_and_apply_deferred_schedule_clears_and_matches_single_threaded() {
        let mut probe = build_complex_app();
        let live: Vec<&'static str> = system_names(&mut probe)
            .into_iter()
            .filter_map(|name| match name.as_str() {
                "world_begin" => Some("world_begin"),
                "spawn_a" => Some("spawn_a"),
                "spawn_b" => Some("spawn_b"),
                "read_spawned" => Some("read_spawned"),
                "indep_a" => Some("indep_a"),
                "indep_b" => Some("indep_b"),
                "trace_one" => Some("trace_one"),
                "trace_two" => Some("trace_two"),
                "world_end" => Some("world_end"),
                _ => None,
            })
            .collect();
        assert_eq!(live.len(), 9, "expected all 9 systems, got {live:?}");
        let pinned: &'static [&'static str] = Box::leak(live.into_boxed_slice());

        // Reference: single-threaded, unpinned.
        let mut reference = build_complex_app();
        reference.set_schedule_executor(crate::ScheduleExecutor::SingleThreaded);
        for _ in 0..8 {
            reference.update();
        }
        let expected = snapshot_complex(&mut reference);

        // Pinned under DeterministicParallel at 1, 2, 4, and 8 threads.
        for threads in [1usize, 2, 4, 8] {
            let mut app = build_complex_app();
            app.world_mut().schedule_scope(Update, |_world, schedule| {
                pin_deterministic_order(schedule, pinned);
            });
            app.set_schedule_executor(crate::ScheduleExecutor::DeterministicParallel);
            app.world_mut()
                .get_resource_or_insert_with(crate::ScheduleExecutorSetting::default)
                .deterministic_threads = threads;
            for _ in 0..8 {
                app.update();
            }
            assert!(
                conflicting_names(&app).is_empty(),
                "pinned complex schedule still ambiguous: {:?}",
                conflicting_names(&app)
            );
            let setting = app.world().resource::<crate::ScheduleExecutorSetting>();
            assert!(
                setting.deterministic_rejections().is_empty(),
                "schedule was rejected: {:?}",
                setting.deterministic_rejections()
            );
            let update_report = setting
                .deterministic_schedules()
                .into_iter()
                .find(|s| s.schedule == "Update")
                .expect("Update accepted");
            assert_eq!(update_report.status.mode, crate::DetMode::Parallel);
            assert!(
                update_report.status.pool_systems >= 2,
                "disjoint Send systems should stay pool-eligible: {:?}",
                update_report.status
            );
            assert_eq!(
                snapshot_complex(&mut app),
                expected,
                "pinned deterministic_parallel ({threads} threads) diverged from unpinned single_threaded"
            );
        }
    }

    #[test]
    fn optional_feature_systems_pin_in_live_order_while_unknown_systems_stay_ambiguous() {
        let mut app = App::new();
        app.init_resource::<Shared>();
        app.add_systems(Update, (bump_one, bump_two, bump_three));
        let before = system_names(&mut app);
        let core: Vec<&str> = before
            .iter()
            .filter(|name| *name == "bump_one" || *name == "bump_two")
            .map(String::as_str)
            .collect();
        let required: &'static [&str] = if core == ["bump_one", "bump_two"] {
            &["bump_one", "bump_two"]
        } else if core == ["bump_two", "bump_one"] {
            &["bump_two", "bump_one"]
        } else {
            panic!("unexpected order {core:?}");
        };

        // Allowing `bump_three` as an optional-feature system clears all conflicts while keeping
        // the exact live single-threaded order.
        app.world_mut().schedule_scope(Update, |_world, schedule| {
            pin_deterministic_order_with_optional(schedule, required, &["bump_three", "absent_feature_sys"]);
        });
        assert_eq!(system_names(&mut app), before);
        assert!(
            conflicting_names(&app).is_empty(),
            "optional-allowlisted system should be pinned: {:?}",
            conflicting_names(&app)
        );
    }
}
