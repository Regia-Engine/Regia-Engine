// SPDX-License-Identifier: MPL-2.0
//! Cross-index checks of the restore boundary: a snapshot whose bodies, contacts, joints, islands and
//! solver sets disagree is refused, and every accepted snapshot steps, wakes and loses bodies
//! without a panic.

use std::panic::{AssertUnwindSafe, catch_unwind};

use super::*;
use crate::ShapeDef;
use crate::joint::WeldJointDef;

const DT: f32 = 1.0 / 60.0;

/// Seeded edits of the mixed world, about one to three index changes each.
const LINK_MUTATIONS: u64 = 20_000;

fn sphere(world: &mut World, body_type: BodyType, p: Vec3) -> BodyId {
    let shape = ShapeDef::new(Shape::sphere(Vec3::ZERO, 0.5));
    world
        .create_body(&BodyDef::new(body_type, p, shape))
        .expect("valid test fixture")
}

/// A sleeping touching pair, a sleeping lone sphere beside it whose contact does not touch, a
/// sleeping welded pair, then an awake touching trio, an awake welded pair and an awake sphere
/// near the trio without touching it. No gravity, so every group keeps its place.
fn mixed_world() -> World {
    let mut world = World::new(WorldDef {
        gravity: Vec3::ZERO,
        ..WorldDef::default()
    });
    let weld = |world: &mut World, x: f32| {
        let a = sphere(world, BodyType::Dynamic, Vec3::new(x, 0.0, 0.0));
        let b = sphere(world, BodyType::Dynamic, Vec3::new(x + 1.5, 0.0, 0.0));
        world
            .create_weld_joint(a, b, &WeldJointDef::default())
            .expect("valid test fixture");
    };
    for x in [0.0, 0.999, 2.03] {
        sphere(&mut world, BodyType::Dynamic, Vec3::new(x, 0.0, 0.0));
    }
    sphere(&mut world, BodyType::Static, Vec3::new(0.0, -0.999, 0.0));
    weld(&mut world, 10.0);
    for _ in 0..120 {
        world.step(DT);
    }
    assert_eq!(world.awake_body_count(), 0, "the first groups sleep");
    for x in [20.0, 20.999, 21.998, 23.03] {
        sphere(&mut world, BodyType::Dynamic, Vec3::new(x, 0.0, 0.0));
    }
    weld(&mut world, 30.0);
    for _ in 0..3 {
        world.step(DT);
    }
    world
}

fn reload(world: &World) -> Result<World, DetStateError> {
    let bytes = state::to_bytes(world)?;
    state::from_bytes(&bytes, DetReadLimits::DEFAULT)
}

/// Step at rest, pull every body apart so each contact ends, sleep, wake, then destroy every joint
/// and body.
fn exercise(mut world: World) {
    world.step(DT);
    for i in 0..world.bodies.len() {
        let id = BodyId::from_raw(i as i32);
        world.wake_body(id);
        world.step(DT);
        world.set_linear_velocity(id, Vec3::new(0.0, if i % 2 == 0 { 9.0 } else { -9.0 }, 0.0));
    }
    for _ in 0..20 {
        world.step(DT);
    }
    for i in 0..world.bodies.len() {
        world.set_linear_velocity(BodyId::from_raw(i as i32), Vec3::ZERO);
    }
    for _ in 0..45 {
        world.step(DT);
    }
    world.validate().expect("an accepted world stays consistent");
    for i in 0..world.joints.joints.len() {
        let _ = world.destroy_joint(crate::joint::JointId(i as i32));
    }
    for i in 0..world.bodies.len() {
        world.destroy_body(BodyId::from_raw(i as i32));
        world.step(DT);
    }
}

struct Rng(u64);

impl Rng {
    fn below(&mut self, n: usize) -> usize {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        ((z ^ (z >> 31)) % n.max(1) as u64) as usize
    }
}

