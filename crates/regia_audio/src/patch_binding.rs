// SPDX-License-Identifier: MPL-2.0
//! Patch parameters bound to reflected fields (`.audiopatch.ron` v3, ADR-7226 and ADR-10469,
//! `docs/specs/16-audio.md` § 3a): "parameters set from Rust or bound to reflected fields".
//!
//! An entity carrying [`AudioPatchSource`] names a spawned patch. Every frame, before the audio
//! tick, [`patch_binding_sync`] reads each bound parameter's `component.field`. A
//! [`crate::PatchBindingSource::Component`] binding reads that component on the source entity. A
//! [`crate::PatchBindingSource::Resource`] binding reads the reflected resource of that short
//! type name (bevy stores it on the world's resource entity). Either way the target becomes
//! `value * scale + offset`. The parameter then clamps and slews as if the game had called
//! `Audio::patch_set_param`. A missing component or resource, an unknown name or an unreadable
//! leaf leaves the parameter where it is and warns once per entity and binding.
//!
//! Hot reload (`docs/specs/20-hot-reload.md` steps 6–9) rebuilds the type registry and restores
//! the resource through the new one. The reloaded type has a new [`TypeId`] and the same short
//! name, and the registration count can stay the same. The short-name maps follow that swap
//! (ADR-10514).

use std::any::TypeId;
use std::collections::hash_map::Entry;
use std::collections::{HashMap, HashSet};

use regia_ecs::prelude::*;
use regia_ecs::reflect::{AppTypeRegistry, ReflectComponent, ReflectResource};

use crate::audio::Audio;
use crate::patch::{PatchBindingDef, PatchBindingSource};

/// Connects an entity to a spawned patch: the patch's bound parameters read this entity's
/// reflected components.
#[derive(Component, Clone, Copy, Debug, PartialEq, Eq)]
pub struct AudioPatchSource {
    /// The id [`Audio::spawn_patch`] returned.
    pub patch: u64,
}

/// One bound value read this frame.
struct BoundWrite {
    patch: u64,
    index: usize,
    value: f32,
}

/// One reflected registration the short-name maps were built from.
///
/// `component` and `resource` are the `ReflectComponent` and `ReflectResource` data flags.
/// A hot reload keeps the registration count and replaces the [`TypeId`], so the count alone
/// cannot name this set (ADR-10514).
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct ReflectedKey {
    id: TypeId,
    component: bool,
    resource: bool,
}

/// The binding system's caches and counters.
#[derive(Resource, Default)]
pub struct PatchBindingState {
    /// Reflected registrations the short-name maps were built from. Compared as a set: the same
    /// size and no unknown key means nothing the maps index has changed.
    reflected: HashSet<ReflectedKey>,
    /// True after `reflected` and the short-name maps were filled together.
    names_built: bool,
    by_short: HashMap<String, TypeId>,
    /// Short name → type id for registrations that carry `ReflectResource`.
    resources_by_short: HashMap<String, TypeId>,
    reflect: HashMap<TypeId, ReflectComponent>,
    sources: Vec<(Entity, u64)>,
    writes: Vec<BoundWrite>,
    warned: HashSet<(Entity, u64, usize)>,
    reads: u64,
    failures: u64,
}

impl PatchBindingState {
    /// Bound values read and applied since start-up.
    pub fn reads(&self) -> u64 {
        self.reads
    }

    /// Bound reads that failed (missing component or resource, unknown name or path, unreadable leaf).
    pub fn failures(&self) -> u64 {
        self.failures
    }
}

/// Reads a numeric or boolean reflected leaf as `f32`.
pub fn reflected_f32(leaf: &dyn regia_ecs::reflect::PartialReflect) -> Option<f32> {
    macro_rules! try_as {
        ($($ty:ty),*) => {
            $(if let Some(v) = leaf.try_downcast_ref::<$ty>() {
                return Some(*v as f32);
            })*
        };
    }
    try_as!(f32, f64, i32, u32, i64, u64, u8, u16, i16);
    leaf.try_downcast_ref::<bool>().map(|b| f32::from(u8::from(*b)))
}

/// True when `keys` is exactly the reflected registrations in `registry`.
///
/// Same length and every current key already stored means the sets are equal. A same-count
/// swap (the old [`TypeId`] gone, a new one in its place) fails the membership test. Adding
/// `ReflectComponent` or `ReflectResource` data to an existing registration changes the flags
/// and fails it too. Iteration order does not matter.
fn reflected_set_current(keys: &HashSet<ReflectedKey>, registry: &regia_ecs::reflect::TypeRegistry) -> bool {
    let mut seen = 0usize;
    for registration in registry.iter() {
        let Some(key) = reflected_key(registration) else {
            continue;
        };
        seen += 1;
        if !keys.contains(&key) {
            return false;
        }
    }
    seen == keys.len()
}

