// SPDX-License-Identifier: MPL-2.0
//! Acceptance tests for WFC global constraints (path, border, count).

use regia_procgen::wfc::{
    AdjacencyRule, Boundary, CellConstraints, Direction, GridSize, TileDef, TileId, TiledModel, WfcModel,
    WfcOptions, solve,
};
use regia_procgen::wfc_constraints::{
    BorderConstraint, BorderSides, CountConstraint, GlobalConstraints, PathConstraint, TileTagMap,
    WfcConstraintError, solve_constrained, solve_constrained_with_stats, tiles_and_exits_for_sockets,
    verify_global_constraints, verify_path_constraint,
};
use regia_procgen::wfc_tileset::{WfcSockets, WfcTileRecord, WfcTileSetFile};

/// Grass (0), floor/path (1), wall (2). All tiles may touch any tile so local adjacency never
/// hides constraint failures.
fn open_room_model() -> TiledModel {
    TiledModel::new(
        vec![
            TileDef::with_weight("grass", 5.0),
            TileDef::with_weight("path", 1.5),
            TileDef::with_weight("wall", 2.0),
        ],
        Vec::new(),
    )
    .expect("open room model")
}

/// Socket tileset with grass, straight roads, corners, T-junctions and crossroads.
fn road_network_tileset() -> WfcTileSetFile {
    let rec = |name: &str, weight: f64, e: &str, s: &str, w: &str, n: &str| WfcTileRecord {
        name: name.to_string(),
        weight,
        sockets: WfcSockets::horizontal(e, s, w, n),
    };
    WfcTileSetFile::new(
        2,
        vec![
            rec("grass", 5.0, "0", "0", "0", "0"),
            rec("road_ew", 2.0, "1", "0", "1", "0"),
            rec("road_ns", 2.0, "0", "1", "0", "1"),
            rec("turn_es", 1.5, "1", "1", "0", "0"),
            rec("turn_sw", 1.5, "0", "1", "1", "0"),
            rec("turn_wn", 1.5, "0", "0", "1", "1"),
            rec("turn_ne", 1.5, "1", "0", "0", "1"),
            rec("tee_esw", 1.0, "1", "1", "1", "0"),
            rec("tee_swn", 1.0, "0", "1", "1", "1"),
            rec("tee_wne", 1.0, "1", "0", "1", "1"),
            rec("tee_nes", 1.0, "1", "1", "0", "1"),
            rec("cross", 0.8, "1", "1", "1", "1"),
            rec("cap_e", 0.6, "1", "0", "0", "0"),
            rec("cap_s", 0.6, "0", "1", "0", "0"),
            rec("cap_w", 0.6, "0", "0", "1", "0"),
            rec("cap_n", 0.6, "0", "0", "0", "1"),
        ],
    )
}

#[test]
fn path_connects_endpoints_over_100_seeds() {
    let model = WfcModel::Tiled(open_room_model());
    let size = GridSize::new_2d(8, 8);
    let mut tags = TileTagMap::new();
    tags.insert("walkable", 1);
    let path = PathConstraint::between(tags.resolve_tags(&["walkable"]), vec![[0, 0, 0], [7, 7, 0]]);
    let global = GlobalConstraints::new().with_path(path.clone());
    let opts = WfcOptions::default();

    for seed in 0..100u64 {
        let grid = solve_constrained(&model, size, &CellConstraints::new(), &global, seed, &opts)
            .unwrap_or_else(|e| panic!("seed {seed} failed: {e}"));
        assert!(grid.validate(&model, Boundary::Fixed), "seed {seed} adjacency");
        assert!(
            verify_path_constraint(&grid, Boundary::Fixed, &path),
            "seed {seed} failed to connect endpoints through path tiles"
        );
    }
}

