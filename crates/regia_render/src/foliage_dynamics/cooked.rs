// SPDX-License-Identifier: MPL-2.0
//! `.plantdyn.bin` v1 (spec 141 § 3, § 8.1, § 11.2, `docs/formats/plantdyn.md`): the cooked modal
//! model of one plant species. Little-endian, fixed layout, no compression; the same model gives
//! the same bytes. The reader checks every count against the bytes left before it allocates, every
//! index against its table and every float for finiteness, and refuses trailing bytes.

use super::pose::{BonePose, cross, dot, normalize, rotation_matrix, scale, sub};
use super::{
    MAX_CLUSTER_GROUPS, MAX_PLANT_BONES, MAX_PLANT_MODES, MAX_WIND_SAMPLES, NO_PARENT, PlantDynError,
};

/// The registry name of the cooked format (`check-formats`, `regia upgrade-project`).
pub const PLANTDYN_BIN_FORMAT: &str = "plantdyn-bin";

/// The current `.plantdyn.bin` version. v1 is the first.
pub const PLANTDYN_BIN_FORMAT_VERSION: u32 = 1;

/// The file suffix of a cooked plant model.
pub const PLANTDYN_BIN_SUFFIX: &str = ".plantdyn.bin";

/// The first four bytes of a `.plantdyn.bin`.
pub const PLANTDYN_MAGIC: [u8; 4] = *b"RPDY";

/// Longest preset name stored.
const MAX_PRESET_BYTES: usize = 64;

/// Preset constants the run time reads (spec 141 § 4.2, § 4.3, § 10.3).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PlantRuntimeParams {
    /// Drag coefficient `C_d`.
    pub drag_coefficient: f32,
    /// Reconfiguration exponent `β`.
    pub reconfiguration_exponent: f32,
    /// Leaf width for the flutter frequency, meters.
    pub leaf_width_m: f32,
    /// The soft clamp `α_max`, radians.
    pub alpha_max_rad: f32,
    /// Modulus of rupture, Pa.
    pub modulus_of_rupture_pa: f32,
    /// Whether storm breaks apply.
    pub breakable: bool,
}

/// One cooked bone (spec 141 § 3.1, § 3.2, § 3.4).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PlantBone {
    /// Parent bone, [`NO_PARENT`] for a root. Always lower than the bone's own index.
    pub parent: u16,
    /// The joint at the base of the bone, object space.
    pub pivot: [f32; 3],
    /// The bone's end, object space.
    pub tip: [f32; 3],
    /// The first bending axis (unit, perpendicular to the bone); the second is
    /// [`PlantBone::axis1`].
    pub axis0: [f32; 3],
    /// Section radius, meters.
    pub radius_m: f32,
    /// Contact capsule radius (section radius plus the leaf envelope), meters.
    pub capsule_radius_m: f32,
    /// Lumped mass (wood plus leaves) at the bone's midpoint, kg.
    pub mass_kg: f32,
    /// Joint bending stiffness, N·m per radian.
    pub stiffness: f32,
    /// Drag area (bone projection plus weighted leaf area), m².
    pub drag_area_m2: f32,
    /// Center of pressure, object space.
    pub center_of_pressure: [f32; 3],
    /// Section modulus `π r³ / 4`, m³ (breaks, § 10.3).
    pub section_modulus_m3: f32,
    /// The wind sample point the bone is lumped to.
    pub sample: u8,
    /// Depth in the hierarchy (a root is 0).
    pub depth: u8,
}

impl PlantBone {
    /// The bone's unit rest direction.
    pub fn direction(&self) -> [f64; 3] {
        normalize(sub(self.tip.map(f64::from), self.pivot.map(f64::from)))
    }

    /// The second bending axis, `direction × axis0`.
    pub fn axis1(&self) -> [f64; 3] {
        cross(self.direction(), self.axis0.map(f64::from))
    }

    /// The bone length, meters.
    pub fn length(&self) -> f64 {
        let d = sub(self.tip.map(f64::from), self.pivot.map(f64::from));
        dot(d, d).sqrt()
    }
}

