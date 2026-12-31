// SPDX-License-Identifier: MPL-2.0
//! Tow and carry book for a [`HoverSeam`] (ADR-15625).
//!
//! [`HoverTowCarry`] is a sibling of the seam, not a field of it. An empty book does not write
//! hull poses, and nothing here is mixed into `HoverSeam::hash_into`, so a seam with no tow links
//! keeps its existing digest. The towed hull stays a seam controller: [`HoverTowCarry::apply`]
//! runs after `step_all`, then copies the corrected pose back with
//! [`HoverSeam::sync_hull_to_seam`]. World collision for that hull still happens inside the seam
//! tick, against the hull's own collider.
//!
//! Apply order, after the seam tick:
//! 1. Grow the dead-flag table to the fleet length. New slots are alive.
//! 2. `regia_phys_core::hover::solve_grapple_tick`: distance and death breaks, then the
//!    mass-weighted projection.
//! 3. Write surviving links back in ascending slot order: position, yaw, cushion pitch, roll,
//!    velocity (`vertical_vel` mirrors `velocity.y`), yaw rate, and the cushion-pitch and roll
//!    rates. Altitude becomes `pos.y - floor(pos.x, pos.z)` so the next hover tick does not
//!    rebuild Y from a stale height. Then sync that slot to the seam.
//! 4. Attached cargo, in `(carrier, cargo id)` order, follows the carrier pose from step 3.
//!    A dead carrier releases the cargo and leaves the last pose and velocity in place.
//!
//! The rotation mode is copied from the seam at attach and stored on the link. A later change to
//! the seam's mode does not retarget links that are already attached.
//!
//! [`HoverTowCarry`] saves as `DetState` tag `towcarry` version 1. The event log is not part of
//! the snapshot or the state hash; it is the tick's report and [`HoverTowCarry::clear_events`]
//! drops it.

use regia_phys_core::hash::{Mix, StateHash};
use regia_phys_core::hover::{
    BreakReason, GrappleError, GrappleLink, GrappleParams, GrapplePose, GrappleRotation, carry_follow,
    mass_allows, solve_grapple_tick,
};
use regia_phys_core::linalg::Vec3;
use regia_phys_core::state::{DetReader, DetState, DetStateError, DetWriter};

use super::seam::{HoverRotationMode, HoverSeam};
use super::{FloorSampler, HoverBody};

/// What a [`TowEvent`] is about.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TowSubject {
    /// A grapple between two hover hulls.
    Tow,
    /// A carried pose parented to one hull.
    Cargo,
}

/// Attach, detach, or break.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TowEventKind {
    /// A link was added.
    Attach,
    /// The caller released a link. The last pose stays.
    Detach,
    /// The book removed a link. [`TowEvent::reason`] says why.
    Break,
}

/// One tow or carry report, in the order the book produced it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TowEvent {
    /// Attach, detach, or break.
    pub kind: TowEventKind,
    /// Grapple or cargo.
    pub subject: TowSubject,
    /// Set for [`TowEventKind::Break`].
    pub reason: Option<BreakReason>,
    /// Tug slot, or the carrier slot.
    pub a: u32,
    /// Towed slot, or the cargo id.
    pub b: u32,
}

impl StateHash for TowEvent {
    fn hash_into(&self, mix: &mut Mix) {
        mix.u64(match self.kind {
            TowEventKind::Attach => 0,
            TowEventKind::Detach => 1,
            TowEventKind::Break => 2,
        });
        mix.u64(match self.subject {
            TowSubject::Tow => 0,
            TowSubject::Cargo => 1,
        });
        match self.reason {
            None => mix.u64(0),
            Some(reason) => {
                mix.u64(1);
                reason.hash_into(mix);
            }
        }
        mix.u64(u64::from(self.a));
        mix.u64(u64::from(self.b));
    }
}

