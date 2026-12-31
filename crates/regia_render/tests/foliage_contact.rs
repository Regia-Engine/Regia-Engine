// SPDX-License-Identifier: MPL-2.0
//! Spec 141 § 6.8 and § 4.5 contact bars through the ECS run time (ADR-11019): the pusher and
//! contact budgets rank players first, a contact on a plant without a T2 slot is a T1 modal force
//! or a T0 impulse event (it still deflects and rings down), and the CPU contact list is
//! deterministic. Plants are the exact rigid-stem model (`contact::rigid_stem_plant`), so no cook
//! is needed.

use std::sync::Arc;

use regia_app::prelude::*;
use regia_core::math::Vec3;
use regia_render::Camera;
use regia_render::foliage_dynamics::FoliageDynamicsState;
use regia_render::foliage_dynamics::config::default_tier;
use regia_render::foliage_dynamics::contact::{
    FoliageContactState, FoliagePusher, FoliagePushers, FoliageSyntheticPushers, PusherCapsule, PusherDrive,
    PusherRank, RigidStem, rigid_stem_plant,
};
use regia_render::foliage_dynamics::system::FoliageDynamicsRuntime;
use regia_render::foliage_dynamics::{
    FoliageDynamics, FoliageDynamicsPlugin, FoliagePlantModel, PlantDynamics,
};
use regia_render::{JointMatrix, SkinJoints};
use regia_scene::propagate::propagate_transforms;
use regia_scene::{GlobalTransform, Transform};

/// The three 1 m stems of [`bush`] around its root.
fn bush_stems() -> Vec<RigidStem> {
    (0..3)
        .map(|i| {
            let a = std::f32::consts::TAU * i as f32 / 3.0;
            RigidStem {
                root: [0.05 * a.cos(), 0.0, 0.05 * a.sin()],
                tip: [0.2 * a.cos(), 1.0, 0.2 * a.sin()],
                radius_m: 0.015,
                mass_kg: 0.4,
                stiffness: 30.0,
            }
        })
        .collect()
}

/// A bush of three 1 m stems around its root.
fn bush() -> PlantDynamics {
    rigid_stem_plant(&bush_stems(), 0.08, 1.2)
}

fn app_with(budget: impl Fn(&mut regia_render::foliage_dynamics::config::FoliageTierBudget)) -> App {
    let mut app = App::new();
    app.add_systems(PostUpdate, propagate_transforms);
    let mut state = FoliageDynamicsState::default();
    let mut row = default_tier("desktop_high").expect("tier");
    budget(&mut row);
    state.config.tiers.push(row);
    app.insert_resource(state);
    app.add_plugins(FoliageDynamicsPlugin);
    regia_app::enable_fixed_step(&mut app, 60.0);
    app.world_mut().spawn((
        Transform::default(),
        GlobalTransform::default(),
        Camera::default(),
    ));
    app
}

fn spawn_plant(app: &mut App, model: &Arc<PlantDynamics>, at: Vec3) -> Entity {
    app.world_mut()
        .spawn((
            Transform::from_translation(at),
            GlobalTransform(regia_core::math::Affine3A::from_translation(at)),
            FoliageDynamics {
                plant: "plants/bush.plantdyn.bin".into(),
                ..FoliageDynamics::default()
            },
            FoliagePlantModel(Arc::clone(model)),
        ))
        .id()
}

/// A walking capsule (r 0.3 m) at `at` moving along +x.
fn walker(key: u64, rank: PusherRank, at: Vec3, speed: f32) -> FoliagePusher {
    FoliagePusher {
        key,
        rank,
        drive: PusherDrive::Driven,
        capsules: vec![PusherCapsule::new(
            at + Vec3::new(0.0, 0.3, 0.0),
            at + Vec3::new(0.0, 1.5, 0.0),
            0.3,
        )],
        velocity: Vec3::new(speed, 0.0, 0.0),
        center: at + Vec3::new(0.0, 0.9, 0.0),
        mass_kg: 70.0,
        strength: 1.0,
        gameplay: rank != PusherRank::Body,
        ..FoliagePusher::default()
    }
}

fn offer(app: &mut App, pushers: Vec<FoliagePusher>) {
    app.world_mut().resource_mut::<FoliagePushers>().pushers = pushers;
}

/// The signed sway of a plant's first stem: the palette's rotation part `R[0][1]` (sin of the
/// bend about z for a small bend) plus `R[2][1]`.
fn sway(app: &App, plant: Entity) -> f32 {
    let Some(skin) = app.world().get::<SkinJoints>(plant) else {
        return 0.0;
    };
    let m: &JointMatrix = &skin.palette[0];
    m.m[0][1] + m.m[2][1]
}

