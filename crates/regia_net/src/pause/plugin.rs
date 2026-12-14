// SPDX-License-Identifier: MPL-2.0
//! [`NetPausePlugin`]: the multiplayer pause of a server-run world in an `App` (spec 124 § 7.3,
//! ADR-11572 item 7, ADR-11890 item 7).
//!
//! While the world runs, the pause steps once per fixed tick, at the start of `FixedUpdate` (after
//! `NetSet::Receive` in `PreUpdate`, before `NetSet::Apply`). On the step that freezes, the rest of
//! that fixed step's net sets and `NetSet::Gameplay` are skipped and `Time::paused` is set, so no
//! further fixed step runs. While frozen, an `Update` system runs the paused pump on
//! `RealTime`, accumulated at the tick rate, at most [`MAX_CONTROL_STEPS_PER_FRAME`] control
//! steps a frame. The control step that resumes clears the `Time::paused` this plugin set; the
//! first fixed step after it does not step the pause again (that control tick already ran).

use std::time::Duration;

use regia_app::{App, FixedTime, FixedUpdate, Plugin, PostUpdate, RealTime, Time, Update};
use regia_ecs::prelude::*;

use super::MAX_CONTROL_STEPS_PER_FRAME;
use super::{NetPause, net_pause_after_tick, net_pause_before_tick, net_pause_paused_pump};
use crate::plugin::NetSet;

/// Where [`NetPausePlugin`]'s systems run, for ordering game systems against them.
#[derive(SystemSet, Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum NetPauseSet {
    /// `FixedUpdate`, before `NetSet::Apply`: the pause's control step while the world runs.
    Step,
    /// `Update`: the paused pump while frozen.
    Pump,
}

/// [`NetPausePlugin`]'s clock and the freeze it owns.
#[derive(Resource, Debug, Default, Clone)]
pub struct NetPauseClock {
    /// The world froze on this frame's fixed step: the rest of the frame's fixed steps run no net
    /// set and no `NetSet::Gameplay`.
    frozen_now: bool,
    /// This plugin set `Time::paused` (it clears only its own freeze).
    owns_time_pause: bool,
    /// The pump's control step resumed the world: the next fixed step does not step the pause.
    resumed_by_pump: bool,
    /// Real time banked toward the next control step while frozen.
    bank: Duration,
    /// Control steps the pump ran.
    pump_steps: u64,
}

impl NetPauseClock {
    /// Control steps the `Update` pump ran (frozen frames).
    pub fn pump_steps(&self) -> u64 {
        self.pump_steps
    }

    /// Whether this plugin holds `Time::paused`.
    pub fn owns_time_pause(&self) -> bool {
        self.owns_time_pause
    }
}

/// The multiplayer pause in an `App` (spec 124 § 7.3). Add it after `NetPlugin`; insert
/// [`NetPause::server`] or [`NetPause::client`] to turn the pause on (without the resource the
/// plugin does nothing). `GamePausePlugin` (with `regia_framework`'s `net` feature) turns the pause
/// key into presses and shows the pause screen from [`NetPause::view`].
#[derive(Debug, Clone, Copy, Default)]
pub struct NetPausePlugin;

impl Plugin for NetPausePlugin {
    fn build(&self, app: &mut App) {
        app.init_resource::<NetPauseClock>();
        app.configure_sets(FixedUpdate, NetPauseSet::Step.before(NetSet::Apply));
        for set in [
            NetSet::Apply,
            NetSet::Gameplay,
            NetSet::Predict,
            NetSet::Assign,
            NetSet::Gather,
            NetSet::LagCompRecord,
            NetSet::Send,
        ] {
            app.configure_sets(FixedUpdate, set.run_if(net_pause_running));
        }
        app.add_systems(FixedUpdate, net_pause_fixed_step.in_set(NetPauseSet::Step));
        app.add_systems(
            FixedUpdate,
            net_pause_after_tick_system
                .after(NetSet::Send)
                .run_if(net_pause_running),
        );
        app.add_systems(Update, net_pause_pump_system.in_set(NetPauseSet::Pump));
        app.add_systems(PostUpdate, net_pause_interp_hold.before(NetSet::Interpolate));
    }
}