#[test]
fn edged_socket_path_connects_endpoints_over_100_seeds() {
    let tileset = road_network_tileset();
    let compiled = tileset.compile().expect("compile road network");
    let model = WfcModel::Tiled(compiled.into_model());
    let (road_tiles, exits) = tiles_and_exits_for_sockets(&tileset, &["1"]);
    let size = GridSize::new_2d(8, 8);
    let path = PathConstraint::between(road_tiles, vec![[1, 1, 0], [6, 6, 0]]).with_exits(exits);
    let global = GlobalConstraints::new().with_path(path.clone());
    let opts = WfcOptions::default();

    for seed in 0..100u64 {
        let grid = solve_constrained(&model, size, &CellConstraints::new(), &global, seed, &opts)
            .unwrap_or_else(|e| panic!("seed {seed} failed: {e}"));
        assert!(grid.validate(&model, Boundary::Fixed), "seed {seed} adjacency");
        assert!(
            verify_path_constraint(&grid, Boundary::Fixed, &path),
            "seed {seed} failed to connect endpoints along matching road sockets"
        );
    }
}

#[test]
fn border_restricts_every_boundary_cell_over_100_seeds() {
    let model = WfcModel::Tiled(open_room_model());
    let size = GridSize::new_2d(9, 7);
    let mut tags = TileTagMap::new();
    tags.insert("edge", 2);
    let border = BorderConstraint::allow(tags.resolve_tags(&["edge"]));
    let global = GlobalConstraints::new().with_border(border);
    let opts = WfcOptions::default();

    for seed in 0..100u64 {
        let grid = solve_constrained(&model, size, &CellConstraints::new(), &global, seed, &opts)
            .unwrap_or_else(|e| panic!("seed {seed} failed: {e}"));
        assert!(grid.validate(&model, Boundary::Fixed), "seed {seed} adjacency");
        for x in 0..size.width {
            assert_eq!(grid.get_2d(x, 0), Some(2), "seed {seed} north border x={x}");
            assert_eq!(
                grid.get_2d(x, size.height - 1),
                Some(2),
                "seed {seed} south border x={x}"
            );
        }
        for y in 0..size.height {
            assert_eq!(grid.get_2d(0, y), Some(2), "seed {seed} west border y={y}");
            assert_eq!(
                grid.get_2d(size.width - 1, y),
                Some(2),
                "seed {seed} east border y={y}"
            );
        }
    }
}

#[test]
fn border_sides_ban_and_invert_area_work_in_2d_and_3d() {
    let model = WfcModel::Tiled(open_room_model());
    let size = GridSize::new_3d(4, 4, 3);
    let floor_bottom = BorderConstraint::allow(vec![2]).with_sides(BorderSides::Z_MIN);
    let no_wall_interior = BorderConstraint::ban(vec![2])
        .with_sides(BorderSides::ALL_3D)
        .with_invert_area(true);
    let global = GlobalConstraints::new()
        .with_border(floor_bottom)
        .with_border(no_wall_interior);
    let grid = solve_constrained(
        &model,
        size,
        &CellConstraints::new(),
        &global,
        17,
        &WfcOptions::default(),
    )
    .expect("3D border solve");
    assert!(verify_global_constraints(&grid, Boundary::Fixed, &global));
    for y in 0..size.height {
        for x in 0..size.width {
            assert_eq!(grid.get(x, y, 0), Some(2), "z=0 must be wall");
        }
    }
    for y in 1..size.height - 1 {
        for x in 1..size.width - 1 {
            assert_ne!(grid.get(x, y, 1), Some(2), "interior must ban wall");
        }
    }
}

#[test]
fn count_keeps_tile_counts_within_min_max_over_100_seeds() {
    let model = WfcModel::Tiled(open_room_model());
    let size = GridSize::new_2d(8, 8);
    let count = CountConstraint::range(vec![1], 10, 18);
    let global = GlobalConstraints::new().with_count(count);
    let opts = WfcOptions::default();

    for seed in 0..100u64 {
        let grid = solve_constrained(&model, size, &CellConstraints::new(), &global, seed, &opts)
            .unwrap_or_else(|e| panic!("seed {seed} failed: {e}"));
        assert!(grid.validate(&model, Boundary::Fixed), "seed {seed} adjacency");
        let n = grid.tiles().iter().filter(|&&t| t == 1).count();
        assert!((10..=18).contains(&n), "seed {seed}: count {n} outside [10, 18]");
    }
}

