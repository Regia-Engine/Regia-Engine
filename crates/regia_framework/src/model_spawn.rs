// SPDX-License-Identifier: MPL-2.0
//! Spawns a whole cooked model from one call: node hierarchy, materials, LODs, skins, morph
//! targets and animation clips.
//!
//! [`SpawnModelExt::spawn_model`] returns the root entity at once. The model is read on the IO
//! pool; when the read ends, the children are spawned under the root and [`ModelReady`] is
//! written, or the root gets [`ModelStatus::Failed`] and [`ModelFailed`] is written. A
//! [`ModelInstance`] component on any entity (one in a level file, say) does the same.
//!
//! - **Hierarchy.** Every cooked node becomes a named entity with its local transform. A node's
//!   first rigid part sits on the node entity, further ones on children named
//!   `<node>#<material>`. A cooked model version 1 has no node table: its parts are spawned under
//!   the root and [`ModelReady::has_nodes`] is `false`.
//! - **Skins.** glTF ignores the transform of a node with a skin, so a skinned part is a child of
//!   the root. The joints of its skeleton are the node entities of the same name, parented joint
//!   to joint from the root and posed in the skeleton's bind pose, which is where an
//!   [`Animator`](regia_animation::Animator) writes. The entity gets [`SkinnedMesh`] and a
//!   bind-pose [`SkinJoints`]; add [`crate::skinning::SkinnedMeshPlugin`] to follow the joints.
//! - **Animations.** [`ModelAnimations`] on the root holds every clip by name. Nothing plays by
//!   itself.
//! - **Sharing.** Roots of one model share its meshes, materials, LOD chains, morph targets,
//!   skeletons and clips, so the renderer uploads them once. The last root that goes away frees
//!   them.
//! - **Cancel.** Despawning a root while it loads drops its request, and the load too when no
//!   other root waits for it. Nothing is spawned and no message is written for it.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Weak};

use regia_animation::{AnimationClip, Skeleton, SkinnedMesh, SourceNode};
use regia_app::prelude::*;
use regia_asset::model_prefab::ModelPrefab;
use regia_asset::{AssetId, AssetServer, AssetSource, PayloadReader};
use regia_core::math::Mat4;
use regia_core::tasks::Task;
use regia_render::cooked_model::{
    CookedVertexSpace, ModelScene, ModelScenePart, load_model_scene, part_entity_name,
};
use regia_render::{JointMatrix, MAX_JOINTS_PER_SKIN, MaterialLabel, MeshMorphTargets, SkinJoints};
use regia_scene::Transform;
use regia_scene::components::{MorphWeights, Name, Visibility};

/// Loads the cooked model at `path` and spawns it under this entity (see the module docs).
///
/// The path is read once, when the component is added; replace the component on a new entity to
/// draw another model.
#[derive(Component, Reflect, Clone, Debug, Default, PartialEq, Eq)]
#[reflect(Component, Default)]
#[require(Transform, Visibility)]
pub struct ModelInstance {
    /// Asset path of the source model, `models/tank.glb` or `assets/models/tank.glb`.
    pub path: String,
}

impl ModelInstance {
    /// An instance of the model at `path`.
    #[must_use]
    pub fn new(path: impl Into<String>) -> Self {
        Self { path: path.into() }
    }
}

/// How far a [`ModelInstance`] is. Written by [`ModelSpawnPlugin`].
#[derive(Component, Reflect, Clone, Debug, Default, PartialEq, Eq)]
#[reflect(Component, Default)]
pub enum ModelStatus {
    /// The model is being read; the root has no children yet.
    #[default]
    Loading,
    /// The model's entities are under the root.
    Ready,
    /// Nothing was spawned.
    Failed {
        /// The [`ModelFailed::code`].
        code: String,
        /// The [`ModelFailed::reason`].
        reason: String,
    },
}

/// A model finished spawning. The root's children exist when this is written.
#[derive(Message, Clone, Debug, PartialEq, Eq)]
pub struct ModelReady {
    /// The entity [`SpawnModelExt::spawn_model`] returned.
    pub root: Entity,
    /// The requested path.
    pub path: String,
    /// `false` for a cooked model version 1: it has no node table, so its parts are directly under
    /// the root. Cook the model again to get its hierarchy.
    pub has_nodes: bool,
    /// Node entities spawned.
    pub nodes: usize,
    /// Mesh parts spawned.
    pub parts: usize,
    /// Animation clips in [`ModelAnimations`].
    pub clips: usize,
    /// What could not be bound (a skin without its skeleton, say). The rest of the model is
    /// spawned.
    pub warnings: Vec<String>,
}

