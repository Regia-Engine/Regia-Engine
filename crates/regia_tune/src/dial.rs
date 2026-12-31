// SPDX-License-Identifier: MPL-2.0
//! Dial descriptions and the 0..1 mapping.
//!
//! Numeric mapping uses `f64`, then stores `f32`. The order for a finite input is: clamp to
//! `[min, max]`, then if `step > 0` snap with `min + round((v - min) / step) * step` (`round` is
//! half away from zero), then clamp again, then narrow to `f32` and clamp to the `f32` image of
//! the range. A stored `-0.0` is rewritten as `+0.0`. Log scale maps with
//! `ln(v / min) / ln(max / min)` after that snap, and requires `min > 0` and `max > min`.
//! Bool is 0 or 1; `from_norm` is true at `0.5` and above. A choice is an index;
//! `norm = index / (n - 1)` when `n > 1`, else `0`, and `from_norm` rounds to the nearest index.

use std::marker::PhantomData;

use crate::error::{self, TuneError};

/// How many dials one set may hold.
pub const MAX_DIALS: usize = 4096;
/// Longest dial id, in bytes.
pub const MAX_ID_LEN: usize = 128;
/// Longest note, in bytes.
pub const MAX_NOTE_LEN: usize = 512;
/// Longest label, hint, unit or choice label, in bytes.
pub const MAX_LABEL_LEN: usize = 64;
/// Longest group name, in bytes.
pub const MAX_GROUP_LEN: usize = 32;
/// Most labels on one choice dial.
pub const MAX_CHOICES: usize = 64;

/// Linear or logarithmic slider travel.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DialScale {
    /// `norm = (v - min) / (max - min)` when `max > min`, else `0`.
    Linear,
    /// `norm = ln(v / min) / ln(max / min)`. The range must be positive.
    Log,
}

impl DialScale {
    /// `"linear"` or `"log"`.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Linear => "linear",
            Self::Log => "log",
        }
    }

    /// `"linear"` or `"log"`. Anything else is `tune_format`.
    pub fn parse(text: &str) -> Result<Self, TuneError> {
        match text {
            "linear" => Ok(Self::Linear),
            "log" => Ok(Self::Log),
            _ => Err(error::format_err(format!("unknown scale {text}"))),
        }
    }
}

/// What a dial stores. `Multiplier` is an `f32` shown as `1.00x`.
#[derive(Debug, Clone, PartialEq)]
pub enum DialKind {
    /// A 32-bit float.
    F32,
    /// A 32-bit integer. Snap runs in integer space through the `f64` formula, which is exact for every `i32`.
    I32,
    /// On or off.
    Bool,
    /// An index into `labels`. The file stores the index; the labels stay on the spec.
    Choice {
        /// Shown names, in index order. At least one.
        labels: Vec<String>,
    },
    /// An `f32` factor. Mapping matches [`DialKind::F32`].
    Multiplier,
}

impl DialKind {
    /// `"f32"`, `"i32"`, `"bool"`, `"choice"` or `"multiplier"`.
    #[must_use]
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::F32 => "f32",
            Self::I32 => "i32",
            Self::Bool => "bool",
            Self::Choice { .. } => "choice",
            Self::Multiplier => "multiplier",
        }
    }

    /// Choice labels, or an empty slice.
    #[must_use]
    pub fn labels(&self) -> &[String] {
        match self {
            Self::Choice { labels } => labels,
            _ => &[],
        }
    }
}

/// One tunable number, switch or choice.
///
/// `id` is a dotted path such as `vehicle.hover.accel`: ASCII letters, digits, `_` and `.`,
/// 1..=[`MAX_ID_LEN`] bytes. `quick` is a hint for a panel toggle; this crate does not draw it.
#[derive(Debug, Clone, PartialEq)]
pub struct DialSpec {
    /// Dotted id.
    pub id: String,
    /// Row title. Defaults to `id` from [`DialSpec::new`].
    pub label: String,
    /// Panel group, such as `GUN` or `CAM`.
    pub group: String,
    /// Stored kind.
    pub kind: DialKind,
    /// Unit suffix (`m/s`). Empty when the dial has none.
    pub unit: String,
    /// Low end of a numeric dial. Ignored by bool and choice.
    pub min: f64,
    /// High end of a numeric dial. Ignored by bool and choice.
    pub max: f64,
    /// Snap spacing. `0` disables snapping.
    pub step: f64,
    /// Slider travel.
    pub scale: DialScale,
    /// Caption at the low end of a slider.
    pub hint_low: String,
    /// Caption at the high end of a slider.
    pub hint_high: String,
    /// Longer explanation. At most [`MAX_NOTE_LEN`] bytes.
    pub note: String,
    /// When set, a panel may show this dial as a toggle.
    pub quick: bool,
}