/// A pose parented to a carrier. It is not a seam collider.
///
/// While `attached` is set, [`HoverTowCarry::apply`] overwrites `pos`, `yaw`, and `velocity`.
/// After detach or carrier death those three words keep the last written values.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CargoRecord {
    /// Id assigned at attach, stable for the life of the book.
    pub id: u32,
    /// Carrier fleet slot.
    pub carrier: u32,
    /// `false` after detach or carrier death.
    pub attached: bool,
    /// Offset in the carrier's local frame, metres.
    pub local_offset: Vec3,
    /// Added to the carrier yaw, radians.
    pub local_yaw: f32,
    /// World position, metres.
    pub pos: Vec3,
    /// Heading, radians.
    pub yaw: f32,
    /// World linear velocity, metres per second.
    pub velocity: Vec3,
    /// Attitude law captured from the seam at attach.
    pub rotation: GrappleRotation,
}

impl StateHash for CargoRecord {
    fn hash_into(&self, mix: &mut Mix) {
        mix.u64(u64::from(self.id));
        mix.u64(u64::from(self.carrier));
        self.attached.hash_into(mix);
        self.local_offset.hash_into(mix);
        self.local_yaw.hash_into(mix);
        self.pos.hash_into(mix);
        self.yaw.hash_into(mix);
        self.velocity.hash_into(mix);
        self.rotation.hash_into(mix);
    }
}

/// Why [`HoverTowCarry`] refused a call.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum TowCarryError {
    /// A setting is outside its domain. The string is the field name.
    BadParams(&'static str),
    /// A position, angle, or offset is not finite.
    BadInput(&'static str),
    /// The slot is not in the fleet.
    UnknownSlot(u32),
    /// Tug and target are the same slot.
    SameHull,
    /// That tug already tows, or that target is already towed.
    AlreadyLinked,
    /// Detach found no matching link.
    NotLinked,
    /// The slot is already marked dead.
    DeadHull(u32),
    /// Target mass is strictly above `mass_limit_kg`.
    MassGate {
        /// Target mass, kilograms.
        target_mass_kg: f32,
        /// Limit that refused it, kilograms.
        mass_limit_kg: f32,
    },
}

impl TowCarryError {
    /// Stable lowercase code shared with the agent methods.
    pub const fn code(&self) -> &'static str {
        match self {
            Self::BadParams(_) => "tow_bad_params",
            Self::BadInput(_) => "tow_bad_input",
            Self::UnknownSlot(_) => "tow_unknown_slot",
            Self::SameHull => "tow_same_hull",
            Self::AlreadyLinked => "tow_already_linked",
            Self::NotLinked => "tow_not_linked",
            Self::DeadHull(_) => "tow_dead_hull",
            Self::MassGate { .. } => "tow_mass_gate",
        }
    }
}

impl core::fmt::Display for TowCarryError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::BadParams(field) => write!(f, "tow_bad_params: {field}"),
            Self::BadInput(field) => write!(f, "tow_bad_input: {field}"),
            Self::UnknownSlot(slot) => write!(f, "tow_unknown_slot: {slot}"),
            Self::SameHull => f.write_str("tow_same_hull"),
            Self::AlreadyLinked => f.write_str("tow_already_linked"),
            Self::NotLinked => f.write_str("tow_not_linked"),
            Self::DeadHull(slot) => write!(f, "tow_dead_hull: {slot}"),
            Self::MassGate {
                target_mass_kg,
                mass_limit_kg,
            } => write!(
                f,
                "tow_mass_gate: target {target_mass_kg} kg limit {mass_limit_kg} kg"
            ),
        }
    }
}

impl std::error::Error for TowCarryError {}

/// Borrowed tow book, for a host that only needs to read.
#[derive(Clone, Copy, Debug)]
pub struct TowInspection<'a> {
    /// Grapples, sorted by `(tug, target)`.
    pub links: &'a [GrappleLink],
    /// Cargo records, sorted by id. Includes released rows.
    pub cargo: &'a [CargoRecord],
    /// Per-slot dead flags. Missing entries are alive.
    pub dead: &'a [bool],
    /// Events since the last [`HoverTowCarry::clear_events`].
    pub events: &'a [TowEvent],
}

/// Grapples, carried poses, and dead flags for one hover seam.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct HoverTowCarry {
    tows: Vec<GrappleLink>,
    cargo: Vec<CargoRecord>,
    dead: Vec<bool>,
    events: Vec<TowEvent>,
    next_cargo_id: u32,
}

