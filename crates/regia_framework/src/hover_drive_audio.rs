// SPDX-License-Identifier: MPL-2.0
//! Audio presentation for committed local, predicted and replicated hover hulls (ADR-15952).

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use regia_app::prelude::*;
use regia_asset::AssetServer;
use regia_audio::hover_drive::{HoverDrive, HoverDriveInput};
use regia_audio::{
    Audio, AudioEmitter, AudioError, AudioPatch, AudioPatchDef, EmitterFrame, LoopGenCache, SoundAsset,
    SoundAssets,
};
use regia_core::math::Vec3;
use regia_core::project_path::{check_relative, resolve_read};
use regia_ecs::ecs::system::SystemParam;
use regia_platform::{Vfs, VfsPath};
use regia_scene::layers::LayerParked;

use crate::det_hover::{DetHoverHull, DetHoverInput, DetHoverSet, DetHoverState};

/// Project asset path automatically tried for every hover hull.
pub const DEFAULT_DRIVE_PATCH: &str = "audio/hover-drive.audiopatch.ron";

/// Optional scene-authored controls for the sound of one hull. A hull without this component
/// uses the project patch and these defaults. An empty patch path disables its drive sound.
#[derive(Component, Reflect, Clone, Debug, PartialEq)]
#[reflect(Component, Default)]
pub struct HoverDriveSound {
    /// Patch path relative to the project's assets directory.
    pub patch: String,
    /// Available drive energy in 0..1. A reflected patch binding on `energy` overrides this input.
    pub energy: f32,
    /// Seconds for 63.2% of a spool increase.
    pub spool_up_secs: f32,
    /// Seconds for 63.2% of a spool decrease.
    pub spool_down_secs: f32,
    /// Audible range in meters.
    pub range_m: f32,
}

impl Default for HoverDriveSound {
    fn default() -> Self {
        Self {
            patch: DEFAULT_DRIVE_PATCH.into(),
            energy: 1.0,
            spool_up_secs: 0.18,
            spool_down_secs: 0.45,
            range_m: 300.0,
        }
    }
}

struct Craft {
    patch: String,
    range: f32,
    id: u64,
}

#[derive(Resource)]
struct Drives {
    assets: PathBuf,
    default_sound: HoverDriveSound,
    patches: HashMap<String, Option<AudioPatch>>,
    craft: HashMap<Entity, Craft>,
}

fn asset_path(assets: &Path, name: &str) -> Result<PathBuf, AudioError> {
    resolve_read(assets, name).map_err(|e| AudioError::Invalid(e.to_string()))
}

#[derive(SystemParam)]
struct DriveAssets<'w, 's> {
    vfs: Option<Res<'w, Vfs>>,
    server: Option<ResMut<'w, AssetServer>>,
    sounds: Option<ResMut<'w, SoundAssets>>,
    changes: MessageReader<'w, 's, regia_asset::SourceAssetChanged>,
}

fn mounted_bytes(vfs: Option<&Vfs>, name: &str) -> Result<Option<std::sync::Arc<[u8]>>, AudioError> {
    check_relative(name).map_err(|e| AudioError::Invalid(e.to_string()))?;
    let path = VfsPath::parse(&format!("assets://{name}")).map_err(|e| AudioError::Invalid(e.to_string()))?;
    let Some(vfs) = vfs.filter(|v| v.exists(&path)) else {
        return Ok(None);
    };
    vfs.read_sync(&path)
        .map(Some)
        .map_err(|e| AudioError::LoadFailed {
            path: name.into(),
            message: e.to_string(),
        })
}

