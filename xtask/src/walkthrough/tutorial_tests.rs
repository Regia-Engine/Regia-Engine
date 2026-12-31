// SPDX-License-Identifier: MPL-2.0
//! Tests of the tutorial runner: the page's steps, a failure, the report and the clean folders. No
//! editor is needed: the steps run against [`Fake`], and whole runs against stand-in programs.

use std::collections::BTreeMap;
use std::path::Path;
use std::time::Duration;

use regia_agent::tutorial::page::{TutorialPage, tutorial_page};
use serde_json::{Value, json};

use super::release::{ReleaseId, Stamp, identify};
use super::steps::{Driver, Limits, Status, StepError, StepReport, run_page};
use super::tutorial::{TutorialReport, TutorialResult, load_tutorials, tutorial_status};
use super::*;

/// Five steps: a project, two calls, a wait and an undo.
const PAGE: &str = r#"# Tutorial: a small page

Intro.

## Step 1: a project

Make a project.

```sh,tutorial=project
regia new "Demo"
cd demo
```

## Step 2: a crate

Place a **crate**.

```sh,tutorial=crate
CRATE=$(regia agent call editor.spawn '{"name":"Crate"}' | jq .entity)
regia agent call editor.get '{"entity":'"$CRATE"'}'  # expect /name == "Crate"
```

## Step 3: the size

Read its size.

```sh,tutorial=size
regia agent call editor.size '{}'  # expect /size == 2
```

## Step 4: wait

Wait for the level.

```sh,tutorial=wait
regia agent call editor.play_state  # until /mode == "playing"
regia agent call play.wait_until '{"conditions":[]}'
```

## Step 5: undo

Take it back.

```sh,tutorial=undo
regia agent call editor.undo
```
"#;

/// A stand-in editor: it records what it is asked and answers from a table.
#[derive(Default)]
struct Fake {
    asked: Vec<String>,
    answers: BTreeMap<&'static str, Value>,
    /// Answers `play_state` with `loading` this many times first.
    loading: usize,
    running: bool,
}

impl Fake {
    fn new() -> Self {
        let answers = [
            ("editor.spawn", json!({"entity": 7})),
            ("editor.get", json!({"name": "Crate"})),
            ("editor.size", json!({"size": 2})),
            ("play.wait_until", json!({"satisfied": true})),
            ("editor.undo", json!({})),
        ];
        Self {
            answers: answers.into_iter().collect(),
            loading: 3,
            ..Self::default()
        }
    }
}

impl Driver for Fake {
    fn cli(&mut self, args: &[String]) -> Result<(), StepError> {
        self.asked.push(format!("regia {}", args.join(" ")));
        Ok(())
    }

    fn cd(&mut self, dir: &str) -> Result<(), StepError> {
        self.asked.push(format!("cd {dir}"));
        Ok(())
    }

    fn call(&mut self, method: &str, params: Value, _caption: &str) -> Result<Value, StepError> {
        self.running = true;
        self.asked.push(format!("{method} {params}"));
        if method == "editor.play_state" {
            let mode = if self.loading == 0 { "playing" } else { "loading" };
            self.loading = self.loading.saturating_sub(1);
            return Ok(json!({ "mode": mode }));
        }
        self.answers
            .get(method)
            .cloned()
            .ok_or_else(|| StepError::new("unknown_method", method))
    }

    fn mutating(&mut self, method: &str) -> Result<Option<bool>, StepError> {
        Ok(Some(matches!(method, "editor.spawn" | "editor.undo")))
    }

    fn screenshot(&mut self) -> Result<Option<Vec<u8>>, StepError> {
        Ok(Some(b"view".to_vec()))
    }

    fn running(&self) -> bool {
        self.running
    }

    fn folder(&self) -> &Path {
        Path::new("projects")
    }

    fn mark_log(&mut self) {}

    fn log_since_mark(&self) -> Vec<String> {
        vec!["a log line".to_owned()]
    }
}

/// Few repeats and no pause: a value that never comes is found at once.
const QUICK: Limits = Limits {
    until_calls: 10,
    until_eager: 10,
    until_pause: Duration::ZERO,
    until_bound: Duration::from_secs(60),
};

