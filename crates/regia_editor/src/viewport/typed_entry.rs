// SPDX-License-Identifier: MPL-2.0
//! The typed coordinate and distance grammar a transform drag accepts (ADR-15263).
//!
//! While a move, rotate, scale or draw drag is active, typing digits opens an inline numeric
//! field. The text a user types is one of five forms, parsed here into a `TypedEntry` so the
//! drag can turn it into an exact transform:
//!
//! | Form | Example | Meaning |
//! |---|---|---|
//! | Plain number | `2`, `90`, `3cm` | Distance along the drag or constraint axis (meters), an angle (degrees), or a scale factor. A trailing length unit (`mm cm m km in ft yd mi`) or angle unit (`deg °`) converts the value. |
//! | Absolute | `1,2,3` | Place at `x,y,z` (meters; a missing `z` is zero). |
//! | Relative | `@1,2,3` | Move by `dx,dy,dz` (meters). |
//! | Angle only | `<45` | Turn by `angle` (degrees). |
//! | Polar | `5@45` | Move `distance` at `angle` (meters, degrees). |
//!
//! Parsing never panics and never returns a non-finite number. A failed parse is `TypedEntryError`
//! with a stable code for the agent surface and a message for the field's tooltip. The grammar is
//! a small, hand-written scanner: a leading `@` names a relative offset, a leading `<` an angle,
//! an infix `@` a polar distance-at-angle, commas separate absolute or relative components, and a
//! trailing unit suffix tags the preceding number. Lengths convert to meters and angles to degrees
//! through the inspector's expression unit table ([`crate::inspector::expr::unit`]), so a typed
//! `3 ft` and the readout's `Moved 3.000 ft` agree.

use regia_core::math::Vec3;

/// The longest typed entry the parser reads (bytes).
pub const MAX_ENTRY_LEN: usize = 32;

/// A unit a typed number may carry, already resolved to its base-unit factor.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Unit {
    /// A length unit: the factor is meters per one (`0.01` for `cm`, `1.0` for `m`).
    Length {
        /// Meters per one of this unit.
        meters: f32,
    },
    /// An angle unit: the factor is degrees per one (`1.0` for `deg` and `°`).
    Angle {
        /// Degrees per one of this unit.
        degrees: f32,
    },
}

impl Unit {
    /// The length unit spelled `name` (`"cm"`, `"m"`), if any.
    fn length(name: &str) -> Option<Self> {
        let factor = crate::inspector::expr::unit(name)?;
        if !matches!(factor.dimension, crate::inspector::expr::Dimension::Length) {
            return None;
        }
        Some(Self::Length {
            meters: factor.factor as f32,
        })
    }

    /// The angle unit spelled `name` (`"deg"`, `"°"`), if any.
    fn angle(name: &str) -> Option<Self> {
        let factor = crate::inspector::expr::unit(name)?;
        if !matches!(factor.dimension, crate::inspector::expr::Dimension::Angle) {
            return None;
        }
        Some(Self::Angle {
            degrees: factor.factor as f32,
        })
    }
}

/// A parsed typed entry during a transform drag.
#[derive(Debug, Clone, PartialEq)]
pub enum TypedEntry {
    /// A plain number for the active tool. `value` is the raw number and `unit` the trailing unit
    /// (a length unit for a distance, an angle unit for a rotation; `None` leaves the tool's own
    /// default, so a bare number scales, rotates in degrees and moves in meters).
    Amount {
        /// The raw number as typed.
        value: f32,
        /// The trailing unit, if any.
        unit: Option<Unit>,
    },
    /// Absolute coordinates `x,y[,z]`, meters.
    Absolute(Vec3),
    /// A relative offset `@dx,dy[,dz]`, meters.
    Relative(Vec3),
    /// A distance at an angle `distance@angle`: meters and degrees.
    Polar {
        /// The distance, meters.
        distance: f32,
        /// The angle, degrees.
        angle_deg: f32,
    },
    /// An angle alone `<angle`, degrees.
    Angle {
        /// The angle, degrees.
        angle_deg: f32,
    },
}

impl TypedEntry {
    /// How many editable fields the entry has, for **Tab** cycling between them.
    #[must_use]
    pub fn field_count(&self) -> usize {
        match self {
            Self::Amount { .. } | Self::Angle { .. } => 1,
            Self::Polar { .. } => 2,
            Self::Absolute(_) | Self::Relative(_) => 3,
        }
    }

