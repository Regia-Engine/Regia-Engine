// SPDX-License-Identifier: MPL-2.0
//! Server-authoritative ability activation with client prediction (spec 53 § 2.8, ADR-10429).
//!
//! The owning client may predict an ability whose [`RunSite`] is [`RunSite::OwnerPredicts`]. It
//! copies the owner's `Attributes`, `AppliedEffects`, `AbilityBook` and `TagCounts` and restores
//! that copy when the authority rejects the intent. `AbilityCounters::tick` and `last_effect_id`
//! are world clocks and are not moved backward. An effects replica then overwrites cost attributes
//! and live-effect clocks, so a lost replica is repaired by the next one. A reject drops that
//! prediction and every later one; it does not discard an earlier effects replica.
//!
//! Bytes are the ability section of wire 7 ([`ABILITY_SECTION_VERSION`]). They do not change
//! `REGIA_NET_WIRE_VERSION`: framing stays where v0.7 left it until the wire-7 work item steps it, and
//! a packet whose section is not 7 is refused.

use std::collections::BTreeMap;
use std::net::SocketAddr;

use regia_app::prelude::*;
use regia_net::conditioner::{ConditionerConfig, NetConditioner};
use regia_net::socket::MAX_DATAGRAM_BYTES;

use super::{
    AbilityAssets, AbilityBook, AbilityCounters, AppliedEffect, AppliedEffects, ApplyEffect, Attributes,
    EffectId, GrantId, IntentSeq, RefusalCause, RunSite, StartContext, TagCounts, activate, check_activation,
    remove_effect,
};

/// Section version stamped on every ability packet.
///
/// Wire framing is a separate constant. Peers refuse a section other than this one.
pub const ABILITY_SECTION_VERSION: u32 = 7;

const KIND_INTENT: u8 = 1;
const KIND_REJECT: u8 = 2;
const KIND_EFFECTS: u8 = 3;
/// Effect asset paths are one length byte on the wire.
const MAX_PATH: usize = 255;
/// `valid_attribute_name` refuses a longer attribute name.
const MAX_ATTRIBUTE_NAME: usize = 48;
/// Bytes before the attribute records of an effects section, including both counts.
const EFFECTS_HEADER: usize = 25;

/// One attribute carried by an effects replica.
#[derive(Debug, Clone, PartialEq)]
pub struct AttrReplica {
    /// Attribute name.
    pub name: String,
    /// Durable base after the authority charged.
    pub base: f32,
    /// Derived current after the authority charged.
    pub current: f32,
}

/// One live effect carried by an effects replica.
#[derive(Debug, Clone, PartialEq)]
pub struct EffectReplica {
    /// Effect asset path.
    pub asset: String,
    /// Ticks left on the authority.
    pub remaining_ticks: u32,
    /// Stack count on the authority.
    pub stacks: u16,
    /// Whether the authority has suspended the effect.
    pub suspended: bool,
}

/// An ability-section packet.
#[derive(Debug, Clone, PartialEq)]
pub enum AbilityPacket {
    /// The owner asks the authority to start a grant.
    Intent {
        /// Stable owner key (not an entity id bit pattern).
        entity_key: u64,
        /// Grant id in the owner's book.
        grant: u32,
        /// Client intent. `0` is never a predicted intent.
        intent: u32,
    },
    /// The authority refused the intent and did not start the grant.
    Reject {
        /// Stable owner key.
        entity_key: u64,
        /// Grant id.
        grant: u32,
        /// The refused intent.
        intent: u32,
        /// Why, in the § 2.6 check order.
        cause: RefusalCause,
    },
    /// The authority's attributes and live effects after an accepted intent, or a full snapshot
    /// when `intent` is 0.
    Effects {
        /// Stable owner key.
        entity_key: u64,
        /// Grant id the snapshot belongs to.
        grant: u32,
        /// Accepted intent, or 0 for a full snapshot that clears every pending prediction.
        intent: u32,
        /// Attributes on the owner.
        attributes: Vec<AttrReplica>,
        /// Live effects on the owner. This is the whole list, not a delta.
        effects: Vec<EffectReplica>,
    },
}

/// Why a local prediction did not start.
#[derive(Debug, Clone, PartialEq)]
pub enum PredictFailure {
    /// The ability's run site is not [`RunSite::OwnerPredicts`]. Nothing was sent and no intent
    /// was spent.
    NotOwnerPredicted,
    /// The owner has no such grant.
    NotGranted,
    /// The local check refused. `intent` was still spent so the authority can answer the same id.
    LocallyRefused {
        /// The intent the caller should still send.
        intent: IntentSeq,
        /// The local refusal.
        cause: RefusalCause,
    },
}

#[derive(Clone, Debug)]
struct Pending {
    intent: IntentSeq,
    snap: AbilitySnapshot,
}

#[derive(Clone, Debug)]
struct AbilitySnapshot {
    attributes: Option<Attributes>,
    effects: Option<AppliedEffects>,
    book: Option<AbilityBook>,
    tags: Option<TagCounts>,
}

/// The owning client's predicted activations.
///
/// Insert it as a resource for `abilities.net_status`. The in-process link tests own it directly.
#[derive(Resource, Debug, Clone)]
pub struct AbilityPredictor {
    owner_key: u64,
    next_intent: u32,
    pending: Vec<Pending>,
    /// Intents at or below this were cleared by an intent-0 snapshot. Replies for them are
    /// stale. A snapshot does not freeze an intent the client issues afterwards.
    superseded_through: u32,
    /// The greatest intent whose effects replica has been applied. An older replica does not
    /// overwrite it. A reject does not advance this, so an earlier accept still applies.
    highest_replica: u32,
    rolled_back: u64,
    confirmed: u64,
    reconciled: u64,
}

