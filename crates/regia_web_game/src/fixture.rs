// SPDX-License-Identifier: MPL-2.0
//! The shared native/browser game fixture (spec 141 § 12, plan W01 core proof, ADR-11334).
//!
//! [`WebFixturePlugin`] is an ordinary game [`Plugin`]: the browser host and the native harness
//! ([`native_app`]) add the same plugin, so a counter that differs between them is a host bug, not a
//! fixture difference. It exercises the real ECS/app graph only:
//!
//! - `Startup` spawns one body entity and counts the run;
//! - `FixedUpdate` integrates the body under gravity with a bouncing floor (semi-implicit Euler at the
//!   fixed step) and counts ticks and bounces: the fixture's *physics counter*;
//! - `Update` advances a looping clip clock by the presentation delta and counts samples and loops:
//!   the fixture's *animation counter*;
//! - an optional frame limit requests [`AppExit`] so a host's exit path is covered.
//!
//! These are fixture systems, not `regia_physics` or `regia_animation`: those crates and the renderer
//! join the browser graph when the P2 lanes port them (plan W01 closes on that integrated graph).

use std::time::Duration;

use regia_app::prelude::*;

/// The fixture's gravity, metres per second squared (downwards).
pub const GRAVITY: f32 = -9.81;
/// The clip length of the fixture's animation clock.
pub const CLIP_LENGTH: Duration = Duration::from_millis(500);

/// Counters every host reads to prove the game ran.
#[derive(Resource, Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FixtureCounters {
    /// `Startup` runs (exactly one per app).
    pub startups: u32,
    /// `Update` runs (one per frame).
    pub frames: u64,
    /// `FixedUpdate` runs (fixed ticks).
    pub fixed_ticks: u64,
    /// Floor bounces of the body.
    pub bounces: u64,
    /// Animation clock samples (one per frame with a non-zero delta).
    pub animation_samples: u64,
    /// Completed clip loops.
    pub animation_loops: u64,
    /// Values installed by host tasks (the host's task seam writes here).
    pub installed_tasks: u64,
}

/// The fixture body's state.
#[derive(Component, Clone, Copy, Debug, PartialEq)]
pub struct FixtureBody {
    /// Height above the floor, metres.
    pub height: f32,
    /// Vertical velocity, metres per second.
    pub velocity: f32,
}

/// The fixture's clip clock (presentation time, not fixed ticks).
#[derive(Resource, Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FixtureClip {
    /// Position within the clip.
    pub position: Duration,
}

/// Requests exit after this many frames (absent: run until the host stops).
#[derive(Resource, Clone, Copy, Debug, PartialEq, Eq)]
pub struct FixtureFrameLimit(pub u64);

/// The fixture game plugin (see the module docs).
#[derive(Clone, Copy, Debug, Default)]
pub struct WebFixturePlugin {
    /// Requests exit after this many frames, when set.
    pub exit_after_frames: Option<u64>,
}

impl Plugin for WebFixturePlugin {
    fn build(&self, app: &mut App) {
        app.init_resource::<FixtureCounters>()
            .init_resource::<FixtureClip>()
            .add_systems(Startup, spawn_body)
            .add_systems(FixedUpdate, integrate_body)
            .add_systems(Update, (advance_clip, count_frame));
        if let Some(limit) = self.exit_after_frames {
            app.insert_resource(FixtureFrameLimit(limit));
        }
    }

    fn name(&self) -> &str {
        "regia_web_game::WebFixturePlugin"
    }
}

fn spawn_body(mut commands: Commands, mut counters: ResMut<FixtureCounters>) {
    counters.startups += 1;
    commands.spawn(FixtureBody {
        height: 2.0,
        velocity: 0.0,
    });
}

fn integrate_body(
    time: Res<Time>,
    mut bodies: Query<&mut FixtureBody>,
    mut counters: ResMut<FixtureCounters>,
) {
    let step = time.delta_secs();
    counters.fixed_ticks += 1;
    for mut body in &mut bodies {
        body.velocity += GRAVITY * step;
        body.height += body.velocity * step;
        if body.height < 0.0 {
            body.height = -body.height;
            body.velocity = -body.velocity * 0.8;
            counters.bounces += 1;
        }
    }
}

fn advance_clip(time: Res<Time>, mut clip: ResMut<FixtureClip>, mut counters: ResMut<FixtureCounters>) {
    let delta = time.delta();
    if delta.is_zero() {
        return;
    }
    counters.animation_samples += 1;
    let mut position = clip.position + delta;
    while position >= CLIP_LENGTH {
        position -= CLIP_LENGTH;
        counters.animation_loops += 1;
    }
    clip.position = position;
}

fn count_frame(
    mut counters: ResMut<FixtureCounters>,
    limit: Option<Res<FixtureFrameLimit>>,
    mut exit: MessageWriter<AppExit>,
) {
    counters.frames += 1;
    if limit.is_some_and(|limit| counters.frames >= limit.0) {
        exit.write(AppExit::Success);
    }
}

/// A snapshot of the fixture state, compared between hosts.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct FixtureSnapshot {
    /// The counters.
    pub counters: FixtureCounters,
    /// The body, if spawned.
    pub body: Option<FixtureBody>,
    /// The clip clock.
    pub clip: FixtureClip,
}

/// Reads the fixture state out of a world (`None` when the fixture plugin is absent).
pub fn snapshot(world: &mut World) -> Option<FixtureSnapshot> {
    let counters = *world.get_resource::<FixtureCounters>()?;
    let clip = world.get_resource::<FixtureClip>().copied().unwrap_or_default();
    let body = world.query::<&FixtureBody>().iter(world).next().copied();
    Some(FixtureSnapshot { counters, body, clip })
}

/// The native harness: the same plugin in a plain native [`App`] with the same fixed clock a
/// [`crate::WebGameHost`] built from `config` uses. Step it with [`step_native`].
pub fn native_app(plugin: WebFixturePlugin, config: &crate::HostConfig) -> App {
    let mut app = App::new();
    app.insert_resource(crate::host::fixed_time(config));
    app.add_plugins(plugin);
    app.finish_plugins();
    app
}

/// Runs one native frame of `delta`.
pub fn step_native(app: &mut App, delta: Duration) {
    app.insert_resource(TimeUpdateStrategy::ManualDuration(delta));
    app.update();
}