/// Every saved cross-index of the world, grouped by field.
fn index_fields(world: &mut World) -> Vec<Vec<&mut i32>> {
    let mut f: Vec<Vec<&mut i32>> = (0..32).map(|_| Vec::new()).collect();
    for b in &mut world.bodies {
        f[0].push(&mut b.set_index);
        f[1].push(&mut b.local_index);
        f[2].push(&mut b.island_id);
        f[3].push(&mut b.island_index);
        f[4].push(&mut b.head_contact_key);
        f[5].push(&mut b.contact_count);
    }
    for c in &mut world.contacts {
        f[6].push(&mut c.set_index);
        f[7].push(&mut c.color_index);
        f[8].push(&mut c.local_index);
        f[9].push(&mut c.island_id);
        f[10].push(&mut c.island_index);
        for e in &mut c.edges {
            f[11].push(&mut e.body_id);
            f[12].push(&mut e.prev_key);
            f[13].push(&mut e.next_key);
        }
    }
    for i in &mut world.islands {
        f[14].push(&mut i.set_index);
        f[15].push(&mut i.local_index);
        f[16].push(&mut i.constraint_remove_count);
        f[17].extend(&mut i.bodies);
        for l in &mut i.contacts {
            f[18].push(&mut l.contact_id);
            f[19].push(&mut l.body_a);
            f[19].push(&mut l.body_b);
        }
        for l in &mut i.joints {
            f[20].push(&mut l.joint_id);
            f[21].push(&mut l.body_a);
            f[21].push(&mut l.body_b);
        }
    }
    for s in &mut world.sets {
        f[22].extend(&mut s.bodies);
        f[23].extend(&mut s.contacts);
        f[24].extend(&mut s.joints);
        f[25].extend(&mut s.islands);
    }
    for c in &mut world.graph.colors {
        f[26].extend(&mut c.contacts);
    }
    for (island, local) in &mut world.joint_islands {
        f[27].push(island);
        f[28].push(local);
    }
    for j in world.joints.joints.iter_mut().flatten() {
        f[29].push(&mut j.color);
        f[30].push(&mut j.body_a);
        f[30].push(&mut j.body_b);
    }
    f[31].push(&mut world.split_island_id);
    f.retain(|v| !v.is_empty());
    f
}

fn live(world: &World, rng: &mut Rng) -> i32 {
    let ids: Vec<i32> = (0..world.contacts.len() as i32)
        .filter(|&i| world.contacts[i as usize].alive)
        .collect();
    ids[rng.below(ids.len())]
}

/// Take contact `id` out of its island list, leaving its own island fields as they were.
fn drop_island_link(world: &mut World, id: i32) {
    let (island, index) = {
        let c = &world.contacts[id as usize];
        (c.island_id, c.island_index)
    };
    if island == NULL {
        return;
    }
    let list = &mut world.islands[island as usize].contacts;
    list.swap_remove(index as usize);
    if let Some(moved) = list.get(index as usize) {
        world.contacts[moved.contact_id as usize].island_index = index;
    }
}

/// Move contact `id` out of its color or set into set `set`, keeping both lists consistent.
fn move_contact(world: &mut World, id: i32, set: i32) {
    let (from, color, local) = {
        let c = &world.contacts[id as usize];
        (c.set_index, c.color_index, c.local_index)
    };
    if color != NULL {
        world.remove_contact_from_graph(id);
    } else {
        world.remove_contact_from_set(from, local);
    }
    world.push_contact_to_set(set, id);
}