impl HoverTowCarry {
    /// Empty book. No links, no cargo, no dead flags.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Grapples in `(tug, target)` order.
    #[must_use]
    pub fn links(&self) -> &[GrappleLink] {
        &self.tows
    }

    /// Cargo rows in id order, including released ones.
    #[must_use]
    pub fn cargo(&self) -> &[CargoRecord] {
        &self.cargo
    }

    /// Dead flags by fleet slot. A slot past the end is alive.
    #[must_use]
    pub fn dead(&self) -> &[bool] {
        &self.dead
    }

    /// Events since the last clear, in production order.
    #[must_use]
    pub fn events(&self) -> &[TowEvent] {
        &self.events
    }

    /// Drop the event log. Links, cargo, and dead flags stay.
    pub fn clear_events(&mut self) {
        self.events.clear();
    }

    /// Read-only view of the book.
    #[must_use]
    pub fn inspect(&self) -> TowInspection<'_> {
        TowInspection {
            links: &self.tows,
            cargo: &self.cargo,
            dead: &self.dead,
            events: &self.events,
        }
    }

    /// Grapple `target` to `tug`.
    ///
    /// The link stores `seam.rotation_mode()` and ignores `params.rotation`. A tug may own one
    /// target. A target may have one tug. The same hull may be a target in one link and the tug
    /// of another. Equal mass is allowed; a heavier target records `BreakReason::MassGate` and
    /// does not link.
    ///
    /// # Errors
    ///
    /// [`TowCarryError`] when the slots, the params, or the mass limit refuse the link.
    pub fn attach_tow(
        &mut self,
        seam: &HoverSeam,
        mut params: GrappleParams,
        tug: u32,
        target: u32,
    ) -> Result<(), TowCarryError> {
        params.rotation = rotation_of(seam);
        params.validate().map_err(map_solve)?;
        self.require_live(seam, tug)?;
        self.require_live(seam, target)?;
        if tug == target {
            return Err(TowCarryError::SameHull);
        }
        if self.tows.iter().any(|link| link.tug == tug) || self.tows.iter().any(|link| link.target == target)
        {
            return Err(TowCarryError::AlreadyLinked);
        }
        let target_mass = mass_of(seam, target)?;
        if !(target_mass.is_finite() && target_mass > 0.0) {
            return Err(TowCarryError::BadParams("mass"));
        }
        if !mass_allows(target_mass, params.mass_limit_kg) {
            self.events.push(TowEvent {
                kind: TowEventKind::Break,
                subject: TowSubject::Tow,
                reason: Some(BreakReason::MassGate),
                a: tug,
                b: target,
            });
            return Err(TowCarryError::MassGate {
                target_mass_kg: target_mass,
                mass_limit_kg: params.mass_limit_kg,
            });
        }
        self.tows.push(GrappleLink { tug, target, params });
        self.tows.sort_by_key(|link| (link.tug, link.target));
        self.events.push(TowEvent {
            kind: TowEventKind::Attach,
            subject: TowSubject::Tow,
            reason: None,
            a: tug,
            b: target,
        });
        Ok(())
    }

    /// Release the grapple from `tug` to `target`. Poses stay where the last apply left them.
    ///
    /// # Errors
    ///
    /// [`TowCarryError::NotLinked`] when that pair is not in the book.
    pub fn detach_tow(&mut self, tug: u32, target: u32) -> Result<(), TowCarryError> {
        let Some(index) = self
            .tows
            .iter()
            .position(|link| link.tug == tug && link.target == target)
        else {
            return Err(TowCarryError::NotLinked);
        };
        self.tows.remove(index);
        self.events.push(TowEvent {
            kind: TowEventKind::Detach,
            subject: TowSubject::Tow,
            reason: None,
            a: tug,
            b: target,
        });
        Ok(())
    }

    /// Parent a new cargo pose to `carrier` and return its id.
    ///
    /// The pose is written immediately from the carrier's current body, then again on each apply
    /// while the cargo stays attached.
    ///
    /// # Errors
    ///
    /// [`TowCarryError`] when the carrier is missing or dead, or the offset or yaw is not finite.
    pub fn attach_carry(
        &mut self,
        seam: &HoverSeam,
        carrier: u32,
        local_offset: Vec3,
        local_yaw: f32,
    ) -> Result<u32, TowCarryError> {
        if !finite_vec(local_offset) {
            return Err(TowCarryError::BadInput("offset"));
        }
        if !local_yaw.is_finite() {
            return Err(TowCarryError::BadInput("yaw"));
        }
        self.require_live(seam, carrier)?;
        if self.next_cargo_id == u32::MAX {
            return Err(TowCarryError::BadParams("cargo_id"));
        }
        let id = self.next_cargo_id;
        self.next_cargo_id += 1;
        let rotation = rotation_of(seam);
        let body = seam
            .fleet()
            .get(carrier)
            .ok_or(TowCarryError::UnknownSlot(carrier))?;
        let followed = carry_follow(
            &pose_from_body(body, 1.0, true),
            local_offset,
            local_yaw,
            rotation,
        );
        self.cargo.push(CargoRecord {
            id,
            carrier,
            attached: true,
            local_offset,
            local_yaw,
            pos: followed.pos,
            yaw: followed.yaw,
            velocity: followed.velocity,
            rotation,
        });
        self.cargo.sort_by_key(|record| record.id);
        self.events.push(TowEvent {
            kind: TowEventKind::Attach,
            subject: TowSubject::Cargo,
            reason: None,
            a: carrier,
            b: id,
        });
        Ok(id)
    }

    /// Release cargo `cargo_id`. The last pose and velocity stay on the record.
    ///
    /// # Errors
    ///
    /// [`TowCarryError::NotLinked`] when the id is unknown or already released.
    pub fn detach_carry(&mut self, cargo_id: u32) -> Result<(), TowCarryError> {
        let Some(record) = self.cargo.iter_mut().find(|record| record.id == cargo_id) else {
            return Err(TowCarryError::NotLinked);
        };
        if !record.attached {
            return Err(TowCarryError::NotLinked);
        }
        let carrier = record.carrier;
        record.attached = false;
        self.events.push(TowEvent {
            kind: TowEventKind::Detach,
            subject: TowSubject::Cargo,
            reason: None,
            a: carrier,
            b: cargo_id,
        });
        Ok(())
    }

    /// Mark `slot` dead, break every grapple that uses it, and release cargo it carries.
    ///
    /// Released cargo keeps the pose from the last apply (or from attach, if apply has not run).
    /// A second kill of the same slot is [`TowCarryError::DeadHull`].
    ///
    /// # Errors
    ///
    /// [`TowCarryError::UnknownSlot`] when `slot` is above 1024, or [`TowCarryError::DeadHull`]
    /// when it is already dead.
    pub fn kill_hull(&mut self, slot: u32) -> Result<(), TowCarryError> {
        if slot > 1024 {
            return Err(TowCarryError::UnknownSlot(slot));
        }
        let index = slot as usize;
        if self.dead.get(index).copied() == Some(true) {
            return Err(TowCarryError::DeadHull(slot));
        }
        if self.dead.len() <= index {
            self.dead.resize(index + 1, false);
        }
        self.dead[index] = true;
        let mut kept = Vec::with_capacity(self.tows.len());
        for link in self.tows.drain(..) {
            if link.tug == slot || link.target == slot {
                let reason = if link.tug == slot {
                    BreakReason::CarrierDead
                } else {
                    BreakReason::TargetDead
                };
                self.events.push(TowEvent {
                    kind: TowEventKind::Break,
                    subject: TowSubject::Tow,
                    reason: Some(reason),
                    a: link.tug,
                    b: link.target,
                });
            } else {
                kept.push(link);
            }
        }
        self.tows = kept;
        for record in &mut self.cargo {
            if record.attached && record.carrier == slot {
                record.attached = false;
                self.events.push(TowEvent {
                    kind: TowEventKind::Break,
                    subject: TowSubject::Cargo,
                    reason: Some(BreakReason::CarrierDead),
                    a: slot,
                    b: record.id,
                });
            }
        }
        Ok(())
    }

    /// Project grapples and parent cargo after a seam tick.
    ///
    /// Hulls that are not in a surviving grapple are not written. See the module docs for the
    /// field order. `floor` is sampled at the corrected XZ when a hull is written.
    ///
    /// # Errors
    ///
    /// [`TowCarryError`] when a stored link indexes a missing pose or its params no longer
    /// validate. Poses are left unchanged in that case.
    pub fn apply<S: FloorSampler + ?Sized>(
        &mut self,
        seam: &mut HoverSeam,
        floor: &S,
    ) -> Result<(), TowCarryError> {
        let _span = tracing::trace_span!("detsim_hover_tow.apply").entered();
        let fleet_len = seam.fleet().len();
        self.grow_dead(fleet_len);
        let mut poses = poses_from(self, seam)?;
        let broken = solve_grapple_tick(&mut poses, &mut self.tows).map_err(map_solve)?;
        for item in broken {
            self.events.push(TowEvent {
                kind: TowEventKind::Break,
                subject: TowSubject::Tow,
                reason: Some(item.reason),
                a: item.tug,
                b: item.target,
            });
        }
        let mut dirty = vec![false; poses.len()];
        for link in &self.tows {
            if let Some(flag) = dirty.get_mut(link.tug as usize) {
                *flag = true;
            }
            if let Some(flag) = dirty.get_mut(link.target as usize) {
                *flag = true;
            }
        }
        for (slot, pose) in poses.iter().enumerate() {
            if !dirty[slot] {
                continue;
            }
            let Some(body) = seam.fleet_mut().get_mut(slot as u32) else {
                continue;
            };
            write_body(body, pose, floor);
        }
        for (slot, flag) in dirty.iter().enumerate() {
            if *flag {
                seam.sync_hull_to_seam(slot as u32);
            }
        }
        self.follow_cargo(seam);
        Ok(())
    }

    fn grow_dead(&mut self, fleet_len: usize) {
        if self.dead.len() < fleet_len {
            self.dead.resize(fleet_len, false);
        }
    }

    fn require_live(&self, seam: &HoverSeam, slot: u32) -> Result<(), TowCarryError> {
        if seam.fleet().get(slot).is_none() {
            return Err(TowCarryError::UnknownSlot(slot));
        }
        if self.dead.get(slot as usize).copied() == Some(true) {
            return Err(TowCarryError::DeadHull(slot));
        }
        Ok(())
    }

    fn follow_cargo(&mut self, seam: &HoverSeam) {
        let mut order: Vec<usize> = (0..self.cargo.len())
            .filter(|&i| self.cargo[i].attached)
            .collect();
        order.sort_by_key(|&index| {
            let record = &self.cargo[index];
            (record.carrier, record.id)
        });
        let mut updates = Vec::with_capacity(order.len());
        let mut release = Vec::new();
        for index in order {
            let record = &self.cargo[index];
            let carrier = record.carrier;
            let dead = self.dead.get(carrier as usize).copied().unwrap_or(false);
            let Some(body) = seam.fleet().get(carrier) else {
                release.push(index);
                continue;
            };
            if dead {
                release.push(index);
                continue;
            }
            let followed = carry_follow(
                &pose_from_body(body, 1.0, true),
                record.local_offset,
                record.local_yaw,
                record.rotation,
            );
            updates.push((index, followed.pos, followed.yaw, followed.velocity));
        }
        for (index, pos, yaw, velocity) in updates {
            let record = &mut self.cargo[index];
            record.pos = pos;
            record.yaw = yaw;
            record.velocity = velocity;
        }
        for index in release {
            let record = &mut self.cargo[index];
            if !record.attached {
                continue;
            }
            let carrier = record.carrier;
            let id = record.id;
            record.attached = false;
            self.events.push(TowEvent {
                kind: TowEventKind::Break,
                subject: TowSubject::Cargo,
                reason: Some(BreakReason::CarrierDead),
                a: carrier,
                b: id,
            });
        }
    }
}

