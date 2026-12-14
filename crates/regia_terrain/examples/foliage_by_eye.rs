// SPDX-License-Identifier: MPL-2.0
//! By-eye captures of foliage dynamics for the owner (spec 141 § 14 "By eye", work item
//! v09-foliage-acceptance): a field of rigged plants driven through the production
//! `FoliageDynamicsPlugin` (T1 modal integration, contact with pushers, the wind field and its
//! sources), rendered offscreen and written as PNG frames.
//!
//! Scenes:
//!
//! - `storm`: a storm front (a 16 m/s gust front over a 7 m/s mean wind) crossing a stand of 96
//!   plants from the left.
//! - `character`: a running character (a 1.8 m capsule pusher, 4 m/s, drawn as a dark column)
//!   crossing a thicket of 49 five-stem shrubs (`rigid_stem_plant`, an exact modal model).
//! - `helicopter`: a rotor (60 kN thrust, 7 m radius; the body drawn as a dark box) descending
//!   from 22 m to 3 m over a meadow of 196 low plants, then holding.
//!
//! - `vehicle`: a 2000 kg vehicle (a 4 m × 2 m capsule pusher at 8 m/s, drawn as a dark box)
//!   driving through a dense meadow of 260 low five-stem shrubs, seen from above at 45°.
//!
//! The grass trample field's own trails (the blades) are rendered by `grass_cost`
//! (`GRASS_COST_TRAMPLE=1 GRASS_COST_PNG=<dir/stem>`).
//!
//! ```text
//! cargo run --release -p regia_terrain --example foliage_by_eye -- <out dir> [storm|character|helicopter|vehicle|all]
//! ```
//!
//! Knobs (environment): `FOLIAGE_EYE_SIZE=1280x720`, `FOLIAGE_EYE_FRAMES` (updates per scene,
//! default 360 at 60 Hz), `FOLIAGE_EYE_EVERY` (write every n-th frame, default 30). Each frame is
//! `<out>/<scene>_<frame>.png`, written to a temporary name and renamed. One line per written
//! frame names the file and the largest modal coordinate (`q_max`) so a still frame shows the
//! plants moved. Original code (spec 141 § 17).

use std::path::{Path, PathBuf};
use std::sync::Arc;

use regia_app::prelude::*;
use regia_core::math::{Quat, Vec3};
use regia_render::foliage_dynamics::contact::{
    FoliagePusher, FoliagePushers, PusherCapsule, PusherDrive, PusherRank, RigidStem, rigid_stem_plant,
};
use regia_render::foliage_dynamics::system::{FoliageDynamicsRuntime, bind_plant_mesh};
use regia_render::foliage_dynamics::{
    ClusterGroupBounds, FoliageDynamics, FoliageDynamicsPlugin, FoliagePlantModel, NO_PARENT, PlantBone,
    PlantCylinder, PlantDynamics, PlantMode, PlantRuntimeParams, VertexBinding, perpendicular_axes,
};
use regia_render::{
    Camera, CpuMaterial, CpuMesh, DirectionalLight, ExtractedFrame, FrameRenderer, LabVertex, LodViewport,
    MeshRenderer, RenderDevice, extract_frame,
};
use regia_scene::Transform;
use regia_scene::propagate::propagate_transforms;
use regia_scene::weather::SceneWind;
use regia_scene::wind_field::{GustFront, WindField, WindSource, WindSourceInstance, WindSourceKind};

fn env_or<T: std::str::FromStr>(name: &str, default: T) -> T {
    regia_core::brand::env_var(name)
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(default)
}