#[test]
fn contact_budget_ranks_players_first() {
    // Two pushers and one T2 plant allowed; four pushers and three plants offered.
    let mut app = app_with(|b| {
        b.pushers = 2;
        b.t2_plants = 1;
    });
    let model = Arc::new(bush());
    let plants: Vec<Entity> = (0..3)
        .map(|i| spawn_plant(&mut app, &model, Vec3::new(10.0 * i as f32, 0.0, -5.0)))
        .collect();
    // A player at the far plant, a near body at the first, an AI character at the middle one, a
    // second body at the far one.
    let pushers = vec![
        walker(1, PusherRank::Body, Vec3::new(-0.1, 0.0, -5.0), 1.0),
        walker(2, PusherRank::Player, Vec3::new(19.9, 0.0, -5.0), 1.0),
        walker(3, PusherRank::Character, Vec3::new(9.9, 0.0, -5.0), 1.0),
        walker(4, PusherRank::Body, Vec3::new(20.1, 0.0, -5.0), 1.0),
    ];
    offer(&mut app, pushers);
    app.update();
    let state = app.world().resource::<FoliageDynamicsState>();
    let contacts = app.world().resource::<FoliageContactState>();
    let rt = app.world().resource::<FoliageDynamicsRuntime>();
    println!("counts {:?}, ranked {:?}", state.counts, contacts.ranked);
    assert_eq!(
        contacts.ranked,
        vec![2, 3],
        "players first, then characters, under the budget"
    );
    assert_eq!(state.counts.pushers, 2);
    assert_eq!(state.counts.dropped_pushers, 2);
    assert_eq!(state.counts.contacts, 2, "the kept pushers each touch one plant");
    assert_eq!(state.counts.t2, 1);
    assert_eq!(
        state.counts.dropped_contacts, 1,
        "the contact without a T2 slot is counted"
    );
    assert!(rt.is_t2(plants[2]), "the player's plant keeps full contact");
    assert!(
        !rt.is_t2(plants[1]) && rt.is_t1(plants[1]),
        "the character's plant takes the T1 modal force"
    );
    let t1_contact = contacts
        .contacts
        .iter()
        .find(|c| c.pusher == 3)
        .expect("character contact");
    assert_eq!(t1_contact.tier, 1);
    let t2_contact = contacts
        .contacts
        .iter()
        .find(|c| c.pusher == 2)
        .expect("player contact");
    assert_eq!(t2_contact.tier, 2);
}

/// Walks a capsule past one bush for `ticks` frames and returns the sway trace.
fn walk_trace(app: &mut App, plant: Entity, ticks: usize) -> Vec<f32> {
    let mut trace = Vec::new();
    for i in 0..ticks {
        let x = -1.0 + 1.5 * (i as f32) / 60.0;
        if x < 1.0 {
            offer(
                app,
                vec![walker(7, PusherRank::Player, Vec3::new(x, 0.0, -5.25), 1.5)],
            );
        }
        app.update();
        trace.push(sway(app, plant));
    }
    trace
}

/// The peak of `trace` and its zero crossings above 5 % of the peak after index `from`: sign
/// alternations between successive extrema whose magnitude passes 5 % of the peak.
fn rings_down(trace: &[f32], from: usize) -> (f32, usize) {
    let peak = trace.iter().fold(0.0f32, |a, v| a.max(v.abs()));
    let tail = &trace[from.min(trace.len())..];
    let extrema: Vec<f32> = (1..tail.len().saturating_sub(1))
        .filter(|&i| tail[i].abs() >= tail[i - 1].abs() && tail[i].abs() > tail[i + 1].abs())
        .map(|i| tail[i])
        .filter(|v| v.abs() > 0.05 * peak)
        .collect();
    let crossings = extrema
        .windows(2)
        .filter(|w| w[0].signum() != w[1].signum())
        .count();
    (peak, crossings)
}

