// SPDX-License-Identifier: MPL-2.0
//! Saving, loading and hashing a frame.
//!
//! Layout, version 1, in this order: substeps and iterations (`u8` each); the anchor (three
//! `i32`); the step count (`u64`); the fitted rotation; per-node sequences of positions,
//! velocities, masses, forces and built offsets (`f32`) and of friction limits (`f64`); the
//! pinned, slid and released flags as bit sets; the beams (end nodes as `u16`, the five `f32`
//! constants, built length, rest length and hardening strain as `f64`, then the broken flag); the
//! break log (`u64` step, `u8` substep, `u16` beam). The solver's working storage is not saved: it
//! is rebuilt from the beams on load.

use super::{Beam, BreakEvent, FrameParts, MAX_BEAMS, MAX_NODES, NodeBeamFrame, SolverConfig};
use crate::hash::{Mix, StateHash};
use crate::state::{DetReader, DetState, DetStateError, DetWriter};
use crate::{Quaternion, Vec3};

impl StateHash for NodeBeamFrame {
    fn hash_into(&self, mix: &mut Mix) {
        self.config.substeps.hash_into(mix);
        self.config.iterations.hash_into(mix);
        self.anchor.hash_into(mix);
        self.step_count.hash_into(mix);
        self.rotation.hash_into(mix);
        self.positions.hash_into(mix);
        self.velocities.hash_into(mix);
        self.masses.hash_into(mix);
        self.pinned.hash_into(mix);
        self.forces.hash_into(mix);
        self.rest_offsets.hash_into(mix);
        self.slid.hash_into(mix);
        self.released.hash_into(mix);
        self.friction_limit.hash_into(mix);
        mix.u64(self.beams.len() as u64);
        for beam in &self.beams {
            beam.a.hash_into(mix);
            beam.b.hash_into(mix);
            beam.stiffness.hash_into(mix);
            beam.damping.hash_into(mix);
            beam.yield_strain.hash_into(mix);
            beam.hardening.hash_into(mix);
            beam.break_strain.hash_into(mix);
            beam.built_length.hash_into(mix);
            beam.rest_length.hash_into(mix);
            beam.hardening_strain.hash_into(mix);
            beam.broken.hash_into(mix);
        }
        mix.u64(self.break_log.len() as u64);
        for event in &self.break_log {
            event.step.hash_into(mix);
            event.substep.hash_into(mix);
            event.beam.hash_into(mix);
        }
    }
}

fn bad(detail: &'static str) -> DetStateError {
    DetStateError::bad_value(detail)
}

/// Checks loaded parts the way [`NodeBeamFrame::new`] checks a description, plus the ranges of the
/// values only a saved frame has.
fn check(parts: &FrameParts) -> Result<(), &'static str> {
    let nodes = parts.positions.len();
    if nodes == 0 || nodes > MAX_NODES {
        return Err("node count outside the budget");
    }
    if parts.beams.len() > MAX_BEAMS {
        return Err("beam count outside the budget");
    }
    if parts.config.check().is_err() {
        return Err("substeps or iterations outside their range");
    }
    let lengths = [
        parts.velocities.len(),
        parts.masses.len(),
        parts.pinned.len(),
        parts.forces.len(),
        parts.rest_offsets.len(),
        parts.slid.len(),
        parts.released.len(),
        parts.friction_limit.len(),
    ];
    if lengths.iter().any(|&len| len != nodes) {
        return Err("per-node arrays differ in length");
    }
    let vectors = [
        &parts.positions,
        &parts.velocities,
        &parts.forces,
        &parts.rest_offsets,
    ];
    if vectors.iter().any(|list| list.iter().any(|v| !v.is_finite())) {
        return Err("a node vector is not finite");
    }
    if parts.masses.iter().any(|mass| !mass.is_finite() || *mass <= 0.0) {
        return Err("a node mass is not above zero");
    }
    if parts.friction_limit.iter().any(|limit| !limit.is_finite()) {
        return Err("a friction limit is not finite");
    }
    if !(parts.rotation.v.is_finite() && parts.rotation.s.is_finite()) {
        return Err("the rotation is not finite");
    }
    for beam in &parts.beams {
        let ends_ok = beam.a != beam.b && usize::from(beam.a) < nodes && usize::from(beam.b) < nodes;
        let rates_ok = beam.stiffness.is_finite()
            && beam.stiffness > 0.0
            && beam.damping.is_finite()
            && beam.damping >= 0.0
            && beam.yield_strain >= 0.0
            && beam.hardening.is_finite()
            && beam.hardening >= 0.0
            && beam.break_strain > 0.0;
        let state_ok = beam.built_length.is_finite()
            && beam.built_length > 0.0
            && beam.rest_length.is_finite()
            && beam.rest_length > 0.0
            && beam.hardening_strain.is_finite()
            && beam.hardening_strain >= 0.0;
        if !(ends_ok && rates_ok && state_ok) {
            return Err("a beam has a value outside its range");
        }
    }
    // Every broken beam is in the log once, and the log is in the order beams break: by step, then
    // substep, then beam index.
    if parts.break_log.len() != parts.beams.iter().filter(|beam| beam.broken).count() {
        return Err("the break log does not match the broken beams");
    }
    let mut seen = [false; MAX_BEAMS];
    let mut last = None;
    for event in &parts.break_log {
        let beam = usize::from(event.beam);
        let when = Some((event.step, event.substep, event.beam));
        let known = parts.beams.get(beam).is_some_and(|beam| beam.broken);
        let in_time = event.step < parts.step_count && event.substep < parts.config.substeps;
        if !known || seen[beam] || when <= last || !in_time {
            return Err("the break log does not match the broken beams");
        }
        seen[beam] = true;
        last = when;
    }
    Ok(())
}