impl StateHash for HoverTowCarry {
    /// Links, cargo, dead flags, and the next cargo id. Events are omitted.
    fn hash_into(&self, mix: &mut Mix) {
        mix.u64(u64::from(self.next_cargo_id));
        mix.u64(self.dead.len() as u64);
        for flag in &self.dead {
            flag.hash_into(mix);
        }
        mix.u64(self.tows.len() as u64);
        for link in &self.tows {
            link.hash_into(mix);
        }
        mix.u64(self.cargo.len() as u64);
        for record in &self.cargo {
            record.hash_into(mix);
        }
    }
}

/// `load` refuses cargo ids that are not unique, ascending and below the next id to hand out
/// (`bad_value`): a detach finds a record by its id.
impl DetState for HoverTowCarry {
    const STATE_TAG: [u8; 8] = *b"towcarry";
    const STATE_VERSION: u32 = 1;

    fn save(&self, w: &mut DetWriter) {
        let _span = tracing::trace_span!("detsim_hover_tow.save").entered();
        w.u32(self.next_cargo_id);
        w.length(self.dead.len());
        for flag in &self.dead {
            w.bool(*flag);
        }
        w.length(self.tows.len());
        for link in &self.tows {
            w.u32(link.tug);
            w.u32(link.target);
            link.params.write_state(w);
        }
        w.length(self.cargo.len());
        for record in &self.cargo {
            w.u32(record.id);
            w.u32(record.carrier);
            w.bool(record.attached);
            w.f32(record.local_offset.x);
            w.f32(record.local_offset.y);
            w.f32(record.local_offset.z);
            w.f32(record.local_yaw);
            w.f32(record.pos.x);
            w.f32(record.pos.y);
            w.f32(record.pos.z);
            w.f32(record.yaw);
            w.f32(record.velocity.x);
            w.f32(record.velocity.y);
            w.f32(record.velocity.z);
            w.u8(record.rotation.to_byte());
        }
    }