    /// The canonical distance in meters an entry carries, when the active tool measures a length.
    /// `None` for an angle-only entry, an entry carrying an angle unit, or a non-finite result.
    #[must_use]
    pub fn distance_meters(&self) -> Option<f32> {
        let meters = match self {
            Self::Amount { value, unit: None } => *value,
            Self::Amount {
                value,
                unit: Some(Unit::Length { meters }),
            } => value * meters,
            Self::Amount {
                unit: Some(Unit::Angle { .. }),
                ..
            }
            | Self::Angle { .. } => return None,
            Self::Absolute(v) | Self::Relative(v) => v.length(),
            Self::Polar { distance, .. } => *distance,
        };
        meters.is_finite().then_some(meters)
    }

    /// The canonical angle in degrees an entry carries, when the active tool measures a turn.
    /// `None` for a coordinate entry, an entry carrying a length unit, or a non-finite result.
    #[must_use]
    pub fn angle_degrees(&self) -> Option<f32> {
        let degrees = match self {
            Self::Amount { value, unit: None } => *value,
            Self::Amount {
                value,
                unit: Some(Unit::Angle { degrees }),
            } => value * degrees,
            Self::Amount {
                unit: Some(Unit::Length { .. }),
                ..
            }
            | Self::Absolute(_)
            | Self::Relative(_) => return None,
            Self::Angle { angle_deg } | Self::Polar { angle_deg, .. } => *angle_deg,
        };
        degrees.is_finite().then_some(degrees)
    }
}

/// Why a typed entry was refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TypedEntryError {
    /// The agent error code: `typed_empty`, `typed_too_long`, `typed_syntax`, `typed_unit_mismatch`,
    /// `typed_not_finite`.
    pub code: &'static str,
    /// What is wrong, for the field's tooltip and the agent's message.
    pub message: String,
}

impl std::fmt::Display for TypedEntryError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.code, self.message)
    }
}

impl std::error::Error for TypedEntryError {}

fn err(code: &'static str, message: impl Into<String>) -> TypedEntryError {
    TypedEntryError {
        code,
        message: message.into(),
    }
}

/// One number with an optional trailing unit, from the scanner.
struct Number {
    value: f32,
    unit: Option<Unit>,
}

/// Splits `text` into a leading finite number (with optional sign, decimal point, exponent and
/// trailing unit after optional whitespace) and the remainder. Returns `Ok(None)` when no number
/// leads the text, or `Err(typed_not_finite)` when the number overflows `f32`.
fn leading_number(text: &str) -> Result<Option<(Number, &str)>, TypedEntryError> {
    let text = text.trim_start();
    let bytes = text.as_bytes();
    let mut i = 0;
    if matches!(bytes.first(), Some(b'+' | b'-')) {
        i += 1;
    }
    let mut has_digit = false;
    let mut has_dot = false;
    while let Some(&b) = bytes.get(i) {
        if b.is_ascii_digit() {
            has_digit = true;
            i += 1;
        } else if b == b'.' && !has_dot {
            has_dot = true;
            i += 1;
        } else {
            break;
        }
    }
    if !has_digit {
        return Ok(None);
    }
    // An exponent only when digits follow (`1e-3`, `1.5e2`), matching `inspector::expr`.
    if matches!(bytes.get(i), Some(b'e' | b'E')) {
        let digit_at = |k: usize| bytes.get(k).is_some_and(u8::is_ascii_digit);
        let has_sign = matches!(bytes.get(i + 1), Some(b'+' | b'-'));
        if digit_at(i + 1) || (has_sign && digit_at(i + 2)) {
            i += if has_sign { 2 } else { 1 };
            while bytes.get(i).is_some_and(u8::is_ascii_digit) {
                i += 1;
            }
        }
    }
    let (raw, rest) = text.split_at(i);
    let value = match raw.parse::<f32>() {
        Ok(v) if v.is_finite() => v,
        Ok(_) => return Err(err("typed_not_finite", format!("`{raw}` is not a finite number"))),
        Err(_) => return Ok(None),
    };
    // Optional whitespace before a trailing unit (`3 ft`, `90 deg`).
    let rest_trimmed = rest.trim_start();
    let mut unit = None;
    let mut unit_len = 0;
    for &name in UNITS_SPELLINGS {
        let matched = if name.is_ascii() {
            rest_trimmed
                .get(..name.len())
                .is_some_and(|prefix| prefix.eq_ignore_ascii_case(name))
        } else {
            rest_trimmed.starts_with(name)
        };
        if matched && name.len() > unit_len {
            unit_len = name.len();
            unit = Some(name);
        }
    }
    let rest = if unit_len > 0 {
        &rest_trimmed[unit_len..]
    } else {
        rest
    };
    // A length unit is valid on any number; an angle unit only where the caller accepts it.
    let unit = unit.and_then(|name| Unit::length(name).or_else(|| Unit::angle(name)));
    Ok(Some((Number { value, unit }, rest)))
}

