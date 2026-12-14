// SPDX-License-Identifier: MPL-2.0
//! Renders the spatial-acoustics listening demo to WAV for A/B listening (ADR-11235,
//! `docs/specs/16-audio.md` § 3g): every scenario twice, `before` (single-ray occlusion, one
//! point emitter, no room) and `after` (line source, spectral occlusion with diffraction, room
//! probe, early reflections, reverb). Headless and deterministic.
//!
//! ```text
//! cargo run --release -p regia_audio --example acoustics_demo -- <out-dir>
//! ```
//!
//! Prints one line per render (level, 3 kHz+ over 500 Hz− brightness and wet level at the start,
//! middle and end) and writes `<scenario>_<before|after>.wav` plus `metrics.txt` into `<out-dir>`
//! (default `target/acoustics-demo`).

use std::path::PathBuf;

use regia_audio::acoustics::{CreekScenario, RENDER_RATE, RenderMode, render_scenario, write_wav_stereo};

fn main() -> std::io::Result<()> {
    let out = std::env::args()
        .nth(1)
        .map_or_else(|| PathBuf::from("target/acoustics-demo"), PathBuf::from);
    std::fs::create_dir_all(&out)?;
    let mut report = String::new();
    for scenario in CreekScenario::all() {
        for mode in [RenderMode::Before, RenderMode::After] {
            let rendered = render_scenario(&scenario, mode);
            let m = &rendered.metrics;
            let path = out.join(format!("{}_{}.wav", scenario.name, mode.name()));
            // The same fixed gain for both modes so levels compare by ear.
            write_wav_stereo(&path, &rendered.left, &rendered.right, RENDER_RATE, 2.0)?;
            let pick = |v: &[f32]| {
                let n = v.len();
                if n == 0 {
                    return String::from("-");
                }
                format!("{:.1}/{:.1}/{:.1}", v[0], v[n / 2], v[n - 1])
            };
            let line = format!(
                "{:<20} {:<6} rms {:6.1} dB  level(start/mid/end) {}  brightness {}  direct brightness {}  wet {}  max gain step {:.3} dB  max cutoff step {:.4} oct  -> {}\n",
                scenario.name,
                mode.name(),
                m.rms_db,
                pick(&m.second_rms_db),
                pick(&m.second_brightness_db),
                pick(&m.second_dry_brightness_db),
                pick(&m.second_wet_db),
                m.max_gain_step_db,
                m.max_cutoff_step_oct,
                path.display()
            );
            print!("{line}");
            report.push_str(&line);
        }
    }
    std::fs::write(out.join("metrics.txt"), report)
}
