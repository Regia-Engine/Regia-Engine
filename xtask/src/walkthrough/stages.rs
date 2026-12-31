// SPDX-License-Identifier: MPL-2.0
//! Running the stages: sessions, processes, the packaged games, and the report file.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};

use super::env::{differences, parse_env_dump, refresh_pass_through, stage_program, stranger_env};
use super::fences::{
    MIN, STAGES, Scope, Stage, WalkFence, book_fences, fence_problems, fences_for, one_template_of, stage,
    substitute, substitutions,
};
use super::findings::{FINDINGS, OWNER_QUESTIONS};
use super::report::{NOTE, REPORT_SCHEMA, Report, StageResult};
use super::{Args, Misuse, caller_env};

/// Paths of one run.
struct Layout {
    root: PathBuf,
    work: PathBuf,
    home: PathBuf,
    downloads: PathBuf,
    target: PathBuf,
    sessions: PathBuf,
    elsewhere: PathBuf,
    out: PathBuf,
    regia: Option<PathBuf>,
}

impl Layout {
    fn new(root: &Path, work: &Path, regia: Option<PathBuf>) -> Self {
        Self {
            root: root.to_path_buf(),
            work: work.to_path_buf(),
            home: work.join("home"),
            downloads: work.join("home/Downloads"),
            target: work.join("target"),
            sessions: work.join("sessions"),
            elsewhere: work.join("elsewhere"),
            out: root.join("target/walkthrough"),
            regia,
        }
    }

    fn session(&self, name: &str) -> (PathBuf, PathBuf) {
        (
            self.sessions.join(format!("{name}.env")),
            self.sessions.join(format!("{name}.cwd")),
        )
    }

    fn log(&self, stage_name: &str, template: Option<&str>) -> PathBuf {
        match template {
            Some(t) => self.out.join(format!("{stage_name}-{t}.log")),
            None => self.out.join(format!("{stage_name}.log")),
        }
    }
}

/// A terminal session: its environment and directory.
#[derive(Debug, Clone)]
struct Session {
    env: BTreeMap<String, String>,
    cwd: PathBuf,
}

fn load_session(layout: &Layout, name: &str) -> Result<Session> {
    let (env_path, cwd_path) = layout.session(name);
    let env = std::fs::read(&env_path).with_context(|| {
        format!(
            "no saved session `{name}` ({}): run the earlier stages first, with --keep",
            env_path.display()
        )
    })?;
    let cwd =
        std::fs::read_to_string(&cwd_path).with_context(|| format!("reading {}", cwd_path.display()))?;
    Ok(Session {
        env: parse_env_dump(&env),
        cwd: PathBuf::from(cwd.trim_end_matches('\n')),
    })
}

fn save_session(layout: &Layout, name: &str, session: &Session) -> Result<()> {
    std::fs::create_dir_all(&layout.sessions)?;
    let (env_path, cwd_path) = layout.session(name);
    let mut bytes = Vec::new();
    for (k, v) in &session.env {
        bytes.extend_from_slice(format!("{k}={v}").as_bytes());
        bytes.push(0);
    }
    std::fs::write(&env_path, bytes)?;
    std::fs::write(&cwd_path, format!("{}\n", session.cwd.display()))?;
    Ok(())
}

/// Outcome of a child process run with a time limit.
enum Outcome {
    Exited(std::process::ExitStatus),
    TimedOut,
}

/// Runs `command` with stdout and stderr appended to `log`, killing its process group after `limit`.
fn run_logged(mut command: Command, log: &Path, limit: Duration) -> Result<Outcome> {
    let file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(log)
        .with_context(|| format!("opening {}", log.display()))?;
    command
        .stdin(Stdio::null())
        .stdout(file.try_clone()?)
        .stderr(file);
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    let mut child = command.spawn().context("starting the stage")?;
    let started = Instant::now();
    loop {
        if let Some(status) = child.try_wait()? {
            return Ok(Outcome::Exited(status));
        }
        if started.elapsed() > limit {
            #[cfg(unix)]
            {
                let _ = Command::new("kill")
                    .arg("-KILL")
                    .arg(format!("-{}", child.id()))
                    .status();
            }
            let _ = child.kill();
            let _ = child.wait();
            return Ok(Outcome::TimedOut);
        }
        std::thread::sleep(Duration::from_millis(500));
    }
}

