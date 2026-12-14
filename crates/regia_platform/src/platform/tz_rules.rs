// SPDX-License-Identifier: MPL-2.0
//! Windows time zone rules evaluated at an instant (KI-ED-070). Windows keeps the zone as a bias
//! plus two transition rules; this evaluates them for any instant, so a wall time on the other
//! side of a daylight-saving change gets that period's offset. Pure arithmetic, no registry:
//! `windows.rs` reads the values, tests run everywhere.
//!
//! The `StandardStart`/`DaylightStart` values under `Control\TimeZoneInformation` are
//! `TIME_FIELDS` (Year, Month, Day, Hour, Minute, Second, Milliseconds, Weekday), not the
//! `SYSTEMTIME` order of `TIME_ZONE_INFORMATION` (Year, Month, DayOfWeek, Day, Hour, ...): read as
//! `SYSTEMTIME`, US Pacific's `DaylightStart` became "the 2nd Tuesday of March at 00:00", 46 hours
//! late (v08-po-tz-registry-field-order, ADR-10912).
//!
//! Source: the public `TIME_ZONE_INFORMATION`, `SYSTEMTIME` and `TIME_FIELDS` documentation (a
//! transition rule with year 0 is "the day-th weekday of the month, 5 meaning the last"; the
//! daylight rule is given in the local standard time, the standard rule in the local daylight
//! time), the registry bytes of a Windows 11 host (build 26300) checked against .NET
//! `TimeZoneInfo.Local`, and the public-domain civil-calendar day-count algorithms (H. Hinnant,
//! "chrono-Compatible Low-Level Date Algorithms").

/// One transition rule: the `week`-th (1 to 5, 5 = last) `day_of_week` (0 = Sunday) of `month`
/// (1 to 12) at `hour:minute` local time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Transition {
    pub(crate) month: u8,
    pub(crate) week: u8,
    pub(crate) day_of_week: u8,
    pub(crate) hour: u8,
    pub(crate) minute: u8,
}

impl Transition {
    /// Reads a 16-byte registry `TIME_FIELDS` rule (the `StandardStart`/`DaylightStart` values of
    /// `Control\TimeZoneInformation`): words Year, Month, Day (the week, 1 to 5), Hour, Minute,
    /// Second, Milliseconds, Weekday (0 = Sunday). `None` for an absolute date (`Year != 0`), an
    /// all-zero value (no transition) or fields out of range.
    pub(crate) fn from_time_fields(bytes: &[u8]) -> Option<Self> {
        let word = |i: usize| {
            bytes
                .get(i * 2..i * 2 + 2)
                .map(|b| u16::from_le_bytes([b[0], b[1]]))
        };
        let (year, month, week, hour, minute, dow) =
            (word(0)?, word(1)?, word(2)?, word(3)?, word(4)?, word(7)?);
        let valid = year == 0
            && (1..=12).contains(&month)
            && dow <= 6
            && (1..=5).contains(&week)
            && hour < 24
            && minute < 60;
        valid.then_some(Self {
            month: month as u8,
            week: week as u8,
            day_of_week: dow as u8,
            hour: hour as u8,
            minute: minute as u8,
        })
    }

    /// The rule's local wall time in `year`, as seconds since the Unix epoch read as if the local
    /// clock were UTC.
    fn local_seconds(self, year: i64) -> i64 {
        let first = days_from_civil(year, i64::from(self.month), 1);
        // Day of week of the first of the month: 1970-01-01 was a Thursday (4).
        let first_dow = (first + 4).rem_euclid(7);
        let delta = (i64::from(self.day_of_week) - first_dow).rem_euclid(7);
        let mut day = 1 + delta + (i64::from(self.week) - 1) * 7;
        let length = days_in_month(year, i64::from(self.month));
        while day > length {
            day -= 7;
        }
        (first + day - 1) * 86_400 + i64::from(self.hour) * 3_600 + i64::from(self.minute) * 60
    }
}

/// A Windows zone: the bias values in minutes west of UTC and the two rules.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ZoneRules {
    pub(crate) bias: i32,
    pub(crate) standard_bias: i32,
    pub(crate) daylight_bias: i32,
    /// Where daylight time ends; `None` with `daylight` `None` for a zone without it.
    pub(crate) standard: Option<Transition>,
    /// Where daylight time starts.
    pub(crate) daylight: Option<Transition>,
}