#[test]
fn combined_path_border_and_count_constraints_hold_together() {
    let model = WfcModel::Tiled(open_room_model());
    let size = GridSize::new_2d(8, 8);
    let global = GlobalConstraints::new()
        .with_border(BorderConstraint::allow(vec![2]))
        .with_path(PathConstraint::between(vec![1], vec![[1, 1, 0], [6, 6, 0]]))
        .with_count(CountConstraint::range(vec![1], 11, 20));
    let opts = WfcOptions::default();

    for seed in 0..30u64 {
        let grid = solve_constrained(&model, size, &CellConstraints::new(), &global, seed, &opts)
            .unwrap_or_else(|e| panic!("seed {seed} failed: {e}"));
        assert!(grid.validate(&model, Boundary::Fixed), "seed {seed} adjacency");
        assert!(
            verify_global_constraints(&grid, Boundary::Fixed, &global),
            "seed {seed} violated combined constraints"
        );
    }
}

#[test]
fn unsatisfiable_requests_return_error_within_bounded_attempts() {
    let model = WfcModel::Tiled(open_room_model());
    let size = GridSize::new_2d(5, 5);
    let opts = WfcOptions::default().with_max_backtracks(200);

    // 1. Count min exceeds total cells (25).
    let impossible_count = GlobalConstraints::new()
        .with_count(CountConstraint::at_least(vec![1], 30))
        .with_max_restarts(4);
    let err =
        solve_constrained_with_stats(&model, size, &CellConstraints::new(), &impossible_count, 0, &opts)
            .expect_err("min > cells must fail");
    assert!(
        matches!(err, WfcConstraintError::Unsatisfiable(_)),
        "expected Unsatisfiable, got {err:?}"
    );

    // 2. Endpoints separated by a complete forced wall barrier across column x = 2.
    let mut pins = CellConstraints::new();
    for y in 0..size.height {
        pins.force_one([2, y, 0], 2);
    }
    let blocked_path = GlobalConstraints::new()
        .with_path(PathConstraint::between(vec![1], vec![[0, 2, 0], [4, 2, 0]]))
        .with_max_restarts(4);
    let err = solve_constrained_with_stats(&model, size, &pins, &blocked_path, 0, &opts)
        .expect_err("blocked path must fail");
    assert!(
        matches!(err, WfcConstraintError::Unsatisfiable(_)),
        "expected Unsatisfiable for blocked path, got {err:?}"
    );

    // 3. Border allows only wall (2), while a corner pin forces grass (0).
    let mut corner_pin = CellConstraints::new();
    corner_pin.force_one([0, 0, 0], 0);
    let conflicting_border = GlobalConstraints::new()
        .with_border(BorderConstraint::allow(vec![2]))
        .with_max_restarts(4);
    let err = solve_constrained_with_stats(&model, size, &corner_pin, &conflicting_border, 0, &opts)
        .expect_err("border vs pin conflict must fail");
    assert!(
        matches!(err, WfcConstraintError::Unsatisfiable(_)),
        "expected Unsatisfiable for conflicting border, got {err:?}"
    );

    // 4. Hard adjacency + count contradiction that cannot be proved trivially before search.
    // Two tiles: 0 (white) cannot sit next to 0; 1 (black) can sit next to anything.
    // On a 5x5 grid, max independent set of 0s is 13, so asking for min=14 is unsatisfiable.
    let checker_model = WfcModel::Tiled(
        TiledModel::new(
            vec![TileDef::new("zero"), TileDef::new("one")],
            vec![
                AdjacencyRule::new(0, Direction::East, vec![1]),
                AdjacencyRule::new(0, Direction::West, vec![1]),
                AdjacencyRule::new(0, Direction::South, vec![1]),
                AdjacencyRule::new(0, Direction::North, vec![1]),
            ],
        )
        .expect("checker model"),
    );
    let impossible_indep = GlobalConstraints::new()
        .with_count(CountConstraint::at_least(vec![0], 14))
        .with_max_restarts(3)
        .with_block_repair_attempts(0);
    let err = solve_constrained_with_stats(
        &checker_model,
        size,
        &CellConstraints::new(),
        &impossible_indep,
        1,
        &WfcOptions::default().with_max_backtracks(150),
    )
    .expect_err("14 non-adjacent tiles in 5x5 must fail");
    assert!(
        matches!(
            err,
            WfcConstraintError::Unsatisfiable(_) | WfcConstraintError::GaveUp { .. }
        ),
        "expected Unsatisfiable or GaveUp, got {err:?}"
    );
}

