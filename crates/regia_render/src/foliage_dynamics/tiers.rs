// SPDX-License-Identifier: MPL-2.0
//! Tiers, slot budgets and the frame's foliage counters (spec 141 § 2, § 15.1): the
//! [`FoliageDynamics`] component, the priority promotion and demotion ([`assign_tiers`]) and the
//! [`FoliageDynamicsState`] resource `foliage.dynamics` reads.
//!
//! Promotion is by priority: contact first, then the plant's priority bias, then screen size,
//! then distance (nearest first), ties by the plant key. A plant stays T0 beyond the T1 distance,
//! when it asks for T0 only, or when the tier's T1 slots or bone budget are spent; the last case
//! is counted as `overflow_t1`. The T1 set is returned sorted by species, the dispatch order of the
//! modal pass (spec 141 § 15.3).

use std::collections::BTreeSet;

use regia_ecs::prelude::*;

use super::config::{FoliageConfig, FoliageTierBudget, default_tier};

/// Plays a plant with the foliage dynamics model of its cooked `.plantdyn.bin` (spec 141 § 2): a
/// T0 plant everywhere, promoted to T1 by priority under the tier's slot budget. Without the
/// component a mesh renders as before (a `FoliageSway` material still sways).
#[derive(Component, Reflect, Clone, Debug, Default, PartialEq)]
#[reflect(Component, Default)]
pub struct FoliageDynamics {
    /// Project-relative path of the cooked `.plantdyn.bin`.
    pub plant: String,
    /// Added to the ranking before screen size (gameplay-relevant plants rank first); 0 by
    /// default.
    #[reflect(default)]
    pub priority: f32,
    /// Keep the plant T0 (never promoted).
    #[reflect(default)]
    pub t0_only: bool,
}

/// A plant offered to the tier assignment.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TierCandidate {
    /// A stable key (the entity bits, or [`super::t0::plant_key`]).
    pub key: u64,
    /// Species index.
    pub species: u32,
    /// Bones the plant's bone pass rebuilds.
    pub bones: u32,
    /// A pusher touches the plant.
    pub contact: bool,
    /// Priority bias ([`FoliageDynamics::priority`]).
    pub priority: f32,
    /// Projected size on screen (any monotone measure, larger first).
    pub screen_size: f32,
    /// Distance to the camera, metres.
    pub distance_m: f32,
    /// [`FoliageDynamics::t0_only`].
    pub t0_only: bool,
}

/// The frame's tier assignment.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct TierAssignment {
    /// Candidate indices in T1, sorted by species then key.
    pub t1: Vec<usize>,
    /// Candidate indices in T0.
    pub t0: Vec<usize>,
    /// Plants that wanted T1 but found no slot or bone budget.
    pub overflow_t1: u32,
    /// Candidates newly in T1 (they start from their T0 closed form, spec 141 § 8.4).
    pub promoted: Vec<usize>,
    /// Candidates that were T1 and are now T0 (their state is handed to T0 as an event).
    pub demoted: Vec<usize>,
}

/// Assigns tiers (spec 141 § 2): `previous_t1` holds the keys that were T1 last frame.
pub fn assign_tiers(
    candidates: &[TierCandidate],
    budget: &FoliageTierBudget,
    t1_distance_m: f32,
    previous_t1: &BTreeSet<u64>,
) -> TierAssignment {
    let mut ranked: Vec<usize> = (0..candidates.len())
        .filter(|&i| {
            let c = &candidates[i];
            !c.t0_only && (c.contact || c.distance_m <= t1_distance_m)
        })
        .collect();
    ranked.sort_by(|&a, &b| {
        let (x, y) = (&candidates[a], &candidates[b]);
        y.contact
            .cmp(&x.contact)
            .then(y.priority.total_cmp(&x.priority))
            .then(y.screen_size.total_cmp(&x.screen_size))
            .then(x.distance_m.total_cmp(&y.distance_m))
            .then(x.key.cmp(&y.key))
    });
    let mut out = TierAssignment::default();
    let mut in_t1 = vec![false; candidates.len()];
    let mut bones = 0u64;
    for &i in &ranked {
        let c = &candidates[i];
        let fits =
            (out.t1.len() as u32) < budget.t1_plants && bones + u64::from(c.bones) <= u64::from(budget.bones);
        if fits {
            bones += u64::from(c.bones);
            out.t1.push(i);
            in_t1[i] = true;
        } else {
            out.overflow_t1 += 1;
        }
    }
    out.t1.sort_by(|&a, &b| {
        (candidates[a].species, candidates[a].key).cmp(&(candidates[b].species, candidates[b].key))
    });
    for (i, c) in candidates.iter().enumerate() {
        let was = previous_t1.contains(&c.key);
        if in_t1[i] {
            if !was {
                out.promoted.push(i);
            }
        } else {
            out.t0.push(i);
            if was {
                out.demoted.push(i);
            }
        }
    }
    out
}

