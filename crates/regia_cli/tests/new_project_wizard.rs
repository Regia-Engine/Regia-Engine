// SPDX-License-Identifier: MPL-2.0
//! Spec 143 §§ 3.1, 3.2 and 3.6: the create path's six choices through `regia_cli::new_project` and
//! the `regia new` binary, on a terminal and without one.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use regia_cli::new_project::{NewProjectError, NewProjectRequest, create_with_engine};
use regia_templates::{AgentSeat, CreationError, GameplayChoice, StarterChoice};

/// This checkout: the engine every project here path-depends on.
fn engine_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn manifest(root: &Path) -> toml::Value {
    let text = std::fs::read_to_string(root.join("Regia.toml")).expect("Regia.toml");
    toml::from_str(&text).unwrap_or_else(|e| panic!("Regia.toml parses: {e}\n{text}"))
}

/// Spec 143 § 3.1: the seat, the platforms, the gameplay and the starter pack land in `Regia.toml`,
/// and the manifest still parses for `regia package`.
#[test]
fn new_project_seat_platforms_written() {
    let parent = regia_test_utils::unique_temp_dir("gswiz-written");
    let engine = engine_root();
    let request: regia_templates::NewProjectRequest = NewProjectRequest {
        name: "Seat Game".into(),
        template: "first_person".into(),
        parent: parent.clone(),
        gameplay: Some(GameplayChoice::Rust),
        starter: Some(StarterChoice::On),
        platforms: vec!["android".into(), "linux".into()],
        seat: AgentSeat::Drive,
    };
    let created = create_with_engine(&request, &engine.to_string_lossy()).expect("create");
    let value = manifest(&created.root);
    assert_eq!(value["agent"]["seat"].as_str(), Some("drive"));
    assert_eq!(value["project"]["gameplay"].as_str(), Some("rust"));
    assert_eq!(value["starter"]["pack"].as_str(), Some("core"));
    assert_eq!(value["platforms"]["linux"]["enabled"].as_bool(), Some(true));
    assert_eq!(value["platforms"]["android"]["enabled"].as_bool(), Some(true));
    assert_eq!(value["platforms"]["windows"]["enabled"].as_bool(), Some(false));
    assert_eq!(value["platforms"]["ios"]["enabled"].as_bool(), Some(false));
    assert_eq!(created.options.seat, AgentSeat::Drive);
    assert_eq!(created.options.platforms, ["linux", "android"]);
    assert!(created.warnings.is_empty(), "{:?}", created.warnings);

    // The defaults: the host OS, the template's starter pack, the assist seat.
    let created = create_with_engine(
        &NewProjectRequest::new("Plain Game", "blank", &parent),
        &engine.to_string_lossy(),
    )
    .expect("create");
    let value = manifest(&created.root);
    assert_eq!(value["agent"]["seat"].as_str(), Some("assist"));
    let host = regia_templates::creation::host_platform();
    assert_eq!(value["platforms"][host]["enabled"].as_bool(), Some(true));
    assert!(value.get("starter").is_none(), "blank has no starter pack");
    let _ = std::fs::remove_dir_all(&parent);
}

/// Spec 61 § 6 / spec 143 § 3.5: `create_with_progress` reports every file in order, and a
/// refusal reports none. `create` is that call with an empty callback.
#[test]
fn create_with_progress_reports_each_file_in_order() {
    let parent = regia_test_utils::unique_temp_dir("gswiz-progress");
    let engine = engine_root();
    let engine = engine.to_string_lossy();
    let mut seen = Vec::new();
    let created = regia_cli::new_project::create_with_engine_progress(
        &NewProjectRequest::new("Progress Game", "blank", &parent),
        &engine,
        &mut |step| {
            assert_eq!(step.done, seen.len() + 1, "{step:?}");
            assert!(step.total >= step.done);
            assert!(!step.path.is_empty());
            seen.push((step.done, step.total, step.path));
        },
    )
    .expect("create");
    assert!(seen.len() > 1, "{seen:?}");
    let total = seen[0].1;
    assert!(seen.iter().all(|(_, n, _)| *n == total));
    assert_eq!(seen.last().map(|(done, _, _)| *done), Some(total));
    assert!(seen.iter().any(|(_, _, path)| path == "Regia.toml"));
    assert!(created.root.join("Regia.toml").is_file());
    let mut refused = 0u32;
    let err = regia_cli::new_project::create_with_engine_progress(
        &NewProjectRequest {
            gameplay: Some(GameplayChoice::Visual),
            ..NewProjectRequest::new("Other Game", "blank", &parent)
        },
        &engine,
        &mut |_| refused += 1,
    );
    assert_eq!(err.expect_err("visual").reason(), "gameplay_unavailable");
    assert_eq!(refused, 0);
    let _ = std::fs::remove_dir_all(&parent);
}

