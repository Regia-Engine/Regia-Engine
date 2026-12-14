// SPDX-License-Identifier: MPL-2.0
//! C13 `disc_contact_matches_oracle`: the disc push's compat preset
//! ([`DiscPushParams::compat_fixture`], [`ResponseRule::Legacy`], [`LibmBare`]) against the oracle
//! copy of a partner game's pair pass and crush test, on 100,000 seeded scenes of 2 to 64 bodies.
//!
//! Every scene mixes hulls, foot characters, buildings and wrecks, parked hulls and mobile anchors,
//! airborne bodies, bodies in a covered passage, radii from 0.35 m to 12 m, coincident centers,
//! exact touches, zeros of both signs and subnormal offsets. Positions, velocities and every record
//! field are compared with `to_bits`.

#[path = "../oracle/disc_contact.rs"]
mod oracle;

use oracle::{OracleClass, OracleEntity};
use regia_phys_core::LibmBare;
use regia_phys_core::arena::EntityId;
use regia_phys_core::collide::response::{
    BodyLayers, ContactRecord, DiscBody, DiscPushParams, DiscPushSolver, DiscRole, ResponseRule, sort_records,
};
use regia_phys_core::linalg::Vec3;

use crate::SplitMix64;

const SCENES: u32 = 100_000;

struct Gen(SplitMix64);

impl Gen {
    fn u(&mut self, n: u64) -> u64 {
        self.0.next_u64() % n
    }
    fn chance(&mut self, per_256: u64) -> bool {
        self.u(256) < per_256
    }
    /// Uniform in `[lo, hi)`.
    fn f(&mut self, lo: f32, hi: f32) -> f32 {
        let t = (self.0.next_u64() >> 40) as f32 / (1u64 << 24) as f32;
        lo + (hi - lo) * t
    }
    /// A velocity component: mostly ordinary, sometimes zero of either sign, a subnormal or large.
    fn speed(&mut self) -> f32 {
        match self.u(16) {
            0 => 0.0,
            1 => -0.0,
            2 => f32::from_bits(1 + self.u(0x7f_ffff) as u32),
            3 => self.f(-160.0, 160.0),
            _ => self.f(-25.0, 25.0),
        }
    }
}

fn scene(seed: u64) -> Vec<OracleEntity> {
    let mut g = Gen(SplitMix64::new(seed));
    let n = 2 + g.u(63) as usize;
    let extent = 2.0 + (n as f32) * g.f(0.2, 1.5);
    let mut id = g.u(8) as u32;
    let mut out: Vec<OracleEntity> = Vec::with_capacity(n);
    for _ in 0..n {
        id += 1 + g.u(3) as u32;
        let class_roll = g.u(16);
        let (class, is_foot) = match class_roll {
            0..=7 => (OracleClass::Unit, false),
            8..=10 => (OracleClass::Unit, true),
            11..=12 => (OracleClass::Building, false),
            _ => (OracleClass::Debris, false),
        };
        let hull = class == OracleClass::Unit && !is_foot;
        let radius = match (class, is_foot) {
            (_, true) => 0.35,
            (OracleClass::Building, _) => g.f(3.0, 12.0),
            (OracleClass::Debris, _) => g.f(0.3, 3.0),
            _ => {
                if g.chance(64) {
                    2.5
                } else {
                    g.f(0.5, 6.0)
                }
            }
        };
        let mut position = [g.f(-extent, extent), 0.0, g.f(-extent, extent)];
        let underground = g.chance(40);
        position[1] = if underground {
            g.f(-34.0, -22.0)
        } else if g.chance(48) {
            g.f(-3.0, 20.0)
        } else {
            0.0
        };
        if let Some(prev) = out.last().filter(|_| g.chance(20)) {
            match g.u(4) {
                // Coincident center on the ground plane.
                0 => {
                    position[0] = prev.position[0];
                    position[2] = prev.position[2];
                }
                // Exact touch along x.
                1 => {
                    position[0] = prev.position[0] + (prev.radius + radius);
                    position[2] = prev.position[2];
                }
                // A subnormal offset.
                2 => {
                    position[0] = prev.position[0] + f32::from_bits(1 + g.u(0x7f_ffff) as u32);
                    position[2] = prev.position[2];
                }
                // Zeros of both signs.
                _ => {
                    position[0] = if g.chance(128) { 0.0 } else { -0.0 };
                    position[2] = if g.chance(128) { 0.0 } else { -0.0 };
                }
            }
        }
        let moving = matches!(class, OracleClass::Unit);
        let velocity = if moving {
            [
                g.speed(),
                if g.chance(64) { g.f(-5.0, 5.0) } else { 0.0 },
                g.speed(),
            ]
        } else {
            [0.0, 0.0, 0.0]
        };
        out.push(OracleEntity {
            entity_id: id,
            class,
            is_foot,
            anchor: hull && g.chance(16),
            parked: hull && g.chance(32),
            airborne: moving && g.chance(48),
            fresh: is_foot && g.chance(64),
            enters: hull && g.chance(64),
            underground,
            tall_chunk: class == OracleClass::Debris && g.chance(64),
            position,
            velocity,
            radius,
        });
    }
    out
}

