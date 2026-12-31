// SPDX-License-Identifier: MPL-2.0
//! Opening Content Browser items outside the editor (`book/agents/content-browser.md`,
//! ADR-14936): a folder in a terminal, a file in an external program, either in the file manager.
//!
//! What runs comes from two per-user preferences, which only the user sets (an agent request
//! never picks the program):
//!
//! - [`TERMINAL_PREF`]: the terminal command. `{dir}` in a word is replaced by the folder; the
//!   folder is the working directory either way. Empty picks a default per OS: on Linux
//!   `$TERMINAL`, then the first common terminal found on `PATH`; on Windows, Windows Terminal
//!   when installed, else a console window; on macOS, Terminal.
//! - [`PROGRAMS_PREF`]: programs by file extension, `png,jpg=gimp; blend=blender {file}`. `{file}`
//!   in a word is replaced by the file, else the file is appended. A file whose extension is not
//!   listed opens with the OS's default handler.
//!
//! [`build`] makes the command line without running anything (tests and `dry_run` stop there);
//! [`launch`] runs it. A launch that fails reports the command line it tried.

use std::path::{Path, PathBuf};

use regia_agent::protocol::RpcError;
use regia_agent::schema::{MethodSchema, ParamSchema, Permission};
use regia_ecs::prelude::*;
use serde_json::{Value, json};

use crate::data_panels::PanelError;
use crate::editor_prefs::EditorPreferences;
use crate::viewport_agent::{Handler, str_param};

const HINT: &str = "see book/agents/content-browser.md";

/// The preference that holds the terminal command.
pub const TERMINAL_PREF: &str = "content.terminal_command";
/// The preference that holds the external programs by extension.
pub const PROGRAMS_PREF: &str = "content.external_programs";

/// Linux terminals tried in order when neither the preference nor `$TERMINAL` names one.
pub const LINUX_TERMINALS: &[&str] = &[
    "x-terminal-emulator",
    "gnome-terminal",
    "konsole",
    "xfce4-terminal",
    "kitty",
    "alacritty",
    "foot",
    "wezterm",
    "xterm",
];

/// The OS a command line is built for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Os {
    /// Linux and other free desktops (`xdg-open`).
    Linux,
    /// Windows.
    Windows,
    /// macOS.
    MacOs,
}

impl Os {
    /// The OS the editor runs on.
    #[must_use]
    pub fn current() -> Self {
        if cfg!(windows) {
            Self::Windows
        } else if cfg!(target_os = "macos") {
            Self::MacOs
        } else {
            Self::Linux
        }
    }
}

/// How an item opens.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OpenHow {
    /// A terminal in the folder (a file's folder for a file).
    Terminal,
    /// The file in its program.
    Program,
    /// The OS file manager, showing the item.
    FileManager,
}

impl OpenHow {
    /// The protocol name.
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::Terminal => "terminal",
            Self::Program => "program",
            Self::FileManager => "file_manager",
        }
    }

    /// The way a protocol name names.
    #[must_use]
    pub fn from_name(name: &str) -> Option<Self> {
        [Self::Terminal, Self::Program, Self::FileManager]
            .into_iter()
            .find(|how| how.name() == name)
    }
}

/// A program to run: its words and working directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Launch {
    /// The program, then its arguments.
    pub words: Vec<String>,
    /// The working directory.
    pub cwd: Option<PathBuf>,
}

impl Launch {
    /// The command line as one string, words with spaces quoted (for toasts and the agent).
    #[must_use]
    pub fn command_line(&self) -> String {
        self.words
            .iter()
            .map(|word| {
                if word.is_empty() || word.contains(char::is_whitespace) {
                    format!("\"{word}\"")
                } else {
                    word.clone()
                }
            })
            .collect::<Vec<_>>()
            .join(" ")
    }
}

/// What the build reads from the machine: environment variables and whether a program is on
/// `PATH`. Tests pass their own.
pub struct Machine<'a> {
    /// The OS.
    pub os: Os,
    /// An environment variable's value.
    pub env: &'a dyn Fn(&str) -> Option<String>,
    /// Whether a program name is found on `PATH`.
    pub has: &'a dyn Fn(&str) -> bool,
}

