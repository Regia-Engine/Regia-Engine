// SPDX-License-Identifier: MPL-2.0
//! Large-project editor soak (plan § 2.4 stabilization, M18; ADR-11220,
//! `book/agents/large-project-soak.md`).
//!
//! Three parts, all deterministic:
//!
//! 1. [`generate_project`] writes a synthetic project into a directory the caller owns (a test's
//!    `unique_temp_dir`): a `Regia.toml`, an agent permission file, a fixed number of asset files
//!    spread over a fixed number of folders, and a fixed number of levels, each a fixed-size
//!    entity tree. Names, GUIDs and transforms come from the indices only, so two runs write the
//!    same bytes. It refuses a directory inside a git checkout (`soak_root_in_repo`): the project is
//!    never copied into a source tree.
//! 2. [`command_list`] is the fixed list of agent calls the soak makes against that project: open
//!    every level, page the Outliner, query, search the content index and universal search, edit
//!    (spawn, undo, redo), save, and finally `agent.shutdown`.
//! 3. [`run`] starts the real `regia-editor --headless --no-gpu` on the project, makes the calls in
//!    order and keeps a crash counter. A crash is the editor process ending (or its connection
//!    dying) during the run, a hang past the hang bound, or a non-zero exit after
//!    `agent.shutdown`; the driver then starts a new editor and carries on with the next step, so
//!    one crash never hides another. Internal errors (`-32603`), other RPC errors (by code) and
//!    `panicked at` lines in the editor's stderr are counted beside it. [`SoakReport::passed`]
//!    needs every counter at zero.
//!
//! There is no clock in any verdict: steps are counted, never timed. The only time value is the
//! hang bound (how long a call may go unanswered before it counts as a hang), which bounds a
//! wedged editor, not a slow one. [`SoakReport::elapsed_ms`] is a recorded measurement only.
//!
//! [`SoakStep::Plant`] steps let a test prove the counter: a planted kill of the editor must come
//! back as exactly one crash, followed by a relaunch.

use std::collections::BTreeMap;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{Receiver, channel};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use regia_agent::client::{Client, ClientError};
use regia_agent::protocol::INTERNAL_ERROR;
use regia_core::id::Guid;
use regia_scene::format::{SceneEntity, SceneFile};

/// Error code: the project directory is inside a git checkout (a source tree).
pub const SOAK_ROOT_IN_REPO: &str = "soak_root_in_repo";
/// Error code: writing the generated project failed.
pub const SOAK_IO: &str = "soak_io";
/// Error code: the editor could not be started, or ended before it printed its ready line.
pub const SOAK_EDITOR_START: &str = "soak_editor_start";

/// Where the driver keeps the editor's stderr logs and home, inside the project.
pub const SOAK_DIR: &str = ".regia/soak";

/// The shape of a generated project. Every count is fixed by the spec, never by the host.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProjectSpec {
    /// Asset files under `assets/` (empty files; the content index lists them by extension).
    pub assets: usize,
    /// Folders the assets are spread over (`assets/set_NNN/`).
    pub folders: usize,
    /// Levels under `assets/maps/`.
    pub levels: usize,
    /// Entities in each level.
    pub entities_per_level: usize,
    /// Root entities of each level; every other entity has `branch` children, breadth first.
    pub roots: usize,
    /// Children per parent.
    pub branch: usize,
}

impl ProjectSpec {
    /// The soak's project: 20 000 assets in 200 folders, 4 levels of 10 000 entities each.
    pub const STANDARD: Self = Self {
        assets: 20_000,
        folders: 200,
        levels: 4,
        entities_per_level: 10_000,
        roots: 10,
        branch: 6,
    };

    /// A small project with the same shape, for quick checks of the driver itself.
    pub const SMALL: Self = Self {
        assets: 120,
        folders: 6,
        levels: 2,
        entities_per_level: 200,
        roots: 4,
        branch: 3,
    };
}

/// A soak error: a stable lowercase code and a message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SoakError {
    /// [`SOAK_ROOT_IN_REPO`], [`SOAK_IO`] or [`SOAK_EDITOR_START`].
    pub code: &'static str,
    /// What happened.
    pub message: String,
}

impl SoakError {
    fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }
}

impl std::fmt::Display for SoakError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} ({})", self.message, self.code)
    }
}

impl std::error::Error for SoakError {}

/// A project [`generate_project`] wrote.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GeneratedProject {
    /// The project directory.
    pub root: PathBuf,
    /// The spec it was generated from.
    pub spec: ProjectSpec,
    /// Asset paths relative to `root`, in generation order.
    pub assets: Vec<String>,
    /// Level paths relative to `root`, in generation order.
    pub levels: Vec<String>,
}

/// The extension of asset `i` (a fixed cycle over common kinds).
fn asset_extension(i: usize) -> &'static str {
    const KINDS: [&str; 5] = ["glb", "png", "ogg", "glb", "material.ron"];
    KINDS[i % KINDS.len()]
}

/// The name of entity `i` of a level.
pub fn entity_name(i: usize) -> String {
    format!("Node {i:05}")
}

