// SPDX-License-Identifier: MPL-2.0
//! New handler (COD-03, ADR-13127): writes a logic task stub into the game crate, points an action
//! node at it and opens the external code editor on the stub's body.
//!
//! The stubs live in `game/src/logic_handlers.rs`: a `register` function (each new handler adds one
//! `register_factory` line above the `// REGIA:LOGIC_HANDLERS` marker) and one unit type per handler
//! implementing `BtTask` through `regia::ai` (the derive needs a direct `regia_ai` dependency that a
//! new project does not have). The file becomes a module of `lib.rs` (or `main.rs`) on first use.
//! The game calls `logic_handlers::register` from its plugin; the reply's `wired` says whether any
//! game file does yet.
//!
//! The document change (the action's task) is one `SetTask`, one undo step. Undo does not delete
//! the stub: the code is the user's from the moment it is written, and the editor never edits game
//! code again after that (ADR-7752: no in-editor code editing).

use std::path::{Path, PathBuf};

use regia_ai::logic_edit::{LogicNodeKind, LogicOp, NodeId};
use regia_ecs::prelude::*;

use super::LogicEditor;
use super::bindings::{self, LogicBindingCatalog};

/// The marker the handler registrations are inserted above.
pub const HANDLERS_MARKER: &str = "// REGIA:LOGIC_HANDLERS";

/// The module (and file stem) the stubs are written to.
pub const HANDLERS_MODULE: &str = "logic_handlers";

/// What New handler is asked to do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HandlerRequest {
    /// The action node to point at the new task.
    pub node: NodeId,
    /// The handler's type name (`OpenDoor`).
    pub name: String,
    /// Open the code editor at the stub.
    pub open: bool,
    /// Answer what would be written without writing or editing.
    pub dry_run: bool,
}

/// What New handler did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HandlerOutcome {
    /// The task path the action now names (`my_game::logic_handlers::OpenDoor`).
    pub task: String,
    /// The handlers file.
    pub path: PathBuf,
    /// The stub's body line (1-based), where the editor opens.
    pub line: usize,
    /// Whether the handlers file was created (it did not exist).
    pub created_file: bool,
    /// Whether `mod logic_handlers;` was added to the crate root.
    pub module_added: bool,
    /// Whether a game source file calls `logic_handlers::register(`.
    pub wired: bool,
    /// Whether the code editor was started.
    pub opened: bool,
    /// The code editor command (when one was resolved).
    pub command: Option<Vec<String>>,
    /// Why the code editor did not open (when asked to and it did not).
    pub open_error: Option<String>,
    /// The new handlers file text.
    pub text: String,
}