fn page(text: &str) -> TutorialPage {
    tutorial_page(text).expect("parses").expect("has steps")
}

fn result_of(steps: Vec<StepReport>) -> TutorialResult {
    TutorialResult {
        id: "demo".into(),
        page: "book/tutorials/demo.md".into(),
        title: "Demo".into(),
        status: tutorial_status(&steps, None),
        seconds: 0.0,
        adapter: None,
        log: "demo.log".into(),
        steps,
        error: None,
        recording: None,
        published: None,
        not_compared: None,
    }
}

/// The report of a run whose only tutorial had these steps.
fn report_of(steps: Vec<StepReport>) -> TutorialReport {
    let mut report = TutorialReport::new(ReleaseId {
        folder: "release".into(),
        version: "9.8.7".into(),
        commit: None,
        stamp_source: "none".into(),
        editor: "regia-editor".into(),
        regia: "regia".into(),
    });
    report.add(result_of(steps));
    report.finish();
    report
}

fn statuses(steps: &[StepReport]) -> Vec<(&str, Status)> {
    steps.iter().map(|s| (s.id.as_str(), s.status)).collect()
}

#[test]
fn tutorial_page_parses_to_steps() {
    let page = page(PAGE);
    assert_eq!(page.title, "Tutorial: a small page");
    let ids: Vec<&str> = page.steps.iter().map(|s| s.id.as_str()).collect();
    assert_eq!(ids, ["project", "crate", "size", "wait", "undo"]);
    assert_eq!(page.steps[1].title, "Step 2: a crate");
    assert_eq!(page.steps[1].text, "Place a crate.");

    let mut fake = Fake::new();
    let steps = run_page(&page, &mut fake, &QUICK, None);
    assert!(steps.iter().all(|s| s.status == Status::Pass), "{steps:#?}");
    assert_eq!(
        fake.asked,
        [
            "regia new Demo",
            "cd demo",
            r#"editor.spawn {"name":"Crate"}"#,
            r#"editor.get {"entity":7}"#,
            "editor.size {}",
            "editor.play_state {}",
            "editor.play_state {}",
            "editor.play_state {}",
            "editor.play_state {}",
            r#"play.wait_until {"conditions":[]}"#,
            "editor.undo {}",
        ]
    );
    let checks: Vec<(&str, &str)> = steps
        .iter()
        .flat_map(|s| s.checks.iter().map(|c| (s.id.as_str(), c.kind)))
        .collect();
    assert_eq!(
        checks,
        [
            ("crate", "expect"),
            ("size", "expect"),
            ("wait", "until"),
            ("wait", "satisfied"),
        ]
    );
    let report = report_of(steps);
    assert!(report.ok);
    assert_eq!(report.exit_code(), 0);
}