/// The asset path (relative) of asset `i` in a project of `spec`.
pub fn asset_path(spec: &ProjectSpec, i: usize) -> String {
    let per_folder = spec.assets.div_ceil(spec.folders.max(1)).max(1);
    format!(
        "assets/set_{:03}/prop_{i:05}.{}",
        i / per_folder,
        asset_extension(i)
    )
}

/// The level path (relative) of level `n`.
pub fn level_path(n: usize) -> String {
    format!("assets/maps/soak_{n:02}.level.ron")
}

/// Fails when `path` or any of its ancestors holds a `.git` entry (a checkout directory, a
/// worktree's `.git` file, or a `.git` symlink).
fn check_ancestors_for_git(path: &Path) -> Result<(), SoakError> {
    for dir in path.ancestors() {
        if dir.join(".git").symlink_metadata().is_ok() {
            return Err(SoakError::new(
                SOAK_ROOT_IN_REPO,
                format!(
                    "{} is inside the git checkout {}: generate the soak project in a temp dir",
                    path.display(),
                    dir.display()
                ),
            ));
        }
    }
    Ok(())
}

/// Creates `dir` and any missing parents, appending each directory this call actually creates
/// (deepest last) to `created`.
fn create_dir_all_tracking_inner(dir: &Path, created: &mut Vec<PathBuf>) -> std::io::Result<()> {
    if dir.is_dir() {
        return Ok(());
    }
    if let Some(parent) = dir.parent()
        && !parent.as_os_str().is_empty()
    {
        create_dir_all_tracking_inner(parent, created)?;
    }
    if dir.is_dir() {
        return Ok(());
    }
    match std::fs::create_dir(dir) {
        Ok(()) => {
            created.push(dir.to_path_buf());
            Ok(())
        }
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists && dir.is_dir() => Ok(()),
        Err(e) => Err(e),
    }
}

/// Creates `dir` and any missing parents, returning the paths this call actually created (deepest
/// last) so a rejected path can remove only the empty directories it created. On failure, removes
/// any directories already created by this call before propagating the error.
fn create_dir_all_tracking(dir: &Path) -> std::io::Result<Vec<PathBuf>> {
    let mut created = Vec::new();
    if let Err(err) = create_dir_all_tracking_inner(dir, &mut created) {
        remove_empty_dirs(&created);
        return Err(err);
    }
    Ok(created)
}

/// Removes newly created empty directories in reverse order (deepest first).
fn remove_empty_dirs(created: &[PathBuf]) {
    for dir in created.iter().rev() {
        let _ = std::fs::remove_dir(dir);
    }
}

/// Fails when `root` or any newly created intermediate directory has a canonical ancestor holding
/// a `.git` entry (a checkout, or a worktree's `.git` file).
///
/// Checks lexical ancestors and the canonicalized deepest existing ancestor before creating any
/// directory, then creates `root` (if missing) while tracking newly created directories and
/// canonicalizes every created directory as well as `root` itself. On any `.git` hit or I/O
/// failure, removes only the empty directories created by this call so neither symlinks into a
/// checkout nor `..` detours through one can write into or leave an empty directory in a source
/// tree.
fn refuse_source_tree(root: &Path) -> Result<(), SoakError> {
    let absolute = if root.is_absolute() {
        root.to_path_buf()
    } else {
        std::env::current_dir()
            .map_err(|e| SoakError::new(SOAK_IO, format!("current dir: {e}")))?
            .join(root)
    };
    check_ancestors_for_git(&absolute)?;
    for ancestor in absolute.ancestors() {
        if let Ok(canonical) = std::fs::canonicalize(ancestor) {
            check_ancestors_for_git(&canonical)?;
            break;
        }
    }
    let created = create_dir_all_tracking(&absolute)
        .map_err(|e| SoakError::new(SOAK_IO, format!("{}: {e}", absolute.display())))?;
    for path in created.iter().chain(std::iter::once(&absolute)) {
        let canonical = match std::fs::canonicalize(path) {
            Ok(canonical) => canonical,
            Err(e) => {
                remove_empty_dirs(&created);
                return Err(SoakError::new(SOAK_IO, format!("{}: {e}", path.display())));
            }
        };
        if let Err(err) = check_ancestors_for_git(&canonical) {
            remove_empty_dirs(&created);
            return Err(err);
        }
    }
    Ok(())
}

