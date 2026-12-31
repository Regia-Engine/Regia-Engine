// SPDX-License-Identifier: MPL-2.0
//! The project brief in the editor: `editor.brief_open`, the Create brief write, and the
//! hosted-child `brief` / `brief_changed` lines (spec 146 § 3, ADR-16398).
//!
//! Link state lives on [`BriefHost`], not on a session, so a session snapshot stays unchanged.
//! `agent_sessions` only recognizes an `accepts` line and sends what this module asks it to send.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use regia_agent::project_brief::{
    CREATE_HINT, KIND_BRIEF, KIND_BRIEF_CHANGED, TEXT_VIEW_LIMIT, child_body, child_line,
};
use regia_agent::protocol::RpcError;
use regia_agent::schema::{MethodSchema, Permission};
use regia_ecs::prelude::*;
use serde_json::{Value, json};

use crate::viewport_agent::Handler;

/// Description used when Create brief does not know which template the project came from.
pub const GENERIC_BRIEF_DESCRIPTION: &str = "Describe this project.";

/// How long a hosted child waits between `brief_changed` lines.
const BRIEF_DEBOUNCE: Duration = Duration::from_secs(2);

/// One child stdout line that is not a v1 `message`, `plan`, or `question`.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum ChildLine {
    /// `{"kind":"accepts","kinds":[...]}` with the names kept in order and de-duplicated.
    Accepts(Vec<String>),
    /// A known kind with fields this editor rejects, or an `accepts` line that breaks the limits.
    Fault,
    /// Not JSON, or a kind this editor does not know. The session stays up.
    Ignore,
}

/// A fact from one drain of a child's stdout.
#[derive(Debug)]
pub(crate) enum Note {
    /// The child announced the kinds it accepts.
    Accepts { id: u64, kinds: Vec<String> },
    /// The child emitted a message, a question, or a plan, including an empty question.
    Spoke { id: u64 },
}

/// A line `agent_sessions` should write to a child.
#[derive(Debug)]
pub(crate) enum Outbound {
    /// A `brief` or `brief_changed` object.
    Line { session: u64, value: Value },
    /// The task title, sent as a v1 `message` after the brief line when there is one.
    Title { session: u64, text: String },
}

impl Outbound {
    /// The session the line belongs to.
    pub(crate) fn session_id(&self) -> u64 {
        match self {
            Self::Line { session, .. } | Self::Title { session, .. } => *session,
        }
    }
}

/// Per-session brief link. Private so a session snapshot stays unchanged.
#[derive(Debug, Default)]
struct Link {
    accepts_brief: bool,
    declared: bool,
    closed_without_brief: bool,
    title: Option<String>,
    title_sent: bool,
    brief_sent: bool,
    last_revision: Option<String>,
    last_sent: Option<Instant>,
}

/// Brief links, the open text view, and the clock tests use instead of the wall clock.
#[derive(Resource, Default)]
pub struct BriefHost {
    links: BTreeMap<u64, Link>,
    /// `None` means [`Instant::now`]. Tests set a fixed instant.
    clock: Option<Instant>,
    /// Text from the last successful `editor.brief_open`, shown read-only in the panel.
    view: Option<String>,
}

/// Classifies one stdout line the v1 output parser rejected.
///
/// `message`, `plan`, and `question` that fail to parse are [`ChildLine::Fault`]. Any other
/// unknown kind is [`ChildLine::Ignore`]. `accepts` is validated here.
pub(crate) fn classify_child_line(line: &[u8]) -> ChildLine {
    let Ok(value) = serde_json::from_slice::<Value>(line) else {
        return ChildLine::Ignore;
    };
    match value.get("kind").and_then(Value::as_str) {
        Some("message" | "plan" | "question") => ChildLine::Fault,
        Some("accepts") => match accept_names(&value) {
            Some(kinds) => ChildLine::Accepts(kinds),
            None => ChildLine::Fault,
        },
        _ => ChildLine::Ignore,
    }
}

