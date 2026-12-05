// SPDX-License-Identifier: MPL-2.0
//! Synthetic independent PostUpdate consumers (ADR-10796). This measures the
//! scheduling edge, not production visibility/audio/UI costs.
use regia_app::{App, PostUpdate, PostUpdateSet};
use regia_ecs::prelude::*;
use std::{hint::black_box, time::Instant};

#[derive(Resource)]
struct Work<const I: usize>(f32);
fn consume<const I: usize>(mut work: ResMut<Work<I>>) {
    let mut sum = work.0;
    for _ in 0..200_000 {
        sum = black_box(sum) * 0.9999 + 0.001;
    }
    work.0 = sum;
}
fn main() {
    let mut app = App::new();
    app.insert_resource(Work::<0>(1.0))
        .insert_resource(Work::<1>(2.0))
        .insert_resource(Work::<2>(3.0));
    app.add_systems(
        PostUpdate,
        (
            consume::<0>.in_set(PostUpdateSet::Visibility),
            consume::<1>.in_set(PostUpdateSet::AudioSync),
            consume::<2>.in_set(PostUpdateSet::UiLayout),
        ),
    );
    for _ in 0..3 {
        app.update();
    }
    let start = Instant::now();
    for _ in 0..120 {
        app.update();
    }
    let us = start.elapsed().as_secs_f64() * 1e6 / 120.0;
    let bits = [
        app.world().resource::<Work<0>>().0.to_bits(),
        app.world().resource::<Work<1>>().0.to_bits(),
        app.world().resource::<Work<2>>().0.to_bits(),
    ];
    println!("core_perf post_update synthetic_consumers=3 frames=120 us/frame={us:.3} checksums={bits:?}");
}
