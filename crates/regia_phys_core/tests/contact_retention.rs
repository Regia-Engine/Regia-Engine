// SPDX-License-Identifier: MPL-2.0
//! Contact retention between detection and response in `collide::step::step_contacts` and in the
//! hull solver: the last-accepted rule, the candidate list, the share flags of a custom response,
//! the report of a dropped contact, and restoring a held pose before detection runs again.

use regia_phys_core::arena::EntityId;
use regia_phys_core::collide::pair::PairContact;
use regia_phys_core::collide::pool::Geom;
use regia_phys_core::collide::response::hull_sat::{
    HullSatAllow, HullSatBody, HullSatMeta, HullSatParams, HullSatSolver, HullSatWorld,
};
use regia_phys_core::collide::response::{
    ContactHooks, ContactPolicy, ContactSolver, NoHooks, PairOutcome, PairResponse, StepParams,
};
use regia_phys_core::collide::sat::PairMemo;
use regia_phys_core::collide::shape::{ColliderShape, HullRegistry};
use regia_phys_core::collide::step::{ContactScratch, NoStatics, step_contacts};
use regia_phys_core::collide::{CollideBody, ContactCandidate, ContactRetention, HeldRestore};
use regia_phys_core::linalg::Vec3;
use regia_phys_core::types::Basis3;

type Body = CollideBody<()>;

const MASS: f32 = 1000.0;

fn id(index: u32) -> EntityId {
    EntityId { index, generation: 0 }
}

/// Four unit spheres in a row along `x`, each overlapping the next by 0.1 m. The two in the middle
/// drive at each other at 2 m/s each.
fn row<U: Clone>(user: &U) -> Vec<CollideBody<U>> {
    let speeds = [0.0, 2.0, -2.0, 0.0];
    (0u32..)
        .zip(speeds)
        .map(|(i, vx)| {
            let mut b = CollideBody::new(
                id(i),
                Vec3::new(i as f32 * 1.9, 0.0, 0.0),
                Basis3::IDENTITY,
                ColliderShape::Sphere { radius: 1.0 },
                MASS,
                true,
                user.clone(),
            );
            b.velocity = Vec3::new(vx, 0.0, 0.0);
            b
        })
        .collect()
}

fn bits(bodies: &[Body]) -> Vec<[u32; 6]> {
    bodies
        .iter()
        .map(|b| {
            let (p, v) = (b.position, b.velocity);
            [p.x, p.y, p.z, v.x, v.y, v.z].map(f32::to_bits)
        })
        .collect()
}

/// Visits the pair of bodies 1 and 2 first, so both keep a later contact.
fn middle_first(pair: (usize, usize)) -> [u64; 3] {
    [u64::from(pair != (1, 2)), pair.0 as u64, pair.1 as u64]
}

/// Hooks whose every option is off until a test sets it.
#[derive(Default)]
struct Rules {
    retention: ContactRetention,
    middle_first: bool,
    candidates: bool,
    drop_all: bool,
    custom: bool,
    restore: Option<(usize, HeldRestore)>,
    seen: Vec<ContactCandidate>,
    shares: Vec<([u32; 2], [bool; 2])>,
    asked: Vec<(usize, bool)>,
    swept: bool,
    outcomes: Vec<PairOutcome>,
}

impl ContactPolicy<()> for Rules {}

impl ContactHooks<()> for Rules {
    fn pair_response(&mut self, _a: &Body, _b: &Body, base: PairResponse) -> PairResponse {
        PairResponse {
            custom: self.custom,
            ..base
        }
    }

    fn swept_overlap(
        &mut self,
        a: (&Body, &Geom),
        b: (&Body, &Geom),
        _memo: &mut PairMemo,
        _params: &StepParams,
    ) -> Option<(Vec3, f32)> {
        let gap = a.0.position.x - b.0.position.x;
        (self.swept && gap.abs() < 2.0).then(|| (Vec3::X, 2.0 - gap.abs()))
    }

    fn custom_response_shared(
        &mut self,
        a: &mut Body,
        b: &mut Body,
        _contact: PairContact,
        closing: f32,
        share: [bool; 2],
    ) -> (f32, f32) {
        self.shares.push(([a.id.index, b.id.index], share));
        (0.0, closing)
    }

    fn restore_held(&mut self, index: usize, _body: &Body, swept: bool) -> Option<HeldRestore> {
        self.asked.push((index, swept));
        self.restore.filter(|(i, _)| *i == index).map(|(_, held)| held)
    }

