// SPDX-License-Identifier: MPL-2.0
//! `cargo xtask templates-check`: every project template, generated and built (`docs/06` § 5, ADR-2046).
//!
//! For each template id (`regia_templates::TEMPLATE_IDS`) the job runs `regia new` into a fresh
//! temp directory, builds the generated workspace with `cargo build --workspace` (the Android
//! crate excluded: the `android` job builds that target, and a host build of a `cdylib` for Android
//! proves nothing), then starts the generated game binary with `--exit-after-frames 5` as the
//! headless smoke (a display is needed on Linux: CI wraps the job in `xvfb-run`; `--no-run` skips
//! the smoke where there is none). Any generated project that does not compile, or whose binary
//! exits non-zero, fails the job. A template whose game plugin does not build, as happened when a
//! plugin tuple grew past the bundle limit, is caught here and by nothing else.
//!
//! Before any build, every selected template's `template.ron` is read from
//! `crates/regia_templates/templates/<id>/` and checked (`docs/specs/143` § 3.4): it parses, its id
//! is the folder's, its smoke file exists, and its thumbnail exists (a gallery template without one
//! fails; a "More" template without one is a warning). Then each gameplay variant the descriptor
//! lists is generated, built and smoked in turn; [`same_smoke_across_variants`] is the place the
//! Visual-and-Rust comparison of `docs/specs/143` § 4.5 runs.

use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};

use anyhow::{Context, Result, bail};
use clap::Args as ClapArgs;
use regia_templates::{Gameplay, TemplateDescriptor};

/// Arguments of `cargo xtask templates-check`.
#[derive(ClapArgs, Debug, Clone)]
pub struct Args {
    /// Only these templates (repeatable); default: all of them.
    #[arg(long = "template")]
    pub templates: Vec<String>,
    /// Build only; do not start the generated game (no display available).
    #[arg(long)]
    pub no_run: bool,
    /// Cargo target directory shared by the generated projects (default: a folder under the temp dir).
    #[arg(long)]
    pub target_dir: Option<PathBuf>,
    /// Keep the generated projects (their paths are printed) instead of deleting them.
    #[arg(long)]
    pub keep: bool,
}

/// What to build and run for one template.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Plan {
    /// Template id.
    pub template: String,
    /// The gameplay variant `regia new` is asked for: `None` creates the template's default and
    /// passes no `--gameplay` (a template that lists one variant).
    pub gameplay: Option<Gameplay>,
    /// The generated crate name (`regia new <name>` with the snake_case name below).
    pub crate_name: String,
    /// Arguments after `cargo`.
    pub build_args: Vec<String>,
    /// Binary to start for the smoke, relative to the target directory's `debug/`.
    pub binary: String,
    /// Run the smoke. The `net_game` client needs a server, and its own tests run the pair, so this
    /// job only builds it.
    pub smoke: bool,
    /// More cargo invocations after the build, each on its own (ADR-2440: the `net_game` server
    /// crate is never built with the client, and its hosted test needs no display).
    pub then: Vec<Vec<String>>,
}

/// The project name every template is generated under; its crate name is the same.
pub const PROJECT_NAME: &str = "tpl_check";

/// The smoke's arguments: five frames, then exit.
pub const SMOKE_ARGS: [&str; 2] = ["--exit-after-frames", "5"];

/// The build and smoke steps of `template`.
///
/// The workspace templates (`blank`, `first_person`, `third_person`, `top_down`) build every member
/// except `<crate>_android` and run the launcher's binary `<crate>`; `quick` is one crate and runs itself;
/// `net_game` builds its default members (the client) and is not run: its manifest explains why
/// `--workspace` does not apply.
#[must_use]
pub fn plan(template: &str) -> Plan {
    let crate_name = PROJECT_NAME.to_owned();
    let (build_args, binary) = if template == "quick" {
        (vec!["build".to_owned()], crate_name.clone())
    } else if template == "net_game" {
        (vec!["build".to_owned()], format!("{crate_name}_client"))
    } else {
        (
            vec![
                "build".to_owned(),
                "--workspace".to_owned(),
                "--exclude".to_owned(),
                format!("{crate_name}_android"),
            ],
            // The launcher crate is `<crate>_launcher`, but its `[[bin]]` is named `<crate>`.
            crate_name.clone(),
        )
    };
    let then = if template == "net_game" {
        vec![
            vec![
                "build".to_owned(),
                "-p".to_owned(),
                format!("{crate_name}_server"),
            ],
            vec![
                "test".to_owned(),
                "-p".to_owned(),
                crate_name.clone(),
                "--test".to_owned(),
                "hosted".to_owned(),
            ],
        ]
    } else {
        Vec::new()
    };
    Plan {
        template: template.to_owned(),
        gameplay: None,
        crate_name,
        build_args,
        binary,
        smoke: template != "net_game",
        then,
    }
}