impl ZoneRules {
    /// The local UTC offset in seconds (east positive) at `unix_secs`.
    pub(crate) fn offset_seconds(&self, unix_secs: i64) -> i32 {
        let standard_offset = -(self.bias + self.standard_bias) * 60;
        let (Some(standard), Some(daylight)) = (self.standard, self.daylight) else {
            return standard_offset;
        };
        let daylight_offset = -(self.bias + self.daylight_bias) * 60;
        let year = civil_year(unix_secs + i64::from(standard_offset));
        // The daylight rule is in standard local time, the standard rule in daylight local time.
        let starts = daylight.local_seconds(year) - i64::from(standard_offset);
        let ends = standard.local_seconds(year) - i64::from(daylight_offset);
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
}

fn is_leap(year: i64) -> bool {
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

    /// 2026-01-01T00:00:00Z.
    const Y2026: i64 = 1_767_225_600;

    fn at(year: i64, month: i64, day: i64, hour: i64) -> i64 {
        days_from_civil(year, month, day) * 86_400 + hour * 3_600
    }

    /// US Eastern: bias 300; daylight from the second Sunday of March 02:00, standard from the
    /// first Sunday of November 02:00.
    fn eastern() -> ZoneRules {
        ZoneRules {
            bias: 300,
            standard_bias: 0,
            daylight_bias: -60,
            standard: Some(Transition {
                month: 11,
                week: 1,
                day_of_week: 0,
                hour: 2,
                minute: 0,
            }),
            daylight: Some(Transition {
                month: 3,
                week: 2,
                day_of_week: 0,
                hour: 2,
                minute: 0,
            }),
        }
    }

    #[test]
    fn calendar_helpers_match_known_dates() {
        assert_eq!(days_from_civil(1970, 1, 1), 0);
        assert_eq!(days_from_civil(2026, 1, 1) * 86_400, Y2026);
        assert_eq!(civil_year(Y2026 - 1), 2025);
        assert_eq!(civil_year(Y2026), 2026);
        assert_eq!(days_in_month(2028, 2), 29);
        assert_eq!(days_in_month(2100, 2), 28);
    }

    #[test]
    fn eastern_gets_each_period_its_own_offset() {
        let zone = eastern();
        // Winter 2026-01-15 12:00Z is EST (-5 h); summer 2026-07-15 is EDT (-4 h). The registry's
        // one current bias gave both rows the same offset (KI-ED-070).
        assert_eq!(zone.offset_seconds(at(2026, 1, 15, 12)), -5 * 3600);
        assert_eq!(zone.offset_seconds(at(2026, 7, 15, 12)), -4 * 3600);
        assert_eq!(zone.offset_seconds(at(2026, 12, 25, 12)), -5 * 3600);
    }

    #[test]
    fn eastern_transitions_fall_on_the_rule_instants() {
        let zone = eastern();
        // 2026: DST starts Sunday 2026-03-08 at 02:00 EST = 07:00Z, ends Sunday 2026-11-01 at
        // 02:00 EDT = 06:00Z.
        let start = at(2026, 3, 8, 7);
        assert_eq!(zone.offset_seconds(start - 1), -5 * 3600);
        assert_eq!(zone.offset_seconds(start), -4 * 3600);
        let end = at(2026, 11, 1, 6);
        assert_eq!(zone.offset_seconds(end - 1), -4 * 3600);
        assert_eq!(zone.offset_seconds(end), -5 * 3600);
    }

    #[test]
    fn southern_hemisphere_daylight_spans_the_new_year() {
        // Sydney: bias -600; daylight from the first Sunday of October 02:00, standard from the
        // first Sunday of April 03:00.
        let zone = ZoneRules {
            bias: -600,
            standard_bias: 0,
            daylight_bias: -60,
            standard: Some(Transition {
                month: 4,
                week: 1,
                day_of_week: 0,
                hour: 3,
                minute: 0,
            }),
            daylight: Some(Transition {
                month: 10,
                week: 1,
                day_of_week: 0,
                hour: 2,
                minute: 0,
            }),
        };
        assert_eq!(zone.offset_seconds(at(2026, 1, 15, 0)), 11 * 3600);
        assert_eq!(zone.offset_seconds(at(2026, 7, 15, 0)), 10 * 3600);
        assert_eq!(zone.offset_seconds(at(2026, 12, 15, 0)), 11 * 3600);
    }

    #[test]
    fn the_last_week_rule_picks_the_last_weekday_of_the_month() {
        // The European rule: last Sunday of March / October at 01:00 UTC; here as a zone with
        // bias 0 (London): 2026-03-29 and 2026-10-25.
        let zone = ZoneRules {
            bias: 0,
            standard_bias: 0,
            daylight_bias: -60,
            standard: Some(Transition {
                month: 10,
                week: 5,
                day_of_week: 0,
                hour: 2,
                minute: 0,
            }),
            daylight: Some(Transition {
                month: 3,
                week: 5,
                day_of_week: 0,
                hour: 1,
                minute: 0,
            }),
        };
        assert_eq!(zone.offset_seconds(at(2026, 3, 29, 0)), 0);
        assert_eq!(zone.offset_seconds(at(2026, 3, 29, 1)), 3600);
        assert_eq!(zone.offset_seconds(at(2026, 10, 25, 0)), 3600);
        assert_eq!(zone.offset_seconds(at(2026, 10, 25, 1)), 0);
    }

    #[test]
    fn a_zone_without_rules_keeps_its_standard_offset() {
        let zone = ZoneRules {
            bias: -330,
            standard_bias: 0,
            daylight_bias: 0,
            standard: None,
            daylight: None,
        };
        assert_eq!(zone.offset_seconds(Y2026), 19_800);
        assert_eq!(zone.offset_seconds(at(2026, 7, 1, 0)), 19_800);
    }

    /// Hex text of a registry binary value, as `reg query` prints it.
    fn hex(text: &str) -> Vec<u8> {
        (0..text.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&text[i..i + 2], 16).expect("hex"))
            .collect()
    }