/// `kinds` when `value` is an accepts object inside the limits. `None` when it is not.
fn accept_names(value: &Value) -> Option<Vec<String>> {
    let object = value.as_object()?;
    if object.len() != 2 || !object.contains_key("kind") || !object.contains_key("kinds") {
        return None;
    }
    let kinds = object.get("kinds")?.as_array()?;
    if kinds.len() > 32 {
        return None;
    }
    let mut names = Vec::with_capacity(kinds.len());
    for item in kinds {
        let name = item.as_str()?;
        if name.is_empty() || name.len() > 32 {
            return None;
        }
        if !names.iter().any(|kept: &String| kept == name) {
            names.push(name.to_owned());
        }
    }
    Some(names)
}

/// Remembers `title` as the first user message of `session`, sent after the brief line.
pub fn arm_task_title(world: &mut World, session: u64, title: &str) {
    let mut host = world.get_resource_or_insert_with::<BriefHost>(BriefHost::default);
    host.links.entry(session).or_default().title = Some(title.to_owned());
}

/// Pins the clock `take_outbound` reads. `None` returns it to [`Instant::now`].
pub fn set_clock(world: &mut World, now: Option<Instant>) {
    let mut host = world.get_resource_or_insert_with::<BriefHost>(BriefHost::default);
    host.clock = now;
}

/// Task titles keyed by session id. Sessions with no title are absent.
#[must_use]
pub fn session_titles(world: &World) -> BTreeMap<u64, String> {
    world
        .get_resource::<BriefHost>()
        .map(|host| {
            host.links
                .iter()
                .filter_map(|(id, link)| link.title.clone().map(|title| (*id, title)))
                .collect()
        })
        .unwrap_or_default()
}

/// The text `editor.brief_open` last returned, when the panel has opened the brief.
#[must_use]
pub fn brief_view(world: &World) -> Option<String> {
    world
        .get_resource::<BriefHost>()
        .and_then(|host| host.view.clone())
}

/// Applies `notes`, drops links whose sessions are gone, and returns lines to send.
///
/// The first brief line is not debounced. Later lines wait [`BRIEF_DEBOUNCE`] and carry the
/// newest revision. A child that speaks before it accepts `brief` never receives a brief line.
pub(crate) fn take_outbound(
    world: &mut World,
    notes: &[Note],
    running: &[(u64, PathBuf)],
    live_ids: &[u64],
) -> Vec<Outbound> {
    let mut host = world.get_resource_or_insert_with::<BriefHost>(BriefHost::default);
    host.links.retain(|id, _| live_ids.contains(id));
    for note in notes {
        let (id, apply_accepts, kinds, spoke) = match note {
            Note::Accepts { id, kinds } => (*id, true, kinds.as_slice(), false),
            Note::Spoke { id } => (*id, false, &[][..], true),
        };
        let link = host.links.entry(id).or_default();
        if apply_accepts {
            link.declared = true;
            if !link.closed_without_brief && kinds.iter().any(|kind| kind == "brief") {
                link.accepts_brief = true;
            }
        }
        if spoke {
            if !link.accepts_brief {
                link.closed_without_brief = true;
            }
            link.declared = true;
        }
    }
    let now = host.clock.unwrap_or_else(Instant::now);
    let mut outbound = Vec::new();
    for (id, root) in running {
        let Some(link) = host.links.get_mut(id) else {
            continue;
        };
        if link.accepts_brief {
            let due = !link.brief_sent
                || link
                    .last_sent
                    .is_none_or(|sent| now.saturating_duration_since(sent) >= BRIEF_DEBOUNCE);
            if due {
                match child_body(root) {
                    Ok(Some(body)) => {
                        let changed = link.last_revision.as_deref() != Some(body.revision.as_str());
                        if changed {
                            let kind = if link.brief_sent {
                                KIND_BRIEF_CHANGED
                            } else {
                                KIND_BRIEF
                            };
                            outbound.push(Outbound::Line {
                                session: *id,
                                value: child_line(kind, &body.revision, body.text.as_deref()),
                            });
                            link.brief_sent = true;
                            link.last_revision = Some(body.revision);
                        }
                        link.last_sent = Some(now);
                    }
                    Ok(None) => {}
                    Err(_) => link.last_sent = Some(now),
                }
            }
        }
        if !link.title_sent
            && (link.declared || link.closed_without_brief)
            && let Some(text) = link.title.clone()
        {
            outbound.push(Outbound::Title { session: *id, text });
            link.title_sent = true;
        }
    }
    outbound
}

