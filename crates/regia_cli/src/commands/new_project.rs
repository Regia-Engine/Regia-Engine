// SPDX-License-Identifier: MPL-2.0
//! `regia new` (`docs/specs/21` § 1). The scaffolding lives in [`regia_cli::new_project`]
//! so the editor's project browser calls the same function.
//!
//! `--list-templates [--json]` prints the template ids with one line each (spec 125 § 6.3). Without
//! `--engine-source`, the engine is the checkout this `regia` runs from (`REGIA_ENGINE_DIR`, the
//! executable's folders, a debug build's checkout; ADR-10544), then the engine folder `regia setup`
//! recorded (spec 125 § 6.1, ADR-10187), else the public repository at the tag of this build
//! (`regia_core::engine_version::release_tag`, ADR-16875).
//!
//! The new project's dependencies are downloaded with `cargo fetch`: building the engine downloads
//! neither the templates' build dependencies nor other platforms' crates, and the agent protocol's
//! `agent.build_game` runs cargo offline. A failed download is a warning, and `--no-fetch` skips it.
//!
//! `--gameplay`, `--starter`, `--platforms` and `--seat` answer the spec 143 § 3.2 choices. With no
//! name, on a terminal (stdin and stderr), `regia new` asks the six choices in order and Enter takes
//! the default (§ 3.6); without a terminal it never asks.

use std::io::{BufRead, IsTerminal as _, Write};
use std::path::{Path, PathBuf};
use std::process::Stdio;

use anyhow::{Context, bail};
use clap::Args;
use regia_cli::distribution::EngineSource;
use serde_json::json;

/// Create a project from a template.
#[derive(Debug, Args)]
pub struct NewArgs {
    /// Project display name. The directory and crate name are the snake_case form. Without it,
    /// on a terminal, `regia new` asks the choices in order; without a terminal it is required.
    pub name: Option<String>,
    /// Template id: `blank`, `first_person`, `third_person`, `top_down`, `quick` (one crate, one
    /// `main.rs`), or `net-game` (also `net_game`: dedicated server, client and game crates).
    /// Default `blank`; the terminal questions offer `first_person`.
    #[arg(long)]
    pub template: Option<String>,
    /// Gameplay variant: `visual` or `rust` (default: the template's first, Visual when offered).
    #[arg(long, conflicts_with = "list_templates")]
    pub gameplay: Option<String>,
    /// Starter content: `on`, `off` or a pack id (default: the template's starter pack).
    #[arg(long, conflicts_with = "list_templates")]
    pub starter: Option<String>,
    /// Target platforms, comma separated: `linux,windows,macos,android,ios,deck,web` (default: the
    /// host OS). Written to `Regia.toml [platforms.*] enabled`.
    #[arg(long, conflicts_with = "list_templates")]
    pub platforms: Option<String>,
    /// Agent seat: `drive`, `assist` or `off` (default `assist`). Written to `Regia.toml [agent] seat`.
    #[arg(long, conflicts_with = "list_templates")]
    pub seat: Option<String>,
    /// Directory to create the project in (default: the current directory).
    #[arg(long)]
    pub path: Option<PathBuf>,
    /// Where the project's engine crates come from (spec 94): `path:<dir>` (an engine checkout or a
    /// release; relative = inside the project), `git:<url>#<tag>` or `registry:<name>[@<version>]`.
    /// Default: the engine checkout this `regia` runs from (`REGIA_ENGINE_DIR`, or the checkout
    /// around the executable), then the engine folder `regia setup` recorded; a downloaded `regia`
    /// with neither uses the public repository at the tag it was released with, such as
    /// `git:https://github.com/Regia-Engine/Regia-Engine#2026.12.24`, or at `v<version>` when it is not a
    /// release build.
    #[arg(long)]
    pub engine_source: Option<String>,
    /// Print the template ids with a one-line description each, and create nothing.
    #[arg(long)]
    pub list_templates: bool,
    /// With `--list-templates`: print `{"schema": 1, "templates": [{"id", "description", "dimension",
    /// "gameplay", "gallery", "thumbnail"}]}` (`dimension` is `"2d"` or `"3d"`, `gameplay` lists the
    /// variants with the default first, `gallery: false` means listed under "More").
    #[arg(long, requires = "list_templates")]
    pub json: bool,
    /// Write a project-local .mcp.json entry that starts with the core agent toolset.
    #[arg(long, conflicts_with = "list_templates")]
    pub mcp_core_toolsets: bool,
    /// Do not download the new project's dependencies (`cargo fetch`). Without them an offline
    /// build of the project fails until `cargo fetch` has run in it.
    #[arg(long, conflicts_with = "list_templates")]
    pub no_fetch: bool,
}