/// One cooked mode.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PlantMode {
    /// Angular frequency `ω`, rad/s.
    pub omega: f32,
    /// Damping ratio `ζ`.
    pub zeta: f32,
    /// Modal participation factor `Γ_k = φ_kᵀ M r` for a unit base acceleration along x, y, z
    /// (§ 5.7): the mode's force is `−Γ_k · a_g`.
    pub participation: [f32; 3],
}

/// The plant's bounding cylinder (vertical, from the root).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PlantCylinder {
    /// Base center, object space.
    pub base: [f32; 3],
    /// Radius, meters.
    pub radius: f32,
    /// Height above the base, meters.
    pub height: f32,
}

/// Per-cluster-group motion bounds (spec 141 § 8.1).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ClusterGroupBounds {
    /// The group of every cluster of the plant's meshlet mesh, in cluster order.
    pub cluster_group: Vec<u8>,
    /// Number of groups (≤ [`MAX_CLUSTER_GROUPS`]).
    pub group_count: u8,
    /// `m_g,k`: the largest displacement any vertex of group `g` takes per unit modal coordinate
    /// `k` (with the arc correction), group-major (`g * modes + k`).
    pub mode_bounds: Vec<f32>,
}

/// A vertex's two-influence binding (spec 141 § 3.1).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VertexBinding {
    /// The bone.
    pub bone: u16,
    /// The weight of the bone's parent, 0..=255 for 0..=1 (0 for a root bone).
    pub parent_weight: u8,
}

/// A cooked plant (`.plantdyn.bin`).
#[derive(Clone, Debug, PartialEq)]
pub struct PlantDynamics {
    /// The preset name.
    pub preset: String,
    /// The preset's run-time constants.
    pub params: PlantRuntimeParams,
    /// Bones, parent first.
    pub bones: Vec<PlantBone>,
    /// Total mass, kg.
    pub total_mass_kg: f32,
    /// The bounding cylinder.
    pub cylinder: PlantCylinder,
    /// Wind sample points (root, mid trunk, lower crown, upper crown), object space.
    pub sample_points: Vec<[f32; 3]>,
    /// Modes, lowest frequency first.
    pub modes: Vec<PlantMode>,
    /// Angle shapes `φ_k(b)`, mode-major (`k * bones + b`).
    pub angle_shapes: Vec<[f32; 2]>,
    /// Tip displacement shapes `d_k(b)`, mode-major.
    pub displacement_shapes: Vec<[f32; 3]>,
    /// Wind projections `W_k,s`, mode-major (`k * samples + s`).
    pub wind_projections: Vec<[f32; 3]>,
    /// Static residual `R_b,s` (`b * samples + s`): rows are the bone's two angles, columns the
    /// force axes x, y, z.
    pub residual: Vec<[[f32; 3]; 2]>,
    /// Cluster-group motion bounds.
    pub cluster_groups: ClusterGroupBounds,
    /// The vertex binding stream, one entry per vertex of the bound mesh.
    pub binding: Vec<VertexBinding>,
}

/// The `regia upgrade-project` probe: `Ok(Some(version))` for a `.plantdyn.bin`, `Ok(None)` for
/// other bytes.
///
/// # Errors
///
/// Never; the signature matches the registry's probe.
pub fn plantdyn_bin_file_version(bytes: &[u8]) -> Result<Option<u32>, String> {
    if bytes.len() < 8 || bytes[..4] != PLANTDYN_MAGIC {
        return Ok(None);
    }
    Ok(Some(u32::from_le_bytes([bytes[4], bytes[5], bytes[6], bytes[7]])))
}

