// SPDX-License-Identifier: MPL-2.0
//! Grow-region selection (`book/agents/grow-region-select.md`, ADR-16820): every stopping rule on
//! a small fixture per kind, equal results on equal input, and group edits that undo and cancel to
//! the exact state before them. No display and no GPU.

use std::collections::BTreeSet;
use std::sync::Arc;

use regia_agent::extension::AgentExtension;
use regia_app::prelude::*;
use regia_core::math::{Quat, Vec3};
use regia_editor::blockout::BlockoutBrush;
use regia_editor::command::{UndoStack, redo_world, undo_world};
use regia_editor::grow_select::{
    GroupGesture, GroupTransform, GrowAxis, GrowError, GrowKind, GrowPoints, GrowRules, GrowSeed, GrownGroup,
    PointSet, current_group, grow_from, set_group, transform_group,
};
use regia_editor::level_io;
use regia_editor::selection::Selection;
use regia_render::MeshSource;
use regia_scene::GlobalTransform;
use regia_scene::components::EntityGuid;
use regia_scene::prelude::Transform;
use regia_terrain::{
    Brush, DirtyRect, EditLayerBlend, LayerDesc, LayerWeightMap, PaintedInstance, PaintedScatter,
    ScatterBrushMode, ScatterDelta, ScatterStroke, Terrain, TerrainEditLayers, TerrainLayers, TerrainPaint,
    TerrainScatterPaint,
};
use serde_json::{Value, json};

/// Samples per terrain edge, one meter apart.
const N: u32 = 17;
/// Every rule off.
const OPEN: GrowRules = GrowRules {
    label: false,
    height_step: None,
    normal_angle: None,
    max_distance: None,
    link_distance: 1.5,
};

fn edit_app() -> App {
    let mut app = App::new();
    app.add_plugins(MinimalPlugins);
    app.add_plugins(regia_scene::ScenePlugin);
    app.register_type::<MeshSource>();
    app.init_resource::<UndoStack>().init_resource::<Selection>();
    regia_editor::blockout::register(app.world_mut());
    let open = level_io::new_level(app.world_mut());
    app.world_mut().insert_resource(open);
    regia_editor::agent_ext::install(app.world_mut());
    app.update();
    app
}

fn call(world: &mut World, method: &str, params: Value) -> Result<Value, String> {
    let extension = world.resource::<AgentExtension>().clone();
    let (_, handler) = extension
        .method(method)
        .unwrap_or_else(|| panic!("{method} is not registered"));
    handler(world, &params).map_err(|e| {
        e.data
            .as_ref()
            .and_then(|d| d.get("code"))
            .and_then(Value::as_str)
            .map_or_else(|| e.message.clone(), str::to_owned)
    })
}

fn depth(world: &World) -> usize {
    world.resource::<UndoStack>().undo_depth()
}

// --- Fixtures ------------------------------------------------------------------------------------

/// One material per painted weight channel: an edit-layer stack drops channels without one.
fn two_materials() -> TerrainLayers {
    let mut layers = TerrainLayers::default();
    let rock = LayerDesc {
        name: "rock".into(),
        ..layers.layers[0].clone()
    };
    layers.layers.push(rock);
    layers
}

/// A 16 m terrain with the height `height(col, row)` (meters, 0 to 60) and material 1 where
/// `rock(col, row)`, material 0 elsewhere.
fn terrain(world: &mut World, height: impl Fn(u32, u32) -> f32, rock: impl Fn(u32, u32) -> bool) -> Entity {
    let samples = (0..N * N)
        .map(|i| (height(i % N, i / N) * 1000.0).round() as u16)
        .collect();
    let hf = regia_asset::Heightfield {
        width: N,
        height: N,
        samples,
    };
    let terrain = Terrain::new(
        &hf,
        (N - 1) as f32,
        65.535,
        0.0,
        regia_terrain::CdlodConfig::default(),
        2,
        two_materials(),
    )
    .expect("terrain");
    let mut weights = LayerWeightMap::new(N, N, 2).expect("weights");
    for row in 0..N {
        for col in 0..N {
            let on = rock(col, row);
            weights.set(0, col, row, if on { 0 } else { 255 });
            weights.set(1, col, row, if on { 255 } else { 0 });
        }
    }
    world.spawn((terrain, TerrainPaint(weights))).id()
}

/// Level ground.
fn level(_: u32, _: u32) -> f32 {
    10.0
}

/// One material.
fn bare(_: u32, _: u32) -> bool {
    false
}

/// A 3 x 3 mesa, 4 m high with an uneven top, of material 1, with its first corner at (4, 5).
fn on_mesa(col: u32, row: u32) -> bool {
    (4..7).contains(&col) && (5..8).contains(&row)
}

fn mesa(col: u32, row: u32) -> f32 {
    if on_mesa(col, row) {
        14.0 + (col * 3 + row) as f32 * 0.01
    } else {
        10.0 + ((col * 5 + row * 7) % 11) as f32 * 0.013
    }
}

fn cells(group: &GrownGroup) -> BTreeSet<(u32, u32)> {
    let GrownGroup::Terrain { cells, .. } = group else {
        panic!("not a terrain group: {group:?}");
    };
    cells.iter().map(|c| (c % N, c / N)).collect()
}

/// Every sample `keep` holds for.
fn where_cells(keep: impl Fn(u32, u32) -> bool) -> BTreeSet<(u32, u32)> {
    (0..N * N)
        .map(|i| (i % N, i / N))
        .filter(|&(col, row)| keep(col, row))
        .collect()
}

fn grow_cell(world: &mut World, terrain: Entity, cell: [u32; 2], rules: &GrowRules) -> GrownGroup {
    grow_from(world, &GrowSeed::Terrain { terrain, cell }, rules).expect("grow")
}

/// A mesh instance the editor treats as part of the level.
fn instance(world: &mut World, mesh: &str, transform: Transform) -> Entity {
    world
        .spawn((
            MeshSource::new(mesh, ""),
            EntityGuid::new_random(),
            transform,
            GlobalTransform(transform.compute_affine()),
        ))
        .id()
}