/// Writes a generic `brief.md` when the project does not already have one.
///
/// # Errors
///
/// The file is already present (including as a symlink), or the atomic write fails.
pub fn create_brief(root: &Path) -> Result<(), String> {
    let path = root.join("brief.md");
    if std::fs::symlink_metadata(&path).is_ok() {
        return Err("brief.md is already there.".to_owned());
    }
    let text = regia_templates::brief_markdown(GENERIC_BRIEF_DESCRIPTION);
    crate::atomic_write::write_atomic(&path, text.as_bytes())
}

/// `editor.brief_open`: read `brief.md` into the text view.
///
/// # Errors
///
/// `brief_too_large` above [`TEXT_VIEW_LIMIT`]. `brief_unreadable` when the file exists but
/// is not a regular UTF-8 file the editor can show. A missing file is `exists: false`.
pub fn brief_open(world: &mut World, _params: &Value) -> Result<Value, RpcError> {
    let root = world
        .get_resource::<crate::agent_ext::EditorProject>()
        .and_then(|project| project.root.clone())
        .filter(|root| !root.as_os_str().is_empty());
    let Some(root) = root else {
        return Ok(json!({
            "exists": false,
            "path": "",
            "bytes": 0,
            "revision": Value::Null,
            "sections": [],
            "text": "",
            "truncated": false,
            "hint": CREATE_HINT,
        }));
    };
    match regia_agent::project_brief::load_text_view(&root) {
        Ok(file) => {
            world
                .get_resource_or_insert_with::<BriefHost>(BriefHost::default)
                .view = Some(file.text.clone());
            Ok(file.to_json())
        }
        Err(regia_agent::project_brief::BriefFail::Missing) => {
            Ok(regia_agent::project_brief::read_project_brief(&root)?)
        }
        Err(regia_agent::project_brief::BriefFail::TooLarge) => Err(crate::gameplay_panel::reason_error(
            "brief_too_large",
            format!("brief.md is over {TEXT_VIEW_LIMIT} bytes"),
        )),
        Err(regia_agent::project_brief::BriefFail::Unreadable) => Err(crate::gameplay_panel::reason_error(
            "brief_unreadable",
            "brief.md cannot be read",
        )),
    }
}

/// The methods of this module.
#[must_use]
pub fn methods() -> Vec<(MethodSchema, Handler)> {
    vec![(
        MethodSchema {
            name: "editor.brief_open",
            tool: "brief_open",
            description: "Open brief.md from the project root in the editor text view. A missing file returns exists false and hint. Over 1 MiB is brief_too_large. A file that is not regular UTF-8 is brief_unreadable. Read-only.",
            params: &[],
            result: "{ exists, path, bytes, revision, sections: [{ heading, level, text }], text, truncated, hint }",
            mutating: false,
            permission: Permission::Read,
        },
        brief_open,
    )]
}

#[cfg(test)]
mod tests {
    use super::*;
    use regia_agent::project_brief::TEXT_VIEW_LIMIT as VIEW_LIMIT;
    use regia_app::prelude::{App, MinimalPlugins};
    use std::io::BufRead;
    use std::time::Duration;

    fn host_app() -> App {
        let mut app = App::new();
        app.add_plugins(MinimalPlugins);
        app
    }

