// SPDX-License-Identifier: MPL-2.0
//! Applies [`MobileScreen`] to open windows when it changes (spec 140 § 4 rule 5, § 6.1).

use crate::{MobileScreen, ScreenOrientation};

/// The window calls a [`MobileScreen`] change ends in.
pub(crate) trait MobileScreenTarget {
    /// Restricts the orientations and asks the OS to re-evaluate the current one.
    fn set_orientation(&self, orientation: ScreenOrientation);
    /// Defers the system's edge gestures, or stops deferring them.
    fn set_defer_edge_gestures(&self, defer: bool);
    /// Hides or shows the home indicator.
    fn set_home_indicator_hidden(&self, hidden: bool);
}

/// The [`MobileScreen`] each open window has, keyed by `K`.
#[derive(Debug)]
pub(crate) struct MobileScreenSync<K> {
    applied: Vec<(K, MobileScreen)>,
}

impl<K> Default for MobileScreenSync<K> {
    fn default() -> Self {
        Self { applied: Vec::new() }
    }
}

impl<K: Copy + PartialEq> MobileScreenSync<K> {
    /// A window was created with `screen`.
    pub(crate) fn opened(&mut self, key: K, screen: MobileScreen) {
        self.closed(key);
        self.applied.push((key, screen));
    }

    /// A window closed.
    pub(crate) fn closed(&mut self, key: K) {
        self.applied.retain(|(k, _)| *k != key);
    }

    /// Brings the window `key` to `wanted`, calling only the setters whose value changed. Returns
    /// whether it called any.
    pub(crate) fn sync(&mut self, key: K, wanted: MobileScreen, target: &impl MobileScreenTarget) -> bool {
        let index = self.applied.iter().position(|(k, _)| *k == key);
        let current = index.map(|i| self.applied[i].1);
        if current == Some(wanted) {
            return false;
        }
        if current.is_none_or(|c| c.orientation != wanted.orientation) {
            target.set_orientation(wanted.orientation);
        }
        if current.is_none_or(|c| c.defer_system_edge_gestures != wanted.defer_system_edge_gestures) {
            target.set_defer_edge_gestures(wanted.defer_system_edge_gestures);
        }
        if current.is_none_or(|c| c.hide_home_indicator != wanted.hide_home_indicator) {
            target.set_home_indicator_hidden(wanted.hide_home_indicator);
        }
        match index {
            Some(i) => self.applied[i].1 = wanted,
            None => self.applied.push((key, wanted)),
        }
        true
    }

    /// The value every open window has; `None` with no window or while they differ.
    pub(crate) fn applied(&self) -> Option<MobileScreen> {
        let (_, first) = *self.applied.first()?;
        self.applied
            .iter()
            .all(|(_, screen)| *screen == first)
            .then_some(first)
    }
}
