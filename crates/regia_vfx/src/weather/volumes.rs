// SPDX-License-Identifier: MPL-2.0
//! Weather volumes: local weather the camera blends toward inside a shape (ADR-14625).
//!
//! A [`WeatherVolume`] on an entity with a [`GlobalTransform`] holds a [`WeatherState`]. Each
//! `PostUpdate`, after transform propagation, [`blend_weather_volumes`] measures every volume at
//! the eye of the active camera
//! (the window camera with the lowest `order`, or [`WeatherVolumeProbe::eye`] when a game pins
//! one) and hands the shares to the [`Weather`] resource ([`Weather::set_volume_shares`]). From
//! then on [`Weather::current`], [`Weather::rates`] and [`Weather::apply`] give the weather at the
//! camera, so the clouds, the precipitation, the air and the surfaces all follow it; the
//! weather's own state and transition ([`Weather::global_current`]) are not changed.
//!
//! # Weight
//!
//! [`WeatherVolume::weight_at`] is 0 outside the shape and on its surface, 1 from
//! [`WeatherVolume::blend_m`] meters inside the surface inward, and a Hermite smoothstep of the
//! depth between ([`inner_blend_weight`]). The band lies inside the shape so a weather front
//! drawn at the volume's edge (fog, a dust wall) is where the camera's weather starts to change,
//! and the volume's state is reached `blend_m` past it. A `blend_m` of 0, negative or not finite
//! is a hard edge: 1 on and inside the surface. [`WeatherVolumeShape::Unbound`] weighs 1
//! everywhere. A disabled volume, and a shape with no volume ([`WeatherVolumeShape::is_empty`]),
//! weighs 0.
//!
//! # Blend
//!
//! [`blend_weather_states`] groups the shares by priority and applies the tiers from the lowest
//! priority to the highest. Inside a tier the states are weight-averaged field by field
//! (`mean = Σ w·x / Σ w`, accumulated as a running lerp), and the result moves toward that mean
//! by `α = min(1, Σ w)`: a full-weight higher tier replaces what the lower tiers and the global
//! weather gave, and every number stays continuous in the camera position. The precipitation
//! kind and the cloud genus cannot be interpolated: they switch to the tier's heaviest volume
//! once `α` reaches one half (a volume without a genus keeps the one below it).
//! [`blend_weather_rates`] blends the precipitation rates the same way, through
//! [`PrecipitationRates::blend`], so a change of kind moves the rates continuously. Shares with
//! equal priority and equal weight resolve in the order given; the system sorts them by entity
//! so the result does not depend on query order.

use regia_app::prelude::*;
use regia_render::{Camera, ExposureZoneShape, RenderTarget, zone_signed_distance};
use regia_scene::{GlobalTransform, Transform};

use super::{PrecipitationRates, Weather, WeatherConfig, WeatherState};

/// Shape of a [`WeatherVolume`], in the entity's local space (the entity scale stretches it).
#[derive(Clone, Copy, Debug, PartialEq, Reflect)]
#[reflect(Default, Clone)]
pub enum WeatherVolumeShape {
    /// A box centred on the entity.
    Box {
        /// Half size along local X, Y and Z, meters (a negative component counts as its absolute
        /// value).
        half_extents: [f32; 3],
    },
    /// A sphere centred on the entity; its radius scales with the mean of the entity's X and Z
    /// scale.
    Sphere {
        /// Radius, meters (a negative value counts as its absolute value).
        radius: f32,
    },
    /// Everywhere: a level-wide weather a smaller volume of higher priority can override.
    Unbound,
}

impl Default for WeatherVolumeShape {
    fn default() -> Self {
        Self::Box {
            half_extents: [1.0, 1.0, 1.0],
        }
    }
}

impl WeatherVolumeShape {
    /// The wire name: `box`, `sphere` or `unbound`.
    #[must_use]
    pub fn name(&self) -> &'static str {
        match self {
            Self::Box { .. } => "box",
            Self::Sphere { .. } => "sphere",
            Self::Unbound => "unbound",
        }
    }

    /// Whether the shape encloses no volume: a box with a zero half extent or a sphere of
    /// radius 0. Its surface is the whole shape, so a hard edge (which counts the surface as
    /// inside) would otherwise give it full weight on a plane or at a point.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        match *self {
            Self::Box { half_extents } => half_extents.contains(&0.0),
            Self::Sphere { radius } => radius == 0.0,
            Self::Unbound => false,
        }
    }
}

