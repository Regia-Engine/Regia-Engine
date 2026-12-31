// SPDX-License-Identifier: MPL-2.0
//! Which cameras are drawn with their roll (ADR-17485).
//!
//! A camera turned by its own transform is drawn level unless it carries
//! [`CameraFullOrientation`](regia_render::CameraFullOrientation) (ADR-15937). A camera whose pose the
//! framework writes is drawn as posed: the lean of a chase camera, a roll key of a shot or a camera
//! path, a shake's roll and the photo camera's tilt. This module puts [`CameraRollDriven`] on those
//! cameras and takes it off when nothing drives them any more:
//!
//! - a [`CameraRig`], a [`CameraDriver`], a [`CinematicCamera`] (shot player, sequence takeover);
//! - a [`ShakeSensor`] or a [`PlayerCamera`] (shakes and blends);
//! - a [`PhotoView`] while photo mode is open.

use regia_app::prelude::*;
use regia_render::{Camera, CameraRollDriven};

use super::blend::PlayerCamera;
use super::driver::CameraDriver;
use super::sensor::ShakeSensor;
use super::{CameraRig, CameraSet, CinematicCamera};
use crate::photo_mode::{PhotoMode, PhotoView};

/// Present once [`install`] has run.
#[derive(Resource)]
struct RollInstalled;

/// Something in the framework writes this camera's pose.
type Driven = Or<(
    With<CameraRig>,
    With<CameraDriver>,
    With<CinematicCamera>,
    With<ShakeSensor>,
    With<PlayerCamera>,
)>;

/// Nothing in the framework writes this camera's pose, photo mode aside.
type Undriven = (
    Without<CameraRig>,
    Without<CameraDriver>,
    Without<CinematicCamera>,
    Without<ShakeSensor>,
    Without<PlayerCamera>,
);

/// Driven cameras that do not carry the marker yet.
type NewlyDriven = (With<Camera>, Without<CameraRollDriven>, Driven);

/// Photo views that do not carry the marker yet.
type UnmarkedPhotoView = (With<Camera>, With<PhotoView>, Without<CameraRollDriven>);

/// Cameras that still carry the marker and that nothing but photo mode can keep.
type MarkedUndriven = (With<Camera>, With<CameraRollDriven>, Undriven);

/// Adds [`mark_roll_driven`] once: the camera, shot and photo plugins each need it and any of them can
/// run without the others.
pub(crate) fn install(app: &mut App) {
    if app.world().contains_resource::<RollInstalled>() {
        return;
    }
    app.insert_resource(RollInstalled).add_systems(
        PostUpdate,
        mark_roll_driven
            .after(CameraSet::Cinematic)
            .after(CameraSet::Director)
            .before(PostUpdateSet::TransformPropagate),
    );
}

/// Keeps [`CameraRollDriven`] on exactly the cameras the framework poses this frame.
fn mark_roll_driven(
    mut commands: Commands,
    photo: Option<Res<PhotoMode>>,
    driven: Query<Entity, NewlyDriven>,
    photo_views: Query<Entity, UnmarkedPhotoView>,
    released: Query<(Entity, Has<PhotoView>), MarkedUndriven>,
) {
    let photo_open = photo.is_some_and(|mode| mode.state.active);
    for entity in &driven {
        commands.entity(entity).try_insert(CameraRollDriven);
    }
    if photo_open {
        for entity in &photo_views {
            commands.entity(entity).try_insert(CameraRollDriven);
        }
    }
    for (entity, photo_view) in &released {
        if !(photo_view && photo_open) {
            commands.entity(entity).try_remove::<CameraRollDriven>();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn app() -> App {
        let mut app = App::new();
        install(&mut app);
        install(&mut app);
        app
    }

    fn draws_roll(app: &App, camera: Entity) -> bool {
        regia_render::camera_draws_roll(app.world().entity(camera))
    }

    #[test]
    fn a_plain_camera_stays_level_and_a_driven_one_rolls_while_driven() {
        let mut app = app();
        let plain = app.world_mut().spawn(Camera::default()).id();
        let rig = app
            .world_mut()
            .spawn((Camera::default(), CameraRig::default()))
            .id();
        let shot = app.world_mut().spawn((Camera::default(), CinematicCamera)).id();
        app.update();
        assert!(!draws_roll(&app, plain));
        assert!(draws_roll(&app, rig));
        assert!(draws_roll(&app, shot));

        app.world_mut().entity_mut(shot).remove::<CinematicCamera>();
        app.update();
        assert!(!draws_roll(&app, shot), "the shot has let go of the camera");
        assert!(draws_roll(&app, rig));
    }

    #[test]
    fn the_photo_view_rolls_only_while_photo_mode_is_open() {
        let mut app = app();
        app.insert_resource(PhotoMode::default());
        let view = app.world_mut().spawn((Camera::default(), PhotoView)).id();
        app.update();
        assert!(!draws_roll(&app, view));
        app.world_mut().resource_mut::<PhotoMode>().state.active = true;
        app.update();
        assert!(draws_roll(&app, view));
        app.update();
        assert!(
            draws_roll(&app, view),
            "the marker stays while photo mode is open"
        );
        app.world_mut().resource_mut::<PhotoMode>().state.active = false;
        app.update();
        assert!(!draws_roll(&app, view));
    }

    #[test]
    fn a_marker_set_by_the_game_outlives_the_shot() {
        let mut app = app();
        let camera = app
            .world_mut()
            .spawn((
                Camera::default(),
                CinematicCamera,
                regia_render::CameraFullOrientation,
            ))
            .id();
        app.update();
        app.world_mut().entity_mut(camera).remove::<CinematicCamera>();
        app.update();
        assert!(draws_roll(&app, camera));
    }
}
