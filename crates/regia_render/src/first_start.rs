// SPDX-License-Identifier: MPL-2.0
//! The first scene waits for the boot warm on a cold pipeline cache (ADR-10120, KI-RB-004).
//!
//! The boot tier's warm frame ([`crate::pipeline_warm::boot_warm_frame`]) builds the pipelines the
//! first game frame needs on a warm worker, and the runtime renderer adopts them
//! ([`crate::FrameRenderer::adopt_warm_pipelines`]) whole only while it has built none of its own
//! (a renderer with its own sets takes only the keyed sets it lacks, not the variant caches). A game
//! without a boot splash drew its first scene at once, so on the first start after install the
//! frame thread compiled the whole set itself while the worker compiled the same set beside it,
//! and the warm's pipelines were then dropped. With the hold on, the window holds the scene
//! (presenting the clear colour and the UI overlay, as during a game-frame warm) until the boot
//! tier is ready, then adopts, so the first scene frame compiles nothing the boot warm covered. A
//! started hold ends after [`MAX_HOLD`] whatever the warm's state.
//!
//! Off by default: `REGIA_BOOT_WARM_HOLD=1` turns it on (measurements; see
//! [`hold_policy`] for why it is not the default yet).

use std::time::{Duration, Instant};

/// The environment variable that overrides the hold policy (`0` off, `1` on).
pub const BOOT_WARM_HOLD_ENV: &str = "REGIA_BOOT_WARM_HOLD";

/// The longest a first scene is held for the boot warm.
pub const MAX_HOLD: Duration = Duration::from_secs(8);

/// Whether the first scene is held: only when the environment says `1`. Off by default
/// (ADR-10120): on the TEST Pixel 9 Pro the hold moved the first game frame of a fresh install from
/// 5.6-5.8 s to 8.1-8.5 s, because the boot tier finishes its whole job list on one worker before
/// the scene may draw. `android` and `cold_cache` are kept for the measured default the next
/// change proposes (Android with a cold cache, once the boot warm is split across workers).
#[must_use]
pub fn hold_policy(env: Option<&str>, android: bool, cold_cache: bool) -> bool {
    let _ = (android, cold_cache);
    matches!(env.map(str::trim), Some("1"))
}

/// Whether the installed pipeline cache started without a usable file (or no cache is installed).
fn cache_is_cold() -> bool {
    crate::pipeline_cache::installed().is_none_or(|cache| {
        matches!(
            cache.load(),
            crate::pipeline_cache::CacheLoad::Missing | crate::pipeline_cache::CacheLoad::Discarded(_)
        )
    })
}

/// The window path's first-scene hold state (a `Local` of `render_windows`).
#[derive(Debug, Default)]
pub(crate) struct FirstSceneHold {
    /// A scene frame was drawn: never hold again.
    drawn: bool,
    /// The policy, read on the first renderable frame.
    policy: Option<bool>,
    /// When the hold started.
    since: Option<Instant>,
}

impl FirstSceneHold {
    /// Whether this tick's renderable scene is held for the boot tier of `queue`.
    pub(crate) fn holds(&mut self, queue: Option<&crate::PipelineWarmQueue>, renderable: bool) -> bool {
        if self.drawn || !renderable {
            return false;
        }
        let Some(queue) = queue.filter(|q| q.is_started() && q.engine_jobs()) else {
            return false;
        };
        let policy = *self.policy.get_or_insert_with(|| {
            let env = regia_core::brand::env_var(BOOT_WARM_HOLD_ENV).ok();
            hold_policy(env.as_deref(), cfg!(target_os = "android"), cache_is_cold())
        });
        if !policy {
            return false;
        }
        let since = *self.since.get_or_insert_with(|| {
            tracing::info!(target: "regia_render", "first scene held for the boot warm (cold pipeline cache)");
            Instant::now()
        });
        let ready = queue.is_tier_ready(crate::WarmTier::Boot);
        let held = !ready && since.elapsed() < MAX_HOLD;
        if !held {
            tracing::info!(
                target: "regia_render",
                "first scene hold ended after {:.0} ms (boot tier ready: {ready})",
                since.elapsed().as_secs_f64() * 1e3
            );
            crate::boot::mark_named("first_scene_hold_end");
        }
        held
    }

    /// Records that a scene frame was drawn.
    pub(crate) fn note_drawn(&mut self) {
        self.drawn = true;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // ADR-10120 decision (2): the hold is opt-in; the cold-cache Android default it was written
    // for made the first game frame later on the TEST Pixel 9 Pro.
    #[test]
    fn the_hold_is_on_only_when_the_environment_says() {
        assert!(
            !hold_policy(None, true, true),
            "opt-in, also on Android with a cold cache"
        );
        assert!(!hold_policy(None, true, false));
        assert!(!hold_policy(None, false, true));
        assert!(!hold_policy(Some("0"), true, true));
        assert!(hold_policy(Some("1"), false, false));
        assert!(hold_policy(Some(" 1 "), true, true));
        assert!(
            !hold_policy(Some("auto"), true, true),
            "anything else is the default (off)"
        );
    }

    #[test]
    fn no_hold_without_a_queue_or_once_a_scene_was_drawn() {
        let mut hold = FirstSceneHold::default();
        assert!(!hold.holds(None, true), "no queue");
        let queue = crate::PipelineWarmQueue::new(1);
        assert!(!hold.holds(Some(&queue), true), "a queue that has not started");
        hold.note_drawn();
        assert!(!hold.holds(Some(&queue), true));
    }
}