impl AbilityPredictor {
    /// A predictor for the owner named `owner_key`.
    #[must_use]
    pub fn new(owner_key: u64) -> Self {
        Self {
            owner_key,
            next_intent: 0,
            pending: Vec::new(),
            superseded_through: 0,
            highest_replica: 0,
            rolled_back: 0,
            confirmed: 0,
            reconciled: 0,
        }
    }

    /// The owner key stamped on outbound intents.
    #[must_use]
    pub fn owner_key(&self) -> u64 {
        self.owner_key
    }

    /// Predictions whose reply has not been applied.
    #[must_use]
    pub fn pending_count(&self) -> u32 {
        u32::try_from(self.pending.len()).unwrap_or(u32::MAX)
    }

    /// Replies that restored a pre-prediction snapshot.
    #[must_use]
    pub fn rolled_back(&self) -> u64 {
        self.rolled_back
    }

    /// Accepted intents that matched a pending prediction.
    #[must_use]
    pub fn confirmed(&self) -> u64 {
        self.confirmed
    }

    /// Effects replicas applied to local attributes and live effects.
    #[must_use]
    pub fn reconciled(&self) -> u64 {
        self.reconciled
    }

    /// Encodes an intent packet for `grant` and `intent`.
    #[must_use]
    pub fn intent_packet(&self, grant: GrantId, intent: IntentSeq) -> Option<Vec<u8>> {
        encode(&AbilityPacket::Intent {
            entity_key: self.owner_key,
            grant: grant.0,
            intent: intent.0,
        })
    }

    /// Predicts a start of `grant` when its run site is [`RunSite::OwnerPredicts`].
    ///
    /// On success the local world has started the ability and the snapshot can be restored. On
    /// [`PredictFailure::LocallyRefused`] the world is unchanged and the returned intent should
    /// still be sent.
    pub fn predict_activate(
        &mut self,
        world: &mut World,
        owner: Entity,
        grant: GrantId,
    ) -> Result<IntentSeq, PredictFailure> {
        let Some(path) = world
            .get::<AbilityBook>(owner)
            .and_then(|book| book.get(grant).map(|g| g.asset.clone()))
        else {
            return Err(PredictFailure::NotGranted);
        };
        let site = world
            .get_resource::<AbilityAssets>()
            .and_then(|assets| assets.ability(&path))
            .map(|asset| asset.run_site);
        if site != Some(RunSite::OwnerPredicts) {
            return Err(PredictFailure::NotOwnerPredicted);
        }
        self.next_intent = self.next_intent.saturating_add(1);
        let intent = IntentSeq(self.next_intent);
        let snap = capture(world, owner);
        match activate(
            world,
            owner,
            grant,
            StartContext {
                intent,
                ..StartContext::default()
            },
        ) {
            Ok(()) => {
                self.pending.push(Pending { intent, snap });
                Ok(intent)
            }
            Err(refusal) => Err(PredictFailure::LocallyRefused {
                intent,
                cause: refusal.cause,
            }),
        }
    }

    /// Applies a reject or an effects replica addressed to this owner. An intent packet and a
    /// section other than [`ABILITY_SECTION_VERSION`] do nothing.
    pub fn on_packet(&mut self, world: &mut World, owner: Entity, bytes: &[u8]) -> bool {
        match decode(bytes) {
            Some(packet) => self.on_decoded(world, owner, &packet),
            None => false,
        }
    }

    /// Applies a packet already decoded, including one [`join_sections`] rebuilt from several
    /// datagrams. A joined list can be larger than one datagram, so it cannot go through
    /// [`Self::on_packet`].
    pub fn on_decoded(&mut self, world: &mut World, owner: Entity, packet: &AbilityPacket) -> bool {
        match packet {
            AbilityPacket::Reject {
                entity_key, intent, ..
            } => self.on_reject(world, owner, *entity_key, *intent),
            AbilityPacket::Effects {
                entity_key,
                intent,
                attributes,
                effects,
                ..
            } => self.on_replica(world, owner, *entity_key, *intent, attributes, effects),
            AbilityPacket::Intent { .. } => false,
        }
    }

    fn on_reject(&mut self, world: &mut World, owner: Entity, entity_key: u64, intent: u32) -> bool {
        if entity_key != self.owner_key || intent == 0 || intent <= self.superseded_through {
            return false;
        }
        let Some(idx) = self.pending.iter().position(|p| p.intent.0 == intent) else {
            return false;
        };
        let snap = self.pending[idx].snap.clone();
        // Drop this prediction and every later one. Do not advance a watermark over an earlier
        // intent: its effects replica may still be in flight and must reconcile.
        self.pending.truncate(idx);
        restore(world, owner, snap);
        self.rolled_back += 1;
        true
    }

