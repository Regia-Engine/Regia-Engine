// SPDX-License-Identifier: MPL-2.0
//! Pins for ADR-13932 after the batch-3 design was checked against the functions it names.
//!
//! Each test does two things. The code half records a fact the design has to keep: `Lp` builds
//! planes in `agent_line` with half of `u`, `first_k_within_by` stops in slot order, a pause row
//! has no player key yet, and `select_mesh_lods` already switches a skinned chain. The text half
//! requires ADR-13932, the spec 12 batch-3 table and the batch-3 release fragment to state the
//! design that follows from those facts. `OrcaSolver::LpV2`, `candidate_order`, `keep_absent` and
//! `SeatPauseUse.player` stay unbuilt.

use std::ops::ControlFlow;
use std::path::PathBuf;

use regia_detsim::ai::{AiRules, AiRulesError, LATEST_AI_RULES_VERSION, TargetRule};
use regia_detsim::avoid::{ORCA_LP_CONTACT_MS, ORCA_LP_VELOCITY_SCALE, OrcaSolver};
use regia_detsim::broadphase::{BroadBody, BroadphaseConfig, FloorRule};
use regia_detsim::spatial::{DetSpatial, SpatialRow};
use regia_rules::match_flow::{FlowInput, FlowSettings, Issuer, MatchFlow, SeatId, SeatPauseUse};
use regia_rules::save_state::{RULES_STATE_VERSION, rules_state_schema_fingerprint};

fn repo_file(rel: &str) -> String {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..").join(rel);
    std::fs::read_to_string(&path).unwrap_or_else(|err| panic!("read {}: {err}", path.display()))
}

fn adr_13932() -> String {
    let docs = repo_file("docs/decisions.md");
    let (_, rest) = docs
        .split_once("\n## ADR-13932:")
        .expect("docs/decisions.md has no ADR-13932");
    rest.split("\n## ADR-").next().unwrap_or(rest).to_string()
}

fn batch3_table() -> String {
    let spec = repo_file("docs/specs/12-assets.md");
    let (_, rest) = spec
        .split_once("**Format batch 3 designs (PO-252")
        .expect("spec 12 has no batch-3 design table");
    rest.split("\n## 5. Pak files").next().unwrap_or(rest).to_string()
}

fn release_fragment() -> String {
    repo_file("docs/releases/v0.1.28-v08-po-design-formats-03.md")
}

fn must_contain(label: &str, text: &str, needle: &str) {
    assert!(text.contains(needle), "{label} is missing {needle:?}");
}

fn must_not_contain(label: &str, text: &str, needle: &str) {
    assert!(!text.contains(needle), "{label} still contains {needle:?}");
}

fn row_at(slot: usize, x: f32) -> SpatialRow {
    SpatialRow {
        slot,
        body: BroadBody::new([x, 0.0, 0.0], 0.0, [-1.0, 1.0]),
        group_mask: 1,
        flags: 0,
    }
}

/// Pending player key for a seat with no pause row, and the row `bump_pauses` would insert.
/// Once `has_row` is set, `player` is the stored key. `stored` is only the pre-row key.
/// A zero key is unknown only when the row is absent or `player` is 0.
struct PauseKey {
    stored: u64,
    player: u64,
    pauses: u8,
    ticks: u64,
    has_row: bool,
}

impl PauseKey {
    fn new() -> Self {
        Self {
            stored: 0,
            player: 0,
            pauses: 0,
            ticks: 0,
            has_row: false,
        }
    }

    fn set_seat_player(&mut self, key: u64) {
        if self.has_row {
            // The row's player is the key. A pending 0 must not hide a non-zero `player`.
            if self.player != 0 && self.player != key {
                self.pauses = 0;
                self.ticks = 0;
            }
            self.player = key;
            self.stored = 0;
        } else {
            self.stored = key;
        }
    }

    fn bump_pauses(&mut self) {
        if self.has_row {
            self.pauses = self.pauses.saturating_add(1);
        } else {
            self.has_row = true;
            self.player = self.stored;
            self.pauses = 1;
            self.ticks = 0;
            self.stored = 0;
        }
    }
}

