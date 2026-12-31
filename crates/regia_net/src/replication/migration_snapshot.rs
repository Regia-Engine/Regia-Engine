// SPDX-License-Identifier: MPL-2.0
//! Unfiltered ECS journal state (ADR-10603). Original composition of Regia codecs.

use super::*;
use crate::migration::{MAX_JOURNAL_FULL_BYTES, ShadowWorld, WorldDigest};
use serde::{Deserialize, Serialize};

/// The most component types a migration snapshot may hold per entity: every replicated and
/// migration-only type a world registers has a slot. Far above what a game registers; a snapshot
/// or delta that claims more is refused (`ecs_migration_schema`) before it sizes an allocation.
const MAX_MIGRATION_COMPONENTS: usize = 4096;

/// Simulation components/resources captured in addition to ordinary replication.
#[derive(Resource, Default, Clone)]
pub(crate) struct MigrationTypes {
    components: ReplicationRegistry,
    resources: Vec<ResourceCodec>,
}

#[derive(Clone)]
struct ResourceCodec {
    name: &'static str,
    layout: u64,
    capture: fn(&World, &CodecContext) -> Option<Vec<u8>>,
    decode: fn(&[u8], &CodecContext) -> Result<ErasedComp, DecodeError>,
    install: fn(&mut World, Option<&ErasedComp>),
}

/// Adds a server-only component to migration without sending it through client replication.
pub fn register_migration_component<C: Component + ReplicateCodec + std::fmt::Debug>(world: &mut World) {
    world.init_resource::<MigrationTypes>();
    world
        .resource_mut::<MigrationTypes>()
        .components
        .register::<C>(ReplicateOptions::default());
}

/// Adds a simulation resource to the migration snapshot. Register the same types in the same
/// order on all endpoints before starting their links. Absence is restored as absence.
pub fn register_migration_resource<R: Resource + ReplicateCodec>(world: &mut World) {
    world.init_resource::<MigrationTypes>();
    let name = std::any::type_name::<R>();
    let mut types = world.resource_mut::<MigrationTypes>();
    if types.resources.iter().any(|r| r.name == name) {
        return;
    }
    let mut hash = LayoutHasher::new();
    R::layout(&mut hash);
    types.resources.push(ResourceCodec {
        name,
        layout: hash.finish(),
        capture: |world, cx| {
            world.get_resource::<R>().map(|r| {
                let mut w = BitWriter::new();
                r.encode(&mut w, cx);
                w.finish()
            })
        },
        decode: |bytes, cx| Ok(Arc::new(R::decode(&mut BitReader::new(bytes), cx)?)),
        install: |world, value| {
            if let Some(value) = value.and_then(|v| v.downcast_ref::<R>()) {
                world.insert_resource(value.clone());
            } else {
                world.remove_resource::<R>();
            }
        },
    });
}

pub(crate) fn hash_into(world: &World, h: &mut LayoutHasher) {
    if let Some(types) = world.get_resource::<MigrationTypes>() {
        h.write_str("regia.ecs-migration");
        h.write_u64(1);
        types.components.hash_into(h);
        for r in &types.resources {
            h.write_str(r.name);
            h.write_u64(r.layout);
        }
    }
}

pub(crate) fn fingerprints(world: &World) -> Vec<(String, u64)> {
    world.get_resource::<MigrationTypes>().map_or_else(Vec::new, |_| {
        let mut h = LayoutHasher::new();
        hash_into(world, &mut h);
        vec![("regia.ecs-migration".into(), h.finish())]
    })
}