    fn on_replica(
        &mut self,
        world: &mut World,
        owner: Entity,
        entity_key: u64,
        intent: u32,
        attributes: &[AttrReplica],
        effects: &[EffectReplica],
    ) -> bool {
        if entity_key != self.owner_key {
            return false;
        }
        if intent == 0 {
            // Clear predictions that already exist. Intents issued after this stay live.
            self.pending.clear();
            self.superseded_through = self.superseded_through.max(self.next_intent);
        } else if intent <= self.superseded_through || intent <= self.highest_replica {
            return false;
        } else {
            let had = self.pending.iter().any(|p| p.intent.0 == intent);
            self.pending.retain(|p| p.intent.0 > intent);
            if had {
                self.confirmed += 1;
            }
            self.highest_replica = intent;
        }
        apply_replica(world, owner, attributes, effects);
        if intent != 0 {
            // Later snapshots were taken before this accept. Rebase their attributes and live
            // effects onto the reconciled owner so a later reject cannot restore the pre-accept
            // copy over it. Book and tags stay the pre-prediction copy.
            let attributes = world.get::<Attributes>(owner).cloned();
            let effects = world.get::<AppliedEffects>(owner).cloned();
            for pending in &mut self.pending {
                pending.snap.attributes.clone_from(&attributes);
                pending.snap.effects.clone_from(&effects);
            }
        }
        self.reconciled += 1;
        true
    }
}

/// The authority for one owner. A repeated intent id returns the first reply and does not start
/// the ability twice.
#[derive(Debug, Clone)]
pub struct AbilityAuthority {
    owner_key: u64,
    cooldown_extra_ticks: u32,
    /// First reply for each intent. Kept for the life of this authority: a bounded FIFO forgets
    /// a live intent, and the next copy of that intent starts and charges the ability again.
    answered: BTreeMap<u32, Vec<u8>>,
    accepts: u64,
    rejects: u64,
}

impl AbilityAuthority {
    /// An authority for `owner_key`.
    #[must_use]
    pub fn new(owner_key: u64) -> Self {
        Self {
            owner_key,
            cooldown_extra_ticks: 0,
            answered: BTreeMap::new(),
            accepts: 0,
            rejects: 0,
        }
    }

    /// Ticks added to the cooldown effect after a successful start, so the authority's clock can
    /// lead the prediction. `0` leaves the asset's duration.
    pub fn set_cooldown_extra_ticks(&mut self, ticks: u32) {
        self.cooldown_extra_ticks = ticks;
    }

    /// Intents that started the ability.
    #[must_use]
    pub fn accepts(&self) -> u64 {
        self.accepts
    }

    /// Intents that were refused. A repeat of an answered intent does not count again.
    #[must_use]
    pub fn rejects(&self) -> u64 {
        self.rejects
    }

    /// Handles an intent packet. Returns the reject or effects reply, or `None` when the packet
    /// is not an intent for this owner.
    pub fn on_packet(&mut self, world: &mut World, owner: Entity, bytes: &[u8]) -> Option<Vec<u8>> {
        let packet = decode(bytes)?;
        let AbilityPacket::Intent {
            entity_key,
            grant,
            intent,
        } = packet
        else {
            return None;
        };
        if entity_key != self.owner_key || intent == 0 {
            return None;
        }
        if let Some(prev) = self.answered.get(&intent) {
            return Some(prev.clone());
        }
        let grant_id = GrantId(grant);
        let ctx = StartContext {
            intent: IntentSeq(intent),
            ..StartContext::default()
        };
        if let Err(refusal) = check_activation(world, owner, grant_id, &ctx) {
            return Some(self.finish_reject(entity_key, grant, intent, refusal.cause));
        }
        if let Err(refusal) = activate(world, owner, grant_id, ctx) {
            return Some(self.finish_reject(entity_key, grant, intent, refusal.cause));
        }
        // The predicted clock reaches its first pulse in `period - 1` steps after the
        // client has already stepped once. `activate` schedules `tick + period`, which
        // is one step later than that clock. Pull the authority onto it before the snapshot.
        schedule_authority_pulses(world, owner);
        extend_cooldown(world, owner, grant_id, self.cooldown_extra_ticks);
        let (attributes, effects) = snapshot_body(world, owner);
        let bytes = encode(&AbilityPacket::Effects {
            entity_key,
            grant,
            intent,
            attributes,
            effects,
        })?;
        self.accepts += 1;
        Some(self.remember(intent, bytes))
    }

    /// A full snapshot (`intent` 0) of the owner's attributes and live effects.
    #[must_use]
    pub fn snapshot_packet(&self, world: &World, owner: Entity, grant: GrantId) -> Option<Vec<u8>> {
        let (attributes, effects) = snapshot_body(world, owner);
        encode(&AbilityPacket::Effects {
            entity_key: self.owner_key,
            grant: grant.0,
            intent: 0,
            attributes,
            effects,
        })
    }

    fn finish_reject(&mut self, entity_key: u64, grant: u32, intent: u32, cause: RefusalCause) -> Vec<u8> {
        self.rejects += 1;
        let bytes = encode(&AbilityPacket::Reject {
            entity_key,
            grant,
            intent,
            cause,
        })
        .unwrap_or_default();
        self.remember(intent, bytes)
    }

    fn remember(&mut self, intent: u32, bytes: Vec<u8>) -> Vec<u8> {
        self.answered.insert(intent, bytes.clone());
        bytes
    }
}

/// Two conditioned directions between one client and one authority.
///
/// Time is [`Self::advance`]. Nothing sleeps. [`Self::bad_wifi`] uses the soak profile's delay,
/// jitter, loss, reorder and duplicate figures. It does not model that profile's burst process or
/// its bandwidth cap; those stay in the soak harness.
#[derive(Debug)]
pub struct AbilityLink {
    up: NetConditioner,
    down: NetConditioner,
    now_ms: u64,
}

