// SPDX-License-Identifier: MPL-2.0
//! Windows time-zone rules at a UTC instant (ADR-8586, ADR-10202, KI-ED-070).
//!
//! A zone is a bias plus two transition rules. The registry key
//! `Time Zones\<name>\Dynamic DST` stores one `REG_TZI_FORMAT` per year
//! (`FirstEntry` through `LastEntry`). Evaluating only the current year's rule
//! shifts a row from before a rules change. This module picks the year, then
//! evaluates that year's rule.
//!
//! `REG_TZI_FORMAT` stores each transition as a `SYSTEMTIME` (year, month,
//! day-of-week, day, hour, minute, second, milliseconds). That is not the
//! `TIME_FIELDS` order of `Control\TimeZoneInformation`. A year of 0 means the
//! day-th weekday of the month, 5 meaning the last. Any other year is that
//! calendar date and does not recur. The daylight rule is in local standard
//! time; the standard rule is in local daylight time.
//!
//! A local time that falls in the spring-forward gap is refused. A local time
//! that falls in the fall-back fold resolves to the standard-time occurrence.
//! A year outside the table uses the nearer endpoint year's rule. A missing or
//! rejected year inside the table, a table wider than [`MAX_YEAR_SPAN`], and a
//! New Year instant with no consistent offset use the fallback rule (the
//! current year's rule the caller already read).
//!
//! The date arithmetic is Howard Hinnant's public-domain civil day count
//! (`days_from_civil` / the inverse used by `civil_year`). See `docs/provenance.md`.

/// A table whose last year is more than this many years after its first year is refused.
pub const MAX_YEAR_SPAN: i32 = 400;

/// Whether `name` can be the single registry path component `TimeZoneKeyName`.
///
/// An empty name, a name longer than 127 bytes, or a name containing `\`, `/` or `.` is refused
/// (`.` covers `.` and `..`). The historical table is then not read.
#[must_use]
pub fn zone_key_usable(name: &str) -> bool {
    !name.is_empty() && name.len() <= 127 && !name.contains(['\\', '/', '.'])
}

/// Minutes of bias Windows will store. A larger magnitude is refused.
const MAX_BIAS_MINUTES: u32 = 24 * 60;

/// One daylight-saving transition, either recurring or a single calendar date.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WindowsDstTransition {
    /// The `week`-th `day_of_week` of `month` (week 5 is the last).
    NthWeekday {
        /// Month, 1 through 12.
        month: u8,
        /// Week of the month, 1 through 5. 5 means the last.
        week: u8,
        /// Weekday, 0 = Sunday through 6 = Saturday.
        day_of_week: u8,
        /// Hour, 0 through 23, in the local time the rule is stated in.
        hour: u8,
        /// Minute, 0 through 59.
        minute: u8,
    },
    /// A transition on one civil date. It does not apply in any other year.
    Absolute {
        /// Civil year, 1 through 9999.
        year: i32,
        /// Month, 1 through 12.
        month: u8,
        /// Day of the month. The constructor refuses a day that month does not have.
        day: u8,
        /// Hour, 0 through 23.
        hour: u8,
        /// Minute, 0 through 59.
        minute: u8,
    },
}

impl WindowsDstTransition {
    /// A recurring rule. `None` when a field is out of range.
    #[must_use]
    pub fn nth_weekday(month: u8, week: u8, day_of_week: u8, hour: u8, minute: u8) -> Option<Self> {
        let valid = (1..=12).contains(&month)
            && (1..=5).contains(&week)
            && day_of_week <= 6
            && hour < 24
            && minute < 60;
        valid.then_some(Self::NthWeekday {
            month,
            week,
            day_of_week,
            hour,
            minute,
        })
    }

    /// One calendar date. `None` when the date does not exist or a field is out of range.
    #[must_use]
    pub fn absolute(year: i32, month: u8, day: u8, hour: u8, minute: u8) -> Option<Self> {
        if !(1..=9999).contains(&year) || !(1..=12).contains(&month) || hour >= 24 || minute >= 60 {
            return None;
        }
        let length = days_in_month(i64::from(year), i64::from(month));
        if i64::from(day) < 1 || i64::from(day) > length {
            return None;
        }
        Some(Self::Absolute {
            year,
            month,
            day,
            hour,
            minute,
        })
    }

    /// Local wall time of this transition in `year`, as seconds since the Unix epoch read as if
    /// that local clock were UTC. `None` when an absolute date is for a different year.
    fn local_seconds(self, year: i64) -> Option<i64> {
        let (month, day, hour, minute) = match self {
            Self::NthWeekday {
                month,
                week,
                day_of_week,
                hour,
                minute,
            } => {
                let first = days_from_civil(year, i64::from(month), 1);
                // 1970-01-01 was a Thursday, weekday 4.
                let first_dow = (first + 4).rem_euclid(7);
                let delta = (i64::from(day_of_week) - first_dow).rem_euclid(7);
                let mut day = 1 + delta + (i64::from(week) - 1) * 7;
                let length = days_in_month(year, i64::from(month));
                while day > length {
                    day -= 7;
                }
                (month, day, hour, minute)
            }
            Self::Absolute {
                year: absolute_year,
                month,
                day,
                hour,
                minute,
            } => {
                if i64::from(absolute_year) != year {
                    return None;
                }
                (month, i64::from(day), hour, minute)
            }
        };
        Some(
            days_from_civil(year, i64::from(month), day) * 86_400
                + i64::from(hour) * 3_600
                + i64::from(minute) * 60,
        )
    }
}

