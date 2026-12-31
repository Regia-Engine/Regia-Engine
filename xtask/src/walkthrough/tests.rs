// SPDX-License-Identifier: MPL-2.0
//! Unit tests of the stage walkthrough.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use super::*;

#[test]
fn info_strings_mark_stages_and_templates() {
    assert_eq!(parse_info("sh"), Ok(None));
    assert_eq!(parse_info("console"), Ok(None));
    assert_eq!(parse_info("rust,ignore"), Ok(None));
    assert_eq!(
        parse_info("sh,walkthrough=install"),
        Ok(Some(("install".into(), None)))
    );
    assert_eq!(
        parse_info("sh,walkthrough=new,template=quick"),
        Ok(Some(("new".into(), Some("quick".into()))))
    );
    assert_eq!(
        parse_info("sh, walkthrough=doctor"),
        Ok(Some(("doctor".into(), None)))
    );
    assert!(
        parse_info("console,walkthrough=install").is_err(),
        "prompts cannot be run"
    );
    assert!(parse_info("sh,walkthrough=").is_err());
    assert!(parse_info("sh,walkthrough=new,colour=red").is_err());
}

const PAGE: &str = "# Page\n\n```console\n$ regia new x\n```\n\n```sh,walkthrough=new,template=blank\nregia new \"My Game\"\n```\n\n```rust\nfn main() {}\n```\n\n```sh,walkthrough=package\nregia package --platform linux\n```\n";

#[test]
fn extraction_keeps_page_order_and_fence_numbers() {
    let fences = page_fences("getting-started.md", PAGE).expect("parse");
    assert_eq!(fences.len(), 2);
    assert_eq!(fences[0].index, 2);
    assert_eq!(fences[0].stage, "new");
    assert_eq!(fences[0].template.as_deref(), Some("blank"));
    assert_eq!(fences[0].script, "regia new \"My Game\"\n");
    assert_eq!(fences[1].index, 4);
    assert_eq!(fences[1].source(), "book/getting-started.md (fence #4)");
}

#[test]
fn a_malformed_fence_names_its_page_and_number() {
    let err = page_fences("p.md", "```console,walkthrough=new\n$ x\n```\n").expect_err("console");
    assert!(err.to_string().contains("book/p.md (fence #1)"), "{err}");
}

#[test]
fn tagged_fences_replace_untagged_ones_for_their_template() {
    let mut fences = page_fences("getting-started.md", PAGE).expect("parse");
    fences.push(WalkFence {
        page: "user-guide/quick-start.md".into(),
        index: 1,
        stage: "package".into(),
        template: Some("quick".into()),
        script: "regia package --platform linux --project .\n".into(),
    });
    let generic = fences_for(&fences, "package", Some("blank"));
    assert_eq!(generic.len(), 1);
    assert!(generic[0].template.is_none());
    let quick = fences_for(&fences, "package", Some("quick"));
    assert_eq!(quick.len(), 1);
    assert_eq!(quick[0].template.as_deref(), Some("quick"));
    assert!(
        fences_for(&fences, "new", Some("quick")).is_empty(),
        "a tagged `new` is not generic"
    );
    assert_eq!(one_template_of(&fences, "new"), Some("blank"));
}

#[test]
fn substitution_replaces_only_the_placeholders() {
    let subs = substitutions("0.3.6");
    assert_eq!(
        substitute(
            "tar -xzf regia-engine-<version>.tar.gz\ncd regia-engine-<version>\n",
            &subs
        ),
        "tar -xzf regia-engine-0.3.6.tar.gz\ncd regia-engine-0.3.6\n"
    );
    assert_eq!(
        substitute("echo <name>", &subs),
        "echo <name>",
        "other angle brackets stay"
    );
}

#[test]
fn the_program_runs_strict_in_the_session_directory_and_saves_the_session() {
    let program = stage_program(
        Path::new("/w/home"),
        &["regia doctor".into(), "cd x\n".into()],
        Path::new("/w/s/env"),
        Path::new("/w/s/cwd"),
    );
    let lines: Vec<&str> = program.lines().collect();
    assert!(lines[0].starts_with("trap '__rc=$?; env -0 > "), "{program}");
    assert!(
        lines[0].contains("'\\''/w/s/env'\\''"),
        "paths are quoted inside the trap: {program}"
    );
    assert_eq!(
        lines[1],
        "set -eu; if (set -o pipefail) 2>/dev/null; then set -o pipefail; fi"
    );
    assert_eq!(lines[2], "cd -- '/w/home'");
    assert_eq!(lines[3], "set -x");
    assert_eq!(&lines[4..], ["regia doctor", "cd x"]);
}

