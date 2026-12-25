// SPDX-License-Identifier: MPL-2.0
//! The one-placement spawn of a new bare copy (ADR-16247) against the component-by-component
//! reference: the same recorded state frames leave the same world, the same events and the same
//! reference bookkeeping on a client that takes it and on one forced onto the reference; and the
//! core bundle equals what the reference inserts one by one, for every transform mode, velocity,
//! steady bit and teleport bit.

use super::*;
use crate::model::NetMode;
use crate::testing::LoopbackHub;
use crate::testing::state_frame_fuzz::{self as sff, FuzzHeat, FuzzHp, FuzzItem, FuzzLink};

fn items(n: u32) -> NetVec<FuzzItem> {
    let mut v = NetVec::default();
    for i in 0..n {
        let _ = v.push(FuzzItem { count: i * 7 + 2 });
    }
    v
}

fn rep(transform: TransformReplication) -> Replicated {
    Replicated {
        transform,
        ..Replicated::default()
    }
}

/// The `STATE` frames a client receives in a fixed session of spawn bursts: copies with and
/// without transforms in every transform mode, with velocities, with one, several or no replicated
/// components, `NetVec`s, references to copies here and to copies that come later, a child,
/// deltas, a despawn and a second burst. Deterministic: a fixed seed, no wall clock.
fn record() -> Vec<Vec<u8>> {
    let mut hub = LoopbackHub::new(NetMode::DedicatedServer, 0x5b_a7c4, sff::setup);
    let client = hub.add_client();
    hub.server
        .world
        .resource_mut::<ServerReplication>()
        .set_wire(PeerId(1), ConnWire::Acked);
    let w = &mut hub.server.world;
    let anchor = w
        .spawn((
            rep(TransformReplication::Movement),
            Transform::from_translation(Vec3::new(1.0, 0.0, 2.0)),
            FuzzHp { hp: 1, armor: 1 },
        ))
        .id();
    hub.run(6);
    let w = &mut hub.server.world;
    let mut burst = Vec::new();
    for i in 0..24u32 {
        let x = i as f32 * 0.75 - 6.0;
        let t = Transform::from_translation(Vec3::new(x, 0.0, 3.0));
        let e = match i % 8 {
            0 => w.spawn((rep(TransformReplication::Movement), t, FuzzHp { hp: 5, armor: 1 })),
            1 => w.spawn((
                rep(TransformReplication::Movement),
                t,
                FuzzHp { hp: 5 + i, armor: 2 },
            )),
            2 => w.spawn((
                rep(TransformReplication::Movement),
                t,
                FuzzHp { hp: 9, armor: 0 },
                FuzzHeat { temp: 30.0 },
                items(3),
            )),
            3 => w.spawn((
                rep(TransformReplication::Movement),
                t,
                NetVelocity(Vec3::new(1.0, 0.0, 0.5)),
                FuzzHeat { temp: 55.0 },
            )),
            4 => w.spawn((
                rep(TransformReplication::Full),
                Transform {
                    scale: Vec3::splat(2.0),
                    ..t
                },
                FuzzHp::default(),
            )),
            5 => w.spawn((rep(TransformReplication::None), t, FuzzHp { hp: 3, armor: 3 })),
            6 => w.spawn((
                rep(TransformReplication::Movement),
                t,
                FuzzLink { target: anchor },
                FuzzHp { hp: 2, armor: 0 },
            )),
            _ => w.spawn((rep(TransformReplication::Movement), t)),
        };
        burst.push(e.id());
    }
    let child = w
        .spawn((
            rep(TransformReplication::Movement),
            Transform::from_translation(Vec3::new(0.0, 1.0, 0.0)),
            FuzzHeat { temp: 10.0 },
            ChildOf(anchor),
        ))
        .id();
    hub.run(3);
    let w = &mut hub.server.world;
    // A reference to a copy that is not on the client yet, and its target in a later burst.
    let late = w
        .spawn((
            rep(TransformReplication::Movement),
            Transform::from_translation(Vec3::new(-2.0, 0.0, -2.0)),
            FuzzHp { hp: 77, armor: 7 },
        ))
        .id();
    for (i, e) in burst.iter().enumerate().take(6) {
        if let Some(mut hp) = w.get_mut::<FuzzHp>(*e) {
            hp.hp += 1;
        }
        if i == 2 {
            w.entity_mut(*e).insert(FuzzLink { target: late });
        }
    }
    if let Some(e) = burst.last() {
        w.entity_mut(*e).despawn();
    }
    let _ = child;
    hub.run(2);
    let w = &mut hub.server.world;
    for i in 0..12u32 {
        let t = Transform::from_translation(Vec3::new(i as f32, 0.0, -5.0));
        match i % 3 {
            0 => w.spawn((rep(TransformReplication::Movement), t, FuzzHp { hp: 4, armor: 4 })),
            1 => w.spawn((rep(TransformReplication::Movement), t, FuzzLink { target: late })),
            _ => w.spawn((
                rep(TransformReplication::Movement),
                t,
                NetVelocity(Vec3::X),
                FuzzHp { hp: i, armor: 0 },
            )),
        };
    }
    hub.run(6);
    hub.client_logs[client]
        .iter()
        .filter(|(_, d)| d.bytes.first() == Some(&crate::runtime::TAG_STATE))
        .map(|(_, d)| d.bytes.clone())
        .collect()
}