fn append(log: &Path, text: &str) -> Result<()> {
    use std::io::Write;
    let mut file = std::fs::OpenOptions::new().create(true).append(true).open(log)?;
    writeln!(file, "{text}")?;
    Ok(())
}

/// Runs `scripts` in `session` (`sh`), updating the session from what the commands leave behind.
fn run_scripts(
    layout: &Layout,
    session: &mut Session,
    scripts: &[String],
    log: &Path,
    limit: Duration,
) -> Result<(String, Option<String>)> {
    let env_out = layout.sessions.join("last.env");
    let cwd_out = layout.sessions.join("last.cwd");
    let _ = std::fs::remove_file(&env_out);
    let _ = std::fs::remove_file(&cwd_out);
    let program = stage_program(&session.cwd, scripts, &env_out, &cwd_out);
    append(log, &format!("# walkthrough: sh program\n{program}# ----"))?;
    let mut command = Command::new("sh");
    command
        .args(["-c", &program])
        .env_clear()
        .envs(&session.env)
        .current_dir(&session.cwd);
    let outcome = run_logged(command, log, limit)?;
    if let (Ok(env), Ok(cwd)) = (std::fs::read(&env_out), std::fs::read_to_string(&cwd_out)) {
        session.env = parse_env_dump(&env);
        session.cwd = PathBuf::from(cwd.trim_end_matches('\n'));
    }
    Ok(match outcome {
        Outcome::Exited(status) if status.success() => ("ok".to_owned(), None),
        Outcome::Exited(status) => ("failed".to_owned(), Some(format!("sh exited with {status}"))),
        Outcome::TimedOut => (
            "timeout".to_owned(),
            Some(format!("no exit within {} min", limit.as_secs() / MIN)),
        ),
    })
}

/// The version of the archive in `downloads` (`regia-engine-<version>.tar.gz`).
fn archive_version(downloads: &Path) -> Option<String> {
    std::fs::read_dir(downloads).ok()?.flatten().find_map(|entry| {
        let name = entry.file_name().to_string_lossy().into_owned();
        name.strip_prefix("regia-engine-")?
            .strip_suffix(".tar.gz")
            .map(str::to_owned)
    })
}

/// `engine-package`: the engine team's side. Packages this checkout with the repository's `regia`
/// and archives the release directory into the stranger's downloads.
fn engine_package(layout: &Layout, log: &Path, limit: Duration) -> Result<(String, Option<String>)> {
    let regia = layout.regia.as_deref();
    let release = layout.work.join("release");
    let _ = std::fs::remove_dir_all(&release);
    std::fs::create_dir_all(&layout.downloads)?;
    let mut command = match regia {
        Some(regia) => Command::new(regia),
        None => {
            let mut cargo = Command::new("cargo");
            cargo.args(["run", "--locked", "-q", "-p", "regia_cli", "--bin", "regia", "--"]);
            cargo
        }
    };
    command
        .current_dir(&layout.root)
        .args(["engine", "package", "--engine"])
        .arg(&layout.root)
        .args(["--allow-dirty", "--out"])
        .arg(&release);
    append(
        log,
        &format!(
            "# harness: {} engine package --engine <repo> --allow-dirty --out <work>/release",
            regia.map_or_else(
                || "cargo run -p regia_cli --bin regia --".to_owned(),
                |r| r.display().to_string()
            )
        ),
    )?;
    match run_logged(command, log, limit)? {
        Outcome::Exited(status) if status.success() => {}
        Outcome::Exited(status) => {
            return Ok((
                "failed".to_owned(),
                Some(format!("regia engine package: {status}")),
            ));
        }
        Outcome::TimedOut => return Ok(("timeout".to_owned(), Some("regia engine package".to_owned()))),
    }
    let dir = std::fs::read_dir(&release)?
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .find(|n| n.starts_with("regia-engine-"))
        .context("regia engine package wrote no regia-engine-<version> directory")?;
    let archive = layout.downloads.join(format!("{dir}.tar.gz"));
    append(
        log,
        &format!(
            "# harness: tar -czf {} -C <work>/release {dir}",
            archive.display()
        ),
    )?;
    let mut tar = Command::new("tar");
    tar.arg("-czf").arg(&archive).arg("-C").arg(&release).arg(&dir);
    match run_logged(tar, log, limit)? {
        Outcome::Exited(status) if status.success() => {}
        _ => return Ok(("failed".to_owned(), Some("tar of the release".to_owned()))),
    }
    std::fs::remove_dir_all(&release)?;
    Ok(("ok".to_owned(), None))
}

