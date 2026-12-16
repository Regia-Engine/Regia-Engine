// SPDX-License-Identifier: MPL-2.0
//! Explicit key-label presets. Device events and saved bindings always use physical codes.
//!
//! Layout facts: <https://colemak.com/> and the French layout in
//! <https://www.w3.org/TR/uievents-code/>. Original Regia implementation (ADR-8034). Colemak-DH,
//! Belgian AZERTY, revised French AZERTY (AFNOR NF Z71-300) and the keys beyond the letter block
//! follow the public xkeyboard-config symbol tables (`symbols/us` variant `colemak_dh`,
//! `symbols/be` `basic`, `symbols/fr` `basic` and `afnor`; MIT licence, layout facts only;
//! <https://gitlab.freedesktop.org/xkeyboard-config/xkeyboard-config>; ADR-10238).

use crate::{InputSource, KeyCode};

/// Labels for the 30 keys in the main letter block ([`KeyboardLayout::keys`]) and the other
/// printable keys ([`KeyboardLayout::extended_keys`]), independent of the OS text layout.
///
/// Use a preset when constructing bindings or displaying their labels. Do not translate
/// [`regia_platform::KeyboardInput::physical_key`] through it: those events already name
/// physical positions. No preset changes existing bindings or user overrides.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum KeyboardLayout {
    /// US QWERTY labels.
    Qwerty,
    /// Original Colemak labels (not Colemak-DH).
    Colemak,
    /// Classic French AZERTY labels (not Belgian or the revised French standard).
    Azerty,
    /// Colemak-DH labels (the current standard, M on the home row; the angle-mod bottom row of
    /// xkeyboard-config's `us(colemak_dh)`: X C D V on the four keys right of the ISO key, Z on
    /// both the ISO key and the B position for ANSI boards).
    ColemakDh,
    /// Belgian AZERTY labels (`=` where classic French has `!`).
    AzertyBelgian,
    /// Revised French AZERTY (AFNOR NF Z71-300, 2019) labels.
    AzertyAfnor,
}

/// The printable keys outside the letter block, in key order: the number row, the punctuation
/// right of the letter rows, and the ISO key right of the left Shift.
const EXTENDED: [&str; 18] = [
    "Backquote",
    "Digit1",
    "Digit2",
    "Digit3",
    "Digit4",
    "Digit5",
    "Digit6",
    "Digit7",
    "Digit8",
    "Digit9",
    "Digit0",
    "Minus",
    "Equal",
    "BracketLeft",
    "BracketRight",
    "Backslash",
    "Quote",
    "IntlBackslash",
];

const PHYSICAL: [&str; 30] = [
    "KeyQ",
    "KeyW",
    "KeyE",
    "KeyR",
    "KeyT",
    "KeyY",
    "KeyU",
    "KeyI",
    "KeyO",
    "KeyP",
    "KeyA",
    "KeyS",
    "KeyD",
    "KeyF",
    "KeyG",
    "KeyH",
    "KeyJ",
    "KeyK",
    "KeyL",
    "Semicolon",
    "KeyZ",
    "KeyX",
    "KeyC",
    "KeyV",
    "KeyB",
    "KeyN",
    "KeyM",
    "Comma",
    "Period",
    "Slash",
];

impl KeyboardLayout {
    /// Supported presets in stable display order.
    pub const ALL: [Self; 6] = [
        Self::Qwerty,
        Self::Colemak,
        Self::Azerty,
        Self::ColemakDh,
        Self::AzertyBelgian,
        Self::AzertyAfnor,
    ];