/// One year's Windows zone rule: biases in minutes west of UTC, and the two transitions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WindowsZoneRules {
    bias_minutes: i32,
    standard_bias_minutes: i32,
    daylight_bias_minutes: i32,
    standard_start: Option<WindowsDstTransition>,
    daylight_start: Option<WindowsDstTransition>,
}

impl WindowsZoneRules {
    /// Builds a rule. `None` when any bias is more than a day.
    ///
    /// A missing transition means the zone has no daylight saving: the standard offset is used
    /// all year. Callers that decoded only one of the two dates should pass `None` for both.
    #[must_use]
    pub fn try_new(
        bias_minutes: i32,
        standard_bias_minutes: i32,
        daylight_bias_minutes: i32,
        standard_start: Option<WindowsDstTransition>,
        daylight_start: Option<WindowsDstTransition>,
    ) -> Option<Self> {
        let in_range = |minutes: i32| minutes.unsigned_abs() <= MAX_BIAS_MINUTES;
        if ![bias_minutes, standard_bias_minutes, daylight_bias_minutes]
            .into_iter()
            .all(in_range)
        {
            return None;
        }
        Some(Self {
            bias_minutes,
            standard_bias_minutes,
            daylight_bias_minutes,
            standard_start,
            daylight_start,
        })
    }

    /// Decodes a 44-byte `REG_TZI_FORMAT`. Extra trailing bytes are ignored.
    ///
    /// `None` when the buffer is short, a bias is out of range, a `SYSTEMTIME` field is out of
    /// range, or exactly one of the two transitions is present.
    #[must_use]
    pub fn from_reg_tzi(bytes: &[u8]) -> Option<Self> {
        if bytes.len() < 44 {
            return None;
        }
        let bias = read_i32(bytes, 0)?;
        let standard_bias = read_i32(bytes, 4)?;
        let daylight_bias = read_i32(bytes, 8)?;
        let standard = parse_systemtime(&bytes[12..28])?;
        let daylight = parse_systemtime(&bytes[28..44])?;
        match (&standard, &daylight) {
            (ParsedTransition::Absent, ParsedTransition::Absent)
            | (ParsedTransition::Present(_), ParsedTransition::Present(_)) => {}
            _ => return None,
        }
        Self::try_new(
            bias,
            standard_bias,
            daylight_bias,
            standard.transition(),
            daylight.transition(),
        )
    }

    /// Standard-time UTC offset in seconds, east positive.
    #[must_use]
    pub fn standard_offset_seconds(self) -> i32 {
        -(self.bias_minutes + self.standard_bias_minutes) * 60
    }

    fn daylight_offset_seconds(self) -> i32 {
        -(self.bias_minutes + self.daylight_bias_minutes) * 60
    }

    /// The local UTC offset in seconds (east positive) at `unix_secs`, using this one rule's
    /// transition shape in the civil year of that instant.
    #[must_use]
    pub fn offset_seconds(self, unix_secs: i64) -> i32 {
        let standard_offset = self.standard_offset_seconds();
        let (Some(standard), Some(daylight)) = (self.standard_start, self.daylight_start) else {
            return standard_offset;
        };
        let daylight_offset = self.daylight_offset_seconds();
        let Some(shifted) = unix_secs.checked_add(i64::from(standard_offset)) else {
            return standard_offset;
        };
        let year = civil_year(shifted);
        let (Some(start_local), Some(end_local)) =
            (daylight.local_seconds(year), standard.local_seconds(year))
        else {
            return standard_offset;
        };
        let starts = start_local - i64::from(standard_offset);
        let ends = end_local - i64::from(daylight_offset);
        let in_daylight = if starts < ends {
            (starts..ends).contains(&unix_secs)
        } else {
            // Southern hemisphere: daylight time spans the new year.
            unix_secs >= starts || unix_secs < ends
        };
        if in_daylight {
            daylight_offset
        } else {
            standard_offset
        }
    }

    /// Classifies a local civil time under this rule.
    ///
    /// Fields out of range are a [`LocalCivil::Gap`] (there is no such clock reading).
    #[must_use]
    pub fn classify_local(self, time: CivilTime) -> LocalCivil {
        let Some(local) = time.as_utc_seconds() else {
            return LocalCivil::Gap;
        };
        let standard_offset = self.standard_offset_seconds();
        if self.standard_start.is_none() || self.daylight_start.is_none() {
            return match local.checked_sub(i64::from(standard_offset)) {
                Some(unix) => LocalCivil::Unique(unix),
                None => LocalCivil::Gap,
            };
        }
        let daylight_offset = self.daylight_offset_seconds();
        let standard_ok = local
            .checked_sub(i64::from(standard_offset))
            .filter(|&unix| self.offset_seconds(unix) == standard_offset);
        let daylight_ok = local
            .checked_sub(i64::from(daylight_offset))
            .filter(|&unix| self.offset_seconds(unix) == daylight_offset);
        match (daylight_ok, standard_ok) {
            (Some(daylight), Some(standard)) => LocalCivil::Fold { daylight, standard },
            (Some(unix), None) | (None, Some(unix)) => LocalCivil::Unique(unix),
            (None, None) => LocalCivil::Gap,
        }
    }

