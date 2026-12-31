// SPDX-License-Identifier: MPL-2.0
//! Sewing: the stitches of a garment close without gravity, then gravity comes on and the cloth
//! settles. Settled pieces can be frozen while another one is sewn again.
//!
//! A stitch between two pieces that hang apart is a long spring with a rest length near 0; released
//! at once it would throw the pieces together. While it closes, each stitch gets a rest length a fixed
//! distance per step below its present length, so pieces approach at a bounded speed whatever the gap,
//! and heavy drag takes the swing out. The method is a rest-length ramp on the solver's own distance
//! constraint.

use regia_core::math::Vec3;

use super::{ClothError, ClothParticle, ClothSolver, DistanceConstraint};

/// Closing speed of a seam in m/s.
const CLOSING_SPEED: f32 = 0.2;
/// Compliance of a stitch that closes, in m/N: soft enough that a piece held up elsewhere is pulled,
/// not torn along.
const CLOSING_COMPLIANCE: f32 = 1e-4;
/// Widest gap in meters at which the seams count as closed.
const CLOSED_GAP: f32 = 5e-4;
/// Drag on top of the garment's own while seams close, in 1/s.
const CLOSING_DAMPING: f32 = 5.0;
/// Drag on top of the garment's own while it settles, in 1/s.
const SETTLING_DAMPING: f32 = 2.0;
/// Fastest particle in m/s of a garment at rest.
const REST_SPEED: f32 = 0.02;
/// Fixed steps in a row below [`REST_SPEED`] that end the settling.
const REST_STEPS: u32 = 30;

/// How far sewing has come.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SewPhase {
    /// The seams close, without gravity.
    Closing,
    /// The seams are closed, gravity is on and the cloth comes to rest.
    Settling,
    /// The cloth is at rest.
    Settled,
}

impl SewPhase {
    /// Lowercase name for the agent protocol.
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::Closing => "closing",
            Self::Settling => "settling",
            Self::Settled => "settled",
        }
    }
}

/// What sewing did up to now.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SewReport {
    /// The present phase. A seam that something blocks keeps it at [`SewPhase::Closing`].
    pub phase: SewPhase,
    /// Widest opening of a seam past its rest length, in meters.
    pub gap_m: f32,
    /// Stitches that are sewn.
    pub stitches: usize,
}

#[derive(Debug, Clone, Copy)]
struct Seam {
    /// Index of the stitch among the distance constraints.
    link: usize,
    rest: f32,
    compliance: f32,
}

/// A garment that is being sewn.
#[derive(Debug, Clone)]
pub(super) struct SewState {
    phase: SewPhase,
    seams: Vec<Seam>,
    /// Steps in a row at rest.
    quiet: u32,
}

/// Length of a stitch, or `None` when both of its ends are held and it cannot close.
fn open_length(link: &DistanceConstraint, particles: &[ClothParticle]) -> Option<f32> {
    let (a, b) = (&particles[link.a], &particles[link.b]);
    (a.inv_mass > 0.0 || b.inv_mass > 0.0).then(|| a.position.distance(b.position))
}

impl SewState {
    /// Whether gravity acts.
    pub fn gravity(&self) -> bool {
        self.phase != SewPhase::Closing
    }

    /// Drag on top of the garment's own, in 1/s.
    pub fn damping(&self) -> f32 {
        match self.phase {
            SewPhase::Closing => CLOSING_DAMPING,
            SewPhase::Settling => SETTLING_DAMPING,
            SewPhase::Settled => 0.0,
        }
    }

    fn gap(&self, links: &[DistanceConstraint], particles: &[ClothParticle]) -> f32 {
        self.seams
            .iter()
            .filter_map(|seam| Some(open_length(&links[seam.link], particles)? - seam.rest))
            .fold(0.0, f32::max)
    }

    /// Gives the stitches the lengths they are to reach in a fixed step of `step` seconds.
    pub fn before_step(&self, links: &mut [DistanceConstraint], particles: &[ClothParticle], step: f32) {
        if self.phase != SewPhase::Closing {
            return;
        }
        for seam in &self.seams {
            let link = &mut links[seam.link];
            let length = open_length(link, particles).unwrap_or(seam.rest);
            link.rest = (length - CLOSING_SPEED * step).max(seam.rest);
        }
    }