/// The binary layout, field by field (`check-formats` row `plantdyn-bin`).
pub fn plantdyn_bin_schema_fingerprint() -> String {
    format!(
        "RPDY;v{PLANTDYN_BIN_FORMAT_VERSION};u8 preset_len;utf8 preset;f32 drag_coefficient;f32 reconfiguration_exponent;\
         f32 leaf_width_m;f32 alpha_max_rad;f32 modulus_of_rupture_pa;u8 breakable;u16 bones;u8 modes;u8 samples;\
         u8 groups;u32 clusters;u32 vertices;f32 total_mass_kg;f32x3 cylinder_base;f32 cylinder_radius;\
         f32 cylinder_height;samples*f32x3 sample_points;bones*(u16 parent;f32x3 pivot;f32x3 tip;f32x3 axis0;\
         f32 radius_m;f32 capsule_radius_m;f32 mass_kg;f32 stiffness;f32 drag_area_m2;f32x3 center_of_pressure;\
         f32 section_modulus_m3;u8 sample;u8 depth);modes*(f32 omega;f32 zeta;f32x3 participation);\
         modes*bones*f32x2 angle_shapes;modes*bones*f32x3 displacement_shapes;modes*samples*f32x3 wind_projections;\
         bones*samples*f32x6 residual;clusters*u8 cluster_group;groups*modes*f32 mode_bounds;\
         vertices*(u16 bone;u8 parent_weight);no trailing bytes"
    )
}

/// The `from` versions with a migration step: none (v1 is the first version).
pub fn plantdyn_bin_migration_sources() -> Vec<u32> {
    Vec::new()
}

struct Writer(Vec<u8>);

impl Writer {
    fn u8(&mut self, v: u8) {
        self.0.push(v);
    }
    fn u16(&mut self, v: u16) {
        self.0.extend_from_slice(&v.to_le_bytes());
    }
    fn u32(&mut self, v: u32) {
        self.0.extend_from_slice(&v.to_le_bytes());
    }
    fn f32(&mut self, v: f32) {
        self.0.extend_from_slice(&v.to_le_bytes());
    }
    fn f32s(&mut self, v: &[f32]) {
        for x in v {
            self.f32(*x);
        }
    }
}

struct Reader<'a> {
    bytes: &'a [u8],
    at: usize,
}

impl Reader<'_> {
    fn left(&self) -> usize {
        self.bytes.len() - self.at
    }
    fn take(&mut self, n: usize) -> Result<&[u8], PlantDynError> {
        if self.left() < n {
            return Err(PlantDynError::Invalid(format!(
                "truncated at byte {} (needs {n} more, {} left)",
                self.at,
                self.left()
            )));
        }
        let s = &self.bytes[self.at..self.at + n];
        self.at += n;
        Ok(s)
    }
    fn u8(&mut self) -> Result<u8, PlantDynError> {
        Ok(self.take(1)?[0])
    }
    fn u16(&mut self) -> Result<u16, PlantDynError> {
        let b = self.take(2)?;
        Ok(u16::from_le_bytes([b[0], b[1]]))
    }
    fn u32(&mut self) -> Result<u32, PlantDynError> {
        let b = self.take(4)?;
        Ok(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    }
    fn f32(&mut self, what: &str) -> Result<f32, PlantDynError> {
        let b = self.take(4)?;
        let v = f32::from_le_bytes([b[0], b[1], b[2], b[3]]);
        if v.is_finite() {
            Ok(v)
        } else {
            Err(PlantDynError::Invalid(format!("`{what}` is not finite")))
        }
    }
    fn f32x3(&mut self, what: &str) -> Result<[f32; 3], PlantDynError> {
        Ok([self.f32(what)?, self.f32(what)?, self.f32(what)?])
    }
    /// Checks that `count` records of `size` bytes fit before allocating them.
    fn need(&self, count: usize, size: usize, what: &str) -> Result<(), PlantDynError> {
        match count.checked_mul(size) {
            Some(n) if n <= self.left() => Ok(()),
            _ => Err(PlantDynError::Invalid(format!(
                "{count} {what} do not fit in the {} bytes left",
                self.left()
            ))),
        }
    }
}

impl PlantDynamics {
    /// Bones in the model.
    pub fn bone_count(&self) -> usize {
        self.bones.len()
    }

    /// Modes in the model.
    pub fn mode_count(&self) -> usize {
        self.modes.len()
    }

    /// Wind sample points in the model.
    pub fn sample_count(&self) -> usize {
        self.sample_points.len()
    }

    /// The frequency of mode `k` in Hz (`ω / 2π`); 0 past the last mode.
    pub fn frequency_hz(&self, k: usize) -> f64 {
        self.modes
            .get(k)
            .map_or(0.0, |m| f64::from(m.omega) / std::f64::consts::TAU)
    }