/// The frame's foliage counts (spec 141 § 12 `foliage.dynamics`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Reflect)]
pub struct FoliageCounts {
    /// T0 plants.
    pub t0: u32,
    /// T1 plants.
    pub t1: u32,
    /// T2 (contact) plants.
    pub t2: u32,
    /// Pushers.
    pub pushers: u32,
    /// Contacts.
    pub contacts: u32,
    /// Pushers over the tier's budget.
    pub dropped_pushers: u32,
    /// Contacts over the T2 budget.
    pub dropped_contacts: u32,
    /// Simulation ticks dropped (more than 4 elapsed between two frames), in total.
    pub dropped_ticks: u64,
    /// Joints that reached `α_max` under contact.
    pub pass_through: u32,
    /// Plants that wanted T1 and found no slot or bone budget, this frame.
    pub overflow_t1: u32,
    /// Plants promoted this frame.
    pub promoted: u32,
    /// Plants demoted this frame.
    pub demoted: u32,
    /// Plants cross-fading a tier change this frame (spec 141 § 8.4, 0.5 s per change).
    pub fading: u32,
}

/// GPU time per foliage pass, ms. Only meaningful with `measured` set: a device or frame without timestamp queries
/// leaves the times unmeasured, which is not a zero cost.
#[derive(Clone, Copy, Debug, Default, PartialEq, Reflect)]
pub struct FoliageGpuMs {
    /// The pass times below come from GPU timestamps of this run (false: unmeasured).
    pub measured: bool,
    /// Wind volume.
    pub wind: f32,
    /// Pusher binning.
    pub pushers: f32,
    /// Modal step.
    pub modal: f32,
    /// Bone rebuild.
    pub bones: f32,
    /// Trample stamp.
    pub trample: f32,
    /// Bounds.
    pub bounds: f32,
}

/// Foliage shadow-cache counters (spec 141 § 8.2; filled by the render-bounds pass).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Reflect)]
pub struct FoliageShadowCounts {
    /// Plants that moved in a refreshed cascade.
    pub foliage_moving: u32,
    /// Plants that held still for the page cache.
    pub foliage_still: u32,
    /// Pages foliage redrew.
    pub foliage_pages: u32,
}

/// The foliage dynamics settings and counters of the running app (`foliage.dynamics`,
/// `foliage.set_dynamics`).
#[derive(Resource, Clone, Debug, PartialEq)]
pub struct FoliageDynamicsState {
    /// The device's default tier name.
    pub device_tier: String,
    /// The project settings (`config/foliage.ron`, defaults when the file is missing).
    pub config: FoliageConfig,
    /// The frame's counts.
    pub counts: FoliageCounts,
    /// GPU pass times.
    pub gpu_ms: FoliageGpuMs,
    /// Shadow counters.
    pub shadow: FoliageShadowCounts,
}

impl Default for FoliageDynamicsState {
    fn default() -> Self {
        Self::new("desktop_high", FoliageConfig::default())
    }
}

impl FoliageDynamicsState {
    /// The state for a device of tier `device_tier` under `config`.
    pub fn new(device_tier: impl Into<String>, config: FoliageConfig) -> Self {
        Self {
            device_tier: device_tier.into(),
            config,
            counts: FoliageCounts::default(),
            gpu_ms: FoliageGpuMs::default(),
            shadow: FoliageShadowCounts::default(),
        }
    }

    /// The tier in effect (the config's forced tier or the device's).
    pub fn tier(&self) -> &str {
        self.config.effective_tier(&self.device_tier)
    }

    /// The budget in effect; an unknown tier name falls back to `desktop_high`.
    pub fn budget(&self) -> FoliageTierBudget {
        self.config
            .budget(self.tier())
            .or_else(|| default_tier("desktop_high"))
            .unwrap_or_else(|| super::config::DEFAULT_TIERS[0].budget())
    }

    /// Records a frame's assignment in the counts.
    pub fn record_assignment(&mut self, a: &TierAssignment) {
        self.counts.t0 = a.t0.len() as u32;
        self.counts.t1 = a.t1.len() as u32;
        self.counts.overflow_t1 = a.overflow_t1;
        self.counts.promoted = a.promoted.len() as u32;
        self.counts.demoted = a.demoted.len() as u32;
    }
}
