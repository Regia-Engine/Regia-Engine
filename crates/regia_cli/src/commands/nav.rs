// SPDX-License-Identifier: MPL-2.0
//! `regia nav bake`: cook the navigation cells a streamed level's cook would write, or compare
//! them with the cooked cache (ADR-8431).

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use anyhow::{Result, anyhow};
use clap::{Args, Subcommand};
use regia_asset::cooked_cache_dir;
use regia_asset_pipeline::host_platform;
use regia_asset_pipeline::stream_cook::{self, StreamCookOutput};

/// `regia nav` subcommands.
#[derive(Debug, Subcommand)]
pub enum NavCommand {
    /// Cook a streamed level's navigation mesh, or compare it with the cooked cache.
    Bake(BakeArgs),
}

/// `regia nav bake` arguments.
#[derive(Debug, Args)]
pub struct BakeArgs {
    /// Project directory (the directory that holds `Regia.toml`).
    pub project: PathBuf,
    /// Level name, `name.level.ron`, or `name.level.d`. Omit to cook every streamed level.
    #[arg(long)]
    pub level: Option<String>,
    /// Cook into a scratch directory and exit 1 when a cooked file differs.
    #[arg(long, default_value_t = false)]
    pub check: bool,
}

static SCRATCH_SEQ: AtomicU64 = AtomicU64::new(0);

struct Scratch {
    path: PathBuf,
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

fn scratch_dir(project: &Path) -> Result<Scratch> {
    let root = regia_core::brand::project_state_dir(project);
    std::fs::create_dir_all(&root)?;
    loop {
        let n = SCRATCH_SEQ.fetch_add(1, Ordering::Relaxed);
        let path = root.join(format!("nav-bake-check-{}-{n}", std::process::id()));
        match std::fs::create_dir(&path) {
            Ok(()) => return Ok(Scratch { path }),
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(err) => return Err(err.into()),
        }
    }
}

fn matches_level(path: &Path, name: &str) -> bool {
    let Some(file) = path.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    if file == name || file == format!("{name}.level.ron") || file == format!("{name}.level.d") {
        return true;
    }
    let stem = file
        .strip_suffix(".level.ron")
        .or_else(|| file.strip_suffix(".level.d"));
    stem == Some(name)
}

fn walk_levels(assets: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut stack = vec![assets.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if path.is_dir() {
                if name.ends_with(".level.d") {
                    out.push(path);
                } else {
                    stack.push(path);
                }
            } else if name.ends_with(".level.ron") {
                out.push(path);
            }
        }
    }
    out.sort();
    out
}

fn files_under(root: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
            } else if path.is_file() {
                out.push(path);
            }
        }
    }
    out.sort();
    out
}

fn relative_display(project: &Path, path: &Path) -> String {
    path.strip_prefix(project)
        .unwrap_or(path)
        .to_string_lossy()
        .replace('\\', "/")
}

fn compare_scratch(project: &Path, scratch: &Path, cache: &Path) -> Result<()> {
    let files = files_under(scratch);
    if files.is_empty() {
        return Err(anyhow!("nav bake wrote nothing"));
    }
    for file in files {
        let Ok(rel) = file.strip_prefix(scratch) else {
            return Err(anyhow!("nav bake wrote nothing"));
        };
        let cached = cache.join(rel);
        let fresh = std::fs::read(&file)
            .map_err(|err| anyhow!("nav bake --check: {}: {err}", relative_display(project, &cached)))?;
        let old = match std::fs::read(&cached) {
            Ok(bytes) => bytes,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Vec::new(),
            Err(err) => {
                return Err(anyhow!(
                    "nav bake --check: {}: {err}",
                    relative_display(project, &cached)
                ));
            }
        };
        if fresh != old {
            return Err(anyhow!(
                "nav bake --check: {} differs",
                relative_display(project, &cached)
            ));
        }
    }
    Ok(())
}

fn cook_one(project: &Path, source: &Path, cache: &Path, named: bool) -> Result<Option<StreamCookOutput>> {
    match stream_cook::cook_streamed_level_file(project, source, cache) {
        Ok(None) if named => Err(anyhow!("not a streamed level")),
        Ok(output) => Ok(output),
        Err(err) => Err(anyhow!("{err}")),
    }
}

fn sources(project: &Path, level: Option<&str>) -> Result<Vec<PathBuf>> {
    let assets = project.join("assets");
    if let Some(name) = level {
        let found: Vec<PathBuf> = walk_levels(&assets)
            .into_iter()
            .filter(|path| matches_level(path, name))
            .collect();
        if found.is_empty() {
            return Err(anyhow!("level not found"));
        }
        return Ok(found);
    }
    Ok(stream_cook::discover_streamed_levels(&assets))
}

/// Runs `regia nav`.
///
/// # Errors
///
/// The path is not a project, the level is missing or not streamed, the cook fails, or `--check`
/// finds a difference.
pub fn run(command: &NavCommand) -> Result<()> {
    let NavCommand::Bake(args) = command;
    if !regia_core::brand::is_project_root(&args.project) {
        return Err(anyhow!("not a project (Regia.toml is missing)"));
    }
    let levels = sources(&args.project, args.level.as_deref())?;
    let named = args.level.is_some();
    let cache = cooked_cache_dir(&args.project, host_platform());
    if args.check {
        let scratch = scratch_dir(&args.project)?;
        let mut wrote = false;
        for source in &levels {
            if cook_one(&args.project, source, &scratch.path, named)?.is_some() {
                wrote = true;
            }
        }
        if !wrote {
            return Err(anyhow!("nav bake wrote nothing"));
        }
        compare_scratch(&args.project, &scratch.path, &cache)?;
        println!("nav bake --check: ok");
        return Ok(());
    }
    std::fs::create_dir_all(&cache)?;
    let mut wrote = false;
    for source in &levels {
        let Some(output) = cook_one(&args.project, source, &cache, named)? else {
            continue;
        };
        wrote = true;
        let label = source
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("level");
        println!("nav bake: {label} wrote {} files", output.report.written);
    }
    if !wrote {
        return Err(anyhow!("nav bake wrote nothing"));
    }
    Ok(())
}