/// The packaged archive of a project: `dist/linux/*-linux.tar.gz`.
fn package_archive(project: &Path) -> Option<PathBuf> {
    std::fs::read_dir(project.join("dist/linux"))
        .ok()?
        .flatten()
        .map(|e| e.path())
        .find(|p| {
            p.file_name()
                .is_some_and(|n| n.to_string_lossy().ends_with("-linux.tar.gz"))
        })
}

/// The binary named by the `Exec=` line of a staged `.desktop` file.
#[must_use]
pub fn desktop_exec(desktop: &str) -> Option<String> {
    desktop.lines().find_map(|line| {
        let exec = line.strip_prefix("Exec=")?.trim();
        let first = exec.split_whitespace().next()?.trim_matches('"');
        Some(first.rsplit('/').next().unwrap_or(first).to_owned())
    })
}

/// `run-package`: unpacks the project's package into a directory of its own and runs the binary
/// for a few frames, from the home directory, in the template's session environment.
fn run_package(
    layout: &Layout,
    session: &Session,
    template: &str,
    log: &Path,
    limit: Duration,
) -> Result<(String, Option<String>)> {
    if let Some(name) = session
        .cwd
        .file_name()
        .and_then(|dir| release_binary_name(template, &dir.to_string_lossy()))
    {
        return run_release_binary(layout, session, template, &name, log, limit);
    }
    let Some(archive) = package_archive(&session.cwd) else {
        return Ok((
            "failed".to_owned(),
            Some(format!(
                "no dist/linux/*-linux.tar.gz in {}",
                session.cwd.display()
            )),
        ));
    };
    let dest = layout.elsewhere.join(template);
    let _ = std::fs::remove_dir_all(&dest);
    std::fs::create_dir_all(&dest)?;
    append(
        log,
        &format!("# harness: tar -xzf {} -C {}", archive.display(), dest.display()),
    )?;
    let mut tar = Command::new("tar");
    tar.arg("-xzf").arg(&archive).arg("-C").arg(&dest);
    if !matches!(run_logged(tar, log, limit)?, Outcome::Exited(s) if s.success()) {
        return Ok(("failed".to_owned(), Some("unpacking the package".to_owned())));
    }
    let staged = std::fs::read_dir(&dest)?
        .flatten()
        .map(|e| e.path())
        .find(|p| p.is_dir());
    let Some(staged) = staged else {
        return Ok((
            "failed".to_owned(),
            Some("the package holds no directory".to_owned()),
        ));
    };
    let desktop = std::fs::read_dir(&staged)?
        .flatten()
        .map(|e| e.path())
        .find(|p| p.extension().is_some_and(|x| x == "desktop"))
        .and_then(|p| std::fs::read_to_string(p).ok());
    let Some(bin) = desktop.as_deref().and_then(desktop_exec) else {
        return Ok((
            "failed".to_owned(),
            Some("no .desktop Exec= line in the package".to_owned()),
        ));
    };
    let exe = staged.join(&bin);
    append(
        log,
        &format!("# harness: (cd ~ && {} --exit-after-frames 5)", exe.display()),
    )?;
    let mut command = Command::new(&exe);
    command
        .args(["--exit-after-frames", "5"])
        .env_clear()
        .envs(&session.env)
        .current_dir(&layout.home);
    Ok(match run_logged(command, log, limit)? {
        Outcome::Exited(status) if status.success() => ("ok".to_owned(), None),
        Outcome::Exited(status) => ("failed".to_owned(), Some(format!("{bin}: {status}"))),
        Outcome::TimedOut => (
            "timeout".to_owned(),
            Some(format!("{bin} did not exit after 5 frames")),
        ),
    })
}