/// The plans of every gameplay variant `descriptor` lists, default first. A template with one
/// variant gets one plan without `--gameplay`; with more, each plan names its variant.
#[must_use]
pub fn variant_plans(descriptor: &TemplateDescriptor) -> Vec<Plan> {
    if descriptor.gameplay.len() <= 1 {
        return vec![plan(&descriptor.id)];
    }
    descriptor
        .gameplay
        .iter()
        .map(|variant| Plan {
            gameplay: Some(*variant),
            ..plan(&descriptor.id)
        })
        .collect()
}

/// The `regia new` arguments after `new` for `plan`, with the project created under `work`.
#[must_use]
pub fn new_args(plan: &Plan, work: &Path) -> Vec<std::ffi::OsString> {
    let mut args: Vec<std::ffi::OsString> = vec![
        PROJECT_NAME.into(),
        "--template".into(),
        plan.template.clone().into(),
    ];
    if let Some(variant) = plan.gameplay {
        args.extend(["--gameplay".into(), variant.as_str().into()]);
    }
    args.extend(["--path".into(), work.as_os_str().to_owned()]);
    args
}

/// How serious a descriptor finding is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Severity {
    /// Fails the job.
    Error,
    /// Printed; the job still passes.
    Warning,
}

/// One problem `cargo xtask templates-check` found in a template's descriptor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Finding {
    /// The template folder's id.
    pub template: String,
    /// Whether it fails the job.
    pub severity: Severity,
    /// What is wrong.
    pub message: String,
}

/// The findings for one template's `template.ron`: `text` is the file (or why it could not be read)
/// and `exists` answers whether a path relative to the template folder exists. A thumbnail is
/// required of a gallery template and a warning for one listed under "More".
#[must_use]
pub fn descriptor_findings(
    id: &str,
    text: std::result::Result<&str, String>,
    exists: impl Fn(&str) -> bool,
) -> (Option<TemplateDescriptor>, Vec<Finding>) {
    let finding = |severity, message: String| Finding {
        template: id.to_owned(),
        severity,
        message,
    };
    let text = match text {
        Ok(text) => text,
        Err(why) => {
            return (
                None,
                vec![finding(Severity::Error, format!("template.ron: {why}"))],
            );
        }
    };
    let descriptor = match regia_templates::parse_template_descriptor(text) {
        Ok(descriptor) => descriptor,
        Err(error) => return (None, vec![finding(Severity::Error, error.to_string())]),
    };
    let mut findings = Vec::new();
    if descriptor.id != id {
        findings.push(finding(
            Severity::Error,
            format!("template.ron names id `{}`, its folder is `{id}`", descriptor.id),
        ));
    }
    if let Some(smoke) = &descriptor.smoke
        && !exists(smoke)
    {
        findings.push(finding(
            Severity::Error,
            format!("smoke `{smoke}` does not exist"),
        ));
    }
    if !exists(&descriptor.thumbnail) {
        let severity = if descriptor.gallery {
            Severity::Error
        } else {
            Severity::Warning
        };
        findings.push(finding(
            severity,
            format!("thumbnail `{}` does not exist", descriptor.thumbnail),
        ));
    }
    (Some(descriptor), findings)
}

/// [`descriptor_findings`] for each of `ids`, read from `templates_dir/<id>/template.ron`.
#[must_use]
pub fn check_descriptors(templates_dir: &Path, ids: &[&str]) -> (Vec<TemplateDescriptor>, Vec<Finding>) {
    let mut descriptors = Vec::new();
    let mut findings = Vec::new();
    for id in ids {
        let folder = templates_dir.join(id);
        let text = std::fs::read_to_string(folder.join("template.ron"))
            .map_err(|e| format!("{}: {e}", folder.join("template.ron").display()));
        let (descriptor, mut found) = descriptor_findings(id, text.as_deref().map_err(Clone::clone), |rel| {
            folder.join(rel).is_file()
        });
        descriptors.extend(descriptor);
        findings.append(&mut found);
    }
    (descriptors, findings)
}