#[test]
fn t0_contact_is_an_impulse() {
    // T2 budget 0: the contact is a T1 modal contact force.
    let mut app = app_with(|b| b.t2_plants = 0);
    let model = Arc::new(bush());
    let plant = spawn_plant(&mut app, &model, Vec3::new(0.0, 0.0, -5.0));
    let trace = walk_trace(&mut app, plant, 360);
    let (peak, crossings) = rings_down(&trace, 70);
    println!("T1 path: peak {peak:.4}, zero crossings after the pass {crossings}");
    assert!(peak > 1e-3, "the T1 plant deflects");
    assert!(crossings >= 3, "and rings down ({crossings} crossings)");
    assert_eq!(app.world().resource::<FoliageDynamicsState>().counts.t2, 0);
    // T2 and T1 budgets 0 (a backend without compute): an impulse event on the T0 plant.
    let mut app = app_with(|b| {
        b.t2_plants = 0;
        b.t1_plants = 0;
    });
    let plant = spawn_plant(&mut app, &model, Vec3::new(0.0, 0.0, -5.0));
    let trace = walk_trace(&mut app, plant, 360);
    let (peak, crossings) = rings_down(&trace, 70);
    let rt = app.world().resource::<FoliageDynamicsRuntime>();
    println!(
        "T0 path: peak {peak:.4}, zero crossings {crossings}, regions with events {}",
        rt.events().region_count()
    );
    assert!(!rt.is_t1(plant), "the plant stays T0");
    assert!(
        rt.events().region_count() >= 1,
        "the contact became an impulse event"
    );
    assert!(peak > 1e-3, "the T0 plant deflects");
    assert!(crossings >= 3, "and rings down ({crossings} crossings)");
}

#[test]
fn contact_is_deterministic() {
    let run = || {
        let mut app = app_with(|_| {});
        let model = Arc::new(bush());
        let plants: Vec<Entity> = (0..4)
            .map(|i| spawn_plant(&mut app, &model, Vec3::new(0.7 * i as f32, 0.0, -5.0)))
            .collect();
        let mut lists = Vec::new();
        for i in 0..120 {
            let x = -1.0 + 1.5 * (i as f32) / 60.0;
            offer(
                &mut app,
                vec![
                    walker(1, PusherRank::Player, Vec3::new(x, 0.0, -5.1), 1.5),
                    walker(2, PusherRank::Character, Vec3::new(3.0 - x, 0.0, -4.9), 1.5),
                ],
            );
            app.update();
            let c = app.world().resource::<FoliageContactState>();
            lists.push((c.cpu_contacts.clone(), c.contacts.clone()));
        }
        let q: Vec<Vec<u32>> = {
            let rt = app.world().resource::<FoliageDynamicsRuntime>();
            plants
                .iter()
                .map(|p| rt.plant_q(*p).iter().map(|v| v.to_bits()).collect())
                .collect()
        };
        (lists, q)
    };
    let (a, qa) = run();
    let (b, qb) = run();
    assert!(
        a.iter().any(|(cpu, _)| !cpu.is_empty()),
        "the walk produced CPU contacts"
    );
    let bits = |l: &[(
        Vec<regia_render::foliage_dynamics::contact::FoliageContactRecord>,
        Vec<regia_render::foliage_dynamics::contact::FoliageContactRecord>,
    )]|
     -> Vec<u32> {
        l.iter()
            .flat_map(|(cpu, all)| cpu.iter().chain(all))
            .flat_map(|r| {
                [
                    r.depth_m.to_bits(),
                    r.point[0].to_bits(),
                    r.point[1].to_bits(),
                    r.point[2].to_bits(),
                    r.force_n[0].to_bits(),
                    r.force_n[2].to_bits(),
                    u32::from(r.bone),
                    u32::from(r.tier),
                    r.pusher as u32,
                    r.plant as u32,
                ]
            })
            .collect()
    };
    assert_eq!(bits(&a), bits(&b), "the same CPU contact list bit for bit");
    assert_eq!(qa, qb, "the same modal state bit for bit");
}

/// The largest bend of any of a plant's stems: `|R[0][1]| + |R[2][1]|` of each palette entry.
fn largest_sway(app: &App, plant: Entity) -> f32 {
    app.world().get::<SkinJoints>(plant).map_or(0.0, |skin| {
        skin.palette
            .iter()
            .map(|m| m.m[0][1].abs() + m.m[2][1].abs())
            .fold(0.0, f32::max)
    })
}