/// Eight cubes in a row, one meter apart.
fn row_of_instances(world: &mut World, edit: impl Fn(usize, &mut Transform) -> bool) -> Vec<Entity> {
    (0..8)
        .map(|i| {
            let mut transform = Transform::from_translation(Vec3::new(i as f32, 0.0, 0.0));
            let sphere = edit(i, &mut transform);
            let mesh = if sphere {
                MeshSource::BUILTIN_SPHERE
            } else {
                MeshSource::BUILTIN_CUBE
            };
            instance(world, mesh, transform)
        })
        .collect()
}

/// How many of `entities` a grow from the first one reaches; the reached ones must be the first.
fn reach(world: &mut World, entities: &[Entity], voxel: bool, rules: &GrowRules) -> usize {
    let entity = entities[0];
    let seed = if voxel {
        GrowSeed::Voxel { entity }
    } else {
        GrowSeed::Instance { entity }
    };
    let group = grow_from(world, &seed, rules).expect("grow");
    let ids = group.member_ids(usize::MAX);
    let mut first: Vec<u64> = entities[..ids.len()].iter().map(|e| e.to_bits()).collect();
    first.sort_unstable();
    assert_eq!(ids, first, "a row is reached from its start");
    ids.len()
}

fn painted(id: u64, mesh: u16, position: [f32; 3], normal: Vec3) -> PaintedInstance {
    PaintedInstance {
        id,
        mesh,
        flags: 0,
        position,
        normal: normal.to_array(),
        yaw: 0.25,
        scale: 1.0,
        shade: 0.5,
        tilt: [0.5, 0.5],
    }
}

/// Puts `instances` of the class "fern" (two meshes) on `terrain`.
fn paint_ferns(world: &mut World, terrain: Entity, instances: Vec<PaintedInstance>) {
    let mut store = PaintedScatter::new();
    ScatterStroke {
        mode: ScatterBrushMode::Paint,
        added: vec![ScatterDelta {
            class: "fern".into(),
            meshes: vec!["fern_a.glb".into(), "fern_b.glb".into()],
            instances,
        }],
        removed: Vec::new(),
        brush: Brush::default(),
        dirty: DirtyRect {
            col_start: 0,
            col_end: N,
            row_start: 0,
            row_end: N,
        },
        tiles: BTreeSet::new(),
    }
    .restore(&mut store, false);
    world.entity_mut(terrain).insert(TerrainScatterPaint(store));
}

fn ferns(world: &World, terrain: Entity) -> Vec<PaintedInstance> {
    let store = &world.get::<TerrainScatterPaint>(terrain).expect("painted").0;
    let mut out: Vec<_> = store.instances("fern").copied().collect();
    out.sort_by_key(|i| i.id);
    out
}

/// A cube brush of one meter in the group "Room".
fn block(world: &mut World, at: [f32; 3], material: u32) -> Entity {
    let transform = Transform::from_translation(Vec3::from_array(at));
    world
        .spawn((
            BlockoutBrush {
                group: "Room".into(),
                size: Vec3::ONE,
                steps: 1,
                material,
                ..BlockoutBrush::default()
            },
            EntityGuid::new_random(),
            transform,
            GlobalTransform(transform.compute_affine()),
        ))
        .id()
}

/// Flat splats one decimeter apart along X.
fn splats(world: &mut World, n: usize, edit: impl Fn(usize, &mut Vec3, &mut Quat, &mut u32)) {
    let (mut positions, mut rotations, mut labels) = (Vec::new(), Vec::new(), Vec::new());
    for i in 0..n {
        let (mut position, mut rotation, mut label) =
            (Vec3::new(i as f32 * 0.1, 0.0, 0.0), Quat::IDENTITY, 0);
        edit(i, &mut position, &mut rotation, &mut label);
        positions.push(position);
        rotations.push(rotation);
        labels.push(label);
    }
    let scales = vec![Vec3::new(0.05, 0.001, 0.05); n];
    let set = PointSet::new(positions, rotations, scales, Some(labels)).expect("splats");
    world.insert_resource(GrowPoints(Arc::new(set)));
}

fn grow_splat(world: &mut World, rules: &GrowRules) -> Vec<u64> {
    let rules = GrowRules {
        link_distance: 0.15,
        ..*rules
    };
    grow_from(world, &GrowSeed::Splat { index: 0 }, &rules)
        .expect("grow")
        .member_ids(usize::MAX)
}

// --- Stopping rules ------------------------------------------------------------------------------

#[test]
fn terrain_rules_stop_where_they_should() {
    let mut app = edit_app();
    let world = app.world_mut();

    // Material: a stripe of rock from column 6 on.
    let entity = terrain(world, level, |col, _| col >= 6);
    let label = GrowRules { label: true, ..OPEN };
    let group = grow_cell(world, entity, [2, 2], &label);
    assert_eq!(cells(&group), where_cells(|col, _| col < 6));
    let group = grow_cell(world, entity, [2, 2], &OPEN);
    assert_eq!(group.len(), (N * N) as usize, "without the rule nothing stops it");

    // Height step: a 3 m cliff at column 9.
    let entity = terrain(world, |col, _| if col >= 9 { 13.0 } else { 10.0 }, bare);
    let step = GrowRules {
        height_step: Some(2.9),
        ..OPEN
    };
    let group = grow_cell(world, entity, [0, 16], &step);
    assert_eq!(cells(&group), where_cells(|col, _| col < 9));
    let over = GrowRules {
        height_step: Some(3.1),
        ..OPEN
    };
    assert_eq!(grow_cell(world, entity, [0, 16], &over).len(), (N * N) as usize);

    // Normal angle: level ground, then a 45 degree slope from column 8 on. The normal turns
    // 26.6 degrees between columns 7 and 8 and 18.4 degrees between 8 and 9.
    let entity = terrain(world, |col, _| 10.0 + col.saturating_sub(8) as f32, bare);
    let angle = |limit| GrowRules {
        normal_angle: Some(limit),
        ..OPEN
    };
    let group = grow_cell(world, entity, [0, 0], &angle(22.0));
    assert_eq!(cells(&group), where_cells(|col, _| col < 8));
    assert_eq!(
        grow_cell(world, entity, [0, 0], &angle(30.0)).len(),
        (N * N) as usize
    );

    // Distance cap, the border sample included.
    let entity = terrain(world, level, bare);
    let cap = GrowRules {
        max_distance: Some(3.0),
        ..OPEN
    };
    let group = grow_cell(world, entity, [8, 8], &cap);
    let expected = where_cells(|col, row| {
        let (x, z) = (col as i32 - 8, row as i32 - 8);
        x * x + z * z <= 9
    });
    assert_eq!(cells(&group), expected);
}