/// Whether `name` is an executable file in a `PATH` directory (with `.exe` on Windows).
#[must_use]
pub fn on_path(name: &str) -> bool {
    let Some(path) = std::env::var_os("PATH") else {
        return false;
    };
    std::env::split_paths(&path)
        .any(|dir| dir.join(name).is_file() || (cfg!(windows) && dir.join(format!("{name}.exe")).is_file()))
}

/// Words of `template` with `$NAME` words expanded and `{key}` replaced by `value`; whether
/// the placeholder appeared.
fn expand(
    template: &str,
    key: &str,
    value: &str,
    env: &dyn Fn(&str) -> Option<String>,
) -> (Vec<String>, bool) {
    let mut words = Vec::new();
    for word in crate::log_links::split_words(template) {
        match word.strip_prefix('$').map(env) {
            Some(Some(found)) => words.extend(crate::log_links::split_words(&found)),
            Some(None) => {}
            None => words.push(word),
        }
    }
    let mut used = false;
    for word in &mut words {
        if word.contains(key) {
            used = true;
            *word = word.replace(key, value);
        }
    }
    (words, used)
}

/// The terminal command for `dir` with the preference `template`.
#[must_use]
pub fn terminal_launch(template: &str, dir: &Path, machine: &Machine<'_>) -> Option<Launch> {
    let shown = dir.display().to_string();
    let cwd = Some(dir.to_path_buf());
    if !template.trim().is_empty() {
        let (words, _) = expand(template, "{dir}", &shown, machine.env);
        return (!words.is_empty()).then_some(Launch { words, cwd });
    }
    let words: Vec<String> = match machine.os {
        Os::Linux => {
            let from_env = (machine.env)("TERMINAL")
                .map(|t| crate::log_links::split_words(&t))
                .filter(|w| !w.is_empty());
            match from_env {
                Some(words) => words,
                None => vec![
                    LINUX_TERMINALS
                        .iter()
                        .find(|name| (machine.has)(name))?
                        .to_string(),
                ],
            }
        }
        Os::Windows if (machine.has)("wt") => vec!["wt".into(), "-d".into(), shown],
        Os::Windows => ["cmd", "/c", "start", "", "cmd"].map(String::from).to_vec(),
        Os::MacOs => vec!["open".into(), "-a".into(), "Terminal".into(), shown],
    };
    Some(Launch { words, cwd })
}

