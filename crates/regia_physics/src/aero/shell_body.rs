// SPDX-License-Identifier: MPL-2.0
//! Bodies that fly from their own shape (ADR-16987), on top of [`super::shell`].
//!
//! - [`ShellConfig`] is the part of an [`AircraftConfig`](super::AircraftConfig) that picks where the
//!   aircraft's loads come from: its panels, its shape, or its shape with the panels as control surfaces.
//! - [`ShellModel`] is one body's shell in use: the scanned rest shape, the patches that hinged parts turn,
//!   and the patches that panels already carry. Turning a part recomputes its patches from the rest shape,
//!   so angles never add up error and never scan again.
//! - [`AeroShellBody`] is a component that applies shell loads to any dynamic body, from the body's own
//!   colliders or from a shape named in [`AeroShapes`]. [`drive_shell_bodies`] runs it every fixed step.
//!
//! The hinge and the coverage rules are Regia's own design; see `docs/provenance.md`.

use std::collections::BTreeMap;
use std::sync::Arc;

use rapier3d::geometry::{SharedShape, TypedShape};
use regia_core::math::det::quat_rotate;
use regia_core::math::{Quat, Vec3};
use regia_detsim::math as det_math;
use regia_ecs::prelude::*;
use regia_scene::layers::LayerParked;
use serde::{Deserialize, Serialize};
use tracing::debug_span;

use super::fluid::{
    BodyMassProps, FluidBodyState, FluidSample, FluidStepInput, FluidStepOutput, PatchFluidInfo,
    SectionFluidInfo,
};
use super::shell::{
    AeroPatch, AeroSection, AeroShell, FluidVisitEvent, ShellCache, ShellError, ShellLoads, ShellSource,
    step_fluid_body_covered, to_world, visit_fluid_loads, visit_loads,
};
use super::{
    AeroEnvironment, AeroError, AeroSurface, AircraftInput, ControlLink, Kinematics, MAX_DEFLECTION_DEG,
    STILL_AIR, link_deflection, quat_from_axis_angle,
};
use crate::components::{BodyHandle, ExternalForce};
use crate::convert::{from_rapier_pose, from_rapier_rotation, from_rapier_vec3, to_rapier_vec3};
use crate::world::{Gravity, PhysicsWorld};

/// The most boxes a [`ShellConfig`] may list.
pub const MAX_SHELL_BOXES: usize = 64;
/// The most hinged parts one body may have.
pub const MAX_SHELL_HINGES: usize = 16;
/// Below this share of the summed lift magnitudes the net lift has no meaningful center.
const NET_LIFT_SHARE: f32 = 0.05;

// ---------------------------------------------------------------------------
// Configuration
// ---------------------------------------------------------------------------

/// Where an aircraft's aerodynamic loads come from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum LoadSource {
    /// The [`AeroSurface`] panels and the parasite drag area.
    #[default]
    Panels,
    /// The outer shape alone. Panels are ignored and may be left out.
    Shell,
    /// The outer shape, with the panels as control surfaces. The shape's patches that a panel covers
    /// carry nothing, so no region counts twice.
    Both,
}

impl LoadSource {
    /// Every source, in the order of the enum.
    pub const ALL: [Self; 3] = [Self::Panels, Self::Shell, Self::Both];

    /// A stable lowercase name.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Panels => "panels",
            Self::Shell => "shell",
            Self::Both => "both",
        }
    }

    /// The source with this [`LoadSource::name`].
    #[must_use]
    pub fn from_name(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|source| source.name() == name)
    }

    /// Whether the panels carry loads.
    #[must_use]
    pub const fn uses_panels(self) -> bool {
        !matches!(self, Self::Shell)
    }

    /// Whether the shape carries loads.
    #[must_use]
    pub const fn uses_shell(self) -> bool {
        !matches!(self, Self::Panels)
    }
}

/// The hinge of a [`ShellBox`]: pilot input turns the box about `axis` through `origin`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ShellHinge {
    /// A point on the hinge line, body space, meters.
    pub origin: Vec3,
    /// The hinge line (normalized). A positive angle turns right-handed about it: about +X a trailing
    /// edge moves down.
    pub axis: Vec3,
    /// The input channels that turn it, 1 to 4, summed as for a panel.
    pub controls: Vec<ControlLink>,
}

impl Default for ShellHinge {
    fn default() -> Self {
        Self {
            origin: Vec3::ZERO,
            axis: Vec3::X,
            controls: Vec::new(),
        }
    }
}

/// One box of an aircraft's outer shape. With an outer mesh set through
/// [`Aircraft::set_shell_source`](super::Aircraft::set_shell_source), a hinged box marks the region of the
/// mesh that turns, and boxes without a hinge are ignored.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ShellBox {
    /// A name for reports.
    pub name: String,
    /// Center, body space, meters.
    pub center: Vec3,
    /// Half extents along the box's own axes, meters (each > 0).
    pub half_extents: Vec3,
    /// The box's rotation in the body.
    pub rotation: Quat,
    /// Turns the box with pilot input; `None` for a fixed box.
    pub hinge: Option<ShellHinge>,
}

impl Default for ShellBox {
    fn default() -> Self {
        Self {
            name: "box".into(),
            center: Vec3::ZERO,
            half_extents: Vec3::splat(0.5),
            rotation: Quat::IDENTITY,
            hinge: None,
        }
    }
}

/// How an aircraft uses its outer shape. The default leaves every load to the panels.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct ShellConfig {
    /// Where the loads come from.
    pub source: LoadSource,
    /// The outer shape, up to [`MAX_SHELL_BOXES`]; empty for the fuselage box alone.
    pub boxes: Vec<ShellBox>,
    /// Drag area added to the shape's own drag, m² (≥ 0); `None` adds nothing. It takes the place of
    /// [`AircraftConfig::parasite_drag_area`](super::AircraftConfig::parasite_drag_area), which stands for
    /// the body drag that the shape already gives. Not read with [`LoadSource::Panels`].
    pub parasite_drag_area: Option<f32>,
    /// Reference area of the reported lift and drag coefficients, m² (> 0); `None` takes the wings' area,
    /// or the largest box face with [`LoadSource::Shell`]. It changes no load. Not read with
    /// [`LoadSource::Panels`].
    pub reference_area: Option<f32>,
}

