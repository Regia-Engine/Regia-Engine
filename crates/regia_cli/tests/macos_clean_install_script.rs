// SPDX-License-Identifier: MPL-2.0
//! `scripts/macos-clean-install.sh` (ADR-10297): the scripted "clean Mac" install run for a packaged
//! `.dmg`. The real run needs a Mac; these tests pin what any Unix host with POSIX `sh` can check:
//! the script parses, its `--dry-run` plan holds every step of the install proof in order, the
//! sanitized environment holds no developer tools, and bad usage ends with the documented lowercase
//! codes. Every test here executes the POSIX shell script through `sh`, so the file is `cfg(unix)`.

#![cfg(unix)]

use std::path::PathBuf;
use std::process::{Command, Output};

fn script() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../scripts/macos-clean-install.sh")
}

fn run(args: &[&str]) -> Output {
    Command::new("sh")
        .arg(script())
        .args(args)
        .output()
        .expect("sh runs the script")
}

fn text(out: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

#[test]
fn the_script_parses() {
    let status = Command::new("sh")
        .arg("-n")
        .arg(script())
        .status()
        .expect("sh -n runs");
    assert!(status.success(), "sh -n rejected scripts/macos-clean-install.sh");
}

#[test]
fn the_dry_run_plan_holds_every_install_step_in_order() {
    let out = run(&["--dry-run", "/nonexistent/Game-macos.dmg"]);
    let plan = text(&out);
    assert!(out.status.success(), "dry run failed: {plan}");
    let steps = [
        "mktemp -d",                          // fresh HOME and work folder
        "HOME=",                              // the clean home
        "PATH=/usr/bin:/bin:/usr/sbin:/sbin", // no cargo, no Homebrew
        "DEVELOPER_DIR=",                     // no Xcode tools
        "xattr -w com.apple.quarantine",      // the .dmg as a browser saves it
        "hdiutil attach",                     // mounted
        "ditto",                              // the .app copied to a temp Applications folder
        "otool -L",                           // no dylib outside the system
        "codesign --verify",                  // the ad-hoc signature holds
        "spctl --assess --type execute",      // the Gatekeeper verdict
        "agent.hello",                        // the app answers the agent protocol
        "play.wait_until",                    // first frame
        "play.expect",                        // first frame assertion
        "seeing.screenshot",                  // first frame picture
        "hdiutil detach",                     // unmounted
    ];
    let mut at = 0;
    for step in steps {
        match plan[at..].find(step) {
            Some(i) => at += i + step.len(),
            None => panic!("plan has no `{step}` after byte {at}:\n{plan}"),
        }
    }
}

#[test]
fn the_clean_environment_names_no_developer_tool_path() {
    let plan = text(&run(&["--dry-run", "/nonexistent/Game-macos.dmg"]));
    let mut values = 0;
    for line in plan.lines() {
        // The value of every `PATH=<value>` word: the plan text around it may name the tools it checks for.
        for word in line.split_whitespace().filter_map(|w| w.strip_prefix("PATH=")) {
            values += 1;
            assert_eq!(
                word, "/usr/bin:/bin:/usr/sbin:/sbin",
                "unexpected PATH in: {line}"
            );
        }
    }
    assert!(
        values >= 2,
        "the plan sets PATH in the tool check and the launch:\n{plan}"
    );
}

#[test]
fn launch_modes_are_validated_and_open_modes_are_planned() {
    let bad = run(&["--dry-run", "--launch", "teleport", "/x/G.dmg"]);
    assert_eq!(bad.status.code(), Some(2));
    assert!(text(&bad).contains("clean_install_usage"), "{}", text(&bad));
    let open = text(&run(&["--dry-run", "--launch", "open-cleared", "/x/G.dmg"]));
    assert!(open.contains("xattr -dr com.apple.quarantine"), "{open}");
    assert!(open.contains("open -n"), "{open}");
}

#[test]
fn usage_errors_use_lowercase_codes() {
    let none = run(&[]);
    assert_eq!(none.status.code(), Some(2));
    assert!(text(&none).contains("clean_install_usage"), "{}", text(&none));
    // Not a dry run, not a Mac: the stable refusal comes before any file is touched. On a Mac a missing
    // image is the refusal.
    let real = run(&["/nonexistent/Game-macos.dmg"]);
    assert_ne!(real.status.code(), Some(0));
    let t = text(&real);
    assert!(
        t.contains("clean_install_needs_macos") || t.contains("clean_install_dmg_missing"),
        "{t}"
    );
}

#[test]
fn the_default_launch_records_the_gatekeeper_wait_then_clears_the_quarantine() {
    let plan = text(&run(&["--dry-run", "--gk-wait", "7", "/x/G.dmg"]));
    let wait = plan
        .find("wait 7s for endpoint.json")
        .expect("the quarantined start waits --gk-wait seconds");
    let prompt = plan
        .find("Prompt shown")
        .expect("the plan looks for the syspolicyd prompt");
    let clear = plan
        .find("xattr -dr com.apple.quarantine")
        .expect("the plan clears the quarantine");
    assert!(
        wait < prompt && prompt < clear,
        "order: wait, prompt check, clear:\n{plan}"
    );
    let bad = run(&["--dry-run", "--gk-wait", "soon", "/x/G.dmg"]);
    assert_eq!(bad.status.code(), Some(2));
    assert!(text(&bad).contains("clean_install_usage"));
}
