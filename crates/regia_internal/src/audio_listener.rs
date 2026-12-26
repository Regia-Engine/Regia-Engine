// SPDX-License-Identifier: MPL-2.0
//! The listener follows the camera (`docs/specs/16-audio.md` § 3). `regia_audio` does not know the
//! renderer's [`Camera`], so this system copies the active camera's transform into
//! [`AudioActiveCamera`] for the audio sync. [`DefaultPlugins`](crate::DefaultPlugins) installs it.
//! An `AudioListener` on any entity takes over, and `AudioListenerFollow::Off` turns the follow
//! off; both are decided in `regia_audio::audio_sync`.
//!
//! In a 2D project (a `[game2d]` table, spec 86 § 15.4) [`publish_camera2d`] runs after it: the
//! ears follow the first active `Camera2d` instead and the audio sync uses the 2D rules of
//! [`regia_audio::AudioListener2d`].
//!
//! A hull rig also publishes its cockpit or exterior relationship for listener coupling.

use regia_2d::Game2dConfig;
use regia_app::prelude::*;
use regia_audio::{AudioActiveCamera, AudioCameraPose, AudioCameraView, AudioListener2d, Listener2dRange};
use regia_framework::camera::ortho::Camera2d;
use regia_framework::camera::{CameraMode, CameraRig, ChaseCamera};
use regia_framework::det_hover::DetHoverHull;
use regia_platform::{PrimaryWindow, Window};
use regia_render::{Camera, RenderTarget};
use regia_scene::GlobalTransform;

/// Installs [`publish_active_camera`] and [`publish_camera2d`] before the audio sync.
#[derive(Default)]
pub struct CameraAudioListenerPlugin;

impl Plugin for CameraAudioListenerPlugin {
    fn build(&self, app: &mut App) {
        app.init_resource::<AudioCameraView>()
            .add_systems(
                PostUpdate,
                publish_active_camera
                    .in_set(PostUpdateSet::AudioSync)
                    .before(regia_audio::audio_propagation_sync)
                    .before(regia_audio::audio_sync),
            )
            .add_systems(
                PostUpdate,
                publish_camera2d
                    .in_set(PostUpdateSet::AudioSync)
                    .after(publish_active_camera)
                    .before(regia_audio::audio_sync),
            );
    }
}

/// `PostUpdate`/`AudioSync` system, after [`publish_active_camera`]: with a `[game2d]` table
/// ([`Game2dConfig::present`]) it turns the 2D listener mode on and, when an active `Camera2d`
/// exists (the first by entity, the one that drives the 2D pass), makes it the active camera for
/// the ears. Half the visible width is the virtual width (or the primary window's width) over the
/// camera's pixels per unit; the audio range is the table's `audio_range`, else half the virtual
/// width in world units. Without the table the mode is off and nothing else changes.
#[tracing::instrument(target = "regia", skip_all, level = "trace")]
pub fn publish_camera2d(
    config: Option<Res<Game2dConfig>>,
    cameras: Query<(Entity, &Camera2d, &GlobalTransform)>,
    windows: Query<&Window, With<PrimaryWindow>>,
    mode: Option<ResMut<AudioListener2d>>,
    active: Option<ResMut<AudioActiveCamera>>,
) {
    let Some(mut mode) = mode else {
        return;
    };
    let Some(config) = config.filter(|config| config.present) else {
        if mode.0.is_some() {
            mode.0 = None;
        }
        return;
    };
    let window_width = windows
        .iter()
        .next()
        .map(|window| window.logical_size.0 as f32)
        .filter(|width| width.is_finite() && *width >= 1.0)
        .unwrap_or(regia_2d::DEFAULT_VIEW_WIDTH_PX);
    let camera = cameras
        .iter()
        .filter(|(_, camera, _)| camera.active)
        .min_by_key(|(entity, ..)| *entity)
        .and_then(|(entity, camera, global)| {
            finite_camera_pose(entity, global).map(|pose| (pose, camera.pixels_per_unit))
        });
    let pixels_per_unit = camera
        .map(|(_, ppu)| ppu)
        .filter(|ppu| ppu.is_finite() && *ppu > 0.0)
        .unwrap_or_else(|| config.pixels_per_unit());
    let view_width = config
        .virtual_resolution
        .map_or(window_width, |[width, _]| width as f32);
    let range = Listener2dRange {
        view_half_width: view_width.max(1.0) * 0.5 / pixels_per_unit,
        audio_range: config.audio_range(window_width),
    };
    if mode.0 != Some(range) {
        mode.0 = Some(range);
    }
    if let (Some((pose, _)), Some(mut active)) = (camera, active)
        && active.0 != Some(pose)
    {
        active.0 = Some(pose);
    }
}

/// `PostUpdate`/`AudioSync` system: the active camera is the one the frame presents first, the
/// lowest `order` drawing to the window (the lowest entity on a tie). A camera that does not
/// draw to the window is ignored. With none drawing to the window, the ears stay at the origin
/// (`AudioActiveCamera` is `None`).
///
/// The pose comes from [`GlobalTransform::to_transform`], which keeps an identity facing when the
/// scale has collapsed. A non-finite translation or rotation is skipped, so it cannot poison the
/// listener; the next finite window camera is heard instead.
#[tracing::instrument(target = "regia", skip_all, level = "trace")]
pub fn publish_active_camera(
    cameras: Query<(Entity, &Camera, &GlobalTransform)>,
    active: Option<ResMut<AudioActiveCamera>>,
    rigs: Query<(&CameraRig, &ChaseCamera)>,
    hulls: Query<(), With<DetHoverHull>>,
    mut view: ResMut<AudioCameraView>,
) {
    let Some(mut active) = active else {
        return;
    };
    let chosen = cameras
        .iter()
        .filter(|(_, camera, _)| matches!(camera.target, RenderTarget::Window))
        .filter_map(|(entity, camera, global)| {
            finite_camera_pose(entity, global).map(|pose| (camera.order, entity, pose))
        })
        .min_by_key(|(order, entity, _)| (*order, *entity))
        .map(|(_, _, pose)| pose);
    let perspective = chosen
        .and_then(|p| rigs.get(p.entity).ok())
        .filter(|(_, chase)| hulls.contains(chase.target))
        .map_or(AudioCameraView::Independent, |(rig, chase)| match rig.mode {
            CameraMode::FirstPerson(_) => AudioCameraView::Cockpit(chase.target),
            CameraMode::ThirdPerson(_) | CameraMode::Overhead(_) | CameraMode::Free(_) => {
                AudioCameraView::Exterior(chase.target)
            }
        });
    view.set_if_neq(perspective);
    if active.0 != chosen {
        active.0 = chosen;
    }
}

/// The listener pose of `global`, or `None` when the translation or rotation is not finite.
///
/// A collapsed scale still yields a pose: `GlobalTransform::to_transform` returns an identity
/// rotation instead of reciprocating a zero axis.
fn finite_camera_pose(entity: Entity, global: &GlobalTransform) -> Option<AudioCameraPose> {
    let transform = global.to_transform();
    let position = transform.translation;
    let rotation = transform.rotation;
    if !position.is_finite() || !rotation.is_finite() || !rotation.is_normalized() {
        return None;
    }
    Some(AudioCameraPose {
        entity,
        position,
        rotation,
    })
}