/// Spec 141 § 6.3 item 2: "a pusher at rest holds its penetration (a character standing in a
/// bush keeps it parted)". A walker steps into the bush and stands there for 5 s: the stem stays
/// bent the whole time (no creep back into the capsule, residual under 1 cm), then springs back
/// once the walker backs out.
#[test]
fn a_standing_pusher_keeps_the_bush_parted() {
    let mut app = app_with(|_| {});
    let model = Arc::new(bush());
    let at = Vec3::new(0.0, 0.0, -5.0);
    let plant = spawn_plant(&mut app, &model, at);
    let (start, stop) = (-1.0f32, -0.3f32);
    let speed = 1.0f32;
    let mut x = start;
    let mut held = Vec::new();
    let mut worst_residual = 0.0f32;
    // Walk in (+x), stand 300 ticks, back out (−x).
    for frame in 0..900 {
        let (pos, v) = if x < stop && frame < 200 {
            x = (x + speed / 60.0).min(stop);
            (x, speed)
        } else if frame < 342 {
            (stop, 0.0)
        } else if frame < 402 {
            x -= speed / 60.0;
            (x, -speed)
        } else {
            (-3.0, 0.0)
        };
        let mut w = walker(1, PusherRank::Player, at + Vec3::new(pos, 0.0, 0.0), 0.0);
        w.velocity = Vec3::new(v, 0.0, 0.0);
        offer(&mut app, vec![w]);
        app.update();
        let state = app.world().resource::<FoliageContactState>();
        for d in &state.debug {
            worst_residual = worst_residual.max(d.residual_m);
        }
        if (60..342).contains(&frame) {
            held.push(largest_sway(&app, plant));
        }
    }
    let first = held.first().copied().unwrap_or(0.0);
    let least = held.iter().copied().fold(f32::INFINITY, f32::min);
    let last_sway = largest_sway(&app, plant);
    println!(
        "held sway: first {first:.4}, least {least:.4}, last {:.4}; worst residual {worst_residual:.4} m; after backing out {last_sway:.6}",
        held.last().copied().unwrap_or(0.0)
    );
    assert!(first > 0.05, "the walker parts the bush ({first})");
    assert!(
        least > 0.8 * first,
        "the bush stays parted while the walker stands ({least} vs {first})"
    );
    assert!(
        worst_residual < 0.01,
        "no creep back into the walker ({worst_residual} m)"
    );
    assert!(
        last_sway < 0.05 * first,
        "it springs back after the walker leaves ({last_sway})"
    );
}

/// A frame that integrates no tick (a paused host serving agent requests between `play.step`
/// batches) keeps the last integrated tick's contacts, T2 debug and tick, as documented on
/// `FoliageContactState`; its reactions are empty, since each reaction is an impulse applied once
/// per handled tick. The next integrated tick replaces the contact list again.
#[test]
fn a_zero_tick_frame_keeps_the_last_ticks_contacts() {
    let mut app = app_with(|_| {});
    let model = Arc::new(bush());
    let at = Vec3::new(0.0, 0.0, -5.0);
    spawn_plant(&mut app, &model, at);
    // Step into the bush and stand there for a few ticks.
    let mut x = -1.0f32;
    for _ in 0..60 {
        x = (x + 1.0 / 60.0).min(-0.3);
        offer(
            &mut app,
            vec![walker(1, PusherRank::Player, at + Vec3::new(x, 0.0, 0.0), 1.0)],
        );
        app.update();
    }
    let held = app.world().resource::<FoliageContactState>().clone();
    assert!(!held.contacts.is_empty(), "the walker touches the bush");
    assert!(!held.debug.is_empty(), "the touched plant is solved at T2");
    let standing = walker(1, PusherRank::Player, at + Vec3::new(x, 0.0, 0.0), 0.0);
    app.insert_resource(TimeUpdateStrategy::ManualDuration(std::time::Duration::ZERO));
    for frame in 0..3 {
        offer(&mut app, vec![standing.clone()]);
        app.update();
        let now = app.world().resource::<FoliageContactState>();
        assert_eq!(now.tick, held.tick, "frame {frame}: no tick was integrated");
        assert_eq!(
            now.contacts, held.contacts,
            "frame {frame}: the last tick's contacts stay"
        );
        assert_eq!(
            now.debug, held.debug,
            "frame {frame}: the last tick's T2 debug stays"
        );
        assert!(
            now.reactions.is_empty(),
            "frame {frame}: a frame without a tick applies no reaction"
        );
    }
    // The next integrated tick, with the walker gone, replaces the lists.
    app.insert_resource(TimeUpdateStrategy::ManualDuration(
        std::time::Duration::from_secs_f64(1.0 / 60.0),
    ));
    offer(
        &mut app,
        vec![walker(1, PusherRank::Player, at + Vec3::new(-3.0, 0.0, 0.0), 0.0)],
    );
    app.update();
    let after = app.world().resource::<FoliageContactState>();
    assert!(after.tick > held.tick, "the tick advances again");
    assert!(after.contacts.is_empty(), "the walker left: no contact");
}