#[test]
fn lpv2_planes_come_from_agent_line_not_plane_for() {
    assert_eq!(ORCA_LP_CONTACT_MS, 100);
    assert_eq!(ORCA_LP_VELOCITY_SCALE, 256);
    assert_eq!(OrcaSolver::StageA.name(), "stage_a");
    assert_eq!(OrcaSolver::Lp.name(), "lp");
    // Adding `LpV2` makes this match incomplete. This design does not add the variant.
    match OrcaSolver::Lp {
        OrcaSolver::StageA => panic!("Lp is not Stage A"),
        OrcaSolver::Lp => {}
    }

    let lp = repo_file("crates/regia_detsim/src/avoid/lp.rs");
    must_contain("agent_line", &lp, "fn agent_line(");
    must_contain("half of u", &lp, "div_round(u[0], 2)");
    must_contain("margin", &lp, "const MARGIN: i128 = 2 * Q as i128");
    must_contain("Q", &lp, "pub(super) const Q: i64 = 256");
    let avoid = repo_file("crates/regia_detsim/src/avoid.rs");
    must_contain(
        "plane_for overlap",
        &avoid,
        "return Some((n, [o.vx_mm_s, o.vz_mm_s]));",
    );
    must_contain("plane_for half", &avoid, "(me.vx_mm_s as i128 + ux / 2)");

    let adr = adr_13932();
    let spec = batch3_table();
    must_contain("ADR LpV2", &adr, "agent_line");
    must_contain("ADR LpV2", &adr, "add(v, u)");
    must_contain("ADR LpV2", &adr, "Do not edit `plane_for`");
    must_contain("ADR LpV2", &adr, "ORCA_LP_V2_TICK_MS = 20");
    must_contain("ADR LpV2", &adr, "only under `LpV2`");
    must_contain("ADR LpV2", &adr, "max_body_overlap == 0");
    must_not_contain(
        "ADR LpV2",
        &adr,
        "the point is the body's velocity plus the full `(ux, uz)`, not half.",
    );
    must_contain("spec LpV2", &spec, "agent_line");
    must_contain("spec LpV2", &spec, "add(v, u)");
    must_contain("spec LpV2", &spec, "only under `LpV2`");
}

#[test]
fn pause_key_is_stored_before_the_row_exists() {
    let bare = SeatPauseUse {
        seat: SeatId::new(1, 0),
        pauses: 1,
        ticks: 0,
    };
    assert_eq!(bare.pauses, 1);
    assert_eq!(RULES_STATE_VERSION, 1);
    let fingerprint = rules_state_schema_fingerprint();
    assert!(
        !fingerprint.lines().any(|line| line == "player"),
        "SeatPauseUse.player is not a field yet, so the fingerprint must not name it:\n{fingerprint}"
    );
    let proof = repo_file("crates/regia_rules/src/proof.rs");
    must_contain("proof ticks", &proof, "h.u64(\"ticks\", used.ticks)");
    must_not_contain("proof player", &proof, "h.u64(\"player\"");

    let guest = Issuer::guest(SeatId::new(1, 0));
    let mut flow = MatchFlow::new(FlowSettings {
        max_pauses_per_seat: Some(1),
        ..FlowSettings::default()
    });
    flow.apply(&FlowInput::Seat { team: 1, slot: 0 }).expect("seat");
    flow.apply_from(guest, &FlowInput::Pause { name: "ada".into() })
        .expect("pause");
    flow.apply_from(
        guest,
        &FlowInput::Resume {
            name: "ada".into(),
            host: false,
        },
    )
    .expect("resume");
    flow.apply_from(guest, &FlowInput::Leave { team: 1, slot: 0 })
        .expect("leave");
    assert_eq!(flow.pause_used.len(), 1);
    assert_eq!(flow.pause_used[0].pauses, 1);
    flow.apply(&FlowInput::Seat { team: 1, slot: 0 })
        .expect("sit again");
    assert!(
        flow.apply_from(guest, &FlowInput::Pause { name: "ada".into() })
            .is_err()
    );

    let mut same = PauseKey::new();
    same.set_seat_player(42);
    assert!(!same.has_row, "the key is stored before any pause row");
    same.bump_pauses();
    same.bump_pauses();
    assert_eq!(same.player, 42);
    assert_eq!(same.pauses, 2);
    same.set_seat_player(42);
    assert_eq!(
        same.pauses, 2,
        "the same non-zero key does not refresh the budget"
    );

    let mut other = PauseKey::new();
    other.set_seat_player(42);
    other.bump_pauses();
    other.set_seat_player(7);
    assert_eq!(other.player, 7);
    assert_eq!(other.pauses, 0, "a different non-zero key resets the row");

    let mut unknown = PauseKey::new();
    unknown.bump_pauses();
    assert_eq!(unknown.player, 0);
    assert_eq!(unknown.pauses, 1);
    unknown.set_seat_player(42);
    assert_eq!(unknown.player, 42);
    assert_eq!(
        unknown.pauses, 1,
        "a stored key of 0 takes the new key without a reset"
    );

    let adr = adr_13932();
    let spec = batch3_table();
    let notes = release_fragment();
    must_contain(
        "ADR pause",
        &adr,
        "stores the key on the seat even when no pause row exists",
    );
    must_contain("ADR pause", &adr, "stored key of 0 means unknown");
    must_contain("ADR pause", &adr, "non-zero and different");
    must_contain("ADR pause", &adr, "rules_state_schema_fingerprint");
    must_contain("ADR pause", &adr, "container version stays 1");
    must_not_contain(
        "ADR pause",
        &adr,
        "A row whose `player` differs from the key being seated is reset.",
    );
    must_contain(
        "spec pause",
        &spec,
        "stores the key on the seat even when no pause row exists",
    );
    must_contain("spec pause", &spec, "rules_state_schema_fingerprint");
    must_contain("spec pause", &spec, "container version stays 1");
    must_not_contain("spec pause", &spec, "resets a row whose key differs");
    must_contain("fragment", &notes, "rules_state_schema_fingerprint");
    must_contain("fragment", &notes, "container version stays 1");
}