/// The release binary the book hands out for a template `regia package` does not package: the
/// quick start's "a build you can hand to someone" is `cargo build --release` of the app crate, and
/// the networked-game tutorial builds `<crate>_client` until `regia package` handles the client/server
/// layout. `None` for templates whose package is a `regia package` archive.
pub fn release_binary_name(template: &str, project_dir: &str) -> Option<String> {
    match template {
        "quick" => Some(project_dir.to_owned()),
        "net_game" => Some(format!("{project_dir}_client")),
        _ => None,
    }
}

/// `run-package` for a template the book builds with `cargo build --release`
/// (`release_binary_name`): copy `$CARGO_TARGET_DIR/release/<name>` to a directory of its own and
/// run it from `~`.
fn run_release_binary(
    layout: &Layout,
    session: &Session,
    template: &str,
    name: &str,
    log: &Path,
    limit: Duration,
) -> Result<(String, Option<String>)> {
    let target = session
        .env
        .get("CARGO_TARGET_DIR")
        .map_or_else(|| session.cwd.join("target"), PathBuf::from);
    let built = target
        .join("release")
        .join(format!("{name}{}", std::env::consts::EXE_SUFFIX));
    if !built.is_file() {
        return Ok((
            "failed".to_owned(),
            Some(format!("no release binary {}", built.display())),
        ));
    }
    let dest = layout.elsewhere.join(template);
    let _ = std::fs::remove_dir_all(&dest);
    std::fs::create_dir_all(&dest)?;
    let exe = dest.join(built.file_name().unwrap_or_default());
    std::fs::copy(&built, &exe).with_context(|| format!("copying {}", built.display()))?;
    append(
        log,
        &format!(
            "# harness: cp {} {}; (cd ~ && {} --exit-after-frames 5)",
            built.display(),
            exe.display(),
            exe.display()
        ),
    )?;
    let mut command = Command::new(&exe);
    command
        .args(["--exit-after-frames", "5"])
        .env_clear()
        .envs(&session.env)
        .current_dir(&layout.home);
    Ok(match run_logged(command, log, limit)? {
        Outcome::Exited(status) if status.success() => ("ok".to_owned(), None),
        Outcome::Exited(status) => ("failed".to_owned(), Some(format!("{name}: {status}"))),
        Outcome::TimedOut => (
            "timeout".to_owned(),
            Some(format!("{name} did not exit after 5 frames")),
        ),
    })
}

/// Content hashes of a project's files, outside build output, for the upgrade no-op check.
fn project_snapshot(project: &Path) -> BTreeMap<String, String> {
    const SKIP: [&str; 5] = ["target", "dist", "build", ".regia", ".git"];
    let mut out = BTreeMap::new();
    let mut pending = vec![project.to_path_buf()];
    while let Some(dir) = pending.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(kind) = entry.file_type() else { continue };
            if kind.is_dir() {
                if dir != project || !SKIP.contains(&entry.file_name().to_string_lossy().as_ref()) {
                    pending.push(path);
                }
            } else if kind.is_file()
                && let (Ok(bytes), Ok(rel)) = (std::fs::read(&path), path.strip_prefix(project))
            {
                let rel = rel.to_string_lossy().replace('\\', "/");
                out.insert(rel, blake3::hash(&bytes).to_hex().to_string());
            }
        }
    }
    out
}

/// The paths that differ between two snapshots.
#[must_use]
pub fn snapshot_changes(before: &BTreeMap<String, String>, after: &BTreeMap<String, String>) -> Vec<String> {
    let keys: BTreeSet<&String> = before.keys().chain(after.keys()).collect();
    keys.into_iter()
        .filter(|k| before.get(*k) != after.get(*k))
        .cloned()
        .collect()
}

/// The directories directly under `dir`, without hidden ones (`~/.local`, `~/.config`).
fn subdirs(dir: &Path) -> BTreeSet<PathBuf> {
    std::fs::read_dir(dir)
        .map(|it| {
            it.flatten()
                .filter(|e| !e.file_name().to_string_lossy().starts_with('.'))
                .map(|e| e.path())
                .filter(|p| p.is_dir())
                .collect()
        })
        .unwrap_or_default()
}

