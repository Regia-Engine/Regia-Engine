// SPDX-License-Identifier: MPL-2.0
//! Canonical raw-bits snapshot codec ([`DetState`]) for [`SeatCarrierState`] and [`EjectedBody`]
//! (ADR-15582).

use crate::linalg::{Quaternion, Vec3};
use crate::mount::MountState;
use crate::query::floor::FloorKind;
use crate::state::{DetReader, DetState, DetStateError, DetWriter};

use super::carrier::{SeatCarrierState, SeatPhase, SeatSlotState, validate_carrier_state};
use super::def::{CarrierId, MAX_EJECTEES_PER_CARRIER, MAX_SEATS_PER_CARRIER, OccupantId};
use super::eject::{EjectedBody, EjecteePhase, LandingInfo};

impl DetState for OccupantId {
    const STATE_TAG: [u8; 8] = *b"seatocc\0";
    const STATE_VERSION: u32 = 1;

    fn save(&self, w: &mut DetWriter) {
        w.u64(self.0);
    }

    fn load(r: &mut DetReader<'_>) -> Result<Self, DetStateError> {
        Ok(Self(r.u64()?))
    }
}

impl DetState for CarrierId {
    const STATE_TAG: [u8; 8] = *b"seatcar\0";
    const STATE_VERSION: u32 = 1;

    fn save(&self, w: &mut DetWriter) {
        w.u64(self.0);
    }

    fn load(r: &mut DetReader<'_>) -> Result<Self, DetStateError> {
        Ok(Self(r.u64()?))
    }
}

impl DetState for LandingInfo {
    const STATE_TAG: [u8; 8] = *b"seatlnd\0";
    const STATE_VERSION: u32 = 1;

    fn save(&self, w: &mut DetWriter) {
        w.f32(self.impact_speed);
        w.f32(self.damage);
        w.f32(self.floor_height);
        self.floor_normal.save(w);
        self.floor_kind.save(w);
        w.u32(self.airborne_ticks);
    }

    fn load(r: &mut DetReader<'_>) -> Result<Self, DetStateError> {
        let info = Self {
            impact_speed: r.f32()?,
            damage: r.f32()?,
            floor_height: r.f32()?,
            floor_normal: Vec3::load(r)?,
            floor_kind: FloorKind::load(r)?,
            airborne_ticks: r.u32()?,
        };
        if !info.impact_speed.is_finite()
            || info.impact_speed < 0.0
            || !info.damage.is_finite()
            || info.damage < 0.0
            || !info.floor_height.is_finite()
            || !info.floor_normal.is_finite()
        {
            return Err(DetStateError::bad_value(
                "landing info holds a non-finite or negative field",
            ));
        }
        Ok(info)
    }
}

impl DetState for EjectedBody {
    const STATE_TAG: [u8; 8] = *b"seatej\0\0";
    const STATE_VERSION: u32 = 1;

    fn save(&self, w: &mut DetWriter) {
        self.occupant.save(w);
        self.carrier_id.save(w);
        w.u16(self.seat_index);
        self.position.save(w);
        self.velocity.save(w);
        self.rotation.save(w);
        w.u32(self.airborne_ticks);
        w.f32(self.peak_y);
        match self.phase {
            EjecteePhase::Airborne => w.u8(0),
            EjecteePhase::Landed(info) => {
                w.u8(1);
                info.save(w);
            }
        }
    }

    fn load(r: &mut DetReader<'_>) -> Result<Self, DetStateError> {
        let occupant = OccupantId::load(r)?;
        let carrier_id = CarrierId::load(r)?;
        let seat_index = r.u16()?;
        let position = Vec3::load(r)?;
        let velocity = Vec3::load(r)?;
        let rotation = Quaternion::load(r)?;
        let airborne_ticks = r.u32()?;
        let peak_y = r.f32()?;
        let phase = match r.u8()? {
            0 => EjecteePhase::Airborne,
            1 => EjecteePhase::Landed(LandingInfo::load(r)?),
            tag => {
                return Err(DetStateError::BadValue {
                    detail: format!("invalid EjecteePhase tag {tag}"),
                });
            }
        };
        if !position.is_finite()
            || !velocity.is_finite()
            || !rotation.v.is_finite()
            || !rotation.s.is_finite()
            || !peak_y.is_finite()
        {
            return Err(DetStateError::bad_value("ejected body holds a non-finite field"));
        }
        Ok(Self {
            occupant,
            carrier_id,
            seat_index,
            position,
            velocity,
            rotation,
            airborne_ticks,
            peak_y,
            phase,
        })
    }
}

