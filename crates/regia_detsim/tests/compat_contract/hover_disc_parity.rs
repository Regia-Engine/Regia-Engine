// SPDX-License-Identifier: MPL-2.0
//! Compat-contract tests for `HoverFleet` disc-parity contact mode (ADR-15576).
//!
//! - `hover_fleet_disc_mode_matches_disc_push_solver_bit_for_bit`: 2,000 seeded multi-role scenes
//!   with interleaved `EntityId`s (hulls, parked hulls, mobile anchors, foot characters, airborne
//!   pilots, buildings, wrecks, tunnel layers, custom pair/crush vetoes) comparing
//!   `HoverFleet::resolve_disc_contacts_with(LibmBare, ...)` bit for bit against direct
//!   `DiscPushSolver::new(LibmBare)` plus independent `floor(c^2 * m * K / 1e4)` ram checks.
//! - `hover_fleet_disc_parity_cross_arch_golden`: 600-tick coupled hover step + disc-parity pass
//!   pinned across `x86_64` and `aarch64` against `fixtures/hover-disc-parity.txt`.
//! - `external_trace_fixture_roundtrip_verifies_bits`: validates the line-oriented trace fixture
//!   verifier used to pin external sim traces.

use regia_detsim::golden::StateHasher;
use regia_detsim::golden::scenarios::SplitMix64;
use regia_detsim::hover::host::{
    BodyLayers, ContactRecord, DiscActor, DiscBody, DiscPassOrder, DiscPushParams, DiscPushSolver, DiscRam,
    DiscRole, EntityId, FlatFloor, FleetHull, FleetInput, HoverBody, HoverDiscOutput, HoverDiscScratch,
    HoverDiscSetup, HoverFleet, HullDiscCollider, HullDiscState, LibmBare, PinnedLibm, RamDamageParams,
    disc_static_flags, ram_damage_raw,
};
use regia_detsim::hover::{ClimbTuning, HoverLimits, HoverParams, WorldPhysics, apply_jump};
use regia_detsim::tick::tick_dt;

use crate::hover_vector::{compat_climb, compat_fixture};

const GOLDEN_FIXTURE: &str = include_str!("fixtures/hover-disc-parity.txt");

struct Gen(SplitMix64);

impl Gen {
    fn u(&mut self, n: u64) -> u64 {
        self.0.next_u64() % n
    }
    fn chance(&mut self, per_256: u64) -> bool {
        self.u(256) < per_256
    }
    fn f(&mut self, lo: f32, hi: f32) -> f32 {
        lo + (hi - lo) * self.0.unit()
    }
    fn speed(&mut self) -> f32 {
        match self.u(16) {
            0 => 0.0,
            1 => -0.0,
            2 => f32::from_bits(1 + self.u(0x7f_ffff) as u32),
            3 => self.f(-140.0, 140.0),
            _ => self.f(-28.0, 28.0),
        }
    }
}

fn record_bits(r: &ContactRecord) -> [u32; 13] {
    [
        r.a.index,
        r.a.generation,
        r.b.index,
        r.b.generation,
        r.normal.x.to_bits(),
        r.normal.y.to_bits(),
        r.normal.z.to_bits(),
        r.point.x.to_bits(),
        r.point.y.to_bits(),
        r.point.z.to_bits(),
        r.penetration.to_bits(),
        r.closing_speed.to_bits(),
        r.normal_impulse.to_bits(),
    ]
}

#[derive(Clone, Copy)]
struct SceneEntry {
    body: DiscBody,
    mass_kg: f32,
    in_fleet: bool,
    fresh: bool,
    enters: bool,
}