/// The templates to walk: `requested` (validated), or all of them.
fn selected(requested: &[String]) -> Result<Vec<&'static str>> {
    crate::templates_check::selected(requested)
}

/// Runs the shell stages.
///
/// # Errors
///
/// [`Misuse`] for an unknown stage or template or a work directory inside the repository; a malformed
/// fence, or an IO error of the harness itself. A stage
/// that fails is reported in `report.json` and makes the exit code 1.
pub(super) fn run_stages(root: &Path, args: &Args) -> Result<ExitCode> {
    let templates = selected(&args.templates).map_err(|e| Misuse(format!("{e:#}")))?;
    for name in &args.stages {
        if stage(name).is_none() {
            bail!(Misuse(format!(
                "unknown stage `{name}` (stages: {})",
                STAGES.iter().map(|s| s.name).collect::<Vec<_>>().join(", ")
            )));
        }
    }
    let fences = book_fences(&root.join("book"))?;
    let problems = fence_problems(&fences, regia_templates::TEMPLATE_IDS);
    if !problems.is_empty() {
        for p in &problems {
            eprintln!("walkthrough: {p}");
        }
        bail!("{} problem(s) with the book's walkthrough fences", problems.len());
    }
    let work = args
        .work
        .clone()
        .unwrap_or_else(|| std::env::temp_dir().join("regia-walkthrough"));
    if work.starts_with(root) {
        bail!(Misuse(format!(
            "--work {} is inside the repository; a stranger's machine has no checkout around it",
            work.display()
        )));
    }
    let layout = Layout::new(root, &work, args.regia.clone());
    let run_all = args.stages.is_empty();
    let wanted = |name: &str| run_all || args.stages.iter().any(|s| s == name);

    if args.list {
        for s in STAGES {
            let targets: Vec<Option<&str>> = match s.scope {
                Scope::Engine => vec![None],
                Scope::Template => templates.iter().map(|t| Some(*t)).collect(),
                Scope::OneTemplate => vec![one_template_of(&fences, s.name)],
            };
            for t in targets {
                println!(
                    "== {}{}",
                    s.name,
                    t.map(|t| format!(" ({t})")).unwrap_or_default()
                );
                if s.harness {
                    println!("   (harness)");
                    continue;
                }
                for f in fences_for(&fences, s.name, t) {
                    println!("   # {}", f.source());
                    for line in f.script.lines() {
                        println!("   {line}");
                    }
                }
            }
        }
        return Ok(ExitCode::SUCCESS);
    }

    if run_all {
        let _ = std::fs::remove_dir_all(&work);
        let _ = std::fs::remove_dir_all(&layout.out);
    }
    std::fs::create_dir_all(&layout.home)?;
    std::fs::create_dir_all(&layout.out)?;
    std::fs::create_dir_all(&layout.sessions)?;

    let mut results: Vec<StageResult> = Vec::new();
    let version = |layout: &Layout| archive_version(&layout.downloads);
    let exclude = vec![root.to_path_buf(), work.clone()];

    for s in STAGES.iter().filter(|s| wanted(s.name)) {
        let targets: Vec<Option<&str>> = match s.scope {
            Scope::Engine => vec![None],
            Scope::Template => templates.iter().map(|t| Some(*t)).collect(),
            Scope::OneTemplate => one_template_of(&fences, s.name)
                .filter(|t| templates.contains(t))
                .map(|t| vec![Some(t)])
                .unwrap_or_default(),
        };
        for template in targets {
            let log = layout.log(s.name, template);
            let _ = std::fs::remove_file(&log);
            let label = format!(
                "{}{}",
                s.name,
                template.map(|t| format!(" ({t})")).unwrap_or_default()
            );
            println!("walkthrough: {label} ...");
            let started = Instant::now();
            let (status, detail, sources, commands) =
                run_stage(&layout, &fences, s, template, &exclude, &log, version(&layout))?;
            let seconds = started.elapsed().as_secs_f64();
            println!(
                "walkthrough: {label}: {status} ({seconds:.0} s){}",
                detail.as_ref().map(|d| format!(": {d}")).unwrap_or_default()
            );
            results.push(StageResult {
                stage: s.name.to_owned(),
                template: template.map(str::to_owned),
                status,
                sources,
                commands,
                seconds,
                log: log
                    .strip_prefix(root)
                    .unwrap_or(&log)
                    .to_string_lossy()
                    .into_owned(),
                detail,
            });
            // After every stage, so a long run that is stopped still leaves its results.
            write_report(&layout, &templates, &results, run_all)?;
        }
    }

    let report_path = layout.out.join("report.json");
    let report = write_report(&layout, &templates, &results, run_all)?;
    println!("walkthrough: report {}", report_path.display());
    println!("walkthrough: {NOTE}");
    if run_all && !args.keep {
        let _ = std::fs::remove_dir_all(&work);
    } else {
        println!("walkthrough: work directory kept: {}", work.display());
    }
    let failed: Vec<String> = report
        .stages
        .iter()
        .filter(|r| r.status != "ok")
        .map(|r| {
            format!(
                "{}{}",
                r.stage,
                r.template.as_ref().map(|t| format!(" ({t})")).unwrap_or_default()
            )
        })
        .collect();
    if failed.is_empty() {
        println!("walkthrough: ok");
        Ok(ExitCode::SUCCESS)
    } else {
        eprintln!("walkthrough: failed: {}", failed.join(", "));
        Ok(ExitCode::FAILURE)
    }
}

