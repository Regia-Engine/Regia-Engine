// SPDX-License-Identifier: MPL-2.0
//! The Logic Graph's binding catalog (LOG-11, KI-ED-077, ADR-13127): the task paths, event names
//! and variables an event or action node is bound to by picking from a list instead of typing RON.
//!
//! Task paths come from the built-in `logic::*` tasks, the sequencer and audio integration actions,
//! the engine's other tasks (`regia_ai::logic::ENGINE_TASKS`: the AI plugin's move leaf, the
//! bridge's Lua and match-rules tasks), the editor world's `BtTaskRegistry`, and a scan of the game
//! crate (`<project>/game`): a `#[derive(…BtTask…)]` type is `<crate>::<module>::<Type>` (the
//! derive's `type_name` path), and a string literal with `::` on a `register_factory(` or
//! `mark_presentation(` line is a path as written. Event names come
//! from the open graph, the project's other `.logic.ron` files (events they receive or emit) and
//! the game code's literal inbox pushes. Variables are the open graph's (the Variables list).
//!
//! The scan runs when the panel or an agent method first needs the catalog and again on Rescan
//! (`editor.logic_binding_catalog { refresh: true }`), never per frame; a file whose bytes did not
//! change keeps what it gave last time. Once a game crate was found the task list is complete
//! enough to be checked against: an action naming a task path outside it is an `unknown_task`
//! error ([`super::diagnose`]). Without a game crate an unknown task stays a warning.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use regia_ai::logic::{BUILTIN_TASKS, Binding, ENGINE_TASKS, INTEGRATION_ACTIONS, LogicEvent};
use regia_ai::logic_edit::{LogicGraphDoc, LogicNodeKind};
use regia_ai::state_tree::Literal;
use regia_ecs::prelude::*;

use super::variables::{VarScope, VarType};

/// Where a catalog task path was found.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum TaskSource {
    /// A built-in `logic::*` task.
    Builtin,
    /// A sequencer or audio integration action.
    Integration,
    /// A bridge task (Lua call, match rules).
    Engine,
    /// The editor world's task registry.
    Registry,
    /// The game crate's code.
    Code,
}

impl TaskSource {
    /// `builtin`, `integration`, `engine`, `registry` or `code`.
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::Builtin => "builtin",
            Self::Integration => "integration",
            Self::Engine => "engine",
            Self::Registry => "registry",
            Self::Code => "code",
        }
    }
}

/// One task path an action may name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CatalogTask {
    /// The task path (`logic::EmitEvent`, `my_game::doors::OpenDoor`).
    pub path: String,
    /// Where it was found.
    pub source: TaskSource,
    /// The code file that declares it (code tasks).
    pub file: Option<PathBuf>,
    /// The line in that file (1-based).
    pub line: Option<usize>,
}

/// The project's game crate: `<project>/game` with its package name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GameCrate {
    /// The crate directory (holds `Cargo.toml` and `src/`).
    pub dir: PathBuf,
    /// The crate name as Rust paths spell it (`-` becomes `_`).
    pub name: String,
}

/// What one scanned file declared.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct FileFacts {
    /// Task paths and their lines.
    tasks: Vec<(String, usize)>,
    /// Event names.
    events: Vec<String>,
}

/// The binding catalog (an editor world resource; built by [`ensure`] and [`refresh`]).
#[derive(Resource, Debug, Default)]
pub struct LogicBindingCatalog {
    /// Every known task path, by path.
    pub tasks: BTreeMap<String, CatalogTask>,
    /// Event names found in the project (the open graph's are added by [`event_names`]).
    pub events: BTreeSet<String>,
    /// The game crate, when the project has one.
    pub game_crate: Option<GameCrate>,
    /// Per scanned file: its content hash and what it declared.
    files: BTreeMap<PathBuf, (u64, Arc<FileFacts>)>,
    /// Scans run so far.
    pub scans: u64,
    /// Files read and parsed so far (an unchanged file is not parsed again).
    pub parsed: u64,
    /// Files the last scan looked at.
    pub files_scanned: usize,
    /// Bumped whenever a scan changed the task list (issue caches key on it).
    pub revision: u64,
}

/// The game crate of the project at `root`: `<root>/game/Cargo.toml` and its `[package] name`.
#[must_use]
pub fn game_crate(root: &Path) -> Option<GameCrate> {
    let dir = root.join("game");
    let text = std::fs::read_to_string(dir.join("Cargo.toml")).ok()?;
    let name = package_name(&text)?;
    Some(GameCrate {
        dir,
        name: name.replace('-', "_"),
    })
}