impl ShellConfig {
    /// Checks every field; the first problem is reported.
    ///
    /// # Errors
    /// An [`AeroError`] naming the field, or a part count.
    pub fn validate(&self) -> Result<(), AeroError> {
        let too_many = |part: &'static str, count: usize, max: usize| {
            (count > max).then_some(AeroError::TooManyParts { part, count, max })
        };
        let hinges = self.boxes.iter().filter(|part| part.hinge.is_some()).count();
        if let Some(error) = too_many("shell.boxes", self.boxes.len(), MAX_SHELL_BOXES)
            .or_else(|| too_many("shell hinges", hinges, MAX_SHELL_HINGES))
        {
            return Err(error);
        }
        let field = |name: String| AeroError::InvalidConfig { field: name };
        let range = |v: f32, lo: f32, hi: f32| v.is_finite() && (lo..=hi).contains(&v);
        for (index, part) in self.boxes.iter().enumerate() {
            let at = |name: &str| field(format!("shell.boxes[{index}].{name}"));
            if !part.center.is_finite() {
                return Err(at("center"));
            }
            let half = part.half_extents;
            if !(range(half.min_element(), 1.0e-3, 500.0) && range(half.max_element(), 1.0e-3, 500.0)) {
                return Err(at("half_extents"));
            }
            if !(part.rotation.is_finite() && part.rotation.length_squared() > 1.0e-6) {
                return Err(at("rotation"));
            }
            let Some(hinge) = &part.hinge else { continue };
            if !hinge.origin.is_finite() {
                return Err(at("hinge.origin"));
            }
            if hinge.axis.normalize_or_zero() == Vec3::ZERO {
                return Err(at("hinge.axis"));
            }
            if hinge.controls.is_empty() || hinge.controls.len() > 4 {
                return Err(at("hinge.controls"));
            }
            let limit = MAX_DEFLECTION_DEG;
            if hinge
                .controls
                .iter()
                .any(|link| !range(link.max_deflection_deg, -limit, limit))
            {
                return Err(at("hinge.controls.max_deflection_deg"));
            }
        }
        if self
            .parasite_drag_area
            .is_some_and(|area| !range(area, 0.0, 1000.0))
        {
            return Err(field("shell.parasite_drag_area".into()));
        }
        if self
            .reference_area
            .is_some_and(|area| !range(area, 1.0e-4, 1.0e5))
        {
            return Err(field("shell.reference_area".into()));
        }
        Ok(())
    }

    /// The boxes as one shape, or the fuselage box when none is listed.
    pub(super) fn shape(&self, fuselage_half_extents: Vec3) -> Result<ShellSource, ShellError> {
        let mut source = ShellSource::new();
        for part in &self.boxes {
            source.add_box(part.center, part.half_extents, part.rotation.normalize())?;
        }
        if self.boxes.is_empty() {
            source.add_box(Vec3::ZERO, fuselage_half_extents, Quat::IDENTITY)?;
        }
        split_parts(&mut source, &self.hinged_parts())?;
        Ok(source)
    }

    /// The largest face of any box (of the fuselage box when none is listed), m².
    pub(super) fn largest_face(&self, fuselage_half_extents: Vec3) -> f32 {
        let face = |half: Vec3| 4.0 * (half.x * half.y).max(half.y * half.z).max(half.z * half.x);
        if self.boxes.is_empty() {
            return face(fuselage_half_extents);
        }
        self.boxes
            .iter()
            .map(|part| face(part.half_extents))
            .fold(0.0, f32::max)
    }

    /// The parts that turn, in box order.
    pub(super) fn hinged_parts(&self) -> Vec<HingedPart> {
        self.boxes
            .iter()
            .filter_map(|part| {
                let hinge = part.hinge.as_ref()?;
                Some(HingedPart {
                    center: part.center,
                    half_extents: part.half_extents,
                    rotation: part.rotation,
                    origin: hinge.origin,
                    axis: hinge.axis,
                    angle: 0.0,
                })
            })
            .collect()
    }
}

// ---------------------------------------------------------------------------
// The model
// ---------------------------------------------------------------------------

/// A box-shaped region of a body that turns about a hinge.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct HingedPart {
    /// Center of the region at rest, body space, meters.
    pub center: Vec3,
    /// Half extents of the region along its own axes, meters.
    pub half_extents: Vec3,
    /// The region's rotation in the body at rest.
    pub rotation: Quat,
    /// A point on the hinge line, body space, meters.
    pub origin: Vec3,
    /// The hinge line; need not have unit length.
    pub axis: Vec3,
    /// The part's angle, radians, right-handed about the axis. Limited to ±[`MAX_DEFLECTION_DEG`].
    pub angle: f32,
}

impl HingedPart {
    fn is_valid(&self) -> bool {
        self.center.is_finite()
            && self.half_extents.is_finite()
            && self.half_extents.min_element() > 0.0
            && self.rotation.is_finite()
            && self.rotation.length_squared() > 1.0e-6
            && self.origin.is_finite()
            && self.axis.normalize_or_zero() != Vec3::ZERO
    }

    /// Whether a rest patch belongs to the part. With `faces` the part is itself a box of the shape and the
    /// patch has to lie on one of its faces, which keeps the patches of a neighbor that touches it out;
    /// otherwise anything inside the region counts.
    fn holds(&self, patch: &AeroPatch, faces: bool) -> bool {
        let r = self.rotation.normalize();
        let to_part = Quat::from_xyzw(-r.x, -r.y, -r.z, r.w);
        let at = quat_rotate(to_part, patch.center - self.center);
        let half = self.half_extents;
        let slack = half.min_element() * 0.25;
        if at.abs().cmpgt(half + Vec3::splat(slack)).any() {
            return false;
        }
        if !faces {
            return true;
        }
        let normal = quat_rotate(to_part, patch.normal);
        let size = normal.abs();
        let axis = if size.x >= size.y && size.x >= size.z {
            0
        } else if size.y >= size.z {
            1
        } else {
            2
        };
        (at[axis] * normal[axis].signum() - half[axis]).abs() <= slack
    }
}

/// Keeps the surface of every valid part in patches of its own, so that turning the part leaves the
/// patches of its neighbors alone.
pub(super) fn split_parts(source: &mut ShellSource, parts: &[HingedPart]) -> Result<(), ShellError> {
    for part in parts.iter().filter(|part| part.is_valid()) {
        source.split_box(part.center, part.half_extents, part.rotation)?;
    }
    Ok(())
}

#[derive(Debug, Clone, PartialEq)]
struct Hinge {
    origin: Vec3,
    axis: Vec3,
    angle: f32,
    patches: Vec<u16>,
}

/// One body's shell in use. See the [module docs](self).
#[derive(Debug, Clone, PartialEq)]
pub struct ShellModel {
    rest: Arc<AeroShell>,
    turned: AeroShell,
    hinges: Vec<Hinge>,
    covered: Vec<bool>,
}

impl ShellModel {
    /// A model of `rest` whose `parts` can turn, at each part's angle. A part that is not valid holds no
    /// patches. A patch belongs to the earliest part that holds it. Give the source a
    /// [`ShellSource::split_box`] per part before the scan, or a patch can lie across the part's border.
    #[must_use]
    pub fn new(rest: Arc<AeroShell>, parts: &[HingedPart]) -> Self {
        Self::with_parts(rest, parts, false)
    }