/// A vertical chain of `nb` bones over `height` metres with `nk` synthetic modes around `f0` Hz.
fn chain_plant(nb: usize, nk: usize, f0: f32, height: f32) -> PlantDynamics {
    let (a0, _) = perpendicular_axes([0.0, 1.0, 0.0]);
    let len = height / nb as f32;
    let bones = (0..nb)
        .map(|b| {
            let y0 = len * b as f32;
            PlantBone {
                parent: if b == 0 { NO_PARENT } else { (b - 1) as u16 },
                pivot: [0.0, y0, 0.0],
                tip: [0.0, y0 + len, 0.0],
                axis0: a0.map(|c| c as f32),
                radius_m: 0.03,
                capsule_radius_m: 0.12 + 0.05 * b as f32,
                mass_kg: 1.0,
                stiffness: 400.0,
                drag_area_m2: 0.05 + 0.08 * b as f32,
                center_of_pressure: [0.0, y0 + 0.5 * len, 0.0],
                section_modulus_m3: 2e-5,
                sample: (b * 4 / nb) as u8,
                depth: b.min(255) as u8,
            }
        })
        .collect();
    let mut angle_shapes = Vec::new();
    let mut displacement_shapes = Vec::new();
    for k in 0..nk {
        for b in 0..nb {
            let x = ((k + 1) * (b + 1)) as f32 * 0.4;
            let phi = [0.3 * x.sin() / (k + 1) as f32, 0.1 * x.cos() / (k + 1) as f32];
            angle_shapes.push(phi);
            let h = len * (b + 1) as f32;
            displacement_shapes.push([h * phi[0], 0.0, h * phi[1]]);
        }
    }
    let wind_projections = (0..nk)
        .flat_map(|k| (0..4).map(move |s| (k, s)))
        .map(|(k, s)| displacement_shapes[k * nb + (s * nb / 4)])
        .collect();
    PlantDynamics {
        preset: "shrub".into(),
        params: PlantRuntimeParams {
            drag_coefficient: 0.8,
            reconfiguration_exponent: -0.6,
            leaf_width_m: 0.04,
            alpha_max_rad: 1.2,
            modulus_of_rupture_pa: 4.0e7,
            breakable: false,
        },
        bones,
        total_mass_kg: nb as f32,
        cylinder: PlantCylinder {
            base: [0.0; 3],
            radius: 0.6,
            height,
        },
        sample_points: (0..4)
            .map(|s| [0.0, height * (s as f32 + 0.5) / 4.0, 0.0])
            .collect(),
        modes: (0..nk)
            .map(|k| PlantMode {
                omega: std::f32::consts::TAU * f0 * (1.0 + 1.7 * k as f32),
                zeta: 0.08 + 0.01 * k as f32,
                participation: [0.3 / (k + 1) as f32, 0.0, 0.2 / (k + 1) as f32],
            })
            .collect(),
        angle_shapes,
        displacement_shapes,
        wind_projections,
        residual: vec![[[1e-4, 0.0, 0.0], [0.0, 0.0, 1e-4]]; nb * 4],
        cluster_groups: ClusterGroupBounds::default(),
        binding: Vec::new(),
    }
}

/// A tapering stem with two crossed leaf cards per upper bone (both windings), bound to the
/// chain's bones (a vertex on a joint ring takes half its parent).
fn plant_mesh(model: &mut PlantDynamics) -> CpuMesh {
    let nb = model.bones.len();
    let mut vertices = Vec::new();
    let mut indices = Vec::new();
    let mut binding = Vec::new();
    let mut push = |p: [f32; 3], n: [f32; 3], uv: [f32; 2], bone: usize, w: u8| {
        vertices.push(LabVertex::from_pos_normal_uv(p, n, uv));
        binding.push(VertexBinding {
            bone: bone as u16,
            parent_weight: w,
        });
    };
    let sides: [([f32; 3], [f32; 3]); 4] = [
        ([1.0, 0.0, 0.0], [0.0, 0.0, -1.0]),
        ([-1.0, 0.0, 0.0], [0.0, 0.0, 1.0]),
        ([0.0, 0.0, 1.0], [1.0, 0.0, 0.0]),
        ([0.0, 0.0, -1.0], [-1.0, 0.0, 0.0]),
    ];
    let mut base = 0u32;
    for b in 0..nb {
        let (y0, y1) = (model.bones[b].pivot[1], model.bones[b].tip[1]);
        let h0 = 0.05 * (1.0 - 0.7 * b as f32 / nb as f32);
        let h1 = 0.05 * (1.0 - 0.7 * (b + 1) as f32 / nb as f32);
        for (n, u) in sides {
            for (su, y, h) in [(-1.0f32, y0, h0), (1.0, y0, h0), (1.0, y1, h1), (-1.0, y1, h1)] {
                let p = [h * (n[0] + su * u[0]), y, h * (n[2] + su * u[2])];
                let ring = b > 0 && y == y0;
                push(p, n, [0.5 * (su + 1.0), 0.0], b, if ring { 128 } else { 0 });
            }
            indices.extend([base, base + 1, base + 2, base, base + 2, base + 3]);
            base += 4;
        }
        if b * 2 >= nb {
            // Two crossed leaf cards, 0.9 m wide, on this bone.
            let half = 0.45 + 0.1 * (nb - b) as f32;
            for (dx, dz) in [(1.0f32, 0.0f32), (0.0, 1.0)] {
                let n = [dz, 0.0, -dx];
                for flip in [false, true] {
                    let nn = if flip { [-n[0], 0.0, -n[2]] } else { n };
                    for (s, y) in [(-1.0f32, y0), (1.0, y0), (1.0, y1 + 0.2), (-1.0, y1 + 0.2)] {
                        push(
                            [s * half * dx, y, s * half * dz],
                            nn,
                            [0.5 * (s + 1.0), 1.0],
                            b,
                            0,
                        );
                    }
                    if flip {
                        indices.extend([base, base + 2, base + 1, base, base + 3, base + 2]);
                    } else {
                        indices.extend([base, base + 1, base + 2, base, base + 2, base + 3]);
                    }
                    base += 4;
                }
            }
        }
    }
    model.binding = binding;
    let mut mesh = CpuMesh { vertices, indices };
    bind_plant_mesh(&mut mesh, model);
    mesh
}

