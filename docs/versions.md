# Versions

The plan is organized by **version**, not by tiers (project decision 2026-10-21, ADR-1327). Older ADRs
and progress entries still say "Tier 1 / 1.5 / 2 / 3"; they are history and are not edited. Mapping:

| Old wording | Now |
|---|---|
| Tier 1 | through v0.3.x / v1.0 core |
| Tier 1.5 | optional extras (built only after the milestone's acceptance passes; never gate anything) |
| Tier 2 | v0.4.0 (`specs/22-tier2.md`, retitled "Spec 22: v0.4.0 feature set") |
| Tier 3 | parked |

## What "complete" means (project decision 2026-10-27, ADR-1525)

**Complete** = every feature on this ladder through v0.6.0 is fully built, plus the eight items that were
unplaced (now placed below) and the items from the public-sources review (scratch report), except the
**Parked** row. Complete is required before the sellable v1.0 release. Items are built as engine
features, not tied to a game. A second game is considered only after complete: the v0.6.0 rung is built
anyway, but the demo/second-game rung waits.

**Amended 2026-11-12 (owner; recorded in ADR-8588):** the sample game is no longer part of "complete" (dropped; a partner game is
the proof game). The v1.0-alpha truth pass (the "v1.0 alpha" row) checks "complete" without it.

Priority: P0 is the Red-Rouge requests (v0.2.3) and the showcase-video features; P1 is everything else.
The sprint starts when a partner game and Red-Rouge finish their current tasks. The path is a hybrid: everything
that can run in parallel does (see "Parallel workstreams"), each item still gated for correctness.
Nice-to-have items (the "next tier" of the review, ML/XR if cheap) run in parallel only if they cannot
slow the critical path.

## Version table

**Every unshipped item on this ladder is a candidate, not a promise. Rows already shipped or tagged (through v0.8.0) record completed releases; every row that has not shipped is built only if it actually improves the engine, needs a measured or demonstrated gain (or an owner call) before it is scheduled, and may be dropped or moved by the owner.**

| Version | Scope |
|---|---|
| v0.2.0 | **Baked light.** Probe volumes: bake from scenes, runtime, near field, dynamic objects; four-GPU player sweep green; look sign-off by the owner. |
| v0.2.x | Baked-light extras: quality, leak control, specular from probes, incremental bake, editor bake panel, debug views, clouds/weather (candidates: foliage/grass at scale, weather such as rain, snow and wind, alongside the existing scatter and clouds work, v0.2.x to v0.3.x), bindless, other renderer follow-ups as they land. **Added 2026-10-22 (ADR-1380):** Windows on real hardware as a gate item (the test machine; `docs/master-plan.md` § 3.2a); terrain virtual texturing on High beyond a near band, after finding why AMD is excluded; VRAM budgets per tier with a capped streaming pool; `docs/perf-log.md` as the performance record (append-only, exclusive-card runs only); a public benchmark scene set; per-vendor plate PSNR floors in the real-GPU gate; an external beauty ground truth beside the path tracer; the nested-prefab fix; the `templates` CI job. |
| v0.2.3 | **Red-Rouge requests RR-1..RR-7 (P0, added 2026-10-27, ADR-1525).** RR-1 two clocks (render dt vs sim dt) and render-out manifest v2; RR-2 replay speed/interpolation (presentation-only, v2_full still refused); RR-3 per-bus audio stems; RR-4 AOVs including instance id and velocity; RR-5 fade composited after AOV capture; RR-6 scoped tool-proxy tokens (`tool.<name>.*`); RR-7 `.frec` input recording. Design constraints: the Red-Rouge lane design constraints (scratch plan, 2026-10-27). Runs first (workstream W-G). |
| v0.3.0 | **Lightmaps.** UV2 atlas, density rules, baker, storage plus migrator, runtime sampling. |
| v0.3.x | Three lines (project decision 2026-10-22): **(m) renderer modularization first** (passes, resources and pipelines owned by the render graph, `frame.rs` split by pass, the forward shader split into imported modules with a bounded permutation set, a pass extension point); **(a) the renderer line, headed by dynamic GI** (`specs/27` stage 2a: SDF-traced probes with visibility) ahead of the rest: two-phase occlusion, visibility buffer plus meshlets, upscaler seam (DLSS/XeSS on the Windows rig; FSR3 frame generation prep only), hardware RT shadows; (b) general-engine completion (old M20), run in parallel: gameplay physics, character/save framework, templates, samples, guides; candidates also placed here: character controller polish, ragdolls, replay and demo recording, spectator camera, navmesh off-mesh links and dynamic obstacles, a basic sequencer; **added 2026-10-22:** the start of world streaming, HLOD and large-world coordinates, prefab variants, post-process volumes, a physical camera, an in-editor profiler, retargeting on real content, terrain editing, FBX import (pipeline-only, ADR first), the developer distribution and upgrade story, the headless dedicated-server target, the start of `regia_net` from a partner game's `ir-net` (owner consent), and embedded Lua for mods as an optional crate (owner-preferred, ADR first); **added 2026-10-27:** the localization pipeline, built on the existing Fluent (`.ftl`) files (string tables, locale switching, subtitles, editor extraction/validation). |
| v0.4.0 "content creation" | First of the three releases the `specs/22-tier2.md` feature set was split into (project decision 2026-10-22): world streaming finished, material graph editor remainder (with the shader-permutation policy in force), the full sequencer, post volumes remainder, 2D toolkit remainder, foliage wind and grass on a dynamic-caster shadow class, lens effects, OIT, screen-space SSS, water in the runtime frame (streams, lakes, a flat sea and the terrain's plane are drawn since ADR-1399 and ADR-1620; swell with surface queries is on the v0.1.28 line; the shore bake and floating bodies remain). An FFT ocean is a candidate for v0.4.x. **Added 2026-10-27:** DCC live link (editor-side, pipeline only); motion matching (animation, on top of retargeting); cloth and soft body (previously a v0.4.x candidate, now committed to complete); the plugin/extension API (stabilizing the v0.3.x (m) pass extension point and editor/runtime extension traits, with API snapshots); starter content (the asset set the templates and the sample game draw on). |
| v0.5.0 "multiplayer and tools" | `regia_net` completed from the `ir-net` extraction (replication, prediction, lag compensation, Steam sockets, lobbies, content handshake), the dedicated-server package, the UI designer, more importers, loudness normalization. The free-camera showcase demo (a packaged forest scene) is built and released here, not earlier; see `docs/showcase-plan.md`. **Added 2026-10-27:** voice chat (on `regia_net`, capture, codec, positional playback) and OpenXR (runtime and input; rendering through the existing swapchain seam). |
| v0.6.0 "editor complete" (owner plan 2026-11-12, ADR-8588) | **The editor complete**, including the material graph editor, the sequencer, the UI designer and the profiler (with the frame debugger); **tooling for the second-game systems** (generic vehicles, destruction level 2, procedural generation: their runtime systems shipped early, in v0.2.5 to v0.2.10, so this rung builds their editor tooling as engine features, and no second game has to be named first); **one format bump** carrying every frozen-format change of the line (ADR-7724; the rows and their state are in `specs/12-assets.md` § 4a "As planned for v0.6.0"); agent parity, editor extensions, stability, docs and accessibility. About four weeks after the v0.5.0 tag. Acceptance: `05-milestones.md` "v0.6.0". Before it, v0.5.x carries the v0.5.0 known issues and the reviewed runtime lanes, with no frozen-format change. Was (history, before ADR-8588): "second-game systems" (was v0.5.0 until 2026-10-22): Candidates, built only when the second game needs them, so the kinks get worked out against a real game, and only with a measured or demonstrated gain (or an owner call): generic vehicle physics; destruction and fracture level 2 (pre-fractured chunks: a fracture tool in the asset pipeline, chunk rigid bodies and breakable joints, pooling and caps; in multiplayer the server decides break events and clients play the fixed pre-fractured result); procedural generation (scatter and fill, a content graph built on the material-graph tooling, deterministic seeded and bakeable output; layout and asset-generation helpers only unless the game asks for more). If no second game is named by the v0.4.0 tag, Regia Engine's third-person template is finished to a free Steam demo by a team that does not build the engine, and that demo drives this rung. **Added 2026-10-27:** the sample game (built as an engine feature on the starter content; not a second game for the product). Under the "complete" definition the v0.6.0 items are built even without a second game; only the demo rung waits (see above). The owner dropped the sample game on 2026-11-12 (a partner game is the proof game). |
| v0.7.0 (shipped 2026-11-23; v0.7.2 2026-11-25) | **Game release** (`docs/releases/v0.7.0.md`, `docs/releases/v0.7.2.md`). Shipping netcode (wire 6, session resume, lobby hub and relay, net-soak gate row), gameplay rules (`.rules.ron`, `.playlist.ron`, `match-result`), tunnels and low-tier runtime readiness, and format batch 2 (`docs/formats/format-hashes-v0.7.0.ron`, `format-hashes-v0.7.2.ron`). |
| v0.8.0 (tagged 2026-11-30 at `a32a92fc44`, ahead of the 2026-11-19 version plan's Wed 2026-12-30 target) | **Format batch 3 and editor wave 2** (`docs/releases/v0.8.0.md`, ADR-11358). Format batch 3 (`docs/formats/format-hashes-v0.8.0.ron`; the last batch that may change an existing frozen format, ADR-10625), net wire 7, lockstep match saves, partner window/pacing/render requests, macOS shipping on Apple Silicon (ADR-8821), iOS as a supported game platform (ADR-10926), and the second editor wave (Rig Graph, polygon modeling, DSP graph, GOAP and Utility AI). Shipped with accepted known issues (a)–(f) (ADR-11358) and platform notes (g)–(j) (ADR-11530). |
| v0.8.1 | Patch release fixing the v0.8.0 accepted known issues (a)–(f) (ADR-11358: thin 64 kbit/s links, editor idle allocations, `thin_links` and `ios-sim-harness` acceptance bars, `third_person` `play.step` foot-IK paused frames, `thin_film_500` render cost pin, and the test-harness reds). |
| v0.9.0 (feature freeze and format batch 4 Sun 2027-01-10; tag Sun 2027-01-17; ADR-10625) | **Hardening, truth pass, and freeze.** Format batch 3 is the last batch that may change an existing frozen format (rows due Wed 2026-12-16, v0.8 freeze Sat 2026-12-19; no shape change to formats frozen in batches 1–3 after Sat 2026-12-19). Format batch 4 freezes Sun 2027-01-10 (additive new format families only for kept features whose specs finish after Wed 2026-12-16; no format additions or changes after Sun 2027-01-10 before v1.0-alpha, ADR-10625). Truth pass on "complete", known-issues burn-down, API freeze, clean-machine developer path across Linux, Windows, and macOS, 7-night net-soak streak and 20/20 crash-free soaks, platform passes (Linux, Windows, Android, Steam Deck, and macOS per ADR-8821; iOS game platform per ADR-10926), accessibility, docs, and security closure. |
| v0.9.1 (owner order 2026-12-13; ADR-15614) | **Editor/renderer follow-ups and 3D Regia Physics completion.** Every post-v0.9.0 3D physics work item moves into v0.9.1: resting/contact solver and speed closure, partner-game physics parity modules, the G1–G12 vehicle physics set (hover hull seam, SAT, hover integrator/contacts, trimesh, tow/carry, projectile hulls, walkers, seats, wrecks, debris, disc parity), and the default physics backend switch (integrated on the `v091-phys-integ` track, ADR-15614), alongside the v0.9.1 editor UI wave, renderer/terrain/agent/web-bridge lanes, and v0.9.0 forward-merge. |
| v0.9.2 (owner order 2026-12-13) | **2D planar Regia Physics and post-v0.9.1 follow-ups.** 2D planar Regia Physics (`v094-2d-planar-core-cx`, `v094-2d-planar-physics`) moves here ahead of the v0.9.4 2D authoring toolkit. |
| v0.9.4 "Getting started + 2D" (after v0.9.3, before v0.9.5 and v1.0 alpha; owner gap plan 2026-12-12; owner swapped v0.9.4 and v0.9.5 2026-12-12; ADR-15277, ADR-15278, ADR-15280) | **Complete 2D and a first hour for every kind of maker.** 2D project mode (`[game2d]` in `Regia.toml`), 2D lights (point, spot, ambient, normal-mapped sprites and tiles, hard shadows from occluder polygons), the editor's 2D scene view (draw, pick, gizmos, snapping, sort layers, Play), tile colliders (planar Regia Physics moved to v0.9.2), pixel-art rules (sprite snapping, filtering, sort layers and y-sort, atlas page caps), 2D audio listener, and the `platformer_2d` and `top_down_2d` templates (`docs/specs/86-2d-toolkit.md` §§ 14–22, 12 lane-days, lanes `v094-2d-*`; acceptance spec 86 § 21). The new-project wizard (template, Visual or Rust gameplay, starter content, target platforms, agent seat) in the editor, `regia new` and agent methods; the gameplay kit (`regia_kit`) and logic-graph node docs so the gallery templates' gameplay is authored in the logic graph, with `regia add node` and `regia logic eject` as the way to Rust; the agent seat (`drive`, `assist`, `off`) and the two-way parity check `cargo xtask seat-parity`; the first-hour book pages with a headless check per step; CC0 2D starter content (spec 143, about 28 lane-days, lanes `v094-gs-*`). New format shapes join format batch 4 (Sun 2027-01-10) or wait for the first post-alpha batch. |
| v0.9.5 "Alpha readiness" (after v0.9.4, before v1.0 alpha; owner order 2026-12-12, ADR-15280) | **What the alpha needs before it can be tagged.** The FreeBSD port, the release trust chain (signed `SHA256SUMS`, pinned key, verify before swap), tool crash containment, no-wait audio, the known-issue burn-down, the add-on host (`regia plugin install/uninstall/update` with the hash and publisher record, the add-on manager), and the free asset library, phase 1 of `docs/specs/145-asset-library-and-marketplace.md` (signed index snapshot from a public git repository, permissive-license allow-list, `regia library` CLI, `library.*` agent methods, editor Library panel; lanes `v095-library-*`). Phase 2 of spec 145 (the paid marketplace) stays v1.0.x. |
| v0.9.6 "Overflow" (after v0.9.5, before v1.0 alpha; owner correction 2026-12-13, ADR-15456) | **The last feature release before the alpha.** Every planned item that does not fit the frozen budgets of v0.9.0 to v0.9.5, plus new feature requests made after the 2026-12-13 freeze. New format families still meet format batch 4 (Sun 2027-01-10) or wait for the first post-alpha batch. Empty at creation; it does not move the alpha date by itself. If its contents cannot finish before the alpha cut, the maintainers decide between moving the date and moving the items after the alpha. |
| v1.0 alpha (tag `v1.0.0-alpha.1` Sun 2027-01-24, after v0.9.0; the date of the 2026-11-19 version plan, ADR-10517, and ADR-8588's estimate) | **No new features.** Runs after v0.9.0 with the truth pass on "complete" (ADR-1525, without the sample game since ADR-8588), the batch-4 frozen format table and API snapshots, the clean-machine developer path (`master-plan.md` § 3.7a: from install to a packaged build on a machine that never built the engine), soaks, platform passes (Linux, Windows, Android, Steam Deck, and macOS per ADR-8821; iOS game platform per ADR-10926), and outside alpha testers (the forest-demo team first). The v1.0 alpha is the complete engine in outside hands, not the sellable v1.0: a partner game live on Steam, the second game or outside-built demo row, the trademark and a support path stay v1.0 checklist rows. Acceptance: `05-milestones.md` "v1.0 alpha". |
| v1.0 | A viable product that can be sold. See the proposed checklist below. |
| v1.2 | After the sellable v1.0. Candidate, same caveat: destruction and fracture level 3 (runtime fracture, carving and deformation, with collider, navmesh and network sync). |
| macOS / iOS | **macOS** is a shipping platform on Apple Silicon (`aarch64-apple-darwin`, macOS 13+, runtime, editor, and CLI; no Intel or universal binary; ad-hoc signed and unnotarized until the Apple Developer account exists; ADR-8821). **iOS** is a supported game platform for iPhone and iPad (`aarch64-apple-ios` and `aarch64-apple-ios-sim`, minimum iOS 16, signed with the user's own Apple team; App Store and TestFlight stay owner-gated; ADR-10926). |
| Parked | (not part of "complete") Consoles, a general web game, Google Play services, digital humans, visual-graph codegen (except logic-graph eject to Rust, placed in v0.9.4 by ADR-15278, proposed), the WASM mod SDK, destruction level 3 (v1.2), VR hardware tests, and App Store/TestFlight submission (owner-gated): parked, owner to place. iOS is a supported game platform for iPhone and iPad (ADR-10926). Embedded Lua left this list on 2026-10-22 (v0.3.x candidate). |

## Scope freeze, v0.9.0 to v0.9.5 (owner order 2026-12-13, ADR-15456)

The scope of v0.9.0 to v0.9.5 is frozen as this table, the lane plans and the G items below record it. Every new feature
request goes to v0.9.6 (owner correction 2026-12-13). A request enters a frozen release only by a new explicit owner order recorded in an ADR.
Fixes, gate failures, known-issue burn-down and the v0.9.5 alpha-readiness work are not new scope. A frozen-release
lane that is not ready by its version's integration cut moves to v0.9.6 and does not delay the release.

Open-source gap items (survey 2026-12-13, owner order the same day):

| Item | Scope | Version | Lane | READY line |
|---|---|---|---|---|
| G-1 | openusd 0.8 → 0.9.0: USDC write, skeleton import, time samples, MaterialX reader | v0.9.3 | `v093-usd-090` | `USD090 READY <head40>` |
| G-2 | Luau dialect in `regia_script_lua` (supersedes ADR-1751's deferral) | v0.9.4 | `v094-luau` | `LUAU READY <head40>` |
| G-3 | Gaussian-splat render path (render side of Brush, Apache-2.0) | v0.9.3 | `v093-splat-render` | `SPLAT READY <head40>` |
| G-4 | Matcap view mode in the editor viewport | v0.9.3 | `v093-matcap-view` | `MATCAP READY <head40>` |
| G-5 | Geometry node graph on `graph_kit` + `regia_gen` | v0.9.3 | `v093-geometry-nodes` | `GEONODES READY <head40>` |
| G-6 | Catmull-Clark subdivision with creases and limit surface | v0.9.3 | `v093-subdiv-creases` | `SUBDIV READY <head40>` |
| G-7 | Sculpt core (brushes, dyntopo, multires, voxel remesh) in Regia | v0.9.3 | `v093-sculpt-core` | `SCULPT READY <head40>` |
| G-8 | Curve editor (tangent modes, channels, Euler filter) | v0.9.3 | `v093-curve-editor` | `CURVED READY <head40>` |
| G-9 | Convex decomposition port (CoACD's own MIT code) | v0.9.3 | `v093-coacd-port` | `COACD READY <head40>` |
| G-10 | Geometry processing (remesh, fairing, hole fill, curvature, geodesics) | v0.9.3 | `v093-geom-processing` | `GEOMPROC READY <head40>` |
| G-11 | Skinning decomposition (Dem Bones header library port) | v0.9.3 | `v093-dem-bones` | `DEMBONES READY <head40>` |
| G-12a | Export round-trip CI check (ideas only) | v0.9.5 | `v095-export-roundtrip-ci` | `RTCI READY <head40>` |
| G-12b | WFC tile synthesis in `regia_procgen` (ideas only) | v0.9.4 | `v094-wfc-tiles` | `WFC READY <head40>` |
| G-13 | Mesh-map baker gaps (height, name match, skew, GPU maps, 4K/8K, batch) | v0.9.3 | `v093-baker-gaps` (staged until `v093-mesh-map-baker-fin` exits) | `BAKEGAPS READY <head40>` |
| G-14 | Compact agent surface: 4-tool facade, GBNF export, 4-view, batch rollback, clearance/section (ideas only) | v0.9.5 | `v095-agent-compact-surface` | `AGENTSURF READY <head40>` |

## Not yet placed

Nothing is unplaced. The eight items that were listed here are placed (2026-10-27, ADR-1525):

| Item | Rung |
|---|---|
| Localization pipeline (on the existing Fluent files) | v0.3.x (b) |
| DCC live link | v0.4.0 |
| Motion matching | v0.4.0 |
| Cloth and soft body | v0.4.0 |
| Plugin/extension API | v0.4.0 (pass extension point from v0.3.x (m)) |
| Starter content | v0.4.0 |
| Voice chat | v0.5.0 |
| OpenXR | v0.5.0 |
| Sample game | Not planned: dropped by the owner on 2026-11-12, a partner game is the proof game (ADR-8588); the starter content and templates stay. Was: v0.6.0 (engine feature on the starter content) |

Placed earlier on 2026-10-22 (`docs/master-plan.md` § 3.10): realtime GI without a bake (v0.3.x (a)); post-stack
volumes, prefab variants, animation retargeting and the in-editor profiler (v0.3.x (b)); nested prefab fix
(v0.2.x); matchmaking (v0.5.0). Found to exist already: foot IK, HDR output. The master plan's feature
matrix (`docs/master-plan.md` § 4) records what a check of the code found for each.

## Parallel workstreams (project decision 2026-10-27, ADR-1525)

Each workstream has its own integ line and conflict domain; one shared gate. Merges to main go in small
batches after the gate. Renderer `frame.rs` edits happen only in W-A. Format changes need migrators.
Every item gets an ADR, an agent surface and a guide page. Tags only on gated commits.

| Id | Workstream | Scope |
|---|---|---|
| W-A | Renderer | v0.3.x (m) modularization first, then (a): dynamic GI, visibility buffer, upscalers and RT shadows, lens effects, OIT, SSS, ocean. Owns `frame.rs`. |
| W-B | Light | v0.3.0 lightmaps (UV2, baker, storage plus migrator, runtime sampling); touches the asset pipeline bake first, `frame.rs` only at the sampling step. |
| W-C | Gameplay, AI, animation | Environment queries, state trees, smart objects, montages and warping, camera framework, data/curve tables and choosers, abilities, motion matching, retargeting, ragdolls, crowds. |
| W-D | Editor, tools, content | Validators and reference viewer, localization, per-entity levels and data layers, functional tests, material graph editor, sequencer, UI designer, prefab variants, terrain editing, in-editor profiler, DCC live link, starter content and sample game (the sample game dropped by the owner on 2026-11-12, ADR-8588), plugin API, Lua mods. |
| W-E | World, physics | World streaming, HLOD, large-world coordinates, vehicles, destruction L1-L3, cloth and soft body, procedural content graph, foliage and grass wind, water finish. |
| W-F | Net, platform, media | `regia_net`, dedicated server, lobbies and matchmaking, voice chat, chunks/DLC/Android packs, video playback, OpenXR, FBX import, per-release Windows/Android/Mac/Deck gates. |
| W-G | Red-Rouge and showcase (P0, first) | v0.2.3 RR lanes, showcase integration, and the showcase-video features. |

Prerequisites: an ADR registering the public-spec source class, then spec-writer work producing
Regia-term specs (builders never read the original text), then builder lanes.

**Truth pass 2026-11-01 (ADR-2033).** Every item below that was "still to place" has since been built and
shipped in a tag (v0.2.4 to v0.2.10); the master plan's matrix (§ 4) has the evidence per item.

| Item | Status at v0.2.10 | Shipped in |
|---|---|---|
| DCC scene feed | built (`dcc_feed`, format `dcc-feed-protocol-v1`) | v0.2.6, finished v0.2.9 |
| Motion matching | built (`regia_animation::motion_matching`) | v0.2.8 |
| Cloth | built (PBD, LOD, self-collision) and soft bodies (`regia_physics::cloth::soft`: pressure, tetra and shape-matching models, spec 55 § 2.8) | v0.2.7 |
| Localization pipeline | built (startup locale and fonts, gather, bundles, plurals) | v0.2.4, v0.2.9 |
| Plugin/extension API | built (editor and framework extension hosts, `extensions.ron`); no stable binary ABI | v0.2.9 |
| Starter content and a sample game | still thin: templates and samples only, no packaged starter content | not placed |
| OpenXR | `regia_xr` has the scripted backend and, behind `openxr-loader` (default off), a desktop loader binding. Creating a graphics session does not build a swapchain and returns `xr_unsupported`; headset proof stays parked | v0.8.0 (loader binding); v0.2.6 (gaps), v0.2.10 (stereo) |
| Voice chat | built (capture, Opus, `voice-opus`) | v0.2.5, v0.2.9 |

Also shipped from rungs that were listed as future: vehicles, destruction level 2 and convex decomposition (v0.6.0
candidates, built early in v0.2.5 to v0.2.7); FBX and OBJ import; `regia_net` with replication, prediction, lag
compensation, lobbies and a dedicated-server package (the v0.5.0 rung, v0.2.5 to v0.2.10); the UI designer; EBU R128
loudness; embedded Lua (`regia_script_lua`); the nested-prefab fix; HLOD, stream grid and floating origin in
`regia_scene`; a terrain grass field; the sequencer; an FFT ocean (v0.2.10); soft bodies (v0.2.7, with cloth).

**Truth pass 2026-11-02 (ADR-2312), updated 2026-11-05 (ADR-2767).** Built on the v0.2.12 candidate (`integ/v033`) and
carried into the v0.2.13 candidate (`integ/v034`) on 2026-11-02: the FSR 3 frame interpolator
(`frame_gen::INTERPOLATOR_PORTED` is `true`; it was `false` in v0.2.11) and GPU order-independent transparency
(`regia_render::frame::oit_gpu`). Both are in the v0.2.13 tag (2026-11-03) and the v0.2.14 tag (2026-11-05); v0.2.12 was
never tagged (checked with `git grep` at the tags). Not built: a bundled DLSS/XeSS SDK (`XessSdk` and `DlssSdk` in
`crates/regia_render/src/upscaler/vendor.rs` are stub bindings). Added in the v0.2.14 tag: terrain and scatter casters
for the ray-traced sun (`regia_terrain::trace_proxy`, ADR-2310), off in every preset.

## Two-week burn-down update (2026-11-08 — historical)

> **Historical snapshot (retained for the record, superseded by later tags and ADRs).** The 2026-11-22 v0.5.0
> burn-down targets and the macOS sentence below are no longer live: v0.5.0, v0.6.0, v0.7.0,
> v0.7.2, and v0.8.0 have shipped; macOS is a shipping platform on Apple Silicon (ADR-8821); and iOS is a supported
> game platform (ADR-10926). Live version targets (v0.8.1, v0.9.0, and v1.0 alpha) are in the Version table above.

The owner's v0.5.0 deadline is **Sunday 2026-11-22**. The ladder above remains the scope/candidate record;
its historical implementation notes are superseded, where contradicted, by the pinned code/test evidence in
[the v0.5.0 burn-down](plans/v05-burndown.md) and the replacement calendar in `master-plan.md` § 3.9.
ADR-4587 records proposed scope refinements; no acceptance criterion or release gate is silently waived.

The audited v0.2.19 candidate (`origin/lane/sprint-integ-v041` 1a9420a40, based on v040 b81b90c34) already
contains lightmap format v7, tier derivation/multipage atlases, SDF/visibility GI and radiance caching, ReSTIR DI,
GPU OIT, the FSR3 interpolator, physical cameras, prefab variants, editor flame captures, streaming/HLOD, 2D
auto-tiling, sequencer tracks, UI designer, importers and loudness normalization. This is implementation evidence,
not all-platform acceptance. Real graph-driven built-ins, final lightmap/GI look and device evidence, failed
Android lifecycle acceptance, real network matches and demo integration/package proof drive the remaining work.
The XeSS evaluation remains a stub; OpenXR's real loader remains unbuilt and unplaced. Several finished demo and
network acceptance branches are outside the candidate and must be integrated rather than re-created.

Targets: v0.3.0 Nov 11; minimal m Nov 12 (only if approved), b Nov 13, a Nov 16; v0.4.0 Nov 18;
v0.5.0 Nov 22. These are conditional gate dates. The November 18 cut line moves only approved candidates/depth
work to v0.5.x; it does not turn failed mandatory tests, unavailable devices/accounts or unsigned look verdicts
into passes. macOS is a shipping platform (ADR-8821; `crates/regia_platform/src/platform/macos.rs`) and the partner game track remains separate.

## A partner game track (separate, not dated by us)

Gate C/D, M18 stabilisation and M19 Steam depend on a partner game and are not dated by the engine
plan. They run beside the version ladder.

## v1.0 "sellable" checklist (PROPOSAL for the owner to edit)

- [ ] Developer-ready docs and project templates (a new game developer gets from install to a packaged build without engine source).
- [ ] Stable, versioned content and API formats, each with a migrator and `regia upgrade-project` support.
- [ ] A support and update path (release cadence, upgrade notes, how issues are reported).
- [x] Licence terms final (`07-licensing.md`) (project decision 2026-10-27).
- [ ] Rename and trademark (owner-gated). The rename is done: Regia Engine since v0.2.0 (ADR-1388); the trademark stays with the owner.
- [ ] a partner game live on Steam running Regia Engine.
- [ ] A second game (considered only after complete, 2026-10-27), or a Regia Engine demo built by a team that does not build the engine, shipped on Steam (added 2026-10-22).
- [ ] Windows verified on real hardware on every release (a gate item since v0.2.x).
- [ ] Developer distribution and upgrade story proven on a clean machine (added 2026-10-22).
- [ ] Consoles and scripting positions stated in `07-licensing.md` (added 2026-10-22).
- [ ] A blind look panel with people other than the owner (added 2026-10-22).
- [ ] Performance budgets (`06`) met on the reference hardware.
- [ ] Soak and lifecycle tests pass.
- [ ] Accessibility (UI and input) reviewed.
- [x] API stability snapshots (`docs/api-snapshots/`) taken for the public crates.

## Truth pass 2026-11-05 (ADR-2828)

Expected dates from the gap audit (`<scratch>`; confidence in `progress.md` "Rung status"):
v0.3.0 about 2026-11-08, v0.4.0 about 11-14, v0.5.0 about 11-19. They assume the owner answers within a day and that the
audit's lists are frozen scope. Since the last pass: lightmaps are built through v0.2.14 (UV2 atlas in the baker, GPU
baker, every tier, editor panel, levels, denoise and HDR block encoding); PIE with N clients in one process is on the
v0.2.15 candidate line; Steam sockets and lobbies are in tags but mock-tested only. Still open per rung are listed in
`progress.md`; the version table above is unchanged in scope.

## QUIC session transport (v0.9)

Parked for v0.9. `regia_net::quic` stays one connection bound to `127.0.0.1` (error `quic_bind` for any other address). A non-loopback QUIC session (bind beyond loopback, use as a `NetSession` transport) is not this release: spec 120 § 11.6 and ADR-10077 keep QUIC a loopback option through v1.0, and the session transports remain raw UDP and Steam sockets. Reason: a WAN QUIC session (path validation off loopback, a certificate story, session join) is larger than a fix of the loopback datagram socket.

## Prefix rate-limit link grade (v0.9)

Parked for v0.9 with no declared need. `LinkGrade` stays the four path grades (`good`, `fair`, `poor`, `interrupted`). A source prefix that has spent its pre-proof answer share (spec 120 § 11.4) is refused by `AnswerShare::try_admit` and gets no grade of its own: no HUD, agent method, log line or stats row asks for one. `SendError::RateLimited` (the reliable-message send cap on one connection) is a different thing, and the spec's controller event `RateLimited { peer }` (a declared send need) is not built either. Revisit when a game declares that need (ADR-14071).

## Asset library and marketplace (spec 145, ADR-15279, proposed)

The maintainers decided on 2026-12-12 to build the free catalog first and add paid listings once the company is registered.
That unparks the S-24 "Marketplace" row below.

| Version | Scope |
|---|---|
| v0.9.5 "Alpha readiness" | Foundations the library builds on, already planned there: the release trust chain (signed `SHA256SUMS`, pinned key, verify before swap), `regia plugin install/uninstall/update` with the hash and publisher record, the add-on manager. |
| v0.9.5 "Alpha readiness" (phase 1, before v1.0-alpha) | **Phase 1, the free library**: the signed index snapshot from a public git repository (no server, no running cost), the permissive-license allow-list checked by CI, PR curation and yanking, `regia library` CLI, `library.*` agent methods, the editor Library panel (desktop only), lockfile, offline use, clean uninstall, no code run at install, seed entries (starter pack, templates, sample projects, sample plugins). Lanes `v095-library-*`, 10.5 lane-days (spec 145 § 12.1). Its four new formats join format batch 4 (Sun 2027-01-10) or ship marked unstable. |
| v1.0.x (after the company is registered, early January) | **Phase 2, the paid marketplace**: entry format 2 with `[commerce]` (free entries stay format 1, older engines read `snapshot/v1`), license keys and DRM-free downloads, checkout through a merchant of record or a payment processor, payouts, refunds, takedown with a DMCA agent, revenue split (proposed 88/12, project decision). Every server and spending item needs owner approval, item by item (spec 145 § 8.8). Lanes `v10x-market-*`, 9 lane-days without a backend, 13 with one. |

## Parked appendix: the spec-out rows O-SPECOUT parked (ADR-12195, 2026-12-01)

The **Parked** row of the version table lists device targets. This appendix is the second parked list: the burn-down
plan's spec-out rows (`plans/plan-burndown-v1.md` § 2.2 and § 3.2). The owner parked the rows no customer asked for on
2026-11-23 (O-SPECOUT, "I defer to your defaults"; ADR-10625 point 4). ADR-10868 froze the file shapes of the kept
features; ADR-12195 records the park. Like the Parked row, these rows are **not part of "complete"**: no spec is cut
and no build change is briefed for a parked family before v1.0-alpha. The § 3.2 spec-out cell ("specs plus about 70
lanes", up to 380 hours) is closed as parked: the kept rows below build in lanes briefed before ADR-12195, and no
build change is cut from the 380 hours.

To un-park a family: the owner rules in writing, an ADR records it, and then the spec named in the last column is cut
first. The spec is named here and is not written. A parked family adds no format family; batch 4 gains one only if the
owner un-parks it (ADR-10625 point 1; `xtask/tests/specout_format_rows.rs`).

### Kept rows (built in v0.9 by their own lanes; not parked)

| Plan row | Kept feature | Lane | Record |
|---|---|---|---|
| N-28 | Own-stream recording and cross-level demos | `v09-net-replay-rest-a` | ADR-10868; shapes frozen in spec 103 § 15 |
| SP-43 | Old-protocol playback | `v09-net-replay-rest-a` | spec 103 § 11; not a spec-out row |
| SP-43 | Prediction in playback and the scrub bar | `v09-net-replay-rest-b` | spec 103 § 11; not a spec-out row |
| SP-43 | Chunk compression | `v08-ki-tools-pak-replay` | ADR-10748 (`.netdemo` v2) |
| SP-39 | Navmesh editor tools: link and anchor tools, streaming area paint, crowd air control | `v09-navmesh-editor-tools` | ADR-10868 point 4; no new family |
| SP-39 | Per-polygon flags | `v08-level-nav-settings` | that change's one batch-3 step |
| SP-51 | Outline lakes | `v09-water-outline-lakes` | kept; the rest of W-25 is parked |
| SP-21 | Agent gen CSG (union and difference) | `v09-agent-gen-csg` | ADR-11052 |
| S-24 | ABI and signing | `v09-plugin-dynamic-ext-a`, `v09-plugin-dynamic-ext-b` | spec 57 |
| S-25 | Ability replication (the built part) | `v08-ability-replication` | ADR-10429; not re-parked |
| S-25 | Visual dialogue editor: the Conversation panel (`regia_editor::conversation_panel`, `editor.conversation_*`) | `conversation-graph-editor` | ADR-3298; spec 56 § 13 is what ships; not re-parked |

### Parked rows (the plan's § 2.2 spec-excluded table)

The parked item is the addition named in the second column. What a spec already built ships today and stays.

| Row | Parked item (what ships today stays) | The spec an un-park would cut (not written) |
|---|---|---|
| N-28 | Predicted rigid bodies (characters are predicted; other rigid bodies are proxies) | spec 73 § 15 |
| N-28 | Entropy coding of demo chunks (lz4-compressed chunks ship in `.netdemo` v2) | spec 103 § 15 |
| N-28 | Relay cluster (the single relay, `regia_net::relay`, is built) | spec 103 § 15 |
| N-28 | Peer-to-peer mesh | spec 103 § 15; spec 120 § 1.2 |
| L-08 | Full-body IK retarget | spec 85 § 9 |
| L-08 | Finger curl | spec 85 § 9 |
| L-08 | Vertex-animation textures | spec 85 § 9 |
| L-08 | Motion-matching graph node | spec 52 § 11 |
| L-08 | GPU cloth (CPU cloth ships) | spec 55 § 11 |
| L-08 | Hair (strand and groom simulation and rendering; spring-bone chains ship, `regia_animation::spring`) | spec 55 § 11 |
| L-08 | Tearing (re-meshed; the optional per-edge cut of spec 55 § 2.5 ships) | spec 55 § 11 |
| W-25 | Road bridges and tunnels | spec 64 § 12 |
| W-25 | Traffic (lanes, lane graphs, simulation) | spec 64 § 12 |
| W-25 | Rivers with flow | spec 64 § 12 |
| W-25 | Vertical 3D streaming cells | spec 78 § 21 |
| W-25 | Hole brush (hole painting as a raster brush) | spec 82 § 12 |
| W-25 | Wind volumes | spec 88 § 11; spec 82 § 12 |
| W-25 | Underwater ribbons | spec 100 § 9 |
| W-25 | Wave run-up | spec 87 § 10 |
| S-23 | Lightning | spec 99 § 16 |
| S-23 | Lens rain (rain on the camera lens, screen droplets) | spec 99 § 16 |
| S-23 | Wall streaks (rain streaks running down walls and windows) | spec 99 § 16 |
| S-23 | Snow deformation (footprints, tire tracks) | spec 99 § 16 |
| S-23 | 128³ cloud noise; hero clouds | spec 99 (a new section: no spec lists them today) |
| S-25 | Cue router | spec 53 § 11 |
| S-25 | Split-screen camera composition | spec 35 § 13 |
| S-25 | Smart-object network claims (network authority for claims) | spec 39 § 14 |
| S-25 | Per-instance overrides (per-instance property overrides) | spec 37 § 6 |
| S-25 | Fault injection (network fault injection) | spec 41 § 11 |
| S-25 | Vendor post-mortem SDKs | spec 54 § 11 |
| S-25 | VP9/AV1 alpha and HDR video | spec 50 § 11 |
| S-24 | Marketplace (the registry or marketplace; signing is kept, S-24 above). Unparked 2026-12-12 by ADR-15279: free library in v0.9.5, paid marketplace in v1.0.x | spec 145 (was spec 57 § 11) |
| S-24 | Luau (a second scripting backend) | spec 84 § 10 |
