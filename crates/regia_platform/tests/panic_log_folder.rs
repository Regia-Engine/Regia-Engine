// SPDX-License-Identifier: MPL-2.0
//! A forced panic writes its log under the settings folder, not the working directory
//! (ADR-16006): with no `logs://` folder configured the crash hook falls back to
//! `crash::default_crash_dir()`.
#![cfg(not(target_os = "android"))]

#[test]
fn a_forced_panic_logs_under_the_settings_folder_not_the_working_directory() {
    let root = regia_test_utils::unique_temp_dir("panic-root");
    let work = regia_test_utils::unique_temp_dir("panic-cwd");
    regia_platform::paths::set_data_dir(Some(root.clone()));
    std::env::set_current_dir(&work).unwrap_or_else(|err| panic!("{err}"));
    let expected = root.join("logs");
    assert_eq!(regia_platform::crash::default_crash_dir(), Some(expected.clone()));
    assert_eq!(
        regia_platform::crash::crash_dir(),
        None,
        "nothing configured logs://"
    );

    regia_platform::crash::install_panic_hook();
    let joined = std::thread::spawn(|| panic!("forced panic for the log folder test")).join();
    assert!(joined.is_err());

    let reports: Vec<_> = std::fs::read_dir(&expected)
        .unwrap_or_else(|err| panic!("{}: {err}", expected.display()))
        .filter_map(Result::ok)
        .filter(|e| e.file_name().to_string_lossy().starts_with("crash-"))
        .collect();
    assert_eq!(reports.len(), 1, "one report under {}", expected.display());
    let text = std::fs::read_to_string(reports[0].path()).unwrap_or_else(|err| panic!("{err}"));
    assert!(text.contains("forced panic for the log folder test"), "{text}");
    let in_cwd: Vec<_> = std::fs::read_dir(&work)
        .unwrap_or_else(|err| panic!("{err}"))
        .filter_map(Result::ok)
        .map(|e| e.file_name())
        .collect();
    assert!(
        in_cwd.is_empty(),
        "nothing written to the working directory: {in_cwd:?}"
    );
}