    pub(super) fn with_parts(rest: Arc<AeroShell>, parts: &[HingedPart], faces: bool) -> Self {
        let mut taken = vec![false; rest.patches().len()];
        let hinges = parts
            .iter()
            .map(|part| {
                let mut patches = Vec::new();
                if part.is_valid() {
                    for (index, patch) in rest.patches().iter().enumerate() {
                        if !taken[index] && part.holds(patch, faces) {
                            taken[index] = true;
                            // A shell has at most 256 patches.
                            patches.push(index as u16);
                        }
                    }
                }
                Hinge {
                    origin: part.origin,
                    axis: part.axis.normalize_or_zero(),
                    angle: 0.0,
                    patches,
                }
            })
            .collect();
        let mut model = Self {
            turned: AeroShell::clone(&rest),
            covered: vec![false; rest.patches().len()],
            rest,
            hinges,
        };
        for (index, part) in parts.iter().enumerate() {
            model.turn(index, part.angle);
        }
        model
    }

    /// Takes the patches that `panels` cover out of the loads. Uses the rest shape.
    pub(super) fn cover(&mut self, panels: &[AeroSurface]) {
        for (index, patch) in self.rest.patches().iter().enumerate() {
            self.covered[index] = panels.iter().any(|panel| panel_covers(panel, patch));
        }
    }

    /// Turns a hinged part to `angle` radians (limited to ±[`MAX_DEFLECTION_DEG`]). Returns whether the part
    /// exists and the angle is a number. Never scans and allocates nothing.
    pub fn turn(&mut self, part: usize, angle: f32) -> bool {
        let Some(hinge) = self.hinges.get_mut(part) else {
            return false;
        };
        if angle.is_nan() {
            return false;
        }
        let limit = MAX_DEFLECTION_DEG.to_radians();
        let angle = angle.clamp(-limit, limit);
        if angle.to_bits() != hinge.angle.to_bits() {
            hinge.angle = angle;
            self.turned.turn_patches(
                &self.rest,
                &hinge.patches,
                hinge.origin,
                quat_from_axis_angle(hinge.axis, angle),
            );
        }
        true
    }

    /// Turns every hinged box of `config` to the angle `input` asks for.
    pub(super) fn apply_controls(&mut self, config: &ShellConfig, input: &AircraftInput) {
        let hinges = config.boxes.iter().filter_map(|part| part.hinge.as_ref());
        for (index, hinge) in hinges.enumerate() {
            self.turn(index, link_deflection(&hinge.controls, input));
        }
    }

    /// The shell with every part at its present angle.
    #[must_use]
    pub fn shell(&self) -> &AeroShell {
        &self.turned
    }

    /// The scanned shell, every part at rest. Shared with the cache it came from.
    #[must_use]
    pub fn rest(&self) -> &Arc<AeroShell> {
        &self.rest
    }

    /// How many hinged parts there are.
    #[must_use]
    pub fn hinge_count(&self) -> usize {
        self.hinges.len()
    }

    /// A hinged part's angle, radians.
    #[must_use]
    pub fn hinge_angle(&self, part: usize) -> Option<f32> {
        self.hinges.get(part).map(|hinge| hinge.angle)
    }

    /// The indices of the patches a hinged part turns; empty for a part that does not exist.
    #[must_use]
    pub fn hinge_patches(&self, part: usize) -> &[u16] {
        self.hinges.get(part).map_or(&[], |hinge| &hinge.patches)
    }

    /// Whether a panel carries this patch's loads.
    #[must_use]
    pub fn is_covered(&self, patch: usize) -> bool {
        self.covered.get(patch).copied().unwrap_or(false)
    }

    /// Sets one patch's condition on this body only; see [`AeroShell::set_condition`].
    pub fn set_condition(&mut self, patch: usize, condition: f32) -> bool {
        self.turned.set_condition(patch, condition)
    }

    /// The loads on the patches that no panel covers. Allocation-free.
    #[must_use]
    pub fn loads(
        &self,
        kinematics: &Kinematics,
        environment: &AeroEnvironment,
        center_of_mass: Vec3,
    ) -> ShellLoads {
        let (mut force, mut torque) = (Vec3::ZERO, Vec3::ZERO);
        visit_loads(
            &self.turned,
            kinematics,
            environment,
            center_of_mass,
            &self.covered,
            |_, arm, load| {
                force += load;
                torque += arm.cross(load);
            },
        );
        to_world(kinematics.rotation, force, torque)
    }

    /// The loads on the patches that no panel covers, with optional liquid samples (hydrostatics +
    /// air/water hydrodynamic lift and drag). Empty or dry `samples` matches [`Self::loads`] bit
    /// for bit. Allocation-free.
    #[must_use]
    pub fn loads_with_fluid(
        &self,
        kinematics: &Kinematics,
        environment: &AeroEnvironment,
        center_of_mass: Vec3,
        gravity: Vec3,
        samples: &[FluidSample],
    ) -> ShellLoads {
        if samples.is_empty() || !samples.iter().any(FluidSample::has_liquid) {
            return self.loads(kinematics, environment, center_of_mass);
        }
        let (mut force, mut torque) = (Vec3::ZERO, Vec3::ZERO);
        visit_fluid_loads(
            &self.turned,
            kinematics,
            environment,
            center_of_mass,
            gravity,
            &self.covered,
            samples,
            |event| match event {
                FluidVisitEvent::Hydrodynamic { arm, force: load, .. } => {
                    force += load;
                    torque += arm.cross(load);
                }
                FluidVisitEvent::Hydrostatic {
                    arm,
                    force: h_force,
                    extra_torque,
                    ..
                } => {
                    force += h_force;
                    torque += arm.cross(h_force) + extra_torque;
                }
                FluidVisitEvent::Info { .. } => {}
            },
        );
        to_world(kinematics.rotation, force, torque)
    }