/// A region is connected: an equal material on the far side of another one is not taken.
#[test]
fn a_region_does_not_jump_a_gap() {
    let mut app = edit_app();
    let world = app.world_mut();
    let entity = terrain(world, level, |col, _| col == 8);
    let rules = GrowRules { label: true, ..OPEN };
    let group = grow_cell(world, entity, [0, 0], &rules);
    assert_eq!(cells(&group), where_cells(|col, _| col < 8));
}

#[test]
fn instance_rules_stop_where_they_should() {
    let mut app = edit_app();
    let world = app.world_mut();
    let clear = |world: &mut World, row: Vec<Entity>| {
        for entity in row {
            world.despawn(entity);
        }
    };

    let row = row_of_instances(world, |i, _| i >= 5);
    assert_eq!(reach(world, &row, false, &GrowRules { label: true, ..OPEN }), 5);
    assert_eq!(reach(world, &row, false, &OPEN), 8);
    let cap = GrowRules {
        max_distance: Some(3.0),
        ..OPEN
    };
    assert_eq!(reach(world, &row, false, &cap), 4);
    let link = GrowRules {
        link_distance: 0.9,
        ..OPEN
    };
    assert_eq!(reach(world, &row, false, &link), 1);
    clear(world, row);

    let row = row_of_instances(world, |i, t| {
        t.translation.y = if i >= 3 { 1.0 } else { 0.0 };
        false
    });
    let step = GrowRules {
        height_step: Some(0.5),
        ..OPEN
    };
    assert_eq!(reach(world, &row, false, &step), 3);
    assert_eq!(reach(world, &row, false, &OPEN), 8);
    clear(world, row);

    let row = row_of_instances(world, |i, t| {
        t.rotation = Quat::from_rotation_x(if i >= 6 { 0.8 } else { 0.0 });
        false
    });
    let angle = GrowRules {
        normal_angle: Some(30.0),
        ..OPEN
    };
    assert_eq!(reach(world, &row, false, &angle), 6);
    assert_eq!(reach(world, &row, false, &OPEN), 8);
}

#[test]
fn painted_scatter_rules_stop_where_they_should() {
    let mut app = edit_app();
    let world = app.world_mut();
    let entity = terrain(world, level, bare);
    let grow_first = |world: &mut World, rules: &GrowRules| {
        let seed = GrowSeed::Painted {
            terrain: entity,
            class: "fern".into(),
            id: 100,
        };
        grow_from(world, &seed, rules).expect("grow").member_ids(99)
    };
    // The mesh changes at 6, the normal at 5, the height at 4.
    let row = (0..8u16)
        .map(|i| {
            let at = [f32::from(i) - 6.0, if i >= 4 { 10.7 } else { 10.0 }, 0.0];
            let normal = if i >= 5 {
                Vec3::new(1.0, 1.0, 0.0).normalize()
            } else {
                Vec3::Y
            };
            painted(100 + u64::from(i), u16::from(i >= 6), at, normal)
        })
        .collect();
    paint_ferns(world, entity, row);
    assert_eq!(grow_first(world, &OPEN), (100..108).collect::<Vec<u64>>());
    let rules = GrowRules { label: true, ..OPEN };
    assert_eq!(grow_first(world, &rules), (100..106).collect::<Vec<u64>>());
    let rules = GrowRules {
        normal_angle: Some(30.0),
        ..OPEN
    };
    assert_eq!(grow_first(world, &rules), (100..105).collect::<Vec<u64>>());
    let rules = GrowRules {
        height_step: Some(0.5),
        ..OPEN
    };
    assert_eq!(grow_first(world, &rules), (100..104).collect::<Vec<u64>>());
    let rules = GrowRules {
        max_distance: Some(2.0),
        ..OPEN
    };
    assert_eq!(grow_first(world, &rules), (100..103).collect::<Vec<u64>>());
}

#[test]
fn voxel_rules_stop_where_they_should() {
    let mut app = edit_app();
    let world = app.world_mut();

    // A row whose material changes at 4.
    let row: Vec<Entity> = (0..7)
        .map(|i| block(world, [i as f32 + 0.5, 0.5, 0.5], u32::from(i >= 4)))
        .collect();
    assert_eq!(reach(world, &row, true, &GrowRules { label: true, ..OPEN }), 4);
    assert_eq!(reach(world, &row, true, &OPEN), 7);
    let cap = GrowRules {
        max_distance: Some(2.0),
        ..OPEN
    };
    assert_eq!(reach(world, &row, true, &cap), 3);

    // Blocks that touch at an edge only are not neighbors.
    let diagonal = block(world, [7.5, 1.5, 0.5], 1);
    assert_eq!(reach(world, &row, true, &OPEN), 7);

    // A step up: the column on the last block is one block higher.
    let mut path = row.clone();
    path.push(block(world, [6.5, 1.5, 0.5], 1));
    path.push(diagonal);
    assert_eq!(reach(world, &path, true, &OPEN), 9);
    let step = GrowRules {
        height_step: Some(0.5),
        ..OPEN
    };
    assert_eq!(reach(world, &path, true, &step), 7);
}

/// The top of a slab faces up; its edge blocks face outwards.
#[test]
fn a_voxel_normal_rule_stops_at_a_slab_edge() {
    let mut app = edit_app();
    let world = app.world_mut();
    let mut top = Vec::new();
    for y in 0..2 {
        for x in 0..5 {
            for z in 0..5 {
                let entity = block(world, [x as f32 + 0.5, y as f32 + 0.5, z as f32 + 0.5], 0);
                if y == 1 && (1..4).contains(&x) && (1..4).contains(&z) {
                    top.push(entity.to_bits());
                }
            }
        }
    }
    top.sort_unstable();
    let rules = GrowRules {
        normal_angle: Some(30.0),
        ..OPEN
    };
    let seed = GrowSeed::Voxel {
        entity: Entity::from_bits(top[4]),
    };
    let group = grow_from(world, &seed, &rules).expect("grow");
    assert_eq!(group.member_ids(99), top);
}