/// A refusal: a stable reason and a sentence.
pub type HandlerError = (&'static str, String);

/// Whether `name` is a type name New handler accepts: an ASCII capital, then letters, digits or
/// `_`, and not `Self`.
#[must_use]
pub fn valid_handler_name(name: &str) -> bool {
    let mut chars = name.chars();
    chars.next().is_some_and(|c| c.is_ascii_uppercase())
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
        && name != "Self"
}

/// Whether `text` declares a `struct` or `enum` named `name`.
fn declares(text: &str, name: &str) -> bool {
    ["struct ", "enum "].iter().any(|kw| {
        let needle = format!("{kw}{name}");
        text.match_indices(&needle).any(|(at, _)| {
            text[at + needle.len()..]
                .chars()
                .next()
                .is_none_or(|c| !(c.is_alphanumeric() || c == '_'))
        })
    })
}

/// The handlers file's text for a new project (`register` with only the marker).
fn new_file_text() -> String {
    format!(
        "//! Logic task handlers written by the editor's New handler.\n\
         //!\n\
         //! Call `{HANDLERS_MODULE}::register(&mut registry)` from the game plugin's `build` with the\n\
         //! app's `BtTaskRegistry` resource, so logic graphs can run these tasks.\n\
         \n\
         use regia::ai::{{BtContext, BtStatus, BtTask, BtTaskRegistry}};\n\
         \n\
         /// Registers this file's handlers.\n\
         pub fn register(registry: &mut BtTaskRegistry) {{\n\
         \x20   {HANDLERS_MARKER}\n\
         }}\n"
    )
}

/// `existing` (or a new handlers file) with handler `name` added: its registration above the
/// marker and its type at the end. Returns the text and the 1-based line of the stub's body.
///
/// # Errors
/// `handler_exists` when the file already declares `name`; `write_failed` when the file has no
/// marker to register at.
pub fn handler_file_text(
    existing: Option<&str>,
    crate_name: &str,
    name: &str,
) -> Result<(String, usize), HandlerError> {
    let mut text = existing.map_or_else(new_file_text, str::to_string);
    if declares(&text, name) {
        return Err((
            "handler_exists",
            format!("{HANDLERS_MODULE}.rs already declares `{name}`"),
        ));
    }
    let Some(at) = text.find(HANDLERS_MARKER) else {
        return Err((
            "write_failed",
            format!("{HANDLERS_MODULE}.rs has no `{HANDLERS_MARKER}` marker to register `{name}` at"),
        ));
    };
    let line_start = text[..at].rfind('\n').map_or(0, |n| n + 1);
    let indent = text[line_start..at].to_string();
    let registration = format!(
        "registry.register_factory(\"{crate_name}::{HANDLERS_MODULE}::{name}\", || Box::new({name}));\n{indent}"
    );
    text.insert_str(at, &registration);
    if !text.ends_with('\n') {
        text.push('\n');
    }
    let head = format!(
        "\n/// The `{name}` logic task.\n\
         #[derive(Debug, Default)]\n\
         pub struct {name};\n\
         \n\
         impl BtTask for {name} {{\n\
         \x20   fn tick(&mut self, _ctx: &mut BtContext<'_>) -> BtStatus {{\n"
    );
    let line = text.lines().count() + head.lines().count() + 1;
    text.push_str(&head);
    text.push_str("        BtStatus::Success\n    }\n}\n");
    Ok((text, line))
}

/// `root` (a `lib.rs` or `main.rs`) with `pub mod logic_handlers;` added above the scripts marker
/// (or at the end), or `None` when it already has the module.
#[must_use]
pub fn root_with_module(root: &str) -> Option<String> {
    if root.lines().any(|l| {
        let l = l.trim();
        l == format!("mod {HANDLERS_MODULE};") || l == format!("pub mod {HANDLERS_MODULE};")
    }) {
        return None;
    }
    let line = format!("pub mod {HANDLERS_MODULE};\n");
    let marker = [
        regia_core::brand::SCRIPTS_MARKER,
        regia_core::brand::LEGACY_SCRIPTS_MARKER,
    ]
    .into_iter()
    .find(|m| root.contains(m));
    Some(match marker {
        Some(m) => root.replacen(m, &format!("{line}{m}"), 1),
        None if root.is_empty() || root.ends_with('\n') => format!("{root}{line}"),
        None => format!("{root}\n{line}"),
    })
}

/// Whether a `.rs` file under `src` calls `logic_handlers::register(` on a line that is not a
/// comment (the handlers file's own doc comment names the call).
fn wired(src: &Path) -> bool {
    let call = format!("{HANDLERS_MODULE}::register(");
    crate::matgraph_editor::usages::project_files(src, &[".rs"])
        .iter()
        .any(|p| {
            regia_agent::confined_fs::read_to_string(p).is_ok_and(|t| {
                t.lines()
                    .any(|l| !l.trim_start().starts_with("//") && l.contains(&call))
            })
        })
}

/// New handler: checks the request, writes the stub and the module line, sets the action's task
/// (one undo step), adds the task to the binding catalog and opens the code editor at the stub
/// (a failure to open is reported in the outcome, not as an error).
///
/// # Errors
/// `bad_name`, `unknown_node`, `not_an_action`, `no_game_crate`, `handler_exists` or
/// `write_failed`.
pub fn new_handler(world: &mut World, request: &HandlerRequest) -> Result<HandlerOutcome, HandlerError> {
    let _span = tracing::info_span!(target: "regia_editor", "logic_new_handler").entered();
    let name = request.name.trim();
    if !valid_handler_name(name) {
        return Err((
            "bad_name",
            format!("`{name}` is not a type name (a capital letter, then letters, digits or `_`)"),
        ));
    }
    match world
        .get_resource::<LogicEditor>()
        .and_then(|e| e.doc.nodes.get(&request.node))
    {
        None => return Err(("unknown_node", format!("no node {}", request.node))),
        Some(n) if !matches!(n.kind, LogicNodeKind::Action { .. }) => {
            return Err((
                "not_an_action",
                format!(
                    "node {} is a {} node; a handler is an action's task",
                    request.node,
                    n.kind.name()
                ),
            ));
        }
        Some(_) => {}
    }
    let root = crate::agent_ext::agent_root(world);
    let Some(game) = bindings::game_crate(&root) else {
        return Err((
            "no_game_crate",
            format!("{} has no game crate (game/Cargo.toml)", root.display()),
        ));
    };
    let src = game.dir.join("src");
    let crate_root = ["lib.rs", "main.rs"]
        .into_iter()
        .map(|f| src.join(f))
        .find(|p| p.is_file())
        .ok_or_else(|| {
            (
                "no_game_crate",
                format!("{} has no lib.rs or main.rs", src.display()),
            )
        })?;
    let path = src.join(format!("{HANDLERS_MODULE}.rs"));
    let existing = match regia_agent::confined_fs::read_to_string(&path) {
        Ok(text) => Some(text),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(("write_failed", format!("cannot read {}: {e}", path.display()))),
    };
    let task = format!("{}::{HANDLERS_MODULE}::{name}", game.name);
    if world.get_resource::<LogicBindingCatalog>().is_some_and(|c| {
        c.tasks
            .get(&task)
            .is_some_and(|t| t.file.as_deref() != Some(path.as_path()))
    }) {
        return Err(("handler_exists", format!("the task `{task}` is already declared")));
    }
    let (text, line) = handler_file_text(existing.as_deref(), &game.name, name)?;
    let root_text = regia_agent::confined_fs::read_to_string(&crate_root).map_err(|e| {
        (
            "write_failed",
            format!("cannot read {}: {e}", crate_root.display()),
        )
    })?;
    let new_root = root_with_module(&root_text);
    let mut outcome = HandlerOutcome {
        task: task.clone(),
        path: path.clone(),
        line,
        created_file: existing.is_none(),
        module_added: new_root.is_some(),
        wired: false,
        opened: false,
        command: None,
        open_error: None,
        text: text.clone(),
    };
    if request.dry_run {
        outcome.wired = wired(&src);
        return Ok(outcome);
    }
    crate::atomic_write::write_atomic(&path, text.as_bytes()).map_err(|e| ("write_failed", e))?;
    if let Some(new_root) = &new_root {
        crate::atomic_write::write_atomic(&crate_root, new_root.as_bytes())
            .map_err(|e| ("write_failed", e))?;
    }
    tracing::info!(target: "regia_editor", "wrote logic handler {task} to {}", path.display());
    bindings::ensure(world);
    if let Some(mut catalog) = world.get_resource_mut::<LogicBindingCatalog>() {
        catalog.add_code_task(&task, &path, line);
    }
    bindings::forget_issues(world);
    super::edit(
        world,
        "new handler",
        None,
        &[LogicOp::SetTask {
            node: request.node,
            task: task.clone(),
        }],
    )
    .map_err(|e| (e.error.code, e.error.message))?;
    outcome.wired = wired(&src);
    if request.open {
        let env = |name: &str| regia_core::brand::env_var_os(name).map(|v| v.to_string_lossy().into_owned());
        let line = u32::try_from(line).unwrap_or(u32::MAX);
        match crate::log_links::click_command(world, &root, &path, line, None, &env) {
            Ok(command) => {
                match crate::agent_changes::spawn_code_editor(&root, &command) {
                    Ok(()) => outcome.opened = true,
                    Err(e) => outcome.open_error = Some(e.message),
                }
                outcome.command = Some(command);
            }
            Err(e) => outcome.open_error = Some(e.message),
        }
    }
    Ok(outcome)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn handler_names_are_type_names() {
        assert!(valid_handler_name("OpenDoor"));
        assert!(valid_handler_name("A_1"));
        for bad in ["", "openDoor", "Open Door", "Self", "Ö", "1A", "Open-Door"] {
            assert!(!valid_handler_name(bad), "{bad}");
        }
    }

    #[test]
    fn handlers_append_and_register_above_the_marker() {
        let (first, line) = handler_file_text(None, "my_game", "OpenDoor").expect("first");
        assert!(first.contains(
            "    registry.register_factory(\"my_game::logic_handlers::OpenDoor\", || Box::new(OpenDoor));\n    // REGIA:LOGIC_HANDLERS"
        ));
        assert_eq!(
            first.lines().nth(line - 1).map(str::trim),
            Some("BtStatus::Success"),
            "{first}"
        );
        let (second, line2) = handler_file_text(Some(&first), "my_game", "CloseDoor").expect("second");
        assert!(second.contains(
            "Box::new(OpenDoor));\n    registry.register_factory(\"my_game::logic_handlers::CloseDoor\""
        ));
        assert_eq!(
            second.lines().nth(line2 - 1).map(str::trim),
            Some("BtStatus::Success")
        );
        assert!(second.contains("pub struct CloseDoor;"));
        assert_eq!(
            handler_file_text(Some(&second), "my_game", "OpenDoor").map_err(|e| e.0),
            Err("handler_exists")
        );
        // `OpenDoorX` is another name than `OpenDoor`.
        assert!(handler_file_text(Some(&second), "my_game", "OpenDoorX").is_ok());
        assert_eq!(
            handler_file_text(Some("pub fn register() {}\n"), "g", "A").map_err(|e| e.0),
            Err("write_failed")
        );
    }

    #[test]
    fn the_module_goes_above_the_scripts_marker_once() {
        let lib = format!("//! game\n{}\n", regia_core::brand::SCRIPTS_MARKER);
        let with = root_with_module(&lib).expect("added");
        assert!(with.contains(&format!(
            "pub mod logic_handlers;\n{}",
            regia_core::brand::SCRIPTS_MARKER
        )));
        assert_eq!(root_with_module(&with), None);
        assert_eq!(
            root_with_module("fn main() {}").as_deref(),
            Some("fn main() {}\npub mod logic_handlers;\n")
        );
    }

    #[test]
    fn a_register_call_in_a_comment_is_not_wired() {
        let src = regia_test_utils::unique_temp_dir("logic-handlers-wired");
        let (stub, _) = handler_file_text(None, "g", "A").expect("stub");
        std::fs::write(src.join("logic_handlers.rs"), stub).expect("write stub");
        std::fs::write(src.join("lib.rs"), "// logic_handlers::register(&mut r);\n").expect("write lib");
        assert!(!wired(&src));
        std::fs::write(
            src.join("lib.rs"),
            "fn build(r: &mut R) {\n    logic_handlers::register(r);\n}\n",
        )
        .expect("write lib");
        assert!(wired(&src));
        let _ = std::fs::remove_dir_all(src);
    }
}