impl AbilityLink {
    /// Both directions enabled, constant `delay_ms`, no loss or jitter.
    #[must_use]
    pub fn delayed(seed: u64, delay_ms: u64) -> Self {
        Self::from_config(ConditionerConfig {
            enabled: true,
            seed,
            delay_ms,
            ..ConditionerConfig::default()
        })
    }

    /// The bad-wifi shape the in-process conditioner can express: 8 ms plus 0–30 ms jitter, 3 %
    /// loss, 1 % reorder up to 30 ms, 0.5 % duplicates. The two directions use different seeds.
    #[must_use]
    pub fn bad_wifi(seed: u64) -> Self {
        let cfg = ConditionerConfig {
            enabled: true,
            seed,
            loss: 0.03,
            duplicate: 0.005,
            reorder: 0.01,
            reorder_max_ms: 30,
            delay_ms: 8,
            jitter_ms: 30,
            ..ConditionerConfig::default()
        };
        let mut down = cfg.clone();
        down.seed = seed ^ 0xA5A5_A5A5_A5A5_A5A5;
        Self {
            up: NetConditioner::new(cfg),
            down: NetConditioner::new(down),
            now_ms: 0,
        }
    }

    fn from_config(cfg: ConditionerConfig) -> Self {
        let down_cfg = cfg.clone();
        Self {
            up: NetConditioner::new(cfg),
            down: NetConditioner::new(down_cfg),
            now_ms: 0,
        }
    }

    /// Virtual time in milliseconds.
    #[must_use]
    pub fn now_ms(&self) -> u64 {
        self.now_ms
    }

    /// Datagrams dropped on either direction since the link was created.
    #[must_use]
    pub fn dropped(&self) -> u64 {
        self.up.stats().dropped.saturating_add(self.down.stats().dropped)
    }

    /// Datagrams dropped on the authority-to-client direction.
    #[must_use]
    pub fn down_dropped(&self) -> u64 {
        self.down.stats().dropped
    }

    /// Datagrams either direction is still holding.
    #[must_use]
    pub fn pending(&self) -> usize {
        self.up.pending().saturating_add(self.down.pending())
    }

    /// Sets the client-to-authority loss probability, keeping delay and the datagrams already held.
    pub fn set_up_loss(&mut self, loss: f64) {
        set_loss(&mut self.up, loss);
    }

    /// Sets the authority-to-client loss probability, keeping delay and the datagrams already held.
    pub fn set_down_loss(&mut self, loss: f64) {
        set_loss(&mut self.down, loss);
    }

    /// Sends toward the authority. Returns datagrams released at once (a hold returns nothing).
    pub fn send_up(&mut self, bytes: Vec<u8>) -> Vec<Vec<u8>> {
        release_now(&mut self.up, bytes, self.now_ms)
    }

    /// Sends toward the client. Returns datagrams released at once.
    pub fn send_down(&mut self, bytes: Vec<u8>) -> Vec<Vec<u8>> {
        release_now(&mut self.down, bytes, self.now_ms)
    }

    /// Moves virtual time forward by `ms` and releases what is due. The pair is `(toward the
    /// authority, toward the client)`.
    pub fn advance(&mut self, ms: u64) -> (Vec<Vec<u8>>, Vec<Vec<u8>>) {
        self.now_ms = self.now_ms.saturating_add(ms);
        (
            bodies(self.up.release_due(self.now_ms)),
            bodies(self.down.release_due(self.now_ms)),
        )
    }
}

fn set_loss(conditioner: &mut NetConditioner, loss: f64) {
    let mut cfg = conditioner.config().clone();
    cfg.loss = loss;
    cfg.enabled = true;
    conditioner.set_config(cfg);
}

fn dest() -> SocketAddr {
    SocketAddr::from(([127, 0, 0, 1], 9))
}

fn release_now(conditioner: &mut NetConditioner, bytes: Vec<u8>, now_ms: u64) -> Vec<Vec<u8>> {
    bodies(conditioner.process(bytes, dest(), now_ms))
}

fn bodies(datagrams: Vec<(Vec<u8>, SocketAddr)>) -> Vec<Vec<u8>> {
    datagrams.into_iter().map(|(bytes, _)| bytes).collect()
}

fn capture(world: &World, owner: Entity) -> AbilitySnapshot {
    AbilitySnapshot {
        attributes: world.get::<Attributes>(owner).cloned(),
        effects: world.get::<AppliedEffects>(owner).cloned(),
        book: world.get::<AbilityBook>(owner).cloned(),
        tags: world.get::<TagCounts>(owner).cloned(),
    }
}

fn restore(world: &mut World, owner: Entity, snap: AbilitySnapshot) {
    put(world, owner, snap.attributes);
    put(world, owner, snap.effects);
    put(world, owner, snap.book);
    put(world, owner, snap.tags);
    // `AbilityCounters::tick` and `last_effect_id` are world clocks. Restoring the copy taken
    // before this owner's prediction would rewind a bystander's clock and reissue a live effect id.
}

fn put<T: Component>(world: &mut World, owner: Entity, value: Option<T>) {
    let Ok(mut entity) = world.get_entity_mut(owner) else {
        return;
    };
    match value {
        Some(component) => {
            entity.insert(component);
        }
        None => {
            entity.remove::<T>();
        }
    }
}