/// A model did not load. The root stays, with [`ModelStatus::Failed`] and no children.
#[derive(Message, Clone, Debug, PartialEq, Eq)]
pub struct ModelFailed {
    /// The entity [`SpawnModelExt::spawn_model`] returned.
    pub root: Entity,
    /// The requested path.
    pub path: String,
    /// `asset_server_missing`, `model_not_found`, `chunk_not_mounted` or `model_load_failed`.
    pub code: &'static str,
    /// What went wrong, for a person.
    pub reason: String,
}

/// One animation clip of a model.
#[derive(Clone, Debug)]
pub struct ModelClip {
    /// The clip's name in the source file (`Walk`).
    pub name: String,
    /// The clip's asset path (`models/tank.glb#clip/Walk`).
    pub path: String,
    /// The cooked clip.
    pub id: AssetId,
    /// The index in [`ModelAnimations::skeletons`] of the skeleton the clip poses; `None` for a
    /// clip of plain nodes, which [`regia_animation::NodeMorphPlayer`] plays.
    pub skeleton: Option<usize>,
    /// The clip.
    pub clip: Arc<AnimationClip>,
}

/// The animation data of a spawned model, on its root.
#[derive(Component, Clone, Debug, Default)]
pub struct ModelAnimations {
    /// Every clip, in path order.
    pub clips: Vec<ModelClip>,
    /// Every skeleton, in path order.
    pub skeletons: Vec<Arc<Skeleton>>,
}

impl ModelAnimations {
    /// The first clip called `name`.
    #[must_use]
    pub fn clip(&self, name: &str) -> Option<&ModelClip> {
        self.clips.iter().find(|clip| clip.name == name)
    }
}

/// The entities of a spawned model, on its root.
#[derive(Component, Clone, Debug)]
pub struct SpawnedModel {
    /// Node entities, in the order of [`ModelScene::nodes`].
    pub nodes: Vec<Entity>,
    /// Mesh part entities, in the order of the drawn [`ModelScene::parts`].
    pub parts: Vec<Entity>,
    model: Arc<LoadedModel>,
}

impl SpawnedModel {
    /// The entity of the first node called `name`.
    #[must_use]
    pub fn node(&self, name: &str) -> Option<Entity> {
        let index = self.scene().nodes.iter().position(|node| node.name == name)?;
        self.nodes.get(index).copied()
    }

    /// The loaded model every root of this path shares.
    #[must_use]
    pub fn scene(&self) -> &ModelScene {
        &self.model.scene
    }
}

/// Spawns models by asset path.
pub trait SpawnModelExt {
    /// Spawns a root at `transform` and starts loading the cooked model at `path` under it. The
    /// root is returned at once; [`ModelReady`] or [`ModelFailed`] follows (see the module docs).
    fn spawn_model(&mut self, path: impl Into<String>, transform: Transform) -> Entity;
}

fn root_bundle(path: String, transform: Transform) -> impl Bundle {
    (
        Name::new(ModelPrefab::root_name_for(&path)),
        transform,
        ModelInstance { path },
        ModelStatus::Loading,
    )
}

impl SpawnModelExt for Commands<'_, '_> {
    fn spawn_model(&mut self, path: impl Into<String>, transform: Transform) -> Entity {
        self.spawn(root_bundle(path.into(), transform)).id()
    }
}

impl SpawnModelExt for World {
    fn spawn_model(&mut self, path: impl Into<String>, transform: Transform) -> Entity {
        self.spawn(root_bundle(path.into(), transform)).id()
    }
}

/// Loads every [`ModelInstance`] in `PreUpdate`. Part of `regia::DefaultPlugins`.
pub struct ModelSpawnPlugin;

impl Plugin for ModelSpawnPlugin {
    fn build(&self, app: &mut App) {
        app.add_message::<ModelReady>()
            .add_message::<ModelFailed>()
            .init_resource::<ModelLoads>()
            .register_type::<ModelInstance>()
            .register_type::<ModelStatus>()
            .add_systems(PreUpdate, spawn_loaded_models.run_if(models_waiting));
    }
}

