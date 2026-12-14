// SPDX-License-Identifier: MPL-2.0
//! Oracle for compat set C14: test-only copies of a partner game's integer debris chunk step, the
//! pure part of its per-tick chunk pass, its unit conversions and its integer height edits.
//! `compat_contract::fixed_chunks` drives `regia_phys_core::debris::fixed` and
//! `regia_phys_core::geom::height_edit` with the same seeded inputs and compares every integer
//! exactly and every `f32` by its bits.
//!
//! The arithmetic is kept as the partner has it: same operation order, same integer widths, same
//! saturating and wrapping operations, same constants. The partner's runtime state is replaced by
//! [`Entity`], a flat stand-in holding exactly the fields the chunk pass reads and writes (test
//! data, not an engine type); its floor sampler and its settle-hold check become closures.

pub const SETTLE_TICKS: u8 = 8;
const TICK_HZ: i64 = 60;
const Q: i64 = 1024;
const RESTITUTION_NUM: i32 = 64;
const FRICTION_NUM: i32 = 220;
const SPIN_DAMP_NUM: i32 = 200;
const FRACTION_DEN: i32 = 256;

/// Safety clamp on edited heights (meters in mm): digging stops here.
pub const MIN_HEIGHT_MM: i32 = -1_000_000;
pub const MAX_HEIGHT_MM: i32 = 1_000_000;

/// The chunk fields the step reads and writes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ChunkInfo {
    pub settled: bool,
    pub pos_mm: [i32; 3],
    /// mm/tick in Q10.
    pub vel_q: [i32; 3],
    pub ang_mrad: [i32; 3],
    /// mrad/tick in Q10.
    pub spin_q: [i32; 3],
    pub half_mm: [i32; 3],
    pub settle_ticks: u8,
}

pub fn mm_to_m(mm: i32) -> f32 {
    mm as f32 / 1000.0
}

pub fn m_to_mm(m: f32) -> i32 {
    if !m.is_finite() {
        return 0;
    }
    (m * 1000.0).round() as i32
}

pub fn horizontal_radius_m(half_mm: [i32; 3]) -> f32 {
    let x = half_mm[0].unsigned_abs() as f32 / 1000.0;
    let z = half_mm[2].unsigned_abs() as f32 / 1000.0;
    (x * x + z * z).sqrt().max(0.3)
}

pub fn orientation_rad(ang_mrad: [i32; 3]) -> [f32; 3] {
    [
        ang_mrad[0] as f32 / 1000.0,
        ang_mrad[1] as f32 / 1000.0,
        ang_mrad[2] as f32 / 1000.0,
    ]
}

pub fn velocity_m_s(vel_q: [i32; 3]) -> [f32; 3] {
    let scale = (TICK_HZ as f32) / (Q as f32) / 1000.0;
    [
        vel_q[0] as f32 * scale,
        vel_q[1] as f32 * scale,
        vel_q[2] as f32 * scale,
    ]
}

pub fn step(info: &mut ChunkInfo, gravity_m_s2: f32, ground_y_m: f32) {
    if info.settled {
        return;
    }
    let g = if gravity_m_s2.is_finite() {
        gravity_m_s2
    } else {
        9.81
    };
    let g_mm_s2 = (g * 1000.0).round() as i64;
    let g_q = g_mm_s2 * Q / (TICK_HZ * TICK_HZ);
    info.vel_q[1] = info.vel_q[1].saturating_sub(g_q as i32);
    for axis in 0..3 {
        let delta = i64::from(info.vel_q[axis]) / Q;
        info.pos_mm[axis] = info.pos_mm[axis].saturating_add(delta as i32);
        let turn = i64::from(info.spin_q[axis]) / Q;
        info.ang_mrad[axis] = info.ang_mrad[axis].wrapping_add(turn as i32);
    }
    let floor = m_to_mm(ground_y_m) + info.half_mm[1].max(0);
    if info.pos_mm[1] > floor {
        info.settle_ticks = 0;
        return;
    }
    info.pos_mm[1] = floor;
    if info.vel_q[1] < 0 {
        info.vel_q[1] = damp(info.vel_q[1], -RESTITUTION_NUM);
    }
    info.vel_q[0] = damp(info.vel_q[0], FRICTION_NUM);
    info.vel_q[2] = damp(info.vel_q[2], FRICTION_NUM);
    for spin in &mut info.spin_q {
        *spin = damp(*spin, SPIN_DAMP_NUM);
    }
    let speed: i64 = info.vel_q.iter().map(|v| i64::from(v.unsigned_abs())).sum();
    let spin: i64 = info.spin_q.iter().map(|v| i64::from(v.unsigned_abs())).sum();
    if speed < 3_500 && spin < 8_000 {
        info.settle_ticks = info.settle_ticks.saturating_add(1);
        if info.settle_ticks >= SETTLE_TICKS {
            info.settled = true;
            info.vel_q = [0; 3];
            info.spin_q = [0; 3];
        }
    } else {
        info.settle_ticks = 0;
    }
}

fn damp(value: i32, num: i32) -> i32 {
    ((i64::from(value) * i64::from(num)) / i64::from(FRACTION_DEN)) as i32
}

