// SPDX-License-Identifier: MPL-2.0
//! What a seed grows over: the graph of each kind, built from the world as it is.

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

use regia_core::math::Vec3;
use regia_ecs::prelude::*;
use regia_render::MeshSource;
use regia_scene::prelude::EntityGuid;
use regia_terrain::{LayerWeightMap, Terrain, TerrainMap, TerrainPaint, TerrainScatterPaint};

use super::region::{GrowGraph, GrowSample, PointGraph, grow};
use super::{GrowError, GrowPoints, GrowRules, GrowSeed, GrownGroup, PointSet};
use crate::blockout::{BlockoutBrush, BrushOp, BrushShape};
use crate::command::resolve_entity;
use crate::grid_block::{Placed, is_cell, placed};

/// Grows from `seed`. The world is not changed.
///
/// # Errors
/// [`GrowError`]: a seed that names nothing, a rule out of range or a region past the limits.
pub fn grow_from(world: &mut World, seed: &GrowSeed, rules: &GrowRules) -> Result<GrownGroup, GrowError> {
    rules.validate()?;
    match seed {
        GrowSeed::Terrain { terrain, cell } => grow_terrain(world, *terrain, *cell, rules),
        GrowSeed::Instance { entity } => grow_instances(world, *entity, rules),
        GrowSeed::Painted { terrain, class, id } => grow_painted(world, *terrain, class, *id, rules),
        GrowSeed::Voxel { entity } => grow_voxels(world, *entity, rules),
        GrowSeed::Splat { index } => grow_splats(world, *index, rules),
    }
}

/// Middle of the members' bounds, the point a gesture scales and turns about. Terrain and painted
/// members are in the terrain's map coordinates, everything else in scene coordinates.
///
/// # Errors
/// [`GrowError::Stale`] when a member is gone, [`GrowError::NoSplats`] without a splat set.
pub fn pivot_of(world: &World, group: &GrownGroup) -> Result<Vec3, GrowError> {
    let [min, max] = bounds_of(world, group)?;
    Ok(min + (max - min) * 0.5)
}

/// What to subtract from the coordinates of [`pivot_of`] to get scene coordinates.
#[must_use]
pub fn group_offset(world: &World, group: &GrownGroup) -> Vec3 {
    match group {
        GrownGroup::Terrain { .. } | GrownGroup::Painted { .. } => super::origin_offset(world),
        GrownGroup::Instances(_) | GrownGroup::Voxels(_) | GrownGroup::Splats(_) => Vec3::ZERO,
    }
}

/// Smallest and largest member position, in the coordinates of [`pivot_of`].
///
/// # Errors
/// As [`pivot_of`].
pub fn bounds_of(world: &World, group: &GrownGroup) -> Result<[Vec3; 2], GrowError> {
    let mut bounds = [Vec3::INFINITY, Vec3::NEG_INFINITY];
    visit_positions(world, group, |p| {
        bounds = [bounds[0].min(p), bounds[1].max(p)];
    })?;
    if bounds[0].is_finite() && bounds[1].is_finite() {
        Ok(bounds)
    } else {
        Err(GrowError::Stale)
    }
}

/// Calls `visit` with every member's position.
pub(super) fn visit_positions(
    world: &World,
    group: &GrownGroup,
    mut visit: impl FnMut(Vec3),
) -> Result<(), GrowError> {
    match group {
        GrownGroup::Terrain { terrain, cells } => {
            let map = &terrain_of(world, *terrain)?.1.map;
            let samples = map.heights().len();
            for &cell in cells.iter() {
                if cell as usize >= samples {
                    return Err(GrowError::Stale);
                }
                visit(cell_position(map, cell));
            }
        }
        GrownGroup::Painted { terrain, class, ids } => {
            let (entity, _) = terrain_of(world, *terrain)?;
            let paint = world.get::<TerrainScatterPaint>(entity).ok_or(GrowError::Stale)?;
            let mut found = 0;
            for instance in paint.0.instances(class) {
                if ids.binary_search(&instance.id).is_ok() {
                    found += 1;
                    visit(Vec3::from_array(instance.position));
                }
            }
            if found != ids.len() {
                return Err(GrowError::Stale);
            }
        }
        GrownGroup::Instances(bits) | GrownGroup::Voxels(bits) => {
            for &bits in bits.iter() {
                let entity = resolve_entity(world, bits).ok_or(GrowError::Stale)?;
                visit(Vec3::from(
                    crate::hierarchy_ops::world_affine(world, entity).translation,
                ));
            }
        }
        GrownGroup::Splats(indices) => {
            let points = points(world)?;
            for &index in indices.iter() {
                visit(*points.positions().get(index as usize).ok_or(GrowError::Stale)?);
            }
        }
    }
    Ok(())
}