#[test]
fn synthetic_pusher_moves_a_bush_and_expires() {
    let mut app = app_with(|_| {});
    let model = Arc::new(bush());
    let plant = spawn_plant(&mut app, &model, Vec3::new(0.0, 0.0, -5.0));
    let id = app
        .world_mut()
        .resource_mut::<FoliageSyntheticPushers>()
        .add(
            FoliagePusher {
                capsules: vec![PusherCapsule::sphere(Vec3::new(-0.6, 0.7, -5.0), 0.25)],
                velocity: Vec3::new(2.0, 0.0, 0.0),
                center: Vec3::new(-0.6, 0.7, -5.0),
                mass_kg: 70.0,
                strength: 1.0,
                ..FoliagePusher::default()
            },
            40,
        )
        .expect("room for a pusher");
    assert!(id >= FoliageSyntheticPushers::ID_BASE);
    let mut moved = 0.0f32;
    for _ in 0..60 {
        app.update();
        moved = moved.max(sway(&app, plant).abs());
    }
    assert!(moved > 1e-3, "the synthetic pusher moved the bush ({moved})");
    assert!(
        app.world()
            .resource::<FoliageSyntheticPushers>()
            .active
            .is_empty(),
        "it expired after its ticks"
    );
}

#[test]
fn record_contact_cpu_cost() {
    // Recorded, not asserted (a product measurement): the CPU contact stage with 64 pushers each
    // walking through its own bush (64 T2 plants) and 256 more plants out of reach.
    let mut app = app_with(|_| {});
    let model = Arc::new(bush());
    for i in 0..320 {
        let (x, z) = ((i % 32) as f32 * 3.0, (i / 32) as f32 * 3.0);
        spawn_plant(&mut app, &model, Vec3::new(x, 0.0, -5.0 - z));
    }
    let frames = 60;
    let mut total = std::time::Duration::ZERO;
    let mut t2 = 0;
    for f in 0..frames {
        let pushers = (0..64)
            .map(|i| {
                let (x, z) = ((i % 32) as f32 * 3.0, (i / 32) as f32 * 3.0);
                let dx = -1.0 + 1.5 * f as f32 / 60.0;
                walker(
                    100 + i as u64,
                    PusherRank::Character,
                    Vec3::new(x + dx, 0.0, -5.1 - z),
                    1.5,
                )
            })
            .collect();
        offer(&mut app, pushers);
        let start = std::time::Instant::now();
        app.update();
        total += start.elapsed();
        t2 = t2.max(app.world().resource::<FoliageDynamicsState>().counts.t2);
    }
    println!(
        "contact stage: 320 plants, 64 pushers, up to {t2} T2 plants: {:.3} ms per frame (whole foliage update, CPU)",
        total.as_secs_f64() * 1e3 / f64::from(frames)
    );
}

use regia_render::foliage_dynamics::VertexBinding;
use regia_render::foliage_dynamics::system::bind_plant_mesh;
use regia_render::{
    CpuMaterial, CpuMesh, ExtractedFrame, FrameRenderer, LabVertex, LodViewport, MeshRenderer, RenderDevice,
    extract_frame,
};

fn cross(a: [f32; 3], b: [f32; 3]) -> [f32; 3] {
    [
        a[1] * b[2] - a[2] * b[1],
        a[2] * b[0] - a[0] * b[2],
        a[0] * b[1] - a[1] * b[0],
    ]
}

fn normalized(v: [f32; 3]) -> [f32; 3] {
    let l = (v[0] * v[0] + v[1] * v[1] + v[2] * v[2]).sqrt().max(1e-9);
    v.map(|c| c / l)
}

