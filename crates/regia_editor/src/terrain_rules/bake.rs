// SPDX-License-Identifier: MPL-2.0
//! Worker lifecycle, bounded previews and undoable publication of rule bakes.
use super::{
    TerrainRules,
    source::{self, LastScatter, Source, error, target},
};
use crate::command::{EditorCommand, UndoStack};
use crate::editor_jobs::WorkerJob;
use regia_agent::protocol::RpcError;
use regia_app::prelude::*;
use regia_terrain::rules::{LayerBake, MissingRule, bake_layers_cancellable, mask_cancellable};
use regia_terrain::scatter::painted::ScatterStroke;
use regia_terrain::scatter::placement::PlacementInputs;
use regia_terrain::scatter::rules::{RuleScatterInputs, ScatterBake, place_rules_cancellable};
use regia_terrain::{
    LayerWeightMap, MAX_LAYERS, Terrain, TerrainEditLayers, TerrainEdits, TerrainPaint, TerrainScatterPaint,
};
use serde_json::{Value, json};

#[derive(Resource)]
struct RuleJob {
    entity: Entity,
    scatter: bool,
    apply: bool,
    request: Value,
    signature: blake3::Hash,
    job: WorkerJob<Result<Output, String>>,
}
#[derive(Resource, Clone, Default)]
pub(super) struct LastJob(pub(super) Value);
enum Product {
    Layers(LayerBake),
    Scatter(ScatterStroke),
}
struct Output {
    product: Product,
    preview: Value,
}