#[test]
fn quoting_survives_single_quotes() {
    assert_eq!(shell_quote("it's"), r"'it'\''s'");
}

#[test]
fn env_dumps_drop_the_shells_own_variables() {
    let env = parse_env_dump(b"PATH=/a:/b\0_=/usr/bin/env\0SHLVL=1\0PWD=/x\0EMPTY=\0EQ=a=b\0");
    assert_eq!(env.get("PATH").map(String::as_str), Some("/a:/b"));
    assert_eq!(env.get("EMPTY").map(String::as_str), Some(""));
    assert_eq!(env.get("EQ").map(String::as_str), Some("a=b"));
    assert!(!env.contains_key("_") && !env.contains_key("SHLVL") && !env.contains_key("PWD"));
}

/// `entries` as this platform writes a `PATH`.
fn path_list(entries: &[&Path]) -> String {
    let list = std::env::join_paths(entries).expect("no separator in an entry");
    list.into_string().expect("UTF-8")
}

/// `dir` under `home`, spelled as this platform joins paths.
fn under(home: &str, dir: &str) -> String {
    Path::new(home).join(dir).to_string_lossy().into_owned()
}

#[test]
fn the_stranger_has_a_new_home_no_engine_variables_and_no_repo_on_path() {
    let path = path_list(
        &[
            "/repo/target/release",
            "/usr/bin",
            "/home/dev/.cargo/bin",
            "/tmp/walk/bin",
            "/bin",
        ]
        .map(Path::new),
    );
    let caller: BTreeMap<String, String> = [
        ("HOME", "/home/dev"),
        ("PATH", path.as_str()),
        ("REGIA_LOG", "debug"),
        ("FERRITE_GPU", "1"),
        ("REGIA_PROJECT", "/repo"),
        ("DISPLAY", ":99"),
        ("CARGO_TARGET_DIR", "/repo/target"),
        ("RUSTFLAGS", "-Dwarnings"),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_owned(), v.to_owned()))
    .collect();
    let env = stranger_env(
        &caller,
        Path::new("/tmp/walk/home"),
        &[PathBuf::from("/repo"), PathBuf::from("/tmp/walk")],
    );
    assert_eq!(env["HOME"], "/tmp/walk/home");
    assert_eq!(
        env["PATH"],
        path_list(&["/usr/bin", "/home/dev/.cargo/bin", "/bin"].map(Path::new))
    );
    assert_eq!(env["CARGO_HOME"], under("/home/dev", ".cargo"));
    assert_eq!(env["RUSTUP_HOME"], under("/home/dev", ".rustup"));
    assert_eq!(env["DISPLAY"], ":99");
    for gone in [
        "REGIA_LOG",
        "FERRITE_GPU",
        "REGIA_PROJECT",
        "CARGO_TARGET_DIR",
        "RUSTFLAGS",
    ] {
        assert!(!env.contains_key(gone), "{gone}");
    }
    assert!(
        env.keys()
            .all(|k| !k.starts_with("REGIA_") && !k.starts_with("FERRITE_"))
    );
}

#[test]
fn a_saved_session_takes_this_runs_display_and_keeps_its_own_path() {
    let mut saved: BTreeMap<String, String> = [
        ("DISPLAY", ":99"),
        ("XAUTHORITY", "/tmp/old-auth"),
        ("PATH", "/engine/target/release:/usr/bin"),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_owned(), v.to_owned()))
    .collect();
    let caller: BTreeMap<String, String> = [("DISPLAY", ":100"), ("PATH", "/usr/bin")]
        .into_iter()
        .map(|(k, v)| (k.to_owned(), v.to_owned()))
        .collect();
    refresh_pass_through(&mut saved, &caller);
    assert_eq!(saved["DISPLAY"], ":100");
    assert!(!saved.contains_key("XAUTHORITY"), "a stale auth file is dropped");
    assert_eq!(
        saved["PATH"], "/engine/target/release:/usr/bin",
        "the session's own PATH stays"
    );
}

#[test]
fn cargo_bin_is_added_when_the_path_lacks_it() {
    let caller: BTreeMap<String, String> = [("HOME", "/h"), ("PATH", "/usr/bin")]
        .into_iter()
        .map(|(k, v)| (k.to_owned(), v.to_owned()))
        .collect();
    let env = stranger_env(&caller, Path::new("/w/home"), &[]);
    let cargo_bin = Path::new("/h").join(".cargo").join("bin");
    assert_eq!(env["PATH"], path_list(&[&cargo_bin, Path::new("/usr/bin")]));
}