/// `ReflectComponent` / `ReflectResource` identity of one registration, if it has either.
fn reflected_key(registration: &regia_ecs::reflect::TypeRegistration) -> Option<ReflectedKey> {
    let component = registration.data::<ReflectComponent>().is_some();
    let resource = registration.data::<ReflectResource>().is_some();
    if !component && !resource {
        return None;
    }
    Some(ReflectedKey {
        id: registration.type_id(),
        component,
        resource,
    })
}

/// Rebuilds the short-name maps when the set of reflected registrations changes.
///
/// The registration count is not that set. Hot reload drops the old library's types and
/// registers the new library; the new [`TypeId`]s replace the old ones, the primitive
/// registrations were already present, and the count stays the same. `PatchBindingState` is
/// an engine resource and survives. Both maps share this gate.
///
/// Two types sharing a short name resolve to the smallest full type path (as property
/// animation does). A name that is both a component and a resource stays in both maps;
/// `source` picks which.
fn refresh_names(state: &mut PatchBindingState, registry: &regia_ecs::reflect::TypeRegistry) {
    if state.names_built && reflected_set_current(&state.reflected, registry) {
        return;
    }
    let mut components: Vec<(String, String, TypeId)> = Vec::new();
    let mut resources: Vec<(String, String, TypeId)> = Vec::new();
    state.reflected.clear();
    // A retired TypeId must not keep a `ReflectComponent` clone across the rebuild.
    state.reflect.clear();
    for registration in registry.iter() {
        let Some(key) = reflected_key(registration) else {
            continue;
        };
        state.reflected.insert(key);
        let path = registration.type_info().type_path();
        let Some(short) = path.rsplit("::").next() else {
            continue;
        };
        let id = key.id;
        if key.component {
            components.push((short.to_string(), path.to_string(), id));
        }
        if key.resource {
            resources.push((short.to_string(), path.to_string(), id));
        }
    }
    components.sort();
    resources.sort();
    state.by_short.clear();
    for (short, _, id) in components {
        if let Entry::Vacant(slot) = state.by_short.entry(short) {
            slot.insert(id);
            if let Some(reflect) = registry
                .get(id)
                .and_then(|registration| registration.data::<ReflectComponent>())
                .cloned()
            {
                state.reflect.insert(id, reflect);
            }
        }
    }
    state.resources_by_short.clear();
    for (short, _, id) in resources {
        state.resources_by_short.entry(short).or_insert(id);
    }
    state.names_built = true;
}

/// `component.field` on `entity`, through the cached [`ReflectComponent`].
fn read_component_field(
    world: &World,
    state: &PatchBindingState,
    entity: Entity,
    binding: &PatchBindingDef,
) -> Option<f32> {
    let type_id = state.by_short.get(&binding.component)?;
    let reflect = state.reflect.get(type_id)?;
    let entity_ref = world.get_entity(entity).ok()?;
    let component = reflect.reflect(entity_ref)?;
    let leaf = component.reflect_path(binding.field.as_str()).ok()?;
    reflected_f32(leaf)
}

/// `component.field` of the reflected resource. bevy 0.20 stores each resource as a component on
/// a hidden resource entity; `get_reflect` reads that value (the same path `regia_ui` uses).
fn read_resource_field(world: &World, state: &PatchBindingState, binding: &PatchBindingDef) -> Option<f32> {
    let type_id = *state.resources_by_short.get(&binding.component)?;
    let component_id = world.components().get_valid_id(type_id)?;
    let entity = world.resource_entities().get(component_id)?;
    let value = world.get_reflect(entity, type_id).ok()?;
    // `get_reflect` returns `Reflect`. `reflect_path` is on that trait; `PartialReflect` has no path.
    let leaf = value.reflect_path(binding.field.as_str()).ok()?;
    reflected_f32(leaf)
}

/// Whether any entity carries [`AudioPatchSource`]. Reads the archetype index, so the idle frame
/// allocates nothing; a `World::query` here would build a new query state every frame.
fn has_patch_source(world: &World) -> bool {
    let Some(id) = world.components().component_id::<AudioPatchSource>() else {
        return false;
    };
    let archetypes = world.archetypes();
    archetypes.component_index().get(&id).is_some_and(|holders| {
        holders
            .keys()
            .any(|&holder| archetypes.get(holder).is_some_and(|a| !a.is_empty()))
    })
}

