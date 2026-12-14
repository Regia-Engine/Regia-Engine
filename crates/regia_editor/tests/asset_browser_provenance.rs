// SPDX-License-Identifier: MPL-2.0
//! The Content Browser shows provenance and review state (ADR-2428): drawn headless in one egui frame,
//! the list rows carry each asset's maker and review badge, and a `config/provenance.ron` policy adds
//! its error count. No GPU and no clock.

use std::path::Path;

use regia_asset::{AssetId, MetaSidecar, Provenance, ProvenanceTool, ReviewerState, meta_path_for};
use regia_ecs::prelude::*;
use regia_editor::content::{ContentBrowserState, content_browser_panel};
use regia_editor::content_provenance::ProvenanceBadges;

/// Text drawn in one egui frame.
fn frame_text(ctx: &egui::Context, mut draw: impl FnMut(&mut egui::Ui)) -> String {
    fn walk(shape: &egui::Shape, out: &mut String) {
        match shape {
            egui::Shape::Text(text) => {
                out.push_str(text.galley.text());
                out.push('\n');
            }
            egui::Shape::Vec(shapes) => shapes.iter().for_each(|s| walk(s, out)),
            _ => {}
        }
    }
    let raw = egui::RawInput {
        screen_rect: Some(egui::Rect::from_min_size(
            egui::Pos2::ZERO,
            egui::vec2(1200.0, 900.0),
        )),
        ..Default::default()
    };
    let mut output = ctx.run_ui(raw, |ui| {
        egui::CentralPanel::default().show(ui, |ui| draw(ui));
    });
    output.textures_delta.clear();
    let mut out = String::new();
    for clipped in &output.shapes {
        walk(&clipped.shape, &mut out);
    }
    out
}

fn browser_world(root: &Path) -> (World, ContentBrowserState) {
    let mut app = regia_app::App::new();
    app.add_plugins(regia_scene::ScenePlugin);
    let mut world = std::mem::take(app.world_mut());
    let open = regia_editor::level_io::new_level(&mut world);
    world.insert_resource(open);
    world.insert_resource(regia_editor::agent_ext::EditorProject {
        root: Some(root.to_path_buf()),
    });
    let state = ContentBrowserState {
        project_root: Some(root.to_path_buf()),
        ..Default::default()
    };
    (world, state)
}

fn draw_once(world: &mut World, state: &mut ContentBrowserState, ctx: &egui::Context) -> String {
    let mut open = world
        .remove_resource::<regia_editor::level_io::OpenLevel>()
        .expect("open level");
    let text = frame_text(ctx, |ui| content_browser_panel(ui, world, state, &mut open));
    world.insert_resource(open);
    text
}

/// Draws until the badge worker has delivered every row on screen (the panel reads `.meta` files
/// off the UI thread, so the first frame of a generation shows no badges).
fn draw(world: &mut World, state: &mut ContentBrowserState, ctx: &egui::Context) -> String {
    let mut text = draw_once(world, state, ctx);
    for _ in 0..8 {
        let mut badges = world.resource_mut::<ProvenanceBadges>();
        if !badges.pending() {
            break;
        }
        badges.finish();
        text = draw_once(world, state, ctx);
    }
    text
}

fn asset(root: &Path, rel: &str, provenance: Option<Provenance>) {
    let path = root.join(rel);
    std::fs::create_dir_all(path.parent().expect("parent")).expect("dirs");
    regia_test_utils::write_atomic(&path, b"(format_version: 1)").expect("source");
    let mut meta = MetaSidecar::new("material_ron", AssetId::new_random());
    meta.provenance = provenance;
    regia_test_utils::write_atomic(
        &meta_path_for(&path),
        meta.to_ron_string().expect("ron").as_bytes(),
    )
    .expect("meta");
}

fn line_with<'a>(text: &'a str, needle: &str) -> &'a str {
    text.lines()
        .find(|l| l.contains(needle))
        .unwrap_or_else(|| panic!("no line with {needle} in:\n{text}"))
}

