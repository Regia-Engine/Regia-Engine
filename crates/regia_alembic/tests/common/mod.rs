// SPDX-License-Identifier: MPL-2.0
//! Archives that several test files use.
#![allow(dead_code, reason = "each test file uses some of the helpers")]

use std::io::Cursor;

use regia_alembic::{
    ArchiveReader, ArchiveWriter, AttributeValues, CurveBasis, CurvePeriodicity, CurveType, CurvesSample,
    GeomParam, GeomScope, ObjectId, ObjectKind, PointsSample, PolyMeshSample, TimeSampling, XformOp,
    XformSample,
};

pub type Reader = ArchiveReader<Cursor<Vec<u8>>>;

pub const FRAMES: u32 = 6;

pub fn write(build: impl FnOnce(&mut ArchiveWriter<Cursor<Vec<u8>>>)) -> Vec<u8> {
    let mut archive = ArchiveWriter::new(Cursor::new(Vec::new())).unwrap();
    build(&mut archive);
    archive.finish().unwrap().into_inner()
}

pub fn open(file: Vec<u8>) -> Reader {
    ArchiveReader::new(Cursor::new(file)).unwrap()
}

pub fn xform(frame: u32) -> XformSample {
    let t = f64::from(frame);
    XformSample::new(vec![
        XformOp::Translate([t, 2.0, -t * 0.5]),
        XformOp::Rotate {
            axis: [0.0, 1.0, 0.0],
            degrees: 15.0 * t,
        },
        XformOp::Scale([1.0, 1.0 + t, 1.0]),
    ])
}

pub fn mesh(frame: u32) -> PolyMeshSample {
    let lift = frame as f32 * 0.25;
    PolyMeshSample {
        positions: vec![
            [0.0, 0.0, 0.0],
            [1.0, lift, 0.0],
            [1.0, 0.0, 1.0],
            [0.0, -lift, 1.0],
            [2.0, lift, 0.5],
        ],
        face_counts: vec![4, 3],
        face_indices: vec![0, 3, 2, 1, 1, 2, 4],
        normals: Some(GeomParam::new(GeomScope::FaceVarying, vec![[lift, 1.0, 0.0]; 7])),
        uvs: Some(GeomParam::indexed(
            GeomScope::FaceVarying,
            vec![[0.0, 0.0], [1.0, 0.0], [1.0, 1.0]],
            vec![0, 1, 2, 1, 1, 2, 0],
        )),
    }
}

/// Strands that sway, grow and gain one strand per frame.
pub fn curves(frame: u32) -> CurvesSample {
    let sway = frame as f32 * 0.1;
    let vertex_counts: Vec<u32> = (0..3 + frame).map(|strand| 4 + strand % 2).collect();
    let total: u32 = vertex_counts.iter().sum();
    let positions: Vec<[f32; 3]> = (0..total).map(|i| [i as f32, sway * i as f32, -1.5]).collect();
    CurvesSample {
        widths: Some(GeomParam::new(
            GeomScope::Vertex,
            positions.iter().map(|p| 0.01 + p[1]).collect(),
        )),
        normals: Some(GeomParam::new(
            GeomScope::Vertex,
            vec![[0.0, sway, 1.0]; positions.len()],
        )),
        uvs: Some(GeomParam::new(
            GeomScope::Uniform,
            (0..vertex_counts.len()).map(|i| [i as f32, 0.5]).collect(),
        )),
        positions,
        vertex_counts,
        curve_type: CurveType::Cubic,
        periodicity: CurvePeriodicity::NonPeriodic,
        basis: CurveBasis::BSpline,
    }
}

pub fn points(frame: u32) -> PointsSample {
    let count = 2 + frame as usize;
    let values: Vec<f32> = (0..count).map(|i| i as f32 + frame as f32).collect();
    PointsSample {
        positions: values.iter().map(|&v| [v, -v, 0.5]).collect(),
        ids: Some((0..count as u64).map(|i| i + (1 << 40)).collect()),
        velocities: Some(vec![[0.0, frame as f32, 0.0]; count]),
        widths: Some(GeomParam::new(GeomScope::Constant, vec![0.1])),
        attributes: vec![
            (
                "Cd".to_owned(),
                AttributeValues::Float3(GeomParam::indexed(
                    GeomScope::Varying,
                    vec![[1.0, 0.0, 0.0], [0.0, 0.0, 1.0]],
                    (0..count as u32).map(|i| i % 2).collect(),
                )),
            ),
            (
                "st".to_owned(),
                AttributeValues::Float2(GeomParam::new(GeomScope::Varying, vec![[0.25, 0.75]; count])),
            ),
            (
                "heat".to_owned(),
                AttributeValues::Float(GeomParam::new(GeomScope::Varying, values)),
            ),
        ],
    }
}

/// `/rig` (animated transform) with `/rig/skin` (deforming mesh), `/rig/head` (static transform) with
/// `/rig/head/hair` (curves), and `/dust` (points).
pub fn scene() -> Vec<u8> {
    scene_of(FRAMES)
}

pub fn scene_of(frames: u32) -> Vec<u8> {
    write(|archive| {
        let time = archive
            .add_time_sampling(TimeSampling::uniform(1.0 / 24.0, 0.5).unwrap())
            .unwrap();
        let rig = archive.add_xform(ObjectId::ROOT, "rig", time).unwrap();
        let skin = archive.add_poly_mesh(rig, "skin", time).unwrap();
        let head = archive.add_xform(rig, "head", time).unwrap();
        let hair = archive.add_curves(head, "hair", time).unwrap();
        let dust = archive.add_points(ObjectId::ROOT, "dust", time).unwrap();
        archive.write_xform(head, &xform(3)).unwrap();
        for frame in 0..frames {
            archive.write_xform(rig, &xform(frame)).unwrap();
            archive.write_poly_mesh(skin, &mesh(frame)).unwrap();
            archive.write_curves(hair, &curves(frame)).unwrap();
            archive.write_points(dust, &points(frame)).unwrap();
        }
    })
}

/// Reads every sample of every object; returns the first error.
pub fn read_all(file: &[u8]) -> regia_alembic::Result<()> {
    let mut archive = ArchiveReader::new(Cursor::new(file))?;
    let objects: Vec<_> = archive
        .objects()
        .map(|(id, object)| (id, object.kind(), object.sample_count()))
        .collect();
    let mut result = Ok(());
    for (id, kind, count) in objects {
        // A damaged count can be huge; samples past the stored ones fail alike.
        for sample in (0..count).take(8) {
            let read = match kind {
                ObjectKind::Xform => archive.read_xform(id, sample).map(drop),
                ObjectKind::PolyMesh => archive.read_poly_mesh(id, sample).map(drop),
                ObjectKind::Curves => archive.read_curves(id, sample).map(drop),
                ObjectKind::Points => archive.read_points(id, sample).map(drop),
                _ => Ok(()),
            };
            result = result.and(read);
        }
    }
    result
}