/// One edit: a raw index overwrite or swap, or a relocation that keeps the edited lists and their
/// back-links consistent and so passes any check of one list alone.
fn mutate(world: &mut World, rng: &mut Rng) -> String {
    match rng.below(9) {
        0 => {
            let value = rng.below(14) as i32 - 1;
            let mut fields = index_fields(world);
            let f = rng.below(fields.len());
            let i = rng.below(fields[f].len());
            *fields[f][i] = value;
            format!("field {f}[{i}] = {value}")
        }
        1 => {
            let mut fields = index_fields(world);
            let f = rng.below(fields.len());
            let (i, j) = (rng.below(fields[f].len()), rng.below(fields[f].len()));
            let (a, b) = (*fields[f][i], *fields[f][j]);
            *fields[f][i] = b;
            *fields[f][j] = a;
            format!("swap field {f}[{i}] [{j}]")
        }
        2 => {
            let id = live(world, rng);
            let sets: Vec<i32> = (1..world.sets.len() as i32)
                .filter(|&s| world.sets[s as usize].alive)
                .collect();
            let set = sets[rng.below(sets.len())];
            move_contact(world, id, set);
            format!("contact {id} to set {set}")
        }
        3 => {
            let id = live(world, rng);
            let islands: Vec<i32> = (0..world.islands.len() as i32)
                .filter(|&i| world.islands[i as usize].alive)
                .collect();
            let island = islands[rng.below(islands.len())];
            drop_island_link(world, id);
            world.add_contact_to_island(island, id);
            format!("contact {id} to island {island}")
        }
        4 => {
            let id = live(world, rng);
            let c = &mut world.contacts[id as usize];
            c.touching = !c.touching;
            c.sim.flags ^= SIM_TOUCHING;
            if !c.touching {
                c.sim.resize_manifolds(0);
                drop_island_link(world, id);
                let c = &mut world.contacts[id as usize];
                c.island_id = NULL;
                c.island_index = NULL;
            }
            format!("contact {id} touch toggled")
        }
        5 => {
            let (id, other) = (live(world, rng), live(world, rng));
            if id != other {
                drop_island_link(world, id);
                let (island, index) = {
                    let o = &world.contacts[other as usize];
                    (o.island_id, o.island_index)
                };
                let c = &mut world.contacts[id as usize];
                c.island_id = island;
                c.island_index = index;
            }
            format!("contact {id} claims the island place of {other}")
        }
        6 => {
            let set = AWAKE_SET + rng.below(world.sets.len() - AWAKE_SET as usize) as i32;
            if world.sets[set as usize].alive {
                world.create_island(set);
            }
            format!("empty island in set {set}")
        }
        7 => {
            world.alloc_sleeping_set();
            "empty sleeping set".to_string()
        }
        _ => {
            let b = rng.below(world.bodies.len());
            let island = world.bodies[b].island_id;
            let to = rng.below(world.islands.len()) as i32;
            if island != NULL && world.islands[to as usize].alive && to != island {
                let index = world.bodies[b].island_index as usize;
                let list = &mut world.islands[island as usize].bodies;
                list.swap_remove(index);
                if let Some(&moved) = list.get(index) {
                    world.bodies[moved as usize].island_index = index as i32;
                }
                world.bodies[b].island_id = to;
                world.bodies[b].island_index = world.islands[to as usize].bodies.len() as i32;
                world.islands[to as usize].bodies.push(b as i32);
            }
            format!("body {b} to island {to}")
        }
    }
}

#[test]
fn accepted_cross_link_mutations_never_panic() {
    let base = mixed_world();
    exercise(reload(&base).expect("valid world restores"));
    let mut accepted = 0;
    let mut failures = std::collections::BTreeMap::<String, (usize, String)>::new();
    for seed in 0..LINK_MUTATIONS {
        let mut rng = Rng(seed);
        let mut world = base.clone();
        let mut edits = Vec::new();
        let edit = catch_unwind(AssertUnwindSafe(|| {
            for _ in 0..=rng.below(3) {
                edits.push(mutate(&mut world, &mut rng));
            }
        }));
        // An edit on top of an earlier broken edit may itself be impossible.
        if edit.is_err() {
            continue;
        }
        let run = catch_unwind(AssertUnwindSafe(|| {
            if let Ok(world) = reload(&world) {
                accepted += 1;
                exercise(world);
            }
        }));
        if let Err(e) = run {
            let msg = e
                .downcast_ref::<String>()
                .cloned()
                .or_else(|| e.downcast_ref::<&str>().map(|s| (*s).to_string()))
                .unwrap_or_default();
            let entry = failures
                .entry(msg)
                .or_insert((0, format!("seed {seed}: {edits:?}")));
            entry.0 += 1;
        }
    }
    assert!(accepted > 0, "no edited world restored");
    assert!(failures.is_empty(), "{failures:#?}");
}

/// The first live contact with the given touching state whose bodies are asleep or awake as asked.
fn contact_where(world: &World, touching: bool, asleep: bool) -> i32 {
    world
        .contacts
        .iter()
        .position(|c| {
            c.alive
                && c.touching == touching
                && (world.bodies[c.body_a() as usize].set_index >= FIRST_SLEEPING_SET) == asleep
        })
        .expect("the mixed world has every kind of contact") as i32
}