fn components(world: &World) -> Vec<RepComponent> {
    let mut comps = world.resource::<ReplicationRegistry>().comps.as_ref().clone();
    if let Some(types) = world.get_resource::<MigrationTypes>() {
        comps.extend(types.components.comps.iter().cloned());
    }
    comps
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(crate) struct EntityState {
    id: NetId,
    owner: PeerId,
    direct_owner: Option<PeerId>,
    owner_link: Option<NetId>,
    parent: Option<NetId>,
    player: Option<crate::model::NetPlayerId>,
    profile: Option<String>,
    profile_ref: Option<String>,
    priority_scale: Option<f32>,
    combat_heat: Option<(f32, u32, f32, u32)>,
    transform_mode: u8,
    sleep: Option<u64>,
    asleep: bool,
    predicted: bool,
    transform: Option<([f32; 3], [f32; 4], [f32; 3])>,
    velocity: Option<[f32; 3]>,
    groups: Option<Vec<String>>,
    level: Option<u128>,
    guid: Option<u128>,
    prefab: Option<u128>,
    components: Vec<Option<Vec<u8>>>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(crate) struct Snapshot {
    schema: u64,
    next_id: u32,
    host_peer: PeerId,
    removed: Vec<(u128, u128)>,
    entities: BTreeMap<NetId, EntityState>,
    resources: Vec<Option<Vec<u8>>>,
    #[serde(skip)]
    digest: WorldDigest,
}

impl Default for Snapshot {
    fn default() -> Self {
        Self {
            schema: 0,
            next_id: 1,
            host_peer: PeerId::SERVER,
            removed: Vec::new(),
            entities: BTreeMap::new(),
            resources: Vec::new(),
            digest: [0; 32],
        }
    }
}

#[derive(Serialize, Deserialize)]
struct EntityDelta {
    id: NetId,
    metadata: Option<EntityState>,
    count: usize,
    components: Vec<(usize, Option<Vec<u8>>)>,
}

#[derive(Serialize, Deserialize)]
struct Delta {
    schema: u64,
    next_id: u32,
    host_peer: PeerId,
    removed: Option<Vec<(u128, u128)>>,
    despawns: Vec<NetId>,
    changed: Vec<EntityDelta>,
    resource_count: usize,
    resources: Vec<(usize, Option<Vec<u8>>)>,
}

impl Snapshot {
    pub(crate) fn capture(world: &World) -> Result<Self, String> {
        let registry = components(world);
        let map = world.resource::<NetEntities>();
        let assets = world
            .get_resource::<crate::assets::NetAssets>()
            .and_then(crate::assets::NetAssets::context);
        let cx = CodecContext::new(map).with_assets(assets.as_deref());
        let rep = world.resource::<ServerReplication>();
        let mut state = Self {
            schema: crate::runtime::protocol_hash(world),
            digest: [0; 32],
            next_id: rep.next_net_id.max(1),
            host_peer: world
                .get_resource::<crate::LocalPeer>()
                .and_then(|p| p.0)
                .unwrap_or(PeerId::SERVER),
            removed: rep.level_removed.clone(),
            entities: BTreeMap::new(),
            resources: world
                .get_resource::<MigrationTypes>()
                .map_or_else(Vec::new, |types| {
                    types.resources.iter().map(|r| (r.capture)(world, &cx)).collect()
                }),
        };
        for (id, entity) in map.iter() {
            let Some(r) = world.get::<Replicated>(entity) else {
                continue;
            };
            if world
                .get::<ChildOf>(entity)
                .is_some_and(|p| map.net_id(p.parent()).is_none())
                || world
                    .get::<crate::NetOwnerLink>(entity)
                    .is_some_and(|l| map.net_id(l.0).is_none())
            {
                return Err("ecs_migration_unmapped_reference".into());
            }
            let mut owners = OwnerCache::default();
            let components = registry
                .iter()
                .map(|c| {
                    (c.snapshot)(world, entity).map(|v| {
                        let mut writer = BitWriter::new();
                        (c.encode)(&v, &mut writer, &cx);
                        writer.finish()
                    })
                })
                .collect();
            let s = EntityState {
                id,
                owner: owners.owner(world, entity),
                direct_owner: world.get::<crate::NetOwner>(entity).map(|o| o.0),
                owner_link: world
                    .get::<crate::NetOwnerLink>(entity)
                    .and_then(|v| map.net_id(v.0)),
                parent: world.get::<ChildOf>(entity).and_then(|p| map.net_id(p.parent())),
                player: world.get::<crate::NetPlayer>(entity).map(|p| p.id),
                profile: r.profile.clone(),
                profile_ref: world
                    .get::<crate::profile::NetProfileRef>(entity)
                    .map(|p| p.0.clone()),
                priority_scale: world.get::<NetPriorityScale>(entity).map(|s| s.0),
                combat_heat: world
                    .get::<NetCombatHeat>(entity)
                    .map(|h| (h.heat, h.at.0, h.radius_m, h.half_life_ticks)),
                transform_mode: match r.transform {
                    TransformReplication::None => 0,
                    TransformReplication::PositionOnly => 1,
                    TransformReplication::Movement => 2,
                    TransformReplication::Full => 3,
                },
                sleep: match r.sleep {
                    NetSleep::Never => None,
                    NetSleep::StartAsleep => Some(0),
                    NetSleep::AfterQuiet { quiet_ticks } => Some(u64::from(quiet_ticks) + 1),
                },
                asleep: world.get::<NetAsleep>(entity).is_some(),
                predicted: world.get::<NetPredicted>(entity).is_some(),
                transform: world.get::<Transform>(entity).map(|t| {
                    (
                        t.translation.to_array(),
                        t.rotation.to_array(),
                        t.scale.to_array(),
                    )
                }),
                velocity: world.get::<NetVelocity>(entity).map(|v| v.0.to_array()),
                groups: world.get::<NetGroups>(entity).map(|g| g.0.clone()),
                level: world.get::<LevelMember>(entity).map(|l| l.0),
                guid: world.get::<EntityGuid>(entity).map(|g| g.0.as_u128()),
                prefab: world.get::<PrefabInstance>(entity).map(|p| p.prefab),
                components,
            };
            state.entities.insert(id, s);
        }
        let stats = cx.take_stats();
        if stats.unreplicated_refs != 0 {
            return Err("ecs_migration_unmapped_reference".into());
        }
        state.digest = *blake3::hash(&state.bytes()?).as_bytes();
        Ok(state)
    }

    pub(crate) fn prepare_plan(&self, plan: &mut crate::handoff::PromotionPlan) -> Result<(), String> {
        if self.host_peer != PeerId::SERVER {
            if self.host_peer == plan.own_peer {
                return Err("ecs_migration_schema".into());
            }
            plan.host_seat = self.host_peer;
            plan.adopt.retain(|(peer, _)| *peer != self.host_peer);
        }
        // Older dormant seats must neither become the latest host's seat nor be issued to a
        // new player. Hold them for the normal grace, with an undistributed random ticket.
        let peers: BTreeSet<_> = self
            .entities
            .values()
            .flat_map(|e| [Some(e.owner), e.player.map(|p| p.peer)])
            .flatten()
            .collect();
        for peer in peers {
            if peer == PeerId::SERVER
                || peer == plan.own_peer
                || peer == plan.host_seat
                || plan.adopt.iter().any(|(p, _)| *p == peer)
            {
                continue;
            }
            let ticket = crate::crypto::os_random().ok_or("ecs_migration_identity")?;
            plan.adopt.push((peer, ticket));
        }
        Ok(())
    }

    fn validate(&self) -> Result<(), String> {
        if self.next_id == 0 || self.resources.len() > u16::MAX as usize {
            return Err("ecs_migration_decode".into());
        }
        let mut done = BTreeSet::new();
        for (id, s) in &self.entities {
            if *id != s.id
                || id.0 == 0
                || id.0 >= self.next_id
                || s.transform_mode > 3
                || s.components.len() > MAX_MIGRATION_COMPONENTS
                || s.sleep.is_some_and(|n| n > u64::from(u32::MAX) + 1)
            {
                return Err("ecs_migration_decode".into());
            }
            if s.owner_link.is_some_and(|id| !self.entities.contains_key(&id))
                || s.parent.is_some_and(|id| !self.entities.contains_key(&id))
            {
                return Err("ecs_migration_unmapped_reference".into());
            }
            let mut path = BTreeSet::new();
            let mut current = Some(*id);
            while let Some(id) = current {
                if done.contains(&id) {
                    break;
                }
                if !path.insert(id) {
                    return Err("ecs_migration_decode".into());
                }
                current = self.entities.get(&id).and_then(|e| e.parent);
            }
            done.extend(path);
        }
        Ok(())
    }

    pub(crate) fn bytes(&self) -> Result<Vec<u8>, String> {
        let bytes = postcard::to_allocvec(self).map_err(|_| "ecs_migration_encode")?;
        if bytes.len() > MAX_JOURNAL_FULL_BYTES {
            return Err("ecs_migration_full_too_large".into());
        }
        Ok(bytes)
    }

    pub(crate) fn delta(&self, previous: &Self) -> Result<Vec<u8>, String> {
        if self == previous {
            return Ok(Vec::new());
        }
        let mut changed = Vec::new();
        for (id, state) in &self.entities {
            let old = previous.entities.get(id);
            if old == Some(state) {
                continue;
            }
            let mut metadata = state.clone();
            metadata.components.clear();
            let same_metadata = old.is_some_and(|old| {
                let mut old = old.clone();
                old.components.clear();
                old == metadata
            });
            let components = state
                .components
                .iter()
                .enumerate()
                .filter(|(index, bytes)| old.and_then(|o| o.components.get(*index)) != Some(bytes))
                .map(|(index, bytes)| (index, bytes.clone()))
                .collect();
            changed.push(EntityDelta {
                id: *id,
                metadata: (!same_metadata).then_some(metadata),
                count: state.components.len(),
                components,
            });
        }
        postcard::to_allocvec(&Delta {
            schema: self.schema,
            next_id: self.next_id,
            host_peer: self.host_peer,
            removed: (self.removed != previous.removed).then(|| self.removed.clone()),
            despawns: previous
                .entities
                .keys()
                .filter(|id| !self.entities.contains_key(id))
                .copied()
                .collect(),
            changed,
            resource_count: self.resources.len(),
            resources: self
                .resources
                .iter()
                .enumerate()
                .filter(|(i, value)| previous.resources.get(*i) != Some(value))
                .map(|(i, v)| (i, v.clone()))
                .collect(),
        })
        .map_err(|_| "ecs_migration_encode".into())
    }

    pub(crate) fn restore(
        &self,
        world: &mut World,
        own: PeerId,
        host_seat: PeerId,
        tick: u64,
    ) -> Result<(), String> {
        self.validate()?;
        if self.schema != crate::runtime::protocol_hash(world) {
            return Err("ecs_migration_schema".into());
        }
        // Validate codecs before touching the live world. Decode entity references again
        // against the real map after every identity has been allocated.
        let registry = components(world);
        let resources = world
            .get_resource::<MigrationTypes>()
            .map_or_else(Vec::new, |t| t.resources.clone());
        if resources.len() != self.resources.len() {
            return Err("ecs_migration_schema".into());
        }
        let detached = CodecContext::detached();
        for s in self.entities.values() {
            if s.components.len() != registry.len() {
                return Err("ecs_migration_schema".into());
            }
            for (c, bytes) in registry.iter().zip(&s.components) {
                if let Some(bytes) = bytes {
                    (c.decode_full)(&mut BitReader::new(bytes), &detached, None)
                        .map_err(|_| "ecs_migration_decode")?;
                }
            }
        }
        for (r, bytes) in resources.iter().zip(&self.resources) {
            if let Some(bytes) = bytes {
                (r.decode)(bytes, &detached).map_err(|_| "ecs_migration_decode")?;
            }
        }
        let tick = u32::try_from(tick).map_err(|_| "ecs_migration_tick")?;
        crate::replication::client_session_started(world);
        let mut unbound = world.query_filtered::<Entity, (With<Replicated>, Without<NetId>)>();
        let unbound: Vec<_> = unbound.iter(world).collect();
        let mut obsolete: Vec<_> = world
            .resource::<NetEntities>()
            .iter()
            .filter(|(id, _)| !self.entities.contains_key(id))
            .map(|(_, e)| e)
            .collect();
        obsolete.extend(unbound);
        // Detach before despawning: an obsolete parent must not recursively despawn a kept child.
        let all: Vec<_> = world.resource::<NetEntities>().iter().map(|(_, e)| e).collect();
        for e in all {
            if let Ok(mut e) = world.get_entity_mut(e) {
                e.remove::<ChildOf>();
            }
        }
        for e in obsolete {
            world.despawn(e);
        }
        let mut map = NetEntities::default();
        for id in self.entities.keys() {
            let e = world
                .resource::<NetEntities>()
                .entity(*id)
                .filter(|e| world.get_entity(*e).is_ok())
                .unwrap_or_else(|| world.spawn_empty().id());
            map.insert(*id, e);
        }
        world.insert_resource(map.clone());
        world.insert_resource(crate::NetMode::ListenServer);
        // Authority world. `NetOwnedLocally` is a client marker; inserting it here
        // makes `is_locally_controlled` false for the successor's own pawn.
        world.insert_resource(crate::LocalPeer(Some(own)));
        world.resource_mut::<ClientReplication>().forget_everything();
        world.insert_resource(NetNode::default());
        world.resource_mut::<NetNode>().tick = NetTick(tick);
        world.insert_resource(OwnerCache::default());
        world.remove_resource::<crate::model::InterruptedPeers>();
        world.insert_resource(ServerReplication::default());
        world.remove_resource::<ReplicatedRemovals>();
        let assets = world
            .get_resource::<crate::assets::NetAssets>()
            .and_then(crate::assets::NetAssets::context);
        let cx = CodecContext::new(&map).with_assets(assets.as_deref());
        for s in self.entities.values() {
            let e = map.entity(s.id).ok_or("ecs_migration_decode")?;
            let mut ent = world.entity_mut(e);
            ent.remove::<(
                crate::NetOwnedLocally,
                NetUnbound,
                NetOutOfScope,
                NetTeleported,
                crate::NetInterrupted,
                crate::NetOwnerLink,
                crate::NetOwner,
                NetPredicted,
                NetAsleep,
                NetVelocity,
            )>();
            ent.remove::<(
                NetGroups,
                crate::profile::NetProfileRef,
                NetPriorityScale,
                NetCombatHeat,
                Transform,
                LevelMember,
                EntityGuid,
                PrefabInstance,
                crate::NetPlayer,
            )>();
            // Track under the existing id through assign_new's ordinary initialization path.
            ent.remove::<NetId>();
            ent.insert(Replicated {
                profile: s.profile.clone(),
                transform: match s.transform_mode {
                    0 => TransformReplication::None,
                    1 => TransformReplication::PositionOnly,
                    2 => TransformReplication::Movement,
                    _ => TransformReplication::Full,
                },
                sleep: match s.sleep {
                    None => NetSleep::Never,
                    Some(0) => NetSleep::StartAsleep,
                    Some(n) => NetSleep::AfterQuiet {
                        quiet_ticks: (n - 1) as u32,
                    },
                },
            });
            // Absence of `NetOwner` means the server. Inventing `NetOwner(SERVER)`
            // would remap that peer onto the dormant seat and freeze the root.
            if let Some(p) = s.direct_owner {
                ent.insert(crate::NetOwner(if p == PeerId::SERVER || p == self.host_peer {
                    host_seat
                } else {
                    p
                }));
            }
            if let Some(p) = &s.profile_ref {
                ent.insert(crate::profile::NetProfileRef(p.clone()));
            }
            if let Some(p) = s.priority_scale {
                ent.insert(NetPriorityScale(p));
            }
            if let Some((heat, at, radius_m, half_life_ticks)) = s.combat_heat {
                ent.insert(NetCombatHeat {
                    heat,
                    at: NetTick(at),
                    radius_m,
                    half_life_ticks,
                });
            }
            if let Some(t) = s.transform {
                ent.insert(Transform {
                    translation: Vec3::from_array(t.0),
                    rotation: Quat::from_array(t.1),
                    scale: Vec3::from_array(t.2),
                });
            }
            if let Some(v) = s.velocity {
                ent.insert(NetVelocity(Vec3::from_array(v)));
            }
            if let Some(v) = &s.groups {
                ent.insert(NetGroups(v.clone()));
            }
            if let Some(v) = s.level {
                ent.insert(LevelMember(v));
            }
            if let Some(v) = s.guid {
                ent.insert(EntityGuid(regia_core::id::Guid::from_u128(v)));
            }
            if let Some(v) = s.prefab {
                ent.insert(PrefabInstance {
                    prefab: v,
                    ..Default::default()
                });
            }
            if s.asleep {
                ent.insert(NetAsleep);
            }
            if s.predicted {
                ent.insert(NetPredicted);
            }
            if let Some(mut p) = s.player {
                if p.peer == PeerId::SERVER || p.peer == self.host_peer {
                    p.peer = host_seat;
                }
                ent.insert(crate::NetPlayer { id: p });
            }
            if let Some(parent) = s.parent.and_then(|id| map.entity(id)) {
                world.entity_mut(e).insert(ChildOf(parent));
            }
            if let Some(link) = s.owner_link.and_then(|id| map.entity(id)) {
                world.entity_mut(e).insert(crate::NetOwnerLink(link));
            }
            for (c, bytes) in registry.iter().zip(&s.components) {
                if let Some(bytes) = bytes {
                    let value = (c.decode_full)(&mut BitReader::new(bytes), &cx, None)
                        .map_err(|_| "ecs_migration_decode")?;
                    (c.install_authority)(world, e, &value);
                } else {
                    (c.remove)(world, e);
                }
            }
            world.resource_scope::<ServerReplication, _>(|world, mut rep| {
                rep.next_net_id = s.id.0;
                assign_new(world, &mut rep, NetTick(tick));
            });
        }
        for (r, bytes) in resources.iter().zip(&self.resources) {
            let value = bytes
                .as_ref()
                .map(|bytes| (r.decode)(bytes, &cx))
                .transpose()
                .map_err(|_| "ecs_migration_decode")?;
            (r.install)(world, value.as_ref());
        }
        {
            let mut rep = world.resource_mut::<ServerReplication>();
            rep.next_net_id = self.next_id;
            rep.level_removed = self.removed.clone();
        }
        regia_scene::propagate::propagate_transforms(world);
        Ok(())
    }
}

impl ShadowWorld for Snapshot {
    fn load_full(&mut self, _tick: u64, bytes: &[u8]) -> Result<(), String> {
        if bytes.len() > MAX_JOURNAL_FULL_BYTES {
            return Err("ecs_migration_full_too_large".into());
        }
        let mut next: Self = postcard::from_bytes(bytes).map_err(|_| "ecs_migration_decode")?;
        next.validate()?;
        next.digest = *blake3::hash(&next.bytes()?).as_bytes();
        *self = next;
        Ok(())
    }
    fn apply(&mut self, _tick: u64, inputs: &[u8], events: &[u8]) -> Result<(), String> {
        if !inputs.is_empty() {
            return Err("ecs_migration_decode".into());
        }
        if events.is_empty() {
            return Ok(());
        }
        let delta: Delta = postcard::from_bytes(events).map_err(|_| "ecs_migration_decode")?;
        if delta.schema != self.schema {
            return Err("ecs_migration_schema".into());
        }
        let mut next = self.clone();
        next.next_id = delta.next_id;
        next.host_peer = delta.host_peer;
        if let Some(removed) = delta.removed {
            next.removed = removed;
        }
        if delta.resource_count != next.resources.len() {
            return Err("ecs_migration_schema".into());
        }
        for (index, value) in delta.resources {
            *next.resources.get_mut(index).ok_or("ecs_migration_decode")? = value;
        }
        for id in delta.despawns {
            next.entities.remove(&id);
        }
        // Every entity has one slot per registered type, so all counts are the same number.
        let mut slots = next.entities.values().next().map(|s| s.components.len());
        for patch in delta.changed {
            // A slot takes at least a byte of a full snapshot, so a world with more slots than a
            // full snapshot has bytes could never have been sent as one.
            let entities = next.entities.len() + 1;
            if patch.count > MAX_MIGRATION_COMPONENTS
                || patch.count != *slots.get_or_insert(patch.count)
                || entities.saturating_mul(patch.count) > MAX_JOURNAL_FULL_BYTES
            {
                return Err("ecs_migration_schema".into());
            }
            let old = next.entities.remove(&patch.id);
            let mut components = old
                .as_ref()
                .map_or_else(|| vec![None; patch.count], |s| s.components.clone());
            if components.len() != patch.count {
                return Err("ecs_migration_schema".into());
            }
            for (index, bytes) in patch.components {
                *components.get_mut(index).ok_or("ecs_migration_decode")? = bytes;
            }
            let mut state = patch.metadata.or(old).ok_or("ecs_migration_decode")?;
            if state.id != patch.id {
                return Err("ecs_migration_decode".into());
            }
            state.components = components;
            next.entities.insert(patch.id, state);
        }
        next.validate()?;
        next.digest = *blake3::hash(&next.bytes()?).as_bytes();
        *self = next;
        Ok(())
    }
    fn digest(&self) -> WorldDigest {
        self.digest
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bits::{BitReader, BitWriter, DecodeError};
    use crate::codec::{CodecContext, ReplicateCodec};
    use crate::model::{
        LocalPeer, NetMode, NetOwner, NetOwnerLink, NetPlayer, NetPlayerId, OwnerResolution,
        is_locally_controlled, is_locally_controlled_owned, resolve_owner,
    };
    use crate::predict::{InputCommand, NetInput, add_net_input, server_consume};
    use crate::runtime::{ensure_resources, run_net_tick};

    #[derive(Component, Clone, Debug, Default, PartialEq, regia_macros::Replicate)]
    struct Secret(u32);
    #[derive(Component, Clone, Debug, Default, PartialEq, regia_macros::Replicate)]
    struct ServerOnly(u32);
    #[derive(Component, Clone, Debug, PartialEq, regia_macros::Replicate)]
    struct Reference(Entity);
    #[derive(Resource, Clone, Debug, PartialEq, regia_macros::Replicate)]
    struct Rules {
        score: u32,
        target: Entity,
    }
    #[derive(Component, Clone, Debug, Default, PartialEq, regia_macros::Replicate)]
    struct Blob {
        #[replicate(max_len = 100000)]
        bytes: Vec<u8>,
    }

    fn world() -> World {
        let mut world = World::new();
        ensure_resources(&mut world);
        register_replicated::<Secret>(
            &mut world,
            ReplicateOptions {
                audience: Audience::OwnerOnly,
                ..Default::default()
            },
        );
        register_replicated::<Reference>(&mut world, ReplicateOptions::default());
        register_replicated::<Blob>(&mut world, ReplicateOptions::default());
        register_migration_resource::<Rules>(&mut world);
        register_migration_component::<ServerOnly>(&mut world);
        world
    }
    fn tick(world: &mut World) {
        run_net_tick(world, &mut Schedule::default());
    }

    #[test]
    fn migration_restores_private_state_forward_references_resources_and_allocator() {
        let mut host = world();
        let parent = host
            .spawn((
                Replicated::default(),
                Secret(71),
                ServerOnly(91),
                NetOwner(PeerId::SERVER),
                NetPlayer {
                    id: NetPlayerId {
                        peer: PeerId::SERVER,
                        local: 2,
                    },
                },
            ))
            .id();
        host.entity_mut(parent).insert((
            crate::profile::NetProfileRef("private-profile".into()),
            NetPriorityScale(3.0),
            Replicated {
                sleep: NetSleep::AfterQuiet {
                    quiet_ticks: u32::MAX,
                },
                ..Default::default()
            },
        ));
        let child = host
            .spawn((
                Replicated::default(),
                Secret(12),
                ChildOf(parent),
                NetOwnerLink(parent),
            ))
            .id();
        host.entity_mut(parent).insert(Reference(child));
        host.insert_resource(Rules {
            score: 500,
            target: child,
        });
        let deleted = host.spawn((Replicated::default(), Secret(1))).id();
        tick(&mut host);
        let retired = *host.get::<NetId>(deleted).expect("id");
        host.despawn(deleted);
        tick(&mut host);
        let snapshot = Snapshot::capture(&host).expect("capture all state");
        let mut client = world();
        client.insert_resource(NetMode::Client);
        client.resource_mut::<ClientReplication>().state.entity_cap = Some(7);
        client.resource_mut::<ClientReplication>().level_bind_cap = Some(4);
        let unbound = client.spawn((Replicated::default(), Secret(123))).id();
        let stale = client
            .spawn((Replicated::default(), NetId(900), Secret(999)))
            .id();
        client.resource_mut::<NetEntities>().insert(NetId(900), stale);
        snapshot
            .restore(&mut client, PeerId(2), PeerId(9), 80)
            .expect("restore");
        assert!(client.get_entity(stale).is_err());
        assert!(client.get_entity(unbound).is_err());
        let map = client.resource::<NetEntities>();
        let p = map
            .entity(*host.get::<NetId>(parent).expect("id"))
            .expect("parent");
        let c = map.entity(*host.get::<NetId>(child).expect("id")).expect("child");
        assert_eq!(
            client.get::<Secret>(p),
            Some(&Secret(71)),
            "owner-only state was captured"
        );
        assert_eq!(client.get::<Reference>(p), Some(&Reference(c)));
        assert_eq!(client.get::<ServerOnly>(p), Some(&ServerOnly(91)));
        assert_eq!(
            client
                .get::<crate::profile::NetProfileRef>(p)
                .map(|p| p.0.as_str()),
            Some("private-profile")
        );
        assert_eq!(client.get::<NetPriorityScale>(p).map(|s| s.0), Some(3.0));
        assert_eq!(
            client.get::<Replicated>(p).map(|r| r.sleep),
            Some(NetSleep::AfterQuiet {
                quiet_ticks: u32::MAX
            })
        );
        assert_eq!(client.resource::<ClientReplication>().state.entity_cap, Some(7));
        assert_eq!(client.resource::<ClientReplication>().level_bind_cap, Some(4));
        assert_eq!(client.get::<ChildOf>(c).map(ChildOf::parent), Some(p));
        assert_eq!(client.get::<NetOwnerLink>(c).map(|l| l.0), Some(p));
        assert!(
            client.get::<NetOwner>(c).is_none(),
            "borrowed ownership remains borrowed"
        );
        assert_eq!(client.get::<NetOwner>(p).map(|o| o.0), Some(PeerId(9)));
        assert_eq!(
            client.get::<NetPlayer>(p).map(|p| p.id),
            Some(NetPlayerId {
                peer: PeerId(9),
                local: 2
            })
        );
        assert_eq!(
            client.resource::<Rules>(),
            &Rules {
                score: 500,
                target: c
            }
        );
        assert_eq!(client.resource::<LocalPeer>().0, Some(PeerId(2)));
        let new = client.spawn((Replicated::default(), Secret(1))).id();
        tick(&mut client);
        assert!(
            client.get::<NetId>(new).expect("new id").0 > retired.0,
            "a despawned high id is never reused"
        );
    }

    #[test]
    fn migration_delta_keeps_static_large_components_out_and_tracks_removals() {
        let mut host = world();
        let e = host
            .spawn((
                Replicated::default(),
                Secret(1),
                Blob {
                    bytes: vec![3; 32000],
                },
            ))
            .id();
        tick(&mut host);
        let before = Snapshot::capture(&host).expect("before");
        host.entity_mut(e).insert(Secret(2));
        tick(&mut host);
        let after = Snapshot::capture(&host).expect("after");
        let delta = after.delta(&before).expect("delta");
        assert!(
            delta.len() < 256,
            "an unchanged 32 KB component must not be copied into a small update: {}",
            delta.len()
        );
        let mut shadow = Snapshot::default();
        shadow.load_full(0, &before.bytes().expect("full")).expect("load");
        shadow.apply(1, &[], &delta).expect("apply");
        assert_eq!(shadow.digest(), after.digest());
        assert_eq!(shadow, after);
        host.entity_mut(e).remove::<Secret>();
        tick(&mut host);
        let removed = Snapshot::capture(&host).expect("component removed");
        shadow
            .apply(2, &[], &removed.delta(&after).expect("delta"))
            .expect("apply removal");
        assert_eq!(shadow, removed);
        host.despawn(e);
        tick(&mut host);
        let empty = Snapshot::capture(&host).expect("despawned");
        shadow
            .apply(3, &[], &empty.delta(&removed).expect("delta"))
            .expect("apply despawn");
        assert_eq!(shadow, empty);
    }

    #[test]
    fn migration_decode_failure_and_schema_mismatch_leave_the_live_world_unchanged() {
        let mut host = world();
        let e = host.spawn((Replicated::default(), Secret(7))).id();
        tick(&mut host);
        let mut snapshot = Snapshot::capture(&host).expect("capture");
        let mut client = world();
        let kept = client.spawn(Secret(11)).id();
        snapshot.entities.values_mut().next().expect("one").components[0] = Some(vec![]);
        assert_eq!(
            snapshot.restore(&mut client, PeerId(1), PeerId(2), 10),
            Err("ecs_migration_decode".into())
        );
        assert_eq!(client.get::<Secret>(kept), Some(&Secret(11)));
        assert!(client.resource::<NetEntities>().is_empty());
        snapshot.schema ^= 1;
        assert_eq!(
            snapshot.restore(&mut client, PeerId(1), PeerId(2), 10),
            Err("ecs_migration_schema".into())
        );
        assert_eq!(host.get::<Secret>(e), Some(&Secret(7)));
    }

    /// A root with no `NetOwner` is server authority (`NetOwner` docs: absent means the server).
    /// Spec 120 § 10.5 moves the lost host's own player, the entity owned by `PeerId::SERVER`,
    /// to the dormant seat. It does not hand every server-owned replicated root to that seat.
    /// `commit` then marks the seat dormant, so an invented `NetOwner` also freezes the entity.
    #[test]
    fn migration_leaves_server_authority_entities_unowned_by_the_dormant_seat() {
        let mut host = world();
        let prop = host.spawn((Replicated::default(), Secret(4))).id();
        let pawn = host
            .spawn((
                Replicated::default(),
                Secret(8),
                NetOwner(PeerId::SERVER),
                NetPlayer {
                    id: NetPlayerId {
                        peer: PeerId::SERVER,
                        local: 1,
                    },
                },
            ))
            .id();
        tick(&mut host);
        assert!(host.get::<NetOwner>(prop).is_none());
        assert_eq!(resolve_owner(&host, prop), OwnerResolution::Server);
        let prop_id = *host.get::<NetId>(prop).expect("prop id");
        let pawn_id = *host.get::<NetId>(pawn).expect("pawn id");
        let snapshot = Snapshot::capture(&host).expect("capture");
        let mut promoted = world();
        snapshot
            .restore(&mut promoted, PeerId(2), PeerId(9), 40)
            .expect("restore");
        let prop = promoted.resource::<NetEntities>().entity(prop_id).expect("prop");
        let pawn = promoted.resource::<NetEntities>().entity(pawn_id).expect("pawn");
        assert_eq!(
            promoted.get::<NetOwner>(pawn).map(|o| o.0),
            Some(PeerId(9)),
            "the lost host's player moves to the dormant seat"
        );
        assert!(
            promoted.get::<NetOwner>(prop).is_none(),
            "a replicated root with no NetOwner stays server-owned"
        );
        assert_eq!(resolve_owner(&promoted, prop), OwnerResolution::Server);
        assert!(
            is_locally_controlled_owned(
                promoted.get::<crate::NetRole>(prop).expect("authority role"),
                promoted.get::<crate::NetOwnedLocally>(prop),
                promoted.get::<NetOwner>(prop),
                promoted.resource::<LocalPeer>().0,
            ),
            "the promoted server still drives server-authority entities"
        );
        crate::runtime::server_add_peer(&mut promoted, PeerId(9));
        assert!(crate::resume::server_peer_dormant(&mut promoted, PeerId(9)));
        assert!(
            promoted.get::<crate::NetInterrupted>(prop).is_none(),
            "server-authority entities are not frozen with the lost host"
        );
        assert!(promoted.get::<crate::NetInterrupted>(pawn).is_some());
    }

    /// `NetOwnedLocally` is a client marker. On an authority copy its presence makes
    /// `is_locally_controlled` false (spec 70 § 5.3, `model::is_locally_controlled`).
    /// The promoted listen host keeps its `PeerId` and must still drive its own pawn.
    #[test]
    fn migration_does_not_mark_the_promoted_hosts_authority_pawn_as_a_client_copy() {
        let mut host = world();
        let own = PeerId(2);
        let pawn = host
            .spawn((
                Replicated::default(),
                Secret(3),
                NetOwner(own),
                NetPlayer {
                    id: NetPlayerId { peer: own, local: 0 },
                },
            ))
            .id();
        let carried = host
            .spawn((Replicated::default(), Secret(5), NetOwnerLink(pawn)))
            .id();
        tick(&mut host);
        let pawn_id = *host.get::<NetId>(pawn).expect("pawn id");
        let carried_id = *host.get::<NetId>(carried).expect("carried id");
        let snapshot = Snapshot::capture(&host).expect("capture");
        let mut promoted = world();
        snapshot
            .restore(&mut promoted, own, PeerId(9), 40)
            .expect("restore");
        let pawn = promoted.resource::<NetEntities>().entity(pawn_id).expect("pawn");
        let carried = promoted
            .resource::<NetEntities>()
            .entity(carried_id)
            .expect("carried");
        assert_eq!(promoted.resource::<LocalPeer>().0, Some(own));
        assert_eq!(promoted.get::<NetOwner>(pawn).map(|o| o.0), Some(own));
        assert_eq!(
            promoted.get::<NetPlayer>(pawn).map(|p| p.id.peer),
            Some(own),
            "the promoted host keeps its player id"
        );
        assert!(
            promoted.get::<NetOwner>(carried).is_none(),
            "borrowed ownership stays borrowed"
        );
        assert!(
            promoted.get::<crate::NetOwnedLocally>(pawn).is_none(),
            "an authority copy does not carry the client ownership marker"
        );
        assert!(
            promoted.get::<crate::NetOwnedLocally>(carried).is_none(),
            "a borrowed child of the promoted host stays an authority copy"
        );
        assert!(
            is_locally_controlled(
                promoted.get::<crate::NetRole>(pawn).expect("authority role"),
                promoted.get::<crate::NetOwnedLocally>(pawn),
            ),
            "the promoted listen host still locally controls its pawn"
        );
    }

    /// One command on the promoted listen host. Small on purpose: the codec only has to register.
    #[derive(Clone, Copy, Debug, Default, PartialEq)]
    struct HostPad(u32);

    impl ReplicateCodec for HostPad {
        fn encode(&self, w: &mut BitWriter, _cx: &CodecContext) {
            w.write_zigzag(i64::from(self.0));
        }
        fn decode(r: &mut BitReader, _cx: &CodecContext) -> Result<Self, DecodeError> {
            Ok(Self(r.read_zigzag()? as u32))
        }
    }

    impl NetInput for HostPad {}

    /// Spec 73 § 3: a listen host's own command is consumed at the server tick, with no input
    /// stream (`a_listen_host_consumes_its_own_command_at_its_tick`). Promotion keeps the
    /// successor's `PeerId` on `LocalPeer` and on its `NetPlayer`. `server_consume` stamps that
    /// peer as well as `PeerId::SERVER`, so the promoted host's command advances to the server
    /// tick. A remote player's command keeps the tick the client sent, and the host command's
    /// value stays the value the game wrote.
    #[test]
    fn migration_stamps_the_promoted_hosts_command_at_the_server_tick() {
        let mut host = world();
        let own = PeerId(2);
        let remote = PeerId(4);
        let pawn = host
            .spawn((
                Replicated::default(),
                Secret(3),
                NetOwner(own),
                NetPlayer {
                    id: NetPlayerId { peer: own, local: 0 },
                },
            ))
            .id();
        let other = host
            .spawn((
                Replicated::default(),
                Secret(4),
                NetOwner(remote),
                NetPlayer {
                    id: NetPlayerId {
                        peer: remote,
                        local: 0,
                    },
                },
            ))
            .id();
        tick(&mut host);
        let pawn_id = *host.get::<NetId>(pawn).expect("pawn id");
        let other_id = *host.get::<NetId>(other).expect("remote id");
        let snapshot = Snapshot::capture(&host).expect("capture");
        let mut promoted = world();
        snapshot
            .restore(&mut promoted, own, PeerId(9), 40)
            .expect("restore");
        // After restore: `add_net_input` registers prediction components and changes the
        // protocol hash. Before restore, that hash mismatch is `ecs_migration_schema`.
        add_net_input::<HostPad>(&mut promoted).expect("input");
        let pawn = promoted.resource::<NetEntities>().entity(pawn_id).expect("pawn");
        let other = promoted
            .resource::<NetEntities>()
            .entity(other_id)
            .expect("remote");
        promoted.entity_mut(pawn).insert(InputCommand {
            tick: NetTick(0),
            value: HostPad(7),
        });
        promoted.entity_mut(other).insert(InputCommand {
            tick: NetTick(5),
            value: HostPad(1),
        });
        let server_tick = promoted.resource::<NetNode>().tick;
        assert_eq!(server_tick, NetTick(40), "restore keeps the snapshot tick");
        assert_eq!(promoted.resource::<LocalPeer>().0, Some(own));
        server_consume(&mut promoted);
        let host_cmd = promoted.get::<InputCommand<HostPad>>(pawn).expect("host command");
        let remote_cmd = promoted
            .get::<InputCommand<HostPad>>(other)
            .expect("remote command");
        assert_eq!(
            promoted.get::<NetPlayer>(pawn).map(|p| p.id.peer),
            Some(own),
            "the promoted host keeps its player id"
        );
        assert_eq!(remote_cmd.tick, NetTick(5), "a remote command is not reticked");
        assert_eq!(remote_cmd.value, HostPad(1));
        assert_eq!(host_cmd.value, HostPad(7), "the host command is not replaced");
        assert_eq!(
            host_cmd.tick, server_tick,
            "the promoted listen host consumes its command at the server tick"
        );
    }

    #[test]
    fn migration_refuses_entity_references_outside_the_captured_world() {
        let mut host = world();
        let outside = host.spawn_empty().id();
        host.spawn((Replicated::default(), Reference(outside)));
        tick(&mut host);
        assert_eq!(
            Snapshot::capture(&host),
            Err("ecs_migration_unmapped_reference".into())
        );
    }

    /// An entity without components or references, as a peer would send its metadata.
    fn bare(id: u32) -> EntityState {
        EntityState {
            id: NetId(id),
            owner: PeerId::SERVER,
            direct_owner: None,
            owner_link: None,
            parent: None,
            player: None,
            profile: None,
            profile_ref: None,
            priority_scale: None,
            combat_heat: None,
            transform_mode: 0,
            sleep: None,
            asleep: false,
            predicted: false,
            transform: None,
            velocity: None,
            groups: None,
            level: None,
            guid: None,
            prefab: None,
            components: Vec::new(),
        }
    }

    fn delta_of(counts: impl IntoIterator<Item = usize>) -> Vec<u8> {
        let changed: Vec<EntityDelta> = counts
            .into_iter()
            .zip(1u32..)
            .map(|(count, id)| EntityDelta {
                id: NetId(id),
                metadata: Some(bare(id)),
                count,
                components: Vec::new(),
            })
            .collect();
        postcard::to_allocvec(&Delta {
            schema: 0,
            next_id: changed.len() as u32 + 1,
            host_peer: PeerId::SERVER,
            removed: None,
            despawns: Vec::new(),
            changed,
            resource_count: 0,
            resources: Vec::new(),
        })
        .expect("delta encodes")
    }

    /// The component count of a delta is a claim of the sender: it is refused before it sizes an
    /// allocation when no world registers that many, when entities disagree on it, or when all
    /// slots together could not fit in a full snapshot.
    #[test]
    fn a_delta_cannot_claim_more_component_slots_than_a_snapshot_holds() {
        let apply = |bytes: &[u8]| {
            let mut state = Snapshot::default();
            state
                .load_full(0, &Snapshot::default().bytes().expect("empty snapshot"))
                .expect("loads");
            state.apply(1, &[], bytes)
        };
        apply(&delta_of([3, 3])).expect("honest counts apply");
        for refused in [
            delta_of(std::iter::repeat_n(u16::MAX as usize, 100)),
            delta_of([3, 4]),
        ] {
            assert_eq!(apply(&refused), Err("ecs_migration_schema".into()));
        }
    }
}
