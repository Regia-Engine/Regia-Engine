// SPDX-License-Identifier: MPL-2.0
//! Repository automation for Regia Engine, as a library so integration tests can exercise the commands
//! (the `xtask` binary in `main.rs` is a thin CLI over this).
//!
//! - [`adr_index`]: `cargo xtask adr-index` — `docs/decisions-index.md` from `docs/decisions.md`.
//! - [`agent_coverage`]: every dispatched agent method has a schema, guide topic, coverage row and test.
//! - [`book_coverage`]: host extension methods, Cargo features and CLI commands each have a book page.
//! - [`layers`]: crate DAG and runtime exclusions (`docs/02-architecture.md` § 1, `docs/06` § 7).
//! - [`graph`]: `cargo metadata` wrapper used by the checks.
//! - [`soak`]: `cargo xtask soak` — long-run stability sessions with budgets (`docs/06` § 4, M18).
//! - [`golden_sheets`]: `cargo xtask golden-sheets` — contact sheets of golden PNGs that changed
//!   between two revisions.
//! - [`minidump`]: `cargo xtask minidump` — the crashing thread's stack from a native crash bundle.
//! - [`smoke`]: `cargo xtask smoke` — engine side of the partner game alpha smoke list.
//! - [`preflight`]: `cargo xtask preflight` — the merge gate's cheap checks, scoped by package with `--changed`.
//! - [`player_sweep`]: `cargo xtask player-sweep` — cold launch, replay, quits and a crash test.
//! - [`bake_check`]: `cargo xtask bake-check` — baked light end to end on the fixture project.
//! - [`gi_compare`]: `cargo xtask gi-compare` — baked light against the path tracer, per view, with
//!   contact sheets and a `summary.json` (ADR-314).
//! - [`dist`]: `cargo xtask dist` — Windows and Steam Deck test bundles with a manifest (ADR-868).
//! - [`ci_registry`]: `cargo xtask flaky` / `nightly` — the flaky-test and nightly-job registries.
//! - [`replay_budget`]: `cargo xtask replay-budget` — a project's recorded input against its frame-time budget (ADR-16866).
//! - [`replay_soak`]: `cargo xtask replay-soak` — record/replay state-hash traces across thread counts and builds.
//! - [`rename_brand`]: `cargo xtask rename-brand` — the deterministic rename to Regia Engine (ADR-1388).
//! - [`binary_size`]: `cargo xtask binary-size` — shipped binary size by crate against `docs/ci/size-budgets.toml` (ADR-3188).
//! - [`templates_check`]: `cargo xtask templates-check` — every project template generated, built and smoked (ADR-2046).
//! - [`walkthrough`]: `cargo xtask walkthrough` — the book's getting-started path run as a stranger (ADR-2954),
//!   and its editor tutorials against a packaged release (ADR-16894).
//! - [`gpu_bench`]: `cargo xtask gpu-bench` — bindless, GI, baked-light and feature-cost bench suites on one card
//!   ([`gpu_bench_features`]).
//! - [`api_snapshot`]: `cargo xtask api-snapshot` — the stable crates' public API against `docs/api-snapshots/`.
//! - [`agent_snapshot`]: `cargo xtask agent-snapshot` — the agent protocol surface against
//!   `docs/api-snapshots/agent-protocol.txt`, with the breaking/additive ratchet (ADR-3335).
//! - [`feature_matrix`]: `cargo xtask check-features` — the optional Cargo features the default build never compiles (ADR-2322).
//! - [`net_match`]: `cargo xtask net-match` — the `net-game` template played across real machines (ADR-3075).
//! - [`release_ledger`]: `cargo xtask release-ledger` — the v0.5.0 evidence ledger's commits, evidence and integration claims (ADR-4935).
//! - [`package_smoke`]: `cargo xtask package-smoke` — package, play a scripted input recording, and
//!   fail on an `ERROR` log record or a dirty `summary.json` (ADR-3968).

