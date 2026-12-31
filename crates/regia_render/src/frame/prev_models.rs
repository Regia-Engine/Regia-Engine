// SPDX-License-Identifier: MPL-2.0
//! Each object's model matrix of the previous frame, for motion vectors.
//!
//! The matrices are kept in draw order next to an id → position index. A frame that draws the
//! same objects in the same order as the last one, the usual case, overwrites the matrices in
//! place and leaves the index alone, however many objects moved; only a changed list of objects
//! builds the index again.

use crate::key_hash::KeyMap;

/// A model matrix, column major.
type Model = [[f32; 4]; 4];

/// The models the last frame drew with, by object key.
#[derive(Default)]
pub(super) struct PrevModels {
    /// `(object, model)` in draw order.
    entries: Vec<(u64, Model)>,
    /// Position in `entries` of each object's last draw.
    index: KeyMap<u64, u32>,
}

impl PrevModels {
    /// Forgets every model.
    pub(super) fn clear(&mut self) {
        self.entries.clear();
        self.index.clear();
    }

    /// Release burst capacity without disturbing last-frame velocity lookups.
    pub(super) fn trim(&mut self) {
        crate::runtime::trim_identity_table(&mut self.index);
        if self.entries.capacity() > self.entries.len().saturating_mul(4).max(256) {
            self.entries.shrink_to(self.entries.len().saturating_mul(2));
        }
    }

    /// The model `object` last drew with.
    pub(super) fn get(&self, object: u64) -> Option<&Model> {
        let &at = self.index.get(&object)?;
        self.entries.get(at as usize).map(|(_, model)| model)
    }

    /// [`Self::get`] for the draw at position `at` of this frame: no hash lookup when the last
    /// frame had the same object there.
    pub(super) fn get_at(&self, at: usize, object: u64) -> Option<&Model> {
        // An object drawn more than once keeps its last draw's model, which only the index knows.
        if self.index.len() == self.entries.len()
            && let Some((id, model)) = self.entries.get(at)
            && *id == object
        {
            return Some(model);
        }
        self.get(object)
    }

    /// Replaces the models with this frame's draws, `(object, model)` in draw order. The last
    /// draw of an object wins.
    pub(super) fn set(&mut self, draws: impl Iterator<Item = (u64, Model)>) {
        let mut same = true;
        let mut len = 0;
        for (object, model) in draws {
            match self.entries.get_mut(len) {
                Some(entry) => {
                    same &= entry.0 == object;
                    *entry = (object, model);
                }
                None => {
                    same = false;
                    self.entries.push((object, model));
                }
            }
            len += 1;
        }
        if same && len == self.entries.len() {
            return;
        }
        self.entries.truncate(len);
        self.index.clear();
        self.index.extend(
            self.entries
                .iter()
                .enumerate()
                .map(|(at, &(object, _))| (object, at as u32)),
        );
    }

    /// The stored models.
    pub(super) fn values_mut(&mut self) -> impl Iterator<Item = &mut Model> {
        self.entries.iter_mut().map(|(_, model)| model)
    }
}

#[cfg(test)]
mod tests {
    use super::{Model, PrevModels};
    use crate::key_hash::KeyMap;

    fn model(x: f32) -> Model {
        let mut model = [[0.0; 4]; 4];
        model[3][0] = x;
        model
    }

    #[test]
    fn idle_sweep_trims_the_motion_index_after_a_burst() {
        let mut renderer = crate::FrameRenderer::new();
        renderer.prev_models.set((1..8193).map(|id| (id, model(0.0))));
        renderer.prev_models.set(std::iter::once((7, model(0.5))));
        renderer.evict(256, false);
        assert_eq!(renderer.prev_models.get(7), Some(&model(0.5)));
        assert!(renderer.prev_models.index.capacity() <= 256);
        assert!(renderer.prev_models.entries.capacity() <= 256);
    }

    /// The store answers like a map cleared and filled each frame, for object lists that stay,
    /// grow, shrink, reorder and name an object twice, at right and wrong position hints.
    #[test]
    fn answers_like_a_map_filled_every_frame() {
        let frames: [&[u64]; 9] = [
            &[1, 2, 3, 4],
            &[1, 2, 3, 4],
            &[1, 2, 3, 4, 5],
            &[1, 3, 2, 4, 5],
            &[1, 3],
            &[1, 3, 1],
            &[1, 3, 1],
            &[],
            &[7, 1],
        ];
        let mut store = PrevModels::default();
        for (frame, ids) in frames.iter().enumerate() {
            let draws: Vec<(u64, Model)> = ids
                .iter()
                .enumerate()
                .map(|(i, &id)| (id, model((frame * 100 + i) as f32)))
                .collect();
            store.set(draws.iter().copied());
            let map: KeyMap<u64, Model> = draws.iter().copied().collect();
            for id in 0..9u64 {
                assert_eq!(store.get(id), map.get(&id), "frame {frame}, object {id}");
                for at in 0..6 {
                    assert_eq!(
                        store.get_at(at, id),
                        map.get(&id),
                        "frame {frame}, object {id} at {at}"
                    );
                }
            }
        }
        store.clear();
        assert!(store.get(1).is_none() && store.get_at(0, 7).is_none());
    }
}
