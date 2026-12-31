// SPDX-License-Identifier: MPL-2.0
//! Blank-project scaffolding for the editor (`docs/specs/19` § 6, `docs/specs/23` § 8).
//!
//! Engine discovery and the editor's unsupported-template adapter around the shared
//! `regia_templates::create_project`. The editor never depends on the CLI crate.

use std::path::{Path, PathBuf};

use regia_project_upgrade::distribution::EngineSource;

/// The shared creation request.
pub(crate) type NewProjectRequest = regia_templates::NewProjectRequest;
/// The shared creation result.
pub(crate) type CreatedProject = regia_templates::CreatedProject;

/// Why scaffolding refused.
#[derive(Debug, thiserror::Error)]
pub(crate) enum NewProjectError {
    /// The template is not one the engine ships (same set as `regia new`).
    #[error(
        "unknown template `{0}` (this engine ships `blank`, `first_person`, `third_person`, `top_down`, `net_game` and `quick`)"
    )]
    UnknownTemplate(String),
    /// The template exists but the editor cannot create it (`quick` has no `Regia.toml` to open).
    #[error(
        "template `{0}` is a single-crate project with no Regia.toml; create it with `regia new --template quick`"
    )]
    Unavailable(String),
    /// The name cannot become a Rust package name, or it would break the TOML.
    #[error("name `{0}` is empty, not a valid crate name, or contains quotes")]
    BadName(String),
    /// The destination exists and is not an empty directory.
    #[error("project directory already exists: {0}")]
    Exists(String),
    /// A write failed, or the engine checkout could not be resolved.
    #[error("{0}")]
    Io(String),
    /// A gameplay, starter, platform or seat choice was refused.
    #[error("{0}")]
    Option(#[from] regia_templates::CreationError),
}

impl NewProjectError {
    /// The agent error code (`docs/specs/143` § 3.7), the same set `regia_cli::new_project` reports.
    pub(crate) fn code(&self) -> &'static str {
        match self {
            Self::UnknownTemplate(_) => "template_not_found",
            Self::Unavailable(_) => "template_unavailable",
            Self::BadName(_) => "name_invalid",
            Self::Exists(_) => "target_exists",
            Self::Io(_) => "location_not_writable",
            Self::Option(err) => err.code(),
        }
    }
}

/// The public engine repository a project pins when the editor runs from no checkout: the
/// place `regia_cli`'s `package_legal::ENGINE_SOURCE_URL` names (the two Tools crates cannot share
/// the constant, see the module header).
const ENGINE_REPOSITORY: &str = "https://github.com/Regia-Engine/Regia-Engine";

/// The engine a new project's manifests point at: the checkout this editor runs from, else the
/// public repository at the tag of this build, the source `regia new` pins outside a checkout
/// (ADR-10544, ADR-16875), so an installed editor writes a project that builds.
pub(crate) fn new_project_engine(checkout: Option<PathBuf>) -> EngineSource {
    match checkout {
        Some(dir) => EngineSource::Path(dir),
        None => public_source(regia_core::engine_version::release_tag()),
    }
}

/// The public engine repository at `tag`.
fn public_source(tag: String) -> EngineSource {
    EngineSource::Git {
        url: ENGINE_REPOSITORY.to_owned(),
        tag,
    }
}

/// The engine checkout this editor runs from (ADR-10544, the rule of
/// `regia_cli::new_project::engine_checkout`): `REGIA_ENGINE_DIR` when it names a checkout; else
/// the nearest ancestor of the running executable that holds `crates/regia/Cargo.toml`; else, in
/// debug builds only, the checkout this binary was compiled in. A release build carries no build
/// directory (ADR-10354). The samples browser lists the same checkout, and the extension host
/// defaults to it.
pub(crate) fn engine_checkout() -> Option<PathBuf> {
    let override_dir = regia_core::brand::env_var("REGIA_ENGINE_DIR")
        .ok()
        .map(PathBuf::from);
    let exe = std::env::current_exe().ok();
    find_engine_checkout(override_dir, exe.as_deref(), compiled_checkout())
}

/// The checkout a debug build was compiled in; `None` in release builds, so the path is not in
/// the binary (ADR-10354, ADR-10544).
fn compiled_checkout() -> Option<PathBuf> {
    #[cfg(debug_assertions)]
    {
        Some(Path::new(env!("CARGO_MANIFEST_DIR")).join("../.."))
    }
    #[cfg(not(debug_assertions))]
    {
        None
    }
}

