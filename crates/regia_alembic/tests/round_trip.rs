// SPDX-License-Identifier: MPL-2.0
//! Written archives read back with equal values at every sample.
#![allow(clippy::unwrap_used)]

mod common;

use std::io::Cursor;

use common::{FRAMES, curves, mesh, open, points, scene, write, xform};
use regia_alembic::{
    ArchiveReader, ArchiveWriter, CurveBasis, CurvePeriodicity, CurveType, CurvesSample, Error, GeomParam,
    GeomScope, ObjectId, ObjectKind, PointsSample, PolyMeshSample, TimeSampling, TimeSamplingId, XformOp,
    XformSample,
};

#[test]
fn a_hierarchy_with_animated_objects_reads_back_equal() {
    let mut archive = open(scene());
    let paths: Vec<(String, ObjectKind)> = archive
        .objects()
        .map(|(id, object)| (archive.path(id), object.kind()))
        .collect();
    assert_eq!(
        paths,
        [
            ("/".to_owned(), ObjectKind::Group),
            ("/rig".to_owned(), ObjectKind::Xform),
            ("/dust".to_owned(), ObjectKind::Points),
            ("/rig/skin".to_owned(), ObjectKind::PolyMesh),
            ("/rig/head".to_owned(), ObjectKind::Xform),
            ("/rig/head/hair".to_owned(), ObjectKind::Curves),
        ]
    );

    let find = |path: &str| archive.find(path).unwrap();
    let (rig, skin, head, hair, dust) = (
        find("/rig"),
        find("/rig/skin"),
        find("/rig/head"),
        find("/rig/head/hair"),
        find("/dust"),
    );
    assert_eq!(archive.find("/rig/tail"), None);
    for id in [rig, skin, hair, dust] {
        let object = archive.object(id).unwrap();
        assert_eq!(object.sample_count(), FRAMES);
        let time = archive.time_sampling(object.time_sampling()).unwrap();
        assert_eq!(time.time(3), Some(0.5 + 3.0 / 24.0));
    }
    assert_eq!(archive.object(head).unwrap().sample_count(), 1);
    assert_eq!(archive.read_xform(head, 0).unwrap(), xform(3));
    for frame in 0..FRAMES {
        assert_eq!(archive.read_xform(rig, frame).unwrap(), xform(frame));
        assert_eq!(archive.read_poly_mesh(skin, frame).unwrap(), mesh(frame));
        assert_eq!(archive.read_curves(hair, frame).unwrap(), curves(frame));
        assert_eq!(archive.read_points(dust, frame).unwrap(), points(frame));
    }
    assert!(matches!(
        archive.read_curves(hair, FRAMES),
        Err(Error::NoSuchSample { count: FRAMES, .. })
    ));
    assert!(matches!(
        archive.read_curves(skin, 0),
        Err(Error::WrongObject { .. })
    ));
}

#[test]
fn every_curve_kind_reads_back() {
    let bases = [
        CurveBasis::None,
        CurveBasis::Bezier,
        CurveBasis::BSpline,
        CurveBasis::CatmullRom,
        CurveBasis::Hermite,
        CurveBasis::Power,
    ];
    for curve_type in [CurveType::Linear, CurveType::Cubic] {
        for periodicity in [CurvePeriodicity::NonPeriodic, CurvePeriodicity::Periodic] {
            for basis in bases {
                let sample = CurvesSample {
                    curve_type,
                    periodicity,
                    basis,
                    ..curves(1)
                };
                let mut writer = ArchiveWriter::new(Cursor::new(Vec::new())).unwrap();
                let id = writer
                    .add_curves(ObjectId::ROOT, "c", TimeSamplingId::STATIC)
                    .unwrap();
                let written = writer.write_curves(id, &sample);
                if curve_type == CurveType::Cubic && basis == CurveBasis::None {
                    assert!(matches!(written, Err(Error::InvalidSample { .. })));
                    continue;
                }
                written.unwrap();
                let mut archive = ArchiveReader::new(writer.finish().unwrap()).unwrap();
                let id = archive.find("/c").unwrap();
                assert_eq!(archive.read_curves(id, 0).unwrap(), sample);
            }
        }
    }
}