    /// Sweeps the stitches once more, after the sheets. The sweep that comes last holds best, so what the
    /// iterations leave open shows as a little stretch in the cloth and not as a gap in the seam.
    pub fn tighten(&self, particles: &mut [ClothParticle], links: &mut [DistanceConstraint], inv_h2: f32) {
        for seam in &self.seams {
            let link = std::slice::from_mut(&mut links[seam.link]);
            super::solve_distances(particles, link, inv_h2, f32::INFINITY);
        }
    }

    /// Moves on to the next phase when this one is over. Returns whether gravity came on.
    pub fn after_step(&mut self, links: &mut [DistanceConstraint], particles: &[ClothParticle]) -> bool {
        match self.phase {
            SewPhase::Closing => {
                let closed = self.gap(links, particles) <= CLOSED_GAP;
                if closed {
                    self.phase = SewPhase::Settling;
                    self.release(links);
                }
                closed
            }
            SewPhase::Settling => {
                let still = particles
                    .iter()
                    .all(|p| p.inv_mass == 0.0 || p.velocity.length_squared() < REST_SPEED * REST_SPEED);
                self.quiet = if still { self.quiet + 1 } else { 0 };
                if self.quiet >= REST_STEPS {
                    self.phase = SewPhase::Settled;
                }
                false
            }
            SewPhase::Settled => false,
        }
    }

    /// Puts the authored values back on the stitches.
    fn release(&self, links: &mut [DistanceConstraint]) {
        for seam in &self.seams {
            links[seam.link].rest = seam.rest;
            links[seam.link].compliance = seam.compliance;
        }
    }

    /// Writes what the next step depends on into a state digest.
    pub fn encode(&self, links: &[DistanceConstraint], write: &mut impl FnMut(&[u8])) {
        write(self.phase.name().as_bytes());
        write(&self.quiet.to_le_bytes());
        for seam in &self.seams {
            write(&(seam.link as u64).to_le_bytes());
            write(&links[seam.link].rest.to_bits().to_le_bytes());
        }
    }
}

impl ClothSolver {
    /// Sews the stitches from where the pieces are now: they close without gravity, then gravity comes
    /// on. Starts over when sewing already runs.
    ///
    /// # Errors
    /// [`ClothError::NoSeams`] when no stitch has an end that can move; sewing that ran has ended then.
    pub fn sew(&mut self) -> Result<(), ClothError> {
        let running = self.sew.take();
        if let Some(sew) = &running {
            sew.release(&mut self.distance);
        }
        let mut seams = Vec::new();
        for (link, c) in self.distance.iter().enumerate() {
            if !c.tears && c.compliance < super::MEASURED_ONLY && open_length(c, &self.particles).is_some() {
                seams.push(Seam {
                    link,
                    rest: c.rest,
                    compliance: c.compliance,
                });
            }
        }
        if seams.is_empty() {
            self.tethers_valid = false;
            return Err(ClothError::NoSeams);
        }
        for seam in &seams {
            let link = &mut self.distance[seam.link];
            link.compliance = CLOSING_COMPLIANCE;
            // The tethers take the open length, so that they do not pull the pieces together at once.
            link.rest = open_length(link, &self.particles).map_or(seam.rest, |length| length.max(seam.rest));
        }
        self.tethers_valid = false;
        self.sew = Some(Box::new(SewState {
            phase: SewPhase::Closing,
            seams,
            quiet: 0,
        }));
        Ok(())
    }

    /// How far sewing has come; `None` when [`Self::sew`] was not called.
    #[must_use]
    pub fn sew_report(&self) -> Option<SewReport> {
        let sew = self.sew.as_deref()?;
        Some(SewReport {
            phase: sew.phase,
            gap_m: sew.gap(&self.distance, &self.particles),
            stitches: sew.seams.len(),
        })
    }

    /// Ends sewing where it is: gravity acts and the stitches have their own length and stiffness.
    pub fn stop_sewing(&mut self) {
        if let Some(sew) = self.sew.take() {
            sew.release(&mut self.distance);
            self.tethers_valid = false;
        }
    }

    /// Holds `particles` where they are, with infinite mass: nothing moves them, other cloth collides
    /// with them and hangs on them. A particle that is frozen already stays so.
    ///
    /// # Errors
    /// [`ClothError::ParticleOutOfRange`]; nothing changes then.
    pub fn freeze(&mut self, particles: &[usize]) -> Result<(), ClothError> {
        for &index in particles {
            self.check_particle(index)?;
        }
        self.frozen.resize(self.particles.len(), None);
        for &index in particles {
            let p = &mut self.particles[index];
            if self.frozen[index].is_none() {
                self.frozen[index] = Some(p.inv_mass);
                p.inv_mass = 0.0;
                p.velocity = Vec3::ZERO;
            }
        }
        self.tethers_valid = false;
        Ok(())
    }