/// The override, the executable's ancestors, then the compiled-in checkout: the first directory
/// with `crates/regia/Cargo.toml`, canonicalized when it can be, without Windows' verbatim `\\?\`
/// prefix (Cargo refuses `path = "//?/C:/…"`, ADR-10616).
fn find_engine_checkout(
    override_dir: Option<PathBuf>,
    exe: Option<&Path>,
    compiled: Option<PathBuf>,
) -> Option<PathBuf> {
    let is_checkout = |dir: &Path| dir.join("crates/regia/Cargo.toml").is_file();
    let from_exe = exe.and_then(|exe| {
        exe.ancestors()
            .skip(1)
            .find(|dir| is_checkout(dir))
            .map(Path::to_path_buf)
    });
    override_dir
        .into_iter()
        .chain(from_exe)
        .chain(compiled)
        .find(|dir| is_checkout(dir))
        .map(|dir| regia_core::project_path::canonicalize_plain(&dir).unwrap_or(dir))
}

/// Turns a display name into a Rust package name (`"My Game"` → `my_game`), by the rule
/// `regia new` and the editor share (`regia_templates::project_crate_name`): Rust and Java
/// reserved words and Windows device names are refused.
pub(crate) fn crate_name_for(name: &str) -> Result<String, NewProjectError> {
    regia_templates::crate_name_for(name).map_err(Into::into)
}

impl From<regia_templates::NewProjectError> for NewProjectError {
    fn from(error: regia_templates::NewProjectError) -> Self {
        match error {
            regia_templates::NewProjectError::UnknownTemplate(id) => Self::UnknownTemplate(id),
            regia_templates::NewProjectError::BadName(name) => Self::BadName(name),
            regia_templates::NewProjectError::Exists(path) => Self::Exists(path),
            regia_templates::NewProjectError::Io(message) => Self::Io(message),
            regia_templates::NewProjectError::Option(error) => Self::Option(error),
        }
    }
}

/// Creates the project directory and returns it, against [`engine_checkout`] (see
/// [`create_against_with_progress`]).
///
/// Reports nothing. [`create_with_progress`] is the same write with a callback per file.
///
/// # Errors
///
/// As [`create_against_with_progress`].
pub(crate) fn create(request: &NewProjectRequest) -> Result<CreatedProject, NewProjectError> {
    create_with_progress(request, &mut |_| {})
}