impl DetState for SeatSlotState {
    const STATE_TAG: [u8; 8] = *b"seatslt\0";
    const STATE_VERSION: u32 = 1;

    fn save(&self, w: &mut DetWriter) {
        match self.occupant {
            None => w.u8(0),
            Some(id) => {
                w.u8(1);
                id.save(w);
            }
        }
        w.u16(self.team);
        w.u32(self.role_bits);
        w.f32(self.mass);
        match self.phase {
            SeatPhase::Empty => w.u8(0),
            SeatPhase::Boarding { remaining_ticks } => {
                w.u8(1);
                w.u32(remaining_ticks);
            }
            SeatPhase::Seated => w.u8(2),
            SeatPhase::Leaving { remaining_ticks } => {
                w.u8(3);
                w.u32(remaining_ticks);
            }
        }
        self.mount_state.save(w);
        w.bool(self.enabled);
    }

    fn load(r: &mut DetReader<'_>) -> Result<Self, DetStateError> {
        let occupant = match r.u8()? {
            0 => None,
            1 => Some(OccupantId::load(r)?),
            tag => {
                return Err(DetStateError::BadValue {
                    detail: format!("invalid occupant presence tag {tag}"),
                });
            }
        };
        let team = r.u16()?;
        let role_bits = r.u32()?;
        let mass = r.f32()?;
        let phase = match r.u8()? {
            0 => SeatPhase::Empty,
            1 => SeatPhase::Boarding {
                remaining_ticks: r.u32()?,
            },
            2 => SeatPhase::Seated,
            3 => SeatPhase::Leaving {
                remaining_ticks: r.u32()?,
            },
            tag => {
                return Err(DetStateError::BadValue {
                    detail: format!("invalid SeatPhase tag {tag}"),
                });
            }
        };
        let mount_state = MountState::load(r)?;
        let enabled = r.bool()?;
        if !mass.is_finite() || mass < 0.0 {
            return Err(DetStateError::bad_value("seat slot mass must be finite >= 0"));
        }
        Ok(Self {
            occupant,
            team,
            role_bits,
            mass,
            phase,
            mount_state,
            enabled,
        })
    }
}

impl DetState for SeatCarrierState {
    const STATE_TAG: [u8; 8] = *b"RGSEAT01";
    const STATE_VERSION: u32 = 1;

    fn save(&self, w: &mut DetWriter) {
        self.carrier_id.save(w);
        w.u64(self.config_fingerprint);
        w.u64(self.tick);
        w.u16(self.team);
        w.bool(self.destroyed);
        w.bool(self.abandoned);
        w.u32(self.seats.len() as u32);
        for slot in &self.seats {
            slot.save(w);
        }
        w.u32(self.ejectees.len() as u32);
        for ej in &self.ejectees {
            ej.save(w);
        }
    }

    fn load(r: &mut DetReader<'_>) -> Result<Self, DetStateError> {
        let carrier_id = CarrierId::load(r)?;
        let config_fingerprint = r.u64()?;
        let tick = r.u64()?;
        let team = r.u16()?;
        let destroyed = r.bool()?;
        let abandoned = r.bool()?;

        let seat_len = r.u32()? as usize;
        if seat_len == 0 || seat_len > MAX_SEATS_PER_CARRIER {
            return Err(DetStateError::BadValue {
                detail: format!("seat count {seat_len} outside 1..={MAX_SEATS_PER_CARRIER}"),
            });
        }
        let mut seats = Vec::with_capacity(seat_len);
        for _ in 0..seat_len {
            seats.push(SeatSlotState::load(r)?);
        }

        let ejectee_len = r.u32()? as usize;
        if ejectee_len > MAX_EJECTEES_PER_CARRIER {
            return Err(DetStateError::BadValue {
                detail: format!("ejectee count {ejectee_len} exceeds {MAX_EJECTEES_PER_CARRIER}"),
            });
        }
        let mut ejectees = Vec::with_capacity(ejectee_len);
        for _ in 0..ejectee_len {
            ejectees.push(EjectedBody::load(r)?);
        }

        let state = Self {
            carrier_id,
            config_fingerprint,
            tick,
            team,
            destroyed,
            abandoned,
            seats,
            ejectees,
        };
        validate_carrier_state(&state).map_err(|e| DetStateError::BadValue {
            detail: e.to_string(),
        })?;
        Ok(state)
    }
}