/// A root waiting for its model.
struct Waiter {
    root: Entity,
    path: String,
}

/// A read in flight and the roots that wait for it.
struct PendingLoad {
    task: Task<LoadOutput>,
    waiters: Vec<Waiter>,
}

/// Models being read, and the ones some root still holds.
#[derive(Resource, Default)]
pub struct ModelLoads {
    pending: HashMap<AssetId, PendingLoad>,
    loaded: HashMap<AssetId, Weak<LoadedModel>>,
}

impl ModelLoads {
    /// How many models are being read.
    #[must_use]
    pub fn in_flight(&self) -> usize {
        self.pending.len()
    }
}

/// Everything read for one model.
#[derive(Debug)]
struct LoadedModel {
    scene: ModelScene,
    animations: ModelAnimations,
    /// Entity-name label per cooked material.
    labels: HashMap<AssetId, String>,
    /// Label of a material without an asset path.
    unnamed_material: String,
    /// The reload count of every asset at load time: a later one makes the next spawn read again.
    generations: Vec<(AssetId, u64)>,
    warnings: Vec<String>,
}

/// What the IO task hands back.
struct LoadOutput {
    model: Result<LoadedModel, String>,
    /// Assets read, for the server's status table.
    sources: Vec<(AssetId, AssetSource)>,
}

/// The skeleton and clip sub-assets of a model.
#[derive(Default)]
struct AnimationAssets {
    skeletons: Vec<AssetId>,
    /// `(clip name, path, id)`.
    clips: Vec<(String, String, AssetId)>,
}

fn models_waiting(added: Query<(), Added<ModelInstance>>, loads: Res<ModelLoads>) -> bool {
    !loads.pending.is_empty() || !added.is_empty()
}

/// `PreUpdate`: starts the load of each new [`ModelInstance`], drops the loads no live root waits
/// for, and spawns the models whose read ended.
#[tracing::instrument(skip_all)]
pub fn spawn_loaded_models(
    world: &mut World,
    added: &mut QueryState<(Entity, &'static ModelInstance), Added<ModelInstance>>,
) {
    let requests: Vec<Waiter> = added
        .iter(world)
        .map(|(root, instance)| Waiter {
            root,
            path: instance.path.clone(),
        })
        .collect();
    let Some(mut loads) = world.remove_resource::<ModelLoads>() else {
        return;
    };
    for request in requests {
        start(world, &mut loads, request);
    }
    loads.pending.retain(|_, load| {
        load.waiters
            .retain(|waiter| world.get::<ModelInstance>(waiter.root).is_some());
        // Dropping the task cancels it; a read already running ends and is discarded.
        !load.waiters.is_empty()
    });
    // Asset order: which of two finished loads spawns first must not depend on the hash map.
    let mut finished: Vec<AssetId> = loads
        .pending
        .iter()
        .filter(|(_, load)| load.task.is_finished())
        .map(|(&id, _)| id)
        .collect();
    finished.sort_unstable();
    for id in finished {
        if let Some(load) = loads.pending.remove(&id) {
            finish(world, &mut loads, id, load);
        }
    }
    world.insert_resource(loads);
}

/// Why a path cannot be spawned, before anything is read.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ModelRefusal {
    /// The [`ModelFailed::code`].
    pub code: &'static str,
    /// The [`ModelFailed::reason`].
    pub reason: String,
}

/// The cooked model at `path`, or why there is none to spawn. [`ModelInstance::path`] is resolved
/// the same way: the path as given, then under `assets/`.
///
/// # Errors
/// `asset_server_missing`, `model_not_found` or `chunk_not_mounted`.
pub fn find_model(world: &World, path: &str) -> Result<AssetId, ModelRefusal> {
    let refuse = |code, reason| Err(ModelRefusal { code, reason });
    let Some(server) = world.get_resource::<AssetServer>() else {
        return refuse("asset_server_missing", "the app has no AssetServer".to_string());
    };
    let id = server
        .id_for_path(path)
        .or_else(|| server.id_for_path(&format!("assets/{path}")));
    let Some(id) = id else {
        return refuse(
            "model_not_found",
            format!(
                "no cooked asset at `{path}`: cook the project, or mount the content chunk that holds it"
            ),
        );
    };
    if let Some(chunk) = server.unavailable_chunk(id) {
        return refuse(
            "chunk_not_mounted",
            format!("`{path}` is in content chunk `{chunk}`, which is not mounted"),
        );
    }
    Ok(id)
}