    #[test]
    fn accepts_line_keeps_valid_names_and_faults_the_rest() {
        let line = br#"{"kind":"accepts","kinds":["brief","brief","plan"]}"#;
        assert_eq!(
            classify_child_line(line),
            ChildLine::Accepts(vec!["brief".into(), "plan".into()])
        );
        assert_eq!(classify_child_line(br#"{"kind":"nope"}"#), ChildLine::Ignore);
        assert_eq!(classify_child_line(br#"{"kind":"message"}"#), ChildLine::Fault);
        let long = "x".repeat(33);
        let bad = format!(r#"{{"kind":"accepts","kinds":["{long}"]}}"#);
        assert_eq!(classify_child_line(bad.as_bytes()), ChildLine::Fault);
        assert_eq!(
            classify_child_line(br#"{"kind":"accepts","kinds":[],"extra":1}"#),
            ChildLine::Fault
        );
    }

    #[test]
    fn brief_lines_debounce_and_a_spoken_child_gets_no_brief() {
        let dir = regia_test_utils::TempDir::new("brief-debounce");
        let root = dir.path().to_path_buf();
        regia_test_utils::write_atomic(&root.join("brief.md"), b"## Goal\n\nReach\n").expect("write");
        let mut app = host_app();
        let t0 = Instant::now();
        set_clock(app.world_mut(), Some(t0));
        arm_task_title(app.world_mut(), 7, "Open the gate");
        let notes = [Note::Accepts {
            id: 7,
            kinds: vec!["brief".into()],
        }];
        let running = [(7, root.clone())];
        let live = [7];
        let out = take_outbound(app.world_mut(), &notes, &running, &live);
        assert_eq!(out.len(), 2, "{out:?}");
        assert_eq!(out[0].session_id(), 7);
        match &out[0] {
            Outbound::Line { value, .. } => {
                assert_eq!(value["kind"], "brief");
                assert!(value["text"].as_str().is_some());
                assert!(value.get("truncated").is_none());
            }
            Outbound::Title { .. } => panic!("brief line comes first"),
        }
        match &out[1] {
            Outbound::Title { text, .. } => assert_eq!(text, "Open the gate"),
            Outbound::Line { .. } => panic!("title follows the brief"),
        }
        let again = take_outbound(app.world_mut(), &[], &running, &live);
        assert!(again.is_empty(), "same revision is not sent twice");

        regia_test_utils::write_atomic(&root.join("brief.md"), b"## Goal\n\nOne\n").expect("edit");
        set_clock(app.world_mut(), Some(t0 + Duration::from_secs(1)));
        assert!(take_outbound(app.world_mut(), &[], &running, &live).is_empty());
        regia_test_utils::write_atomic(&root.join("brief.md"), b"## Goal\n\nTwo\n").expect("edit");
        set_clock(app.world_mut(), Some(t0 + Duration::from_secs(2)));
        let changed = take_outbound(app.world_mut(), &[], &running, &live);
        assert_eq!(changed.len(), 1);
        match &changed[0] {
            Outbound::Line { value, .. } => {
                assert_eq!(value["kind"], "brief_changed");
                assert!(value["text"].as_str().unwrap_or("").contains("Two"));
            }
            Outbound::Title { .. } => panic!("title was already sent"),
        }
        set_clock(app.world_mut(), Some(t0 + Duration::from_secs(3)));
        assert!(take_outbound(app.world_mut(), &[], &running, &live).is_empty());

        let over = "a".repeat(regia_agent::project_brief::CHILD_TEXT_CAP + 1);
        let big = format!("## Goal\n\n{over}\n");
        regia_test_utils::write_atomic(&root.join("brief.md"), big.as_bytes()).expect("big");
        set_clock(app.world_mut(), Some(t0 + Duration::from_secs(4)));
        let truncated = take_outbound(app.world_mut(), &[], &running, &live);
        match &truncated[0] {
            Outbound::Line { value, .. } => {
                assert_eq!(value["truncated"], true);
                assert!(value.get("text").is_none());
            }
            Outbound::Title { .. } => panic!("brief_changed"),
        }

        let mut quiet = host_app();
        set_clock(quiet.world_mut(), Some(t0));
        arm_task_title(quiet.world_mut(), 8, "Stay short");
        let spoke_first = [
            Note::Spoke { id: 8 },
            Note::Accepts {
                id: 8,
                kinds: vec!["brief".into()],
            },
        ];
        let quiet_out = take_outbound(quiet.world_mut(), &spoke_first, &[(8, root.clone())], &[8]);
        assert_eq!(quiet_out.len(), 1);
        assert!(matches!(quiet_out[0], Outbound::Title { .. }));
    }

    #[test]
    fn editor_brief_open_reads_and_refuses_over_the_text_view() {
        let dir = regia_test_utils::TempDir::new("brief-open");
        let mut app = host_app();
        app.insert_resource(crate::agent_ext::EditorProject { root: None });
        let no_project = brief_open(app.world_mut(), &json!({})).expect("no project");
        assert_eq!(no_project["exists"], false);
        assert!(no_project["hint"].as_str().unwrap_or("").contains("brief.md"));

        app.insert_resource(crate::agent_ext::EditorProject {
            root: Some(dir.path().to_path_buf()),
        });
        let missing = brief_open(app.world_mut(), &json!({})).expect("missing");
        assert_eq!(missing["exists"], false);

        regia_test_utils::write_atomic(&dir.path().join("brief.md"), b"## Goal\n\nWin\n").expect("write");
        let open = brief_open(app.world_mut(), &json!({})).expect("open");
        assert_eq!(open["exists"], true);
        assert_eq!(open["sections"][0]["heading"], "Goal");
        assert_eq!(brief_view(app.world()), Some("## Goal\n\nWin\n".into()));
        assert_eq!(methods()[0].0.name, "editor.brief_open");

        let file = std::fs::OpenOptions::new()
            .write(true)
            .open(dir.path().join("brief.md"))
            .expect("reopen");
        file.set_len(VIEW_LIMIT as u64 + 1).expect("len");
        let error = brief_open(app.world_mut(), &json!({})).expect_err("too large");
        assert_eq!(
            crate::gameplay_panel::reason_of(&error).as_deref(),
            Some("brief_too_large")
        );

        assert!(create_brief(dir.path()).is_err(), "do not overwrite");
        let fresh = regia_test_utils::TempDir::new("brief-create");
        create_brief(fresh.path()).expect("create");
        let text = std::fs::read_to_string(fresh.path().join("brief.md")).expect("read");
        assert!(text.contains("## Goal"));
        assert!(text.contains("## Not now"));
        assert!(create_brief(fresh.path()).is_err());
    }

    fn emit(value: Value) {
        let mut out = std::io::stdout().lock();
        use std::io::Write;
        writeln!(out, "{value}").expect("fixture output");
        out.flush().expect("flush");
    }

    /// Child process the brief session test launches. A mode file in the project root selects
    /// `brief`, `strict`, or `bad`.
    #[test]
    #[ignore = "child-process fixture, launched by the brief session tests"]
    fn brief_child() {
        if std::env::var_os("REGIA_AGENT_LINE_PROTOCOL").is_none() {
            return;
        }
        let mode = std::fs::read_to_string("brief-fixture-mode").unwrap_or_default();
        let mode = mode.trim();
        println!();
        if mode == "bad" {
            let name = "x".repeat(33);
            emit(json!({"kind":"accepts","kinds":[name]}));
            return;
        }
        if mode == "strict" {
            emit(json!({"kind":"message","text":"ready"}));
            for line in std::io::stdin().lock().lines() {
                let line = line.expect("input");
                let value: Value = serde_json::from_str(&line).unwrap_or(Value::Null);
                let kind = value["kind"].as_str().unwrap_or("");
                if kind == "brief" || kind == "brief_changed" {
                    emit(json!({"kind":"message","text":format!("saw:{kind}")}));
                    return;
                }
                if kind == "message" {
                    let text = value["text"].as_str().unwrap_or("");
                    emit(json!({"kind":"message","text":format!("saw:title:{text}")}));
                }
            }
            return;
        }
        emit(json!({"kind":"accepts","kinds":["brief"]}));
        let mut saw_mode = false;
        let mut client = None;
        for line in std::io::stdin().lock().lines() {
            let line = line.expect("input");
            let value: Value = serde_json::from_str(&line).unwrap_or(Value::Null);
            let kind = value["kind"].as_str().unwrap_or("");
            match kind {
                "mode" => saw_mode = true,
                "brief" | "brief_changed" if saw_mode => {
                    let revision = value["revision"].as_str().unwrap_or("");
                    let path = std::env::var("REGIA_PROJECT_BRIEF").unwrap_or_default();
                    emit(json!({"kind":"message","text":format!("saw:{kind}:{revision}:{path}")}));
                    if kind == "brief" {
                        emit(json!({"kind":"message","text":"ready"}));
                    }
                }
                "message" => {
                    let text = value["text"].as_str().unwrap_or("");
                    emit(json!({"kind":"message","text":format!("saw:title:{text}")}));
                    if text.contains("report") {
                        if client.is_none() {
                            let (connected, _) = regia_agent::client::Client::connect_tool_from_env()
                                .expect("private session connection");
                            client = Some(connected);
                        }
                        let result = client.as_mut().expect("client").call("project.brief", json!({}));
                        match result {
                            Ok(value) => {
                                let count = value["sections"].as_array().map(Vec::len).unwrap_or(0);
                                emit(json!({"kind":"message","text":format!("sections:{count}")}));
                            }
                            Err(error) => {
                                emit(json!({"kind":"message","text":format!("refused:{error}")}));
                            }
                        }
                    }
                }
                "plan_pending" | "plan" | "question" | "plan_decision" => {}
                other => {
                    emit(json!({"kind":"message","text":format!("unknown:{other}")}));
                    return;
                }
            }
        }
    }

    #[test]
    fn hosted_child_reads_the_brief_and_one_change() {
        use crate::editor_prefs::{EditorPreferences, PrefValue};
        let mut harness = crate::agent_sessions::tests::Harness::new();
        let executable = std::env::current_exe().expect("test binary");
        let mut prefs = EditorPreferences::default();
        prefs
            .set(
                "agents.commands",
                &PrefValue::Text(
                    json!([{
                        "name": "Fixture",
                        "command": [
                            executable,
                            "--exact",
                            "project_brief::tests::brief_child",
                            "--ignored",
                            "--nocapture",
                            "--test-threads=1"
                        ]
                    }])
                    .to_string(),
                ),
            )
            .expect("preference");
        harness.app.insert_resource(prefs);
        let root = harness
            .app
            .world()
            .resource::<crate::agent_ext::EditorProject>()
            .root
            .clone()
            .expect("project");
        regia_test_utils::write_atomic(&root.join("brief.md"), b"## Goal\n\nReach the gate.\n")
            .expect("brief");
        std::fs::write(root.join("brief-fixture-mode"), "brief\n").expect("mode");
        let t0 = Instant::now();
        set_clock(harness.app.world_mut(), Some(t0));
        let id = harness.call(json!({"action":"start","command":"Fixture","mode":"ask"}))["id"]
            .as_u64()
            .expect("id");
        arm_task_title(harness.app.world_mut(), id, "Open the gate");
        harness.wait_for(id, "ready");
        harness.wait_for(id, "saw:title:Open the gate");
        let saw = transcript(&mut harness, id);
        assert!(
            saw.iter()
                .any(|line| line.contains("saw:brief:") && line.contains("brief.md"))
        );
        assert!(!saw.iter().any(|line| line.contains("brief_changed")));

        regia_test_utils::write_atomic(&root.join("brief.md"), b"## Goal\n\nChanged.\n").expect("edit");
        set_clock(harness.app.world_mut(), Some(t0 + Duration::from_secs(1)));
        crate::agent_sessions::tick(harness.app.world_mut());
        assert!(
            !transcript(&mut harness, id)
                .iter()
                .any(|line| line.contains("brief_changed"))
        );

        set_clock(harness.app.world_mut(), Some(t0 + Duration::from_secs(2)));
        harness.wait_for(id, "saw:brief_changed:");
        let changed = transcript(&mut harness, id)
            .into_iter()
            .filter(|line| line.contains("brief_changed"))
            .count();
        assert_eq!(changed, 1);

        harness.call(json!({"action":"send","session":id,"text":"report"}));
        harness.wait_for(id, "sections:");
        let sections = transcript(&mut harness, id);
        assert!(sections.iter().any(|line| line.contains("sections:1")));
    }

    #[test]
    fn strict_child_receives_the_title_and_no_brief_line() {
        use crate::editor_prefs::{EditorPreferences, PrefValue};
        let mut harness = crate::agent_sessions::tests::Harness::new();
        let executable = std::env::current_exe().expect("test binary");
        let mut prefs = EditorPreferences::default();
        prefs
            .set(
                "agents.commands",
                &PrefValue::Text(
                    json!([{
                        "name": "Fixture",
                        "command": [
                            executable,
                            "--exact",
                            "project_brief::tests::brief_child",
                            "--ignored",
                            "--nocapture",
                            "--test-threads=1"
                        ]
                    }])
                    .to_string(),
                ),
            )
            .expect("preference");
        harness.app.insert_resource(prefs);
        let root = harness
            .app
            .world()
            .resource::<crate::agent_ext::EditorProject>()
            .root
            .clone()
            .expect("project");
        regia_test_utils::write_atomic(&root.join("brief.md"), b"## Goal\n\nStay.\n").expect("brief");
        std::fs::write(root.join("brief-fixture-mode"), "strict\n").expect("mode");
        let id = harness.call(json!({"action":"start","command":"Fixture","mode":"ask"}))["id"]
            .as_u64()
            .expect("id");
        arm_task_title(harness.app.world_mut(), id, "Stay short");
        harness.wait_for(id, "ready");
        harness.wait_for(id, "saw:title:Stay short");
        let saw = transcript(&mut harness, id);
        assert!(!saw.iter().any(|line| line.starts_with("saw:brief")));
    }

    #[test]
    fn bad_accepts_stops_the_session() {
        use crate::editor_prefs::{EditorPreferences, PrefValue};
        let mut harness = crate::agent_sessions::tests::Harness::new();
        let executable = std::env::current_exe().expect("test binary");
        let mut prefs = EditorPreferences::default();
        prefs
            .set(
                "agents.commands",
                &PrefValue::Text(
                    json!([{
                        "name": "Fixture",
                        "command": [
                            executable,
                            "--exact",
                            "project_brief::tests::brief_child",
                            "--ignored",
                            "--nocapture",
                            "--test-threads=1"
                        ]
                    }])
                    .to_string(),
                ),
            )
            .expect("preference");
        harness.app.insert_resource(prefs);
        let root = harness
            .app
            .world()
            .resource::<crate::agent_ext::EditorProject>()
            .root
            .clone()
            .expect("project");
        std::fs::write(root.join("brief-fixture-mode"), "bad\n").expect("mode");
        let id = harness.call(json!({"action":"start","command":"Fixture","mode":"ask"}))["id"]
            .as_u64()
            .expect("id");
        harness.wait_for(id, "Agent ended");
    }

    fn transcript(harness: &mut crate::agent_sessions::tests::Harness, id: u64) -> Vec<String> {
        let state = harness.call(json!({"action":"list"}));
        state["sessions"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|session| session["id"].as_u64() == Some(id))
            .and_then(|session| session["messages"].as_array())
            .map(|messages| {
                messages
                    .iter()
                    .filter_map(|message| message["text"].as_str().map(str::to_owned))
                    .collect()
            })
            .unwrap_or_default()
    }
}
