// SPDX-License-Identifier: MPL-2.0
//! A binary tree over the light list for importance-sampling lights by where they are as well as
//! how bright (ADR-16277).
//!
//! The frame's power table picks a light by brightness alone, so in a scene with many small
//! lights a far bright light wins most samples everywhere and the near dim lights it should lose
//! to are picked rarely, in large rare samples. The tree instead walks from each surface down a
//! hierarchy over the lights, each branch taken in proportion to what its lights would give
//! there, so near lights are favoured and far ones are not.
//!
//! ## Provenance
//!
//! Conty Estevez and Kulla, "Importance Sampling of Many Lights with Adaptive Tree Splitting",
//! HPG 2018: a tree over the lights walked from each shading point, a branch weighted by its
//! lights' power over their squared distance. Written from the paper. The approach was also seen
//! in the RayEngine renderer's light tree (Apache-2.0), read as an idea source only; the code here
//! is Regia's own.

use regia_core::glam::Vec3;

use super::{ManyLight, Rng, luminance};

/// The share of candidates drawn from the plain power table rather than the tree: a defensive
/// mixture (Hesterberg 1995). The tree's guess can be badly wrong for one light — a spot aimed at
/// the surface from far away, among near lights aimed elsewhere — and this bounds how rare any
/// single light can get.
pub const POWER_SHARE: f32 = 0.125;

/// The lowest value the orientation bound's cosine may fall to. A surface sees a light exactly
/// edge-on (or from behind) at cosine 0, which the bound alone would write off entirely; flooring
/// it here keeps such a light's weight small but positive. That matters because the sampler's
/// target keeps a light's support positive behind the shading normal (ADR-2652), so the tree must
/// too, or resampling against it would be biased.
const LOWEST_COSINE: f32 = 0.2;

/// One tree node: the box around its lights and their total power. An empty node has an inverted
/// box and zero power.
#[derive(Clone, Copy, Debug, Default)]
struct TreeNode {
    box_min: [f32; 3],
    box_max: [f32; 3],
    power: f32,
}

impl TreeNode {
    const EMPTY: Self = Self {
        box_min: [f32::INFINITY; 3],
        box_max: [f32::NEG_INFINITY; 3],
        power: 0.0,
    };
}

/// A full binary tree over the sampled lights, laid out as a heap (node 1 is the root, node `n`'s
/// children are `2n` and `2n + 1`), so it holds no pointers and can be rebuilt from the light list
/// whenever the lights move. The leaves are the next power of two at or above the light count,
/// ordered along a Morton curve so lights near each other in space sit side by side.
#[derive(Clone, Debug)]
pub struct LightTree {
    /// Nodes of the heap; index 0 is unused.
    nodes: Vec<TreeNode>,
    /// Leaf slots (a power of two, at least one).
    leaf_count: u32,
    /// Items (sampled lights) in the tree.
    item_count: u32,
    /// Leaf slot to item index ([`u32::MAX`] for an empty slot beyond the last light).
    slot_of_item: Vec<u32>,
    /// Item index to leaf slot.
    item_slot: Vec<u32>,
    /// Item index to the original light index in the frame's list.
    item_light: Vec<u32>,
    /// Cumulative power over the items, in item order, for the power-table mixture.
    power_cdf: Vec<f32>,
}

