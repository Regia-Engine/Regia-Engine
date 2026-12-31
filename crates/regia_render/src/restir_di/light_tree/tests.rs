// SPDX-License-Identifier: MPL-2.0
//! The light tree (ADR-16277) against brute force: a walk ends at each light as often as the
//! chance it reports, the backward probability agrees, near lights are favoured, lights behind a
//! surface are not written off, and light estimated through the tree is right on average and less
//! noisy than picking by power where lights are near.

use regia_core::glam::Vec3;

use super::*;
use crate::restir_di::{ManyLight, Rng};

/// Torches along a corridor 100 m long, plus one big lamp at its far end: 37 small lights of
/// power 10 and one of power 400.
fn corridor() -> Vec<ManyLight> {
    let mut lights = Vec::new();
    for i in 0..37 {
        let x = ((i * 17) % 37) as f32 * 2.7;
        lights.push(ManyLight::point([x, 2.0, 0.0], [1.0, 1.0, 1.0], 10.0, 20.0, 0.1));
    }
    lights.push(ManyLight::point(
        [100.0, 3.0, 0.0],
        [1.0, 1.0, 1.0],
        400.0,
        20.0,
        0.5,
    ));
    lights
}

/// What light `l` gives a floor point facing up: its power over the squared distance, by the
/// cosine (0 from below the floor).
fn arriving(light: &ManyLight, at: Vec3) -> f32 {
    let to = position(light) - at;
    let d2 = to.length_squared();
    if to.y <= 0.0 {
        0.0
    } else {
        light_power(light) * (to.y / d2.sqrt()) / d2
    }
}

/// The estimate of `arriving` at `at` from one candidate drawn by `f`, weighted by `1/p`.
fn estimate(
    tree: &LightTree,
    lights: &[ManyLight],
    at: Vec3,
    normal: Vec3,
    rng: &mut Rng,
    source: CandidateSource,
) -> f32 {
    let (light, probability) = match source {
        CandidateSource::Tree => tree.draw(at, normal, rng).unwrap_or((u32::MAX, 0.0)),
        CandidateSource::Power => tree
            .pick_by_power(rng.next())
            .map(|l| (l, tree.power_probability(l)))
            .unwrap_or((u32::MAX, 0.0)),
        CandidateSource::Uniform => {
            let light = (rng.next() * lights.len() as f32) as u32 % lights.len() as u32;
            (light, 1.0 / lights.len() as f32)
        }
    };
    if light == u32::MAX || probability <= 0.0 {
        return 0.0;
    }
    arriving(&lights[light as usize], at) / probability
}

#[derive(Clone, Copy)]
enum CandidateSource {
    Tree,
    Power,
    Uniform,
}

#[test]
fn the_leaf_count_is_the_next_power_of_two() {
    let build = |n: u32| {
        LightTree::build(
            &(0..n)
                .map(|_| ManyLight::point([0.0; 3], [1.0; 3], 1.0, 1.0, 0.0))
                .collect::<Vec<_>>(),
        )
    };
    assert_eq!(build(0).leaf_count, 1);
    assert_eq!(build(1).leaf_count, 1);
    assert_eq!(build(5).leaf_count, 8);
    assert_eq!(build(8).leaf_count, 8);
    assert_eq!(build(38).leaf_count, 64);
}

#[test]
fn a_walk_ends_at_each_light_as_often_as_it_reports_and_near_lights_win() {
    let lights = corridor();
    let tree = LightTree::build(&lights);
    let at = Vec3::new(20.0, 0.0, 0.0);
    let up = Vec3::Y;
    let draws = 200_000;
    let mut hits = vec![0u32; lights.len()];
    let mut rng = Rng::new(1, 0, 0, 12345);
    for _ in 0..draws {
        let Some((light, p)) = tree.draw(at, up, &mut rng) else {
            continue;
        };
        assert!(p > 0.0);
        hits[light as usize] += 1;
    }
    let mut total = 0.0f32;
    for (light, &h) in hits.iter().enumerate() {
        let p = tree.combined_probability(at, up, light as u32);
        total += p;
        let expected = p * draws as f32;
        assert!(
            (h as f32 - expected).abs() < 6.0 * (expected + 1.0).sqrt() + 3.0,
            "light {light}: {h} hits vs {expected} expected"
        );
    }
    assert!((total - 1.0).abs() < 1e-3, "probabilities sum to {total}");

    // The torch nearest the point is likelier than the lamp 80 m off, though it has a fortieth of
    // its power: by power alone the lamp would win forty to one.
    let mut nearest = 0;
    for light in 1..37 {
        if (position(&lights[light]).x - at.x).abs() < (position(&lights[nearest]).x - at.x).abs() {
            nearest = light;
        }
    }
    let near_chance = tree.probability(at, up, nearest as u32);
    let lamp_chance = tree.probability(at, up, 37);
    assert!(
        near_chance > lamp_chance,
        "near {near_chance} vs lamp {lamp_chance}"
    );
}

#[test]
fn a_light_behind_the_surface_is_not_written_off() {
    // Three lights above a floor and three below it: the tree keeps the ones below possible (its
    // cosine floor), because the sampler's target keeps their support positive behind the normal.
    let mut lights = Vec::new();
    for i in 0..3 {
        lights.push(ManyLight::point(
            [i as f32 * 3.0, 2.0, 1.0],
            [1.0; 3],
            5.0,
            10.0,
            0.1,
        ));
        lights.push(ManyLight::point(
            [i as f32 * 3.0, -2.0, 1.0],
            [1.0; 3],
            50.0,
            10.0,
            0.1,
        ));
    }
    let tree = LightTree::build(&lights);
    let at = Vec3::new(3.0, 0.0, 0.0);
    let up = Vec3::Y;
    for (light, l) in lights.iter().enumerate() {
        assert!(
            tree.probability(at, up, light as u32) > 0.0,
            "light {light} at y={} must stay possible",
            position(l).y
        );
    }
}

