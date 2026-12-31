// SPDX-License-Identifier: MPL-2.0
//! Opt-in edge rules of the axis-spring law: signed-zero ties, class-number range and
//! non-finite handling.

use crate::Mode;
use crate::state::DetStateError;

/// Which zero the forward drag cap keeps when both operands of its minimum are zero.
///
/// The cap is `min(k * u * u * ..., u)`. IEEE 754 `<` treats `-0.0` and `+0.0` as equal, and the
/// Rust standard library leaves the sign of `f32::min` on such a tie unspecified, so a law ported
/// from it needs the sign its own target produced. The choice can only change the sign of a zero.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ZeroTie {
    /// A zero minimum is `+0.0` on every target.
    #[default]
    Positive,
    /// A tie of two zeros returns the second operand, here the speed `u`, with its sign.
    SecondOperand,
}

/// Range accepted for the numbers of a [`crate::hover::HoverClass`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum HoverClassRange {
    /// Speed limits, thrust, brake and jump acceleration must be at least zero.
    #[default]
    NonNegative,
    /// Any finite value; only the rest altitude must stay above zero, because the law divides by
    /// lengths derived from it. A negative number runs through the documented formulas unchanged,
    /// so a negative thrust pushes away from the wanted speed.
    AnyFinite,
}

/// What a tick does with a rate, attitude or pose that is or becomes non-finite.
///
/// Both choices refuse a non-finite start position without writing state, replace non-finite
/// velocity components with zero, and report the condition in
/// [`crate::hover::HoverOutcome::non_finite`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum HoverNonFinite {
    /// Rates and attitudes are replaced with zero before and after the tick. A tick that computes
    /// a non-finite position keeps the old pose and stops the body.
    #[default]
    Recover,
    /// Rates, attitudes and the new pose are stored as computed, so the host decides what to do
    /// with a poisoned body.
    PassThrough,
}

/// Opt-in edge rules of the axis-spring law.
///
/// The default is the engine's own behavior. The rules share the first byte of the
/// [`crate::hover::HoverParams`] encoding with the mode, so default settings keep their saved
/// bytes and hashes, and a build that does not know a rule refuses the settings.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct HoverPolicy {
    /// Signed-zero rule of the forward drag cap.
    pub zero_tie: ZeroTie,
    /// Accepted range of class numbers.
    pub class_range: HoverClassRange,
    /// Handling of non-finite rates, attitudes and poses.
    pub non_finite: HoverNonFinite,
}

const FAST: u8 = 1;
const ZERO_TIE: u8 = 1 << 1;
const CLASS_RANGE: u8 = 1 << 2;
const NON_FINITE: u8 = 1 << 3;

impl HoverPolicy {
    /// The mode bit and one bit per non-default rule.
    pub(super) fn encode(self, mode: Mode) -> u8 {
        let mut bits = 0;
        if mode == Mode::Fast {
            bits |= FAST;
        }
        if self.zero_tie == ZeroTie::SecondOperand {
            bits |= ZERO_TIE;
        }
        if self.class_range == HoverClassRange::AnyFinite {
            bits |= CLASS_RANGE;
        }
        if self.non_finite == HoverNonFinite::PassThrough {
            bits |= NON_FINITE;
        }
        bits
    }

    /// Inverse of [`Self::encode`]; an unknown bit is an error.
    pub(super) fn decode(bits: u8) -> Result<(Mode, Self), DetStateError> {
        if bits & !(FAST | ZERO_TIE | CLASS_RANGE | NON_FINITE) != 0 {
            return Err(DetStateError::bad_value("hover mode"));
        }
        let mode = if bits & FAST == 0 {
            Mode::Strict
        } else {
            Mode::Fast
        };
        let policy = Self {
            zero_tie: if bits & ZERO_TIE == 0 {
                ZeroTie::Positive
            } else {
                ZeroTie::SecondOperand
            },
            class_range: if bits & CLASS_RANGE == 0 {
                HoverClassRange::NonNegative
            } else {
                HoverClassRange::AnyFinite
            },
            non_finite: if bits & NON_FINITE == 0 {
                HoverNonFinite::Recover
            } else {
                HoverNonFinite::PassThrough
            },
        };
        Ok((mode, policy))
    }
}

#[cfg(test)]
mod tests {
    use super::{HoverClassRange, HoverNonFinite, HoverPolicy, ZeroTie};
    use crate::Mode;

    #[test]
    fn default_policy_keeps_the_mode_byte_and_unknown_bits_are_refused() {
        let default = HoverPolicy::default();
        assert_eq!(default.encode(Mode::Strict), 0);
        assert_eq!(default.encode(Mode::Fast), 1);
        for bits in 0..16u8 {
            let (mode, policy) = HoverPolicy::decode(bits).expect("known bits");
            assert_eq!(policy.encode(mode), bits);
        }
        for bits in 16..=u8::MAX {
            assert!(HoverPolicy::decode(bits).is_err(), "byte {bits}");
        }
        let all = HoverPolicy {
            zero_tie: ZeroTie::SecondOperand,
            class_range: HoverClassRange::AnyFinite,
            non_finite: HoverNonFinite::PassThrough,
        };
        assert_eq!(all.encode(Mode::Fast), 15);
    }
}