#[test]
fn splat_rules_stop_where_they_should() {
    let mut app = edit_app();
    let world = app.world_mut();
    let first = |n: u64| (0..n).collect::<Vec<u64>>();

    splats(world, 12, |i, _, _, label| *label = u32::from(i >= 7));
    assert_eq!(grow_splat(world, &GrowRules { label: true, ..OPEN }), first(7));
    assert_eq!(grow_splat(world, &OPEN), first(12));
    let cap = GrowRules {
        max_distance: Some(0.35),
        ..OPEN
    };
    assert_eq!(grow_splat(world, &cap), first(4));

    splats(world, 12, |i, position, _, _| {
        position.y = if i >= 5 { 0.08 } else { 0.0 };
    });
    let step = GrowRules {
        height_step: Some(0.05),
        ..OPEN
    };
    assert_eq!(grow_splat(world, &step), first(5));
    assert_eq!(grow_splat(world, &OPEN), first(12));

    // Upside down is the same flat splat; tilted by 60 degrees is not.
    splats(world, 12, |i, _, rotation, _| {
        *rotation = Quat::from_rotation_x(match i {
            9.. => 60f32.to_radians(),
            4..9 => std::f32::consts::PI,
            _ => 0.0,
        });
    });
    let angle = GrowRules {
        normal_angle: Some(30.0),
        ..OPEN
    };
    assert_eq!(grow_splat(world, &angle), first(9));
}

#[test]
fn two_runs_grow_the_same_set() {
    let run = || {
        let mut app = edit_app();
        let world = app.world_mut();
        let height = |col: u32, row: u32| 10.0 + ((col * 7 + row * 13) % 9) as f32 * 0.1;
        let entity = terrain(world, height, |col, row| (col * row) % 7 == 3);
        let rules = GrowRules {
            label: true,
            height_step: Some(0.45),
            normal_angle: Some(35.0),
            max_distance: Some(7.0),
            ..OPEN
        };
        let ground = cells(&grow_cell(world, entity, [8, 8], &rules));
        splats(world, 400, |i, position, _, label| {
            *position = Vec3::new((i % 20) as f32, ((i * 7) % 5) as f32 * 0.2, (i / 20) as f32) * 0.1;
            *label = u32::from(i % 11 == 5);
        });
        let label = GrowRules { label: true, ..OPEN };
        (ground, grow_splat(world, &label), grow_splat(world, &label))
    };
    let (ground, splat, again) = run();
    assert!(
        ground.len() > 3 && splat.len() > 3,
        "{} {}",
        ground.len(),
        splat.len()
    );
    assert_eq!(splat, again);
    assert_eq!(run(), (ground, splat, again));
}

#[test]
fn seeds_and_rules_are_checked() {
    let mut app = edit_app();
    let world = app.world_mut();
    let entity = terrain(world, level, bare);
    let code = |world: &mut World, seed: GrowSeed, rules: &GrowRules| {
        grow_from(world, &seed, rules).expect_err("refused").code()
    };
    let outside = GrowSeed::Terrain {
        terrain: entity,
        cell: [N, 0],
    };
    assert_eq!(code(world, outside, &OPEN), "grow_seed");
    assert_eq!(code(world, GrowSeed::Instance { entity }, &OPEN), "grow_seed");
    assert_eq!(code(world, GrowSeed::Voxel { entity }, &OPEN), "grow_seed");
    assert_eq!(code(world, GrowSeed::Splat { index: 0 }, &OPEN), "grow_no_splats");
    let negative = GrowRules {
        height_step: Some(-1.0),
        ..OPEN
    };
    let seed = GrowSeed::Terrain {
        terrain: entity,
        cell: [0, 0],
    };
    assert_eq!(code(world, seed, &negative), "grow_rules");
    for kind in GrowKind::ALL {
        assert_eq!(GrowKind::parse(kind.name()), Some(kind));
        assert_eq!(kind.default_rules().validate(), Ok(()));
    }
}

// --- Group edits ---------------------------------------------------------------------------------

fn by(x: f32, y: f32, z: f32) -> GroupTransform {
    GroupTransform {
        translate: Vec3::new(x, y, z),
        ..GroupTransform::default()
    }
}

fn turn(axis: GrowAxis, degrees: f32) -> GroupTransform {
    GroupTransform {
        axis,
        degrees,
        ..GroupTransform::default()
    }
}

/// The authored content of an edit-layer stack, bit for bit. The stack also keeps bookkeeping that
/// never goes back: touched bounds, captured material baselines and a recompute counter. The visible
/// materials are in [`Ground::weights`].
#[derive(Debug, Clone, PartialEq)]
struct Authored {
    active: Option<u32>,
    base: Vec<u32>,
    /// Per layer: its id, then value, coverage and weight deltas per sample.
    layers: Vec<(u32, Vec<Vec<u32>>)>,
}

fn authored(stack: &TerrainEditLayers) -> Authored {
    let samples = 0..stack.base().len();
    // Adding zero makes a negative zero positive.
    let bits = |values: &[f32]| values.iter().map(|v| (v + 0.0).to_bits()).collect::<Vec<_>>();
    Authored {
        active: stack.active(),
        base: bits(stack.base()),
        layers: stack
            .layers()
            .iter()
            .map(|layer| {
                let sample = |i| {
                    let mut row = bits(&[layer.value(i), layer.coverage(i)]);
                    row.extend(bits(&layer.weight_delta(i)));
                    row
                };
                (layer.id, samples.clone().map(sample).collect())
            })
            .collect(),
    }
}

/// Everything a terrain edit may touch, comparable bit for bit.
#[derive(Debug, Clone, PartialEq)]
struct Ground {
    heights: Vec<u32>,
    weights: LayerWeightMap,
    layers: Option<Authored>,
    group: Option<GrownGroup>,
}