/// A shrub of independent stems (`rigid_stem_plant`, one bone per stem): a tapering column per
/// stem and two crossed leaf cards over its upper half, every vertex bound to its stem.
fn stem_mesh(model: &mut PlantDynamics) -> CpuMesh {
    let mut vertices = Vec::new();
    let mut indices = Vec::new();
    let mut binding = Vec::new();
    for (b, bone) in model.bones.iter().enumerate() {
        let d = [0, 1, 2].map(|k| bone.tip[k] - bone.pivot[k]);
        let l = (d[0] * d[0] + d[1] * d[1] + d[2] * d[2]).sqrt().max(1e-3);
        let dir = d.map(|c| c / l);
        let (u, v) = perpendicular_axes(dir.map(f64::from));
        let (u, v) = (u.map(|c| c as f32), v.map(|c| c as f32));
        let at =
            |t: f32, su: f32, sv: f32| [0, 1, 2].map(|k| bone.pivot[k] + t * d[k] + su * u[k] + sv * v[k]);
        let mut quad = |p: [[f32; 3]; 4], n: [f32; 3]| {
            let base = vertices.len() as u32;
            for (i, q) in p.into_iter().enumerate() {
                vertices.push(LabVertex::from_pos_normal_uv(
                    q,
                    n,
                    [(i % 2) as f32, (i / 2) as f32],
                ));
                binding.push(VertexBinding {
                    bone: b as u16,
                    parent_weight: 0,
                });
            }
            indices.extend([base, base + 1, base + 2, base, base + 2, base + 3]);
            indices.extend([base, base + 2, base + 1, base, base + 3, base + 2]);
        };
        let (r0, r1) = (0.025f32, 0.012f32);
        for (a, b2) in [(u, v), (v, u)] {
            for s in [1.0f32, -1.0] {
                let n = a.map(|c| c * s);
                let off = |t: f32, r: f32, w: f32| {
                    [0, 1, 2].map(|k| bone.pivot[k] + t * d[k] + s * r * a[k] + w * r * b2[k])
                };
                quad(
                    [
                        off(0.0, r0, -1.0),
                        off(0.0, r0, 1.0),
                        off(1.0, r1, -1.0),
                        off(1.0, r1, 1.0),
                    ],
                    n,
                );
            }
        }
        let half = 0.22f32;
        quad(
            [
                at(0.45, -half, 0.0),
                at(0.45, half, 0.0),
                at(1.1, -half, 0.0),
                at(1.1, half, 0.0),
            ],
            v,
        );
        quad(
            [
                at(0.45, 0.0, -half),
                at(0.45, 0.0, half),
                at(1.1, 0.0, -half),
                at(1.1, 0.0, half),
            ],
            u,
        );
    }
    model.binding = binding;
    let mut mesh = CpuMesh { vertices, indices };
    bind_plant_mesh(&mut mesh, model);
    mesh
}

