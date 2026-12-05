// SPDX-License-Identifier: MPL-2.0
//! Stage teardown releases CPU shader-composition scratch while retaining the GPU device cache.

#![cfg(feature = "client")]

use regia::app::prelude::*;
use regia::app::stage::take_carried;
use regia::render::{RenderPlugin, compose_source, composer_cache_stats};

#[test]
fn stage_teardown_releases_the_departing_stages_shader_composers() {
    let mut app = App::new();
    app.add_plugins(MinimalPlugins)
        .add_plugins(RenderPlugin { headless: true });
    compose_source(
        "@compute @workgroup_size(1) fn main() {}",
        "stage_composer_cache.wgsl",
        Default::default(),
    )
    .expect("the stage's shader composes");
    assert!(
        composer_cache_stats().pooled > 0,
        "the old stage has a cached composer"
    );

    let _carried = take_carried(app.world_mut());
    assert_eq!(
        composer_cache_stats().pooled,
        0,
        "CPU composer scratch belongs to the departing stage, not to the carried GPU cache"
    );
}
