// SPDX-License-Identifier: MPL-2.0
//! Geometry graph acceptance: deterministic cooked evaluation and selective invalidation.

use regia_gen::geometry_graph::{Evaluator, Graph, NodeOp, SocketType};

#[test]
fn scattered_rocks_sample_is_twelve_nodes_and_only_dirty_descendants_run() {
    let mut graph = Graph::scattered_rocks();
    assert_eq!(graph.nodes.len(), 12);
    let mut evaluator = Evaluator::default();
    let first = evaluator.evaluate(&graph).expect("sample");
    assert_eq!(first.executed.len(), 12);
    assert!(first.mesh().expect("mesh").triangles.len() > 100);
    let second = evaluator.evaluate(&graph).expect("cached sample");
    assert_eq!(first.hash, second.hash);
    assert!(std::sync::Arc::ptr_eq(&first.value, &second.value));
    assert!(second.executed.is_empty());
    assert_eq!(second.cached.len(), 12);
    graph.nodes.get_mut(&7).expect("rock scale").op = NodeOp::Transform {
        translation: [0.0, 0.0, 0.0],
        rotation: [0.0, 0.0, 0.0],
        scale: [0.35, 0.45, 0.25],
    };
    let changed = evaluator.evaluate(&graph).expect("edited sample");
    assert_eq!(changed.executed, vec![7, 8, 9, 10, 11, 12]);
    assert_ne!(changed.hash, first.hash);
    let fresh = Evaluator::default().evaluate(&graph).expect("fresh");
    assert_eq!(fresh.hash, changed.hash);
    evaluator.clear();
    let cleared = evaluator.evaluate(&graph).expect("cleared cache");
    assert_eq!(cleared.executed.len(), 12);
    assert_eq!(cleared.hash, changed.hash);
}

#[test]
fn catalog_has_required_socket_types_and_at_least_twenty_five_nodes() {
    let catalog = NodeOp::catalog();
    assert!(catalog.len() >= 25);
    for ty in [
        SocketType::Mesh,
        SocketType::Curve,
        SocketType::Points,
        SocketType::Float,
        SocketType::Vector,
        SocketType::Int,
        SocketType::Bool,
        SocketType::Field,
    ] {
        assert!(catalog.iter().any(|op| op.output_type() == ty), "{ty:?}");
    }
}

#[test]
fn asset_round_trip_migration_and_future_version_rejection() {
    let graph = Graph::scattered_rocks();
    let text = graph.to_json().expect("serialize");
    assert_eq!(Graph::from_json(&text).expect("parse"), graph);
    let mut legacy: serde_json::Value = serde_json::from_str(&text).expect("json");
    legacy["version"] = 0.into();
    assert_eq!(Graph::from_json(&legacy.to_string()).expect("migrate"), graph);
    legacy["version"] = 900.into();
    assert_eq!(
        Graph::from_json(&legacy.to_string()).expect_err("future").code(),
        "geonodes_version"
    );
}

fn run_nodes(ops: Vec<(NodeOp, Vec<(&str, u32)>)>) -> regia_gen::geometry_graph::Evaluation {
    let mut graph = Graph::default();
    for (op, inputs) in ops {
        let id = graph.add(op, [0.0; 2]).expect("add");
        for (name, from) in inputs {
            graph.connect(from, id, name).expect("connect");
        }
    }
    Evaluator::default().evaluate(&graph).expect("evaluate")
}
fn cube() -> NodeOp {
    NodeOp::Cube { size: [2.0; 3] }
}

#[test]
fn boolean_modes_preserve_closed_solids_and_expected_volumes() {
    use regia_gen::geometry_graph::BooleanOp;
    for (operation, volume) in [
        (BooleanOp::Union, 12.0),
        (BooleanOp::Difference, 4.0),
        (BooleanOp::Intersection, 4.0),
    ] {
        let result = run_nodes(vec![
            (cube(), vec![]),
            (
                NodeOp::Transform {
                    translation: [1.0, 0.0, 0.0],
                    rotation: [0.0; 3],
                    scale: [1.0; 3],
                },
                vec![("mesh", 1)],
            ),
            (NodeOp::Boolean { operation }, vec![("a", 1), ("b", 2)]),
        ]);
        let stats = regia_gen::mesh_stats(&result.mesh().expect("boolean mesh").to_cpu_mesh());
        assert!(stats.watertight, "{operation:?}: {stats:?}");
        assert!((stats.volume - volume).abs() < 0.001, "{operation:?}: {stats:?}");
    }
}

