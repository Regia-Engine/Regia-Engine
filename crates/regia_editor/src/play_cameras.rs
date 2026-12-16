// SPDX-License-Identifier: MPL-2.0
//! Every viewport pane's editor camera across a play-in-editor session (ADR-14929,
//! `book/agents/editor-preferences.md`).
//!
//! When play starts, [`note_play_started`] records the edit world's pane cameras: the main
//! viewport's [`EditorCamera`], its [`ViewportLayout`] pane cameras and every viewport instance's
//! pane cameras. When the session ends, [`note_play_ended`] applies the
//! `viewport.restore_cameras_after_play` preference ([`RESTORE_PREF`], on by default): on, every
//! pane goes back to the recorded pose, whatever moved it while play ran; off, the main viewport
//! keeps the pose the play world's view ended on. View state only: nothing here touches the undo
//! stack or the level.

use regia_ecs::prelude::*;

use crate::viewport::EditorCamera;
use crate::viewport_instance::ViewportInstances;
use crate::views::ViewportLayout;

/// The preference that puts every pane's camera back when play ends.
pub const RESTORE_PREF: &str = "viewport.restore_cameras_after_play";

/// The pane count of one viewport ([`ViewportLayout::panes`]).
const PANES: usize = 4;

/// The edit world's pane cameras when the running play session began.
#[derive(Resource, Debug, Clone, PartialEq)]
pub struct PlayCameraSnapshot {
    /// The main viewport's perspective camera.
    pub main: Option<EditorCamera>,
    /// The main viewport's pane cameras, when the world has a layout.
    pub panes: Option<[EditorCamera; PANES]>,
    /// Each viewport instance's id, camera and pane cameras.
    pub instances: Vec<(u64, EditorCamera, [EditorCamera; PANES])>,
}

/// Whether the restore preference is on (it is when the world has no preferences).
#[must_use]
pub fn restore_enabled(world: &World) -> bool {
    world
        .get_resource::<crate::editor_prefs::EditorPreferences>()
        .is_none_or(|prefs| prefs.bool(RESTORE_PREF))
}

/// Records the edit world's pane cameras as play begins.
pub fn note_play_started(world: &mut World) {
    let main = world.get_resource::<EditorCamera>().cloned();
    let panes = world
        .get_resource::<ViewportLayout>()
        .map(|layout| layout.panes.clone().map(|pane| pane.camera));
    let instances = world
        .get_resource::<ViewportInstances>()
        .map(|registry| {
            registry
                .ids()
                .into_iter()
                .filter_map(|id| {
                    let instance = &registry.get(id)?.instance;
                    let panes = instance.layout.panes.clone().map(|pane| pane.camera);
                    Some((id, instance.camera.clone(), panes))
                })
                .collect()
        })
        .unwrap_or_default();
    world.insert_resource(PlayCameraSnapshot {
        main,
        panes,
        instances,
    });
}

/// Applies the restore preference as the session whose play world is `play` ends: on, the
/// recorded cameras go back; off, the main viewport adopts the play world's editor camera and
/// pane cameras. The record is dropped either way.
pub fn note_play_ended(world: &mut World, play: &World) {
    let snapshot = world.remove_resource::<PlayCameraSnapshot>();
    if !restore_enabled(world) {
        if let Some(camera) = play.get_resource::<EditorCamera>() {
            world.insert_resource(camera.clone());
        }
        if let Some(played) = play.get_resource::<ViewportLayout>()
            && let Some(mut layout) = world.get_resource_mut::<ViewportLayout>()
        {
            for (pane, played) in layout.panes.iter_mut().zip(&played.panes) {
                pane.camera = played.camera.clone();
            }
        }
        return;
    }
    let Some(snapshot) = snapshot else {
        return;
    };
    if let Some(camera) = snapshot.main {
        world.insert_resource(camera);
    }
    if let Some(cameras) = snapshot.panes
        && let Some(mut layout) = world.get_resource_mut::<ViewportLayout>()
    {
        for (pane, camera) in layout.panes.iter_mut().zip(cameras) {
            pane.camera = camera;
        }
    }
    for (id, camera, panes) in snapshot.instances {
        ViewportInstances::edit(world, id, false, move |instance| {
            instance.camera = camera;
            for (pane, camera) in instance.layout.panes.iter_mut().zip(panes) {
                pane.camera = camera;
            }
        });
    }
    // The panes read the world on their next draw; a camera queued by a session during play
    // would override the restored pose.
    if let Some(mut pilots) = world.get_resource_mut::<crate::viewport_pilot::ViewportPilots>() {
        pilots.clear_pending();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use regia_core::math::Vec3;

    fn moved(camera: &EditorCamera) -> EditorCamera {
        EditorCamera {
            target: camera.target + Vec3::new(3.0, 1.0, -2.0),
            ..camera.clone()
        }
    }

    #[test]
    fn instances_go_back_and_the_off_preference_keeps_the_play_view() {
        let mut world = World::new();
        world.insert_resource(EditorCamera::default());
        world.insert_resource(ViewportLayout::default());
        ViewportInstances::publish(&mut world, &crate::viewport_instance::ViewportInstance::new(4));
        let instance_camera = |world: &World| {
            world
                .resource::<ViewportInstances>()
                .get(4)
                .map(|record| record.instance.pane_camera(0).1)
                .unwrap_or_default()
        };
        let before = instance_camera(&world);
        note_play_started(&mut world);
        ViewportInstances::edit(&mut world, 4, false, |instance| {
            let camera = moved(&instance.camera);
            instance.set_pane_camera(0, camera);
        });
        assert_ne!(instance_camera(&world), before);
        let play = World::new();
        note_play_ended(&mut world, &play);
        assert_eq!(instance_camera(&world), before, "the instance pane is back");
        assert!(!world.contains_resource::<PlayCameraSnapshot>());

        let mut prefs = crate::editor_prefs::EditorPreferences::default();
        assert!(prefs.bool(RESTORE_PREF), "on by default");
        prefs
            .set(RESTORE_PREF, &crate::editor_prefs::PrefValue::Bool(false))
            .expect("a known preference");
        world.insert_resource(prefs);
        note_play_started(&mut world);
        let mut play = World::new();
        let flown = moved(&EditorCamera::default());
        play.insert_resource(flown.clone());
        note_play_ended(&mut world, &play);
        assert_eq!(*world.resource::<EditorCamera>(), flown);
    }
}