fn ground(world: &World, entity: Entity) -> Ground {
    let map = &world.get::<Terrain>(entity).expect("terrain").map;
    Ground {
        heights: map.heights().iter().map(|h| h.to_bits()).collect(),
        weights: world.get::<TerrainPaint>(entity).expect("paint").0.clone(),
        layers: world.get::<TerrainEditLayers>(entity).map(authored),
        group: current_group(world),
    }
}

fn height(ground: &Ground, col: u32, row: u32) -> f32 {
    f32::from_bits(ground.heights[(row * N + col) as usize])
}

/// Grows over the mesa top and makes it the current group.
fn take_mesa(world: &mut World, entity: Entity) {
    let rules = GrowRules { label: true, ..OPEN };
    let group = grow_cell(world, entity, [5, 6], &rules);
    assert_eq!(cells(&group), where_cells(on_mesa));
    set_group(world, Some(group));
}

/// Applies `edit`, then checks one undo entry that goes back and forth exactly. Returns the ground
/// after the edit.
fn terrain_round_trip(world: &mut World, entity: Entity, copy: bool, edit: &GroupTransform) -> Ground {
    let before = ground(world, entity);
    let entries = depth(world);
    assert_eq!(transform_group(world, copy, None, edit), Ok(true));
    assert_eq!(depth(world), entries + 1, "one undo step per gesture");
    let after = ground(world, entity);
    assert_ne!(before.heights, after.heights);
    assert!(undo_world(world));
    assert_eq!(ground(world, entity), before, "undo restores the exact state");
    assert!(redo_world(world));
    assert_eq!(ground(world, entity), after, "redo repeats the edit");
    after
}

#[test]
fn moving_a_mesa_takes_its_heights_and_material_along() {
    let mut app = edit_app();
    let world = app.world_mut();
    let entity = terrain(world, mesa, on_mesa);
    take_mesa(world, entity);
    let before = ground(world, entity);
    let after = terrain_round_trip(world, entity, false, &by(5.0, 0.0, 2.0));
    for row in 5..8 {
        for col in 4..7 {
            assert_eq!(height(&after, col + 5, row + 2), height(&before, col, row));
            assert_eq!(after.weights.get(1, col + 5, row + 2), 255);
            assert_eq!(
                after.weights.get(1, col, row),
                0,
                "the old place takes the ground's material"
            );
            let left = height(&after, col, row);
            assert!(
                (10.0..10.2).contains(&left),
                "the old place is level ground: {left}"
            );
        }
    }
    let group = after.group.as_ref().expect("group");
    assert_eq!(
        cells(group),
        where_cells(|col, row| col >= 5 && row >= 2 && on_mesa(col - 5, row - 2))
    );
    let untouched = where_cells(|col, row| !on_mesa(col, row) && !cells(group).contains(&(col, row)));
    for (col, row) in untouched {
        assert_eq!(height(&after, col, row), height(&before, col, row));
    }
}

#[test]
fn copying_turning_and_scaling_a_mesa() {
    let mut app = edit_app();
    let world = app.world_mut();
    let entity = terrain(world, mesa, on_mesa);
    take_mesa(world, entity);
    let before = ground(world, entity);

    let copied = terrain_round_trip(world, entity, true, &by(6.0, 1.0, 0.0));
    assert_eq!(
        height(&copied, 4, 5),
        height(&before, 4, 5),
        "a copy leaves its source"
    );
    assert_eq!(height(&copied, 10, 5), height(&before, 4, 5) + 1.0);
    assert!(undo_world(world));

    // A quarter turn about the middle sample: +X goes to -Z.
    let turned = terrain_round_trip(world, entity, false, &turn(GrowAxis::Y, 90.0));
    assert_eq!(cells(turned.group.as_ref().expect("group")), where_cells(on_mesa));
    assert_eq!(height(&turned, 5, 5), height(&before, 6, 6));
    assert_eq!(height(&turned, 4, 6), height(&before, 5, 5));
    assert!(undo_world(world));

    let double = GroupTransform {
        scale: 2.0,
        ..GroupTransform::default()
    };
    let scaled = terrain_round_trip(world, entity, false, &double);
    let group = cells(scaled.group.as_ref().expect("group"));
    assert!(
        group.len() > 20 && group.is_superset(&where_cells(on_mesa)),
        "{}",
        group.len()
    );
}

/// With an edit layer the edit lands in the active layer, and undo brings the layer back too.
#[test]
fn a_mesa_moves_inside_the_active_edit_layer() {
    let mut app = edit_app();
    let world = app.world_mut();
    let entity = terrain(world, mesa, on_mesa);
    let mut stack = TerrainEditLayers::new(&world.get::<Terrain>(entity).expect("terrain").map);
    let layer = stack.create("moves", EditLayerBlend::Add).expect("layer");
    stack.set_active(Some(layer)).expect("active");
    let base = stack.base().to_vec();
    world.entity_mut(entity).insert(stack);
    take_mesa(world, entity);
    let after = terrain_round_trip(world, entity, false, &by(5.0, 0.0, 2.0));
    let stack = world.get::<TerrainEditLayers>(entity).expect("stack");
    assert_eq!(stack.base(), base, "the base keeps its heights");
    let moved = stack
        .layer(layer)
        .expect("layer")
        .bounds()
        .expect("the layer holds the move");
    assert!(moved.col_start <= 4 && moved.col_end >= 12, "{moved:?}");
    assert!(
        (height(&after, 9, 7) - 14.17).abs() < 0.01,
        "{}",
        height(&after, 9, 7)
    );
}