/// `PostUpdate` system (before `AudioSync`): sets every bound patch parameter from its reflected
/// field. Inert without an [`Audio`] resource or an [`AppTypeRegistry`].
///
/// The short-name maps are cached. They rebuild when the set of reflected registrations changes,
/// including a hot reload that keeps the registration count and swaps in a new type id with the
/// same short name.
#[tracing::instrument(target = "regia_audio", skip_all, level = "trace")]
pub fn patch_binding_sync(world: &mut World) {
    sync_bindings(world, false);
}

/// Reads attached patches' reflected input fields once per fixed step. Schedule model updates
/// after this system to consume the current committed values on every catch-up tick.
///
/// [`crate::AudioPlugin`] does not add this system. It is exclusive, so an unordered copy would be
/// ambiguous with every other `FixedUpdate` system. The plugin that owns the attached patches adds
/// it between spawning them and stepping them.
#[tracing::instrument(target = "regia_audio", skip_all, level = "trace")]
pub fn attached_patch_binding_sync(world: &mut World) {
    sync_bindings(world, true);
}

fn sync_bindings(world: &mut World, attached: bool) {
    if !world.contains_resource::<Audio>() {
        return;
    }
    // Nothing to bind: return before the scratch is cleared. A run condition here would put every
    // system of the schedule on one thread. Attached patches carry their own source entity, so
    // they are looked up in `Audio` and need no `AudioPatchSource`.
    let idle = if attached {
        world
            .resource::<Audio>()
            .attached_binding_sources()
            .next()
            .is_none()
    } else {
        !has_patch_source(world)
    };
    if idle {
        return;
    }
    let Some(registry) = world.get_resource::<AppTypeRegistry>().cloned() else {
        return;
    };
    if !world.contains_resource::<PatchBindingState>() {
        world.init_resource::<PatchBindingState>();
    }
    world.resource_scope::<PatchBindingState, _>(|world, mut state| {
        let state = &mut *state;
        state.sources.clear();
        if attached {
            state
                .sources
                .extend(world.resource::<Audio>().attached_binding_sources());
        } else {
            let mut query = world.query::<(Entity, &AudioPatchSource)>();
            state
                .sources
                .extend(query.iter(world).map(|(entity, source)| (entity, source.patch)));
        }
        if state.sources.is_empty() {
            return;
        }
        // Drop the `AppTypeRegistry` read guard before reading fields: `World::get_reflect`
        // acquires its own read lock on `AppTypeRegistry`, and holding an outer read guard on the
        // same thread would deadlock if a writer waits between the two reads (ADR-13820).
        {
            let registry = registry.read();
            refresh_names(state, &registry);
        }
        state.writes.clear();
        let audio = world.resource::<Audio>();
        // Take the source list so a binding read can borrow `state` without overlapping this loop.
        let sources = std::mem::take(&mut state.sources);
        for &(entity, patch) in &sources {
            let Some(def) = audio.patch_def(patch) else {
                continue;
            };
            for (index, param) in def.parameters.iter().enumerate() {
                let Some(binding) = &param.binding else {
                    continue;
                };
                let read = match binding.source {
                    PatchBindingSource::Component => read_component_field(world, state, entity, binding),
                    PatchBindingSource::Resource => read_resource_field(world, state, binding),
                };
                match read {
                    Some(raw) => {
                        let value = raw * binding.scale + binding.offset;
                        state.reads += 1;
                        state.writes.push(BoundWrite { patch, index, value });
                    }
                    None => {
                        state.failures += 1;
                        if state.warned.insert((entity, patch, index)) {
                            match binding.source {
                                PatchBindingSource::Component => tracing::warn!(
                                    target: "regia_audio",
                                    "patch {patch} parameter `{}`: cannot read {}.{} on {entity:?} \
                                     (missing component, unregistered type, bad path or non-numeric leaf)",
                                    param.name, binding.component, binding.field
                                ),
                                PatchBindingSource::Resource => tracing::warn!(
                                    target: "regia_audio",
                                    "patch {patch} parameter `{}`: cannot read resource {}.{} \
                                     (missing resource, unregistered type, bad path or non-numeric leaf)",
                                    param.name, binding.component, binding.field
                                ),
                            }
                        }
                    }
                }
            }
        }
        state.sources = sources;
        let mut audio = world.resource_mut::<Audio>();
        for write in &state.writes {
            audio.patch_set_param_at(write.patch, write.index, write.value);
        }
    });
}