fn disc_body(e: &OracleEntity) -> DiscBody {
    let role = match (e.class, e.is_foot) {
        (OracleClass::Building, _) => DiscRole::Building,
        (OracleClass::Debris, _) => DiscRole::Wreck,
        (OracleClass::Unit, true) => DiscRole::Foot,
        (OracleClass::Unit, false) => DiscRole::Hull,
    };
    DiscBody {
        id: EntityId {
            index: e.entity_id,
            generation: 0,
        },
        pos: e.position,
        vel: e.velocity,
        radius: e.radius,
        role,
        parked: e.parked,
        anchor: e.anchor,
        airborne: e.airborne,
        tall: e.class == OracleClass::Building || e.tall_chunk,
        layer: u32::from(e.underground),
        layers: BodyLayers::ALL,
        age_ticks: 0,
    }
}

fn id(e: &OracleEntity) -> EntityId {
    EntityId {
        index: e.entity_id,
        generation: 0,
    }
}

fn pair_records(entities: &[OracleEntity], pairs: &[oracle::OraclePair]) -> Vec<ContactRecord> {
    let mut out: Vec<ContactRecord> = pairs
        .iter()
        .map(|p| {
            let (a, b) = (id(&entities[p.ia]), id(&entities[p.ib]));
            let (lo, hi, normal) = if a <= b {
                (a, b, Vec3::new(p.nx, 0.0, p.nz))
            } else {
                (b, a, Vec3::new(-p.nx, 0.0, -p.nz))
            };
            ContactRecord {
                a: lo,
                b: hi,
                normal,
                point: Vec3::new(p.point[0], p.point[1], p.point[2]),
                penetration: p.overlap,
                closing_speed: if p.closing > 0.0 { p.closing } else { 0.0 },
                normal_impulse: 0.0,
            }
        })
        .collect();
    sort_records(&mut out);
    out
}

fn crush_records(entities: &[OracleEntity], hits: &[(usize, usize, f32)]) -> Vec<ContactRecord> {
    let mut out: Vec<ContactRecord> = hits
        .iter()
        .map(|&(h, f, speed)| {
            let (a, b) = (id(&entities[h]), id(&entities[f]));
            let (lo, hi) = if a <= b { (a, b) } else { (b, a) };
            let p = entities[f].position;
            ContactRecord {
                a: lo,
                b: hi,
                normal: Vec3::ZERO,
                point: Vec3::new(p[0], p[1], p[2]),
                penetration: 0.0,
                closing_speed: speed,
                normal_impulse: 0.0,
            }
        })
        .collect();
    sort_records(&mut out);
    out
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

fn vec_bits(v: [f32; 3]) -> [u32; 3] {
    v.map(f32::to_bits)
}

/// The game rule the oracle keeps inline and the solver takes as its callback: a fresh foot
/// character never meets a parked hull, and a hull a building lets in never meets that building.
fn allow_like_game<'a>(entities: &'a [OracleEntity]) -> impl FnMut(&DiscBody, &DiscBody) -> bool + 'a {
    let lookup = move |b: &DiscBody| {
        let i = entities.partition_point(|e| e.entity_id < b.id.index);
        &entities[i]
    };
    move |a: &DiscBody, b: &DiscBody| {
        let (ea, eb) = (lookup(a), lookup(b));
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
    }
}

/// The crush side rule of the scenes: a hull spares a foot character whose id shares its id's
/// lowest two bits.
fn spares(hull: u32, foot: u32) -> bool {
    hull & 3 == foot & 3
}

#[test]
fn disc_contact_matches_oracle() {
    let params = DiscPushParams::compat_fixture();
    assert_eq!(params.rule, ResponseRule::Legacy);
    let solver = DiscPushSolver::new(LibmBare);
    let (mut pushed_total, mut crushed_total) = (0usize, 0usize);
    for s in 0..SCENES {
        let seed = 0xd15c_0000_0000_0000 ^ u64::from(s);
        let entities = scene(seed);
        let mut bodies: Vec<DiscBody> = entities.iter().map(disc_body).collect();

        let mut expected = entities.clone();
        let pairs = oracle::resolve_entity_collisions(&mut expected);
        let expected_records = pair_records(&entities, &pairs);

        let mut records = Vec::new();
        let mut allow = allow_like_game(&entities);
        solver.step(&params, &mut bodies, &mut allow, &mut records);

        for (k, (body, e)) in bodies.iter().zip(&expected).enumerate() {
            assert_eq!(
                vec_bits(body.pos),
                vec_bits(e.position),
                "scene {s} body {k} position"
            );
            assert_eq!(
                vec_bits(body.vel),
                vec_bits(e.velocity),
                "scene {s} body {k} velocity"
            );
        }
        assert_eq!(records.len(), expected_records.len(), "scene {s} record count");
        for (k, (r, x)) in records.iter().zip(&expected_records).enumerate() {
            assert_eq!(record_bits(r), record_bits(x), "scene {s} record {k}");
        }
        pushed_total += records.len();

        let hits = oracle::crush_feet(&expected, &mut |h, f| spares(h.entity_id, f.entity_id));
        let expected_crush = crush_records(&expected, &hits);
        let mut crushed = Vec::new();
        solver.crush(
            &params,
            &bodies,
            &mut |h, f| !spares(h.id.index, f.id.index),
            &mut crushed,
        );
        assert_eq!(crushed.len(), expected_crush.len(), "scene {s} crush count");
        for (k, (r, x)) in crushed.iter().zip(&expected_crush).enumerate() {
            assert_eq!(record_bits(r), record_bits(x), "scene {s} crush {k}");
        }
        crushed_total += crushed.len();
    }
    // The scenes exercise the pass: most of them push pairs, and crushes happen.
    assert!(pushed_total > SCENES as usize, "only {pushed_total} pushed pairs");
    assert!(crushed_total > 1000, "only {crushed_total} crushes");
}
