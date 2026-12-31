// SPDX-License-Identifier: MPL-2.0
//! The client half of the thrown rocks: their mesh, their glow, the cameras they must not vanish
//! in front of, and the small stones of a ground burst on the closed-form path of
//! [`regia_vfx::debris_mesh`]. Nothing here changes the simulation; a replica plays the stones too.
//!
//! **Glow.** A hot rock emits what a grey body of its temperature does and nothing else: no flame,
//! no trail, no light source. The brightness steps down through [`BoulderSettings::glow_steps`]
//! shared materials, evenly spaced in `1/T` (so in stops), and a rock's component is written only
//! when it changes step.

use std::sync::Arc;

use regia_app::FixedTime;
use regia_app::prelude::*;
use regia_core::math::Vec3;
use regia_physics::PhysicsQuery;

use regia_render::quality::QualityTier;
use regia_render::{Camera, CpuMaterial, CpuMesh, LabVertex, MeshRenderer};
use regia_scene::GlobalTransform;
use regia_vfx::debris_mesh::{DebrisBursts, DebrisClass, DebrisClassSpec, DebrisClock, DebrisSpec};
use regia_vfx::fire_light::blackbody_linear_rgb;

use super::super::apply::KindQuery;
use super::law::{self, DARK_K};
use super::{BoulderSettings, BoulderView, BoulderViews, Boulders, GroundBurst, ThrownBoulder, cast_down};

/// Emissivity of rock.
const EMISSIVITY: f32 = 0.9;
/// Luminance of a black body at [`REFERENCE_K`], cd/m²: Planck's law under the photopic curve.
const REFERENCE_NITS: f32 = 2_371.0;
/// The temperature [`REFERENCE_NITS`] is for.
const REFERENCE_K: f32 = 1_400.0;
/// Slope of the logarithm of that luminance over `1/T` between 800 and 1 400 K, kelvin (Wien's
/// form with an effective wavelength of 0.6 µm).
const WIEN_K: f32 = 23_980.0;
/// Widest picture the view cones cover: a 21:9 screen.
const ASPECT: f32 = 2.4;
/// Smallest closed-form stone, metres.
const SMALLEST_STONE_M: f32 = 0.05;
/// Samples along one side of the ground patch the stones land on.
const PATCH: usize = 17;
/// Farthest the ground patch reaches from the burst, metres.
const PATCH_REACH_M: f32 = 300.0;

impl BoulderSettings {
    /// The level for a quality tier.
    #[must_use]
    pub const fn for_tier(tier: QualityTier) -> Self {
        match tier {
            QualityTier::MobileLow
            | QualityTier::MobileHigh
            | QualityTier::Deck
            | QualityTier::VeryLow
            | QualityTier::Low => Self::CHEAP,
            QualityTier::Medium => Self::MEDIUM,
            QualityTier::High => Self::HIGH,
            QualityTier::Ultra => Self::ULTRA,
        }
    }
}

/// How the rocks are drawn. A host sets [`Self::rock`] before the first blast; a rock that already
/// has a [`MeshRenderer`] when it is first seen keeps it, and does not glow.
#[derive(Resource, Debug)]
pub struct BoulderLook {
    /// The cold rock.
    pub rock: Arc<CpuMaterial>,
    meshes: Vec<Arc<CpuMesh>>,
    /// The hot materials, hottest first, and what they were built for.
    hot: Vec<Arc<CpuMaterial>>,
    hot_from: Option<(f32, u32)>,
}

impl Default for BoulderLook {
    fn default() -> Self {
        Self {
            rock: Arc::new(CpuMaterial {
                base_color: [0.16, 0.145, 0.13, 1.0],
                roughness: 0.92,
                ..CpuMaterial::EMPTY
            }),
            meshes: (0..law::SHAPES).map(|s| Arc::new(rock_mesh(s))).collect(),
            hot: Vec::new(),
            hot_from: None,
        }
    }
}

/// The glow step a rock's material shows: 0 is the hottest, the number of steps is cold.
#[derive(Component, Debug, Clone, Copy, PartialEq, Eq)]
pub struct GlowStep(pub u32);

pub(super) fn build(app: &mut App) {
    app.init_resource::<BoulderLook>()
        .add_systems(FixedUpdate, scatter_small_stones.after(super::drive_boulders))
        .add_systems(Update, (follow_cameras, dress_rocks, cool_rocks).chain());
}