fn client_world(slow: bool) -> World {
    let mut world = sff::scratch_world();
    {
        let mut client = world.resource_mut::<ClientReplication>();
        client.state.entity_cap = None;
        client.slow_spawns = slow;
    }
    world
}

/// Everything about a client world either spawn path may touch, in a fixed order. Components are
/// listed by type (component ids follow each world's registration order, which the paths change).
fn snapshot(world: &World) -> Vec<String> {
    let mut out = Vec::new();
    let ids: Vec<(NetId, Entity)> = world.resource::<NetEntities>().iter().collect();
    for (id, e) in ids {
        let mut comps: Vec<String> = world
            .inspect_entity(e)
            .map(|infos| infos.map(|(_, c)| format!("{:?}", c.type_id())).collect())
            .unwrap_or_default();
        comps.sort();
        out.push(format!(
            "{id:?} {e:?} {comps:?} {:?} {:?} {:?} {:?} {:?} {:?} {:?} {:?} {:?} {:?} {:?} {:?}",
            world.get::<NetId>(e),
            world.get::<NetRole>(e),
            world.get::<NetTransformMode>(e).map(|m| m.0),
            world.get::<Transform>(e),
            world.get::<NetVelocity>(e),
            world.get::<NetSteady>(e),
            world.get::<NetTeleported>(e).is_some(),
            world.get::<FuzzHp>(e),
            world.get::<FuzzHeat>(e),
            world.get::<FuzzLink>(e),
            world.get::<NetVec<FuzzItem>>(e),
            world.get::<ChildOf>(e).map(|c| c.parent()),
        ));
    }
    out.push(format!("{:?}", world.resource::<NetEvents>()));
    out.push(format!("{:?}", world.get_resource::<NetChangedEvents<FuzzHp>>()));
    out.push(format!(
        "{:?}",
        world.get_resource::<NetChangedEvents<FuzzHeat>>()
    ));
    out.push(format!(
        "{:?}",
        world.get_resource::<NetChangedEvents<FuzzLink>>()
    ));
    out.push(format!(
        "{:?}",
        world.get_resource::<NetChangedEvents<NetVec<FuzzItem>>>()
    ));
    let client = world.resource::<ClientReplication>();
    let sorted = |v: Vec<String>| {
        let mut v = v;
        v.sort();
        v
    };
    out.push(format!(
        "resync {:?} pending {:?} parents {:?} resolved {:?} counters {:?}",
        client.resync, client.pending_refs, client.pending_parents, client.resolved_now, client.counters
    ));
    out.push(format!(
        "keys {:?}",
        sorted(client.pending_keys.iter().map(|k| format!("{k:?}")).collect())
    ));
    out.push(format!(
        "refs_of {:?}",
        sorted(client.refs_of.iter().map(|k| format!("{k:?}")).collect())
    ));
    out.push(format!(
        "referrers {:?}",
        sorted(client.referrers.iter().map(|k| format!("{k:?}")).collect())
    ));
    out
}

/// The recorded session applied frame by frame to a client that takes the one-placement spawn and
/// to one forced onto the component-by-component reference: after every frame both worlds hold
/// the same copies (entity ids included: the copy's entity is allocated in the same order),
/// components and values, the same events and the same reference bookkeeping.
#[test]
fn one_placement_spawn_matches_the_component_by_component_reference() {
    let frames = record();
    assert!(
        frames.len() > 10,
        "the session sends state frames: {}",
        frames.len()
    );
    let mut fast = client_world(false);
    let mut slow = client_world(true);
    for (i, f) in frames.iter().enumerate() {
        let a = sff::apply(&mut fast, f);
        let b = sff::apply(&mut slow, f);
        assert_eq!(a.is_ok(), b.is_ok(), "frame {i}: {a:?} vs {b:?}");
        let (sa, sb) = (snapshot(&fast), snapshot(&slow));
        for (x, y) in sa.iter().zip(&sb) {
            assert_eq!(x, y, "frame {i}");
        }
        assert_eq!(sa.len(), sb.len(), "frame {i}");
    }
    let took = fast.resource::<ClientReplication>().one_placement_spawns;
    assert!(took >= 30, "most copies took the one-placement spawn: {took}");
    assert_eq!(slow.resource::<ClientReplication>().one_placement_spawns, 0);
    let batched = fast.resource::<ClientReplication>().fresh_batched;
    assert!(
        batched >= 2 && batched <= took,
        "a run of matching copies was placed together: {batched} of {took}"
    );
    assert_eq!(slow.resource::<ClientReplication>().fresh_batched, 0);
    let copies = fast.resource::<NetEntities>().iter().count();
    assert!(copies >= 35, "the bursts arrived: {copies}");
    assert!(
        fast.get_resource::<NetChangedEvents<FuzzHp>>()
            .is_some_and(|e| !e.items.is_empty()),
        "spawn notices were emitted"
    );
}