    /// Converts a local civil time to Unix seconds.
    ///
    /// A spring-forward gap is [`LocalCivilFault::Gap`]. A fall-back fold rolls back to the
    /// standard-time occurrence (the later instant).
    pub fn local_to_unix(self, time: CivilTime) -> Result<i64, LocalCivilFault> {
        match self.classify_local(time) {
            LocalCivil::Unique(unix) | LocalCivil::Fold { standard: unix, .. } => Ok(unix),
            LocalCivil::Gap => Err(LocalCivilFault::Gap),
        }
    }
}

/// A local civil clock reading, with no UTC offset of its own.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CivilTime {
    /// Civil year, 1 through 9999.
    pub year: i32,
    /// Month, 1 through 12.
    pub month: u8,
    /// Day of the month.
    pub day: u8,
    /// Hour, 0 through 23.
    pub hour: u8,
    /// Minute, 0 through 59.
    pub minute: u8,
    /// Second, 0 through 59.
    pub second: u8,
}

impl CivilTime {
    /// `None` when the clock reading does not exist on the proleptic Gregorian calendar.
    #[must_use]
    pub fn new(year: i32, month: u8, day: u8, hour: u8, minute: u8, second: u8) -> Option<Self> {
        if !(1..=9999).contains(&year)
            || !(1..=12).contains(&month)
            || hour >= 24
            || minute >= 60
            || second >= 60
        {
            return None;
        }
        let length = days_in_month(i64::from(year), i64::from(month));
        if i64::from(day) < 1 || i64::from(day) > length {
            return None;
        }
        Some(Self {
            year,
            month,
            day,
            hour,
            minute,
            second,
        })
    }

    /// The clock reading interpreted as a UTC Unix instant. `None` when [`Self::new`] would refuse it.
    fn as_utc_seconds(self) -> Option<i64> {
        let checked = Self::new(
            self.year,
            self.month,
            self.day,
            self.hour,
            self.minute,
            self.second,
        )?;
        Some(
            days_from_civil(
                i64::from(checked.year),
                i64::from(checked.month),
                i64::from(checked.day),
            ) * 86_400
                + i64::from(checked.hour) * 3_600
                + i64::from(checked.minute) * 60
                + i64::from(checked.second),
        )
    }
}

/// What a local civil time is under one year's rule.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LocalCivil {
    /// The reading occurs once, at this Unix instant.
    Unique(i64),
    /// The reading occurs twice. `daylight` is the earlier instant and `standard` the later one.
    Fold {
        /// Unix instant of the daylight-time occurrence.
        daylight: i64,
        /// Unix instant of the standard-time occurrence.
        standard: i64,
    },
    /// The reading does not occur (the spring-forward gap), or the fields are not a civil time.
    Gap,
}

/// Why [`WindowsZoneRules::local_to_unix`] refused a civil time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LocalCivilFault {
    /// The local time falls in the spring-forward gap.
    Gap,
}

/// Result of reading one `SYSTEMTIME`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ParsedTransition {
    Absent,
    Present(WindowsDstTransition),
}

impl ParsedTransition {
    fn transition(self) -> Option<WindowsDstTransition> {
        match self {
            Self::Absent => None,
            Self::Present(transition) => Some(transition),
        }
    }
}

/// Four little-endian bytes at `offset`. `None` when the slice is short.
fn read_i32(bytes: &[u8], offset: usize) -> Option<i32> {
    let slice = bytes.get(offset..offset.saturating_add(4))?;
    let array: [u8; 4] = slice.try_into().ok()?;
    Some(i32::from_le_bytes(array))
}

/// Reads 16 bytes of `SYSTEMTIME`. `None` is a malformed field, not an absent transition.
fn parse_systemtime(bytes: &[u8]) -> Option<ParsedTransition> {
    if bytes.len() < 16 {
        return None;
    }
    let mut words = [0u16; 8];
    for (index, word) in words.iter_mut().enumerate() {
        let offset = index * 2;
        *word = u16::from_le_bytes([bytes[offset], bytes[offset + 1]]);
    }
    if words == [0; 8] {
        return Some(ParsedTransition::Absent);
    }
    let [year, month, day_of_week, day, hour, minute, second, milliseconds] = words;
    if second >= 60 || milliseconds >= 1000 || month > 12 || hour >= 24 || minute >= 60 {
        return None;
    }
    let month = u8::try_from(month).ok()?;
    let hour = u8::try_from(hour).ok()?;
    let minute = u8::try_from(minute).ok()?;
    if year == 0 {
        let week = u8::try_from(day).ok()?;
        let day_of_week = u8::try_from(day_of_week).ok()?;
        return WindowsDstTransition::nth_weekday(month, week, day_of_week, hour, minute)
            .map(ParsedTransition::Present);
    }
    let year = i32::from(year);
    let day = u8::try_from(day).ok()?;
    WindowsDstTransition::absolute(year, month, day, hour, minute).map(ParsedTransition::Present)
}

/// Per-year Windows rules, plus the current-year rule used when a year cannot be applied.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WindowsZoneHistory {
    first_year: i32,
    last_year: i32,
    /// Indexed by `year - first_year`. `None` is a year the table refused.
    rules: Vec<Option<WindowsZoneRules>>,
    fallback: WindowsZoneRules,
}