#[test]
fn scatter_uses_surface_area_and_seed_and_stays_on_the_surface() {
    use regia_gen::geometry_graph::GeometryValue;
    let make = |seed| {
        run_nodes(vec![
            (grid(), vec![]),
            (
                NodeOp::Transform {
                    translation: [4.0, 0.0, 0.0],
                    rotation: [0.0; 3],
                    scale: [2.0, 2.0, 1.0],
                },
                vec![("mesh", 1)],
            ),
            (NodeOp::Merge, vec![("a", 1), ("b", 2)]),
            (NodeOp::Scatter { count: 4096, seed }, vec![("mesh", 3)]),
        ])
    };
    let result = make(34);
    let GeometryValue::Points(points) = result.value.as_ref() else {
        panic!("points")
    };
    assert!(
        points
            .iter()
            .all(|p| p[2] == 0.0 && p[0] >= -1.0 && p[0] <= 6.0 && p[1].abs() <= 2.0)
    );
    let large = points.iter().filter(|p| p[0] >= 2.0).count();
    assert!((3100..3450).contains(&large), "4:1 area ratio: {large}");
    assert_eq!(make(34).hash, result.hash);
    assert_ne!(make(35).hash, result.hash);
}

#[test]
fn scalar_math_and_boolean_selection_drive_mesh_operators() {
    let result = run_nodes(vec![
        (grid(), vec![]),
        (NodeOp::Float { value: 3.0 }, vec![]),
        (NodeOp::Float { value: 2.0 }, vec![]),
        (NodeOp::Add, vec![("a", 2), ("b", 3)]),
        (NodeOp::Multiply, vec![("a", 4), ("b", 3)]),
        (NodeOp::Compare, vec![("a", 5), ("b", 2)]),
        (
            NodeOp::Delete { faces: vec![] },
            vec![("mesh", 1), ("selection", 6)],
        ),
    ]);
    assert_eq!(result.mesh().expect("not selected").triangles.len(), 2);
}

#[test]
fn schema_fingerprint_covers_all_operator_shapes() {
    use regia_core::schema::{serde_variant_names, serde_variant_shapes};
    let names = serde_variant_names::<NodeOp>();
    let shapes = serde_variant_shapes::<NodeOp>();
    assert_eq!(names.len(), NodeOp::catalog().len());
    assert_eq!(shapes.len(), names.len());
    assert!(shapes.iter().any(|shape| shape.contains("translation")));
    assert_eq!(regia_gen::geometry_graph::schema_fingerprint().len(), 64);
}
fn grid() -> NodeOp {
    NodeOp::Grid {
        size: [2.0; 2],
        cells: [1, 1],
    }
}

#[test]
fn primitives_have_analytic_extents_counts_and_closed_solids() {
    for op in [
        cube(),
        NodeOp::Sphere {
            radius: 1.0,
            segments: 12,
            rings: 6,
        },
        NodeOp::Cylinder {
            radius: 1.0,
            depth: 2.0,
            sides: 16,
        },
    ] {
        let result = run_nodes(vec![(op, vec![])]);
        let stats = regia_gen::mesh_stats(&result.mesh().expect("mesh").to_cpu_mesh());
        assert!(stats.watertight, "{stats:?}");
        assert!(stats.volume > 0.0);
        assert!(stats.bounds.expect("bounds").1.iter().all(|v| *v <= 2.0));
    }
    let result = run_nodes(vec![(grid(), vec![])]);
    let mesh = result.mesh().expect("grid");
    assert_eq!((mesh.positions.len(), mesh.triangles.len()), (4, 2));
    assert_eq!(mesh.positions[0], [-1.0, -1.0, 0.0]);
}