impl LightTree {
    /// Builds the tree over the sampled lights of `lights` (points and spots; fitted emitters are
    /// left out because the sampler never picks them). The returned light indices are indices into
    /// `lights`.
    #[must_use]
    pub fn build(lights: &[ManyLight]) -> Self {
        let item_light: Vec<u32> = (0..lights.len() as u32)
            .filter(|&i| lights[i as usize].sampled())
            .collect();
        let item_count = item_light.len() as u32;
        let leaf_count = leaf_count(item_count);
        let mut nodes = vec![TreeNode::EMPTY; leaf_count as usize * 2];
        let power: Vec<f32> = item_light
            .iter()
            .map(|&i| usable_power(&lights[i as usize]))
            .collect();

        // The lights' own box, to place each within the Morton curve on one scale for all three
        // axes (the longest side), so the curve follows real distances rather than stretching each
        // axis to fill its range.
        let mut low = Vec3::splat(f32::INFINITY);
        let mut high = Vec3::splat(f32::NEG_INFINITY);
        for &i in &item_light {
            let p = position(&lights[i as usize]);
            if p.is_finite() {
                low = low.min(p);
                high = high.max(p);
            }
        }
        let size = (high.x - low.x).max(high.y - low.y).max(high.z - low.z).max(1e-6);

        // Morton-sort the items: near lights end up near each other in leaf order.
        let mut order: Vec<u32> = (0..item_count).collect();
        order.sort_by_key(|&item| {
            let p = position(&lights[item_light[item as usize] as usize]);
            morton(((p - low) / size).clamp(Vec3::ZERO, Vec3::ONE))
        });

        let mut slot_of_item = vec![u32::MAX; leaf_count as usize];
        let mut item_slot = vec![u32::MAX; item_count as usize];
        for (slot, &item) in order.iter().enumerate() {
            slot_of_item[slot] = item;
            item_slot[item as usize] = slot as u32;
            let light = &lights[item_light[item as usize] as usize];
            let r = light.cone_shadow[3].max(0.0);
            nodes[leaf_count as usize + slot] = leaf_node(position(light), r, power[item as usize]);
        }

        // Internal nodes, bottom-up: each is the merge of its two children.
        for node in (1..leaf_count).rev() {
            nodes[node as usize] = merge(nodes[(node * 2) as usize], nodes[(node * 2 + 1) as usize]);
        }

        let mut power_cdf = Vec::with_capacity(item_count as usize);
        // Scaled down only when the sum would leave the `f32` range; the shares stay the same.
        let total: f64 = power.iter().map(|&p| f64::from(p)).sum();
        let scale = if total > f64::from(MOST_POWER) {
            f64::from(MOST_POWER) / total
        } else {
            1.0
        } as f32;
        let mut running = 0.0f32;
        for &p in &power {
            running += p * scale;
            power_cdf.push(running);
        }

        Self {
            nodes,
            leaf_count,
            item_count,
            slot_of_item,
            item_slot,
            item_light,
            power_cdf,
        }
    }

    /// The item index of `light` (`item_light` is ascending, so a binary search finds it).
    fn item_of_light(&self, light: u32) -> Option<u32> {
        self.item_light.binary_search(&light).ok().map(|i| i as u32)
    }

    /// The chance a light's own power wins it the power-table share: its power over the total.
    #[must_use]
    pub fn power_probability(&self, light: u32) -> f32 {
        let Some(item) = self.item_of_light(light) else {
            return 0.0;
        };
        let total = self.power_cdf.last().copied().unwrap_or(0.0);
        if !positive(total) {
            return 0.0;
        }
        let before = if item > 0 {
            self.power_cdf[(item - 1) as usize]
        } else {
            0.0
        };
        (self.power_cdf[item as usize] - before) / total
    }

    /// The chance a walk from `position` ends at `light` (its backward probability, for weighing a
    /// light found another way against the tree's).
    #[must_use]
    pub fn probability(&self, position: Vec3, normal: Vec3, light: u32) -> f32 {
        let Some(item) = self.item_of_light(light) else {
            return 0.0;
        };
        let slot = self.item_slot[item as usize];
        if slot >= self.leaf_count || slot == u32::MAX {
            return 0.0;
        }
        let mut node = self.leaf_count + slot;
        if self.nodes[node as usize].power <= 0.0 {
            return 0.0;
        }
        let mut probability = 1.0f32;
        while node > 1 {
            let parent = node / 2;
            let left = self.importance(parent * 2, position, normal);
            let right = self.importance(parent * 2 + 1, position, normal);
            let total = left + right;
            if !positive(total) {
                return 0.0;
            }
            let chance_left = left / total;
            probability *= if node & 1 == 1 {
                1.0 - chance_left
            } else {
                chance_left
            };
            node = parent;
        }
        probability
    }

