// SPDX-License-Identifier: MPL-2.0
//! The forms of an engine release tag (ADR-16714, ADR-16875).
//!
//! A weekly release has a snapshot tag, `YYYY.MM.DD`, or `YYYY.MM.DD.N` for a rebuild on the same day (ADR-17287). An
//! alpha or a numbered release has `v<semver>`.
//!
//! The build script includes this file too, to check the tag it builds in. It must therefore use `std` only, and
//! the build script must use every function in it.

/// The environment variable that names the release tag at build time.
pub const VARIABLE: &str = "REGIA_SNAPSHOT_TAG";

/// Year, month and day of a snapshot tag `YYYY.MM.DD`: ten characters, zero-padded, a real calendar date.
#[must_use]
pub fn snapshot_date(tag: &str) -> Option<[u32; 3]> {
    let bytes = tag.as_bytes();
    let shaped = bytes.len() == 10
        && bytes.iter().enumerate().all(|(i, b)| match i {
            4 | 7 => *b == b'.',
            _ => b.is_ascii_digit(),
        });
    if !shaped {
        return None;
    }
    let number = |range: std::ops::Range<usize>| tag.get(range)?.parse::<u32>().ok();
    let (year, month, day) = (number(0..4)?, number(5..7)?, number(8..10)?);
    let leap = year.is_multiple_of(4) && (!year.is_multiple_of(100) || year.is_multiple_of(400));
    let days = match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if leap => 29,
        2 => 28,
        _ => return None,
    };
    (year > 0 && (1..=days).contains(&day)).then_some([year, month, day])
}

/// Year, month and day of a snapshot tag, with or without the rebuild number `.N` (from 1, no leading zero).
#[must_use]
pub fn weekly_date(tag: &str) -> Option<[u32; 3]> {
    match tag.get(10..).filter(|rest| !rest.is_empty()) {
        None => snapshot_date(tag),
        Some(rest) => {
            let rebuild = rest.strip_prefix('.')?;
            let counted = !rebuild.starts_with('0')
                && rebuild.bytes().all(|b| b.is_ascii_digit())
                && rebuild.parse::<u32>().is_ok();
            counted.then(|| snapshot_date(&tag[..10])).flatten()
        }
    }
}

/// Whether `tag` is `v` and a semantic version: `v0.9.1`, `v1.0.0-alpha.1`.
fn is_version_tag(tag: &str) -> bool {
    let number = |text: &str| {
        !text.is_empty()
            && text.bytes().all(|b| b.is_ascii_digit())
            && (text.len() == 1 || !text.starts_with('0'))
    };
    let word = |text: &str| !text.is_empty() && text.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-');
    let Some(rest) = tag.strip_prefix('v') else {
        return false;
    };
    let (rest, build) = rest
        .split_once('+')
        .map_or((rest, None), |(rest, build)| (rest, Some(build)));
    let (core, pre) = rest
        .split_once('-')
        .map_or((rest, None), |(core, pre)| (core, Some(pre)));
    core.split('.').count() == 3
        && core.split('.').all(number)
        // A numeric pre-release part has no leading zero; a build part may have one.
        && pre.is_none_or(|p| {
            p.split('.')
                .all(|part| word(part) && (number(part) || !part.bytes().all(|b| b.is_ascii_digit())))
        })
        && build.is_none_or(|b| b.split('.').all(word))
}

/// Whether `tag` has the form of a release tag: a snapshot date, with a rebuild number or without, or `v<semver>`.
#[must_use]
pub fn is_release_tag(tag: &str) -> bool {
    weekly_date(tag).is_some() || is_version_tag(tag)
}

/// Checks the value of [`VARIABLE`].
///
/// # Errors
///
/// A text that is not a release tag; the message names the variable.
pub fn check(tag: &str) -> Result<(), String> {
    if is_release_tag(tag) {
        return Ok(());
    }
    Err(format!(
        "{VARIABLE}=`{tag}` is not a release tag: use a real date YYYY.MM.DD, such as 2026.12.24, or v<semver>, such \
         as v1.0.0-alpha.1; leave it unset for a build that is not a release"
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dates_and_versions_are_release_tags() {
        for good in [
            "2026.12.24",
            "2026.12.24.1",
            "2026.12.24.12",
            "2028.02.29",
            "v0.9.2",
            "v1.0.0-alpha.1",
            "v1.0.0-0a+01",
        ] {
            assert_eq!(check(good), Ok(()), "{good}");
        }
        assert_eq!(snapshot_date("2026.12.24"), Some([2026, 12, 24]));
        assert_eq!(snapshot_date("v0.9.2"), None);
        assert_eq!(
            snapshot_date("2026.12.24.1"),
            None,
            "a note is named by the day alone"
        );
        assert_eq!(weekly_date("2026.12.24.1"), Some([2026, 12, 24]));
        assert_eq!(weekly_date("2026.12.24"), Some([2026, 12, 24]));
    }

    #[test]
    fn a_malformed_tag_is_refused_by_the_name_of_its_variable() {
        for bad in [
            "2026.13.01",
            "26.12.24",
            "latest",
            "2026.02.29",
            "2026.1.1",
            "2026-12-24",
            "2026.12.24.",
            "2026.12.24.0",
            "2026.12.24.01",
            "2026.12.24.1.1",
            "2026.12.24-1",
            "0.9.2",
            "v0.9",
            "v01.0.0",
            "v1.0.0-",
            "v1.0.0-01",
            "v1.0.0+",
            "v1.0.0 ",
            "v2026.12.24\n",
            "",
        ] {
            let message = check(bad).expect_err(bad);
            assert!(message.contains("REGIA_SNAPSHOT_TAG"), "{message}");
        }
    }
}