/// The live terrain behind `bits`.
pub(super) fn terrain_of(world: &World, bits: u64) -> Result<(Entity, &Terrain), GrowError> {
    let entity = resolve_entity(world, bits).ok_or(GrowError::Stale)?;
    let terrain = world.get::<Terrain>(entity).ok_or(GrowError::Stale)?;
    Ok((entity, terrain))
}

/// The loaded splat set.
pub(super) fn points(world: &World) -> Result<&Arc<PointSet>, GrowError> {
    world
        .get_resource::<GrowPoints>()
        .map(|p| &p.0)
        .ok_or(GrowError::NoSplats)
}

/// The weights of `terrain` when they are on its height grid.
pub(super) fn weights_of<'w>(
    world: &'w World,
    entity: Entity,
    map: &TerrainMap,
) -> Option<&'w LayerWeightMap> {
    world
        .get::<TerrainPaint>(entity)
        .map(|p| &p.0)
        .filter(|w| w.width() == map.width() && w.height() == map.height())
}

fn cell_position(map: &TerrainMap, cell: u32) -> Vec3 {
    let (col, row) = (cell % map.width(), cell / map.width());
    let [x, z] = map.sample_to_world(col, row);
    Vec3::new(x, map.heights()[cell as usize], z)
}

struct TerrainGraph<'a> {
    map: &'a TerrainMap,
    weights: Option<&'a LayerWeightMap>,
}

impl GrowGraph for TerrainGraph<'_> {
    fn len(&self) -> usize {
        self.map.heights().len()
    }

    fn sample(&self, index: usize) -> GrowSample {
        let width = self.map.width() as usize;
        let (col, row) = ((index % width) as u32, (index / width) as u32);
        let [x, z] = self.map.sample_to_world(col, row);
        // The material with the largest weight; the lowest layer wins a tie.
        let label = self.weights.and_then(|weights| {
            let mut best: Option<(u8, u32)> = None;
            for layer in 0..weights.layers() {
                let weight = weights.get(layer, col, row);
                if weight > best.map_or(0, |b| b.0) {
                    best = Some((weight, layer));
                }
            }
            best.map(|b| b.1)
        });
        GrowSample {
            position: Vec3::new(x, self.map.heights()[index], z),
            label,
            normal: Some(Vec3::from_array(self.map.normal_at(x, z))),
        }
    }

    fn neighbors(&self, index: usize, out: &mut Vec<usize>) {
        let width = self.map.width() as usize;
        let (col, row) = (index % width, index / width);
        if row > 0 {
            out.push(index - width);
        }
        if col > 0 {
            out.push(index - 1);
        }
        if col + 1 < width {
            out.push(index + 1);
        }
        if row + 1 < self.map.height() as usize {
            out.push(index + width);
        }
    }
}

fn grow_terrain(
    world: &World,
    entity: Entity,
    [col, row]: [u32; 2],
    rules: &GrowRules,
) -> Result<GrownGroup, GrowError> {
    let terrain = world
        .get::<Terrain>(entity)
        .ok_or_else(|| GrowError::Seed("the seed's entity is not a terrain".into()))?;
    let map = &terrain.map;
    if col >= map.width() || row >= map.height() {
        return Err(GrowError::Seed(format!(
            "cell [{col}, {row}] is outside the {} x {} terrain grid",
            map.width(),
            map.height()
        )));
    }
    if u32::try_from(map.heights().len()).is_err() {
        return Err(GrowError::TooLarge);
    }
    let mut graph = TerrainGraph {
        map,
        weights: weights_of(world, entity, map),
    };
    let seed = row as usize * map.width() as usize + col as usize;
    let cells = grow(&mut graph, rules, seed)?;
    Ok(GrownGroup::Terrain {
        terrain: entity.to_bits(),
        cells: Arc::new(cells.into_iter().map(|c| c as u32).collect()),
    })
}

/// Whether `entity` is a mesh instance the scatter kind may take.
#[must_use]
pub fn is_instance(world: &World, entity: Entity) -> bool {
    world.get::<MeshSource>(entity).is_some()
        && world.get::<EntityGuid>(entity).is_some()
        && world.get::<BlockoutBrush>(entity).is_none()
        && crate::region_select::selectable(world, entity)
}