/// The bush's stems as square prisms (`h` half width), each vertex bound to its stem's bone (bone
/// `i` is stem `i` in `rigid_stem_plant`).
fn bush_mesh(model: &mut PlantDynamics, stems: &[RigidStem], h: f32) -> CpuMesh {
    let mut vertices = Vec::new();
    let mut indices = Vec::new();
    let mut binding = Vec::new();
    for (i, s) in stems.iter().enumerate() {
        let d = normalized([s.tip[0] - s.root[0], s.tip[1] - s.root[1], s.tip[2] - s.root[2]]);
        let e1 = normalized(cross(d, [0.0, 0.0, 1.0]));
        let e2 = cross(d, e1);
        for k in 0..4 {
            let (c, sn) = [(1.0f32, 0.0f32), (0.0, 1.0), (-1.0, 0.0), (0.0, -1.0)][k];
            let n = [0, 1, 2].map(|j| c * e1[j] + sn * e2[j]);
            let u = cross(d, n);
            let base = vertices.len() as u32;
            for (su, end) in [(-1.0f32, s.root), (1.0, s.root), (1.0, s.tip), (-1.0, s.tip)] {
                let p = [0, 1, 2].map(|j| end[j] + h * (n[j] + su * u[j]));
                let v = if end == s.root { 0.0 } else { 1.0 };
                vertices.push(LabVertex::from_pos_normal_uv(p, n, [0.5 * (su + 1.0), v]));
                binding.push(VertexBinding {
                    bone: i as u16,
                    parent_weight: 0,
                });
            }
            indices.extend([base, base + 1, base + 2, base, base + 2, base + 3]);
        }
    }
    model.binding = binding;
    let mut mesh = CpuMesh { vertices, indices };
    bind_plant_mesh(&mut mesh, model);
    mesh
}

/// The bush, drawn, 2.8 m in front of the camera (its root 0.9 m below the eye), and the app that
/// renders it.
fn rendered_bush_app() -> (App, Entity) {
    let mut app = app_with(|_| {});
    app.init_resource::<ExtractedFrame>();
    app.insert_resource(LodViewport {
        width: 192,
        height: 144,
    });
    app.add_systems(Render, extract_frame);
    let mut cameras = app.world_mut().query::<&mut Camera>();
    for mut camera in cameras.iter_mut(app.world_mut()) {
        camera.exposure_ev = Some(13.0);
    }
    let stems = bush_stems();
    let mut model = rigid_stem_plant(&stems, 0.08, 1.2);
    let mesh = Arc::new(bush_mesh(&mut model, &stems, 0.03));
    let material = Arc::new(CpuMaterial {
        base_color: [0.3, 0.7, 0.2, 1.0],
        ..CpuMaterial::default()
    });
    let at = Vec3::new(0.0, -0.9, -2.8);
    let plant = app
        .world_mut()
        .spawn((
            Transform::from_translation(at),
            GlobalTransform(regia_core::math::Affine3A::from_translation(at)),
            MeshRenderer::new(mesh, material),
            FoliageDynamics {
                plant: "plants/bush.plantdyn.bin".into(),
                ..FoliageDynamics::default()
            },
            FoliagePlantModel(Arc::new(model)),
        ))
        .id();
    (app, plant)
}

/// The current frame at `width` × `height`, by a fresh renderer (frame number 1 every time, so no
/// history carries between captures).
fn frame_now(device: &RenderDevice, app: &App, width: u32, height: u32) -> Vec<u8> {
    let extracted = app.world().resource::<ExtractedFrame>();
    let scene = extracted.frame_scene(0, width, height);
    FrameRenderer::new()
        .render_offscreen(device, &scene)
        .expect("frame")
        .pixels
}

/// The bend of bone `bone`'s palette: the horizontal part of its rotated up axis (zero at rest).
fn bone_bend(app: &App, plant: Entity, bone: usize) -> [f32; 2] {
    let Some(m) = app
        .world()
        .get::<SkinJoints>(plant)
        .and_then(|s| s.palette.get(bone).copied())
    else {
        return [0.0; 2];
    };
    [m.m[0][1], m.m[2][1]]
}

fn differing(a: &[u8], b: &[u8]) -> usize {
    a.iter().zip(b).filter(|(x, y)| x != y).count()
}

/// Writes `pixels` (RGBA8) as a PNG at `path`, atomically (tmp + rename).
fn write_png(path: &std::path::Path, pixels: &[u8], width: u32, height: u32) -> std::io::Result<()> {
    let tmp = path.with_extension("png.tmp");
    {
        let file = std::fs::File::create(&tmp)?;
        let mut enc = png::Encoder::new(std::io::BufWriter::new(file), width, height);
        enc.set_color(png::ColorType::Rgba);
        enc.set_depth(png::BitDepth::Eight);
        let mut w = enc.write_header().map_err(std::io::Error::other)?;
        w.write_image_data(pixels).map_err(std::io::Error::other)?;
    }
    std::fs::rename(&tmp, path)
}

