// SPDX-License-Identifier: MPL-2.0
//! The step gives the same bits whatever the number of worker threads, and whatever order the
//! links were listed in when the tree was built.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use regia_phys_core::articulation::{Articulation, ArticulationSet, JointKind, LinkDef, StepInput};
use regia_phys_core::{PinnedLibm, TaskExecutor, Vec3};

#[path = "support/rng.rs"]
mod rng;
#[path = "support/articulation_trees.rs"]
mod trees;

use rng::Rng;

const TREES: u64 = 16;
const STEPS: u32 = 1000;

/// Runs worker `0` on the calling thread and the others on scoped threads.
struct Workers(usize);

impl TaskExecutor for Workers {
    fn max_concurrency(&self) -> usize {
        self.0
    }

    fn run_workers(&self, worker_count: usize, f: &(dyn Fn(usize) + Sync)) {
        std::thread::scope(|scope| {
            for worker in 1..worker_count {
                scope.spawn(move || f(worker));
            }
            f(0);
        });
    }
}

/// A random tree with damping, dry friction, motors and limits on some of its axes.
fn tree_with_rows(rng: &mut Rng) -> Vec<LinkDef> {
    let mut defs = trees::random_tree(rng, 10);
    for def in &mut defs {
        let kind = def.joint.kind;
        let scalar = matches!(kind, JointKind::Revolute | JointKind::Prismatic);
        for axis in def.joint.axes.iter_mut().take(kind.dof_count()) {
            if rng.chance(0.5) {
                axis.damping = 0.3 * rng.f32();
            }
            if rng.chance(0.3) {
                axis.friction = 0.5 * rng.f32();
            }
            if rng.chance(0.3) {
                axis.enable_motor = true;
                axis.motor_speed = trees::signed(rng, 2.0);
                axis.max_motor_force = 4.0 * rng.f32();
            }
            if scalar && rng.chance(0.6) {
                axis.enable_limit = true;
                axis.lower = -0.4 - rng.f32();
                axis.upper = 0.4 + rng.f32();
            }
        }
    }
    defs
}

/// The same links in another order.
fn reordered(defs: &[LinkDef], rng: &mut Rng) -> Vec<LinkDef> {
    let mut out = defs.to_vec();
    out.reverse();
    for i in (1..out.len()).rev() {
        let j = rng.range(0usize..i + 1);
        out.swap(i, j);
    }
    out
}

/// Gives the articulation a random state, joint forces and link wrenches drawn from `seed`.
fn load(articulation: &mut Articulation, seed: u64) {
    let math = PinnedLibm;
    let mut rng = Rng::new(seed);
    trees::randomize_state(&mut rng, articulation, 1.5, &math);
    for force in articulation.joint_forces_mut() {
        *force = trees::signed(&mut rng, 0.5);
    }
    for link in 0..articulation.link_count() {
        if rng.chance(0.3) {
            let force = trees::vector(&mut rng, 2.0);
            let torque = trees::vector(&mut rng, 0.5);
            articulation.set_link_wrench(link, force, torque);
        }
    }
}

fn built(defs: &[LinkDef], seed: u64) -> Articulation {
    let mut articulation = Articulation::new(defs, &PinnedLibm).unwrap();
    load(&mut articulation, seed);
    articulation
}

/// Every position and velocity bit of every articulation, in set order.
fn bits(set: &mut ArticulationSet) -> Vec<u32> {
    let mut out = Vec::new();
    for index in 0..set.len() {
        let articulation = set.get_mut(index).unwrap();
        out.extend(articulation.positions().iter().map(|x| x.to_bits()));
        out.extend(articulation.velocities().iter().map(|x| x.to_bits()));
    }
    out
}

fn digest(bits: &[u32]) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325_u64;
    for word in bits {
        for byte in word.to_le_bytes() {
            hash = (hash ^ u64::from(byte)).wrapping_mul(0x0000_0100_0000_01b3);
        }
    }
    hash
}

#[test]
fn articulation_step_is_bit_stable() {
    let math = PinnedLibm;
    let mut one = ArticulationSet::new();
    let mut eight = ArticulationSet::new();
    let mut rebuilt = ArticulationSet::new();
    let mut dofs = 0;
    for tree in 0..TREES {
        let mut rng = Rng::new(0x0b17_5700 + tree);
        // Trees of at least four links, so the set holds enough coupled degrees of freedom.
        let defs = loop {
            let defs = tree_with_rows(&mut rng);
            if defs.len() >= 4 {
                break defs;
            }
        };
        let other_order = reordered(&defs, &mut rng);
        let state_seed = 0x57a7_e000 + tree;
        let articulation = built(&defs, state_seed);
        dofs += articulation.dof_count();
        one.push(articulation.clone());
        eight.push(articulation);
        rebuilt.push(built(&other_order, state_seed));
    }
    assert!(dofs > 100, "the seeded trees only have {dofs} degrees of freedom");
    assert_eq!(
        bits(&mut one),
        bits(&mut rebuilt),
        "the insertion order changed the starting state"
    );

    let input = StepInput::new(1.0 / 60.0, 4, Vec3::new(0.0, -9.81, 0.0));
    let start = bits(&mut one);
    for step in 0..STEPS {
        one.step(&input, &math, &Workers(1));
        eight.step(&input, &math, &Workers(8));
        rebuilt.step(&input, &math, &Workers(3));
        if step % 50 == 49 {
            let want = bits(&mut one);
            assert_eq!(want, bits(&mut eight), "1 and 8 threads differ after step {step}");
            assert_eq!(
                want,
                bits(&mut rebuilt),
                "the insertion order shows after step {step}"
            );
        }
    }
    let end = bits(&mut one);
    assert!(end != start, "nothing moved");
    assert!(
        end.iter().all(|&word| f32::from_bits(word).is_finite()),
        "a state left the finite numbers"
    );
    println!(
        "state digest after {STEPS} steps of {TREES} trees with {dofs} dofs: {:#018x}",
        digest(&end)
    );
}

#[test]
fn links_are_ordered_by_key_whatever_the_insertion_order() {
    let math = PinnedLibm;
    for seed in 0..50_u64 {
        let mut rng = Rng::new(0x0c0d_e000 + seed);
        let defs = tree_with_rows(&mut rng);
        let other_order = reordered(&defs, &mut rng);
        let a = Articulation::new(&defs, &math).unwrap();
        let b = Articulation::new(&other_order, &math).unwrap();
        assert_eq!(a.link_count(), b.link_count());
        for link in 0..a.link_count() {
            assert_eq!(
                a.link_def(link),
                b.link_def(link),
                "seed {seed}: link {link} differs"
            );
            assert_eq!(a.link_parent(link), b.link_parent(link));
            assert_eq!(a.dof_range(link), b.dof_range(link));
            assert_eq!(a.coordinate_range(link), b.coordinate_range(link));
            // A parent always comes before its children.
            assert!(a.link_parent(link).is_none_or(|parent| parent < link));
            assert_eq!(a.link_index(a.link_def(link).key), Some(link));
        }
    }
}