fn build_scene(seed: u64) -> Vec<SceneEntry> {
    let mut g = Gen(SplitMix64::new(seed));
    let n = 2 + g.u(31) as usize;
    let extent = 2.5 + (n as f32) * g.f(0.25, 1.3);
    let mut id_num = g.u(4) as u32;
    let mut out: Vec<SceneEntry> = Vec::with_capacity(n);
    for _ in 0..n {
        id_num += 1 + g.u(4) as u32;
        let role = match g.u(16) {
            0..=7 => DiscRole::Hull,
            8..=10 => DiscRole::Foot,
            11..=12 => DiscRole::Building,
            _ => DiscRole::Wreck,
        };
        let is_hull = role == DiscRole::Hull;
        let radius = match role {
            DiscRole::Foot => 0.35,
            DiscRole::Building => g.f(3.0, 11.0),
            DiscRole::Wreck => g.f(0.4, 3.2),
            DiscRole::Hull => {
                if g.chance(80) {
                    2.5
                } else {
                    g.f(0.8, 5.5)
                }
            }
        };
        let underground = g.chance(48);
        let y = if underground {
            g.f(-34.0, -22.0)
        } else if g.chance(56) {
            g.f(-2.0, 18.0)
        } else {
            0.0
        };
        let mut pos = [g.f(-extent, extent), y, g.f(-extent, extent)];
        if let Some(prev) = out.last().filter(|_| g.chance(24)) {
            match g.u(4) {
                0 => {
                    pos[0] = prev.body.pos[0];
                    pos[2] = prev.body.pos[2];
                }
                1 => {
                    pos[0] = prev.body.pos[0] + (prev.body.radius + radius);
                    pos[2] = prev.body.pos[2];
                }
                2 => {
                    pos[0] = prev.body.pos[0] + f32::from_bits(1 + g.u(0x7f_ffff) as u32);
                    pos[2] = prev.body.pos[2];
                }
                _ => {
                    pos[0] = if g.chance(128) { 0.0 } else { -0.0 };
                    pos[2] = if g.chance(128) { 0.0 } else { -0.0 };
                }
            }
        }
        let moving = matches!(role, DiscRole::Hull | DiscRole::Foot);
        let vel = if moving {
            [
                g.speed(),
                if g.chance(64) { g.f(-4.0, 4.0) } else { 0.0 },
                g.speed(),
            ]
        } else {
            [0.0; 3]
        };
        let mass_kg = match role {
            DiscRole::Hull => g.f(8_000.0, 45_000.0),
            DiscRole::Foot => 80.0,
            DiscRole::Building | DiscRole::Wreck => 0.0,
        };
        let body = DiscBody {
            id: EntityId {
                index: id_num,
                generation: 0,
            },
            pos,
            vel,
            radius,
            role,
            parked: is_hull && g.chance(36),
            anchor: is_hull && g.chance(20),
            airborne: moving && g.chance(56),
            tall: role == DiscRole::Building || (role == DiscRole::Wreck && g.chance(64)),
            layer: u32::from(underground),
            layers: BodyLayers::ALL,
            age_ticks: 0,
        };
        out.push(SceneEntry {
            body,
            mass_kg,
            in_fleet: is_hull && g.chance(200),
            fresh: role == DiscRole::Foot && g.chance(64),
            enters: is_hull && g.chance(56),
        });
    }
    out
}