/// A volume whose weather the camera takes on inside it.
///
/// It requires a [`Transform`] (identity when none is given), whose propagated
/// [`GlobalTransform`] places it. Without a [`Weather`] resource it does nothing.
///
/// # Example
///
/// ```
/// use regia_vfx::weather::{WeatherState, WeatherVolume, WeatherVolumeShape};
///
/// // A dust front 1.2 km wide; the full storm 60 m behind its face.
/// let front = WeatherVolume {
///     shape: WeatherVolumeShape::Box { half_extents: [600.0, 120.0, 40.0] },
///     blend_m: 60.0,
///     state: WeatherState { wind_m_per_s: [18.0, 3.0], gustiness: 0.9, ..WeatherState::CLEAR },
///     priority: 1,
///     ..WeatherVolume::default()
/// };
/// assert_eq!(front.shape.name(), "box");
/// ```
#[derive(Component, Reflect, Clone, Copy, Debug, PartialEq)]
#[reflect(Component, Default, Clone)]
#[require(Transform)]
pub struct WeatherVolume {
    /// A disabled volume contributes nothing.
    pub enabled: bool,
    /// Box, sphere or unbound.
    pub shape: WeatherVolumeShape,
    /// Meters inside the surface across which the weight rises from 0 to 1; 0, negative or not
    /// finite is a hard edge. Ignored by [`WeatherVolumeShape::Unbound`].
    pub blend_m: f32,
    /// The weather inside.
    pub state: WeatherState,
    /// Higher tiers are applied after lower ones (any `i32`).
    pub priority: i32,
}

impl Default for WeatherVolume {
    fn default() -> Self {
        Self {
            enabled: true,
            shape: WeatherVolumeShape::default(),
            blend_m: 0.0,
            state: WeatherState::default(),
            priority: 0,
        }
    }
}

impl WeatherVolume {
    /// World signed distance from `point` to the shape, meters (positive outside);
    /// `f32::NEG_INFINITY` for an unbound volume. A transform or point that is not finite reads
    /// as far outside.
    #[must_use]
    pub fn signed_distance(&self, world_from_local: &GlobalTransform, point: [f32; 3]) -> f32 {
        let shape = match self.shape {
            WeatherVolumeShape::Unbound => return f32::NEG_INFINITY,
            WeatherVolumeShape::Box { half_extents } => ExposureZoneShape::Box { half_extents },
            WeatherVolumeShape::Sphere { radius } => ExposureZoneShape::Capsule {
                radius,
                half_height: 0.0,
            },
        };
        zone_signed_distance(shape, world_from_local, point)
    }

    /// The volume's weight at `point`, 0–1 (see the module docs). A shape with no volume (a box
    /// with a zero half extent, a sphere of radius 0) weighs 0 everywhere.
    #[must_use]
    pub fn weight_at(&self, world_from_local: &GlobalTransform, point: [f32; 3]) -> f32 {
        if !self.enabled || self.shape.is_empty() {
            return 0.0;
        }
        match self.shape {
            WeatherVolumeShape::Unbound => 1.0,
            _ => inner_blend_weight(self.signed_distance(world_from_local, point), self.blend_m),
        }
    }
}

/// The weight at `signed_distance` (positive outside) of a volume whose blend band lies
/// `blend_m` meters inside its surface: 0 outside and on the surface, 1 from `blend_m` inside
/// inward, `h(depth / blend_m)` between, with `h(t) = t²(3 − 2t)`. A `blend_m` of 0, negative or
/// not finite is a hard edge (1 when `signed_distance <= 0`); a non-finite distance weighs 0
/// (`-∞`, the unbound distance, weighs 1).
///
/// ```
/// use regia_vfx::weather::inner_blend_weight;
///
/// assert_eq!(inner_blend_weight(5.0, 60.0), 0.0);
/// assert_eq!(inner_blend_weight(0.0, 60.0), 0.0);
/// assert_eq!(inner_blend_weight(-30.0, 60.0), 0.5);
/// assert_eq!(inner_blend_weight(-60.0, 60.0), 1.0);
/// assert_eq!(inner_blend_weight(0.0, 0.0), 1.0);
/// ```
#[must_use]
pub fn inner_blend_weight(signed_distance: f32, blend_m: f32) -> f32 {
    if signed_distance == f32::NEG_INFINITY {
        return 1.0;
    }
    if !signed_distance.is_finite() {
        return 0.0;
    }
    if !blend_m.is_finite() || blend_m <= 0.0 {
        return if signed_distance <= 0.0 { 1.0 } else { 0.0 };
    }
    let depth = -signed_distance;
    if depth <= 0.0 {
        return 0.0;
    }
    if depth >= blend_m {
        return 1.0;
    }
    let t = depth / blend_m;
    t * t * (3.0 - 2.0 * t)
}

/// One volume's share at the eye: the input of [`blend_weather_states`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct WeatherVolumeShare {
    /// The volume's state.
    pub state: WeatherState,
    /// Its weight at the eye, `0..1` (a weight that is not finite or not above 0 is dropped,
    /// above 1 counts as 1).
    pub weight: f32,
    /// Its priority.
    pub priority: i32,
}

