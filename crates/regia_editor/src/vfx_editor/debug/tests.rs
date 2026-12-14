// SPDX-License-Identifier: MPL-2.0
//! The Debug tab: aggregation per system, the tier table, the pump's world choice, the agent
//! method and a headless draw. Scenes step with fixed `dt`, no wall clock.

use regia_core::math::Vec3;
use regia_vfx::scene::VfxLibrary;
use regia_vfx::sim::LodInput;
use regia_vfx::{VfxScene, VfxSettings, showcase};
use serde_json::json;

use super::*;

fn stats(id: u64, effect: &str, live: u32, budget: u32, active: bool) -> VfxInstanceStats {
    VfxInstanceStats {
        id,
        effect: effect.into(),
        live,
        budget,
        active,
        age: 0.5,
    }
}

/// A scene playing two explosions and one sparks effect, stepped `steps` fixed updates.
fn scene(steps: usize, caps: Option<QualityTier>) -> (VfxScene, String, String) {
    let (explosion, sparks) = (showcase::explosion(), showcase::sparks());
    let names = (explosion.name.clone(), sparks.name.clone());
    let mut lib = VfxLibrary::new();
    lib.add(explosion).expect("explosion");
    lib.add(sparks).expect("sparks");
    let mut scene = VfxScene::new(lib);
    if let Some(tier) = caps {
        scene
            .significance_mut()
            .set_caps(regia_vfx::quality::significance_caps(tier));
    }
    scene.spawn(&names.0, Vec3::ZERO, Vec3::Y, 1).expect("spawn");
    scene.spawn(&names.0, Vec3::X * 4.0, Vec3::Y, 2).expect("spawn");
    scene.spawn(&names.1, -Vec3::X * 4.0, Vec3::Y, 3).expect("spawn");
    let lod = LodInput {
        camera_pos: Vec3::new(0.0, 2.0, -10.0),
    };
    let profile = VfxSettings::default().profile;
    for _ in 0..steps {
        scene.update_budgets(1.0 / 60.0, &lod, profile.particle_capacity, profile.smoke_budget);
    }
    (scene, names.0, names.1)
}

fn world_with(scene: VfxScene) -> World {
    let mut world = World::new();
    world.insert_resource(scene);
    world.insert_resource(VfxSettings::default());
    world
}

#[test]
fn aggregate_sums_instances_per_system_most_live_first() {
    let instances = [
        stats(1, "smoke", 40, 100, true),
        stats(2, "fire", 90, 80, true),
        stats(3, "smoke", 70, 100, false),
        stats(4, "fire", 10, 80, false),
    ];
    let mut rows = vec![SystemRow::default()];
    aggregate(&instances, &mut rows);
    assert_eq!(rows.len(), 2);
    assert_eq!(
        rows[0],
        SystemRow {
            effect: "smoke".into(),
            instances: 2,
            active: 1,
            live: 110,
            peak: 70,
            budget: 100,
            over_budget: 0,
        }
    );
    assert_eq!(rows[1].effect, "fire");
    assert_eq!((rows[1].live, rows[1].peak, rows[1].over_budget), (100, 90, 1));
    aggregate(&[], &mut rows);
    assert!(rows.is_empty());
}

#[test]
fn tier_rows_list_every_tier_side_by_side_with_scene_fit_and_effect_copies() {
    let rows = tier_rows(Some((40, 15_000)), Some(500));
    let tiers: Vec<QualityTier> = rows.iter().map(|r| r.tier).collect();
    assert_eq!(tiers, QualityTier::EVERY);
    let caps_of = |t: QualityTier| rows.iter().find(|r| r.tier == t).expect("tier");
    let mobile = caps_of(QualityTier::MobileLow);
    let caps = regia_vfx::quality::significance_caps(QualityTier::MobileLow);
    assert_eq!(Some(mobile.max_instances), caps.max_instances);
    assert_eq!(Some(mobile.max_live), caps.max_live);
    assert_eq!(
        mobile.scene_fits,
        Some(false),
        "40 instances exceed the cheapest tier"
    );
    assert_eq!(caps_of(QualityTier::Ultra).scene_fits, Some(true));
    // Copies: limited by live particles, then by the instance cap.
    let ultra = caps_of(QualityTier::Ultra);
    assert_eq!(
        ultra.effect_copies,
        Some((ultra.max_live / 500).min(ultra.max_instances))
    );
    assert_eq!(
        mobile.effect_copies,
        Some((mobile.max_live / 500).min(mobile.max_instances))
    );
    let none = tier_rows(None, None);
    assert!(
        none.iter()
            .all(|r| r.scene_fits.is_none() && r.effect_copies.is_none())
    );
}