fn missing(rules: &[MissingRule]) -> Value {
    json!(rules.iter().map(|r|json!({"index":r.index,"name":r.name,"inputs":r.inputs.iter().map(|i|i.name()).collect::<Vec<_>>()})).collect::<Vec<_>>())
}
fn preview(
    source: &Source,
    weights: Option<&LayerWeightMap>,
    scatter: Option<&ScatterBake>,
    mask: Option<&[f32]>,
) -> Value {
    let map = &source.terrain.map;
    let stride = map.width().max(map.height()).div_ceil(128).max(1);
    let width = map.width().div_ceil(stride);
    let height = map.height().div_ceil(stride);
    let mut rgba = Vec::new();
    let mut grayscale = Vec::new();
    for row in (0..map.height()).step_by(stride as usize) {
        for col in (0..map.width()).step_by(stride as usize) {
            let mut color = [0.12_f32; 3];
            if let Some(weights) = weights {
                color = [0.0; 3];
                for (i, layer) in source.terrain.layers.layers.iter().enumerate() {
                    let weight = f32::from(weights.get(i as u32, col, row)) / 255.0;
                    for (channel, value) in color.iter_mut().enumerate() {
                        *value += weight * layer.albedo[channel];
                    }
                }
            }
            rgba.extend(color.map(|v| (v.clamp(0.0, 1.0) * 255.0).round() as u8));
            rgba.push(255);
            grayscale.push(mask.map_or(0, |v| {
                (v[(row * map.width() + col) as usize] * 255.0).round() as u8
            }));
        }
    }
    if let Some(scatter) = scatter {
        let min = map.world_min();
        let extent = map.world_extent();
        for point in &scatter.instances {
            let x = (((point.position[0] - min[0]) / extent[0]) * (width - 1) as f32).round() as usize;
            let z = (((point.position[2] - min[1]) / extent[1]) * (height - 1) as f32).round() as usize;
            let i = (z * width as usize + x) * 4;
            if let Some(pixel) = rgba.get_mut(i..i + 4) {
                pixel.copy_from_slice(&[80, 230, 110, 255]);
            }
        }
    }
    json!({"width":width,"height":height,"rgba":rgba,"mask":grayscale})
}
fn work(
    source: Source,
    scatter: bool,
    rule: Option<usize>,
    cx: crate::editor_jobs::WorkerContext,
) -> Result<Output, String> {
    let inputs = source.signals.inputs(source.weights.as_ref());
    let ranges = if scatter {
        rule.and_then(|i| source.recipe.scatter.get(i).map(|r| &r.ranges))
    } else {
        rule.and_then(|i| source.recipe.layers.get(i).map(|r| &r.ranges))
    };
    let mask = ranges
        .map(|ranges| {
            mask_cancellable(&source.terrain.map, ranges, source.recipe.seed, inputs, &|| {
                cx.cancelled()
            })
        })
        .transpose()
        .map_err(|e| e.to_string())?;
    cx.progress(Some(0.1), "Baking terrain rules");
    let (product, mut value) = if scatter {
        let set = source.set.as_ref().ok_or("scatter set disappeared")?;
        let mut density_maps = regia_terrain::scatter::placement::DensityMaps::new();
        for (path, bytes) in &source.density_assets {
            use regia_terrain::source::{ImportLimits, MissingDatum, PngImportSettings, TerrainSource};
            let image = TerrainSource::from_png(
                bytes,
                &PngImportSettings {
                    missing_datum: MissingDatum::Counts(0),
                    datum_keyword: "terrain_density_zero_counts".into(),
                    ..Default::default()
                },
                ImportLimits {
                    max_bytes: 64 << 20,
                    max_samples: regia_terrain::rules::MAX_RULE_SAMPLES,
                    ..Default::default()
                },
            )
            .map_err(|e| format!("density map {path}: {e}"))?;
            density_maps.insert(
                path.clone(),
                regia_terrain::scatter::placement::DensityMap::from_heightfield(&image.heightfield())
                    .map_err(|e| e.to_string())?,
            );
        }
        let bake = place_rules_cancellable(
            &source.recipe,
            set,
            RuleScatterInputs {
                placement: PlacementInputs {
                    map: &source.terrain.map,
                    holes: source.terrain.holes.as_ref(),
                    layers: Some(&source.terrain.layers),
                    density_maps: Some(&density_maps),
                },
                masks: inputs,
                external: &source.external,
                corridors: &source.corridors,
            },
            &|| cx.cancelled(),
        )
        .map_err(|e| e.to_string())?;
        let stroke = bake
            .painted_stroke(&source.terrain.map, set)
            .map_err(|e| e.to_string())?;
        let mut value = preview(
            &source,
            source.weights.as_ref(),
            Some(&bake),
            mask.as_ref().map(|m| m.values.as_slice()),
        );
        value["count"] = json!(bake.instances.len());
        value["hash"] = json!(bake.hash());
        value["missing"] = missing(&bake.missing);
        value["instances"]=json!(bake.instances.iter().take(1024).map(|p|json!({"class":p.class,"mesh":p.mesh,"position":p.position,"up":p.up,"yaw":p.yaw,"scale":p.scale})).collect::<Vec<_>>());
        (Product::Scatter(stroke), value)
    } else {
        let bake = bake_layers_cancellable(
            &source.terrain.map,
            &source.recipe,
            source.terrain.layers.count() as u32,
            inputs,
            &|| cx.cancelled(),
        )
        .map_err(|e| e.to_string())?;
        let mut value = preview(
            &source,
            Some(&bake.weights),
            None,
            mask.as_ref().map(|m| m.values.as_slice()),
        );
        value["hash"] = json!(bake.hash());
        value["missing"] = missing(&bake.missing);
        value["sum_units"] = json!(255);
        (Product::Layers(bake), value)
    };
    value["rule_missing"] = json!(
        mask.as_ref()
            .map(|m| m.missing.iter().map(|i| i.name()).collect::<Vec<_>>())
            .unwrap_or_default()
    );
    if cx.cancelled() {
        return Err("cancelled".into());
    }
    cx.progress(Some(1.0), "Ready");
    Ok(Output {
        product,
        preview: value,
    })
}
fn emit(world: &mut World, id: &str, state: &str) {
    let frame = world.get_resource::<Time>().map_or(0, |t| t.frame_count());
    if let Some(mut events) = world.get_resource_mut::<regia_agent::AgentEventLog>() {
        events.push_host(
            frame,
            "terrain_rules",
            json!({"event":format!("{id} {state}"),"job":id,"state":state}),
        );
    }
}
fn start(world: &mut World, e: Entity, p: &Value, scatter: bool, apply: bool) -> Result<Value, RpcError> {
    if world.contains_resource::<RuleJob>() {
        return Err(error("finish or cancel the running rule job"));
    }
    if world
        .get_resource::<crate::terrain_tool::TerrainTool>()
        .is_some_and(|t| t.stroking())
    {
        return Err(error("finish the terrain stroke first"));
    }
    let source = source::snapshot(world, e, p, scatter)?;
    if apply {
        check_undo(world, e)?;
    }
    let signature = source.signature()?;
    let rule = p
        .get("rule")
        .map(|v| {
            v.as_u64()
                .and_then(|v| usize::try_from(v).ok())
                .ok_or_else(|| error("rule must be a list index"))
        })
        .transpose()?;
    if rule.is_some_and(|i| {
        i >= if scatter {
            source.recipe.scatter.len()
        } else {
            source.recipe.layers.len()
        }
    }) {
        return Err(error("rule index is outside the recipe"));
    }
    let job = WorkerJob::spawn(
        world,
        "terrain_rules",
        "terrain_rules",
        "Baking terrain rules".into(),
        "regia-terrain-rules",
        move |cx| work(source, scatter, rule, cx),
    )
    .map_err(error)?;
    let id = job.id.clone();
    world.insert_resource(RuleJob {
        entity: e,
        scatter,
        apply,
        request: p.clone(),
        signature,
        job,
    });
    emit(world, &id, "running");
    Ok(json!({"job":id,"state":"running"}))
}
fn check_undo(world: &World, e: Entity) -> Result<(), RpcError> {
    let terrain = world
        .get::<Terrain>(e)
        .ok_or_else(|| error("terrain disappeared"))?;
    if terrain.map.heights().len().saturating_mul(MAX_LAYERS) > regia_terrain::MAX_IMPORT_UNDO_SAMPLES {
        return Err(error("rule bake exceeds undo material-vector budget"));
    }
    if let Some(stack) = world.get::<TerrainEditLayers>(e) {
        stack
            .check_target(stack.active())
            .map_err(|e| error(e.to_string()))?;
    }
    Ok(())
}
#[derive(Clone)]
struct Saved {
    paint: Option<TerrainPaint>,
    stack: Option<TerrainEditLayers>,
    scatter: Option<TerrainScatterPaint>,
    generated: Option<LastScatter>,
}
impl Saved {
    fn take(world: &World, e: Entity) -> Self {
        Self {
            paint: world.get::<TerrainPaint>(e).cloned(),
            stack: world.get::<TerrainEditLayers>(e).cloned(),
            scatter: world.get::<TerrainScatterPaint>(e).cloned(),
            generated: world.get::<LastScatter>(e).cloned(),
        }
    }
    fn install(&self, world: &mut World, e: Entity, scatter: bool) -> Result<(), RpcError> {
        let e = crate::command::resolve_entity(world, e.to_bits())
            .filter(|e| world.get::<Terrain>(*e).is_some())
            .ok_or_else(|| error("terrain is gone"))?;
        if !scatter && let Some(stack) = &self.stack {
            let previous = world.get::<TerrainEditLayers>(e).cloned();
            let mut next = stack.clone();
            let terrain = world.get::<Terrain>(e).ok_or_else(|| error("terrain is gone"))?;
            if next.size() != [terrain.map.width(), terrain.map.height()] {
                return Err(error("undo edit-layer grid differs from terrain"));
            }
            if let Some(previous) = &previous {
                next.set_active(previous.active())
                    .map_err(|e| error(e.to_string()))?;
            }
            // Material-only snapshots must restore their original capture table exactly.
            // Height recomposition would inherit the bake's captures into the restored stack.
            world.entity_mut(e).insert(next);
        }
        let terrain = world.get::<Terrain>(e).ok_or_else(|| error("terrain is gone"))?;
        let dirty = regia_terrain::DirtyRect {
            col_start: 0,
            row_start: 0,
            col_end: terrain.map.width(),
            row_end: terrain.map.height(),
        };
        let mut entity = world.entity_mut(e);
        if scatter {
            if let Some(value) = &self.scatter {
                entity.insert(value.clone());
            } else {
                entity.remove::<TerrainScatterPaint>();
            }
            if let Some(value) = &self.generated {
                entity.insert(value.clone());
            } else {
                entity.remove::<LastScatter>();
            }
        } else if let Some(value) = &self.paint {
            entity.insert(value.clone());
        } else {
            entity.remove::<TerrainPaint>();
        }
        if !entity.contains::<TerrainEdits>() {
            entity.insert(TerrainEdits::default());
        }
        if let Some(mut edits) = entity.get_mut::<TerrainEdits>() {
            if scatter {
                edits.note_scatter(dirty);
            } else {
                edits.note_paint(dirty);
            }
        }
        Ok(())
    }
}
struct BakeCommand {
    entity: Entity,
    scatter: bool,
    before: Saved,
    after: Saved,
}
impl EditorCommand for BakeCommand {
    fn apply(&mut self, w: &mut World) {
        if let Err(e) = self.after.install(w, self.entity, self.scatter) {
            tracing::warn!("terrain rule redo: {}", e.message);
        }
    }
    fn revert(&mut self, w: &mut World) {
        if let Err(e) = self.before.install(w, self.entity, self.scatter) {
            tracing::warn!("terrain rule undo: {}", e.message);
        }
    }
    fn merge(&mut self, _: &dyn EditorCommand) -> bool {
        false
    }
    fn description(&self) -> String {
        if self.scatter {
            "Bake terrain scatter rules".into()
        } else {
            "Bake terrain layer rules".into()
        }
    }
}
fn publish(world: &mut World, e: Entity, product: Product) -> Result<bool, RpcError> {
    check_undo(world, e)?;
    let before = Saved::take(world, e);
    let mut after = before.clone();
    let scatter = matches!(&product, Product::Scatter(..));
    match product {
        Product::Layers(bake) => {
            if before.paint.as_ref().is_some_and(|p| p.0 == bake.weights) {
                return Ok(false);
            }
            if let Some(stack) = &mut after.stack {
                let terrain = world.get::<Terrain>(e).ok_or_else(|| error("terrain gone"))?;
                for i in 0..terrain.map.heights().len() {
                    let desired = bake
                        .weights
                        .sample(i as u32 % bake.weights.width(), i as u32 / bake.weights.width());
                    let folded = stack
                        .set_weight_sample(terrain, before.paint.as_ref(), i, &desired)
                        .map_err(|e| error(e.to_string()))?;
                    if folded
                        .iter()
                        .enumerate()
                        .take(bake.weights.layers() as usize)
                        .any(|(l, v)| {
                            (*v * 255.0).round().clamp(0.0, 255.0) as u8
                                != bake.weights.get(
                                    l as u32,
                                    i as u32 % bake.weights.width(),
                                    i as u32 / bake.weights.width(),
                                )
                        })
                    {
                        return Err(error("active edit layers cannot represent baked weights"));
                    }
                }
            }
            after.paint = Some(TerrainPaint(bake.weights));
        }
        Product::Scatter(stroke) => {
            let mut paint = before.scatter.clone().unwrap_or_default();
            if let Some(previous) = &before.generated {
                previous.0.restore(&mut paint.0, true);
            }
            stroke.restore(&mut paint.0, false);
            if before.scatter.as_ref().is_some_and(|p| *p == paint) {
                return Ok(false);
            }
            after.scatter = Some(paint);
            after.generated = Some(LastScatter(stroke));
        }
    }
    after.install(world, e, scatter)?;
    world
        .get_resource_or_insert_with::<UndoStack>(UndoStack::new)
        .push(Box::new(BakeCommand {
            entity: e,
            scatter,
            before,
            after,
        }));
    Ok(true)
}
pub(super) fn running(world: &World) -> bool {
    world.contains_resource::<RuleJob>()
}