    /// Evaluates one fixed step of unified air/water dynamics (hydrostatics, lift/drag at patch
    /// density, water-entry impulse and implicit added mass) on the uncovered patches.
    /// Allocation-free.
    #[must_use]
    #[expect(
        clippy::too_many_arguments,
        reason = "allocation-free step kernel taking plain step inputs explicitly"
    )]
    pub fn step_fluid(
        &self,
        kinematics: &Kinematics,
        mass_props: &BodyMassProps,
        environment: &AeroEnvironment,
        gravity: Vec3,
        dt: f32,
        samples: &[FluidSample],
        external_wrench: (Vec3, Vec3),
        state: &mut FluidBodyState,
    ) -> FluidStepOutput {
        step_fluid_body_covered(
            &self.turned,
            kinematics,
            mass_props,
            environment,
            gravity,
            dt,
            &self.covered,
            samples,
            external_wrench,
            state,
        )
    }

    /// The loads patch by patch in air, for tools. Allocates.
    #[must_use]
    pub fn report(
        &self,
        kinematics: &Kinematics,
        environment: &AeroEnvironment,
        center_of_mass: Vec3,
    ) -> ShellReport {
        self.report_with_fluid(kinematics, environment, center_of_mass, Vec3::ZERO, &[])
    }

    /// The loads patch by patch (including per-patch and per-section submerged share, density and
    /// hydrostatic force), for tools. Allocates.
    #[must_use]
    pub fn report_with_fluid(
        &self,
        kinematics: &Kinematics,
        environment: &AeroEnvironment,
        center_of_mass: Vec3,
        gravity: Vec3,
        samples: &[FluidSample],
    ) -> ShellReport {
        let r = kinematics.rotation;
        let to_body = Quat::from_xyzw(-r.x, -r.y, -r.z, r.w);
        let air = quat_rotate(to_body, kinematics.linear_velocity - environment.wind);
        let speed = air.length();
        // Across the airflow in the plane of symmetry, as for the aircraft's lift coefficient.
        let lift_direction = if speed > STILL_AIR && speed.is_finite() {
            Vec3::X.cross(air / speed).normalize_or(Vec3::Y)
        } else {
            Vec3::Y
        };
        let patch_count = self.turned.patches().len();
        let section_count = self.turned.sections().len();
        let mut patch_forces = vec![Vec3::ZERO; patch_count];
        let mut patch_fluid = vec![PatchFluidInfo::default(); patch_count];
        let (mut force, mut torque) = (Vec3::ZERO, Vec3::ZERO);
        let (mut hs_force, mut hs_torque) = (Vec3::ZERO, Vec3::ZERO);
        let (mut lift, mut magnitude, mut moment) = (0.0_f32, 0.0_f32, Vec3::ZERO);
        visit_fluid_loads(
            &self.turned,
            kinematics,
            environment,
            center_of_mass,
            gravity,
            &self.covered,
            samples,
            |event| match event {
                FluidVisitEvent::Hydrodynamic {
                    index,
                    arm,
                    force: load,
                } => {
                    force += load;
                    torque += arm.cross(load);
                    patch_forces[index] += load;
                    let share = load.dot(lift_direction);
                    lift += share;
                    magnitude += share.abs();
                    moment += arm * share;
                }
                FluidVisitEvent::Hydrostatic {
                    index,
                    arm,
                    force: h_force,
                    extra_torque,
                } => {
                    force += h_force;
                    torque += arm.cross(h_force) + extra_torque;
                    hs_force += h_force;
                    hs_torque += arm.cross(h_force) + extra_torque;
                    patch_forces[index] += h_force;
                }
                FluidVisitEvent::Info { index, info } => {
                    patch_fluid[index] = info;
                }
            },
        );
        let mut section_fluid = vec![SectionFluidInfo::default(); section_count];
        let mut section_area = vec![0.0_f32; section_count];
        let (mut total_area, mut submerged_area) = (0.0_f32, 0.0_f32);
        for (patch, info) in self.turned.patches().iter().zip(&patch_fluid) {
            total_area += patch.area;
            submerged_area += patch.area * info.submerged_share;
            if let Some(sec) = patch.section.map(usize::from)
                && sec < section_count
            {
                section_area[sec] += patch.area;
                section_fluid[sec].submerged_share += patch.area * info.submerged_share;
                section_fluid[sec].density += patch.area * info.density;
                section_fluid[sec].hydrostatic_force += info.hydrostatic_force;
            }
        }
        let air_density = super::isa_density(kinematics.center_of_mass.y - environment.sea_level_y);
        for (sec_info, &area) in section_fluid.iter_mut().zip(&section_area) {
            if area > 0.0 {
                sec_info.submerged_share = (sec_info.submerged_share / area).clamp(0.0, 1.0);
                sec_info.density /= area;
            } else {
                sec_info.density = air_density;
            }
        }
        let submerged_share = if total_area > 0.0 {
            (submerged_area / total_area).clamp(0.0, 1.0)
        } else {
            0.0
        };
        let has_center = magnitude > 0.0 && lift.abs() > NET_LIFT_SHARE * magnitude;
        ShellReport {
            loads: to_world(r, force, torque),
            hydrostatic: to_world(r, hs_force, hs_torque),
            submerged_share,
            patch_forces,
            patch_fluid,
            section_fluid,
            center_of_lift: has_center
                .then(|| center_of_mass + moment / lift)
                .filter(|center| center.is_finite()),
        }
    }
}

/// The loads of a [`ShellModel`] patch by patch.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct ShellReport {
    /// The summed loads (hydrodynamic and hydrostatic), world space.
    pub loads: ShellLoads,
    /// The hydrostatic buoyancy share of the summed loads, world space.
    pub hydrostatic: ShellLoads,
    /// Area-weighted submerged share of the whole shell (`0..=1`).
    pub submerged_share: f32,
    /// The force on each patch, body space, newtons; zero for a covered patch.
    pub patch_forces: Vec<Vec3>,
    /// Fluid summary (submerged share, density, hydrostatic force) per patch.
    pub patch_fluid: Vec<PatchFluidInfo>,
    /// Fluid summary (submerged share, density, hydrostatic force) per thin section.
    pub section_fluid: Vec<SectionFluidInfo>,
    /// The mean point where the lift acts, body space, meters, weighted by lift. `None` in still air and
    /// when lift up and lift down nearly cancel, where it has no meaning.
    pub center_of_lift: Option<Vec3>,
}

/// Whether `panel` already carries the loads of a rest patch.
///
/// The patch has to lie inside the panel's planform and close to its plane. Then a patch that faces along
/// the panel's normal counts as covered when the body is thin there against the panel's chord: it is the
/// skin of the part the panel stands for, not the side of a fuselage the panel passes through. A patch that
/// faces across the normal counts when it is the rim at the panel's border that it points away from.
fn panel_covers(panel: &AeroSurface, patch: &AeroPatch) -> bool {
    /// Width of the border and height of the slab, as a part of the chord.
    const MARGIN: f32 = 0.1;
    let (chord, normal, span) = panel.axes();
    let offset = patch.center - panel.position;
    // The quarter chord is the origin: the leading edge is a quarter chord ahead of it.
    let along = offset.dot(chord) + 0.25 * panel.chord;
    let across = offset.dot(span);
    let margin = MARGIN * panel.chord;
    let half_chord = 0.5 * panel.chord;
    let half_span = 0.5 * panel.span;
    if along.abs() > half_chord + margin || across.abs() > half_span + margin {
        return false;
    }
    let facing = patch.normal.dot(normal);
    if facing.abs() > 0.7 {
        return patch.thickness <= 0.4 * panel.chord
            && offset.dot(normal).abs() <= 0.6 * patch.thickness + margin;
    }
    if offset.dot(normal).abs() > 2.0 * margin {
        return false;
    }
    let (ahead, outward) = (patch.normal.dot(chord), patch.normal.dot(span));
    if ahead.abs() >= outward.abs() {
        along * ahead.signum() >= half_chord - margin
    } else {
        across * outward.signum() >= half_span - margin
    }
}

