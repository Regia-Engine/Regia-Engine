// SPDX-License-Identifier: MPL-2.0
//! Projected hair coverage controls the stable strand prefix and authored card fade.
use regia_render::hair::strands::StrandLod;

#[test]
fn projected_diameter_crosses_both_endpoints_continuously() {
    let maximum = 100_000;
    let mut previous = StrandLod::from_pixels(0.0, maximum);
    assert_eq!(previous.strands, 0);
    assert_eq!(previous.card_coverage, 1.0);
    for step in 1..=32_000 {
        let current = StrandLod::from_pixels(step as f32 / 100.0, maximum);
        assert!(current.strands >= previous.strands);
        assert!(current.card_coverage <= previous.card_coverage);
        assert!((previous.card_coverage - current.card_coverage) < 0.001);
        assert!((current.strand_coverage + current.card_coverage - 1.0).abs() < 1e-6);
        previous = current;
    }
    assert_eq!(previous.strands, maximum);
    assert_eq!(previous.card_coverage, 0.0);
}