/// The `--list-templates` report.
pub(crate) fn templates_report(json_out: bool) -> String {
    if json_out {
        let rows: Vec<_> = regia_templates::descriptors()
            .iter()
            .map(|d| {
                let gameplay: Vec<&str> = d.gameplay.iter().map(|g| g.as_str()).collect();
                json!({
                    "id": d.id,
                    "description": d.summary,
                    "dimension": d.dimension.as_str(),
                    "gameplay": gameplay,
                    "gallery": d.gallery,
                    "thumbnail": d.thumbnail,
                })
            })
            .collect();
        return json!({"schema": 1, "templates": rows}).to_string();
    }
    let width = regia_templates::TEMPLATE_IDS
        .iter()
        .map(|id| id.len())
        .max()
        .unwrap_or(0);
    regia_templates::TEMPLATE_DESCRIPTIONS
        .iter()
        .map(|(id, description)| format!("{id:width$}  {description}\n"))
        .collect()
}

/// The engine folder a project created without `--engine-source` path-depends on: the checkout this
/// `regia` runs from (ADR-10544), else the engine folder `regia setup` recorded (ADR-10187); `None`
/// when neither is an engine folder.
fn default_engine_dir() -> Option<PathBuf> {
    pick_engine_dir(
        regia_cli::new_project::engine_checkout(),
        super::setup::state::recorded_engine_dir(),
    )
}

/// [`default_engine_dir`]'s order over explicit inputs.
fn pick_engine_dir(checkout: Option<PathBuf>, recorded: Option<PathBuf>) -> Option<PathBuf> {
    checkout.or_else(|| recorded.filter(|dir| regia_cli::new_project::is_engine_dir(dir)))
}

/// Creates the project and prints its root.
pub fn run(args: &NewArgs) -> anyhow::Result<()> {
    if args.list_templates {
        print!("{}", templates_report(args.json));
        if args.json {
            println!();
        }
        return Ok(());
    }
    let terminal = std::io::stdin().is_terminal() && std::io::stderr().is_terminal();
    let answers = if args.name.is_none() && terminal {
        let stdin = std::io::stdin();
        ask_choices(args, &mut stdin.lock(), &mut std::io::stderr())?
    } else {
        answers_from_flags(args)?
    };
    let name = answers.name.as_str();
    let parent = match &args.path {
        Some(path) => path.clone(),
        None => std::env::current_dir().context("cannot read the current directory")?,
    };
    create_project(
        name,
        &answers.template,
        answers.options,
        &parent,
        args.engine_source.as_deref(),
        default_engine_dir().as_deref(),
    )?;
    if args.mcp_core_toolsets {
        let project = parent
            .join(regia_cli::new_project::crate_name_for(name)?)
            .canonicalize()?;
        let executable = std::env::current_exe().context("cannot locate regia for MCP onboarding")?;
        let config = json!({"mcpServers":{"regia":{"command":executable,"args":["mcp","--project",project,"--toolsets","core"]}}});
        let temporary = project.join(".mcp.json.pending");
        {
            use std::io::Write as _;
            let mut file = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&temporary)
                .context("cannot create MCP onboarding settings")?;
            file.write_all(&serde_json::to_vec_pretty(&config)?)
                .context("cannot write MCP onboarding settings")?;
        }
        std::fs::rename(&temporary, project.join(".mcp.json"))
            .context("cannot install MCP onboarding settings")?;
    }
    if !args.no_fetch {
        let project = parent.join(regia_cli::new_project::crate_name_for(name)?);
        if let Err(err) = fetch_dependencies(&project) {
            eprintln!(
                "warning: the project's dependencies were not downloaded ({err:#}): run `cargo fetch` in {} \
                 before the first offline build",
                project.display()
            );
        }
    }
    Ok(())
}

/// Downloads every crate `project` resolves to, for every platform, and writes its `Cargo.lock`.
/// Stdout stays the project path alone, so cargo's goes to stderr.
fn fetch_dependencies(project: &Path) -> anyhow::Result<()> {
    eprintln!("downloading the project's dependencies (cargo fetch)");
    let mut command = regia_core::program::command("cargo");
    super::package::scrub_outer_cargo_pkg_env(&mut command);
    let status = command
        .arg("fetch")
        .current_dir(project)
        .stdin(Stdio::null())
        .stdout(std::io::stderr())
        .status()
        .context("cannot run cargo")?;
    if !status.success() {
        bail!("cargo fetch: {status}");
    }
    Ok(())
}