/// Luminance of rock at `kelvin`, cd/m² (0 at and below the Draper point).
#[must_use]
pub fn rock_luminance(kelvin: f32) -> f32 {
    if kelvin.is_nan() || kelvin <= DARK_K {
        return 0.0;
    }
    EMISSIVITY * REFERENCE_NITS * (-WIEN_K * (1.0 / kelvin - 1.0 / REFERENCE_K)).exp()
}

/// The glow step of a rock at `kelvin` that started at `start_k`, of `steps`.
#[must_use]
pub fn glow_step(kelvin: f32, start_k: f32, steps: u32) -> u32 {
    if kelvin.is_nan() || kelvin <= DARK_K || start_k <= DARK_K {
        return steps;
    }
    let spent = (1.0 / kelvin - 1.0 / start_k) / (1.0 / DARK_K - 1.0 / start_k);
    ((spent.max(0.0) * steps as f32) as u32).min(steps)
}

/// The temperature step `step` of `steps` is drawn at: its hottest.
fn step_kelvin(step: u32, start_k: f32, steps: u32) -> f32 {
    let spent = step as f32 / steps.max(1) as f32;
    1.0 / (1.0 / start_k + spent * (1.0 / DARK_K - 1.0 / start_k))
}

/// The faceted mesh of a rock shape, one metre long: the convex hull its collider has.
fn rock_mesh(shape: u8) -> CpuMesh {
    let corners = law::shape_corners(shape);
    let mut mesh = CpuMesh {
        vertices: Vec::new(),
        indices: Vec::new(),
    };
    for a in 0..corners.len() {
        for b in a + 1..corners.len() {
            for c in b + 1..corners.len() {
                let (pa, mut pb, mut pc) = (corners[a], corners[b], corners[c]);
                let mut n = (pb - pa).cross(pc - pa).normalize_or_zero();
                if n.dot(pa) < 0.0 {
                    std::mem::swap(&mut pb, &mut pc);
                    n = -n;
                }
                // A hull face has every corner on or behind its plane.
                if n == Vec3::ZERO || corners.iter().any(|p| n.dot(*p - pa) > 1e-5) {
                    continue;
                }
                for p in [pa, pb, pc] {
                    mesh.indices.push(mesh.vertices.len() as u32);
                    mesh.vertices.push(LabVertex::from_pos_normal_uv(
                        p.to_array(),
                        n.to_array(),
                        [p.x + 0.5, p.z + 0.5],
                    ));
                }
            }
        }
    }
    mesh
}

/// Copies the scene's cameras into [`BoulderViews`].
fn follow_cameras(mut views: ResMut<BoulderViews>, cameras: Query<(&Camera, &GlobalTransform)>) {
    if !views.follow_cameras {
        return;
    }
    let views = &mut views.bypass_change_detection().views;
    views.clear();
    views.extend(cameras.iter().map(|(camera, at)| {
        let (_, rotation, eye) = at.0.to_scale_rotation_translation();
        let diagonal = (0.5 * camera.fov_y).tan() * (1.0f32 + ASPECT * ASPECT).sqrt();
        BoulderView {
            eye,
            forward: rotation * Vec3::NEG_Z,
            half_angle: if camera.orthographic {
                std::f32::consts::PI
            } else {
                diagonal.atan()
            },
            far: camera.far,
        }
    }));
}