// ---------------------------------------------------------------------------
// Any body
// ---------------------------------------------------------------------------

/// Where an [`AeroShellBody`] takes its outer shape from.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum ShellShape {
    /// The body's own colliders. Sensors and disabled colliders are left out. Round shapes become closed
    /// meshes; a height field, plane, segment or single triangle has no volume and is an error.
    #[default]
    Colliders,
    /// A shape in [`AeroShapes`], for an outer mesh that differs from the colliders.
    Named(String),
}

/// Applies aerodynamic loads to the entity's dynamic body from its shape, each fixed step
/// ([`drive_shell_bodies`]). The body's mass and center of mass stay its own. Not for an entity with an
/// [`AircraftController`](super::AircraftController): an aircraft has its own [`ShellConfig`].
///
/// Set at run time, not part of a scene file.
#[derive(Component, Debug, Clone, PartialEq)]
#[require(AeroShellState)]
pub struct AeroShellBody {
    /// Loads act while this is on.
    pub enabled: bool,
    /// The outer shape.
    pub shape: ShellShape,
    /// Parts that turn, at most [`MAX_SHELL_HINGES`]. Changing an [`HingedPart::angle`] never scans.
    pub parts: Vec<HingedPart>,
}

impl Default for AeroShellBody {
    fn default() -> Self {
        Self {
            enabled: true,
            shape: ShellShape::Colliders,
            parts: Vec::new(),
        }
    }
}

/// Outer shapes by name, for [`ShellShape::Named`]. A resource.
#[derive(Resource, Debug, Clone, Default)]
pub struct AeroShapes {
    shapes: BTreeMap<String, (u64, Arc<ShellSource>)>,
    changes: u64,
}

impl AeroShapes {
    /// Adds a shape or replaces the one with this name; bodies that use it change over on their next step.
    pub fn insert(&mut self, name: impl Into<String>, source: ShellSource) {
        self.changes += 1;
        self.shapes.insert(name.into(), (self.changes, Arc::new(source)));
    }

    /// Removes a shape. Bodies that use it report `aero_shell_unknown_shape` from then on.
    pub fn remove(&mut self, name: &str) -> bool {
        self.shapes.remove(name).is_some()
    }

    /// The shape with this name.
    #[must_use]
    pub fn get(&self, name: &str) -> Option<&ShellSource> {
        self.shapes.get(name).map(|(_, source)| source.as_ref())
    }

    /// Every name, sorted.
    pub fn names(&self) -> impl Iterator<Item = &str> {
        self.shapes.keys().map(String::as_str)
    }
}

/// One collider as the last scan saw it. The shape is held, so its address is not reused and comparing
/// addresses finds every change of shape.
#[derive(Debug, Clone)]
struct ColliderMark {
    shape: SharedShape,
    translation: Vec3,
    rotation: Quat,
}

#[derive(Debug, Clone, Default)]
enum ShapeMark {
    #[default]
    None,
    Colliders(Vec<ColliderMark>),
    Named(String, u64),
}

/// What [`drive_shell_bodies`] keeps for an [`AeroShellBody`]. It stays on the entity when that component is
/// removed, to take the last loads back off the body.
#[derive(Component, Debug, Clone, Default)]
pub struct AeroShellState {
    model: Option<ShellModel>,
    mark: ShapeMark,
    parts: Vec<HingedPart>,
    body: Option<BodyHandle>,
    others: (Vec3, Vec3),
    total: (Vec3, Vec3),
    discarded_total: Option<(Vec3, Vec3)>,
    loads: ShellLoads,
    at: Option<ShellAir>,
    fluid_state: FluidBodyState,
    last_samples: Vec<FluidSample>,
    last_gravity: Vec3,
    steps: u64,
    /// Why the last scan of the shape in `mark` failed.
    scan_error: Option<AeroError>,
    error: Option<AeroError>,
}

/// The motion and air of a shell's last evaluation, so that tools can ask for the same loads again.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ShellAir {
    /// The body's motion.
    pub kinematics: Kinematics,
    /// The air.
    pub environment: AeroEnvironment,
    /// Center of mass, body space, meters.
    pub center_of_mass: Vec3,
}

/// An [`AeroShellState`] between two fixed steps, for rollback. It holds both shares of
/// the persistent force and torque. Restore the pose and velocity with the physics world.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct AeroShellSnapshot {
    body: Option<BodyHandle>,
    others: (Vec3, Vec3),
    total: (Vec3, Vec3),
    loads: ShellLoads,
    at: Option<ShellAir>,
    fluid_state: FluidBodyState,
    samples: [FluidSample; super::shell::MAX_PATCHES],
    sample_count: usize,
    gravity: Vec3,
    steps: u64,
}

impl AeroShellState {
    /// The shell in use; `None` before the first step and after an error.
    #[must_use]
    pub fn model(&self) -> Option<&ShellModel> {
        self.model.as_ref()
    }

    /// The loads of the last step, world space.
    #[must_use]
    pub fn loads(&self) -> &ShellLoads {
        &self.loads
    }

    /// The motion and air of the last step.
    #[must_use]
    pub fn air(&self) -> Option<&ShellAir> {
        self.at.as_ref()
    }

    /// The loads of the last step patch by patch, including fluid properties when in water. Allocates.
    #[must_use]
    pub fn report(&self) -> Option<ShellReport> {
        let (model, at) = (self.model.as_ref()?, self.at.as_ref()?);
        Some(model.report_with_fluid(
            &at.kinematics,
            &at.environment,
            at.center_of_mass,
            self.last_gravity,
            &self.last_samples,
        ))
    }

    /// Fixed steps with loads applied.
    #[must_use]
    pub fn steps(&self) -> u64 {
        self.steps
    }

    /// Why no loads act; `None` when they do.
    #[must_use]
    pub fn last_error(&self) -> Option<&AeroError> {
        self.error.as_ref()
    }

    /// The state for [`AeroShellState::restore`]. Take it between fixed steps, with the world's snapshot.
    #[must_use]
    pub fn snapshot(&self) -> AeroShellSnapshot {
        // Reports can be read between restoration and the next step. Keep the
        // sampled plane at every patch alongside the kinematics used to load it.
        let mut samples = [FluidSample::AIR; super::shell::MAX_PATCHES];
        let sample_count = self.last_samples.len().min(samples.len());
        samples[..sample_count].copy_from_slice(&self.last_samples[..sample_count]);
        AeroShellSnapshot {
            body: self.body,
            others: self.others,
            total: self.total,
            loads: self.loads,
            at: self.at,
            fluid_state: self.fluid_state,
            samples,
            sample_count,
            gravity: self.last_gravity,
            steps: self.steps,
        }
    }

