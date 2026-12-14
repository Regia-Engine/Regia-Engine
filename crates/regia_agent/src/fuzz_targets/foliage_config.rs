// SPDX-License-Identifier: MPL-2.0
//! `config/foliage.ron` v1 (spec 141 § 11.2, § 15, ADR-10994): the project's foliage dynamics
//! settings: parse with the version peeked first, unknown fields refused, every range validated,
//! then the canonical writer.

use regia_render::foliage_dynamics::config::{FoliageTierBudget, TrampleClass};
use regia_render::foliage_dynamics::{FOLIAGE_CONFIG_FORMAT, FOLIAGE_CONFIG_FORMAT_VERSION, FoliageConfig};

use super::{FuzzInput, FuzzTarget};

/// A config with a forced tier, one project tier row and an extra trample class.
fn fixture() -> String {
    let mut doc = FoliageConfig {
        tier: Some("steam_deck".into()),
        t1_distance_m: 90.0,
        ..FoliageConfig::default()
    };
    doc.tiers.push(FoliageTierBudget {
        name: "steam_deck".into(),
        t1_plants: 4096,
        t1_modes: 8,
        bones: 32_768,
        t2_plants: 64,
        pushers: 16,
        grass_blades: 262_144,
        trample_texels: 256,
        trample_texel_m: 0.25,
        wind_volume: [64, 16, 64],
        wind_cell_m: 4.0,
        wind_every_second_tick: true,
        gpu_ms: 0.5,
    });
    doc.trample_classes.push(TrampleClass {
        name: "reed_bed".into(),
        hold_s: 3.0,
        recovery_s: 12.0,
    });
    doc.to_ron_string().unwrap_or_default()
}

fn load(text: &str) -> Result<String, String> {
    FoliageConfig::from_ron_str(text)
        .and_then(|c| c.to_ron_string())
        .map_err(|e| format!("{}: {e}", e.code()))
}

pub(super) fn targets() -> Vec<FuzzTarget> {
    vec![FuzzTarget {
        name: "foliage-config",
        format: Some(FOLIAGE_CONFIG_FORMAT),
        format_version: FOLIAGE_CONFIG_FORMAT_VERSION,
        round_trip: true,
        input: FuzzInput::Text { fixture, load },
    }]
}
