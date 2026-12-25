// SPDX-License-Identifier: MPL-2.0
//! CPU controls for the baked card-map shader contract.
use regia_render::hair::cards::{CardMaps, depth_visibility, flow_tangent, lobe_exponent, strand_color};

#[test]
fn absent_maps_have_no_active_channels() {
    assert_eq!(CardMaps::EMPTY.flags(), 0);
}

#[test]
fn flow_decodes_in_the_card_frame_and_neutral_falls_back() {
    let t = [0.0, 1.0, 0.0];
    let n = [0.0, 0.0, 1.0];
    assert_eq!(flow_tangent([0.5, 0.5], t, n, 1.0), t);
    assert_eq!(flow_tangent([1.0, 0.5], t, n, 1.0), t);
    assert_eq!(flow_tangent([0.5, 1.0], t, n, 1.0), [-1.0, 0.0, 0.0]);
    assert_eq!(flow_tangent([0.5, 1.0], t, n, -1.0), [1.0, 0.0, 0.0]);
}

#[test]
fn depth_is_monotone_and_roughness_broadens_the_lobes() {
    assert_eq!(depth_visibility(0.0, 4.0), 1.0);
    assert_eq!(depth_visibility(1.0, 0.0), 1.0);
    assert!(depth_visibility(0.8, 2.0) < depth_visibility(0.2, 2.0));
    assert!(lobe_exponent(120.0, 0.8, 1.0) < lobe_exponent(120.0, 0.2, 1.0));
    assert_eq!(lobe_exponent(120.0, 0.8, 0.0), 120.0);
}

#[test]
fn strand_variation_is_stable_and_zero_strength_is_identity() {
    let color = [0.4, 0.2, 0.1];
    assert_eq!(strand_color(color, 0.9, 0.0, 0.0), color);
    assert_eq!(
        strand_color(color, 0.2, 0.3, 0.3),
        strand_color(color, 0.2, 0.3, 0.3)
    );
    assert_ne!(
        strand_color(color, 0.2, 0.3, 0.3),
        strand_color(color, 0.8, 0.3, 0.3)
    );
}

#[test]
fn every_optional_channel_has_an_independent_fallback() {
    use regia_render::hair::cards::{ALL, FLOW, ROOT, ramp_coordinate};
    use regia_render::{GraphTexture, LabTexture};
    let mut maps = CardMaps::EMPTY;
    maps.channels = ALL;
    assert_eq!(maps.flags(), 0, "channel bits cannot fabricate a texture");
    maps.strand = Some(GraphTexture::rgba(
        LabTexture {
            width: 1,
            height: 1,
            rgba: vec![0, 0, 0, 0],
        },
        false,
    ));
    maps.channels = ROOT;
    assert_eq!(maps.flags(), ROOT);
    maps.flow = maps.strand.clone();
    assert_eq!(maps.flags(), ROOT | FLOW);
    maps.strand = None;
    assert_eq!(maps.flags(), FLOW);
    assert_eq!(ramp_coordinate(0.7, None), 0.7);
    assert_eq!(ramp_coordinate(0.7, Some(0.1)), 0.1);
}

#[test]
fn flow_follows_the_differentiated_sway_frame() {
    use regia_render::FoliageSway;
    use regia_render::hair::cards::deformed_frame;
    let sway = FoliageSway {
        stiffness: 0.08,
        height_m: 1.6,
        flutter_m: 0.0,
        ..Default::default()
    };
    let normal = [0.0, 0.0, 1.0];
    for time in [0.0, 0.5, 1.0, 2.0] {
        let offset = |p| sway.offset(p, normal, 1.0, [0.0; 3], time, [4.0, 0.0]);
        let (t, n) = deformed_frame([0.0, 0.8, 0.0], [0.0, 1.0, 0.0], normal, 1.0, offset);
        assert!(t[0] > 0.0, "tangent bends downwind at {time}");
        let flow = flow_tangent([1.0, 0.5], t, n, 1.0);
        for (a, b) in flow.into_iter().zip(t) {
            assert!((a - b).abs() < 1e-6);
        }
        let cross_flow = flow_tangent([0.5, 1.0], t, n, 1.0);
        let dot = cross_flow.into_iter().zip(t).map(|(a, b)| a * b).sum::<f32>();
        assert!(dot.abs() < 1e-5, "flow stays in the deformed frame");
    }
}