    /// Goes back to `snapshot`. The shell itself follows from the component on the next step.
    pub fn restore(&mut self, snapshot: &AeroShellSnapshot) {
        // The solver checkpoint restores motion. The facade can still hold the total
        // from the discarded step. Keep its identity until the next reconciliation
        // so it cannot be mistaken for a new force supplied by the host.
        if self.body != snapshot.body {
            self.discarded_total = None;
        } else {
            self.discarded_total.get_or_insert(self.total);
        }
        self.body = snapshot.body;
        self.others = snapshot.others;
        self.total = snapshot.total;
        self.loads = snapshot.loads;
        self.at = snapshot.at;
        self.fluid_state = snapshot.fluid_state;
        self.last_samples.clear();
        self.last_samples
            .extend_from_slice(&snapshot.samples[..snapshot.sample_count]);
        self.last_gravity = snapshot.gravity;
        self.steps = snapshot.steps;
    }

    /// Notes which shape is in use and scans it, or takes the scan from the cache.
    fn scan(
        &mut self,
        physics: &PhysicsWorld,
        body: BodyHandle,
        config: &AeroShellBody,
        shapes: Option<&AeroShapes>,
        cache: &mut ShellCache,
    ) -> Result<Arc<AeroShell>, AeroError> {
        match &config.shape {
            ShellShape::Colliders => {
                let marks = solid_colliders(physics, body)
                    .map(|(shape, translation, rotation)| ColliderMark {
                        shape: shape.clone(),
                        translation,
                        rotation,
                    })
                    .collect();
                self.mark = ShapeMark::Colliders(marks);
                let mut source = collider_source(physics, body)?;
                split_parts(&mut source, &config.parts)?;
                Ok(cache.get_or_scan(&source)?)
            }
            ShellShape::Named(name) => {
                let Some((change, source)) = shapes.and_then(|shapes| shapes.shapes.get(name)) else {
                    return Err(AeroError::UnknownShape { name: name.clone() });
                };
                self.mark = ShapeMark::Named(name.clone(), *change);
                if config.parts.is_empty() {
                    return Ok(cache.get_or_scan(source)?);
                }
                let mut source = ShellSource::clone(source);
                split_parts(&mut source, &config.parts)?;
                Ok(cache.get_or_scan(&source)?)
            }
        }
    }

    /// Finds the body's shape again if it changed since the last scan.
    fn refresh(
        &mut self,
        physics: &PhysicsWorld,
        body: BodyHandle,
        config: &AeroShellBody,
        shapes: Option<&AeroShapes>,
        cache: &mut ShellCache,
    ) -> Result<(), AeroError> {
        let same_shape = match (&config.shape, &self.mark) {
            (ShellShape::Colliders, ShapeMark::Colliders(marks)) => same_colliders(physics, body, marks),
            (ShellShape::Named(name), ShapeMark::Named(used, change)) => {
                name == used
                    && shapes
                        .and_then(|shapes| shapes.shapes.get(name))
                        .is_some_and(|(now, _)| now == change)
            }
            _ => false,
        };
        let at_rest = |part: &HingedPart| HingedPart { angle: 0.0, ..*part };
        let same_parts = self.parts.len() == config.parts.len()
            && self
                .parts
                .iter()
                .zip(&config.parts)
                .all(|(used, now)| at_rest(used) == at_rest(now));
        if !same_shape || !same_parts {
            self.model = None;
            self.mark = ShapeMark::None;
            self.scan_error = None;
            self.parts.clone_from(&config.parts);
            match self.scan(physics, body, config, shapes, cache) {
                Ok(shell) => self.model = Some(ShellModel::new(shell, &config.parts)),
                Err(error) => {
                    self.scan_error = Some(error.clone());
                    return Err(error);
                }
            }
            return Ok(());
        }
        let Some(model) = &mut self.model else {
            // The shape that failed to scan has not changed, so neither has the error.
            return self.scan_error.clone().map_or(Ok(()), Err);
        };
        for (index, part) in config.parts.iter().enumerate() {
            model.turn(index, part.angle);
        }
        Ok(())
    }

    /// Resolves the non-shell force and torque currently on `body` before adding this step's loads.
    fn resolve_others(&mut self, physics: &PhysicsWorld, body: BodyHandle, external: (Vec3, Vec3)) {
        let Some(raw) = physics.bodies.get(body.to_handle()) else {
            return;
        };
        let now = (
            from_rapier_vec3(raw.user_force()),
            from_rapier_vec3(raw.user_torque()),
        );
        let discarded = self.discarded_total.take();
        if self.body != Some(body) {
            // Another body than last step: nothing of this shell is on it.
            self.body = Some(body);
            self.others = now;
        } else if now != self.total && Some(now) != discarded {
            self.others = if now == external {
                now
            } else {
                (
                    self.others.0 + (now.0 - self.total.0),
                    self.others.1 + (now.1 - self.total.1),
                )
            };
        }
    }