impl DialSpec {
    /// A dial with an empty unit, note and hints, linear scale, step `0`, and range `0..=1`.
    /// Label starts as `id`.
    #[must_use]
    pub fn new(id: impl Into<String>, group: impl Into<String>, kind: DialKind) -> Self {
        let id = id.into();
        Self {
            label: id.clone(),
            id,
            group: group.into(),
            kind,
            unit: String::new(),
            min: 0.0,
            max: 1.0,
            step: 0.0,
            scale: DialScale::Linear,
            hint_low: String::new(),
            hint_high: String::new(),
            note: String::new(),
            quick: false,
        }
    }

    /// Sets the row title.
    #[must_use]
    pub fn label(mut self, label: impl Into<String>) -> Self {
        self.label = label.into();
        self
    }

    /// Sets the numeric range.
    #[must_use]
    pub fn range(mut self, min: f64, max: f64) -> Self {
        self.min = min;
        self.max = max;
        self
    }

    /// Sets the snap spacing. `0` leaves the value unsnapped.
    #[must_use]
    pub fn step(mut self, step: f64) -> Self {
        self.step = step;
        self
    }

    /// Sets the unit suffix.
    #[must_use]
    pub fn unit(mut self, unit: impl Into<String>) -> Self {
        self.unit = unit.into();
        self
    }

    /// Sets slider travel.
    #[must_use]
    pub fn scale(mut self, scale: DialScale) -> Self {
        self.scale = scale;
        self
    }

    /// Sets the captions at the two ends of a slider.
    #[must_use]
    pub fn hints(mut self, low: impl Into<String>, high: impl Into<String>) -> Self {
        self.hint_low = low.into();
        self.hint_high = high.into();
        self
    }

    /// Sets the longer note.
    #[must_use]
    pub fn note(mut self, note: impl Into<String>) -> Self {
        self.note = note.into();
        self
    }

    /// Marks the dial as a quick toggle.
    #[must_use]
    pub fn quick(mut self) -> Self {
        self.quick = true;
        self
    }

    /// Checks id, group, range and kind. Called by registration.
    pub fn validate(&self) -> Result<(), TuneError> {
        if !valid_id(&self.id) {
            return Err(error::format_err(format!(
                "dial id {:?} is not a dotted path",
                self.id
            )));
        }
        if !valid_group(&self.group) {
            return Err(error::format_err(format!(
                "group {:?} is empty or not a short token",
                self.group
            )));
        }
        check_text("label", &self.label, MAX_LABEL_LEN)?;
        check_text("unit", &self.unit, 16)?;
        check_text("hint_low", &self.hint_low, MAX_LABEL_LEN)?;
        check_text("hint_high", &self.hint_high, MAX_LABEL_LEN)?;
        check_text("note", &self.note, MAX_NOTE_LEN)?;
        match &self.kind {
            DialKind::Bool | DialKind::Choice { .. } => {}
            DialKind::F32 | DialKind::I32 | DialKind::Multiplier => self.validate_numeric()?,
        }
        if let DialKind::Choice { labels } = &self.kind {
            if labels.is_empty() || labels.len() > MAX_CHOICES {
                return Err(error::out_of_range("a choice dial needs 1 to 64 labels"));
            }
            for label in labels {
                check_text("choice label", label, MAX_LABEL_LEN)?;
                if label.is_empty() {
                    return Err(error::format_err("a choice label is empty"));
                }
            }
        }
        if matches!(self.kind, DialKind::I32) {
            i32_bound("min", self.min)?;
            i32_bound("max", self.max)?;
            if self.step != 0.0 {
                i32_bound("step", self.step)?;
            }
        }
        Ok(())
    }

