// SPDX-License-Identifier: MPL-2.0
//! Gesture coalescing (spec 127 § 6.4): a drag, slider scrub or camera-fed transform replicates
//! once, at gesture end, as one request. Intermediate values never leave the participant.

use std::collections::BTreeMap;

use regia_core::id::Guid;
use serde_json::{Value, json};

/// One coalesced edit ready to submit: the method, its GUID-addressed params and `affected`.
#[derive(Clone, Debug, PartialEq)]
pub struct CoalescedEdit {
    /// Always `editor.set_property`.
    pub method: &'static str,
    /// `{ guid, component, path, value }` with the last value of the gesture.
    pub params: Value,
    /// The one entity edited.
    pub affected: Vec<Guid>,
}

/// Collects a gesture's property writes and yields one edit per field at gesture end.
#[derive(Debug, Default)]
pub struct GestureCoalescer {
    open: bool,
    fields: BTreeMap<(Guid, String, String), Value>,
    writes: u64,
}

impl GestureCoalescer {
    /// An idle coalescer.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Starts a gesture (first manipulation). A gesture already open continues.
    pub fn begin(&mut self) {
        self.open = true;
    }

    /// Whether a gesture is open.
    #[must_use]
    pub fn is_open(&self) -> bool {
        self.open
    }

    /// Records an intermediate write; only the last value per field is kept. Outside a gesture the
    /// write is a one-shot edit: it returns that edit at once.
    pub fn write(&mut self, guid: Guid, component: &str, path: &str, value: Value) -> Option<CoalescedEdit> {
        self.writes += 1;
        if !self.open {
            return Some(edit(guid, component, path, value));
        }
        self.fields
            .insert((guid, component.to_owned(), path.to_owned()), value);
        None
    }

    /// Intermediate writes seen (local counter, for the soak lane's counters).
    #[must_use]
    pub fn writes(&self) -> u64 {
        self.writes
    }

    /// Ends the gesture: one edit per field touched, in GUID then field order.
    pub fn end(&mut self) -> Vec<CoalescedEdit> {
        self.open = false;
        std::mem::take(&mut self.fields)
            .into_iter()
            .map(|((guid, component, path), value)| edit(guid, &component, &path, value))
            .collect()
    }

    /// Abandons the gesture (Escape): nothing replicates.
    pub fn cancel(&mut self) {
        self.open = false;
        self.fields.clear();
    }
}

fn edit(guid: Guid, component: &str, path: &str, value: Value) -> CoalescedEdit {
    CoalescedEdit {
        method: "editor.set_property",
        params: json!({ "guid": guid, "component": component, "path": path, "value": value }),
        affected: vec![guid],
    }
}
