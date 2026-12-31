// SPDX-License-Identifier: MPL-2.0
//! A sort kept from frame to frame while its keys stay the same.
//!
//! The batch order of a frame's instances depends on what they are (mesh, material, cull mode),
//! not on where they are: a frame in which things only move gives the same keys in the same
//! places. [`KeptSort`] compares each key with the one given at its place before, and sorts again
//! only when one differs. Keys that compare equal have no defined order between them, so a key
//! ends with the item's place in the sequence ([`KeptSort::next_place`]).

use crate::frame::scratch::Reuse;

/// Keys sorted once and kept while the same keys come in the same order.
pub(crate) struct KeptSort<K> {
    /// The keys as given.
    given: Vec<K>,
    /// Keys given since [`Self::start`].
    len: usize,
    /// A key differs from the one given at its place before.
    changed: bool,
    /// [`Self::given`] sorted.
    sorted: Vec<K>,
    /// Sorts done.
    #[cfg(test)]
    pub(crate) sorts: u32,
}

impl<K> Default for KeptSort<K> {
    fn default() -> Self {
        Self {
            given: Vec::new(),
            len: 0,
            changed: false,
            sorted: Vec::new(),
            #[cfg(test)]
            sorts: 0,
        }
    }
}

impl<K: Ord + Copy> KeptSort<K> {
    /// Starts a new sequence of keys.
    pub(crate) fn start(&mut self) {
        self.len = 0;
        self.changed = false;
    }

    /// The place of the next key in the sequence.
    pub(crate) fn next_place(&self) -> u32 {
        self.len as u32
    }

    /// Gives the next key.
    pub(crate) fn push(&mut self, key: K) {
        match self.given.get_mut(self.len) {
            Some(slot) => {
                self.changed |= *slot != key;
                *slot = key;
            }
            None => {
                self.changed = true;
                self.given.push(key);
            }
        }
        self.len += 1;
    }

    /// Ends the sequence. `true` when [`Self::sorted`] is not the one before.
    pub(crate) fn finish(&mut self) -> bool {
        self.changed |= self.given.len() != self.len;
        if self.changed {
            self.given.truncate(self.len);
            self.sorted.clone_from(&self.given);
            self.sorted.sort_unstable();
            #[cfg(test)]
            {
                self.sorts += 1;
            }
        }
        self.changed
    }

    /// The sequence of the last [`Self::finish`], sorted.
    pub(crate) fn sorted(&self) -> &[K] {
        &self.sorted
    }
}

impl<K: Ord + Copy> Reuse for KeptSort<K> {
    /// The keys stay: the next sequence is compared with them.
    fn reset(&mut self) {
        self.start();
    }

    fn room(&self) -> usize {
        self.given.capacity() + self.sorted.capacity()
    }
}

#[cfg(test)]
mod tests {
    use super::KeptSort;

    /// Every sequence comes out sorted, and only one that differs from the last is sorted.
    #[test]
    fn a_sequence_is_sorted_again_only_when_a_key_changed() {
        let mut kept = KeptSort::default();
        let mut check = |keys: &[(u64, u32)]| {
            kept.start();
            for &(key, _) in keys {
                let place = kept.next_place();
                kept.push((key, place));
            }
            let before = kept.sorts;
            let changed = kept.finish();
            assert_eq!(changed, kept.sorts != before);
            let mut want = keys.to_vec();
            want.sort_unstable();
            assert_eq!(kept.sorted(), want);
            kept.sorts
        };
        let placed = |keys: &[u64]| -> Vec<(u64, u32)> {
            keys.iter().zip(0..).map(|(&key, place)| (key, place)).collect()
        };
        assert_eq!(check(&placed(&[])), 0, "nothing given, nothing to sort");
        assert_eq!(check(&placed(&[5, 3, 5, 1])), 1);
        assert_eq!(check(&placed(&[5, 3, 5, 1])), 1, "the same keys again");
        assert_eq!(check(&placed(&[5, 3, 4, 1])), 2, "one key changed");
        assert_eq!(check(&placed(&[5, 3, 4])), 3, "one key less");
        assert_eq!(check(&placed(&[5, 3, 4, 1])), 4, "one key more");
        assert_eq!(check(&placed(&[])), 5, "all gone");
    }
}