/// A five-stem shrub of height `h` (stems lean outward, about 1.2 Hz).
fn five_stem_shrub(h: f32, spin: f32) -> PlantDynamics {
    let stems: Vec<RigidStem> = (0..5)
        .map(|i| {
            let a = spin + i as f32 * std::f32::consts::TAU / 5.0;
            let lean = 0.25 * h;
            let mass = 0.5f32;
            let l = (h * h + lean * lean).sqrt();
            let inertia = mass * (0.5 * l) * (0.5 * l);
            let omega = std::f32::consts::TAU * 1.2;
            RigidStem {
                root: [0.05 * a.cos(), 0.0, 0.05 * a.sin()],
                tip: [lean * a.cos(), h, lean * a.sin()],
                radius_m: 0.03,
                mass_kg: mass,
                stiffness: omega * omega * inertia,
            }
        })
        .collect();
    rigid_stem_plant(&stems, 0.12, 1.2)
}

/// An axis-aligned box mesh `size` metres, its base at the origin.
fn box_mesh(size: [f32; 3]) -> CpuMesh {
    let [x, y, z] = size.map(|s| 0.5 * s);
    let mut vertices = Vec::new();
    let mut indices = Vec::new();
    let faces: [([f32; 3], [f32; 3], [f32; 3]); 6] = [
        ([1.0, 0.0, 0.0], [0.0, 0.0, -1.0], [0.0, 1.0, 0.0]),
        ([-1.0, 0.0, 0.0], [0.0, 0.0, 1.0], [0.0, 1.0, 0.0]),
        ([0.0, 1.0, 0.0], [1.0, 0.0, 0.0], [0.0, 0.0, -1.0]),
        ([0.0, -1.0, 0.0], [1.0, 0.0, 0.0], [0.0, 0.0, 1.0]),
        ([0.0, 0.0, 1.0], [1.0, 0.0, 0.0], [0.0, 1.0, 0.0]),
        ([0.0, 0.0, -1.0], [-1.0, 0.0, 0.0], [0.0, 1.0, 0.0]),
    ];
    for (n, u, v) in faces {
        let b = vertices.len() as u32;
        for (su, sv) in [(-1.0f32, -1.0f32), (1.0, -1.0), (1.0, 1.0), (-1.0, 1.0)] {
            let p = [
                (n[0] + su * u[0] + sv * v[0]) * x,
                (n[1] + su * u[1] + sv * v[1]) * y + y,
                (n[2] + su * u[2] + sv * v[2]) * z,
            ];
            vertices.push(LabVertex::from_pos_normal_uv(
                p,
                n,
                [0.5 * (su + 1.0), 0.5 * (sv + 1.0)],
            ));
        }
        indices.extend([b, b + 1, b + 2, b, b + 2, b + 3]);
    }
    CpuMesh { vertices, indices }
}

/// The camera rotation looking from `eye` at `target` (cameras look down −Z).
fn look(eye: Vec3, target: Vec3) -> Quat {
    let d = (target - eye).normalize_or_zero();
    let yaw = (-d.x).atan2(-d.z);
    let pitch = d.y.asin();
    Quat::from_rotation_y(yaw) * Quat::from_rotation_x(pitch)
}

struct Scene {
    app: App,
    plants: Vec<Entity>,
    mover: Option<Entity>,
}

/// Constructs one capture scene at the requested viewport size.
type SceneBuilder = fn(u32, u32) -> Scene;

fn base_app(width: u32, height: u32, eye: Vec3, target: Vec3, field: WindField) -> App {
    let mut app = App::new();
    app.init_resource::<ExtractedFrame>();
    app.insert_resource(LodViewport { width, height });
    let mean = field.mean_m_per_s;
    app.insert_resource(SceneWind {
        velocity_m_per_s: mean,
        mean_m_per_s: mean,
        ..SceneWind::CALM
    });
    app.insert_resource(field);
    app.add_systems(PostUpdate, propagate_transforms);
    app.add_systems(Render, extract_frame);
    app.add_plugins(FoliageDynamicsPlugin);
    app.world_mut().spawn((
        Transform {
            translation: eye,
            rotation: look(eye, target),
            scale: Vec3::ONE,
        },
        Camera {
            exposure_ev: Some(13.0),
            ..Camera::default()
        },
    ));
    app.world_mut().spawn(DirectionalLight {
        direction: [0.35, -0.8, 0.45],
        color: [1.0, 0.96, 0.9],
        illuminance: 30_000.0,
        cast_shadows: true,
        static_shadow: false,
    });
    let ground = Arc::new(box_mesh([400.0, 0.1, 400.0]));
    let soil = Arc::new(CpuMaterial {
        base_color: [0.22, 0.2, 0.12, 1.0],
        ..CpuMaterial::default()
    });
    app.world_mut().spawn((
        Transform::from_translation(Vec3::new(0.0, -0.1, 0.0)),
        MeshRenderer::new(ground, soil),
    ));
    app
}

