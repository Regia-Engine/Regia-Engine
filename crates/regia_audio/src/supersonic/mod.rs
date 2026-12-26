// SPDX-License-Identifier: MPL-2.0
//! Supersonic Doppler, retarded-time propagation, N-wave double sonic booms, and kilometer-scale
//! ISO 9613-1 air absorption (`docs/specs/16-audio.md` § 3h, ADR-15929).
//!
//! # Model overview
//!
//! Standard spatial audio ([`crate::spatialize`]) clamps radial speeds below the speed of sound.
//! Entities carrying [`AudioSupersonic`] opt into causal retarded-time propagation:
//!
//! 1. **Retarded time**: sound heard at reception time `t` left the source at earlier emission
//!    time(s) `tau <= t` solving `t - tau = ||x_l(t) - x_s(tau)|| / c` over the source's recorded
//!    trajectory history ([`TrajectoryHistory`], [`solve_retarded_roots`]).
//! 2. **Supersonic Mach cone & time reversal**: ahead of a supersonic source's Mach cone no causal
//!    root exists, so the source is completely silent. Inside the cone two arrivals exist: a
//!    forward-playing receding branch (`d(tau)/dt > 0`) and a time-reversed approaching branch
//!    (`d(tau)/dt < 0`) where later emissions arrive before earlier ones.
//! 3. **N-wave double sonic booms**: crossing a Mach cone caustic fires a [`SonicBoomEvent`] and
//!    synthesizes a click-free, zero-DC N-wave boom ([`n_wave_pressure`]) whose nose and tail
//!    shocks are separated by `body_length_m / speed_mps` and scaled by Whitham far-field
//!    overpressure ([`whitham_overpressure_pa`]).
//! 4. **Kilometer-scale air absorption**: ISO 9613-1:1993 atmospheric attenuation
//!    ([`iso9613_attenuation_db_per_m`]) rendered via a 4-pole cascaded low-pass so multi-kilometer
//!    arrivals retain low frequencies while rolling off high frequencies smoothly.
//! 5. **Far silent flashes**: stationary or decelerating distant sources obey the exact same
//!    causal equation without special cases — silent until `R / c` (or the earlier supersonic leg's
//!    Mach cone) reaches the listener.

mod atmosphere;
mod boom;
mod retarded;
mod sound;
mod system;

pub use atmosphere::{
    AtmosphereConditions, air_absorption_db, iso9613_attenuation_db_per_m, iso9613_filter_cutoffs,
    iso9613_frequency_for_loss_db, medium_absorption_scale,
};
pub use boom::{
    BOOM_REFERENCE_PA, MIN_SHOCK_GAP_SECS, SonicBoomEvent, n_wave_pressure, shock_rise_time_secs,
    whitham_overpressure_pa,
};
pub use retarded::{
    CausticCrossing, MAX_RETARDED_ARRIVALS, MAX_SUPERSONIC_DOPPLER_RATE, MIN_SUPERSONIC_DOPPLER_RATE,
    MachConeState, RetardedRoot, TrajectoryHistory, TrajectorySample, analytic_mach_cone,
    find_history_caustics, solve_retarded_roots, sphere_arrival_time,
};
pub use system::{
    AnalyticArrivalInput, AudioSupersonic, MAX_SUPERSONIC_TRACKED_SPEED, RetardedArrival, SupersonicQuery,
    SupersonicSyncState, SupersonicUpdate, audio_supersonic_sync, send_sonic_booms,
};

pub(crate) use system::SupersonicState;
