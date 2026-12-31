// SPDX-License-Identifier: MPL-2.0
//! `regia assets texture-pack|texture-effects`: channel packs and texture effects written as PNG
//! files, on the GPU or the CPU (ADR-16020).
use std::path::PathBuf;

use anyhow::{Context, Result};
use clap::Args;
use regia_asset_pipeline::texture_gpu::{
    EffectOutput, TextureBackend, TextureBackendChoice, TextureEncoding, TextureProcessor, export_effects,
    export_texpack,
};
use serde_json::json;

/// Arguments of `regia assets texture-pack`.
#[derive(Debug, Args)]
pub struct TexturePackArgs {
    /// The `.texpack.ron` recipe.
    pub recipe: PathBuf,
    /// The PNG to write.
    #[arg(long, value_name = "PNG")]
    pub out: PathBuf,
    /// Where to pack: `auto` uses a hardware GPU when there is one, else the CPU; `cpu`; `gpu`
    /// fails when no adapter opens. The file is the same either way.
    #[arg(long, value_name = "auto|cpu|gpu", default_value = "auto")]
    pub backend: TextureBackendChoice,
    /// Print one JSON report.
    #[arg(long)]
    pub json: bool,
}

/// Arguments of `regia assets texture-effects`.
#[derive(Debug, Args)]
pub struct TextureEffectsArgs {
    /// The source image (PNG, JPEG, TGA or BMP). It is decoded and uploaded once for all outputs.
    pub source: PathBuf,
    /// One output as `FILE.png=EFFECTS`, where EFFECTS is a JSON array run in order, such as
    /// `rough.png=[{"effect":"invert"},{"effect":"box_blur","radius":2}]`. Repeat for more.
    #[arg(long = "output", value_name = "PNG=EFFECTS", required = true, value_parser = parse_output)]
    pub outputs: Vec<OutputArg>,
    /// How the source's and the outputs' red, green and blue store their values: `linear`
    /// (roughness, height, masks) or `srgb` (base color).
    #[arg(long, value_name = "linear|srgb", default_value = "linear")]
    pub encoding: TextureEncoding,
    /// Where to work: `auto`, `cpu` or `gpu`, as for `texture-pack`.
    #[arg(long, value_name = "auto|cpu|gpu", default_value = "auto")]
    pub backend: TextureBackendChoice,
    /// Print one JSON report, with the GPU transfers.
    #[arg(long)]
    pub json: bool,
}

/// One `--output`: a file and the effects that make it.
#[derive(Clone, Debug)]
pub struct OutputArg(EffectOutput);

fn parse_output(text: &str) -> Result<OutputArg, String> {
    let (out, effects) = text
        .split_once(".png=")
        .or_else(|| text.split_once(".PNG="))
        .ok_or("expected FILE.png=[effects]")?;
    let effects = serde_json::from_str(effects).map_err(|e| format!("effects: {e}"))?;
    Ok(OutputArg(EffectOutput {
        out: PathBuf::from(&text[..out.len() + ".png".len()]),
        effects,
        encoding: TextureEncoding::default(),
    }))
}

fn place(backend: TextureBackend) -> &'static str {
    match backend {
        TextureBackend::Cpu => "CPU",
        TextureBackend::Gpu => "GPU",
    }
}

fn print_fallback(processor: &TextureProcessor) {
    if let Some(reason) = processor.fallback() {
        println!("  worked on the CPU: {reason}");
    }
}

/// Packs the recipe and writes the PNG.
///
/// # Errors
/// A recipe that does not pack, an output that cannot be written, or `--backend gpu` without an
/// adapter.
pub fn run_pack(args: &TexturePackArgs) -> Result<()> {
    let processor = TextureProcessor::open(args.backend)?;
    let done = export_texpack(&args.recipe, &args.out, &processor)?;
    if args.json {
        let mut report = serde_json::to_value(&done).context("report")?;
        report["fallback"] = json!(processor.fallback());
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else {
        println!(
            "{}: {}x{}, packed on the {}",
            done.out.display(),
            done.width,
            done.height,
            place(done.backend)
        );
        print_fallback(&processor);
    }
    Ok(())
}

/// Runs the effects of every output and writes the PNGs.
///
/// # Errors
/// A source that does not decode, an effect out of range, an output that cannot be written, or
/// `--backend gpu` without an adapter.
pub fn run_effects(args: &TextureEffectsArgs) -> Result<()> {
    let processor = TextureProcessor::open(args.backend)?;
    let outputs: Vec<EffectOutput> = args
        .outputs
        .iter()
        .map(|OutputArg(output)| EffectOutput {
            encoding: args.encoding,
            ..output.clone()
        })
        .collect();
    let done = export_effects(&args.source, args.encoding, &outputs, &processor)?;
    if args.json {
        let mut report = serde_json::to_value(&done).context("report")?;
        report["fallback"] = json!(processor.fallback());
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else {
        for file in &done.files {
            println!(
                "{}: {}x{}, made on the {}",
                file.out.display(),
                done.width,
                done.height,
                place(file.backend)
            );
        }
        print_fallback(&processor);
    }
    Ok(())
}