/// The Visual-and-Rust comparison of `docs/specs/143` § 4.5: the variants of one template must pass
/// the same smoke test. Each variant already ran the template's smoke in [`run`]; comparing their
/// recorded results needs the functional-test runner of § 4.5, which records them. Until it lands this
/// says so for a template with more than one variant and passes; a one-variant template has nothing to
/// compare.
///
/// # Errors
///
/// None today; the comparison returns the variant whose smoke result differs.
pub fn same_smoke_across_variants(descriptor: &TemplateDescriptor) -> Result<()> {
    if descriptor.gameplay.len() > 1 {
        println!(
            "templates-check: {}: same-smoke comparison across {:?}: not run (needs the spec 143 § 4.5 runner)",
            descriptor.id,
            descriptor.gameplay.iter().map(|g| g.as_str()).collect::<Vec<_>>()
        );
    }
    Ok(())
}

/// The templates to check: `requested` (each validated), or all of them.
///
/// # Errors
///
/// A requested id that is not a template.
pub fn selected(requested: &[String]) -> Result<Vec<&'static str>> {
    if requested.is_empty() {
        return Ok(regia_templates::TEMPLATE_IDS.to_vec());
    }
    requested
        .iter()
        .map(|id| {
            regia_templates::TEMPLATE_IDS
                .iter()
                .copied()
                .find(|known| known == id)
                .with_context(|| {
                    format!(
                        "unknown template `{id}` (available: {})",
                        regia_templates::TEMPLATE_IDS.join(", ")
                    )
                })
        })
        .collect()
}

fn step(label: &str, command: &mut Command) -> Result<()> {
    println!("templates-check: {label}");
    let status = command
        .status()
        .with_context(|| format!("{label}: cannot start the process"))?;
    if !status.success() {
        bail!("{label}: {status}");
    }
    Ok(())
}

/// Generates, builds and smokes one template under `work`.
fn check_one(root: &Path, plan: &Plan, work: &Path, target_dir: &Path, no_run: bool) -> Result<PathBuf> {
    let template = match plan.gameplay {
        Some(variant) => format!("{} ({})", plan.template, variant.as_str()),
        None => plan.template.clone(),
    };
    step(
        &format!("{template}: regia new"),
        Command::new("cargo")
            .current_dir(root)
            .args([
                "run",
                "--locked",
                "-q",
                "-p",
                "regia_cli",
                "--bin",
                "regia",
                "--",
                "new",
            ])
            .args(new_args(plan, work)),
    )?;
    let project = work.join(&plan.crate_name);
    step(
        &format!("{template}: cargo {}", plan.build_args.join(" ")),
        Command::new("cargo")
            .current_dir(&project)
            .args(&plan.build_args)
            .env("CARGO_TARGET_DIR", target_dir),
    )?;
    for args in &plan.then {
        step(
            &format!("{template}: cargo {}", args.join(" ")),
            Command::new("cargo")
                .current_dir(&project)
                .args(args)
                .env("CARGO_TARGET_DIR", target_dir),
        )?;
    }
    if !no_run && plan.smoke {
        let exe = target_dir
            .join("debug")
            .join(format!("{}{}", plan.binary, std::env::consts::EXE_SUFFIX));
        step(
            &format!("{template}: {} {}", plan.binary, SMOKE_ARGS.join(" ")),
            Command::new(&exe)
                .current_dir(&project)
                .args(SMOKE_ARGS)
                .env("REGIA_AUDIO", "off"),
        )?;
    }
    Ok(project)
}