/// Resolves one request: spawns from a model already in memory, joins or starts a load, or fails.
fn start(world: &mut World, loads: &mut ModelLoads, request: Waiter) {
    if let Ok(mut root) = world.get_entity_mut(request.root) {
        root.insert(ModelStatus::Loading);
    }
    let id = match find_model(world, &request.path) {
        Ok(id) => id,
        Err(refusal) => return fail(world, &request, refusal.code, refusal.reason),
    };
    let Some(server) = world.get_resource::<AssetServer>() else {
        return;
    };
    let reusable = loads.loaded.get(&id).and_then(Weak::upgrade).filter(|model| {
        model
            .generations
            .iter()
            .all(|&(asset, generation)| server.generation(asset) == generation)
    });
    if let Some(model) = reusable {
        spawn_instance(world, &request, &model);
        return;
    }
    if let Some(load) = loads.pending.get_mut(&id) {
        load.waiters.push(request);
        return;
    }
    let reader = server.payload_reader();
    let assets = animation_assets(server, id);
    let task = regia_core::tasks::spawn_io(async move { load(&reader, id, &assets) });
    loads.pending.insert(
        id,
        PendingLoad {
            task,
            waiters: vec![request],
        },
    );
}

/// The model's skeletons and clips, from the manifest: the cooked model does not name them.
fn animation_assets(server: &AssetServer, model: AssetId) -> AnimationAssets {
    let mut out = AnimationAssets::default();
    let Some(path) = server.path_for_id(model) else {
        return out;
    };
    for (sub_path, id) in server.sub_assets_of(path) {
        let label = &sub_path[path.len() + 1..];
        if label.starts_with("skeleton/") {
            out.skeletons.push(id);
        } else if let Some(name) = label
            .strip_prefix("clip/")
            .or_else(|| label.strip_prefix("nodeclip/"))
        {
            out.clips.push((name.to_string(), sub_path, id));
        }
    }
    out
}

/// Reads a model with its skeletons and clips. Runs on the IO pool.
fn load(reader: &PayloadReader, id: AssetId, assets: &AnimationAssets) -> LoadOutput {
    let mut sources = Vec::new();
    let model = load_parts(reader, id, assets, &mut sources);
    LoadOutput { model, sources }
}

fn load_parts(
    reader: &PayloadReader,
    id: AssetId,
    assets: &AnimationAssets,
    sources: &mut Vec<(AssetId, AssetSource)>,
) -> Result<LoadedModel, String> {
    let scene = load_model_scene(reader, id, sources).map_err(|error| error.to_string())?;
    let mut warnings = Vec::new();
    let mut animations = ModelAnimations::default();
    let mut skeleton_ids = Vec::new();
    for &skeleton in &assets.skeletons {
        let read = reader.read(skeleton).and_then(|(bytes, source)| {
            regia_animation::cooked::load_cooked_skeleton(&bytes).map(|(_, value)| (value, source))
        });
        match read {
            Ok((value, source)) => {
                sources.push((skeleton, source));
                skeleton_ids.push(skeleton);
                animations.skeletons.push(Arc::new(value));
            }
            Err(error) => warnings.push(format!("skeleton {skeleton}: {error}")),
        }
    }
    for (name, path, clip) in &assets.clips {
        let read = reader.read(*clip).and_then(|(bytes, source)| {
            regia_animation::cooked::load_cooked_clip(&bytes).map(|(header, value)| (header, value, source))
        });
        match read {
            Ok((header, value, source)) => {
                sources.push((*clip, source));
                // The clip's own name: the path carries a `~<n>` suffix where two clips share one.
                let name = if value.name.is_empty() { name } else { &value.name };
                animations.clips.push(ModelClip {
                    name: name.clone(),
                    path: path.clone(),
                    id: *clip,
                    skeleton: header
                        .dependencies
                        .first()
                        .and_then(|id| skeleton_ids.iter().position(|known| known == id)),
                    clip: Arc::new(value),
                });
            }
            Err(error) => warnings.push(format!("clip `{path}`: {error}")),
        }
    }
    Ok(LoadedModel {
        scene,
        animations,
        labels: HashMap::new(),
        unnamed_material: "default".to_string(),
        generations: Vec::new(),
        warnings,
    })
}