#[test]
fn same_seed_and_request_give_the_same_map() {
    let model = WfcModel::Tiled(open_room_model());
    let size = GridSize::new_2d(8, 8);
    let global = GlobalConstraints::new()
        .with_border(BorderConstraint::allow(vec![2]))
        .with_path(PathConstraint::between(vec![1], vec![[1, 1, 0], [6, 6, 0]]))
        .with_count(CountConstraint::range(vec![1], 11, 20));
    let opts = WfcOptions::default();

    let (first, stats_first) =
        solve_constrained_with_stats(&model, size, &CellConstraints::new(), &global, 42, &opts)
            .expect("first solve");
    let (second, stats_second) =
        solve_constrained_with_stats(&model, size, &CellConstraints::new(), &global, 42, &opts)
            .expect("second solve");
    assert_eq!(first, second);
    assert_eq!(stats_first, stats_second);

    // Empty global constraints stay bit-identical to unconstrained `solve`.
    let unconstrained = solve(&model, size, &CellConstraints::new(), 42, &opts).expect("unconstrained");
    let empty_global = solve_constrained(
        &model,
        size,
        &CellConstraints::new(),
        &GlobalConstraints::new(),
        42,
        &opts,
    )
    .expect("empty global");
    assert_eq!(unconstrained, empty_global);
}

#[test]
fn count_exact_and_zero_bounds_work() {
    let model = WfcModel::Tiled(open_room_model());
    let size = GridSize::new_2d(6, 6);
    let global = GlobalConstraints::new()
        .with_count(CountConstraint::exact(vec![1], 8))
        .with_count(CountConstraint::at_most(vec![2], 0));
    for seed in 0..25u64 {
        let grid = solve_constrained(
            &model,
            size,
            &CellConstraints::new(),
            &global,
            seed,
            &WfcOptions::default(),
        )
        .unwrap_or_else(|e| panic!("seed {seed}: {e}"));
        let ones = grid.tiles().iter().filter(|&&t| t == 1).count();
        let twos = grid.tiles().iter().filter(|&&t| t == 2).count();
        assert_eq!(ones, 8, "seed {seed}");
        assert_eq!(twos, 0, "seed {seed}");
    }
}

#[test]
fn tag_group_count_sums_multiple_tile_ids() {
    let tileset = road_network_tileset();
    let compiled = tileset.compile().expect("compile");
    let model = WfcModel::Tiled(compiled.into_model());
    let (road_tiles, _) = tiles_and_exits_for_sockets(&tileset, &["1"]);
    let size = GridSize::new_2d(8, 8);
    let global = GlobalConstraints::new().with_count(CountConstraint::range(road_tiles.clone(), 8, 24));
    for seed in 0..30u64 {
        let grid = solve_constrained(
            &model,
            size,
            &CellConstraints::new(),
            &global,
            seed,
            &WfcOptions::default(),
        )
        .unwrap_or_else(|e| panic!("seed {seed}: {e}"));
        let roads = grid.tiles().iter().filter(|t| road_tiles.contains(t)).count();
        assert!(
            (8..=24).contains(&roads),
            "seed {seed}: road count {roads} outside [8, 24]"
        );
    }
}

#[test]
fn path_connected_region_without_endpoints_forms_single_component() {
    let model = WfcModel::Tiled(open_room_model());
    let size = GridSize::new_2d(7, 7);
    let path = PathConstraint::connected_region(vec![1]);
    let global = GlobalConstraints::new()
        .with_path(path.clone())
        .with_count(CountConstraint::range(vec![1], 6, 14));
    for seed in 0..30u64 {
        let grid = solve_constrained(
            &model,
            size,
            &CellConstraints::new(),
            &global,
            seed,
            &WfcOptions::default(),
        )
        .unwrap_or_else(|e| panic!("seed {seed}: {e}"));
        assert!(
            verify_path_constraint(&grid, Boundary::Fixed, &path),
            "seed {seed} path tiles are disconnected"
        );
    }
}

