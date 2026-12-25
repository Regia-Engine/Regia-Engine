// SPDX-License-Identifier: MPL-2.0
//! The fixed tick (ADR-16075): mods run in id order; neighbours in that order whose manifests set
//! `parallel_tick` run at the same time against one view of the world, and their writes are applied
//! afterwards, in id order.

use std::ops::Range;
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use super::{LuaMod, LuaMods, ModWorld};
use crate::buffered::{BufferedWorld, TickWrites, settle_value};
use crate::value::ScriptValue;

/// Where the last [`LuaMods::call_tick`] spent its time, event handlers left out. Wall-clock readings:
/// they differ from run to run and must not steer the game.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub struct TickTimes {
    /// Milliseconds from the first `on_tick` to the last applied write.
    pub wall_ms: f64,
    /// The mods' own `on_tick` milliseconds added up: what the tick costs on one thread.
    pub mods_ms: f64,
    /// Milliseconds spent applying the writes of the mods that ticked in parallel.
    pub apply_ms: f64,
    /// Groups of mods that ticked in parallel.
    pub parallel_groups: u32,
    /// Mods in those groups.
    pub parallel_mods: u32,
    /// Most threads one group used.
    pub workers: u32,
}

fn millis(time: Duration) -> f64 {
    time.as_secs_f64() * 1000.0
}

impl LuaMod {
    /// Whether the mod's `on_tick` may run at the same time as other mods'
    /// ([`LuaModManifest::parallel_tick`](crate::LuaModManifest::parallel_tick)).
    #[must_use]
    pub fn parallel_tick(&self) -> bool {
        self.manifest.parallel_tick
    }

    /// Milliseconds the mod's last `on_tick` took (a wall-clock reading; event handlers and, for a mod
    /// that ticks in parallel, the writes applied afterwards are not in it). 0 before the first tick.
    #[must_use]
    pub fn last_tick_ms(&self) -> f64 {
        millis(self.last_tick)
    }

    fn timed_tick(&mut self, world: &mut dyn ModWorld, dt: f64) {
        let start = Instant::now();
        // An error is recorded on the mod and disables it; the others carry on.
        let _ = self.call_global(world, "on_tick", dt);
        self.last_tick = start.elapsed();
    }

    /// Replaces the placeholders of the entities this tick spawned by the entities they became:
    /// in the handles the script kept, in the events it emitted and in the commands it queued.
    fn settle_spawns(&mut self, real: &[u64]) {
        if real.is_empty() {
            return;
        }
        if let Some(mut rt) = self.lua.app_data_mut::<super::ModRuntime>() {
            for event in &mut rt.outbox {
                settle_value(&mut event.value, real);
                if let Some(bits) = event.target.take() {
                    let mut target = ScriptValue::Entity(bits);
                    settle_value(&mut target, real);
                    event.target = match target {
                        ScriptValue::Entity(bits) if bits != crate::buffered::NO_ENTITY => Some(bits),
                        _ => None,
                    };
                }
            }
            for command in &mut rt.authority.pending {
                settle_value(&mut command.value, real);
            }
        }
        // The host's bookkeeping is not the script's allocation: a mod at its memory cap must not
        // keep placeholder handles.
        let cap = self.lua.set_memory_limit(usize::MAX);
        let rebound = crate::value::rebind_pending(&self.lua, real);
        if let Ok(cap) = cap
            && let Err(e) = self.lua.set_memory_limit(cap)
        {
            tracing::warn!(target: "regia_script_lua", id = %self.manifest.id, "restoring the memory cap: {e}");
        }
        if let Err(e) = rebound {
            let error = crate::ModError::new(
                crate::LuaErrorCode::Runtime,
                format!("binding spawned entities: {e}"),
            );
            self.fail("on_tick", error);
        }
    }
}

impl LuaMods {
    /// Whether mods that ask for it tick in parallel (the default). `false` runs every mod one after
    /// the other, as if no manifest set `parallel_tick`: for a comparison, or a host that wants its one
    /// thread.
    pub fn set_parallel_ticks(&mut self, on: bool) {
        self.parallel = on;
    }

    /// Whether mods that ask for it tick in parallel.
    #[must_use]
    pub fn parallel_ticks(&self) -> bool {
        self.parallel
    }

    /// Caps the threads one group of parallel mods uses; 0 (the default) is one per thread of the
    /// compute pool. The outcome of a tick does not depend on it.
    pub fn set_tick_workers(&mut self, workers: usize) {
        self.tick_workers = workers;
    }

    /// Caps the workers one `regia.query_batch` call uses; 0 (the default) is every thread of the
    /// compute pool plus the calling one. Answers do not depend on it (ADR-16097). Reaches mods
    /// already loaded.
    pub fn set_query_workers(&mut self, workers: usize) {
        self.side
            .query_workers
            .store(workers, std::sync::atomic::Ordering::Relaxed);
    }