/// Hands a finished load to every root that waited for it.
fn finish(world: &mut World, loads: &mut ModelLoads, id: AssetId, load: PendingLoad) {
    let output = regia_core::tasks::block_on(load.task);
    if let Some(mut server) = world.get_resource_mut::<AssetServer>() {
        for (asset, source) in &output.sources {
            server.note_external_load(*asset, source.clone());
        }
    }
    match output.model {
        Ok(mut model) => {
            if let Some(server) = world.get_resource::<AssetServer>() {
                label_materials(&mut model, server);
                let mut assets: Vec<AssetId> = output.sources.iter().map(|&(asset, _)| asset).collect();
                assets.push(id);
                assets.extend(model.scene.parts.iter().filter_map(|part| part.material_id));
                assets.sort_unstable();
                assets.dedup();
                model.generations = assets
                    .into_iter()
                    .map(|asset| (asset, server.generation(asset)))
                    .collect();
            }
            let model = Arc::new(model);
            loads.loaded.retain(|_, held| held.strong_count() > 0);
            loads.loaded.insert(id, Arc::downgrade(&model));
            for waiter in &load.waiters {
                spawn_instance(world, waiter, &model);
            }
        }
        Err(reason) => {
            for waiter in &load.waiters {
                fail(world, waiter, "model_load_failed", reason.clone());
            }
        }
    }
}

/// Names each material as the source file does (`models/a.glb#material/Paint` is `Paint`), or
/// by its file stem when the part uses a material asset of its own.
fn label_materials(model: &mut LoadedModel, server: &AssetServer) {
    let ids: HashSet<AssetId> = model
        .scene
        .parts
        .iter()
        .filter_map(|part| part.material_id)
        .collect();
    for id in ids {
        if let Some(path) = server.path_for_id(id) {
            let label = path
                .split_once("#material/")
                .map_or_else(|| ModelPrefab::root_name_for(path), |(_, name)| name.to_string());
            model.labels.insert(id, label);
        }
    }
}

fn fail(world: &mut World, request: &Waiter, code: &'static str, reason: String) {
    tracing::warn!(target: "regia_framework", path = %request.path, code, "model not spawned: {reason}");
    if let Ok(mut root) = world.get_entity_mut(request.root) {
        root.insert(ModelStatus::Failed {
            code: code.to_string(),
            reason: reason.clone(),
        });
    }
    world.write_message(ModelFailed {
        root: request.root,
        path: request.path.clone(),
        code,
        reason,
    });
}

/// Spawns `model` under the request's root and writes [`ModelReady`].
fn spawn_instance(world: &mut World, request: &Waiter, model: &Arc<LoadedModel>) {
    let root = request.root;
    if world.get_entity(root).is_err() {
        return;
    }
    let scene = &model.scene;
    let mut warnings = model.warnings.clone();
    let nodes: Vec<Entity> = scene
        .nodes
        .iter()
        .map(|node| {
            world
                .spawn((
                    Name::new(node.name.clone()),
                    node.transform,
                    Visibility::default(),
                ))
                .id()
        })
        .collect();
    let mut parents: Vec<Entity> = scene
        .nodes
        .iter()
        .map(|node| node.parent.and_then(|p| nodes.get(p)).copied().unwrap_or(root))
        .collect();
    let rigs = bind_skeletons(world, root, model, &nodes, &mut parents, &mut warnings);
    for (&node, &parent) in nodes.iter().zip(&parents) {
        world.entity_mut(node).insert(ChildOf(parent));
    }

    let sources = source_nodes(model);
    let mut spawner = PartSpawner {
        root,
        model,
        nodes: &nodes,
        rigs: &rigs,
        sources: &sources,
        on_node: HashSet::new(),
        named: HashSet::new(),
    };
    let parts: Vec<Entity> = scene
        .parts
        .iter()
        .filter(|part| !regia_asset::is_collision_node_name(&part.node_name))
        .map(|part| spawner.spawn(world, part))
        .collect();

    let ready = ModelReady {
        root,
        path: request.path.clone(),
        has_nodes: !scene.nodes.is_empty(),
        nodes: nodes.len(),
        parts: parts.len(),
        clips: model.animations.clips.len(),
        warnings,
    };
    let mut entity = world.entity_mut(root);
    entity.insert((
        ModelStatus::Ready,
        SpawnedModel {
            nodes,
            parts,
            model: Arc::clone(model),
        },
    ));
    if !model.animations.clips.is_empty() || !model.animations.skeletons.is_empty() {
        entity.insert(model.animations.clone());
    }
    world.write_message(ready);
}

