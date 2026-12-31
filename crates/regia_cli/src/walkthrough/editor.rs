// SPDX-License-Identifier: MPL-2.0
//! The programs of a release folder, driven for one tutorial: its `regia` in the tutorial's projects
//! folder, and its editor, always headless, through the agent protocol.

use std::collections::BTreeMap;
use std::fs::File;
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::mpsc::{RecvTimeoutError, channel};
use std::time::{Duration, Instant};

use regia_agent::client::{Client, ClientError};
use regia_agent::presenter::REASON_PARAM;
use serde_json::{Value, json};

use super::picture::base64_decode;
use super::release::Release;
use super::steps::{Driver, StepError};

/// Longest wait for the editor's ready line, for one answer and for its exit. Bounds on a hang.
const EDITOR_BOUND: Duration = Duration::from_secs(600);
/// Longest run of one `regia` command: a page may build a game.
const CLI_BOUND: Duration = Duration::from_secs(60 * 60);
/// How often a bounded wait looks at a child process.
const POLL: Duration = Duration::from_millis(50);
/// Log lines a failed step's report holds, and the longest of them in characters.
const LOG_LINES: usize = 40;
const LOG_CHARS: usize = 400;

/// A child process that is killed when it is dropped, so a stopped run leaves nothing running.
struct Process(Child);

impl Drop for Process {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

impl Process {
    /// Waits for the exit; `None` when the process still runs at `bound`.
    fn wait_within(&mut self, bound: Duration) -> std::io::Result<Option<ExitStatus>> {
        let started = Instant::now();
        loop {
            if let Some(status) = self.0.try_wait()? {
                return Ok(Some(status));
            }
            if started.elapsed() >= bound {
                return Ok(None);
            }
            std::thread::sleep(POLL);
        }
    }
}

/// The page's own limit of the running step.
#[derive(Clone, Copy)]
struct StepLimit {
    given: Duration,
    ends: Instant,
}

impl StepLimit {
    /// The time left, never zero: a socket takes a zero timeout for none at all.
    fn left(self) -> Duration {
        self.ends
            .saturating_duration_since(Instant::now())
            .max(Duration::from_millis(1))
    }
}

/// A running editor.
struct Editor {
    process: Process,
    client: Client,
    /// The `mutating` flag of every method in its schema.
    methods: BTreeMap<String, bool>,
    adapter: Option<String>,
}

/// Drives one tutorial. Everything it starts runs in `env`, inside `projects`.
pub struct LiveDriver<'a> {
    release: &'a Release,
    env: &'a BTreeMap<String, String>,
    projects: PathBuf,
    cwd: PathBuf,
    log: PathBuf,
    mark: u64,
    no_gpu: bool,
    ends_with_us: bool,
    limit: Option<StepLimit>,
    editor: Option<Editor>,
    adapter: Option<String>,
}

impl<'a> LiveDriver<'a> {
    /// A driver whose commands start in the existing folder `projects` and whose output is appended
    /// to `log`.
    ///
    /// # Errors
    ///
    /// `projects` cannot be resolved or `log` cannot be written.
    pub fn new(
        release: &'a Release,
        env: &'a BTreeMap<String, String>,
        projects: &Path,
        log: &Path,
        no_gpu: bool,
    ) -> std::io::Result<Self> {
        let projects = std::fs::canonicalize(projects)?;
        File::create(log)?;
        Ok(Self {
            release,
            env,
            cwd: projects.clone(),
            projects,
            log: log.to_path_buf(),
            mark: 0,
            no_gpu,
            ends_with_us: false,
            limit: None,
            editor: None,
            adapter: None,
        })
    }

    /// Makes the editor end by itself when this process is gone, killed ones included: it holds the
    /// other end of the editor's standard input. For recordings, which need an editor that has the
    /// flag anyway.
    pub fn end_editor_with_us(&mut self) {
        self.ends_with_us = true;
    }

    /// The GPU adapter of the last editor started.
    #[must_use]
    pub fn adapter(&self) -> Option<&str> {
        self.adapter.as_deref()
    }

    /// Ends the tutorial: an editor that still runs is asked to quit without saving.
    ///
    /// # Errors
    ///
    /// It did not end cleanly (`editor_exited`).
    pub fn finish(&mut self) -> Result<(), StepError> {
        let Some(editor) = &mut self.editor else {
            return Ok(());
        };
        // A lost answer is no failure by itself: the exit status below decides.
        let _ = editor.client.call("agent.shutdown", json!({ "save": false }));
        self.wait_exit()
    }

