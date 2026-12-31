// SPDX-License-Identifier: MPL-2.0
//! `regia cloth`: train the learned cloth model on generated garments and measure a trained model
//! (spec 55 § 11.10).
//!
//! `--json` prints one JSON object per line: `start`, `progress`, `evaluation` and `done`.

use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::time::Instant;

use anyhow::{Context, Result, bail};
use clap::{Args, Subcommand};
use regia_asset_pipeline::cloth_train::ClothTrainError;
use regia_asset_pipeline::cloth_train::checkpoint::{Checkpoint, write_atomic};
use regia_asset_pipeline::cloth_train::dataset::{DatasetManifest, check_manifest};
use regia_asset_pipeline::cloth_train::evaluate::{EvalConfig, EvalReport, evaluate};
use regia_asset_pipeline::cloth_train::motion::ClipKind;
use regia_asset_pipeline::cloth_train::train::{TrainConfig, Trainer};
use regia_physics::cloth::learned::weights::ClothNetWeights;
use serde_json::{Value, json};

/// Name of the model a run writes.
const MODEL: &str = "regia_cloth_v1";
/// Motions of the acceptance run.
const EVAL_MOTIONS: [ClipKind; 3] = [ClipKind::Walk, ClipKind::Run, ClipKind::Crouch];

/// `regia cloth` subcommands.
#[derive(Debug, Subcommand)]
pub enum ClothCommand {
    /// Train the learned cloth model on generated bodies, garments and motions.
    Train(TrainArgs),
    /// Measure a trained model on a garment the training never sees.
    Evaluate(EvaluateArgs),
}

/// `regia cloth train` arguments.
#[derive(Debug, Args)]
pub struct TrainArgs {
    /// Directory of the run: dataset manifest, checkpoint, model and training record.
    #[arg(long)]
    pub out: PathBuf,
    /// Dataset manifest to train on. Default: everything the generator can build.
    #[arg(long, value_name = "FILE")]
    pub manifest: Option<PathBuf>,
    /// Continue from the checkpoint in `--out`, with its settings.
    #[arg(long, conflicts_with_all = ["manifest", "seed", "steps", "batch"])]
    pub resume: bool,
    /// Seed of the weights and of every random choice (default 1).
    #[arg(long)]
    pub seed: Option<u64>,
    /// Optimizer steps of the whole run (default 500000).
    #[arg(long)]
    pub steps: Option<u64>,
    /// Garments simulated side by side (default 8).
    #[arg(long)]
    pub batch: Option<u32>,
    /// Stop with a checkpoint after this many steps; `--resume` goes on from there.
    #[arg(long, value_name = "STEPS")]
    pub stop_after: Option<u64>,
    /// Steps between two checkpoints.
    #[arg(long, default_value_t = 1000, value_name = "STEPS")]
    pub checkpoint_every: u64,
    /// Steps between two progress lines.
    #[arg(long, default_value_t = 100, value_name = "STEPS")]
    pub log_every: u64,
    /// Worker threads. Default: one per garment, up to the number of processors.
    #[arg(long)]
    pub threads: Option<NonZeroUsize>,
    /// Print one JSON object per line.
    #[arg(long)]
    pub json: bool,
}

/// `regia cloth evaluate` arguments.
#[derive(Debug, Args)]
pub struct EvaluateArgs {
    /// The `.clothnet.bin` to measure.
    pub model: PathBuf,
    /// Frames at 60 Hz.
    #[arg(long, default_value_t = 600)]
    pub frames: u32,
    /// Substeps per frame.
    #[arg(long, default_value_t = 4)]
    pub substeps: u32,
    /// Network iterations per substep.
    #[arg(long, default_value_t = 10)]
    pub iterations: u32,
    /// Print one JSON object per line.
    #[arg(long)]
    pub json: bool,
}

/// Runs `regia cloth`.
///
/// # Errors
/// When a file cannot be read or written, the data is refused, the training diverges, or the model does
/// not meet the acceptance bounds.
pub fn run(command: &ClothCommand) -> Result<()> {
    match command {
        ClothCommand::Train(args) => train(args),
        ClothCommand::Evaluate(args) => {
            let bytes = std::fs::read(&args.model)
                .with_context(|| format!("cannot read {}", args.model.display()))?;
            let model = ClothNetWeights::from_bytes(&bytes)?;
            let config = EvalConfig {
                frames: args.frames,
                substeps: args.substeps,
                iterations: args.iterations,
            };
            let reports = measure(&model, config, args.json)?;
            finish(&reports)
        }
    }
}

/// Puts the stable code in front of a trainer error.
fn coded(error: ClothTrainError) -> anyhow::Error {
    let code = error.code();
    anyhow::Error::new(error).context(code)
}

fn say(json: bool, value: &Value, text: &str) {
    if json {
        println!("{value}");
    } else {
        println!("{text}");
    }
}

fn read_text(path: &Path) -> Result<String> {
    std::fs::read_to_string(path).with_context(|| format!("cannot read {}", path.display()))
}

fn open_run(args: &TrainArgs, manifest_path: &Path, checkpoint_path: &Path) -> Result<Trainer> {
    if args.resume {
        let checkpoint = Checkpoint::load(checkpoint_path).map_err(coded)?;
        let data = check_manifest(&read_text(manifest_path)?).map_err(coded)?;
        return Trainer::resume(checkpoint, data).map_err(coded);
    }
    if checkpoint_path.exists() {
        bail!(
            "{} exists: pass --resume to go on, or choose another --out",
            checkpoint_path.display()
        );
    }
    let text = match &args.manifest {
        Some(path) => read_text(path)?,
        None => DatasetManifest::regia_owned().to_ron().map_err(coded)?,
    };
    let data = check_manifest(&text).map_err(coded)?;
    let defaults = TrainConfig::default();
    let config = TrainConfig {
        seed: args.seed.unwrap_or(defaults.seed),
        steps: args.steps.unwrap_or(defaults.steps),
        batch: args.batch.unwrap_or(defaults.batch),
        ..defaults
    };
    let trainer = Trainer::new(config, data).map_err(coded)?;
    write_atomic(manifest_path, text.as_bytes()).map_err(coded)?;
    Ok(trainer)
}