/// Plants on a jittered grid: `nx × nz` at `spacing` m, `height` m tall (±25 %).
fn plant_grid(
    app: &mut App,
    nx: usize,
    nz: usize,
    spacing: f32,
    height: f32,
    origin: Vec3,
    shrubs: bool,
) -> Vec<Entity> {
    let leaf = Arc::new(CpuMaterial {
        base_color: [0.16, 0.36, 0.08, 1.0],
        ..CpuMaterial::default()
    });
    let mut out = Vec::new();
    let mut seed = 0x2545_f491_4f6c_dd1du64;
    let mut rand = move || {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        (seed >> 40) as f32 / (1u64 << 24) as f32
    };
    for ix in 0..nx {
        for iz in 0..nz {
            let h = height * (0.75 + 0.5 * rand());
            let f0 = 0.35 + 0.4 * rand();
            let (mut model, stems) = if shrubs {
                (five_stem_shrub(h, rand() * std::f32::consts::TAU), true)
            } else {
                (chain_plant(6, 8, f0, h), false)
            };
            let mesh = Arc::new(if stems {
                stem_mesh(&mut model)
            } else {
                plant_mesh(&mut model)
            });
            let p = origin
                + Vec3::new(
                    ix as f32 * spacing + (rand() - 0.5) * 0.6 * spacing,
                    0.0,
                    iz as f32 * spacing + (rand() - 0.5) * 0.6 * spacing,
                );
            let e = app
                .world_mut()
                .spawn((
                    Transform {
                        translation: p,
                        rotation: Quat::from_rotation_y(rand() * std::f32::consts::TAU),
                        scale: Vec3::ONE,
                    },
                    MeshRenderer::new(mesh, leaf.clone()),
                    FoliageDynamics {
                        plant: "plants/by_eye.plantdyn.bin".into(),
                        ..FoliageDynamics::default()
                    },
                    FoliagePlantModel(Arc::new(model)),
                ))
                .id();
            out.push(e);
        }
    }
    out
}

fn dark_body(app: &mut App, size: [f32; 3], at: Vec3) -> Entity {
    let mesh = Arc::new(box_mesh(size));
    let mat = Arc::new(CpuMaterial {
        base_color: [0.05, 0.05, 0.06, 1.0],
        ..CpuMaterial::default()
    });
    app.world_mut()
        .spawn((Transform::from_translation(at), MeshRenderer::new(mesh, mat)))
        .id()
}

fn storm(width: u32, height: u32) -> Scene {
    let mut field = WindField::with_mean([7.0, 0.0]);
    field.seed = 0x5707_3f20;
    field.gustiness = 0.35;
    field.canopy_height_m = 3.0;
    field.gusts = vec![GustFront {
        spawn_tick: 30,
        origin_m: [-40.0, 0.0],
        direction: [1.0, 0.0],
        speed_m_per_s: 9.0,
        strength_m_per_s: 16.0,
        lateral_extent_m: 80.0,
        rise_m: 6.0,
        decay_m: 25.0,
    }];
    let mut app = base_app(
        width,
        height,
        Vec3::new(0.0, 4.0, 22.0),
        Vec3::new(0.0, 1.0, 0.0),
        field,
    );
    let plants = plant_grid(&mut app, 16, 6, 2.0, 2.6, Vec3::new(-15.0, 0.0, -6.0), false);
    Scene {
        app,
        plants,
        mover: None,
    }
}