#[test]
fn wfc_tileset_generate_constrained_supports_socket_path_border_and_count() {
    use regia_procgen::wfc_tileset::{WfcGenerateRequest, generate_constrained};

    let tileset = road_network_tileset();
    let (road_tiles, exits) = tiles_and_exits_for_sockets(&tileset, &["1"]);
    let grass_id = 0usize;
    let size = GridSize::new_2d(8, 8);
    let path = PathConstraint::between(road_tiles.clone(), vec![[1, 1, 0], [6, 6, 0]]).with_exits(exits);
    let global = GlobalConstraints::new()
        .with_border(BorderConstraint::allow(vec![grass_id]))
        .with_path(path.clone())
        .with_count(CountConstraint::range(road_tiles, 11, 28));
    let req = WfcGenerateRequest {
        tileset: &tileset,
        size,
        seed: 7,
        fixed: &[],
        periodic: false,
        max_backtracks: 10_000,
        occupancy: None,
    };
    let (res, stats) = generate_constrained(&req, &global).expect("generate_constrained");
    assert!(res.stats.rules_ok);
    assert!(stats.attempts >= 1);
    assert!(verify_global_constraints(&res.grid, Boundary::Fixed, &global));
    assert!(verify_path_constraint(&res.grid, Boundary::Fixed, &path));

    // Same seed gives identical tiles.
    let (again, _) = generate_constrained(&req, &global).expect("repeat");
    assert_eq!(res.grid, again.grid);
}

#[test]
fn wfc_solve_node_honors_path_border_and_count_constraints() {
    use regia_procgen::{
        AttrColumn, CancelToken, Edge, Evaluator, NodeEntry, ProcGraph, ProcNodeRegistry, RunInputs,
        SettingValue, StaticSnapshot,
    };

    let set = |e: NodeEntry, k: &str, v: &str| e.with(k, SettingValue::parse(v).expect("parse setting"));
    let tiles_ron = "[\
        (name: \"grass\", weight: 5.0, sockets: (\"0\", \"0\", \"0\", \"0\"), tags: [\"edge\"]), \
        (name: \"road_ew\", weight: 2.0, sockets: (\"1\", \"0\", \"1\", \"0\")), \
        (name: \"road_ns\", weight: 2.0, sockets: (\"0\", \"1\", \"0\", \"1\")), \
        (name: \"turn_es\", weight: 1.5, sockets: (\"1\", \"1\", \"0\", \"0\")), \
        (name: \"turn_sw\", weight: 1.5, sockets: (\"0\", \"1\", \"1\", \"0\")), \
        (name: \"turn_wn\", weight: 1.5, sockets: (\"0\", \"0\", \"1\", \"1\")), \
        (name: \"turn_ne\", weight: 1.5, sockets: (\"1\", \"0\", \"0\", \"1\")), \
        (name: \"cross\", weight: 1.0, sockets: (\"1\", \"1\", \"1\", \"1\")), \
        (name: \"cap_e\", weight: 0.6, sockets: (\"1\", \"0\", \"0\", \"0\")), \
        (name: \"cap_s\", weight: 0.6, sockets: (\"0\", \"1\", \"0\", \"0\")), \
        (name: \"cap_w\", weight: 0.6, sockets: (\"0\", \"0\", \"1\", \"0\")), \
        (name: \"cap_n\", weight: 0.6, sockets: (\"0\", \"0\", \"0\", \"1\"))\
    ]";
    let mut solve = NodeEntry::new("wfc.solve");
    for (k, v) in [
        ("tiles", tiles_ron),
        ("size", "(7.0, 7.0, 1.0)"),
        ("seed", "11"),
        ("border_constraints", "[(tags: [\"edge\"])]"),
        (
            "path_constraints",
            "[(sockets: [\"1\"], endpoints: [(1, 1), (5, 5)])]",
        ),
        ("count_constraints", "[(sockets: [\"1\"], min: 9, max: 24)]"),
    ] {
        solve = set(solve, k, v);
    }
    let graph = ProcGraph {
        nodes: [
            (1, solve),
            (2, set(NodeEntry::new("out.points"), "name", "\"cells\"")),
        ]
        .into(),
        edges: vec![Edge::new(1, "out", 2, "in")],
        ..ProcGraph::default()
    };
    let compiled = graph
        .compile(&ProcNodeRegistry::with_builtins())
        .expect("compile");
    let snap = std::sync::Arc::new(StaticSnapshot::default());
    let run = Evaluator::new()
        .run(&compiled, &RunInputs::new(snap, 1), &CancelToken::new())
        .expect("run constrained wfc.solve node");
    let tile_names = match run.output.points.get("cells").and_then(|p| p.attrs.get("tile")) {
        Some(AttrColumn::Name(v)) => v.to_vec(),
        other => panic!("unexpected tile column: {other:?}"),
    };
    assert_eq!(tile_names.len(), 49);
    // Border cells must be grass.
    for x in 0..7 {
        assert_eq!(tile_names[x], "grass", "north x={x}");
        assert_eq!(tile_names[6 * 7 + x], "grass", "south x={x}");
    }
    for y in 0..7 {
        assert_eq!(tile_names[y * 7], "grass", "west y={y}");
        assert_eq!(tile_names[y * 7 + 6], "grass", "east y={y}");
    }
    // Road count inside [9, 24].
    let road_count = tile_names.iter().filter(|n| n.as_str() != "grass").count();
    assert!(
        (9..=24).contains(&road_count),
        "road_count {road_count} outside [9, 24]"
    );
    // Endpoints (1,1) and (5,5) must be road tiles.
    assert_ne!(tile_names[1 + 7], "grass");
    assert_ne!(tile_names[5 + 5 * 7], "grass");
}