#[test]
fn broken_step_fails_with_its_name() {
    let page = page(&PAGE.replace("/size == 2", "/size == 3"));
    let mut fake = Fake::new();
    let dir = regia_test_utils::unique_temp_dir("tutorial-broken");
    std::fs::create_dir_all(&dir).expect("a folder");
    let steps = run_page(&page, &mut fake, &QUICK, Some((&dir, "demo")));
    assert_eq!(
        statuses(&steps),
        [
            ("project", Status::Pass),
            ("crate", Status::Pass),
            ("size", Status::Fail),
            ("wait", Status::Skipped),
            ("undo", Status::Skipped),
        ]
    );
    let failed = &steps[2];
    let error = failed.error.as_ref().expect("an error");
    assert_eq!(error.code, "expect_failed");
    assert_eq!(error.method.as_deref(), Some("editor.size"));
    let line = PAGE
        .lines()
        .position(|l| l.contains("editor.size"))
        .map(|i| i + 1);
    assert_eq!(error.line, line);
    assert!(
        error.message.contains("should be 3, found 2"),
        "{}",
        error.message
    );
    assert_eq!(failed.log, ["a log line"]);
    assert_eq!(failed.screenshot.as_deref(), Some("demo-size.png"));
    assert_eq!(
        std::fs::read(dir.join("demo-size.png")).expect("the view"),
        b"view"
    );
    assert_eq!(steps[3].reason.as_deref(), Some("step `size` failed"));
    assert_eq!(fake.asked.last().map(String::as_str), Some("editor.size {}"));
    let report = report_of(steps);
    assert!(!report.ok);
    assert_eq!(report.exit_code(), 1);
    assert_eq!(
        (report.summary.steps_failed, report.summary.steps_skipped),
        (1, 2)
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn an_optional_step_neither_stops_nor_fails_the_tutorial() {
    let text = PAGE
        .replace("/size == 2", "/size == 3")
        .replace("tutorial=size", "tutorial=size,optional");
    let steps = run_page(&page(&text), &mut Fake::new(), &QUICK, None);
    assert_eq!(steps[2].status, Status::Fail);
    assert!(steps[2].optional);
    assert_eq!(steps[4].status, Status::Pass);
    let report = report_of(steps);
    assert!(report.ok);
    assert_eq!((report.exit_code(), report.summary.steps_failed), (0, 1));
}

#[test]
fn checks_that_never_hold_or_would_repeat_a_change_fail() {
    for (from, to, code) in [
        (
            r#"until /mode == "playing""#,
            r#"until /mode == "gone""#,
            "until_timeout",
        ),
        (
            "editor.undo\n",
            "editor.undo  # until /done == true\n",
            "mutating_until",
        ),
        ("editor.undo\n", "editor.nothing\n", "unknown_method"),
        ("jq .entity", "jq .guid", "variable_missing"),
    ] {
        let steps = run_page(&page(&PAGE.replace(from, to)), &mut Fake::new(), &QUICK, None);
        let errors: Vec<&str> = steps
            .iter()
            .filter_map(|s| s.error.as_ref())
            .map(|e| e.code.as_str())
            .collect();
        assert_eq!(errors, [code]);
    }
    let mut fake = Fake::new();
    fake.answers
        .insert("play.wait_until", json!({"satisfied": false}));
    let steps = run_page(&page(PAGE), &mut fake, &QUICK, None);
    let error = steps[3].error.as_ref().expect("the wait fails");
    assert_eq!(error.code, "wait_unsatisfied");
    // A view that is no picture fails a step that asks for one.
    let text = PAGE.replace("tutorial=undo", "tutorial=undo,screenshot");
    let steps = run_page(&page(&text), &mut Fake::new(), &QUICK, None);
    let error = steps[4].error.as_ref().expect("the view fails");
    assert_eq!(error.code, "screenshot_uniform");
}

#[test]
fn step_ids_are_stable() {
    let inserted = PAGE.replace(
        "## Step 2: a crate",
        "## Step 2: look around\n\nUndo nothing.\n\n```sh,tutorial=look\nregia agent call editor.undo\n```\n\n\
         ## Step 3: a crate",
    );
    let run = |text: &str| report_of(run_page(&page(text), &mut Fake::new(), &QUICK, None));
    let (before, after) = (run(PAGE), run(&inserted));
    let json_of = |report: &TutorialReport| serde_json::to_value(report).expect("serializes");
    let ids = |report: &Value| -> Vec<String> {
        report["tutorials"][0]["steps"]
            .as_array()
            .expect("steps")
            .iter()
            .map(|s| s["id"].as_str().expect("an id").to_owned())
            .collect()
    };
    let (before, after) = (ids(&json_of(&before)), ids(&json_of(&after)));
    assert_eq!(before.len() + 1, after.len());
    let kept: Vec<String> = after.into_iter().filter(|id| id != "look").collect();
    assert_eq!(kept, before);
}

#[test]
fn existing_stages_still_run() {
    // The stage fences of the book parse, and tutorial fences beside them are not taken for stages.
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    let fences = book_fences(&root.join("book")).expect("book fences");
    assert!(fence_problems(&fences, regia_templates::TEMPLATE_IDS).is_empty());
    assert_eq!(parse_info("sh,tutorial=crate"), Ok(None));
    // The stage report keeps its number and its fields.
    let report = Report {
        schema: REPORT_SCHEMA,
        kind: "regia_walkthrough",
        ok: true,
        note: NOTE,
        engine_version: None,
        work: String::new(),
        templates: Vec::new(),
        differences_from_clean_machine: Vec::new(),
        substitutions: Vec::new(),
        stages: vec![StageResult {
            stage: "new".into(),
            template: None,
            status: "ok".into(),
            sources: Vec::new(),
            commands: String::new(),
            seconds: 0.0,
            log: String::new(),
            detail: None,
        }],
        findings: Vec::new(),
        questions_for_owner: Vec::new(),
    };
    let value = serde_json::to_value(report).expect("serializes");
    let keys = |v: &Value| -> Vec<String> { v.as_object().expect("an object").keys().cloned().collect() };
    let mut top = keys(&value);
    top.sort();
    assert_eq!(
        top,
        [
            "differences_from_clean_machine",
            "engine_version",
            "findings",
            "kind",
            "note",
            "ok",
            "questions_for_owner",
            "schema",
            "stages",
            "substitutions",
            "templates",
            "work",
        ]
    );
    let mut stage = keys(&value["stages"][0]);
    stage.sort();
    assert_eq!(
        stage,
        [
            "commands", "detail", "log", "seconds", "sources", "stage", "status", "template"
        ]
    );
    assert_eq!(value["schema"], 1);
}

#[test]
fn the_books_tutorials_load() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    let ids: Vec<String> = load_tutorials(&root, &[])
        .expect("every tagged page is well formed")
        .into_iter()
        .map(|t| t.id)
        .collect();
    for id in ["editor-first-scene", "editor-first-material"] {
        assert!(ids.iter().any(|i| i == id), "{id} is not in {ids:?}");
    }
    let by_path =
        load_tutorials(&root, &["book/tutorials/editor-first-scene.md".to_owned()]).expect("a path");
    assert_eq!(by_path.len(), 1);
    let err = load_tutorials(&root, &["nope".to_owned()]).expect_err("unknown");
    assert!(
        err.is::<Misuse>() && err.to_string().contains("editor-first-scene"),
        "{err}"
    );
}

#[test]
fn a_malformed_page_is_named_with_its_line() {
    let root = regia_test_utils::unique_temp_dir("tutorial-malformed");
    let book = root.join("book/tutorials");
    std::fs::create_dir_all(&book).expect("folders");
    let step = |body: &str| format!("# T\n\nText.\n\n```sh,tutorial=a\n{body}\n```\n");
    for (body, needle) in [
        ("echo hi", "line 6"),
        ("regia editor --project .", "starts the editor itself"),
        ("regia agent call a.b  # expect /x == yes", "expected value yes"),
    ] {
        std::fs::write(book.join("bad.md"), step(body)).expect("a page");
        let err = load_tutorials(&root, &[]).expect_err(needle);
        assert!(err.is::<Misuse>(), "{err}");
        let text = err.to_string();
        assert!(text.starts_with("book/tutorials/bad.md: line 6"), "{text}");
        assert!(text.contains(needle), "{needle}: {text}");
    }
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn flags_of_the_other_mode_end_with_exit_code_2() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    let code = |args: Args| format!("{:?}", run(&root, &args).expect("no harness error"));
    let misuse = format!("{:?}", std::process::ExitCode::from(EXIT_MISUSE));
    let release = Some(root.join("no-such-release"));
    for args in [
        Args {
            no_gpu: true,
            ..Args::default()
        },
        Args {
            tutorials: vec!["editor-first-scene".into()],
            ..Args::default()
        },
        Args {
            release: release.clone(),
            stages: vec!["new".into()],
            ..Args::default()
        },
        Args {
            release: release.clone(),
            tutorials: vec!["nope".into()],
            ..Args::default()
        },
        Args {
            record: true,
            ..Args::default()
        },
        Args {
            release: release.clone(),
            fps: Some(30),
            ..Args::default()
        },
        Args {
            release: release.clone(),
            record: true,
            tutorials: vec!["editor-first-scene".into()],
            retake: Some("nope".into()),
            ..Args::default()
        },
        Args {
            release,
            work: Some(root.join("target/x")),
            ..Args::default()
        },
        Args {
            stages: vec!["nope".into()],
            ..Args::default()
        },
    ] {
        assert_eq!(code(args.clone()), misuse, "{args:?}");
    }
}

#[test]
fn a_clean_environment_keeps_nothing_of_the_users() {
    let caller: BTreeMap<String, String> = [
        ("Home", "/u"),
        ("USERPROFILE", "/u"),
        ("AppData", "/u/roaming"),
        ("XDG_CONFIG_HOME", "/u/.config"),
        ("DISPLAY", ":0"),
        ("REGIA_EDITOR_CONFIG_DIR", "/u/regia"),
        ("REGIA_AGENT_DIR", "/u/agent"),
        ("CARGO_MANIFEST_DIR", "/repo/xtask"),
        ("LANG", "C"),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_owned(), v.to_owned()))
    .collect();
    let env = clean_env(&caller, Path::new("/run/home"), Some(Path::new("/repo")), true);
    assert_eq!(env["LANG"], "C");
    for (key, value) in &env {
        let own = Path::new(value).starts_with("/run/home");
        let caches = matches!(key.as_str(), "CARGO_HOME" | "RUSTUP_HOME");
        assert!(own || caches || key == "LANG", "{key}={value}");
    }
    assert!(env.contains_key("REGIA_EDITOR_CONFIG_DIR") && env.contains_key("APPDATA"));
    assert!(!env.contains_key("DISPLAY") && !env.contains_key("REGIA_AGENT_DIR"));
    assert_eq!(Path::new(&env["CARGO_HOME"]), Path::new("/u").join(".cargo"));
}