fn character(width: u32, height: u32) -> Scene {
    let mut field = WindField::with_mean([1.0, 0.3]);
    field.seed = 0xc4a2;
    field.gustiness = 0.1;
    let mut app = base_app(
        width,
        height,
        Vec3::new(2.0, 3.0, 11.0),
        Vec3::new(0.0, 0.7, 0.0),
        field,
    );
    let plants = plant_grid(&mut app, 7, 7, 1.1, 1.4, Vec3::new(-3.3, 0.0, -3.3), true);
    let mover = dark_body(&mut app, [0.6, 1.8, 0.6], Vec3::new(-8.0, 0.0, 0.0));
    Scene {
        app,
        plants,
        mover: Some(mover),
    }
}

fn helicopter(width: u32, height: u32) -> Scene {
    let mut field = WindField::with_mean([1.5, 0.0]);
    field.seed = 0x4e11;
    field.gustiness = 0.1;
    let mut app = base_app(
        width,
        height,
        Vec3::new(0.0, 7.0, 26.0),
        Vec3::new(0.0, 3.0, 0.0),
        field,
    );
    let plants = plant_grid(&mut app, 14, 14, 1.6, 0.9, Vec3::new(-10.4, 0.0, -10.4), false);
    let mover = dark_body(&mut app, [3.0, 2.0, 8.0], Vec3::new(0.0, 22.0, 0.0));
    Scene {
        app,
        plants,
        mover: Some(mover),
    }
}

fn vehicle(width: u32, height: u32) -> Scene {
    let mut field = WindField::with_mean([1.0, 0.0]);
    field.seed = 0x7e41;
    field.gustiness = 0.1;
    let mut app = base_app(
        width,
        height,
        Vec3::new(0.0, 9.0, 9.0),
        Vec3::new(0.0, 0.0, -1.0),
        field,
    );
    let plants = plant_grid(&mut app, 26, 10, 0.8, 0.8, Vec3::new(-10.0, 0.0, -4.0), true);
    let mover = dark_body(&mut app, [4.0, 1.6, 2.0], Vec3::new(-14.0, 0.0, 0.0));
    Scene {
        app,
        plants,
        mover: Some(mover),
    }
}

/// Moves the scene's driver before update `frame`.
fn drive(name: &str, scene: &mut Scene, frame: usize) {
    let dt = 1.0 / 60.0;
    let t = frame as f32 * dt;
    match name {
        "character" => {
            let x = -8.0 + 4.0 * t;
            if let Some(m) = scene.mover
                && let Some(mut tf) = scene.app.world_mut().get_mut::<Transform>(m)
            {
                tf.translation = Vec3::new(x, 0.0, 0.0);
            }
            let pusher = FoliagePusher {
                key: 7,
                rank: PusherRank::Player,
                drive: PusherDrive::Driven,
                capsules: vec![PusherCapsule {
                    a: Vec3::new(x, 0.3, 0.0),
                    b: Vec3::new(x, 1.5, 0.0),
                    radius: 0.3,
                }],
                velocity: Vec3::new(4.0, 0.0, 0.0),
                angular_velocity: Vec3::ZERO,
                center: Vec3::new(x, 0.9, 0.0),
                mass_kg: 70.0,
                strength: 1.0,
                gameplay: true,
            };
            scene
                .app
                .world_mut()
                .resource_mut::<FoliagePushers>()
                .pushers
                .push(pusher);
        }
        "vehicle" => {
            // 8 m/s along +X through the meadow, a 4 m × 2 m body (capsule axis along X, r 1 m).
            let x = -14.0 + 8.0 * t;
            if let Some(m) = scene.mover
                && let Some(mut tf) = scene.app.world_mut().get_mut::<Transform>(m)
            {
                tf.translation = Vec3::new(x, 0.0, 0.0);
            }
            let pusher = FoliagePusher {
                key: 9,
                rank: PusherRank::Body,
                drive: PusherDrive::Driven,
                capsules: vec![PusherCapsule {
                    a: Vec3::new(x - 1.0, 0.8, 0.0),
                    b: Vec3::new(x + 1.0, 0.8, 0.0),
                    radius: 1.0,
                }],
                velocity: Vec3::new(8.0, 0.0, 0.0),
                angular_velocity: Vec3::ZERO,
                center: Vec3::new(x, 0.8, 0.0),
                mass_kg: 2000.0,
                strength: 1.0,
                gameplay: true,
            };
            scene
                .app
                .world_mut()
                .resource_mut::<FoliagePushers>()
                .pushers
                .push(pusher);
        }
        "helicopter" => {
            // 22 m to 3 m over 4 s, then hold.
            let y = (22.0 - 19.0 * (t / 4.0)).max(3.0);
            if let Some(m) = scene.mover
                && let Some(mut tf) = scene.app.world_mut().get_mut::<Transform>(m)
            {
                tf.translation = Vec3::new(0.0, y, 0.0);
            }
            let mut field = scene.app.world_mut().resource_mut::<WindField>();
            field.set_sources(vec![WindSourceInstance {
                id: 1,
                position: [0.0, y, 0.0],
                source: WindSource {
                    kind: WindSourceKind::Rotor {
                        thrust_n: 60_000.0,
                        radius_m: 7.0,
                    },
                    gameplay: false,
                },
            }]);
        }
        _ => {}
    }
}

