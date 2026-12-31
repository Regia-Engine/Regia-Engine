// SPDX-License-Identifier: MPL-2.0
//! A sequence track keys `ObjectMotionBlur` through reflection (ADR-16999), so a shot can ease a
//! hero object from sharp to blurred.

use std::time::Duration;

use regia_app::{MinimalPlugins, TimeUpdateStrategy, prelude::*};
use regia_framework::sequencer::{Binding, Sequence, SequenceBindings, SequencePlayer, SequencerPlugin};
use regia_render::ObjectMotionBlur;

#[test]
fn a_track_eases_the_blur_of_one_object() {
    let mut app = App::new();
    app.add_plugins((MinimalPlugins, SequencerPlugin))
        .insert_resource(TimeUpdateStrategy::ManualDuration(Duration::from_millis(125)));
    regia_render::register_render_types(&mut app);
    let hero = app.world_mut().spawn(ObjectMotionBlur::sharp()).id();
    let other = app.world_mut().spawn(ObjectMotionBlur::sharp()).id();
    let sequence = Sequence::from_ron(
        r#"(version: 1,
    tracks: [(name: "blur", target: "hero", property: "reflect:ObjectMotionBlur.scale",
        keys: Float([(time: 0.0, value: 0.0), (time: 1.0, value: 1.0)]))],
)"#,
    )
    .expect("valid sequence");
    let mut player = SequencePlayer::new(sequence);
    player.play();
    app.world_mut().spawn((
        player,
        SequenceBindings::default().with("hero", Binding::Entity(hero)),
    ));
    let mut seen = Vec::new();
    for _ in 0..12 {
        app.update();
        seen.push(app.world().get::<ObjectMotionBlur>(hero).expect("hero").scale);
    }
    assert!(seen.is_sorted(), "{seen:?}");
    assert!(seen.iter().any(|v| (0.25..=0.75).contains(v)), "{seen:?}");
    assert_eq!(seen.last(), Some(&1.0), "{seen:?}");
    assert_eq!(
        app.world().get::<ObjectMotionBlur>(other),
        Some(&ObjectMotionBlur::sharp()),
        "only the bound entity is written"
    );
}