#[test]
fn a_release_is_named_by_its_own_stamp() {
    let stamp = |commit: Option<&str>| Stamp {
        version: "9.8.7".into(),
        commit: commit.map(str::to_owned),
    };
    let (id, source) =
        identify(None, Some(stamp(Some("0a1b2c3d4e"))), Some(stamp(None)), None).expect("agrees");
    assert_eq!(
        (id.version.as_str(), id.commit.as_deref()),
        ("9.8.7", Some("0a1b2c3d4e"))
    );
    assert_eq!(source, "editor --version");
}

/// Whole runs against stand-in programs.
#[cfg(unix)]
mod whole_runs {
    use std::path::PathBuf;

    use regia_test_utils::process::write_executable_script;

    use super::super::tutorial::run_with;
    use super::*;

    const EDITOR: &str = "#!/bin/sh\necho 'regia-editor 9.8.7 (0a1b2c3d4e)'\n";
    /// `new` makes a project and writes into every settings folder it is told of, as a program that
    /// remembers recent projects does.
    const REGIA: &str = r#"#!/bin/sh
case "$1" in
--version) echo 'regia 9.8.7' ;;
new)
    mkdir -p demo "$HOME/.regia" "$XDG_CONFIG_HOME/regia" "$XDG_DATA_HOME" "$REGIA_EDITOR_CONFIG_DIR"
    for d in "$HOME/.regia" "$XDG_CONFIG_HOME/regia" "$XDG_DATA_HOME" "$REGIA_EDITOR_CONFIG_DIR"; do
        echo recent > "$d/recent.ron"
        echo "wrote $d"
    done ;;