/// Runs the job; exit code 1 lists every template that failed.
pub fn run(root: &Path, args: &Args) -> Result<ExitCode> {
    let templates = selected(&args.templates)?;
    let (descriptors, findings) =
        check_descriptors(&root.join("crates/regia_templates/templates"), &templates);
    let mut failed: Vec<&str> = Vec::new();
    for finding in &findings {
        let label = match finding.severity {
            Severity::Error => "FAILED",
            Severity::Warning => "warning",
        };
        eprintln!(
            "templates-check: {}: descriptor {label}: {}",
            finding.template, finding.message
        );
        if finding.severity == Severity::Error && !failed.contains(&finding.template.as_str()) {
            failed.push(&finding.template);
        }
    }
    static COUNTER: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    let base = std::env::temp_dir().join(format!(
        "regia-templates-check-{}-{}",
        std::process::id(),
        COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    let target_dir = args.target_dir.clone().unwrap_or_else(|| base.join("target"));
    for descriptor in &descriptors {
        let template = descriptor.id.as_str();
        let mut variants_ok = true;
        for plan in variant_plans(descriptor) {
            let folder = match plan.gameplay {
                Some(variant) => format!("{template}-{}", variant.as_str()),
                None => template.to_owned(),
            };
            let work = base.join(&folder);
            std::fs::create_dir_all(&work).with_context(|| format!("creating {}", work.display()))?;
            match check_one(root, &plan, &work, &target_dir, args.no_run) {
                Ok(project) => {
                    println!("templates-check: {folder}: ok ({})", project.display());
                    if !args.keep {
                        let _ = std::fs::remove_dir_all(&work);
                    }
                }
                Err(err) => {
                    eprintln!("templates-check: {folder}: FAILED: {err:#}");
                    variants_ok = false;
                }
            }
        }
        let ok = variants_ok
            && match same_smoke_across_variants(descriptor) {
                Ok(()) => true,
                Err(err) => {
                    eprintln!("templates-check: {template}: FAILED: {err:#}");
                    false
                }
            };
        if !ok && !failed.contains(&template) {
            failed.push(template);
        }
    }
    if !args.keep && args.target_dir.is_none() {
        let _ = std::fs::remove_dir_all(&base);
    }
    if failed.is_empty() {
        println!("templates-check: ok");
        Ok(ExitCode::SUCCESS)
    } else {
        eprintln!("templates-check: failed templates: {}", failed.join(", "));
        Ok(ExitCode::FAILURE)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn workspace_templates_exclude_android_and_run_the_launcher() {
        for id in ["blank", "first_person", "third_person", "top_down"] {
            let plan = plan(id);
            assert!(plan.smoke, "{id}");
            assert_eq!(plan.binary, "tpl_check", "{id}");
            assert_eq!(
                plan.build_args,
                ["build", "--workspace", "--exclude", "tpl_check_android"],
                "{id}"
            );
        }
    }

    #[test]
    fn net_game_builds_the_client_and_is_not_run() {
        let plan = plan("net_game");
        assert_eq!(plan.build_args, ["build"]);
        assert!(!plan.smoke);
    }

    /// ADR-2440: the generated net game's server crate builds on its own, and its hosted test (the
    /// game under the server host, two clients joining by join code) runs.
    #[test]
    fn net_game_also_builds_the_server_and_runs_the_hosted_test() {
        let net = plan("net_game");
        assert_eq!(
            net.then,
            [
                vec!["build", "-p", "tpl_check_server"],
                vec!["test", "-p", "tpl_check", "--test", "hosted"],
            ]
        );
        assert!(plan("quick").then.is_empty());
    }

    #[test]
    fn quick_builds_its_one_crate_and_runs_it() {
        let plan = plan("quick");
        assert_eq!(plan.build_args, ["build"]);
        assert_eq!(plan.binary, "tpl_check");
    }

    #[test]
    fn selection_defaults_to_every_template_and_refuses_unknown_ids() {
        assert_eq!(selected(&[]).expect("all"), regia_templates::TEMPLATE_IDS);
        assert_eq!(selected(&["quick".to_owned()]).expect("one"), ["quick"]);
        let err = selected(&["nope".to_owned()]).expect_err("unknown");
        assert!(err.to_string().contains("blank"), "{err}");
    }

    const GOOD: &str = r#"TemplateDescriptor(
        format_version: 1,
        id: "fixture",
        title: "Fixture",
        summary: "A fixture template.",
        kind: Game,
        dimension: "3d",
        gameplay: [Rust],
        gallery: true,
        thumbnail: "assets/thumbnail.png",
        platforms: ["linux"],
        starter_default: None,
        smoke: Some("game/tests/agent_smoke.rs"),
        min_engine: "0.9.4",
    )"#;

    /// Spec 143 § 3.4: a descriptor that does not parse is an error finding and no build is planned.
    #[test]
    fn a_broken_descriptor_is_a_finding() {
        let broken = GOOD.replace("dimension: \"3d\"", "dimension: \"4d\"");
        let (descriptor, findings) = descriptor_findings("fixture", Ok(&broken), |_| true);
        assert!(descriptor.is_none());
        assert_eq!(findings.len(), 1, "{findings:?}");
        assert_eq!(findings[0].severity, Severity::Error);
        assert!(findings[0].message.contains("does not parse"), "{findings:?}");
        let (_, unreadable) = descriptor_findings("fixture", Err("missing".into()), |_| true);
        assert_eq!(unreadable[0].severity, Severity::Error);
        let (_, renamed) = descriptor_findings("other", Ok(GOOD), |_| true);
        assert!(
            renamed[0].message.contains("its folder is `other`"),
            "{renamed:?}"
        );
        let (descriptor, clean) = descriptor_findings("fixture", Ok(GOOD), |_| true);
        assert!(clean.is_empty(), "{clean:?}");
        assert!(descriptor.is_some());
    }

    /// Spec 143 § 3.4: a missing thumbnail is a finding: an error for a gallery template, a warning
    /// for one under "More". A missing smoke file is an error.
    #[test]
    fn a_missing_thumbnail_is_a_finding() {
        let no_thumbnail = |rel: &str| rel != "assets/thumbnail.png";
        let (_, findings) = descriptor_findings("fixture", Ok(GOOD), no_thumbnail);
        assert_eq!(findings.len(), 1, "{findings:?}");
        assert_eq!(findings[0].severity, Severity::Error);
        assert!(findings[0].message.contains("thumbnail"), "{findings:?}");
        let more = GOOD.replace("gallery: true", "gallery: false");
        let (_, findings) = descriptor_findings("fixture", Ok(&more), no_thumbnail);
        assert_eq!(findings[0].severity, Severity::Warning, "{findings:?}");
        let (_, findings) =
            descriptor_findings("fixture", Ok(GOOD), |rel| rel != "game/tests/agent_smoke.rs");
        assert_eq!(findings[0].severity, Severity::Error);
        assert!(findings[0].message.contains("smoke"), "{findings:?}");
    }

    /// The shipped descriptors parse from their folders, ids match, smoke files exist. Thumbnails
    /// are delivered separately, so their findings are not asserted here.
    #[test]
    fn the_shipped_descriptors_have_no_errors_but_thumbnails() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
        let (descriptors, findings) = check_descriptors(
            &root.join("crates/regia_templates/templates"),
            regia_templates::TEMPLATE_IDS,
        );
        assert_eq!(descriptors.len(), regia_templates::TEMPLATE_IDS.len());
        for finding in &findings {
            assert!(finding.message.starts_with("thumbnail"), "{finding:?}");
        }
        assert_eq!(descriptors.as_slice(), regia_templates::descriptors());
    }

    /// Each listed gameplay variant gets its own plan; a one-variant template passes no
    /// `--gameplay`, so `regia new` makes its default.
    #[test]
    fn every_gameplay_variant_is_planned() {
        let one = regia_templates::parse_template_descriptor(GOOD).expect("parse");
        let plans = variant_plans(&one);
        assert_eq!(plans.len(), 1);
        assert_eq!(plans[0].gameplay, None);
        let args = new_args(&plans[0], Path::new("w"));
        assert!(!args.iter().any(|a| a == "--gameplay"), "{args:?}");
        let two = regia_templates::parse_template_descriptor(
            &GOOD.replace("gameplay: [Rust]", "gameplay: [Visual, Rust]"),
        )
        .expect("parse");
        let plans = variant_plans(&two);
        let variants: Vec<_> = plans.iter().map(|p| p.gameplay).collect();
        assert_eq!(variants, [Some(Gameplay::Visual), Some(Gameplay::Rust)]);
        let args = new_args(&plans[0], Path::new("w"));
        let args: Vec<_> = args.iter().map(|a| a.to_string_lossy().into_owned()).collect();
        assert_eq!(
            args,
            [
                "tpl_check",
                "--template",
                "fixture",
                "--gameplay",
                "visual",
                "--path",
                "w"
            ]
        );
        assert!(same_smoke_across_variants(&two).is_ok());
    }

    #[test]
    fn the_project_name_is_its_own_crate_name() {
        // `regia new` snake-cases the name: it must come back unchanged, or the plan's crate names are wrong.
        assert!(
            PROJECT_NAME
                .chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
        );
    }
}