/// Bit-exact parity between `HoverFleet::resolve_disc_contacts_with(LibmBare, ...)` and direct
/// `DiscPushSolver::new(LibmBare)` across 2,000 interleaved multi-role scenes.
#[test]
fn hover_fleet_disc_mode_matches_disc_push_solver_bit_for_bit() {
    const SCENES: u32 = 2_000;
    let params = DiscPushParams::compat_fixture();
    let ram_params = RamDamageParams::compat_fixture();
    let direct_solver = DiscPushSolver::new(LibmBare);
    let mut scratch = HoverDiscScratch::default();
    let mut out = HoverDiscOutput::default();
    let mut total_contacts = 0usize;
    let mut total_rams = 0usize;
    let mut total_crushes = 0usize;

    for s in 0..SCENES {
        let entries = build_scene(0xd027_d15c_0000_0000 ^ u64::from(s));

        // 1. Direct DiscPushSolver oracle on ascending-id slice.
        let mut direct_bodies: Vec<DiscBody> = entries.iter().map(|e| e.body).collect();
        let mut direct_contacts = Vec::new();
        let mut direct_crushes = Vec::new();
        let mut allow_direct = |a: &DiscBody, b: &DiscBody| {
            let ea = &entries[entries.partition_point(|e| e.body.id < a.id)];
            let eb = &entries[entries.partition_point(|e| e.body.id < b.id)];
            if (a.role == DiscRole::Foot && ea.fresh && b.parked)
                || (b.role == DiscRole::Foot && eb.fresh && a.parked)
            {
                return false;
            }
            if (a.role == DiscRole::Building && b.role == DiscRole::Hull && eb.enters)
                || (b.role == DiscRole::Building && a.role == DiscRole::Hull && ea.enters)
            {
                return false;
            }
            true
        };
        let direct_stats = direct_solver.step(
            &params,
            &mut direct_bodies,
            &mut allow_direct,
            &mut direct_contacts,
        );
        let mut crush_direct = |h: &DiscBody, f: &DiscBody| (h.id.index & 3) != (f.id.index & 3);
        direct_solver.crush(&params, &direct_bodies, &mut crush_direct, &mut direct_crushes);

        // 2. HoverFleet + external DiscActors with interleaved EntityIds.
        let mut fleet_hulls = Vec::new();
        let mut fleet_colliders = Vec::new();
        let mut fleet_states = Vec::new();
        let mut fleet_map = Vec::new();
        let mut actors = Vec::new();
        let mut actor_map = Vec::new();
        let mut fleet = HoverFleet::new(vec![]);

        // Build hull types first, then push hulls so each hull carries its exact radius and mass.
        for (idx, e) in entries.iter().enumerate() {
            if e.in_fleet {
                let ht = fleet_hulls.len() as u32;
                fleet_hulls.push(FleetHull::new(HoverParams::DEFAULT_HULL, 2.0, 1.0));
                fleet_colliders.push(HullDiscCollider {
                    radius_m: e.body.radius,
                    mass_kg: e.mass_kg,
                    role: e.body.role,
                    anchor: e.body.anchor,
                });
                fleet_map.push((idx, ht));
            } else {
                actors.push(DiscActor::new(e.body, e.mass_kg));
                actor_map.push(idx);
            }
        }
        if !fleet_hulls.is_empty() {
            fleet = HoverFleet::new(fleet_hulls);
            for &(idx, ht) in &fleet_map {
                let b = &entries[idx].body;
                let mut hb = HoverBody::new(b.pos);
                hb.state.velocity = b.vel;
                hb.state.airborne = b.airborne;
                fleet.push(hb, ht);
                fleet_states.push(HullDiscState {
                    id: Some(b.id),
                    role: Some(b.role),
                    parked: b.parked,
                    anchor: Some(b.anchor),
                    airborne: None, // Synced directly from HoverBody::state.airborne.
                    tall: b.tall,
                    layer: b.layer,
                    layers: b.layers,
                    age_ticks: b.age_ticks,
                });
            }
        }

        let setup = HoverDiscSetup {
            colliders: &fleet_colliders,
            hull_states: &fleet_states,
            disc: params,
            ram: Some(ram_params),
            check_crush: true,
            order: DiscPassOrder::ByEntityId,
        };
        out.clear();
        let mut allow_fleet = |a: &DiscBody, b: &DiscBody| {
            let ea = &entries[entries.partition_point(|e| e.body.id < a.id)];
            let eb = &entries[entries.partition_point(|e| e.body.id < b.id)];
            if (a.role == DiscRole::Foot && ea.fresh && b.parked)
                || (b.role == DiscRole::Foot && eb.fresh && a.parked)
            {
                return false;
            }
            if (a.role == DiscRole::Building && b.role == DiscRole::Hull && eb.enters)
                || (b.role == DiscRole::Building && a.role == DiscRole::Hull && ea.enters)
            {
                return false;
            }
            true
        };
        let mut crush_fleet = |h: &DiscBody, f: &DiscBody| (h.id.index & 3) != (f.id.index & 3);
        let fleet_stats = fleet
            .resolve_disc_contacts_with(
                LibmBare,
                &setup,
                &mut actors,
                &mut scratch,
                &mut allow_fleet,
                &mut crush_fleet,
                &mut out,
            )
            .expect("valid pass");

        assert_eq!(fleet_stats.push, direct_stats, "scene {s} push stats");

        // Compare every fleet hull bit for bit against direct_bodies.
        for (slot, &(idx, _)) in fleet_map.iter().enumerate() {
            let hb = fleet.body(slot as u32);
            let db = &direct_bodies[idx];
            assert_eq!(
                hb.pos.map(f32::to_bits),
                db.pos.map(f32::to_bits),
                "scene {s} fleet slot {slot} pos"
            );
            assert_eq!(
                hb.state.velocity.map(f32::to_bits),
                db.vel.map(f32::to_bits),
                "scene {s} fleet slot {slot} vel"
            );
        }
        // Compare every external actor bit for bit against direct_bodies.
        for (aidx, &idx) in actor_map.iter().enumerate() {
            let ab = &actors[aidx].body;
            let db = &direct_bodies[idx];
            assert_eq!(
                ab.pos.map(f32::to_bits),
                db.pos.map(f32::to_bits),
                "scene {s} actor {aidx} pos"
            );
            assert_eq!(
                ab.vel.map(f32::to_bits),
                db.vel.map(f32::to_bits),
                "scene {s} actor {aidx} vel"
            );
        }
        // Compare every contact and crush record bit for bit.
        assert_eq!(out.contacts.len(), direct_contacts.len(), "scene {s} contacts");
        for (k, (a, b)) in out.contacts.iter().zip(&direct_contacts).enumerate() {
            assert_eq!(record_bits(a), record_bits(b), "scene {s} contact {k}");
        }
        assert_eq!(out.crushes.len(), direct_crushes.len(), "scene {s} crushes");
        for (k, (a, b)) in out.crushes.iter().zip(&direct_crushes).enumerate() {
            assert_eq!(record_bits(a), record_bits(b), "scene {s} crush {k}");
        }

        // Independently check every ram damage record against floor(c^2 * m * K / 1e4).
        let mut expected_rams: Vec<DiscRam> = Vec::new();
        for rec in &direct_contacts {
            if !(rec.closing_speed.is_finite() && rec.closing_speed > 0.0) {
                continue;
            }
            let ea = &entries[entries.partition_point(|e| e.body.id < rec.a)];
            let eb = &entries[entries.partition_point(|e| e.body.id < rec.b)];
            if ea.body.role == DiscRole::Foot || eb.body.role == DiscRole::Foot {
                continue;
            }
            let (a_static, b_static) = disc_static_flags(&ea.body, &eb.body);
            let is_static = a_static || b_static;
            let k = if is_static { 0.375_f32 } else { 0.25_f32 };
            let (ma, mb) = if a_static && !b_static {
                (eb.mass_kg, eb.mass_kg)
            } else if b_static && !a_static {
                (ea.mass_kg, ea.mass_kg)
            } else {
                (eb.mass_kg, ea.mass_kg)
            };
            let da = ram_damage_raw(rec.closing_speed, ma, k, 10_000.0, u32::MAX);
            let db = ram_damage_raw(rec.closing_speed, mb, k, 10_000.0, u32::MAX);
            if da > 0 || db > 0 {
                expected_rams.push(DiscRam {
                    a: rec.a,
                    b: rec.b,
                    is_static,
                    closing_m_s: rec.closing_speed,
                    mass_for_a_kg: ma,
                    mass_for_b_kg: mb,
                    damage_a: da,
                    damage_b: db,
                    point: [rec.point.x, rec.point.y, rec.point.z],
                    normal: [rec.normal.x, rec.normal.z],
                });
            }
        }
        assert_eq!(out.rams, expected_rams, "scene {s} rams");

        total_contacts += out.contacts.len();
        total_rams += out.rams.len();
        total_crushes += out.crushes.len();
    }

    assert!(total_contacts > 5_000, "too few contacts: {total_contacts}");
    assert!(total_rams > 1_000, "too few rams: {total_rams}");
    assert!(total_crushes > 20, "too few crushes: {total_crushes}");
}