/// The six spec 143 § 3.2 answers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Answers {
    /// Project display name.
    pub name: String,
    /// Template id or alias.
    pub template: String,
    /// Gameplay, starter, platforms and seat.
    pub options: regia_templates::CreationOptions,
}

/// The template `regia new` uses without `--template` and without a terminal.
const FLAG_DEFAULT_TEMPLATE: &str = "blank";
/// The template the terminal questions offer (`docs/specs/143` § 3.2, the 3D default).
const ASK_DEFAULT_TEMPLATE: &str = "first_person";
/// The name the terminal questions offer.
const ASK_DEFAULT_NAME: &str = "My Game";

/// The answers from the flags alone (no terminal, or a name on the command line).
fn answers_from_flags(args: &NewArgs) -> anyhow::Result<Answers> {
    let Some(name) = args.name.clone() else {
        bail!("a project name is required (give one, or run `regia new` on a terminal to be asked)");
    };
    let options = regia_templates::CreationOptions::parse(
        args.gameplay.as_deref(),
        args.starter.as_deref(),
        args.platforms.as_deref(),
        args.seat.as_deref(),
    )?;
    Ok(Answers {
        name,
        template: args
            .template
            .clone()
            .unwrap_or_else(|| FLAG_DEFAULT_TEMPLATE.to_owned()),
        options,
    })
}

/// Asks one question on `out`, reads one line from `input`, and returns the trimmed answer, or
/// `default` for an empty line or end of input. `check` refuses an answer with a message, and the
/// question is asked again (at most three times).
fn ask_one(
    input: &mut dyn BufRead,
    out: &mut dyn Write,
    question: &str,
    default: &str,
    check: &dyn Fn(&str) -> Result<(), String>,
) -> anyhow::Result<String> {
    for _ in 0..3 {
        write!(out, "{question} [{default}]: ")?;
        out.flush()?;
        let mut line = String::new();
        let read = input.read_line(&mut line)?;
        let answer = match line.trim() {
            "" => default,
            text => text,
        };
        match check(answer) {
            Ok(()) => return Ok(answer.to_owned()),
            Err(message) if read == 0 => bail!("{message}"),
            Err(message) => writeln!(out, "  {message}")?,
        }
    }
    bail!("no valid answer to \"{question}\"")
}

/// Asks the spec 143 § 3.2 questions in order: template, gameplay, starter content, platforms,
/// agent seat, name. A flag given on the command line is the default of its question.
pub(crate) fn ask_choices(
    args: &NewArgs,
    input: &mut dyn BufRead,
    out: &mut dyn Write,
) -> anyhow::Result<Answers> {
    writeln!(out, "Templates:")?;
    for descriptor in regia_templates::descriptors() {
        writeln!(
            out,
            "  {:14} {} {}",
            descriptor.id,
            descriptor.dimension.as_str(),
            descriptor.summary
        )?;
    }
    let template = ask_one(
        input,
        out,
        "Template",
        args.template.as_deref().unwrap_or(ASK_DEFAULT_TEMPLATE),
        &|text| match regia_templates::descriptor(text) {
            Some(_) => Ok(()),
            None => Err(format!("template_not_found: `{text}` is not a template")),
        },
    )?;
    let Some(descriptor) = regia_templates::descriptor(&template) else {
        bail!("template_not_found: `{template}` is not a template");
    };
    // Each later answer is checked against the template by the shared resolver.
    let resolves = |options: &regia_templates::CreationOptions| {
        regia_templates::creation::resolve_options(descriptor, options)
            .map(|_| ())
            .map_err(|err| err.to_string())
    };
    let mut options = regia_templates::CreationOptions::default();
    let offered: Vec<&str> = descriptor.gameplay.iter().map(|g| g.as_str()).collect();
    let gameplay = ask_one(
        input,
        out,
        &format!("Gameplay ({})", offered.join(", ")),
        args.gameplay
            .as_deref()
            .unwrap_or(offered.first().copied().unwrap_or("rust")),
        &|text| {
            let parsed = regia_templates::CreationOptions::parse(Some(text), None, None, None)
                .map_err(|e| e.to_string())?;
            resolves(&parsed)
        },
    )?;
    options.gameplay = regia_templates::GameplayChoice::parse(&gameplay).unwrap_or_default();
    let starter_default = match descriptor.starter_default {
        regia_templates::StarterDefault::Pack(_) => "on",
        regia_templates::StarterDefault::None => "off",
    };
    let starter = ask_one(
        input,
        out,
        "Starter content (on, off)",
        args.starter.as_deref().unwrap_or(starter_default),
        &|text| {
            resolves(&regia_templates::CreationOptions {
                starter: regia_templates::StarterChoice::parse(text),
                ..options.clone()
            })
        },
    )?;
    options.starter = regia_templates::StarterChoice::parse(&starter);
    let platforms = ask_one(
        input,
        out,
        &format!(
            "Target platforms, comma separated ({})",
            descriptor.platforms.join(", ")
        ),
        args.platforms
            .as_deref()
            .unwrap_or(regia_templates::creation::host_platform()),
        &|text| {
            resolves(&regia_templates::CreationOptions {
                platforms: regia_templates::creation::split_platforms(text),
                ..options.clone()
            })
        },
    )?;
    options.platforms = regia_templates::creation::split_platforms(&platforms);
    let seat = ask_one(
        input,
        out,
        "Agent seat (drive, assist, off)",
        args.seat
            .as_deref()
            .unwrap_or(regia_templates::AgentSeat::default().as_str()),
        &|text| {
            regia_templates::AgentSeat::parse(text)
                .map(|_| ())
                .map_err(|e| e.to_string())
        },
    )?;
    options.seat = regia_templates::AgentSeat::parse(&seat)?;
    let name = ask_one(input, out, "Project name", ASK_DEFAULT_NAME, &|text| {
        regia_cli::new_project::crate_name_for(text)
            .map(|_| ())
            .map_err(|e| format!("name_invalid: {e}"))
    })?;
    Ok(Answers {
        name,
        template,
        options,
    })
}

