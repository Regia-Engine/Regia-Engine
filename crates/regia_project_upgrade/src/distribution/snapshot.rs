// SPDX-License-Identifier: MPL-2.0
//! Date tags of the weekly releases (`YYYY.MM.DD`, `YYYY.MM.DD.N` for a rebuild on the same day).
//!
//! A date tag is not an engine version: the workspace version does not change with every weekly, so
//! a date tag only compares with another date tag. The tag of the running build is
//! `REGIA_SNAPSHOT_TAG` at compile time; a source build has none (ADR-17287).

use std::fmt;

use regia_project_upgrade::distribution::DistError;

/// The first year a tag can name. A smaller first number is an engine version's major number.
const FIRST_YEAR: u32 = 2000;

/// The date tag of a weekly release. The order is the release order: by date, then by rebuild.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct SnapshotTag {
    year: u32,
    month: u32,
    day: u32,
    /// `N` of `YYYY.MM.DD.N`; 0 for the first release of the day, which has no suffix.
    rebuild: u32,
}

impl SnapshotTag {
    /// Reads `tag` as a date tag. `None` when it does not start with a four-digit year and a dot
    /// (`v0.9.1`, `stable`): such a tag is not a date tag at all.
    ///
    /// # Errors
    ///
    /// `engine_tag_invalid` for a tag that starts like a date and is not one: a leading `v`, a month
    /// or day that is not two digits, a day the calendar does not have, or a bad rebuild number.
    pub fn parse(tag: &str) -> Option<Result<Self, DistError>> {
        let (year, _) = tag.strip_prefix('v').unwrap_or(tag).split_once('.')?;
        if year.len() != 4 || number(year)? < FIRST_YEAR {
            return None;
        }
        Some(Self::parse_date(tag).ok_or_else(|| {
            DistError::new(
                "engine_tag_invalid",
                format!(
                    "tag `{tag}` is not a valid date tag; expected `YYYY.MM.DD` (or `YYYY.MM.DD.N` for a \
                     rebuild) with a two-digit month and day and no leading `v`, for example `2026.12.24`"
                ),
            )
        }))
    }

    fn parse_date(tag: &str) -> Option<Self> {
        let parts: Vec<&str> = tag.split('.').collect();
        let (date, rebuild) = match parts.as_slice() {
            [year, month, day] => ([*year, *month, *day], 0),
            [year, month, day, rebuild] if !rebuild.starts_with('0') => {
                ([*year, *month, *day], number(rebuild)?)
            }
            _ => return None,
        };
        let [year, month, day] = date;
        if month.len() != 2 || day.len() != 2 {
            return None;
        }
        let (year, month, day) = (number(year)?, number(month)?, number(day)?);
        (1..=days_in_month(year, month)).contains(&day).then_some(Self {
            year,
            month,
            day,
            rebuild,
        })
    }

    /// The date tag this build was released under, or `None` for a source build and for a release
    /// that has a version number.
    pub fn running() -> Option<Self> {
        Self::parse(option_env!("REGIA_SNAPSHOT_TAG")?.trim())?.ok()
    }
}

impl fmt::Display for SnapshotTag {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:04}.{:02}.{:02}", self.year, self.month, self.day)?;
        if self.rebuild > 0 {
            write!(f, ".{}", self.rebuild)?;
        }
        Ok(())
    }
}

/// Decimal digits only: `u32::from_str` alone also accepts a leading `+`.
fn number(text: &str) -> Option<u32> {
    text.bytes()
        .all(|b| b.is_ascii_digit())
        .then(|| text.parse().ok())
        .flatten()
}

/// Days of `month` in the Gregorian calendar; 0 for a month that does not exist.
const fn days_in_month(year: u32, month: u32) -> u32 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if year.is_multiple_of(400) || (year.is_multiple_of(4) && !year.is_multiple_of(100)) => 29,
        2 => 28,
        _ => 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tag(text: &str) -> SnapshotTag {
        SnapshotTag::parse(text).expect(text).expect(text)
    }

    #[test]
    fn date_tags_parse_and_display_round_trip() {
        for text in [
            "2026.12.24",
            "2027.01.07",
            "2028.02.29",
            "2026.12.24.1",
            "2026.12.24.12",
        ] {
            assert_eq!(tag(text).to_string(), text);
        }
    }

    #[test]
    fn date_tags_order_by_date_then_rebuild() {
        let ordered = [
            "2026.12.24",
            "2026.12.24.1",
            "2026.12.24.2",
            "2026.12.24.10",
            "2026.12.31",
            "2027.01.07",
        ];
        assert!(ordered.windows(2).all(|pair| tag(pair[0]) < tag(pair[1])));
    }

    #[test]
    fn tags_that_only_look_like_dates_are_invalid() {
        for text in [
            "2026.13.40",
            "2026.1.2",
            "2026.02.29",
            "2026.00.10",
            "2026.12.00",
            "2026.12",
            "2026.12.",
            "2026.12.24.0",
            "2026.12.24.01",
            "2026.12.24.",
            "2026.12.24.1.1",
            "2026.12.24-rc1",
            "2026.+1.24",
            "2026.12.24 ",
            "v2026.12.24",
        ] {
            let err = SnapshotTag::parse(text).expect(text).expect_err(text);
            assert_eq!(err.code, "engine_tag_invalid", "{text}");
        }
    }

    #[test]
    fn versions_and_names_are_not_date_tags() {
        for text in [
            "v0.9.1",
            "0.9.1",
            "v1.0.0-alpha.1",
            "stable",
            "2026",
            "weekly.2026",
            "1999.12.31",
            "",
        ] {
            assert!(SnapshotTag::parse(text).is_none(), "{text}");
        }
    }
}