fn snapshot_body(world: &World, owner: Entity) -> (Vec<AttrReplica>, Vec<EffectReplica>) {
    let attributes = world
        .get::<Attributes>(owner)
        .map(|attrs| {
            attrs
                .list()
                .iter()
                .map(|attr| AttrReplica {
                    name: attr.name.clone(),
                    base: attr.base,
                    current: attr.current,
                })
                .collect()
        })
        .unwrap_or_default();
    let effects = world
        .get::<AppliedEffects>(owner)
        .map(|list| {
            list.list
                .iter()
                .map(|effect| EffectReplica {
                    asset: effect.asset.clone(),
                    remaining_ticks: effect.remaining_ticks,
                    stacks: effect.stacks,
                    suspended: effect.suspended,
                })
                .collect()
        })
        .unwrap_or_default();
    (attributes, effects)
}

fn extend_cooldown(world: &mut World, owner: Entity, grant: GrantId, extra: u32) {
    if extra == 0 {
        return;
    }
    let Some(path) = cooldown_path(world, owner, grant) else {
        return;
    };
    let Some(mut list) = world.get_mut::<AppliedEffects>(owner) else {
        return;
    };
    for effect in &mut list.list {
        if effect.asset == path {
            effect.remaining_ticks = effect.remaining_ticks.saturating_add(extra);
            effect.duration_ticks = effect.duration_ticks.saturating_add(extra);
        }
    }
}

fn cooldown_path(world: &World, owner: Entity, grant: GrantId) -> Option<String> {
    let asset = world.get::<AbilityBook>(owner)?.get(grant)?.asset.clone();
    world
        .get_resource::<AbilityAssets>()?
        .ability(&asset)?
        .cooldown
        .clone()
}

fn apply_replica(world: &mut World, owner: Entity, attributes: &[AttrReplica], effects: &[EffectReplica]) {
    let _span = tracing::debug_span!("ability_effect_replica").entered();
    let tick = world.get_resource::<AbilityCounters>().map_or(0, |c| c.tick);
    if let Some(mut attrs) = world.get_mut::<Attributes>(owner) {
        for rep in attributes {
            let id = super::AttrId::of(&rep.name);
            if attrs.set_base(id, rep.base).is_ok() {
                attrs.set_current_for_test(id, rep.current);
            }
        }
    }
    let keep: Vec<&str> = effects.iter().map(|effect| effect.asset.as_str()).collect();
    let remove_ids: Vec<EffectId> = world
        .get::<AppliedEffects>(owner)
        .map(|list| {
            list.list
                .iter()
                .filter(|effect| !keep.iter().any(|asset| *asset == effect.asset))
                .map(|effect| effect.id)
                .collect()
        })
        .unwrap_or_default();
    for id in remove_ids {
        let _ = remove_effect(world, owner, id);
    }
    for rep in effects {
        let on_apply = pulse_on_apply(world, &rep.asset);
        let updated = world.get_mut::<AppliedEffects>(owner).is_some_and(|mut list| {
            let mut found = false;
            for effect in &mut list.list {
                if effect.asset == rep.asset {
                    effect.remaining_ticks = rep.remaining_ticks;
                    if effect.duration_ticks < rep.remaining_ticks {
                        effect.duration_ticks = rep.remaining_ticks;
                    }
                    effect.stacks = rep.stacks;
                    effect.suspended = rep.suspended;
                    align_pulse(effect, tick, on_apply);
                    found = true;
                }
            }
            found
        });
        if updated {
            continue;
        }
        let Ok(outcome) = super::apply_effect(world, ApplyEffect::new(&rep.asset, owner).from_source(owner))
        else {
            continue;
        };
        let Some(id) = outcome.id else {
            continue;
        };
        if let Some(mut list) = world.get_mut::<AppliedEffects>(owner)
            && let Some(effect) = list.get_mut(id)
        {
            effect.remaining_ticks = rep.remaining_ticks;
            if effect.duration_ticks < rep.remaining_ticks {
                effect.duration_ticks = rep.remaining_ticks;
            }
            effect.stacks = rep.stacks;
            effect.suspended = rep.suspended;
            align_pulse(effect, tick, on_apply);
        }
    }
}

/// Pulls a pulse the authority just applied onto the predicted clock.
///
/// `apply_effect` stores `next_pulse_tick = tick + period`. The effects pass increments the
/// tick before it tests that value, and a client that already stepped once then reaches the
/// predicted pulse in `period - 1` further steps. Leaving the authority at `tick + period`
/// makes its first pulse one step later than that clock. A one-tick period already fires on
/// the next step, and an `on_apply` pulse keeps the authored grid.
fn schedule_authority_pulses(world: &mut World, owner: Entity) {
    let tick = world.get_resource::<AbilityCounters>().map_or(0, |c| c.tick);
    let shift: Vec<EffectId> = {
        let Some(list) = world.get::<AppliedEffects>(owner) else {
            return;
        };
        list.list
            .iter()
            .filter(|effect| effect.applied_tick == tick && effect.period_ticks > 1)
            .filter(|effect| !pulse_on_apply(world, &effect.asset))
            .map(|effect| effect.id)
            .collect()
    };
    let Some(mut list) = world.get_mut::<AppliedEffects>(owner) else {
        return;
    };
    for id in shift {
        let Some(effect) = list.get_mut(id) else {
            continue;
        };
        let period = u64::from(effect.period_ticks);
        effect.next_pulse_tick = tick.saturating_add(steps_until_authority_pulse(0, period));
    }
}

fn pulse_on_apply(world: &World, asset: &str) -> bool {
    super::assets::effect(world, asset).is_some_and(|asset| asset.pulse.is_some_and(|pulse| pulse.on_apply))
}

