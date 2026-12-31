// SPDX-License-Identifier: MPL-2.0
//! The batched despawn of copies against the notice-by-notice reference: for every order of a
//! frame's notices over copies with children, references, waiting lists and interpolated proxies,
//! both leave the same world and the same bookkeeping.

use super::*;
use crate::bits::{BitReader, BitWriter, DecodeError};
use crate::codec::{CodecContext, ReplicateCodec};
use crate::interp::{NetPendingDespawn, install_interpolation};
use crate::model::NetMode;

/// The notice-by-notice despawn the batched one replaces, kept as the reference.
fn despawn_one_by_one(world: &mut World, gone: &[(NetId, bool)], tick: NetTick, travel: bool) {
    let comp_count = world
        .get_resource::<ReplicationRegistry>()
        .map_or(0, |r| r.components().len() as u16);
    for (id, scope) in gone {
        let kept_bind = {
            let mut client = world.resource_mut::<ClientReplication>();
            if client.state.active() {
                if !client.state.forget(*id, tick) {
                    continue;
                }
            } else if !travel && !*scope {
                client.state.clear_travel_tombstone(*id);
            }
            if !*scope {
                client.streamed_copies.remove(id);
            }
            let kept = client.take_level_bind(*id);
            if kept.is_some() {
                client.counters.level_entity_buffer_cleared += 1;
            }
            kept
        };
        if let Some((level, guid)) = kept_bind {
            if !*scope {
                remember_removed_streamed(world, level, guid);
            }
            continue;
        }
        let Some(e) = world.resource::<NetEntities>().entity(*id) else {
            continue;
        };
        if *scope {
            if let Ok(mut ent) = world.get_entity_mut(e) {
                ent.insert(NetOutOfScope);
            }
            continue;
        }
        if world.get_entity(e).is_err() {
            world.resource_mut::<NetEntities>().remove(*id);
            continue;
        }
        world
            .resource_mut::<NetEvents>()
            .despawning
            .push(NetDespawning { entity: e });
        world.resource_mut::<NetEntities>().remove(*id);
        let kids: Vec<Entity> = if !travel && crate::interp::would_defer_despawn(world, e, tick) {
            Vec::new()
        } else {
            world
                .get::<Children>(e)
                .map(|c| c.iter().filter(|k| world.get::<NetId>(*k).is_some()).collect())
                .unwrap_or_default()
        };
        for k in kids {
            if let Ok(mut ent) = world.get_entity_mut(k) {
                ent.remove::<ChildOf>();
            }
            world
                .resource_mut::<ClientReplication>()
                .pending_parents
                .push((k, *id));
        }
        let referrers = world
            .resource_mut::<ClientReplication>()
            .referrers
            .remove(id)
            .unwrap_or_default();
        let ids: Vec<NetId> = referrers
            .iter()
            .filter(|(r, _)| *r != e)
            .filter_map(|(r, _)| world.get::<NetId>(*r).copied())
            .collect();
        {
            let mut client = world.resource_mut::<ClientReplication>();
            let client = &mut *client;
            client.resync.extend(ids);
            if !client.pending_refs.is_empty() {
                client.pending_refs.retain(|p| p.entity != e);
                client.pending_keys.retain(|(k, _), _| *k != e);
            }
            if !client.pending_parents.is_empty() {
                client.pending_parents.retain(|(child, _)| *child != e);
            }
            let probes = if client.refs_of.is_empty() { 0 } else { comp_count };
            for ci in 0..probes {
                let key = (e, ci);
                for target in client.refs_of.remove(&key).unwrap_or_default() {
                    if let Some(list) = client.referrers.get_mut(&target) {
                        list.retain(|r| *r != key);
                        if list.is_empty() {
                            client.referrers.remove(&target);
                        }
                    }
                }
            }
        }
        if world.get_entity(e).is_ok() && (travel || !crate::interp::defer_despawn(world, e, tick)) {
            let _ = world.despawn(e);
        }
    }
}