fn grow_instances(world: &mut World, seed: Entity, rules: &GrowRules) -> Result<GrownGroup, GrowError> {
    if world.get_entity(seed).is_err() || !is_instance(world, seed) {
        return Err(GrowError::Seed(
            "the seed is not a visible, unlocked mesh instance".into(),
        ));
    }
    let origin = Vec3::from(crate::hierarchy_ops::world_affine(world, seed).translation);
    let mut entities: Vec<Entity> = world
        .query_filtered::<Entity, With<MeshSource>>()
        .iter(world)
        .collect();
    entities.sort_unstable_by_key(|e| e.to_bits());
    let mut labels: BTreeMap<String, u32> = BTreeMap::new();
    let mut bits = Vec::new();
    let mut samples = Vec::new();
    for entity in entities {
        if !is_instance(world, entity) {
            continue;
        }
        let affine = crate::hierarchy_ops::world_affine(world, entity);
        let position = Vec3::from(affine.translation);
        if !position.is_finite() || beyond(rules, origin, position) {
            continue;
        }
        let Some(mesh) = world.get::<MeshSource>(entity).map(|m| m.mesh.as_str()) else {
            continue;
        };
        let next = labels.len() as u32;
        let label = match labels.get(mesh) {
            Some(label) => *label,
            None => {
                labels.insert(mesh.to_owned(), next);
                next
            }
        };
        bits.push(entity.to_bits());
        samples.push(GrowSample {
            position,
            label: Some(label),
            normal: Vec3::from(affine.matrix3.y_axis).try_normalize(),
        });
    }
    let start = bits
        .binary_search(&seed.to_bits())
        .map_err(|_| GrowError::Seed("the seed has no finite position".into()))?;
    let members = grow(
        &mut PointGraph::new(samples, rules.link_distance, true),
        rules,
        start,
    )?;
    Ok(GrownGroup::Instances(Arc::new(
        members.into_iter().map(|i| bits[i]).collect(),
    )))
}

/// Whether the distance cap keeps `position` out, so it need not enter the graph.
fn beyond(rules: &GrowRules, origin: Vec3, position: Vec3) -> bool {
    rules
        .max_distance
        .is_some_and(|limit| position.distance(origin) > limit)
}

fn grow_painted(
    world: &World,
    entity: Entity,
    class: &str,
    id: u64,
    rules: &GrowRules,
) -> Result<GrownGroup, GrowError> {
    let missing = || GrowError::Seed(format!("no painted instance {id} of class \"{class}\""));
    if world.get::<Terrain>(entity).is_none() {
        return Err(GrowError::Seed("the seed's entity is not a terrain".into()));
    }
    let store = &world.get::<TerrainScatterPaint>(entity).ok_or_else(missing)?.0;
    let origin = store
        .instances(class)
        .find(|i| i.id == id)
        .map(|i| Vec3::from_array(i.position))
        .ok_or_else(missing)?;
    let mut near: Vec<_> = store
        .instances(class)
        .filter(|i| !beyond(rules, origin, Vec3::from_array(i.position)))
        .collect();
    near.sort_by_key(|i| i.id);
    let samples = near
        .iter()
        .map(|i| GrowSample {
            position: Vec3::from_array(i.position),
            label: Some(u32::from(i.mesh)),
            normal: Some(Vec3::from_array(i.normal)),
        })
        .collect();
    let start = near.binary_search_by_key(&id, |i| i.id).map_err(|_| missing())?;
    let members = grow(
        &mut PointGraph::new(samples, rules.link_distance, true),
        rules,
        start,
    )?;
    Ok(GrownGroup::Painted {
        terrain: entity.to_bits(),
        class: class.to_owned(),
        ids: Arc::new(members.into_iter().map(|i| near[i].id).collect()),
    })
}

const FACES: [[i32; 3]; 6] = [
    [1, 0, 0],
    [-1, 0, 0],
    [0, 1, 0],
    [0, -1, 0],
    [0, 0, 1],
    [0, 0, -1],
];

/// The lattice cell of `position`, in blocks from `origin`; `None` past the `i32` range.
fn lattice(position: Vec3, origin: Vec3, step: f32) -> Option<[i32; 3]> {
    let cell = ((position - origin) / step).round();
    (cell.is_finite() && cell.abs().max_element() < 1e9).then(|| cell.to_array().map(|v| v as i32))
}

struct VoxelGraph {
    samples: Vec<GrowSample>,
    keys: Vec<[i32; 3]>,
    /// Blocks per cell: two copies left on top of each other share one.
    cells: HashMap<[i32; 3], Vec<usize>>,
}

