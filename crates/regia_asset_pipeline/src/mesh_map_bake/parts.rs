// SPDX-License-Identifier: MIT OR Apache-2.0
//! Low and high part matching by name.
//!
//! Every triangle belongs to a part (its object or group). A part name reduces to a base name:
//! lowercase, without a trailing duplicate counter such as `.001`, and without the low or high
//! suffix. Parts with one base name form a group, and rays cast from a low part only hit high
//! triangles of its group. A low part with no counterpart hits every high part and is listed.
//
// Ported from SubCraft (https://github.com/Aalzard/subcraft, commit
// 17e35fb8d1bbf043559c87b79996dbf630245a36, MIT OR Apache-2.0),
// crates/bake/src/name_match.rs. Changed: groups start at 1 and 0 matches everything (the
// tracer's group rule), and the part table is the baker's mesh layout.

use std::collections::{BTreeMap, BTreeSet};

use super::bvh::ANY_GROUP;
use super::{BakeError, BakeMesh, ERR_BAD_PARAMS};

/// Short suffix forms accepted next to the configured ones.
const LOW_ALIAS: &str = "_lo";
const HIGH_ALIAS: &str = "_hi";

/// Name suffixes that pair low and high parts.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NameMatch {
    /// Suffix of low part names. `_lo` is accepted too.
    pub low_suffix: String,
    /// Suffix of high part names. `_hi` is accepted too.
    pub high_suffix: String,
}

impl Default for NameMatch {
    fn default() -> Self {
        Self {
            low_suffix: "_low".to_string(),
            high_suffix: "_high".to_string(),
        }
    }
}

/// Part pairing of one bake.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PartReport {
    /// Base names that have a low and a high part.
    pub matched: Vec<String>,
    /// Low parts with no high part of the same base name. Their rays hit every high part.
    pub unmatched_low: Vec<String>,
    /// High parts with no low part of the same base name. Matched low parts never hit them.
    pub unmatched_high: Vec<String>,
}

/// Group per triangle on both sides.
pub(crate) struct PartGroups {
    pub low: Vec<u32>,
    pub high: Vec<u32>,
    pub report: PartReport,
}

/// Lowercase name without a trailing `.123` counter and without the longest of `suffixes` it
/// ends with. A name that is only a suffix keeps it, so the base is never empty.
pub(crate) fn base_name(name: &str, suffixes: &[&str]) -> String {
    let mut base = name.trim().to_lowercase();
    if let Some(dot) = base.rfind('.') {
        let tail = &base[dot + 1..];
        if dot > 0 && !tail.is_empty() && tail.bytes().all(|b| b.is_ascii_digit()) {
            base.truncate(dot);
        }
    }
    let mut suffixes: Vec<String> = suffixes
        .iter()
        .map(|s| s.trim().to_lowercase())
        .filter(|s| !s.is_empty())
        .collect();
    suffixes.sort_by_key(|s| std::cmp::Reverse(s.len()));
    if let Some(suffix) = suffixes
        .iter()
        .find(|s| base.len() > s.len() && base.ends_with(s.as_str()))
    {
        base.truncate(base.len() - suffix.len());
    }
    base
}

/// Check the part table of one mesh. `label` names the mesh in the error.
pub(crate) fn check_parts(mesh: &BakeMesh, label: &str) -> Result<(), BakeError> {
    if mesh.triangle_parts.is_empty() {
        return Ok(());
    }
    let tris = mesh.indices.len() / 3;
    if mesh.triangle_parts.len() != tris {
        return Err(BakeError::new(
            ERR_BAD_PARAMS,
            format!(
                "{label} triangle_parts has {} entries for {tris} triangles",
                mesh.triangle_parts.len()
            ),
        ));
    }
    if let Some(part) = mesh
        .triangle_parts
        .iter()
        .find(|p| **p as usize >= mesh.parts.len())
    {
        return Err(BakeError::new(
            ERR_BAD_PARAMS,
            format!("{label} part index {part} is past {} parts", mesh.parts.len()),
        ));
    }
    Ok(())
}