    fn validate_numeric(&self) -> Result<(), TuneError> {
        if !self.min.is_finite() || !self.max.is_finite() || !self.step.is_finite() {
            return Err(error::out_of_range("min, max and step must be finite"));
        }
        if self.step < 0.0 {
            return Err(error::out_of_range("step must be zero or positive"));
        }
        if self.max < self.min {
            return Err(error::out_of_range("max is below min"));
        }
        if self.scale == DialScale::Log && !(self.min > 0.0 && self.max > self.min) {
            return Err(error::out_of_range("a log dial needs min > 0 and max > min"));
        }
        Ok(())
    }

    /// Refuses a seed value that sits outside the range. Finite edits still clamp; a seed is the
    /// value the field already holds, so a range that cannot contain it is a registration error.
    pub(crate) fn check_initial(&self, value: &TuneValue) -> Result<(), TuneError> {
        self.ensure_kind(value)?;
        match value {
            TuneValue::Bool(_) => Ok(()),
            TuneValue::Choice(index) => {
                let n = self.kind.labels().len();
                if n == 0 || usize::try_from(*index).ok().is_none_or(|i| i >= n) {
                    Err(error::out_of_range(format!(
                        "choice index {index} is outside the labels"
                    )))
                } else {
                    Ok(())
                }
            }
            TuneValue::I32(v) => {
                let min = i32_bound("min", self.min)?;
                let max = i32_bound("max", self.max)?;
                if *v < min || *v > max {
                    Err(error::out_of_range("value is outside the dial range"))
                } else {
                    Ok(())
                }
            }
            TuneValue::F32(v) | TuneValue::Multiplier(v) => {
                if !v.is_finite() {
                    return Err(error::out_of_range("value must be finite"));
                }
                let x = f64::from(*v);
                if x < self.min || x > self.max {
                    Err(error::out_of_range("value is outside the dial range"))
                } else {
                    Ok(())
                }
            }
        }
    }

    /// Maps a stored value to `0..=1` after snapping. Bool and choice ignore `scale`.
    pub fn to_norm(&self, value: &TuneValue) -> Result<f64, TuneError> {
        self.ensure_kind(value)?;
        let norm = match value {
            TuneValue::Bool(on) => {
                if *on {
                    1.0
                } else {
                    0.0
                }
            }
            TuneValue::Choice(index) => choice_to_norm(self.kind.labels().len(), *index),
            TuneValue::I32(v) => {
                let snapped = snap_i32(self, *v)?;
                linear_to_norm(self.min, self.max, f64::from(snapped))
            }
            TuneValue::F32(v) | TuneValue::Multiplier(v) => {
                let snapped = snap_f32(self, *v)?;
                match self.scale {
                    DialScale::Linear => linear_to_norm(self.min, self.max, f64::from(snapped)),
                    DialScale::Log => log_to_norm(self.min, self.max, f64::from(snapped)),
                }
            }
        };
        Ok(norm.clamp(0.0, 1.0))
    }

    /// Maps `0..=1` to a snapped stored value. `norm` outside that span is clamped. NaN is refused.
    pub fn from_norm(&self, norm: f64) -> Result<TuneValue, TuneError> {
        if !norm.is_finite() {
            return Err(error::out_of_range("norm must be finite"));
        }
        let norm = norm.clamp(0.0, 1.0);
        match &self.kind {
            DialKind::Bool => Ok(TuneValue::Bool(norm >= 0.5)),
            DialKind::Choice { labels } => {
                let index = choice_from_norm(labels.len(), norm);
                Ok(TuneValue::Choice(index))
            }
            DialKind::I32 => {
                let raw = linear_from_norm(self.min, self.max, norm);
                let v = snap_i32_f64(self, raw)?;
                Ok(TuneValue::I32(v))
            }
            DialKind::F32 => Ok(TuneValue::F32(self.float_from_norm(norm)?)),
            DialKind::Multiplier => Ok(TuneValue::Multiplier(self.float_from_norm(norm)?)),
        }
    }

