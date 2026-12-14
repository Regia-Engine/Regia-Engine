// SPDX-License-Identifier: MPL-2.0
//! Transient state rejects previous layouts at the frame boundary.
use regia_phys_core::contact::sim::ContactSim;
use regia_phys_core::geom::{
    compound::Compound, height::HeightGrid, shape::Shape, terrain::LayeredTerrain, tri_source::HeightField,
};
use regia_phys_core::narrow::mesh_contact::MeshContactCache;
use regia_phys_core::state::{self, DetState, DetWriter, SnapshotKind};
use regia_phys_core::{World, WorldDef};

fn rejects_v1<T: DetState>() {
    let bytes = state::frame_bytes(SnapshotKind::State, T::STATE_TAG, 1, 0, &[]).expect("valid test fixture");
    let error = match state::restore::<T>(&bytes) {
        Ok(_) => panic!("accepted old state"),
        Err(e) => e,
    };
    assert_eq!(error.code(), "bad_version", "{:?}", T::STATE_TAG);
}

#[test]
fn previous_contact_body_is_bad_version_not_truncated() {
    let mut writer = DetWriter::new();
    ContactSim::default().save(&mut writer);
    let mut body = writer.into_bytes().expect("valid test fixture");
    assert_eq!(body.pop(), Some(0));
    let bytes = state::frame_bytes(SnapshotKind::State, ContactSim::STATE_TAG, 1, 3, &body)
        .expect("valid test fixture");
    assert_eq!(
        state::restore::<ContactSim>(&bytes)
            .expect_err("invalid snapshot must be rejected")
            .code(),
        "bad_version"
    );
}

#[test]
fn previous_empty_world_is_bad_version() {
    let world = World::new(WorldDef::default());
    let mut writer = DetWriter::new();
    world.save(&mut writer);
    let bytes =
        state::frame(SnapshotKind::State, World::STATE_TAG, 1, 0, writer).expect("valid test fixture");
    match state::restore::<World>(&bytes) {
        Ok(_) => panic!("accepted version-1 world"),
        Err(e) => assert_eq!(e.code(), "bad_version"),
    }
}

#[test]
fn previous_height_field_version_rejects_before_body_decode() {
    rejects_v1::<HeightField>();
}

#[test]
fn previous_height_grid_version_rejects_before_body_decode() {
    rejects_v1::<HeightGrid>();
}

#[test]
fn previous_layered_terrain_version_rejects_before_body_decode() {
    rejects_v1::<LayeredTerrain>();
}

#[test]
fn previous_shape_version_rejects_before_body_decode() {
    rejects_v1::<Shape>();
}

#[test]
fn previous_compound_version_rejects_before_body_decode() {
    rejects_v1::<Compound>();
}

#[test]
fn previous_mesh_cache_version_rejects_before_body_decode() {
    rejects_v1::<MeshContactCache>();
}