fn train(args: &TrainArgs) -> Result<()> {
    let manifest_path = args.out.join("dataset-manifest.ron");
    let checkpoint_path = args.out.join("checkpoint.bin");
    let mut trainer = open_run(args, &manifest_path, &checkpoint_path)?;
    if let Some(threads) = args.threads {
        trainer.set_threads(threads);
    }
    let config = *trainer.config();
    let first = trainer.step_count();
    say(
        args.json,
        &json!({ "event": "start", "step": first, "config": config }),
        &format!(
            "step {first} of {}, batch {}, seed {}",
            config.steps, config.batch, config.seed
        ),
    );
    let stop_at = args
        .stop_after
        .map_or(config.steps, |n| first.saturating_add(n).min(config.steps));
    let started = Instant::now();
    let (mut loss_sum, mut loss_count) = (0.0, 0_u32);
    while trainer.step_count() < stop_at {
        let report = trainer.step().map_err(coded)?;
        loss_sum += report.loss;
        loss_count += 1;
        let last = report.step == stop_at;
        if last || report.step.is_multiple_of(args.log_every.max(1)) {
            let mean_loss = loss_sum / f64::from(loss_count);
            let rate = (report.step - first) as f64 / started.elapsed().as_secs_f64();
            say(
                args.json,
                &json!({
                    "event": "progress",
                    "step": report.step,
                    "steps": config.steps,
                    "mean_loss": mean_loss,
                    "gradient_norm": report.gradient_norm,
                    "learning_rate": report.learning_rate,
                    "rejected": report.rejected,
                    "steps_per_second": rate,
                }),
                &format!(
                    "step {}: mean loss {mean_loss:.6e} J, gradient {:.3e}, {} rejected, {rate:.2} steps/s",
                    report.step, report.gradient_norm, report.rejected
                ),
            );
            (loss_sum, loss_count) = (0.0, 0);
        }
        if last || report.step.is_multiple_of(args.checkpoint_every.max(1)) {
            trainer.checkpoint().save(&checkpoint_path).map_err(coded)?;
        }
    }
    if !trainer.finished() {
        say(
            args.json,
            &json!({ "event": "done", "finished": false, "step": trainer.step_count() }),
            &format!("stopped at step {}; --resume goes on", trainer.step_count()),
        );
        return Ok(());
    }

    let model = trainer.model().map_err(coded)?;
    let reports = measure(&model, EvalConfig::default(), args.json)?;
    let accepted = reports.iter().all(EvalReport::accepted);
    let bytes = model.to_bytes();
    // A model that misses the bounds gets another name, so that no build picks it up.
    let ending = if accepted {
        "clothnet.bin"
    } else {
        "clothnet.bin.rejected"
    };
    let model_path = args.out.join(format!("{MODEL}.{ending}"));
    write_atomic(&model_path, &bytes).map_err(coded)?;
    let hash = ClothNetWeights::file_hash_hex(&bytes);
    let record = json!({
        "event": "done",
        "finished": true,
        "accepted": accepted,
        "model": model_path,
        "model_blake3": hash,
        "manifest_blake3": blake3::hash(read_text(&manifest_path)?.as_bytes()).to_hex().as_str(),
        "config": config,
        "evaluation": reports,
    });
    let record_text = serde_json::to_string_pretty(&record)? + "\n";
    write_atomic(
        &args.out.join(format!("{MODEL}.training.json")),
        record_text.as_bytes(),
    )
    .map_err(coded)?;
    say(
        args.json,
        &record,
        &format!("wrote {} (BLAKE3 {hash})", model_path.display()),
    );
    finish(&reports)
}

fn measure(model: &ClothNetWeights, config: EvalConfig, json: bool) -> Result<Vec<EvalReport>> {
    let params: Vec<f64> = model.values().iter().map(|v| f64::from(*v)).collect();
    // The runs do not depend on each other.
    let reports: Vec<_> = std::thread::scope(|scope| {
        let params = &params;
        let runs = EVAL_MOTIONS.map(|motion| scope.spawn(move || evaluate(params, motion, config)));
        runs.into_iter()
            .map(|run| {
                run.join()
                    .unwrap_or_else(|panic| std::panic::resume_unwind(panic))
            })
            .collect::<Result<_, _>>()
    })
    .map_err(coded)?;
    for r in &reports {
        say(
            json,
            &json!({ "event": "evaluation", "accepted": r.accepted(), "report": r }),
            &format!(
                "{}: potential {:.4e} J, {:.1} % below zero updates ({:.4e} J), {:.1} % below the inertial \
                 prediction ({:.4e} J), {} crossing pairs at worst, {} NaN and {} explosion trips",
                r.motion,
                r.potential,
                100.0 * r.reduction,
                r.zero_update_potential,
                100.0 * r.reduction_from_inertial,
                r.inertial_potential,
                r.worst_intersections,
                r.nan_trips,
                r.explosion_trips
            ),
        );
    }
    Ok(reports)
}

fn finish(reports: &[EvalReport]) -> Result<()> {
    if reports.iter().all(EvalReport::accepted) {
        return Ok(());
    }
    bail!(
        "cloth_train_not_accepted: the model must keep the mean potential at least 90 % below zero updates, \
         without crossing triangles and without guard trips"
    )
}