    /// Gives frozen `particles` their mass back; they start at rest. Others are left alone.
    ///
    /// # Errors
    /// [`ClothError::ParticleOutOfRange`]; nothing changes then.
    pub fn thaw(&mut self, particles: &[usize]) -> Result<(), ClothError> {
        for &index in particles {
            self.check_particle(index)?;
        }
        for &index in particles {
            if let Some(inv_mass) = self.frozen.get_mut(index).and_then(Option::take) {
                self.particles[index].inv_mass = inv_mass;
            }
        }
        if self.frozen.iter().all(Option::is_none) {
            self.frozen.clear();
        }
        self.tethers_valid = false;
        Ok(())
    }

    /// Thaws every frozen particle.
    pub(super) fn thaw_all(&mut self) {
        for (particle, held) in self.particles.iter_mut().zip(self.frozen.drain(..)) {
            if let Some(inv_mass) = held {
                particle.inv_mass = inv_mass;
                self.tethers_valid = false;
            }
        }
    }

    /// Whether [`Self::freeze`] holds particle `index`.
    #[must_use]
    pub fn is_frozen(&self, index: usize) -> bool {
        self.frozen.get(index).is_some_and(Option::is_some)
    }

    /// Writes the inverse mass of particle `index`; a frozen one takes it when it thaws.
    pub(super) fn put_inv_mass(&mut self, index: usize, inv_mass: f32) {
        if let Some(Some(held)) = self.frozen.get_mut(index) {
            *held = inv_mass;
            return;
        }
        let particle = &mut self.particles[index];
        particle.inv_mass = inv_mass;
        if inv_mass == 0.0 {
            particle.velocity = Vec3::ZERO;
        }
    }

    /// The inverse mass of particle `index` when it is not frozen.
    pub(super) fn free_inv_mass(&self, index: usize) -> f32 {
        self.frozen
            .get(index)
            .copied()
            .flatten()
            .unwrap_or(self.particles[index].inv_mass)
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::super::ClothConfig;
    use super::*;

    /// A hanging chain of three particles; the first is pinned.
    fn chain() -> ClothSolver {
        let mut solver = ClothSolver::new(ClothConfig::default()).unwrap();
        for (y, inv_mass) in [(0.0, 0.0), (-0.1, 20.0), (-0.2, 40.0)] {
            solver.add_particle(Vec3::new(0.0, y, 0.0), inv_mass).unwrap();
        }
        solver.add_distance(0, 1, 0.0).unwrap();
        solver.add_distance(1, 2, 0.0).unwrap();
        solver
    }

    #[test]
    fn a_frozen_particle_holds_and_gets_its_mass_back() {
        let mut solver = chain();
        let untouched = solver.state_digest();
        solver.freeze(&[0, 2]).unwrap();
        // Freezing twice must not take the infinite mass for its own.
        solver.freeze(&[2]).unwrap();
        assert_ne!(solver.state_digest(), untouched);
        let held = solver.particles()[2].position;
        for _ in 0..30 {
            solver.step(1.0 / 60.0).unwrap();
        }
        assert_eq!(solver.particles()[2].position, held);
        assert!(solver.is_frozen(2) && !solver.is_frozen(1));
        // A mass set meanwhile is the one it thaws with.
        solver.set_inv_mass(2, 25.0).unwrap();
        assert_eq!(solver.particles()[2].inv_mass.to_bits(), 0.0f32.to_bits());
        solver.thaw(&[0, 1, 2]).unwrap();
        let masses: Vec<f32> = solver.particles().iter().map(|p| p.inv_mass).collect();
        assert_eq!(masses, [0.0, 20.0, 25.0]);
        assert!((0..3).all(|i| !solver.is_frozen(i)));
    }

    #[test]
    fn a_bad_index_freezes_nothing() {
        let mut solver = chain();
        let untouched = solver.state_digest();
        assert_eq!(
            solver.freeze(&[1, 9]).unwrap_err().code(),
            solver.thaw(&[9]).unwrap_err().code()
        );
        assert_eq!(solver.state_digest(), untouched);
    }

    #[test]
    fn cloth_without_stitches_has_no_seams() {
        let mut solver = chain();
        let untouched = solver.state_digest();
        assert_eq!(solver.sew().unwrap_err().code(), "cloth_sew_no_seams");
        assert!(solver.sew_report().is_none());
        assert_eq!(solver.state_digest(), untouched);
    }
}