    /// Snaps and clamps `value` into the stored form.
    pub fn normalize_value(&self, value: TuneValue) -> Result<TuneValue, TuneError> {
        self.ensure_kind(&value)?;
        match value {
            TuneValue::Bool(v) => Ok(TuneValue::Bool(v)),
            TuneValue::Choice(index) => {
                let n = self.kind.labels().len();
                if n == 0 || usize::try_from(index).map_or(true, |i| i >= n) {
                    return Err(error::out_of_range(format!(
                        "choice index {index} is outside the labels"
                    )));
                }
                Ok(TuneValue::Choice(index))
            }
            TuneValue::I32(v) => Ok(TuneValue::I32(snap_i32(self, v)?)),
            TuneValue::F32(v) => Ok(TuneValue::F32(snap_f32(self, v)?)),
            TuneValue::Multiplier(v) => Ok(TuneValue::Multiplier(snap_f32(self, v)?)),
        }
    }

    fn float_from_norm(&self, norm: f64) -> Result<f32, TuneError> {
        let raw = match self.scale {
            DialScale::Linear => linear_from_norm(self.min, self.max, norm),
            DialScale::Log => log_from_norm(self.min, self.max, norm),
        };
        snap_f64_to_f32(self, raw)
    }

    fn ensure_kind(&self, value: &TuneValue) -> Result<(), TuneError> {
        let ok = matches!(
            (&self.kind, value),
            (DialKind::F32, TuneValue::F32(_))
                | (DialKind::I32, TuneValue::I32(_))
                | (DialKind::Bool, TuneValue::Bool(_))
                | (DialKind::Choice { .. }, TuneValue::Choice(_))
                | (DialKind::Multiplier, TuneValue::Multiplier(_))
        );
        if ok {
            Ok(())
        } else {
            Err(error::kind_mismatch(&self.id))
        }
    }
}

/// A stored dial value. The variant is the dial's kind.
#[derive(Debug, Clone, PartialEq)]
pub enum TuneValue {
    /// A float dial.
    F32(f32),
    /// An integer dial.
    I32(i32),
    /// A switch.
    Bool(bool),
    /// A choice index.
    Choice(u32),
    /// A multiplier.
    Multiplier(f32),
}

impl TuneValue {
    /// Bit-identical equality. `-0.0` and `+0.0` match after registration rewrites the sign.
    #[must_use]
    pub fn same_bits(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::F32(a), Self::F32(b)) | (Self::Multiplier(a), Self::Multiplier(b)) => {
                a.to_bits() == b.to_bits()
            }
            (Self::I32(a), Self::I32(b)) => a == b,
            (Self::Bool(a), Self::Bool(b)) => a == b,
            (Self::Choice(a), Self::Choice(b)) => a == b,
            _ => false,
        }
    }

    /// The float payload of an `F32` or `Multiplier` value.
    #[must_use]
    pub fn as_f32(&self) -> Option<f32> {
        match self {
            Self::F32(v) | Self::Multiplier(v) => Some(*v),
            _ => None,
        }
    }
}

/// Handle for one dial. [`crate::TuneSet::read`] indexes a `Vec` with `index` and does not hash.
#[derive(Debug)]
pub struct Dial<T> {
    pub(crate) index: u32,
    _ty: PhantomData<fn() -> T>,
}

impl<T> Copy for Dial<T> {}
impl<T> Clone for Dial<T> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<T> Dial<T> {
    pub(crate) fn new(index: u32) -> Self {
        Self {
            index,
            _ty: PhantomData,
        }
    }

    /// Slot in the set's value `Vec`.
    #[must_use]
    pub fn index(self) -> u32 {
        self.index
    }
}

impl<T> PartialEq for Dial<T> {
    fn eq(&self, other: &Self) -> bool {
        self.index == other.index
    }
}

impl<T> Eq for Dial<T> {}

/// Whether `id` is a dotted path of ASCII letters, digits, `_` and `.`.
#[must_use]
pub fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= MAX_ID_LEN
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'.')
}