    /// The cap [`set_query_workers`](Self::set_query_workers) set.
    #[must_use]
    pub fn query_workers(&self) -> usize {
        self.side.query_workers.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// The cap [`set_tick_workers`](Self::set_tick_workers) set.
    #[must_use]
    pub fn tick_workers(&self) -> usize {
        self.tick_workers
    }

    /// Where the last tick spent its time.
    #[must_use]
    pub fn tick_times(&self) -> TickTimes {
        self.tick_times
    }

    /// Every active mod's `on_tick(dt)`.
    pub(super) fn tick_mods(&mut self, world: &mut dyn ModWorld, dt: f64) {
        let start = Instant::now();
        self.refresh_shared(world);
        let mut times = TickTimes::default();
        let mut next = 0;
        while next < self.mods.len() {
            if !self.mods[next].is_active() {
                next += 1;
                continue;
            }
            let end = self.group_end(next);
            if end > next && self.tick_group(next..end, world, dt, &mut times) {
                next = end;
                continue;
            }
            // A serial mod, or a world without a shared view.
            for module in &mut self.mods[next..end.max(next + 1)] {
                if module.is_active() {
                    module.timed_tick(world, dt);
                    times.mods_ms += module.last_tick_ms();
                    module.drain_outbox_into(&mut self.emitted);
                }
            }
            next = end.max(next + 1);
        }
        times.wall_ms = millis(start.elapsed());
        self.tick_times = times;
    }

    /// The end of the run of parallel mods that starts at `start` (`start` itself for a serial mod).
    /// A disabled mod does nothing, so it does not split a run.
    fn group_end(&self, start: usize) -> usize {
        if !self.parallel {
            return start;
        }
        self.mods[start..]
            .iter()
            .position(|module| module.is_active() && !module.parallel_tick())
            .map_or(self.mods.len(), |n| start + n)
    }

    /// Ticks the active mods of `range` against one view of `world`, then applies their writes in id
    /// order. `false`, with nothing run, when the world has no shared view. A group of one takes the
    /// same path, so a mod behaves the same whichever other mods are installed.
    fn tick_group(
        &mut self,
        range: Range<usize>,
        world: &mut dyn ModWorld,
        dt: f64,
        times: &mut TickTimes,
    ) -> bool {
        let group = &mut self.mods[range];
        let mut writes: Vec<Option<TickWrites>> = group.iter().map(|_| None).collect();
        {
            let Some(view) = world.view() else {
                return false;
            };
            let mut jobs: Vec<(usize, &mut LuaMod)> = group
                .iter_mut()
                .enumerate()
                .filter(|(_, module)| module.is_active())
                .collect();
            let count = jobs.len();
            // The longest first keeps one long mod from running alone at the end. The order has no
            // effect on the outcome: no mod sees another's writes before all are done.
            jobs.sort_by_key(|(_, module)| std::cmp::Reverse(module.last_tick));
            let workers = match self.tick_workers {
                0 => regia_core::tasks::ComputePool::get().thread_num(),
                n => n,
            }
            .clamp(1, count.max(1));
            let _span = tracing::info_span!("lua_mods.parallel", mods = count, workers).entered();
            let jobs = Mutex::new(jobs.into_iter());
            let pull = || {
                let mut done = Vec::new();
                loop {
                    let job = jobs.lock().unwrap_or_else(PoisonError::into_inner).next();
                    let Some((slot, module)) = job else {
                        return done;
                    };
                    let mut buffered = BufferedWorld::new(view, &module.manifest.id);
                    module.timed_tick(&mut buffered, dt);
                    done.push((slot, buffered.into_writes()));
                }
            };
            let done = if workers == 1 {
                vec![pull()]
            } else {
                regia_core::tasks::scope(|scope| {
                    for _ in 0..workers {
                        scope.spawn(async { pull() });
                    }
                })
            };
            for (slot, mod_writes) in done.into_iter().flatten() {
                writes[slot] = Some(mod_writes);
            }
            times.parallel_groups += 1;
            times.parallel_mods += u32::try_from(count).unwrap_or(u32::MAX);
            times.workers = times.workers.max(u32::try_from(workers).unwrap_or(u32::MAX));
        }
        let _span = tracing::info_span!("lua_mods.apply").entered();
        let start = Instant::now();
        for (module, mod_writes) in group.iter_mut().zip(writes) {
            let Some(mod_writes) = mod_writes else {
                continue;
            };
            let real = mod_writes.apply(world, &module.manifest.id);
            module.settle_spawns(&real);
            times.mods_ms += module.last_tick_ms();
            module.drain_outbox_into(&mut self.emitted);
        }
        times.apply_ms += millis(start.elapsed());
        true
    }
}