fn assert_refused(world: &World, needle: &str) {
    match reload(world) {
        Ok(_) => panic!("accepted a world that should fail with: {needle}"),
        Err(e) => {
            assert_eq!(e.code(), "bad_value");
            assert!(e.to_string().contains(needle), "{e}");
        }
    }
}

/// The smallest edit that made one step of a restored world unlink a contact from island `NULL`: the
/// narrow phase's touch flag set on a contact that touches nothing and so has no island. The step
/// sees the touch end and unlinks it, so the flag has to agree with `touching` on restore.
#[test]
fn touch_flag_on_a_contact_without_an_island_is_refused() {
    let mut world = World::new(WorldDef::default());
    let mut add = |body_type, p, shape, velocity| {
        let mut def = BodyDef::new(body_type, p, ShapeDef::new(shape));
        def.linear_velocity = velocity;
        world.create_body(&def).expect("valid test fixture");
    };
    let plane = Shape::half_space(Vec3::Y, 0.0);
    add(BodyType::Static, Vec3::ZERO, plane, Vec3::ZERO);
    for y in [0.5, 1.5] {
        let cube = Shape::cuboid(0.5, 0.5, 0.5);
        add(BodyType::Dynamic, Vec3::new(0.0, y, 0.0), cube, Vec3::ZERO);
    }
    let ball = Shape::sphere(Vec3::ZERO, 0.4);
    let rolling = Vec3::new(1.5, 0.0, 0.0);
    add(BodyType::Dynamic, Vec3::new(-1.2, 0.4, 0.0), ball, rolling);
    for _ in 0..10 {
        world.step(DT);
    }
    let apart: Vec<usize> = (0..world.contacts.len())
        .filter(|&i| world.contacts[i].alive && !world.contacts[i].touching)
        .collect();
    assert_eq!(apart.len(), 2, "the ball is near both cubes and touches neither");
    for id in apart {
        let mut edited = world.clone();
        let flags = &mut edited.contacts[id].sim.flags;
        *flags = (*flags & 0xFFFF) | SIM_TOUCHING;
        assert_refused(&edited, "disagree with touching false");
    }
}

/// Waking a sleeping set puts every contact of its list in the constraint graph, where only touching
/// contacts belong.
#[test]
fn non_touching_contact_in_a_sleeping_set_is_refused() {
    let mut world = mixed_world();
    let id = contact_where(&world, false, true);
    let set = world.bodies[world.contacts[id as usize].body_a() as usize].set_index;
    move_contact(&mut world, id, set);
    assert_refused(&world, "non-touching contact");
}

#[test]
fn non_touching_contact_away_from_its_awake_bodies_is_refused() {
    let mut world = mixed_world();
    let id = contact_where(&world, false, false);
    move_contact(&mut world, id, DISABLED_SET);
    assert_refused(&world, "non-touching contact");
    let mut world = mixed_world();
    let id = contact_where(&world, false, true);
    move_contact(&mut world, id, AWAKE_SET);
    assert_refused(&world, "non-touching contact");
}

#[test]
fn touching_contact_outside_its_island_set_is_refused() {
    for (asleep, set) in [(true, DISABLED_SET), (false, FIRST_SLEEPING_SET)] {
        let mut world = mixed_world();
        assert!(world.sets[FIRST_SLEEPING_SET as usize].alive);
        let id = contact_where(&world, true, asleep);
        move_contact(&mut world, id, set);
        assert_refused(&world, "differs from its island's set");
    }
}

#[test]
fn two_contacts_at_one_island_place_are_refused() {
    let mut world = mixed_world();
    let id = contact_where(&world, true, false);
    let (island, index) = {
        let c = &world.contacts[id as usize];
        (c.island_id, c.island_index)
    };
    let other = world.islands[island as usize]
        .contacts
        .iter()
        .map(|l| l.contact_id)
        .find(|&c| c != id)
        .expect("the awake trio has two touching contacts");
    drop_island_link(&mut world, id);
    let place = world.contacts[other as usize].island_index;
    world.contacts[id as usize].island_index = place;
    assert!(index >= 0);
    assert_refused(&world, "names another contact of island");
}

#[test]
fn contact_in_another_island_than_its_bodies_is_refused() {
    let mut world = mixed_world();
    let id = contact_where(&world, true, false);
    let own = world.contacts[id as usize].island_id;
    let other = world.sets[AWAKE_SET as usize]
        .islands
        .iter()
        .copied()
        .find(|&i| i != own)
        .expect("two awake islands");
    drop_island_link(&mut world, id);
    world.add_contact_to_island(other, id);
    assert_refused(&world, "is not its bodies' island");
}