pub mod adr_index;
pub mod agent_bench;
pub mod agent_coverage;
pub mod agent_examples;
pub mod agent_snapshot;
pub mod alpha_triage;
pub mod android_lifecycle;
pub mod android_pass;
pub mod api_snapshot;
pub mod bake_check;
pub mod book;
pub mod book_coverage;
pub mod build_times;
pub mod check_ecology;
pub mod check_formats;
pub mod check_unwraps;
pub mod ci_registry;
pub mod coverage;
pub mod demo_legal;
pub mod demo_package;
pub mod dist;
pub mod dist_archive;
pub mod dist_binary;
pub mod downstream_check;
pub mod downstream_project;
pub mod duplicate_deps;
pub mod dx12_shaders;
pub mod editor_agent_coverage;
pub mod exports;
pub mod feature_matrix;
pub mod fetch_test_assets;
pub mod gi_compare;
pub mod golden_sheets;
pub mod gpu_bench;
pub mod gpu_bench_features;
pub mod graph;
pub mod host_strings;
pub mod layers;
pub mod manual;
pub mod markdown;
pub mod minidump;
pub mod mutants;
pub mod notices;
pub mod packaging;
pub mod perf_budgets;
pub mod perf_contract;
pub mod perf_smoke;
pub mod plate_floors;
pub mod player_sweep;
pub mod preflight;
pub mod release_notes;
pub mod rename_brand;
pub mod replay_budget;
pub mod replay_soak;
pub mod repro_check;
pub mod sbom;
pub mod seat_parity;
pub mod showcase_table;
pub mod shuffle_check;
pub mod smoke;
pub mod soak;
pub mod stream_bench;
pub mod sweep;
pub mod task_docs;
pub mod templates_check;
// `cargo xtask binary-size`: shipped-binary size by crate, with budgets (ADR-3188).
pub mod binary_size;

pub mod web_player;
// `cargo xtask check-kinds`: the kind lint over the samples (spec 101, ADR-2488).
pub mod android_cfg;
pub mod check_kinds;
pub mod docs_links;
pub mod flash_check;
pub mod package_smoke;
pub mod shader_contract;
pub mod test_costs;
pub mod two_tag;
pub mod walkthrough;
pub mod windows_pass;
// `cargo xtask net-match`: the net-game template across real machines (ADR-3075).
pub mod net_match;
// `cargo xtask steam-demo-upload`: stage the demo package for steamcmd and print the command (ADR-4899).
pub mod steam_demo_upload;
// `cargo xtask release-ledger`: the v0.5.0 evidence ledger checker (ADR-4935).
pub mod release_ledger;
// `cargo xtask check-provenance`: source classes and public-page citations (ADR-4581).
pub mod provenance;
// `cargo xtask loc-length`: pseudo-localization length budgets (ADR-4564).
pub mod loc_length;
// `cargo xtask doc-examples`: the ratchet on compiled documentation examples of the stable crates.
pub mod doc_examples;
// `cargo xtask editor-monkey`: the editor monkey test at a chosen size.
pub mod editor_monkey;
// `cargo xtask editor-smoke`: drive every editor panel, menu item, command and action headless (ADR-7865).
pub mod editor_smoke;
// `[[partner]]` rows of `docs/ported-sources.toml`, checked by `notices --check` (ADR-8012).
// `cargo xtask det-scan`: the lockstep determinism scan over `docs/ci/lockstep-closure.toml` (ADR-8013).
pub mod det_scan;
// `cargo xtask check-formats` also checks designed, unbuilt formats against spec 12 § 4a (ADR-8019).
pub mod proposed_formats;
// `cargo xtask det-golden`: the cross-target runners of the determinism goldens (ADR-8081).
pub mod det_golden;
// `cargo xtask net-soak`: regia_net under impaired networks, with bars (ADR-7899).
pub mod net_soak;
// `cargo xtask check-net-core`: the ECS-free regia_net core builds, links no ECS and runs its example (ADR-8501).
pub mod net_core;
// `cargo xtask check-lua-core`: Lua mods build and run without the ECS and link none of it (ADR-16218).
pub mod lua_core;
// `cargo xtask check-server-build`: the server build and the headless regia_platform / regia_net builds (ADR-11115).
pub mod server_build;
// `cargo xtask editor-icons`: the Regia Editor's app icons from one SVG (ADR-20000).
pub mod editor_icons;
// `cargo xtask spdx`: the SPDX licence line on every first-party .rs/.wgsl file (ADR-10225).
pub mod spdx;
// `cargo xtask llms-txt`: the book's index and full text for AI assistants (ADR-10135).
pub mod llms_txt;
// `cargo xtask onboarding-lint`: the user onboarding files against the onboarding contract and the CLI (ADR-10135, ADR-10230).
pub mod onboarding_lint;
// `cargo xtask public-export`: the public repository's single-commit snapshot and its leak check (ADR-10229).
pub mod public_export;
// The agreed performance budget matrix `docs/perf-budgets.md`, checked by `tests/budget_matrix.rs` (ADR-10119).
pub mod budget_matrix;
// `cargo xtask mac-pass`: the macOS pass of the budget matrix's `mac-m5` rows, one verdict per row (gap G-03, ADR-10542).
pub mod mac_pass;
// `cargo xtask level-load`: read a sample level-load stamp and print `level_load_ms` (ADR-10505).
// No stamp path: measure `level_load_wall_ms` with `showcase --level-load-wall-out` (ADR-16417).
pub mod level_load;
// `cargo xtask check-gpu-devices`: one device per multi-test GPU binary, or SERIAL_GPU (ADR-1439, ADR-8618).
pub mod check_gpu_devices;

