// SPDX-License-Identifier: MPL-2.0
//! `regia editor [PROJECT_DIR] [--project DIR] [--headless] [--no-gpu] [--game CRATE]`: runs the
//! editor on a project (`docs/specs/21` § 1, `docs/specs/23` § 2, ADR-2412).
//!
//! The editor is its own binary (`regia-editor`, desktop only). This command finds it (`--editor-bin`,
//! then `REGIA_EDITOR`, then next to this `regia`, then on `PATH`) and runs it with the project. On
//! Unix it replaces this process (`exec`), so SIGTERM and SIGINT reach the editor directly and its
//! exit status is this command's. On Windows it runs the editor as a child in the same console:
//! Ctrl+C reaches both, this process only records it and waits for the editor to save and exit.
//!
//! `--headless` runs the editor without a window (CI, cloud agents): it prints one JSON line
//! `{"event":"ready",...}` on stdout once its agent server listens, and exits cleanly on
//! `agent.shutdown`, SIGTERM or Ctrl+C (`book/agents/headless-editor.md`).
//!
//! `--headless --render-job FILE [--level LEVEL]` is the supported path-shot host (ADR-16650): it
//! renders one job over a level and exits with 0 done, 1 not started, 2 bad input, 3 render failed,
//! 4 cancelled or 5 no GPU (`book/agents/path-shot-host.md`).

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use clap::Args;

/// Arguments of `regia editor`.
#[derive(Debug, Clone, Args)]
#[command(args_conflicts_with_subcommands = true)]
pub struct EditorArgs {
    /// `install-launcher`: add the editor to this desktop's app launcher (ADR-20000).
    #[command(subcommand)]
    pub command: Option<EditorCommand>,
    /// Project directory (default: `--project`, else the current directory).
    #[arg(value_name = "PROJECT_DIR")]
    pub project_dir: Option<PathBuf>,
    /// Project directory (the same as PROJECT_DIR).
    #[arg(long, conflicts_with = "project_dir")]
    pub project: Option<PathBuf>,
    /// Run without a window: the edit world, the asset DB, hot reload and the agent server only.
    #[arg(long)]
    pub headless: bool,
    /// With --headless: open no GPU device; view methods answer `editor_headless`.
    #[arg(long, requires = "headless")]
    pub no_gpu: bool,
    /// Host this game crate for hot reload and play-in-editor.
    #[arg(long, value_name = "CRATE_DIR")]
    pub game: Option<PathBuf>,
    /// Exit after this many frames (a headless editor saves first, like on SIGTERM).
    #[arg(long, value_name = "N")]
    pub exit_after_frames: Option<u64>,
    /// Open the project's default level and start play once it is loaded (ADR-16417).
    #[arg(long)]
    pub play_on_start: bool,
    /// Presented play frames before exit, counting the first. Default 1. `0` acts as 1.
    #[arg(long, value_name = "N")]
    pub exit_after_play_frames: Option<u64>,
    /// Write the launch-timing stamp here. The editor still exits after the play frames when this is omitted.
    #[arg(long, value_name = "PATH")]
    pub timing_stamp: Option<PathBuf>,
    /// Record `cold: true` on the stamp. The page cache is dropped by a separate editor process.
    #[arg(long)]
    pub timing_cold: bool,
    /// With --headless: render this `.render_job.ron` and exit (0 done, 1 not started, 2 bad input,
    /// 3 render failed, 4 cancelled, 5 no GPU). The supported host for rendering camera paths.
    #[arg(long, value_name = "FILE", requires = "headless")]
    pub render_job: Option<String>,
    /// With --render-job: the level to render (default: the project's startup level).
    #[arg(long, value_name = "LEVEL", requires = "render_job")]
    pub level: Option<String>,
    /// The editor binary (default: `REGIA_EDITOR`, then `regia-editor` next to this `regia`, then
    /// on `PATH`).
    #[arg(long, value_name = "FILE")]
    pub editor_bin: Option<PathBuf>,
}