/// Spec 143 § 3.7: each refused choice carries its error code, and nothing is written.
#[test]
fn new_project_error_codes() {
    let parent = regia_test_utils::unique_temp_dir("gswiz-codes");
    let engine = engine_root();
    let engine = engine.to_string_lossy();
    let refused = |request: NewProjectRequest| -> NewProjectError {
        create_with_engine(&request, &engine).expect_err("refused")
    };
    let base = || NewProjectRequest::new("Code Game", "blank", &parent);
    assert_eq!(
        refused(NewProjectRequest {
            template: "kart".into(),
            ..base()
        })
        .reason(),
        "template_not_found"
    );
    assert_eq!(
        refused(NewProjectRequest {
            name: "!!!".into(),
            ..base()
        })
        .reason(),
        "name_invalid"
    );
    let gameplay = refused(NewProjectRequest {
        gameplay: Some(GameplayChoice::Visual),
        ..base()
    });
    assert_eq!(gameplay.reason(), "gameplay_unavailable");
    assert!(matches!(
        gameplay,
        NewProjectError::Option(CreationError::GameplayUnavailable { .. })
    ));
    assert_eq!(
        refused(NewProjectRequest {
            platforms: vec!["amiga".into()],
            ..base()
        })
        .reason(),
        "platform_unknown"
    );
    assert_eq!(
        refused(NewProjectRequest {
            template: "quick".into(),
            platforms: vec!["android".into()],
            ..base()
        })
        .reason(),
        "platform_unknown"
    );
    assert_eq!(
        refused(NewProjectRequest {
            starter: Some(StarterChoice::Pack("no_such_pack".into())),
            ..base()
        })
        .reason(),
        "starter_pack_missing"
    );
    assert_eq!(
        regia_templates::AgentSeat::parse("pilot").map_err(|e| e.code()),
        Err("seat_invalid")
    );
    assert!(
        std::fs::read_dir(&parent).map_or(true, |mut dir| dir.next().is_none()),
        "a refused request writes nothing"
    );
    create_with_engine(&base(), &engine).expect("create");
    assert_eq!(refused(base()).reason(), "target_exists");
    let _ = std::fs::remove_dir_all(&parent);
}

/// Spec 143 § 3.6: without a terminal `regia new` never asks; a missing name is an error, and the
/// flags are written.
#[test]
fn regia_new_without_a_terminal_never_prompts() {
    let parent = regia_test_utils::unique_temp_dir("gswiz-notty");
    let source = format!("path:{}", engine_root().canonicalize().expect("engine").display());
    let run = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_regia"))
            .arg("new")
            .args(args)
            .args(["--path", &parent.to_string_lossy(), "--engine-source", &source])
            .env("XDG_CONFIG_HOME", parent.join("config"))
            .env("APPDATA", parent.join("config"))
            .stdin(Stdio::null())
            .output()
            .expect("regia new")
    };
    let bare = run(&[]);
    assert!(!bare.status.success());
    let err = String::from_utf8_lossy(&bare.stderr);
    assert!(err.contains("a project name is required"), "{err}");
    assert!(
        !err.contains("Template ["),
        "no question without a terminal: {err}"
    );
    let flags = run(&[
        "Flag Game",
        "--template",
        "top_down",
        "--starter",
        "off",
        "--platforms",
        "linux,windows",
        "--seat",
        "off",
    ]);
    assert!(
        flags.status.success(),
        "{}",
        String::from_utf8_lossy(&flags.stderr)
    );
    let value = manifest(&parent.join("flag_game"));
    assert_eq!(value["agent"]["seat"].as_str(), Some("off"));
    assert!(value.get("starter").is_none());
    assert_eq!(value["platforms"]["windows"]["enabled"].as_bool(), Some(true));
    assert_eq!(value["platforms"]["android"]["enabled"].as_bool(), Some(false));
    let refused = run(&["Bad Seat", "--seat", "pilot"]);
    assert!(!refused.status.success());
    assert!(String::from_utf8_lossy(&refused.stderr).contains("seat_invalid"));
    assert!(!parent.join("bad_seat").exists());
    let _ = std::fs::remove_dir_all(&parent);
}

/// Spec 143 § 3.6: on a terminal, `regia new` with no name asks the six questions in order and
/// Enter takes each default. Runs on Linux through `script` (a pseudo-terminal).
#[cfg(target_os = "linux")]
#[test]
fn regia_new_prompts_on_tty() {
    use std::io::Write as _;
    let parent = regia_test_utils::unique_temp_dir("gswiz-tty");
    let source = format!("path:{}", engine_root().canonicalize().expect("engine").display());
    let line = format!(
        "{} new --path {} --engine-source {source}",
        env!("CARGO_BIN_EXE_regia"),
        parent.display()
    );
    let mut child = Command::new("script")
        .args(["-qec", &line, "/dev/null"])
        .env("XDG_CONFIG_HOME", parent.join("config"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("the Linux terminal test requires util-linux `script`");
    // Template, gameplay, starter, platforms and seat take their defaults; then the name; then
    // the log-sharing question that `regia new` asks once on a terminal.
    let typed = "\n\n\n\n\nTty Game\n\n";
    child
        .stdin
        .take()
        .expect("stdin")
        .write_all(typed.as_bytes())
        .expect("type");
    let output = child.wait_with_output().expect("script");
    let shown = String::from_utf8_lossy(&output.stdout);
    assert!(output.status.success(), "{shown}");
    let order = [
        "Template [first_person]",
        "Gameplay (",
        "Starter content (on, off) [on]",
        "Target platforms",
        "Agent seat (drive, assist, off) [assist]",
        "Project name [My Game]",
    ];
    let mut at = 0;
    for question in order {
        let Some(found) = shown[at..].find(question) else {
            panic!("`{question}` not asked after byte {at}: {shown}");
        };
        at += found;
    }
    let value = manifest(&parent.join("tty_game"));
    assert_eq!(value["agent"]["seat"].as_str(), Some("assist"));
    assert_eq!(value["starter"]["pack"].as_str(), Some("core"));
    assert_eq!(value["platforms"]["linux"]["enabled"].as_bool(), Some(true));
    let _ = std::fs::remove_dir_all(&parent);
}

/// The pseudo-terminal test above needs `script`, which Windows does not ship. The six questions
/// and their defaults are `the_terminal_questions_come_in_order_with_defaults` in the `regia`
/// binary, and `regia_new_without_a_terminal_never_prompts` runs on every host.
#[cfg(not(target_os = "linux"))]
#[test]
#[ignore = "requires Linux util-linux script; prompt order and the non-tty path have portable tests"]
fn regia_new_prompts_on_tty() {}