/// The `name` of a `Cargo.toml`'s `[package]` table (a line `name = "…"` inside it).
fn package_name(toml: &str) -> Option<String> {
    let mut in_package = false;
    for line in toml.lines() {
        let line = line.trim();
        if line.starts_with('[') {
            in_package = line == "[package]";
            continue;
        }
        if in_package
            && let Some(rest) = line.strip_prefix("name")
            && let Some(value) = rest.trim_start().strip_prefix('=')
        {
            let value = value.trim().trim_matches('"');
            return (!value.is_empty()).then(|| value.to_string());
        }
    }
    None
}

/// The module path of `file` under the crate's `src` directory: `lib.rs` and `main.rs` are the
/// crate root, `a/mod.rs` is `a`, `a/b.rs` is `a::b`.
fn module_of(src: &Path, file: &Path) -> Vec<String> {
    let Ok(rel) = file.strip_prefix(src) else {
        return Vec::new();
    };
    let mut parts: Vec<String> = rel
        .components()
        .map(|c| c.as_os_str().to_string_lossy().into_owned())
        .collect();
    if let Some(last) = parts.pop() {
        let stem = last.strip_suffix(".rs").unwrap_or(&last).to_string();
        if !(parts.is_empty() && (stem == "lib" || stem == "main")) && stem != "mod" {
            parts.push(stem);
        }
    }
    parts
}

/// The identifier a `struct` or `enum` line declares (`pub struct Open;` gives `Open`).
fn declared_type(line: &str) -> Option<&str> {
    let mut words = line.split_whitespace();
    let mut word = words.next()?;
    if word == "pub" || word.starts_with("pub(") {
        word = words.next()?;
    }
    if word != "struct" && word != "enum" {
        return None;
    }
    let rest = words.next()?;
    let end = rest
        .find(|c: char| !(c.is_alphanumeric() || c == '_'))
        .unwrap_or(rest.len());
    (end > 0).then(|| &rest[..end])
}

/// What a game-code file declares: derived tasks (by module path), task paths registered by a
/// literal, and events pushed into a logic inbox by a literal name.
fn code_facts(text: &str, crate_name: &str, module: &[String]) -> FileFacts {
    let mut out = FileFacts::default();
    let prefix: String = std::iter::once(crate_name.to_string())
        .chain(module.iter().cloned())
        .collect::<Vec<_>>()
        .join("::");
    let mut derived = false;
    for (i, line) in text.lines().enumerate() {
        let trimmed = line.trim();
        if trimmed.starts_with("#[derive(") && trimmed.contains("BtTask") {
            derived = true;
            continue;
        }
        if derived {
            if trimmed.starts_with("#[") || trimmed.starts_with("///") || trimmed.starts_with("//") {
                continue;
            }
            if let Some(name) = declared_type(trimmed) {
                out.tasks.push((format!("{prefix}::{name}"), i + 1));
            }
            derived = false;
        }
        if trimmed.contains("register_factory(") || trimmed.contains("mark_presentation(") {
            for literal in super::usages::string_literals(trimmed) {
                if literal.contains("::") && !literal.contains(char::is_whitespace) {
                    out.tasks.push((literal.to_string(), i + 1));
                }
            }
        }
        out.events.extend(super::usages::code_event_names(line));
    }
    out
}

/// The event names a logic graph receives (`EntityEvent`) or sends (`logic::EmitEvent` with a
/// literal name).
fn graph_events(doc: &LogicGraphDoc, out: &mut BTreeSet<String>) {
    for node in doc.nodes.values() {
        match &node.kind {
            LogicNodeKind::Event {
                event: LogicEvent::EntityEvent(name),
                ..
            } if !name.is_empty() => {
                out.insert(name.clone());
            }
            LogicNodeKind::Action { task, set } if task == "logic::EmitEvent" => {
                if let Some(Binding::Literal(Literal::String(name))) = set.get("event")
                    && !name.is_empty()
                {
                    out.insert(name.clone());
                }
            }
            _ => {}
        }
    }
}