#[test]
fn desktop_files_name_the_binary() {
    assert_eq!(
        desktop_exec("[Desktop Entry]\nName=My Game\nExec=my_game\n").as_deref(),
        Some("my_game")
    );
    assert_eq!(
        desktop_exec("Exec=\"./bin/my_game\" %U\n").as_deref(),
        Some("my_game")
    );
    assert_eq!(desktop_exec("Name=x\n"), None);
}

#[test]
fn snapshots_report_added_removed_and_changed_files() {
    let a: BTreeMap<String, String> = [("a", "1"), ("b", "2")]
        .into_iter()
        .map(|(k, v)| (k.to_owned(), v.to_owned()))
        .collect();
    let b: BTreeMap<String, String> = [("a", "1"), ("b", "3"), ("c", "4")]
        .into_iter()
        .map(|(k, v)| (k.to_owned(), v.to_owned()))
        .collect();
    assert_eq!(snapshot_changes(&a, &b), ["b", "c"]);
    assert!(snapshot_changes(&a, &a).is_empty());
}

#[test]
fn fence_problems_catch_unknown_stages_harness_stages_and_missing_templates() {
    let fence = |stage: &str, template: Option<&str>| WalkFence {
        page: "p.md".into(),
        index: 1,
        stage: stage.into(),
        template: template.map(str::to_owned),
        script: "true\n".into(),
    };
    let fences = vec![
        fence("bogus", None),
        fence("run-package", None),
        fence("install", Some("blank")),
        fence("new", Some("nope")),
    ];
    let problems = fence_problems(&fences, &["blank"]);
    let text = problems.join("\n");
    assert!(text.contains("unknown stage `bogus`"), "{text}");
    assert!(text.contains("`run-package` is run by the harness"), "{text}");
    assert!(text.contains("`install` runs once"), "{text}");
    assert!(text.contains("unknown template `nope`"), "{text}");
    assert!(text.contains("template=blank"), "{text}");
    assert!(text.contains("no fence for stage `doctor`"), "{text}");
}

/// The book itself: every template is created by some page, every book stage has a fence, and
/// every fence parses. This is what keeps the walkthrough and the pages in step.
#[test]
fn the_book_has_a_fence_for_every_stage_and_template() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    let fences = book_fences(&root.join("book")).expect("book fences");
    let problems = fence_problems(&fences, regia_templates::TEMPLATE_IDS);
    assert!(problems.is_empty(), "{}", problems.join("\n"));
    assert_eq!(one_template_of(&fences, "android"), Some("blank"));
}

#[test]
fn stages_are_unique_and_known_by_name() {
    let names: BTreeSet<&str> = STAGES.iter().map(|s| s.name).collect();
    assert_eq!(names.len(), STAGES.len());
    assert!(stage("package").is_some_and(|s| s.scope == Scope::Template));
    assert!(stage("engine-package").is_some_and(|s| s.harness));
    assert!(stage("nope").is_none());
}

#[test]
fn findings_and_report_name_the_rehearsal() {
    assert!(NOTE.contains("not the outside-tester proof"));
    assert!(!FINDINGS.is_empty());
    for f in FINDINGS {
        assert!(
            PAGES.contains(&f.page),
            "finding page {} is one of the walked pages",
            f.page
        );
    }
    assert!(OWNER_QUESTIONS[0].contains("Q15"));
}

#[test]
fn release_binaries_stand_in_where_the_book_says_regia_package_cannot() {
    assert_eq!(
        release_binary_name("quick", "paddle_ball").as_deref(),
        Some("paddle_ball")
    );
    assert_eq!(
        release_binary_name("net_game", "tag_yard").as_deref(),
        Some("tag_yard_client")
    );
    for template in ["blank", "first_person", "third_person", "top_down"] {
        assert_eq!(release_binary_name(template, "my_game"), None, "{template}");
    }
    // The real book builds the net-game client in its own package fence, so the generic
    // `regia package` line is not used for that template.
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    let fences = book_fences(&root.join("book")).expect("book fences");
    let net = fences_for(&fences, "package", Some("net_game"));
    assert_eq!(net.len(), 1);
    assert!(net[0].script.contains("cargo build --release -p tag_yard_client"));
}