#[test]
fn mapped_lobes_root_darkening_and_shift_match_the_shader_formulas() {
    use hair::cards::{lobe_exponents, mapped_shift, root_darkening};
    use regia_render::{HairFactors, hair};
    let h = HairFactors::strands();
    assert_eq!(mapped_shift(&h, 0.2, None), hair::strand_shift(&h, 0.2));
    assert_eq!(mapped_shift(&h, 0.2, Some(1.0)), h.shift_noise * 0.5);
    assert_eq!(mapped_shift(&h, 0.8, Some(1.0)), mapped_shift(&h, 0.2, Some(1.0)));
    assert_eq!(root_darkening(0.0, 0.5), 0.5);
    assert_eq!(root_darkening(1.0, 0.5), 1.0);
    assert_eq!(root_darkening(0.5, 0.5), 0.75);
    assert_eq!(lobe_exponents(120.0, 24.0, 0.5, 1.0), [30.0, 6.0]);
    assert_eq!(lobe_exponents(120.0, 24.0, 0.5, 0.0), [120.0, 24.0]);
}

#[test]
fn degenerate_deformation_frames_preserve_the_input_like_the_vertex_shader() {
    use regia_render::hair::cards::deformed_frame;
    let position = [0.0, 0.8, 0.0];
    let offset = |p: [f32; 3]| [p[1] * p[1], 0.0, 0.0];
    for (tangent, normal) in [
        ([0.0; 3], [0.0, 0.0, 1.0]),
        ([0.0, 1.0, 0.0], [0.0; 3]),
        ([0.0, 1e-8, 0.0], [0.0, 0.0, 1.0]),
        ([0.0, 1.0, 0.0], [0.0, 0.0, 1e-8]),
        ([0.0, 0.0, 1.0], [0.0, 0.0, 1.0]),
        ([0.0, f32::NAN, 0.0], [0.0, 0.0, 1.0]),
        ([0.0, 1.0, 0.0], [0.0, 0.0, f32::INFINITY]),
    ] {
        let (actual_tangent, actual_normal) = deformed_frame(position, tangent, normal, 1.0, offset);
        assert_eq!(
            (actual_tangent.map(f32::to_bits), actual_normal.map(f32::to_bits)),
            (tangent.map(f32::to_bits), normal.map(f32::to_bits)),
            "degenerate frame: tangent={tangent:?}, normal={normal:?}"
        );
    }
}

#[test]
fn deformed_basis_preserves_small_bends_far_from_the_world_origin() {
    use regia_render::hair::cards::deformed_frame;
    let offset = |p: [f32; 3]| [p[1] * 0.001, 0.0, 0.0];
    let t = [0.0, 1.0, 0.0];
    let n = [0.0, 0.0, 1.0];
    let local = deformed_frame([0.0, 0.8, 0.0], t, n, 1.0, offset);
    let distant = deformed_frame([4096.0, 0.8, 0.0], t, n, 1.0, offset);
    assert_eq!(
        local, distant,
        "translation must not erase the offset differential"
    );
    assert!((distant.0[0] - 0.001).abs() < 1e-6, "small bend survives");
}

#[test]
fn central_difference_matches_analytic_quadratic_sway_and_bends_the_tip() {
    use regia_render::FoliageSway;
    use regia_render::hair::cards::deformed_frame;
    let sway = FoliageSway {
        stiffness: 0.08,
        height_m: 1.6,
        flutter_m: 0.0,
        ..Default::default()
    };
    let normal = [0.0, 0.0, 1.0];
    let wind = [4.0, 0.0];
    let time = 0.75;
    let offset = |p| sway.offset(p, normal, 1.0, [0.0; 3], time, wind);

    // Interior point: symmetric central difference has zero second-order error on h^2 bend.
    let (t_mid, _) = deformed_frame([0.0, 0.8, 0.0], [0.0, 1.0, 0.0], normal, 1.0, offset);
    let lap = (time / sway.gust_period_s).rem_euclid(1.0);
    let w = std::f32::consts::TAU * lap;
    let gust = 0.7 + 0.2 * w.sin() + 0.1 * (3.0 * w).sin();
    let amp = (sway.stiffness * 4.0 * gust).min(0.5 * sway.height_m);
    let h = 0.5f32;
    let dx = 2.0 * amp * h / sway.height_m;
    let dy = 1.0 - 3.0 * amp * amp * h * h / (2.0 * sway.height_m * sway.height_m);
    let len = (dx * dx + dy * dy).sqrt();
    assert!(
        (t_mid[0] - dx / len).abs() < 2e-6 && (t_mid[1] - dy / len).abs() < 2e-6,
        "interior tangent matches analytic derivative: got {t_mid:?}, expected [{}, {}]",
        dx / len,
        dy / len
    );

    // Tip vertex at h = 1.0: central difference keeps a downwind bend instead of clamping flat.
    let (t_tip, _) = deformed_frame([0.0, 1.6, 0.0], [0.0, 1.0, 0.0], normal, 1.0, offset);
    assert!(t_tip[0] > 0.1, "tip tangent stays bent downwind: {t_tip:?}");
}
