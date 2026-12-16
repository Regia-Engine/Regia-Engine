// SPDX-License-Identifier: MPL-2.0
//! Water bodies as extended sound sources (ADR-11235 § 1, `docs/specs/16-audio.md` § 3g).
//!
//! An entity with a `regia_terrain` `WaterBody`, an `AudioEmitter` and the [`WaterSound`] marker
//! plays as a line source: along the ribbon's centreline for a stream or river, around the
//! rectangle's edge (a closed line) for a lake or the sea, where the water meets the land. The
//! [`regia_audio::AudioExtendedSource`] is built from the body and rebuilt whenever the body (or the
//! marker's tuning) changes, so editing a creek's points moves its sound with it. The variation seed
//! comes from the entity, so two creeks never vary in step.
//!
//! [`WaterAudioPlugin`] adds [`water_sound_sync`] (opt-in, not in `regia::DefaultPlugins`); the
//! acoustics system (`regia_audio::AcousticsPlugin`) then hears the line like any other.

use regia_app::{App, Plugin, Update};
use regia_audio::acoustics::{ExtendedShape, ExtendedSource};
use regia_audio::{AudioEmitter, AudioExtendedSource};
use regia_ecs::prelude::*;
use regia_terrain::water_body::{WaterBody, WaterShape};

/// Marks a water body whose emitter plays as a line along its water (see the module docs).
#[derive(Component, Clone, Copy, Debug, PartialEq)]
pub struct WaterSound {
    /// Distance from the water where the line plays at the sound's authored level, metres.
    pub reference_m: f32,
    /// Per-stretch level variation, ± dB.
    pub variation_db: f32,
}

impl Default for WaterSound {
    fn default() -> Self {
        Self {
            reference_m: 2.0,
            variation_db: 3.0,
        }
    }
}

/// The line source a water body sounds as: its ribbon centreline (a stream), the closed edge of
/// its plane (a lake or the sea) or outline, or the edge of a mesh body's plan box. `None` for a
/// ribbon with fewer than two points or an empty mesh.
pub fn water_source(body: &WaterBody, sound: &WaterSound, seed: u64) -> Option<ExtendedSource> {
    let shape = match &body.shape {
        WaterShape::Ribbon { points } => {
            if points.len() < 2 {
                return None;
            }
            ExtendedShape::Line {
                points: points.iter().map(|p| p.position).collect(),
                closed: false,
            }
        }
        WaterShape::Plane {
            center, half_extent, ..
        } => {
            let [cx, y, cz] = *center;
            let [hx, hz] = *half_extent;
            ExtendedShape::Line {
                points: vec![
                    [cx - hx, y, cz - hz],
                    [cx + hx, y, cz - hz],
                    [cx + hx, y, cz + hz],
                    [cx - hx, y, cz + hz],
                ],
                closed: true,
            }
        }
        WaterShape::Outline { level, outline, .. } => {
            if outline.len() < 3 {
                return None;
            }
            ExtendedShape::Line {
                points: outline.iter().map(|&[x, z]| [x, *level, z]).collect(),
                closed: true,
            }
        }
        // A mesh body (ADR-14610) sounds as the edge of its plan box at its mid height: a closed
        // line like a plane's, without walking the mesh for its boundary loops.
        WaterShape::Mesh { vertices, indices } => {
            let (lo, hi) = regia_terrain::water_body::mesh_shape::mesh_bounds(vertices, indices)?;
            let y = 0.5 * (lo[1] + hi[1]);
            ExtendedShape::Line {
                points: vec![
                    [lo[0], y, lo[2]],
                    [hi[0], y, lo[2]],
                    [hi[0], y, hi[2]],
                    [lo[0], y, hi[2]],
                ],
                closed: true,
            }
        }
    };
    let mut source = ExtendedSource::with_shape(shape).seeded(seed);
    if sound.reference_m.is_finite() && sound.reference_m > 0.01 {
        source.reference_m = sound.reference_m;
    }
    if sound.variation_db.is_finite() {
        source.variation_db = sound.variation_db.clamp(0.0, 24.0);
    }
    Some(source)
}

type WaterSoundQuery<'w, 's> = Query<
    'w,
    's,
    (
        Entity,
        &'static WaterBody,
        &'static WaterSound,
        Option<&'static AudioExtendedSource>,
    ),
    With<AudioEmitter>,
>;