    fn retention(&self) -> ContactRetention {
        self.retention
    }

    fn single_contact(&self, _body: &Body) -> bool {
        true
    }

    fn retention_key(&self, _a: &Body, _b: &Body, pair: (usize, usize)) -> [u64; 3] {
        if self.middle_first {
            middle_first(pair)
        } else {
            [pair.0 as u64, pair.1 as u64, 0]
        }
    }

    fn wants_candidates(&self) -> bool {
        self.candidates
    }

    fn select_contacts(&mut self, _bodies: &[Body], candidates: &mut [ContactCandidate]) {
        self.seen.extend_from_slice(candidates);
        if self.drop_all {
            for c in candidates {
                c.response.enabled = false;
            }
        }
    }

    fn on_pair(&mut self, _bodies: &[Body], outcome: &PairOutcome) {
        self.outcomes.push(*outcome);
    }
}

const LAST: ContactRetention = ContactRetention::LastAccepted { rest_speed: 0.001 };

#[test]
fn asking_for_candidates_without_editing_them_changes_nothing() {
    let params = StepParams::default();
    let (mut plain, mut listed) = (row(&()), row(&()));
    let (mut s0, mut s1) = (ContactScratch::new(), ContactScratch::new());
    let mut hooks = Rules {
        candidates: true,
        ..Rules::default()
    };
    for _ in 0..8 {
        let a = step_contacts(&mut plain, &NoStatics, &params, &mut NoHooks, &mut s0);
        let b = step_contacts(&mut listed, &NoStatics, &params, &mut hooks, &mut s1);
        assert_eq!(a.contacts, b.contacts);
        assert_eq!(bits(&plain), bits(&listed));
        assert_eq!(s0.records(), s1.records());
        assert!(s1.dropped().is_empty());
    }
    assert!(
        hooks
            .seen
            .iter()
            .take(3)
            .all(|c| c.accepted && c.contact.is_some())
    );
}

#[test]
fn the_last_accepted_contact_of_each_body_stays_and_the_dropped_one_is_reported() {
    let mut bodies = row(&());
    let mut scratch = ContactScratch::new();
    let mut hooks = Rules {
        retention: LAST,
        middle_first: true,
        ..Rules::default()
    };
    let stats = step_contacts(
        &mut bodies,
        &NoStatics,
        &StepParams::default(),
        &mut hooks,
        &mut scratch,
    );
    assert_eq!(bodies[1].velocity.x, 2.0, "the dropped pair removes no speed");
    assert_eq!(bodies[2].velocity.x, -2.0);
    assert_eq!(stats.contacts, 2);
    assert_eq!(scratch.records().len(), 2);

    let [dropped] = scratch.dropped() else {
        panic!("one dropped contact, got {:?}", scratch.dropped());
    };
    assert_eq!((dropped.a, dropped.b), (id(1), id(2)));
    assert_eq!(dropped.closing_speed, 4.0);
    assert!((dropped.normal_impulse - 4.0 * MASS / 2.0).abs() < 0.01);
    let reported: Vec<_> = hooks.outcomes.iter().filter(|o| o.dropped()).collect();
    assert_eq!(reported.len(), 1);
    assert_eq!((reported[0].a, reported[0].b), (1, 2));
    assert_eq!(reported[0].impulse, dropped.normal_impulse);
    assert_eq!(reported[0].removed_speed, 4.0);
}

#[test]
fn the_visit_order_decides_which_contact_stays() {
    let mut bodies = row(&());
    let mut hooks = Rules {
        retention: LAST,
        custom: true,
        ..Rules::default()
    };
    step_contacts(
        &mut bodies,
        &NoStatics,
        &StepParams::default(),
        &mut hooks,
        &mut ContactScratch::new(),
    );
    // In pair order every body but the last of the row keeps the contact with its successor, and
    // the custom response learns which side it may move.
    for (pair, share) in [
        ([0, 1], [true, false]),
        ([1, 2], [true, false]),
        ([2, 3], [true, true]),
    ] {
        let seen: Vec<_> = hooks.shares.iter().filter(|(p, _)| *p == pair).collect();
        assert!(!seen.is_empty(), "pair {pair:?} got no response");
        assert!(seen.iter().all(|(_, s)| *s == share), "pair {pair:?}: {seen:?}");
    }
}