/// A skeleton bound to an instance's entities, keyed by the joint order of the parts it poses.
type Rigs = HashMap<Arc<[String]>, SkinnedMesh>;

/// Binds each skin's skeleton to the node entities named like its joints. Joints are re-parented
/// joint to joint from the root, in the bind pose: the cook folds every transform above the root
/// joint into the skeleton, so a joint left under its node parent would apply it twice.
fn bind_skeletons(
    world: &mut World,
    root: Entity,
    model: &LoadedModel,
    nodes: &[Entity],
    parents: &mut [Entity],
    warnings: &mut Vec<String>,
) -> Rigs {
    let mut rigs = Rigs::new();
    // A joint two skins share is posed by the first.
    let mut posed: HashSet<Entity> = HashSet::new();
    for part in &model.scene.parts {
        if part.skin_joints.is_empty() || rigs.contains_key(&part.skin_joints) {
            continue;
        }
        let Some(skeleton) = model
            .animations
            .skeletons
            .iter()
            .find(|skeleton| skeleton.joint_names[..] == part.skin_joints[..])
        else {
            warnings.push(format!(
                "`{}` is skinned, but the model has no skeleton with its joints; it draws in the bind pose",
                part.node_name
            ));
            // One warning per skin: an empty rig marks it as looked up.
            rigs.insert(
                Arc::clone(&part.skin_joints),
                SkinnedMesh {
                    skeleton: Arc::new(Skeleton::default()),
                    joints: Vec::new(),
                },
            );
            continue;
        };
        let mut joints: Vec<Entity> = Vec::with_capacity(skeleton.joint_names.len());
        let mut joint_nodes: Vec<Option<usize>> = Vec::with_capacity(skeleton.joint_names.len());
        for (joint, name) in skeleton.joint_names.iter().enumerate() {
            let parent = skeleton.parents.get(joint).copied().flatten().map(|p| p as usize);
            let parent_entity = parent.and_then(|p| joints.get(p)).copied().unwrap_or(root);
            let parent_node = parent.and_then(|p| joint_nodes.get(p)).copied().flatten();
            let node = joint_node(&model.scene, name, parent_node, &joint_nodes);
            let bind = skeleton
                .bind_pose
                .get(joint)
                .map_or(Transform::IDENTITY, |bind| Transform {
                    translation: bind.translation,
                    rotation: bind.rotation,
                    scale: bind.scale,
                });
            let entity = match node {
                Some(node) => {
                    if posed.insert(nodes[node]) {
                        parents[node] = parent_entity;
                        world.entity_mut(nodes[node]).insert(bind);
                    }
                    nodes[node]
                }
                // No node table, or a joint name the table does not have.
                None => world
                    .spawn((
                        Name::new(name.clone()),
                        bind,
                        Visibility::default(),
                        ChildOf(parent_entity),
                    ))
                    .id(),
            };
            joints.push(entity);
            joint_nodes.push(node);
        }
        rigs.insert(
            Arc::clone(&part.skin_joints),
            SkinnedMesh {
                skeleton: Arc::clone(skeleton),
                joints,
            },
        );
    }
    rigs
}

/// The node of joint `name`: the one under the parent joint's node when several share the name.
fn joint_node(
    scene: &ModelScene,
    name: &str,
    parent: Option<usize>,
    taken: &[Option<usize>],
) -> Option<usize> {
    let mut free = scene
        .nodes
        .iter()
        .enumerate()
        .filter(|(index, node)| node.name == name && !taken.contains(&Some(*index)));
    let first = free.clone().next().map(|(index, _)| index);
    free.find(|(_, node)| parent.is_some() && node.parent == parent)
        .map(|(index, _)| index)
        .or(first)
}

