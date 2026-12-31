// SPDX-License-Identifier: MPL-2.0
//! `scripts/clean-machine-macos-agent.sh` (ADR-12491): an agent installs the engine on a clean Mac user from
//! the book alone, creates a project from a template and packages it through the headless editor into an
//! unsigned (ad-hoc signed, not notarized) arm64 `.app`. The real run needs an Apple Silicon Mac and the
//! network; these tests pin what any host can check: the script parses, its `--dry-run` plan runs the
//! book's own commands in the book's order and ends in `agent.package` for macOS and the unsigned-app
//! checks, a changed book changes the plan, a missing book fence is refused with its code, usage errors use
//! the documented lowercase codes, a real run off a Mac is refused, the script never notarizes or signs with
//! an identity, and it holds no secret and no absolute owner path.

#[cfg(unix)]
use std::path::Path;
use std::path::PathBuf;
#[cfg(unix)]
use std::process::{Command, Output};

fn repo() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn script() -> PathBuf {
    repo().join("scripts/clean-machine-macos-agent.sh")
}

#[cfg(unix)]
fn run(args: &[&str]) -> Output {
    Command::new("sh")
        .arg(script())
        .args(args)
        .output()
        .expect("sh runs the script")
}

#[cfg(unix)]
fn text(out: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

/// The plan of a dry run for a clean Mac user, reading `book`.
#[cfg(unix)]
fn mac_plan(book: &Path) -> Output {
    run(&[
        "--dry-run",
        "--home",
        "/nonexistent/clean-home",
        "--book",
        &book.to_string_lossy(),
        "--archive",
        "/nonexistent/regia-engine-0.9.0.tar.gz",
    ])
}

/// Copies the two book pages the script reads into a temporary book folder.
#[cfg(unix)]
fn copy_book(tag: &str) -> PathBuf {
    let dir = regia_test_utils::unique_temp_dir(tag);
    for page in ["start/install.md", "getting-started.md"] {
        let to = dir.join(page);
        std::fs::create_dir_all(to.parent().expect("page has a parent")).expect("book folder");
        std::fs::copy(repo().join("book").join(page), &to).expect("copy book page");
    }
    dir
}

/// Requires a POSIX `sh` to syntax-check `scripts/clean-machine-macos-agent.sh`.
#[cfg(unix)]
#[test]
fn the_script_parses() {
    assert!(
        script().is_file(),
        "scripts/clean-machine-macos-agent.sh is missing"
    );
    let status = Command::new("sh")
        .arg("-n")
        .arg(script())
        .status()
        .expect("sh -n runs");
    assert!(
        status.success(),
        "sh -n rejected scripts/clean-machine-macos-agent.sh"
    );
}

/// Requires a POSIX `sh` to execute `scripts/clean-machine-macos-agent.sh --dry-run`.
#[cfg(unix)]
#[test]
fn the_dry_run_plan_runs_the_book_commands_in_order() {
    let out = mac_plan(&repo().join("book"));
    let plan = text(&out);
    assert!(out.status.success(), "dry run failed: {plan}");
    let steps = [
        "caffeinate -s -i -w",                                // the Mac stays awake for the run
        "env -i HOME=/nonexistent/clean-home",                // a clean user environment
        "clean_machine_check",                                // nothing installed before the run
        "tar -xzf regia-engine-0.9.0.tar.gz",                 // book § 0, the archive's version
        "cd regia-engine-0.9.0",                              // book § 0
        "sh.rustup.rs",                                       // book § 1
        ". \"$HOME/.cargo/env\"",                             // book § 1
        "xcode-select -p",                                    // book § 2, the install line as a check
        "rustup target add aarch64-apple-darwin",             // book § 2
        "cargo build --release -p regia_cli -p regia_editor", // book § 3
        "export PATH=\"$PWD/target/release:$PATH\"",          // book § 3
        "regia engine verify .",                              // book § 3
        "regia doctor --platform macos",                      // book § 4, on the Mac
        "regia new \"Rooftop Run\" --template first_person",  // getting started § 1
        "permissions = [",                                    // the build permission grant
        "regia editor --headless --project",                  // headless editor
        "\"event\":\"ready\"",                                // waits on the ready line
        "agent.package '{\"platform\": \"macos\", \"profile\": \"dev\", \"confirm\": true}'",
        "agent.job_status",                   // polled to its end
        "lipo -archs",                        // an arm64 executable
        "codesign --verify --strict",         // a valid signature ...
        "Signature=adhoc, no TeamIdentifier", // ... that is the ad-hoc one
        "spctl --assess",                     // Gatekeeper's verdict, recorded
        "agent.shutdown",                     // the editor ends cleanly
        "clean-machine.json",                 // the report
    ];
    let mut at = 0;
    for step in steps {
        match plan[at..].find(step) {
            Some(i) => at += i + step.len(),
            None => panic!("plan has no `{step}` after byte {at}:\n{plan}"),
        }
    }
}

/// Requires a POSIX `sh` to execute `scripts/clean-machine-macos-agent.sh --dry-run`.
#[cfg(unix)]
#[test]
fn the_profile_option_reaches_the_package_call() {
    let out = run(&[
        "--dry-run",
        "--home",
        "/nonexistent/clean-home",
        "--profile",
        "shipping",
        "--book",
        &repo().join("book").to_string_lossy(),
        "--archive",
        "/nonexistent/regia-engine-0.9.0.tar.gz",
    ]);
    let plan = text(&out);
    assert!(out.status.success(), "dry run failed: {plan}");
    assert!(
        plan.contains("\"platform\": \"macos\", \"profile\": \"shipping\""),
        "{plan}"
    );
}

/// Requires a POSIX `sh` to execute `scripts/clean-machine-macos-agent.sh --dry-run`.
#[cfg(unix)]
#[test]
fn the_plan_follows_the_book_not_a_copy_in_the_script() {
    let book = copy_book("clean_machine_macos_book_edit");
    let page = book.join("start/install.md");
    let original = std::fs::read_to_string(&page).expect("install page");
    let edited = original.replace(
        "rustup target add aarch64-apple-darwin",
        "rustup target add aarch64-apple-darwin --toolchain stable",
    );
    assert_ne!(original, edited, "the macOS tools fence moved: update this test");
    std::fs::write(&page, edited).expect("write install page");
    let plan = text(&mac_plan(&book));
    assert!(
        plan.contains("rustup target add aarch64-apple-darwin --toolchain stable"),
        "the plan did not pick up the edited book:\n{plan}"
    );
    let _ = std::fs::remove_dir_all(&book);
}

/// Requires a POSIX `sh` to execute `scripts/clean-machine-macos-agent.sh --dry-run`.
#[cfg(unix)]
#[test]
fn a_missing_book_fence_is_refused_with_its_code() {
    for tag in ["sh,clean-machine=macos-tools", "sh,clean-machine=macos-doctor"] {
        let book = copy_book("clean_machine_macos_book_missing");
        let page = book.join("start/install.md");
        let original = std::fs::read_to_string(&page).expect("install page");
        let edited = original.replace(&format!("```{tag}"), "```sh");
        assert_ne!(original, edited, "the book has no {tag} fence");
        std::fs::write(&page, edited).expect("write install page");
        let out = mac_plan(&book);
        assert_eq!(out.status.code(), Some(1), "{tag}: {}", text(&out));
        assert!(
            text(&out).contains("clean_machine_book_fence_missing"),
            "{tag}: {}",
            text(&out)
        );
        let _ = std::fs::remove_dir_all(&book);
    }
}

/// Requires a POSIX `sh` to execute `scripts/clean-machine-macos-agent.sh`.
#[cfg(unix)]
#[test]
fn usage_errors_use_lowercase_codes() {
    let none = run(&[]);
    assert_eq!(none.status.code(), Some(2));
    assert!(text(&none).contains("clean_machine_usage"), "{}", text(&none));
    let no_home = run(&["--dry-run", "--archive", "/x/regia-engine-1.tar.gz"]);
    assert_eq!(no_home.status.code(), Some(2));
    assert!(
        text(&no_home).contains("clean_machine_usage"),
        "{}",
        text(&no_home)
    );
    let bad_template = run(&[
        "--dry-run",
        "--home",
        "/x/home",
        "--template",
        "space opera",
        "--archive",
        "/x/regia-engine-1.tar.gz",
    ]);
    assert_eq!(bad_template.status.code(), Some(2));
    assert!(text(&bad_template).contains("clean_machine_usage"));
    let bad_profile = run(&[
        "--dry-run",
        "--home",
        "/x/home",
        "--profile",
        "a\"b",
        "--archive",
        "/x/regia-engine-1.tar.gz",
    ]);
    assert_eq!(bad_profile.status.code(), Some(2));
    assert!(text(&bad_profile).contains("clean_machine_usage"));
    let bad_count = run(&[
        "--dry-run",
        "--home",
        "/x/home",
        "--min-free-gb",
        "lots",
        "--archive",
        "/x/regia-engine-1.tar.gz",
    ]);
    assert_eq!(bad_count.status.code(), Some(2));
    assert!(text(&bad_count).contains("clean_machine_usage"));
    let bad_name = run(&["--dry-run", "--home", "/x/home", "--archive", "/x/engine.zip"]);
    assert_eq!(bad_name.status.code(), Some(2));
    assert!(text(&bad_name).contains("clean_machine_usage"));
}

/// Requires a POSIX `sh` to execute `scripts/clean-machine-macos-agent.sh`.
#[cfg(unix)]
#[test]
fn a_real_run_off_an_apple_silicon_mac_is_refused_before_anything_runs() {
    if cfg!(all(target_os = "macos", target_arch = "aarch64")) {
        return;
    }
    let home = regia_test_utils::unique_temp_dir("clean_machine_macos_off_mac");
    let out = run(&[
        "--home",
        &home.join("clean").to_string_lossy(),
        "--archive",
        "/nonexistent/regia-engine-0.9.0.tar.gz",
    ]);
    assert_eq!(out.status.code(), Some(1), "{}", text(&out));
    assert!(text(&out).contains("clean_machine_needs_macos"), "{}", text(&out));
    assert!(
        !home.join("clean").exists(),
        "the refused run created the home folder"
    );
    let _ = std::fs::remove_dir_all(&home);
}

#[test]
fn the_script_never_notarizes_or_signs_with_an_identity() {
    let body = std::fs::read_to_string(script()).expect("read the script");
    for word in [
        "notarytool",
        "stapler",
        "altool",
        "Developer ID",
        "--sign",
        "security find-identity",
        "keychain",
    ] {
        assert!(
            !body.contains(word),
            "scripts/clean-machine-macos-agent.sh mentions `{word}`: the run checks an unsigned .app, it never signs or notarizes"
        );
    }
}

/// Problems a text holds that a script in the repository must not: secrets and absolute owner paths.
fn leaks(text: &str) -> Vec<String> {
    let mut found = Vec::new();
    for marker in [
        "/home/",
        "/Users/",
        "/media/",
        "/srv/",
        "/mnt/",
        "/models/",
        "/root/",
        "C:\\Users",
        "-----BEGIN",
        "ghp_",
        "github_pat_",
        "glpat-",
        "xoxb-",
        "AKIA",
        "sk-",
        "password=",
        "passwd=",
        "PASSWORD=",
        "Bearer ",
    ] {
        if text.contains(marker) {
            found.push(format!("contains `{marker}`"));
        }
    }
    for word in text.split(|c: char| c.is_whitespace() || "\"'`()<>,;[]{}|".contains(c)) {
        // An e-mail address: user@example.com.
        if let Some((user, host)) = word.split_once('@')
            && !user.is_empty()
            && host.contains('.')
            && host
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '-')
            && host
                .rsplit('.')
                .next()
                .is_some_and(|tld| tld.len() >= 2 && tld.chars().all(|c| c.is_ascii_alphabetic()))
        {
            found.push(format!("e-mail address `{word}`"));
        }
        // A dotted IPv4 address.
        let parts: Vec<&str> = word.split('.').collect();
        if parts.len() == 4
            && parts
                .iter()
                .all(|p| !p.is_empty() && p.len() <= 3 && p.chars().all(|c| c.is_ascii_digit()))
        {
            found.push(format!("IPv4 address `{word}`"));
        }
        // A long key-like string: 32 or more key characters mixing letters and digits.
        let key: String = word
            .chars()
            .filter(|c| c.is_ascii_alphanumeric() || "+/=_-".contains(*c))
            .collect();
        if key.len() == word.len()
            && key.len() >= 32
            && key.chars().any(|c| c.is_ascii_digit())
            && key.chars().any(|c| c.is_ascii_alphabetic())
        {
            found.push(format!("key-like string `{word}`"));
        }
    }
    found
}

#[test]
fn the_leak_scan_finds_planted_secrets_and_paths() {
    for planted in [
        "cd /Users/someone/engine",
        "export GH=ghp_abc",
        "-----BEGIN OPENSSH PRIVATE KEY-----",
        "mail me at person@example.com",
        "ssh 192.168.0.9",
        "TOKEN=0123456789abcdef0123456789abcdef01",
    ] {
        assert!(!leaks(planted).is_empty(), "the scan missed: {planted}");
    }
    assert!(leaks("tar -xzf regia-engine-0.9.0.tar.gz && cd \"$HOME\"").is_empty());
}

#[test]
fn the_script_holds_no_secret_and_no_absolute_owner_path() {
    let body = std::fs::read_to_string(script()).expect("read the script");
    let found = leaks(&body);
    assert!(
        found.is_empty(),
        "scripts/clean-machine-macos-agent.sh: {found:?}"
    );
}
