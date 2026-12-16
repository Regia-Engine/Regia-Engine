// SPDX-License-Identifier: MPL-2.0
//! `regia level split|merge`: lossless conversion between the single-file `.level.ron` and the
//! directory form `.level.d/` (`docs/specs/37-per-entity-levels-layers-instances.md` § 3.5), and
//! `regia level validate`, the layer checks of § 4.5.
//!
//! The round trip `file -> dir -> file` is byte-identical after normalization (entities in guid
//! order, canonical RON). Converting a host level does not convert the levels it references.
//! The `<level>.<layer>.layer.ron` files beside the level are folded into the output; when the
//! source form is removed (the default), they are removed with it, so the level keeps loading.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use clap::{Args, Subcommand};
use regia_scene::level_dir::{self, LevelForm, level_paths};

/// `regia level` subcommands.
#[derive(Debug, Subcommand)]
pub enum LevelCommand {
    /// Convert a `.level.ron` into the directory form (`<name>.level.d/`, one file per entity).
    Split(SplitArgs),
    /// Convert a `.level.d/` directory into a single `.level.ron`.
    Merge(MergeArgs),
    /// Check a level's layers: its bound definitions and its memberships (exit 1 on a finding).
    Validate(ValidateArgs),
}

/// `regia level validate`.
#[derive(Debug, Args)]
pub struct ValidateArgs {
    /// The level, either form.
    pub level: PathBuf,
    /// One JSON object instead of text.
    #[arg(long)]
    pub json: bool,
}

/// `regia level split`.
#[derive(Debug, Args)]
pub struct SplitArgs {
    /// The `.level.ron` file.
    pub file: PathBuf,
    /// Output directory (default: the sibling `<name>.level.d`).
    #[arg(long)]
    pub out: Option<PathBuf>,
    /// Keep the source file (by default it is removed after a successful split, because a level
    /// may exist in only one form).
    #[arg(long)]
    pub keep: bool,
}

/// `regia level merge`.
#[derive(Debug, Args)]
pub struct MergeArgs {
    /// The `.level.d` directory.
    pub dir: PathBuf,
    /// Output file (default: the sibling `<name>.level.ron`).
    #[arg(long)]
    pub out: Option<PathBuf>,
    /// Keep the source directory (by default it is removed after a successful merge).
    #[arg(long)]
    pub keep: bool,
}

/// Runs a `regia level` subcommand.
pub fn run(command: &LevelCommand) -> Result<()> {
    match command {
        LevelCommand::Split(args) => split(args),
        LevelCommand::Merge(args) => merge(args),
        LevelCommand::Validate(args) => validate(args),
    }
}

/// One finding per line (`<reason> <detail>`, or JSON); any finding fails the command.
fn validate(args: &ValidateArgs) -> Result<()> {
    let problems = regia_framework::level_assets::validate_level_source(&args.level)?;
    if args.json {
        let rows: Vec<serde_json::Value> = problems
            .iter()
            .map(|p| serde_json::json!({ "reason": p.reason, "detail": p.detail, "fatal": p.fatal }))
            .collect();
        println!("{}", serde_json::json!({ "level": args.level, "problems": rows }));
    } else {
        for problem in &problems {
            println!("{} {}", problem.reason, problem.detail);
        }
    }
    if !problems.is_empty() {
        bail!("{}: {} layer finding(s)", args.level.display(), problems.len());
    }
    eprintln!("level validate: {} is clean", args.level.display());
    Ok(())
}

fn split(args: &SplitArgs) -> Result<()> {
    if !args.file.is_file() {
        bail!("level_not_found: {}", args.file.display());
    }
    let out = args.out.clone().unwrap_or_else(|| level_paths(&args.file).1);
    // Listed before the conversion: these are the files it folds into `out`.
    let layer_files = folded_layer_files(&args.file)?;
    let report = level_dir::split_level_file(&args.file, &out)?;
    eprintln!(
        "level split: {} -> {} ({} written, {} deleted, {} unchanged)",
        args.file.display(),
        out.display(),
        report.written.len(),
        report.deleted.len(),
        report.unchanged
    );
    remove_source_if_sibling(&args.file, &out, args.keep, LevelForm::File, &layer_files)
}