impl WindowsZoneHistory {
    /// Builds a table from `(year, rules)` pairs.
    ///
    /// Years outside 1..=9999 are dropped. A repeated year keeps the first pair. A hole between
    /// the first and last kept year is a refused entry. A span wider than [`MAX_YEAR_SPAN`], or
    /// no kept years, leaves a table that answers with `fallback` for every instant.
    #[must_use]
    pub fn from_years(
        years: impl IntoIterator<Item = (i32, WindowsZoneRules)>,
        fallback: WindowsZoneRules,
    ) -> Self {
        let mut pairs: Vec<(i32, WindowsZoneRules)> = years
            .into_iter()
            .filter(|(year, _)| (1..=9999).contains(year))
            .collect();
        pairs.sort_by_key(|(year, _)| *year);
        pairs.dedup_by_key(|(year, _)| *year);
        let Some(&(first_year, _)) = pairs.first() else {
            return Self::fallback_only(fallback);
        };
        let last_year = pairs.last().map(|(year, _)| *year).unwrap_or(first_year);
        Self::from_year_span(first_year, last_year, pairs, fallback)
    }

    /// A table that covers `first_year..=last_year`, including years with no pair.
    ///
    /// A missing year inside that span is a hole (the offset rolls back to `fallback`). A pair
    /// outside the span is dropped. A repeated year keeps the first pair. `first_year` or
    /// `last_year` outside 1..=9999, `last_year < first_year`, or a span wider than
    /// [`MAX_YEAR_SPAN`] answers with `fallback` for every instant.
    #[must_use]
    pub fn from_year_span(
        first_year: i32,
        last_year: i32,
        years: impl IntoIterator<Item = (i32, WindowsZoneRules)>,
        fallback: WindowsZoneRules,
    ) -> Self {
        if !(1..=9999).contains(&first_year)
            || !(1..=9999).contains(&last_year)
            || last_year < first_year
            || last_year.saturating_sub(first_year) > MAX_YEAR_SPAN
        {
            return Self::fallback_only(fallback);
        }
        let Ok(width) = usize::try_from(last_year - first_year) else {
            return Self::fallback_only(fallback);
        };
        let mut rules = vec![None; width.saturating_add(1)];
        for (year, rule) in years {
            if !(first_year..=last_year).contains(&year) {
                continue;
            }
            let Ok(index) = usize::try_from(year - first_year) else {
                continue;
            };
            if let Some(slot) = rules.get_mut(index)
                && slot.is_none()
            {
                *slot = Some(rule);
            }
        }
        Self {
            first_year,
            last_year,
            rules,
            fallback,
        }
    }

    fn fallback_only(fallback: WindowsZoneRules) -> Self {
        Self {
            first_year: 0,
            last_year: -1,
            rules: Vec::new(),
            fallback,
        }
    }

    /// The UTC offset in seconds, east positive, at `unix_secs`.
    ///
    /// The year is the local civil year of the offset, not the UTC year. The search starts at the
    /// UTC year and repeats with the local year of the offset just computed, at most four times.
    /// It stops when that local year is the year whose rule produced the offset. A missing year
    /// inside the table, a year the search cannot settle, and an empty or refused table use
    /// `fallback`. A year outside the table uses the nearer endpoint year's rule.
    #[must_use]
    pub fn offset_seconds(&self, unix_secs: i64) -> i32 {
        let mut year = civil_year(unix_secs);
        let mut offset = self.rule_for_year(year).offset_seconds(unix_secs);
        for _ in 0..4 {
            let Some(local) = unix_secs.checked_add(i64::from(offset)) else {
                return self.fallback.offset_seconds(unix_secs);
            };
            let local_year = civil_year(local);
            if local_year == year {
                return offset;
            }
            year = local_year;
            offset = self.rule_for_year(year).offset_seconds(unix_secs);
        }
        self.fallback.offset_seconds(unix_secs)
    }

    /// The rule for `year`: the endpoint rule when `year` is outside the table, `fallback` when
    /// that slot is a hole or the table is empty.
    fn rule_for_year(&self, year: i64) -> WindowsZoneRules {
        if self.rules.is_empty() {
            return self.fallback;
        }
        let Ok(year) = i32::try_from(year) else {
            return self.fallback;
        };
        let clamped = year.clamp(self.first_year, self.last_year);
        let Ok(index) = usize::try_from(clamped - self.first_year) else {
            return self.fallback;
        };
        self.rules.get(index).copied().flatten().unwrap_or(self.fallback)
    }

    /// [`Self::offset_seconds`] when `dst_disabled` is false.
    ///
    /// When `dst_disabled` is true, every instant uses the fallback rule's standard offset. That
    /// is the "dynamic daylight time disabled" switch: daylight transitions are not applied.
    #[must_use]
    pub fn offset_seconds_observing(&self, unix_secs: i64, dst_disabled: bool) -> i32 {
        if dst_disabled {
            self.fallback.standard_offset_seconds()
        } else {
            self.offset_seconds(unix_secs)
        }
    }
}

fn is_leap(year: i64) -> bool {
    // Truncating remainder, including for a negative year: the same test as `tz_rules`.
    (year % 4 == 0 && year % 100 != 0) || year % 400 == 0
}

fn days_in_month(year: i64, month: i64) -> i64 {
    match month {
        2 if is_leap(year) => 29,
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    }
}

