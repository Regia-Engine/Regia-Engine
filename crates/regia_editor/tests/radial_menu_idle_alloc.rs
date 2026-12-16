// SPDX-License-Identifier: MPL-2.0
//! The closed radial menu's per-frame trigger check allocates nothing.
//!
//! This file is its own test binary because it installs the shared counting allocator.

use regia_ecs::prelude::World;
use regia_test_utils::alloc_counter::{self, CountingAlloc};

#[global_allocator]
static GLOBAL: CountingAlloc = CountingAlloc::new();

#[test]
fn closed_radial_menu_frame_does_not_allocate() {
    let mut world = World::new();
    world.insert_resource(regia_editor::editor_prefs::EditorPreferences::default());
    let ctx = egui::Context::default();
    for _ in 0..3 {
        let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
            regia_editor::radial_menu::frame(ui.ctx(), &mut world);
        });
        output.textures_delta.clear();
    }
    let ((), stats) = alloc_counter::measure(|| {
        for _ in 0..16 {
            regia_editor::radial_menu::frame(&ctx, &mut world);
        }
    });
    assert_eq!(
        stats.allocs, 0,
        "a closed radial menu reads its preferences without allocating: {stats:?}"
    );
}
