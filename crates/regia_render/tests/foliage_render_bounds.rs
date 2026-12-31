// SPDX-License-Identifier: MPL-2.0
//! Foliage dynamics rendering, spec 141 § 8.3 and § 8.4 (ADR-11037):
//!
//! - `tier_switch_does_not_pop`: a swaying plant demoted from T1 to T0 and promoted back moves
//!   on screen with no jump (the second difference of every vertex's 1080p position stays under
//!   0.5 px at both switches and through the 0.5 s cross-fade), while the same switches with the
//!   fade off do jump (the scene is strong enough to show a pop).
//! - `lod_switch_does_not_pop`: a lower LOD bound to the plant's skeleton by
//!   `bind_plant_lod_mesh` moves with LOD 0's surface: at every frame of a storm sway each LOD 1
//!   vertex is within 0.5 px at 1080p of the LOD 0 surface point at its rest position, while the
//!   same LOD left rigid is not.
//! - `motion_vectors_reproject_foliage` (lavapipe): the velocity pass's vector at each interior
//!   pixel of a swaying T1 plant, a T0 plant and a plant cross-fading a tier change equals the
//!   exact motion of the surface point under that pixel (ray cast on the CPU through the drawn
//!   palette, then posed with last frame's palette), mean error under 0.05 px.
//! - `real_frame_probe_sees_every_pass_reach_the_drawn_frame` (headless GPU): with a gusting wind
//!   and a walker in the plant, the per-pass frame probe shows wind, pushers, modal, bones,
//!   contact and bounds each ran in the frame that was then rendered, the drawn palette changed,
//!   the velocity pass reprojects the plant's motion, and the shadow class counts it as moving.

use std::sync::Arc;

use regia_app::prelude::*;
use regia_render::foliage_dynamics::contact::{FoliagePusher, FoliagePushers, PusherCapsule, PusherDrive};
use regia_render::foliage_dynamics::system::{FoliageDynamicsRuntime, bind_plant_lod_mesh, bind_plant_mesh};
use regia_render::foliage_dynamics::{
    ClusterGroupBounds, FoliageDynamics, FoliageDynamicsPlugin, FoliageDynamicsState, FoliagePassProbe,
    FoliagePlantModel, NO_PARENT, PlantBone, PlantCylinder, PlantDynamics, PlantMode, PlantRuntimeParams,
    VertexBinding, perpendicular_axes,
};
use regia_render::{
    Camera, CpuMaterial, CpuMesh, ExtractedFrame, FrameQuality, FrameRenderer, JointMatrix, LabVertex,
    LodViewport, MeshRenderer, PostSettings, RenderDevice, SkinJoints, extract_frame,
};
use regia_scene::Transform;
use regia_scene::propagate::propagate_transforms;
use regia_scene::weather::SceneWind;