    fn load(r: &mut DetReader<'_>) -> Result<Self, DetStateError> {
        let next_cargo_id = r.u32()?;
        let dead_len = r.length()?;
        let mut dead = Vec::with_capacity(dead_len.min(64));
        for _ in 0..dead_len {
            dead.push(r.bool()?);
        }
        let tow_len = r.length()?;
        let mut tows = Vec::with_capacity(tow_len.min(64));
        for _ in 0..tow_len {
            let tug = r.u32()?;
            let target = r.u32()?;
            let params = GrappleParams::read_state(r)?;
            tows.push(GrappleLink { tug, target, params });
        }
        let cargo_len = r.length()?;
        let mut cargo = Vec::with_capacity(cargo_len.min(64));
        for _ in 0..cargo_len {
            let id = r.u32()?;
            let carrier = r.u32()?;
            let attached = r.bool()?;
            let local_offset = Vec3::new(r.f32()?, r.f32()?, r.f32()?);
            let local_yaw = r.f32()?;
            let pos = Vec3::new(r.f32()?, r.f32()?, r.f32()?);
            let yaw = r.f32()?;
            let velocity = Vec3::new(r.f32()?, r.f32()?, r.f32()?);
            let rotation = GrappleRotation::from_byte(r.u8()?)?;
            cargo.push(CargoRecord {
                id,
                carrier,
                attached,
                local_offset,
                local_yaw,
                pos,
                yaw,
                velocity,
                rotation,
            });
        }
        let ascending = cargo.windows(2).all(|pair| pair[0].id < pair[1].id);
        if !ascending || cargo.last().is_some_and(|record| record.id >= next_cargo_id) {
            return Err(DetStateError::bad_value(
                "tow book cargo ids are not ascending below the next id",
            ));
        }
        Ok(Self {
            tows,
            cargo,
            dead,
            events: Vec::new(),
            next_cargo_id,
        })
    }
}

