// SPDX-License-Identifier: MPL-2.0
//! KI-GP-016 (ADR-10140): a lockstep broadphase pass enters its own `detsim_broadphase` span, so a
//! host's tick span shows it as a row, and the span does not change the contacts.
//!
//! The subscriber is written by hand (names of the spans created) so the crate keeps its
//! dependency list.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use regia_detsim::broadphase::{BroadBody, BroadphaseConfig, DetBroadphase};
use tracing::span::{Attributes, Id, Record};
use tracing::{Event, Metadata, Subscriber};

#[derive(Clone, Default)]
struct Names {
    names: Arc<Mutex<Vec<&'static str>>>,
    next: Arc<AtomicU64>,
}

impl Subscriber for Names {
    fn enabled(&self, _metadata: &Metadata<'_>) -> bool {
        true
    }
    fn new_span(&self, span: &Attributes<'_>) -> Id {
        self.names
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(span.metadata().name());
        Id::from_u64(self.next.fetch_add(1, Ordering::Relaxed) + 1)
    }
    fn record(&self, _span: &Id, _values: &Record<'_>) {}
    fn record_follows_from(&self, _span: &Id, _follows: &Id) {}
    fn event(&self, _event: &Event<'_>) {}
    fn enter(&self, _span: &Id) {}
    fn exit(&self, _span: &Id) {}
}

fn bodies() -> Vec<BroadBody> {
    (0..12)
        .map(|i| {
            let x = (i % 4) as f32 * 1.5;
            let z = (i / 4) as f32 * 1.5;
            BroadBody::new([x, 0.0, z], 1.0, [0.0, 2.0])
        })
        .collect()
}

fn contacts(grid: &mut DetBroadphase) -> Vec<(usize, usize)> {
    let mut bodies = bodies();
    let mut out = Vec::new();
    grid.for_each_contact(&mut bodies, |_, c| out.push((c.a, c.b)));
    out
}

#[test]
fn broadphase_pass_enters_a_span() {
    let names = Names::default();
    let mut grid = DetBroadphase::new(BroadphaseConfig::default());
    let traced = tracing::subscriber::with_default(names.clone(), || contacts(&mut grid));
    let seen = names.names.lock().unwrap_or_else(PoisonError::into_inner).clone();
    assert!(
        seen.contains(&"detsim_broadphase"),
        "a broadphase pass under an INFO subscriber enters `detsim_broadphase`; spans seen: {seen:?}"
    );

    // The span is presentation only: the same pass with no subscriber visits the same pairs.
    let mut plain_grid = DetBroadphase::new(BroadphaseConfig::default());
    let plain = contacts(&mut plain_grid);
    assert!(!plain.is_empty(), "the scene has contacts");
    assert_eq!(traced, plain);
}