fn merge(args: &MergeArgs) -> Result<()> {
    if !args.dir.is_dir() {
        bail!("level_not_found: {}", args.dir.display());
    }
    let out = args.out.clone().unwrap_or_else(|| level_paths(&args.dir).0);
    let layer_files = folded_layer_files(&args.dir)?;
    level_dir::merge_level_dir(&args.dir, &out)?;
    eprintln!("level merge: {} -> {}", args.dir.display(), out.display());
    remove_source_if_sibling(&args.dir, &out, args.keep, LevelForm::Dir, &layer_files)
}

/// The layer files (`<level>.<layer>.layer.ron`) beside the level at `source`, either form: the
/// records a conversion of that level folds into its output.
fn folded_layer_files(source: &Path) -> Result<Vec<PathBuf>> {
    Ok(regia_scene::layer_file::list_layer_files(source)?
        .into_iter()
        .map(|(_, path)| path)
        .collect())
}

/// A level may exist in only one form (`ambiguous_level_form`): when the output is the sibling of
/// the source, the source is removed unless `--keep`. The layer files the conversion folded in
/// belong to the level's stem, which the output then occupies, so they go with the source form;
/// left beside it, the next read would fold their records in a second time (`duplicate_entity`).
/// A kept source, or an output under another stem, leaves them beside the level they were read
/// from, which stays whole.
fn remove_source_if_sibling(
    source: &Path,
    out: &Path,
    keep: bool,
    form: LevelForm,
    layer_files: &[PathBuf],
) -> Result<()> {
    let (file, dir) = level_paths(source);
    let sibling = match form {
        LevelForm::File => dir,
        LevelForm::Dir => file,
    };
    if keep || out != sibling {
        return Ok(());
    }
    match form {
        LevelForm::File => std::fs::remove_file(source)?,
        LevelForm::Dir => std::fs::remove_dir_all(source)?,
    }
    for layer_file in layer_files {
        std::fs::remove_file(layer_file).with_context(|| {
            format!(
                "its records are in {} but the folded layer file could not be removed",
                out.display()
            )
        })?;
    }
    eprintln!(
        "removed {} (a level exists in one form; --keep keeps it){}",
        source.display(),
        if layer_files.is_empty() {
            String::new()
        } else {
            format!(" and {} folded layer file(s)", layer_files.len())
        }
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use regia_scene::format::SceneFile;

    const LEVEL: &str = r#"SceneFile(
    format_version: 10,
    entities: [
        (guid: "00000000-0000-0000-0000-0000000000b2", name: "B", components: {}),
        (guid: "00000000-0000-0000-0000-0000000000a1", name: "A", parent: Some("00000000-0000-0000-0000-0000000000b2"), components: {}),
    ],
)
"#;

    #[test]
    fn validate_is_clean_on_a_plain_level_and_fails_on_a_finding() {
        let tmp = regia_test_utils::unique_temp_dir("cli-level-validate");
        let file = tmp.join("yard.level.ron");
        std::fs::write(&file, LEVEL).expect("write");
        let args = |level: &Path| {
            LevelCommand::Validate(ValidateArgs {
                level: level.to_path_buf(),
                json: true,
            })
        };
        run(&args(&file)).expect("clean");

        let stray = LEVEL.replace(
            "name: \"B\", components: {}",
            "name: \"B\", components: { \"regia_scene::layers::LayerMembership\": (layers: [\"ghost\"]) }",
        );
        std::fs::write(&file, stray).expect("write");
        let err = run(&args(&file)).expect_err("a finding fails");
        // The unbound layer, and A under a member while in no layer itself.
        assert!(err.to_string().contains("2 layer finding"), "{err}");

        let missing = run(&args(&tmp.join("none.level.ron"))).expect_err("missing");
        assert!(missing.to_string().contains("level_not_found"), "{missing}");
        std::fs::remove_dir_all(tmp).expect("cleanup");
    }

    #[test]
    fn split_then_merge_round_trips_and_keeps_one_form() {
        let tmp = regia_test_utils::unique_temp_dir("cli-level");
        let file = tmp.join("yard.level.ron");
        std::fs::write(&file, LEVEL).expect("write");
        run(&LevelCommand::Split(SplitArgs {
            file: file.clone(),
            out: None,
            keep: false,
        }))
        .expect("split");
        let dir = tmp.join("yard.level.d");
        assert!(dir.join("level.ron").is_file());
        assert!(!file.exists(), "source removed: one form only");
        run(&LevelCommand::Merge(MergeArgs {
            dir: dir.clone(),
            out: None,
            keep: false,
        }))
        .expect("merge");
        assert!(!dir.exists());
        let text = std::fs::read_to_string(&file).expect("merged");
        let mut original = SceneFile::from_ron_str(LEVEL).expect("parse");
        original.entities.sort_by_key(|e| e.guid);
        assert_eq!(text, original.to_ron_string().expect("ron"));
    }

    #[test]
    fn keep_and_missing_inputs() {
        let tmp = regia_test_utils::unique_temp_dir("cli-level-keep");
        let file = tmp.join("k.level.ron");
        std::fs::write(&file, LEVEL).expect("write");
        run(&LevelCommand::Split(SplitArgs {
            file: file.clone(),
            out: None,
            keep: true,
        }))
        .expect("split");
        assert!(file.is_file() && tmp.join("k.level.d").is_dir());
        let err = run(&LevelCommand::Merge(MergeArgs {
            dir: tmp.join("missing.level.d"),
            out: None,
            keep: false,
        }))
        .expect_err("missing");
        assert!(err.to_string().starts_with("level_not_found"), "{err}");
    }

    /// A level whose third record is a member of the `props` layer.
    const LAYERED: &str = r#"SceneFile(
    format_version: 10,
    entities: [
        (guid: "00000000-0000-0000-0000-0000000000b2", name: "B", components: {}),
        (guid: "00000000-0000-0000-0000-0000000000a1", name: "A", parent: Some("00000000-0000-0000-0000-0000000000b2"), components: {}),
        (guid: "00000000-0000-0000-0000-0000000000c3", name: "Barrel", components: { "regia_scene::layers::LayerMembership": (layers: ["props"]) }),
    ],
)
"#;

    /// The guids of every record of [`LAYERED`], sorted.
    fn layered_guids() -> Vec<regia_core::id::Guid> {
        let mut guids: Vec<regia_core::id::Guid> = SceneFile::from_ron_str(LAYERED)
            .expect("parse")
            .entities
            .iter()
            .map(|entity| entity.guid)
            .collect();
        guids.sort();
        guids
    }

    /// The guids of the level at `path` as its loader reads it (either form, layer files folded
    /// in), sorted; `Err` when the level cannot be read.
    fn loaded_guids(path: &Path) -> Result<Vec<regia_core::id::Guid>> {
        let mut guids: Vec<regia_core::id::Guid> = level_dir::read_level_as_stored(path)?
            .entities
            .iter()
            .map(|entity| entity.guid)
            .collect();
        guids.sort();
        Ok(guids)
    }

    fn separated() -> std::collections::BTreeSet<String> {
        std::collections::BTreeSet::from(["props".to_string()])
    }

    /// Writes [`LAYERED`] the way the editor stores separated layers: the level's own records in
    /// `yard.level.ron` and the `props` member in `yard.props.layer.ron`. Returns both paths.
    fn write_layered_file(tmp: &Path) -> (PathBuf, PathBuf) {
        let file = tmp.join("yard.level.ron");
        regia_scene::layer_file::write_split_level(
            &file,
            LAYERED,
            &separated(),
            &regia_scene::layer_file::SplitTarget::All,
            false,
        )
        .expect("write the split level");
        let layer = regia_scene::layer_file::layer_file_path(&file, "props");
        assert!(file.is_file() && layer.is_file(), "the level and its layer file");
        (file, layer)
    }

    /// The directory form of the level's own two records under `base`, with the `props` member
    /// left in a layer file beside the directory. Returns both paths.
    fn write_layered_dir(base: &Path) -> (PathBuf, PathBuf) {
        let dir = base.join("yard.level.d");
        let scene = SceneFile::from_ron_str(LAYERED).expect("parse");
        let (rest, files) = regia_scene::layer_file::split_layers(&scene, &separated());
        assert_eq!(rest.entities.len(), 2);
        level_dir::write_level_dir(&dir, &rest).expect("write the directory form");
        let layer = regia_scene::layer_file::layer_file_path(&dir, "props");
        std::fs::write(&layer, files["props"].to_ron_string().expect("ron")).expect("layer file");
        (dir, layer)
    }

    /// A layer file beside the level is folded into the conversion and goes with the removed
    /// source form, so the converted level is the one form that loads. Left beside a directory
    /// (or file) that already holds its records, the next read folded it in a second time and
    /// failed with `duplicate_entity`.
    #[test]
    fn split_and_merge_of_a_level_with_a_layer_file_leave_one_loadable_form() {
        let tmp = regia_test_utils::unique_temp_dir("cli-level-layer");
        let expected = layered_guids();
        let (file, layer) = write_layered_file(&tmp);
        let dir = tmp.join("yard.level.d");
        run(&LevelCommand::Split(SplitArgs {
            file: file.clone(),
            out: None,
            keep: false,
        }))
        .expect("split");
        assert!(dir.join("level.ron").is_file(), "the directory form exists");
        assert!(!file.exists(), "source removed: one form only");
        assert!(!layer.exists(), "the folded layer file goes with the source form");
        assert_eq!(loaded_guids(&dir).expect("the directory form loads"), expected);

        run(&LevelCommand::Merge(MergeArgs {
            dir: dir.clone(),
            out: None,
            keep: false,
        }))
        .expect("merge");
        assert!(!dir.exists(), "source removed: one form only");
        assert!(!layer.exists(), "the folded layer file is gone");
        assert_eq!(loaded_guids(&file).expect("the file form loads"), expected);

        // A directory with a layer file beside it: the same, starting from the directory form.
        let (dir, layer) = write_layered_dir(&tmp.join("from-dir"));
        assert_eq!(
            loaded_guids(&dir).expect("the directory loads with its layer file"),
            expected
        );
        let merged = tmp.join("from-dir/yard.level.ron");
        run(&LevelCommand::Merge(MergeArgs {
            dir: dir.clone(),
            out: None,
            keep: false,
        }))
        .expect("merge");
        assert!(
            !dir.exists() && !layer.exists(),
            "one form, and no layer file beside it"
        );
        assert_eq!(loaded_guids(&merged).expect("the file form loads"), expected);
        std::fs::remove_dir_all(tmp).expect("cleanup");
    }

    /// `--keep` and an output under another stem leave the source level together with its layer
    /// files: the records were copied into the output, not taken from the source. The output
    /// holds the whole level whatever stem it has.
    #[test]
    fn keep_and_other_stems_leave_the_layer_files_with_their_level() {
        let tmp = regia_test_utils::unique_temp_dir("cli-level-layer-keep");
        let expected = layered_guids();
        let (file, layer) = write_layered_file(&tmp);
        let dir = tmp.join("yard.level.d");
        run(&LevelCommand::Split(SplitArgs {
            file: file.clone(),
            out: None,
            keep: true,
        }))
        .expect("split, keep");
        assert!(
            file.is_file() && layer.is_file() && dir.is_dir(),
            "--keep leaves the source and its layer file"
        );
        // Both forms exist now (`ambiguous_level_form`); drop the copy to go on.
        std::fs::remove_dir_all(&dir).expect("remove the copy");
        assert_eq!(
            loaded_guids(&file).expect("the kept level loads with its layer file"),
            expected
        );

        let copy = tmp.join("copy.level.d");
        run(&LevelCommand::Split(SplitArgs {
            file: file.clone(),
            out: Some(copy.clone()),
            keep: false,
        }))
        .expect("split under another stem");
        assert!(
            file.is_file() && layer.is_file(),
            "the source and its layer file stay"
        );
        assert_eq!(loaded_guids(&copy).expect("the copy loads"), expected);
        assert_eq!(loaded_guids(&file).expect("the source loads"), expected);

        // A directory with a layer file beside it, merged under another stem: the layer's record
        // is in the output, and the source keeps its layer file.
        let (dir, layer) = write_layered_dir(&tmp.join("from-dir"));
        let merged = tmp.join("merged.level.ron");
        run(&LevelCommand::Merge(MergeArgs {
            dir: dir.clone(),
            out: Some(merged.clone()),
            keep: false,
        }))
        .expect("merge under another stem");
        assert!(dir.is_dir() && layer.is_file(), "the source stays whole");
        assert_eq!(loaded_guids(&merged).expect("the merged copy loads"), expected);
        assert_eq!(loaded_guids(&dir).expect("the source loads"), expected);
        std::fs::remove_dir_all(tmp).expect("cleanup");
    }
}