#[test]
fn a_cancelled_terrain_drag_leaves_nothing() {
    let mut app = edit_app();
    let world = app.world_mut();
    let entity = terrain(world, mesa, on_mesa);
    take_mesa(world, entity);
    let before = ground(world, entity);
    let entries = depth(world);
    let mut gesture = GroupGesture::begin(world, false, None).expect("begin");
    for step in 1..5 {
        gesture
            .preview(world, &by(step as f32, 0.5, 0.0))
            .expect("preview");
        assert_ne!(ground(world, entity).heights, before.heights);
    }
    // A refused preview keeps the last good one.
    let shown = ground(world, entity);
    assert_eq!(
        gesture.preview(world, &by(500.0, 0.0, 0.0)),
        Err(GrowError::OutsideTerrain)
    );
    assert_eq!(ground(world, entity), shown);
    gesture.cancel(world);
    assert_eq!(ground(world, entity), before);
    assert_eq!(depth(world), entries);

    // A long drag ends where one step does: previews do not resample each other.
    let mut gesture = GroupGesture::begin(world, false, None).expect("begin");
    for degrees in [10.0, 25.0, 40.0] {
        gesture
            .preview(world, &turn(GrowAxis::Y, degrees))
            .expect("preview");
    }
    assert_eq!(gesture.commit(world), Ok(true));
    let dragged = ground(world, entity);
    assert!(undo_world(world));
    assert_eq!(ground(world, entity), before);
    assert_eq!(
        transform_group(world, false, None, &turn(GrowAxis::Y, 40.0)),
        Ok(true)
    );
    assert_eq!(ground(world, entity), dragged);
}

#[test]
fn an_edit_that_changes_nothing_leaves_no_undo_entry() {
    let mut app = edit_app();
    let world = app.world_mut();
    assert_eq!(
        transform_group(world, false, None, &by(1.0, 0.0, 0.0)),
        Err(GrowError::NoGroup)
    );
    let entity = terrain(world, mesa, on_mesa);
    take_mesa(world, entity);
    let entries = depth(world);
    let before = ground(world, entity);
    for edit in [
        GroupTransform::default(),
        by(0.2, 0.0, 0.0),
        turn(GrowAxis::Y, 720.0),
    ] {
        assert_eq!(transform_group(world, false, None, &edit), Ok(false), "{edit:?}");
    }
    assert_eq!(depth(world), entries);
    assert_eq!(ground(world, entity), before);
    let tilt = transform_group(world, false, None, &turn(GrowAxis::X, 30.0));
    assert_eq!(tilt.expect_err("cells turn about y").code(), "grow_transform");
}

#[test]
fn painted_scatter_moves_on_the_ground_and_undoes() {
    let mut app = edit_app();
    let world = app.world_mut();
    let slope = |col: u32, _: u32| 10.0 + col as f32 * 0.5;
    let entity = terrain(world, slope, bare);
    let ground_at = |x: f32| 10.0 + (x + 8.0) * 0.5;
    let row = (0..6u16)
        .map(|i| {
            let x = f32::from(i) - 6.0;
            painted(u64::from(i) + 1, i % 2, [x, ground_at(x), 0.0], Vec3::Y)
        })
        .collect();
    paint_ferns(world, entity, row);
    let seed = GrowSeed::Painted {
        terrain: entity,
        class: "fern".into(),
        id: 1,
    };
    let cap = GrowRules {
        max_distance: Some(2.5),
        ..OPEN
    };
    for copy in [false, true] {
        let group = grow_from(world, &seed, &cap).expect("grow");
        assert_eq!(group.member_ids(9), [1, 2, 3]);
        set_group(world, Some(group.clone()));
        let before = ferns(world, entity);
        assert_eq!(transform_group(world, copy, None, &by(8.0, 0.0, 1.0)), Ok(true));
        let after = ferns(world, entity);
        assert_eq!(after.len(), if copy { 9 } else { 6 });
        let moved = current_group(world).expect("group").member_ids(9);
        assert_eq!(moved.len(), 3);
        for fern in after.iter().filter(|f| moved.contains(&f.id)) {
            let [x, y, z] = fern.position;
            assert!(z == 1.0 && (2.0..=4.0).contains(&x), "{fern:?}");
            assert!((y - ground_at(x)).abs() < 0.01, "seated on the slope: {fern:?}");
        }
        assert!(undo_world(world));
        assert_eq!(ferns(world, entity), before);
        assert_eq!(current_group(world), Some(group));
        assert!(redo_world(world));
        assert_eq!(ferns(world, entity), after);
        assert!(undo_world(world));
    }
    assert_eq!(
        transform_group(world, false, None, &by(0.0, 1.0, 0.0))
            .expect_err("no height")
            .code(),
        "grow_transform"
    );
    assert_eq!(
        transform_group(world, false, None, &by(60.0, 0.0, 0.0)),
        Err(GrowError::OutsideTerrain)
    );
}

/// Every entity with a transform, bit for bit, in id order.
fn placements(world: &mut World) -> Vec<(u64, [u32; 10])> {
    let mut out: Vec<(u64, [u32; 10])> = world
        .query::<(Entity, &Transform)>()
        .iter(world)
        .map(|(entity, t)| {
            let mut bits = [0; 10];
            let values = t
                .translation
                .to_array()
                .into_iter()
                .chain(t.rotation.to_array())
                .chain(t.scale.to_array());
            for (slot, value) in bits.iter_mut().zip(values) {
                *slot = value.to_bits();
            }
            (entity.to_bits(), bits)
        })
        .collect();
    out.sort_unstable();
    out
}

fn place(world: &World, bits: u64) -> Transform {
    let entity = regia_editor::command::resolve_entity(world, bits).expect("live");
    *world.get::<Transform>(entity).expect("transform")
}