    /// The angle shape `φ_k(b)`.
    pub fn angle_shape(&self, k: usize, b: usize) -> [f32; 2] {
        self.angle_shapes[k * self.bones.len() + b]
    }

    /// The displayed joint angles `α(b) = Σ_k φ_k(b) q_k + Σ_s R_b,s F_s` for modal coordinates
    /// `q` (missing entries are 0) and sample-point forces `forces` in newtons (missing entries are
    /// 0), before the soft clamp.
    pub fn bone_angles(&self, q: &[f64], forces: &[[f64; 3]]) -> Vec<[f64; 2]> {
        let nb = self.bones.len();
        let ns = self.sample_points.len();
        let mut out = vec![[0.0f64; 2]; nb];
        for (k, qk) in q.iter().enumerate().take(self.modes.len()) {
            let shapes = &self.angle_shapes[k * nb..(k + 1) * nb];
            for (a, phi) in out.iter_mut().zip(shapes) {
                a[0] += f64::from(phi[0]) * qk;
                a[1] += f64::from(phi[1]) * qk;
            }
        }
        for (b, a) in out.iter_mut().enumerate() {
            for (s, f) in forces.iter().enumerate().take(ns) {
                let r = &self.residual[b * ns + s];
                for (row, value) in r.iter().zip(a.iter_mut()) {
                    *value += f64::from(row[0]) * f[0] + f64::from(row[1]) * f[1] + f64::from(row[2]) * f[2];
                }
            }
        }
        out
    }

    /// Bone transforms for joint angles `angles` (spec 141 § 4.3): each joint rotates by the
    /// rotation vector `α0 axis0 + α1 axis1` about its rest pivot, composed along the chain. With
    /// `soft_clamp`, `|α|` is first limited to `α_max tanh(|α| / α_max)` with the preset's `α_max`.
    pub fn pose(&self, angles: &[[f64; 2]], soft_clamp: bool) -> Vec<BonePose> {
        let alpha_max = f64::from(self.params.alpha_max_rad).max(1e-6);
        let mut poses: Vec<BonePose> = Vec::with_capacity(self.bones.len());
        for (b, bone) in self.bones.iter().enumerate() {
            let a = angles.get(b).copied().unwrap_or([0.0; 2]);
            let (ax0, ax1) = (bone.axis0.map(f64::from), bone.axis1());
            let mut v = [0, 1, 2].map(|k| a[0] * ax0[k] + a[1] * ax1[k]);
            if soft_clamp {
                let m = dot(v, v).sqrt();
                if m > 0.0 {
                    v = scale(v, alpha_max * (m / alpha_max).tanh() / m);
                }
            }
            let local = rotation_matrix(v);
            let rest = bone.pivot.map(f64::from);
            let pose = match poses.get(usize::from(bone.parent)) {
                Some(parent) if bone.parent != NO_PARENT => parent.child(&local, rest),
                _ => BonePose::identity(rest).child(&local, rest),
            };
            poses.push(pose);
        }
        poses
    }

    /// The posed position of vertex `vertex` at rest position `rest` under `poses` (linear blend of
    /// its bone and the bone's parent by the cooked weight).
    pub fn deform_vertex(&self, poses: &[BonePose], vertex: usize, rest: [f64; 3]) -> [f64; 3] {
        let Some(binding) = self.binding.get(vertex) else {
            return rest;
        };
        let b = usize::from(binding.bone);
        let Some(own) = poses.get(b) else {
            return rest;
        };
        let p_own = own.transform(rest);
        let w = f64::from(binding.parent_weight) / 255.0;
        let parent = self.bones.get(b).map_or(NO_PARENT, |bone| bone.parent);
        match poses.get(usize::from(parent)) {
            Some(par) if parent != NO_PARENT && w > 0.0 => {
                let p_par = par.transform(rest);
                [0, 1, 2].map(|k| (1.0 - w) * p_own[k] + w * p_par[k])
            }
            _ => p_own,
        }
    }

