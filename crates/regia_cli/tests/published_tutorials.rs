// SPDX-License-Identifier: MPL-2.0
//! `regia walkthrough MANIFEST` end to end (`book/agents/walkthrough.md`): the `regia` binary, in the
//! layout of an installed release, runs published pages against the editor beside it.
//!
//! The editor is a stand-in: a script that starts this test binary again, which then serves the agent
//! protocol ([`fake_editor`]) with a few controls and values a page can name. It can also end or stop
//! answering in the middle of a call, which a real editor does not do on request.
#![cfg(unix)]

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use regia_agent::endpoint;
use regia_agent::protocol::{Endpoint, NOT_FOUND, PROTOCOL_VERSION, Response, RpcError};
use regia_agent::server;
use regia_test_utils::process::write_executable_script;
use regia_test_utils::unique_temp_dir;
use serde_json::{Value, json};

/// Makes this binary a stand-in editor. Not a `REGIA_` name: those do not reach the editor.
const FAKE_EDITOR: &str = "PUBLISHED_TUTORIALS_FAKE_EDITOR";
/// The one control the stand-in editor has.
const CONTROL: &str = "toolbar.play";

/// The stand-in editor's answer: a value, an error, or none ever.
fn answer(method: &str, params: &Value) -> Option<Result<Value, RpcError>> {
    let methods = [
        ("desk.press", true),
        ("desk.read", false),
        ("desk.crash", true),
        ("desk.hang", true),
    ];
    Some(Ok(match method {
        "agent.schema" => json!({ "methods": methods
            .map(|(name, mutating)| json!({ "name": name, "mutating": mutating })) }),
        "agent.shutdown" => json!({}),
        "desk.press" if params["control"] == CONTROL => json!({ "pressed": true }),
        "desk.press" => {
            let message = format!("no control {}", params["control"]);
            return Some(Err(RpcError::new(NOT_FOUND, "unknown_control", message, "")));
        }
        "desk.read" => json!({ "title": "Play", "count": 3, "ready": false }),
        "desk.crash" => std::process::exit(7),
        "desk.hang" => return None,
        other => {
            let message = format!("no method {other}");
            return Some(Err(RpcError::new(NOT_FOUND, "F0008", message, "")));
        }
    }))
}

/// Not a test of its own: with [`FAKE_EDITOR`] set this process is the stand-in editor of a test
/// below, on the project in its current folder, until it is shut down.
#[test]
fn fake_editor() {
    if std::env::var_os(FAKE_EDITOR).is_none() {
        return;
    }
    let folder = std::env::current_dir().expect("a folder").join(".regia/agent");
    let token = endpoint::new_token();
    let server = server::start(token.clone()).expect("a server");
    let own = Endpoint {
        url: format!("ws://{}", server.addr),
        pid: std::process::id(),
        protocol: PROTOCOL_VERSION.into(),
        token_file: folder.join("token").to_string_lossy().into_owned(),
        app: "stand-in".into(),
    };
    endpoint::write(&folder, &own, &token).expect("the endpoint");
    // The test harness has begun a line of its own.
    let ready = json!({ "event": "ready", "endpoint": folder.join("endpoint.json") });
    println!("\n{ready}");
    // Unanswered calls: dropping one would answer it with an error.
    let mut held = Vec::new();
    while let Ok(call) = server.inbox.recv() {
        let id = call.request.id.clone().unwrap_or_default();
        let ends = call.request.method == "agent.shutdown";
        match answer(&call.request.method, &call.request.params) {
            Some(Ok(value)) => {
                let _ = call.reply.send(Response::ok(id, value));
            }
            Some(Err(error)) => {
                let _ = call.reply.send(Response::err(id, error));
            }
            None => held.push(call),
        }
        if ends {
            break;
        }
    }
}