fn rotation_of(seam: &HoverSeam) -> GrappleRotation {
    match seam.rotation_mode() {
        HoverRotationMode::FullAttitude => GrappleRotation::FullAttitude,
        HoverRotationMode::YawOnly => GrappleRotation::YawOnly,
    }
}

fn mass_of(seam: &HoverSeam, slot: u32) -> Result<f32, TowCarryError> {
    let hull = seam
        .fleet()
        .hull_of(slot)
        .ok_or(TowCarryError::UnknownSlot(slot))?;
    seam.hull_shapes()
        .get(hull as usize)
        .map(|shape| shape.mass_kg)
        .ok_or(TowCarryError::UnknownSlot(slot))
}

fn map_solve(err: GrappleError) -> TowCarryError {
    match err {
        GrappleError::BadIndex { tug, target, len } => {
            let slot = if tug >= len { tug } else { target };
            TowCarryError::UnknownSlot(slot)
        }
        GrappleError::SameBody => TowCarryError::SameHull,
        GrappleError::BadParams(field) => TowCarryError::BadParams(field),
    }
}

fn poses_from(book: &HoverTowCarry, seam: &HoverSeam) -> Result<Vec<GrapplePose>, TowCarryError> {
    let mut poses = Vec::with_capacity(seam.fleet().len());
    for slot in 0..seam.fleet().len() {
        let slot_u = slot as u32;
        let body = seam
            .fleet()
            .get(slot_u)
            .ok_or(TowCarryError::UnknownSlot(slot_u))?;
        let mass = mass_of(seam, slot_u)?;
        let alive = book.dead.get(slot).copied() != Some(true);
        poses.push(pose_from_body(body, mass, alive));
    }
    Ok(poses)
}