    /// The motion radius of cluster group `group` for modal coordinates `q`:
    /// `Σ_k |q_k| m_g,k` (spec 141 § 8.1, without the contact and flutter terms).
    pub fn group_radius(&self, group: usize, q: &[f64]) -> f64 {
        let k = self.modes.len();
        self.cluster_groups
            .mode_bounds
            .get(group * k..(group + 1) * k)
            .map_or(0.0, |m| {
                m.iter().zip(q).map(|(m, q)| f64::from(*m) * q.abs()).sum()
            })
    }

    /// The canonical `.plantdyn.bin` bytes.
    pub fn to_bytes(&self) -> Vec<u8> {
        let mut w = Writer(Vec::with_capacity(self.byte_size_hint()));
        w.0.extend_from_slice(&PLANTDYN_MAGIC);
        w.u32(PLANTDYN_BIN_FORMAT_VERSION);
        let preset = self.preset.as_bytes();
        let preset = &preset[..preset.len().min(MAX_PRESET_BYTES)];
        w.u8(preset.len() as u8);
        w.0.extend_from_slice(preset);
        let p = &self.params;
        w.f32s(&[
            p.drag_coefficient,
            p.reconfiguration_exponent,
            p.leaf_width_m,
            p.alpha_max_rad,
            p.modulus_of_rupture_pa,
        ]);
        w.u8(u8::from(p.breakable));
        w.u16(self.bones.len() as u16);
        w.u8(self.modes.len() as u8);
        w.u8(self.sample_points.len() as u8);
        w.u8(self.cluster_groups.group_count);
        w.u32(self.cluster_groups.cluster_group.len() as u32);
        w.u32(self.binding.len() as u32);
        w.f32(self.total_mass_kg);
        w.f32s(&self.cylinder.base);
        w.f32(self.cylinder.radius);
        w.f32(self.cylinder.height);
        for s in &self.sample_points {
            w.f32s(s);
        }
        for b in &self.bones {
            w.u16(b.parent);
            w.f32s(&b.pivot);
            w.f32s(&b.tip);
            w.f32s(&b.axis0);
            w.f32s(&[
                b.radius_m,
                b.capsule_radius_m,
                b.mass_kg,
                b.stiffness,
                b.drag_area_m2,
            ]);
            w.f32s(&b.center_of_pressure);
            w.f32(b.section_modulus_m3);
            w.u8(b.sample);
            w.u8(b.depth);
        }
        for m in &self.modes {
            w.f32(m.omega);
            w.f32(m.zeta);
            w.f32s(&m.participation);
        }
        for a in &self.angle_shapes {
            w.f32s(a);
        }
        for d in &self.displacement_shapes {
            w.f32s(d);
        }
        for p in &self.wind_projections {
            w.f32s(p);
        }
        for r in &self.residual {
            w.f32s(&r[0]);
            w.f32s(&r[1]);
        }
        w.0.extend_from_slice(&self.cluster_groups.cluster_group);
        w.f32s(&self.cluster_groups.mode_bounds);
        for v in &self.binding {
            w.u16(v.bone);
            w.u8(v.parent_weight);
        }
        w.0
    }

    fn byte_size_hint(&self) -> usize {
        let (b, k, s) = (self.bones.len(), self.modes.len(), self.sample_points.len());
        128 + s * 12
            + b * 80
            + k * 20
            + k * b * 20
            + k * s * 12
            + b * s * 24
            + self.cluster_groups.cluster_group.len()
            + self.cluster_groups.mode_bounds.len() * 4
            + self.binding.len() * 3
    }