    #[test]
    fn registry_time_fields_decode_and_refuse_absolute_dates() {
        // US Pacific on a Windows 11 host (v08-po-tz-registry-field-order): DaylightStart is the
        // second Sunday of March 02:00, StandardStart the first Sunday of November 02:00.
        // Read in SYSTEMTIME order these became "2nd Tuesday of March 00:00" and "2nd Monday of
        // November 00:00".
        assert_eq!(
            Transition::from_time_fields(&hex("00000300020002000000000000000000")),
            Some(Transition {
                month: 3,
                week: 2,
                day_of_week: 0,
                hour: 2,
                minute: 0
            })
        );
        assert_eq!(
            Transition::from_time_fields(&hex("00000B00010002000000000000000000")),
            Some(Transition {
                month: 11,
                week: 1,
                day_of_week: 0,
                hour: 2,
                minute: 0
            })
        );
        // Weekday is the last word: a Saturday rule (6) at 23:59.
        let mut bytes = [0u8; 16];
        for (i, v) in [0u16, 10, 5, 23, 59, 0, 0, 6].iter().enumerate() {
            bytes[i * 2..i * 2 + 2].copy_from_slice(&v.to_le_bytes());
        }
        assert_eq!(
            Transition::from_time_fields(&bytes),
            Some(Transition {
                month: 10,
                week: 5,
                day_of_week: 6,
                hour: 23,
                minute: 59
            })
        );
        assert_eq!(Transition::from_time_fields(&[0u8; 16]), None);
        bytes[0] = 0xEA;
        bytes[1] = 0x07; // Year 2026: an absolute date is not a recurring rule
        assert_eq!(Transition::from_time_fields(&bytes), None);
        assert_eq!(Transition::from_time_fields(&bytes[..8]), None);
    }

    #[test]
    fn pacific_from_the_registry_bytes_changes_on_the_2026_rule_instants() {
        // The host check of v08-po-tz-registry-field-order: .NET's TimeZoneInfo.Local flips to
        // PDT at 2026-03-08T10:00Z and back to PST at 2026-11-01T09:00Z.
        let zone = ZoneRules {
            bias: 480,
            standard_bias: 0,
            daylight_bias: -60,
            standard: Transition::from_time_fields(&hex("00000B00010002000000000000000000")),
            daylight: Transition::from_time_fields(&hex("00000300020002000000000000000000")),
        };
        let start = at(2026, 3, 8, 10);
        assert_eq!(zone.offset_seconds(start - 1), -8 * 3600);
        assert_eq!(zone.offset_seconds(start), -7 * 3600);
        let end = at(2026, 11, 1, 9);
        assert_eq!(zone.offset_seconds(end - 1), -7 * 3600);
        assert_eq!(zone.offset_seconds(end), -8 * 3600);
    }
}
