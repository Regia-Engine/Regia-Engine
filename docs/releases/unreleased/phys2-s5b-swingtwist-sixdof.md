# v0.9 fragment: phys2-s5b-swingtwist-sixdof (ADR-14299)

Adds Jolt-derived `Cone`, `SwingTwist`, and D6 (`SixDof`) joints, reusable Soft Step constraint parts,
and spring/motor settings to `regia_phys_core::joint` under the Strict determinism rules (no position pass).

## New

- `regia_phys_core::joint::part`: Soft Step constraint parts ported from Jolt Physics constraint geometry
  (`PointPart`, `AxisPart`, `AnglePart`, `RotationEulerPart`, `SwingTwistPart`), bounded Newton-Raphson
  ellipse projection (`Ellipse`), `SwingType::{Cone, Pyramid}`, `substep_prep`, and the crate's single
  quaternion swing-twist decomposition (`swing_twist_x`, `twist_about_axis`).
- `regia_phys_core::joint::motor`: `SpringMode::{FrequencyAndDamping, StiffnessAndDamping, MassNormalizedStiffnessAndDamping}`,
  `SpringSettings` (with exact effective-mass mapping onto `make_soft`), `MotorState::{Off, Velocity, Position, PositionAndVelocity}`,
  and `MotorSettings` (re-exported from `joint::motor_settings` alongside the existing Box3D `MotorJoint`).
- `regia_phys_core::joint::cone`: `ConeJointDef` and `ConeJoint` (ball-and-socket anchor with single half-angle cone limit).
- `regia_phys_core::joint::swing_twist`: `SwingTwistJointDef` and `SwingTwistJoint` (elliptical cone or
  rectangular pyramid swing limits, asymmetric twist limits, passive friction, and independent swing/twist
  velocity and position motors).
- `regia_phys_core::joint::six_dof`: `SixDofAxis`, `SixDofJointDef`, and `SixDofJoint` (D6 six-axis joint
  with independent free/limited/locked axes, non-zero locked offsets, soft translation limits, per-axis
  friction, and per-axis velocity/position/position-and-velocity drives).
- `JointHarness` builders and runtime setters (`create_cone_joint`, `create_swing_twist_joint`,
  `create_six_dof_joint`, motor state/target setters, `joint_swing_twist_x`, `joint_translation_in_frame_a`).
- 600-step Strict golden `joint::tests_s5b::s5b_all_new_joints_strict_golden_600` (`0xf9ac25552033c210`),
  verified bit-identical on x86-64 Linux and aarch64 (`qemu-aarch64`), with `Mode::Fast == Mode::Strict`
  at every step and mid-run `DetState` save/restore round-trip verification.

## Changed

- `JointType` and `JointKind` gain additive variants `Cone` (tag 8), `SwingTwist` (tag 9), and `SixDof`
  (tag 10); all existing joint tags (0..=7) and S5a goldens (`0x72f14d4c8ac37182`, `0x9e54ea18e7d4fb68`)
  are unchanged.
- `docs/ported-sources.toml` and `docs/provenance.md` record the Jolt Physics (MIT) attribution and
  algorithm provenance; third-party notices and ADR index regenerated.

## Fixed

- None (new joint types and constraint parts).

## Upgrade

- Additive enum variants on `regia_phys_core::joint::JointType` (`Cone`, `SwingTwist`, `SixDof`) and
  `regia_phys_core::joint::JointKind` (`Cone`, `SwingTwist`, `SixDof`); exhaustive `match` statements on
  either enum must handle the new variants.

## Known issues

- Gear, pulley, rack-and-pinion, and path constraints are deferred to a later joint lane.
- World/island integration and agent-protocol surface for the new joint types remain with the physics v2
  integration and facade lanes.
- Windows, macOS, Steam Deck, and Android device legs of `s5b_all_new_joints_strict_golden_600` remain owed.