/// Polls the rule worker and publishes complete results only against unchanged source state.
pub fn tick_job(world: &mut World) {
    let _span = tracing::trace_span!("terrain_rule_job_poll").entered();
    let Some(mut running) = world.remove_resource::<RuleJob>() else {
        return;
    };
    let Some(outcome) = running.job.take() else {
        running
            .job
            .sync_row(world, "Baking terrain rules", running.job.context().fraction());
        world.insert_resource(running);
        return;
    };
    let cancelled = running.job.context().cancelled();
    let outcome = outcome.flatten().and_then(|mut output| {
        if cancelled {
            return Err("cancelled".into());
        }
        let source = source::snapshot(world, running.entity, &running.request, running.scatter)
            .map_err(|e| e.message)?;
        if source.signature().map_err(|e| e.message)? != running.signature {
            return Err("sources changed while baking; preview again".into());
        }
        let undoable = if running.apply {
            publish(world, running.entity, output.product).map_err(|e| e.message)?
        } else {
            false
        };
        output.preview["entity"] = json!(running.entity.to_bits());
        output.preview["scatter"] = json!(running.scatter);
        output.preview["undoable"] = json!(undoable);
        output.preview["applied"] = json!(running.apply);
        Ok(output.preview)
    });
    let value = match outcome {
        Ok(result) => {
            running.job.end(world, Ok((result.clone(), false)));
            json!({"job":running.job.id,"state":"done","result":result})
        }
        Err(reason) if cancelled || reason == "cancelled" => {
            running.job.end(world, Ok((json!({"published":false}), true)));
            json!({"job":running.job.id,"state":"cancelled"})
        }
        Err(reason) => {
            running
                .job
                .end(world, Err(("terrain_rules_invalid", reason.clone())));
            json!({"job":running.job.id,"state":"failed","error":{"code":"terrain_rules_invalid","message":reason}})
        }
    };
    emit(
        world,
        &running.job.id,
        value["state"].as_str().unwrap_or("failed"),
    );
    world.insert_resource(LastJob(value));
}
/// Waits for the current worker without publishing; headless hosts then call [`tick_job`].
pub fn wait_job(world: &mut World) {
    if let Some(mut running) = world.get_resource_mut::<RuleJob>() {
        running.job.wait();
    }
}