/// The source-file node index per node name, as far as the clips tell it: the cooked model has
/// none. A name two nodes share is left out.
fn source_nodes(model: &LoadedModel) -> HashMap<String, u32> {
    let mut found: HashMap<String, Option<u32>> = HashMap::new();
    let mut add = |node: &regia_animation::MorphNode| {
        let known = found.entry(node.name.clone()).or_insert(Some(node.index));
        if *known != Some(node.index) {
            *known = None;
        }
    };
    for clip in &model.animations.clips {
        for track in &clip.clip.morph_tracks {
            if let Some(node) = &track.node {
                add(node);
            }
        }
        for track in clip.clip.node_animation.iter().flat_map(|a| &a.nodes) {
            add(&track.node);
        }
    }
    let unique = |name: &str| model.scene.nodes.iter().filter(|node| node.name == name).count() <= 1;
    found
        .into_iter()
        .filter_map(|(name, index)| Some((name, index?)))
        .filter(|(name, _)| !name.is_empty() && unique(name))
        .collect()
}

/// Spawns the draws of one instance.
struct PartSpawner<'a> {
    root: Entity,
    model: &'a LoadedModel,
    nodes: &'a [Entity],
    rigs: &'a Rigs,
    sources: &'a HashMap<String, u32>,
    /// Nodes whose entity already draws a part.
    on_node: HashSet<usize>,
    /// Node names of version 1 parts already spawned.
    named: HashSet<&'a str>,
}

impl<'a> PartSpawner<'a> {
    fn spawn(&mut self, world: &mut World, part: &'a ModelScenePart) -> Entity {
        let material = match part.material_id {
            Some(id) => self.model.labels.get(&id).unwrap_or(&self.model.unnamed_material),
            None => &self.model.unnamed_material,
        };
        let node = part
            .node
            .filter(|_| part.space == CookedVertexSpace::Node)
            .and_then(|index| Some((index, *self.nodes.get(index)?)));
        let entity = match node {
            // A coarser authored level is hidden, which would hide the node's children too.
            Some((index, node)) if !part.coarser_level && self.on_node.insert(index) => node,
            _ => {
                let plain_name = self.nodes.is_empty() && self.named.insert(&part.node_name);
                let name = if plain_name {
                    part.node_name.clone()
                } else {
                    part_entity_name(&part.node_name, material)
                };
                world
                    .spawn((
                        Name::new(name),
                        Transform::IDENTITY,
                        Visibility::default(),
                        ChildOf(node.map_or(self.root, |(_, node)| node)),
                    ))
                    .id()
            }
        };
        let mut target = world.entity_mut(entity);
        target.insert((part.renderer.clone(), MaterialLabel(material.clone())));
        if part.coarser_level {
            target.insert(Visibility::Hidden);
        }
        if let Some(lods) = &part.lods {
            target.insert(lods.clone());
        }
        if let Some(morphs) = &part.morphs {
            target.insert((
                MorphWeights(vec![0.0; morphs.len()]),
                MeshMorphTargets::new(Arc::clone(morphs)),
            ));
            if let Some(&index) = self.sources.get(&part.node_name) {
                target.insert(SourceNode {
                    index,
                    name: part.node_name.clone(),
                });
            }
        }
        if !part.skin_joints.is_empty() {
            match self
                .rigs
                .get(&part.skin_joints)
                .filter(|rig| !rig.joints.is_empty())
            {
                Some(rig) => {
                    target.insert((bind_pose_palette(&rig.skeleton), rig.clone()));
                }
                None => {
                    let palette = vec![JointMatrix::from_mat4(Mat4::IDENTITY); part.skin_joints.len()];
                    target.insert(SkinJoints { palette });
                }
            }
        }
        entity
    }
}

/// The palette that draws a skin in its bind pose.
fn bind_pose_palette(skeleton: &Skeleton) -> SkinJoints {
    let globals = skeleton.globals(&skeleton.bind_pose_pose(), None);
    SkinJoints {
        palette: skeleton
            .skin_palette(&globals)
            .into_iter()
            .take(MAX_JOINTS_PER_SKIN)
            .map(JointMatrix::from_mat4)
            .collect(),
    }
}