    /// The chance a candidate ends up at `light`: the mixture of the power-table share and the
    /// tree walk (the tree's own draw reports the same, whichever path produced the light).
    #[must_use]
    pub fn combined_probability(&self, position: Vec3, normal: Vec3, light: u32) -> f32 {
        POWER_SHARE * self.power_probability(light)
            + (1.0 - POWER_SHARE) * self.probability(position, normal, light)
    }

    /// Draws one candidate light from `position` with `normal`: the power-table share of the time
    /// by power, the rest by a tree walk. Returns the light index and its combined selection
    /// probability, or `None` when no light can be picked from here.
    #[must_use]
    pub(crate) fn draw(&self, position: Vec3, normal: Vec3, rng: &mut Rng) -> Option<(u32, f32)> {
        if self.item_count == 0 {
            return None;
        }
        let light = if rng.next() < POWER_SHARE {
            self.pick_by_power(rng.next())?
        } else {
            self.walk(position, normal, rng)?.0
        };
        let probability = self.combined_probability(position, normal, light);
        (probability > 0.0).then_some((light, probability))
    }

    /// One light by power (binary search over the cumulative table).
    pub(crate) fn pick_by_power(&self, u: f32) -> Option<u32> {
        let total = self.power_cdf.last().copied().unwrap_or(0.0);
        if !positive(total) {
            return None;
        }
        let target = u * total;
        let mut lo = 0usize;
        let mut hi = self.item_count as usize - 1;
        while lo < hi {
            let mid = (lo + hi) / 2;
            if self.power_cdf[mid] > target {
                hi = mid;
            } else {
                lo = mid + 1;
            }
        }
        Some(self.item_light[lo])
    }

    /// A walk from the root to a leaf, each branch taken in proportion to its importance.
    fn walk(&self, position: Vec3, normal: Vec3, rng: &mut Rng) -> Option<(u32, f32)> {
        let mut node = 1u32;
        let mut probability = 1.0f32;
        while node < self.leaf_count {
            let left = self.importance(node * 2, position, normal);
            let right = self.importance(node * 2 + 1, position, normal);
            let total = left + right;
            if !positive(total) {
                return None;
            }
            let chance_left = left / total;
            if rng.next() < chance_left {
                node *= 2;
                probability *= chance_left;
            } else {
                node = node * 2 + 1;
                probability *= 1.0 - chance_left;
            }
        }
        let slot = node - self.leaf_count;
        let item = self.slot_of_item[slot as usize];
        if item == u32::MAX {
            return None;
        }
        Some((self.item_light[item as usize], probability))
    }

    /// What a node is worth to a surface at `position` with `normal`: its lights' power over the
    /// square of the distance to the nearest point of the box (never less than a third of the
    /// box's own half-size squared), times an orientation bound.
    fn importance(&self, node: u32, position: Vec3, normal: Vec3) -> f32 {
        let n = &self.nodes[node as usize];
        if !positive(n.power) {
            return 0.0;
        }
        let center = Vec3::new(
            (n.box_min[0] + n.box_max[0]) * 0.5 - position.x,
            (n.box_min[1] + n.box_max[1]) * 0.5 - position.y,
            (n.box_min[2] + n.box_max[2]) * 0.5 - position.z,
        );
        let half = Vec3::new(
            (n.box_max[0] - n.box_min[0]) * 0.5,
            (n.box_max[1] - n.box_min[1]) * 0.5,
            (n.box_max[2] - n.box_min[2]) * 0.5,
        );
        // Distance to the nearest point of the box, per axis (0 inside it), squared.
        let nearest2 = [
            (center.x.abs() - half.x).max(0.0),
            (center.y.abs() - half.y).max(0.0),
            (center.z.abs() - half.z).max(0.0),
        ]
        .into_iter()
        .map(|v| v * v)
        .sum::<f32>();
        // The box's highest point above the surface's plane: its centre's height plus its reach
        // along the normal. Squared over the distance it is the cosine², floored so a light
        // behind the normal is not written off.
        let above =
            center.dot(normal) + half.x * normal.x.abs() + half.y * normal.y.abs() + half.z * normal.z.abs();
        let cosine2 = if above > 0.0 {
            let c = above * above / nearest2.max(1e-6);
            c.clamp(LOWEST_COSINE * LOWEST_COSINE, 1.0)
        } else {
            LOWEST_COSINE * LOWEST_COSINE
        };
        let size2 = (half.x * half.x + half.y * half.y + half.z * half.z) * (1.0 / 3.0);
        let d2 = nearest2.max(size2).max(1e-6);
        // Scaled so a huge power over a tiny distance stays finite.
        let importance = n.power * 1e-6 / d2 * cosine2.sqrt();
        importance.min(1e30)
    }
}