struct RecipeCommand {
    entity: Entity,
    before: Option<TerrainRules>,
    after: TerrainRules,
}
impl RecipeCommand {
    fn install(&self, world: &mut World, value: Option<TerrainRules>) {
        if let Some(e) = crate::command::resolve_entity(world, self.entity.to_bits()) {
            if let Some(value) = value {
                world.entity_mut(e).insert(value);
            } else {
                world.entity_mut(e).remove::<TerrainRules>();
            }
        }
    }
}
impl EditorCommand for RecipeCommand {
    fn apply(&mut self, w: &mut World) {
        self.install(w, Some(self.after.clone()));
    }
    fn revert(&mut self, w: &mut World) {
        self.install(w, self.before.clone());
    }
    fn merge(&mut self, _: &dyn EditorCommand) -> bool {
        false
    }
    fn description(&self) -> String {
        "Edit terrain rules".into()
    }
}
fn configure(
    world: &mut World,
    e: Entity,
    rules: regia_terrain::rules::TerrainRuleSet,
) -> Result<(), RpcError> {
    rules.validate().map_err(|e| error(e.to_string()))?;
    let before = world.get::<TerrainRules>(e).cloned();
    let after = TerrainRules(rules);
    if before.as_ref() == Some(&after) {
        return Ok(());
    }
    let mut command = RecipeCommand {
        entity: e,
        before,
        after,
    };
    command.apply_or_unwind(world);
    world
        .get_resource_or_insert_with::<UndoStack>(UndoStack::new)
        .push(Box::new(command));
    Ok(())
}
fn operate(world: &mut World, p: &Value, scatter: bool) -> Result<Value, RpcError> {
    let op = p
        .get("op")
        .map(|v| v.as_str().ok_or_else(|| error("op must be a string")))
        .transpose()?
        .unwrap_or("state");
    if op == "status" {
        tick_job(world);
        return Ok(world.get_resource::<RuleJob>().map_or_else(
            || {
                world
                    .get_resource::<LastJob>()
                    .map(|j| j.0.clone())
                    .unwrap_or_else(|| json!({"state":"idle"}))
            },
            |j| json!({"job":j.job.id,"state":"running"}),
        ));
    }
    if op == "cancel" {
        if let Some(job) = world.get_resource::<RuleJob>() {
            job.job.cancel();
            return Ok(json!({"job":job.job.id,"state":"cancelling"}));
        }
        return Err(error("no rule job is running"));
    }
    tick_job(world);
    let e = target(world, p)?;
    match op {
        "state" => Ok(
            json!({"entity":e.to_bits(),"rules":world.get::<TerrainRules>(e).map(|r|r.0.clone()).unwrap_or_default(),"last_job":world.get_resource::<LastJob>().map(|v|v.0.clone()),"panel":super::panel::state(world)}),
        ),
        "configure" => {
            let rules: Option<regia_terrain::rules::TerrainRuleSet> = p
                .get("rules")
                .map(|value| serde_json::from_value(value.clone()).map_err(|e| error(e.to_string())))
                .transpose()?;
            if let Some(rules) = &rules {
                rules.validate().map_err(|e| error(e.to_string()))?;
            }
            super::panel::configure(world, p)?;
            if let Some(rules) = rules {
                configure(world, e, rules)?;
            }
            operate(world, &json!({"entity":e.to_bits(),"op":"state"}), scatter)
        }
        "preview" | "apply" => start(world, e, p, scatter, op == "apply"),
        "save" | "load" => {
            let rel = p
                .get("path")
                .and_then(Value::as_str)
                .filter(|p| p.ends_with(".layerrules.ron"))
                .ok_or_else(|| error("path must end in .layerrules.ron"))?;
            let root = crate::agent_ext::project_root(world)?;
            let path = regia_agent::req_path::project_path_in(&root, "path", rel)?;
            if op == "save" {
                let rules = world
                    .get::<TerrainRules>(e)
                    .map(|r| r.0.clone())
                    .unwrap_or_default();
                let text = rules.to_ron().map_err(|e| error(e.to_string()))?;
                if let Some(parent) = path.parent() {
                    std::fs::create_dir_all(parent).map_err(|e| error(e.to_string()))?;
                }
                crate::level_io::write_atomic(&path, text.as_bytes()).map_err(error)?;
            } else {
                if std::fs::metadata(&path).map_err(|e| error(e.to_string()))?.len() > 1 << 20 {
                    return Err(error("recipe exceeds 1 MiB"));
                }
                use std::io::Read;
                let mut text = String::new();
                regia_agent::confined_fs::open(&path)
                    .map_err(|e| error(e.to_string()))?
                    .take((1 << 20) + 1)
                    .read_to_string(&mut text)
                    .map_err(|e| error(e.to_string()))?;
                configure(
                    world,
                    e,
                    regia_terrain::rules::TerrainRuleSet::from_ron(&text)
                        .map_err(|e| error(e.to_string()))?,
                )?;
            }
            Ok(json!({"path":rel,"saved":op=="save"}))
        }
        _ => Err(error(
            "op must be state, configure, preview, apply, status, cancel, load or save",
        )),
    }
}
/// Runs the terrain material rule tool's shared agent/UI operation.
///
/// # Errors
/// `terrain_rules_invalid` for invalid inputs, stale state, paths, budgets or locked targets.
pub fn operate_layers(world: &mut World, p: &Value) -> Result<Value, RpcError> {
    operate(world, p, false)
}
/// Runs the terrain scatter rule tool's shared agent/UI operation.
///
/// # Errors
/// As [`operate_layers`]; requires an existing paintable scatter set.
pub fn operate_scatter(world: &mut World, p: &Value) -> Result<Value, RpcError> {
    operate(world, p, true)
}