/// The text of level `n`: `spec.entities_per_level` entities, `spec.roots` roots, `spec.branch`
/// children per parent (breadth first), each with a name, a fixed GUID and a translation.
///
/// # Errors
/// When the scene format cannot encode the file (it always can for these values).
pub fn level_text(spec: &ProjectSpec, n: usize) -> Result<String, SoakError> {
    let guid = |i: usize| Guid::from_u128(((n as u128 + 1) << 64) | (i as u128 + 1));
    let roots = spec.roots.max(1);
    let branch = spec.branch.max(1);
    let mut file = SceneFile::new();
    file.entities.reserve(spec.entities_per_level);
    for i in 0..spec.entities_per_level {
        // Breadth first: entity i (past the roots) is child (i - roots) % branch of entity
        // (i - roots) / branch.
        let parent = (i >= roots).then(|| guid((i - roots) / branch));
        let x = (i % 100) as f32;
        let z = (i / 100) as f32;
        let transform = format!("(translation: ({x:.1}, 0.0, {z:.1}))");
        let raw = ron::value::RawValue::from_ron(&transform)
            .map(|raw| raw.to_owned())
            .map_err(|e| SoakError::new(SOAK_IO, format!("transform: {e}")))?;
        let mut components = BTreeMap::new();
        components.insert("regia_scene::transform::Transform".to_string(), raw);
        file.entities.push(SceneEntity {
            guid: guid(i),
            name: Some(entity_name(i)),
            parent,
            components,
            prefab_instance: None,
        });
    }
    file.to_ron_string()
        .map_err(|e| SoakError::new(SOAK_IO, format!("level {n}: {e}")))
}

/// Writes a project of `spec` into `root` (created if missing; it should be empty).
///
/// The manifest, the agent permissions and the levels are written atomically (temp file and
/// rename); the asset files are written directly (nothing reads them during generation).
///
/// # Errors
/// [`SOAK_ROOT_IN_REPO`] when `root` is inside a git checkout; [`SOAK_IO`] when a write fails.
pub fn generate_project(root: &Path, spec: &ProjectSpec) -> Result<GeneratedProject, SoakError> {
    let _span = tracing::info_span!("large_project_soak_generate", assets = spec.assets).entered();
    refuse_source_tree(root)?;
    let io = |what: &str, e: String| SoakError::new(SOAK_IO, format!("{what}: {e}"));
    std::fs::create_dir_all(root.join("assets/maps")).map_err(|e| io("assets/maps", e.to_string()))?;
    crate::atomic_write::write_atomic(
        &root.join("Regia.toml"),
        // The soak edits over an ordinary client, which the default seat would only let propose.
        b"[project]\nname = \"Large Soak\"\nid = \"com.example.large_soak\"\n\n[agent]\nseat = \"drive\"\n",
    )
    .map_err(|e| io("Regia.toml", e))?;
    // `agent.shutdown` is a `play` method; the list needs nothing beyond these four.
    crate::atomic_write::write_atomic(
        &root.join(".regia/agent.toml"),
        b"permissions = [\"read\", \"edit_scene\", \"assets\", \"play\"]\n",
    )
    .map_err(|e| io(".regia/agent.toml", e))?;
    let mut assets = Vec::with_capacity(spec.assets);
    let mut made = std::collections::BTreeSet::new();
    for i in 0..spec.assets {
        let rel = asset_path(spec, i);
        let path = root.join(&rel);
        if let Some(parent) = path.parent()
            && made.insert(parent.to_path_buf())
        {
            std::fs::create_dir_all(parent).map_err(|e| io(&rel, e.to_string()))?;
        }
        std::fs::write(&path, b"").map_err(|e| io(&rel, e.to_string()))?;
        assets.push(rel);
    }
    let mut levels = Vec::with_capacity(spec.levels);
    for n in 0..spec.levels {
        let rel = level_path(n);
        let text = level_text(spec, n)?;
        crate::atomic_write::write_atomic(&root.join(&rel), text.as_bytes()).map_err(|e| io(&rel, e))?;
        levels.push(rel);
    }
    Ok(GeneratedProject {
        root: root.to_path_buf(),
        spec: *spec,
        assets,
        levels,
    })
}

/// A fault a test plants in the command list to prove the crash counter.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlantedFault {
    /// Kill the editor process before the next call (a crash the driver must count once).
    KillEditor,
}

/// One step of the soak.
#[derive(Debug, Clone, PartialEq)]
pub enum SoakStep {
    /// An agent call.
    Call {
        /// The method.
        method: String,
        /// Its parameters.
        params: Value,
    },
    /// A planted fault (tests only; [`command_list`] never contains one).
    Plant(PlantedFault),
}

impl SoakStep {
    fn call(method: &str, params: Value) -> Self {
        Self::Call {
            method: method.to_string(),
            params,
        }
    }

    /// The step's label in a report: the method, or `plant:<fault>`.
    pub fn label(&self) -> String {
        match self {
            Self::Call { method, .. } => method.clone(),
            Self::Plant(PlantedFault::KillEditor) => "plant:kill_editor".to_string(),
        }
    }
}