/// Unit spellings, longest first so `km` wins over `k`-only prefixes (there are none, but order
/// keeps the match unambiguous).
const UNITS_SPELLINGS: &[&str] = &["deg", "cm", "km", "in", "ft", "yd", "mi", "mm", "m", "°"];

/// A scanned number whose unit, if any, must be a length.
fn length_number(number: Number) -> Result<f32, TypedEntryError> {
    match number.unit {
        Some(Unit::Length { meters }) => Ok(number.value * meters),
        Some(Unit::Angle { .. }) => Err(err(
            "typed_unit_mismatch",
            "the coordinate is a length, not an angle",
        )),
        None => Ok(number.value),
    }
}

/// Parses a typed entry into its structured form.
///
/// # Errors
///
/// [`TypedEntryError`] with the code of what is wrong.
pub fn parse(text: &str) -> Result<TypedEntry, TypedEntryError> {
    let text = text.trim();
    if text.is_empty() {
        return Err(err("typed_empty", "type a distance, coordinates, or an angle"));
    }
    if text.len() > MAX_ENTRY_LEN {
        return Err(err(
            "typed_too_long",
            format!("entries are at most {MAX_ENTRY_LEN} bytes"),
        ));
    }
    let finite = |value: f32| value.is_finite();

    // A leading `<` is an angle-only entry: `<45` (optionally `<45deg`).
    if let Some(rest) = text.strip_prefix('<') {
        let (number, rest) = leading_number(rest)?
            .ok_or_else(|| err("typed_syntax", format!("`{text}`: an angle after `<`")))?;
        if !rest.trim().is_empty() {
            return Err(err("typed_syntax", format!("`{text}`: nothing after the angle")));
        }
        let angle_deg = match number.unit {
            Some(Unit::Angle { degrees }) => number.value * degrees,
            Some(Unit::Length { .. }) => {
                return Err(err(
                    "typed_unit_mismatch",
                    format!("`{text}`: an angle, not a length"),
                ));
            }
            None => number.value,
        };
        return finite(angle_deg)
            .then_some(TypedEntry::Angle { angle_deg })
            .ok_or_else(|| err("typed_not_finite", format!("`{text}` is not a finite angle")));
    }

    // A leading `@` is a relative offset: `@dx,dy[,dz]`.
    if let Some(rest) = text.strip_prefix('@') {
        let (components, count) = split_components(rest)?;
        if count != 2 && count != 3 {
            return Err(err(
                "typed_syntax",
                format!("`{text}`: a relative offset is `@dx,dy` or `@dx,dy,dz`"),
            ));
        }
        return Ok(TypedEntry::Relative(to_vec3(&components[..count], text)?));
    }

    // An infix `@` is a polar entry: `distance@angle`.
    if let Some(at) = text.find('@') {
        let (distance_text, angle_text) = text.split_at(at);
        let (distance, rest) = leading_number(distance_text)?
            .ok_or_else(|| err("typed_syntax", format!("`{text}`: a distance before `@`")))?;
        if !rest.trim().is_empty() {
            return Err(err("typed_syntax", format!("`{text}`: a distance before `@`")));
        }
        let (angle, rest) = leading_number(&angle_text[1..])?
            .ok_or_else(|| err("typed_syntax", format!("`{text}`: an angle after `@`")))?;
        if !rest.trim().is_empty() {
            return Err(err("typed_syntax", format!("`{text}`: an angle after `@`")));
        }
        let distance = match distance.unit {
            Some(Unit::Length { meters }) => distance.value * meters,
            Some(Unit::Angle { .. }) => {
                return Err(err(
                    "typed_unit_mismatch",
                    format!("`{text}`: a distance, not an angle"),
                ));
            }
            None => distance.value,
        };
        let angle_deg = match angle.unit {
            Some(Unit::Angle { degrees }) => angle.value * degrees,
            Some(Unit::Length { .. }) => {
                return Err(err(
                    "typed_unit_mismatch",
                    format!("`{text}`: an angle, not a length"),
                ));
            }
            None => angle.value,
        };
        if !finite(distance) || !finite(angle_deg) {
            return Err(err("typed_not_finite", format!("`{text}` is not finite")));
        }
        return Ok(TypedEntry::Polar { distance, angle_deg });
    }

    // Comma-separated components are absolute coordinates: `x,y[,z]`.
    let (components, count) = split_components(text)?;
    if count == 2 || count == 3 {
        return Ok(TypedEntry::Absolute(to_vec3(&components[..count], text)?));
    }

    // A single number is an amount along the drag or constraint axis.
    let (number, rest) =
        leading_number(text)?.ok_or_else(|| err("typed_syntax", format!("`{text}` is not a number")))?;
    if !rest.trim().is_empty() {
        return Err(err(
            "typed_syntax",
            format!("`{text}`: a number, `x,y[,z]`, `@dx,dy[,dz]`, `<angle`, or `distance@angle`"),
        ));
    }
    let converted = match number.unit {
        Some(Unit::Length { meters }) => number.value * meters,
        Some(Unit::Angle { degrees }) => number.value * degrees,
        None => number.value,
    };
    if !finite(number.value) || !finite(converted) {
        return Err(err(
            "typed_not_finite",
            format!("`{text}` is not a finite number"),
        ));
    }
    Ok(TypedEntry::Amount {
        value: number.value,
        unit: number.unit,
    })
}