#[test]
fn a_walker_parts_a_rendered_bush() {
    // End to end on screen (spec 141 § 6, owner priority): a 70 kg walker's capsule passes 0.37 m in
    // front of a drawn bush (every root outside it); the bush draws through its palette, the frame while the walker is in
    // it differs from the still frame, the plant holds a T2 contact, and after the walker has gone
    // the bush springs back (its sway crosses rest) and settles to within a few bytes of the still
    // frame. With `REGIA_FOLIAGE_CAPTURE_DIR` set, every fourth tick is also written there as a
    // 320 × 240 PNG (a frame sequence for review, not a golden).
    let device = match RenderDevice::shared_headless() {
        Ok(device) => device,
        Err(err) => {
            eprintln!("skipping: no GPU adapter (lavapipe) available: {err}");
            return;
        }
    };
    let capture = std::env::var_os("REGIA_FOLIAGE_CAPTURE_DIR").map(std::path::PathBuf::from);
    if let Some(dir) = &capture {
        std::fs::create_dir_all(dir).expect("capture dir");
    }
    let (mut app, plant) = rendered_bush_app();
    for _ in 0..10 {
        app.update();
    }
    assert!(
        app.world().get::<SkinJoints>(plant).is_some(),
        "the bush draws through its palette"
    );
    let still = frame_now(&device, &app, 192, 144);
    let ticks = 420;
    let mut bend = Vec::new();
    let mut in_contact = Vec::new();
    let mut contact_frame: Option<(usize, Vec<u8>)> = None;
    let mut deepest = 0.0f32;
    let mut was_t2 = false;
    let mut last_offer = 0;
    let mut capture_renderer = FrameRenderer::new();
    for i in 0..ticks {
        let x = -1.5 + 1.5 * (i as f32) / 60.0;
        if x < 1.2 {
            offer(
                &mut app,
                vec![walker(9, PusherRank::Player, Vec3::new(x, -0.9, -2.43), 1.5)],
            );
            last_offer = i;
        }
        app.update();
        bend.push(bone_bend(&app, plant, 1));
        let touching = !app.world().resource::<FoliageContactState>().contacts.is_empty();
        in_contact.push(touching);
        was_t2 |= touching && app.world().resource::<FoliageDynamicsRuntime>().is_t2(plant);
        // The frame at the deepest bend of the front stem while the walker holds it.
        let b = bend[i][0].hypot(bend[i][1]);
        if touching && b > deepest {
            deepest = b;
            contact_frame = Some((i, frame_now(&device, &app, 192, 144)));
        }
        if let Some(dir) = &capture
            && i % 4 == 0
        {
            // One renderer for the whole sequence (its history carries, as in a running game).
            let extracted = app.world().resource::<ExtractedFrame>();
            let px = capture_renderer
                .render_offscreen(&device, &extracted.frame_scene(0, 320, 240))
                .expect("capture frame")
                .pixels;
            write_png(&dir.join(format!("brush_{i:04}.png")), &px, 320, 240).expect("png");
        }
    }
    let settled = frame_now(&device, &app, 192, 144);
    let (contact_tick, during) = contact_frame.expect("the walker touches the bush");
    let moved = differing(&still, &during);
    let left = differing(&still, &settled);
    let released = in_contact.iter().rposition(|c| *c).map_or(0, |i| i + 1);
    // The front stem's bend along its direction at the largest bend (signed, so a crossing of rest
    // is a sign change).
    let far = bend.iter().copied().fold([0.0f32; 2], |a, b| {
        if b[0].hypot(b[1]) > a[0].hypot(a[1]) { b } else { a }
    });
    let fl = far[0].hypot(far[1]).max(1e-9);
    let trace: Vec<f32> = bend
        .iter()
        .map(|b| (b[0] * far[0] + b[1] * far[1]) / fl)
        .collect();
    let (peak, crossings) = rings_down(&trace, released);
    println!(
        "deepest contact at tick {contact_tick}: {moved} bytes differ from the still frame; last contact tick {released} \
         (last offer {last_offer}); peak sway {peak:.3}, {crossings} sign alternations after release; settled frame: \
         {left} bytes differ"
    );
    assert!(was_t2, "the walked-through bush holds a T2 contact");
    assert!(moved > 40, "the walker visibly parts the bush ({moved} bytes)");
    assert!(
        released < ticks - 240,
        "the walker has left 4 s before the end ({released})"
    );
    assert!(
        crossings >= 1,
        "the bush springs back through rest after the walker ({crossings})"
    );
    assert!(
        left * 20 <= moved,
        "the bush settles back to its still frame ({left} bytes differ, {moved} while parted)"
    );
}