impl DetState for NodeBeamFrame {
    const STATE_TAG: [u8; 8] = *b"nodebeam";
    const STATE_VERSION: u32 = 1;

    fn save(&self, w: &mut DetWriter) {
        w.u8(self.config.substeps);
        w.u8(self.config.iterations);
        for axis in self.anchor {
            w.i32(axis);
        }
        w.u64(self.step_count);
        self.rotation.save(w);
        w.seq(&self.positions, |w, v| v.save(w));
        w.seq(&self.velocities, |w, v| v.save(w));
        w.seq(&self.masses, |w, mass| w.f32(*mass));
        w.seq(&self.forces, |w, v| v.save(w));
        w.seq(&self.rest_offsets, |w, v| v.save(w));
        w.seq(&self.friction_limit, |w, limit| w.f64(*limit));
        w.bits(&self.pinned);
        w.bits(&self.slid);
        w.bits(&self.released);
        w.seq(&self.beams, |w, beam| {
            w.u16(beam.a);
            w.u16(beam.b);
            w.f32(beam.stiffness);
            w.f32(beam.damping);
            w.f32(beam.yield_strain);
            w.f32(beam.hardening);
            w.f32(beam.break_strain);
            w.f64(beam.built_length);
            w.f64(beam.rest_length);
            w.f64(beam.hardening_strain);
            w.bool(beam.broken);
        });
        w.seq(&self.break_log, |w, event| {
            w.u64(event.step);
            w.u8(event.substep);
            w.u16(event.beam);
        });
    }

