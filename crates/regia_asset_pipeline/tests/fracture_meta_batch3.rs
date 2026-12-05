// SPDX-License-Identifier: MPL-2.0
//! KI-GP-025: a `.meta` fracture block keeps the bias and clustering parameters
//! (format batch 3). A v0.7.0 reader drops those keys, so this round trip fails
//! until the settings struct stores them.

use regia_asset_pipeline::fracture_cook::FractureCookSettings;

#[test]
fn fracture_meta_round_trips_bias_and_clusters() {
    let text = r"(
        chunks: 8,
        seed: 3,
        bias: Some(1.0),
        impact_at: Some((0.0, 1.0, 2.0)),
        clusters: Some(4),
        spread: Some(0.25),
    )";
    let settings: FractureCookSettings = match ron::from_str(text) {
        Ok(settings) => settings,
        Err(err) => panic!("fracture settings parse: {err}"),
    };
    let out = match ron::to_string(&settings) {
        Ok(out) => out,
        Err(err) => panic!("serialize: {err}"),
    };
    assert!(
        out.contains("bias") && out.contains("clusters"),
        "bias and clusters were dropped: {out}"
    );
}