/// Creates `name` under `parent`; `fallback_engine` (the default engine folder) is written into the
/// templates when `engine_source` names no absolute local engine folder. With neither a source nor a
/// fallback, the project pins the public repository at this version's tag (ADR-10544).
pub(crate) fn create_project(
    name: &str,
    template: &str,
    options: regia_templates::CreationOptions,
    parent: &Path,
    engine_source: Option<&str>,
    fallback_engine: Option<&Path>,
) -> anyhow::Result<()> {
    // Parse the source before anything is written.
    let given = engine_source
        .map(|text| EngineSource::parse(text, regia_core::engine_version::CURRENT))
        .transpose()?;
    let source = default_source(given, fallback_engine.is_some());
    let request = regia_cli::new_project::NewProjectRequest {
        name: name.to_string(),
        template: template.to_string(),
        parent: parent.to_path_buf(),
        gameplay: Some(options.gameplay),
        starter: Some(options.starter),
        platforms: options.platforms,
        seat: options.seat,
    };
    // A `path:` source that is an absolute engine folder is written directly; anything else is
    // written with the fallback first and re-pinned below. Without a local engine the templates
    // take the source's text, and the re-pin replaces it in every manifest (ADR-10544).
    let direct = source
        .as_ref()
        .and_then(|s| s.local_dir(parent))
        .filter(|dir| dir.is_absolute() && regia_cli::new_project::is_engine_dir(dir));
    let engine_text = match (direct.as_deref().or(fallback_engine), &source) {
        (Some(engine), _) => engine.to_string_lossy().into_owned(),
        (None, Some(source)) => source.to_string(),
        (None, None) => bail!("no engine folder found and no engine source to pin"),
    };
    let took_empty = regia_cli::new_project::crate_name_for(name)
        .ok()
        .is_some_and(|slug| parent.join(slug).is_dir());
    let created = regia_cli::new_project::create_with_engine(&request, &engine_text)?;
    let completed = (|| -> anyhow::Result<()> {
        if let Some(source) = &source {
            let edits = regia_cli::distribution::rewrite_pin(&created.root, source)
                .with_context(|| format!("cannot pin the new project to {source}"))?;
            for edit in &edits {
                let path = created.root.join(&edit.file);
                std::fs::write(&path, &edit.text)
                    .with_context(|| format!("cannot write {}", path.display()))?;
            }
            eprintln!("engine: {source}");
        }
        // Seed the engine's tested dependency versions after the pin is resolved. Git and
        // registry sources carry no local lockfile.
        let engine_dir = match &source {
            Some(source) => source.local_dir(&created.root),
            None => fallback_engine.map(Path::to_path_buf),
        };
        if let Some(dir) = engine_dir
            && regia_cli::distribution::seed_lockfile(&created.root, &dir)?
        {
            eprintln!("Cargo.lock: seeded from {}", dir.display());
        }
        Ok(())
    })();
    if let Err(error) = completed {
        if let Err(cleanup) = remove_partial_project(&created.root, took_empty) {
            return Err(error.context(format!(
                "cannot remove partial project {}: {cleanup}",
                created.root.display()
            )));
        }
        return Err(error);
    }
    for warning in &created.warnings {
        eprintln!("warning: {warning}");
    }
    println!("{}", created.root.display());
    // Ask once, on a terminal, whether to share crash logs (spec 28 § 10.1; default no).
    super::logs::first_run_prompt();
    Ok(())
}