    fn append_log(&self) -> std::io::Result<File> {
        File::options().create(true).append(true).open(&self.log)
    }

    fn note(&self, text: &str) {
        if let Ok(mut file) = self.append_log() {
            let _ = writeln!(file, "{text}");
        }
    }

    fn command(&self, program: &Path) -> std::io::Result<Command> {
        let mut command = Command::new(program);
        command
            .env_clear()
            .envs(self.env)
            .current_dir(display_path(&self.cwd))
            .stdin(Stdio::null())
            .stderr(self.append_log()?);
        Ok(command)
    }

    /// Waits until the editor process has ended, and forgets it.
    fn wait_exit(&mut self) -> Result<(), StepError> {
        let Some(mut editor) = self.editor.take() else {
            return Ok(());
        };
        match editor.process.wait_within(EDITOR_BOUND) {
            Ok(Some(status)) if status.success() => Ok(()),
            Ok(Some(status)) => Err(StepError::new(
                "editor_exited",
                format!("the editor ended with {status}"),
            )),
            Ok(None) => Err(StepError::new(
                "editor_exited",
                format!("the editor did not end within {} s", EDITOR_BOUND.as_secs()),
            )),
            Err(e) => Err(StepError::new(
                "editor_exited",
                format!("waiting for the editor: {e}"),
            )),
        }
    }

    /// The running editor, started on the current folder when there is none.
    fn editor(&mut self) -> Result<&mut Editor, StepError> {
        let editor = match self.editor.take() {
            Some(editor) => editor,
            None => {
                let started = Instant::now();
                let editor = self.start()?;
                if let Some(limit) = &mut self.limit {
                    limit.ends += started.elapsed();
                }
                self.adapter.clone_from(&editor.adapter);
                editor
            }
        };
        Ok(self.editor.insert(editor))
    }

    /// `bound`, or what is left of the step's own limit when that is less.
    fn within(&self, bound: Duration) -> Duration {
        self.limit.map_or(bound, |limit| limit.left().min(bound))
    }

    /// One call to the running editor, started when there is none.
    fn ask(&mut self, method: &str, params: Value) -> Result<Value, StepError> {
        // The editor is started first: its start does not count as time of the step.
        self.editor()?;
        let bound = self.within(EDITOR_BOUND);
        let limited = self.limit.is_some();
        let editor = self.editor()?;
        if limited {
            editor
                .client
                .set_read_timeout(Some(bound))
                .map_err(|e| StepError::new("connection_failed", e.to_string()))?;
        }
        let answer = editor.client.call(method, params);
        answer.map_err(|e| self.call_error(e))
    }