#[test]
fn optional_curve_arrays_and_empty_sets_read_back() {
    let bare = CurvesSample {
        positions: vec![[1.0, 2.0, 3.0], [4.0, 5.0, 6.0]],
        vertex_counts: vec![2],
        ..CurvesSample::default()
    };
    let indexed = CurvesSample {
        widths: Some(GeomParam::indexed(GeomScope::Vertex, vec![0.5], vec![0, 0])),
        normals: Some(GeomParam::new(GeomScope::Constant, vec![[0.0, 0.0, 1.0]])),
        ..bare.clone()
    };
    for sample in [CurvesSample::default(), bare, indexed] {
        let mut archive = open(write(|archive| {
            let id = archive
                .add_curves(ObjectId::ROOT, "c", TimeSamplingId::STATIC)
                .unwrap();
            archive.write_curves(id, &sample).unwrap();
        }));
        let id = archive.find("/c").unwrap();
        assert_eq!(archive.read_curves(id, 0).unwrap(), sample);
    }
}

/// Repeats at the start, in the middle and at the end take different paths through the changed range of a property.
#[test]
fn repeated_samples_read_back_and_take_no_space() {
    let pattern = [0, 0, 1, 1, 1, 2, 0, 0, 0];
    let archive_of = |pattern: &[u32]| {
        write(|archive| {
            let time = archive
                .add_time_sampling(TimeSampling::uniform(1.0, 0.0).unwrap())
                .unwrap();
            let id = archive.add_poly_mesh(ObjectId::ROOT, "m", time).unwrap();
            for &frame in pattern {
                archive.write_poly_mesh(id, &mesh(frame)).unwrap();
            }
        })
    };
    let mut archive = open(archive_of(&pattern));
    let id = archive.find("/m").unwrap();
    assert_eq!(archive.object(id).unwrap().sample_count(), pattern.len() as u32);
    for (sample, frame) in (0..).zip(pattern) {
        assert_eq!(archive.read_poly_mesh(id, sample).unwrap(), mesh(frame));
    }
    assert_eq!(archive_of(&[1; 200]).len(), archive_of(&[1; 2]).len());
}

#[test]
fn time_samplings_read_back() {
    let samplings = [
        TimeSampling::uniform(0.25, -1.0).unwrap(),
        TimeSampling::cyclic(1.0, vec![0.0, 0.1, 0.9]).unwrap(),
        TimeSampling::acyclic(vec![0.0, 0.5, 7.0]).unwrap(),
    ];
    for sampling in samplings {
        let archive = open(write(|archive| {
            let time = archive.add_time_sampling(sampling.clone()).unwrap();
            let id = archive.add_xform(ObjectId::ROOT, "x", time).unwrap();
            for frame in 0..3 {
                archive.write_xform(id, &xform(frame)).unwrap();
            }
            let fourth = archive.write_xform(id, &xform(3));
            assert_eq!(fourth.is_err(), sampling.period().is_none());
        }));
        let id = archive.find("/x").unwrap();
        let time = archive.object(id).unwrap().time_sampling();
        assert_eq!(archive.time_sampling(time), Some(&sampling));
    }
}

#[test]
fn every_transform_operation_reads_back() {
    let every = XformSample {
        ops: vec![
            XformOp::Scale([1.0, 2.0, 3.0]),
            XformOp::Translate([4.0, 5.0, 6.0]),
            XformOp::Rotate {
                axis: [1.0, 0.0, 0.0],
                degrees: 30.0,
            },
            XformOp::Matrix([
                [1.0, 0.0, 0.0, 0.0],
                [0.0, 2.0, 0.0, 0.0],
                [0.0, 0.0, 3.0, 0.0],
                [7.0, 8.0, 9.0, 1.0],
            ]),
            XformOp::RotateX(10.0),
            XformOp::RotateY(20.0),
            XformOp::RotateZ(30.0),
        ],
        inherits: false,
    };
    // More than 255 operations and values are stored as arrays instead of one wide element.
    let long = XformSample::new(vec![XformOp::Translate([1.0, 2.0, 3.0]); 300]);
    for sample in [every, long, XformSample::default()] {
        let mut archive = open(write(|archive| {
            let id = archive
                .add_xform(ObjectId::ROOT, "x", TimeSamplingId::STATIC)
                .unwrap();
            archive.write_xform(id, &sample).unwrap();
        }));
        let id = archive.find("/x").unwrap();
        assert_eq!(archive.read_xform(id, 0).unwrap(), sample);
    }
}

#[test]
fn a_transform_without_samples_is_the_identity() {
    let mut archive = open(write(|archive| {
        archive
            .add_xform(ObjectId::ROOT, "x", TimeSamplingId::STATIC)
            .unwrap();
    }));
    let id = archive.find("/x").unwrap();
    assert_eq!(archive.read_xform(id, 0).unwrap(), XformSample::default());
}