#[test]
fn eager_count_constraint_succeeds_over_50_seeds() {
    let model = WfcModel::Tiled(open_room_model());
    let size = GridSize::new_2d(7, 7);
    let global = GlobalConstraints::new().with_count(CountConstraint::range(vec![1], 8, 16).with_eager(true));
    for seed in 0..50u64 {
        let grid = solve_constrained(
            &model,
            size,
            &CellConstraints::new(),
            &global,
            seed,
            &WfcOptions::default(),
        )
        .unwrap_or_else(|e| panic!("seed {seed}: {e}"));
        let n = grid.tiles().iter().filter(|&&t| t == 1).count();
        assert!((8..=16).contains(&n), "seed {seed}: count {n}");
    }
}

#[test]
fn three_d_path_and_border_connect_opposite_corners() {
    let model = WfcModel::Tiled(open_room_model());
    let size = GridSize::new_3d(4, 4, 3);
    let path = PathConstraint::between(vec![1], vec![[0, 0, 0], [3, 3, 2]]);
    let global = GlobalConstraints::new()
        .with_path(path.clone())
        .with_count(CountConstraint::range(vec![1], 9, 20));
    for seed in 0..20u64 {
        let grid = solve_constrained(
            &model,
            size,
            &CellConstraints::new(),
            &global,
            seed,
            &WfcOptions::default(),
        )
        .unwrap_or_else(|e| panic!("seed {seed}: {e}"));
        assert!(verify_global_constraints(&grid, Boundary::Fixed, &global));
        assert!(verify_path_constraint(&grid, Boundary::Fixed, &path));
    }
}

#[test]
fn periodic_boundary_with_path_and_count_succeeds() {
    let model = WfcModel::Tiled(open_room_model());
    let size = GridSize::new_2d(6, 6);
    let path = PathConstraint::between(vec![1], vec![[0, 0, 0], [5, 0, 0]]);
    let global = GlobalConstraints::new()
        .with_path(path.clone())
        .with_count(CountConstraint::range(vec![1], 2, 12));
    let opts = WfcOptions::periodic();
    for seed in 0..20u64 {
        let grid = solve_constrained(&model, size, &CellConstraints::new(), &global, seed, &opts)
            .unwrap_or_else(|e| panic!("seed {seed}: {e}"));
        assert!(verify_global_constraints(&grid, Boundary::Periodic, &global));
        assert!(verify_path_constraint(&grid, Boundary::Periodic, &path));
    }
}

#[test]
fn unused_tile_id_helper_compiles() {
    let _: TileId = 0;
}