/// Restores the target after a pin or lockfile failure; symlinks are removed without following them.
fn remove_partial_project(root: &Path, keep_empty: bool) -> std::io::Result<()> {
    if !keep_empty {
        return std::fs::remove_dir_all(root);
    }
    for entry in std::fs::read_dir(root)? {
        let path = entry?.path();
        if std::fs::symlink_metadata(&path)?.is_dir() {
            std::fs::remove_dir_all(path)?;
        } else {
            std::fs::remove_file(path)?;
        }
    }
    Ok(())
}

/// The engine source `regia new` pins: the one given; none (the local checkout) when this `regia`
/// runs from a checkout; else the public repository at the tag of this build (ADR-10544,
/// ADR-16875), so a downloaded release creates a project that builds.
fn default_source(given: Option<EngineSource>, has_checkout: bool) -> Option<EngineSource> {
    given.or_else(|| (!has_checkout).then(|| public_source(regia_core::engine_version::release_tag())))
}

/// The public engine repository at `tag`.
fn public_source(tag: String) -> EngineSource {
    EngineSource::Git {
        url: crate::commands::package::package_legal::ENGINE_SOURCE_URL.to_owned(),
        tag,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pin_failure_leaves_no_partial_project() {
        let parent = regia_test_utils::unique_temp_dir("new-pin-rollback");
        let invalid_engine = parent.join("empty_engine");
        std::fs::create_dir(&invalid_engine).expect("empty engine");
        let source = format!("path:{}", invalid_engine.display());
        for empty_target in [false, true] {
            let projects = parent.join(if empty_target { "empty" } else { "fresh" });
            let root = projects.join("pin_game");
            if empty_target {
                std::fs::create_dir_all(&root).expect("empty target");
            }
            let result = create_project(
                "Pin Game",
                "blank",
                Default::default(),
                &projects,
                Some(&source),
                None,
            );
            assert!(result.is_err(), "an empty engine has no dependency crates");
            if empty_target {
                assert!(root.is_dir(), "preserve the preexisting directory");
                assert!(std::fs::read_dir(&root).expect("target").next().is_none());
            } else {
                assert!(!root.exists(), "a failed pin must remove the partial scaffold");
            }
        }
        std::fs::remove_dir_all(parent).expect("cleanup");
    }

    /// ADR-10544: a release `regia` outside any checkout pins the public repository at its own tag;
    /// inside a checkout, or with `--engine-source`, nothing changes.
    #[test]
    fn a_regia_without_a_checkout_pins_the_public_tag() {
        let version = regia_core::engine_version::CURRENT;
        assert_eq!(
            default_source(None, false),
            Some(EngineSource::Git {
                url: "https://github.com/Regia-Engine/Regia-Engine".to_owned(),
                tag: format!("v{version}"),
            })
        );
        assert_eq!(
            default_source(None, false).map(|s| s.to_string()),
            Some(format!(
                "git:https://github.com/Regia-Engine/Regia-Engine#v{version}"
            ))
        );
        assert_eq!(default_source(None, true), None);
        let given = EngineSource::parse("path:/opt/engine", version).ok();
        assert_eq!(default_source(given.clone(), false), given);
        assert_eq!(default_source(given.clone(), true), given);
    }

    /// ADR-10544: a project created without a local checkout is re-pinned to the git tag in every
    /// manifest; no engine dependency keeps the placeholder path.
    #[test]
    fn a_project_without_a_checkout_builds_against_the_git_tag() -> anyhow::Result<()> {
        let parent = regia_test_utils::unique_temp_dir("new-no-checkout");
        let Some(source) = default_source(None, false) else {
            anyhow::bail!("no default source");
        };
        let created = regia_cli::new_project::create_with_engine(
            &regia_cli::new_project::NewProjectRequest {
                name: "Downloaded".into(),
                template: "blank".into(),
                parent: parent.clone(),
                ..Default::default()
            },
            &source.to_string(),
        )?;
        let edits = regia_cli::distribution::rewrite_pin(&created.root, &source)?;
        assert!(!edits.is_empty());
        for edit in &edits {
            std::fs::write(created.root.join(&edit.file), &edit.text)?;
        }
        let game = std::fs::read_to_string(created.root.join("game/Cargo.toml"))?;
        let version = regia_core::engine_version::CURRENT;
        assert!(
            game.contains("https://github.com/Regia-Engine/Regia-Engine"),
            "{game}"
        );
        assert!(game.contains(&format!("\"v{version}\"")), "{game}");
        let pin = regia_cli::distribution::read_pin(&created.root)?;
        let sources = pin.sources(&created.root);
        assert_eq!(sources, vec![source.to_string()], "{game}");
        let _ = std::fs::remove_dir_all(&parent);
        Ok(())
    }

    /// ADR-16875: a `regia` released as a weekly pins the date tag in every manifest; Cargo takes the date as a git
    /// tag without a change.
    #[test]
    fn a_weekly_regia_pins_its_date_tag_in_every_manifest() -> anyhow::Result<()> {
        let parent = regia_test_utils::unique_temp_dir("new-weekly");
        let source = public_source(regia_core::engine_version::release_tag_for(Some("2026.12.24")));
        assert_eq!(
            source.to_string(),
            "git:https://github.com/Regia-Engine/Regia-Engine#2026.12.24"
        );
        for template in ["blank", "third_person", "quick", "net_game"] {
            let created = regia_cli::new_project::create_with_engine(
                &regia_cli::new_project::NewProjectRequest {
                    name: format!("Weekly {template}"),
                    template: template.into(),
                    parent: parent.clone(),
                    ..Default::default()
                },
                &source.to_string(),
            )?;
            for edit in regia_cli::distribution::rewrite_pin(&created.root, &source)? {
                std::fs::write(created.root.join(&edit.file), &edit.text)?;
            }
            let pin = regia_cli::distribution::read_pin(&created.root)?;
            assert!(!pin.sites.is_empty(), "{template}");
            assert_eq!(
                pin.sources(&created.root),
                vec![source.to_string()],
                "{template}: every manifest names the date tag"
            );
            for site in &pin.sites {
                let text = std::fs::read_to_string(created.root.join(&site.file))?;
                assert!(text.contains("tag = \"2026.12.24\""), "{template}: {text}");
            }
        }
        let _ = std::fs::remove_dir_all(&parent);
        Ok(())
    }

    /// Spec 125 § 6.3: `regia new --list-templates --json` lists the six templates with a description.
    #[test]
    fn list_templates_json_lists_the_six_templates() {
        let doc: serde_json::Value = serde_json::from_str(&templates_report(true)).expect("json");
        assert_eq!(doc["schema"], 1);
        let ids: Vec<&str> = doc["templates"]
            .as_array()
            .expect("templates")
            .iter()
            .map(|t| t["id"].as_str().expect("id"))
            .collect();
        assert_eq!(
            ids,
            [
                "blank",
                "first_person",
                "third_person",
                "top_down",
                "quick",
                "net_game"
            ]
        );
        for t in doc["templates"].as_array().expect("templates") {
            assert!(t["description"].as_str().is_some_and(|d| !d.is_empty()));
        }
        let text = templates_report(false);
        assert_eq!(text.lines().count(), 6);
        assert!(text.starts_with("blank "), "{text}");
    }

    /// Spec 143 § 3.4: each `--list-templates --json` row carries the descriptor's dimension,
    /// gameplay variants, gallery flag and thumbnail path.
    #[test]
    fn list_templates_json_has_dimension() {
        let doc: serde_json::Value = serde_json::from_str(&templates_report(true)).expect("json");
        let rows = doc["templates"].as_array().expect("templates");
        assert_eq!(rows.len(), regia_templates::TEMPLATE_IDS.len());
        for row in rows {
            let id = row["id"].as_str().expect("id");
            assert!(
                matches!(row["dimension"].as_str(), Some("2d" | "3d")),
                "{id}: {row}"
            );
            let gameplay = row["gameplay"].as_array().expect("gameplay");
            assert!(!gameplay.is_empty(), "{id}");
            for variant in gameplay {
                assert!(matches!(variant.as_str(), Some("visual" | "rust")), "{id}: {row}");
            }
            assert!(row["gallery"].is_boolean(), "{id}: {row}");
            assert_eq!(row["thumbnail"], "assets/thumbnail.png", "{id}");
        }
        let gallery: Vec<&str> = rows
            .iter()
            .filter(|row| row["gallery"] == true)
            .map(|row| row["id"].as_str().expect("id"))
            .collect();
        assert_eq!(gallery, ["blank", "first_person", "third_person"]);
        assert_eq!(rows[0]["dimension"], "3d");
        assert_eq!(rows[0]["gameplay"], serde_json::json!(["rust"]));
    }

    fn parse_args(argv: &[&str]) -> Result<NewArgs, clap::Error> {
        use clap::Parser;
        #[derive(Parser)]
        struct W {
            #[command(flatten)]
            args: NewArgs,
        }
        W::try_parse_from(argv).map(|w| w.args)
    }

    /// Spec 143 § 3.6: the name may be left out (the terminal asks for it), but without a terminal
    /// the flag answers need one; `--json` still needs `--list-templates`.
    #[test]
    fn the_name_is_asked_on_a_terminal_and_required_without_one() {
        let bare = parse_args(&["x"]).expect("parse");
        assert!(answers_from_flags(&bare).is_err());
        assert!(parse_args(&["x", "--list-templates", "--json"]).is_ok());
        assert!(parse_args(&["x", "--json"]).is_err());
        assert!(parse_args(&["x", "--list-templates", "--seat", "off"]).is_err());
        let args = parse_args(&["x", "Game"]).expect("parse");
        assert_eq!(args.name.as_deref(), Some("Game"));
        let answers = answers_from_flags(&args).expect("answers");
        assert_eq!(answers.template, "blank");
        assert_eq!(answers.options, regia_templates::CreationOptions::default());
    }

    /// Spec 143 § 3.6: the four flags parse into the shared options; a bad seat or gameplay word
    /// is refused with its code before anything is written.
    #[test]
    fn regia_new_flags_fill_the_options() {
        let args = parse_args(&[
            "x",
            "Game",
            "--template",
            "first_person",
            "--gameplay",
            "rust",
            "--starter",
            "off",
            "--platforms",
            "linux, android",
            "--seat",
            "drive",
        ])
        .expect("parse");
        let answers = answers_from_flags(&args).expect("answers");
        assert_eq!(answers.template, "first_person");
        assert_eq!(answers.options.gameplay, regia_templates::GameplayChoice::Rust);
        assert_eq!(answers.options.starter, regia_templates::StarterChoice::None);
        assert_eq!(answers.options.platforms, ["linux", "android"]);
        assert_eq!(answers.options.seat, regia_templates::AgentSeat::Drive);
        let bad = parse_args(&["x", "Game", "--seat", "pilot"]).expect("parse");
        let err = answers_from_flags(&bad).expect_err("seat");
        assert!(err.to_string().starts_with("seat_invalid"), "{err}");
        let bad = parse_args(&["x", "Game", "--gameplay", "lua"]).expect("parse");
        let err = answers_from_flags(&bad).expect_err("gameplay");
        assert!(err.to_string().starts_with("gameplay_unavailable"), "{err}");
    }

    /// Spec 143 § 3.6: on a terminal the six questions come in order, Enter takes each default, and
    /// a refused answer is asked again.
    #[test]
    fn the_terminal_questions_come_in_order_with_defaults() {
        let args = parse_args(&["x"]).expect("parse");
        let mut out = Vec::new();
        let answers = ask_choices(&args, &mut "\n\n\n\n\n\n".as_bytes(), &mut out).expect("answers");
        let text = String::from_utf8_lossy(&out);
        let order = [
            "Template [",
            "Gameplay (",
            "Starter content",
            "Target platforms",
            "Agent seat",
            "Project name [",
        ];
        let mut at = 0;
        for question in order {
            let found = text[at..]
                .find(question)
                .unwrap_or_else(|| panic!("{question} missing after {at}: {text}"));
            at += found;
        }
        assert_eq!(answers.name, "My Game");
        assert_eq!(answers.template, "first_person");
        assert_eq!(answers.options.starter, regia_templates::StarterChoice::On);
        assert_eq!(
            answers.options.platforms,
            [regia_templates::creation::host_platform()]
        );
        assert_eq!(answers.options.seat, regia_templates::AgentSeat::Assist);
        let mut out = Vec::new();
        let answers = ask_choices(
            &args,
            &mut "nope\nblank\nvisual\nrust\noff\namiga\nlinux\npilot\noff\nTiny Game\n".as_bytes(),
            &mut out,
        )
        .expect("answers");
        let text = String::from_utf8_lossy(&out);
        assert!(text.contains("template_not_found"), "{text}");
        assert!(text.contains("gameplay_unavailable"), "{text}");
        assert!(text.contains("platform_unknown"), "{text}");
        assert!(text.contains("seat_invalid"), "{text}");
        assert_eq!(answers.template, "blank");
        assert_eq!(answers.options.gameplay, regia_templates::GameplayChoice::Rust);
        assert_eq!(answers.options.starter, regia_templates::StarterChoice::None);
        assert_eq!(answers.options.platforms, ["linux"]);
        assert_eq!(answers.options.seat, regia_templates::AgentSeat::Off);
        assert_eq!(answers.name, "Tiny Game");
    }

    fn fake_engine(root: &Path) -> PathBuf {
        let engine = root.join("engine-9.9.9");
        std::fs::create_dir_all(engine.join("crates/regia")).expect("mkdir");
        std::fs::write(
            engine.join("crates/regia/Cargo.toml"),
            "[package]\nname = \"regia\"\n",
        )
        .expect("write");
        std::fs::create_dir_all(engine.join("bin")).expect("mkdir");
        std::fs::write(engine.join("bin/regia"), b"").expect("write");
        engine
    }

    /// Spec 125 § 6.1 (amendment a): a binary whose build checkout is gone still creates a project
    /// from the engine folder next to it.
    #[test]
    fn a_binary_without_its_checkout_uses_the_engine_beside_it() {
        let dir = regia_test_utils::unique_temp_dir("new_engine_beside_exe");
        let engine = fake_engine(&dir);
        let gone = dir.join("no-such-checkout");
        let exe = engine.join("bin/regia");
        let found = regia_cli::new_project::find_engine_checkout(None, Some(&exe), None).expect("engine");
        assert_eq!(
            found.canonicalize().expect("found canonical"),
            engine.canonicalize().expect("canonical")
        );
        // The engine folder `regia setup` recorded comes next, when there is no checkout.
        let other = dir.join("elsewhere");
        let recorded = fake_engine(&other);
        let no_checkout =
            regia_cli::new_project::find_engine_checkout(None, Some(&other.join("x/regia")), None);
        assert_eq!(no_checkout, None);
        assert_eq!(
            pick_engine_dir(no_checkout, Some(recorded.clone())),
            Some(recorded.clone())
        );
        assert_eq!(
            pick_engine_dir(Some(found.clone()), Some(recorded)),
            Some(found.clone())
        );
        // A recorded folder that is no engine (moved or deleted) is not used.
        assert_eq!(pick_engine_dir(None, Some(gone.clone())), None);
        let projects = dir.join("projects");
        std::fs::create_dir_all(&projects).expect("mkdir");
        create_project(
            "My Game",
            "quick",
            Default::default(),
            &projects,
            None,
            Some(&found),
        )
        .expect("create");
        let manifest = std::fs::read_to_string(projects.join("my_game/Cargo.toml")).expect("manifest");
        let engine_text = found.to_string_lossy().replace('\\', "/");
        assert!(manifest.contains(&engine_text), "{manifest}");
        std::fs::remove_dir_all(&dir).expect("cleanup");
    }

    /// The `project` step passes `--engine-source path:<engine_dir>`: an absolute engine folder is
    /// written into the project even when the build checkout is gone.
    #[test]
    fn an_absolute_path_source_creates_without_the_checkout() {
        let dir = regia_test_utils::unique_temp_dir("new_engine_path_source");
        let engine = fake_engine(&dir);
        let projects = dir.join("projects");
        std::fs::create_dir_all(&projects).expect("mkdir");
        let source = format!("path:{}", engine.display());
        create_project(
            "Path Game",
            "quick",
            Default::default(),
            &projects,
            Some(&source),
            None,
        )
        .expect("create");
        let manifest = std::fs::read_to_string(projects.join("path_game/Cargo.toml")).expect("manifest");
        assert!(
            manifest.contains(&engine.to_string_lossy().replace('\\', "/")),
            "{manifest}"
        );
        std::fs::remove_dir_all(&dir).expect("cleanup");
    }
}