/// Rocks nothing has dressed yet.
type Undressed<'w, 's> =
    Query<'w, 's, (Entity, &'static ThrownBoulder), (Added<ThrownBoulder>, Without<MeshRenderer>)>;

/// Gives new rocks their mesh.
fn dress_rocks(rocks: Undressed, look: Res<BoulderLook>, mut commands: Commands) {
    for (entity, rock) in &rocks {
        let Some(mesh) = look.meshes.get(usize::from(rock.shape)) else {
            continue;
        };
        let mut entity = commands.entity(entity);
        entity.insert(MeshRenderer::new(Arc::clone(mesh), Arc::clone(&look.rock)));
        if rock.glow.is_some() {
            entity.insert(GlowStep(u32::MAX));
        }
    }
}

/// Steps the hot rocks' materials down as they cool (span `cool_rocks`).
fn cool_rocks(
    mut rocks: Query<(Entity, &ThrownBoulder, &mut MeshRenderer, &mut GlowStep)>,
    settings: Res<BoulderSettings>,
    boulders: Res<Boulders>,
    fixed: Res<FixedTime>,
    mut look: ResMut<BoulderLook>,
    mut commands: Commands,
) {
    if rocks.is_empty() {
        return;
    }
    let _span = tracing::debug_span!("cool_rocks").entered();
    for (entity, rock, mut renderer, mut shown) in &mut rocks {
        let Some(glow) = rock.glow else { continue };
        let steps = settings.glow_steps;
        if look.hot_from != Some((glow.start_k, steps)) {
            let look = &mut *look;
            look.hot = hot_materials(&look.rock, glow.start_k, steps);
            look.hot_from = Some((glow.start_k, steps));
        }
        let step = glow_step(rock.temperature(boulders.step(), fixed.hz), glow.start_k, steps);
        if shown.0 == step {
            continue;
        }
        shown.0 = step;
        renderer.material = Arc::clone(look.hot.get(step as usize).unwrap_or(&look.rock));
        if step >= steps {
            commands.entity(entity).remove::<GlowStep>();
        }
    }
}

fn hot_materials(rock: &CpuMaterial, start_k: f32, steps: u32) -> Vec<Arc<CpuMaterial>> {
    (0..steps)
        .map(|step| {
            let kelvin = step_kelvin(step, start_k, steps);
            let rgb = blackbody_linear_rgb(kelvin);
            let luma = 0.2126 * rgb[0] + 0.7152 * rgb[1] + 0.0722 * rgb[2];
            Arc::new(CpuMaterial {
                emissive: rgb,
                emissive_intensity: rock_luminance(kelvin) / luma.max(1e-3),
                ..rock.clone()
            })
        })
        .collect()
}

/// The stones of a burst that are too small for a body: what the same crater law throws below the
/// smallest rigid rock.
#[must_use]
pub fn small_stones(burst: &GroundBurst, settings: &BoulderSettings, start_frame: u64) -> Option<DebrisSpec> {
    let crater = law::crater_radius(burst.tnt_kg);
    let top = settings.min_size_m.min(law::largest_rock(crater));
    if settings.small_stones == 0 || top <= SMALLEST_STONE_M || burst.gravity <= 0.0 {
        return None;
    }
    let speed = [
        law::launch_speed(1.0, crater, burst.gravity),
        law::launch_speed(0.0, crater, burst.gravity),
    ];
    // The closed form has linear drag: match the real, quadratic one at half the top speed for a
    // stone of the middle size.
    let size = 0.5 * (SMALLEST_STONE_M + top);
    let mass =
        law::ROCK_DENSITY * std::f32::consts::FRAC_PI_6 * law::AXES.y * law::AXES.z * size * size * size;
    let drag = 0.5 * crate::physics_wind::SEA_LEVEL_AIR_DENSITY * law::ROCK_CD * law::ROCK_AREA * size * size
        / mass
        * (0.5 * speed[1]);
    Some(DebrisSpec {
        gravity: burst.gravity,
        elevation: [35.0f32.to_radians(), 55.0f32.to_radians()],
        classes: vec![DebrisClassSpec {
            speed,
            size: [SMALLEST_STONE_M, top],
            drag,
            ..DebrisClassSpec::stone(settings.small_stones)
        }],
        ..DebrisSpec::earth_blast(burst.ground, burst.seed, start_frame)
    })
}

/// Hands the small stones of each ground burst to the closed-form debris (span
/// `scatter_small_stones`). Without `regia_vfx::DebrisPlugin` or a stone mesh nothing happens.
fn scatter_small_stones(
    mut events: MessageReader<GroundBurst>,
    settings: Res<BoulderSettings>,
    query: PhysicsQuery,
    kinds: KindQuery,
    clock: Option<Res<DebrisClock>>,
    library: Option<Res<regia_vfx::DebrisMeshLibrary>>,
    bursts: Option<ResMut<DebrisBursts>>,
) {
    if events.is_empty() {
        return;
    }
    let (Some(clock), Some(library), Some(mut bursts)) = (clock, library, bursts) else {
        events.clear();
        return;
    };
    if library.variants(DebrisClass::Stone).is_empty() {
        events.clear();
        return;
    }
    let _span = tracing::debug_span!("scatter_small_stones").entered();
    for burst in events.read() {
        let Some(spec) = small_stones(burst, &settings, clock.frame) else {
            continue;
        };
        let top = spec.classes[0].speed[1];
        let reach = (top * top / burst.gravity).min(PATCH_REACH_M);
        let patch = GroundPatch::sample(burst.ground, reach, |at| {
            cast_down(&query, &kinds, at + Vec3::Y * reach, 2.0 * reach).map(|p| p.y)
        });
        if let Err(error) = bursts.spawn(spec, &|x, z| patch.height(x, z)) {
            tracing::debug!(target: "regia_framework", "no small stones: {error}");
        }
    }
}

/// A square of ground heights around a burst.
struct GroundPatch {
    corner: [f32; 2],
    cell: f32,
    heights: Vec<f32>,
}

impl GroundPatch {
    fn sample(center: Vec3, reach: f32, ground: impl Fn(Vec3) -> Option<f32>) -> Self {
        let cell = 2.0 * reach / (PATCH - 1) as f32;
        let corner = [center.x - reach, center.z - reach];
        let heights = (0..PATCH * PATCH)
            .map(|i| {
                let at = Vec3::new(
                    corner[0] + (i % PATCH) as f32 * cell,
                    center.y,
                    corner[1] + (i / PATCH) as f32 * cell,
                );
                ground(at).unwrap_or(center.y)
            })
            .collect();
        Self {
            corner,
            cell,
            heights,
        }
    }

    /// Bilinear height, the edge's outside the square.
    fn height(&self, x: f32, z: f32) -> f32 {
        let at = |v: f32, corner: f32| {
            let v = ((v - corner) / self.cell).clamp(0.0, (PATCH - 1) as f32);
            let i = (v as usize).min(PATCH - 2);
            (i, v - i as f32)
        };
        let ((i, u), (j, v)) = (at(x, self.corner[0]), at(z, self.corner[1]));
        let h = |i: usize, j: usize| self.heights[j * PATCH + i];
        let near = h(i, j) + (h(i + 1, j) - h(i, j)) * u;
        let far = h(i, j + 1) + (h(i + 1, j + 1) - h(i, j + 1)) * u;
        near + (far - near) * v
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn glow_steps_run_from_hot_to_dark_and_dim_evenly() {
        assert_eq!(glow_step(1_400.0, 1_400.0, 32), 0);
        assert_eq!(glow_step(DARK_K, 1_400.0, 32), 32);
        assert_eq!(glow_step(300.0, 1_400.0, 32), 32);
        assert_eq!(glow_step(f32::NAN, 1_400.0, 32), 32);
        let mut last = f32::INFINITY;
        for step in 0..32 {
            let kelvin = step_kelvin(step, 1_400.0, 32);
            assert_eq!(glow_step(kelvin - 0.5, 1_400.0, 32), step);
            let nits = rock_luminance(kelvin);
            assert!(nits < last, "dimmer every step");
            assert!(last == f32::INFINITY || last / nits < 1.6, "no visible jump");
            last = nits;
        }
        assert_eq!(rock_luminance(DARK_K), 0.0);
    }

    #[test]
    fn a_rock_mesh_is_closed_and_faces_out() {
        for shape in 0..law::SHAPES {
            let mesh = rock_mesh(shape);
            // Euler: a triangulated hull of v corners has 2v - 4 faces.
            let mut used: Vec<[u32; 3]> = mesh
                .vertices
                .iter()
                .map(|v| v.position.map(f32::to_bits))
                .collect();
            used.sort_unstable();
            used.dedup();
            assert_eq!(mesh.indices.len() / 3, 2 * used.len() - 4, "shape {shape}");
            for t in mesh.vertices.as_chunks::<3>().0 {
                let [a, b, c] = t.map(|v| Vec3::from_array(v.position));
                assert!((b - a).cross(c - a).dot(Vec3::from_array(t[0].normal)) > 0.0);
            }
        }
    }

    #[test]
    fn small_stones_are_smaller_than_the_rocks_and_land_on_the_patch() {
        let burst = GroundBurst {
            ground: Vec3::new(5.0, 2.0, -3.0),
            tnt_kg: 8_000.0,
            seed: 3,
            gravity: 9.81,
        };
        let spec = small_stones(&burst, &BoulderSettings::HIGH, 10).expect("stones");
        assert_eq!(spec.total(), 384);
        assert_eq!(spec.classes[0].size[1], BoulderSettings::HIGH.min_size_m);
        let none = BoulderSettings {
            small_stones: 0,
            ..BoulderSettings::HIGH
        };
        assert!(small_stones(&burst, &none, 10).is_none());
        let slope = GroundPatch::sample(burst.ground, 80.0, |p| Some(0.5 * p.x - 0.25 * p.z));
        for (x, z) in [(5.0, -3.0), (40.3, 21.7), (-60.0, -70.0)] {
            assert!((slope.height(x, z) - (0.5 * x - 0.25 * z)).abs() < 1e-3);
        }
    }
}