#[derive(Component, Clone, Debug, PartialEq, Default)]
struct Hp(u32);

impl ReplicateCodec for Hp {
    fn encode(&self, w: &mut BitWriter, cx: &CodecContext) {
        self.0.encode(w, cx);
    }

    fn decode(r: &mut BitReader, cx: &CodecContext) -> Result<Self, DecodeError> {
        Ok(Hp(u32::decode(r, cx)?))
    }
}

/// Copies by name: `p1` (despawns now) with replicated children `c1` (now) and `c2` (an
/// interpolated proxy, waits) and an unreplicated mesh child; `p2` (waits) with replicated child
/// `c3`; `t1` referred to by `r1` and `r2`; `r1` also waits for an unknown id and is referred to
/// by `r2`. Ids are the names' positions plus one.
const NAMES: [&str; 9] = ["p1", "c1", "c2", "p2", "c3", "t1", "r1", "r2", "x"];

fn id_of(name: &str) -> NetId {
    let i = NAMES.iter().position(|n| *n == name).unwrap_or(NAMES.len());
    NetId(i as u32 + 1)
}

/// A client world holding the copies of [`NAMES`] and their bookkeeping.
fn scene(interp: bool) -> World {
    let mut world = World::new();
    world.insert_resource(NetMode::Client);
    crate::runtime::ensure_resources(&mut world);
    register_replicated::<Hp>(&mut world, ReplicateOptions::default());
    if interp {
        install_interpolation(&mut world, 60.0, 1.0);
    }
    let mut by_name = Vec::new();
    for (i, name) in NAMES.iter().enumerate() {
        let id = id_of(name);
        let mut ent = world.spawn((id, Hp(i as u32)));
        // Only `c2` and `p2` are interpolated proxies; the rest are owned here and despawn now.
        if !matches!(*name, "c2" | "p2") {
            ent.insert(NetOwnedLocally);
        }
        let e = ent.id();
        by_name.push(e);
        world.resource_mut::<NetEntities>().insert(id, e);
    }
    let e = |n: &str| by_name[NAMES.iter().position(|x| *x == n).unwrap_or(0)];
    for (kid, parent) in [("c1", "p1"), ("c2", "p1"), ("c3", "p2")] {
        world.entity_mut(e(kid)).insert(ChildOf(e(parent)));
    }
    world.spawn((Hp(99), ChildOf(e("p1"))));
    let mut client = world.resource_mut::<ClientReplication>();
    let client = &mut *client;
    for (from, to) in [("r1", "t1"), ("r2", "t1"), ("r2", "r1")] {
        client.referrers.entry(id_of(to)).or_default().push((e(from), 0));
        client.refs_of.entry((e(from), 0)).or_default().push(id_of(to));
    }
    for who in ["r1", "c1"] {
        client.pending_refs.push_back(PendingRef {
            entity: e(who),
            component: 0,
            waiting_for: NetId(500),
            since: NetTick(1),
        });
        client.pending_keys.insert((e(who), 0), 1);
    }
    client.pending_parents.push((e("c1"), NetId(600)));
    client.pending_parents.push((e("x"), NetId(601)));
    world
}

/// Everything a despawn may change, in a comparable form.
fn outcome(world: &mut World) -> String {
    let mut alive: Vec<String> = Vec::new();
    let mut q = world.query::<(Entity, &Hp, Option<&ChildOf>, Option<&NetPendingDespawn>)>();
    for (e, hp, parent, pending) in q.iter(world) {
        alive.push(format!(
            "{e:?} hp{} parent {:?} pending {}",
            hp.0,
            parent.map(|p| p.0),
            pending.is_some()
        ));
    }
    alive.sort();
    let map: Vec<(NetId, Entity)> = world.resource::<NetEntities>().iter().collect();
    let events: Vec<Entity> = world
        .resource::<NetEvents>()
        .despawning
        .iter()
        .map(|d| d.entity)
        .collect();
    let client = world.resource::<ClientReplication>();
    let mut keys: Vec<_> = client.pending_keys.iter().map(|(k, v)| (*k, *v)).collect();
    keys.sort();
    let mut referrers: Vec<_> = client.referrers.iter().map(|(k, v)| (*k, v.clone())).collect();
    referrers.sort();
    let mut refs_of: Vec<_> = client.refs_of.iter().map(|(k, v)| (*k, v.clone())).collect();
    refs_of.sort();
    let refs: Vec<Entity> = client.pending_refs.iter().map(|p| p.entity).collect();
    format!(
        "alive {alive:?}\nmap {map:?}\nevents {events:?}\nparents {:?}\nrefs {refs:?}\nkeys {keys:?}\n\
         referrers {referrers:?}\nrefs_of {refs_of:?}\nresync {:?}",
        client.pending_parents, client.resync
    )
}