impl LogicBindingCatalog {
    /// Rebuilds the catalog for the project at `root`: the fixed task lists, `registry`'s paths, the
    /// game crate's code and the project's `.logic.ron` files (a file whose bytes are unchanged
    /// since the last scan is not parsed again). Unreadable files are skipped. The project files are
    /// read only when `root` is a project (`Regia.toml` or a game crate), so an editor started
    /// outside one does not walk an unrelated tree.
    pub fn scan(&mut self, root: &Path, registry: Option<&regia_ai::BtTaskRegistry>) {
        let _span = tracing::info_span!(target: "regia_editor", "logic_binding_catalog_scan").entered();
        let before: BTreeSet<String> = self.tasks.keys().cloned().collect();
        let mut tasks = BTreeMap::new();
        let mut add = |path: &str, source: TaskSource, file: Option<&Path>, line: Option<usize>| {
            tasks.entry(path.to_string()).or_insert_with(|| CatalogTask {
                path: path.to_string(),
                source,
                file: file.map(Path::to_path_buf),
                line,
            });
        };
        for path in BUILTIN_TASKS {
            add(path, TaskSource::Builtin, None, None);
        }
        for template in &INTEGRATION_ACTIONS {
            add(template.task, TaskSource::Integration, None, None);
        }
        for (path, _) in ENGINE_TASKS {
            add(path, TaskSource::Engine, None, None);
        }
        if let Some(registry) = registry {
            for path in registry.task_paths() {
                add(path, TaskSource::Registry, None, None);
            }
        }
        self.game_crate = game_crate(root);
        let mut events = BTreeSet::new();
        let mut fresh = BTreeMap::new();
        let mut parsed = 0u64;
        let is_project = self.game_crate.is_some() || root.join("Regia.toml").is_file();
        let mut files = Vec::new();
        if let Some(game) = &self.game_crate {
            files.extend(crate::matgraph_editor::usages::project_files(
                &game.dir.join("src"),
                &[".rs"],
            ));
        }
        if is_project {
            files.extend(crate::matgraph_editor::usages::project_files(
                root,
                &[".logic.ron"],
            ));
        }
        for path in files {
            let Ok(bytes) = std::fs::read(&path) else {
                continue;
            };
            let hash = super::usages::content_hash(&bytes);
            let facts = match self.files.get(&path) {
                Some((h, facts)) if *h == hash => facts.clone(),
                _ => {
                    parsed += 1;
                    let text = String::from_utf8_lossy(&bytes);
                    Arc::new(match &self.game_crate {
                        Some(game) if path.extension().is_some_and(|e| e == "rs") => {
                            let src = game.dir.join("src");
                            code_facts(&text, &game.name, &module_of(&src, &path))
                        }
                        _ => {
                            let mut names = BTreeSet::new();
                            if let Ok(doc) = LogicGraphDoc::from_ron(&text, &BTreeMap::new()) {
                                graph_events(&doc, &mut names);
                            }
                            FileFacts {
                                tasks: Vec::new(),
                                events: names.into_iter().collect(),
                            }
                        }
                    })
                }
            };
            for (task, line) in &facts.tasks {
                add(task, TaskSource::Code, Some(&path), Some(*line));
            }
            events.extend(facts.events.iter().cloned());
            fresh.insert(path, (hash, facts));
        }
        self.files_scanned = fresh.len();
        self.files = fresh;
        self.parsed += parsed;
        self.scans += 1;
        self.events = events;
        if before != tasks.keys().cloned().collect::<BTreeSet<_>>() || self.scans == 1 {
            self.revision += 1;
        }
        self.tasks = tasks;
    }

    /// Whether the task list is complete enough to check actions against (a game crate was
    /// found: its tasks were scanned).
    #[must_use]
    pub fn authoritative(&self) -> bool {
        self.game_crate.is_some()
    }

    /// Every known task path.
    #[must_use]
    pub fn known_tasks(&self) -> BTreeSet<String> {
        self.tasks.keys().cloned().collect()
    }

    /// Adds a task path the editor just wrote (a new handler) without a rescan.
    pub fn add_code_task(&mut self, path: &str, file: &Path, line: usize) {
        self.tasks.insert(
            path.to_string(),
            CatalogTask {
                path: path.to_string(),
                source: TaskSource::Code,
                file: Some(file.to_path_buf()),
                line: Some(line),
            },
        );
        self.revision += 1;
    }
}

/// Rescans the catalog now (the panel's Rescan, `editor.logic_binding_catalog { refresh: true }`).
/// When the task list changed, the open graph's cached issues are dropped so they are checked
/// against it again.
pub fn refresh(world: &mut World) {
    let root = crate::agent_ext::agent_root(world);
    let mut catalog = world.remove_resource::<LogicBindingCatalog>().unwrap_or_default();
    let before = catalog.revision;
    catalog.scan(&root, world.get_resource::<regia_ai::BtTaskRegistry>());
    let changed = catalog.revision != before;
    world.insert_resource(catalog);
    if changed {
        forget_issues(world);
    }
}