/// Days from 1970-01-01 to the civil date (proleptic Gregorian).
fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let y = if month <= 2 { year - 1 } else { year };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (month + 9) % 12;
    let doy = (153 * mp + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// The civil year of `secs` since the Unix epoch.
fn civil_year(secs: i64) -> i64 {
    let z = secs.div_euclid(86_400) + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    yoe + era * 400 + i64::from(month <= 2)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(year: i64, month: i64, day: i64, hour: i64) -> i64 {
        days_from_civil(year, month, day) * 86_400 + hour * 3_600
    }

    fn nth(month: u8, week: u8, hour: u8) -> WindowsDstTransition {
        WindowsDstTransition::nth_weekday(month, week, 0, hour, 0).expect("transition")
    }

    fn rules(
        bias: i32,
        daylight_bias: i32,
        standard: Option<WindowsDstTransition>,
        daylight: Option<WindowsDstTransition>,
    ) -> WindowsZoneRules {
        WindowsZoneRules::try_new(bias, 0, daylight_bias, standard, daylight).expect("rules")
    }

    /// United States rules from 2007: second Sunday of March, first Sunday of November, 02:00.
    fn us_from_2007() -> WindowsZoneRules {
        rules(300, -60, Some(nth(11, 1, 2)), Some(nth(3, 2, 2)))
    }

    /// United States rules through 2006: first Sunday of April, last Sunday of October, 02:00.
    fn us_through_2006() -> WindowsZoneRules {
        rules(300, -60, Some(nth(10, 5, 2)), Some(nth(4, 1, 2)))
    }

    fn civil(year: i32, month: u8, day: u8, hour: u8, minute: u8, second: u8) -> CivilTime {
        CivilTime::new(year, month, day, hour, minute, second).expect("civil time")
    }

    fn fixed_bias(minutes_west: i32) -> WindowsZoneRules {
        rules(minutes_west, 0, None, None)
    }

    #[test]
    fn kib_windows_historical_tz_calendar_anchors() {
        assert_eq!(days_from_civil(1970, 1, 1), 0);
        assert_eq!(civil_year(0), 1970);
        assert_eq!(days_in_month(2000, 2), 29);
        assert_eq!(days_in_month(2100, 2), 28);
        assert!(WindowsDstTransition::absolute(2000, 2, 29, 0, 0).is_some());
        assert!(WindowsDstTransition::absolute(1900, 2, 29, 0, 0).is_none());
        assert!(CivilTime::new(2006, 2, 29, 0, 0, 0).is_none());
    }

    #[test]
    fn kib_windows_historical_tz_eastern_transition_instants_match_the_recurring_rule() {
        let zone = us_from_2007();
        // 2026-03-08 07:00Z starts daylight time; 2026-11-01 06:00Z ends it.
        let start = at(2026, 3, 8, 7);
        assert_eq!(zone.offset_seconds(start - 1), -5 * 3600);
        assert_eq!(zone.offset_seconds(start), -4 * 3600);
        let end = at(2026, 11, 1, 6);
        assert_eq!(zone.offset_seconds(end - 1), -4 * 3600);
        assert_eq!(zone.offset_seconds(end), -5 * 3600);
        // 2006 shape, on its own rule, not through the year table.
        let old = us_through_2006();
        let old_start = at(2006, 4, 2, 7);
        assert_eq!(old.offset_seconds(old_start - 1), -5 * 3600);
        assert_eq!(old.offset_seconds(old_start), -4 * 3600);
        assert_eq!(old.offset_seconds(at(2006, 3, 15, 17)), -5 * 3600);
        let old_end = at(2006, 10, 29, 6);
        assert_eq!(old.offset_seconds(old_end - 1), -4 * 3600);
        assert_eq!(old.offset_seconds(old_end), -5 * 3600);
    }

    #[test]
    fn kib_windows_historical_tz_spring_gap_is_refused() {
        let zone = us_from_2007();
        // 2007-03-11 02:00 EST is the spring-forward. 02:00 through 02:59 local do not occur.
        assert_eq!(zone.classify_local(civil(2007, 3, 11, 2, 0, 0)), LocalCivil::Gap);
        assert_eq!(zone.classify_local(civil(2007, 3, 11, 2, 30, 0)), LocalCivil::Gap);
        assert_eq!(
            zone.local_to_unix(civil(2007, 3, 11, 2, 30, 0)),
            Err(LocalCivilFault::Gap)
        );
        let first_daylight = zone.local_to_unix(civil(2007, 3, 11, 3, 0, 0)).expect("03:00");
        assert_eq!(first_daylight, at(2007, 3, 11, 7));
        assert_eq!(zone.offset_seconds(first_daylight), -4 * 3600);
        let last_standard = zone
            .local_to_unix(civil(2007, 3, 11, 1, 59, 59))
            .expect("01:59:59");
        assert_eq!(last_standard, at(2007, 3, 11, 6) + 59 * 60 + 59);
        assert_eq!(zone.offset_seconds(last_standard), -5 * 3600);
    }

    #[test]
    fn kib_windows_historical_tz_fall_fold_rolls_back_to_standard() {
        let zone = us_from_2007();
        // 2007-11-04 01:30 occurs as EDT (05:30Z) and again as EST (06:30Z).
        let daylight = at(2007, 11, 4, 5) + 30 * 60;
        let standard = at(2007, 11, 4, 6) + 30 * 60;
        assert_eq!(
            zone.classify_local(civil(2007, 11, 4, 1, 30, 0)),
            LocalCivil::Fold { daylight, standard }
        );
        assert_eq!(
            zone.local_to_unix(civil(2007, 11, 4, 1, 30, 0)).expect("fold"),
            standard,
            "the fold rolls back to the standard-time occurrence"
        );
        assert_eq!(zone.offset_seconds(daylight), -4 * 3600);
        assert_eq!(zone.offset_seconds(standard), -5 * 3600);
        // 02:00 local is only standard time: the daylight 02:00 is the instant the clock jumps back.
        let two = zone.local_to_unix(civil(2007, 11, 4, 2, 0, 0)).expect("02:00");
        assert_eq!(two, at(2007, 11, 4, 7));
        assert_eq!(zone.offset_seconds(two), -5 * 3600);
    }

    #[test]
    fn kib_windows_historical_tz_no_table_keeps_the_current_year_rule() {
        let history = WindowsZoneHistory::from_years([], us_from_2007());
        assert_eq!(history.offset_seconds(at(2026, 1, 15, 17)), -5 * 3600);
        assert_eq!(history.offset_seconds(at(2026, 7, 15, 16)), -4 * 3600);
        assert_eq!(history.offset_seconds(at(2026, 3, 8, 7) - 1), -5 * 3600);
        assert_eq!(history.offset_seconds(at(2026, 3, 8, 7)), -4 * 3600);
    }

    #[test]
    fn kib_windows_historical_tz_current_year_rule_is_not_the_fallback() {
        // The fallback has no daylight saving. 2026's own rule does. July must use 2026.
        let history = WindowsZoneHistory::from_years([(2026, us_from_2007())], fixed_bias(300));
        assert_eq!(history.offset_seconds(at(2026, 7, 15, 16)), -4 * 3600);
        assert_eq!(history.offset_seconds(at(2026, 1, 15, 17)), -5 * 3600);
    }

    #[test]
    fn kib_windows_historical_tz_before_the_rules_change_keeps_the_old_offset() {
        // Fallback is the post-2007 rule. 2006-03-15 17:00Z is still standard time under the
        // 2006 rule (daylight starts 2006-04-02) and would be daylight under the 2007 rule.
        let history = WindowsZoneHistory::from_years(
            [(2006, us_through_2006()), (2007, us_from_2007())],
            us_from_2007(),
        );
        assert_eq!(history.offset_seconds(at(2006, 3, 15, 17)), -5 * 3600);
        assert_eq!(history.offset_seconds(at(2007, 3, 15, 17)), -4 * 3600);
        assert_eq!(history.offset_seconds(at(2006, 7, 15, 16)), -4 * 3600);
        assert_eq!(history.offset_seconds(at(2006, 4, 2, 7) - 1), -5 * 3600);
        assert_eq!(history.offset_seconds(at(2006, 4, 2, 7)), -4 * 3600);
    }

    #[test]
    fn kib_windows_historical_tz_year_outside_the_table_uses_the_endpoint_rule() {
        let history = WindowsZoneHistory::from_years(
            [(2006, us_through_2006()), (2007, us_from_2007())],
            fixed_bias(0),
        );
        // 2005 clamps to 2006: March is still standard. The 2007 shape would already be daylight
        // (second Sunday of March 2005 is the 13th).
        assert_eq!(history.offset_seconds(at(2005, 3, 15, 17)), -5 * 3600);
        // 2008 clamps to 2007: March 15 is daylight (second Sunday is the 9th).
        assert_eq!(history.offset_seconds(at(2008, 3, 15, 17)), -4 * 3600);
        // 1969 summer clamps to the 2006 shape, which is daylight in July.
        assert_eq!(history.offset_seconds(at(1969, 7, 15, 16)), -4 * 3600);
    }

    #[test]
    fn kib_windows_historical_tz_missing_year_rolls_back_to_the_fallback() {
        let history = WindowsZoneHistory::from_years(
            [(2006, us_through_2006()), (2008, us_from_2007())],
            fixed_bias(300),
        );
        assert_eq!(history.offset_seconds(at(2006, 7, 15, 16)), -4 * 3600);
        // 2007 is a hole: refuse it and use the no-daylight fallback, not a neighbor.
        assert_eq!(history.offset_seconds(at(2007, 7, 15, 16)), -5 * 3600);
        assert_eq!(history.offset_seconds(at(2008, 7, 15, 16)), -4 * 3600);
    }

    #[test]
    fn kib_windows_historical_tz_base_offset_change_follows_the_local_year() {
        let history = WindowsZoneHistory::from_years(
            [(2006, fixed_bias(-600)), (2007, fixed_bias(-660))],
            fixed_bias(0),
        );
        // 12:30Z is still 2006-12-31 locally at UTC+10.
        assert_eq!(history.offset_seconds(at(2006, 12, 31, 12) + 30 * 60), 10 * 3600);
        // 14:30Z is 2007-01-01 locally at UTC+10 and at UTC+11. The consistent offset is UTC+11.
        assert_eq!(history.offset_seconds(at(2006, 12, 31, 14) + 30 * 60), 11 * 3600);
    }

    #[test]
    fn kib_windows_historical_tz_inconsistent_new_year_rolls_back() {
        // 2007-01-01 05:30Z is 2006-12-31 under UTC-6 and 2007-01-01 under UTC-5. Neither
        // year's own offset reproduces its year. The answer is the fallback, not either year.
        let history =
            WindowsZoneHistory::from_years([(2006, fixed_bias(300)), (2007, fixed_bias(360))], fixed_bias(0));
        assert_eq!(history.offset_seconds(at(2007, 1, 1, 5) + 30 * 60), 0);
    }

    #[test]
    fn kib_windows_historical_tz_duplicate_year_keeps_the_first_rule() {
        let history = WindowsZoneHistory::from_years(
            [(2006, us_through_2006()), (2006, us_from_2007())],
            us_from_2007(),
        );
        assert_eq!(history.offset_seconds(at(2006, 3, 15, 17)), -5 * 3600);
    }

    #[test]
    fn kib_windows_historical_tz_absolute_transition_does_not_recur() {
        let spring = WindowsDstTransition::absolute(2011, 3, 27, 2, 0).expect("date");
        let autumn = WindowsDstTransition::absolute(2011, 10, 30, 2, 0).expect("date");
        let year_2011 = rules(300, -60, Some(autumn), Some(spring));
        let history = WindowsZoneHistory::from_years([(2011, year_2011)], fixed_bias(0));
        assert_eq!(history.offset_seconds(at(2011, 1, 15, 17)), -5 * 3600);
        assert_eq!(history.offset_seconds(at(2011, 7, 15, 16)), -4 * 3600);
        // 2012 clamps to the 2011 rule object. The absolute dates do not fire in 2012, so the
        // offset stays at that rule's standard bias rather than the zero fallback.
        assert_eq!(history.offset_seconds(at(2012, 7, 15, 16)), -5 * 3600);
    }

    #[test]
    fn kib_windows_historical_tz_southern_rule_change_uses_that_year() {
        // Bias -600 is UTC+10. Daylight bias -60 makes UTC+11.
        // 2007: daylight from the first Sunday of October. 2006: from the first Sunday of November.
        let y2006 = rules(-600, -60, Some(nth(4, 1, 3)), Some(nth(11, 1, 2)));
        let y2007 = rules(-600, -60, Some(nth(4, 1, 3)), Some(nth(10, 1, 2)));
        let history = WindowsZoneHistory::from_years([(2006, y2006), (2007, y2007)], y2007);
        // 2006-10-15 is before November, so standard time. The 2007 rule is already daylight.
        assert_eq!(history.offset_seconds(at(2006, 10, 15, 0)), 10 * 3600);
        assert_eq!(history.offset_seconds(at(2007, 10, 15, 0)), 11 * 3600);
        assert_eq!(history.offset_seconds(at(2006, 1, 15, 0)), 11 * 3600);
    }

    #[test]
    fn kib_windows_historical_tz_dst_switch_off_uses_the_fallback_standard_offset() {
        let history = WindowsZoneHistory::from_years([(2026, us_from_2007())], us_from_2007());
        assert_eq!(
            history.offset_seconds_observing(at(2026, 7, 15, 16), true),
            -5 * 3600
        );
        assert_eq!(
            history.offset_seconds_observing(at(2026, 7, 15, 16), false),
            -4 * 3600
        );
    }

    #[test]
    fn kib_windows_historical_tz_span_over_400_years_is_refused() {
        let history =
            WindowsZoneHistory::from_years([(1, us_through_2006()), (500, us_from_2007())], fixed_bias(0));
        assert_eq!(history.offset_seconds(at(2006, 7, 15, 16)), 0);
    }

    fn systemtime(words: [u16; 8]) -> [u8; 16] {
        let mut bytes = [0u8; 16];
        for (index, word) in words.iter().enumerate() {
            bytes[index * 2..index * 2 + 2].copy_from_slice(&word.to_le_bytes());
        }
        bytes
    }

    fn reg_tzi(
        bias: i32,
        standard_bias: i32,
        daylight_bias: i32,
        standard: [u16; 8],
        daylight: [u16; 8],
    ) -> [u8; 44] {
        let mut bytes = [0u8; 44];
        bytes[0..4].copy_from_slice(&bias.to_le_bytes());
        bytes[4..8].copy_from_slice(&standard_bias.to_le_bytes());
        bytes[8..12].copy_from_slice(&daylight_bias.to_le_bytes());
        bytes[12..28].copy_from_slice(&systemtime(standard));
        bytes[28..44].copy_from_slice(&systemtime(daylight));
        bytes
    }

    #[test]
    fn kib_windows_historical_tz_bad_reg_tzi_is_refused() {
        assert!(WindowsZoneRules::from_reg_tzi(&[0u8; 43]).is_none());
        let mut huge = reg_tzi(0, 0, 0, [0; 8], [0; 8]);
        huge[0..4].copy_from_slice(&(MAX_BIAS_MINUTES + 1).to_le_bytes());
        assert!(WindowsZoneRules::from_reg_tzi(&huge).is_none());
        // Exactly one transition present.
        let one_sided = reg_tzi(300, 0, -60, [0; 8], [0, 3, 0, 2, 2, 0, 0, 0]);
        assert!(WindowsZoneRules::from_reg_tzi(&one_sided).is_none());
        // Absolute February 29 in a common year.
        let bad_day = reg_tzi(
            300,
            0,
            -60,
            [1900, 2, 0, 29, 2, 0, 0, 0],
            [1900, 10, 0, 30, 2, 0, 0, 0],
        );
        assert!(WindowsZoneRules::from_reg_tzi(&bad_day).is_none());
        // Both transitions absent: a fixed offset, biases kept.
        let fixed = WindowsZoneRules::from_reg_tzi(&reg_tzi(-330, 0, 0, [0; 8], [0; 8])).expect("fixed");
        assert_eq!(fixed.standard_offset_seconds(), 330 * 60);
        assert_eq!(fixed.offset_seconds(at(2026, 7, 1, 0)), 330 * 60);
    }

    #[test]
    fn kib_windows_historical_tz_time_fields_order_is_not_reg_tzi() {
        // TIME_FIELDS for "second Sunday of March 02:00" is year, month, week, hour, minute, ...
        // Read as SYSTEMTIME that is "second Tuesday of March 02:00".
        let time_fields_as_systemtime = [0u16, 3, 2, 2, 2, 0, 0, 0];
        let systemtime_sunday = [0u16, 3, 0, 2, 2, 0, 0, 0];
        let misread = WindowsZoneRules::from_reg_tzi(&reg_tzi(
            480,
            0,
            -60,
            [0, 11, 1, 1, 2, 0, 0, 0],
            time_fields_as_systemtime,
        ))
        .expect("parsed");
        let sunday = WindowsZoneRules::from_reg_tzi(&reg_tzi(
            480,
            0,
            -60,
            [0, 11, 0, 1, 2, 0, 0, 0],
            systemtime_sunday,
        ))
        .expect("parsed");
        // 2026-03-08 10:00Z is the Sunday rule's start (Pacific). The Tuesday misread is later.
        let start = at(2026, 3, 8, 10);
        assert_eq!(sunday.offset_seconds(start - 1), -8 * 3600);
        assert_eq!(sunday.offset_seconds(start), -7 * 3600);
        assert_eq!(misread.offset_seconds(start), -8 * 3600);
    }

    #[test]
    fn kib_windows_historical_tz_reg_tzi_bytes_drive_the_offset() {
        let y2006 = WindowsZoneRules::from_reg_tzi(&reg_tzi(
            300,
            0,
            -60,
            [0, 10, 0, 5, 2, 0, 0, 0],
            [0, 4, 0, 1, 2, 0, 0, 0],
        ))
        .expect("2006");
        let y2007 = WindowsZoneRules::from_reg_tzi(&reg_tzi(
            300,
            0,
            -60,
            [0, 11, 0, 1, 2, 0, 0, 0],
            [0, 3, 0, 2, 2, 0, 0, 0],
        ))
        .expect("2007");
        let history = WindowsZoneHistory::from_years([(2006, y2006), (2007, y2007)], y2007);
        assert_eq!(history.offset_seconds(at(2006, 3, 15, 17)), -5 * 3600);
        assert_eq!(history.offset_seconds(at(2007, 3, 15, 17)), -4 * 3600);
    }

    #[test]
    fn kib_windows_historical_tz_years_outside_1_to_9999_are_dropped() {
        let history =
            WindowsZoneHistory::from_years([(0, us_through_2006()), (10_000, us_from_2007())], fixed_bias(0));
        assert_eq!(history.offset_seconds(at(2006, 7, 15, 16)), 0);
    }

    #[test]
    fn kib_windows_historical_tz_missing_endpoint_is_a_hole() {
        // The registry span is 2006..=2008, but 2006's blob is missing. 2006 stays inside the
        // span and rolls back; it does not clamp onto 2007.
        let history = WindowsZoneHistory::from_year_span(
            2006,
            2008,
            [(2007, us_from_2007()), (2008, us_from_2007())],
            fixed_bias(300),
        );
        assert_eq!(history.offset_seconds(at(2006, 7, 15, 16)), -5 * 3600);
        assert_eq!(history.offset_seconds(at(2007, 7, 15, 16)), -4 * 3600);
        // 2005 is outside the span, so it clamps to 2006, which is itself a hole.
        assert_eq!(history.offset_seconds(at(2005, 7, 15, 16)), -5 * 3600);
    }

    #[test]
    fn kib_windows_historical_tz_zone_key_refuses_a_path() {
        assert!(zone_key_usable("Eastern Standard Time"));
        assert!(!zone_key_usable(""));
        assert!(!zone_key_usable("a\\b"));
        assert!(!zone_key_usable("a/b"));
        assert!(!zone_key_usable("."));
        assert!(!zone_key_usable(".."));
        assert!(!zone_key_usable(&"n".repeat(128)));
        assert!(zone_key_usable(&"n".repeat(127)));
    }

    #[test]
    fn kib_windows_historical_tz_reg_tzi_ignores_trailing_bytes() {
        let mut bytes = reg_tzi(300, 0, -60, [0, 11, 0, 1, 2, 0, 0, 0], [0, 3, 0, 2, 2, 0, 0, 0]).to_vec();
        bytes.extend_from_slice(&[0xAB, 0xCD]);
        let rules = WindowsZoneRules::from_reg_tzi(&bytes).expect("parsed");
        assert_eq!(rules.offset_seconds(at(2007, 3, 15, 17)), -4 * 3600);
        assert_eq!(rules.offset_seconds(at(2007, 1, 15, 17)), -5 * 3600);
    }
}
