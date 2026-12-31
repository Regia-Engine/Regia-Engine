// SPDX-License-Identifier: MPL-2.0
//! The glue on platforms that draw hair as cards only: no strands are drawn, so none are simulated.
use regia_asset::groom::GroomAsset;
use regia_core::math::Quat;
use regia_render::{CpuMaterial, CpuMesh};
use regia_scene::Transform;

use super::*;

#[test]
fn card_only_platforms_skip_hair_simulation() {
    let mut fixed = FixedTime::default();
    fixed.hz = 60.0;
    let mut app = App::new();
    app.add_plugins(MinimalPlugins)
        .insert_resource(fixed)
        .insert_resource(TimeUpdateStrategy::ManualDuration(
            std::time::Duration::from_secs_f64(1.0 / 60.0),
        ))
        .add_plugins(HairSimPlugin);
    let asset = GroomAsset::from_ron(include_str!("../../../../docs/formats/groom.example.groom.ron"))
        .expect("example groom");
    let shared = Arc::new(StrandGroom::from_asset(&asset).expect("strands"));
    let mesh = CpuMesh {
        vertices: vec![],
        indices: vec![],
    };
    let material = CpuMaterial {
        strands: Some(shared.clone()),
        ..CpuMaterial::default()
    };
    // A head tilted a quarter turn: a running simulation would bend this hair.
    let tilted = Transform::from_rotation(Quat::from_rotation_z(std::f32::consts::FRAC_PI_2));
    let entity = app
        .world_mut()
        .spawn((
            tilted,
            MeshRenderer::new(Arc::new(mesh), Arc::new(material)),
            HairSim::default(),
        ))
        .id();
    for _ in 0..5 {
        app.update();
    }
    let solver = app
        .world()
        .get::<HairSimInstance>(entity)
        .and_then(HairSimInstance::solver);
    assert!(solver.is_none(), "no solver runs");
    let mesh = app.world().get::<MeshRenderer>(entity).expect("mesh");
    let drawn = mesh.material.strands.as_ref().expect("groom");
    assert!(Arc::ptr_eq(drawn, &shared) && !shared.is_posed());
}