    fn start(&self) -> Result<Editor, StepError> {
        let failed = |why: String| StepError::new("editor_start_failed", why);
        if !self.cwd.join("Regia.toml").is_file() {
            return Err(StepError::new(
                "no_project",
                "the first agent call needs a project: make one with `regia new` and `cd` into it",
            ));
        }
        drive_seat(&self.cwd).map_err(failed)?;
        let project = display_path(&self.cwd);
        self.note(&format!(
            "# walkthrough: regia-editor --headless --project {}",
            project.display()
        ));
        let mut command = self
            .command(&self.release.editor)
            .map_err(|e| failed(e.to_string()))?;
        // Always headless: the run may be on a machine somebody works at.
        command.arg("--headless");
        if self.no_gpu {
            command.arg("--no-gpu");
        }
        if self.ends_with_us {
            command.arg("--exit-on-stdin-eof").stdin(Stdio::piped());
        }
        let child = command
            .arg("--project")
            .arg(&project)
            .stdout(Stdio::piped())
            .spawn()
            .map_err(|e| failed(e.to_string()))?;
        let mut process = Process(child);
        let stdout = process
            .0
            .stdout
            .take()
            .ok_or_else(|| failed("no standard output".to_owned()))?;
        let mut log = self.append_log().map_err(|e| failed(e.to_string()))?;
        let (tx, lines) = channel();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                let _ = writeln!(log, "{line}");
                // The receiver goes once the editor is ready; the pipe is still read, so it never fills.
                let _ = tx.send(line);
            }
        });
        let deadline = Instant::now() + EDITOR_BOUND;
        let ready = loop {
            match lines.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
                Ok(line) => match serde_json::from_str::<Value>(&line) {
                    Ok(value) if value["event"] == "ready" => break value,
                    _ => {}
                },
                Err(RecvTimeoutError::Timeout) => {
                    return Err(failed(format!(
                        "no ready line within {} s",
                        EDITOR_BOUND.as_secs()
                    )));
                }
                Err(RecvTimeoutError::Disconnected) => {
                    let status = process.wait_within(POLL).ok().flatten();
                    return Err(failed(format!(
                        "the editor ended before it was ready ({})",
                        status.map_or_else(|| "status unknown".to_owned(), |s| s.to_string())
                    )));
                }
            }
        };
        // The endpoint comes from the ready line, not from the project folder: looking it up there
        // would follow this process's own `REGIA_AGENT_DIR`.
        let endpoint = ready["endpoint"].as_str().map(PathBuf::from);
        let folder = endpoint
            .as_deref()
            .and_then(Path::parent)
            .ok_or_else(|| failed("the ready line names no endpoint".to_owned()))?;
        let (endpoint, token) =
            regia_agent::endpoint::read(folder).map_err(|e| failed(format!("{}: {e}", folder.display())))?;
        let mut client = Client::connect(&endpoint.url, &token).map_err(|e| failed(e.to_string()))?;
        client
            .set_read_timeout(Some(EDITOR_BOUND))
            .map_err(|e| failed(e.to_string()))?;
        let schema = client
            .call("agent.schema", json!({}))
            .map_err(|e| failed(format!("agent.schema: {e}")))?;
        let methods = schema["methods"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|m| Some((m["name"].as_str()?.to_owned(), m["mutating"].as_bool()?)))
            .collect();
        Ok(Editor {
            process,
            client,
            methods,
            adapter: adapter_name(&ready),
        })
    }

    /// The error of a step that has used up the page's limit.
    fn over_limit(&self, what: &str) -> StepError {
        let given = self.limit.map_or(0.0, |limit| limit.given.as_secs_f64());
        StepError::new(
            "step_timeout",
            format!("{what} within the step's limit of {given} s"),
        )
    }

    /// The step error of a failed call. An editor that has ended is reported as that, because the
    /// broken connection is only what it left behind.
    fn call_error(&mut self, error: ClientError) -> StepError {
        match error {
            ClientError::Rpc(rpc) => {
                let data = |key: &str| rpc.data.as_ref().and_then(|d| d[key].as_str());
                let code = data("code").map_or_else(|| format!("rpc_{}", rpc.code), str::to_owned);
                let message = match data("hint") {
                    Some(hint) if !hint.is_empty() => format!("{} ({hint})", rpc.message),
                    _ => rpc.message.clone(),
                };
                StepError::new(code, message)
            }
            ClientError::TimedOut if self.limit.is_some() => {
                // An editor that hangs would answer no later call either, and would hold up the end
                // of the tutorial for as long as its own bound.
                self.editor = None;
                self.over_limit("no answer")
            }
            ClientError::TimedOut => StepError::new(
                "step_timeout",
                format!("no answer within {} s", EDITOR_BOUND.as_secs()),
            ),
            other => {
                // The process ends a moment after its connection does.
                let ended = self
                    .editor
                    .as_mut()
                    .and_then(|e| e.process.wait_within(Duration::from_secs(5)).ok().flatten());
                match ended {
                    Some(status) => {
                        self.editor = None;
                        StepError::new("editor_exited", format!("the editor ended with {status}"))
                    }
                    None => StepError::new("connection_failed", other.to_string()),
                }
            }
        }
    }
}