    /// Stable lowercase preset name for host settings and the agent protocol.
    pub const fn name(self) -> &'static str {
        match self {
            Self::Qwerty => "qwerty",
            Self::Colemak => "colemak",
            Self::Azerty => "azerty",
            Self::ColemakDh => "colemak_dh",
            Self::AzertyBelgian => "azerty_be",
            Self::AzertyAfnor => "azerty_afnor",
        }
    }

    /// Parses a preset name, ignoring ASCII case. Unknown names return `None`.
    pub fn parse(name: &str) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|layout| layout.name().eq_ignore_ascii_case(name))
    }

    /// `(label, physical code)` pairs in top-to-bottom, left-to-right order.
    ///
    /// Only the 30 letter-block keys are included; the number row and the other printable keys
    /// are [`Self::extended_keys`]. Modifiers, function keys, Backspace and CapsLock remain
    /// explicit physical [`KeyCode`] bindings. This avoids ambiguous labels from OS remaps or
    /// shifted/AltGr characters.
    pub fn keys(self) -> impl ExactSizeIterator<Item = (&'static str, &'static str)> {
        let labels = match self {
            Self::Qwerty => [
                "Q", "W", "E", "R", "T", "Y", "U", "I", "O", "P", "A", "S", "D", "F", "G", "H", "J", "K",
                "L", ";", "Z", "X", "C", "V", "B", "N", "M", ",", ".", "/",
            ],
            Self::Colemak => [
                "Q", "W", "F", "P", "G", "J", "L", "U", "Y", ";", "A", "R", "S", "T", "D", "H", "N", "E",
                "I", "O", "Z", "X", "C", "V", "B", "K", "M", ",", ".", "/",
            ],
            Self::Azerty => [
                "A", "Z", "E", "R", "T", "Y", "U", "I", "O", "P", "Q", "S", "D", "F", "G", "H", "J", "K",
                "L", "M", "W", "X", "C", "V", "B", "N", ",", ";", ":", "!",
            ],
            Self::ColemakDh => [
                "Q", "W", "F", "P", "B", "J", "L", "U", "Y", ";", "A", "R", "S", "T", "G", "M", "N", "E",
                "I", "O", "X", "C", "D", "V", "Z", "K", "H", ",", ".", "/",
            ],
            Self::AzertyBelgian => [
                "A", "Z", "E", "R", "T", "Y", "U", "I", "O", "P", "Q", "S", "D", "F", "G", "H", "J", "K",
                "L", "M", "W", "X", "C", "V", "B", "N", ",", ";", ":", "=",
            ],
            Self::AzertyAfnor => [
                "A", "Z", "E", "R", "T", "Y", "U", "I", "O", "P", "Q", "S", "D", "F", "G", "H", "J", "K",
                "L", "M", "W", "X", "C", "V", "B", "N", ".", ",", ":", ";",
            ],
        };
        labels.into_iter().zip(PHYSICAL)
    }

    /// `(label, physical code)` pairs of the printable keys outside the letter block, in key
    /// order: Backquote, Digit1 to Digit0, Minus, Equal, BracketLeft, BracketRight, Backslash,
    /// Quote and IntlBackslash (ADR-10238).
    ///
    /// Labels are the unshifted character, except the number row's Digit keys, which carry
    /// their digit on every preset (AZERTY keycaps print it too; there it is the shifted level).
    /// A key the layout leaves unassigned is skipped (US QWERTY has no character on the ISO key).
    /// A dead key carries its accent (`^`). These keys are not in [`Self::keys`], so
    /// [`Self::physical_key`] and [`Self::key_label`] keep resolving the letter block only; use
    /// [`Self::extended_physical_key`] and [`Self::extended_key_label`] for every printable key.
    pub fn extended_keys(self) -> impl Iterator<Item = (&'static str, &'static str)> {
        const DIGITS: [&str; 10] = ["1", "2", "3", "4", "5", "6", "7", "8", "9", "0"];
        let (backquote, rest): (&'static str, [Option<&'static str>; 7]) = match self {
            Self::Qwerty => (
                "`",
                [
                    Some("-"),
                    Some("="),
                    Some("["),
                    Some("]"),
                    Some("\\"),
                    Some("'"),
                    None,
                ],
            ),
            Self::Colemak => (
                "`",
                [
                    Some("-"),
                    Some("="),
                    Some("["),
                    Some("]"),
                    Some("\\"),
                    Some("'"),
                    Some("-"),
                ],
            ),
            Self::ColemakDh => (
                "`",
                [
                    Some("-"),
                    Some("="),
                    Some("["),
                    Some("]"),
                    Some("\\"),
                    Some("'"),
                    Some("Z"),
                ],
            ),
            Self::Azerty => (
                "²",
                [
                    Some(")"),
                    Some("="),
                    Some("^"),
                    Some("$"),
                    Some("*"),
                    Some("ù"),
                    Some("<"),
                ],
            ),
            Self::AzertyBelgian => (
                "²",
                [
                    Some(")"),
                    Some("-"),
                    Some("^"),
                    Some("$"),
                    Some("µ"),
                    Some("ù"),
                    Some("<"),
                ],
            ),
            Self::AzertyAfnor => (
                "@",
                [
                    Some("'"),
                    Some("^"),
                    Some("-"),
                    Some("+"),
                    Some("*"),
                    Some("/"),
                    Some("<"),
                ],
            ),
        };
        std::iter::once(Some(backquote))
            .chain(DIGITS.map(Some))
            .chain(rest)
            .zip(EXTENDED)
            .filter_map(|(label, physical)| label.map(|l| (l, physical)))
    }

    /// Resolves a label of any printable key to a physical key, ignoring ASCII case: the letter
    /// block first ([`Self::physical_key`]), then [`Self::extended_keys`] in key order, so a
    /// label printed on two keys resolves to the first (Colemak's ISO key `-` to `Minus`,
    /// Colemak-DH's `Z` to `KeyB`). `None` for unknown labels, as [`Self::physical_key`].
    pub fn extended_physical_key(self, label: &str) -> Option<KeyCode> {
        self.physical_key(label).or_else(|| {
            self.extended_keys()
                .find(|(candidate, _)| candidate.eq_ignore_ascii_case(label))
                .map(|(_, physical)| KeyCode::new(physical))
        })
    }

    /// The preset's label for any printable key: the letter block ([`Self::key_label`]) or
    /// [`Self::extended_keys`]. `None` for modifiers, function keys, Space, Backspace and the
    /// like, and for a key the layout leaves unassigned.
    pub fn extended_key_label(self, key: &KeyCode) -> Option<&'static str> {
        self.key_label(key).or_else(|| {
            self.extended_keys()
                .find(|(_, physical)| *physical == key.as_str())
                .map(|(label, _)| label)
        })
    }

    /// Resolves one letter-block label to a physical key, ignoring ASCII case.
    ///
    /// Unknown labels, physical code strings, chords and shifted characters return
    /// `None`; use [`KeyCode::new`] directly for an already physical binding.
    pub fn physical_key(self, label: &str) -> Option<KeyCode> {
        self.keys()
            .find(|(candidate, _)| candidate.eq_ignore_ascii_case(label))
            .map(|(_, physical)| KeyCode::new(physical))
    }

    /// The preset's uppercase/unshifted label for a physical letter-block key.
    ///
    /// Returns `None` outside the letter block. The host can fall back to
    /// [`KeyCode::as_str`] for those keys.
    pub fn key_label(self, key: &KeyCode) -> Option<&'static str> {
        self.keys()
            .find(|(_, physical)| *physical == key.as_str())
            .map(|(label, _)| label)
    }

    /// Every physical key whose preset label is `logical`, ignoring case: the letter block
    /// first, then [`Self::extended_keys`], each in key order. Colemak-DH's `z` returns `KeyB`
    /// and `IntlBackslash`; an unknown label returns an empty list. The OS-aware lookup is
    /// [`crate::Keyboard::physical_keys`] (ADR-14602).
    pub fn physical_keys(self, logical: &str) -> Vec<KeyCode> {
        let wanted = logical.to_lowercase();
        self.keys()
            .chain(self.extended_keys())
            .filter(|(label, _)| label.to_lowercase() == wanted)
            .map(|(_, physical)| KeyCode::new(physical))
            .collect()
    }

    /// Positional movement in up/down/left/right order, ready for a host's action.
    ///
    /// Every layout uses the same physical W/S/A/D positions. Their labels are
    /// W/S/A/D on QWERTY, W/R/A/S on Colemak and Colemak-DH, and Z/S/Q/D on the three AZERTY
    /// presets. This builds a
    /// source only; the host chooses the action and whether to replace any binding.
    pub fn movement_keys(self) -> InputSource {
        InputSource::keys2d("KeyW", "KeyS", "KeyA", "KeyD")
    }
}