/// The most power a node or the power table holds, so sums and shares stay finite.
const MOST_POWER: f32 = 1e30;

/// Whether `power` is a strictly positive, finite power. The tree treats a non-positive or
/// non-finite power as "no light", so a NaN from a broken light cannot poison a walk.
fn positive(power: f32) -> bool {
    power > 0.0 && power.is_finite()
}

/// The power `light` enters the tree with: [`light_power`], or 0 ("no light") when the power or
/// the position is not usable.
fn usable_power(light: &ManyLight) -> f32 {
    let power = light_power(light);
    if positive(power) && position(light).is_finite() {
        power
    } else {
        0.0
    }
}

/// The next power of two at or above `count` (at least one).
fn leaf_count(count: u32) -> u32 {
    let mut leaves = 1u32;
    while leaves < count {
        leaves *= 2;
    }
    leaves
}

/// A light's power for the tree: its luminance times its intensity (candela), a scalar brightness.
fn light_power(light: &ManyLight) -> f32 {
    luminance([
        light.color_intensity[0],
        light.color_intensity[1],
        light.color_intensity[2],
    ]) * light.color_intensity[3]
}

fn position(light: &ManyLight) -> Vec3 {
    Vec3::new(
        light.position_kind[0],
        light.position_kind[1],
        light.position_kind[2],
    )
}

/// A leaf: the box around a light of source radius `radius` and its power.
fn leaf_node(position: Vec3, radius: f32, power: f32) -> TreeNode {
    if !positive(power) {
        return TreeNode::EMPTY;
    }
    TreeNode {
        box_min: (position - Vec3::splat(radius)).to_array(),
        box_max: (position + Vec3::splat(radius)).to_array(),
        power,
    }
}

/// A node from its two children: their union box and summed power (an empty child adds nothing).
fn merge(a: TreeNode, b: TreeNode) -> TreeNode {
    match (a.power > 0.0, b.power > 0.0) {
        (false, false) => TreeNode::EMPTY,
        (true, false) => a,
        (false, true) => b,
        (true, true) => TreeNode {
            box_min: [
                a.box_min[0].min(b.box_min[0]),
                a.box_min[1].min(b.box_min[1]),
                a.box_min[2].min(b.box_min[2]),
            ],
            box_max: [
                a.box_max[0].max(b.box_max[0]),
                a.box_max[1].max(b.box_max[1]),
                a.box_max[2].max(b.box_max[2]),
            ],
            power: (a.power + b.power).min(MOST_POWER),
        },
    }
}

/// A 30-bit Morton code of a point of the unit cube (each coordinate clamped to `[0, 1]`), the
/// bits of x, y and z interleaved (Morton 1966): a space-filling order that keeps near points
/// near each other in the sort.
fn morton(unit: Vec3) -> u32 {
    let cell = |v: f32| (v.clamp(0.0, 1.0) * 1023.0 + 0.5) as u32;
    spread_bits(cell(unit.x)) | (spread_bits(cell(unit.y)) << 1) | (spread_bits(cell(unit.z)) << 2)
}

/// The low 10 bits of `v` with two zero bits put between each.
fn spread_bits(mut v: u32) -> u32 {
    v &= 0x3FF;
    v = (v | (v << 16)) & 0x0300_00FF;
    v = (v | (v << 8)) & 0x0300_F00F;
    v = (v | (v << 4)) & 0x030C_30C3;
    v = (v | (v << 2)) & 0x0924_9249;
    v
}

#[cfg(test)]
mod tests;