struct GoldenSummary {
    run_hash: u64,
    ticks_120: u64,
    ticks_360: u64,
    ticks_600: u64,
    total_contacts: u64,
    total_rams: u64,
    total_damage: u64,
    total_crushes: u64,
}

fn run_coupled_fleet_scenario(compat: bool) -> GoldenSummary {
    const TICKS: u32 = 600;
    let hull_params = if compat {
        compat_fixture()
    } else {
        HoverParams::DEFAULT_HULL
    };
    let climb = if compat {
        compat_climb()
    } else {
        ClimbTuning::AIR_TIME
    };
    let mut fleet = HoverFleet::new(vec![
        FleetHull::new(hull_params, 2.0, 1.0),
        FleetHull::new(hull_params, 3.0, 1.5),
    ]);
    let colliders = [
        HullDiscCollider {
            radius_m: 2.5,
            mass_kg: 18_000.0,
            role: DiscRole::Hull,
            anchor: false,
        },
        HullDiscCollider {
            radius_m: 3.5,
            mass_kg: 42_000.0,
            role: DiscRole::Hull,
            anchor: true,
        },
    ];
    // 6 hulls:
    // 0: striker heading +X toward crossing
    // 1: striker heading +Z toward crossing
    // 2: parked hull near the crossing
    // 3: mobile anchor (type 1) advancing slowly into the parked hull
    // 4: jumping hull crossing over a ground pilot
    // 5: tunnel hull at y = -30 (layer 1) heading toward a tunnel wreck
    let mut h0 = HoverBody::at_rest([-24.0, 0.0, 0.0], core::f32::consts::FRAC_PI_2, &hull_params);
    h0.state.velocity = [4.0, 0.0, 0.0];
    let h1 = HoverBody::at_rest([0.0, 0.0, -24.0], 0.0, &hull_params);
    let h2 = HoverBody::at_rest([3.0, 0.0, 2.0], 0.5, &hull_params);
    let h3 = HoverBody::at_rest([12.0, 0.0, 2.0], -core::f32::consts::FRAC_PI_2, &hull_params);
    let h4 = HoverBody::at_rest([-12.0, 0.0, 14.0], core::f32::consts::FRAC_PI_2, &hull_params);
    let h5 = HoverBody::at_rest([-10.0, -30.0, 0.0], core::f32::consts::FRAC_PI_2, &hull_params);
    let s0 = fleet.push(h0, 0);
    let s1 = fleet.push(h1, 0);
    let s2 = fleet.push(h2, 0);
    let s3 = fleet.push(h3, 1);
    let s4 = fleet.push(h4, 0);
    let s5 = fleet.push(h5, 0);

    let hull_states = [
        HullDiscState {
            id: Some(EntityId {
                index: 10,
                generation: 0,
            }),
            ..HullDiscState::default()
        },
        HullDiscState {
            id: Some(EntityId {
                index: 20,
                generation: 0,
            }),
            ..HullDiscState::default()
        },
        HullDiscState {
            id: Some(EntityId {
                index: 30,
                generation: 0,
            }),
            parked: true,
            ..HullDiscState::default()
        },
        HullDiscState {
            id: Some(EntityId {
                index: 40,
                generation: 0,
            }),
            ..HullDiscState::default()
        },
        HullDiscState {
            id: Some(EntityId {
                index: 50,
                generation: 0,
            }),
            ..HullDiscState::default()
        },
        HullDiscState {
            id: Some(EntityId {
                index: 60,
                generation: 0,
            }),
            layer: 1,
            ..HullDiscState::default()
        },
    ];

    let mut actors = [
        // Building near the crossing (interleaved id 15).
        DiscActor::building(
            EntityId {
                index: 15,
                generation: 0,
            },
            [9.0, 0.0, -4.0],
            5.0,
            0,
        ),
        // Ground pilot in path of s4 (id 25).
        DiscActor::foot(
            EntityId {
                index: 25,
                generation: 0,
            },
            [-2.0, 0.0, 14.0],
            [0.0; 3],
            0.35,
            false,
            0,
        ),
        // Airborne pilot clearing s0/s1 at y = 6.0 (id 35).
        DiscActor::foot(
            EntityId {
                index: 35,
                generation: 0,
            },
            [0.0, 6.0, 0.0],
            [0.0; 3],
            0.35,
            true,
            0,
        ),
        // Tunnel wreck in layer 1 at y = -30 (id 55).
        DiscActor::wreck(
            EntityId {
                index: 55,
                generation: 0,
            },
            [4.0, -30.0, 0.0],
            3.0,
            false,
            1,
        ),
    ];

    let setup = if compat {
        HoverDiscSetup {
            colliders: &colliders,
            hull_states: &hull_states,
            ..HoverDiscSetup::compat_fixture()
        }
    } else {
        HoverDiscSetup {
            colliders: &colliders,
            hull_states: &hull_states,
            ..HoverDiscSetup::default()
        }
    };

    let inputs = [
        FleetInput::new(s0, [1.0, 0.0, 0.0]),
        FleetInput::new(s1, [1.0, 0.0, 0.0]),
        FleetInput::new(s2, [0.0, 0.0, 0.0]),
        FleetInput::new(s3, [0.5, 0.0, 0.0]),
        FleetInput::new(s4, [0.9, 0.0, 0.0]),
        FleetInput::new(s5, [0.8, 0.0, 0.0]),
    ];

    let mut scratch = HoverDiscScratch::with_capacity(16);
    let mut out = HoverDiscOutput::with_capacity(32);
    let mut run_hasher = StateHasher::new();
    let (mut t120, mut t360, mut t600) = (0_u64, 0_u64, 0_u64);
    let (mut total_contacts, mut total_rams, mut total_damage, mut total_crushes) =
        (0_u64, 0_u64, 0_u64, 0_u64);

    for tick in 0..TICKS {
        if tick == 20
            && let Some(body) = fleet.get_mut(s4)
        {
            apply_jump(&mut body.state, &hull_params);
        }
        // Step open-ground hulls on floor 0, keep tunnel hull s5 on floor -30.
        fleet.step_all(
            &inputs,
            &FlatFloor(0.0),
            &WorldPhysics::EARTH,
            &HoverLimits::DEFAULT,
            &climb,
            tick_dt(),
        );
        // Pin tunnel hull s5 vertical reference to the tunnel floor (-30 m).
        if let Some(tunnel_hull) = fleet.get_mut(s5) {
            tunnel_hull.pos[1] = -30.0 + tunnel_hull.state.altitude;
        }
        out.clear();
        let stats = if compat {
            fleet
                .resolve_disc_contacts_with(
                    LibmBare,
                    &setup,
                    &mut actors,
                    &mut scratch,
                    &mut |_, _| true,
                    &mut |_, _| true,
                    &mut out,
                )
                .expect("compat pass")
        } else {
            fleet
                .resolve_disc_contacts_with(
                    PinnedLibm,
                    &setup,
                    &mut actors,
                    &mut scratch,
                    &mut |_, _| true,
                    &mut |_, _| true,
                    &mut out,
                )
                .expect("default pass")
        };
        total_contacts += u64::from(stats.push.pushed);
        total_rams += u64::from(stats.rams);
        total_crushes += u64::from(stats.crushes);
        for r in &out.rams {
            total_damage += u64::from(r.damage_a) + u64::from(r.damage_b);
        }

        let mut h = StateHasher::new();
        for (slot, b) in fleet.bodies().iter().enumerate() {
            h.item("hull", slot as u32);
            for w in b.pos {
                h.f32("p", w);
            }
            for w in b.state.velocity {
                h.f32("v", w);
            }
            h.f32("yaw", b.state.yaw);
            h.f32("alt", b.state.altitude);
            h.bool("air", b.state.airborne);
        }
        for (i, a) in actors.iter().enumerate() {
            h.item("actor", i as u32);
            for w in a.body.pos {
                h.f32("p", w);
            }
            for w in a.body.vel {
                h.f32("v", w);
            }
        }
        for (i, c) in out.contacts.iter().enumerate() {
            h.item("c", i as u32);
            for w in record_bits(c) {
                h.u32("w", w);
            }
        }
        for (i, r) in out.rams.iter().enumerate() {
            h.item("r", i as u32);
            h.u32("a", r.a.index);
            h.u32("b", r.b.index);
            h.bool("s", r.is_static);
            h.u32("da", r.damage_a);
            h.u32("db", r.damage_b);
            h.f32("c", r.closing_m_s);
        }
        for (i, c) in out.crushes.iter().enumerate() {
            h.item("k", i as u32);
            for w in record_bits(c) {
                h.u32("w", w);
            }
        }
        let tick_hash = h.finish();
        run_hasher.u64("t", tick_hash);
        match tick + 1 {
            120 => t120 = tick_hash,
            360 => t360 = tick_hash,
            600 => t600 = tick_hash,
            _ => {}
        }
    }

    GoldenSummary {
        run_hash: run_hasher.finish(),
        ticks_120: t120,
        ticks_360: t360,
        ticks_600: t600,
        total_contacts,
        total_rams,
        total_damage,
        total_crushes,
    }
}

