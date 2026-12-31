// SPDX-License-Identifier: MPL-2.0
//! A mesh edit must move the audible shore to the same edge the water queries report.

use std::time::Duration;

use regia_agent::{LocalReply, call_local};
use regia_app::{App, TimeUpdateStrategy};
use regia_audio::{
    AcousticsPlugin, AcousticsTier, Audio, AudioAcoustics, AudioEmitter, AudioListener, AudioPlugin,
    AudioSettings, SoundAsset, SoundAssets, SoundClip,
};
use regia_core::math::Vec3;
use regia_framework::water_audio::{WaterAudioPlugin, WaterSound};
use regia_scene::{ScenePlugin, Transform};
use regia_terrain::{WaterBody, WaterLook, WaterPlugin};
use serde_json::{Value, json};

fn call(app: &mut App, method: &str, params: Value) -> Value {
    match call_local(app.world_mut(), method, params, None) {
        LocalReply::Done(Ok(result)) => result,
        other => panic!("{method} must answer immediately: {other:?}"),
    }
}

#[test]
fn mesh_edits_move_the_mixed_shore_to_the_queried_edge() {
    let mut app = App::new();
    app.insert_resource(AudioSettings {
        headless: true,
        ..Default::default()
    })
    .insert_resource(TimeUpdateStrategy::ManualDuration(Duration::from_secs_f64(
        1.0 / 60.0,
    )))
    .insert_resource(AudioAcoustics::new(AcousticsTier::Desktop))
    .add_plugins((
        ScenePlugin,
        AudioPlugin,
        AcousticsPlugin,
        WaterPlugin,
        WaterAudioPlugin,
    ));

    let mut samples = vec![0.0; 800];
    samples[400] = 0.5;
    let clip = SoundClip::new(samples, 48_000).expect("impulse");
    let sound = app
        .world_mut()
        .resource_mut::<SoundAssets>()
        .add("shore", SoundAsset::from_clip(&clip));
    let listener = Vec3::new(4.0, 3.0, 4.0);
    app.world_mut()
        .spawn((AudioListener::default(), Transform::from_translation(listener)));
    // Acoustics runs before audio sync and reads the last synchronized listener.
    app.update();
    assert_eq!(
        app.world().resource::<Audio>().listeners()[0].1.position,
        listener
    );
    let body = app
        .world_mut()
        .spawn((
            WaterBody::plane([0.0; 3], [8.0; 2], WaterLook::default()),
            WaterSound::default(),
            AudioEmitter::new(sound),
            Transform::default(),
        ))
        .id();

    // The listener lies on the perpendicular bisector of the high edge of both triangles.
    // A rectangular source would put the sound inside the dry corner at the wrong elevation.
    for (side, height) in [(6.0_f32, 2.0_f32), (4.0, 1.0)] {
        call(
            &mut app,
            "water.set",
            json!({"entity":body.to_bits(), "mesh":{
                "vertices":[[0,0,0],[side,height,0],[0,height,side]], "indices":[0,1,2]
            }}),
        );
        let mid = side * 0.5;
        let sheet = call(&mut app, "water.surface", json!({"at":[[mid,mid],[4,4]]}));
        assert_eq!(sheet["points"][0]["body"], body.to_bits());
        assert_eq!(sheet["points"][0]["height"], height);
        assert_eq!(sheet["points"][1]["body"], Value::Null);
        let ray = call(
            &mut app,
            "water.raycast",
            json!({"origin":[mid,5,mid], "direction":[0,-1,0]}),
        );
        assert_eq!(ray["body"], body.to_bits());
        assert_eq!(ray["point"], json!([mid, height, mid]));

        app.update();
        let mut audio = app.world_mut().resource_mut::<Audio>();
        let placed = audio.extended_override(body).expect("extended shore").position;
        assert!(
            placed.distance(Vec3::new(mid, height, mid)) < 1.0e-4,
            "{placed:?}"
        );
        let block = audio.render_offline(800).expect("mixed block");
        assert!(block.iter().all(|x| x.is_finite()));
        assert!(block.iter().any(|x| x.abs() > 0.0), "silent shore");
    }
}
