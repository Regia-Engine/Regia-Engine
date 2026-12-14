// SPDX-License-Identifier: MPL-2.0
//! Determinism of query-only shapes and complex query geometry: the optional QGEO snapshot section
//! appears only when used, a 600-step run with per-step ray results folded into the state hash is
//! pinned, and a mid-run snapshot round trip continues bit for bit.

use regia_phys_core::body::QueryGeometry;
use regia_phys_core::body::ShapeRole;
use regia_phys_core::geom::mesh::{Mesh, MeshDef};
use regia_phys_core::hash::{Mix, STATE_HASH_TAG, StateHash};
use regia_phys_core::query::unified::{
    BruteForceBodyBackend, EmptyStaticBackend, QueryFilter, RayInput, UnifiedQueryWorld,
};
use regia_phys_core::state;
use regia_phys_core::world_snapshot::{TAG_QUERY_GEOMETRY, WorldCommand, WorldCommandLog};
use regia_phys_core::{BodyDef, BodyType, Mode, Shape, ShapeDef, Vec3, World, WorldDef};

const DT: f32 = 1.0 / 60.0;
const STEPS: usize = 600;

/// Pinned hash of [`run`] over [`STEPS`] steps (x86_64 Linux and aarch64 under qemu-user).
///
/// ADR-15062. The previous constant was recorded on a revision that does not compile, so that
/// run cannot be replayed. This value is the featured scene under the `(R * I) * Rᵀ` world
/// inertia order.
const GOLDEN_RUN_HASH: u64 = 0x1783_3b00_55a9_cfa8;

fn frame(outer: f32, inner: f32) -> Shape {
    let vertices = [
        Vec3::new(-outer, 0.0, -outer),
        Vec3::new(-outer, 0.0, outer),
        Vec3::new(outer, 0.0, outer),
        Vec3::new(outer, 0.0, -outer),
        Vec3::new(-inner, 0.0, -inner),
        Vec3::new(-inner, 0.0, inner),
        Vec3::new(inner, 0.0, inner),
        Vec3::new(inner, 0.0, -inner),
    ];
    let mut indices = Vec::new();
    for k in 0..4u32 {
        let (o0, o1) = (k, (k + 1) % 4);
        let (i0, i1) = (4 + k, 4 + (k + 1) % 4);
        indices.extend_from_slice(&[o0, o1, i1, o0, i1, i0]);
    }
    Shape::mesh(Mesh::build(&MeshDef::new(&vertices, &indices)).expect("valid frame mesh"))
}

fn plain_world(mode: Mode) -> World {
    let mut w = World::new(WorldDef {
        mode,
        ..WorldDef::default()
    });
    let ground = BodyDef::new(
        BodyType::Static,
        Vec3::new(0.0, -0.5, 0.0),
        ShapeDef::new(Shape::cuboid(30.0, 0.5, 30.0)),
    );
    w.create_body(&ground).expect("ground");
    for i in 0..6 {
        let ball = BodyDef::new(
            BodyType::Dynamic,
            Vec3::new(-10.0 + 4.0 * i as f32, 3.0 + 0.5 * i as f32, 0.1 * i as f32),
            ShapeDef::new(Shape::sphere(Vec3::ZERO, 0.3)),
        );
        w.create_body(&ball).expect("ball");
    }
    w
}

/// The commands that build the featured scene: [`plain_world`] plus 10 query-only shapes and 5
/// complex statics the balls land on.
fn featured_commands() -> Vec<WorldCommand> {
    let mut out = Vec::new();
    for i in 0..5 {
        let mut def = BodyDef::new(
            BodyType::Static,
            Vec3::new(-10.0 + 5.0 * i as f32, 0.5, 0.0),
            ShapeDef::new(Shape::cuboid(1.0, 0.25, 1.0)),
        );
        def.shape.query_geometry = Some(frame(1.0, 0.4));
        out.push(WorldCommand::CreateBody(Box::new(def)));
    }
    for i in 0..10 {
        let kind = match i % 3 {
            0 => BodyType::Static,
            1 => BodyType::Kinematic,
            _ => BodyType::Dynamic,
        };
        let mut def = BodyDef::new(
            kind,
            Vec3::new(-9.0 + 2.0 * i as f32, 1.0, 1.0),
            ShapeDef::new(Shape::cuboid(0.6, 0.6, 0.6)),
        );
        def.shape.role = ShapeRole::QueryOnly;
        def.gravity_scale = 0.0;
        if kind == BodyType::Kinematic {
            def.linear_velocity = Vec3::new(0.0, 0.0, 0.25);
        }
        out.push(WorldCommand::CreateBody(Box::new(def)));
    }
    out
}

fn featured_world(mode: Mode) -> World {
    let mut w = plain_world(mode);
    for c in featured_commands() {
        c.apply(&mut w).expect("featured command");
    }
    w
}