fn fixture_kv(key: &str) -> &'static str {
    GOLDEN_FIXTURE
        .lines()
        .find_map(|line| {
            let line = line.trim();
            if line.starts_with('#') || line.is_empty() {
                return None;
            }
            let (k, v) = line.split_once('=')?;
            (k.trim() == key).then_some(v.trim())
        })
        .unwrap_or_else(|| panic!("missing `{key}=` in fixtures/hover-disc-parity.txt"))
}

#[test]
fn hover_fleet_disc_parity_cross_arch_golden() {
    let compat = run_coupled_fleet_scenario(true);
    let default = run_coupled_fleet_scenario(false);
    eprintln!(
        "PLATFORM LEGS: target={}-{} compat_run={:016x} compat_t120={:016x} compat_t360={:016x} compat_t600={:016x} default_run={:016x} default_t120={:016x} default_t360={:016x} default_t600={:016x} compat_counts=({},{},{},{}) default_counts=({},{},{},{})",
        std::env::consts::ARCH,
        std::env::consts::OS,
        compat.run_hash,
        compat.ticks_120,
        compat.ticks_360,
        compat.ticks_600,
        default.run_hash,
        default.ticks_120,
        default.ticks_360,
        default.ticks_600,
        compat.total_contacts,
        compat.total_rams,
        compat.total_damage,
        compat.total_crushes,
        default.total_contacts,
        default.total_rams,
        default.total_damage,
        default.total_crushes,
    );

    assert!(compat.total_contacts > 10, "compat scenario must collide");
    assert!(
        compat.total_rams > 0 && compat.total_damage > 0,
        "compat must ram"
    );
    assert!(default.total_contacts > 10, "default scenario must collide");
    assert_ne!(compat.run_hash, default.run_hash, "compat and default diverge");

    assert_eq!(
        format!("{:016x}", compat.run_hash),
        fixture_kv("compat.run_hash"),
        "compat.run_hash moved"
    );
    assert_eq!(
        format!("{:016x}", compat.ticks_120),
        fixture_kv("compat.t120"),
        "compat.t120 moved"
    );
    assert_eq!(
        format!("{:016x}", compat.ticks_360),
        fixture_kv("compat.t360"),
        "compat.t360 moved"
    );
    assert_eq!(
        format!("{:016x}", compat.ticks_600),
        fixture_kv("compat.t600"),
        "compat.t600 moved"
    );
    assert_eq!(
        format!("{:016x}", default.run_hash),
        fixture_kv("default.run_hash"),
        "default.run_hash moved"
    );
    assert_eq!(
        format!("{:016x}", default.ticks_120),
        fixture_kv("default.t120"),
        "default.t120 moved"
    );
    assert_eq!(
        format!("{:016x}", default.ticks_360),
        fixture_kv("default.t360"),
        "default.t360 moved"
    );
    assert_eq!(
        format!("{:016x}", default.ticks_600),
        fixture_kv("default.t600"),
        "default.t600 moved"
    );
}