/// Steps from an authority apply until the next pulse on the predicted clock.
///
/// The first pulse is `period - 1` steps out (the effects pass has already consumed the
/// apply tick's label). After that pulse the phase is `period - 1` and the next one is a
/// full period away. A period of 1 is handled by the caller; this is for `period >= 2`.
fn steps_until_authority_pulse(elapsed: u64, period: u64) -> u64 {
    let phase = elapsed % period;
    if phase + 1 == period {
        period
    } else {
        period - 1 - phase
    }
}

/// Schedules the next pulse as a delay from the receiver's tick.
///
/// The replica carries `remaining_ticks` and the local effect already knows its duration and
/// period. Elapsed ticks on the authority are `duration - remaining`. The delay until the next
/// pulse is that phase, added to the receiver's tick, so a client that has already stepped does
/// not inherit the authority's absolute tick. For a pulse that did not fire on apply, the delay
/// is the authority's predicted-clock delay (`steps_until_authority_pulse`), not a full period
/// from a tick the client has already passed.
fn align_pulse(effect: &mut AppliedEffect, tick: u64, on_apply: bool) {
    let period = u64::from(effect.period_ticks);
    if period == 0 {
        return;
    }
    let elapsed = u64::from(effect.duration_ticks.saturating_sub(effect.remaining_ticks));
    let delay = if on_apply || period == 1 {
        let phase = elapsed % period;
        if elapsed == 0 {
            period
        } else if phase == 0 {
            0
        } else {
            period - phase
        }
    } else {
        steps_until_authority_pulse(elapsed, period)
    };
    effect.next_pulse_tick = tick.saturating_add(delay);
}

/// Encodes one datagram of `packet`.
///
/// `None` when the packet is not a legal section. An effects list that does not fit in
/// [`MAX_DATAGRAM_BYTES`] is split; this returns the first datagram. [`encode_sections`] returns
/// every datagram and [`join_sections`] rebuilds the packet.
#[must_use]
pub fn encode(packet: &AbilityPacket) -> Option<Vec<u8>> {
    encode_sections(packet)?.into_iter().next()
}

/// Every datagram of `packet`, each at most [`MAX_DATAGRAM_BYTES`].
///
/// An intent or a reject is one datagram. An effects list that does not fit is several effects
/// sections with the same owner, grant and intent; [`join_sections`] concatenates them back into
/// `packet`. `None` for an illegal list: more attributes than [`super::MAX_ATTRIBUTES_PER_ENTITY`],
/// more effects than [`super::MAX_EFFECTS_PER_ENTITY`], a non-finite attribute, an attribute name
/// [`super::valid_attribute_name`] refuses, or an effect path longer than 255 bytes.
#[must_use]
pub fn encode_sections(packet: &AbilityPacket) -> Option<Vec<Vec<u8>>> {
    match *packet {
        AbilityPacket::Intent {
            entity_key,
            grant,
            intent,
        } => {
            let mut buf = Vec::with_capacity(21);
            buf.extend_from_slice(&ABILITY_SECTION_VERSION.to_le_bytes());
            buf.push(KIND_INTENT);
            push_u64(&mut buf, entity_key);
            push_u32(&mut buf, grant);
            push_u32(&mut buf, intent);
            one_datagram(buf)
        }
        AbilityPacket::Reject {
            entity_key,
            grant,
            intent,
            cause,
        } => {
            let mut buf = Vec::with_capacity(22);
            buf.extend_from_slice(&ABILITY_SECTION_VERSION.to_le_bytes());
            buf.push(KIND_REJECT);
            push_u64(&mut buf, entity_key);
            push_u32(&mut buf, grant);
            push_u32(&mut buf, intent);
            buf.push(cause_byte(cause));
            one_datagram(buf)
        }
        AbilityPacket::Effects {
            entity_key,
            grant,
            intent,
            ref attributes,
            ref effects,
        } => pack_effects(entity_key, grant, intent, attributes, effects),
    }
}

/// Rebuilds the packet [`encode_sections`] split. One section is [`decode`].
#[must_use]
pub fn join_sections(parts: &[impl AsRef<[u8]>]) -> Option<AbilityPacket> {
    let mut parts = parts.iter();
    let first = decode(parts.next()?.as_ref())?;
    let AbilityPacket::Effects {
        entity_key,
        grant,
        intent,
        mut attributes,
        mut effects,
    } = first
    else {
        return parts.next().is_none().then_some(first);
    };
    for part in parts {
        match decode(part.as_ref())? {
            AbilityPacket::Effects {
                entity_key: key,
                grant: part_grant,
                intent: part_intent,
                attributes: more_attrs,
                effects: more_effects,
            } if key == entity_key && part_grant == grant && part_intent == intent => {
                attributes.extend(more_attrs);
                effects.extend(more_effects);
            }
            _ => return None,
        }
    }
    if attributes.len() > super::MAX_ATTRIBUTES_PER_ENTITY || effects.len() > super::MAX_EFFECTS_PER_ENTITY {
        return None;
    }
    Some(AbilityPacket::Effects {
        entity_key,
        grant,
        intent,
        attributes,
        effects,
    })
}

