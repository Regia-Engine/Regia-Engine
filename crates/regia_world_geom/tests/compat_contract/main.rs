// SPDX-License-Identifier: MPL-2.0

//! Compat contract tests owned by `regia_world_geom` (ADR-14832).
//!
//! Each set pins behaviour a partner game ships on, measured on the game's own code and kept here
//! as fixed expectations. A failure is a Regia bug, never a reason to edit the expectation:
//! re-baselining is a product decision under ADR-14832 and needs a version bump. The full list of
//! sets and their owning crates is the doc comment of `regia_phys_core/tests/compat_contract/main.rs`.
//!
//! - C6 [`gallery_floor`]: floor, wall push and ceiling clamp on `regia_world_geom::compat`
//!   (`gallery_floor_*`).
//! - C7 [`float_token_roundtrip`]: synthetic decimal tokens through the production map parser
//!   (`float_token_roundtrip`, `float_token_roundtrip_edges`).
//! - C8 [`column_floor`]: [`regia_world_geom::column_floor::ColumnFloor`] under its fixture values
//!   answers the compat column ground's queries bit for bit (`column_floor_matches_oracle`), both
//!   ground rules, and the cell index against the BVH.
//! - C9 [`landing_rays`]: the landing, ground-ray, arc and ground-burst queries under their fixture
//!   values with `GroundRule::RawGrid` answer the game's own arithmetic bit for bit
//!   (`landing_raw_grid_matches_oracle`), and `GroundRule::Layered` lands in passages and on decks.
//! - C10 [`los`]: sampled line of sight, rock between and rock hidden, ground profiles and their
//!   cliff test, ray against body segment and hull, and the shield disc answer the game's own
//!   arithmetic bit for bit (`los_matches_oracle`).
//! - C11 [`wall_push`]: [`regia_world_geom::compat::wall_push::DiscWallPush`] under its fixture
//!   values against reference copies of the hull ground step, passage confine, kinematic ground pass,
//!   hull slide and pace clamp (`wall_push_*`), on the trait route too, with the bounds applied last.
//! - C12 [`grid_foot`]: [`regia_world_geom::grid_foot::GridFootStep`],
//!   [`regia_world_geom::grid_foot::SphereBuckets`] and [`regia_phys_core::query::free_spot`] under
//!   their fixture values against reference copies of the stamped support grid, `resolve_feet`,
//!   `slide_move`, `push_circle_out`, `push_out_of_hull_box`, `collide_on_foot`, `floor_y` and
//!   free-spot selection (`grid_foot_matches_oracle`, `foot_*`, `sphere_buckets_*`,
//!   `foot_character_is_stopped_by_hull_wreck_and_set_piece`).

mod column_floor;
mod float_token_roundtrip;
mod gallery_floor;
mod grid_foot;
mod landing_rays;
mod los;
mod wall_push;