/// Drops the open graph's cached issues (the panel's and the Problems panel's), so the next read
/// validates against the current catalog.
pub fn forget_issues(world: &mut World) {
    if let Some(mut editor) = world.get_resource_mut::<super::LogicEditor>() {
        editor.problems = None;
        editor.ui.forget_issues();
    }
}

/// Builds the catalog when the world has none yet (the panel's first draw, the first agent call).
pub fn ensure(world: &mut World) {
    if !world.contains_resource::<LogicBindingCatalog>() {
        refresh(world);
    }
}

/// The task paths an action may name, in palette order: built-ins, integration actions, then the
/// rest sorted. Empty when no catalog was built.
#[must_use]
pub fn catalog_task_paths(world: &World) -> Vec<String> {
    world
        .get_resource::<LogicBindingCatalog>()
        .map(|c| {
            let mut tasks: Vec<&CatalogTask> = c.tasks.values().collect();
            tasks.sort_by(|a, b| (a.source, &a.path).cmp(&(b.source, &b.path)));
            tasks.into_iter().map(|t| t.path.clone()).collect()
        })
        .unwrap_or_default()
}

/// The event names to offer for `doc`: the catalog's and the graph's own, sorted.
#[must_use]
pub fn event_names(catalog: Option<&LogicBindingCatalog>, doc: &LogicGraphDoc) -> Vec<String> {
    let mut names = catalog.map(|c| c.events.clone()).unwrap_or_default();
    graph_events(doc, &mut names);
    names.into_iter().collect()
}

/// A variable a binding may read: its full key and its type (`None`: an entity key used without a
/// declared default, so its type is not known).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BindingVariable {
    /// The key as a binding names it (`local/x`, `world/board/x`, `x`).
    pub key: String,
    /// Its type, when declared.
    pub ty: Option<VarType>,
    /// Its scope.
    pub scope: VarScope,
}

impl BindingVariable {
    /// The picker's text: `local/health (int)`, `target (any)`.
    #[must_use]
    pub fn label(&self) -> String {
        format!("{} ({})", self.key, self.ty.map_or("any", VarType::name))
    }
}

/// The variables of `doc` a binding may read: locals, declared world variables and entity keys
/// (a plain world board is a store, not a value, and is left out).
#[must_use]
pub fn variables(doc: &LogicGraphDoc) -> Vec<BindingVariable> {
    super::variables::rows(doc)
        .into_iter()
        .filter_map(|row| {
            let key = match row.scope {
                VarScope::Local => format!("local/{}", row.name),
                VarScope::World if row.name.contains('/') => format!("world/{}", row.name),
                VarScope::World => return None,
                VarScope::Entity => row.name.clone(),
            };
            Some(BindingVariable {
                key,
                ty: row.default.as_ref().map(VarType::of),
                scope: row.scope,
            })
        })
        .collect()
}

/// What a task parameter holds, which steers its picker.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ParamKind {
    /// A blackboard key name (a literal string naming a variable).
    Key,
    /// An event name.
    Event,
    /// An entity value: a variable holding an entity.
    Entity,
    /// One of a fixed set of words.
    Choice(&'static [&'static str]),
    /// An asset path (a literal string).
    Asset,
    /// Any value.
    Any,
}

impl ParamKind {
    /// `key`, `event`, `entity`, `choice`, `asset` or `any`.
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::Key => "key",
            Self::Event => "event",
            Self::Entity => "entity",
            Self::Choice(_) => "choice",
            Self::Asset => "asset",
            Self::Any => "any",
        }
    }
}

/// One parameter a task takes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TaskParam {
    /// The `set` key.
    pub name: &'static str,
    /// What it holds.
    pub kind: ParamKind,
    /// Whether the task refuses to compile without it.
    pub required: bool,
}

const fn param(name: &'static str, kind: ParamKind, required: bool) -> TaskParam {
    TaskParam { name, kind, required }
}