#[test]
fn instances_move_copy_turn_and_scale_as_one() {
    let mut app = edit_app();
    let world = app.world_mut();
    let row = row_of_instances(world, |i, _| i >= 3);
    let seed = GrowSeed::Instance { entity: row[0] };
    let rules = GrowRules { label: true, ..OPEN };
    let group = grow_from(world, &seed, &rules).expect("grow");
    assert_eq!(group.len(), 3);
    set_group(world, Some(group.clone()));
    assert_eq!(
        world.resource::<Selection>().entities().len(),
        3,
        "the group is selected"
    );
    let before = placements(world);

    // Two times the size and a quarter turn about the middle cube.
    let edit = GroupTransform {
        translate: Vec3::new(0.0, 5.0, 0.0),
        axis: GrowAxis::Y,
        degrees: 90.0,
        scale: 2.0,
    };
    let entries = depth(world);
    assert_eq!(transform_group(world, false, None, &edit), Ok(true));
    assert_eq!(depth(world), entries + 1);
    for (i, z) in [2.0, 0.0, -2.0].into_iter().enumerate() {
        let t = place(world, row[i].to_bits());
        assert!(t.translation.distance(Vec3::new(1.0, 5.0, z)) < 1e-5, "{t:?}");
        assert_eq!(t.scale, Vec3::splat(2.0));
        assert!((t.rotation * Vec3::X).distance(Vec3::NEG_Z) < 1e-5, "{t:?}");
    }
    assert!(undo_world(world));
    assert_eq!(placements(world), before, "undo restores the exact transforms");
    assert_eq!(current_group(world), Some(group.clone()));

    // A copy: three more entities, the copies are the group, the sources stay.
    assert_eq!(transform_group(world, true, None, &by(0.0, 0.0, 9.0)), Ok(true));
    assert_eq!(depth(world), entries + 1);
    assert_eq!(placements(world).len(), before.len() + 3);
    let copies = current_group(world).expect("group").member_ids(9);
    assert!(copies.iter().all(|id| !group.member_ids(9).contains(id)));
    assert!(copies.iter().all(|id| place(world, *id).translation.z == 9.0));
    assert!(undo_world(world));
    assert_eq!(placements(world), before);
    assert_eq!(current_group(world), Some(group));
    assert!(redo_world(world));
    assert_eq!(placements(world).len(), before.len() + 3);
    let again = current_group(world).expect("group").member_ids(9);
    assert!(again.iter().all(|id| place(world, *id).translation.z == 9.0));
    assert!(undo_world(world));

    // A cancelled copy takes its entities and its selection back.
    let selection = world.resource::<Selection>().entities().to_vec();
    let mut gesture = GroupGesture::begin(world, true, None).expect("begin");
    gesture.preview(world, &by(0.0, 0.0, 3.0)).expect("preview");
    assert_eq!(placements(world).len(), before.len() + 3);
    gesture.cancel(world);
    assert_eq!(placements(world), before);
    assert_eq!(world.resource::<Selection>().entities(), selection);
}

#[test]
fn voxels_move_by_whole_blocks_and_stay_on_the_lattice() {
    let mut app = edit_app();
    let world = app.world_mut();
    // An L of three blocks and a loose one.
    let corner = block(world, [0.5, 0.5, 0.5], 0);
    let arms = [[1.5, 0.5, 0.5], [0.5, 0.5, 1.5]].map(|at| block(world, at, 0).to_bits());
    let loose = block(world, [6.5, 0.5, 0.5], 0).to_bits();
    let seed = GrowSeed::Voxel { entity: corner };
    let group = grow_from(world, &seed, &OPEN).expect("grow");
    let members = group.member_ids(9);
    assert_eq!(members.len(), 3);
    assert!(arms.iter().all(|id| members.contains(id)) && !members.contains(&loose));
    set_group(world, Some(group.clone()));
    let before = placements(world);
    assert_eq!(transform_group(world, false, None, &by(0.4, 2.6, 0.0)), Ok(true));
    assert_eq!(
        place(world, corner.to_bits()).translation,
        Vec3::new(0.5, 3.5, 0.5)
    );
    assert!(undo_world(world));
    assert_eq!(placements(world), before);

    // A quarter turn keeps the blocks growable: the same three connect again.
    assert_eq!(
        transform_group(world, false, None, &turn(GrowAxis::Y, 90.0)),
        Ok(true)
    );
    assert_ne!(placements(world), before);
    let turned = grow_from(world, &seed, &OPEN).expect("grow");
    assert_eq!(turned.member_ids(9), group.member_ids(9));
    assert!(undo_world(world));
    assert_eq!(placements(world), before);

    assert_eq!(transform_group(world, true, None, &by(0.0, 1.0, 0.0)), Ok(true));
    let stacked = grow_from(world, &seed, &OPEN).expect("grow");
    assert_eq!(stacked.len(), 6, "the copy sits on the source");
    assert!(undo_world(world));
    assert_eq!(placements(world), before);
}

#[test]
fn splats_move_copy_and_undo() {
    let mut app = edit_app();
    let world = app.world_mut();
    splats(world, 10, |i, _, _, label| *label = u32::from(i >= 4));
    let rules = GrowRules {
        label: true,
        link_distance: 0.15,
        ..OPEN
    };
    let group = grow_from(world, &GrowSeed::Splat { index: 0 }, &rules).expect("grow");
    set_group(world, Some(group.clone()));
    let set = |world: &World| PointSet::clone(&world.resource::<GrowPoints>().0);
    let before = set(world);

    let edit = GroupTransform {
        scale: 2.0,
        ..turn(GrowAxis::Z, 90.0)
    };
    assert_eq!(transform_group(world, false, None, &edit), Ok(true));
    let after = set(world);
    assert_eq!(after.len(), 10);
    assert!(after.positions()[0].distance(Vec3::new(0.15, -0.3, 0.0)) < 1e-6);
    assert_eq!(after.positions()[4..], before.positions()[4..]);
    assert_eq!(after.scales()[0], before.scales()[0] * 2.0);
    assert!(after.axis(0).distance(Vec3::NEG_X) < 1e-6, "{}", after.axis(0));
    assert!(undo_world(world));
    assert_eq!(set(world), before);
    assert!(redo_world(world));
    assert_eq!(set(world), after);
    assert!(undo_world(world));

    let entries = depth(world);
    let mut gesture = GroupGesture::begin(world, true, None).expect("begin");
    gesture.preview(world, &by(0.0, 1.0, 0.0)).expect("preview");
    gesture.preview(world, &by(0.0, 2.0, 0.0)).expect("preview");
    assert_eq!(gesture.commit(world), Ok(true));
    let copied = set(world);
    assert_eq!(copied.len(), 14);
    assert_eq!(copied.sources()[10..], [0, 1, 2, 3]);
    assert_eq!(copied.positions()[11], before.positions()[1] + Vec3::Y * 2.0);
    assert_eq!(copied.label(10), Some(0));
    assert_eq!(
        current_group(world).expect("group").member_ids(9),
        [10, 11, 12, 13]
    );
    assert!(undo_world(world));
    assert_eq!(set(world), before);
    assert_eq!(current_group(world), Some(group));
    assert!(depth(world) <= entries);

    let mut gesture = GroupGesture::begin(world, true, None).expect("begin");
    gesture.preview(world, &by(0.0, 1.0, 0.0)).expect("preview");
    gesture.cancel(world);
    assert_eq!(set(world), before);
}