#[test]
fn every_catalog_node_evaluates_with_typed_inputs() {
    use regia_gen::geometry_graph::GeometryValue;
    for op in NodeOp::catalog() {
        let kind = op.kind();
        let mut graph = Graph::default();
        let mesh = graph.add(cube(), [0.0; 2]).expect("cube");
        let grid = graph.add(grid(), [0.0; 2]).expect("grid");
        let float = graph.add(NodeOp::Float { value: 2.0 }, [0.0; 2]).expect("float");
        let vector = graph
            .add(
                NodeOp::Vector {
                    value: [1.0, 0.0, 0.0],
                },
                [0.0; 2],
            )
            .expect("vector");
        let int = graph.add(NodeOp::Int { value: 3 }, [0.0; 2]).expect("int");
        let boolean = graph.add(NodeOp::Bool { value: true }, [0.0; 2]).expect("bool");
        let field = graph
            .add(
                NodeOp::ConstantField {
                    value: [0.0, 0.0, 0.1],
                },
                [0.0; 2],
            )
            .expect("field");
        let curve = graph
            .add(
                NodeOp::Line {
                    start: [0.0; 3],
                    end: [0.0, 0.0, 2.0],
                    segments: 2,
                },
                [0.0; 2],
            )
            .expect("line");
        let points = graph
            .add(NodeOp::Scatter { count: 3, seed: 1 }, [0.0; 2])
            .expect("scatter");
        graph.connect(grid, points, "mesh").expect("wire");
        let node = graph.add(op.clone(), [0.0; 2]).expect("node");
        for input in op.inputs() {
            let source = match input.ty {
                SocketType::Mesh => {
                    if matches!(op, NodeOp::Extrude { .. } | NodeOp::Inset { .. }) {
                        grid
                    } else {
                        mesh
                    }
                }
                SocketType::Float => float,
                SocketType::Vector => vector,
                SocketType::Int => int,
                SocketType::Bool => boolean,
                SocketType::Field => field,
                SocketType::Curve => curve,
                SocketType::Points => points,
            };
            graph.connect(source, node, input.name).expect("typed wire");
        }
        let result = Evaluator::default()
            .evaluate(&graph)
            .unwrap_or_else(|e| panic!("{kind}: {e}"));
        assert_eq!(result.value.socket_type(), op.output_type(), "{kind}");
        if let GeometryValue::Mesh(g) = result.value.as_ref() {
            g.mesh.validate().expect("valid mesh");
        }
        let fresh = Evaluator::default().evaluate(&graph).expect("repeat");
        assert_eq!(result.hash, fresh.hash, "{kind}");
    }
}

#[test]
fn topology_operations_and_fields_preserve_expected_geometry() {
    let inset = run_nodes(vec![
        (grid(), vec![]),
        (
            NodeOp::Inset {
                faces: vec![0],
                fraction: 0.2,
            },
            vec![("mesh", 1)],
        ),
    ]);
    assert_eq!(inset.mesh().expect("inset").triangles.len(), 8);
    let divided = run_nodes(vec![
        (grid(), vec![]),
        (NodeOp::Subdivide { levels: 2 }, vec![("mesh", 1)]),
    ]);
    assert_eq!(divided.mesh().expect("subdivide").triangles.len(), 32);
    let empty = run_nodes(vec![
        (grid(), vec![]),
        (NodeOp::Delete { faces: vec![] }, vec![("mesh", 1)]),
    ]);
    assert!(empty.mesh().expect("empty").triangles.is_empty());
    let attributes = run_nodes(vec![
        (grid(), vec![]),
        (
            NodeOp::ConstantField {
                value: [0.0, 0.0, 2.0],
            },
            vec![],
        ),
        (
            NodeOp::AttributeSet { name: "lift".into() },
            vec![("mesh", 1), ("field", 2)],
        ),
        (NodeOp::AttributeGet { name: "lift".into() }, vec![]),
        (
            NodeOp::SetPosition { offset: true },
            vec![("mesh", 3), ("field", 4)],
        ),
    ]);
    assert!(
        attributes
            .mesh()
            .expect("field")
            .positions
            .iter()
            .all(|p| p[2] == 2.0)
    );
}

#[test]
fn invalid_connections_cycles_limits_and_nonfinite_values_are_transactional() {
    let mut graph = Graph::scattered_rocks();
    let before = graph.clone();
    assert_eq!(
        graph.connect(3, 12, "mesh").expect_err("type").code(),
        "geonodes_connection"
    );
    assert_eq!(graph, before);
    assert_eq!(
        graph.connect(12, 2, "mesh").expect_err("cycle").code(),
        "geonodes_cycle"
    );
    assert_eq!(graph, before);
    assert!(graph.add(NodeOp::Float { value: f32::NAN }, [0.0; 2]).is_err());
    assert_eq!(graph, before);
    let mut eval = Evaluator::default();
    let good = eval.evaluate(&graph).expect("good");
    graph.nodes.get_mut(&5).expect("scatter").op = NodeOp::Scatter {
        count: u32::MAX,
        seed: 0,
    };
    assert_eq!(eval.evaluate(&graph).expect_err("limit").code(), "geonodes_limit");
    let recovered = eval.evaluate(&before).expect("retained cache");
    assert!(recovered.executed.is_empty());
    assert_eq!(good.hash, recovered.hash);
}

#[test]
fn layout_edits_do_not_invalidate_and_disconnected_nodes_do_not_execute() {
    let mut graph = Graph::scattered_rocks();
    let mut evaluator = Evaluator::default();
    let first = evaluator.evaluate(&graph).expect("first");
    graph.nodes.get_mut(&1).expect("grid").position = [123.0, -432.0];
    let unreachable = graph
        .add(NodeOp::Cube { size: [1.0; 3] }, [0.0; 2])
        .expect("extra");
    graph.output = 12;
    let second = evaluator.evaluate(&graph).expect("second");
    assert_eq!(first.hash, second.hash);
    assert!(second.executed.is_empty());
    assert!(!second.cached.contains(&unreachable));
}