/// [`create`] that reports each file after it is on disk (spec 143 § 3.5, spec 61 § 6).
///
/// # Errors
///
/// As [`create`].
pub(crate) fn create_with_progress(
    request: &NewProjectRequest,
    progress: &mut dyn FnMut(regia_templates::ProjectWriteProgress<'_>),
) -> Result<CreatedProject, NewProjectError> {
    create_against_with_progress(request, engine_checkout(), progress)
}

/// Creates the project directory against `checkout`, the engine folder its manifests point at.
/// With none, the templates are written with the public repository's source text and every
/// engine dependency is then re-pinned to it (`regia new`'s order, ADR-10544); no `Cargo.lock`
/// is seeded, because there is no local engine to take it from.
///
/// # Errors
///
/// Unknown template, a name that is not a crate name, a refused option, a destination that
/// already exists, an engine path with a quote, a re-pin that fails (what was written is
/// removed), or an IO failure.
fn create_against_with_progress(
    request: &NewProjectRequest,
    checkout: Option<PathBuf>,
    progress: &mut dyn FnMut(regia_templates::ProjectWriteProgress<'_>),
) -> Result<CreatedProject, NewProjectError> {
    create_from(request, new_project_engine(checkout), progress)
}

/// Creates a project whose engine dependencies come from `source`; see [`create_against_with_progress`].
fn create_from(
    request: &NewProjectRequest,
    source: EngineSource,
    progress: &mut dyn FnMut(regia_templates::ProjectWriteProgress<'_>),
) -> Result<CreatedProject, NewProjectError> {
    let descriptor = regia_templates::validate_project_request(request).map_err(NewProjectError::from)?;
    if descriptor.kind == regia_templates::TemplateKind::Minimal {
        return Err(NewProjectError::Unavailable(descriptor.id.clone()));
    }
    let (engine_text, engine_dir) = match &source {
        EngineSource::Path(engine) => (
            regia_core::project_path::strip_verbatim(engine)
                .to_string_lossy()
                .replace('\\', "/"),
            Some(engine.as_path()),
        ),
        other => (other.to_string(), None),
    };
    // An empty target folder is a valid destination; a failed re-pin leaves it empty again.
    let target_existed = request.parent.join(crate_name_for(&request.name)?).is_dir();
    let created = regia_templates::create_project(
        request,
        &engine_text,
        &regia_core::engine_version::CURRENT.line().to_string(),
        engine_dir,
        true,
        progress,
    )
    .map_err(NewProjectError::from)?;
    // The templates name the engine by path; the source text written into those slots is replaced
    // here by a dependency on the repository at the tag, in every manifest.
    if engine_dir.is_none()
        && let Err(err) = pin_engine(&created.root, &source)
    {
        let _ = std::fs::remove_dir_all(&created.root);
        if target_existed {
            let _ = std::fs::create_dir(&created.root);
        }
        return Err(err);
    }
    // The utility panel's starter sample; a failure removes what was written, as a failed re-pin does.
    let remove_created = || {
        let _ = std::fs::remove_dir_all(&created.root);
        if target_existed {
            let _ = std::fs::create_dir(&created.root);
        }
    };
    let starter = match crate::utility_panel::install_starter_files(&created.root) {
        Ok(starter) => starter,
        Err(err) => {
            remove_created();
            return Err(NewProjectError::Io(err));
        }
    };
    if !starter.failed.is_empty() {
        remove_created();
        return Err(NewProjectError::Io(format!(
            "utility panel starter: {}",
            starter.failed.join("; ")
        )));
    }
    tracing::info!(
        target: "regia_editor",
        "created project {} ({}) against {source}",
        created.root.display(),
        created.crate_name
    );
    Ok(created)
}

/// Rewrites every engine dependency of the project at `root` to `source`.
fn pin_engine(root: &Path, source: &EngineSource) -> Result<(), NewProjectError> {
    let edits = regia_project_upgrade::distribution::rewrite_pin(root, source)
        .map_err(|err| NewProjectError::Io(format!("cannot pin the new project to {source}: {err}")))?;
    for edit in &edits {
        let path = root.join(&edit.file);
        regia_agent::confined_fs::write(&path, &edit.text)
            .map_err(|err| NewProjectError::Io(format!("cannot write {}: {err}", path.display())))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lockfile_write_failure_rolls_back_the_whole_project() {
        for empty_target in [false, true] {
            let parent = regia_test_utils::unique_temp_dir("scaffold-lock-rollback");
            let root = parent.join("lock_game");
            if empty_target {
                std::fs::create_dir_all(&root).expect("empty target");
            }
            let result = create_with_progress(
                &NewProjectRequest {
                    name: "Lock Game".into(),
                    template: "blank".into(),
                    parent: parent.clone(),
                    ..Default::default()
                },
                &mut |step| {
                    if step.done == 1 {
                        std::fs::create_dir(root.join("Cargo.lock")).expect("block lockfile write");
                    }
                },
            );
            assert!(matches!(result, Err(NewProjectError::Io(_))), "{result:?}");
            if empty_target {
                assert!(root.is_dir(), "preserve the preexisting empty directory");
                assert!(std::fs::read_dir(&root).expect("target").next().is_none());
            } else {
                assert!(
                    !root.exists(),
                    "remove the partial project after a lockfile failure"
                );
            }
            std::fs::remove_dir_all(parent).expect("cleanup");
        }
    }

    /// ADR-10544: a release editor outside any checkout finds none; inside one (or with the
    /// override) it does, and a directory without `crates/regia` is never taken.
    #[test]
    fn the_engine_checkout_is_found_at_run_time() {
        let root = regia_test_utils::unique_temp_dir("scaffold-checkout");
        let engine = root.join("engine");
        std::fs::create_dir_all(engine.join("crates/regia")).expect("engine dir");
        std::fs::write(engine.join("crates/regia/Cargo.toml"), "[package]\n").expect("manifest");
        let exe = engine.join("target/release/regia-editor");
        let lone = root.join("download");
        std::fs::create_dir_all(&lone).expect("download dir");
        let lone_exe = lone.join("regia-editor");
        let found = Some(regia_core::project_path::canonicalize_plain(&engine).expect("canonical"));
        assert_eq!(find_engine_checkout(None, Some(&exe), None), found);
        assert_eq!(find_engine_checkout(None, Some(&lone_exe), None), None);
        assert_eq!(
            find_engine_checkout(Some(lone.clone()), Some(&lone_exe), None),
            None
        );
        assert_eq!(
            find_engine_checkout(Some(engine.clone()), Some(&lone_exe), None),
            found
        );
        assert_eq!(find_engine_checkout(None, Some(&lone_exe), Some(engine)), found);
        assert!(engine_checkout().is_some_and(|dir| dir.join("crates/regia_editor/Cargo.toml").is_file()));
        let _ = std::fs::remove_dir_all(&root);
    }

    /// KI-ED-012: an editor with no engine checkout (an installed release) creates a project whose
    /// every engine dependency is the public repository at this build's tag, as `regia new` does
    /// there (ADR-10544), instead of refusing; no lockfile is seeded and no slot text is left.
    #[test]
    fn a_new_project_without_a_checkout_pins_the_public_tag() {
        let parent = regia_test_utils::unique_temp_dir("scaffold-no-checkout");
        let created = create_against_with_progress(
            &NewProjectRequest {
                name: "Shelf Game".into(),
                template: "third_person".into(),
                parent: parent.clone(),
                ..Default::default()
            },
            None,
            &mut |_| {},
        )
        .expect("an editor with no checkout still creates a project");
        let tag = format!("v{}", regia_core::engine_version::CURRENT);
        for manifest in ["game/Cargo.toml", "launcher/Cargo.toml", "android/Cargo.toml"] {
            let text = std::fs::read_to_string(created.root.join(manifest)).expect("manifest");
            assert!(
                text.contains(ENGINE_REPOSITORY),
                "{manifest} names the repository: {text}"
            );
            assert!(
                !text.contains("path = \"git:"),
                "{manifest} keeps no slot text: {text}"
            );
        }
        assert!(
            !created.root.join("Cargo.lock").exists(),
            "no local engine, no seeded lock"
        );
        let pin = regia_project_upgrade::distribution::read_pin(&created.root).expect("pin reads back");
        assert_eq!(
            pin.sources(&created.root),
            vec![format!("git:{ENGINE_REPOSITORY}#{tag}")],
            "one engine source, the public tag"
        );
        let _ = std::fs::remove_dir_all(&parent);
    }

    /// ADR-16875: an editor released as a weekly pins the date tag in every manifest, as `regia new` does.
    #[test]
    fn a_weekly_editor_pins_its_date_tag_in_every_manifest() {
        let parent = regia_test_utils::unique_temp_dir("scaffold-weekly");
        let source = public_source(regia_core::engine_version::release_tag_for(Some("2026.12.24")));
        for template in ["blank", "third_person", "net_game"] {
            let created = create_from(
                &NewProjectRequest {
                    name: format!("Weekly {template}"),
                    template: template.into(),
                    parent: parent.clone(),
                    ..Default::default()
                },
                source.clone(),
                &mut |_| {},
            )
            .expect("an editor with no checkout still creates a project");
            let pin = regia_project_upgrade::distribution::read_pin(&created.root).expect("pin reads back");
            assert!(!pin.sites.is_empty(), "{template}");
            assert_eq!(
                pin.sources(&created.root),
                vec![format!("git:{ENGINE_REPOSITORY}#2026.12.24")],
                "{template}: one engine source, the date tag"
            );
        }
        let _ = std::fs::remove_dir_all(&parent);
    }

    fn temp_parent(label: &str) -> PathBuf {
        static NEXT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("regia-editor-new-{label}-{n}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("parent");
        dir
    }

    #[test]
    fn crate_names_are_snake_case_and_reject_junk() {
        assert_eq!(crate_name_for("My Game").expect("name"), "my_game");
        assert_eq!(crate_name_for("hello-world").expect("name"), "hello_world");
        assert!(crate_name_for("").is_err());
        assert!(crate_name_for("123abc").is_err());
        assert!(crate_name_for("fn").is_err());
        assert!(crate_name_for("say \"hi\"").is_err());
    }

    /// Spec 61 § 2.1 `generate` and § 10 test 2: a template that cannot be filled in (here the name
    /// itself carries a placeholder) writes nothing, so a retry with a good name is not refused.
    #[test]
    fn a_failed_generation_leaves_no_partial_project() {
        let parent = temp_parent("partial");
        let result = create(&NewProjectRequest {
            name: "Hello {{oops}}".into(),
            template: "blank".into(),
            parent: parent.clone(),
            ..Default::default()
        });
        assert!(matches!(result, Err(NewProjectError::Io(_))), "{result:?}");
        assert!(!parent.join("hello_oops").exists(), "nothing remains");
        let _ = std::fs::remove_dir_all(&parent);
    }

    /// Spec 61 § 2.1 `location`: an existing empty folder is a valid target.
    #[test]
    fn an_empty_target_folder_is_used() {
        let parent = temp_parent("empty_target");
        std::fs::create_dir(parent.join("my_game")).expect("empty folder");
        let created = create(&NewProjectRequest {
            name: "My Game".into(),
            template: "blank".into(),
            parent: parent.clone(),
            ..Default::default()
        })
        .expect("an empty folder is free");
        assert!(created.root.join("Regia.toml").is_file());
        let _ = std::fs::remove_dir_all(&parent);
    }

    /// The project browser refuses the names `regia new` refuses (spec 61 § 1: one create path):
    /// Java keywords, because the crate name is the Android application id's last segment
    /// (ADR-5291), and Windows device names, because it is the project folder (spec 61 § 11).
    #[test]
    fn java_keywords_and_device_names_are_refused_like_the_cli() {
        for name in ["class", "package", "new", "con", "NUL", "com1", "lpt9"] {
            assert!(
                matches!(crate_name_for(name), Err(NewProjectError::BadName(_))),
                "{name:?}"
            );
        }
        assert_eq!(crate_name_for("console").expect("name"), "console");
    }

    #[test]
    fn blank_template_writes_a_project_that_names_itself() {
        let parent = temp_parent("blank");
        let created = create(&NewProjectRequest {
            name: "My Game".into(),
            template: "blank".into(),
            parent: parent.clone(),
            ..Default::default()
        })
        .expect("create");
        assert_eq!(created.crate_name, "my_game");
        assert_eq!(created.id, "com.regiaengine.my_game");
        assert_eq!(created.root, parent.join("my_game"));
        let manifest = std::fs::read_to_string(created.root.join("Regia.toml")).expect("manifest");
        assert!(manifest.contains("name = \"My Game\""), "{manifest}");
        assert!(manifest.contains("startup_level = \"levels/main.level.ron\""));
        let line = regia_core::engine_version::CURRENT.line();
        assert!(manifest.contains(&format!("engine = \"{line}\"")), "{manifest}");
        assert_eq!(
            std::fs::read(created.root.join("Cargo.lock")).expect("seeded lock"),
            std::fs::read(engine_checkout().expect("engine").join("Cargo.lock")).expect("engine lock"),
            "the project starts from the engine's tested versions (spec 94 § 3.2)"
        );
        assert!(!created.root.join("Cargo.lock.tmp").exists());
        assert!(created.root.join("assets/levels/main.level.ron").is_file());
        assert!(created.root.join("game/src/lib.rs").is_file());
        let game = std::fs::read_to_string(created.root.join("game/Cargo.toml")).expect("game toml");
        assert!(game.contains("name = \"my_game\""), "{game}");
        assert!(game.contains("crates/regia\""), "path dep: {game}");
        assert!(!game.contains("{{"), "unsubstituted: {game}");
        let lib = std::fs::read_to_string(created.root.join("game/src/lib.rs")).expect("lib");
        assert!(lib.contains("REGIA:SCRIPTS"), "{lib}");
        let again = create(&NewProjectRequest {
            name: "My Game".into(),
            template: "blank".into(),
            parent,
            ..Default::default()
        });
        assert!(again.is_err(), "the directory exists");
        let _ = std::fs::remove_dir_all(&created.root);
    }

    #[test]
    fn unknown_templates_are_refused() {
        let err = create(&NewProjectRequest {
            name: "X".into(),
            // `third-person` is an alias; this name is not a template.
            template: "side-scroller".into(),
            parent: std::env::temp_dir(),
            ..Default::default()
        })
        .expect_err("tier");
        let message = err.to_string();
        assert!(message.contains("blank"), "{message}");
        assert!(message.contains("first_person"), "{message}");
        assert!(message.contains("third_person"), "{message}");
    }

    /// `editor.new_project` accepts every template `regia new` ships (the editor must not
    /// refuse `third_person`, which the CLI scaffolds).
    #[test]
    fn every_cli_template_scaffolds_through_the_editor() {
        for template in ["blank", "third_person", "first_person", "top_down"] {
            let parent = temp_parent(template);
            let created = create(&NewProjectRequest {
                name: "Editor Game".into(),
                template: template.into(),
                parent: parent.clone(),
                ..Default::default()
            })
            .unwrap_or_else(|err| panic!("{template}: {err}"));
            assert_eq!(created.crate_name, "editor_game", "{template}");
            assert!(
                created.root.join("game/src/lib.rs").is_file(),
                "{template}: game lib missing"
            );
            let game = std::fs::read_to_string(created.root.join("game/Cargo.toml"))
                .unwrap_or_else(|err| panic!("{template}: {err}"));
            assert!(!game.contains("{{"), "{template}: unsubstituted: {game}");
            let _ = std::fs::remove_dir_all(&created.root);
        }
    }

    #[test]
    fn third_person_template_writes_a_playable_starter() {
        let parent = temp_parent("editor-third");
        let created = create(&NewProjectRequest {
            name: "Hero Quest".into(),
            template: "third_person".into(),
            parent: parent.clone(),
            ..Default::default()
        })
        .expect("create");
        assert_eq!(created.crate_name, "hero_quest");
        let lib = std::fs::read_to_string(created.root.join("game/src/lib.rs")).expect("lib");
        assert!(lib.contains("REGIA:SCRIPTS"), "{lib}");
        // The boom camera lives in the character module (ADR-2559).
        let character =
            std::fs::read_to_string(created.root.join("game/src/character.rs")).expect("character");
        assert!(character.contains("CameraMode::ThirdPerson"), "{character}");
        let _ = std::fs::remove_dir_all(&created.root);
    }

    /// The shared creator appends this machine's home remap last (ADR-10370).
    #[test]
    fn created_project_appends_the_home_remap_last() {
        let parent = temp_parent("editor-remap");
        let created = create(&NewProjectRequest {
            name: "Remap Check".into(),
            template: "blank".into(),
            parent: parent.clone(),
            ..Default::default()
        })
        .expect("create");
        let config = std::fs::read_to_string(created.root.join(".cargo/config.toml")).expect("config");
        let home = regia_templates::user_home_dir().expect("HOME");
        let flag = regia_templates::home_remap_flag(&home).expect("flag");
        for array in config.split("rustflags = [").skip(1) {
            let body = array.split(']').next().unwrap_or("");
            let last = body
                .lines()
                .rev()
                .find(|line| line.contains("remap-path-prefix"))
                .unwrap_or("");
            assert!(last.contains(&flag), "{last}");
        }
        let _ = std::fs::remove_dir_all(&parent);
    }

    /// A new project receives the utility-panel starter. A later install does not replace a file
    /// the user has edited.
    #[test]
    fn kib_editor_utility_authoring_fresh_project_installs_starter() {
        let parent = regia_test_utils::unique_temp_dir("scaffold-starter");
        let created = create_against_with_progress(
            &NewProjectRequest {
                name: "Starter Probe".into(),
                template: "blank".into(),
                parent: parent.clone(),
                ..Default::default()
            },
            None,
            &mut |_| {},
        )
        .expect("project");
        let dir = created.root.join("assets/starter/utility_panels");
        for (name, text) in crate::utility_panel::STARTER_FILES {
            assert_eq!(std::fs::read_to_string(dir.join(name)).expect(name), *text);
        }
        std::fs::write(dir.join("rename_with_prefix.lua"), "user\n").expect("edit");
        let report = crate::utility_panel::install_starter_files(&created.root).expect("again");
        assert!(report.written.is_empty(), "{report:?}");
        assert_eq!(
            report.skipped_modified,
            vec!["rename_with_prefix.lua".to_string()]
        );
        assert_eq!(
            std::fs::read_to_string(dir.join("rename_with_prefix.lua")).expect("kept"),
            "user\n"
        );
        let _ = std::fs::remove_dir_all(&parent);
    }
}