/// Builds `report.json` from this run's `results` (merged with an earlier report's other stages
/// when only some stages ran) and writes it atomically.
fn write_report(
    layout: &Layout,
    templates: &[&str],
    results: &[StageResult],
    run_all: bool,
) -> Result<Report> {
    let report_path = layout.out.join("report.json");
    let mut stages = results.to_vec();
    if !run_all
        && let Ok(text) = std::fs::read_to_string(&report_path)
        && let Ok(old) = serde_json::from_str::<serde_json::Value>(&text)
        && let Some(entries) = old.get("stages").and_then(|v| v.as_array())
    {
        let ran: BTreeSet<(String, Option<String>)> = results.iter().map(StageResult::key).collect();
        let mut kept: Vec<StageResult> = entries
            .iter()
            .filter_map(stage_from_json)
            .filter(|r| !ran.contains(&r.key()))
            .collect();
        kept.extend(stages);
        let order = |r: &StageResult| {
            STAGES
                .iter()
                .position(|s| s.name == r.stage)
                .unwrap_or(usize::MAX)
        };
        kept.sort_by_key(|r| (order(r), r.template.clone()));
        stages = kept;
    }
    let version = archive_version(&layout.downloads);
    let report = Report {
        schema: REPORT_SCHEMA,
        kind: "regia_walkthrough",
        ok: !stages.is_empty() && stages.iter().all(|r| r.status == "ok"),
        note: NOTE,
        engine_version: version.clone(),
        work: layout.work.display().to_string(),
        templates: templates.iter().map(|t| (*t).to_owned()).collect(),
        differences_from_clean_machine: differences(&layout.target),
        substitutions: version.map(|v| substitutions(&v)).unwrap_or_default(),
        stages,
        findings: FINDINGS.to_vec(),
        questions_for_owner: OWNER_QUESTIONS.to_vec(),
    };
    let tmp = report_path.with_extension("json.tmp");
    std::fs::write(&tmp, serde_json::to_string_pretty(&report)?)?;
    std::fs::rename(&tmp, &report_path)?;
    Ok(report)
}

fn stage_from_json(v: &serde_json::Value) -> Option<StageResult> {
    Some(StageResult {
        stage: v.get("stage")?.as_str()?.to_owned(),
        template: v.get("template").and_then(|t| t.as_str()).map(str::to_owned),
        status: v.get("status")?.as_str()?.to_owned(),
        sources: v
            .get("sources")
            .and_then(|s| s.as_array())
            .map(|a| a.iter().filter_map(|x| x.as_str().map(str::to_owned)).collect())
            .unwrap_or_default(),
        commands: v
            .get("commands")
            .and_then(|c| c.as_str())
            .unwrap_or("")
            .to_owned(),
        seconds: v
            .get("seconds")
            .and_then(serde_json::Value::as_f64)
            .unwrap_or(0.0),
        log: v.get("log").and_then(|c| c.as_str()).unwrap_or("").to_owned(),
        detail: v.get("detail").and_then(|d| d.as_str()).map(str::to_owned),
    })
}