/// `share` as it counts in a blend: `None` when its weight is not finite or not above 0, else
/// its weight clamped to 1 and its state sanitized.
pub(crate) fn normalized_share(share: WeatherVolumeShare) -> Option<WeatherVolumeShare> {
    (share.weight.is_finite() && share.weight > 0.0).then(|| WeatherVolumeShare {
        state: share.state.sanitized(),
        weight: share.weight.min(1.0),
        priority: share.priority,
    })
}

/// Replaces `out` with the shares that count ([`normalized_share`]), stably sorted by priority
/// (lowest first) so each tier is a contiguous run in the caller's order. Reuses `out`'s
/// capacity, and skips the sort when the shares already come in priority order.
pub(crate) fn normalize_shares_into(
    out: &mut Vec<WeatherVolumeShare>,
    shares: impl IntoIterator<Item = WeatherVolumeShare>,
) {
    out.clear();
    out.extend(shares.into_iter().filter_map(normalized_share));
    if !out.is_sorted_by_key(|s| s.priority) {
        out.sort_by_key(|s| s.priority);
    }
}

/// `a` moved toward `b` by `t` on every number; the kind and genus stay `a`'s.
fn mix_numbers(a: WeatherState, b: WeatherState, t: f32) -> WeatherState {
    let mix = |x: f32, y: f32| x + (y - x) * t;
    WeatherState {
        coverage: mix(a.coverage, b.coverage),
        cloud_type: mix(a.cloud_type, b.cloud_type),
        density: mix(a.density, b.density),
        wind_m_per_s: [
            mix(a.wind_m_per_s[0], b.wind_m_per_s[0]),
            mix(a.wind_m_per_s[1], b.wind_m_per_s[1]),
        ],
        precipitation: mix(a.precipitation, b.precipitation),
        genus: a.genus,
        temperature_c: mix(a.temperature_c, b.temperature_c),
        precipitation_kind: a.precipitation_kind,
        gustiness: mix(a.gustiness, b.gustiness),
    }
}

/// Calls `tier` with each priority tier of `shares` (already normalized), lowest first.
fn for_each_tier(shares: &[WeatherVolumeShare], mut tier: impl FnMut(&[WeatherVolumeShare])) {
    for run in shares.chunk_by(|a, b| a.priority == b.priority) {
        tier(run);
    }
}

/// The tier's total weight capped at 1 and its heaviest share (the first of equal weights).
fn tier_alpha_and_heaviest(run: &[WeatherVolumeShare]) -> (f32, WeatherVolumeShare) {
    let total: f32 = run.iter().map(|s| s.weight).sum();
    let mut heaviest = run[0];
    for share in &run[1..] {
        if share.weight > heaviest.weight {
            heaviest = *share;
        }
    }
    (total.min(1.0), heaviest)
}

/// `base` with the volume shares blended over it (see the module docs). No shares returns `base`
/// unchanged, bit for bit.
#[must_use]
pub fn blend_weather_states(base: WeatherState, shares: &[WeatherVolumeShare]) -> WeatherState {
    let mut normalized = Vec::new();
    normalize_shares_into(&mut normalized, shares.iter().copied());
    blend_normalized_states(base, &normalized)
}

/// [`blend_weather_states`] over shares already normalized ([`normalize_shares_into`]); does not
/// allocate.
pub(crate) fn blend_normalized_states(base: WeatherState, shares: &[WeatherVolumeShare]) -> WeatherState {
    if shares.is_empty() {
        return base;
    }
    let mut out = base;
    for_each_tier(shares, |run| {
        let mut mean = run[0].state;
        let mut sum = run[0].weight;
        for share in &run[1..] {
            sum += share.weight;
            mean = mix_numbers(mean, share.state, share.weight / sum);
        }
        let (alpha, heaviest) = tier_alpha_and_heaviest(run);
        out = if alpha >= 1.0 && run.len() == 1 {
            // A lone full-weight volume is its own state exactly.
            WeatherState {
                genus: heaviest.state.genus.or(out.genus),
                ..heaviest.state
            }
        } else {
            mix_numbers(out, mean, alpha)
        };
        if alpha >= 0.5 {
            out.precipitation_kind = heaviest.state.precipitation_kind;
            out.genus = heaviest.state.genus.or(out.genus);
        }
    });
    out.sanitized()
}

/// `base` rates with the volume shares' rates blended over them by the same tiers and weights as
/// [`blend_weather_states`], each step a [`PrecipitationRates::blend`]. No shares returns `base`.
#[must_use]
pub fn blend_weather_rates(
    base: PrecipitationRates,
    shares: &[WeatherVolumeShare],
    config: &WeatherConfig,
) -> PrecipitationRates {
    let mut normalized = Vec::new();
    normalize_shares_into(&mut normalized, shares.iter().copied());
    blend_normalized_rates(base, &normalized, config)
}