impl GrowGraph for VoxelGraph {
    fn len(&self) -> usize {
        self.samples.len()
    }

    fn sample(&self, index: usize) -> GrowSample {
        self.samples[index]
    }

    fn neighbors(&self, index: usize, out: &mut Vec<usize>) {
        let [x, y, z] = self.keys[index];
        for [dx, dy, dz] in std::iter::once([0, 0, 0]).chain(FACES) {
            if let Some(cell) = self.cells.get(&[x + dx, y + dy, z + dz]) {
                out.extend(cell.iter().copied().filter(|other| *other != index));
            }
        }
    }
}

/// Whether `placed` is an axis-aligned additive cube, the only brush that is a voxel.
fn is_voxel(placed: &Placed) -> bool {
    placed.brush.shape == BrushShape::Box
        && placed.brush.op == BrushOp::Add
        && placed.brush.size.x > 0.0
        && is_cell(
            placed,
            &placed.brush.group,
            placed.brush.size.x,
            placed.translation,
        )
}

fn grow_voxels(world: &mut World, seed: Entity, rules: &GrowRules) -> Result<GrownGroup, GrowError> {
    let mut blocks = placed(world);
    blocks.sort_unstable_by_key(|b| b.entity.to_bits());
    let Some((group, step, origin)) = blocks
        .iter()
        .find(|b| b.entity == seed && is_voxel(b) && crate::viewport_ops::pickable(world, seed))
        .map(|b| (b.brush.group.clone(), b.brush.size.x, b.translation))
    else {
        return Err(GrowError::Seed(
            "the seed is not a visible, unlocked, axis-aligned additive cube brush".into(),
        ));
    };
    let mut bits = Vec::new();
    let mut graph = VoxelGraph {
        samples: Vec::new(),
        keys: Vec::new(),
        cells: HashMap::new(),
    };
    for block in &blocks {
        let Some(key) = lattice(block.translation, origin, step) else {
            continue;
        };
        let center = origin + Vec3::from_array(key.map(|v| v as f32)) * step;
        if !is_cell(block, &group, step, center) || !crate::viewport_ops::pickable(world, block.entity) {
            continue;
        }
        graph.cells.entry(key).or_default().push(bits.len());
        graph.keys.push(key);
        graph.samples.push(GrowSample {
            position: block.translation,
            label: Some(block.brush.material),
            normal: None,
        });
        bits.push(block.entity.to_bits());
    }
    // A block faces away from its neighbors: the sum of the directions to its empty cells. Blocks
    // whose empty sides cancel (a free cube, a wall one block thick) have no single normal.
    for (sample, [x, y, z]) in graph.samples.iter_mut().zip(&graph.keys) {
        let open: Vec3 = FACES
            .iter()
            .filter(|[dx, dy, dz]| !graph.cells.contains_key(&[x + dx, y + dy, z + dz]))
            .map(|face| Vec3::from_array(face.map(|v| v as f32)))
            .sum();
        sample.normal = open.try_normalize();
    }
    let start = bits
        .binary_search(&seed.to_bits())
        .map_err(|_| GrowError::Seed("the seed is not on its own lattice".into()))?;
    let members = grow(&mut graph, rules, start)?;
    Ok(GrownGroup::Voxels(Arc::new(
        members.into_iter().map(|i| bits[i]).collect(),
    )))
}

fn grow_splats(world: &World, index: u32, rules: &GrowRules) -> Result<GrownGroup, GrowError> {
    let points = points(world)?;
    let seed = index as usize;
    let origin = *points
        .positions()
        .get(seed)
        .ok_or_else(|| GrowError::Seed(format!("splat {index} is outside the set of {}", points.len())))?;
    let near: Vec<u32> = (0..points.len())
        .filter(|&i| !beyond(rules, origin, points.positions()[i]))
        .map(|i| i as u32)
        .collect();
    let samples = near
        .iter()
        .map(|&i| GrowSample {
            position: points.positions()[i as usize],
            label: points.label(i as usize),
            normal: Some(points.axis(i as usize)),
        })
        .collect();
    let start = near
        .binary_search(&index)
        .map_err(|_| GrowError::Seed(format!("splat {index} has no finite position")))?;
    let members = grow(
        &mut PointGraph::new(samples, rules.link_distance, false),
        rules,
        start,
    )?;
    Ok(GrownGroup::Splats(Arc::new(
        members.into_iter().map(|i| near[i]).collect(),
    )))
}