/// The program for `file` from the preference `table` (`ext[,ext]=command`, entries separated by
/// `;` or new lines), else the OS's default handler.
#[must_use]
pub fn program_launch(table: &str, file: &Path, machine: &Machine<'_>) -> Option<Launch> {
    let shown = file.display().to_string();
    let cwd = file.parent().map(Path::to_path_buf);
    let ext = file
        .extension()
        .map(|e| e.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default();
    let configured = table.split([';', '\n']).find_map(|entry| {
        let (exts, command) = entry.split_once('=')?;
        exts.split(',')
            .any(|e| !ext.is_empty() && e.trim().trim_start_matches('.').eq_ignore_ascii_case(&ext))
            .then(|| command.trim().to_string())
    });
    if let Some(command) = configured.filter(|c| !c.is_empty()) {
        let (mut words, used) = expand(&command, "{file}", &shown, machine.env);
        if words.is_empty() {
            return None;
        }
        if !used {
            words.push(shown);
        }
        return Some(Launch { words, cwd });
    }
    let words = match machine.os {
        Os::Linux => vec!["xdg-open".into(), shown],
        // Explorer opens a file with its default program. `cmd /c start` would read `&` or `%` in a
        // file name as command text.
        Os::Windows => vec!["explorer".into(), shown],
        Os::MacOs => vec!["open".into(), shown],
    };
    Some(Launch { words, cwd })
}

/// The file manager showing `path` (a file is shown in its folder).
#[must_use]
pub fn file_manager_launch(path: &Path, machine: &Machine<'_>) -> Launch {
    let is_file = path.is_file();
    let words = match machine.os {
        Os::Linux => {
            let dir = if is_file {
                path.parent().unwrap_or(path)
            } else {
                path
            };
            vec!["xdg-open".into(), dir.display().to_string()]
        }
        Os::Windows if is_file => vec!["explorer".into(), format!("/select,{}", path.display())],
        Os::Windows => vec!["explorer".into(), path.display().to_string()],
        Os::MacOs if is_file => vec!["open".into(), "-R".into(), path.display().to_string()],
        Os::MacOs => vec!["open".into(), path.display().to_string()],
    };
    Launch { words, cwd: None }
}

/// The command line for `how` on project item `rel` (`assets/...`) with this machine's settings.
///
/// # Errors
///
/// `open_external_not_project` for a path outside the project's `assets/` folder,
/// `open_external_missing` when it does not exist, `open_external_not_file` for a folder opened
/// in a program or an extension entry with no program, `open_external_no_terminal` when no terminal is
/// configured or found.
pub fn build(
    world: &World,
    root: &Path,
    rel: &str,
    how: OpenHow,
    machine: &Machine<'_>,
) -> Result<Launch, PanelError> {
    let rel = rel.trim().replace('\\', "/");
    if !(rel == "assets" || rel.starts_with("assets/")) || rel.split('/').any(|part| part == "..") {
        return Err(PanelError::new(
            "open_external_not_project",
            format!("{rel} is not under the project's assets/ folder"),
        ));
    }
    let path = crate::content_copy_forms::disk_path(root, &rel);
    if !path.exists() {
        return Err(PanelError::new(
            "open_external_missing",
            format!("{rel} does not exist"),
        ));
    }
    let pref = |key: &str| {
        world
            .get_resource::<EditorPreferences>()
            .map(|prefs| prefs.text(key))
            .unwrap_or_default()
    };
    match how {
        OpenHow::Terminal => {
            let dir = if path.is_dir() {
                path.clone()
            } else {
                path.parent().map_or_else(|| path.clone(), Path::to_path_buf)
            };
            terminal_launch(&pref(TERMINAL_PREF), &dir, machine).ok_or_else(|| {
                PanelError::new(
                    "open_external_no_terminal",
                    format!("no terminal found: set the preference {TERMINAL_PREF}"),
                )
            })
        }
        OpenHow::Program if path.is_dir() => Err(PanelError::new(
            "open_external_not_file",
            format!("{rel} is a folder: open it in a terminal or the file manager"),
        )),
        OpenHow::Program => program_launch(&pref(PROGRAMS_PREF), &path, machine).ok_or_else(|| {
            PanelError::new(
                "open_external_not_file",
                format!("the {PROGRAMS_PREF} entry for {rel} names no program"),
            )
        }),
        OpenHow::FileManager => Ok(file_manager_launch(&path, machine)),
    }
}

/// Runs `launch` (never in unit tests, which check the command line only).
///
/// # Errors
///
/// The command line tried and the OS error, for the toast.
pub fn launch(launch: &Launch) -> Result<(), String> {
    let Some((program, args)) = launch.words.split_first() else {
        return Err("nothing to run".into());
    };
    if cfg!(test) {
        return Ok(());
    }
    let mut command = regia_core::program::command_at(program);
    command.args(args);
    if let Some(cwd) = &launch.cwd {
        command.current_dir(cwd);
    }
    command
        .spawn()
        .map(|_| ())
        .map_err(|err| format!("could not run {}: {err}", launch.command_line()))
}

/// This machine, as [`build`] reads it.
fn this_machine<R>(body: impl FnOnce(&Machine<'_>) -> R) -> R {
    let env = |name: &str| regia_core::brand::env_var_os(name).map(|v| v.to_string_lossy().into_owned());
    let has = |name: &str| on_path(name);
    body(&Machine {
        os: Os::current(),
        env: &env,
        has: &has,
    })
}

/// Opens project item `rel` the way `how` says; answers the toast line (the command line on a
/// failure).
pub fn open_from_menu(world: &World, root: &Path, rel: &str, how: OpenHow) -> String {
    let built = this_machine(|machine| build(world, root, rel, how, machine));
    match built {
        Ok(command) => match launch(&command) {
            Ok(()) => format!("opened {rel}: {}", command.command_line()),
            Err(err) => {
                tracing::warn!(target: "regia_editor", "{err}");
                err
            }
        },
        Err(err) => err.message,
    }
}

/// `editor.open_external`.
fn open_external(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let root = crate::content_collections::library(world)
        .ok_or_else(|| PanelError::new("open_external_no_project", "no project is open").rpc(HINT))?;
    let path = str_param(params, "path").ok_or_else(|| {
        PanelError::new("open_external_bad_params", "`path` (a string) is required").rpc(HINT)
    })?;
    let how_name = str_param(params, "how").unwrap_or("file_manager");
    let how = OpenHow::from_name(how_name).ok_or_else(|| {
        PanelError::new(
            "open_external_bad_params",
            format!("unknown how {how_name}: terminal, program or file_manager"),
        )
        .rpc(HINT)
    })?;
    let dry_run = match params.get("dry_run") {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(_) => return Err(RpcError::invalid_params("`dry_run` is a boolean")),
    };
    let command = this_machine(|machine| build(world, &root, path, how, machine)).map_err(|e| e.rpc(HINT))?;
    let launched = if dry_run {
        false
    } else {
        launch(&command)
            .map_err(|message| PanelError::new("open_external_launch_failed", message).rpc(HINT))?;
        true
    };
    Ok(json!({
        "how": how.name(),
        "command": command.words,
        "command_line": command.command_line(),
        "cwd": command.cwd.map(|c| c.display().to_string()),
        "launched": launched,
    }))
}

/// The agent methods.
#[must_use]
pub fn methods() -> Vec<(MethodSchema, Handler)> {
    vec![(
        MethodSchema {
            name: "editor.open_external",
            tool: "open_external",
            description: "Opens a project item outside the editor, as the Content Browser's menu does: how is \
                terminal (a terminal in the folder, or the file's folder), program (the file in the program the \
                content.external_programs preference names for its extension, else the OS default) or \
                file_manager. Returns the command line; dry_run builds it without running anything. The \
                programs come from the user's preferences, never from the request.",
            params: &[
                ParamSchema {
                    name: "path",
                    kind: "string",
                    required: true,
                    description: "A project path under assets/.",
                },
                ParamSchema {
                    name: "how",
                    kind: "string",
                    required: false,
                    description: "terminal, program or file_manager (default).",
                },
                ParamSchema {
                    name: "dry_run",
                    kind: "boolean",
                    required: false,
                    description: "Build the command line only.",
                },
            ],
            result: "{ how, command, command_line, cwd, launched }",
            mutating: false,
            permission: Permission::Tools,
        },
        open_external as Handler,
    )]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn machine_with<R>(
        os: Os,
        env: &[(&str, &str)],
        installed: &[&str],
        body: impl FnOnce(&Machine<'_>) -> R,
    ) -> R {
        let env_fn = |name: &str| {
            env.iter()
                .find(|(k, _)| *k == name)
                .map(|(_, v)| (*v).to_string())
        };
        let has = |name: &str| installed.contains(&name);
        body(&Machine {
            os,
            env: &env_fn,
            has: &has,
        })
    }

    #[test]
    fn open_terminal_substitutes_dir_and_picks_an_os_default() {
        let dir = Path::new("/p/assets/tex");
        let built = machine_with(Os::Linux, &[], &[], |m| {
            terminal_launch("kitty --directory {dir}", dir, m)
        });
        let built = built.expect("configured");
        assert_eq!(built.words, ["kitty", "--directory", "/p/assets/tex"]);
        assert_eq!(built.cwd.as_deref(), Some(dir));
        let built = machine_with(Os::Linux, &[], &[], |m| terminal_launch("foot", dir, m)).expect("no {dir}");
        assert_eq!(built.words, ["foot"], "the folder is the working directory");
        assert_eq!(built.cwd.as_deref(), Some(dir));
        let env = machine_with(Os::Linux, &[("TERMINAL", "alacritty")], &["xterm"], |m| {
            terminal_launch("", dir, m)
        });
        assert_eq!(env.expect("env").words, ["alacritty"]);
        let found = machine_with(Os::Linux, &[], &["konsole", "xterm"], |m| {
            terminal_launch("", dir, m)
        });
        assert_eq!(found.expect("found").words, ["konsole"]);
        assert!(machine_with(Os::Linux, &[], &[], |m| terminal_launch("", dir, m)).is_none());
        let wt = machine_with(Os::Windows, &[], &["wt"], |m| terminal_launch("", dir, m)).expect("wt");
        assert_eq!(wt.words, ["wt", "-d", "/p/assets/tex"]);
        let cmd = machine_with(Os::Windows, &[], &[], |m| terminal_launch("", dir, m)).expect("cmd");
        assert_eq!(cmd.words[0], "cmd");
        let mac = machine_with(Os::MacOs, &[], &[], |m| terminal_launch("", dir, m)).expect("mac");
        assert_eq!(mac.words, ["open", "-a", "Terminal", "/p/assets/tex"]);
    }

    #[test]
    fn open_program_uses_the_extension_table_else_the_os_default() {
        let file = Path::new("/p/assets/tex/moss.PNG");
        let table = "jpg, .png = gimp --new {file}; blend=blender";
        let built = machine_with(Os::Linux, &[], &[], |m| program_launch(table, file, m)).expect("gimp");
        assert_eq!(built.words, ["gimp", "--new", "/p/assets/tex/moss.PNG"]);
        let blend = Path::new("/p/assets/m/ship.blend");
        let built = machine_with(Os::Linux, &[], &[], |m| program_launch(table, blend, m)).expect("blender");
        assert_eq!(
            built.words,
            ["blender", "/p/assets/m/ship.blend"],
            "the file is appended"
        );
        let other = Path::new("/p/assets/a/x.ogg");
        for (os, first) in [
            (Os::Linux, "xdg-open"),
            (Os::Windows, "explorer"),
            (Os::MacOs, "open"),
        ] {
            let built = machine_with(os, &[], &[], |m| program_launch(table, other, m)).expect("default");
            assert_eq!(built.words[0], first);
            assert_eq!(built.words.last().map(String::as_str), Some("/p/assets/a/x.ogg"));
        }
        let shown = Launch {
            words: vec!["my editor".into(), "x".into()],
            cwd: None,
        };
        assert_eq!(shown.command_line(), "\"my editor\" x");
    }

    #[test]
    fn open_external_refuses_paths_outside_the_project_and_reports_the_command() {
        let root = regia_test_utils::unique_temp_dir("open_external");
        std::fs::create_dir_all(root.join("assets/tex")).expect("dirs");
        regia_test_utils::write_atomic(&root.join("assets/tex/moss.png"), b"x").expect("write");
        let mut world = World::new();
        world.insert_resource(crate::agent_ext::EditorProject {
            root: Some(root.clone()),
        });
        let mut prefs = EditorPreferences::default();
        prefs
            .set(
                PROGRAMS_PREF,
                &crate::editor_prefs::PrefValue::Text("png=krita".into()),
            )
            .expect("pref");
        prefs
            .set(
                TERMINAL_PREF,
                &crate::editor_prefs::PrefValue::Text("foot -D {dir}".into()),
            )
            .expect("pref");
        world.insert_resource(prefs);
        let out = open_external(
            &mut world,
            &json!({ "path": "assets/tex/moss.png", "how": "program", "dry_run": true }),
        )
        .expect("program");
        assert_eq!(out["command"][0], "krita");
        assert_eq!(out["launched"], false);
        let out = open_external(
            &mut world,
            &json!({ "path": "assets/tex", "how": "terminal", "dry_run": true }),
        )
        .expect("terminal");
        assert_eq!(out["command"][0], "foot");
        assert!(out["command_line"].as_str().expect("line").contains("tex"));
        for (path, code) in [
            ("../secret", "open_external_not_project"),
            ("assets/../x", "open_external_not_project"),
            ("assets/nope.png", "open_external_missing"),
        ] {
            let err = open_external(
                &mut world,
                &json!({ "path": path, "how": "terminal", "dry_run": true }),
            )
            .expect_err("each bad path is refused");
            assert!(format!("{err:?}").contains(code), "{path}: {err:?}");
        }
        let err = open_external(
            &mut world,
            &json!({ "path": "assets/tex", "how": "program", "dry_run": true }),
        )
        .expect_err("a folder cannot open in a program");
        assert!(format!("{err:?}").contains("open_external_not_file"), "{err:?}");
        assert!(
            crate::editor_prefs::OWNER_ONLY_PREFS.contains(&TERMINAL_PREF)
                && crate::editor_prefs::OWNER_ONLY_PREFS.contains(&PROGRAMS_PREF),
            "agents cannot pick the program"
        );
    }
}