/// [`blend_weather_rates`] over shares already normalized ([`normalize_shares_into`]); does not
/// allocate.
pub(crate) fn blend_normalized_rates(
    base: PrecipitationRates,
    shares: &[WeatherVolumeShare],
    config: &WeatherConfig,
) -> PrecipitationRates {
    if shares.is_empty() {
        return base;
    }
    let mut out = base;
    for_each_tier(shares, |run| {
        let mut mean = run[0].state.rates(config);
        let mut sum = run[0].weight;
        for share in &run[1..] {
            sum += share.weight;
            mean = PrecipitationRates::blend(&mean, &share.state.rates(config), share.weight / sum, config);
        }
        let (alpha, _) = tier_alpha_and_heaviest(run);
        out = if alpha >= 1.0 {
            mean
        } else {
            PrecipitationRates::blend(&out, &mean, alpha, config)
        };
    });
    out
}

/// Where [`blend_weather_volumes`] samples the volumes, and what it found there.
#[derive(Resource, Clone, Debug, Default, PartialEq)]
pub struct WeatherVolumeProbe {
    /// A world point to sample instead of the active camera's eye (a server, a cutscene rig).
    /// `None` (the default) follows the camera.
    pub eye: Option<[f32; 3]>,
    /// The point sampled on the last update; `None` without a camera or a pinned eye.
    pub sampled_eye: Option<[f32; 3]>,
    /// Each volume that reached the eye on the last update: its entity and weight, in blend
    /// order.
    pub reached: Vec<(Entity, f32)>,
    /// Volumes found on the last update (reaching the eye or not).
    pub volume_count: usize,
}

/// The window camera with the lowest `order` (ties: the lowest entity) and its eye.
fn active_eye(cameras: &Query<(Entity, &Camera, &GlobalTransform)>) -> Option<[f32; 3]> {
    cameras
        .iter()
        .filter(|(_, camera, _)| matches!(camera.target, RenderTarget::Window))
        .min_by_key(|(entity, camera, _)| (camera.order, *entity))
        .map(|(_, _, world)| world.0.translation.to_array())
}