/// Decodes an ability section. `None` when the section is not [`ABILITY_SECTION_VERSION`], the
/// bytes are not a single datagram, a count is above the per-entity cap, a value is not finite,
/// a name is not a legal attribute name, `suspended` is not `0` or `1`, or a byte is left over.
#[must_use]
pub fn decode(bytes: &[u8]) -> Option<AbilityPacket> {
    if bytes.len() > MAX_DATAGRAM_BYTES {
        return None;
    }
    let mut rd = Rd { buf: bytes, at: 0 };
    if rd.u32()? != ABILITY_SECTION_VERSION {
        return None;
    }
    let packet = match rd.u8()? {
        KIND_INTENT => AbilityPacket::Intent {
            entity_key: rd.u64()?,
            grant: rd.u32()?,
            intent: rd.u32()?,
        },
        KIND_REJECT => AbilityPacket::Reject {
            entity_key: rd.u64()?,
            grant: rd.u32()?,
            intent: rd.u32()?,
            cause: cause_from(rd.u8()?)?,
        },
        KIND_EFFECTS => rd.effects()?,
        _ => return None,
    };
    rd.finish()?;
    Some(packet)
}

fn one_datagram(buf: Vec<u8>) -> Option<Vec<Vec<u8>>> {
    (buf.len() <= MAX_DATAGRAM_BYTES).then_some(vec![buf])
}

fn pack_effects(
    entity_key: u64,
    grant: u32,
    intent: u32,
    attributes: &[AttrReplica],
    effects: &[EffectReplica],
) -> Option<Vec<Vec<u8>>> {
    if attributes.len() > super::MAX_ATTRIBUTES_PER_ENTITY || effects.len() > super::MAX_EFFECTS_PER_ENTITY {
        return None;
    }
    for attr in attributes {
        if !super::valid_attribute_name(&attr.name) || !attr.base.is_finite() || !attr.current.is_finite() {
            return None;
        }
    }
    for effect in effects {
        if effect.asset.len() > MAX_PATH {
            return None;
        }
    }
    if attributes.is_empty() && effects.is_empty() {
        return Some(vec![write_effects(
            entity_key, grant, intent, attributes, effects,
        )?]);
    }
    let mut out = Vec::new();
    let mut ai = 0;
    let mut ei = 0;
    while ai < attributes.len() || ei < effects.len() {
        let mut size = EFFECTS_HEADER;
        let mut a_end = ai;
        let mut e_end = ei;
        while a_end < attributes.len() {
            let n = 1 + attributes[a_end].name.len() + 8;
            if size + n > MAX_DATAGRAM_BYTES {
                break;
            }
            size += n;
            a_end += 1;
        }
        while e_end < effects.len() {
            let n = 1 + effects[e_end].asset.len() + 7;
            if size + n > MAX_DATAGRAM_BYTES {
                break;
            }
            size += n;
            e_end += 1;
        }
        if a_end == ai && e_end == ei {
            return None;
        }
        out.push(write_effects(
            entity_key,
            grant,
            intent,
            &attributes[ai..a_end],
            &effects[ei..e_end],
        )?);
        ai = a_end;
        ei = e_end;
    }
    Some(out)
}

fn write_effects(
    entity_key: u64,
    grant: u32,
    intent: u32,
    attributes: &[AttrReplica],
    effects: &[EffectReplica],
) -> Option<Vec<u8>> {
    let mut buf = Vec::new();
    buf.extend_from_slice(&ABILITY_SECTION_VERSION.to_le_bytes());
    buf.push(KIND_EFFECTS);
    push_u64(&mut buf, entity_key);
    push_u32(&mut buf, grant);
    push_u32(&mut buf, intent);
    push_u16(&mut buf, u16::try_from(attributes.len()).ok()?);
    for attr in attributes {
        push_str(&mut buf, &attr.name, MAX_ATTRIBUTE_NAME)?;
        push_u32(&mut buf, attr.base.to_bits());
        push_u32(&mut buf, attr.current.to_bits());
    }
    push_u16(&mut buf, u16::try_from(effects.len()).ok()?);
    for effect in effects {
        push_str(&mut buf, &effect.asset, MAX_PATH)?;
        push_u32(&mut buf, effect.remaining_ticks);
        push_u16(&mut buf, effect.stacks);
        buf.push(u8::from(effect.suspended));
    }
    (buf.len() <= MAX_DATAGRAM_BYTES).then_some(buf)
}

fn cause_byte(cause: RefusalCause) -> u8 {
    match cause {
        RefusalCause::NotGranted => 0,
        RefusalCause::OwnerLocked => 1,
        RefusalCause::InputBlocked => 2,
        RefusalCause::LevelZero => 3,
        RefusalCause::AlreadyRunning => 4,
        RefusalCause::OwnerMissingTag => 5,
        RefusalCause::OwnerForbiddenTag => 6,
        RefusalCause::BlockedByAbility => 7,
        RefusalCause::OnCooldown => 8,
        RefusalCause::CannotAfford => 9,
        RefusalCause::TargetRejected => 10,
        RefusalCause::PickTimeout => 11,
    }
}

fn cause_from(byte: u8) -> Option<RefusalCause> {
    Some(match byte {
        0 => RefusalCause::NotGranted,
        1 => RefusalCause::OwnerLocked,
        2 => RefusalCause::InputBlocked,
        3 => RefusalCause::LevelZero,
        4 => RefusalCause::AlreadyRunning,
        5 => RefusalCause::OwnerMissingTag,
        6 => RefusalCause::OwnerForbiddenTag,
        7 => RefusalCause::BlockedByAbility,
        8 => RefusalCause::OnCooldown,
        9 => RefusalCause::CannotAfford,
        10 => RefusalCause::TargetRejected,
        11 => RefusalCause::PickTimeout,
        _ => return None,
    })
}

fn push_u16(buf: &mut Vec<u8>, value: u16) {
    buf.extend_from_slice(&value.to_le_bytes());
}

fn push_u32(buf: &mut Vec<u8>, value: u32) {
    buf.extend_from_slice(&value.to_le_bytes());
}