/// Line-oriented trace record format for verifying external per-tick disc-pass traces bit for bit.
#[derive(Debug, PartialEq, Eq)]
struct TraceSample {
    tick: u32,
    id: u32,
    pos_bits: [u32; 3],
    vel_bits: [u32; 3],
}

fn parse_trace_samples(text: &str) -> Vec<TraceSample> {
    let mut out = Vec::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some(rest) = line.strip_prefix("body=") else {
            continue;
        };
        let parts: Vec<&str> = rest.split('_').collect();
        assert_eq!(parts.len(), 8, "expected tick_id_px_py_pz_vx_vy_vz: {line}");
        let hex = |s: &str| u32::from_str_radix(s, 16).expect("hex u32");
        out.push(TraceSample {
            tick: parts[0].parse().expect("tick"),
            id: parts[1].parse().expect("id"),
            pos_bits: [hex(parts[2]), hex(parts[3]), hex(parts[4])],
            vel_bits: [hex(parts[5]), hex(parts[6]), hex(parts[7])],
        });
    }
    out
}

#[test]
fn external_trace_fixture_parser_verifies_exact_bits() {
    let mut fleet = HoverFleet::new(vec![FleetHull::new(HoverParams::DEFAULT_HULL, 2.0, 1.0)]);
    let mut a = HoverBody::new([0.0, 0.0, 0.0]);
    a.state.velocity = [20.0, 0.0, 0.0];
    let b = HoverBody::new([4.0, 0.0, 0.0]);
    fleet.push(a, 0);
    fleet.push(b, 0);
    let colliders = [HullDiscCollider {
        radius_m: 2.5,
        mass_kg: 20_000.0,
        role: DiscRole::Hull,
        anchor: false,
    }];
    let setup = HoverDiscSetup {
        colliders: &colliders,
        ..HoverDiscSetup::compat_fixture()
    };
    let mut scratch = HoverDiscScratch::default();
    let mut out = HoverDiscOutput::default();
    fleet
        .resolve_disc_contacts_with(
            LibmBare,
            &setup,
            &mut [],
            &mut scratch,
            &mut |_, _| true,
            &mut |_, _| true,
            &mut out,
        )
        .expect("valid");
    let mut trace_text = String::from("# sample per-tick disc trace\n");
    for (slot, body) in fleet.bodies().iter().enumerate() {
        let p = body.pos.map(f32::to_bits);
        let v = body.state.velocity.map(f32::to_bits);
        trace_text.push_str(&format!(
            "body=1_{}_{:08x}_{:08x}_{:08x}_{:08x}_{:08x}_{:08x}\n",
            slot + 1,
            p[0],
            p[1],
            p[2],
            v[0],
            v[1],
            v[2],
        ));
    }
    let parsed = parse_trace_samples(&trace_text);
    assert_eq!(parsed.len(), 2);
    assert_eq!(parsed[0].pos_bits, fleet.body(0).pos.map(f32::to_bits));
    assert_eq!(parsed[0].vel_bits, fleet.body(0).state.velocity.map(f32::to_bits));
    assert_eq!(parsed[1].pos_bits, fleet.body(1).pos.map(f32::to_bits));
    assert_eq!(parsed[1].vel_bits, fleet.body(1).state.velocity.map(f32::to_bits));
}
