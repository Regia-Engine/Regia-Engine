# Fragment: phys-nodebeam-core (ADR-16972)

Adds deformable node-beam frames to `regia_phys_core`: a chassis built from point masses and beams that bends,
twists, stays bent after an overload and breaks beam by beam. This is the solver only; nothing in the engine
uses it yet, and it has no editor, scene or agent-protocol surface.

## New

- `regia_phys_core::node_beam::NodeBeamFrame`: one frame of up to 256 nodes and 2,048 beams.
  - A node has a mass in kg, a position in m and a velocity in m/s. A node can be pinned in place.
  - A beam (`BeamMaterial`) has an axial rigidity `EA` in N, a damping time in s, a yield strain, a hardening
    ratio and a break strain. Past the yield strain the beam flows and its rest length changes for good; past
    the break strain it is removed. `BeamMaterial::STEEL_TUBE` is a 50 mm square steel tube with a 2 mm wall.
  - `NodeBeamFrame::step` advances one fixed step with gravity and up to 64 contact planes with Coulomb
    friction. `step_frames` advances a batch of frames on a task executor.
  - `break_log` lists every broken beam with the step and substep it broke in. Beams break in ascending beam
    index inside a substep, so the order is the same on every run.
- `BoxFrameDef` fills a braced box frame from plain values: bounds, cell counts, total mass, beam material and
  an optional engine-block region (`StiffRegion`) with its own stiffness scale, strength scale and extra mass.
- Rigid-body coupling: `rigid_fit` returns the frame's mass, mass center, linear and angular velocity, inertia,
  momentum, angular momentum and best-fit rotation. `apply_rigid_impulse` and `apply_rigid_velocity_change`
  push the frame as one body and change its momentum and angular momentum by exactly the given amount.
- Saving and loading: `NodeBeamFrame` implements `DetState` (tag `nodebeam`, version 1) and `digest`. A saved
  frame continues bit for bit like the one it was saved from, and a batch gives the same result for any thread
  count.
- Refusals carry a named error (`NodeBeamError`): `node_beam_too_many_nodes`, `node_beam_too_many_beams`,
  `node_beam_bad_config`, `node_beam_bad_node`, `node_beam_bad_beam`, `node_beam_bad_frame` and
  `node_beam_bad_input`.
- The integrator is an implicit solve that is stable at 60 Hz with 8 substeps or fewer for steel stiffness
  (ADR-16972 has the measured numbers). A step does not allocate.

## Changed

- Nothing.

## Fixed

- Nothing.

## Upgrade

- Nothing to do. The module is new and no existing API or saved format changed.

## Known issues

- The implicit step removes most of the vibration energy of a hard impact within a few frames, so a crash
  yields fewer beams than the same crash would in a the test machine. Tune yield strains against the look you want,
  not against measured material data alone.
- The cost of a step grows with the node count times the square of the solver band (`solver_band`). A box
  frame is narrow-banded; a frame in which most nodes connect to most others is far more expensive at the
  same node count. During a crash a 72-node box needs up to 1.4 ms per 60 Hz step at 8 substeps on one core of a
  Ryzen 9 9950X3D; a 256-node box needs 10 ms, or 23 ms when it is flat and wide (ADR-16972 has the table).
- A crash mostly crushes beams and stretches them little, so the `STEEL_TUBE` break strain of 0.2 rarely breaks
  a beam. Lower the break strain for frames that should come apart.
- Frames do not collide with each other or with meshes, only with planes. Wheels, vehicle integration and
  drawing a skin over the frame are not part of this change.
- Bit-equal results are checked between x86-64 Linux and aarch64 macOS. Windows and Android are not checked yet.