/// Every order of `items`.
fn permutations(items: &[(NetId, bool)]) -> Vec<Vec<(NetId, bool)>> {
    if items.len() <= 1 {
        return vec![items.to_vec()];
    }
    let mut out = Vec::new();
    for i in 0..items.len() {
        let mut rest = items.to_vec();
        let first = rest.remove(i);
        for mut tail in permutations(&rest) {
            tail.insert(0, first);
            out.push(tail);
        }
    }
    out
}

fn check(notices: &[(NetId, bool)], interp: bool, travel: bool) -> bool {
    let tick = if travel { NetTick(u32::MAX) } else { NetTick(10) };
    let mut a = scene(interp);
    let mut b = scene(interp);
    despawn_one_by_one(&mut a, notices, tick, travel);
    despawn_copies(&mut b, notices, tick, travel);
    let (oa, ob) = (outcome(&mut a), outcome(&mut b));
    assert_eq!(oa, ob, "notices {notices:?} interp {interp} travel {travel}");
    a.query::<&NetPendingDespawn>().iter(&a).next().is_some()
}

/// Every order of a frame that despawns parents, children, referrers and their targets together
/// leaves what despawning them one notice at a time leaves.
#[test]
fn a_batched_despawn_matches_one_notice_at_a_time_in_every_order() {
    let base: Vec<(NetId, bool)> = ["p1", "c1", "c2", "t1", "r1", "r2"]
        .iter()
        .map(|n| (id_of(n), false))
        .collect();
    let mut deferred = false;
    for order in permutations(&base) {
        for interp in [false, true] {
            deferred |= check(&order, interp, false);
        }
        check(&order, true, true);
    }
    assert!(deferred, "the scene has a proxy that waits for its despawn tick");
}

/// Waiting proxies, out-of-scope notices, repeated and unknown ids in one frame.
#[test]
fn a_batched_despawn_matches_with_waits_scopes_and_repeats() {
    let n = |name: &str, scope: bool| (id_of(name), scope);
    let frames: Vec<Vec<(NetId, bool)>> = vec![
        vec![n("p2", false), n("c3", false)],
        vec![n("c3", false), n("p2", false)],
        vec![n("c2", false), n("p1", false), n("c2", false)],
        vec![n("p1", false), n("p1", false), n("c1", false)],
        vec![n("x", true), n("x", false), n("r1", true), n("t1", false)],
        vec![n("x", false), n("x", true), (NetId(9999), false), n("c1", false)],
        vec![
            n("r2", false),
            n("p2", false),
            n("r1", false),
            n("c3", false),
            n("t1", false),
        ],
    ];
    for frame in &frames {
        for interp in [false, true] {
            for travel in [false, true] {
                check(frame, interp, travel);
            }
        }
    }
    // The waiting lists of copies that were not in the frame stay as they were.
    let mut w = scene(false);
    despawn_copies(&mut w, &[n("p1", false)], NetTick(10), false);
    let c1 = w.resource::<NetEntities>().entity(id_of("c1"));
    let client = w.resource::<ClientReplication>();
    assert!(
        client
            .pending_parents
            .iter()
            .any(|(k, p)| Some(*k) == c1 && *p == id_of("p1")),
        "the detached child waits for its parent"
    );
}