/// Subcommands of `regia editor`.
#[derive(Debug, Clone, clap::Subcommand)]
pub enum EditorCommand {
    /// Add the Regia Editor to this desktop's app launcher, per user (Linux desktop entry and
    /// icons, Windows Start Menu shortcut, macOS app bundle in ~/Applications); `--uninstall`
    /// removes it (`book/agents/editor-launcher.md`).
    InstallLauncher(super::editor_launcher::InstallLauncherArgs),
}

/// `regia_editor::path_shot::EXIT_BAD_INPUT`; this crate does not link the editor.
const RENDER_BAD_INPUT: i32 = 2;

/// The editor binary's file name on this platform.
#[must_use]
pub fn editor_file_name() -> String {
    format!("regia-editor{}", std::env::consts::EXE_SUFFIX)
}

/// Where the editor binary is: `explicit`, else `env` (`REGIA_EDITOR`), else `sibling_dir`'s
/// `regia-editor` when it exists, else the bare name (looked up on `PATH` when started).
#[must_use]
pub fn resolve_editor_bin(
    explicit: Option<&Path>,
    env: Option<PathBuf>,
    sibling_dir: Option<&Path>,
) -> PathBuf {
    if let Some(path) = explicit {
        return path.to_path_buf();
    }
    if let Some(path) = env.filter(|p| !p.as_os_str().is_empty()) {
        return path;
    }
    if let Some(dir) = sibling_dir {
        let sibling = dir.join(editor_file_name());
        if sibling.is_file() {
            return sibling;
        }
    }
    PathBuf::from(editor_file_name())
}

/// The editor's arguments for `args` on the (resolved) `project`.
#[must_use]
pub fn editor_argv(args: &EditorArgs, project: &Path) -> Vec<String> {
    // Without Windows' `\\?\` prefix, which `canonicalize` adds there.
    let mut argv = vec![
        "--project".to_string(),
        regia_asset_pipeline::generators::plain_path(project),
    ];
    if args.headless {
        argv.push("--headless".to_string());
    }
    if args.no_gpu {
        argv.push("--no-gpu".to_string());
    }
    if let Some(game) = &args.game {
        argv.push("--game".to_string());
        argv.push(game.display().to_string());
    }
    if let Some(frames) = args.exit_after_frames {
        argv.push("--exit-after-frames".to_string());
        argv.push(frames.to_string());
    }
    if args.play_on_start {
        argv.push("--play-on-start".to_string());
    }
    if let Some(frames) = args.exit_after_play_frames {
        argv.push("--exit-after-play-frames".to_string());
        argv.push(frames.to_string());
    }
    if let Some(stamp) = &args.timing_stamp {
        argv.push("--timing-stamp".to_string());
        argv.push(stamp.display().to_string());
    }
    if args.timing_cold {
        argv.push("--timing-cold".to_string());
    }
    if let Some(job) = &args.render_job {
        argv.push("--render-job".to_string());
        argv.push(job.clone());
    }
    if let Some(level) = &args.level {
        argv.push("--level".to_string());
        argv.push(level.clone());
    }
    argv
}

/// Refuses a `quick` app, which the editor cannot open, saying what to run instead (ADR-10616);
/// warns for any other folder without a `Regia.toml`, which the editor opens as a plain folder.
fn check_editor_project(project: &Path) -> Result<()> {
    if project.join("Regia.toml").is_file() {
        return Ok(());
    }
    if let Some(hint) = super::run::not_runnable_hint(project) {
        bail!("`regia editor` cannot open {}: {hint}", project.display());
    }
    tracing::warn!(target: "regia_cli", "{} has no Regia.toml; the editor opens it as a plain folder", project.display());
    Ok(())
}