    /// Reads `.plantdyn.bin` bytes.
    ///
    /// # Errors
    ///
    /// [`PlantDynError::NotAPlant`] for another file, `Version` for another version,
    /// `RigTooLarge` for more than [`MAX_PLANT_BONES`] bones, `Invalid` for a truncated file, a
    /// count, index or value out of range, or trailing bytes.
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, PlantDynError> {
        let _span = tracing::trace_span!("foliage_dynamics::from_bytes", bytes = bytes.len()).entered();
        if bytes.len() < 8 || bytes[..4] != PLANTDYN_MAGIC {
            return Err(PlantDynError::NotAPlant("no RPDY magic".into()));
        }
        let mut r = Reader { bytes, at: 4 };
        let version = r.u32()?;
        if version != PLANTDYN_BIN_FORMAT_VERSION {
            return Err(PlantDynError::Version {
                found: version,
                expected: PLANTDYN_BIN_FORMAT_VERSION,
            });
        }
        let preset_len = usize::from(r.u8()?);
        if preset_len > MAX_PRESET_BYTES {
            return Err(PlantDynError::Invalid(format!(
                "preset name of {preset_len} bytes"
            )));
        }
        let preset = std::str::from_utf8(r.take(preset_len)?)
            .map_err(|_| PlantDynError::Invalid("preset name is not UTF-8".into()))?
            .to_owned();
        let params = PlantRuntimeParams {
            drag_coefficient: r.f32("drag_coefficient")?,
            reconfiguration_exponent: r.f32("reconfiguration_exponent")?,
            leaf_width_m: r.f32("leaf_width_m")?,
            alpha_max_rad: r.f32("alpha_max_rad")?,
            modulus_of_rupture_pa: r.f32("modulus_of_rupture_pa")?,
            breakable: match r.u8()? {
                0 => false,
                1 => true,
                v => return Err(PlantDynError::Invalid(format!("`breakable` is {v}"))),
            },
        };
        if params.alpha_max_rad <= 0.0 {
            return Err(PlantDynError::Invalid("`alpha_max_rad` must be positive".into()));
        }
        let nb = usize::from(r.u16()?);
        let nk = usize::from(r.u8()?);
        let ns = usize::from(r.u8()?);
        let ng = usize::from(r.u8()?);
        let nc = r.u32()? as usize;
        let nv = r.u32()? as usize;
        if nb > MAX_PLANT_BONES {
            return Err(PlantDynError::RigTooLarge { bones: nb });
        }
        if nb == 0 {
            return Err(PlantDynError::Invalid("no bones".into()));
        }
        if nk == 0 || nk > MAX_PLANT_MODES || nk > 2 * nb {
            return Err(PlantDynError::Invalid(format!("{nk} modes for {nb} bones")));
        }
        if ns == 0 || ns > MAX_WIND_SAMPLES {
            return Err(PlantDynError::Invalid(format!("{ns} wind sample points")));
        }
        if ng > MAX_CLUSTER_GROUPS || (nc > 0 && ng == 0) {
            return Err(PlantDynError::Invalid(format!(
                "{ng} cluster groups for {nc} clusters"
            )));
        }
        let total_mass_kg = r.f32("total_mass_kg")?;
        let cylinder = PlantCylinder {
            base: r.f32x3("cylinder_base")?,
            radius: r.f32("cylinder_radius")?,
            height: r.f32("cylinder_height")?,
        };
        let mut sample_points = Vec::with_capacity(ns);
        for _ in 0..ns {
            sample_points.push(r.f32x3("sample_points")?);
        }
        r.need(nb, 80, "bones")?;
        let mut bones: Vec<PlantBone> = Vec::with_capacity(nb);
        for i in 0..nb {
            let bone = PlantBone {
                parent: r.u16()?,
                pivot: r.f32x3("pivot")?,
                tip: r.f32x3("tip")?,
                axis0: r.f32x3("axis0")?,
                radius_m: r.f32("radius_m")?,
                capsule_radius_m: r.f32("capsule_radius_m")?,
                mass_kg: r.f32("mass_kg")?,
                stiffness: r.f32("stiffness")?,
                drag_area_m2: r.f32("drag_area_m2")?,
                center_of_pressure: r.f32x3("center_of_pressure")?,
                section_modulus_m3: r.f32("section_modulus_m3")?,
                sample: r.u8()?,
                depth: r.u8()?,
            };
            check_bone(i, &bone, &bones, ns)?;
            bones.push(bone);
        }
        r.need(nk, 20, "modes")?;
        let mut modes = Vec::with_capacity(nk);
        for _ in 0..nk {
            let mode = PlantMode {
                omega: r.f32("omega")?,
                zeta: r.f32("zeta")?,
                participation: r.f32x3("participation")?,
            };
            if mode.omega <= 0.0 || !(0.0..=2.0).contains(&mode.zeta) {
                return Err(PlantDynError::Invalid(format!(
                    "mode with omega {} and zeta {}",
                    mode.omega, mode.zeta
                )));
            }
            modes.push(mode);
        }
        r.need(nk * nb, 8, "angle shapes")?;
        let mut angle_shapes = Vec::with_capacity(nk * nb);
        for _ in 0..nk * nb {
            angle_shapes.push([r.f32("angle_shapes")?, r.f32("angle_shapes")?]);
        }
        r.need(nk * nb, 12, "displacement shapes")?;
        let mut displacement_shapes = Vec::with_capacity(nk * nb);
        for _ in 0..nk * nb {
            displacement_shapes.push(r.f32x3("displacement_shapes")?);
        }
        let mut wind_projections = Vec::with_capacity(nk * ns);
        for _ in 0..nk * ns {
            wind_projections.push(r.f32x3("wind_projections")?);
        }
        r.need(nb * ns, 24, "residual entries")?;
        let mut residual = Vec::with_capacity(nb * ns);
        for _ in 0..nb * ns {
            residual.push([r.f32x3("residual")?, r.f32x3("residual")?]);
        }
        r.need(nc, 1, "cluster groups")?;
        let cluster_group = r.take(nc)?.to_vec();
        if let Some(g) = cluster_group.iter().find(|g| usize::from(**g) >= ng) {
            return Err(PlantDynError::Invalid(format!("cluster group {g} of {ng}")));
        }
        r.need(ng * nk, 4, "group bounds")?;
        let mut mode_bounds = Vec::with_capacity(ng * nk);
        for _ in 0..ng * nk {
            let m = r.f32("mode_bounds")?;
            if m < 0.0 {
                return Err(PlantDynError::Invalid("negative mode bound".into()));
            }
            mode_bounds.push(m);
        }
        r.need(nv, 3, "vertex bindings")?;
        let mut binding = Vec::with_capacity(nv);
        for _ in 0..nv {
            let v = VertexBinding {
                bone: r.u16()?,
                parent_weight: r.u8()?,
            };
            if usize::from(v.bone) >= nb {
                return Err(PlantDynError::Invalid(format!(
                    "vertex bound to bone {} of {nb}",
                    v.bone
                )));
            }
            binding.push(v);
        }
        if r.left() != 0 {
            return Err(PlantDynError::Invalid(format!("{} trailing bytes", r.left())));
        }
        Ok(Self {
            preset,
            params,
            bones,
            total_mass_kg,
            cylinder,
            sample_points,
            modes,
            angle_shapes,
            displacement_shapes,
            wind_projections,
            residual,
            cluster_groups: ClusterGroupBounds {
                cluster_group,
                group_count: ng as u8,
                mode_bounds,
            },
            binding,
        })
    }
}