type StageOutcome = (String, Option<String>, Vec<String>, String);

/// Runs one stage for one template (or the engine).
fn run_stage(
    layout: &Layout,
    fences: &[WalkFence],
    s: &Stage,
    template: Option<&str>,
    exclude: &[PathBuf],
    log: &Path,
    version: Option<String>,
) -> Result<StageOutcome> {
    if s.name == "engine-package" {
        let (status, detail) = engine_package(layout, log, s.timeout)?;
        // A fresh engine session: a new terminal in the stranger's downloads folder.
        let session = Session {
            env: stranger_env(&caller_env(), &layout.home, exclude),
            cwd: layout.downloads.clone(),
        };
        save_session(layout, "engine", &session)?;
        return Ok((
            status,
            detail,
            vec!["harness".to_owned()],
            "regia engine package --allow-dirty --out <work>/release; tar -czf".to_owned(),
        ));
    }
    let session_name = template.unwrap_or("engine");
    let mut session = match load_session(layout, session_name) {
        Ok(session) => session,
        Err(err) if template.is_some() => {
            // A template's first stage: a new terminal (the engine session's environment, as if the
            // install page's PATH line were in the shell profile) in the home directory, with the
            // shared target directory.
            let mut session = load_session(layout, "engine").map_err(|_| err)?;
            session.cwd = layout.home.clone();
            session.env.insert(
                "CARGO_TARGET_DIR".to_owned(),
                layout.target.to_string_lossy().into_owned(),
            );
            session
        }
        Err(err) => return Err(err),
    };
    // The host's display, driver choice and limits belong to this invocation, not to the run that
    // saved the session (a second `xvfb-run` has another display and auth file).
    refresh_pass_through(&mut session.env, &caller_env());
    if s.name == "run-package" {
        let (status, detail) = run_package(layout, &session, template.unwrap_or("?"), log, s.timeout)?;
        return Ok((
            status,
            detail,
            vec!["harness".to_owned()],
            "tar -xzf dist/linux/*-linux.tar.gz; <bin> --exit-after-frames 5".to_owned(),
        ));
    }
    let Some(version) = version else {
        return Ok((
            "failed".to_owned(),
            Some("no engine archive: run engine-package first".to_owned()),
            Vec::new(),
            String::new(),
        ));
    };
    let chosen = fences_for(fences, s.name, template);
    if chosen.is_empty() {
        return Ok((
            "skipped".to_owned(),
            Some("no book fence for this stage and template".to_owned()),
            Vec::new(),
            String::new(),
        ));
    }
    let subs = substitutions(&version);
    let scripts: Vec<String> = chosen.iter().map(|f| substitute(&f.script, &subs)).collect();
    let sources: Vec<String> = chosen.iter().map(|f| f.source()).collect();
    let commands = scripts.join("");
    let before_dirs = subdirs(&session.cwd);
    let before_cwd = session.cwd.clone();
    let snapshot = (s.name == "upgrade").then(|| project_snapshot(&session.cwd));
    let (mut status, mut detail) = run_scripts(layout, &mut session, &scripts, log, s.timeout)?;
    if s.name == "new" && status == "ok" && session.cwd == before_cwd {
        // The reader `cd`s into the project they just made; the book says so in prose.
        let created: Vec<PathBuf> = subdirs(&before_cwd).difference(&before_dirs).cloned().collect();
        match created.as_slice() {
            [one] => {
                append(log, &format!("# walkthrough: cd {}", one.display()))?;
                session.cwd = one.clone();
            }
            other => {
                status = "failed".to_owned();
                detail = Some(format!(
                    "`regia new` should create one directory, found {}",
                    other.len()
                ));
            }
        }
    }
    if let Some(before) = snapshot
        && status == "ok"
    {
        let changed = snapshot_changes(&before, &project_snapshot(&session.cwd));
        if !changed.is_empty() {
            status = "failed".to_owned();
            detail = Some(format!("upgrade-project changed {}", changed.join(", ")));
        }
    }
    save_session(layout, session_name, &session)?;
    Ok((status, detail, sources, commands))
}