/// The fixed command list for `project`: per level, open it, page the Outliner at its top,
/// middle and end, query entities by name, search the content index and universal search, spawn
/// a marker, undo, redo and save; status checks between; `agent.shutdown` last.
pub fn command_list(project: &GeneratedProject) -> Vec<SoakStep> {
    let spec = &project.spec;
    let mut steps = vec![
        SoakStep::call("agent.hello", json!({})),
        SoakStep::call("editor.headless_status", json!({})),
        SoakStep::call("editor.content_index", json!({ "refresh": true, "limit": 50 })),
        SoakStep::call("editor.list_assets", json!({ "folder": "assets/set_000" })),
    ];
    for (n, level) in project.levels.iter().enumerate() {
        let middle = spec.entities_per_level / 2;
        let last = spec.entities_per_level.saturating_sub(64);
        steps.extend([
            SoakStep::call("editor.open_level", json!({ "path": level, "discard": true })),
            SoakStep::call("editor.headless_status", json!({})),
            SoakStep::call("editor.outliner_rows", json!({ "offset": 0, "limit": 64 })),
            SoakStep::call("editor.outliner_rows", json!({ "offset": middle, "limit": 64 })),
            SoakStep::call("editor.outliner_rows", json!({ "offset": last, "limit": 64 })),
            SoakStep::call(
                "scene.query_entities",
                json!({ "name": entity_name(middle), "limit": 10 }),
            ),
            SoakStep::call(
                "editor.content_index",
                json!({ "search": format!("prop_{:03}", n * 7 % 100), "limit": 100 }),
            ),
            SoakStep::call(
                "editor.list_assets",
                json!({ "folder": format!("assets/set_{:03}", n % spec.folders.max(1)) }),
            ),
            SoakStep::call(
                "editor.search",
                json!({ "query": entity_name(middle + 1), "limit": 20 }),
            ),
            SoakStep::call(
                "editor.spawn",
                json!({ "name": format!("Soak marker {n}"), "translation": [n as f64, 1.0, 0.0] }),
            ),
            SoakStep::call("editor.undo", json!({})),
            SoakStep::call("editor.redo", json!({})),
            SoakStep::call("editor.save_level", json!({})),
        ]);
    }
    steps.extend([
        SoakStep::call(
            "editor.content_index",
            json!({ "search": "material", "limit": 100 }),
        ),
        SoakStep::call("editor.headless_status", json!({})),
        SoakStep::call("agent.shutdown", json!({})),
    ]);
    steps
}

/// How [`run`] starts the editor.
#[derive(Debug, Clone)]
pub struct SoakOptions {
    /// The `regia-editor` executable.
    pub editor: PathBuf,
    /// Extra arguments after `--headless --no-gpu`.
    pub extra_args: Vec<String>,
    /// How long a call (or the ready line) may go unanswered before it counts as a hang. Bounds a
    /// wedged editor, never a slow one: no verdict reads the clock otherwise.
    pub hang_bound: Duration,
    /// The most editor starts in one run (a crash loop ends the run instead of spinning).
    pub max_launches: u64,
}

impl SoakOptions {
    /// Options for `editor` with a 10-minute hang bound and up to 8 launches.
    pub fn new(editor: impl Into<PathBuf>) -> Self {
        Self {
            editor: editor.into(),
            extra_args: Vec::new(),
            hang_bound: Duration::from_secs(600),
            max_launches: 8,
        }
    }
}

/// One crash the driver counted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SoakCrash {
    /// The step index (into the command list) it happened at.
    pub step: usize,
    /// The step's label.
    pub label: String,
    /// What was seen: the transport error and the exit status, or `hang`.
    pub detail: String,
}

/// What a soak run counted.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct SoakReport {
    /// Steps in the command list.
    pub planned: usize,
    /// Steps the driver got to (all of them unless the run was aborted).
    pub steps_run: usize,
    /// Calls that answered a result.
    pub ok: u64,
    /// The crash counter.
    pub crashes: u64,
    /// Each crash, in order.
    pub crash_log: Vec<SoakCrash>,
    /// Calls that answered an internal error (`-32603`).
    pub internal_errors: u64,
    /// Other RPC errors by their `data.code` (or the numeric code when there is none).
    pub errors: BTreeMap<String, u64>,
    /// `panicked at` lines in the editors' stderr logs.
    pub logged_panics: u64,
    /// Editor processes started.
    pub launches: u64,
    /// Exit code of the last editor, when it exited on its own.
    pub exit_code: Option<i32>,
    /// Why the run stopped early (a [`SoakError`] code and message), if it did.
    pub aborted: Option<String>,
    /// Wall time of the run in milliseconds: a recorded measurement, never a verdict.
    pub elapsed_ms: u64,
}

impl SoakReport {
    /// Every step ran, every call answered a result, and every counter is zero.
    pub fn passed(&self) -> bool {
        self.aborted.is_none()
            && self.steps_run == self.planned
            && self.crashes == 0
            && self.internal_errors == 0
            && self.errors.is_empty()
            && self.logged_panics == 0
    }

    /// The report as JSON (the shape the book page documents).
    pub fn to_json(&self) -> Value {
        json!({
            "passed": self.passed(),
            "planned": self.planned,
            "steps_run": self.steps_run,
            "ok": self.ok,
            "crashes": self.crashes,
            "crash_log": self.crash_log.iter().map(|c| json!({
                "step": c.step, "label": c.label, "detail": c.detail,
            })).collect::<Vec<_>>(),
            "internal_errors": self.internal_errors,
            "errors": self.errors,
            "logged_panics": self.logged_panics,
            "launches": self.launches,
            "exit_code": self.exit_code,
            "aborted": self.aborted,
            "elapsed_ms": self.elapsed_ms,
        })
    }
}