/// `path` in the form programs and people expect: Windows' canonical paths start with `\\?\`, which
/// neither a working directory nor a project argument should carry.
fn display_path(path: &Path) -> PathBuf {
    match path.to_str().and_then(|p| p.strip_prefix(r"\\?\")) {
        Some(plain) if !plain.starts_with("UNC") => PathBuf::from(plain),
        _ => path.to_path_buf(),
    }
}

/// Gives the run the drive seat of the tutorial's own project, so that its edits are made and not
/// held back as proposals (`book/agents/agent-seat.md`). `regia new` writes `[agent] seat`; the
/// manifest of a release from before the seats has no such key and stays as it is.
fn drive_seat(project: &Path) -> Result<(), String> {
    let manifest = project.join("Regia.toml");
    let text = std::fs::read_to_string(&manifest).map_err(|e| format!("{}: {e}", manifest.display()))?;
    let has_seat = toml::from_str::<toml::Table>(&text).is_ok_and(|table| {
        table
            .get("agent")
            .is_some_and(|agent| agent.get("seat").is_some())
    });
    if !has_seat {
        return Ok(());
    }
    regia_agent::seat::write(project, regia_agent::seat::Seat::Drive).map_err(|e| e.message)
}

/// The folder `dir` relative to `cwd`, which must exist inside `projects`. All are canonical.
///
/// # Errors
///
/// `cli_failed`: no such folder, or one outside `projects`.
pub fn step_into(projects: &Path, cwd: &Path, dir: &str) -> Result<PathBuf, StepError> {
    let failed = |why: String| StepError::new("cli_failed", format!("cd {dir}: {why}"));
    let next =
        std::fs::canonicalize(cwd.join(dir.trim_matches(['"', '\'']))).map_err(|e| failed(e.to_string()))?;
    if !next.is_dir() {
        return Err(failed("not a folder".to_owned()));
    }
    if !next.starts_with(projects) {
        return Err(failed("outside the tutorial's own folder".to_owned()));
    }
    Ok(next)
}

impl Driver for LiveDriver<'_> {
    fn cli(&mut self, args: &[String]) -> Result<(), StepError> {
        let shown = format!("regia {}", args.join(" "));
        let failed = |why: String| StepError::new("cli_failed", format!("`{shown}`: {why}"));
        self.note(&format!("# walkthrough: {shown}"));
        let output = self.append_log().map_err(|e| failed(e.to_string()))?;
        let child = self
            .command(&self.release.regia)
            .and_then(|mut command| command.args(args).stdout(output).spawn())
            .map_err(|e| failed(e.to_string()))?;
        match Process(child).wait_within(self.within(CLI_BOUND)) {
            Ok(Some(status)) if status.success() => Ok(()),
            Ok(Some(status)) => Err(failed(status.to_string())),
            Ok(None) if self.limit.is_some() => Err(self.over_limit(&format!("`{shown}` did not end"))),
            Ok(None) => Err(StepError::new(
                "step_timeout",
                format!("`{shown}` did not end within {} min", CLI_BOUND.as_secs() / 60),
            )),
            Err(e) => Err(failed(e.to_string())),
        }
    }

    fn cd(&mut self, dir: &str) -> Result<(), StepError> {
        self.cwd = step_into(&self.projects, &self.cwd, dir)?;
        Ok(())
    }

    fn call(&mut self, method: &str, mut params: Value, caption: &str) -> Result<Value, StepError> {
        let editor = self.editor()?;
        // An editor without a presenter would refuse the parameter as an unknown one.
        if editor.methods.contains_key("presenter.start")
            && let Some(object) = params.as_object_mut()
        {
            object.entry(REASON_PARAM).or_insert_with(|| json!(caption));
        }
        let answer = self.ask(method, params)?;
        if method == "agent.shutdown" {
            self.wait_exit()?;
        }
        Ok(answer)
    }

    fn mutating(&mut self, method: &str) -> Result<Option<bool>, StepError> {
        Ok(self.editor()?.methods.get(method).copied())
    }

    fn screenshot(&mut self) -> Result<Option<Vec<u8>>, StepError> {
        let editor = self.editor()?;
        if editor.adapter.is_none() {
            return Ok(None);
        }
        let answer = self.ask("seeing.screenshot", patient(json!({})))?;
        let png = answer["png_base64"].as_str().and_then(base64_decode);
        png.map(Some)
            .ok_or_else(|| StepError::new("bad_answer", "seeing.screenshot answered no PNG"))
    }

    fn set_limit(&mut self, limit: Option<Duration>) {
        self.limit = limit.map(|given| StepLimit {
            given,
            ends: Instant::now() + given,
        });
        if limit.is_none()
            && let Some(editor) = &mut self.editor
        {
            // A socket that refuses the option has failed; the next call says so.
            let _ = editor.client.set_read_timeout(Some(EDITOR_BOUND));
        }
    }

    fn running(&self) -> bool {
        self.editor.is_some()
    }

    fn folder(&self) -> &Path {
        &self.cwd
    }

    fn mark_log(&mut self) {
        self.mark = std::fs::metadata(&self.log).map_or(0, |m| m.len());
    }

    fn log_since_mark(&self) -> Vec<String> {
        let mut bytes = Vec::new();
        let read = File::open(&self.log).and_then(|mut file| {
            file.seek(SeekFrom::Start(self.mark))?;
            file.read_to_end(&mut bytes)
        });
        if read.is_err() {
            return Vec::new();
        }
        last_lines(&String::from_utf8_lossy(&bytes))
    }
}