/// The parameters `task` is known to take: the built-ins' (as their compiler checks them), the
/// integration actions' and the bridge tasks'. A game task's parameters are whatever its code
/// reads from the blackboard, so none are listed for it.
#[must_use]
pub fn task_params(task: &str) -> Vec<TaskParam> {
    match task {
        "logic::SetBlackboard" => vec![
            param("key", ParamKind::Key, true),
            param("op", ParamKind::Choice(&["set", "increment", "append"]), false),
            param("value", ParamKind::Any, true),
        ],
        "logic::EmitEvent" => vec![
            param("event", ParamKind::Event, true),
            param("target", ParamKind::Entity, false),
        ],
        "logic::EnableEntity" | "logic::DisableEntity" => vec![param("target", ParamKind::Entity, false)],
        "logic::PlaySequence" => vec![
            param("sequence", ParamKind::Asset, true),
            param("target", ParamKind::Entity, false),
            param("bind", ParamKind::Any, false),
        ],
        "logic::StopSequence" => vec![param("sequence", ParamKind::Asset, false)],
        // The scene entity reference action (ADR-14363): the GUID text and the entity key it fills.
        regia_ai::logic::RESOLVE_ENTITY_TASK => vec![
            param("guid", ParamKind::Any, true),
            param("into", ParamKind::Key, true),
        ],
        "logic::PlayCue" => vec![
            param("cue", ParamKind::Asset, true),
            param("target", ParamKind::Entity, false),
            param("at", ParamKind::Any, false),
        ],
        "logic::SetEffectInput" => vec![
            param("input", ParamKind::Any, true),
            param("value", ParamKind::Any, true),
            param("blend_s", ParamKind::Any, false),
            param("target", ParamKind::Entity, false),
        ],
        "logic::ClearEffectInput" => vec![
            param("input", ParamKind::Any, true),
            param("target", ParamKind::Entity, false),
        ],
        _ => ENGINE_TASKS
            .iter()
            .find(|(path, _)| *path == task)
            .map(|(_, names)| {
                names
                    .iter()
                    .map(|name| {
                        let kind = if *name == "entity" {
                            ParamKind::Entity
                        } else {
                            ParamKind::Any
                        };
                        param(name, kind, false)
                    })
                    .collect()
            })
            .unwrap_or_default(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn module_paths_follow_the_file_layout() {
        let src = Path::new("/p/game/src");
        assert!(module_of(src, &src.join("lib.rs")).is_empty());
        assert!(module_of(src, &src.join("main.rs")).is_empty());
        assert_eq!(module_of(src, &src.join("doors.rs")), ["doors"]);
        assert_eq!(module_of(src, &src.join("ai/mod.rs")), ["ai"]);
        assert_eq!(module_of(src, &src.join("ai/lib.rs")), ["ai", "lib"]);
        assert_eq!(module_of(src, &src.join("ai/chase.rs")), ["ai", "chase"]);
    }

    #[test]
    fn package_names_come_from_the_package_table() {
        let toml = "[workspace]\nname = \"no\"\n[package]\nversion = \"1\"\nname = \"my-game\"\n";
        assert_eq!(package_name(toml).as_deref(), Some("my-game"));
        assert_eq!(package_name("[package]\nversion = \"1\"\n"), None);
    }

    #[test]
    fn code_facts_find_derived_and_registered_tasks_and_pushed_events() {
        let code = "\
#[derive(Default, regia_ai::BtTask)]
/// Opens it.
pub struct OpenDoor;
#[derive(Debug)]
pub struct NotATask;
#[derive(BtTask, Default)]
#[repr(u8)]
enum Mode { A }
fn build(r: &mut BtTaskRegistry) {
    r.register_factory(\"game::Custom\", || Box::new(OpenDoor));
    r.mark_presentation(\"game::Custom\");
    r.register_factory(name, || Box::new(OpenDoor));
    inbox.push(\"door_opened\");
}
";
        let facts = code_facts(code, "my_game", &["doors".to_string()]);
        assert_eq!(
            facts.tasks,
            vec![
                ("my_game::doors::OpenDoor".to_string(), 3),
                ("my_game::doors::Mode".to_string(), 8),
                ("game::Custom".to_string(), 10),
                ("game::Custom".to_string(), 11),
            ]
        );
        assert_eq!(facts.events, vec!["door_opened".to_string()]);
    }

    #[test]
    fn the_builtin_parameters_match_what_their_compiler_takes() {
        let names: Vec<&str> = task_params("logic::SetBlackboard")
            .iter()
            .map(|p| p.name)
            .collect();
        assert_eq!(names, ["key", "op", "value"]);
        assert_eq!(task_params("logic::EmitEvent")[0].kind, ParamKind::Event);
        assert_eq!(task_params("logic::EnableEntity")[0].kind, ParamKind::Entity);
        let lua: Vec<&str> = task_params("logic::CallLua").iter().map(|p| p.name).collect();
        assert_eq!(lua, ["mod", "function"]);
        assert!(task_params("game::Anything").is_empty());
    }
}