fn write_png(path: &Path, width: u32, height: u32, rgba: &[u8]) -> std::io::Result<()> {
    let tmp = path.with_extension("png.tmp");
    {
        let file = std::fs::File::create(&tmp)?;
        let mut encoder = png::Encoder::new(std::io::BufWriter::new(file), width, height);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        let mut writer = encoder.write_header().map_err(std::io::Error::other)?;
        writer.write_image_data(rgba).map_err(std::io::Error::other)?;
    }
    std::fs::rename(&tmp, path)
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let Some(out) = args.first().map(PathBuf::from) else {
        eprintln!("usage: foliage_by_eye <out dir> [storm|character|helicopter|vehicle|all]");
        std::process::exit(2);
    };
    let pick = args.get(1).map_or("all", String::as_str);
    if let Err(err) = std::fs::create_dir_all(&out) {
        eprintln!("cannot create {}: {err}", out.display());
        std::process::exit(2);
    }
    let size: String = env_or("FOLIAGE_EYE_SIZE", "1280x720".to_string());
    let (width, height) = size
        .split_once('x')
        .and_then(|(w, h)| Some((w.parse().ok()?, h.parse().ok()?)))
        .unwrap_or((1280u32, 720u32));
    let frames: usize = env_or("FOLIAGE_EYE_FRAMES", 360usize);
    let every: usize = env_or("FOLIAGE_EYE_EVERY", 30usize).max(1);
    let device = match RenderDevice::headless() {
        Ok(device) => device,
        Err(err) => {
            eprintln!("no GPU adapter: {err}");
            std::process::exit(2);
        }
    };
    let info = device.adapter.get_info();
    println!("adapter: {} ({:?}), {width}x{height}", info.name, info.backend);
    let scenes: [(&str, SceneBuilder); 4] = [
        ("storm", storm),
        ("character", character),
        ("helicopter", helicopter),
        ("vehicle", vehicle),
    ];
    for (name, build) in scenes {
        if pick != "all" && pick != name {
            continue;
        }
        let mut scene = build(width, height);
        let mut renderer = FrameRenderer::new();
        for frame in 0..frames {
            drive(name, &mut scene, frame);
            scene.app.update();
            if frame % every != every - 1 {
                continue;
            }
            let extracted = scene.app.world().resource::<ExtractedFrame>();
            let frame_scene = extracted.frame_scene(0, width, height);
            match renderer.render_offscreen(&device, &frame_scene) {
                Ok(image) => {
                    let path = out.join(format!("{name}_{:04}.png", frame + 1));
                    let runtime = scene.app.world().resource::<FoliageDynamicsRuntime>();
                    let q_max = scene
                        .plants
                        .iter()
                        .flat_map(|p| runtime.plant_q(*p))
                        .fold(0.0f32, |m, q| m.max(q.abs()));
                    match write_png(&path, image.width, image.height, &image.pixels) {
                        Ok(()) => println!(
                            "{name} frame {:>4}: {} (q_max {q_max:.4})",
                            frame + 1,
                            path.display()
                        ),
                        Err(err) => eprintln!("{name}: writing {} failed: {err}", path.display()),
                    }
                }
                Err(err) => eprintln!("{name} frame {}: render failed: {err}", frame + 1),
            }
        }
    }
}