    /// The loads (and optional water-entry linear/angular impulse) for this step.
    #[expect(
        clippy::too_many_arguments,
        reason = "evaluates one body from explicit step resources without borrowing World"
    )]
    fn evaluate(
        &mut self,
        physics: &PhysicsWorld,
        body: BodyHandle,
        config: &AeroShellBody,
        env: &AeroEnvironment,
        gravity: Vec3,
        dt: f32,
        samples: Option<&[FluidSample]>,
        shapes: Option<&AeroShapes>,
        cache: &mut ShellCache,
    ) -> Result<(ShellLoads, Vec3, Vec3), AeroError> {
        if config.parts.len() > MAX_SHELL_HINGES {
            return Err(AeroError::TooManyParts {
                part: "shell hinges",
                count: config.parts.len(),
                max: MAX_SHELL_HINGES,
            });
        }
        let Some(raw) = physics
            .bodies
            .get(body.to_handle())
            .filter(|b| b.is_dynamic() && b.mass().is_finite() && b.mass() > 0.0)
        else {
            return Err(AeroError::ChassisMissing);
        };
        let (translation, rotation) = from_rapier_pose(raw.position());
        let local_mp = &raw.mass_properties().local_mprops;
        let center_of_mass = from_rapier_vec3(local_mp.local_com);
        let inv_i = from_rapier_vec3(local_mp.inv_principal_inertia);
        let mass_props = BodyMassProps {
            mass: raw.mass(),
            center_of_mass,
            principal_inertia: Vec3::new(
                if inv_i.x > 0.0 { 1.0 / inv_i.x } else { 1.0 },
                if inv_i.y > 0.0 { 1.0 / inv_i.y } else { 1.0 },
                if inv_i.z > 0.0 { 1.0 / inv_i.z } else { 1.0 },
            ),
            principal_frame: from_rapier_rotation(local_mp.principal_inertia_local_frame),
        };
        let kinematics = Kinematics {
            center_of_mass: translation + quat_rotate(rotation, center_of_mass),
            rotation,
            linear_velocity: from_rapier_vec3(raw.linvel()),
            angular_velocity: from_rapier_vec3(raw.angvel()),
        };
        self.refresh(physics, body, config, shapes, cache)?;
        let Some(model) = &self.model else {
            return Ok((ShellLoads::default(), Vec3::ZERO, Vec3::ZERO));
        };
        let (loads, entry_lin, entry_ang) = match samples {
            Some(slice) if !slice.is_empty() && slice.iter().any(FluidSample::has_liquid) => {
                let out = model.step_fluid(
                    &kinematics,
                    &mass_props,
                    env,
                    gravity,
                    dt,
                    slice,
                    self.others,
                    &mut self.fluid_state,
                );
                self.last_samples.clear();
                self.last_samples.extend_from_slice(slice);
                self.last_gravity = gravity;
                (out.loads, out.entry_impulse, out.entry_torque_impulse)
            }
            _ => {
                self.fluid_state.advance_entry_added_mass(0.0);
                self.last_samples.clear();
                self.last_gravity = Vec3::ZERO;
                (
                    model.loads(&kinematics, env, center_of_mass),
                    Vec3::ZERO,
                    Vec3::ZERO,
                )
            }
        };
        self.at = Some(ShellAir {
            kinematics,
            environment: *env,
            center_of_mass,
        });
        self.steps += 1;
        Ok((loads, entry_lin, entry_ang))
    }

    /// Replaces this shell's share of the body's force and torque (after `resolve_others`) and
    /// applies any water-entry impulse. Without a change the body is left alone, so a body at rest
    /// can sleep in a steady wind.
    fn apply(
        &mut self,
        physics: &mut PhysicsWorld,
        body: BodyHandle,
        entry_impulse: Vec3,
        entry_torque_impulse: Vec3,
    ) {
        let Some(raw) = physics.bodies.get(body.to_handle()) else {
            return;
        };
        let now = (
            from_rapier_vec3(raw.user_force()),
            from_rapier_vec3(raw.user_torque()),
        );
        self.total = (
            self.others.0 + self.loads.force,
            self.others.1 + self.loads.torque,
        );
        let has_entry = entry_impulse != Vec3::ZERO || entry_torque_impulse != Vec3::ZERO;
        if (self.total != now || has_entry)
            && let Some(raw) = physics.bodies.get_mut(body.to_handle())
        {
            if self.total != now {
                raw.reset_forces(false);
                raw.reset_torques(false);
                raw.add_force(to_rapier_vec3(self.total.0), true);
                raw.add_torque(to_rapier_vec3(self.total.1), true);
            }
            if entry_impulse != Vec3::ZERO {
                raw.apply_impulse(to_rapier_vec3(entry_impulse), true);
            }
            if entry_torque_impulse != Vec3::ZERO {
                raw.apply_torque_impulse(to_rapier_vec3(entry_torque_impulse), true);
            }
        }
    }
}

/// The solid, enabled colliders of a body with their poses in it, in the body's order.
fn solid_colliders(
    physics: &PhysicsWorld,
    body: BodyHandle,
) -> impl Iterator<Item = (&SharedShape, Vec3, Quat)> {
    physics
        .bodies
        .get(body.to_handle())
        .into_iter()
        .flat_map(|raw| raw.colliders().iter())
        .filter_map(|handle| physics.colliders.get(*handle))
        .filter(|collider| !collider.is_sensor() && collider.is_enabled())
        .map(|collider| {
            let (translation, rotation) = collider
                .position_wrt_parent()
                .map_or((Vec3::ZERO, Quat::IDENTITY), from_rapier_pose);
            (collider.shared_shape(), translation, rotation)
        })
}

fn same_colliders(physics: &PhysicsWorld, body: BodyHandle, marks: &[ColliderMark]) -> bool {
    let mut marks = marks.iter();
    let same = solid_colliders(physics, body).all(|(shape, translation, rotation)| {
        marks.next().is_some_and(|mark| {
            Arc::ptr_eq(&mark.shape.0, &shape.0)
                && mark.translation == translation
                && mark.rotation == rotation
        })
    });
    same && marks.next().is_none()
}

/// The solid colliders of a body as one closed shape in its frame.
///
/// # Errors
/// A [`ShellError`]: no solid collider, or one without volume.
pub fn collider_source(physics: &PhysicsWorld, body: BodyHandle) -> Result<ShellSource, ShellError> {
    let mut source = ShellSource::new();
    for (shape, translation, rotation) in solid_colliders(physics, body) {
        add_shape(&mut source, shape, translation, rotation)?;
    }
    if source.triangle_count() == 0 {
        return Err(ShellError::Empty);
    }
    Ok(source)
}

/// Sides of the rings that stand for a round shape.
const RING_SIDES: usize = 16;
/// Rings of a half sphere above its equator, without the pole.
const DOME_RINGS: usize = 3;

/// A ring of `radius` about the axis `up` at `center`.
fn add_ring(points: &mut Vec<Vec3>, center: Vec3, up: Vec3, radius: f32) {
    let (u, v) = up.any_orthonormal_pair();
    points.extend((0..RING_SIDES).map(|side| {
        let (sin, cos) = det_math::sin_cos(std::f32::consts::TAU * side as f32 / RING_SIDES as f32);
        center + (u * cos + v * sin) * radius
    }));
}

/// The half sphere about `center` on the side of `up`, equator included.
fn add_dome(points: &mut Vec<Vec3>, center: Vec3, up: Vec3, radius: f32) {
    for ring in 0..=DOME_RINGS {
        let angle = std::f32::consts::FRAC_PI_2 * ring as f32 / (DOME_RINGS + 1) as f32;
        let (sin, cos) = det_math::sin_cos(angle);
        add_ring(points, center + up * (radius * sin), up, radius * cos);
    }
    points.push(center + up * radius);
}