/// A published page: a step that makes a project, then `steps` as (id, further tags, commands).
fn page(title: &str, steps: &[(&str, &str, &str)]) -> String {
    let mut text = format!(
        "# {title}\n\n## Start\n\nMake a project.\n\n```sh,tutorial=make\nregia new \"Desk\" --template \
         blank\ncd desk\n```\n"
    );
    for (id, tags, body) in steps {
        text += &format!("\n## Step {id}\n\nDo {id}.\n\n```sh,tutorial={id}{tags}\n{body}\n```\n");
    }
    text
}

/// Presses the control named `control`.
fn press(control: &str) -> String {
    format!("regia agent call desk.press '{{\"control\":\"{control}\"}}'")
}

/// Writes the pages and a manifest of them into `folder`, and answers the manifest's path.
fn publish(folder: &Path, pages: &[(&str, String)]) -> PathBuf {
    std::fs::create_dir_all(folder).expect("the published folder");
    let tutorials: Vec<Value> = pages
        .iter()
        .map(|(id, text)| {
            let file = format!("{id}.md");
            std::fs::write(folder.join(&file), text).expect("a page");
            json!({ "id": id, "page": file, "release": { "version": "0.1.0", "commit": null } })
        })
        .collect();
    let manifest = json!({ "schema": 1, "kind": "regia_published_tutorials", "tutorials": tutorials });
    let path = folder.join("tutorials.json");
    std::fs::write(&path, manifest.to_string()).expect("the manifest");
    path
}

/// An installed release in `folder`: the `regia` binary, and the stand-in editor beside it.
fn install(folder: &Path) {
    std::fs::create_dir_all(folder).expect("the release folder");
    let regia = folder.join("regia");
    if std::fs::hard_link(env!("CARGO_BIN_EXE_regia"), &regia).is_err() {
        // `cp` and not a copy by this process: a program cannot start while a process has it open
        // for writing, and a child another test starts meanwhile inherits the open file.
        let copied = Command::new("cp")
            .arg(env!("CARGO_BIN_EXE_regia"))
            .arg(&regia)
            .status();
        assert!(copied.is_ok_and(|status| status.success()), "copying regia");
    }
    let this = std::env::current_exe().expect("this test binary");
    let script = format!(
        "#!/bin/sh\ncase \" $* \" in\n*' --version '*) echo 'regia-editor {}'; exit 0 ;;\nesac\n\
         export {FAKE_EDITOR}=1\nexec '{}' --exact fake_editor --nocapture\n",
        env!("CARGO_PKG_VERSION"),
        this.display()
    );
    write_executable_script(&folder.join("regia-editor"), &script).expect("the editor");
}

/// A folder of a test, removed at its end.
struct Place(PathBuf);

impl Place {
    /// Beside the build, where the release is a link to the built program.
    fn new(tag: &str) -> Self {
        let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        Self::at(dir)
    }

    fn at(dir: PathBuf) -> Self {
        install(&dir.join("release"));
        std::fs::create_dir_all(dir.join("here")).expect("the current folder");
        Self(dir)
    }

    /// Runs the release's `regia walkthrough` with `args` in the folder `here`, as somebody who has no
    /// source tree does.
    fn walkthrough(&self, manifest: &Path, args: &[&str]) -> Output {
        let mut command = Command::new(self.0.join("release/regia"));
        for (name, _) in std::env::vars_os() {
            if name.to_string_lossy().starts_with("CARGO") {
                command.env_remove(name);
            }
        }
        command
            .arg("walkthrough")
            .arg(manifest)
            .args(["--no-gpu", "--work"])
            .arg(self.0.join("work"))
            .args(args)
            .current_dir(self.0.join("here"))
            .output()
            .expect("regia starts")
    }

    fn report(&self) -> Value {
        let path = self.0.join("here/tutorial-rerun/report.json");
        let text = std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
        serde_json::from_str(&text).expect("JSON")
    }
}

