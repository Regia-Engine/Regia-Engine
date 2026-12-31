# Versions and release order

Regia is a **rolling release without version numbers** before the alpha (project decision 2026-12-21, ADR-16714). All
work merges into one rolling integration branch, the full gate runs every night, and a public weekly goes out every
Thursday. This page is the **order list**: the order groups below set the order to build and merge in. They are not
release promises. The tagged releases up to v0.9.1 are history and keep their rows in the
[Version table](#version-table).

## How releases work

- **Weeklies.** The Thursday weekly is the most recent nightly that passed the full gate. It gets a snapshot tag
  `YYYY.MM.DD`; the first is `2026.12.31`. Apps pin these date tags and nothing else. Release notes go by date.
  [Upgrading from v0.9.1 to the weeklies](guide/upgrade-weekly.md) covers the move for a project.
- **The alpha** keeps the tag `v1.0.0-alpha.1`. It is **planned for Sun 2027-02-07** (fallback Sun 2027-02-14) and
  **aimed at Fri 2027-01-15**. 02-07 is the date the apps and the public plan on.
- **Order groups.** Groups 1 to 8 below took the place of the planned v0.9.2 to v0.9.8. A group may start before the
  one ahead of it finishes; only a real dependency (named under each group) makes work wait. To make the 01-15 aim,
  groups 1 to 7 have to be merged by the 2027-01-14 nightly; the plan weeklies below are the 02-07 plan.
- **Build and merge without stopping.** A lane writes the code, runs the cheap checks it can and commits. No lane
  waits more than 30 minutes for a build slot: it reports the checks it owes instead. Finished lanes merge into the
  rolling branch in daily batches. Batch checks and the nightly gate find the breaks, and fix changes repair them on
  the rolling branch. Every free slot goes to whatever gains ground: the next order group, the known-issue
  burn-down, finish lanes for partial work.
- **The gate holds.** A shipped weekly passes the full gate. "Fix later" means later in the rolling branch, never in
  a shipped weekly. The alpha has zero known issues.
- **Slip rule** (replaces every old cut rule). An item that is not READY at a weekly rides the next one, and the
  weekly notes list it with its new date. Nothing moves after the alpha without a project decision.
- **Order inside a gate.** When the gate is full, rows enter in this order: rows an app needs, rows on the demo path,
  format rows, the other rows of the order groups. Burn-down rows fill the rest; they yield in a tight week and
  catch up in the next.
- **Formats.** Batch 3 froze Sat 2026-12-19; its steps reach the 2026-12-31 weekly. Batch 4 is additive only: rows
  are due Fri 2027-01-08 and it freezes **Sun 2027-01-10, a hard date** (ADR-10625). Every format an app writes is in
  batch 4. Batch 5 is the one exception the owner allowed (ADR-16714): additive only, rows due Fri 2027-01-22, freeze
  Sun 2027-01-24, for the format rows of items that land after 01-10. The format window after the alpha stays
  owner-gated.
- **Stability.** From the 2026-12-31 weekly through the alpha candidate (Thu 2027-02-04), the calls and files of live
  capture, the take record, offline re-render, the path-shot host, the smoke project and the release assets do not
  change. If one must change, the weekly notes list it.

### What every weekly has

An app can take a weekly without reading the commits (ADR-16634):

| Part | Rule |
|---|---|
| Tag | The snapshot tag `YYYY.MM.DD`. It is the only tag of a weekly. |
| Reported version | `[workspace.package] version` is a build number, not a release name: Cargo needs one, and `agent.hello` and the editor report it so that an app can compare two builds. Every weekly raises it, so it sorts after the last weekly's (semver precedence, no build metadata, no pre-release suffix on `0.x`) and before `1.0.0-alpha.1`. |
| Files | A Linux tarball, `regia-<tag>-linux-x86_64.tar.gz`, and a `SHA256SUMS` that lists every `regia-…` file. The date names the files, never the reported version (ADR-17976). Every program is built with `REGIA_SNAPSHOT_TAG=<tag>`, so that `regia --version` names the tag and a new project pins it (ADR-16875). |
| Notes | `docs/releases/YYYY.MM.DD.md`. It states the reported version on a line of its own (``Engine version: `0.9.2`.``) and always has the sections **Theme types**, **Formats** and **Agent protocol and tool wire**. A section with no change says so. |
| Slipped items | The note's **Slipped** section lists each item that rides a later weekly, with its new date. |

`cargo xtask release-notes --snapshot <tag>` drafts the note. `cargo xtask release-contract --tag <tag>` checks the
version, the note and the files (`book/user-guide/release-notes-tool.md`). Neither command tags, signs or publishes.

## Dates and checkpoints

| Date | What |
|---|---|
| Thu 2026-12-31 | First weekly, tag `2026.12.31` (order group 1; the 12-24 weekly did not go out) |
| Mon 2026-12-28 | Last day for the maintainers' look sign-off on the cloud and IBL goldens (CLOUDPHASE) |
| Fri 2027-01-08 | Batch 4 rows due; last day for a go on a reserved slot |
| **Fri 2027-01-08** | **Checkpoint:** 2027-01-15 is live if the known-issue burn-down and order groups 1 to 5 are mostly merged |
| **Sun 2027-01-10** | **Format batch 4 freezes** (hard date); snapshot tag of that nightly for the apps |
| **Fri 2027-01-15** | **Aim date** for `v1.0.0-alpha.1`. If it is not green, work continues to 2027-02-07 without a replan |
| Thu 2027-01-21 | The demo weekly; the demo pins it |
| Fri 2027-01-22 / Sun 2027-01-24 | Batch 5 rows due / batch 5 freezes |
| **Sun 2027-01-24** | **Demo milestone** (see below) |
| **Thu 2027-01-28** | **Feature-freeze check** for 02-07: any open placed item, or more than 100 burn-down gate rows left, moves the alpha to 02-14 |
| Thu 2027-02-04 | Alpha candidate: no new features |
| **Sun 2027-02-07** | **Planned alpha** `v1.0.0-alpha.1` (fallback Sun 2027-02-14) |

**Capacity.** About 846 gate rows are left: 468 for the order groups and 378 for the known-issue burn-down (291 lanes
after the 2026-12-22 merge, at 1.3 rows each). A merge row costs about 1.3 gate rows and a build change about 1.5. The
02-07 plan needs 150 rows a week; the best week so far is about 200; the 01-15 aim needs about 240 a week. Merging in
batches without a full check per lane is what makes the aim possible, and the nightly gate carries the risk. The
burn-down is the largest single risk: 291 lanes, plus 49 lanes waiting on a decision document and 35 device runs
that need the owner.

## Order groups

Item ids are those of the replan and the lane queue. "Plan weekly" is the weekly that carries the group under the
02-07 plan; gate rows are the group's share of the 846.

| Group | Theme | Plan weekly | Gate rows |
|---|---|---|---|
| 1 | 2026-12-22 integration merge, look, demo sets, live dials | Thu 2026-12-31 | 4 |
| 2 | Add-on host, film engine, content tools, own physics tail | Thu 2026-12-31 | 98 |
| 3 | Getting started, 2D, `regia_presenter`, `regia_style`, the app-critical batch | Thu 2027-01-07 | 84 |
| 4 | Alpha readiness, typed physics API, format batch 4, the old-name purge | Sun 2027-01-10 | 65 |
| 5 | GPU physics tier 1, crowds, cloth, vehicles, grass, ray-traced shadows | Thu 2027-01-14 | 87 |
| 6 | Web demos, agent protocol, POM flat and curved, grow-region select | Thu 2027-01-21 | 62 |
| 7 | Editor tools, late physics, items pulled in from after the alpha | Thu 2027-01-28 | 68 |
| 8 | Known-issue tail, truth pass, alpha candidate | Thu 2027-02-04 | 60 (burn-down tail) |

Standing work runs beside every group and is not reordered: the known-issue burn-down, follow-ups that verify
finished lanes, Mac check batches and the lanes already running.

### Order group 1 (was v0.9.2): integration merge, look, demo sets, live dials

- **Contents:** the 2026-12-22 integration merge. Window layer and UI library backports (G1, G2), design tokens
  (G9-0559), the studio look (LOOK), brush, planar reflections and grade tools (0550, 0549, 0551), water optics
  (WATER-OPT), terrain blend (TERR-BLEND), card maps (R-CARD1, R-CARD3), the rest of the editor-look line
  (V092-REST), spring bones (RA-5), terrain tools R1, R2, R3 and R6 (TERR-R1236), the crater film item
  (FILM-CRATER), live dials (TUNE), client-server netcode (NET-CS), many-unit performance (PERF-UNITS), the agent
  flow (AGENTFLOW), the beach demo set with its W1 to W3 jobs (BEACH, jobs 10317 to 10319), the forest demo set
  (FOREST), the companion handoff (HANDOFF; ADR-16512, ADR-16558, ADR-16560), demo sets (DEMOSET) and the format
  batch 3 steps (FMT-B3). Build changes: icons in app builds (10439), the release contract (REL-CONTRACT: the date
  snapshot tag, a Linux tarball with `SHA256SUMS`, three fixed sections in the weekly notes). Merge row: the docs
  fixes (DOCS-SHOTS, READY).
- **Depends on:** v0.9.1 (tagged). Nothing else.
- **Gate extras:** the 12-22 merge passes the full nightly gate; the tag `2026.12.31` exists with a Linux tarball and
  `SHA256SUMS`; the token and icon hashes match the icon README; the weekly notes have the three fixed sections.

### Order group 2 (was v0.9.3): add-on host, film engine, content tools, own physics tail

- **Contents:**
  - *Add-on host:* the chain in merge order 0563 (ADR-15345), 0565, 0567, ADDON-DOCK, 0566, then the tool wire
    statement (TOOLWIRE); the release trust chain (0562); no-wait audio (0561).
  - *Own physics, tail:* own queries (PHYS-OWNQ), 2D core (PHYS-2D), own store (PHYS-STORE), dropping the legacy
    path (PHYS-DROPLEG), buoyancy v2 (PHYS-BUOY).
  - *Content tools:* the mesh-map baker (BAKER) and its gaps (G-13), weathering (WEATHER), texture live link
    (LIVELINK, a build change: it was never built), runtime wear (WEAR, a build change: it was never built), subgraph
    bake (SUBGRAPH), spring-bone seek (G3), CJK fonts (FONTS-CJK), the G rows G-1, G-3 (job 10483), G-5, G-6, G-7,
    G-8, G-10 and G-11, fur shells (R-CARD2), mesh booleans (MT-R3), pen tilt (MT-R1), `_DEFORM` (DEFORM), terrain
    mesh export (TERR-R5) and cover maps (TERR-COVER), matcap view (RA-3, the G-4 row), material real size (RA-2),
    motion database features (RA-6), the groom format (HAIR-FMT).
  - *Film engine:* camera (FILM-CAM), rules (FILM-RULE), drone (FILM-DRONE), events (FILM-EVENTS, ADR-15931),
    blowdown (FILM-BLOWDOWN), hover (FILM-HOVER), live capture (FILM-CAPTURE, ADR-15934; Mac checks owed), rotor
    (FILM-ROTOR, ADR-15930), boom (FILM-BOOM, ADR-15929), effects (FILM-VFX), water reflections (FILM-WATERREF),
    per-asset impact sounds (AUDIO-IMPACT), and the contract items FILM-NOTES, TAKE-RECORD, PATHSHOT-HOST,
    SMOKE-PROJ and KIT-CHECK.
  - *Other:* the impostor note (IMPOSTOR-NOTE), aurora (AURORA), canopy skinning (CANOPY: CANOPYSKIN 1 and 2,
    blocked), and the cloud and IBL goldens (CLOUDPHASE) once the maintainers sign off the look.
- **Depends on:** group 1 (G1, G2, G9, R-CARD1, FMT-B3, TERR-R1236). Inside the group: the add-on chain order; BAKER
  before G-13 and WEATHER; FILM-CAPTURE before TAKE-RECORD.
- **Gate extras:** both add-ons install by package and open a dock tab (smoke level; the full run is ADDON-ACCEPT in
  group 4); the smoke project records a live take, writes the take record and re-renders it offline through the
  path-shot host, headless; every FILM-NOTES contract has a passing test; the physics audit shows no legacy path in
  use; the Mac check batch for live capture has passed.

### Order group 3 (was v0.9.4): getting started, 2D, presenter, style, app-critical batch

- **Contents:**
  - *Getting started and 2D:* the built sets (2D-CORE, 8 merges; GS-CORE, 15 merges) and the staged waves 2D-W2 and
    GS-W3 to GS-W6 (`docs/specs/86-2d-toolkit.md` §§ 14–22; spec 143).
  - *App-critical crates:* `regia_presenter` (SYW, ADR-15799), `regia_style` (STYLE), moments for demo recordings
    (F1-MOMENTS).
  - *App-critical batch:* splat glTF extension and SPZ (RA-9), live-link region upload (MT-R2, job 10484, blocked
    until LIVELINK lands), convex decomposition redo (G-9), add-on host rest (R6 to R11), grass preview calls
    (jobs 10470 and 10471: GRASS-LOAD-SET and GRASS-FAR-TINT), viewer rendering fixes (HALL-FIX), the web budget
    note (WEB-BUDGET), strand rendering (HAIR-RENDER).
  - *Other:* Luau scripting (G-2), tile solver (G-12b, RA-14), vertex dent (VDENT), RACINGLINE, the drone gap check
    (10436).
- **Depends on:** group 2 (PHYS-2D, ADDON-DOCK, FILM-CAPTURE, FILM-DRONE, G-3, LIVELINK, HAIR-FMT). SYW and STYLE
  depend only on group 1 and start at once.
- **Gate extras:** the first-hour run and the 2D acceptance pass; `regia_presenter` has a test that fails if the
  editor crate enters its dependency tree; `regia_style` builds with no UI library and no editor dependency;
  `moments.list` returns moments after `demo.play` on the smoke project.

### Order group 4 (was v0.9.5): alpha readiness, typed physics API, format batch 4, old-name purge

- **Contents:**
  - *Alpha readiness:* the FreeBSD port (FREEBSD; it also fixes a red main, so it merges as soon as it is READY,
    ahead of the group) and its follow-up (POSTBSD), the free asset library phase 1 (LIB-P1,
    `docs/specs/145-asset-library-and-marketplace.md`), the ST set ST-01 to ST-11 and ST-21 to ST-23 (guarded save,
    crash recovery, GPU-loss recovery, start-up ladder, file confinement, path hardening, add-on scan isolation,
    audio follow-ups, release evidence, process rules, progress fragments), export round-trip CI (G-12a), the shared
    agent tool surface (G-14), the add-on permission model (RA-10), the add-on acceptance run (ADDON-ACCEPT).
  - *Physics:* the typed physics API (PHYS-TYPED, ADR-15689, ADR-15690) and the removal of the remaining legacy
    physics crate dependencies (PHYS-DROPDEPS). Group 5 builds on both.
  - *Old-name purge* (PURGE): the pre-rename name leaves the tree, after the group 2 and group 3 branch merges so it
    does not collide with them.
  - *Format batch 4 rows:* crowd (CROWD-FMT), garment (CLOTH-FMT), grasp (GRASP-FMT), scatter fields (SCATTER-FMT),
    ambience and clip events (FMT-SOUND), grass v1 (FMT-GRASS), the three ST rows that carry a format (asset relink,
    keymap, fonts), the batch itself (FMT-B4) and the statement of the post-alpha format window (FMT-WINDOW).
- **Depends on:** group 2 (the add-on chain, 0562, 0561, the physics tail), group 3 (R6 to R11, the grass preview
  calls).
- **Gate extras:** format batch 4 is frozen on Sun 2027-01-10 with every FMT-B4 row filed; ADDON-ACCEPT passes with
  both add-ons; the dependency audit finds no legacy physics crate; the old-name scan finds zero hits outside the
  listed compatibility readers; the start-up ladder and GPU-loss tests pass on Linux and Mac. The nightly of
  2027-01-10 gets a snapshot tag so apps can pin one snapshot with the frozen formats and the readiness work.

### Order group 5 (was v0.9.6): GPU physics tier 1, crowds, cloth, vehicles, grass, ray-traced shadows

- **Contents:**
  - *Physics:* GPU physics tier 1 (GPU-T1-BUILT, 6 built branches; GPU-T1-REST, behind the off-by-default
    `experimental_gpu_physics` switch), own-store fallbacks (PHYS-FALLBACK), physics survey jobs 10428 to 10431 and
    10433 to 10435.
  - *Crowds and cloth:* crowd runtime (CROWD-RT; ADR-15606, ADR-15611), learned cloth (CLOTH-RT, ADR-15602),
    garment presets (CLOTH-PRESETS).
  - *Vehicles:* wave 1 (VEH-W1, ADR-16491), vehicle crush (VCRUSH).
  - *Grass:* jobs 10406 to 10408 and 10410; clump-shared blade height and facing (G11, reserved slot, go).
  - *Rendering:* RT hit fetch (RT-HIT, job 10481) and soft sun shadows (RT-SUN, ADR-16043), the GI denoise step
    (R-RT1), 8K hero maps (R-T18a), lens flare (LENSFLARE), runtime BCn encode (W4-BCN, done: a merge row).
  - *Other:* the streaming check (S-1), skeleton presets (R-T19), scatter rules (SCATTER-RULES), strand dynamics
    (HAIR-DYN), feather cards (FEATHER), geo import (GEOIMPORT), voxel navigation for flying agents (W6-NAV), live
    dials over the network (10219), rig constraints (RA-4), talus relaxation and per-texel wetness (R-S1, R-S2),
    VRM import (VRM, reserved slot, go).
- **Depends on:** group 4 (PHYS-TYPED for GPU tier 1, vehicles, joints, shapes and bonds; the frozen crowd, garment,
  scatter and rig formats), group 3 (the grass preview calls, HAIR-RENDER), group 2 (FILM-DRONE for W6-NAV), group 1
  (RA-5 for VRM).
- **Gate extras:** GPU physics tier 1 matches the CPU path within the stated tolerance on the reference box, with the
  switch off by default; the crowd and cloth platform proofs pass on Linux and Mac; the wave 1 vehicle proving runs
  pass; an add-on A garment, a groom and a crowd set load from the frozen formats.

### Order group 6 (was v0.9.7): web demos, agent protocol, POM flat and curved, grow-region select

- **Contents:**
  - *Web:* web virtual geometry (WEBVG, ADR-15788, 4 lanes), the matched web clip (WEB-CLIP).
  - *Agent protocol and editor:* ST-12 to ST-19 (agent tool listing, error codes, liveness, transport hardening,
    resource reads, theme contrast, accessibility follow-up, window occlusion).
  - *Physics:* survey jobs 10432 and 10438, cloth tearing (CLOTH-TEAR), vehicle wave 2 (VEH-W2), predicted pushed
    props (PA-PHYS-R11), characters inside moving ships (PA-PHYS-R12).
  - *Rendering and content:* silhouette parallax with pixel depth offset, flat and curved (POM, ADR-16485; curved
    silhouettes read an optional per-vertex `CURVATURE` attribute), grow-region select (GROWSEL, ADR-16712), the
    UV-atlas backend port (UVATLAS), grass on any surface (G8), GI history (R-RT2), body-into-granular contact
    (R-S5), later scatter parts (SCATTER-PA), grasp runtime (GRASP-RT), tutorial runner parts a and b (R-T21ab),
    capsule shadows (W5-CAPS), terrain tiled builds (TERR-R4), the island mask (ISLANDMASK) and the last botanic look
    item (BOTANIC6).
  - *Reserved slots, go:* vertex animation texture playback (RA-7), Alembic import (RA-8, with R-c merged in),
    add-on signing (R9-SIGN).
- **Depends on:** group 5 (10429, CLOTH-RT, VEH-W1, RT-HIT, R-S1, SCATTER-RULES, 10406, 10407), group 4 (G-14,
  GRASP-FMT; batch 5 for any format row that lands after 01-10), group 3 (SYW for R-T21ab), group 2 (0565 and 0562 for
  R9-SIGN). ISLANDMASK follows the terrain deform follow-up; BOTANIC6 waits for the horizon bake and the impostor
  switch.
- **Gate extras:** the beach, forest and drone web demos load inside the web budget in two browsers; the web virtual
  geometry quality gate passes; the demo checklist below is green on the 2027-01-21 weekly.

### Order group 7 (was v0.9.8): editor tools, late physics, pulled-in items

- **Contents:**
  - *ST set:* ST-20 and ST-24 to ST-37 (editor, file, media and CI lanes).
  - *Physics:* rods (10437), soft-soil terramechanics (PA-PHYS-R10), articulated chains (PA-PHYS-R13), chassis flex (PA-PHYS-R17).
  - *Pulled in from after the alpha:* video motion capture (R-a), starter templates (R-T20), tutorial runner parts c
    and d (R-T21cd), the aero set (R-T22 to R-T25), the radiance cache (R-RT3), shallow water and sediment (R-S3,
    R-S4), procedural layers (PROCLAYERS, an MPL-2.0 file-level port that keeps the original file headers).
  - *Reserved slots, go:* format batch 5 (FMT-B5), OSM-derived sample data for GEOIMPORT (OSM-DATA, after the owner's
    read of the data licence).
- **Depends on:** group 6 (R-T21ab, R-RT2, ST-19), group 5 (VEH-W1, 10428, R-S1, GEOIMPORT), group 4 (PHYS-TYPED,
  ST-01, ST-11), group 1 (TERR-R1236 for PROCLAYERS).
- **Gate extras:** the feature-freeze check on Thu 2027-01-28: every placed item is merged or listed in the weekly
  notes with a date inside the alpha candidate week; format batch 5 is frozen; no more than 100 burn-down gate rows
  are left, every open burn-down lane is running, and every decision document is answered.

### Order group 8: known-issue tail, truth pass, alpha candidate

- **Contents:** no new features. The truth pass on docs and claims; the burn-down tail; the owner and device proof
  runs, including the Windows hand-run checklist on loaned hardware; release notes; the demo re-render.
- **Depends on:** the feature-freeze check.
- **Gate:** zero known issues. The full gate on every platform. No carry-over. The demo re-renders on the candidate
  (Thu 2027-02-04). Then the tag `v1.0.0-alpha.1`, planned Sun 2027-02-07.

## Reserved slots (decided 2026-12-21, ADR-16714)

Eighteen items waited for an owner go. The owner took the recommended answer on each.

| Item | Decision | Slot |
|---|---|---|
| CLOUDPHASE: the 7 cloud and 8 IBL goldens | Needs the maintainers' look sign-off by Mon 2026-12-28, or a named fix | Group 2 |
| VRM import (the import half of RA-5) | Go | Group 5 |
| G11: clump-shared blade height and facing | Go | Group 5 |
| RA-7: vertex animation texture playback | Go | Group 6 |
| RA-8: Alembic crate and import (R-c merged in) | Go | Group 6 |
| R9-SIGN: add-on signing | Go | Group 6 |
| FMT-B5: format batch 5 | Go (additive only; rows Fri 01-22, freeze Sun 01-24) | Group 7 |
| OSM-DATA: OSM-derived sample data | Go after the owner's legal read of the data licence | Group 7 |
| PA-RAGDOLL3: learned ragdoll controller and export (ADR-10991) | Not before the alpha; the patent check runs now | After the alpha |
| PA-PHYS-R15: GPU VBD cloth and soft-body tier | Not before the alpha; the patent check runs now | After the alpha |
| R-b: active ragdoll | Not before the alpha; the patent checks run now | After the alpha |
| S-2: engine-native streaming | Not before the alpha | After the alpha |
| R-T18b: material virtual texturing | Not before the alpha | After the alpha |
| R-d: MaterialX graph | Not before the alpha; ported when built | After the alpha |
| RAD-HINTS: radiance-hints sun GI tier | Not before the alpha | After the alpha |
| COOP-EDIT: live multi-user editing | Not before the alpha | After the alpha |
| W-LOG: the W-series log-only rows | Not before the alpha | After the alpha |
| TAKES-LOG: the takes log-only rows | Not before the alpha | After the alpha |

## Demo milestone, Sun 2027-01-24

The engine and both add-on apps work for the demo film and the demo game (a drone racer) by Sun 2027-01-24. The demo
game is built on Regia standalone from the 2026-12-31 snapshot and does not wait for a partner-game port. The demo
pins the 2027-01-21 weekly; a demo-path row that slips past it is fixed on the rolling branch and the demo pins a
nightly no later than Sat 2027-01-23. All five must hold on the pinned snapshot:

1. The demo game builds from a clean checkout and runs a full race on the Linux reference box and on a Mac.
2. A shot captured live in the engine is taken in by add-on B with its take record and re-rendered offline from its
   input recording with the same frames.
3. The add-on A kit imports with zero kit-check errors, and its sound hooks fire in the demo scene.
4. The beach, forest and drone web demos load in a browser inside the web budget.
5. No open known issue touches the demo path.

After the check, film capture and edit run to the alpha candidate; the final film is re-rendered once on the
candidate, and the demo game is re-pinned to the alpha tag only if its full race passes there.

## After the alpha

| When | Contents |
|---|---|
| First weekly after the alpha (Thu 2027-02-11) | Fixes from alpha feedback; any reserved row that got a late go |
| First post-alpha group | The "not before the alpha" rows above; map-driven world generation and dirty regeneration (MAPGEN A1 and A2, ADR-16711); the tile-solver take, once logged |
| Roadmap (owner-set homes, not held work) | WASM mods (v1.1); GPU physics tier 2 (v1.1); destruction level 3 (v1.2); consoles (v1.5 or later); the paid store, free asset library phase 2 (v1.0.x); hosted multiplayer, an add-on for an external modelling tool, a full layered texture painter, physics phase 4 (after v1.0); parked device targets (parked); presenter tutorials (with the video series at v1.0) |

Pulling a roadmap row before the alpha moves the alpha.

## Released versions and the version ladder (history)

The plan was organized by **version**, not by tiers, from 2026-10-21 (ADR-1327) until the rolling release of
2026-12-21 (ADR-16714). Older ADRs and progress entries still say "Tier 1 / 1.5 / 2 / 3"; they are history and are not
edited. Mapping:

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
| v0.9.0 (tagged 2026-12-13, ahead of the planned tag Sun 2027-01-17; format batch 4 freezes Sun 2027-01-10; ADR-10625) | **Hardening, truth pass, and freeze** (`docs/releases/v0.9.0.md`). Format batch 3 is the last batch that may change an existing frozen format (rows due Wed 2026-12-16, v0.8 freeze Sat 2026-12-19; no shape change to formats frozen in batches 1–3 after Sat 2026-12-19). Format batch 4 freezes Sun 2027-01-10 (additive new format families only for kept features whose specs finish after Wed 2026-12-16; no format additions or changes after Sun 2027-01-10 before v1.0-alpha except the one batch-5 exception of ADR-16714, ADR-10625). The truth pass on "complete", known-issues burn-down, API freeze, clean-machine developer path, soaks, platform passes, accessibility, docs and security closure continue on the rolling branch toward the alpha (order groups 4 and 8). |
| v0.9.1 (tagged 2026-12-16; owner order 2026-12-13; ADR-15614) | **Editor/renderer follow-ups and 3D Regia Physics completion.** Every post-v0.9.0 3D physics work item moves into v0.9.1: resting/contact solver and speed closure, partner-game physics parity modules, the G1–G12 vehicle physics set (hover hull seam, SAT, hover integrator/contacts, trimesh, tow/carry, projectile hulls, walkers, seats, wrecks, debris, disc parity), and the default physics backend switch (integrated on the `v091-phys-integ` track, ADR-15614), alongside the v0.9.1 editor UI wave, renderer/terrain/agent/web-bridge lanes, and v0.9.0 forward-merge. |
| Order groups 1–8 (rolling, from 2026-12-21; ADR-16714) | **No version numbers.** The planned v0.9.2 to v0.9.8 became order groups 1 to 8 of a rolling release: dated weeklies (`YYYY.MM.DD`, first `2026.12.31`), each the latest nightly that passed the full gate. Contents, dependencies and gate extras: [Order groups](#order-groups). |
| v1.0 alpha (tag `v1.0.0-alpha.1`; planned Sun 2027-02-07, fallback Sun 2027-02-14, aimed at Fri 2027-01-15; ADR-16714. The earlier date, Sun 2027-01-24 (ADR-10517, ADR-8588), stays the demo milestone) | **No new features.** The alpha candidate (order group 8) carries the truth pass on "complete" (ADR-1525, without the sample game since ADR-8588), the batch-4 frozen format table and API snapshots, the clean-machine developer path (`master-plan.md` § 3.7a: from install to a packaged build on a machine that never built the engine), soaks, platform passes (Linux, Windows, Android, Steam Deck, and macOS per ADR-8821; iOS game platform per ADR-10926), and outside alpha testers (the forest-demo team first). The v1.0 alpha is the complete engine in outside hands, not the sellable v1.0: a partner game live on Steam, the second game or outside-built demo row, the trademark and a support path stay v1.0 checklist rows. Acceptance: `05-milestones.md` "v1.0 alpha". |
| v1.0 | A viable product that can be sold. See the proposed checklist below. |
| v1.2 | After the sellable v1.0. Candidate, same caveat: destruction and fracture level 3 (runtime fracture, carving and deformation, with collider, navmesh and network sync). |
| macOS / iOS | **macOS** is a shipping platform on Apple Silicon (`aarch64-apple-darwin`, macOS 13+, runtime, editor, and CLI; no Intel or universal binary; ad-hoc signed and unnotarized until the Apple Developer account exists; ADR-8821). **iOS** is a supported game platform for iPhone and iPad (`aarch64-apple-ios` and `aarch64-apple-ios-sim`, minimum iOS 16, signed with the user's own Apple team; App Store and TestFlight stay owner-gated; ADR-10926). |
| Parked | (not part of "complete") Consoles, a general web game, Google Play services, digital humans, visual-graph codegen (except logic-graph eject to Rust, placed in v0.9.4 by ADR-15278, proposed), the WASM mod SDK, destruction level 3 (v1.2), VR hardware tests, and App Store/TestFlight submission (owner-gated): parked, owner to place. iOS is a supported game platform for iPhone and iPad (ADR-10926). Embedded Lua left this list on 2026-10-22 (v0.3.x candidate). |

## Open-source gap items (owner order 2026-12-13, ADR-15456; amended by ADR-16714)

The 2026-12-13 scope freeze of v0.9.0 to v0.9.5 (ADR-15456) is amended by the rolling release (ADR-16714): its scope
list holds as the contents of the order groups, and its version names, integration cuts and move-to-v0.9.6 rule are
replaced by the slip rule above. A new feature request enters an order group only by an explicit owner order recorded
in an ADR. Fixes, gate failures, known-issue burn-down and alpha-readiness work are not new scope.

Open-source gap items (survey 2026-12-13, owner order the same day):

| Item | Scope | Order group | Lane | READY line |
|---|---|---|---|---|
| G-1 | openusd 0.8 → 0.9.0: USDC write, skeleton import, time samples, MaterialX reader | 2 | `v093-usd-090` | `USD090 READY <head40>` |
| G-2 | Luau dialect in `regia_script_lua` (supersedes ADR-1751's deferral) | 3 | `v094-luau` | `LUAU READY <head40>` |
| G-3 | Gaussian-splat render path (render side of Brush, Apache-2.0) | 2 | `v093-splat-render` | `SPLAT READY <head40>` |
| G-4 | Matcap view mode in the editor viewport | 2 | `v093-matcap-view` | `MATCAP READY <head40>` |
| G-5 | Geometry node graph on `graph_kit` + `regia_gen` | 2 | `v093-geometry-nodes` | `GEONODES READY <head40>` |
| G-6 | Catmull-Clark subdivision with creases and limit surface | 2 | `v093-subdiv-creases` | `SUBDIV READY <head40>` |
| G-7 | Sculpt core (brushes, dyntopo, multires, voxel remesh) in Regia | 2 | `v093-sculpt-core` | `SCULPT READY <head40>` |
| G-8 | Curve editor (tangent modes, channels, Euler filter) | 2 | `v093-curve-editor` | `CURVED READY <head40>` |
| G-9 | Convex decomposition port (CoACD's own MIT code) | 3 (redo; the first port lane ended not done) | `v093-coacd-port` | `COACD READY <head40>` |
| G-10 | Geometry processing (remesh, fairing, hole fill, curvature, geodesics) | 2 | `v093-geom-processing` | `GEOMPROC READY <head40>` |
| G-11 | Skinning decomposition (Dem Bones header library port) | 2 | `v093-dem-bones` | `DEMBONES READY <head40>` |
| G-12a | Export round-trip CI check (ideas only) | 4 | `v095-export-roundtrip-ci` | `RTCI READY <head40>` |
| G-12b | WFC tile synthesis in `regia_procgen` (ideas only) | 3 | `v094-wfc-tiles` | `WFC READY <head40>` |
| G-13 | Mesh-map baker gaps (height, name match, skew, GPU maps, 4K/8K, batch) | 2 | `v093-baker-gaps` (staged until `v093-mesh-map-baker-fin` exits) | `BAKEGAPS READY <head40>` |
| G-14 | Compact agent surface: 4-tool facade, GBNF export, 4-view, batch rollback, clearance/section (ideas only) | 4 | `v095-agent-compact-surface` | `AGENTSURF READY <head40>` |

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
> game platform (ADR-10926). The live plan is the order list at the top of this page (ADR-16714).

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
| Order group 4 (alpha readiness) | Foundations the library builds on, already planned there: the release trust chain (signed `SHA256SUMS`, pinned key, verify before swap), `regia plugin install/uninstall/update` with the hash and publisher record, the add-on manager. |
| Order group 4 (phase 1, before v1.0-alpha) | **Phase 1, the free library**: the signed index snapshot from a public git repository (no server, no running cost), the permissive-license allow-list checked by CI, PR curation and yanking, `regia library` CLI, `library.*` agent methods, the editor Library panel (desktop only), lockfile, offline use, clean uninstall, no code run at install, seed entries (starter pack, templates, sample projects, sample plugins). Lanes `v095-library-*`, 10.5 lane-days (spec 145 § 12.1). Its four new formats join format batch 4 (Sun 2027-01-10) or ship marked unstable. |
| v1.0.x (after the company is registered, early January) | **Phase 2, the paid marketplace**: entry format 2 with `[commerce]` (free entries stay format 1, older engines read `snapshot/v1`), license keys and DRM-free downloads, checkout through a merchant of record or a payment processor, payouts, refunds, takedown with a DMCA agent, revenue split (proposed 88/12, project decision). Every server and spending item needs owner approval, item by item (spec 145 § 8.8). Lanes `v10x-market-*`, 9 lane-days without a backend, 13 with one. |

## v0.9.6 (lead to confirm)

Live dials (`regia_tune`, ADR-16389, spec 146): a shipped baseline and a tick-queued overlay, `.tune.ron` v1, and the `tune.*` agent methods. A set seeded from code matches those values with no file loaded. `save_as_shipped` can be turned off (`tune_shipped_pinned`). `is_tuned` and `tune_fingerprint` mark a session that left the shipped numbers. No panel in this row.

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
| L-08 | Hair (strand and groom format, glTF guide-curve import, strand rendering and guide dynamics; spring-bone chains also ship) | `v098-hair-groom-format-import` | un-parked for pre-alpha (ADR-15803; `docs/formats/groom.md`, spec 55 § 13) |
| L-08 | Tearing (stress-guided, re-meshed, on the CPU XPBD solver; the learned GPU solver does not tear) | `cloth-tear` | un-parked by ADR-17299; spec 55 §§ 2.5 and 13 |

### Parked rows (the plan's § 2.2 spec-excluded table)

The parked item is the addition named in the second column. What a spec already built ships today and stays.

| Row | Parked item (what ships today stays) | The spec an un-park would cut (not written) |
|---|---|---|
| N-28 | Predicted rigid bodies (characters are predicted, and pushed props that opt in, ADR-16963; other rigid bodies are proxies) | spec 73 § 15 |
| N-28 | Entropy coding of demo chunks (lz4-compressed chunks ship in `.netdemo` v2) | spec 103 § 15 |
| N-28 | Relay cluster (the single relay, `regia_net::relay`, is built) | spec 103 § 15 |
| N-28 | Peer-to-peer mesh | spec 103 § 15; spec 120 § 1.2 |
| L-08 | Full-body IK retarget | spec 85 § 9 |
| L-08 | Finger curl | spec 85 § 9 |
| L-08 | Vertex-animation textures (per-vertex position frames; GPU pose evaluation from bone-matrix clip textures is spec 146 § 7, ADR-15606) | spec 85 § 9 |
| L-08 | Motion-matching graph node | spec 52 § 11 |
| L-08 | GPU cloth (CPU cloth ships; learned GPU cloth for character clothing is spec 55 § 11, ADR-15602) | spec 55 § 13 |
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
| S-24 | Marketplace (the registry or marketplace; signing is kept, S-24 above). Unparked 2026-12-12 by ADR-15279: free library in order group 4 (was v0.9.5), paid marketplace in v1.0.x | spec 145 (was spec 57 § 11) |
| S-24 | Luau (a second scripting backend) | spec 84 § 10 |