/// `PostUpdate`, before `NetSet::Interpolate` (client): while frozen the proxy clock holds at the
/// agreed tick (`InterpClock::set_hold_at`, spec 124 § 7.4 item 3); after the resume it rebases on
/// the first state past it (`InterpClock::rebase_after_hold`, § 7.5 item 2).
fn net_pause_interp_hold(world: &mut World) {
    let (hold, rebase) = {
        let Some(mut pause) = world.get_resource_mut::<NetPause>() else {
            return;
        };
        if pause.authority().is_some() {
            return;
        }
        let hold = if pause.is_frozen() {
            pause
                .mirror()
                .state()
                .and_then(super::PauseStateRecord::at_world_tick)
        } else {
            None
        };
        (hold, pause.take_interp_restart())
    };
    if let Some(mut ni) = world.get_resource_mut::<crate::interp::NetInterpolation>() {
        ni.clock.set_hold_at(hold);
        if rebase {
            ni.clock.rebase_after_hold();
        }
    }
}

/// Run condition: the net sets of this fixed step run (no freeze began on this frame's steps).
pub fn net_pause_running(clock: Option<Res<NetPauseClock>>) -> bool {
    clock.is_none_or(|c| !c.frozen_now)
}

fn tick_len(world: &World) -> Duration {
    world
        .get_resource::<FixedTime>()
        .map_or(Duration::from_micros(16_667), FixedTime::step)
        .max(Duration::from_micros(1))
}

/// `FixedUpdate`, [`NetPauseSet::Step`]: one control step per world tick while running.
fn net_pause_fixed_step(world: &mut World) {
    if !world.contains_resource::<NetPause>() {
        return;
    }
    {
        let mut clock = world.resource_mut::<NetPauseClock>();
        if clock.frozen_now {
            return;
        }
        if std::mem::take(&mut clock.resumed_by_pump) {
            return;
        }
    }
    if net_pause_before_tick(world) {
        // This step is the agreed tick's successor: it does not run. The pump keeps the session.
        net_pause_paused_pump(world);
        let set_time = world.get_resource::<Time>().is_some_and(|t| !t.paused);
        if let Some(mut time) = world.get_resource_mut::<Time>() {
            time.paused = true;
        }
        let mut clock = world.resource_mut::<NetPauseClock>();
        clock.frozen_now = true;
        clock.owns_time_pause = set_time;
        clock.bank = Duration::ZERO;
    }
}

fn net_pause_after_tick_system(world: &mut World) {
    net_pause_after_tick(world);
}

