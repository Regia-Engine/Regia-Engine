// SPDX-License-Identifier: MPL-2.0
//! Local cosmetic dispatch and queued fixed-step gameplay delivery.
use super::{NotifyAction, NotifyBindings, NotifyLod, NotifyMaps, NotifyRow};
use regia_animation::events::AnimNotify;
use regia_animation::montage_player::{MontageEvent, MontageEventKind};
use regia_animation::{AnimLodCamera, SkinnedMesh};
use regia_app::{App, FixedUpdate, FixedUpdateSet, Plugin, PostUpdate, PostUpdateSet, Time};
use regia_core::math::{Mat4, Vec3};
use regia_ecs::ecs::message::{MessageCursor, Messages};
use regia_ecs::prelude::*;
use regia_scene::{GlobalTransform, Transform};
use serde::Serialize;
use std::collections::{BTreeMap, VecDeque};

/// Override authoritative dispatch, useful for hosts without the network plugin.
/// A false value always denies gameplay events; network clients are denied independently.
#[derive(Resource, Clone, Copy, Debug)]
pub struct NotifyAuthority(
    /// True permits authoritative gameplay delivery; false always denies it.
    pub bool,
);
impl Default for NotifyAuthority {
    fn default() -> Self {
        Self(true)
    }
}
/// Local observer for cosmetic culling; falls back to `AnimLodCamera`, then audio listeners.
#[derive(Resource, Clone, Copy, Debug)]
pub struct NotifyView(
    /// Observer position in world meters.
    pub Vec3,
);
/// One gameplay action, published exclusively from the authoritative fixed schedule.
#[derive(Message, Clone, Debug, PartialEq)]
pub struct NotifyGameplayEvent {
    /// Source character.
    pub entity: Entity,
    /// Bound gameplay event name.
    pub name: String,
    /// Original notify name.
    pub notify: String,
    /// Original notify payload, unchanged.
    pub payload: Option<String>,
}
/// Diagnostic totals; cap/counter indices follow `NotifyAction::kind`.
#[derive(Clone, Debug, Default, Serialize)]
pub struct NotifyStats {
    /// Successfully dispatched actions by kind.
    pub triggered: [u64; 5],
    /// Rows rejected by cooldown.
    pub cooldown: u64,
    /// Rows rejected by crowd tier.
    pub lod: u64,
    /// Rows rejected by observer distance.
    pub distance: u64,
    /// Rows rejected by per-frame caps.
    pub cap: u64,
    /// Gameplay rows refused on a non-authoritative process.
    pub authority: u64,
    /// Unknown map, socket, preset, missing geometry or unavailable sink.
    pub unavailable: u64,
}
/// One row's outcome in the bounded recent-notify journal.
#[derive(Clone, Debug, Serialize)]
pub struct NotifyLog {
    /// Local presentation frame counter.
    pub frame: u64,
    /// Source entity bits.
    pub entity: u64,
    /// Notify name.
    pub notify: String,
    /// Original payload.
    pub payload: Option<String>,
    /// Map name.
    pub map: String,
    /// Authored row index (absent for a missing map or unmatched notify).
    pub row: Option<usize>,
    /// Bound action, absent for a missing map or unmatched notify.
    pub action: Option<NotifyAction>,
    /// `triggered`, `pending`, `unmatched`, `cooldown`, `lod`, `distance`, `cap`,
    /// `authority`, or `unavailable`.
    pub outcome: String,
}
#[derive(Clone)]
struct Pending {
    event: NotifyGameplayEvent,
    log_id: u64,
    frame: u64,
    row: usize,
    revision: u64,
    cooldown: f64,
}
#[cfg(feature = "client")]
struct Attachment {
    id: u64,
    entity: Entity,
    row: NotifyRow,
}
/// Dispatcher budgets, counters, bounded log, and reusable staging storage.
#[derive(Resource)]
pub struct NotifyRuntime {
    /// Maximum accepted and delivered actions per kind per presentation frame.
    /// Zero disables that action kind. Events use their own budget independent of cosmetics.
    pub caps: [u32; 5],
    /// Totals since plugin installation.
    pub stats: NotifyStats,
    /// At most 512 row outcomes from the last 120 presentation frames.
    /// Clear the log or drain its oldest entries to discard history.
    pub log: VecDeque<NotifyLog>,
    /// Last presentation frame processed.
    pub frame: u64,
    log_id: u64,
    pending: Vec<Pending>,
    cooldowns: BTreeMap<(Entity, u64, usize), f64>,
    delivery_frame: u64,
    delivered: u32,
    #[cfg(feature = "client")]
    attached: Vec<Attachment>,
}
impl Default for NotifyRuntime {
    fn default() -> Self {
        Self {
            caps: [64, 64, 64, 32, 256],
            stats: NotifyStats::default(),
            log: VecDeque::new(),
            frame: 0,
            log_id: 0,
            pending: Vec::new(),
            cooldowns: BTreeMap::new(),
            delivery_frame: u64::MAX,
            delivered: 0,
            #[cfg(feature = "client")]
            attached: Vec::new(),
        }
    }
}
impl NotifyRuntime {
    fn record(
        &mut self,
        notify: &AnimNotify,
        map: &str,
        row: Option<usize>,
        action: Option<NotifyAction>,
        outcome: &str,
    ) -> u64 {
        self.log_id = self.log_id.wrapping_add(1);
        if self.log.capacity() == 0 {
            self.log.reserve(512);
        }
        if self.log.len() == 512 {
            self.log.pop_front();
        }
        self.log.push_back(NotifyLog {
            frame: self.frame,
            entity: notify.entity.to_bits(),
            notify: notify.name.clone(),
            payload: notify.payload.clone(),
            map: map.into(),
            row,
            action,
            outcome: outcome.into(),
        });
        match outcome {
            "cooldown" => self.stats.cooldown += 1,
            "lod" => self.stats.lod += 1,
            "distance" => self.stats.distance += 1,
            "cap" => self.stats.cap += 1,
            "authority" => self.stats.authority += 1,
            "unavailable" => self.stats.unavailable += 1,
            _ => {}
        }
        self.log_id
    }
}
fn authority(world: &World, entity: Entity) -> bool {
    if !world.get_resource::<NotifyAuthority>().is_none_or(|a| a.0) {
        return false;
    }
    #[cfg(feature = "net")]
    {
        if world
            .get_resource::<regia_net::NetMode>()
            .is_some_and(|mode| !mode.is_server())
        {
            return false;
        }
        if world
            .get::<regia_net::NetRole>(entity)
            .is_some_and(|role| matches!(role, regia_net::NetRole::Predicted | regia_net::NetRole::Proxy))
        {
            return false;
        }
    }
    let _ = entity;
    true
}
fn selection(world: &World, entity: Entity) -> Option<&str> {
    world
        .get::<NotifyBindings>(entity)
        .map(|b| b.map.as_str())
        .or_else(|| world.get_resource::<NotifyMaps>()?.default.as_deref())
}
/// True when the map takes ownership of a footstep from the legacy automatic consumer.
#[cfg(feature = "client")]
pub(crate) fn owns_footstep(world: &World, notify: &AnimNotify) -> bool {
    selection(world, notify.entity)
        .and_then(|name| world.get_resource::<NotifyMaps>()?.get(name))
        .is_some_and(|map| {
            map.rows.iter().any(|r| {
                r.matches(&notify.name)
                    && matches!(&r.action, NotifyAction::Sound { event, .. } if event == "footstep_bank")
            })
        })
}
fn placement(world: &World, entity: Entity, row: &NotifyRow) -> Option<Mat4> {
    let target = match &row.socket {
        Some(name) => world.get::<SkinnedMesh>(entity)?.joint_entity(name)?,
        None => entity,
    };
    world
        .get::<GlobalTransform>(target)
        .map(|t| Mat4::from(t.0))
        .or_else(|| {
            world
                .get::<Transform>(target)
                .map(|t| Mat4::from(t.compute_affine()))
        })
}
fn tier(world: &World, entity: Entity) -> usize {
    use regia_animation::crowd::{CrowdAnimation, CrowdMember};
    world
        .get::<CrowdMember>(entity)
        .and_then(|m| world.get_resource::<CrowdAnimation>()?.0.agent_state(m.agent))
        .map(|s| s.tier)
        .unwrap_or_else(|| world.get::<NotifyLod>(entity).map_or(0, |l| l.0))
}
fn within_distance(world: &World, view: Option<Vec3>, at: Option<Vec3>, max: f32) -> bool {
    let Some(at) = at else {
        return false;
    };
    if let Some(view) = view {
        return view.is_finite() && view.distance(at) <= max;
    }
    #[cfg(feature = "client")]
    if let Some(audio) = world.get_resource::<regia_audio::Audio>() {
        return audio
            .listeners()
            .iter()
            .any(|(_, listener)| listener.position.is_finite() && listener.position.distance(at) <= max);
    }
    let _ = world;
    false
}

