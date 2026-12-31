// SPDX-License-Identifier: MPL-2.0
//! Owned worker inputs from the terrain, erosion/cover maps and existing painted scatter.
use super::TerrainRules;
use regia_agent::protocol::{INVALID_PARAMS, RpcError};
use regia_app::prelude::*;
use regia_terrain::cover::TerrainCoverMaps;
use regia_terrain::rules::{RuleInputs, TerrainRuleSet};
use regia_terrain::scatter::painted::{PaintedScatter, ScatterStroke};
use regia_terrain::scatter::rules::ExclusionPoint;
use regia_terrain::{ScatterExclusion, ScatterSet, Terrain, TerrainPaint, TerrainScatterPaint};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::sync::Arc;

pub(super) fn error(message: impl Into<String>) -> RpcError {
    RpcError::new(
        INVALID_PARAMS,
        "terrain_rules_invalid",
        message,
        "see book/agents/terrain-rules.md",
    )
}
pub(super) fn target(world: &mut World, p: &Value) -> Result<Entity, RpcError> {
    if let Some(v) = p.get("entity") {
        return v
            .as_u64()
            .and_then(Entity::try_from_bits)
            .filter(|e| world.get::<Terrain>(*e).is_some())
            .ok_or_else(|| error("entity must name a terrain"));
    }
    crate::terrain_panel::panel_terrain(world).ok_or_else(|| error("no terrain in the level"))
}
#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(super) struct Signals {
    flow: Option<Vec<f32>>,
    deposition: Option<Vec<f32>>,
    loose_material: Option<Vec<f32>>,
    snow_coverage: Option<Vec<f32>>,
    sand_coverage: Option<Vec<f32>>,
    wetness: Option<Vec<f32>>,
}
impl Signals {
    pub(super) fn inputs<'a>(&'a self, weights: Option<&'a regia_terrain::LayerWeightMap>) -> RuleInputs<'a> {
        RuleInputs {
            flow: self.flow.as_deref(),
            deposition: self.deposition.as_deref(),
            loose_material: self.loose_material.as_deref(),
            snow_coverage: self.snow_coverage.as_deref(),
            sand_coverage: self.sand_coverage.as_deref(),
            wetness: self.wetness.as_deref(),
            layer_weights: weights,
        }
    }
}
#[derive(Component, Clone, Debug)]
pub(super) struct LastScatter(pub ScatterStroke);

