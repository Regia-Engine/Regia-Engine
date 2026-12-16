// SPDX-License-Identifier: MIT
// Portions ported from Godot Engine (https://github.com/godotengine/godot, commit ed1daf0bf001),
// editor/gui/create_dialog.cpp. Copyright (c) 2014-present Godot Engine contributors (see AUTHORS.md).
// Copyright (c) 2007-2014 Juan Linietsky, Ariel Manzur. MIT licence (see docs/ported-sources.toml).
//
// Permission is hereby granted, free of charge, to any person obtaining a copy of this software
// and associated documentation files (the "Software"), to deal in the Software without restriction,
// including without limitation the rights to use, copy, modify, merge, publish, distribute, sublicense,
// and/or sell copies of the Software, and to permit persons to whom the Software is furnished to do so,
// subject to the following conditions:
//
// The above copyright notice and this permission notice shall be included in all copies or substantial
// portions of the Software.
//
// THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR IMPLIED, INCLUDING BUT NOT
// LIMITED TO THE WARRANTIES OF MERCHANTABILITY, FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN
// NO EVENT SHALL THE AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER LIABILITY,
// WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM, OUT OF OR IN CONNECTION WITH THE
// SOFTWARE OR THE USE OR OTHER DEALINGS IN THE SOFTWARE.
//! The list rules of the entity-kind picker's recent picks and favorites (ADR-13268): a recent
//! list is newest first, holds each entry once and is capped; a favorite toggles in and out at
//! the end of the list; a favorite moved onto another lands before or after it.
//!
//! Portions ported from Godot Engine (<https://github.com/godotengine/godot>),
//! `editor/gui/create_dialog.cpp` (the recent-history write: the new pick first, then the older
//! picks without it, capped; the favorite toggle; the favorites drop that removes the dragged
//! entry and inserts it before or after the drop target), Copyright (c) 2014-present Godot Engine
//! contributors, Copyright (c) 2007-2014 Juan Linietsky, Ariel Manzur, MIT licence (notice in
//! `docs/ported-sources.toml`). Re-expressed over plain `Vec`s for the Create menu, the Change kind
//! menu and `editor.create_picks`.

/// Where a moved favorite lands relative to the favorite it is dropped on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DropSide {
    /// In front of the target.
    Before,
    /// Behind the target.
    After,
}

/// Puts `item` at the front of `list`, drops any older copy of it and keeps at most `cap` entries.
pub fn note_recent<T: PartialEq>(list: &mut Vec<T>, item: T, cap: usize) {
    list.retain(|old| *old != item);
    list.insert(0, item);
    list.truncate(cap);
}

/// Adds `item` at the end of `list` when it is not there, removes it when it is. Returns whether
/// `item` is in the list afterwards.
pub fn toggle_favorite<T: PartialEq>(list: &mut Vec<T>, item: T) -> bool {
    if let Some(at) = list.iter().position(|old| *old == item) {
        list.remove(at);
        false
    } else {
        list.push(item);
        true
    }
}

/// Moves `item` before or after `target` in `list`. Returns `false` (the list unchanged) when
/// either is not in the list. Dropping an entry on itself leaves it in place.
pub fn move_favorite<T: PartialEq>(list: &mut Vec<T>, item: &T, target: &T, side: DropSide) -> bool {
    let Some(mut drop_at) = list.iter().position(|old| old == target) else {
        return false;
    };
    let Some(from) = list.iter().position(|old| old == item) else {
        return false;
    };
    let mut side = side;
    if drop_at == from {
        // The target is the entry itself: it goes back where it was.
        side = DropSide::Before;
    } else if drop_at > from {
        // Removing the entry shifts the target one slot toward the front.
        drop_at -= 1;
    }
    let moved = list.remove(from);
    match side {
        DropSide::Before => list.insert(drop_at, moved),
        DropSide::After if drop_at + 1 >= list.len() => list.push(moved),
        DropSide::After => list.insert(drop_at + 1, moved),
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recent_is_newest_first_once_and_capped() {
        let mut list = vec!["a", "b", "c"];
        note_recent(&mut list, "c", 3);
        assert_eq!(list, ["c", "a", "b"]);
        note_recent(&mut list, "d", 3);
        assert_eq!(list, ["d", "c", "a"]);
    }

    #[test]
    fn favorite_toggles_at_the_end() {
        let mut list = vec!["a"];
        assert!(toggle_favorite(&mut list, "b"));
        assert_eq!(list, ["a", "b"]);
        assert!(!toggle_favorite(&mut list, "a"));
        assert_eq!(list, ["b"]);
    }

    #[test]
    fn favorites_move_before_and_after_a_target() {
        let mut list = vec!["a", "b", "c", "d"];
        assert!(move_favorite(&mut list, &"a", &"c", DropSide::After));
        assert_eq!(list, ["b", "c", "a", "d"]);
        assert!(move_favorite(&mut list, &"d", &"b", DropSide::Before));
        assert_eq!(list, ["d", "b", "c", "a"]);
        assert!(move_favorite(&mut list, &"d", &"a", DropSide::After));
        assert_eq!(list, ["b", "c", "a", "d"]);
        assert!(move_favorite(&mut list, &"c", &"c", DropSide::After));
        assert_eq!(list, ["b", "c", "a", "d"]);
        assert!(!move_favorite(&mut list, &"x", &"a", DropSide::Before));
        assert_eq!(list, ["b", "c", "a", "d"]);
    }
}