#[test]
fn ff_passive_t2_ignores_modal_wind_energy() {
    use regia_render::foliage_dynamics::contact::{
        ContactTable, LocalPusher, T2State, elastic_energy, t2_tick,
    };
    use regia_render::foliage_dynamics::runtime::{ModalBank, RootFrame, SpeciesTable};

    let model = bush();
    let sp = SpeciesTable::new(&model, 1.0 / 60.0, 8);
    let table = ContactTable::new(&model, &sp);
    let mut bank = ModalBank::new(vec![sp.clone()], vec![0]);
    // Pre-bend the bush to hold substantial (> 5 J) modal elastic energy before contact.
    let mut init_q = vec![0.0f32; sp.modes];
    init_q[0] = 0.6;
    bank.set_plant_state(0, &init_q, &vec![0.0f32; sp.modes]);
    let q = bank.q(0, false);
    let f = bank.forces(0, false);
    let modal_angles: Vec<[f32; 2]> = (0..sp.bones)
        .map(|b| {
            let mut a = [0.0f32; 2];
            for (k, &qk) in q.iter().enumerate().take(sp.modes) {
                let phi = sp.angle_shapes[k * sp.bones + b];
                a[0] += phi[0] * qk;
                a[1] += phi[1] * qk;
            }
            a
        })
        .collect();
    let wind_energy = elastic_energy(&table, &modal_angles);
    assert!(
        wind_energy > 2.0,
        "fixture must hold substantial wind elastic energy (> 2 J), got {wind_energy}"
    );

    // Compute a stem's current posed midpoint so the passive ball overlaps it cleanly.
    let posed = regia_render::foliage_dynamics::runtime::bone_transforms(&sp, &q, &f, &RootFrame::IDENTITY);
    let stem = 1;
    let rot = regia_core::math::Quat::from_array(posed[stem].rotation);
    let local_dir = Vec3::from(sp.tips[stem]) - Vec3::from(sp.rest_pivot[stem]);
    let tip = Vec3::from(posed[stem].pivot) + rot * (local_dir * 0.7);

    let budget_j = 0.5f32;
    let mut state = T2State::new(sp.bones);
    let pusher = LocalPusher {
        index: 0,
        capsules: vec![PusherCapsule::sphere(tip + Vec3::new(0.0, 0.0, 0.05), 0.25)],
        velocity: [0.0, 0.0, -1.0],
        drive: PusherDrive::Passive,
        mass_kg: 1.0,
        kinetic_j: budget_j,
        strength: 1.0,
    };
    let out = t2_tick(
        &sp,
        &table,
        &mut bank,
        0,
        &mut state,
        &[pusher],
        &RootFrame::IDENTITY,
    );
    assert!(out.touched, "passive ball must touch the pre-bent bush");
    let max_delta = state
        .delta
        .iter()
        .map(|d| d[0].hypot(d[1]))
        .fold(0.0f32, f32::max);
    assert!(
        max_delta > 1e-4,
        "passive ball with {budget_j} J must still bend a bush holding {wind_energy:.2} J of wind bend; max_delta={max_delta}"
    );
    let paid: f32 = out.shares.iter().map(|s| s.energy_j).sum();
    assert!(
        paid <= budget_j + 1e-5,
        "passive ball must not pay more than its kinetic energy ({paid} > {budget_j})"
    );
}

#[test]
fn ff_t0_contact_impulse_respects_one_tick_momentum_cap() {
    let mut app = app_with(|b| {
        b.t2_plants = 0;
        b.t1_plants = 0;
    });
    let mut model = bush();
    for bone in &mut model.bones {
        bone.mass_kg = 400.0;
    }
    let model = Arc::new(model);
    let plant_pos = Vec3::new(0.0, 0.0, -5.0);
    let _plant = spawn_plant(&mut app, &model, plant_pos);
    let mut p = walker(77, PusherRank::Player, plant_pos, 2.0);
    p.mass_kg = 70.0;
    p.strength = 1.0;
    offer(&mut app, vec![p]);
    app.update();
    let cs = app.world().resource::<FoliageContactState>();
    let rec = cs
        .contacts
        .iter()
        .find(|c| c.tier == 0)
        .expect("T0 contact record");
    let force_mag = (rec.force_n[0].powi(2) + rec.force_n[1].powi(2) + rec.force_n[2].powi(2)).sqrt();
    let cap_n = 70.0 * 2.0 / 0.25;
    assert!(
        force_mag > 1.0 && force_mag <= cap_n + 1e-2,
        "T0 contact force {force_mag:.2} N must respect the momentum cap {cap_n:.2} N"
    );
}