*) echo "refused $1" >&2; exit 3 ;;
esac
"#;

    struct Setup {
        dir: PathBuf,
        root: PathBuf,
        out: PathBuf,
        args: Args,
        caller: BTreeMap<String, String>,
    }

    /// A repository with one tutorial of `body`, a stand-in release beside it, and a user whose
    /// settings folders hold a file each.
    fn setup(tag: &str, body: &str) -> Setup {
        let dir = regia_test_utils::unique_temp_dir(tag);
        let (root, release, user) = (dir.join("repo"), dir.join("release"), dir.join("user"));
        for folder in [
            root.join("book/tutorials"),
            release.clone(),
            user.join(".config/regia"),
            user.join(".local/share"),
            user.join("editor-config"),
        ] {
            std::fs::create_dir_all(folder).expect("folders");
        }
        std::fs::write(
            root.join("book/tutorials/demo.md"),
            format!("# Demo\n\nText.\n\n```sh,tutorial=make\n{body}\n```\n"),
        )
        .expect("the page");
        write_executable_script(&release.join("regia-editor"), EDITOR).expect("the editor");
        write_executable_script(&release.join("regia"), REGIA).expect("regia");
        for file in [".config/regia/recent.ron", "editor-config/recent.ron"] {
            std::fs::write(user.join(file), "mine").expect("a settings file");
        }
        let path = |p: PathBuf| p.to_string_lossy().into_owned();
        let caller = [
            ("PATH", std::env::var("PATH").unwrap_or_default()),
            ("HOME", path(user.clone())),
            ("XDG_CONFIG_HOME", path(user.join(".config"))),
            ("XDG_DATA_HOME", path(user.join(".local/share"))),
            ("REGIA_EDITOR_CONFIG_DIR", path(user.join("editor-config"))),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_owned(), v))
        .collect();
        Setup {
            args: Args {
                release: Some(release),
                work: Some(dir.join("work")),
                ..Args::default()
            },
            out: dir.join("out"),
            root,
            dir,
            caller,
        }
    }

    /// Every file under `dir` with its text and modification time.
    fn files(dir: &Path) -> BTreeMap<PathBuf, (String, std::time::SystemTime)> {
        let mut found = BTreeMap::new();
        for entry in std::fs::read_dir(dir).expect("readable").flatten() {
            let path = entry.path();
            if path.is_dir() {
                found.extend(files(&path));
            } else {
                let text = std::fs::read_to_string(&path).expect("text");
                let time = entry.metadata().and_then(|m| m.modified()).expect("a time");
                found.insert(path, (text, time));
            }
        }
        found
    }

    #[test]
    fn report_names_the_release() {
        let setup = setup("tutorial-release", "regia new Demo");
        let report = run_with(&setup.root, &setup.args.options(), &setup.out, &setup.caller).expect("a run");
        assert!(report.ok, "{report:#?}");
        let text = std::fs::read_to_string(setup.out.join("report.json")).expect("the report file");
        let value: Value = serde_json::from_str(&text).expect("JSON");
        assert_eq!(value["schema"], 2);
        assert_eq!(value["kind"], "regia_tutorials");
        assert_eq!(value["release"]["version"], "9.8.7");
        assert_eq!(value["release"]["commit"], "0a1b2c3d4e");
        assert_eq!(value["release"]["stamp_source"], "editor --version");
        assert!(
            !text.contains(&format!("\"{}\"", env!("CARGO_PKG_VERSION"))),
            "{text}"
        );
        let _ = std::fs::remove_dir_all(&setup.dir);
    }

    #[test]
    fn run_uses_clean_folders() {
        let setup = setup("tutorial-clean", "regia new Demo");
        let user = setup.dir.join("user");
        let before = files(&user);
        assert_eq!(before.len(), 2);
        let report = run_with(&setup.root, &setup.args.options(), &setup.out, &setup.caller).expect("a run");
        assert!(report.ok, "{report:#?}");
        // The program did write its settings, and into the run's own folders.
        let log = std::fs::read_to_string(setup.out.join("demo.log")).expect("the log");
        let work = setup.dir.join("work");
        let wrote: Vec<&str> = log.lines().filter_map(|l| l.strip_prefix("wrote ")).collect();
        assert_eq!(wrote.len(), 4, "{log}");
        assert!(wrote.iter().all(|d| Path::new(d).starts_with(&work)), "{log}");
        assert_eq!(files(&user), before);
        assert_eq!(std::fs::read_dir(&work).expect("the work folder").count(), 0);
        let _ = std::fs::remove_dir_all(&setup.dir);
    }

    /// The whole report of the command, so that a key of `regia walkthrough` never shows up in it. Only
    /// the times and the folder are not fixed.
    #[test]
    fn walkthrough_command_is_unchanged() {
        let setup = setup(
            "tutorial-unchanged",
            "regia new Demo\n```\n\n## Break\n\nIt breaks.\n\n```sh,tutorial=break\nregia frobnicate\n```\n\n\
             ## After\n\nNever.\n\n```sh,tutorial=after,optional\nregia new Demo",
        );
        let report = run_with(&setup.root, &setup.args.options(), &setup.out, &setup.caller).expect("a run");
        assert_eq!(report.exit_code(), 1);
        let text = std::fs::read_to_string(setup.out.join("report.json")).expect("the report file");
        let mut value: Value = serde_json::from_str(&text).expect("JSON");
        value["release"]["folder"] = json!("RELEASE");
        let tutorial = &mut value["tutorials"][0];
        assert!(tutorial["seconds"].take().is_number());
        for step in tutorial["steps"].as_array_mut().expect("steps") {
            assert!(step["seconds"].take().is_number());
        }
        let step = |id: &str, index: u32, title: &str, text: &str, line: u32| {
            json!({
                "id": id, "index": index, "title": title, "text": text, "line": line, "optional": false,
                "status": "pass", "seconds": null, "checks": [], "error": null, "reason": null, "log": [],
                "screenshot": null,
            })
        };
        let mut steps = [
            step("make", 1, "Demo", "Text.", 5),
            step("break", 2, "Break", "It breaks.", 13),
            step("after", 3, "After", "Never.", 21),
        ];
        let failed = &value["tutorials"][0]["steps"][1];
        assert_eq!(failed["error"]["code"], "cli_failed");
        steps[1]["status"] = json!("fail");
        // The words are the driver's and the release's own; their keys are the report's.
        steps[1]["error"] = json!({
            "code": "cli_failed", "message": failed["error"]["message"], "line": 14, "method": null,
        });
        steps[1]["log"] = failed["log"].clone();
        steps[2]["status"] = json!("skipped");
        steps[2]["optional"] = json!(true);
        steps[2]["reason"] = value["tutorials"][0]["steps"][2]["reason"].clone();
        assert!(steps[2]["reason"].is_string());
        let expected = json!({
            "schema": 2,
            "kind": "regia_tutorials",
            "ok": false,
            "release": {
                "folder": "RELEASE", "version": "9.8.7", "commit": "0a1b2c3d4e",
                "stamp_source": "editor --version", "editor": "regia-editor", "regia": "regia",
            },
            "host": { "os": std::env::consts::OS, "arch": std::env::consts::ARCH },
            "tutorials": [{
                "id": "demo", "page": "book/tutorials/demo.md", "title": "Demo", "status": "fail",
                "seconds": null, "adapter": null, "log": "demo.log", "steps": steps, "error": null,
            }],
            "summary": {
                "tutorials_passed": 0, "tutorials_failed": 1, "steps_passed": 1, "steps_failed": 1,
                "steps_skipped": 1,
            },
        });
        assert_eq!(value, expected);
        let _ = std::fs::remove_dir_all(&setup.dir);
    }

    #[test]
    fn a_failed_command_is_in_the_report_with_its_log() {
        let setup = setup("tutorial-failed", "regia frobnicate");
        std::fs::create_dir_all(&setup.out).expect("the report folder");
        std::fs::write(setup.out.join("notes.txt"), "mine").expect("a file of the caller's");
        let report = run_with(&setup.root, &setup.args.options(), &setup.out, &setup.caller).expect("a run");
        assert_eq!(report.exit_code(), 1);
        let step = &report.tutorials[0].steps[0];
        let error = step.error.as_ref().expect("an error");
        assert_eq!((error.code.as_str(), error.line), ("cli_failed", Some(6)));
        assert!(
            step.log.iter().any(|l| l == "refused frobnicate"),
            "{:?}",
            step.log
        );
        assert!(setup.out.join("notes.txt").is_file());
        let _ = std::fs::remove_dir_all(&setup.dir);
    }
}