#[test]
fn loaded_pause_row_resets_when_the_pending_key_is_zero() {
    // A rules-section load, and a `carry_seat_state` onto a seat that has no pending key,
    // both come back as a row whose `player` is set and a pending key of 0. The pending key
    // is not the row. Once the row exists, `player` is the key that `set_seat_player` compares.
    let mut loaded = PauseKey {
        stored: 0,
        player: 42,
        pauses: 1,
        ticks: 0,
        has_row: true,
    };
    loaded.set_seat_player(7);
    assert_eq!(
        loaded.player, 7,
        "set_seat_player writes the new key into row.player, including on a reset"
    );
    assert_eq!(loaded.pauses, 0, "a non-zero row.player resets pauses");
    assert_eq!(loaded.ticks, 0, "a non-zero row.player resets ticks");

    let mut same = PauseKey {
        stored: 0,
        player: 42,
        pauses: 1,
        ticks: 3,
        has_row: true,
    };
    same.set_seat_player(42);
    assert_eq!(same.player, 42);
    assert_eq!(same.pauses, 1, "the same non-zero row.player does not reset");
    assert_eq!(same.ticks, 3);

    let mut unknown = PauseKey {
        stored: 0,
        player: 0,
        pauses: 1,
        ticks: 2,
        has_row: true,
    };
    unknown.set_seat_player(42);
    assert_eq!(unknown.player, 42);
    assert_eq!(unknown.pauses, 1, "row.player of 0 is unknown and does not reset");
    assert_eq!(unknown.ticks, 2);
}

#[test]
fn adr_names_the_loaded_pause_row_reset() {
    let adr = adr_13932();
    let spec = batch3_table();
    let sentence = "A row `{player: 42, pauses: 1}` and a stored key of 0, then `set_seat_player(7)`, resets pauses and sets `player` to 7.";
    must_contain(
        "ADR pause load",
        &adr,
        "Once a row exists, the stored key is `row.player`",
    );
    must_contain(
        "ADR pause load",
        &adr,
        "only when the row is absent or `row.player` is 0",
    );
    must_contain("ADR pause load", &adr, "writes the new key into `row.player`");
    must_contain("ADR pause load", &adr, "including on a reset");
    must_contain("ADR pause load", &adr, "`MatchFlow.pause_pending_player`");
    must_contain("ADR pause load", &adr, "omitted when no seat has one");
    must_contain("ADR pause load", &adr, "round-trips in the rules section");
    must_contain("ADR pause load", &adr, "`carry_seat_state` moves");
    must_contain(
        "ADR pause load",
        &adr,
        "gains `player` and `pause_pending_player`",
    );
    must_contain("ADR pause load", &adr, sentence);
    must_not_contain("ADR pause load", &adr, "only when the stored key is non-zero");
    must_contain("spec pause load", &spec, "pause_pending_player");
    must_contain("spec pause load", &spec, "rules section");
    must_contain("spec pause load", &spec, sentence);
    must_not_contain("spec pause load", &spec, "not a `match-save` section");
}