/// `Update`, [`NetPauseSet::Pump`]: while frozen, the paused pump on real time (at most
/// [`MAX_CONTROL_STEPS_PER_FRAME`] control steps a frame); the step that resumes lifts the freeze.
fn net_pause_pump_system(world: &mut World) {
    if !world.contains_resource::<NetPause>() {
        return;
    }
    let frozen_now = world.resource::<NetPauseClock>().frozen_now;
    if !frozen_now {
        return;
    }
    let _span = tracing::trace_span!("net_pause_pump").entered();
    let step = tick_len(world);
    let real = world.get_resource::<RealTime>().map_or(step, RealTime::delta);
    let steps = {
        let mut clock = world.resource_mut::<NetPauseClock>();
        clock.bank = clock.bank.saturating_add(real);
        let mut n = 0;
        while clock.bank >= step && n < MAX_CONTROL_STEPS_PER_FRAME {
            clock.bank -= step;
            n += 1;
        }
        // A long frame does not bank a burst of control steps for later frames.
        if n == MAX_CONTROL_STEPS_PER_FRAME {
            clock.bank = clock.bank.min(step);
        }
        n
    };
    for _ in 0..steps {
        world.resource_mut::<NetPauseClock>().pump_steps += 1;
        if net_pause_before_tick(world) {
            net_pause_paused_pump(world);
            continue;
        }
        // Resumed: the next fixed step is the first world tick after the pause.
        let owned = {
            let mut clock = world.resource_mut::<NetPauseClock>();
            clock.frozen_now = false;
            clock.resumed_by_pump = true;
            clock.bank = Duration::ZERO;
            std::mem::take(&mut clock.owns_time_pause)
        };
        if owned && let Some(mut time) = world.get_resource_mut::<Time>() {
            time.paused = false;
        }
        break;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{NetMode, PeerId};
    use crate::pause::PauseAuthority;
    use crate::plugin::NetPlugin;
    use crate::runtime::{NetNode, server_add_peer};
    use regia_rules::pause::{PauseCtl, PausePolicy, PauseRight};

    fn server_app() -> App {
        let mut app = App::new();
        regia_app::enable_fixed_step(&mut app, 60.0);
        app.add_plugins(NetPlugin {
            mode: NetMode::DedicatedServer,
        });
        app.add_plugins(NetPausePlugin);
        let policy = PausePolicy {
            rights: vec![PauseRight::AnyPlayer],
            ..PausePolicy::network_default()
        };
        app.insert_resource(NetPause::server(policy.resolve(60), policy.hash(), "plugin"));
        server_add_peer(app.world_mut(), PeerId(1));
        app
    }

    fn update_until(app: &mut App, max: usize, done: impl Fn(&World) -> bool) -> bool {
        for _ in 0..max {
            if done(app.world()) {
                return true;
            }
            app.update();
        }
        done(app.world())
    }

    /// ADR-11890 item 7: in an `App` the freeze stops the fixed loop (`Time::paused`, no world
    /// tick), the pump runs one control step per frame of real time, and the resume lifts the
    /// freeze it set; the fixed loop then runs one world tick per frame again.
    #[test]
    fn net_pause_plugin_freezes_the_fixed_loop_and_pumps_on_real_time() {
        let mut app = server_app();
        // Past the policy's minimum running time (`min_running_s` 5 s = 300 ticks at 60 Hz).
        for _ in 0..400 {
            app.update();
        }
        let ran = app.world().resource::<NetNode>().tick.0;
        assert!(ran >= 399, "one world tick per frame while running: {ran}");
        app.world_mut()
            .resource_mut::<NetPause>()
            .press(PauseCtl::Pause { name: "op".into() });
        assert!(
            update_until(&mut app, 10, |w| w.resource::<NetPause>().is_frozen()),
            "the operator's press freezes the world"
        );
        let tick = app.world().resource::<NetNode>().tick;
        let pumped = app.world().resource::<NetPauseClock>().pump_steps();
        let ctl = app
            .world()
            .resource::<NetPause>()
            .authority()
            .map(PauseAuthority::ctl_tick);
        for _ in 0..50 {
            app.update();
        }
        let w = app.world();
        assert_eq!(w.resource::<NetNode>().tick, tick, "no world tick while frozen");
        assert!(w.resource::<Time>().paused, "the fixed loop is stopped");
        assert!(w.resource::<NetPauseClock>().owns_time_pause());
        assert_eq!(
            w.resource::<NetPauseClock>().pump_steps() - pumped,
            50,
            "one control step per frame of real time"
        );
        assert_eq!(
            w.resource::<NetPause>().authority().map(PauseAuthority::ctl_tick),
            ctl.map(|c| c + 50),
            "the control clock keeps counting while frozen"
        );
        app.world_mut().resource_mut::<NetPause>().press(PauseCtl::Resume);
        assert!(
            update_until(&mut app, 1_000, |w| !w.resource::<NetPause>().is_frozen()),
            "the countdown ends the pause"
        );
        let w = app.world();
        assert!(!w.resource::<Time>().paused, "the plugin lifts its own freeze");
        assert!(!w.resource::<NetPauseClock>().owns_time_pause());
        let resumed = w.resource::<NetNode>().tick;
        for _ in 0..5 {
            app.update();
        }
        assert_eq!(
            app.world().resource::<NetNode>().tick.0,
            resumed.0 + 5,
            "one world tick per frame after the resume"
        );
    }

    /// A game that paused `Time` itself keeps its pause: the plugin clears only the freeze it set.
    #[test]
    fn net_pause_plugin_leaves_a_game_time_pause_alone() {
        let mut app = server_app();
        for _ in 0..400 {
            app.update();
        }
        app.world_mut()
            .resource_mut::<NetPause>()
            .press(PauseCtl::Pause { name: "op".into() });
        assert!(update_until(&mut app, 10, |w| w
            .resource::<NetPause>()
            .is_frozen()));
        // The game pauses `Time` as well (it now holds it too); the plugin owns its freeze only if
        // it set it.
        assert!(app.world().resource::<NetPauseClock>().owns_time_pause());
        app.world_mut().resource_mut::<NetPauseClock>().owns_time_pause = false;
        app.world_mut().resource_mut::<NetPause>().press(PauseCtl::Resume);
        assert!(update_until(&mut app, 1_000, |w| !w
            .resource::<NetPause>()
            .is_frozen()));
        assert!(
            app.world().resource::<Time>().paused,
            "a pause the plugin did not set stays"
        );
    }
}
