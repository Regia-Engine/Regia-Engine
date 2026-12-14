// SPDX-License-Identifier: MPL-2.0
//! Release benchmark for the `mixed_900` sensor and event pass (600 dynamic bodies, 150 kinematic
//! bodies, 150 sensors). Ignored by default; run with:
//! `cargo test --release -p regia_phys_core --test sensors_bench -- --ignored --nocapture --test-threads 1`

#![allow(clippy::unwrap_used, clippy::expect_used)]
#![expect(
    clippy::disallowed_methods,
    reason = "wall-clock benchmark subscriber; never runs inside simulation state"
)]

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use regia_phys_core::{BodyDef, BodyType, Mode, Shape, ShapeDef, Vec3, World, WorldDef};
use tracing::span::{Attributes, Id, Record};
use tracing::{Event, Metadata, Subscriber};

const DT: f32 = 1.0 / 60.0;

#[derive(Default)]
struct TimingState {
    next_id: u64,
    active: BTreeMap<u64, (&'static str, Instant)>,
    totals_ns: BTreeMap<&'static str, u128>,
    counts: BTreeMap<&'static str, u64>,
}

#[derive(Clone, Default)]
struct SpanTimer {
    state: Arc<Mutex<TimingState>>,
}

impl SpanTimer {
    fn avg_us(&self, name: &str) -> f64 {
        let s = self.state.lock().unwrap();
        let ns = s.totals_ns.get(name).copied().unwrap_or(0);
        let n = s.counts.get(name).copied().unwrap_or(1).max(1);
        ns as f64 / (n as f64 * 1000.0)
    }

    fn reset(&self) {
        let mut s = self.state.lock().unwrap();
        s.totals_ns.clear();
        s.counts.clear();
    }
}

impl Subscriber for SpanTimer {
    fn enabled(&self, metadata: &Metadata<'_>) -> bool {
        metadata.is_span()
            && matches!(
                metadata.name(),
                "phys_core.step" | "phys_core.sensors" | "phys_core.events" | "phys_core.hit_events"
            )
    }

    fn new_span(&self, span: &Attributes<'_>) -> Id {
        let mut s = self.state.lock().unwrap();
        s.next_id += 1;
        let id = s.next_id;
        let name = span.metadata().name();
        s.active.insert(id, (name, Instant::now()));
        Id::from_u64(id)
    }

    fn record(&self, _span: &Id, _values: &Record<'_>) {}
    fn record_follows_from(&self, _span: &Id, _follows: &Id) {}
    fn event(&self, _event: &Event<'_>) {}

    fn enter(&self, span: &Id) {
        let mut s = self.state.lock().unwrap();
        if let Some(entry) = s.active.get_mut(&span.into_u64()) {
            entry.1 = Instant::now();
        }
    }

    fn exit(&self, span: &Id) {
        let mut s = self.state.lock().unwrap();
        if let Some(&(name, start)) = s.active.get(&span.into_u64()) {
            let elapsed = start.elapsed().as_nanos();
            *s.totals_ns.entry(name).or_insert(0) += elapsed;
            *s.counts.entry(name).or_insert(0) += 1;
        }
    }

    fn try_close(&self, id: Id) -> bool {
        let mut s = self.state.lock().unwrap();
        s.active.remove(&id.into_u64());
        true
    }
}

fn build_mixed_900() -> World {
    let mut world = World::new(WorldDef {
        mode: Mode::Strict,
        ..WorldDef::default()
    });
    let ground = BodyDef::new(
        BodyType::Static,
        Vec3::ZERO,
        ShapeDef::new(Shape::half_space(Vec3::Y, 0.0)),
    );
    world.create_body(&ground).unwrap();

    for i in 0..150u32 {
        let gx = (i % 15) as f32 * 2.5 - 17.5;
        let gz = (i / 15) as f32 * 2.5 - 11.25;
        let mut def = BodyDef::new(
            BodyType::Static,
            Vec3::new(gx, 1.5, gz),
            ShapeDef::sensor(Shape::cuboid(1.0, 1.5, 1.0)),
        );
        def.user_data = 100_000 + u64::from(i);
        world.create_body(&def).unwrap();
    }

    for i in 0..150u32 {
        let gx = (i % 15) as f32 * 2.5 - 17.5;
        let gz = (i / 15) as f32 * 2.5 - 11.25;
        let dir = if i.is_multiple_of(2) { 1.0 } else { -1.0 };
        let mut def = BodyDef::new(
            BodyType::Kinematic,
            Vec3::new(gx, 2.0, gz),
            ShapeDef::new(Shape::cuboid(0.35, 0.35, 0.35)),
        );
        def.linear_velocity = Vec3::new(dir * 3.0, 0.0, 0.0);
        def.user_data = 200_000 + u64::from(i);
        def.shape.enable_sensor_events = true;
        def.shape.enable_contact_events = true;
        world.create_body(&def).unwrap();
    }

    for i in 0..600u32 {
        let gx = (i % 20) as f32 * 1.8 - 17.1;
        let gz = ((i / 20) % 15) as f32 * 1.6 - 11.2;
        let layer = i / 300;
        let y = 1.0 + layer as f32 * 2.2 + ((i * 5) % 7) as f32 * 0.25;
        let mut def = BodyDef::new(
            BodyType::Dynamic,
            Vec3::new(gx, y, gz),
            ShapeDef::new(Shape::cuboid(0.3, 0.3, 0.3)),
        );
        def.user_data = 300_000 + u64::from(i);
        def.shape.enable_sensor_events = true;
        def.shape.enable_contact_events = true;
        def.shape.enable_hit_events = true;
        world.create_body(&def).unwrap();
    }
    world
}

#[test]
#[ignore = "benchmark: run in release with --ignored --nocapture --test-threads 1"]
fn mixed_900_sensor_and_event_cost() {
    let timer = SpanTimer::default();
    let _guard = tracing::subscriber::set_default(timer.clone());

    for round in 1..=3 {
        let mut world = build_mixed_900();
        // Warmup 20 steps so steady-state capacities are reached.
        for _ in 0..20 {
            world.step(DT);
        }
        timer.reset();

        let steps = 120usize;
        let mut sb = 0usize;
        let mut se = 0usize;
        let mut cb = 0usize;
        let mut ce = 0usize;
        let mut ch = 0usize;
        let mut bm = 0usize;
        for _ in 0..steps {
            world.step(DT);
            sb += world.sensor_events().begin.len();
            se += world.sensor_events().end.len();
            cb += world.contact_events().begin.len();
            ce += world.contact_events().end.len();
            ch += world.contact_events().hit.len();
            bm += world.body_events().moved.len();
        }
        let step_us = timer.avg_us("phys_core.step");
        let sensor_us = timer.avg_us("phys_core.sensors");
        let events_us = timer.avg_us("phys_core.events");
        let hit_us = timer.avg_us("phys_core.hit_events");
        println!(
            "mixed_900 round {round}: step {step_us:.1} us/step, sensors {sensor_us:.1} us/step, \
             event_sort {events_us:.1} us/step, hit_collect {hit_us:.1} us/step \
             (totals over {steps} steps: s_begin={sb} s_end={se} c_begin={cb} c_end={ce} hit={ch} move={bm})"
        );
    }
}