#[tracing::instrument(skip_all, name = "notify_bindings_dispatch")]
fn dispatch(
    world: &mut World,
    mut cursor: Local<MessageCursor<AnimNotify>>,
    mut montage_cursor: Local<MessageCursor<MontageEvent>>,
) {
    world.resource_scope(|world, mut rt: Mut<NotifyRuntime>| {
        rt.frame = rt.frame.wrapping_add(1);
        while rt
            .log
            .front()
            .is_some_and(|r| rt.frame.saturating_sub(r.frame) >= 120)
        {
            rt.log.pop_front();
        }
        // Cooldowns cannot retain dead entities or replaced tables indefinitely.
        rt.cooldowns.retain(|(entity, revision, _), _| {
            world.entities().contains(*entity)
                && world
                    .resource::<NotifyMaps>()
                    .entries
                    .values()
                    .any(|(r, _)| r == revision)
        });
        #[cfg(feature = "client")]
        {
            follow_attachments(world, &mut rt);
            crate::footsteps::prune_footstep_tracker(world);
        }
        let now = world.resource::<Time>().elapsed().as_secs_f64();
        let view = world
            .get_resource::<NotifyView>()
            .map(|v| v.0)
            .or_else(|| world.get_resource::<AnimLodCamera>().map(|v| v.position));
        let mut used = [0u32; 5];
        if world.contains_resource::<Messages<AnimNotify>>() {
            world.resource_scope(|world, messages: Mut<Messages<AnimNotify>>| {
                for notify in cursor.read(&messages) {
                    dispatch_notify(world, &mut rt, notify, now, view, &mut used);
                }
            });
        }
        if world.contains_resource::<Messages<MontageEvent>>() {
            world.resource_scope(|world, messages: Mut<Messages<MontageEvent>>| {
                for event in montage_cursor.read(&messages) {
                    let (name, payload) = match &event.kind {
                        MontageEventKind::Notify { name, payload }
                        | MontageEventKind::WindowBegin { name, payload } => (name, payload),
                        _ => continue,
                    };
                    // Keep legacy consumers unchanged and avoid staging strings for unbound rigs.
                    if selection(world, event.entity).is_none() {
                        continue;
                    }
                    let notify = AnimNotify {
                        entity: event.entity,
                        name: name.clone(),
                        payload: payload.clone(),
                    };
                    dispatch_notify(world, &mut rt, &notify, now, view, &mut used);
                }
            });
        }
    });
}
fn dispatch_notify(
    world: &mut World,
    rt: &mut NotifyRuntime,
    notify: &AnimNotify,
    now: f64,
    view: Option<Vec3>,
    used: &mut [u32; 5],
) {
    if !world.entities().contains(notify.entity) {
        return;
    }
    let Some(name) = selection(world, notify.entity).map(str::to_owned) else {
        return;
    };
    let entry = world.resource::<NotifyMaps>().entries.get(&name).cloned();
    let Some((revision, map)) = entry else {
        rt.record(notify, &name, None, None, "unavailable");
        return;
    };
    let mut matched = false;
    for (index, row) in map
        .rows
        .iter()
        .enumerate()
        .filter(|(_, row)| row.matches(&notify.name))
    {
        matched = true;
        let kind = row.action.kind();
        let event = kind == 4;
        let matrix = (!event).then(|| placement(world, notify.entity, row)).flatten();
        let position = matrix.map(|m| m.transform_point3(Vec3::from_array(row.offset)));
        let key = (notify.entity, revision, index);
        let drop = if event && !authority(world, notify.entity) {
            Some("authority")
        } else if !event && row.lod_max.is_some_and(|max| tier(world, notify.entity) > max) {
            Some("lod")
        } else if !event && position.is_none() {
            Some("unavailable")
        } else if !event
            && row
                .max_distance
                .is_some_and(|max| !within_distance(world, view, position, max))
        {
            Some("distance")
        } else if !event
            && rt
                .cooldowns
                .get(&key)
                .is_some_and(|last| now - last < f64::from(row.cooldown))
        {
            Some("cooldown")
        } else if used[kind] >= rt.caps[kind] {
            Some("cap")
        } else {
            None
        };
        if let Some(reason) = drop {
            rt.record(notify, &name, Some(index), Some(row.action.clone()), reason);
            continue;
        }
        if let NotifyAction::Event { name: event_name } = &row.action {
            used[kind] += 1;
            // Bound the backlog across frames with no fixed tick, including paused time.
            // Further actions are dropped when the pending queue is full.
            if rt.pending.len() >= 4096 {
                rt.record(notify, &name, Some(index), Some(row.action.clone()), "cap");
                continue;
            }
            let frame = rt.frame;
            let log_id = rt.record(notify, &name, Some(index), Some(row.action.clone()), "pending");
            rt.pending.push(Pending {
                event: NotifyGameplayEvent {
                    entity: notify.entity,
                    name: event_name.clone(),
                    notify: notify.name.clone(),
                    payload: notify.payload.clone(),
                },
                log_id,
                frame,
                row: index,
                revision,
                cooldown: f64::from(row.cooldown),
            });
        } else {
            #[cfg(feature = "client")]
            let success = matrix.is_some_and(|matrix| play_cosmetic(world, rt, notify, row, matrix));
            #[cfg(not(feature = "client"))]
            let success = false;
            // A failed sink spends no per-frame budget and starts no cooldown.
            if success {
                used[kind] += 1;
                rt.cooldowns.insert(key, now);
                rt.stats.triggered[kind] += 1;
            }
            rt.record(
                notify,
                &name,
                Some(index),
                Some(row.action.clone()),
                if success { "triggered" } else { "unavailable" },
            );
        }
    }
    if !matched {
        rt.record(notify, &name, None, None, "unmatched");
    }
}
#[tracing::instrument(skip_all, name = "notify_bindings_fixed_events")]
fn fixed_events(world: &mut World) {
    world.resource_scope(|world, mut rt: Mut<NotifyRuntime>| {
        if rt.delivery_frame != rt.frame {
            rt.delivery_frame = rt.frame;
            rt.delivered = 0;
        }
        let mut pending = std::mem::take(&mut rt.pending);
        let now = world.resource::<Time>().elapsed().as_secs_f64();
        for item in pending.drain(..) {
            let key = (item.event.entity, item.revision, item.row);
            let reason =
                if !world.entities().contains(item.event.entity) || !authority(world, item.event.entity) {
                    "authority"
                } else if rt
                    .cooldowns
                    .get(&key)
                    .is_some_and(|last| now - last < item.cooldown)
                {
                    "cooldown"
                } else if rt.delivered >= rt.caps[4] {
                    "cap"
                } else {
                    "triggered"
                };
            // The journal is a retained suffix of the record sequence. A queued action
            // can update its own record only; an evicted action cannot claim a newer
            // identical notify. Clearing the journal or draining its oldest entries
            // also preserves this rule.
            let offset = usize::try_from(rt.log_id.wrapping_sub(item.log_id)).ok();
            let index = offset.and_then(|offset| rt.log.len().checked_sub(offset)?.checked_sub(1));
            if let Some(log) = index.and_then(|index| rt.log.get_mut(index))
                && log.frame == item.frame
                && log.entity == item.event.entity.to_bits()
                && log.row == Some(item.row)
                && log.notify == item.event.notify
                && log.outcome == "pending"
            {
                log.outcome = reason.into();
            }
            match reason {
                "authority" => rt.stats.authority += 1,
                "cooldown" => rt.stats.cooldown += 1,
                "cap" => rt.stats.cap += 1,
                _ => {
                    rt.cooldowns.insert(key, now);
                    rt.delivered += 1;
                    rt.stats.triggered[4] += 1;
                    world.write_message(item.event);
                }
            }
        }
        rt.pending = pending;
    });
}
/// Registers notify collection after world transforms and event delivery before fixed animation.
/// Included by `regia::DefaultPlugins`; optional sinks are inert when absent.
pub struct NotifyBindingsPlugin;
impl Plugin for NotifyBindingsPlugin {
    fn build(&self, app: &mut App) {
        app.register_type::<NotifyBindings>()
            .register_type::<NotifyLod>()
            .init_resource::<NotifyMaps>()
            .init_resource::<NotifyRuntime>()
            .init_resource::<NotifyAuthority>()
            .add_message::<AnimNotify>()
            .add_message::<MontageEvent>()
            .add_message::<NotifyGameplayEvent>()
            .add_systems(
                PostUpdate,
                dispatch
                    .after(PostUpdateSet::TransformPropagate)
                    .after(PostUpdateSet::AudioSync),
            )
            .add_systems(FixedUpdate, fixed_events.before(FixedUpdateSet::Animation));
        #[cfg(feature = "client")]
        app.init_resource::<crate::footsteps::FootstepTracker>();
    }
}
/// Height above the action position where the downward decal probe starts, meters.
#[cfg(feature = "client")]
const DECAL_PROBE_LIFT_M: f32 = 0.1;
#[cfg(feature = "client")]
fn follow_attachments(world: &mut World, rt: &mut NotifyRuntime) {
    let dt = world.resource::<Time>().delta_secs();
    rt.attached.retain(|a| {
        let matrix = placement(world, a.entity, &a.row);
        let Some(mut scene) = world.get_resource_mut::<regia_vfx::VfxScene>() else {
            return false;
        };
        let Some(instance) = scene.instance_mut(a.id) else {
            return false;
        };
        let Some(matrix) = matrix else {
            instance.stop();
            return false;
        };
        instance.set_transform(
            matrix.transform_point3(Vec3::from_array(a.row.offset)),
            matrix.transform_vector3(Vec3::Z).normalize_or_zero(),
            dt,
        );
        true
    });
}
#[cfg(feature = "client")]
fn play_cosmetic(
    world: &mut World,
    rt: &mut NotifyRuntime,
    notify: &AnimNotify,
    row: &NotifyRow,
    matrix: Mat4,
) -> bool {
    use regia_audio::{Audio, AudioEmitter, PlaybackParams, SoundAssets};
    let at = matrix.transform_point3(Vec3::from_array(row.offset));
    if !at.is_finite() {
        return false;
    }
    match &row.action {
        NotifyAction::Sound { event, .. } if event == "footstep_bank" => {
            let at = if row.socket.is_none() {
                at - Vec3::Y
                    * world
                        .get::<crate::footsteps::FootstepWalker>(notify.entity)
                        .map_or(0.0, |w| w.foot_offset_m)
            } else {
                at
            };
            crate::footsteps::play_bound_footstep(world, notify, at)
        }
        NotifyAction::Sound { event, bus } => {
            let asset = world
                .get_resource::<SoundAssets>()
                .and_then(|a| a.by_name(event))
                .cloned();
            let Some(mut audio) = world.get_resource_mut::<Audio>() else {
                return false;
            };
            if let Some(asset) = asset {
                // Started now rather than queued: the queued drain drops an unknown bus with only a
                // warning, after the row has already counted the play and started its cooldown.
                // `Ok(None)` is an out-of-range or airless position, which plays nothing.
                matches!(
                    audio.start_asset_at(
                        &asset,
                        PlaybackParams {
                            bus: bus.clone(),
                            ..Default::default()
                        },
                        at,
                        &AudioEmitter::default(),
                    ),
                    Ok(Some(_))
                )
            } else if let Some(bus) = bus {
                matches!(
                    audio.play_cue_seeded_at_with_bus(event, rt.frame, at, &AudioEmitter::default(), bus),
                    Ok(Some(_))
                )
            } else {
                matches!(
                    audio.play_cue_seeded_at(event, rt.frame, at, &AudioEmitter::default()),
                    Ok(Some(_))
                )
            }
        }
        NotifyAction::Vfx { system, attach } => {
            let id = world.get_resource_mut::<regia_vfx::VfxScene>().and_then(|mut s| {
                s.spawn(
                    system,
                    at,
                    matrix.transform_vector3(Vec3::Z).normalize_or_zero(),
                    rt.frame,
                )
            });
            if let Some(id) = id {
                if *attach {
                    rt.attached.push(Attachment {
                        id,
                        entity: notify.entity,
                        row: row.clone(),
                    });
                }
                true
            } else {
                false
            }
        }
        NotifyAction::Decal {
            decal,
            project_down_m,
        } => {
            let Some(preset) = world
                .get_resource::<regia_vfx::DecalLibrary>()
                .and_then(|d| d.get(decal))
                .cloned()
            else {
                return false;
            };
            let Some(physics) = world.get_resource::<regia_physics::PhysicsWorld>() else {
                return false;
            };
            let excluded = [notify.entity];
            // A ray starting inside a collider reports its exit face. Contact sockets sit a
            // little inside the floor, so the ray starts above the socket and covers the lift
            // in addition to the authored distance; an exit face that remains is rejected.
            let hit = regia_physics::WorldQueries {
                world: physics,
                layers: world.get_resource::<regia_physics::PhysicsLayers>(),
            }
            .raycast(
                at + Vec3::Y * DECAL_PROBE_LIFT_M,
                -Vec3::Y,
                *project_down_m + DECAL_PROBE_LIFT_M,
                regia_physics::QueryFilter::default()
                    .exclude_entities(&excluded)
                    .exclude_sensors(),
            );
            let Some(hit) = hit.filter(|hit| hit.normal.y > 0.0) else {
                return false;
            };
            let Ok((decal, surface)) = preset.instantiate(hit.point, hit.normal, 0.0, None) else {
                return false;
            };
            let Some(mut pool) = world.get_resource_mut::<regia_vfx::DecalPool>() else {
                return false;
            };
            let id = pool.spawn_with(decal, surface);
            pool.set_footstep_surface(id, preset.surface.as_deref());
            true
        }
        NotifyAction::CameraShake { preset, radius } => {
            use crate::camera::sensor::{ShakeEmit, ShakePreset, named_shake};
            let Some(shake) = named_shake(preset) else {
                return false;
            };
            let mut emit = ShakeEmit::at(at, ShakePreset::Noise(shake));
            emit.falloff_radius_m = *radius;
            if !world.contains_resource::<Messages<ShakeEmit>>() {
                return false;
            }
            world.write_message(emit);
            true
        }
        NotifyAction::Event { .. } => false,
    }
}