/// A vertical chain of `nb` bones with `nk` synthetic modes (frequency spread `f0`), four
/// samples (the fixture of `tests/foliage_dynamics.rs`).
fn chain_plant(nb: usize, nk: usize, f0: f32) -> PlantDynamics {
    let (a0, _) = perpendicular_axes([0.0, 1.0, 0.0]);
    let len = 2.0 / nb as f32;
    let bones = (0..nb)
        .map(|b| {
            let y0 = len * b as f32;
            PlantBone {
                parent: if b == 0 { NO_PARENT } else { (b - 1) as u16 },
                pivot: [0.0, y0, 0.0],
                tip: [0.0, y0 + len, 0.0],
                axis0: a0.map(|c| c as f32),
                radius_m: 0.03,
                capsule_radius_m: 0.08,
                mass_kg: 1.0,
                stiffness: 400.0,
                drag_area_m2: 0.1,
                center_of_pressure: [0.0, y0 + 0.5 * len, 0.0],
                section_modulus_m3: 2e-5,
                sample: (b * 4 / nb) as u8,
                depth: b as u8,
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
            radius: 0.5,
            height: 2.0,
        },
        sample_points: (0..4).map(|s| [0.0, 0.5 * s as f32 + 0.25, 0.0]).collect(),
        modes: (0..nk)
            .map(|k| PlantMode {
                omega: std::f32::consts::TAU * f0 * (1.0 + 1.7 * k as f32),
                zeta: 0.06 + 0.01 * k as f32,
                participation: [0.3 / (k + 1) as f32, 0.0, 0.2 / (k + 1) as f32],
            })
            .collect(),
        angle_shapes,
        displacement_shapes,
        wind_projections,
        residual: vec![[[1e-4, 0.0, 0.0], [0.0, 0.0, 1e-4]]; nb * 4],
        cluster_groups: ClusterGroupBounds::default(),
        binding: vec![VertexBinding {
            bone: 0,
            parent_weight: 0,
        }],
    }
}

/// A copy of `mesh` (`CpuMesh` is shared through `Arc`, so it is not `Clone`).
fn copy_mesh(mesh: &CpuMesh) -> CpuMesh {
    CpuMesh {
        vertices: mesh.vertices.clone(),
        indices: mesh.indices.clone(),
    }
}

/// Half width of the column, metres.
const HALF_WIDTH: f32 = 0.08;

/// A 2 m square column of `segments` rings per side (each side one strip, so a ring's vertices
/// are shared by the segments above and below it). Unbound: joints 0, weights 0.
fn column_geometry(segments: usize) -> CpuMesh {
    let sides: [([f32; 3], [f32; 3]); 4] = [
        ([1.0, 0.0, 0.0], [0.0, 0.0, -1.0]),
        ([-1.0, 0.0, 0.0], [0.0, 0.0, 1.0]),
        ([0.0, 0.0, 1.0], [1.0, 0.0, 0.0]),
        ([0.0, 0.0, -1.0], [-1.0, 0.0, 0.0]),
    ];
    let (mut vertices, mut indices) = (Vec::new(), Vec::new());
    for (n, u) in sides {
        let base = vertices.len() as u32;
        for ring in 0..=segments {
            let y = 2.0 * ring as f32 / segments as f32;
            for su in [-1.0f32, 1.0] {
                let p = [
                    HALF_WIDTH * (n[0] + su * u[0]),
                    y,
                    HALF_WIDTH * (n[2] + su * u[2]),
                ];
                let mut v = LabVertex::from_pos_normal_uv(p, n, [0.5 * (su + 1.0), y / 2.0]);
                v.joints = [0; 4];
                v.weights = [0.0; 4];
                vertices.push(v);
            }
        }
        for ring in 0..segments as u32 {
            let (a, b) = (base + 2 * ring, base + 2 * ring + 1);
            let (c, d) = (a + 2, b + 2);
            indices.extend([a, b, d, a, d, c]);
        }
    }
    CpuMesh { vertices, indices }
}

/// The LOD 0 column, bound to the four-bone chain by height: bone `⌊y / 0.5⌋`, and within a
/// quarter segment above a joint a parent share falling from one half to zero.
fn column(model: &mut PlantDynamics, segments: usize) -> CpuMesh {
    let mut mesh = column_geometry(segments);
    model.binding = mesh
        .vertices
        .iter()
        .map(|v| {
            let y = v.position[1];
            let bone = ((y / 0.5).floor() as usize).min(3);
            let above = y - 0.5 * bone as f32;
            let w = if bone == 0 {
                0.0
            } else {
                0.5 * (1.0 - above / 0.25).clamp(0.0, 1.0)
            };
            VertexBinding {
                bone: bone as u16,
                parent_weight: (w * 255.0).round() as u8,
            }
        })
        .collect();
    bind_plant_mesh(&mut mesh, model);
    mesh
}

/// Where the plant stands (the camera is at the origin looking down −Z).
const ROOT: [f32; 3] = [0.0, -1.0, -4.0];

/// The gusting wind at frame `f` (60 Hz): 14 m/s ± 6 along X with a 4 s period and ± 3 m/s
/// across with a 2.65 s one, so the plant keeps swaying instead of settling into its bend.
fn gust(f: usize) -> [f32; 2] {
    let t = f as f32 / 60.0;
    [
        14.0 + 6.0 * (std::f32::consts::TAU * t / 4.0).sin(),
        3.0 * (std::f32::consts::TAU * t / 2.65).sin(),
    ]
}

fn drive_wind(app: &mut App, f: usize) {
    let w = gust(f);
    let mut wind = app.world_mut().resource_mut::<SceneWind>();
    wind.velocity_m_per_s = w;
    wind.mean_m_per_s = w;
}

fn plant_app(wind: [f32; 2], t0_only: bool, segments: usize) -> (App, Entity, CpuMesh) {
    let mut app = App::new();
    app.init_resource::<ExtractedFrame>();
    app.insert_resource(LodViewport {
        width: 256,
        height: 192,
    });
    app.insert_resource(SceneWind {
        velocity_m_per_s: wind,
        mean_m_per_s: wind,
        ..SceneWind::CALM
    });
    app.add_systems(PostUpdate, propagate_transforms);
    app.add_systems(Render, extract_frame);
    app.add_plugins(FoliageDynamicsPlugin);
    regia_app::enable_fixed_step(&mut app, 60.0);
    app.world_mut().spawn((
        Transform::default(),
        Camera {
            exposure_ev: Some(10.0),
            ..Camera::default()
        },
    ));
    let mut model = chain_plant(4, 8, 0.3);
    let mesh = column(&mut model, segments);
    let material = Arc::new(CpuMaterial {
        base_color: [0.3, 0.7, 0.2, 1.0],
        ..CpuMaterial::default()
    });
    let id = app
        .world_mut()
        .spawn((
            Transform::from_translation(regia_core::math::Vec3::from_array(ROOT)),
            MeshRenderer::new(Arc::new(copy_mesh(&mesh)), material),
            FoliageDynamics {
                plant: "plants/column.plantdyn.bin".into(),
                t0_only,
                ..FoliageDynamics::default()
            },
            FoliagePlantModel(Arc::new(model)),
        ))
        .id();
    (app, id, mesh)
}

fn palette(app: &App, plant: Entity) -> Vec<JointMatrix> {
    app.world()
        .get::<SkinJoints>(plant)
        .map(|s| s.palette.clone())
        .unwrap_or_default()
}

fn set_t0_only(app: &mut App, plant: Entity, t0_only: bool) {
    if let Some(mut d) = app.world_mut().get_mut::<FoliageDynamics>(plant) {
        d.t0_only = t0_only;
    }
}

/// `p` skinned by `joints`/`weights` with `palette`, in world space.
fn skin(p: [f32; 3], joints: [u32; 4], weights: [f32; 4], palette: &[JointMatrix]) -> [f64; 3] {
    let mut out = [0.0f64; 3];
    let mut total = 0.0f64;
    for (j, w) in joints.iter().zip(weights) {
        if w <= 0.0 {
            continue;
        }
        let Some(m) = palette.get(*j as usize) else {
            continue;
        };
        total += f64::from(w);
        for (r, o) in out.iter_mut().enumerate() {
            let row = m.m[r];
            *o += f64::from(w)
                * (f64::from(row[0]) * f64::from(p[0])
                    + f64::from(row[1]) * f64::from(p[1])
                    + f64::from(row[2]) * f64::from(p[2])
                    + f64::from(row[3]));
        }
    }
    if total <= 0.0 {
        // An unbound vertex draws rigidly.
        out = p.map(f64::from);
    }
    [
        out[0] + f64::from(ROOT[0]),
        out[1] + f64::from(ROOT[1]),
        out[2] + f64::from(ROOT[2]),
    ]
}

fn skin_vertex(v: &LabVertex, palette: &[JointMatrix]) -> [f64; 3] {
    skin(v.position, v.joints, v.weights, palette)
}

/// Screen position in pixels of a world point, for the default camera (fov 45°) at the origin
/// looking down −Z, on a `w × h` target.
fn project(p: [f64; 3], w: f64, h: f64) -> [f64; 2] {
    let t = (f64::from(std::f32::consts::FRAC_PI_4) * 0.5).tan();
    let aspect = w / h;
    let (x, y) = (p[0] / -p[2], p[1] / -p[2]);
    [(0.5 + 0.5 * x / (t * aspect)) * w, (0.5 - 0.5 * y / t) * h]
}

/// Per frame of a run: the plant's vertices at 1080p, and whether it was fading.
type Run = Vec<(Vec<[f64; 2]>, bool)>;

/// Records a run of `frames` updates, applying `switches` (frame, `t0_only`) on the way.
fn record(app: &mut App, plant: Entity, mesh: &CpuMesh, frames: usize, switches: &[(usize, bool)]) -> Run {
    let mut out = Vec::with_capacity(frames);
    for f in 0..frames {
        for &(at, t0_only) in switches {
            if at == f {
                set_t0_only(app, plant, t0_only);
            }
        }
        drive_wind(app, f);
        app.update();
        let p = palette(app, plant);
        let screen = mesh
            .vertices
            .iter()
            .map(|v| project(skin_vertex(v, &p), 1920.0, 1080.0))
            .collect();
        let fading = app.world().resource::<FoliageDynamicsRuntime>().is_fading(plant);
        // `foliage.dynamics` `counts.fading` reads the same.
        let counted = app.world().resource::<FoliageDynamicsState>().counts.fading;
        assert_eq!(counted, u32::from(fading), "frame {f}: counts.fading");
        out.push((screen, fading));
    }
    out
}

/// The largest second difference of any vertex's screen position at frame `f`, px.
fn jump(run: &Run, f: usize) -> f64 {
    let (a, b, c) = (&run[f - 2].0, &run[f - 1].0, &run[f].0);
    a.iter()
        .zip(b)
        .zip(c)
        .map(|((a, b), c)| (c[0] - 2.0 * b[0] + a[0]).hypot(c[1] - 2.0 * b[1] + a[1]))
        .fold(0.0, f64::max)
}

/// The largest frame-to-frame motion of any vertex at frame `f`, px.
fn speed(run: &Run, f: usize) -> f64 {
    run[f - 1]
        .0
        .iter()
        .zip(&run[f].0)
        .map(|(a, b)| (b[0] - a[0]).hypot(b[1] - a[1]))
        .fold(0.0, f64::max)
}

#[test]
fn tier_switch_does_not_pop() {
    // Gusts to 20 m/s: the column sways by pixels per frame at 1080p. T1 for 150 frames, demoted to T0 at
    // frame 150, promoted back at 300.
    const DEMOTE: usize = 150;
    const PROMOTE: usize = 300;
    const FRAMES: usize = 420;
    let switches = [(DEMOTE, true), (PROMOTE, false)];
    let (mut app, plant, mesh) = plant_app(gust(0), false, 16);
    assert!(
        (app.world().resource::<FoliageDynamicsRuntime>().tier_fade_s() - 0.5).abs() < 1e-6,
        "the default fade is 0.5 s"
    );
    let run = record(&mut app, plant, &mesh, FRAMES, &switches);
    let (mut control_app, control_plant, _) = plant_app(gust(0), false, 16);
    control_app
        .world_mut()
        .resource_mut::<FoliageDynamicsRuntime>()
        .set_tier_fade_s(0.0);
    let control = record(&mut control_app, control_plant, &mesh, FRAMES, &switches);
    // The steady motion around the switches, for scale.
    let steady = (DEMOTE - 60..DEMOTE)
        .chain(PROMOTE - 60..PROMOTE)
        .map(|f| jump(&run, f))
        .fold(0.0, f64::max);
    let sway = (DEMOTE - 60..DEMOTE).map(|f| speed(&run, f)).fold(0.0, f64::max);
    for (name, at) in [("demotion", DEMOTE), ("promotion", PROMOTE)] {
        // The switch itself and the whole fade (30 frames at 60 Hz) and a little after.
        let worst = (at..at + 40).map(|f| jump(&run, f)).fold(0.0, f64::max);
        let worst_frame = (at..at + 40)
            .max_by(|&a, &b| jump(&run, a).total_cmp(&jump(&run, b)))
            .unwrap_or(at);
        let unfaded = jump(&control, at);
        println!(
            "{name} at frame {at}: largest second difference {worst:.4} px (frame {worst_frame}); \
             without the fade {unfaded:.3} px; steady motion {steady:.4} px, sway up to {sway:.2} px/frame"
        );
        assert!(worst < 0.5, "{name}: the plant jumps {worst:.3} px at 1080p");
        assert!(run[at].1, "{name}: the change fades");
        assert!(run[at + 28].1, "{name}: the fade lasts 0.5 s");
        assert!(!run[at + 31].1, "{name}: the fade ends after 0.5 s");
        assert!(!control[at].1, "{name}: no fade when the fade is 0");
        if name == "demotion" {
            // Without the fade the higher modes and the residual vanish at once: a pop.
            assert!(
                unfaded > 0.5,
                "the scene is too calm to show a pop without the fade ({unfaded:.3} px)"
            );
        }
    }
    assert!(sway > 1.0, "the plant sways ({sway:.3} px/frame)");
    assert!(
        app.world().resource::<FoliageDynamicsRuntime>().is_t1(plant),
        "promoted back to T1"
    );
}

/// The closest point on triangle `abc` to `p`, as barycentric coordinates (brute force check).
fn barycentric_on(p: [f32; 3], a: [f32; 3], b: [f32; 3], c: [f32; 3]) -> Option<[f32; 3]> {
    let sub = |x: [f32; 3], y: [f32; 3]| [x[0] - y[0], x[1] - y[1], x[2] - y[2]];
    let dot = |x: [f32; 3], y: [f32; 3]| x[0] * y[0] + x[1] * y[1] + x[2] * y[2];
    let (v0, v1, v2) = (sub(b, a), sub(c, a), sub(p, a));
    let (d00, d01, d11, d20, d21) = (dot(v0, v0), dot(v0, v1), dot(v1, v1), dot(v2, v0), dot(v2, v1));
    let den = d00 * d11 - d01 * d01;
    if den.abs() < 1e-12 {
        return None;
    }
    let v = (d11 * d20 - d01 * d21) / den;
    let w = (d00 * d21 - d01 * d20) / den;
    let u = 1.0 - v - w;
    // On the triangle's plane and inside it.
    let q = [
        a[0] * u + b[0] * v + c[0] * w,
        a[1] * u + b[1] * v + c[1] * w,
        a[2] * u + b[2] * v + c[2] * w,
    ];
    let off = sub(p, q);
    (u >= -1e-5 && v >= -1e-5 && w >= -1e-5 && dot(off, off) < 1e-10).then_some([u, v, w])
}

/// One LOD run: LOD 0 with `lod0_rings` rings per side, LOD 1 with five (0.4 m steps, none on
/// LOD 0's), 240 frames of the gusting wind. Returns the largest LOD 1 vs LOD 0 vertex jump, the
/// same for the LOD left rigid, and the largest frame-to-frame motion, px at 1080p.
fn lod_run(lod0_rings: usize) -> (f64, f64, f64) {
    let (mut app, plant, lod0) = plant_app(gust(0), false, lod0_rings);
    let mut lod1 = column_geometry(5);
    bind_plant_lod_mesh(&mut lod1, &lod0);
    let rigid = column_geometry(5);
    // Each LOD 1 vertex sits on one LOD 0 triangle (same faces): find it once.
    let on: Vec<([u32; 3], [f32; 3])> = lod1
        .vertices
        .iter()
        .map(|v| {
            lod0.indices
                .as_chunks::<3>()
                .0
                .iter()
                .find_map(|t| {
                    let c = |i: usize| lod0.vertices[t[i] as usize].position;
                    barycentric_on(v.position, c(0), c(1), c(2)).map(|b| (*t, b))
                })
                .unwrap_or_else(|| panic!("LOD 1 vertex {:?} is on no LOD 0 triangle", v.position))
        })
        .collect();
    for v in &lod1.vertices {
        let sum: f32 = v.weights.iter().sum();
        assert!((sum - 1.0).abs() < 1e-5, "LOD 1 weights sum to 1 ({sum})");
    }
    let (mut worst, mut worst_rigid, mut sway) = (0.0f64, 0.0f64, 0.0f64);
    let mut last: Option<Vec<[f64; 2]>> = None;
    for f in 0..240 {
        drive_wind(&mut app, f);
        app.update();
        let p = palette(&app, plant);
        let mut screen = Vec::new();
        for ((v1, r), (tri, b)) in lod1.vertices.iter().zip(&rigid.vertices).zip(&on) {
            let mut s0 = [0.0f64; 3];
            for (corner, w) in tri.iter().zip(b) {
                let s = skin_vertex(&lod0.vertices[*corner as usize], &p);
                for (acc, x) in s0.iter_mut().zip(s) {
                    *acc += f64::from(*w) * x;
                }
            }
            let x0 = project(s0, 1920.0, 1080.0);
            let x1 = project(skin_vertex(v1, &p), 1920.0, 1080.0);
            let xr = project(skin_vertex(r, &p), 1920.0, 1080.0);
            worst = worst.max((x1[0] - x0[0]).hypot(x1[1] - x0[1]));
            worst_rigid = worst_rigid.max((xr[0] - x0[0]).hypot(xr[1] - x0[1]));
            screen.push(x0);
        }
        if let Some(prev) = &last {
            for (a, b) in prev.iter().zip(&screen) {
                sway = sway.max((b[0] - a[0]).hypot(b[1] - a[1]));
            }
        }
        last = Some(screen);
    }
    (worst, worst_rigid, sway)
}

#[test]
fn lod_switch_does_not_pop() {
    // What is left after the shared skeleton is the two meshes' own piecewise-linear shape of the
    // bend (it shrinks with the square of LOD 0's edge length), not a change of motion: the bar
    // holds at a LOD 0 edge of 6.25 cm, and the 12.5 cm mesh is printed for scale.
    for rings in [16, 32] {
        let (worst, worst_rigid, sway) = lod_run(rings);
        println!(
            "LOD switch, LOD 0 with {rings} rings ({:.2} cm), 240 frames of gusts to 20 m/s: largest LOD 1 vs \
             LOD 0 vertex jump {worst:.4} px at 1080p; the same LOD left rigid {worst_rigid:.2} px; sway up to \
             {sway:.2} px/frame",
            200.0 / rings as f64
        );
        assert!(sway > 1.0, "the plant sways ({sway:.3} px/frame)");
        assert!(worst_rigid > 0.5, "a rigid LOD would pop ({worst_rigid:.3} px)");
        if rings == 32 {
            assert!(worst < 0.5, "a LOD switch jumps {worst:.3} px at 1080p");
        }
    }
}

// ---- Motion vectors (lavapipe) ----

fn device() -> Option<RenderDevice> {
    match RenderDevice::headless() {
        Ok(device) => Some(device),
        Err(err) => {
            if std::env::var_os("REGIA_GPU_STRICT").is_some_and(|v| v == "1") {
                panic!("no headless GPU: {err}");
            }
            eprintln!("skipping: no headless GPU ({err})");
            None
        }
    }
}

/// The nearest hit of the ray from the origin along `dir` with the plant drawn with `palette`:
/// the triangle and the hit's barycentric coordinates (Möller and Trumbore 1997).
fn cast(mesh: &CpuMesh, posed: &[[f64; 3]], dir: [f64; 3]) -> Option<([u32; 3], [f64; 3])> {
    let sub = |a: [f64; 3], b: [f64; 3]| [a[0] - b[0], a[1] - b[1], a[2] - b[2]];
    let cross = |a: [f64; 3], b: [f64; 3]| {
        [
            a[1] * b[2] - a[2] * b[1],
            a[2] * b[0] - a[0] * b[2],
            a[0] * b[1] - a[1] * b[0],
        ]
    };
    let dot = |a: [f64; 3], b: [f64; 3]| a[0] * b[0] + a[1] * b[1] + a[2] * b[2];
    let mut best: Option<(f64, [u32; 3], [f64; 3])> = None;
    for t in mesh.indices.as_chunks::<3>().0 {
        let (a, b, c) = (posed[t[0] as usize], posed[t[1] as usize], posed[t[2] as usize]);
        let (e1, e2) = (sub(b, a), sub(c, a));
        let pv = cross(dir, e2);
        let det = dot(e1, pv);
        if det.abs() < 1e-12 {
            continue;
        }
        let inv = 1.0 / det;
        let tv = sub([0.0; 3], a);
        let u = dot(tv, pv) * inv;
        if !(0.0..=1.0).contains(&u) {
            continue;
        }
        let qv = cross(tv, e1);
        let v = dot(dir, qv) * inv;
        if v < 0.0 || u + v > 1.0 {
            continue;
        }
        let dist = dot(e2, qv) * inv;
        if dist > 0.0 && best.is_none_or(|(d, ..)| dist < d) {
            best = Some((dist, *t, [1.0 - u - v, u, v]));
        }
    }
    best.map(|(_, t, b)| (t, b))
}

/// Mean and largest error of the velocity buffer against the exact surface motion, px, over the
/// plant's interior pixels, with the mean exact motion (px) and the pixel count.
fn reprojection_error(
    field: &regia_render::MotionField,
    mesh: &CpuMesh,
    current: &[JointMatrix],
    previous: &[JointMatrix],
) -> (f64, f64, f64, usize) {
    let (w, h) = (f64::from(field.width), f64::from(field.height));
    let t = (f64::from(std::f32::consts::FRAC_PI_4) * 0.5).tan();
    let posed: Vec<[f64; 3]> = mesh.vertices.iter().map(|v| skin_vertex(v, current)).collect();
    let before: Vec<[f64; 3]> = mesh.vertices.iter().map(|v| skin_vertex(v, previous)).collect();
    let ray = |x: u32, y: u32| {
        let nx = 2.0 * (f64::from(x) + 0.5) / w - 1.0;
        let ny = 1.0 - 2.0 * (f64::from(y) + 0.5) / h;
        [nx * t * w / h, ny * t, -1.0]
    };
    let hits: Vec<Option<([u32; 3], [f64; 3])>> = (0..field.height)
        .flat_map(|y| (0..field.width).map(move |x| (x, y)))
        .map(|(x, y)| cast(mesh, &posed, ray(x, y)))
        .collect();
    let (mut sum, mut worst, mut motion, mut count) = (0.0f64, 0.0f64, 0.0f64, 0usize);
    for y in 1..field.height - 1 {
        for x in 1..field.width - 1 {
            let i = (y * field.width + x) as usize;
            let Some((tri, b)) = hits[i] else {
                continue;
            };
            // Interior pixels only: a silhouette pixel's coverage differs between the rasterizer
            // (with its sub-pixel jitter) and one ray.
            let interior = (-1i64..=1).all(|dy| {
                (-1i64..=1).all(|dx| {
                    let j = ((i64::from(y) + dy) * i64::from(field.width) + i64::from(x) + dx) as usize;
                    hits[j].is_some()
                })
            });
            if !interior {
                continue;
            }
            let mut p = [0.0f64; 3];
            for (corner, bc) in tri.iter().zip(b) {
                for (acc, x) in p.iter_mut().zip(before[*corner as usize]) {
                    *acc += bc * x;
                }
            }
            let then = project(p, w, h);
            let now = [f64::from(x) + 0.5, f64::from(y) + 0.5];
            // The velocity target holds `previous uv − current uv`.
            let want = [(then[0] - now[0]) / w, (then[1] - now[1]) / h];
            let got = field.motion[i];
            let err = ((f64::from(got[0]) - want[0]) * w).hypot((f64::from(got[1]) - want[1]) * h);
            sum += err;
            worst = worst.max(err);
            motion += (want[0] * w).hypot(want[1] * h);
            count += 1;
        }
    }
    let n = count.max(1) as f64;
    (sum / n, worst, motion / n, count)
}

/// Serialises device creation across this binary's test threads (ADR-1438).
static SERIAL_GPU: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Spec 141 § 14 bounds must be at most twice the actual maximum, including thin leaf clusters.
#[test]
fn review_thin_leaf_cluster_keeps_two_x_motion_bound() {
    use regia_render::foliage_dynamics::ClusterMotionTable;

    let mut model = chain_plant(4, 8, 0.3);
    model.cylinder.radius = 1.1;
    // A nondegenerate leaf triangle, 2 m long and 1 cm wide, bound to the root bone.
    // Its long axis is one of the vertical bone's bending axes (not a torsion axis).
    let positions = [[-1.0f32, 0.0, 0.0], [1.0, 0.0, 0.0], [0.0, 0.01, 0.0]];
    model.binding = vec![
        VertexBinding {
            bone: 0,
            parent_weight: 0,
        };
        positions.len()
    ];
    let cluster = [0u32, 1, 2];
    let table = ClusterMotionTable::new(&model, &positions, &[&cluster[..]]).expect("cluster table");
    let mut angles = vec![[0.0; 2]; model.bones.len()];
    angles[0] = [0.0, 0.1];
    let poses = model.pose(&angles, true);
    let actual = positions
        .iter()
        .map(|p| {
            let rest = p.map(f64::from);
            poses[0]
                .transform(rest)
                .iter()
                .zip(rest)
                .map(|(a, b)| (a - b).powi(2))
                .sum::<f64>()
                .sqrt()
        })
        .fold(0.0f64, f64::max);
    let bound = table.pose_radius(0, &poses);
    assert!(actual > 1e-4, "the leaf really moves, without a zero denominator");
    assert!(bound >= actual, "the bound must contain the moving leaf");
    assert!(
        bound <= 2.0 * actual,
        "thin leaf: bound {bound:.6} m / true maximum {actual:.6} m = {:.2}x, over the 2x bar",
        bound / actual,
    );
}

/// Spec 141 § 8.1/8.2 applies to rendered plants, including the counters exposed to agents.
#[test]
fn review_real_frame_accounts_for_dynamics_shadow_casters() {
    let _gpu = SERIAL_GPU
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let device = device().expect("review requires a headless render device; do not silently skip");
    let (mut app, plant, _) = plant_app(gust(0), false, 16);
    let mut renderer = FrameRenderer::new();
    renderer.set_dynamic_caster_shadows(regia_render::DynamicCasterShadows::On {
        cascades: 4,
        local_lights: false,
    });
    for f in 0..3 {
        drive_wind(&mut app, f);
        app.update();
        assert!(app.world().resource::<FoliageDynamicsRuntime>().is_t1(plant));
        let mut extracted = app.world_mut().resource_mut::<ExtractedFrame>();
        extracted.directional = Some(regia_render::DirectionalLightUniform::new(
            [0.8, -0.6, 0.1],
            [1.0; 3],
            40_000.0,
        ));
        extracted.directional_shadows = true;
        let mut scene = extracted.frame_scene(0, 256, 192);
        scene.quality = FrameQuality {
            paged_sun_shadows: true,
            ..FrameQuality::LAB
        };
        renderer.render_offscreen(&device, &scene).expect("shadow frame");
    }
    let report = renderer.dynamic_caster_report();
    assert_eq!(
        report.foliage_moving + report.foliage_still,
        1,
        "the frame contains one dynamics plant; the shadow tracker must account for it: {report:?}"
    );
}

/// Spec 141 § 14 Shadows on a real frame: in calm air a dynamics plant is accounted as still and
/// redraws zero foliage or dynamic shadow pages after the initial cascade draw.
#[test]
fn real_frame_calm_dynamics_plant_redraws_no_shadow_pages() {
    let _gpu = SERIAL_GPU
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let device = device().expect("headless render device required");
    let (mut app, plant, _) = plant_app([0.0, 0.0], false, 16);
    let mut renderer = FrameRenderer::new();
    renderer.set_dynamic_caster_shadows(regia_render::DynamicCasterShadows::On {
        cascades: 4,
        local_lights: false,
    });
    for _ in 0..4 {
        app.update();
        assert!(app.world().resource::<FoliageDynamicsRuntime>().is_t1(plant));
        let mut extracted = app.world_mut().resource_mut::<ExtractedFrame>();
        extracted.directional = Some(regia_render::DirectionalLightUniform::new(
            [0.8, -0.6, 0.1],
            [1.0; 3],
            40_000.0,
        ));
        extracted.directional_shadows = true;
        let mut scene = extracted.frame_scene(0, 256, 192);
        scene.quality = FrameQuality {
            paged_sun_shadows: true,
            ..FrameQuality::LAB
        };
        renderer
            .render_offscreen(&device, &scene)
            .expect("calm shadow frame");
    }
    let report = renderer.dynamic_caster_report();
    assert_eq!(report.foliage_still, 1, "calm plant is still: {report:?}");
    assert_eq!(report.foliage_moving, 0, "calm plant does not move: {report:?}");
    assert_eq!(report.foliage_pages, 0, "calm plant redraws no pages: {report:?}");
    assert_eq!(
        report.dynamic_pages, 0,
        "no dynamic pages in calm air: {report:?}"
    );
    assert_eq!(
        report.skinned_casters, 0,
        "dynamics plant must use FoliageShadowDrift, not generic skinned_casters: {report:?}"
    );
}

#[test]
fn motion_vectors_reproject_foliage() {
    let _gpu = SERIAL_GPU
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let Some(device) = device() else {
        return;
    };
    let post = PostSettings::golden_deterministic();
    // (case, T0 only at start, a demotion at this rendered frame)
    for (case, t0_only, demote_at) in [
        ("T1", false, None),
        ("T0", true, None),
        ("T1 to T0 fading", false, Some(2)),
    ] {
        let (mut app, plant, mesh) = plant_app(gust(0), t0_only, 16);
        // Warm up the sway on the CPU only.
        for f in 0..90 {
            drive_wind(&mut app, f);
            app.update();
        }
        let mut renderer = FrameRenderer::new();
        let mut previous: Option<Vec<JointMatrix>> = None;
        let mut worst_mean = 0.0f64;
        let mut fastest = 0.0f64;
        for frame in 0..6 {
            if demote_at == Some(frame) {
                set_t0_only(&mut app, plant, true);
            }
            drive_wind(&mut app, 90 + frame);
            app.update();
            let current = palette(&app, plant);
            let extracted = app.world().resource::<ExtractedFrame>();
            let mut scene = extracted.frame_scene(0, 256, 192);
            let mut quality = FrameQuality::LAB;
            quality.taau = true;
            quality.depth_velocity = false;
            scene.quality = quality;
            scene.post = Some(&post);
            renderer.render_offscreen(&device, &scene).expect("frame");
            let field = renderer
                .read_motion(&device)
                .expect("read motion")
                .expect("velocity target");
            if let Some(prev) = previous.as_deref() {
                let (mean, worst, motion, count) = reprojection_error(&field, &mesh, &current, prev);
                let fading = app.world().resource::<FoliageDynamicsRuntime>().is_fading(plant);
                println!(
                    "{case} frame {frame}: {count} interior px, exact motion {motion:.3} px mean, \
                     velocity error mean {mean:.4} px, max {worst:.4} px{}",
                    if fading { " (fading)" } else { "" }
                );
                assert!(count > 200, "{case}: the plant covers {count} interior pixels");
                // Every frame moves; a fade can slow the plant for a frame (its old and new
                // tiers' motions partly cancel), so the case's fastest frame carries the 0.05 px
                // floor below, and each frame's error must also be small against its own motion.
                assert!(
                    motion > 0.02,
                    "{case} frame {frame}: the plant moves ({motion:.4} px)"
                );
                assert!(
                    mean < 0.05,
                    "{case} frame {frame}: mean reprojection error {mean:.4} px"
                );
                assert!(
                    mean < 0.1 * motion,
                    "{case} frame {frame}: mean reprojection error {mean:.4} px is over a tenth \
                     of the motion ({motion:.4} px)"
                );
                worst_mean = worst_mean.max(mean);
                fastest = fastest.max(motion);
                if demote_at.is_some_and(|d| frame >= d) {
                    assert!(fading, "{case}: the demotion fades");
                }
            }
            previous = Some(current);
        }
        println!("{case}: worst mean error {worst_mean:.4} px, fastest frame {fastest:.3} px");
        assert!(fastest > 0.05, "{case}: the plant moves ({fastest:.4} px)");
    }
}

#[test]
fn lod_binding_edge_cases() {
    let mut model = chain_plant(4, 8, 0.3);
    let lod0 = column(&mut model, 16);
    // An empty reference leaves the LOD as it is.
    let mut lod = column_geometry(5);
    let before = copy_mesh(&lod);
    bind_plant_lod_mesh(
        &mut lod,
        &CpuMesh {
            vertices: Vec::new(),
            indices: Vec::new(),
        },
    );
    assert!(
        lod.vertices
            .iter()
            .zip(&before.vertices)
            .all(|(a, b)| a.joints == b.joints && a.weights == b.weights),
        "an empty reference binds nothing"
    );
    // A LOD that is LOD 0 itself gets LOD 0's weights back (the joints of a zero weight may
    // differ).
    let mut same = column_geometry(16);
    bind_plant_lod_mesh(&mut same, &lod0);
    for (a, b) in same.vertices.iter().zip(&lod0.vertices) {
        let weight_of = |v: &LabVertex, j: u32| -> f32 {
            v.joints
                .iter()
                .zip(v.weights)
                .filter(|(x, _)| **x == j)
                .map(|(_, w)| w)
                .sum()
        };
        for j in 0..4 {
            let (wa, wb) = (weight_of(a, j), weight_of(b, j));
            assert!(
                (wa - wb).abs() < 1e-5,
                "vertex {:?} joint {j}: {wa} vs {wb}",
                a.position
            );
        }
    }
    // A reference without triangles: the nearest vertex's attributes, ties to the lower index.
    let points = CpuMesh {
        vertices: lod0.vertices.clone(),
        indices: Vec::new(),
    };
    let mut lod = column_geometry(5);
    bind_plant_lod_mesh(&mut lod, &points);
    for v in &lod.vertices {
        let nearest = lod0
            .vertices
            .iter()
            .enumerate()
            .min_by(|(i, a), (j, b)| {
                let d = |p: [f32; 3]| (0..3).map(|c| (p[c] - v.position[c]).powi(2)).sum::<f32>();
                d(a.position).total_cmp(&d(b.position)).then(i.cmp(j))
            })
            .map(|(_, n)| n)
            .unwrap_or_else(|| panic!("a nearest vertex"));
        assert_eq!(
            v.joints, nearest.joints,
            "nearest vertex joints at {:?}",
            v.position
        );
        assert_eq!(
            v.weights, nearest.weights,
            "nearest vertex weights at {:?}",
            v.position
        );
    }
    // A vertex far outside the reference still finds the nearest one (the tip ring, bone 3).
    let mut far = CpuMesh {
        vertices: vec![LabVertex::from_pos_normal_uv(
            [0.0, 50.0, 0.0],
            [0.0, 1.0, 0.0],
            [0.0, 0.0],
        )],
        indices: Vec::new(),
    };
    bind_plant_lod_mesh(&mut far, &lod0);
    let (j, w) = (far.vertices[0].joints, far.vertices[0].weights);
    let top: f32 = j.iter().zip(w).filter(|(x, _)| **x == 3).map(|(_, w)| w).sum();
    assert!(
        (top - 1.0).abs() < 1e-5,
        "a far vertex above the plant rides the top bone: {j:?} {w:?}"
    );
}

/// A walker's capsule at frame `f`, walking along X at 1 m/s: clear of the stem at frame 0, its
/// 0.2 m radius reaching the stem from about frame 20 (a capsule spawned inside the plant would
/// part it in one frame).
fn walker_at(f: usize) -> FoliagePusher {
    let x = -0.65 + f as f32 / 60.0;
    let at = regia_core::math::Vec3::new(x, ROOT[1], ROOT[2]);
    let up = regia_core::math::Vec3::Y;
    FoliagePusher {
        key: 1,
        drive: PusherDrive::Driven,
        capsules: vec![PusherCapsule::new(at + up * 0.3, at + up * 1.5, 0.2)],
        velocity: regia_core::math::Vec3::new(1.0, 0.0, 0.0),
        center: at + up * 0.9,
        mass_kg: 70.0,
        strength: 1.0,
        gameplay: true,
        ..FoliagePusher::default()
    }
}

/// Spec 141 § 15 item 2: the passes run in the real frame and what they produce is drawn. Each
/// rendered frame, the probe must show wind, pushers, modal, bones, contact and bounds stamped
/// with this frame; the palette must differ from the last drawn one; the velocity pass must carry
/// the plant's motion (reprojected against the CPU palettes); and the paged sun shadows must
/// count the plant as a moving dynamics caster that redraws pages.
#[test]
fn real_frame_probe_sees_every_pass_reach_the_drawn_frame() {
    let _gpu = SERIAL_GPU
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let Some(device) = device() else {
        return;
    };
    let (mut app, plant, mesh) = plant_app(gust(0), false, 16);
    // A CPU-only warm-up so the sway is under way and the walker reaches the stem.
    for f in 0..30 {
        drive_wind(&mut app, f);
        app.world_mut().resource_mut::<FoliagePushers>().pushers = vec![walker_at(f)];
        app.update();
    }
    let post = PostSettings::golden_deterministic();
    let mut renderer = FrameRenderer::new();
    renderer.set_dynamic_caster_shadows(regia_render::DynamicCasterShadows::On {
        cascades: 4,
        local_lights: false,
    });
    let mut previous: Option<Vec<JointMatrix>> = None;
    let mut contacts = 0u32;
    let mut foliage_pages = 0u32;
    for frame in 0..5 {
        let f = 30 + frame;
        drive_wind(&mut app, f);
        app.world_mut().resource_mut::<FoliagePushers>().pushers = vec![walker_at(f)];
        app.update();
        let probe = *app.world().resource::<FoliagePassProbe>();
        for (name, pass) in probe.passes() {
            if name == "trample" {
                // The grass trample pass belongs to regia_terrain (its own probe test).
                continue;
            }
            assert!(
                pass.ran_in(probe.frame) && pass.items > 0,
                "frame {frame}: pass {name} ran in probe frame {} with work: {pass:?}",
                probe.frame
            );
        }
        assert!(
            probe.bones.changed > 0,
            "frame {frame}: the palette changed: {:?}",
            probe.bones
        );
        assert!(
            probe.bounds.changed > 0,
            "frame {frame}: the shadow track has a motion bound: {:?}",
            probe.bounds
        );
        contacts += probe.contact.changed;
        let current = palette(&app, plant);
        if let Some(prev) = previous.as_deref() {
            assert_ne!(
                bytemuck::cast_slice::<JointMatrix, u8>(&current),
                bytemuck::cast_slice::<JointMatrix, u8>(prev),
                "frame {frame}: the drawn palette moved"
            );
        }
        let mut extracted = app.world_mut().resource_mut::<ExtractedFrame>();
        extracted.directional = Some(regia_render::DirectionalLightUniform::new(
            [0.8, -0.6, 0.1],
            [1.0; 3],
            40_000.0,
        ));
        extracted.directional_shadows = true;
        let mut scene = extracted.frame_scene(0, 256, 192);
        let mut quality = FrameQuality::LAB;
        quality.taau = true;
        quality.depth_velocity = false;
        quality.paged_sun_shadows = true;
        scene.quality = quality;
        scene.post = Some(&post);
        renderer.render_offscreen(&device, &scene).expect("frame");
        let report = renderer.dynamic_caster_report();
        let field = renderer
            .read_motion(&device)
            .expect("read motion")
            .expect("velocity target");
        if let Some(prev) = previous.as_deref() {
            let (mean, worst, motion, count) = reprojection_error(&field, &mesh, &current, prev);
            println!(
                "probe frame {}: {count} interior px, motion {motion:.3} px, velocity error mean \
                 {mean:.4} px max {worst:.4} px, contacts {}, shadow {report:?}",
                probe.frame, probe.contact.changed
            );
            assert!(
                count > 200,
                "frame {frame}: the plant covers {count} interior pixels"
            );
            assert!(motion > 0.02, "frame {frame}: the plant moves ({motion:.4} px)");
            // `motion_vectors_reproject_foliage`'s 0.05 px floor is for sub-pixel sway; the error
            // grows with the motion (1.1 to 1.2 % of it there, from interpolating vertex velocities
            // across a bending triangle), so a contact's faster frames are held to 2 % of their
            // motion instead. A velocity pass that missed the plant's motion would be off by ~100 %.
            assert!(
                mean < 0.05f64.max(0.02 * motion),
                "frame {frame}: the velocity pass carries the drawn motion (error {mean:.4} px \
                 against {motion:.4} px)"
            );
            assert_eq!(
                report.foliage_moving, 1,
                "frame {frame}: the moving plant is in the shadow class: {report:?}"
            );
            foliage_pages += report.foliage_pages;
        }
        previous = Some(current);
    }
    assert!(contacts > 0, "the walker's contact produced records");
    assert!(foliage_pages > 0, "the moving plant redrew sun shadow pages");
}