fn pose_from_body(body: &HoverBody, mass_kg: f32, alive: bool) -> GrapplePose {
    GrapplePose {
        pos: Vec3::new(body.pos[0], body.pos[1], body.pos[2]),
        yaw: body.state.yaw,
        cushion_pitch: body.state.cushion_pitch,
        roll: body.state.roll,
        velocity: Vec3::new(
            body.state.velocity[0],
            body.state.vertical_vel,
            body.state.velocity[2],
        ),
        yaw_rate: body.state.yaw_rate,
        cushion_pitch_rate: body.state.cushion_pitch_rate,
        roll_rate: body.state.roll_rate,
        mass_kg,
        alive,
    }
}

fn write_body<S: FloorSampler + ?Sized>(body: &mut HoverBody, pose: &GrapplePose, floor: &S) {
    body.pos = [pose.pos.x, pose.pos.y, pose.pos.z];
    body.state.yaw = pose.yaw;
    body.state.cushion_pitch = pose.cushion_pitch;
    body.state.roll = pose.roll;
    body.state.velocity = [pose.velocity.x, pose.velocity.y, pose.velocity.z];
    body.state.vertical_vel = pose.velocity.y;
    body.state.yaw_rate = pose.yaw_rate;
    body.state.cushion_pitch_rate = pose.cushion_pitch_rate;
    body.state.roll_rate = pose.roll_rate;
    let sampled = floor.floor(body.pos[0], body.pos[2]);
    body.state.altitude = body.pos[1] - sampled;
}

fn finite_vec(v: Vec3) -> bool {
    v.x.is_finite() && v.y.is_finite() && v.z.is_finite()
}

#[cfg(test)]
mod load_tests {
    use super::*;
    use crate::state::{DetReadLimits, from_bytes, to_bytes};

    fn cargo(id: u32) -> CargoRecord {
        CargoRecord {
            id,
            carrier: 0,
            attached: true,
            local_offset: Vec3::ZERO,
            local_yaw: 0.0,
            pos: Vec3::ZERO,
            yaw: 0.0,
            velocity: Vec3::ZERO,
            rotation: GrappleRotation::YawOnly,
        }
    }

    /// Cargo ids are unique, ascending and below the next id to hand out. A book that breaks this
    /// would give a second record an id already in use, which a detach could then not reach.
    #[test]
    fn a_book_with_a_reused_cargo_id_is_refused() {
        for (ids, next_cargo_id, ok) in [
            (&[][..], 0, true),
            (&[0, 1, 5], 6, true),
            (&[0], 0, false),
            (&[3], 2, false),
            (&[2, 2], 3, false),
            (&[2, 1], 3, false),
        ] {
            let book = HoverTowCarry {
                cargo: ids.iter().copied().map(cargo).collect(),
                next_cargo_id,
                ..HoverTowCarry::default()
            };
            let bytes = to_bytes(&book).expect("save");
            let loaded = from_bytes::<HoverTowCarry>(&bytes, DetReadLimits::DEFAULT);
            match loaded {
                Ok(loaded) => assert!(ok && loaded == book, "{ids:?} next {next_cargo_id}"),
                Err(err) => assert!(!ok && err.code() == "bad_value", "{ids:?}: {err}"),
            }
        }
    }
}
