// SPDX-License-Identifier: MPL-2.0
//! Coarse step-phase timings for scalar planar benchmarks.

#![expect(
    clippy::disallowed_methods,
    reason = "benchmark clock; timing never feeds simulation state"
)]

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Instant;
use tracing::span::{Attributes, Id, Record};
use tracing::{Event, Metadata, Subscriber};

#[derive(Default)]
struct TimingState {
    next_id: u64,
    active: BTreeMap<u64, (&'static str, Instant)>,
    totals_ns: BTreeMap<&'static str, u128>,
    counts: BTreeMap<&'static str, u64>,
}

#[derive(Clone, Default)]
pub(super) struct SpanTimer {
    state: Arc<Mutex<TimingState>>,
}

impl SpanTimer {
    pub(super) fn avg_us(&self, name: &str) -> f64 {
        let s = self.state.lock().unwrap();
        let ns = s.totals_ns.get(name).copied().unwrap_or(0);
        let n = s.counts.get(name).copied().unwrap_or(1).max(1);
        ns as f64 / (n as f64 * 1000.0)
    }
}

impl Subscriber for SpanTimer {
    fn enabled(&self, metadata: &Metadata<'_>) -> bool {
        metadata.is_span()
            && matches!(
                metadata.name(),
                "phys_core.step"
                    | "phys_core.pairs"
                    | "phys_core.collide"
                    | "phys_core.solve"
                    | "phys_core.finalize"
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