#[test]
fn rows_show_maker_review_state_and_policy_errors() {
    let root = regia_test_utils::unique_temp_dir("asset_browser_provenance");
    asset(
        &root,
        "assets/agent.material.ron",
        Some(Provenance {
            tool: ProvenanceTool::Agent,
            client: Some("claude".into()),
            ..Provenance::default()
        }),
    );
    asset(
        &root,
        "assets/reviewed.material.ron",
        Some(Provenance {
            tool: ProvenanceTool::Agent,
            reviewer: ReviewerState::Owner,
            origin: Some("dcc:blender".into()),
            ..Provenance::default()
        }),
    );
    asset(&root, "assets/plain.material.ron", None);
    let (mut world, mut state) = browser_world(&root);
    let ctx = egui::Context::default();
    let text = draw(&mut world, &mut state, &ctx);
    assert!(
        line_with(&text, "agent.material.ron").contains("agent \u{b7} review pending"),
        "{text}"
    );
    assert!(
        line_with(&text, "reviewed.material.ron").contains("agent \u{b7} \u{2713} owner"),
        "{text}"
    );
    assert!(
        line_with(&text, "plain.material.ron").ends_with("plain.material.ron"),
        "no provenance, no policy: no badge\n{text}"
    );
    assert!(
        !text.contains("\u{26a0} policy"),
        "no policy file: no policy badge\n{text}"
    );

    // A policy: every asset needs an origin, and agent work a review.
    std::fs::create_dir_all(root.join("config")).expect("config");
    regia_test_utils::write_atomic(
        &root.join("config/provenance.ron"),
        b"(kinds: { \"*\": (required: [\"origin\"]) }, review: (required_for: [agent]))",
    )
    .expect("policy");
    regia_editor::content_index::invalidate(&mut world);
    let text = draw(&mut world, &mut state, &ctx);
    assert!(
        line_with(&text, "agent.material.ron").contains("\u{26a0} policy 2"),
        "{text}"
    );
    assert!(
        line_with(&text, "plain.material.ron").contains("\u{26a0} policy 1"),
        "{text}"
    );
    assert!(
        !line_with(&text, "reviewed.material.ron").contains("policy"),
        "{text}"
    );
    let badges = world
        .get_resource::<regia_editor::content_provenance::ProvenanceBadges>()
        .expect("badges resource");
    assert!(badges.has_policy());

    // An invalid policy shows its error above the list instead of badges that cannot be trusted.
    regia_test_utils::write_atomic(&root.join("config/provenance.ron"), b"(kinds: 1)").expect("bad policy");
    regia_editor::content_index::invalidate(&mut world);
    let text = draw(&mut world, &mut state, &ctx);
    assert!(text.contains("config/provenance.ron is invalid"), "{text}");
    let _ = std::fs::remove_dir_all(&root);
}

/// AST-25: the panel reads no `.meta` on the UI thread for a badge. The first frame of a
/// generation queues the rows on screen for a worker and draws them without badges; once the
/// worker delivers, the badges show and every read was the worker's.
#[test]
fn provenance_badges_read_meta_off_the_ui_thread() {
    let root = regia_test_utils::unique_temp_dir("asset_browser_provenance_worker");
    for name in ["a", "b", "c"] {
        asset(
            &root,
            &format!("assets/{name}.material.ron"),
            Some(Provenance {
                tool: ProvenanceTool::Agent,
                ..Provenance::default()
            }),
        );
    }
    let (mut world, mut state) = browser_world(&root);
    let ctx = egui::Context::default();
    let first = draw_once(&mut world, &mut state, &ctx);
    {
        let badges = world.resource::<ProvenanceBadges>();
        assert_eq!(badges.reads, 0, "the first frame read no .meta for a badge");
        assert!(badges.pending(), "a worker reads the rows on screen");
    }
    assert!(
        !first.contains("review pending"),
        "no badge before the worker delivers\n{first}"
    );
    let text = draw(&mut world, &mut state, &ctx);
    for name in ["a", "b", "c"] {
        assert!(
            line_with(&text, &format!("{name}.material.ron")).contains("agent \u{b7} review pending"),
            "{text}"
        );
    }
    let badges = world.resource::<ProvenanceBadges>();
    assert_eq!(badges.ui_reads, 0, "no .meta read on the UI thread");
    assert_eq!(badges.worker_reads, 3, "the worker read each row once");
    assert!(!badges.pending());
    // Later frames of the same generation reuse the badges: no new reads anywhere.
    draw_once(&mut world, &mut state, &ctx);
    let badges = world.resource::<ProvenanceBadges>();
    assert_eq!((badges.reads, badges.ui_reads), (3, 0));
    let _ = std::fs::remove_dir_all(&root);
}
