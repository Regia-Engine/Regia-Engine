// SPDX-License-Identifier: MIT OR Apache-2.0
// Ported from storytold/effectcraft @ 212e73e0a0aff8df2c73f5de23f1d97cadbda49d (MIT OR Apache-2.0),
// crates/gpu/src/upload.rs (https://github.com/storytold/effectcraft); used here under the MIT
// licence.
//
// Copyright (c) 2026 ArtCraft Team and the EffectCraft contributors
//
// Permission is hereby granted, free of charge, to any person obtaining a copy
// of this software and associated documentation files (the "Software"), to deal
// in the Software without restriction, including without limitation the rights
// to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
// copies of the Software, and to permit persons to whom the Software is
// furnished to do so, subject to the following conditions:
//
// The above copyright notice and this permission notice shall be included in all
// copies or substantial portions of the Software.
//
// THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
// IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
// FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
// AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
// LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
// OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
// SOFTWARE.
//
// Regia Engine changes: the entry holds any cloneable image, the key is a decoded source and the
// conversion applied before the upload, and the caller passes the entry's size in bytes.
//! Source images kept after their conversion and upload, so that every effect and pack that reads
//! one shares it.

use std::collections::HashMap;
use std::sync::{Arc, Weak};

use super::SourceImage;

/// What is done to a decoded source's bytes before they are uploaded.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(super) enum Conversion {
    /// The stored values, widened.
    Linear,
    /// R, G and B decoded from the sRGB curve.
    Srgb,
    /// The luma of the stored values in every channel.
    Luma,
}

struct Entry<T> {
    source: Weak<SourceImage>,
    image: T,
    bytes: u64,
    last_use: u64,
}

type Key = (usize, Conversion);

/// Uploaded sources by identity (their `Arc`) and conversion. The `Weak` keeps the allocation, so
/// a key cannot be reused by another source while its entry exists.
pub(super) struct Uploads<T> {
    map: HashMap<Key, Entry<T>>,
    bytes: u64,
    clock: u64,
    budget: u64,
}

impl<T: Clone> Uploads<T> {
    pub(super) fn new(budget: u64) -> Self {
        Self {
            map: HashMap::new(),
            bytes: 0,
            clock: 0,
            budget,
        }
    }

    /// The image of `source` after `conversion`, if it is still kept.
    pub(super) fn get(&mut self, source: &Arc<SourceImage>, conversion: Conversion) -> Option<T> {
        self.clock += 1;
        let entry = self.map.get_mut(&(Arc::as_ptr(source) as usize, conversion))?;
        if !entry
            .source
            .upgrade()
            .is_some_and(|kept| Arc::ptr_eq(&kept, source))
        {
            return None;
        }
        entry.last_use = self.clock;
        Some(entry.image.clone())
    }

    /// Keeps `image`. Entries whose source was dropped go first (nothing can ask for them again),
    /// then the least recently used ones over the budget, never `source`'s own.
    pub(super) fn insert(&mut self, source: &Arc<SourceImage>, conversion: Conversion, image: T, bytes: u64) {
        let key = (Arc::as_ptr(source) as usize, conversion);
        self.clock += 1;
        let entry = Entry {
            source: Arc::downgrade(source),
            image,
            bytes,
            last_use: self.clock,
        };
        if let Some(old) = self.map.insert(key, entry) {
            self.bytes = self.bytes.saturating_sub(old.bytes);
        }
        self.bytes = self.bytes.saturating_add(bytes);
        let mut kept = 0u64;
        self.map.retain(|_, e| {
            let alive = e.source.strong_count() > 0;
            if alive {
                kept = kept.saturating_add(e.bytes);
            }
            alive
        });
        self.bytes = kept;
        while self.bytes > self.budget {
            let oldest = self
                .map
                .iter()
                .filter(|(k, _)| **k != key)
                .min_by_key(|(_, e)| e.last_use)
                .map(|(k, _)| *k);
            let Some(entry) = oldest.and_then(|k| self.map.remove(&k)) else {
                break;
            };
            self.bytes = self.bytes.saturating_sub(entry.bytes);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn source() -> Arc<SourceImage> {
        SourceImage::new(1, 1, vec![1, 2, 3, 4]).expect("source")
    }

    #[test]
    fn an_entry_is_found_by_its_source_and_conversion() {
        let mut uploads = Uploads::new(100);
        let (a, b) = (source(), source());
        uploads.insert(&a, Conversion::Linear, 1, 10);
        assert_eq!(uploads.get(&a, Conversion::Linear), Some(1));
        assert_eq!(
            uploads.get(&a, Conversion::Srgb),
            None,
            "another conversion is another upload"
        );
        assert_eq!(
            uploads.get(&b, Conversion::Linear),
            None,
            "equal bytes are not the same source"
        );
    }

    #[test]
    fn dropped_sources_leave_and_the_least_recently_used_goes_over_budget() {
        let mut uploads = Uploads::new(25);
        let (a, b, c) = (source(), source(), source());
        uploads.insert(&source(), Conversion::Linear, 0, 10);
        uploads.insert(&a, Conversion::Linear, 1, 10);
        assert_eq!((uploads.map.len(), uploads.bytes), (1, 10));
        uploads.insert(&b, Conversion::Linear, 2, 10);
        assert_eq!(uploads.get(&a, Conversion::Linear), Some(1));
        uploads.insert(&c, Conversion::Linear, 3, 10);
        assert_eq!(
            uploads.get(&b, Conversion::Linear),
            None,
            "the least recently used left"
        );
        assert_eq!(uploads.get(&a, Conversion::Linear), Some(1));
        uploads.insert(&b, Conversion::Linear, 4, 1000);
        assert_eq!(
            uploads.get(&b, Conversion::Linear),
            Some(4),
            "the newest always stays"
        );
        assert_eq!((uploads.map.len(), uploads.bytes), (1, 1000));
    }
}