fn valid_group(group: &str) -> bool {
    !group.is_empty()
        && group.len() <= MAX_GROUP_LEN
        && group.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

fn check_text(what: &str, text: &str, max: usize) -> Result<(), TuneError> {
    if text.len() > max {
        return Err(error::format_err(format!("{what} is longer than {max} bytes")));
    }
    if text.chars().any(char::is_control) {
        return Err(error::format_err(format!("{what} contains a control character")));
    }
    Ok(())
}

fn i32_bound(what: &str, v: f64) -> Result<i32, TuneError> {
    if !v.is_finite() || v < f64::from(i32::MIN) || v > f64::from(i32::MAX) {
        return Err(error::out_of_range(format!("{what} is outside i32")));
    }
    let trunc = v.trunc();
    if trunc.to_bits() != v.to_bits() {
        return Err(error::out_of_range(format!(
            "{what} must be a whole number for an i32 dial"
        )));
    }
    Ok(trunc as i32)
}

fn canonicalize_f32(v: f32) -> f32 {
    if v.to_bits() == (-0.0f32).to_bits() {
        0.0
    } else {
        v
    }
}

fn snap_f64(min: f64, max: f64, step: f64, v: f64) -> Result<f64, TuneError> {
    if !v.is_finite() {
        return Err(error::out_of_range("value must be finite"));
    }
    let mut v = v.clamp(min, max);
    if step > 0.0 {
        let n = ((v - min) / step).round();
        v = min + n * step;
        v = v.clamp(min, max);
    }
    // `+0.0` and `-0.0` compare equal; the stored form is always the positive zero bits.
    if v.to_bits() == 0.0f64.to_bits() || v.to_bits() == (-0.0f64).to_bits() {
        v = 0.0;
    }
    Ok(v)
}

fn snap_f64_to_f32(spec: &DialSpec, v: f64) -> Result<f32, TuneError> {
    let snapped = snap_f64(spec.min, spec.max, spec.step, v)?;
    let narrow = snapped as f32;
    if !narrow.is_finite() {
        return Err(error::out_of_range("value does not fit in f32"));
    }
    let lo = spec.min as f32;
    let hi = spec.max as f32;
    Ok(canonicalize_f32(narrow.clamp(lo, hi)))
}

fn snap_f32(spec: &DialSpec, v: f32) -> Result<f32, TuneError> {
    if !v.is_finite() {
        return Err(error::out_of_range("value must be finite"));
    }
    snap_f64_to_f32(spec, f64::from(v))
}

fn snap_i32(spec: &DialSpec, v: i32) -> Result<i32, TuneError> {
    snap_i32_f64(spec, f64::from(v))
}

fn snap_i32_f64(spec: &DialSpec, v: f64) -> Result<i32, TuneError> {
    let min = i32_bound("min", spec.min)?;
    let max = i32_bound("max", spec.max)?;
    let step = if spec.step > 0.0 {
        i32_bound("step", spec.step)?
    } else {
        0
    };
    let snapped = snap_f64(f64::from(min), f64::from(max), f64::from(step), v)?;
    let as_i = snapped.round();
    i32_bound("value", as_i)
}

fn linear_to_norm(min: f64, max: f64, v: f64) -> f64 {
    if max > min { (v - min) / (max - min) } else { 0.0 }
}

fn linear_from_norm(min: f64, max: f64, norm: f64) -> f64 {
    if max > min { min + norm * (max - min) } else { min }
}

fn log_to_norm(min: f64, max: f64, v: f64) -> f64 {
    let v = v.clamp(min, max);
    (v / min).ln() / (max / min).ln()
}

fn log_from_norm(min: f64, max: f64, norm: f64) -> f64 {
    min * (max / min).powf(norm)
}

fn choice_to_norm(n: usize, index: u32) -> f64 {
    if n <= 1 {
        0.0
    } else {
        f64::from(index) / f64::from(n as u32 - 1)
    }
}

fn choice_from_norm(n: usize, norm: f64) -> u32 {
    if n <= 1 {
        return 0;
    }
    let last = n as u32 - 1;
    let scaled = norm.clamp(0.0, 1.0) * f64::from(last);
    let index = scaled.round();
    let index = if index.is_finite() { index as u32 } else { 0 };
    index.min(last)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn must<T>(result: Result<T, TuneError>) -> T {
        match result {
            Ok(value) => value,
            Err(err) => panic!("{err}"),
        }
    }

    fn code(result: Result<impl Sized, TuneError>) -> &'static str {
        match result {
            Err(err) => err.code(),
            Ok(_) => panic!("expected a tune error"),
        }
    }

    fn speed() -> DialSpec {
        DialSpec::new("weapon.sidearm.speed", "GUN", DialKind::F32)
            .label("Bullet speed")
            .range(50.0, 1500.0)
            .step(10.0)
            .unit("m/s")
    }

    fn f32_bits(value: &TuneValue) -> u32 {
        match value.as_f32() {
            Some(v) => v.to_bits(),
            None => panic!("expected a float value"),
        }
    }

    #[test]
    fn linear_snap_clamps_and_round_trips_on_a_step() {
        let spec = speed();
        let v = must(spec.normalize_value(TuneValue::F32(305.4)));
        assert_eq!(f32_bits(&v), 310.0f32.to_bits());
        let low = must(spec.normalize_value(TuneValue::F32(-10.0)));
        assert_eq!(f32_bits(&low), 50.0f32.to_bits());
        let high = must(spec.normalize_value(TuneValue::F32(9_000.0)));
        assert_eq!(f32_bits(&high), 1500.0f32.to_bits());
        let norm = must(spec.to_norm(&v));
        let back = must(spec.from_norm(norm));
        assert!(v.same_bits(&back));
    }

    #[test]
    fn log_scale_maps_the_ends_and_snaps_in_value_space() {
        let spec = DialSpec::new("cam.fov", "CAM", DialKind::F32)
            .range(10.0, 1000.0)
            .step(10.0)
            .scale(DialScale::Log);
        let low = must(spec.from_norm(0.0));
        let high = must(spec.from_norm(1.0));
        assert_eq!(f32_bits(&low), 10.0f32.to_bits());
        assert_eq!(f32_bits(&high), 1000.0f32.to_bits());
        let mid = must(spec.normalize_value(TuneValue::F32(99.0)));
        assert_eq!(f32_bits(&mid), 100.0f32.to_bits());
        let err = DialSpec::new("bad", "CAM", DialKind::F32)
            .range(-1.0, 10.0)
            .scale(DialScale::Log)
            .validate();
        assert_eq!(code(err), "tune_out_of_range");
    }

    #[test]
    fn bool_and_choice_use_fixed_norms() {
        let flag = DialSpec::new("weapon.sidearm.auto", "GUN", DialKind::Bool);
        assert!(matches!(must(flag.from_norm(0.5)), TuneValue::Bool(true)));
        assert!(matches!(must(flag.from_norm(0.49)), TuneValue::Bool(false)));
        assert_eq!(must(flag.to_norm(&TuneValue::Bool(false))), 0.0);
        let choice = DialSpec::new(
            "weapon.sidearm.kick",
            "GUN",
            DialKind::Choice {
                labels: vec!["soft".into(), "hard".into(), "snappy".into()],
            },
        );
        assert!(matches!(must(choice.from_norm(0.5)), TuneValue::Choice(1)));
        assert!(matches!(must(choice.from_norm(1.0)), TuneValue::Choice(2)));
        assert_eq!(must(choice.to_norm(&TuneValue::Choice(2))), 1.0);
        assert_eq!(
            code(choice.normalize_value(TuneValue::Choice(9))),
            "tune_out_of_range"
        );
    }

    #[test]
    fn i32_snaps_and_nan_is_refused() {
        let spec = DialSpec::new("ai.burst", "AI", DialKind::I32)
            .range(1.0, 9.0)
            .step(2.0);
        let v = must(spec.normalize_value(TuneValue::I32(4)));
        assert!(matches!(v, TuneValue::I32(5)));
        assert_eq!(
            code(spec.normalize_value(TuneValue::F32(f32::NAN))),
            "tune_kind_mismatch"
        );
        assert_eq!(
            code(speed().normalize_value(TuneValue::F32(f32::NAN))),
            "tune_out_of_range"
        );
        let around_zero = DialSpec::new("cam.bias", "CAM", DialKind::F32).range(-1.0, 1.0);
        let neg_zero = must(around_zero.normalize_value(TuneValue::F32(-0.0)));
        assert_eq!(f32_bits(&neg_zero), 0.0f32.to_bits());
    }

    #[test]
    fn step_zero_does_not_snap() {
        let spec = DialSpec::new("cam.shake", "CAM", DialKind::F32).range(0.0, 1.0);
        let v = must(spec.normalize_value(TuneValue::F32(0.25)));
        assert_eq!(f32_bits(&v), 0.25f32.to_bits());
    }

    #[test]
    fn seed_refuses_a_value_outside_the_range() {
        let spec = speed();
        assert_eq!(
            code(spec.check_initial(&TuneValue::F32(9_000.0))),
            "tune_out_of_range"
        );
        assert!(spec.check_initial(&TuneValue::F32(305.4)).is_ok());
    }
}