/// Runs `regia editor`. On Unix this only returns on failure (the editor replaced the process).
///
/// # Errors
///
/// The project folder does not exist, or the editor binary could not start (`editor_not_found`).
pub fn run(args: &EditorArgs) -> Result<()> {
    if let Some(EditorCommand::InstallLauncher(launcher)) = &args.command {
        return super::editor_launcher::run(launcher);
    }
    let raw = args
        .project_dir
        .clone()
        .or_else(|| args.project.clone())
        .unwrap_or_else(|| PathBuf::from("."));
    let project = raw
        .canonicalize()
        .with_context(|| format!("project directory {} not found", raw.display()))
        .and_then(|project| check_editor_project(&project).map(|()| project));
    let project = match project {
        // The path-shot host's code for bad input; every other `regia editor` failure is 1.
        Err(error) if args.render_job.is_some() => {
            eprintln!("Error: {error:#}");
            std::process::exit(RENDER_BAD_INPUT);
        }
        project => project?,
    };
    let sibling = std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(Path::to_path_buf));
    let editor = resolve_editor_bin(
        args.editor_bin.as_deref(),
        regia_core::brand::env_var("REGIA_EDITOR").ok().map(PathBuf::from),
        sibling.as_deref(),
    );
    let mut command = regia_core::program::command_at(&editor);
    command.args(editor_argv(args, &project));
    let not_found = |e: std::io::Error| {
        anyhow::anyhow!(
            "editor_not_found: cannot start {}: {e} (build it with `cargo build -p regia_editor`, or pass --editor-bin / set REGIA_EDITOR)",
            editor.display()
        )
    };
    // A captured command (ADR-16920) gives neither its process nor its exit away: the editor runs as a
    // child and its failure is this command's.
    if regia_cli::console::captured() {
        let status = crate::process::status(&mut command).map_err(not_found)?;
        if !status.success() {
            bail!("the editor failed ({status})");
        }
        return Ok(());
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt as _;
        // `exec` returns only on failure.
        let err = command.exec();
        Err(not_found(err))
    }
    #[cfg(not(unix))]
    {
        // Ctrl+C reaches the editor too (same console): record it here and keep waiting for the
        // editor to save and exit, so this process ends with the editor's status.
        #[cfg(windows)]
        let _ =
            regia::platform::console_ctrl::install(regia::platform::console_ctrl::ConsoleFlags::default());
        let status = command.status().map_err(not_found)?;
        match status.code() {
            Some(0) => Ok(()),
            Some(code) => std::process::exit(code),
            None => bail!("the editor ended without an exit status"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// ADR-10616: `regia editor` in a quick app says what to run instead; a project and a plain
    /// folder still open.
    #[test]
    fn the_editor_refuses_a_quick_app_with_what_to_run_instead() {
        let parent = regia_test_utils::unique_temp_dir("editor-quick");
        let request = |template: &str| regia_cli::new_project::NewProjectRequest {
            name: format!("Ed {template}"),
            template: template.into(),
            parent: parent.clone(),
            ..Default::default()
        };
        let quick = regia_cli::new_project::create_with_engine(&request("quick"), "/engine").expect("quick");
        let error = check_editor_project(&quick.root)
            .expect_err("refused")
            .to_string();
        assert!(
            error.contains("`regia editor` cannot open") && error.contains("`cargo run`"),
            "{error}"
        );
        let full =
            regia_cli::new_project::create_with_engine(&request("first_person"), "/engine").expect("full");
        check_editor_project(&full.root).expect("a project opens");
        let plain = parent.join("plain");
        std::fs::create_dir_all(&plain).expect("plain");
        check_editor_project(&plain).expect("a plain folder opens");
        let _ = std::fs::remove_dir_all(&parent);
    }

    fn args() -> EditorArgs {
        EditorArgs {
            command: None,
            project_dir: None,
            project: None,
            headless: false,
            no_gpu: false,
            game: None,
            exit_after_frames: None,
            play_on_start: false,
            exit_after_play_frames: None,
            timing_stamp: None,
            timing_cold: false,
            render_job: None,
            level: None,
            editor_bin: None,
        }
    }

    #[test]
    fn the_editor_binary_is_found_in_order() {
        let dir = regia_test_utils::unique_temp_dir("cli-editor-bin");
        std::fs::create_dir_all(&dir).expect("dir");
        let explicit = PathBuf::from("/opt/regia/editor");
        assert_eq!(
            resolve_editor_bin(Some(&explicit), Some("/env/editor".into()), Some(&dir)),
            explicit
        );
        assert_eq!(
            resolve_editor_bin(None, Some("/env/editor".into()), Some(&dir)),
            PathBuf::from("/env/editor")
        );
        // No sibling yet: the bare name, looked up on PATH.
        assert_eq!(
            resolve_editor_bin(None, Some(PathBuf::new()), Some(&dir)),
            PathBuf::from(editor_file_name())
        );
        std::fs::write(dir.join(editor_file_name()), b"").expect("sibling");
        assert_eq!(
            resolve_editor_bin(None, None, Some(&dir)),
            dir.join(editor_file_name())
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn headless_flags_reach_the_editor() {
        let project = Path::new("/p");
        assert_eq!(editor_argv(&args(), project), ["--project", "/p"]);
        let headless = EditorArgs {
            headless: true,
            no_gpu: true,
            game: Some("game".into()),
            exit_after_frames: Some(3),
            render_job: Some("a.render_job.ron".into()),
            level: Some("b.level.ron".into()),
            ..args()
        };
        assert_eq!(
            editor_argv(&headless, project),
            [
                "--project",
                "/p",
                "--headless",
                "--no-gpu",
                "--game",
                "game",
                "--exit-after-frames",
                "3",
                "--render-job",
                "a.render_job.ron",
                "--level",
                "b.level.ron"
            ]
        );
        let timed = EditorArgs {
            play_on_start: true,
            exit_after_play_frames: Some(1),
            timing_stamp: Some("stamp.json".into()),
            timing_cold: true,
            ..args()
        };
        assert_eq!(
            editor_argv(&timed, project),
            [
                "--project",
                "/p",
                "--play-on-start",
                "--exit-after-play-frames",
                "1",
                "--timing-stamp",
                "stamp.json",
                "--timing-cold"
            ]
        );
    }

    #[derive(clap::Parser)]
    struct Wrapper {
        #[command(flatten)]
        args: EditorArgs,
    }

    #[test]
    fn install_launcher_is_a_subcommand_and_a_project_dir_still_parses() {
        use clap::Parser as _;
        let parsed =
            Wrapper::try_parse_from(["editor", "install-launcher", "--uninstall", "--json"]).expect("parse");
        match parsed.args.command {
            Some(EditorCommand::InstallLauncher(a)) => assert!(a.uninstall && a.json && !a.dry_run),
            None => panic!("install-launcher parsed as a project directory"),
        }
        let parsed = Wrapper::try_parse_from(["editor", "games/demo", "--headless"]).expect("parse");
        assert!(parsed.args.command.is_none());
        assert_eq!(parsed.args.project_dir.as_deref(), Some(Path::new("games/demo")));
    }

    #[test]
    fn a_render_job_needs_headless_and_a_level_needs_a_render_job() {
        use clap::Parser as _;
        let parse = |line: &str| Wrapper::try_parse_from(line.split(' '));
        let parsed =
            parse("editor --headless --render-job a.render_job.ron --level b.level.ron").expect("parse");
        assert_eq!(parsed.args.render_job.as_deref(), Some("a.render_job.ron"));
        assert_eq!(parsed.args.level.as_deref(), Some("b.level.ron"));
        for line in [
            "editor --render-job a.render_job.ron",
            "editor --headless --level b.level.ron",
            "editor --headless --render-job",
        ] {
            assert_eq!(parse(line).err().map(|e| e.exit_code()), Some(2), "{line}");
        }
    }
}