    fn load(r: &mut DetReader<'_>) -> Result<Self, DetStateError> {
        let config = SolverConfig {
            substeps: r.u8()?,
            iterations: r.u8()?,
        };
        let anchor = [r.i32()?, r.i32()?, r.i32()?];
        let step_count = r.u64()?;
        let rotation = Quaternion::load(r)?;
        let positions = r.seq(Vec3::load)?;
        let velocities = r.seq(Vec3::load)?;
        let masses = r.seq(DetReader::f32)?;
        let forces = r.seq(Vec3::load)?;
        let rest_offsets = r.seq(Vec3::load)?;
        let friction_limit = r.seq(DetReader::f64)?;
        let pinned = r.bits()?;
        let slid = r.bits()?;
        let released = r.bits()?;
        let beams = r.seq(|r| {
            Ok(Beam {
                a: r.u16()?,
                b: r.u16()?,
                stiffness: r.f32()?,
                damping: r.f32()?,
                yield_strain: r.f32()?,
                hardening: r.f32()?,
                break_strain: r.f32()?,
                built_length: r.f64()?,
                rest_length: r.f64()?,
                hardening_strain: r.f64()?,
                broken: r.bool()?,
            })
        })?;
        let break_log = r.seq(|r| {
            Ok(BreakEvent {
                step: r.u64()?,
                substep: r.u8()?,
                beam: r.u16()?,
            })
        })?;
        let parts = FrameParts {
            config,
            anchor,
            step_count,
            rotation,
            positions,
            velocities,
            masses,
            pinned,
            forces,
            rest_offsets,
            slid,
            released,
            friction_limit,
            beams,
            break_log,
        };
        check(&parts).map_err(bad)?;
        Ok(Self::from_parts(parts))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::node_beam::{BeamMaterial, FrameDef, StepInput};
    use crate::state::{self, DetReadLimits};

    fn frame() -> NodeBeamFrame {
        let mut def = FrameDef::new();
        def.add_node(Vec3::new(-1.0, 0.0, 0.0), 1.0);
        def.add_node(Vec3::ZERO, 50.0);
        def.add_node(Vec3::new(0.0, 1.0, 0.0), 2.0);
        def.nodes[0].pinned = true;
        let weak = BeamMaterial {
            axial_rigidity: 1.0e5,
            damping_time: 0.002,
            yield_strain: 0.002,
            hardening: 0.05,
            break_strain: 0.01,
        };
        let endless = BeamMaterial {
            yield_strain: f32::INFINITY,
            break_strain: f32::INFINITY,
            ..weak
        };
        def.add_beam(0, 1, &weak).expect("beam");
        def.add_beam(1, 2, &endless).expect("beam");
        def.add_beam(0, 2, &endless).expect("beam");
        NodeBeamFrame::new(&def, SolverConfig::default()).expect("frame")
    }

    fn pulled(steps: u32) -> NodeBeamFrame {
        let mut frame = frame();
        for _ in 0..steps {
            frame.add_force(1, Vec3::new(4000.0, 0.0, 0.0)).expect("node");
            frame.step(&StepInput {
                dt: 1.0 / 60.0,
                gravity: Vec3::ZERO,
                planes: &[],
            });
        }
        frame
    }

    #[test]
    fn a_broken_frame_round_trips_and_continues_alike() {
        let mut first = pulled(40);
        assert_eq!(first.break_log().len(), 1, "the weak beam broke");
        let bytes = state::to_bytes(&first).expect("saves");
        let mut second: NodeBeamFrame = state::from_bytes(&bytes, DetReadLimits::DEFAULT).expect("loads");
        assert_eq!(first.digest(), second.digest());
        assert_eq!(state::to_bytes(&second).expect("saves"), bytes);
        for frame in [&mut first, &mut second] {
            frame.step(&StepInput {
                dt: 1.0 / 60.0,
                gravity: Vec3::new(0.0, -9.81, 0.0),
                planes: &[],
            });
        }
        assert_eq!(first.digest(), second.digest());
    }

    #[test]
    fn digest_sees_every_kind_of_state() {
        let base = pulled(3);
        let mut moved = base.clone();
        moved.positions[2].y += 1.0e-6;
        assert_ne!(base.digest(), moved.digest());
        let mut flowed = base.clone();
        flowed.beams[0].rest_length += 1.0e-12;
        assert_ne!(base.digest(), flowed.digest());
        let mut slid = base.clone();
        slid.slid[1] = true;
        assert_ne!(base.digest(), slid.digest());
        let mut limit = base.clone();
        limit.friction_limit[1] = 1.0e-9;
        assert_ne!(base.digest(), limit.digest());
    }

    #[test]
    fn forged_saves_are_refused() {
        let good = pulled(40);
        let refused = |change: &dyn Fn(&mut NodeBeamFrame)| {
            let mut forged = good.clone();
            change(&mut forged);
            let bytes = state::to_bytes(&forged).expect("saves");
            state::from_bytes::<NodeBeamFrame>(&bytes, DetReadLimits::DEFAULT).is_err()
        };
        assert!(!refused(&|_| {}));
        assert!(refused(&|f| f.config.substeps = 9));
        assert!(refused(&|f| f.masses[1] = 0.0));
        assert!(refused(&|f| f.positions[0].x = f32::NAN));
        assert!(refused(&|f| f.beams[1].b = 7));
        assert!(refused(&|f| f.beams[1].rest_length = -1.0));
        assert!(refused(&|f| f.beams[2].broken = true));
        assert!(refused(&|f| f.break_log[0].beam = 1));
        assert!(refused(&|f| f.break_log[0].step = f.step_count));
        assert!(refused(&|f| f.break_log[0].substep = 8));
        assert!(refused(&|f| f.velocities.push(Vec3::ZERO)));
        assert!(refused(&|f| f.friction_limit[0] = f64::INFINITY));
    }
}