#[test]
fn malformed_documents_and_expansions_return_errors() {
    use regia_gen::geometry_graph::{MAX_ASSET_BYTES, MAX_NODES};
    assert_eq!(
        Graph::from_json(&" ".repeat(MAX_ASSET_BYTES + 1))
            .expect_err("bytes")
            .code(),
        "geonodes_limit"
    );
    let mut graph = Graph::default();
    for _ in 0..MAX_NODES {
        graph
            .add(NodeOp::Int { value: 1 }, [0.0; 2])
            .expect("bounded node");
    }
    assert_eq!(
        graph
            .add(NodeOp::Int { value: 1 }, [0.0; 2])
            .expect_err("node limit")
            .code(),
        "geonodes_limit"
    );
    for op in [
        NodeOp::Grid {
            size: [1.0; 2],
            cells: [u32::MAX; 2],
        },
        NodeOp::Line {
            start: [0.0; 3],
            end: [1.0; 3],
            segments: u32::MAX,
        },
    ] {
        let mut graph = Graph::default();
        graph.add(op, [0.0; 2]).expect("authoring literal");
        assert_eq!(
            Evaluator::default()
                .evaluate(&graph)
                .expect_err("expansion limit")
                .code(),
            "geonodes_limit"
        );
    }
    let mut graph = Graph::default();
    graph
        .add(NodeOp::Float { value: f32::MAX }, [0.0; 2])
        .expect("finite");
    graph.add(NodeOp::Add, [0.0; 2]).expect("add");
    graph.connect(1, 2, "a").expect("wire");
    graph.connect(1, 2, "b").expect("wire");
    assert_eq!(
        Evaluator::default()
            .evaluate(&graph)
            .expect_err("overflow")
            .code(),
        "geonodes_invalid"
    );
    let mut raw = serde_json::to_value(Graph::scattered_rocks()).expect("graph");
    raw["nodes"]["1"]["op"]["unknown"] = 1.into();
    assert_eq!(
        Graph::from_json(&raw.to_string())
            .expect_err("unknown field")
            .code(),
        "geonodes_invalid"
    );
}

#[test]
fn negative_scale_and_mirror_keep_outward_winding() {
    for op in [
        NodeOp::Transform {
            translation: [0.0; 3],
            rotation: [0.0; 3],
            scale: [-1.0, 1.0, 1.0],
        },
        NodeOp::Mirror {
            axis: 0,
            offset: 2.0,
            keep_original: false,
        },
    ] {
        let result = run_nodes(vec![(cube(), vec![]), (op, vec![("mesh", 1)])]);
        let stats = regia_gen::mesh_stats(&result.mesh().expect("mesh").to_cpu_mesh());
        assert!(
            stats.watertight && (stats.volume - 8.0).abs() < 0.001,
            "{stats:?}"
        );
    }
}

#[test]
fn field_hashes_preserve_exact_float_bits() {
    use regia_gen::geometry_graph::{Field, GeometryValue};
    let a = GeometryValue::Field(Field::Constant([0.0; 3]));
    let b = GeometryValue::Field(Field::Constant([-0.0, 0.0, 0.0]));
    assert_ne!(a.hash(), b.hash());
    let a = GeometryValue::Field(Field::Constant([f32::from_bits(0x7fc0_0001), 0.0, 0.0]));
    let b = GeometryValue::Field(Field::Constant([f32::from_bits(0x7fc0_0002), 0.0, 0.0]));
    assert_ne!(a.hash(), b.hash());
}

#[test]
fn cooked_asset_payload_evaluates_without_editor_or_pipeline() {
    let graph = Graph::scattered_rocks();
    graph.validate().expect("complete graph");
    let payload = graph.to_json().expect("portable payload");
    let header = regia_asset::CookedHeader {
        format_version: regia_asset::COOKED_FORMAT_VERSION,
        type_tag: regia_core::id::TypePathHash::of(regia_asset::opaque_blob::OPAQUE_BLOB_TYPE_PATH),
        asset_id: regia_asset::AssetId::NIL,
        importer_version: 1,
        dependencies: vec![],
        payload_len: payload.len() as u64,
    };
    let cooked = regia_asset::encode_cooked_file(&header, payload.as_bytes()).expect("cooked wrapper");
    let (_, bytes) = regia_asset::decode_cooked_file(&cooked).expect("runtime wrapper");
    let runtime = Graph::from_json(std::str::from_utf8(bytes).expect("JSON")).expect("runtime graph");
    assert_eq!(
        Evaluator::default().evaluate(&graph).expect("authoring").hash,
        Evaluator::default().evaluate(&runtime).expect("game").hash
    );
}