#[test]
fn a_pair_of_still_bodies_is_not_accepted() {
    let mut bodies = row(&());
    for b in &mut bodies {
        b.velocity = Vec3::ZERO;
    }
    let before = bits(&bodies);
    let mut scratch = ContactScratch::new();
    let mut hooks = Rules {
        retention: LAST,
        ..Rules::default()
    };
    step_contacts(
        &mut bodies,
        &NoStatics,
        &StepParams::default(),
        &mut hooks,
        &mut scratch,
    );
    assert_eq!(bits(&bodies), before);
    assert!(scratch.dropped().is_empty() && scratch.records().is_empty());
}

#[test]
fn a_hook_can_drop_any_candidate() {
    let mut bodies = row(&());
    let before = bits(&bodies);
    let mut scratch = ContactScratch::new();
    let mut hooks = Rules {
        candidates: true,
        drop_all: true,
        ..Rules::default()
    };
    let stats = step_contacts(
        &mut bodies,
        &NoStatics,
        &StepParams::default(),
        &mut hooks,
        &mut scratch,
    );
    assert_eq!(bits(&bodies), before);
    assert_eq!(stats.contacts, 0);
    assert_eq!(scratch.dropped().len(), 3);
}

#[test]
fn a_restored_body_is_detected_again_from_its_held_pose() {
    let held = HeldRestore {
        position: Vec3::new(-5.0, 0.0, 0.0),
        velocity: Vec3::new(0.0, 0.0, 1.0),
    };
    for swept in [false, true] {
        let mut bodies = row(&());
        bodies.truncate(2);
        let mut hooks = Rules {
            restore: Some((1, held)),
            swept,
            ..Rules::default()
        };
        let stats = step_contacts(
            &mut bodies,
            &NoStatics,
            &StepParams::default(),
            &mut hooks,
            &mut ContactScratch::new(),
        );
        assert_eq!(hooks.asked, [(0, swept), (1, swept)]);
        assert_eq!(stats.contacts, 0);
        assert_eq!(bodies[1].position, held.position);
        assert_eq!(bodies[1].velocity, held.velocity);
    }
}

#[test]
fn a_non_finite_restore_is_ignored() {
    let (mut plain, mut asked) = (row(&()), row(&()));
    let params = StepParams::default();
    let mut hooks = Rules {
        restore: Some((
            1,
            HeldRestore {
                position: Vec3::new(f32::NAN, 0.0, 0.0),
                velocity: Vec3::ZERO,
            },
        )),
        ..Rules::default()
    };
    step_contacts(
        &mut plain,
        &NoStatics,
        &params,
        &mut NoHooks,
        &mut ContactScratch::new(),
    );
    step_contacts(
        &mut asked,
        &NoStatics,
        &params,
        &mut hooks,
        &mut ContactScratch::new(),
    );
    assert_eq!(bits(&plain), bits(&asked));
}

/// The hull solver's last-accepted rule with the middle pair visited first.
struct HullRules;

impl HullSatAllow for HullRules {
    fn allow_pair(&mut self, _a: &HullSatBody, _b: &HullSatBody) -> bool {
        true
    }

    fn retention(&self) -> ContactRetention {
        LAST
    }

    fn single_contact(&self, _body: &HullSatBody) -> bool {
        true
    }

    fn retention_key(&self, _a: &HullSatBody, _b: &HullSatBody, pair: (usize, usize)) -> [u64; 3] {
        middle_first(pair)
    }
}

#[test]
fn the_hull_solver_drops_by_the_same_rule_and_still_scores_damage() {
    let settings = HullSatParams::hover_legacy();
    let hulls = HullRegistry::default();
    let solve = |keep_last: bool| {
        let mut rules = HullRules;
        let mut bodies = row(&HullSatMeta::default());
        bodies[1].velocity.x = 40.0;
        bodies[2].velocity.x = -40.0;
        let mut solver = HullSatSolver::new();
        let world = HullSatWorld {
            bodies: &mut bodies,
            hulls: &hulls,
            statics: &NoStatics,
            tick: 1,
            allow: if keep_last { Some(&mut rules) } else { None },
        };
        solver.solve(world, &settings, &mut Vec::new()).expect("solve");
        (bodies, solver)
    };
    let (bodies, solver) = solve(true);
    assert_eq!((bodies[1].velocity.x, bodies[2].velocity.x), (40.0, -40.0));
    assert_eq!(solver.dropped().len(), 1);
    assert_eq!(solver.dropped()[0].closing_speed, 80.0);
    assert!(solver.damages().iter().any(|d| d.body == id(1)));

    let (bodies, solver) = solve(false);
    assert!(bodies[1].velocity.x < 40.0, "the engine rule keeps the contact");
    assert!(solver.dropped().is_empty());
}
