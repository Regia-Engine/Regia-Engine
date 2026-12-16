// SPDX-License-Identifier: MPL-2.0
//! Launch arguments carried by the Android launching intent (ADR-14499).
//!
//! An Android activity has no command line: a launcher, `adb shell am start` or a test harness
//! passes options as intent extras instead. A game reads its own options from one string-array
//! extra named [`LAUNCH_ARGS_EXTRA`]:
//!
//! ```text
//! adb shell am start -n <package>/.RegiaActivity --esa args map01,--windowed
//! ```
//!
//! `am` splits the `--esa` value on commas (`\,` keeps a literal comma). A plain string extra
//! (`--es args map01`) counts as a single argument. Desktop and iOS processes have a real command
//! line (`std::env::args`), so [`launch_args`] is empty there.

/// The intent extra that carries the launch arguments: `am start --esa args a,b,c`.
pub const LAUNCH_ARGS_EXTRA: &str = "args";

/// The arguments the launching intent carried under [`LAUNCH_ARGS_EXTRA`], in order; empty
/// without the extra, before `PlatformPlugin` has been built, or off Android.
#[must_use]
pub fn launch_args() -> Vec<String> {
    #[cfg(target_os = "android")]
    {
        crate::platform::launch_intent_args(LAUNCH_ARGS_EXTRA)
    }
    #[cfg(not(target_os = "android"))]
    {
        Vec::new()
    }
}

/// The launch arguments from what the intent carried under one key: the string array when there
/// is one (`--esa`), else the lone string as one argument (`--es`), else none.
#[cfg_attr(not(any(target_os = "android", test)), allow(dead_code))]
pub(crate) fn from_extras(array: Option<Vec<String>>, single: Option<String>) -> Vec<String> {
    match (array, single) {
        (Some(array), _) => array,
        (None, Some(single)) => vec![single],
        (None, None) => Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_string_array_extra_is_the_argument_list() {
        let esa = Some(vec!["a".to_owned(), "b".to_owned()]);
        assert_eq!(from_extras(esa, None), ["a", "b"]);
    }

    #[test]
    fn a_lone_string_extra_is_one_argument_and_no_extra_is_none() {
        assert_eq!(from_extras(None, Some("a,b".to_owned())), ["a,b"]);
        assert!(from_extras(None, None).is_empty());
        assert!(from_extras(Some(Vec::new()), Some("x".to_owned())).is_empty());
    }

    #[test]
    fn desktop_processes_have_no_intent_arguments() {
        if cfg!(not(target_os = "android")) {
            assert!(launch_args().is_empty());
        }
    }
}