#[test]
fn light_estimated_through_the_tree_is_unbiased_and_less_noisy_near_lights() {
    let lights = corridor();
    let tree = LightTree::build(&lights);
    let up = Vec3::Y;
    let n = 200_000.0f64;
    for x in [3.0f32, 41.0, 77.0, 99.0] {
        let at = Vec3::new(x, 0.0, 0.4);
        let mut truth = 0.0f32;
        for light in &lights {
            truth += arriving(light, at);
        }

        // (mean, variance) over `n` independent draws for one candidate source.
        let run = |source: CandidateSource| -> (f64, f64) {
            let mut rng = Rng::new(1, 0, 0, 77 + x as u32);
            let mut mean = 0.0;
            let mut square = 0.0;
            for _ in 0..n as u64 {
                let e = f64::from(estimate(&tree, &lights, at, up, &mut rng, source));
                mean += e;
                square += e * e;
            }
            mean /= n;
            square /= n;
            (mean, square - mean * mean)
        };

        let (tree_mean, tree_var) = run(CandidateSource::Tree);
        let (power_mean, power_var) = run(CandidateSource::Power);
        let (uniform_mean, uniform_var) = run(CandidateSource::Uniform);
        // Unbiased: the mean sits within a few standard errors of the truth (the power and uniform
        // estimators are heavy-tailed where one light dominates, so the bound is loose).
        for (mean, var, name) in [
            (tree_mean, tree_var, "tree"),
            (power_mean, power_var, "power"),
            (uniform_mean, uniform_var, "uniform"),
        ] {
            let se = (var / n).max(1e-12).sqrt();
            assert!(
                (mean - f64::from(truth)).abs() < 5.0 * se,
                "x {x}: {name} {mean} vs truth {truth} ({:.1} sigma)",
                (mean - f64::from(truth)).abs() / se
            );
        }
        // Among the torches the tree is far less noisy; beside the big lamp, where power already
        // picks well, it must at least not be much worse.
        if x < 90.0 {
            assert!(
                tree_var < 0.5 * power_var && tree_var < 0.5 * uniform_var,
                "x {x}: tree {tree_var} vs power {power_var} and uniform {uniform_var}"
            );
        } else {
            assert!(
                tree_var < 2.0 * power_var,
                "x {x}: tree {tree_var} vs power {power_var}"
            );
        }
    }
}

/// A light without a usable power or position is never picked and takes no share from the others.
#[test]
fn a_broken_light_leaves_the_other_lights_their_probabilities() {
    let at = Vec3::ZERO;
    let good = [
        ManyLight::point([1.0, 2.0, 0.0], [1.0; 3], 100.0, 10.0, 0.1),
        ManyLight::point([-3.0, 2.0, 1.0], [1.0; 3], 300.0, 10.0, 0.1),
    ];
    let clean = LightTree::build(&good);
    let broken = [
        ManyLight::point([0.0, 2.0, 0.0], [1.0; 3], f32::NAN, 10.0, 0.1),
        ManyLight::point([0.0, 2.0, 0.0], [1.0; 3], -500.0, 10.0, 0.1),
        ManyLight::point([0.0, 2.0, 0.0], [1.0; 3], f32::INFINITY, 10.0, 0.1),
        ManyLight::point([f32::NAN, 2.0, 0.0], [1.0; 3], 100.0, 10.0, 0.1),
        ManyLight::point([0.0, f32::INFINITY, 0.0], [1.0; 3], 100.0, 10.0, 0.1),
    ];
    for (case, broken) in broken.into_iter().enumerate() {
        let tree = LightTree::build(&[good[0], broken, good[1]]);
        assert_eq!(tree.power_probability(1), 0.0, "case {case}");
        assert_eq!(tree.combined_probability(at, Vec3::Y, 1), 0.0, "case {case}");
        for (light, same) in [(0, 0), (2, 1)] {
            let p = tree.combined_probability(at, Vec3::Y, light);
            let expected = clean.combined_probability(at, Vec3::Y, same);
            assert!((p - expected).abs() < 1e-5, "case {case}: {p} for {expected}");
        }
        let mut rng = Rng::new(1, 2, 3, 7);
        for _ in 0..256 {
            let (light, p) = tree.draw(at, Vec3::Y, &mut rng).expect("a light");
            assert!(
                light != 1 && p > 0.0 && p <= 1.0,
                "case {case}: light {light} at {p}"
            );
        }
    }
}

/// Powers whose sum leaves the `f32` range still give every light a finite share.
#[test]
fn a_power_sum_past_the_float_range_stays_finite() {
    let lights = [1.0, 2.0, 3.0, 4.0].map(|x| {
        ManyLight::spot(
            [x, 2.0, 0.0],
            [0.0, -1.0, 0.0],
            [1.0; 3],
            2.0e38,
            [0.4, 0.8],
            10.0,
            0.1,
        )
    });
    let tree = LightTree::build(&lights);
    let sum: f32 = (0..4).map(|light| tree.power_probability(light)).sum();
    assert!((sum - 1.0).abs() < 1e-5, "{sum}");
    for light in 0..4 {
        let p = tree.power_probability(light);
        assert!((p - 0.25).abs() < 1e-5, "light {light}: {p}");
    }
}