/// Fold one step's world hash and the hits of a ray fan under both geometries.
fn fold_step(acc: u64, w: &World) -> u64 {
    let mut mix = Mix::new(acc);
    w.hash_into(&mut mix);
    let statics = EmptyStaticBackend;
    let bodies = BruteForceBodyBackend::new(w);
    let q = UnifiedQueryWorld::new(&statics, &bodies);
    for geometry in [QueryGeometry::Simple, QueryGeometry::Complex] {
        let filter = QueryFilter {
            geometry,
            ..QueryFilter::ALL
        };
        for k in 0..12 {
            let x = -11.0 + 2.0 * k as f32;
            let ray = RayInput::segment(Vec3::new(x, 6.0, 0.15), Vec3::new(x + 0.3, -1.0, 0.85));
            let hits = q.ray_cast_all(ray, &filter, w.def().mode);
            mix.u64(hits.len() as u64);
            for h in &hits {
                h.hash_into(&mut mix);
            }
        }
    }
    mix.finish()
}

fn run(w: &mut World, steps: usize, mut acc: u64) -> u64 {
    for _ in 0..steps {
        w.step(DT);
        acc = fold_step(acc, w);
    }
    acc
}

fn contains_tag(bytes: &[u8], tag: [u8; 4]) -> bool {
    bytes.windows(4).any(|win| win == tag)
}

#[test]
fn plain_world_writes_no_query_section() {
    let mut w = plain_world(Mode::Strict);
    w.step(DT);
    let bytes = w.save_snapshot().expect("save");
    assert!(
        !contains_tag(&bytes, TAG_QUERY_GEOMETRY),
        "a plain world wrote the QGEO section"
    );
    let mut f = featured_world(Mode::Strict);
    f.step(DT);
    let bytes = f.save_snapshot().expect("save");
    assert!(
        contains_tag(&bytes, TAG_QUERY_GEOMETRY),
        "a featured world lacks the QGEO section"
    );
    let (_, restored) = World::restore_with_mode(&bytes, Mode::Strict).expect("restore");
    assert_eq!(restored.query_only_shape_count(), 10);
    assert_eq!(restored.complex_query_shape_count(), 5);
    assert_eq!(restored.state_hash(), f.state_hash());
}

#[test]
fn query_body_def_commands_round_trip() {
    let mut log = WorldCommandLog::new();
    for c in featured_commands() {
        log.push(0, c).expect("push");
    }
    let bytes = state::snapshot(&log, 0).expect("save log");
    let (_, back) = state::restore::<WorldCommandLog>(&bytes).expect("load log");
    // Mesh BVH nodes are derived and rebuilt on load, so compare the canonical encoding and the
    // hash rather than `PartialEq` on the definitions.
    assert_eq!(back.entries().len(), log.entries().len());
    assert_eq!(state::snapshot(&back, 0).expect("re-save log"), bytes);
    assert_eq!(back.state_hash(), log.state_hash());
    // Replaying the log builds the same featured world.
    let mut replayed = plain_world(Mode::Strict);
    for entry in back.entries() {
        entry.command.apply(&mut replayed).expect("replay");
    }
    assert_eq!(replayed.state_hash(), featured_world(Mode::Strict).state_hash());
    // A log without query body defs keeps its bytes: the definition differs only in role.
    let plain = |role| {
        let mut def = BodyDef::new(
            BodyType::Static,
            Vec3::ZERO,
            ShapeDef::new(Shape::cuboid(1.0, 1.0, 1.0)),
        );
        def.shape.role = role;
        let mut log = WorldCommandLog::new();
        log.push(0, WorldCommand::CreateBody(Box::new(def)))
            .expect("push");
        state::snapshot(&log, 0).expect("save log")
    };
    assert_ne!(plain(ShapeRole::Solid), plain(ShapeRole::QueryOnly));
}

#[test]
fn query_geometry_golden_run() {
    let mut strict = featured_world(Mode::Strict);
    let mut fast = featured_world(Mode::Fast);
    let a = run(&mut strict, STEPS, STATE_HASH_TAG);
    let b = run(&mut fast, STEPS, STATE_HASH_TAG);
    assert_eq!(a, b, "Strict and Fast diverged");
    assert_eq!(a, GOLDEN_RUN_HASH, "query-geometry run hash moved: got {a:#018x}");
}

#[test]
fn query_geometry_snapshot_round_trip_mid_run() {
    let mut w = featured_world(Mode::Strict);
    let acc = run(&mut w, STEPS / 2, STATE_HASH_TAG);
    let bytes = w.save_snapshot().expect("save");
    let (_, mut restored) = World::restore_with_mode(&bytes, Mode::Strict).expect("restore");
    assert_eq!(
        restored.save_snapshot().expect("save again"),
        bytes,
        "re-saved bytes differ"
    );
    let a = run(&mut w, STEPS / 2, acc);
    let b = run(&mut restored, STEPS / 2, acc);
    assert_eq!(a, b, "restored run diverged");
    assert_eq!(
        w.save_snapshot().expect("save"),
        restored.save_snapshot().expect("save")
    );
}
