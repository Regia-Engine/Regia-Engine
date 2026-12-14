// SPDX-License-Identifier: MPL-2.0
//! `regia new` (`docs/specs/21` § 1). The scaffolding lives in [`regia_cli::new_project`]
//! so the editor's project browser calls the same function.
//!
//! `--list-templates [--json]` prints the template ids with one line each (spec 125 § 6.3). Without
//! `--engine-source`, the engine is the checkout this `regia` runs from (`REGIA_ENGINE_DIR`, the
//! executable's folders, a debug build's checkout; ADR-10544), then the engine folder `regia setup`
//! recorded (spec 125 § 6.1, ADR-10187), else the public repository at this version's tag.

use std::path::{Path, PathBuf};

use anyhow::{Context, bail};
use clap::Args;
use regia_cli::distribution::EngineSource;
use serde_json::json;

/// Create a project from a template.
#[derive(Debug, Args)]
pub struct NewArgs {
    /// Project display name. The directory and crate name are the snake_case form.
    #[arg(required_unless_present = "list_templates")]
    pub name: Option<String>,
    /// Template id: `blank`, `first_person`, `third_person`, `top_down`, `quick` (one crate, one
    /// `main.rs`), or `net-game` (also `net_game`: dedicated server, client and game crates).
    #[arg(long, default_value = "blank")]
    pub template: String,
    /// Directory to create the project in (default: the current directory).
    #[arg(long)]
    pub path: Option<PathBuf>,
    /// Where the project's engine crates come from (spec 94): `path:<dir>` (an engine checkout or a
    /// release; relative = inside the project), `git:<url>#<tag>` or `registry:<name>[@<version>]`.
    /// Default: the engine checkout this `regia` runs from (`REGIA_ENGINE_DIR`, or the checkout
    /// around the executable), then the engine folder `regia setup` recorded; a downloaded `regia`
    /// with neither uses the public repository at this version's tag,
    /// `git:https://github.com/Regia-Engine/Regia-Engine#v<version>`.
    #[arg(long)]
    pub engine_source: Option<String>,
    /// Print the template ids with a one-line description each, and create nothing.
    #[arg(long)]
    pub list_templates: bool,
    /// With `--list-templates`: print `{"schema": 1, "templates": [{"id", "description"}]}`.
    #[arg(long, requires = "list_templates")]
    pub json: bool,
    /// Write a project-local .mcp.json entry that starts with the core agent toolset.
    #[arg(long, conflicts_with = "list_templates")]
    pub mcp_core_toolsets: bool,
}

/// The `--list-templates` report.
pub(crate) fn templates_report(json_out: bool) -> String {
    if json_out {
        let rows: Vec<_> = regia_templates::TEMPLATE_DESCRIPTIONS
            .iter()
            .map(|(id, description)| json!({"id": id, "description": description}))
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
    let Some(name) = args.name.as_deref() else {
        bail!("a project name is required");
    };
    let parent = match &args.path {
        Some(path) => path.clone(),
        None => std::env::current_dir().context("cannot read the current directory")?,
    };
    create_project(
        name,
        &args.template,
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
    Ok(())
}

/// Creates `name` under `parent`; `fallback_engine` (the default engine folder) is written into the
/// templates when `engine_source` names no absolute local engine folder. With neither a source nor a
/// fallback, the project pins the public repository at this version's tag (ADR-10544).
pub(crate) fn create_project(
    name: &str,
    template: &str,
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
    let created = regia_cli::new_project::create_with_engine(&request, &engine_text)?;
    if let Some(source) = &source {
        let edits = regia_cli::distribution::rewrite_pin(&created.root, source).with_context(|| {
            format!(
                "created {} with the default engine pin, but cannot pin it to {source}",
                created.root.display()
            )
        })?;
        for edit in &edits {
            let path = created.root.join(&edit.file);
            std::fs::write(&path, &edit.text).with_context(|| format!("cannot write {}", path.display()))?;
        }
        eprintln!("engine: {source}");
    }
    // The engine's tested dependency versions (spec 94 § 3.2): from the path engine, or the
    // default engine folder; git and registry sources carry no local lockfile.
    let engine_dir = match &source {
        Some(source) => source.local_dir(&created.root),
        None => fallback_engine.map(Path::to_path_buf),
    };
    if let Some(dir) = engine_dir
        && regia_cli::distribution::seed_lockfile(&created.root, &dir)?
    {
        eprintln!("Cargo.lock: seeded from {}", dir.display());
    }
    println!("{}", created.root.display());
    // Ask once, on a terminal, whether to share crash logs (spec 28 § 10.1; default no).
    super::logs::first_run_prompt();
    Ok(())
}

/// The engine source `regia new` pins: the one given; none (the local checkout) when this `regia`
/// runs from a checkout; else the public repository at this version's tag (ADR-10544), so a
/// downloaded release creates a project that builds.
fn default_source(given: Option<EngineSource>, has_checkout: bool) -> Option<EngineSource> {
    given.or_else(|| {
        (!has_checkout).then(|| EngineSource::Git {
            url: crate::commands::package::package_legal::ENGINE_SOURCE_URL.to_owned(),
            tag: format!("v{}", regia_core::engine_version::CURRENT),
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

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

    #[test]
    fn the_name_is_optional_only_with_list_templates() {
        use clap::Parser;
        #[derive(Parser)]
        struct W {
            #[command(flatten)]
            args: NewArgs,
        }
        assert!(W::try_parse_from(["x"]).is_err());
        assert!(W::try_parse_from(["x", "--list-templates", "--json"]).is_ok());
        assert!(W::try_parse_from(["x", "--json"]).is_err());
        let w = W::try_parse_from(["x", "Game"]).expect("parse");
        assert_eq!(w.args.name.as_deref(), Some("Game"));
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
        assert_eq!(found, engine.canonicalize().expect("canonical"));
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
        create_project("My Game", "quick", &projects, None, Some(&found)).expect("create");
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
        create_project("Path Game", "quick", &projects, Some(&source), None).expect("create");
        let manifest = std::fs::read_to_string(projects.join("path_game/Cargo.toml")).expect("manifest");
        assert!(
            manifest.contains(&engine.to_string_lossy().replace('\\', "/")),
            "{manifest}"
        );
        std::fs::remove_dir_all(&dir).expect("cleanup");
    }
}