/// Pair the parts of `low` and `high`. No pair at all is an error: the names do not follow the
/// suffixes, and the bake would silently ignore them.
pub(crate) fn match_parts(
    low: &BakeMesh,
    high: &BakeMesh,
    rule: &NameMatch,
) -> Result<PartGroups, BakeError> {
    check_parts(low, "low")?;
    check_parts(high, "high")?;
    let low_names = used_parts(low);
    let high_names = used_parts(high);
    let low_base = |name: &str| base_name(name, &[&rule.low_suffix, LOW_ALIAS]);
    let high_base = |name: &str| base_name(name, &[&rule.high_suffix, HIGH_ALIAS]);
    // Sorted base names give stable group ids.
    let bases: BTreeSet<String> = high_names.values().map(|n| high_base(n)).collect();
    let ids: BTreeMap<String, u32> = bases.into_iter().zip(1u32..).collect();
    let mut report = PartReport::default();
    let mut matched = BTreeSet::new();
    let mut unmatched_low = BTreeSet::new();
    let mut low_group = BTreeMap::new();
    for (part, name) in &low_names {
        let base = low_base(name);
        let id = ids.get(&base).copied().unwrap_or(ANY_GROUP);
        low_group.insert(*part, id);
        if id == ANY_GROUP {
            unmatched_low.insert((*name).to_string());
        } else {
            matched.insert(base);
        }
    }
    let mut unmatched_high = BTreeSet::new();
    let mut high_group = BTreeMap::new();
    for (part, name) in &high_names {
        let base = high_base(name);
        high_group.insert(*part, ids.get(&base).copied().unwrap_or(ANY_GROUP));
        if !matched.contains(&base) {
            unmatched_high.insert((*name).to_string());
        }
    }
    if matched.is_empty() {
        return Err(BakeError::new(
            ERR_BAD_PARAMS,
            format!(
                "match_by_name found no pair: low parts {:?} (suffix {:?}), high parts {:?} (suffix {:?})",
                first_names(&unmatched_low),
                rule.low_suffix,
                first_names(&unmatched_high),
                rule.high_suffix
            ),
        ));
    }
    report.matched.extend(matched);
    report.unmatched_low.extend(unmatched_low);
    report.unmatched_high.extend(unmatched_high);
    Ok(PartGroups {
        low: tri_groups(low, &low_group),
        high: tri_groups(high, &high_group),
        report,
    })
}

/// Parts that own at least one triangle. A mesh without a part table is one unnamed part.
fn used_parts(mesh: &BakeMesh) -> BTreeMap<u32, &str> {
    if mesh.triangle_parts.is_empty() {
        return BTreeMap::from([(0, mesh.parts.first().map_or("", String::as_str))]);
    }
    mesh.triangle_parts
        .iter()
        .map(|p| (*p, mesh.parts.get(*p as usize).map_or("", String::as_str)))
        .collect()
}

fn tri_groups(mesh: &BakeMesh, groups: &BTreeMap<u32, u32>) -> Vec<u32> {
    let group = |part: u32| groups.get(&part).copied().unwrap_or(ANY_GROUP);
    if mesh.triangle_parts.is_empty() {
        return vec![group(0); mesh.indices.len() / 3];
    }
    mesh.triangle_parts.iter().map(|p| group(*p)).collect()
}

fn first_names(names: &BTreeSet<String>) -> Vec<&str> {
    names.iter().take(6).map(String::as_str).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mesh(parts: &[&str]) -> BakeMesh {
        BakeMesh {
            positions: vec![[0.0; 3]; 3],
            indices: vec![0; parts.len() * 3],
            parts: parts.iter().map(ToString::to_string).collect(),
            triangle_parts: (0..parts.len() as u32).collect(),
            ..Default::default()
        }
    }

    #[test]
    fn base_names_drop_counter_and_suffix() {
        let low = ["_low", LOW_ALIAS];
        assert_eq!(base_name("Bolt_LOW.001", &low), "bolt");
        assert_eq!(base_name(" bolt_lo ", &low), "bolt");
        assert_eq!(base_name("bolt.v2_low", &low), "bolt.v2");
        assert_eq!(base_name("_low", &low), "_low");
        assert_eq!(base_name("plate", &low), "plate");
    }

    #[test]
    fn unmatched_parts_are_listed_and_hit_everything() {
        let low = mesh(&["bolt_low", "plate_low", "strap_low"]);
        let high = mesh(&["plate_high", "bolt_high", "bolt_high.001", "wire_high"]);
        let got = match_parts(&low, &high, &NameMatch::default()).unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(got.low, vec![1, 2, ANY_GROUP]);
        assert_eq!(got.high, vec![2, 1, 1, 3]);
        assert_eq!(got.report.matched, ["bolt", "plate"]);
        assert_eq!(got.report.unmatched_low, ["strap_low"]);
        assert_eq!(got.report.unmatched_high, ["wire_high"]);
    }

    #[test]
    fn no_pair_and_bad_tables_are_errors() {
        let none = match_parts(&mesh(&["a_low"]), &mesh(&["b_high"]), &NameMatch::default());
        assert_eq!(none.err().map(|e| e.code), Some(ERR_BAD_PARAMS));
        let mut bad = mesh(&["a_low"]);
        bad.triangle_parts = vec![4];
        let past = match_parts(&bad, &mesh(&["a_high"]), &NameMatch::default());
        assert_eq!(past.err().map(|e| e.code), Some(ERR_BAD_PARAMS));
    }
}