#[test]
fn refused_samples_leave_the_archive_usable() {
    let mut archive = open(write(|archive| {
        let id = archive
            .add_curves(ObjectId::ROOT, "c", TimeSamplingId::STATIC)
            .unwrap();
        archive.write_curves(id, &curves(0)).unwrap();
        let without_widths = CurvesSample {
            widths: None,
            ..curves(1)
        };
        assert!(matches!(
            archive.write_curves(id, &without_widths),
            Err(Error::LayoutChanged { property, .. }) if property == "width"
        ));
        let indexed_widths = CurvesSample {
            widths: Some(GeomParam::indexed(GeomScope::Constant, vec![0.5], vec![0])),
            ..curves(1)
        };
        assert!(matches!(
            archive.write_curves(id, &indexed_widths),
            Err(Error::LayoutChanged { property, .. }) if property == "width"
        ));
        let bad_counts = CurvesSample {
            vertex_counts: vec![1],
            ..curves(1)
        };
        assert!(matches!(
            archive.write_curves(id, &bad_counts),
            Err(Error::InvalidSample { .. })
        ));
        archive.write_curves(id, &curves(2)).unwrap();

        let mesh_id = archive
            .add_poly_mesh(ObjectId::ROOT, "m", TimeSamplingId::STATIC)
            .unwrap();
        archive.write_poly_mesh(mesh_id, &mesh(0)).unwrap();
        let without_normals = PolyMeshSample {
            normals: None,
            ..mesh(1)
        };
        assert!(matches!(
            archive.write_poly_mesh(mesh_id, &without_normals),
            Err(Error::LayoutChanged { .. })
        ));
    }));
    let id = archive.find("/c").unwrap();
    assert_eq!(archive.object(id).unwrap().sample_count(), 2);
    assert_eq!(archive.read_curves(id, 1).unwrap(), curves(2));
}

#[test]
fn names_and_handles_are_checked() {
    let mut archive = ArchiveWriter::new(Cursor::new(Vec::new())).unwrap();
    let time = TimeSamplingId::STATIC;
    let a = archive.add_xform(ObjectId::ROOT, "a", time).unwrap();
    archive.add_xform(a, "a", time).unwrap();
    let mut add = |parent, name| archive.add_points(parent, name, time);
    assert!(matches!(
        add(ObjectId::ROOT, "a"),
        Err(Error::DuplicateName { .. })
    ));
    assert!(matches!(add(ObjectId::ROOT, ""), Err(Error::InvalidName { .. })));
    assert!(matches!(
        add(ObjectId::ROOT, "b/c"),
        Err(Error::InvalidName { .. })
    ));
    let points_id = add(a, "p").unwrap();
    assert!(matches!(
        archive.write_curves(points_id, &curves(0)),
        Err(Error::WrongObject { .. })
    ));
    let twice = PointsSample {
        attributes: [points(0).attributes, points(0).attributes].concat(),
        ..points(0)
    };
    assert!(matches!(
        archive.write_points(points_id, &twice),
        Err(Error::DuplicateName { .. })
    ));
    assert!(matches!(archive.finish(), Err(Error::InvalidSample { object, .. }) if object == "/a/p"));
}

#[test]
fn archive_metadata_and_many_objects_read_back() {
    let archive = open(write(|archive| {
        archive
            .metadata_mut()
            .set("_ai_Application", "round trip")
            .unwrap();
        for i in 0..500 {
            archive
                .add_xform(ObjectId::ROOT, &format!("x{i}"), TimeSamplingId::STATIC)
                .unwrap();
        }
    }));
    assert_eq!(archive.metadata().get("_ai_Application"), Some("round trip"));
    assert_eq!(archive.library_version(), 10_812);
    assert_eq!(archive.objects().count(), 501);
    assert!(archive.find("/x499").is_some());
}

#[test]
fn files_on_disk_read_back() {
    let path = std::env::temp_dir().join(format!("regia_alembic_{}.abc", std::process::id()));
    let mut writer = ArchiveWriter::create(&path).unwrap();
    let id = writer
        .add_curves(ObjectId::ROOT, "c", TimeSamplingId::STATIC)
        .unwrap();
    writer.write_curves(id, &curves(0)).unwrap();
    writer.finish().unwrap();
    let read = ArchiveReader::open(&path).and_then(|mut archive| {
        let id = archive.find("/c").unwrap_or(ObjectId::ROOT);
        archive.read_curves(id, 0)
    });
    std::fs::remove_file(&path).unwrap();
    assert_eq!(read.unwrap(), curves(0));
}