#[test]
fn live_islands_and_sleeping_sets_without_bodies_are_refused() {
    let mut world = mixed_world();
    world.create_island(AWAKE_SET);
    assert_refused(&world, "live without bodies");
    let mut world = mixed_world();
    world.alloc_sleeping_set();
    assert_refused(&world, "sleeps without bodies");
}

#[test]
fn joints_left_in_a_dead_island_or_set_are_refused() {
    let mut world = mixed_world();
    // Free one island and one sleeping set by waking and destroying the sleeping welded pair.
    let sleeping = world.joints.joints[0].as_ref().expect("the first weld").body_a;
    let (set, island) = {
        let b = &world.bodies[sleeping as usize];
        (b.set_index as usize, b.island_id as usize)
    };
    world
        .destroy_joint(crate::joint::JointId(0))
        .expect("the first weld exists");
    for id in [sleeping, sleeping + 1] {
        assert!(world.destroy_body(BodyId::from_raw(id)));
    }
    reload(&world).expect("valid world restores");
    let link = world
        .islands
        .iter()
        .find_map(|i| i.joints.first().copied())
        .expect("the awake weld is linked");
    assert!(!world.sets[set].alive);
    let mut edited = world.clone();
    edited.sets[set].joints.push(link.joint_id);
    assert_refused(&edited, "dead with joints");
    let dead = if world.islands[island].alive {
        world
            .islands
            .iter()
            .position(|i| !i.alive)
            .expect("the pair's island is gone")
    } else {
        island
    };
    world.islands[dead].joints.push(link);
    assert_refused(&world, "dead with links");
}

#[test]
fn joint_naming_a_body_out_of_range_is_refused() {
    let mut world = mixed_world();
    let past_the_end = world.bodies.len() as i32;
    let joint = world.joints.joints[1].as_mut().expect("the awake weld");
    joint.body_b = past_the_end;
    assert_refused(&world, "out of range");
}

#[test]
fn joint_slots_must_be_free_exactly_once_without_an_island_place() {
    let mut world = mixed_world();
    world
        .destroy_joint(crate::joint::JointId(0))
        .expect("the first weld exists");
    reload(&world).expect("valid world restores");
    let mut edited = world.clone();
    edited.joints.free_ids.push(0);
    assert_refused(&edited, "duplicate joint free id 0");
    let mut edited = world.clone();
    edited.joints.free_ids.clear();
    assert_refused(&edited, "missing from the free list");
    let mut edited = world.clone();
    edited.joint_islands[0] = edited.joint_islands[1];
    assert_refused(&edited, "has an island place");
    world.joint_islands.push((NULL, NULL));
    assert_refused(&world, "more joint island places");
}

/// Restoring a valid world changes neither its bytes nor any later step: the restored copy and the
/// original hash the same after every step through contact ends, waking and sleeping, in both modes.
#[test]
fn valid_worlds_restore_and_step_bit_identically() {
    for mode in [Mode::Strict, Mode::Fast] {
        let mut world = mixed_world();
        world.set_mode(mode);
        let bytes = state::to_bytes(&world).expect("valid test fixture");
        let mut restored = reload(&world).expect("valid world restores");
        restored.set_mode(mode);
        assert_eq!(state::to_bytes(&restored).expect("valid test fixture"), bytes);
        for step in 0..150 {
            if step % 10 == 0 && step < 80 {
                let id = BodyId::from_raw(step / 10);
                let v = Vec3::new(0.3, if step % 20 == 0 { 2.0 } else { -2.0 }, 0.0);
                world.set_linear_velocity(id, v);
                restored.set_linear_velocity(id, v);
            }
            world.step(DT);
            restored.step(DT);
            assert_eq!(world.state_hash(), restored.state_hash(), "{mode:?} step {step}");
            // Every state along the way restores too.
            reload(&world).expect("a stepped world restores");
        }
        assert_eq!(
            state::to_bytes(&restored).expect("valid test fixture"),
            state::to_bytes(&world).expect("valid test fixture")
        );
    }
}