fn add_shape(
    source: &mut ShellSource,
    shape: &SharedShape,
    translation: Vec3,
    rotation: Quat,
) -> Result<(), ShellError> {
    let place = |point: Vec3| translation + quat_rotate(rotation, point);
    let hull = |source: &mut ShellSource, points: Vec<Vec3>| {
        let points: Vec<Vec3> = points.into_iter().map(place).collect();
        source.add_convex(&points)
    };
    let mut points = Vec::new();
    match shape.as_typed_shape() {
        TypedShape::Cuboid(cuboid) => {
            source.add_box(translation, from_rapier_vec3(cuboid.half_extents), rotation)
        }
        TypedShape::RoundCuboid(round) => {
            let half = from_rapier_vec3(round.inner_shape.half_extents) + Vec3::splat(round.border_radius);
            source.add_box(translation, half, rotation)
        }
        TypedShape::Ball(ball) => {
            add_dome(&mut points, Vec3::ZERO, Vec3::Y, ball.radius);
            add_dome(&mut points, Vec3::ZERO, Vec3::NEG_Y, ball.radius);
            hull(source, points)
        }
        TypedShape::Capsule(capsule) => {
            let (a, b) = (
                from_rapier_vec3(capsule.segment.a),
                from_rapier_vec3(capsule.segment.b),
            );
            let up = (b - a).normalize_or(Vec3::Y);
            add_dome(&mut points, a, -up, capsule.radius);
            add_dome(&mut points, b, up, capsule.radius);
            hull(source, points)
        }
        TypedShape::Cylinder(cylinder) => {
            for up in [Vec3::NEG_Y, Vec3::Y] {
                add_ring(&mut points, up * cylinder.half_height, Vec3::Y, cylinder.radius);
            }
            hull(source, points)
        }
        TypedShape::RoundCylinder(round) => {
            let (inner, border) = (&round.inner_shape, round.border_radius);
            for up in [Vec3::NEG_Y, Vec3::Y] {
                let center = up * (inner.half_height + border);
                add_ring(&mut points, center, Vec3::Y, inner.radius + border);
            }
            hull(source, points)
        }
        TypedShape::Cone(cone) => {
            add_ring(&mut points, Vec3::NEG_Y * cone.half_height, Vec3::Y, cone.radius);
            points.push(Vec3::Y * cone.half_height);
            hull(source, points)
        }
        TypedShape::ConvexPolyhedron(poly) => {
            points.extend(poly.points().iter().map(|point| from_rapier_vec3(*point)));
            hull(source, points)
        }
        TypedShape::RoundConvexPolyhedron(round) => {
            let border = round.border_radius;
            for point in round.inner_shape.points() {
                let point = from_rapier_vec3(*point);
                points.push(point);
                points.extend(
                    Vec3::AXES
                        .into_iter()
                        .flat_map(|axis| [point + axis * border, point - axis * border]),
                );
            }
            hull(source, points)
        }
        TypedShape::TriMesh(mesh) => {
            points.extend(
                mesh.vertices()
                    .iter()
                    .map(|point| place(from_rapier_vec3(*point))),
            );
            source.add_triangles(&points, mesh.indices().as_flattened())
        }
        TypedShape::Compound(compound) => {
            for (pose, child) in compound.shapes() {
                let (at, turned) = from_rapier_pose(pose);
                add_shape(source, child, place(at), (rotation * turned).normalize())?;
            }
            Ok(())
        }
        _ => Err(ShellError::UnsupportedShape),
    }
}

/// Applies the loads of every [`AeroShellBody`] in spawn order. Runs in the fixed step after the bodies'
/// forces are set and before the world steps. Errors are kept in [`AeroShellState::last_error`]; a body with
/// one gets no shell loads. A body of a parked data layer is left alone. A steady set of bodies allocates
/// nothing here.
#[expect(
    clippy::type_complexity,
    clippy::too_many_arguments,
    reason = "one ECS system reading shell bodies, fluid step input, gravity, and fixed step"
)]
pub fn drive_shell_bodies(
    fixed: Option<Res<regia_app::FixedTime>>,
    gravity: Option<Res<Gravity>>,
    fluid: Option<Res<FluidStepInput>>,
    physics: Option<ResMut<PhysicsWorld>>,
    env: Option<Res<AeroEnvironment>>,
    shapes: Option<Res<AeroShapes>>,
    cache: Option<ResMut<ShellCache>>,
    order: Option<Res<regia_ecs::spawn_order::SpawnOrder<AeroShellState>>>,
    mut bodies: Query<
        (
            Entity,
            &BodyHandle,
            Option<&AeroShellBody>,
            &mut AeroShellState,
            Option<&ExternalForce>,
        ),
        (Without<LayerParked>, Without<super::AircraftController>),
    >,
    mut drive: Local<Vec<Entity>>,
) {
    let (Some(mut physics), Some(mut cache)) = (physics, cache) else {
        return;
    };
    let _span = debug_span!("drive_shell_bodies").entered();
    let env = env.as_deref().copied().unwrap_or_default();
    let dt = fixed.as_deref().map_or(1.0 / 60.0, |f| f.step().as_secs_f32());
    let g = gravity.as_deref().map_or(Vec3::new(0.0, -9.81, 0.0), |g| g.0);
    let fluid_input = fluid.as_deref().filter(|f| f.is_active());
    drive.clear();
    drive.extend(bodies.iter().map(|(entity, ..)| entity));
    // The keys are unique, so the unstable sort is deterministic.
    drive.sort_unstable_by_key(|entity| crate::step::spawn_key(order.as_deref(), *entity));
    for entity in drive.iter().copied() {
        let Ok((_, body, config, mut state, external)) = bodies.get_mut(entity) else {
            continue;
        };
        let state = &mut *state;
        let external = external.map_or((Vec3::ZERO, Vec3::ZERO), |external| {
            (external.force, external.torque)
        });
        state.resolve_others(&physics, *body, external);
        let samples = fluid_input.and_then(|input| input.entity_samples(entity));
        let result = match config.filter(|config| config.enabled) {
            Some(config) => state.evaluate(
                &physics,
                *body,
                config,
                &env,
                g,
                dt,
                samples,
                shapes.as_deref(),
                &mut cache,
            ),
            None => {
                state.at = None;
                state.last_samples.clear();
                state.fluid_state.advance_entry_added_mass(0.0);
                Ok((ShellLoads::default(), Vec3::ZERO, Vec3::ZERO))
            }
        };
        let (entry_lin, entry_ang) = match result {
            Ok((loads, entry_lin, entry_ang)) => {
                state.loads = loads;
                state.error = None;
                (entry_lin, entry_ang)
            }
            Err(error) => {
                state.loads = ShellLoads::default();
                state.at = None;
                state.last_samples.clear();
                state.error = Some(error);
                (Vec3::ZERO, Vec3::ZERO)
            }
        };
        state.apply(&mut physics, *body, entry_lin, entry_ang);
    }
}

/// The section a patch belongs to, for tools that list both.
#[must_use]
pub fn patch_section<'a>(shell: &'a AeroShell, patch: &AeroPatch) -> Option<&'a AeroSection> {
    patch
        .section
        .and_then(|index| shell.sections().get(usize::from(index)))
}