/// Members that were deleted make the group stale; undoing the delete brings it back.
#[test]
fn a_group_with_deleted_members_is_stale() {
    let mut app = edit_app();
    let world = app.world_mut();
    let row = row_of_instances(world, |_, _| false);
    let group = grow_from(world, &GrowSeed::Instance { entity: row[0] }, &OPEN).expect("grow");
    set_group(world, Some(group));
    world.despawn(row[3]);
    let before = placements(world);
    assert_eq!(
        transform_group(world, false, None, &by(1.0, 0.0, 0.0)),
        Err(GrowError::Stale)
    );
    assert_eq!(placements(world), before);
}

// --- Agent surface -------------------------------------------------------------------------------

#[test]
fn an_agent_grows_and_moves_a_mesa() {
    let mut app = edit_app();
    let world = app.world_mut();
    let entity = terrain(world, mesa, on_mesa);
    let before = ground(world, entity);
    // Every other rule off, so the material alone bounds it.
    let rules = json!({ "height_step": null, "normal_angle": null, "max_distance": null });
    let by_cell = json!({ "seed": { "kind": "terrain", "cell": [5, 6] }, "rules": rules, "limit": 4 });
    let out = call(world, "editor.select_grow", by_cell).expect("grow");
    assert_eq!(out["kind"], "terrain");
    assert_eq!(out["count"], 9);
    // Members read as a seed's `cell` does.
    assert_eq!(out["members"], json!([[4, 5], [5, 5], [6, 5], [4, 6]]));
    assert_eq!(out["truncated"], true);
    assert_eq!(out["terrain"], entity.to_bits());
    assert_eq!(out["bounds"]["min"][0], -4.0);
    assert_eq!(out["bounds"]["max"][2], -1.0);
    // The same sample by position.
    let by_place = json!({ "seed": { "kind": "terrain", "at": [-3.1, -1.8] }, "rules": rules });
    let same = call(world, "editor.select_grow", by_place).expect("grow");
    assert_eq!(same["count"], 9);
    assert_eq!(same["truncated"], false);

    let entries = depth(world);
    let moved = call(world, "editor.grow_transform", json!({ "translate": [5, 0, 2] })).expect("move");
    assert_eq!(moved["changed"], true);
    assert_eq!(moved["count"], 9);
    assert_eq!(moved["bounds"]["min"][0], 1.0);
    assert_eq!(depth(world), entries + 1);
    call(world, "editor.undo", json!({})).expect("undo");
    assert_eq!(ground(world, entity).heights, before.heights);
    assert_eq!(ground(world, entity).weights, before.weights);

    let idle = call(world, "editor.grow_transform", json!({ "op": "copy" })).expect("idle");
    assert_eq!(idle["changed"], false);
    let cleared = call(world, "editor.select_grow", json!({ "seed": null })).expect("clear");
    assert_eq!(cleared["count"], 0);
    assert_eq!(current_group(world), None);
}

#[test]
fn an_agent_reads_ids_it_can_seed_with() {
    let mut app = edit_app();
    let world = app.world_mut();
    let entity = terrain(world, level, bare);
    // Ids use all 64 bits, so painted members travel as text.
    let big = u64::MAX - 1;
    let ferns = vec![
        painted(7, 0, [0.0, 10.0, 0.0], Vec3::Y),
        painted(big, 0, [1.0, 10.0, 0.0], Vec3::Y),
    ];
    paint_ferns(world, entity, ferns);
    let seed = |id: Value| json!({ "seed": { "kind": "scatter", "class": "fern", "id": id } });
    let out = call(world, "editor.select_grow", seed(json!(big.to_string()))).expect("grow");
    assert_eq!(out["members"], json!(["7", big.to_string()]));
    assert_eq!(out["class"], "fern");
    assert_eq!(
        call(world, "editor.select_grow", seed(json!(7))).expect("grow")["count"],
        2
    );

    let row = row_of_instances(world, |_, _| false);
    let seed = json!({ "kind": "scatter", "entity": row[2].to_bits() });
    let out = call(
        world,
        "editor.select_grow",
        json!({ "seed": seed, "rules": { "max_distance": 1 } }),
    )
    .expect("grow");
    // The cap includes its limit, and the rules left out keep their defaults.
    assert_eq!(out["count"], 3);
    assert_eq!(world.resource::<Selection>().entities().len(), 3);
}

#[test]
fn an_agent_gets_documented_error_codes() {
    let mut app = edit_app();
    let world = app.world_mut();
    let cell = json!({ "kind": "terrain", "cell": [0, 0] });
    for (method, params, code) in [
        ("editor.grow_transform", json!({}), "grow_no_group"),
        ("editor.select_grow", json!({}), "grow_seed"),
        (
            "editor.select_grow",
            json!({ "seed": { "kind": "cloud" } }),
            "grow_seed",
        ),
        ("editor.select_grow", json!({ "seed": cell }), "grow_seed"),
        (
            "editor.select_grow",
            json!({ "seed": { "kind": "splat", "index": 0 } }),
            "grow_no_splats",
        ),
        (
            "editor.select_grow",
            json!({ "seed": { "kind": "splat", "index": 0 }, "rules": { "height": 1 } }),
            "grow_rules",
        ),
        ("editor.grow_transform", json!({ "scale": 0 }), "grow_no_group"),
    ] {
        assert_eq!(
            call(world, method, params.clone()),
            Err(code.into()),
            "{method} {params}"
        );
    }
    terrain(world, mesa, on_mesa);
    call(world, "editor.select_grow", json!({ "seed": cell })).expect("grow");
    for (params, code) in [
        (json!({ "scale": 0 }), "grow_transform"),
        (json!({ "op": "erase" }), "grow_transform"),
        (json!({ "translate": [1, 2] }), "grow_transform"),
        (
            json!({ "rotate": { "axis": "x", "degrees": 10 } }),
            "grow_transform",
        ),
        (json!({ "translate": [900, 0, 0] }), "grow_outside_terrain"),
    ] {
        assert_eq!(
            call(world, "editor.grow_transform", params.clone()),
            Err(code.into()),
            "{params}"
        );
    }
}