/// A running editor: the child (killed on drop) and its stdout lines.
struct Editor {
    child: Child,
    lines: Receiver<String>,
}

impl Drop for Editor {
    fn drop(&mut self) {
        if matches!(self.child.try_wait(), Ok(None)) {
            let _ = self.child.kill();
        }
        let _ = self.child.wait();
    }
}

impl Editor {
    /// Waits for the exit (bounded by `bound`); `None` when it did not exit in time.
    fn wait_exit(&mut self, bound: Duration) -> Option<std::process::ExitStatus> {
        // The reader thread ends when stdout closes, which happens when the process ends.
        let deadline = Instant::now() + bound;
        loop {
            match self.child.try_wait() {
                Ok(Some(status)) => return Some(status),
                Ok(None) => {}
                Err(_) => return None,
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return None;
            }
            // Block on stdout instead of polling: a line, or the pipe's end (the process ended).
            match self.lines.recv_timeout(left.min(Duration::from_secs(1))) {
                Ok(_) | Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                    return self.child.wait().ok();
                }
            }
        }
    }
}

/// Starts the editor on the project and connects to it.
fn launch(project: &GeneratedProject, options: &SoakOptions, n: u64) -> Result<(Editor, Client), SoakError> {
    let start = |m: String| SoakError::new(SOAK_EDITOR_START, m);
    let soak = project.root.join(SOAK_DIR);
    let home = soak.join("home");
    std::fs::create_dir_all(&home).map_err(|e| start(format!("{}: {e}", home.display())))?;
    let log = soak.join(format!("editor-{n}.err"));
    let err = std::fs::File::create(&log).map_err(|e| start(format!("{}: {e}", log.display())))?;
    let mut child = Command::new(&options.editor)
        .arg("--headless")
        .arg("--no-gpu")
        .args(&options.extra_args)
        .arg("--project")
        .arg(&project.root)
        .env("HOME", &home)
        .env("XDG_CONFIG_HOME", home.join("config"))
        .env("XDG_DATA_HOME", home.join("data"))
        .env("APPDATA", home.join("appdata"))
        .env_remove("REGIA_AGENT_DIR")
        .env_remove("FERRITE_AGENT_DIR")
        .env_remove(regia_agent::transport::AGENT_PORT_ENV)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::from(err))
        .spawn()
        .map_err(|e| start(format!("{}: {e}", options.editor.display())))?;
    let Some(stdout) = child.stdout.take() else {
        let _ = child.kill();
        return Err(start("no stdout pipe".into()));
    };
    let (tx, lines) = channel();
    std::thread::spawn(move || {
        for line in BufReader::new(stdout).lines().map_while(Result::ok) {
            if tx.send(line).is_err() {
                break;
            }
        }
    });
    let editor = Editor { child, lines };
    // The ready line: the agent server listens.
    loop {
        match editor.lines.recv_timeout(options.hang_bound) {
            Ok(line) => {
                if serde_json::from_str::<Value>(&line).is_ok_and(|v| v["event"] == "ready") {
                    break;
                }
            }
            Err(e) => {
                return Err(start(format!(
                    "no ready line from editor {n} ({e}); see {}",
                    log.display()
                )));
            }
        }
    }
    let mut client = Client::connect_project(&project.root).map_err(|e| start(format!("connect: {e}")))?;
    client
        .set_read_timeout(Some(options.hang_bound))
        .map_err(|e| start(format!("read timeout: {e}")))?;
    Ok((editor, client))
}

/// The RPC error's code text: `data.code`, else the numeric code.
fn error_code(err: &regia_agent::protocol::RpcError) -> String {
    err.data
        .as_ref()
        .and_then(|d| d.get("code"))
        .and_then(Value::as_str)
        .map(str::to_string)
        .unwrap_or_else(|| err.code.to_string())
}

/// Counts `panicked at` lines in the run's editor logs.
fn count_logged_panics(project: &GeneratedProject, launches: u64) -> u64 {
    (1..=launches)
        .map(|n| {
            std::fs::read_to_string(project.root.join(SOAK_DIR).join(format!("editor-{n}.err")))
                .map(|text| text.matches("panicked at").count() as u64)
                .unwrap_or(0)
        })
        .sum()
}

