// SPDX-License-Identifier: MPL-2.0
//! Reuse a joining peer's encode only within the same send (ADR-17261). Every keyed row
//! then denotes a single immutable record. Packing runs first, including per-peer interest,
//! ownership, priority, rate and delivery decisions. Equality below covers the remaining
//! inputs to the encoder and to the sibling loop.

use std::collections::BTreeMap;
use std::hash::{Hash, Hasher};
use std::sync::{Arc, Mutex};

use super::{Client, KeyedEntity, NetId, Seq};
use crate::fast_map::FastHasher;
use crate::snapshot_delta::{EncodeReport, EncodedBaseline};

/// Only a successful packet is reusable. On an error each encoder runs its own failure
/// path, including any removal bookkeeping before the minimum packet size is known.
pub(super) struct Packet {
    pub(super) wire: Vec<u8>,
    pub(super) report: EncodeReport,
    pub(super) baseline: EncodedBaseline,
}

#[derive(Default)]
pub(super) struct Batch {
    /// A fresh identity per distinct transition. Holding just the marker on the client
    /// does not keep the packets or earlier sends alive.
    history: Arc<()>,
    pub(super) packets: Mutex<Vec<Packet>>,
}

struct View {
    history: Option<Arc<()>>,
    ack: Option<Seq>,
    merge: Vec<Seq>,
    entities: Vec<KeyedEntity>,
    force: Vec<NetId>,
    defer: Vec<NetId>,
    first: usize,
    budget: f64,
    multi: bool,
    batch: Arc<Batch>,
}

impl View {
    fn matches(&self, c: &Client) -> bool {
        let same_history = match (&self.history, &c.join.history) {
            (Some(a), Some(b)) => Arc::ptr_eq(a, b),
            (None, None) => true, // Only empty encoders enter without a marker.
            _ => false,
        };
        same_history
            && self.ack == c.ack
            && self.first == c.packet_budget
            && self.budget == c.budget
            && self.multi == c.multi
            && self.merge == c.merge
            && self.entities == c.entities
            && self.force == c.force
            && self.defer == c.defer
    }
}

/// Lookup never holds the table lock across encoding. Unrelated views can encode on
/// separate workers. A hash only narrows the search, including for visibility lists.
#[derive(Default)]
pub(super) struct Batches(Mutex<BTreeMap<u64, Vec<View>>>);

impl Batches {
    pub(super) fn for_client(&self, c: &mut Client) -> Option<Arc<Batch>> {
        if c.join.history.is_none() && c.encoder.baseline_count() != 0 {
            return None;
        }
        let mut hash = FastHasher::default();
        c.entities.hash(&mut hash);
        let mut table = self.0.lock().unwrap_or_else(|e| e.into_inner());
        let views = table.entry(hash.finish()).or_default();
        let batch = if let Some(view) = views.iter().find(|view| view.matches(c)) {
            Arc::clone(&view.batch)
        } else {
            let batch = Arc::new(Batch::default());
            views.push(View {
                history: c.join.history.take(),
                ack: c.ack,
                merge: c.merge.clone(),
                entities: c.entities.clone(),
                force: c.force.clone(),
                defer: c.defer.clone(),
                first: c.packet_budget,
                budget: c.budget,
                multi: c.multi,
                batch: Arc::clone(&batch),
            });
            batch
        };
        c.join.history = Some(Arc::clone(&batch.history));
        Some(batch)
    }
}