/// The parameters of a call that waits for the editor as long as the runner does: the runner's own
/// calls, and a page's calls while they are filmed. The editor otherwise gives up after 30 s, and its
/// first picture can take longer: a software renderer or a cold shader cache compiles every pipeline
/// first. A `timeout_ms` that `params` has is kept.
pub(super) fn patient(mut params: Value) -> Value {
    if let Some(object) = params.as_object_mut() {
        let bound = u64::try_from(EDITOR_BOUND.as_millis()).unwrap_or(u64::MAX);
        object.entry("timeout_ms").or_insert_with(|| json!(bound));
    }
    params
}

/// The GPU adapter's name in the editor's ready line: `adapter` is an object with a `name` there, or
/// `null` without a GPU. Any other form still counts as an adapter, so that no screenshot check is
/// skipped because of it.
fn adapter_name(ready: &Value) -> Option<String> {
    let adapter = &ready["adapter"];
    if adapter.is_null() {
        return None;
    }
    let name = adapter["name"].as_str().or_else(|| adapter.as_str());
    Some(name.map_or_else(|| adapter.to_string(), str::to_owned))
}

/// The last lines of `text`, each cut to a readable length.
fn last_lines(text: &str) -> Vec<String> {
    let lines: Vec<&str> = text.lines().collect();
    lines[lines.len().saturating_sub(LOG_LINES)..]
        .iter()
        .map(|line| line.chars().take(LOG_CHARS).collect())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_failed_steps_log_is_its_last_lines() {
        let text: String = (0..100).map(|i| format!("line {i}\n")).collect();
        let lines = last_lines(&text);
        assert_eq!(lines.len(), LOG_LINES);
        assert_eq!(lines.last().map(String::as_str), Some("line 99"));
        assert_eq!(last_lines(&"x".repeat(5_000))[0].len(), LOG_CHARS);
        assert!(last_lines("").is_empty());
    }

    #[test]
    fn the_ready_line_names_the_adapter() {
        let of = |adapter: Value| adapter_name(&json!({ "event": "ready", "adapter": adapter }));
        let info = json!({ "backend": "vulkan", "device_type": "cpu", "name": "llvmpipe" });
        assert_eq!(of(info).as_deref(), Some("llvmpipe"));
        assert_eq!(of(json!("llvmpipe")).as_deref(), Some("llvmpipe"));
        assert_eq!(
            of(json!({ "backend": "vulkan" })).as_deref(),
            Some(r#"{"backend":"vulkan"}"#)
        );
        assert_eq!(of(Value::Null), None);
        assert_eq!(adapter_name(&json!({ "event": "ready" })), None);
    }

    #[test]
    fn a_project_with_a_seat_is_driven_and_an_older_one_is_not_changed() {
        let project = regia_test_utils::unique_temp_dir("walkthrough-seat");
        std::fs::create_dir_all(&project).expect("project");
        let manifest = project.join("Regia.toml");
        for (before, after) in [
            (
                "[project]\nname = \"A\"\n\n[agent]\nseat = \"assist\"\n",
                "[project]\nname = \"A\"\n\n[agent]\nseat = \"drive\"\n",
            ),
            ("[project]\nname = \"A\"\n", "[project]\nname = \"A\"\n"),
        ] {
            std::fs::write(&manifest, before).expect("manifest");
            drive_seat(&project).expect("written");
            assert_eq!(std::fs::read_to_string(&manifest).expect("manifest"), after);
        }
    }

    #[test]
    fn cd_stays_inside_the_tutorials_folder() {
        let dir = regia_test_utils::unique_temp_dir("walkthrough-cd");
        std::fs::create_dir_all(dir.join("projects/game")).expect("folders");
        let projects = std::fs::canonicalize(dir.join("projects")).expect("canonical");
        let game = step_into(&projects, &projects, "game").expect("inside");
        assert_eq!(game, projects.join("game"));
        assert_eq!(step_into(&projects, &game, ".."), Ok(projects.clone()));
        for (from, to) in [(&projects, ".."), (&projects, "nowhere"), (&game, "../..")] {
            let err = step_into(&projects, from, to).expect_err(to);
            assert_eq!(err.code, "cli_failed", "{to}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