fn load(assets: &Path, name: &str, resources: &mut DriveAssets) -> Result<Option<AudioPatch>, AudioError> {
    let vfs = resources.vfs.as_deref();
    let read = |name: &str| {
        let bytes = if let Some(bytes) = mounted_bytes(vfs, name)? {
            bytes.to_vec()
        } else {
            std::fs::read(asset_path(assets, name)?).map_err(|e| AudioError::LoadFailed {
                path: name.into(),
                message: e.to_string(),
            })?
        };
        String::from_utf8(bytes).map_err(|e| AudioError::LoadFailed {
            path: name.into(),
            message: e.to_string(),
        })
    };
    if name == DEFAULT_DRIVE_PATCH
        && !assets.join(name).is_file()
        && !VfsPath::parse(&format!("assets://{name}"))
            .ok()
            .is_some_and(|p| vfs.is_some_and(|v| v.exists(&p)))
    {
        return Ok(None);
    }
    let Some(sounds) = resources.sounds.as_deref_mut() else {
        return Ok(None);
    };
    let def = AudioPatchDef::from_ron(&read(name)?)?;
    AudioPatch::from_def_with_loopgen(def, &LoopGenCache::default(), read, |name| {
        if let Some(asset) = sounds.by_name(name) {
            return Ok(asset.clone());
        }
        if let Some(sound) = regia_audio::placeholder_sound(name) {
            return sound;
        }
        check_relative(name).map_err(|e| AudioError::Invalid(e.to_string()))?;
        let key = format!("assets/{name}");
        if let Some(server) = resources.server.as_deref_mut()
            && server.id_for_path(&key).is_some()
            && (server.has_paks() || !assets.join(name).is_file())
        {
            let handle = sounds.add_packed_from_assets(name, server, &key)?;
            return sounds.get(&handle).cloned().ok_or(AudioError::UnknownEntry(key));
        }
        if let Some(bytes) = mounted_bytes(vfs, name)? {
            return SoundAsset::from_bytes_static_with_limits(bytes.to_vec(), name, &Default::default());
        }
        SoundAsset::from_file_static(asset_path(assets, name)?)
    })
    .map(Some)
}

/// Installs hover audio after the committed hull step. Default engine plugins include it.
#[derive(Default)]
pub struct HoverDriveAudioPlugin {
    /// Override the project assets directory, for hosts loading a scene from another root.
    pub assets: Option<PathBuf>,
}

impl Plugin for HoverDriveAudioPlugin {
    fn build(&self, app: &mut App) {
        let assets = self.assets.clone().unwrap_or_else(|| {
            app.world()
                .get_resource::<regia_asset::AssetServer>()
                .map_or_else(
                    || regia_asset::detect_project_root().join("assets"),
                    |s| s.project_root().join("assets"),
                )
        });
        app.insert_resource(Drives {
            assets,
            default_sound: HoverDriveSound::default(),
            patches: HashMap::new(),
            craft: HashMap::new(),
        })
        .add_message::<regia_asset::SourceAssetChanged>()
        .register_type::<crate::det_hover::SceneHoverHull>()
        .register_type::<crate::det_hover::DetHoverId>()
        .register_type::<HoverDriveSound>()
        .register_type::<HoverDrive>();
        let systems = (attach, regia_audio::attached_patch_binding_sync, tick)
            .chain()
            .after(DetHoverSet::Present);
        #[cfg(feature = "net")]
        let systems = systems.after(regia_net::plugin::NetSet::Predict);
        app.add_systems(FixedUpdate, systems);
    }
}

type AttachHulls<'w, 's> = Query<
    'w,
    's,
    (
        Entity,
        &'static DetHoverState,
        Option<&'static HoverDriveSound>,
        Has<HoverDrive>,
    ),
    (With<DetHoverHull>, With<DetHoverInput>, Without<LayerParked>),
>;

fn frame(state: &DetHoverState) -> EmitterFrame {
    EmitterFrame {
        position: Vec3::from_array(state.0.pos),
        velocity: Vec3::from_array(state.0.state.velocity),
        ..Default::default()
    }
}