fn push_u64(buf: &mut Vec<u8>, value: u64) {
    buf.extend_from_slice(&value.to_le_bytes());
}

fn push_str(buf: &mut Vec<u8>, text: &str, max: usize) -> Option<()> {
    let bytes = text.as_bytes();
    if bytes.is_empty() || bytes.len() > max {
        return None;
    }
    buf.push(u8::try_from(bytes.len()).ok()?);
    buf.extend_from_slice(bytes);
    Some(())
}

struct Rd<'a> {
    buf: &'a [u8],
    at: usize,
}

impl Rd<'_> {
    fn take(&mut self, n: usize) -> Option<&[u8]> {
        let end = self.at.checked_add(n)?;
        let out = self.buf.get(self.at..end)?;
        self.at = end;
        Some(out)
    }

    fn u8(&mut self) -> Option<u8> {
        self.take(1).map(|b| b[0])
    }

    fn u16(&mut self) -> Option<u16> {
        let b = self.take(2)?;
        let mut a = [0u8; 2];
        a.copy_from_slice(b);
        Some(u16::from_le_bytes(a))
    }

    fn u32(&mut self) -> Option<u32> {
        let b = self.take(4)?;
        let mut a = [0u8; 4];
        a.copy_from_slice(b);
        Some(u32::from_le_bytes(a))
    }

    fn u64(&mut self) -> Option<u64> {
        let b = self.take(8)?;
        let mut a = [0u8; 8];
        a.copy_from_slice(b);
        Some(u64::from_le_bytes(a))
    }

    fn finish(&self) -> Option<()> {
        (self.at == self.buf.len()).then_some(())
    }

    fn text(&mut self, max: usize) -> Option<String> {
        let n = self.u8()? as usize;
        if n == 0 || n > max {
            return None;
        }
        let b = self.take(n)?;
        std::str::from_utf8(b).ok().map(str::to_owned)
    }

    fn finite(&mut self) -> Option<f32> {
        let value = f32::from_bits(self.u32()?);
        value.is_finite().then_some(value)
    }

    /// `suspended` is canonical: only `0` and `1`.
    fn flag(&mut self) -> Option<bool> {
        match self.u8()? {
            0 => Some(false),
            1 => Some(true),
            _ => None,
        }
    }

    /// Proves `count` attribute records fit, then reads them. The count is capped before any
    /// allocation sized from it.
    fn effects(&mut self) -> Option<AbilityPacket> {
        let entity_key = self.u64()?;
        let grant = self.u32()?;
        let intent = self.u32()?;
        let attr_n = self.u16()? as usize;
        if attr_n > super::MAX_ATTRIBUTES_PER_ENTITY {
            return None;
        }
        let mut at = self.at;
        for _ in 0..attr_n {
            at = preview_attribute(self.buf, at)?;
        }
        let count_end = at.checked_add(2)?;
        let effect_n = u16::from_le_bytes(self.buf.get(at..count_end)?.try_into().ok()?) as usize;
        if effect_n > super::MAX_EFFECTS_PER_ENTITY {
            return None;
        }
        at = count_end;
        for _ in 0..effect_n {
            at = preview_effect(self.buf, at)?;
        }
        if at != self.buf.len() {
            return None;
        }
        let mut attributes = Vec::with_capacity(attr_n);
        for _ in 0..attr_n {
            let name = self.text(MAX_ATTRIBUTE_NAME)?;
            if !super::valid_attribute_name(&name) {
                return None;
            }
            attributes.push(AttrReplica {
                name,
                base: self.finite()?,
                current: self.finite()?,
            });
        }
        let parsed_effects = self.u16()? as usize;
        if parsed_effects != effect_n {
            return None;
        }
        let mut effects = Vec::with_capacity(effect_n);
        for _ in 0..effect_n {
            effects.push(EffectReplica {
                asset: self.text(MAX_PATH)?,
                remaining_ticks: self.u32()?,
                stacks: self.u16()?,
                suspended: self.flag()?,
            });
        }
        Some(AbilityPacket::Effects {
            entity_key,
            grant,
            intent,
            attributes,
            effects,
        })
    }
}

fn preview_attribute(buf: &[u8], at: usize) -> Option<usize> {
    let n = *buf.get(at)? as usize;
    if n == 0 || n > MAX_ATTRIBUTE_NAME {
        return None;
    }
    let name = buf.get(at + 1..at + 1 + n)?;
    if !super::valid_attribute_name(std::str::from_utf8(name).ok()?) {
        return None;
    }
    let bits = at + 1 + n;
    let base = f32::from_bits(u32::from_le_bytes(buf.get(bits..bits + 4)?.try_into().ok()?));
    let current = f32::from_bits(u32::from_le_bytes(buf.get(bits + 4..bits + 8)?.try_into().ok()?));
    if !base.is_finite() || !current.is_finite() {
        return None;
    }
    Some(bits + 8)
}

fn preview_effect(buf: &[u8], at: usize) -> Option<usize> {
    let n = *buf.get(at)? as usize;
    // A length byte cannot exceed [`MAX_PATH`] (255). Only an empty path is refused here.
    if n == 0 {
        return None;
    }
    let name = buf.get(at + 1..at + 1 + n)?;
    if std::str::from_utf8(name).is_err() {
        return None;
    }
    let end = at + 1 + n + 7;
    if end > buf.len() {
        return None;
    }
    match *buf.get(end - 1)? {
        0 | 1 => Some(end),
        _ => None,
    }
}