/// Runs `steps` against a headless editor on `project` and counts what happened (module docs).
pub fn run(project: &GeneratedProject, steps: &[SoakStep], options: &SoakOptions) -> SoakReport {
    let _span = tracing::info_span!("large_project_soak_run", steps = steps.len()).entered();
    let started = Instant::now();
    let mut report = SoakReport {
        planned: steps.len(),
        ..SoakReport::default()
    };
    let mut current: Option<(Editor, Client)> = None;
    for (index, step) in steps.iter().enumerate() {
        if current.is_none() {
            if report.launches >= options.max_launches {
                report.aborted = Some(format!(
                    "{SOAK_EDITOR_START}: {} launches used up at step {index}",
                    report.launches
                ));
                break;
            }
            report.launches += 1;
            match launch(project, options, report.launches) {
                Ok(pair) => current = Some(pair),
                Err(e) => {
                    report.aborted = Some(e.to_string());
                    break;
                }
            }
        }
        let Some((editor, client)) = current.as_mut() else {
            break;
        };
        report.steps_run = index + 1;
        let (method, params) = match step {
            SoakStep::Plant(PlantedFault::KillEditor) => {
                let _ = editor.child.kill();
                let _ = editor.child.wait();
                continue;
            }
            SoakStep::Call { method, params } => (method, params),
        };
        match client.call(method, params.clone()) {
            Ok(_) => {
                report.ok += 1;
                if method == "agent.shutdown" {
                    let status = editor.wait_exit(options.hang_bound);
                    report.exit_code = status.and_then(|s| s.code());
                    if !status.is_some_and(|s| s.success()) {
                        report.crashes += 1;
                        report.crash_log.push(SoakCrash {
                            step: index,
                            label: step.label(),
                            detail: format!("exit after agent.shutdown: {status:?}"),
                        });
                    }
                    current = None;
                }
            }
            Err(ClientError::Rpc(err)) if err.code == INTERNAL_ERROR => report.internal_errors += 1,
            Err(ClientError::Rpc(err)) => *report.errors.entry(error_code(&err)).or_default() += 1,
            Err(other) => {
                let detail = match (&other, editor.child.try_wait()) {
                    (ClientError::TimedOut, Ok(None)) => "hang: no answer within the hang bound".to_string(),
                    (_, Ok(Some(status))) => format!("{other}; editor exited: {status}"),
                    _ => format!("{other}; editor still running"),
                };
                report.crashes += 1;
                report.crash_log.push(SoakCrash {
                    step: index,
                    label: step.label(),
                    detail,
                });
                // Drop kills a hung or half-dead editor; the next step starts a new one.
                current = None;
            }
        }
    }
    drop(current);
    report.logged_panics = count_logged_panics(project, report.launches);
    report.elapsed_ms = started.elapsed().as_millis() as u64;
    report
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp(tag: &str) -> PathBuf {
        regia_test_utils::unique_temp_dir(&format!("large-soak-{tag}"))
    }

    #[test]
    fn the_generator_writes_the_fixed_counts_and_the_same_bytes_twice() {
        let a = temp("gen-a");
        let b = temp("gen-b");
        let spec = ProjectSpec::SMALL;
        let pa = generate_project(&a, &spec).expect("generate a");
        let pb = generate_project(&b, &spec).expect("generate b");
        assert_eq!(pa.assets.len(), spec.assets);
        assert_eq!(pa.levels.len(), spec.levels);
        assert_eq!(pa.assets, pb.assets);
        let folders: std::collections::BTreeSet<_> = pa
            .assets
            .iter()
            .filter_map(|p| p.rsplit_once('/').map(|(d, _)| d))
            .collect();
        assert_eq!(folders.len(), spec.folders, "{folders:?}");
        for rel in pa.assets.iter().chain(&pa.levels) {
            assert!(a.join(rel).is_file(), "{rel}");
        }
        for rel in &pa.levels {
            let ta = std::fs::read(a.join(rel)).expect("level a");
            let tb = std::fs::read(b.join(rel)).expect("level b");
            assert_eq!(ta, tb, "{rel} is deterministic");
        }
        assert!(a.join("Regia.toml").is_file());
        // `agent.shutdown`, the list's last call, is a `play` method.
        let permissions = std::fs::read_to_string(a.join(".regia/agent.toml")).expect("agent.toml");
        for needed in ["read", "edit_scene", "assets", "play"] {
            assert!(permissions.contains(&format!("\"{needed}\"")), "{permissions}");
        }
        let _ = std::fs::remove_dir_all(&a);
        let _ = std::fs::remove_dir_all(&b);
    }

    #[test]
    fn a_level_parses_back_with_its_tree() {
        let spec = ProjectSpec::SMALL;
        let text = level_text(&spec, 1).expect("level");
        let file = SceneFile::from_ron_str(&text).expect("parses");
        assert_eq!(file.entities.len(), spec.entities_per_level);
        let roots = file.entities.iter().filter(|e| e.parent.is_none()).count();
        assert_eq!(roots, spec.roots);
        let guids: std::collections::BTreeSet<_> = file.entities.iter().map(|e| e.guid).collect();
        assert_eq!(guids.len(), spec.entities_per_level, "unique guids");
        assert!(
            file.entities
                .iter()
                .filter_map(|e| e.parent)
                .all(|p| guids.contains(&p)),
            "every parent is in the file"
        );
        // Levels differ by their GUIDs.
        let other = SceneFile::from_ron_str(&level_text(&spec, 0).expect("level 0")).expect("parses");
        assert_ne!(other.entities[0].guid, file.entities[0].guid);
    }

    #[test]
    fn a_root_inside_a_git_checkout_is_refused() {
        let repo = temp("repo");
        std::fs::create_dir_all(repo.join(".git")).expect("fake checkout");
        let err = generate_project(&repo.join("nested/project"), &ProjectSpec::SMALL).expect_err("refused");
        assert_eq!(err.code, SOAK_ROOT_IN_REPO, "{err}");
        assert!(
            !repo.join("nested/project/Regia.toml").exists(),
            "nothing written"
        );
        let _ = std::fs::remove_dir_all(&repo);
    }

    /// Removes a temp directory on drop, including when a test assertion panics.
    struct TempCleanup(PathBuf);

    impl Drop for TempCleanup {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_symlink_into_a_git_checkout_is_refused() {
        let repo = TempCleanup(temp("repo-symlink-target"));
        let outside = TempCleanup(temp("repo-symlink-outside"));
        std::fs::create_dir_all(repo.0.join(".git")).expect("fake checkout");
        let nested = repo.0.join("some/nested");
        std::fs::create_dir_all(&nested).expect("nested dir");

        let via = outside.0.join("via");
        std::os::unix::fs::symlink(&nested, &via).expect("symlink to nested dir");

        // Missing child under a symlink that points into a checkout must be refused with nothing written.
        let child_err =
            generate_project(&via.join("soak"), &ProjectSpec::SMALL).expect_err("symlink child refused");
        assert_eq!(child_err.code, SOAK_ROOT_IN_REPO, "{child_err}");
        assert!(
            !nested.join("soak/Regia.toml").exists(),
            "nothing written under symlink target"
        );
        assert!(
            !nested.join("soak").exists(),
            "no empty directory left inside checkout"
        );

        // The symlink itself as the project root must also be refused without removing its target.
        let direct_err = generate_project(&via, &ProjectSpec::SMALL).expect_err("symlink root refused");
        assert_eq!(direct_err.code, SOAK_ROOT_IN_REPO, "{direct_err}");
        assert!(
            !nested.join("Regia.toml").exists(),
            "nothing written at symlink target"
        );
        assert!(nested.is_dir(), "existing checkout directory preserved");

        // A worktree-style `.git` file is refused through a symlink too.
        let worktree = TempCleanup(temp("repo-worktree-symlink"));
        std::fs::write(worktree.0.join(".git"), b"gitdir: /elsewhere\n").expect("worktree .git file");
        let wt_nested = worktree.0.join("deep/sub");
        std::fs::create_dir_all(&wt_nested).expect("worktree nested dir");
        let via_wt = outside.0.join("via-wt");
        std::os::unix::fs::symlink(&wt_nested, &via_wt).expect("worktree symlink");
        let wt_err = generate_project(&via_wt.join("soak"), &ProjectSpec::SMALL)
            .expect_err("worktree symlink refused");
        assert_eq!(wt_err.code, SOAK_ROOT_IN_REPO, "{wt_err}");
        assert!(
            !wt_nested.join("soak/Regia.toml").exists(),
            "nothing written under worktree symlink target"
        );
    }

    #[test]
    fn a_parent_dir_traversal_into_a_git_checkout_is_refused() {
        let base = TempCleanup(temp("repo-dotdot"));
        let repo = base.0.join("repo");
        let safe = base.0.join("safe");
        std::fs::create_dir_all(repo.join(".git")).expect("fake checkout");
        std::fs::create_dir_all(&safe).expect("safe dir");

        let sneaky = safe
            .join("missing")
            .join("..")
            .join("..")
            .join("repo")
            .join("nested/soak");
        let err = generate_project(&sneaky, &ProjectSpec::SMALL).expect_err("traversal refused");
        assert_eq!(err.code, SOAK_ROOT_IN_REPO, "{err}");
        assert!(
            !repo.join("nested/soak/Regia.toml").exists(),
            "nothing written via parent traversal"
        );
        assert!(
            !repo.join("nested/soak").exists(),
            "no empty directory left inside checkout"
        );
        assert!(
            !safe.join("missing").exists(),
            "temporary traversal parent cleaned up"
        );
    }

    #[test]
    fn a_parent_dir_detour_through_a_git_checkout_is_refused() {
        // Case 1: `safe` does not exist yet; path enters `repo/scratch` via `..` then exits back to `safe/project`.
        let base = TempCleanup(temp("repo-dotdot-detour"));
        let repo = base.0.join("repo");
        let safe = base.0.join("safe");
        std::fs::create_dir_all(repo.join(".git")).expect("fake checkout");

        let detour = safe
            .join("missing")
            .join("..")
            .join("..")
            .join("repo")
            .join("scratch")
            .join("..")
            .join("..")
            .join("safe")
            .join("project");
        let err = generate_project(&detour, &ProjectSpec::SMALL).expect_err("detour refused");
        assert_eq!(err.code, SOAK_ROOT_IN_REPO, "{err}");
        assert!(
            !repo.join("scratch").exists(),
            "no empty directory left inside checkout"
        );
        assert!(
            !safe.join("project/Regia.toml").exists(),
            "nothing written at detour target"
        );
        assert!(!safe.exists(), "temporary safe/missing parents cleaned up");
        let repo_entries: Vec<_> = std::fs::read_dir(&repo)
            .expect("read repo")
            .map(|e| e.expect("entry").file_name())
            .collect();
        assert_eq!(repo_entries, vec![std::ffi::OsString::from(".git")]);

        // Case 2: `safe` already exists; detour must still refuse and preserve pre-existing `safe`.
        std::fs::create_dir_all(&safe).expect("pre-existing safe");
        let err2 =
            generate_project(&detour, &ProjectSpec::SMALL).expect_err("detour refused (existing safe)");
        assert_eq!(err2.code, SOAK_ROOT_IN_REPO, "{err2}");
        assert!(
            !repo.join("scratch").exists(),
            "no empty directory left inside checkout (existing safe)"
        );
        assert!(
            !safe.join("missing").exists(),
            "temporary missing parent cleaned up"
        );
        assert!(!safe.join("project").exists(), "temporary project dir cleaned up");
        assert!(safe.is_dir(), "pre-existing safe directory preserved");
    }

    #[test]
    fn a_mid_create_io_error_rolls_back_created_directories() {
        let base = TempCleanup(temp("repo-mid-create-err"));
        let repo = base.0.join("repo");
        let safe = base.0.join("safe");
        std::fs::create_dir_all(repo.join(".git")).expect("fake checkout");
        std::fs::create_dir_all(&safe).expect("safe dir");
        let blocker = safe.join("blocker");
        std::fs::write(&blocker, b"not a directory").expect("blocker file");

        let blocked = safe
            .join("missing")
            .join("..")
            .join("..")
            .join("repo")
            .join("scratch")
            .join("..")
            .join("..")
            .join("safe")
            .join("blocker")
            .join("project");
        let err = generate_project(&blocked, &ProjectSpec::SMALL).expect_err("blocked create refused");
        assert!(
            err.code == SOAK_IO || err.code == SOAK_ROOT_IN_REPO,
            "expected soak_io or soak_root_in_repo, got {err}"
        );
        assert!(
            !repo.join("scratch").exists(),
            "mid-create error must not leave scratch directory inside checkout"
        );
        assert!(
            !safe.join("missing").exists(),
            "mid-create error must clean up temporary traversal parent"
        );
        assert!(blocker.is_file(), "existing blocker file preserved");
        let repo_entries: Vec<_> = std::fs::read_dir(&repo)
            .expect("read repo")
            .map(|e| e.expect("entry").file_name())
            .collect();
        assert_eq!(repo_entries, vec![std::ffi::OsString::from(".git")]);
    }

    #[test]
    fn the_command_list_is_fixed_and_ends_with_shutdown() {
        let dir = temp("list");
        let project = generate_project(&dir, &ProjectSpec::SMALL).expect("generate");
        let a = command_list(&project);
        let b = command_list(&project);
        assert_eq!(a, b, "the same list every time");
        assert_eq!(a.len(), 4 + 13 * ProjectSpec::SMALL.levels + 3);
        assert_eq!(a.last().map(SoakStep::label).as_deref(), Some("agent.shutdown"));
        assert!(
            a.iter().all(|s| matches!(s, SoakStep::Call { .. })),
            "no planted faults"
        );
        let opens = a.iter().filter(|s| s.label() == "editor.open_level").count();
        assert_eq!(opens, ProjectSpec::SMALL.levels, "every level is opened");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_report_passes_only_with_every_counter_at_zero() {
        let clean = SoakReport {
            planned: 3,
            steps_run: 3,
            ok: 3,
            launches: 1,
            exit_code: Some(0),
            ..SoakReport::default()
        };
        assert!(clean.passed());
        assert_eq!(clean.to_json()["passed"], true);
        for broken in [
            SoakReport {
                crashes: 1,
                ..clean.clone()
            },
            SoakReport {
                internal_errors: 1,
                ..clean.clone()
            },
            SoakReport {
                logged_panics: 1,
                ..clean.clone()
            },
            SoakReport {
                steps_run: 2,
                ..clean.clone()
            },
            SoakReport {
                aborted: Some("x".into()),
                ..clean.clone()
            },
            SoakReport {
                errors: BTreeMap::from([("bad_params".to_string(), 1)]),
                ..clean.clone()
            },
        ] {
            assert!(!broken.passed(), "{broken:?}");
        }
    }

    #[test]
    fn a_missing_editor_aborts_with_the_start_code() {
        let dir = temp("missing");
        let project = generate_project(&dir, &ProjectSpec::SMALL).expect("generate");
        let report = run(
            &project,
            &command_list(&project),
            &SoakOptions::new(dir.join("no-such-editor")),
        );
        assert_eq!(report.launches, 1);
        assert!(
            report
                .aborted
                .as_deref()
                .is_some_and(|a| a.contains(SOAK_EDITOR_START)),
            "{report:?}"
        );
        assert!(!report.passed());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