fn check_bone(
    i: usize,
    bone: &PlantBone,
    earlier: &[PlantBone],
    samples: usize,
) -> Result<(), PlantDynError> {
    let bad = |what: &str| Err(PlantDynError::Invalid(format!("bone {i}: {what}")));
    let depth = if bone.parent == NO_PARENT {
        0
    } else if usize::from(bone.parent) >= i {
        return bad("parent is not an earlier bone");
    } else {
        usize::from(earlier[usize::from(bone.parent)].depth) + 1
    };
    if usize::from(bone.depth) != depth {
        return bad("depth does not match its parent");
    }
    if usize::from(bone.sample) >= samples {
        return bad("sample point out of range");
    }
    let len = bone.length();
    if len.is_nan() || len <= 1e-6 {
        return bad("zero length");
    }
    let a0 = bone.axis0.map(f64::from);
    if (dot(a0, a0).sqrt() - 1.0).abs() > 1e-3 || dot(a0, bone.direction()).abs() > 1e-3 {
        return bad("axis0 is not a unit axis perpendicular to the bone");
    }
    if !(bone.mass_kg > 0.0 && bone.stiffness > 0.0 && bone.radius_m > 0.0) {
        return bad("mass, stiffness and radius must be positive");
    }
    if bone.capsule_radius_m < bone.radius_m || bone.drag_area_m2 < 0.0 || bone.section_modulus_m3 < 0.0 {
        return bad("capsule, drag area or section modulus out of range");
    }
    Ok(())
}