impl Drop for Place {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// The exit code, after the output is shown for a failing test.
fn code(output: &Output) -> Option<i32> {
    eprintln!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    output.status.code()
}

/// Ids of the steps of `tutorial`, each with its status.
fn steps(tutorial: &Value) -> Vec<(&str, &str)> {
    let steps = tutorial["steps"].as_array().expect("steps");
    steps
        .iter()
        .map(|s| {
            (
                s["id"].as_str().expect("an id"),
                s["status"].as_str().expect("a status"),
            )
        })
        .collect()
}

#[test]
fn manifest_runs_the_published_page() {
    let place = Place::new("published-page");
    // The book beside the caller has the page of the next release: another control, another step.
    let book = place.0.join("here/book/tutorials");
    std::fs::create_dir_all(&book).expect("the book");
    std::fs::write(
        book.join("desk.md"),
        page("Desk, new", &[("start", "", &press("menu.start"))]),
    )
    .expect("the page");
    let manifest = publish(
        &place.0.join("here/published"),
        &[("desk", page("Desk", &[("press-play", "", &press(CONTROL))]))],
    );
    assert_eq!(code(&place.walkthrough(&manifest, &[])), Some(0));
    let report = place.report();
    assert_eq!(report["kind"], "regia_tutorials");
    assert_eq!(report["ok"], true);
    assert_eq!(report["release"]["version"], env!("CARGO_PKG_VERSION"));
    let tutorial = &report["tutorials"][0];
    assert_eq!(tutorial["title"], "Desk");
    assert_eq!(tutorial["page"], "desk.md");
    assert_eq!(tutorial["published"]["version"], "0.1.0");
    assert_eq!(steps(tutorial), [("make", "pass"), ("press-play", "pass")]);
}

#[test]
fn outdated_step_is_named_with_its_reason() {
    let read = |check: &str| format!("regia agent call desk.read '{{}}' {check}");
    let cases = [
        (
            "control",
            press("toolbar.start"),
            "unknown_control",
            "control_gone",
        ),
        (
            "method",
            "regia agent call desk.fold '{}'".to_owned(),
            "F0008",
            "control_gone",
        ),
        (
            "text",
            read("# expect /title == \"Start\""),
            "expect_failed",
            "text_changed",
        ),
        (
            "value",
            read("# expect /count == 4"),
            "expect_failed",
            "value_differs",
        ),
    ];
    let pages: Vec<(&str, String)> = cases
        .iter()
        .map(|(id, body, ..)| {
            let steps = [
                ("fine", "", press(CONTROL)),
                ("outdated", "", body.clone()),
                ("after", "", press(CONTROL)),
            ];
            let steps = steps
                .each_ref()
                .map(|(id, tags, body)| (*id, *tags, body.as_str()));
            (*id, page(id, &steps))
        })
        .collect();
    let place = Place::new("published-outdated");
    let manifest = publish(&place.0.join("published"), &pages);
    assert_eq!(code(&place.walkthrough(&manifest, &[])), Some(1));
    let report = place.report();
    assert_eq!(report["ok"], false);
    for (index, (id, _, error, cause)) in cases.iter().enumerate() {
        let tutorial = &report["tutorials"][index];
        assert_eq!(tutorial["id"], *id);
        assert_eq!(tutorial["status"], "fail");
        assert_eq!(
            steps(tutorial),
            [
                ("make", "pass"),
                ("fine", "pass"),
                ("outdated", "fail"),
                ("after", "skipped")
            ]
        );
        let step = &tutorial["steps"][2];
        assert_eq!(
            (&step["error"]["code"], &step["cause"]),
            (&json!(error), &json!(cause)),
            "{id}"
        );
        // The line of the page as it was published.
        let line = step["error"]["line"].as_u64().expect("a line");
        let text = pages[index]
            .1
            .lines()
            .nth(usize::try_from(line).expect("small") - 1);
        assert!(
            text.is_some_and(|l| l.starts_with("regia agent call desk.")),
            "{id}: line {line}"
        );
        assert!(
            tutorial["steps"][1].get("cause").is_none(),
            "a passed step has no cause"
        );
    }
}

#[test]
fn rerun_continues_after_crash_and_hang() {
    let place = Place::new("published-crash");
    let limited = "regia agent call desk.read '{}' # until /ready == true";
    let manifest = publish(
        &place.0.join("published"),
        &[
            (
                "crash",
                page("Crash", &[("crash", "", "regia agent call desk.crash")]),
            ),
            (
                "hang",
                page("Hang", &[("hang", ",limit=1s", "regia agent call desk.hang")]),
            ),
            ("never", page("Never", &[("wait", ",limit=1s", limited)])),
            // A page that this release's reader refuses.
            (
                "refused",
                page("Refused", &[("odd", ",sideways", "regia agent call desk.read")]),
            ),
            ("fine", page("Fine", &[("press-play", "", &press(CONTROL))])),
        ],
    );
    assert_eq!(code(&place.walkthrough(&manifest, &[])), Some(1));
    let report = place.report();
    let tutorials = report["tutorials"].as_array().expect("tutorials");
    let found: Vec<(&str, &str, Option<&str>)> = tutorials
        .iter()
        .map(|t| {
            let id = t["id"].as_str().expect("an id");
            let cause = t["steps"]
                .as_array()
                .into_iter()
                .flatten()
                .find_map(|s| s["cause"].as_str());
            (id, t["status"].as_str().expect("a status"), cause)
        })
        .collect();
    assert_eq!(
        found,
        [
            ("crash", "fail", Some("crashed")),
            ("hang", "fail", Some("timeout")),
            ("never", "fail", Some("timeout")),
            ("refused", "fail", None),
            ("fine", "pass", None),
        ]
    );
    assert_eq!(tutorials[1]["steps"][1]["error"]["code"], "step_timeout");
    assert_eq!(tutorials[3]["error"]["code"], "page_refused");
    assert_eq!(report["summary"]["tutorials_failed"], 4);
}

#[test]
fn rerun_works_without_the_repo() {
    // The system's temporary folder: a build folder lies in the source tree, which must not be found.
    let place = Place::at(unique_temp_dir("published-no-repo"));
    let manifest = publish(
        &place.0.join("published"),
        &[("desk", page("Desk", &[("press-play", "", &press(CONTROL))]))],
    );
    assert_eq!(code(&place.walkthrough(&manifest, &[])), Some(0));
    let report = place.report();
    let folder = report["release"]["folder"].as_str().expect("a folder");
    let own = place.0.join("release");
    let same = |path: &Path| std::fs::canonicalize(path).expect("a folder");
    assert_eq!(
        same(Path::new(folder)),
        same(&own),
        "the release `regia` is part of"
    );
    let left: Vec<_> = std::fs::read_dir(place.0.join("here"))
        .expect("a folder")
        .flatten()
        .collect();
    assert_eq!(left.len(), 1, "only the report folder is new: {left:?}");
    assert_eq!(
        std::fs::read_dir(place.0.join("work"))
            .expect("the work folder")
            .count(),
        0
    );
}

#[test]
fn a_wrong_call_has_its_own_exit_code() {
    let place = Place::new("published-misuse");
    let manifest = publish(&place.0.join("published"), &[("desk", page("Desk", &[]))]);
    let missing = place.0.join("published/none.json");
    assert_eq!(code(&place.walkthrough(&missing, &[])), Some(2));
    assert_eq!(
        code(&place.walkthrough(&manifest, &["--tutorial", "other"])),
        Some(2)
    );
    assert_eq!(
        code(&place.walkthrough(&manifest, &["--release", "published"])),
        Some(2)
    );
    assert!(!place.0.join("here/tutorial-rerun/report.json").exists());
    let listed = place.walkthrough(&manifest, &["--list"]);
    assert!(String::from_utf8_lossy(&listed.stdout).contains("make"));
    assert_eq!(code(&listed), Some(0));
}