/// The recorded session applied frame by frame to a client that shares the frame's spawn lists
/// (ADR-16267) and to one where every spawn record decodes its own entries: after every frame both
/// worlds are the same. The session repeats small values (shared) and carries references to
/// copies here and to copies that come later (never shared, as their decode reads the entity map).
#[test]
fn shared_spawn_lists_match_decoding_every_record() {
    let frames = record();
    let mut shared = client_world(false);
    let mut own = client_world(false);
    own.resource_mut::<ClientReplication>().no_spawn_lists = true;
    for (i, f) in frames.iter().enumerate() {
        let a = sff::apply(&mut shared, f);
        let b = sff::apply(&mut own, f);
        assert_eq!(a.is_ok(), b.is_ok(), "frame {i}: {a:?} vs {b:?}");
        let (sa, sb) = (snapshot(&shared), snapshot(&own));
        for (x, y) in sa.iter().zip(&sb) {
            assert_eq!(x, y, "frame {i}");
        }
        assert_eq!(sa.len(), sb.len(), "frame {i}");
        assert_eq!(
            shared.resource::<ClientReplication>().state.spawn_lists_held(),
            0,
            "frame {i}: the lists last one frame"
        );
    }
    let took = shared.resource::<ClientReplication>().shared_spawn_lists;
    assert!(took >= 5, "repeated spawn entries shared a list: {took}");
    assert_eq!(own.resource::<ClientReplication>().shared_spawn_lists, 0);
}

/// With interpolation installed every copy takes the reference path (the copy is an interpolated
/// proxy), so nothing changes there.
#[test]
fn interpolated_clients_keep_the_component_by_component_spawn() {
    let frames = record();
    let mut world = client_world(false);
    crate::interp::install_interpolation(&mut world, 60.0, 1.0);
    for f in &frames {
        let _ = sff::apply(&mut world, f);
    }
    assert_eq!(world.resource::<ClientReplication>().one_placement_spawns, 0);
    assert_eq!(world.resource::<ClientReplication>().fresh_batched, 0);
    assert!(world.resource::<NetEntities>().iter().count() >= 35);
}

/// The core bundle against `spawn_bare_copy`, `write_transform` and `set_steady` one by one, for
/// every transform mode, velocity (none, zero, moving, not finite), steady bit and teleport bit.
#[test]
fn copy_core_matches_the_one_by_one_inserts() {
    let modes = [
        TransformReplication::None,
        TransformReplication::PositionOnly,
        TransformReplication::Movement,
        TransformReplication::Full,
    ];
    let velocities = [
        None,
        Some(Vec3::ZERO),
        Some(Vec3::new(2.0, -1.0, 0.5)),
        Some(Vec3::NAN),
    ];
    let mut cases = 0;
    for mode in modes {
        for velocity in velocities {
            for steady in [false, true] {
                for teleport in [false, true] {
                    for has_transform in [false, true] {
                        let t = NetTransform {
                            translation: Vec3::new(3.0, 4.0, -5.0),
                            rotation: Quat::from_rotation_y(0.7),
                            scale: Vec3::new(1.5, 2.0, 0.5),
                            velocity,
                        };
                        let tick = NetTick(41);
                        let id = NetId(9);
                        let transform = has_transform.then_some((t, teleport));
                        let mut slow = client_world(true);
                        let e1 = spawn_bare_copy(&mut slow, id, false, false, mode);
                        if let Some((t, teleport)) = transform {
                            write_transform(&mut slow, e1, mode, &t, teleport);
                            set_steady(&mut slow, e1, tick, &t, steady);
                        }
                        let mut fast = client_world(false);
                        let e2 = fast.entity_allocator().alloc();
                        assert!(spawn_core(
                            &mut fast,
                            e2,
                            CopyCore::new(id, mode, tick, transform, steady),
                            ()
                        ));
                        let case = format!(
                            "{mode:?} {velocity:?} steady {steady} teleport {teleport} {has_transform}"
                        );
                        assert_eq!(e1, e2, "{case}");
                        let show = |w: &World, e: Entity| {
                            let mut comps: Vec<String> = w
                                .inspect_entity(e)
                                .map(|infos| infos.map(|(_, c)| format!("{:?}", c.type_id())).collect())
                                .unwrap_or_default();
                            comps.sort();
                            format!(
                                "{comps:?} {:?} {:?} {:?} {:?} {:?} {:?} {:?} {:?}",
                                w.get::<NetId>(e),
                                w.get::<NetRole>(e),
                                w.get::<NetTransformMode>(e).map(|m| m.0),
                                w.get::<Transform>(e),
                                w.get::<NetVelocity>(e).map(|v| format!("{:?}", v.0)),
                                w.get::<NetSteady>(e).map(|s| format!("{s:?}")),
                                w.get::<NetTeleported>(e).is_some(),
                                w.resource::<NetEvents>().teleported,
                            )
                        };
                        assert_eq!(show(&fast, e2), show(&slow, e1), "{case}");
                        cases += 1;
                    }
                }
            }
        }
    }
    assert_eq!(cases, 4 * 4 * 2 * 2 * 2);
}
