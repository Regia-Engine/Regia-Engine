// SPDX-License-Identifier: MPL-2.0
//! Live source bytes and pre-upload eviction for shared material images.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, Weak};

use super::{CpuRetention, SharedInner, SharedSource, lock};
use crate::host_memory;

struct Residency {
    bytes: u64,
    eligible: BTreeMap<u64, Weak<SharedInner>>,
}

static RESIDENCY: Mutex<Residency> = Mutex::new(Residency {
    bytes: 0,
    eligible: BTreeMap::new(),
});

pub(crate) fn decoded_texture_bytes() -> u64 {
    lock(&RESIDENCY).bytes
}

impl SharedSource {
    pub(super) fn bytes(&self) -> u64 {
        self.rgba.len() as u64 + self.compressed.as_ref().map_or(0, |c| c.bytes_from(0))
    }

    fn evictable(&self) -> bool {
        self.retention == CpuRetention::AfterUpload && self.reload.is_some()
    }
}

impl SharedInner {
    // The source lock covers both mutation and publication. Never acquire a source lock
    // while holding the registry lock: an image can disappear during candidate selection.
    pub(super) fn update_accounting(self: &Arc<Self>, old: u64, source: &SharedSource) {
        let bytes = source.bytes();
        let mut registry = lock(&RESIDENCY);
        registry.bytes = registry.bytes - old + bytes;
        if bytes != 0 && source.evictable() {
            registry.eligible.insert(self.generation, Arc::downgrade(self));
        } else {
            registry.eligible.remove(&self.generation);
        }
    }

    pub(super) fn release(self: &Arc<Self>, source: &mut SharedSource) {
        let bytes = source.bytes();
        source.rgba = Arc::from([]);
        source.compressed = None;
        source.released = true;
        self.update_accounting(bytes, source);
    }
}

impl Drop for SharedInner {
    fn drop(&mut self) {
        let source = self
            .source
            .get_mut()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut registry = lock(&RESIDENCY);
        registry.bytes -= source.bytes();
        registry.eligible.remove(&self.generation);
    }
}

/// Drop oldest eligible sources until the active cap is met or only protected images remain.
pub(crate) fn trim_texture_sources() {
    trim_except(None);
}

// An explicit CPU read promises resident bytes on return. Displace other eligible
// sources first, even when the caller keeps every material handle alive.
pub(super) fn trim_except(reading: Option<u64>) {
    let cap = host_memory::available_shared_texture_bytes();
    if cap == u64::MAX {
        return;
    }
    let _span = tracing::trace_span!("host_texture_trim").entered();
    loop {
        let candidate = {
            let mut registry = lock(&RESIDENCY);
            if registry.bytes <= cap {
                return;
            }
            let candidate = registry
                .eligible
                .keys()
                .copied()
                .find(|generation| Some(*generation) != reading);
            candidate.and_then(|generation| registry.eligible.remove(&generation))
        };
        let Some(weak) = candidate else { return };
        if let Some(image) = weak.upgrade() {
            let mut source = lock(&image.source);
            if source.evictable() && source.bytes() > 0 {
                if decoded_texture_bytes() <= cap {
                    image.update_accounting(source.bytes(), &source);
                    return;
                }
                let bytes = source.bytes();
                image.release(&mut source);
                host_memory::note_texture_drop(bytes);
            }
        }
    }
}