/// `PostUpdate`, after transform propagation and before [`super::drive_cloud_weather`]: measures
/// every [`WeatherVolume`] at the probe's eye and hands the shares to the [`Weather`] resource.
/// The transforms are the ones propagated this frame, so a camera or volume moved this frame is
/// sampled this frame. Without a [`Weather`] resource it does nothing; without volumes or an eye
/// the weather is the global one. Steady frames do not allocate: the scratch list keeps its
/// capacity and the [`Weather`] is only written (and marked changed) when the shares differ.
pub fn blend_weather_volumes(
    volumes: Query<(Entity, &WeatherVolume, &GlobalTransform)>,
    cameras: Query<(Entity, &Camera, &GlobalTransform)>,
    weather: Option<ResMut<Weather>>,
    probe: Option<ResMut<WeatherVolumeProbe>>,
    mut found: Local<Vec<(Entity, WeatherVolumeShare)>>,
) {
    let Some(mut weather) = weather else {
        return;
    };
    let _span = tracing::trace_span!("blend_weather_volumes").entered();
    let pinned = probe.as_ref().and_then(|p| p.eye);
    let eye = pinned.or_else(|| active_eye(&cameras));
    found.clear();
    let mut count = 0;
    for (entity, volume, world) in &volumes {
        count += 1;
        let Some(eye) = eye else { continue };
        let weight = volume.weight_at(world, eye);
        if weight.is_finite() && weight > 0.0 {
            found.push((
                entity,
                WeatherVolumeShare {
                    state: volume.state,
                    weight,
                    priority: volume.priority,
                },
            ));
        }
    }
    // Entities are unique, so the unstable sort is deterministic (and never allocates).
    found.sort_unstable_by_key(|(entity, share)| (share.priority, *entity));
    if let Some(mut probe) = probe {
        let probe = &mut *probe;
        probe.sampled_eye = eye;
        probe.volume_count = count;
        probe.reached.clear();
        probe
            .reached
            .extend(found.iter().map(|(entity, share)| (*entity, share.weight)));
    }
    let shares = found.iter().filter_map(|(_, share)| normalized_share(*share));
    if !weather.volume_shares().iter().copied().eq(shares.clone()) {
        weather.set_volume_shares(shares);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::weather::PrecipitationKind;
    use regia_core::math::Vec3;

    fn share(state: WeatherState, weight: f32, priority: i32) -> WeatherVolumeShare {
        WeatherVolumeShare {
            state,
            weight,
            priority,
        }
    }

    #[test]
    fn kib_terrain_live_revisions_weather_volume_is_reflected_for_level_save() {
        let mut app = App::new();
        app.add_plugins((regia_app::MinimalPlugins, crate::weather::WeatherPlugin));
        let registry = app.world().resource::<regia_ecs::reflect::AppTypeRegistry>();
        let registered = registry
            .read()
            .get(std::any::TypeId::of::<WeatherVolume>())
            .is_some_and(|registration| {
                registration
                    .data::<regia_ecs::reflect::ReflectComponent>()
                    .is_some()
            });
        assert!(registered, "WeatherVolume is reflected and saved as a component");
    }

    #[test]
    fn kib_terrain_live_revisions_weather_volume_level_roundtrip() {
        use regia_ecs::reflect::FromReflect;
        use regia_render::CloudGenus;

        let mut app = App::new();
        app.add_plugins((regia_app::MinimalPlugins, crate::weather::WeatherPlugin));
        let volume = WeatherVolume {
            enabled: false,
            shape: WeatherVolumeShape::Box {
                half_extents: [2.0, 3.0, 4.0],
            },
            blend_m: 1.5,
            state: WeatherState {
                genus: Some(CloudGenus::Cirrus),
                precipitation_kind: PrecipitationKind::Snow,
                temperature_c: 40.0,
                ..WeatherState::FAIR
            },
            priority: 7,
        };
        let registry = app
            .world()
            .resource::<regia_ecs::reflect::AppTypeRegistry>()
            .read();
        let registration = registry
            .get(std::any::TypeId::of::<WeatherVolume>())
            .expect("WeatherVolume registration");
        let mut codec = regia_ecs::serialize::ReflectCodec::new(&registry);
        let text = codec.to_ron_typed(&volume).expect("encode");
        let value = codec.from_ron_typed(&text, registration).expect("decode");
        let loaded = WeatherVolume::from_reflect(value.as_partial_reflect()).expect("concrete");
        assert!(!loaded.enabled);
        assert_eq!(loaded.blend_m, 1.5);
        assert_eq!(loaded.priority, 7);
        assert_eq!(
            loaded.shape,
            WeatherVolumeShape::Box {
                half_extents: [2.0, 3.0, 4.0],
            }
        );
        assert_eq!(loaded.state.genus, Some(CloudGenus::Cirrus));
        assert_eq!(loaded.state.precipitation_kind, PrecipitationKind::Snow);
        assert!((loaded.state.temperature_c - 40.0).abs() < 1.0e-4);
        assert_eq!(loaded, volume, "{text}");

        // Full level scene-file roundtrip through snapshot_scene -> RON -> spawn_scene.
        use regia_render::{Camera, RenderTarget};
        use regia_scene::ScenePlugin;
        use regia_scene::format::SceneFile;
        use regia_scene::spawn::{SnapshotFilter, SpawnOptions, snapshot_scene, spawn_scene};

        let active_volume = WeatherVolume {
            enabled: true,
            ..volume
        };
        let mut source = App::new();
        source.add_plugins((
            regia_app::MinimalPlugins,
            ScenePlugin,
            crate::weather::WeatherPlugin,
        ));
        source.world_mut().spawn((
            regia_scene::prelude::EntityGuid::new_random(),
            regia_scene::prelude::Name::new("StormZone"),
            Transform::from_translation(Vec3::new(10.0, 0.0, 0.0)),
            active_volume,
        ));
        let file = snapshot_scene(source.world_mut(), &SnapshotFilter::default()).expect("snapshot");
        let ron = file.to_ron_string().expect("scene RON");
        let reparsed = SceneFile::from_ron_str(&ron).expect("parse scene RON");

        let mut dest = App::new();
        dest.add_plugins((
            regia_app::MinimalPlugins,
            ScenePlugin,
            crate::weather::WeatherPlugin,
        ));
        dest.insert_resource(crate::Weather::new(WeatherState::FAIR));
        let spawned = spawn_scene(dest.world_mut(), &reparsed, &SpawnOptions::default()).expect("spawn");
        assert!(
            spawned.warnings.is_empty(),
            "level reload had warnings: {:?}",
            spawned.warnings
        );
        let restored: Vec<WeatherVolume> = dest
            .world_mut()
            .query::<&WeatherVolume>()
            .iter(dest.world())
            .copied()
            .collect();
        assert_eq!(
            restored,
            vec![active_volume],
            "level roundtrip preserves WeatherVolume"
        );
        dest.world_mut().spawn((
            Camera {
                target: RenderTarget::Window,
                ..Camera::default()
            },
            Transform::from_translation(Vec3::new(10.0, 0.0, 0.0)),
        ));
        dest.update();
        let sampled = dest.world().resource::<crate::Weather>().current();
        assert!(
            (sampled.temperature_c - 40.0).abs() < 1.0e-3,
            "reloaded volume drives weather at its saved transform: {sampled:?}"
        );
    }

    #[test]
    fn kib_terrain_live_revisions_same_frame_moved_camera_uses_current_transform() {
        use regia_render::{Camera, RenderTarget};
        use regia_scene::ScenePlugin;

        let mut app = App::new();
        app.add_plugins((
            regia_app::MinimalPlugins,
            ScenePlugin,
            crate::weather::WeatherPlugin,
        ));
        app.insert_resource(crate::Weather::new(WeatherState::FAIR));
        app.world_mut().spawn((
            WeatherVolume {
                shape: WeatherVolumeShape::Box {
                    half_extents: [10.0, 10.0, 10.0],
                },
                blend_m: 0.0,
                state: WeatherState {
                    temperature_c: 40.0,
                    ..WeatherState::FAIR
                },
                ..WeatherVolume::default()
            },
            Transform::IDENTITY,
        ));
        let camera = app
            .world_mut()
            .spawn((
                Camera {
                    target: RenderTarget::Window,
                    ..Camera::default()
                },
                Transform::from_translation(Vec3::new(100.0, 0.0, 0.0)),
            ))
            .id();
        app.update();
        let temperature = app.world().resource::<crate::Weather>().current().temperature_c;
        assert!(
            (temperature - WeatherState::FAIR.temperature_c).abs() < 1.0e-3,
            "a camera moved this frame is outside the volume, weather {temperature}"
        );

        // Move camera into volume on frame 2: takes effect on frame 2.
        app.world_mut()
            .get_mut::<Transform>(camera)
            .expect("camera")
            .translation = Vec3::ZERO;
        app.update();
        let inside = app.world().resource::<crate::Weather>().current().temperature_c;
        assert!(
            (inside - 40.0).abs() < 1.0e-3,
            "moving camera inside uses current frame transform, weather {inside}"
        );

        // Move camera back outside on frame 3: takes effect on frame 3.
        app.world_mut()
            .get_mut::<Transform>(camera)
            .expect("camera")
            .translation = Vec3::new(100.0, 0.0, 0.0);
        app.update();
        let outside = app.world().resource::<crate::Weather>().current().temperature_c;
        assert!(
            (outside - WeatherState::FAIR.temperature_c).abs() < 1.0e-3,
            "moving camera outside uses current frame transform, weather {outside}"
        );
    }

    #[test]
    fn kib_terrain_live_revisions_same_frame_moved_volume_uses_current_transform() {
        use regia_render::{Camera, RenderTarget};
        use regia_scene::ScenePlugin;

        let mut app = App::new();
        app.add_plugins((
            regia_app::MinimalPlugins,
            ScenePlugin,
            crate::weather::WeatherPlugin,
        ));
        app.insert_resource(crate::Weather::new(WeatherState::FAIR));
        let volume = app
            .world_mut()
            .spawn((
                WeatherVolume {
                    shape: WeatherVolumeShape::Box {
                        half_extents: [10.0, 10.0, 10.0],
                    },
                    blend_m: 0.0,
                    state: WeatherState {
                        temperature_c: 40.0,
                        ..WeatherState::FAIR
                    },
                    ..WeatherVolume::default()
                },
                Transform::from_translation(Vec3::new(100.0, 0.0, 0.0)),
            ))
            .id();
        app.world_mut().spawn((
            Camera {
                target: RenderTarget::Window,
                ..Camera::default()
            },
            Transform::IDENTITY,
        ));
        app.update();
        let temperature = app.world().resource::<crate::Weather>().current().temperature_c;
        assert!(
            (temperature - WeatherState::FAIR.temperature_c).abs() < 1.0e-3,
            "a volume moved this frame no longer covers the camera, weather {temperature}"
        );

        // Move volume onto camera on frame 2: takes effect on frame 2.
        app.world_mut()
            .get_mut::<Transform>(volume)
            .expect("volume")
            .translation = Vec3::ZERO;
        app.update();
        let covered = app.world().resource::<crate::Weather>().current().temperature_c;
        assert!(
            (covered - 40.0).abs() < 1.0e-3,
            "moving volume onto camera uses current frame transform, weather {covered}"
        );

        // Move volume away on frame 3: takes effect on frame 3.
        app.world_mut()
            .get_mut::<Transform>(volume)
            .expect("volume")
            .translation = Vec3::new(100.0, 0.0, 0.0);
        app.update();
        let cleared = app.world().resource::<crate::Weather>().current().temperature_c;
        assert!(
            (cleared - WeatherState::FAIR.temperature_c).abs() < 1.0e-3,
            "moving volume off camera uses current frame transform, weather {cleared}"
        );
    }

    #[test]
    fn weight_rises_inside_the_edge_with_a_smoothstep() {
        assert_eq!(inner_blend_weight(1.0, 10.0), 0.0);
        assert_eq!(inner_blend_weight(0.0, 10.0), 0.0);
        assert_eq!(inner_blend_weight(-10.0, 10.0), 1.0);
        assert_eq!(inner_blend_weight(-100.0, 10.0), 1.0);
        assert_eq!(inner_blend_weight(-5.0, 10.0), 0.5);
        let mut last = 0.0;
        for i in 1..100 {
            let w = inner_blend_weight(-(i as f32) * 0.1, 10.0);
            assert!(w > last, "monotonic at depth {}", i as f32 * 0.1);
            last = w;
        }
        assert_eq!(
            inner_blend_weight(0.0, 0.0),
            1.0,
            "hard edge includes the surface"
        );
        assert_eq!(inner_blend_weight(0.1, 0.0), 0.0);
        assert_eq!(
            inner_blend_weight(-1.0, f32::NAN),
            1.0,
            "a NaN band is a hard edge"
        );
        assert_eq!(inner_blend_weight(f32::NAN, 10.0), 0.0);
        assert_eq!(inner_blend_weight(f32::INFINITY, 10.0), 0.0);
        assert_eq!(inner_blend_weight(f32::NEG_INFINITY, 10.0), 1.0);
    }

    #[test]
    fn shapes_measure_in_world_space() {
        let world = GlobalTransform::IDENTITY.mul_transform(&Transform {
            translation: Vec3::new(100.0, 0.0, 0.0),
            scale: Vec3::splat(2.0),
            ..Transform::default()
        });
        let cube = WeatherVolume {
            shape: WeatherVolumeShape::Box {
                half_extents: [5.0, 5.0, 5.0],
            },
            blend_m: 4.0,
            ..WeatherVolume::default()
        };
        // Scaled 2×: the face is 10 m from the centre.
        assert!((cube.signed_distance(&world, [112.0, 0.0, 0.0]) - 2.0).abs() < 1e-4);
        assert_eq!(cube.weight_at(&world, [110.0, 0.0, 0.0]), 0.0);
        assert_eq!(cube.weight_at(&world, [106.0, 0.0, 0.0]), 1.0);
        let ball = WeatherVolume {
            shape: WeatherVolumeShape::Sphere { radius: 3.0 },
            blend_m: 2.0,
            ..WeatherVolume::default()
        };
        assert!((ball.signed_distance(&world, [100.0, 0.0, 8.0]) - 2.0).abs() < 1e-4);
        // Radius 3 scaled 2× is 6 m: 5 m off-centre is 1 m deep, half of the 2 m band.
        assert!((ball.weight_at(&world, [100.0, 0.0, 5.0]) - 0.5).abs() < 1e-4);
        let everywhere = WeatherVolume {
            shape: WeatherVolumeShape::Unbound,
            ..WeatherVolume::default()
        };
        assert_eq!(everywhere.weight_at(&world, [1e6, -1e6, 0.0]), 1.0);
        let off = WeatherVolume {
            enabled: false,
            ..everywhere
        };
        assert_eq!(off.weight_at(&world, [0.0; 3]), 0.0);
        assert_eq!(cube.weight_at(&world, [f32::NAN, 0.0, 0.0]), 0.0);
    }

    #[test]
    fn empty_and_inverted_shapes() {
        let world = GlobalTransform::IDENTITY;
        // A flat box at the eye's height and a point-sized sphere at the eye, both hard-edged:
        // the surface counts as inside, so without the empty check both weighed 1.
        let flat = WeatherVolume {
            shape: WeatherVolumeShape::Box {
                half_extents: [50.0, 0.0, 50.0],
            },
            ..WeatherVolume::default()
        };
        assert!(flat.shape.is_empty());
        assert_eq!(flat.weight_at(&world, [3.0, 0.0, -4.0]), 0.0);
        let point = WeatherVolume {
            shape: WeatherVolumeShape::Sphere { radius: -0.0 },
            ..WeatherVolume::default()
        };
        assert!(point.shape.is_empty());
        assert_eq!(point.weight_at(&world, [0.0; 3]), 0.0);
        assert!(!WeatherVolumeShape::Unbound.is_empty());
        // Negative extents and radii count as their absolute values.
        let inverted = WeatherVolume {
            shape: WeatherVolumeShape::Box {
                half_extents: [-5.0, -5.0, -5.0],
            },
            blend_m: 2.0,
            ..WeatherVolume::default()
        };
        assert!(!inverted.shape.is_empty());
        assert_eq!(inverted.weight_at(&world, [0.0; 3]), 1.0);
        assert!((inverted.weight_at(&world, [4.0, 0.0, 0.0]) - 0.5).abs() < 1e-6);
        let inverted_ball = WeatherVolume {
            shape: WeatherVolumeShape::Sphere { radius: -5.0 },
            blend_m: 2.0,
            ..WeatherVolume::default()
        };
        assert_eq!(inverted_ball.weight_at(&world, [0.0; 3]), 1.0);
        assert_eq!(inverted_ball.weight_at(&world, [6.0, 0.0, 0.0]), 0.0);
    }

    #[test]
    fn no_shares_return_the_base_bit_for_bit() {
        let base = WeatherState::STORM.sanitized();
        assert_eq!(blend_weather_states(base, &[]), base);
        assert_eq!(
            blend_weather_states(
                base,
                &[
                    share(WeatherState::CLEAR, 0.0, 9),
                    share(WeatherState::CLEAR, f32::NAN, 9)
                ]
            ),
            base,
            "zero and NaN weights drop out"
        );
        let config = WeatherConfig::default();
        let rates = base.rates(&config);
        assert_eq!(blend_weather_rates(rates, &[], &config), rates);
    }

    #[test]
    fn a_full_lone_volume_is_its_state_exactly() {
        let rain = WeatherState::RAIN.sanitized();
        assert_eq!(
            blend_weather_states(WeatherState::FAIR, &[share(rain, 1.0, 0)]),
            rain
        );
        assert_eq!(
            blend_weather_states(WeatherState::FAIR, &[share(rain, 7.0, 0)]),
            rain,
            "weights cap at 1"
        );
        let config = WeatherConfig::default();
        assert_eq!(
            blend_weather_rates(WeatherState::FAIR.rates(&config), &[share(rain, 1.0, 0)], &config),
            rain.rates(&config)
        );
    }

    #[test]
    fn higher_tiers_apply_last_whatever_the_input_order() {
        let (a, b) = (WeatherState::CLEAR, WeatherState::OVERCAST.sanitized());
        let one = blend_weather_states(WeatherState::FAIR, &[share(b, 1.0, 2), share(a, 1.0, 1)]);
        let two = blend_weather_states(WeatherState::FAIR, &[share(a, 1.0, 1), share(b, 1.0, 2)]);
        assert_eq!(one, b);
        assert_eq!(two, b);
        let swapped = blend_weather_states(WeatherState::FAIR, &[share(a, 1.0, 3), share(b, 1.0, 2)]);
        assert_eq!(swapped, a);
    }

    #[test]
    fn a_tier_averages_its_volumes_and_moves_by_its_total_weight() {
        let (a, b) = (WeatherState::CLEAR, WeatherState::OVERCAST.sanitized());
        // Two halves in one tier: total weight 1, mean halfway between them.
        let mixed = blend_weather_states(WeatherState::FAIR, &[share(a, 0.5, 0), share(b, 0.5, 0)]);
        assert!(
            (mixed.coverage - 0.5 * (a.coverage + b.coverage)).abs() < 1e-6,
            "{mixed:?}"
        );
        // One quarter-weight volume: a quarter of the way from the base.
        let base = WeatherState::FAIR;
        let quarter = blend_weather_states(base, &[share(b, 0.25, 0)]);
        let expected = base.coverage + (b.coverage - base.coverage) * 0.25;
        assert!((quarter.coverage - expected).abs() < 1e-6);
        assert_eq!(
            quarter.precipitation_kind, base.precipitation_kind,
            "below half: the base's kind"
        );
    }

    #[test]
    fn the_kind_and_genus_switch_at_half_weight() {
        let snow = WeatherState {
            precipitation_kind: PrecipitationKind::Snow,
            genus: Some(regia_render::CloudGenus::Stratocumulus),
            ..WeatherState::SNOW
        };
        let below = blend_weather_states(WeatherState::FAIR, &[share(snow, 0.49, 0)]);
        let above = blend_weather_states(WeatherState::FAIR, &[share(snow, 0.5, 0)]);
        assert_eq!(below.precipitation_kind, WeatherState::FAIR.precipitation_kind);
        assert_eq!(below.genus, None);
        assert_eq!(above.precipitation_kind, PrecipitationKind::Snow);
        assert_eq!(above.genus, snow.genus);
        // A volume without a genus keeps the one below it.
        let plain = blend_weather_states(above, &[share(WeatherState::CLEAR, 1.0, 1)]);
        assert_eq!(plain.genus, snow.genus);
    }

    #[test]
    fn blends_are_continuous_in_the_weight() {
        let config = WeatherConfig::default();
        let base = WeatherState::FAIR;
        let mut prev =
            blend_weather_rates(base.rates(&config), &[share(WeatherState::RAIN, 0.0, 0)], &config);
        let mut prev_state = base;
        for i in 1..=100 {
            let w = i as f32 / 100.0;
            let shares = [share(WeatherState::RAIN, w, 0)];
            let rates = blend_weather_rates(base.rates(&config), &shares, &config);
            let state = blend_weather_states(base, &shares);
            assert!(
                (rates.rain_mm_per_h - prev.rain_mm_per_h).abs() < 1.0,
                "rates jump at {w}"
            );
            assert!(
                (state.precipitation - prev_state.precipitation).abs() <= 0.011,
                "state jumps at {w}"
            );
            prev = rates;
            prev_state = state;
        }
    }
}