/// iOS build rung.
pub mod ios_check;
/// iOS Simulator functional pass.
pub mod ios_sim_pass;
/// iOS Simulator and device test transport seam.
pub mod ios_test_runner;
// `cargo xtask manual` navigation pages: index, glossary and feature catalog (ADR-10418).
pub mod manual_nav;
/// `cargo xtask test-shard`: one shard of the workspace tests for a GitHub-hosted runner (ADR-11227).
pub mod test_shard;
// `cargo xtask editor-soak`: the M18 editor soak and monkey run as two reported blocks (ADR-11339).
pub mod editor_soak;
// `cargo xtask comment-lint`: comments say what the code does and why, no process narrative (ADR-12214).
pub mod comment_lint;
// `cargo xtask platform-cfg`: one cfg spelling per platform set, and the FreeBSD port inventory (ADR-15360).
pub mod platform_cfg;
// `cargo xtask check-partner-names`: no partner-game name in the tree, file names or a branch name (ADR-14223).
pub mod partner_names;
// `cargo xtask check-process-starts`: shipped code starts programs by full path and through no script host (ADR-16852).
pub mod check_process_starts;
// `cargo xtask check-supply`: CI downloads have a SHA-256, installers carry no script actions (ADR-16852).
pub mod check_supply;
// `cargo xtask check-mpl`: third-party MPL-2.0 code is an unmodified dependency, never source in the tree (ADR-16920).
pub mod check_mpl;
// `cargo xtask public-export --commit`: the export as a one-commit, parentless git repository (ADR-12412).
pub mod public_snapshot;
// `cargo xtask tree-guard`: the source-tree file-list check around a test pass (ADR-12442).
pub mod tree_guard;
// `book-check` reads the feature inventory: `built`, `parked`, or `partial` in a row the alpha table names (ADR-11187).
pub mod feature_inventory;
// `cargo xtask public-export --commit --handout`: the alpha handout snapshot and its link checks (ADR-12456).
pub mod alpha_handout;
// `cargo xtask phys-conformance`: the physics backend conformance list and its N-of-M runner (ADR-14239).
pub mod phys_conformance;
// `cargo xtask contrast-gate`: WCAG 2.x contrast gate over design token themes and modes (ADR-15346).
pub mod contrast_gate;
// `cargo xtask release-contract`: a weekly release's snapshot tag, version order, note sections and files (ADR-16634).
pub mod weekly_release;
// Shared median and warm-up drop for launch-to-play and level-load (ADR-16417).
pub mod measure;
// `cargo xtask launch-to-play`: median launch-to-play intervals (ADR-16417).
pub mod launch_to_play;
// `cargo xtask dist-size`: archive and unpacked install size (ADR-16417).
pub mod dist_size;
// `cargo xtask book-md`: page Markdown beside the built book, and llms.txt at the book output (ADR-16420).
pub mod book_md;
// `cargo xtask export-roundtrip`: sample glTF, OBJ and USDA re-import plus optional external checkers (ADR-15571).
pub mod export_roundtrip;
// `cargo xtask release-bump`: bump the workspace version right after each tag so RC commits never touch Cargo.toml/Cargo.lock (ADR-15887).
pub mod release_bump;