pub(super) struct Source {
    pub(super) terrain: Terrain,
    pub(super) recipe: TerrainRuleSet,
    pub(super) signals: Signals,
    pub(super) weights: Option<regia_terrain::LayerWeightMap>,
    pub(super) set: Option<Arc<ScatterSet>>,
    pub(super) painted: PaintedScatter,
    pub(super) external: Vec<ExclusionPoint>,
    pub(super) corridors: Vec<ScatterExclusion>,
    pub(super) density_assets: Vec<(String, Vec<u8>)>,
    edit_layers: Option<blake3::Hash>,
}
impl Source {
    pub(super) fn signature(&self) -> Result<blake3::Hash, RpcError> {
        let mut h = blake3::Hasher::new();
        for v in [self.terrain.map.width(), self.terrain.map.height()] {
            h.update(&v.to_le_bytes());
        }
        for v in self
            .terrain
            .map
            .world_min()
            .into_iter()
            .chain(self.terrain.map.world_extent())
            .chain(self.terrain.map.heights().iter().copied())
        {
            h.update(&v.to_bits().to_le_bytes());
        }
        h.update(self.recipe.to_ron().map_err(|e| error(e.to_string()))?.as_bytes());
        h.update(&serde_json::to_vec(&self.signals).map_err(|e| error(e.to_string()))?);
        h.update(
            self.terrain
                .layers
                .to_ron()
                .map_err(|e| error(e.to_string()))?
                .as_bytes(),
        );
        if let Some(holes) = &self.terrain.holes {
            h.update(holes.to_holes_ron().map_err(|e| error(e.to_string()))?.as_bytes());
        }
        if let Some(weights) = &self.weights {
            h.update(&weights.to_bytes().map_err(|e| error(e.to_string()))?);
        }
        if let Some(set) = &self.set {
            h.update(set.to_ron().map_err(|e| error(e.to_string()))?.as_bytes());
        }
        h.update(&self.painted.to_bytes().map_err(|e| error(e.to_string()))?);
        h.update(&serde_json::to_vec(&self.external).map_err(|e| error(e.to_string()))?);
        h.update(&serde_json::to_vec(&self.corridors).map_err(|e| error(e.to_string()))?);
        for (path, bytes) in &self.density_assets {
            h.update(path.as_bytes());
            h.update(bytes);
        }
        if let Some(stack) = self.edit_layers {
            h.update(stack.as_bytes());
        }
        Ok(h.finalize())
    }
}
pub(super) fn snapshot(world: &mut World, e: Entity, p: &Value, scatter: bool) -> Result<Source, RpcError> {
    let terrain = world
        .get::<Terrain>(e)
        .ok_or_else(|| error("terrain disappeared"))?;
    if terrain.map.heights().len() > regia_terrain::rules::MAX_RULE_SAMPLES {
        return Err(error("terrain exceeds rule sample limit"));
    }
    let mut signals = Signals::default();
    if let Some(maps) = world
        .get_resource::<crate::terrain_erosion_job::TerrainErosionMaps>()
        .and_then(|m| m.get(e))
    {
        if maps.set.size() != [terrain.map.width(), terrain.map.height()] {
            return Err(error("erosion maps do not match terrain; regenerate"));
        }
        use regia_terrain::TerrainErosionMap as M;
        signals.flow = Some(maps.set.values(M::Flow).into_owned());
        signals.deposition = Some(maps.set.values(M::Deposit).into_owned());
        signals.loose_material = Some(maps.set.values(M::Loose).into_owned());
    }
    if let Some(maps) = world.get::<TerrainCoverMaps>(e) {
        for r in maps
            .snow
            .iter()
            .map(|m| &m.coverage)
            .chain(maps.sand.iter().map(|m| &m.coverage))
            .chain(maps.wetness.iter())
        {
            if r.width != terrain.map.width() || r.height != terrain.map.height() {
                return Err(error("cover map dimensions changed; regenerate"));
            }
        }
        signals.snow_coverage = maps.snow.as_ref().map(|m| m.coverage.values.clone());
        signals.sand_coverage = maps.sand.as_ref().map(|m| m.coverage.values.clone());
        signals.wetness = maps.wetness.as_ref().map(|m| m.values.clone());
    }
    if let Some(overrides) = p.get("inputs") {
        let object = overrides
            .as_object()
            .ok_or_else(|| error("inputs must be an object"))?;
        let mut merged = serde_json::to_value(&signals).map_err(|e| error(e.to_string()))?;
        for (key, value) in object {
            merged[key] = value.clone();
        }
        signals = serde_json::from_value(merged).map_err(|e| error(e.to_string()))?;
    }
    let weights = world.get::<TerrainPaint>(e).map(|v| v.0.clone());
    signals
        .inputs(weights.as_ref())
        .validate(&terrain.map)
        .map_err(|e| error(e.to_string()))?;
    let recipe = world
        .get::<TerrainRules>(e)
        .map(|r| r.0.clone())
        .unwrap_or_default();
    recipe.validate().map_err(|e| error(e.to_string()))?;
    let terrain = terrain.clone();
    let previous = world.get::<LastScatter>(e).map(|v| v.0.clone());
    let mut painted = world
        .get::<TerrainScatterPaint>(e)
        .map(|p| p.0.clone())
        .unwrap_or_default();
    if let Some(previous) = &previous {
        previous.restore(&mut painted, true);
    }
    let set = if scatter {
        Some(
            regia_terrain::paintable_scatter_set(world)
                .ok_or_else(|| error("load a scatter set before baking"))?,
        )
    } else {
        None
    };
    let mut density_assets = Vec::new();
    if let Some(set) = &set {
        let names: std::collections::BTreeSet<_> = set
            .classes
            .iter()
            .filter_map(|c| c.density_map.as_ref())
            .collect();
        if !names.is_empty() {
            use std::io::Read;
            let root = crate::agent_ext::project_root(world)?;
            let mut remaining = 64_u64 << 20;
            for name in names {
                let path = regia_agent::req_path::project_path_in(&root, "density_map", name)?;
                let file = regia_agent::confined_fs::open(&path)
                    .map_err(|e| error(format!("density map {name}: {e}")))?;
                let mut bytes = Vec::new();
                file.take(remaining + 1)
                    .read_to_end(&mut bytes)
                    .map_err(|e| error(e.to_string()))?;
                if bytes.len() as u64 > remaining {
                    return Err(error("density assets exceed 64 MiB snapshot limit"));
                }
                remaining -= bytes.len() as u64;
                density_assets.push((name.clone(), bytes));
            }
        }
    }
    if painted.len() > regia_terrain::scatter::rules::MAX_RULE_INSTANCES {
        return Err(error("painted exclusion set exceeds rule instance budget"));
    }
    let mut external: Vec<ExclusionPoint> = p
        .get("external")
        .map(|v| serde_json::from_value(v.clone()))
        .transpose()
        .map_err(|e| error(e.to_string()))?
        .unwrap_or_default();
    for class in painted.report() {
        for instance in painted.instances(&class.name) {
            external.push(ExclusionPoint {
                position: [instance.position[0], instance.position[2]],
                radius: 0.0,
            });
        }
    }
    let mut corridors: Vec<ScatterExclusion> = p
        .get("corridors")
        .map(|v| serde_json::from_value(v.clone()))
        .transpose()
        .map_err(|e| error(e.to_string()))?
        .unwrap_or_default();
    if scatter {
        let mut query = world.query::<(
            Entity,
            &regia_scene::spline::Spline,
            Option<&regia_scene::GlobalTransform>,
            Option<&regia_scene::Transform>,
            Option<&regia_procgen::road::RoadOf>,
        )>();
        let mut splines: Vec<_> = query
            .iter(world)
            .filter(|(_, s, _, _, road)| crate::terrain_spline::is_terrain_spline(s) || road.is_some())
            .collect();
        splines.sort_by_key(|(e, _, _, _, _)| e.to_bits());
        for (_, spline, global, local, road) in splines {
            spline.validate().map_err(|e| error(e.to_string()))?;
            let transform = global
                .map(|t| t.0)
                .or_else(|| local.map(regia_scene::Transform::compute_affine))
                .unwrap_or(regia_core::math::Affine3A::IDENTITY);
            let mut profile = crate::terrain_spline::profile(
                spline,
                &transform,
                terrain.map.sample_spacing().min(terrain.map.sample_spacing_z()),
            );
            if !crate::terrain_spline::is_terrain_spline(spline)
                && let Some(road) = road
            {
                use std::io::Read;
                let root = crate::agent_ext::project_root(world)?;
                let path = regia_agent::req_path::project_path_in(&root, "road_profile", &road.profile)?;
                let mut text = String::new();
                regia_agent::confined_fs::open(&path)
                    .map_err(|e| error(e.to_string()))?
                    .take((1 << 20) + 1)
                    .read_to_string(&mut text)
                    .map_err(|e| error(e.to_string()))?;
                if text.len() > 1 << 20 {
                    return Err(error("road profile exceeds 1 MiB"));
                }
                let road = regia_procgen::road::RoadProfile::from_ron(&text).map_err(error)?;
                for vertex in &mut profile {
                    vertex.half_width = road.width_m * 0.5
                        + road.shoulders_m.0.max(road.shoulders_m.1)
                        + road.terrain.flatten_extra_m;
                    vertex.falloff = road.terrain.falloff_m;
                }
            }
            if let [v] = profile.as_slice() {
                corridors.push(ScatterExclusion {
                    points: vec![v.xz.to_array()],
                    radius: v.half_width + v.falloff,
                });
            }
            for pair in profile.windows(2) {
                corridors.push(ScatterExclusion {
                    points: vec![pair[0].xz.to_array(), pair[1].xz.to_array()],
                    radius: (pair[0].half_width + pair[0].falloff).max(pair[1].half_width + pair[1].falloff),
                });
            }
        }
    }
    let edit_layers = world
        .get::<regia_terrain::TerrainEditLayers>(e)
        .map(regia_terrain::TerrainEditLayers::to_bytes)
        .transpose()
        .map_err(|e| error(e.to_string()))?
        .map(|bytes| blake3::hash(&bytes));
    Ok(Source {
        terrain,
        recipe,
        signals,
        weights,
        set,
        painted,
        external,
        corridors,
        density_assets,
        edit_layers,
    })
}