#[test]
fn ai_rules_v3_for_version_stays_slot() {
    assert_eq!(LATEST_AI_RULES_VERSION, 2);
    assert_eq!(
        TargetRule::for_version(2).expect("version 2"),
        TargetRule::ringed_default()
    );
    assert!(matches!(
        AiRules::for_version(3),
        Err(AiRulesError::UnknownVersion { version: 3 })
    ));

    let adr = adr_13932();
    let spec = batch3_table();
    must_contain(
        "ADR version 3",
        &adr,
        "`for_version(3)` is `ringed_default` with `Slot`",
    );
    must_contain(
        "ADR version 3",
        &adr,
        "`Nearest` only when the document writes the field",
    );
    must_not_contain(
        "ADR version 3",
        &adr,
        "`for_version(3)` is `ringed_default` with `Nearest`",
    );
    must_contain(
        "spec version 3",
        &spec,
        "`for_version(3)` is `ringed_default` with `Slot`",
    );
}

#[test]
fn nearest_candidates_are_not_first_k_within_by() {
    let mut rows = vec![row_at(0, 0.0)];
    for slot in 1..9 {
        rows.push(row_at(slot, 79.0));
    }
    rows.push(row_at(9, 1.0));
    let mut index = DetSpatial::new(BroadphaseConfig {
        cell_size: 40.0,
        floor_rule: FloorRule::Never,
        ..BroadphaseConfig::default()
    });
    index.build(&rows).expect("slots 0..10");
    let center = rows[0].body;
    let mut first_k = Vec::new();
    index.first_k_within_by(center, 80.0, u64::MAX, 8, &mut first_k, |slot| slot != 0);
    assert_eq!(first_k, vec![1, 2, 3, 4, 5, 6, 7, 8]);
    assert!(!first_k.contains(&9), "slot 9 is the nearest and is past the cap");

    let mut seen = Vec::new();
    let _ = index.within_mut(center, 80.0, u64::MAX, |spatial, slot| {
        if slot == 0 {
            return ControlFlow::Continue(());
        }
        let Some(row) = spatial.row(slot) else {
            return ControlFlow::Continue(());
        };
        let dx = row.body.pos[0] - center.pos[0];
        let dz = row.body.pos[2] - center.pos[2];
        let dist_sq = dx * dx + dz * dz;
        if dist_sq <= 80.0 * 80.0 {
            seen.push((dist_sq, slot));
        }
        ControlFlow::Continue(())
    });
    seen.sort_by(|a, b| a.0.total_cmp(&b.0).then(a.1.cmp(&b.1)));
    let mut nearest: Vec<usize> = seen.iter().take(8).map(|(_, slot)| *slot).collect();
    nearest.sort_unstable();
    assert_eq!(nearest, vec![1, 2, 3, 4, 5, 6, 7, 9]);

    let adr = adr_13932();
    let spec = batch3_table();
    must_contain("ADR nearest", &adr, "within_mut");
    must_contain("ADR nearest", &adr, "no cap");
    must_contain("ADR nearest", &adr, "(dist_sq, slot)");
    must_not_contain(
        "ADR nearest",
        &adr,
        "keeps the k nearest through `DetSpatial::first_k_within_by` with an exact squared center-distance key",
    );
    must_contain("spec nearest", &spec, "within_mut");
    must_contain("spec nearest", &spec, "(dist_sq, slot)");
}

#[test]
fn select_mesh_lods_already_switches_a_skinned_chain() {
    let lod = repo_file("crates/regia_render/src/mesh_lod.rs");
    must_contain(
        "selector",
        &lod,
        "A skinned chain is selected by that same rule (ADR-10461).",
    );
    let cooked = repo_file("crates/regia_asset/src/cooked.rs");
    must_contain("cooked lod", &cooked, "pub struct CookedMeshLod");
    must_contain("shared array", &cooked, "pub stream_normals_tangents: Vec<u8>,");
    let pack = repo_file("crates/regia_asset/src/cooked_pack.rs");
    must_contain(
        "draw-time tangents",
        &pack,
        "the renderer rebuilds MikkTSpace when it draws",
    );

    let adr = adr_13932();
    must_contain("ADR mesh", &adr, "already switches a skinned chain");
    must_contain(
        "ADR mesh",
        &adr,
        "cluster builder still will not build a far level",
    );
    must_contain("ADR mesh", &adr, "when the renderer draws");
    must_not_contain(
        "ADR mesh",
        &adr,
        "`select_mesh_lods` still does not switch a skinned mesh.",
    );
    must_not_contain(
        "ADR mesh",
        &adr,
        "Compact decode still runs MikkTSpace at load (ADR-8025).",
    );
}