#[test]
fn pump_watches_the_play_world_and_reports_the_scene_tier() {
    let (play_scene, explosion, sparks) = scene(6, Some(QualityTier::High));
    let mut play = world_with(play_scene);
    let (edit_scene, _, _) = scene(1, None);
    let mut edit = world_with(edit_scene);

    // No debug state, or nobody watching: the pump does nothing.
    pump(&mut edit, Some(&mut play));
    assert!(!edit.contains_resource::<VfxDebug>());
    edit.insert_resource(VfxDebug::default());
    pump(&mut edit, Some(&mut play));
    assert!(edit.resource::<VfxDebug>().snapshot().is_none());

    edit.resource_mut::<VfxDebug>().open = true;
    pump(&mut edit, Some(&mut play));
    let debug = edit.resource::<VfxDebug>();
    let snap = debug.snapshot().expect("snapshot");
    assert_eq!(snap.source, Source::Play);
    assert_eq!(snap.stats.instances.len(), 3);
    assert_eq!(snap.states.len(), 3);
    assert_eq!(snap.tiers, [QualityTier::High]);
    assert!(snap.significance.enabled);
    assert!(
        snap.states.iter().all(Option::is_some),
        "ranked: {:?}",
        snap.states
    );
    let names: Vec<&str> = snap.systems.iter().map(|r| r.effect.as_str()).collect();
    assert!(names.contains(&explosion.as_str()) && names.contains(&sparks.as_str()));
    let row = snap
        .systems
        .iter()
        .find(|r| r.effect == explosion)
        .expect("explosion row");
    assert_eq!(row.instances, 2);
    assert_eq!(
        snap.systems.iter().map(|r| r.live).sum::<u32>(),
        snap.stats.live,
        "the rows split the scene's live particles"
    );
    assert!(snap.stats.live > 0);

    // Without a play world the edit world's scene is watched; its caps match no tier.
    pump(&mut edit, None);
    let snap = edit.resource::<VfxDebug>().snapshot().expect("snapshot");
    assert_eq!(snap.source, Source::Edit);
    assert!(snap.tiers.is_empty());
    assert_eq!(edit.resource::<VfxDebug>().frames(), 2);

    // Paused freezes the snapshot.
    edit.resource_mut::<VfxDebug>().paused = true;
    pump(&mut edit, Some(&mut play));
    assert_eq!(edit.resource::<VfxDebug>().frames(), 2);
}

#[test]
fn agent_vfx_debug_reports_instances_systems_and_tiers() {
    let (scene, explosion, _) = scene(4, Some(QualityTier::Low));
    let mut world = world_with(scene);
    crate::agent_ext::install(&mut world);
    let extension = world.resource::<regia_agent::extension::AgentExtension>();
    let (_, vfx_debug) = extension.method("editor.vfx_debug").expect("registered debug");
    let err = vfx_debug(&mut world, &json!({ "instances": -1 })).expect_err("bad count");
    assert_eq!(
        err.data.as_ref().and_then(|d| d["reason"].as_str()),
        Some("vfx_debug_bad_value")
    );
    let err = vfx_debug(&mut world, &json!({ "filter": 3 })).expect_err("bad filter");
    assert_eq!(
        err.data.as_ref().and_then(|d| d["reason"].as_str()),
        Some("vfx_debug_bad_value")
    );
    let out = vfx_debug(&mut world, &json!({})).expect("debug");
    assert_eq!(out["source"], "edit");
    // Low and VeryLow share caps, so the scene's caps match both.
    assert_eq!(out["scene"]["tiers"], json!(["VeryLow", "Low"]));
    assert_eq!(out["instances_total"], 3);
    assert_eq!(
        out["tiers"].as_array().map(Vec::len),
        Some(QualityTier::EVERY.len())
    );
    assert_eq!(out["tiers"][0]["tier"], "MobileLow");
    assert!(out["tiers"][0]["scene_fits"].is_boolean());
    assert_eq!(out["effect"], Value::Null, "no effect open");
    let share: f64 = out["systems"]
        .as_array()
        .expect("systems")
        .iter()
        .filter_map(|r| r["share"].as_f64())
        .sum();
    assert!((share - 1.0).abs() < 1e-6, "shares sum to one: {share}");

    let out = vfx_debug(&mut world, &json!({ "filter": explosion, "instances": 1 })).expect("filtered");
    assert_eq!(out["instances_total"], 2);
    assert_eq!(out["instances"].as_array().map(Vec::len), Some(1));
    assert_eq!(out["instances"][0]["effect"], explosion.as_str());

    // No scene: a well-formed answer with the tier table alone.
    let out = vfx_debug(&mut World::new(), &json!({})).expect("empty");
    assert_eq!(out["source"], "none");
    assert_eq!(out["scene"], Value::Null);
    assert_eq!(out["tiers"][7]["tier"], "Ultra");
}

#[test]
fn debug_tab_draws_with_and_without_a_scene() {
    let mut empty = World::new();
    empty.insert_resource(VfxDebug {
        open: true,
        ..VfxDebug::default()
    });
    let shapes =
        crate::data_panels::test_ui::draw_frames(&mut empty, 2, super::super::panel::vfx_editor_panel_no_gpu);
    assert!(!shapes.is_empty());

    let (scene, _, _) = scene(4, Some(QualityTier::Medium));
    let mut world = world_with(scene);
    world.insert_resource(VfxDebug {
        open: true,
        ..VfxDebug::default()
    });
    let shapes =
        crate::data_panels::test_ui::draw_frames(&mut world, 2, super::super::panel::vfx_editor_panel_no_gpu);
    assert!(!shapes.is_empty());
    assert!(
        world.resource::<VfxDebug>().snapshot().is_some(),
        "the tab snapshots the edit world outside play"
    );
}