/// `Update` system (added by [`WaterAudioPlugin`]): keeps each marked water body's
/// [`AudioExtendedSource`] equal to [`water_source`] of the body.
pub fn water_sound_sync(mut commands: Commands, bodies: WaterSoundQuery) {
    for (entity, body, sound, current) in &bodies {
        match water_source(body, sound, entity.to_bits()) {
            Some(source) => {
                if current.is_none_or(|c| c.0 != source) {
                    commands.entity(entity).insert(AudioExtendedSource(source));
                }
            }
            None => {
                if current.is_some() {
                    commands.entity(entity).remove::<AudioExtendedSource>();
                }
            }
        }
    }
}

/// Adds [`water_sound_sync`].
#[derive(Debug, Default, Clone, Copy)]
pub struct WaterAudioPlugin;

impl Plugin for WaterAudioPlugin {
    fn build(&self, app: &mut App) {
        app.add_systems(Update, water_sound_sync);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use regia_terrain::water_body::{RibbonPoint, WaterLook};

    fn creek() -> WaterBody {
        WaterBody::ribbon(
            (0..5)
                .map(|i| RibbonPoint {
                    position: [i as f32 * 10.0, 0.5, 0.0],
                    width: 2.0,
                    depth: 0.4,
                    speed: None,
                })
                .collect(),
            WaterLook::default(),
        )
    }

    #[test]
    fn a_ribbon_is_a_line_along_its_centreline_and_a_plane_a_closed_shore() {
        let source = water_source(&creek(), &WaterSound::default(), 7).expect("line");
        match &source.shape {
            ExtendedShape::Line { points, closed } => {
                assert_eq!(points.len(), 5);
                assert_eq!(points[4], [40.0, 0.5, 0.0]);
                assert!(!closed);
            }
            ExtendedShape::Area { .. } => panic!("a ribbon is a line"),
        }
        assert_eq!(source.seed, 7);
        let lake = WaterBody::plane([0.0, 1.0, 0.0], [20.0, 10.0], WaterLook::default());
        let shore = water_source(&lake, &WaterSound::default(), 1).expect("shore");
        let prepared = shore.prepare().expect("valid");
        assert!(
            (prepared.length_m() - 120.0).abs() < 1e-3,
            "perimeter {}",
            prepared.length_m()
        );
        let short = WaterBody::ribbon(Vec::new(), WaterLook::default());
        assert!(water_source(&short, &WaterSound::default(), 1).is_none());
    }

    #[test]
    fn a_mesh_body_is_a_closed_loop_round_its_plan_box_at_mid_height() {
        use regia_terrain::water_body::WaterMeshVertex;
        let vertices = [[0.0, 1.0, 0.0], [8.0, 3.0, 0.0], [0.0, 1.0, 4.0]]
            .map(WaterMeshVertex::at)
            .to_vec();
        let body = match WaterBody::mesh(
            vertices,
            vec![0, 1, 2],
            regia_core::glam::Mat4::IDENTITY,
            WaterLook::default(),
        ) {
            Ok(body) => body,
            Err(err) => panic!("one triangle is a mesh: {err}"),
        };
        let source = water_source(&body, &WaterSound::default(), 3).expect("loop");
        match &source.shape {
            ExtendedShape::Line { points, closed } => {
                assert!(closed);
                assert_eq!(
                    points,
                    &vec![[0.0, 2.0, 0.0], [8.0, 2.0, 0.0], [8.0, 2.0, 4.0], [0.0, 2.0, 4.0]]
                );
            }
            ExtendedShape::Area { .. } => panic!("a mesh body is a line"),
        }
    }

    #[test]
    fn the_system_keeps_the_source_in_step_with_the_body() {
        let mut app = App::new();
        app.add_plugins(WaterAudioPlugin);
        let e = app
            .world_mut()
            .spawn((creek(), WaterSound::default(), AudioEmitter::default()))
            .id();
        app.update();
        let first = app
            .world()
            .get::<AudioExtendedSource>(e)
            .cloned()
            .expect("source added");
        // Moving the creek moves its sound.
        if let WaterShape::Ribbon { points } =
            &mut app.world_mut().get_mut::<WaterBody>(e).expect("body").shape
        {
            points[0].position = [-10.0, 0.5, 3.0];
        }
        app.update();
        let second = app
            .world()
            .get::<AudioExtendedSource>(e)
            .cloned()
            .expect("source kept");
        assert_ne!(first, second);
        // An unmarked body is left alone.
        let other = app.world_mut().spawn((creek(), AudioEmitter::default())).id();
        app.update();
        assert!(app.world().get::<AudioExtendedSource>(other).is_none());
    }
}