#[tracing::instrument(target = "regia_audio", skip_all, level = "trace")]
fn attach(
    mut commands: Commands,
    hulls: AttachHulls,
    mut drives: ResMut<Drives>,
    audio: Option<ResMut<Audio>>,
    mut resources: DriveAssets,
) {
    let Some(mut audio) = audio else {
        return;
    };
    let Drives {
        assets,
        patches,
        craft,
        default_sound,
    } = &mut *drives;
    if resources.changes.read().count() > 0
        || resources.sounds.as_ref().is_some_and(|s| s.is_changed())
        || resources.vfs.as_ref().is_some_and(|v| v.is_changed())
    {
        patches.retain(|_, patch| patch.is_some());
    }
    craft.retain(|&entity, state| {
        if hulls.contains(entity) {
            return true;
        }
        audio.despawn_patch(state.id);
        if let Ok(mut e) = commands.get_entity(entity) {
            e.remove::<HoverDrive>();
        }
        false
    });
    for (entity, state, config, has_readout) in &hulls {
        let config = config.unwrap_or(default_sound);
        let range = if config.range_m.is_finite() {
            config.range_m.max(1.0)
        } else {
            default_sound.range_m
        };
        if craft
            .get(&entity)
            .is_some_and(|c| c.patch != config.patch || c.range != range)
            && let Some(c) = craft.remove(&entity)
        {
            audio.despawn_patch(c.id);
        }
        if craft.contains_key(&entity) {
            if !has_readout {
                commands.entity(entity).insert(HoverDrive::default());
            }
            continue;
        }
        if has_readout {
            commands.entity(entity).remove::<HoverDrive>();
        }
        if config.patch.is_empty() {
            continue;
        }
        if !patches.contains_key(&config.patch) {
            let patch = load(assets, &config.patch, &mut resources).unwrap_or_else(|error| {
                tracing::warn!(target: "regia_audio", %error, patch = %config.patch, "hover drive asset unavailable");
                None
            });
            patches.insert(config.patch.clone(), patch);
        }
        let Some(Some(patch)) = patches.get(&config.patch) else {
            continue;
        };
        let emitter = AudioEmitter {
            max_distance: range,
            doppler_factor: 1.0,
            ..Default::default()
        };
        match audio.spawn_attached_patch(patch.clone(), entity, frame(state), emitter) {
            Ok(id) => {
                craft.insert(
                    entity,
                    Craft {
                        patch: config.patch.clone(),
                        range,
                        id,
                    },
                );
                commands.entity(entity).insert(HoverDrive::default());
            }
            Err(error) => tracing::warn!(target: "regia_audio", %error, "hover drive patch could not start"),
        }
    }
}

type ActiveHulls<'w, 's> = Query<
    'w,
    's,
    (
        Entity,
        &'static DetHoverHull,
        &'static DetHoverState,
        &'static DetHoverInput,
        Option<&'static HoverDriveSound>,
        &'static mut HoverDrive,
    ),
    Without<LayerParked>,
>;

#[tracing::instrument(target = "regia_audio", skip_all, level = "trace")]
fn tick(
    mut commands: Commands,
    fixed: Res<FixedTime>,
    mut hulls: ActiveHulls,
    mut drives: ResMut<Drives>,
    audio: Option<ResMut<Audio>>,
    #[cfg(feature = "net")] roles: Query<(&regia_net::NetRole, Option<&regia_scene::Transform>)>,
) {
    let Some(mut audio) = audio else { return };
    let Drives {
        craft, default_sound, ..
    } = &mut *drives;
    let dt = fixed.step().as_secs_f32();
    for (entity, hull, body, input, config, mut model) in &mut hulls {
        let Some(state) = craft.get(&entity) else { continue };
        let config = config.unwrap_or(default_sound);
        let frame = frame(body);
        let thrust = input.throttle.hypot(input.strafe).min(1.0);
        #[cfg(feature = "net")]
        let (thrust, frame) = match roles.get(entity) {
            Ok((regia_net::NetRole::Proxy, pose)) => (
                f32::from(u8::from(body.0.state.thrusting)),
                EmitterFrame {
                    position: pose.map_or(frame.position, |t| t.translation),
                    ..frame
                },
            ),
            _ => (thrust, frame),
        };
        let thrust = audio.patch_bound_target(state.id, "thrust").unwrap_or(thrust);
        let airspeed = audio
            .patch_bound_target(state.id, "airspeed")
            .unwrap_or_else(|| frame.velocity.length());
        let load = thrust * (1.0 - (airspeed / hull.params.max_forward_speed.max(0.01)).clamp(0.0, 1.0));
        let source = HoverDriveInput {
            energy: audio
                .patch_bound_target(state.id, "energy")
                .unwrap_or(config.energy),
            thrust,
            load: audio.patch_bound_target(state.id, "load").unwrap_or(load),
            airspeed,
        };
        model.step(source, config.spool_up_secs, config.spool_down_secs, dt);
        let m = *model;
        if !audio.step_attached_patch(
            state.id,
            frame,
            &[
                ("energy", m.energy),
                ("thrust", m.thrust),
                ("load", m.load),
                ("airspeed", m.airspeed),
                ("spool", m.spool),
                ("pitch", m.pitch),
                ("loudness", m.loudness),
                ("brightness", m.brightness),
            ],
            dt.into(),
        ) {
            craft.remove(&entity);
            commands.entity(entity).remove::<HoverDrive>();
        }
    }
}