/// Splits `text` on commas into up to 3 non-empty trimmed components without heap allocation.
fn split_components(text: &str) -> Result<([&str; 3], usize), TypedEntryError> {
    let mut parts = [""; 3];
    let mut count = 0;
    for raw in text.split(',') {
        let part = raw.trim();
        if part.is_empty() {
            return Err(err("typed_syntax", format!("`{text}` has an empty component")));
        }
        if count == 3 {
            return Err(err(
                "typed_syntax",
                format!("`{text}`: coordinates have at most 3 components"),
            ));
        }
        parts[count] = part;
        count += 1;
    }
    Ok((parts, count))
}

/// Parses two or three components (each optionally unit-suffixed) into a canonical `Vec3` in meters.
fn to_vec3(components: &[&str], whole: &str) -> Result<Vec3, TypedEntryError> {
    let mut values = [0.0_f32; 3];
    for (i, component) in components.iter().enumerate() {
        let (number, rest) = leading_number(component)?.ok_or_else(|| {
            err(
                "typed_syntax",
                format!("`{whole}`: component `{component}` is not a number"),
            )
        })?;
        if !rest.trim().is_empty() {
            return Err(err(
                "typed_syntax",
                format!(
                    "`{whole}`: unexpected `{}` after component `{component}`",
                    rest.trim()
                ),
            ));
        }
        values[i] = length_number(number)?;
    }
    if values.iter().any(|v| !v.is_finite()) {
        return Err(err("typed_not_finite", format!("`{whole}` is not finite")));
    }
    Ok(Vec3::new(values[0], values[1], values[2]))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn amount(value: f32) -> TypedEntry {
        TypedEntry::Amount { value, unit: None }
    }

    #[test]
    fn parses_a_plain_amount() {
        assert_eq!(parse("2").expect("amount"), amount(2.0));
        assert_eq!(parse("-4.5").expect("amount"), amount(-4.5));
        assert_eq!(parse("90").expect("amount"), amount(90.0));
    }

    #[test]
    fn parses_a_length_unit_into_the_amount() {
        assert_eq!(
            parse("3cm").expect("cm"),
            TypedEntry::Amount {
                value: 3.0,
                unit: Some(Unit::Length { meters: 0.01 })
            }
        );
        assert_eq!(
            parse("3m").expect("m"),
            TypedEntry::Amount {
                value: 3.0,
                unit: Some(Unit::Length { meters: 1.0 })
            }
        );
        assert_eq!(
            parse("90deg").expect("deg"),
            TypedEntry::Amount {
                value: 90.0,
                unit: Some(Unit::Angle { degrees: 1.0 })
            }
        );
    }

    #[test]
    fn parses_absolute_coordinates_in_meters() {
        assert_eq!(
            parse("1,2").expect("xy"),
            TypedEntry::Absolute(Vec3::new(1.0, 2.0, 0.0))
        );
        assert_eq!(
            parse("1,2,3").expect("xyz"),
            TypedEntry::Absolute(Vec3::new(1.0, 2.0, 3.0))
        );
        assert_eq!(
            parse("-1,2,3").expect("neg"),
            TypedEntry::Absolute(Vec3::new(-1.0, 2.0, 3.0))
        );
    }

    #[test]
    fn absolute_components_accept_a_length_unit() {
        // A unit converts the component it follows: each component may carry its own.
        assert_eq!(
            parse("100cm,200cm").expect("cm"),
            TypedEntry::Absolute(Vec3::new(1.0, 2.0, 0.0))
        );
        assert_eq!(
            parse("100,200cm").expect("mixed"),
            TypedEntry::Absolute(Vec3::new(100.0, 2.0, 0.0))
        );
    }

    #[test]
    fn parses_a_relative_offset_in_meters() {
        assert_eq!(
            parse("@1,2").expect("dxdy"),
            TypedEntry::Relative(Vec3::new(1.0, 2.0, 0.0))
        );
        assert_eq!(
            parse("@1,2,3").expect("dxdydz"),
            TypedEntry::Relative(Vec3::new(1.0, 2.0, 3.0))
        );
    }

    #[test]
    fn parses_an_angle_only() {
        assert_eq!(
            parse("<45").expect("angle"),
            TypedEntry::Angle { angle_deg: 45.0 }
        );
        assert_eq!(
            parse("<90deg").expect("deg"),
            TypedEntry::Angle { angle_deg: 90.0 }
        );
    }

    #[test]
    fn parses_a_polar_distance_at_angle() {
        assert_eq!(
            parse("5@45").expect("polar"),
            TypedEntry::Polar {
                distance: 5.0,
                angle_deg: 45.0
            }
        );
        assert_eq!(
            parse("5m@90deg").expect("units"),
            TypedEntry::Polar {
                distance: 5.0,
                angle_deg: 90.0
            }
        );
    }

    #[test]
    fn rejects_malformed_and_non_finite_entries() {
        assert_eq!(parse("").expect_err("entry").code, "typed_empty");
        assert_eq!(parse("1e40").expect_err("entry").code, "typed_not_finite");
        assert_eq!(parse("1,2,3,4").expect_err("entry").code, "typed_syntax");
        assert_eq!(parse("@1").expect_err("entry").code, "typed_syntax");
        assert_eq!(parse("<").expect_err("entry").code, "typed_syntax");
        assert_eq!(parse("5@").expect_err("entry").code, "typed_syntax");
        assert_eq!(parse("abc").expect_err("entry").code, "typed_syntax");
        assert_eq!(parse("1,2deg").expect_err("entry").code, "typed_unit_mismatch");
        assert_eq!(parse("5deg@45").expect_err("entry").code, "typed_unit_mismatch");
    }

    #[test]
    fn field_count_drives_tab_cycling() {
        assert_eq!(amount(2.0).field_count(), 1);
        assert_eq!(TypedEntry::Angle { angle_deg: 45.0 }.field_count(), 1);
        assert_eq!(
            TypedEntry::Polar {
                distance: 5.0,
                angle_deg: 45.0
            }
            .field_count(),
            2
        );
        assert_eq!(TypedEntry::Absolute(Vec3::ONE).field_count(), 3);
        assert_eq!(TypedEntry::Relative(Vec3::ONE).field_count(), 3);
    }

    #[test]
    fn canonical_helpers_report_meters_and_degrees() {
        let entry = parse("3cm").expect("cm");
        assert!((entry.distance_meters().expect("meters") - 0.03).abs() < 1e-6);
        let entry = parse("90deg").expect("deg");
        assert!((entry.angle_degrees().expect("degrees") - 90.0).abs() < 1e-6);
        let entry = parse("5@45").expect("polar");
        assert_eq!(entry.distance_meters(), Some(5.0));
        assert_eq!(entry.angle_degrees(), Some(45.0));
        assert_eq!(TypedEntry::Angle { angle_deg: 30.0 }.distance_meters(), None);
    }

    #[test]
    fn parses_whitespace_units_leading_plus_uppercase_and_exponents() {
        assert_eq!(
            parse("3 ft").expect("3 ft"),
            TypedEntry::Amount {
                value: 3.0,
                unit: Some(Unit::Length { meters: 0.3048 }),
            }
        );
        assert_eq!(
            parse("3CM").expect("3CM"),
            TypedEntry::Amount {
                value: 3.0,
                unit: Some(Unit::Length { meters: 0.01 }),
            }
        );
        assert_eq!(
            parse("90 DEG").expect("90 DEG"),
            TypedEntry::Amount {
                value: 90.0,
                unit: Some(Unit::Angle { degrees: 1.0 }),
            }
        );
        assert_eq!(
            parse("< 45 deg").expect("< 45 deg"),
            TypedEntry::Angle { angle_deg: 45.0 }
        );
        assert_eq!(
            parse("< 45°").expect("< 45°"),
            TypedEntry::Angle { angle_deg: 45.0 }
        );
        assert_eq!(
            parse("5 m @ 90 deg").expect("5 m @ 90 deg"),
            TypedEntry::Polar {
                distance: 5.0,
                angle_deg: 90.0,
            }
        );
        assert_eq!(parse("+2.5").expect("+2.5"), amount(2.5));
        assert_eq!(
            parse("@+1, -2, +3").expect("signed relative"),
            TypedEntry::Relative(Vec3::new(1.0, -2.0, 3.0))
        );
        assert_eq!(parse("1e-3").expect("1e-3"), amount(1e-3));
        assert_eq!(
            parse("1.5e2cm").expect("1.5e2cm"),
            TypedEntry::Amount {
                value: 150.0,
                unit: Some(Unit::Length { meters: 0.01 }),
            }
        );
    }

    #[test]
    fn rejects_empty_components_expression_syntax_and_length_bounds() {
        for bad in [
            "1,",
            ",1,2",
            "1,,2",
            "1,2,",
            "@1,,2",
            "@,1,2",
            "@1,2,",
            "2+3",
            "2*3",
            "10/2",
            "5@45@90",
            "1,2@45",
            "3meter",
            "1,2foo",
            "NaN",
            "inf",
            "日本語",
            "1,2,😀",
        ] {
            assert_eq!(
                parse(bad).expect_err(bad).code,
                "typed_syntax",
                "expected typed_syntax for `{bad}`"
            );
        }
        let too_long = "1".repeat(MAX_ENTRY_LEN + 1);
        assert_eq!(parse(&too_long).expect_err("too long").code, "typed_too_long");
        let utf8_too_long = format!("{}°", "1".repeat(MAX_ENTRY_LEN - 1));
        assert_eq!(utf8_too_long.len(), MAX_ENTRY_LEN + 1);
        assert_eq!(
            parse(&utf8_too_long).expect_err("utf8 too long").code,
            "typed_too_long"
        );
        let utf8_exact = format!("{}°", "1".repeat(MAX_ENTRY_LEN - 2));
        assert_eq!(utf8_exact.len(), MAX_ENTRY_LEN);
        assert!(parse(&utf8_exact).is_ok());
    }

    #[test]
    fn rejects_non_finite_raw_and_unit_converted_overflow() {
        for overflow in ["1e40", "-1e40", "1e38km", "<1e40deg", "1e38km@45", "1e38km,0,0"] {
            assert_eq!(
                parse(overflow).expect_err(overflow).code,
                "typed_not_finite",
                "expected typed_not_finite for `{overflow}`"
            );
        }
    }

    #[test]
    fn canonical_helpers_reject_wrong_unit_dimension_and_overflow() {
        assert_eq!(parse("90deg").expect("deg").distance_meters(), None);
        assert_eq!(parse("3cm").expect("cm").angle_degrees(), None);
        assert_eq!(
            TypedEntry::Amount {
                value: f32::MAX,
                unit: Some(Unit::Length { meters: 1000.0 }),
            }
            .distance_meters(),
            None
        );
        assert_eq!(
            TypedEntry::Amount {
                value: f32::MAX,
                unit: Some(Unit::Angle { degrees: 2.0 }),
            }
            .angle_degrees(),
            None
        );
        assert_eq!(
            TypedEntry::Absolute(Vec3::splat(f32::MAX)).distance_meters(),
            None
        );
    }
}
