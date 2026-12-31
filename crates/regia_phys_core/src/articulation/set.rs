// SPDX-License-Identifier: MPL-2.0
//! A list of articulations stepped together, on one thread or many.

use super::dynamics::StepInput;
use super::tree::Articulation;
use crate::det_math::DetMath;
use crate::solver::tasks::TaskExecutor;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Mutex, PoisonError};

/// Articulations that step together.
///
/// Each articulation moves alone, so workers take whole articulations and never share one: the
/// result is the same bits for any number of workers.
#[derive(Debug, Default)]
pub struct ArticulationSet {
    items: Vec<Mutex<Articulation>>,
}

impl ArticulationSet {
    /// An empty set.
    #[must_use]
    pub const fn new() -> Self {
        Self { items: Vec::new() }
    }

    /// Adds an articulation and returns its index.
    pub fn push(&mut self, articulation: Articulation) -> usize {
        self.items.push(Mutex::new(articulation));
        self.items.len() - 1
    }

    /// Number of articulations.
    #[must_use]
    pub fn len(&self) -> usize {
        self.items.len()
    }

    /// Whether the set holds no articulation.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    /// The articulation at `index`.
    pub fn get_mut(&mut self, index: usize) -> Option<&mut Articulation> {
        let slot = self.items.get_mut(index)?;
        Some(slot.get_mut().unwrap_or_else(PoisonError::into_inner))
    }

    /// Steps every articulation by `input`, spread over the workers of `executor`.
    pub fn step(&mut self, input: &StepInput, math: &(dyn DetMath + Sync), executor: &dyn TaskExecutor) {
        let _span = tracing::trace_span!("articulation_set_step").entered();
        let count = self.items.len();
        let workers = executor.max_concurrency().min(count);
        if workers <= 1 {
            for slot in &mut self.items {
                slot.get_mut()
                    .unwrap_or_else(PoisonError::into_inner)
                    .step(input, math);
            }
            return;
        }
        let items = &self.items;
        let next = AtomicUsize::new(0);
        executor.run_workers(workers, &|_worker| {
            loop {
                let index = next.fetch_add(1, Ordering::Relaxed);
                let Some(slot) = items.get(index) else {
                    break;
                };
                slot.lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .step(input, math);
            }
        });
    }
}