/// One runtime entity as the chunk pass reads and writes it.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Entity {
    pub entity_id: u32,
    pub dead: bool,
    pub chunk: Option<ChunkInfo>,
    pub position: [f32; 3],
    pub orientation: [f32; 3],
    pub velocity: [f32; 3],
    pub collision_radius: f32,
}

/// Fly unsettled chunks, then write the pose the snapshot reads. `ground(x, z)` is the floor
/// sampler's height; `under_a_hull(pos, radius)` is the settle-hold check.
pub fn advance_chunks(
    runtime_entities: &mut [Entity],
    gravity: f32,
    ground: &dyn Fn(f32, f32) -> f32,
    under_a_hull: &mut dyn FnMut([f32; 3], f32) -> bool,
) {
    let ids: Vec<u32> = runtime_entities
        .iter()
        .filter(|entity| entity.chunk.is_some_and(|info| !info.settled) && !entity.dead)
        .map(|entity| entity.entity_id)
        .collect();
    for id in ids {
        let Some(entity) = runtime_entities.iter().find(|e| e.entity_id == id) else {
            continue;
        };
        let Some(mut info) = entity.chunk else {
            continue;
        };
        let ground = ground(mm_to_m(info.pos_mm[0]), mm_to_m(info.pos_mm[2]));
        step(&mut info, gravity, ground);
        let pos = [
            mm_to_m(info.pos_mm[0]),
            mm_to_m(info.pos_mm[1]),
            mm_to_m(info.pos_mm[2]),
        ];
        let radius = horizontal_radius_m(info.half_mm);
        if info.settled && under_a_hull(pos, radius) {
            info.settled = false;
        }
        let ori = orientation_rad(info.ang_mrad);
        let vel = velocity_m_s(info.vel_q);
        let Some(entity) = runtime_entities.iter_mut().find(|e| e.entity_id == id) else {
            continue;
        };
        entity.chunk = Some(info);
        entity.position = pos;
        entity.orientation = ori;
        entity.velocity = vel;
        entity.collision_radius = radius;
    }
}

pub fn dig_crater(
    heights_mm: &mut [i32],
    side: usize,
    cx: i32,
    cz: i32,
    radius_cells: u32,
    depth_mm: u32,
) -> Vec<(i32, i32)> {
    edit_cone(heights_mm, side, cx, cz, radius_cells, depth_mm as i32)
}

pub fn raise_berm(
    heights_mm: &mut [i32],
    side: usize,
    cx: i32,
    cz: i32,
    radius_cells: u32,
    depth_mm: u32,
) -> Vec<(i32, i32)> {
    let mut dirty = Vec::new();
    if radius_cells == 0 || depth_mm == 0 {
        return dirty;
    }
    let outer = radius_cells as i64 + 2;
    if side == 0 || heights_mm.len() != side * side {
        return dirty;
    }
    for z in (cz - outer as i32)..=(cz + outer as i32) {
        for x in (cx - outer as i32)..=(cx + outer as i32) {
            if x < 0 || z < 0 || x >= side as i32 || z >= side as i32 {
                continue;
            }
            let dx = x as i64 - cx as i64;
            let dz = z as i64 - cz as i64;
            let d2 = dx * dx + dz * dz;
            let r = radius_cells as i64;
            if d2 <= r * r || d2 > outer * outer {
                continue;
            }
            let lift = depth_mm as i64 * (outer * outer - d2) / (2 * outer * outer);
            if lift <= 0 {
                continue;
            }
            let i = z as usize * side + x as usize;
            heights_mm[i] =
                (heights_mm[i] as i64 + lift).clamp(MIN_HEIGHT_MM as i64, MAX_HEIGHT_MM as i64) as i32;
            dirty.push((x, z));
        }
    }
    dirty
}

pub fn edit_cone(
    heights_mm: &mut [i32],
    side: usize,
    cx: i32,
    cz: i32,
    radius_cells: u32,
    depth_mm: i32,
) -> Vec<(i32, i32)> {
    let mut dirty = Vec::new();
    if radius_cells == 0 || depth_mm == 0 {
        return dirty;
    }
    if side == 0 || heights_mm.len() != side * side {
        return dirty;
    }
    let r = radius_cells as i64;
    let r2 = r * r;
    for z in (cz - radius_cells as i32)..=(cz + radius_cells as i32) {
        for x in (cx - radius_cells as i32)..=(cx + radius_cells as i32) {
            if x < 0 || z < 0 || x >= side as i32 || z >= side as i32 {
                continue;
            }
            let dx = x as i64 - cx as i64;
            let dz = z as i64 - cz as i64;
            let d2 = dx * dx + dz * dz;
            if d2 > r2 {
                continue;
            }
            let delta = depth_mm as i64 * (r2 - d2) / r2;
            if delta <= 0 {
                continue;
            }
            let i = z as usize * side + x as usize;
            let next = heights_mm[i] as i64 - delta;
            heights_mm[i] = next.clamp(MIN_HEIGHT_MM as i64, MAX_HEIGHT_MM as i64) as i32;
            dirty.push((x, z));
        }
    }
    dirty
}
