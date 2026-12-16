# 123 — Match saves: save a multiplayer match, load it later with other players, with AI, or alone

Status: design (ADR-10109, proposed). Written 2026-11-20 by the spec-match-saves work at the v0.7 roll-up `4cf3c2caa`.
No engine code changes with this spec; the v0.8 build changes of § 16 implement it, each with acceptance tests that fail on
its base. Plan row: `plan-v07-to-v10.md` § 2.3 item **M** (v0.8, format batch 3).

Owner request (2026-11-20, for a partner game): *"you can save multiplayer games and load them later, too. you don't need
the same players, either. and you can take multiplayer game saves into single player, so you can cut up a game into as
many sessions as you need."*

A partner game's answers (2026-11-20), which this design follows:

1. Real-time modes do need saving. Only Strategy runs lockstep today, and a partner game's netcode plan moves Strategy to the
   server-run world as well, with lockstep retired. Host migration already needs a snapshot of the server's world to
   hand to the next host, so **the save Regia builds is that server-world snapshot**, persisted with the seat table and
   the checks. A lockstep save only covers the period before the switch. Order: Strategy first (skirmish, best-of,
   campaign), where long games are split across sessions; Deathmatch later or never (short rounds).
2. **AI must be able to take any seat, commander seats included**; otherwise a multiplayer save cannot continue in single
   player. The host chooses per game; the default is that AI holds each empty seat and hands it to a human who joins
   mid-game, so a match can pick up players across sessions. On load the lobby must also let the host reassign
   game-defined roles (a partner game: who has the Reclaimers, and redoing the wingman tree): **the engine provides the seat-claim
   lobby plus a game hook for role reassignment; the roles themselves are a partner game's**.

Provenance marks, as in spec 120: **[REG]** exists in Regia today and is reused; **[NEW]** a Regia design decision whose
reasoning is here and in ADR-10109; **[PUB]** derived from a cited public source (§ 17). Nothing here comes from another
engine's code, and nothing is copied from a partner game (its answers above are requirements, not code).

## 1. Goal and scope

A **match** can be cut into any number of **sessions**. Each session starts from a **match save** (or from the match's
start), runs with whoever is there, and may end in a new save. Between sessions the players may change, the host may
change, and the match may move between multiplayer and single player. The engine guarantees that a loaded match is the
match that was saved: same world, same rules state, same seats, verified by hash, and (for a deterministic simulation)
that it continues bit-identically to a run that never stopped, given the same inputs per seat and tick.

In scope (engine):

- the `.matchsave` container format, version 1, in v0.8's format batch (the last batch that may add formats) (§ 4);
- the **server-world save**: the full state the host-migration journal already produces (spec 120 § 10.5, N302/N303),
  persisted with the seat table and checks; a loaded replication match gives every client a fresh full state (§ 5);
- **lockstep start-from-save**: every seat loads the same state, votes its hash, and the match continues from the saved
  tick (§ 6). For a partner game this covers the period before Strategy moves to the server-run world;
- the **load-saved-game lobby**: seat claims, returning players rebound to their seats, AI on any seat including
  commander seats (host's choice per game), AI holding an empty seat and handing it to a human who joins mid-game, the
  game hook that reassigns game-defined roles, scores kept with the seat (§ 7, § 8);
- **single player from a multiplayer save**, and a single-player save into multiplayer (§ 9);
- the **simulation-version policy**: migrate through the game's migrators or refuse with both versions named (§ 10);
- **session chaining for replays**: each session's log names the save it started from, so the sessions of one match
  replay end to end (§ 11);
- the agent-protocol surface, the CLI and the book pages (§ 13).

Out of scope (the game's): what the world bytes contain, the menus (save list, the save button, the lobby screens beyond
the engine's replaceable default), the roles and their rules, the AI itself (the engine hands a seat to the game's AI;
it does not ship a strategy AI), and whether a mode offers saving at all. Never in a save: transport state (peer ids,
tickets, keys, addresses), credentials, or anything that would let a save file join or impersonate a live session.

## 2. Terms

| Term | Meaning |
|---|---|
| **match** | One game from its start to its end, across any number of sessions. Identified by a random 16-byte `MatchId` made at its start and kept by every save of it |
| **session** | One continuous run of a match on one host. `session_index` counts from 0; a load starts the next index |
| **seat** | A place in the match that persists across sessions: a team slot, a commander, a faction. `MatchSeat(u16)`. The seat owns its units, its scores and its game roles; the people controlling it come and go |
| **occupant** | Who controls a seat in a session: a human (`Human { identity }`), the game's AI (`Ai { profile }`), or nobody (`Vacant`) |
| **identity** | A player's cross-session handle: the kind of account (Steam, the local profile, a platform id) and a keyed hash of its id (§ 7.5). Never a `PeerId`, which lives one connection |
| **stint** | One occupant's time on a seat: session, first tick, last tick, occupant. A seat's stints are its history |
| **save** | A `.matchsave` file: the world at one tick, the rules state, the seat table, checks and metadata. Identified by the BLAKE3 of its bytes (`SaveId`) |
| **chain** | The saves and session logs of one match, linked by `parent` (the save a session loaded) (§ 11) |

Two seat id types exist today: lockstep's `SeatId(u16)` (`regia_net::lockstep`, a slot independent of the connection)
and the rules crate's `SeatId { team: u8, slot: u8 }` (`regia_rules::match_flow`). A `MatchSeat` is the lockstep
`SeatId` value; a rules game maps it as `team << 8 | slot`, the mapping the rules crate already uses for votes
(`voter_id`). The seat table stores both forms (§ 4.4), so neither crate changes its type.

## 3. Where it lives

| Part | Crate and module | Layer |
|---|---|---|
| Container, header, seat table, reader, writer, version policy, chain records | `regia_net::match_save` | ECS-free core (`--no-default-features`), so a headless server and a partner game's sim host link it |
| Server-world save and load on a `NetServer` | `regia_net::match_save::server` (over `migration::JournalHost`/`ShadowWorld`, `handoff`, `NetServer::start_at_tick`) | core |
| Lockstep start-from-save | `regia_net::lockstep` (`LockstepHost::start_from_save`, `LockstepSeat` loading) | core |
| Seat claims, empty-seat policy, mid-game handover | `regia_net::match_save::seats` (sans-IO state machine) plus lobby keys in `regia_net::lobby` | core |
| Rules state as a save section | `regia_rules::save_state` (serializes `MatchSession`, which is already serde) | rules crate (no new dependency on `regia_net`) |
| ECS adapter: the save directory, Steam Cloud storage, the default lobby screen, autosave, agent methods | `regia_net` `ecs` feature (`MatchSavePlugin`), `regia_framework::save_flow` storage, `regia_agent` | ECS |
| CLI | `regia match info`, `verify`, `upgrade`, `chain` (`regia_cli`) | tools |

`regia_detsim` changes only additively: the `.detlog` v2 header fields of § 11.2. A partner game signs off on every API change
there (spec 25 § 7.12), so the format change lists it for the lead to forward. Otherwise the match-save code calls
`DetState::save`/`load` and the input log through their public functions.

## 4. The `.matchsave` format (`match-save`, version 1) [NEW]

### 4.1 Rules

- One binary file per save, `<save>.matchsave`, stored as `<user dir>/saves/match/<game>/<label-or-time>.matchsave`,
  written atomically (temporary file plus rename, `write_atomic`) [REG]. The framework's `SaveStore` lists and syncs it
  like a game save (Steam Cloud).
- Registry name `match-save`, version 1, a row in v0.8's format batch (§ 4a of spec 12, `docs/formats/proposed-formats.ron`
  until the build change registers the live format). A JSON description and an example go to `docs/formats/match-save.md`.
- It is **user data**, not project content: `regia upgrade-project` does not rewrite saves. A save of an older container
  version is migrated when it is read; `regia match upgrade <file>` rewrites one on request. An old-bytes corpus fixture
  (`format-corpus/match-save/v1.matchsave`, hand-written, ADR-2743) and a fuzz target (`match_save`) ship with v1.
- A save of a newer container version is refused with `match_save_newer_format` naming both versions.
- Little-endian, canonical: the same match state written twice gives the same bytes, apart from the metadata fields
  marked *not hashed* below. Its sections carry their own BLAKE3; the file ends with the BLAKE3 of everything before it.

### 4.2 Layout

```
magic       b"RMSV"
version     u16          container version (1)
flags       u16          bit 0: autosave; bit 1: written by a host-migration successor; bit 2: written by a local
                         session (§ 9); others 0
header_len  u32
header      postcard(MatchSaveHeader)
sections    u16 count, then per section: kind u16, name (u8 length + UTF-8, at most 64 bytes), section version u32,
            length u64, BLAKE3 [u8; 32], body
trailer     BLAKE3 [u8; 32] of every byte before it
```

Caps (refused with `match_save_too_large` naming the field): file 512 MiB, `world` section 256 MiB, 64 sections,
256 seats, 1,024 stints per seat, 16 MiB per section other than `world` (the thumbnail 256 KiB), 64-byte names and
labels.

### 4.3 Header

```rust
/// What a match save says about itself (spec 123 § 4.3).
pub struct MatchSaveHeader {
    /// The game's id (the project id; the content handshake's game id).
    pub game_id: String,
    /// The game's version string as shown to players.
    pub game_version: String,
    /// The simulation's identity: for a `DetState` world, its `STATE_TAG`; otherwise a tag the game picks.
    pub sim_tag: [u8; 8],
    /// The simulation version the world bytes were written with (`DetState::STATE_VERSION` or the game's own number).
    pub sim_version: u32,
    /// The content the match runs on: the content handshake's hash (net manifest), the level key and the rule set.
    pub content: ContentCheck,
    /// The engine version that wrote the file.
    pub engine_version: String,
    /// How the match was run when it was saved.
    pub kind: SaveKind,
    /// The match and where this save sits in its chain (§ 11).
    pub chain: ChainLink,
    /// The tick the world is at: the save holds the state after stepping `tick`.
    pub tick: u64,
    /// Ticks per second.
    pub tick_hz: u16,
    /// The check the loader verifies after loading the world (§ 4.5).
    pub state_check: StateCheck,
    /// The pause in force when the save was taken (multiplayer pause, plan item N), if any.
    pub paused: Option<PauseRecord>,
    /// The empty-seat and claim policies the host chose; the next lobby starts from them (§ 7).
    pub seat_policy: SeatPolicy,
    /// Not hashed into anything but the file: UTC seconds when written, the player-facing label, the play time.
    pub meta: SaveMeta,
}

pub enum SaveKind {
    /// A server-run world (listen or dedicated; spec 120 § 8): the world section is the server's full state.
    ServerWorld,
    /// Lockstep (spec 120 § 7): the world section is the state every seat steps; `delay` was the input delay in force.
    Lockstep { delay: u16 },
}
// A local session (§ 9) runs one of the two and writes that kind, with flag bit 2 set.

pub struct ContentCheck {
    pub content_hash: [u8; 32],
    pub level: String,
    pub ruleset: String,
    pub ruleset_hash: [u8; 32],
}

pub enum StateCheck {
    /// The host-migration journal's `WorldDigest` (spec 120 § 10.5, N302).
    Digest([u8; 32]),
    /// The lockstep world hash (`DesyncHash::world_hash`, spec 120 § 7.6).
    WorldHash(u64),
}
```

`PauseRecord` is the multiplayer pause (spec 124 § 11.2 and § 22, ADR-10154), frozen into v1 with format batch 3:

```rust
pub enum SavedPauseKind {
    Direct = 0,
    Granted = 1,
    Voted = 2,
    Admin = 3,
    Loaded = 4,
    Engine = 5,
}

pub struct PauseRecord {
    pub kind: SavedPauseKind,
    pub by_seat: Option<MatchSeat>,
    pub by_name: String, // at most 24 bytes
    pub at_world_tick: u64,
    pub paused_ticks: u64,
}
```

`SaveMeta { written_unix_s: u64, label: String, play_ticks: u64 }`. `ChainLink` is in § 11.

### 4.4 Sections

| Kind | Name | Required | Body |
|---|---|---|---|
| 1 | `world` | yes | The game's full-state bytes at `tick`. For a server world, the bytes `ShadowWorld::load_full` reads and `JournalHost::record_full` takes; for lockstep, the state `LockstepHost::catch_up` sends (a `DetState` world writes its `RGDS` snapshot frame here; a world run by `SimHarness` may write `SimHarness::save`'s frame, which adds the seed and tick budget) |
| 2 | `seats` | yes | The seat table, postcard of `Vec<SeatRecord>` sorted by seat |
| 3 | `rules` | when the game uses `regia_rules` | `regia_rules::save_state`: postcard of the `MatchSession` serde value tree (field names kept; stock postcard refuses `deserialize_any`, so an internally tagged enum would not round-trip). The rules-state version is the section version |
| 4 | `game:<name>` | no | A game section: opaque bytes with the game's own version (a partner game: its roles, the wingman tree, campaign progress). At most 62 |
| 5 | `thumbnail` | no | A PNG the game rendered |
| 6 | `pending` | no | Inputs and commands already accepted for ticks after `tick` (lockstep: the frames the host built past the save tick; server world: queued commands). Kept for diagnostics and desync replays; a v1 loader never replays them into a new session (§ 6.2) |
| 7 | `pause` | no | Opaque pause body, section version 1. Read back verbatim and rewritten byte-identically. The body (`regia_rules::pause::PauseSave`) is filled by work item v08-mpause-sessions-soak; this change only reserves the section |

```rust
pub struct SeatRecord {
    /// The seat (lockstep `SeatId` value; rules games use `team << 8 | slot`).
    pub seat: MatchSeat,
    /// The rules crate's seat, when the game uses it.
    pub rules_seat: Option<(u8, u8)>,
    /// The team.
    pub team: u8,
    /// Game-defined role keys of this seat (a partner game: "commander"; opaque to the engine, at most 8 of 64 bytes).
    pub roles: Vec<String>,
    /// Who held the seat when the save was taken.
    pub occupant: Occupant,
    /// Every stint, oldest first (§ 7.6).
    pub stints: Vec<Stint>,
    /// The game says nobody may take this seat any more (an eliminated faction). The engine never offers it.
    pub closed: bool,
}

pub enum Occupant {
    Human { identity: Identity, name: String },
    Ai { profile: String },
    Vacant,
}
```

### 4.5 Integrity and checks

Reading verifies, in order: magic, container version (migrate or refuse), the trailer hash (`match_save_corrupt`),
each section's hash (`match_save_corrupt` with the section name), the caps, the header fields' ranges, the required
sections. Loading the world then runs the game's load and compares `state_check` with the loaded world's digest or
world hash (`match_save_state_mismatch` with both values): a save that does not reproduce its own state is never
started. Saves are not signed: a host could edit one, as it can edit its live world. Competitive integrity across
sessions is a game policy (§ 14 Q4).

## 5. Server-world save (first) [NEW over REG]

The server-run world is the main path (a partner game's Strategy after its netcode move; every replication game).

### 5.1 Taking a save

The host already makes a full state every 5 s for its warm successors (`JournalHost::full_wanted` / `record_full`,
N302). A save uses the same serialization:

1. A save is requested (host menu, autosave timer, agent `match.save`, or the game's own trigger). It is taken at the
   next tick boundary: after tick `T` is stepped and before `T + 1` is.
2. The host asks the game for its full state at `T` (the same function it gives `record_full`) and its digest, and,
   when the journal is running, also feeds that full state to the journal (`record_full`) so the successors gain a
   fresh base for free.
3. It adds the seat table (§ 7.6: current occupants become the open stint's end), the rules state, the game sections and
   the header, and writes the file atomically **off the simulation thread** (the bytes are already taken; writing
   never stalls a tick). `MatchSaveEvent::Saved { save_id, tick }` follows, or `SaveFailed { reason }`.
4. Optionally (`SaveDistribution`, § 14 Q2) the host sends the file to every human client on the bulk stream at the
   journal's budget share, so any of them can host the next session.

A save is refused while a host-migration hand-off is in progress (`match_save_migrating`), during a lockstep desync
verdict (`match_save_desync`), and before the match's first tick (`match_save_not_started`).

### 5.2 Loading

1. The host reads the save (§ 4.5), applies the version policy (§ 10), loads the world into its server
   (`ShadowWorld::load_full(T, world)` or the game's equivalent) and checks `state_check`.
2. It opens the load-saved-game lobby (§ 7). Clients join it with no file: they need nothing but the content the save
   names (the content handshake checks `content_hash` as for any match).
3. On start, the server moves to the saved timeline (`NetServer::start_at_tick(T + 1)`, N303), applies the start record
   (§ 7.4: occupants and the role patch) at tick `T + 1` before stepping it, and admits the claimed players. AI
   occupants are controllers the server runs for their seats (the game's AI through `MatchSaveHooks::ai_profile`). Every client
   is a fresh connection: its first gather is a join gather, so it gets **full state** [REG, spec 120 § 10.3]. Entity
   network ids are the server's own allocation in the new session; nothing on the wire refers to the old session.
4. A player who joins later is a normal mid-game join (§ 8).

For a deterministic server world (a partner game's sim), the loaded world steps bit-identically to one that never stopped,
given the same per-seat inputs from `T + 1` on; the acceptance test pins it (§ 15). For a non-deterministic world the
promise is the state at `T`, nothing more.

### 5.3 What the save needs from host migration

The journal (N302, ADR-8853) and the hand-off (N303, ADR-8901) are on lanes not yet merged to the v0.7 roll-up this spec
was written on. The server-world lane (§ 16, M2) depends on both. A promoted successor can save like any host (flag bit 1),
and an autosave taken just before a host loss lets a match survive a migration that failed (both successors gone).

## 6. Lockstep start-from-save (second) [NEW over REG]

Only for matches that run lockstep (a partner game's Strategy until its move; any lockstep game). Every seat steps the world, so
every seat must start from the same bytes.

### 6.1 Taking a save

The host saves at a tick `T` it has stepped (a listen host's own seat, or a dedicated `LockstepServer` whose observer
`loads_state`). The `world` section is the bytes it would give `LockstepHost::catch_up`; `state_check` is
`WorldHash(world_hash(T))`, which is also the hash every seat votes at checkpoint ticks (spec 120 § 7.6). If `T` is not a
checkpoint, the host hashes on its own and the save notes it was not corroborated; the load's vote (§ 6.2) corroborates.

### 6.2 Starting from a save

1. The host loads the save as in § 5.2 step 1 and runs the lobby (§ 7). Seat ids are the save's `MatchSeat` values.
2. On start, the host sends every seat a **start record** on the lockstep stream: the save's `SaveId`, `T`, the occupants,
   the role patch, the `world` bytes (in pieces, through the catch-up path that already carries a state at a tick,
   `LockstepHost::catch_up(seat, T, state)`, with zero frames after it).
3. Each seat loads the bytes, computes `world_hash(T)` of the loaded world (before any role patch) and sends it as a
   vote together with the BLAKE3 of the start record it received (occupants and role patch). The first frame, `T + 1`,
   is built only when the votes and the host's own values agree with each other and the world hash equals the save's
   `state_check` (spec 120 § 7.6 quorum: a seat in the minority is reloaded, a host in the minority ends the start with
   `match_save_state_mismatch`). Every seat applies the role patch at `T + 1`, before stepping it, as the server world
   does (§ 5.2).
4. Inputs: seats capture for ticks `T + 1 ..= T + delay` during the start countdown (the delay is the configured
   initial delay, not the saved one), so the first frames carry real inputs, never forced gap ticks. The `pending`
   section, when present, is dropped: the inputs of a past session are not replayed into a new one.
5. The frame log starts at `T + 1`; a late joiner catches up from the newest checkpoint as today (spec 120 § 7.4).

### 6.3 AI seats in lockstep

The engine supports two placements, chosen by the game (`AiPlacement`):

- `HostInputs` (default; works for any game): the host runs the game's AI for an AI seat and submits its inputs through
  an in-process seat link, the same kind the migration winner uses for its own seat (spec 120 § 10.5). The AI's inputs
  travel in the frames, so every seat steps the same world whether or not the AI itself is deterministic. The AI reads
  the host's confirmed state.
- `InSim`: the AI is part of the deterministic simulation (every seat runs it). The seat's controller is a flag in the
  world, switched by a seat-control command in a frame at an agreed tick. No inputs travel for the seat.

## 7. The load-saved-game lobby [NEW]

Built on the lobby (spec 89) and the session's join and content handshake; sans-IO in `regia_net::match_save::seats`,
with the default screen replaceable like every engine screen.

### 7.1 What the lobby shows

The lobby data carries the save so joiners can decide before they connect: lobby keys v3 adds `regia.save` (the first 8
bytes of the `SaveId`, hex), `regia.save_label`, `regia.save_tick` and `regia.seats` (seats free / total). The seat list
inside the lobby (session messages, reliable) shows per seat: the team, the game's role names, the saved occupant's name
(or "AI"), the stints summary, the current claim and whether the seat is closed.

### 7.2 Claims

A player claims a free seat; the host confirms or overrides. `ClaimPolicy` (the host picks per game; stored in the save
as the next session's default):

| Policy | Rule |
|---|---|
| `ReturningFirst` (default) | A player whose identity matches a seat's last human occupant has that seat reserved for them until the host starts (or a hold the host sets, default 120 s); others may claim it after. The match is played by whoever turns up: a returning player is offered their seat, not forced into it |
| `Open` | First claim wins; returning identities get no reservation |
| `HostAssigns` | Only the host assigns seats (tournament nights) |

One player holds at most one seat unless the game allows more (`max_seats_per_player`, default 1; a co-op game that
lets one player run two factions raises it). A closed seat is never offered.

### 7.3 Empty seats and AI

`EmptySeatPolicy` (host's choice per game; default first):

| Policy | Unclaimed at start | A human joins mid-game |
|---|---|---|
| `AiHoldsThenHandsOver` (default) | The game's AI takes the seat | The human may claim an AI-held seat; the AI hands it over at an agreed tick (§ 8) |
| `AiKeeps` | The game's AI takes the seat | The seat stays AI's; the human may claim only vacant seats |
| `Vacant` | Nobody controls it (lockstep: `Absent`/`Held` per the game's `MissingInputPolicy`; server world: the game's idle rule) | The human may claim it |

**AI may take any seat**, commander seats included: the engine makes no seat AI-ineligible, and the game's hook only
chooses the AI profile for a seat (`ai_profile(&SeatRecord) -> String`). A game that cannot run AI for some role must say
so in its own lobby rules; the engine's acceptance test seats AI on every seat of a save (§ 15).

The host can start when every open seat has an occupant or a policy that covers it. The host may also put AI on a seat a
returning player reserved, or take a seat from a player before start.

### 7.4 Role reassignment hook

The game implements `MatchSaveHooks` (one trait, all methods defaulted except where noted):

```rust
pub trait MatchSaveHooks {
    /// The roles the host may reassign on load, for the lobby to show (ids and display names; opaque to the engine).
    fn reassignable_roles(&self, seats: &[SeatRecord]) -> Vec<RoleSlot> { Vec::new() }
    /// Validates the host's role edits against the claimed seats and returns the patch every simulation applies at
    /// `T + 1` before stepping it. `Err` is shown to the host and blocks the start.
    fn reassign_roles(&mut self, seats: &[SeatRecord], edits: &[RoleEdit]) -> Result<RolePatch, String> {
        if edits.is_empty() { Ok(RolePatch::default()) } else { Err("roles cannot be reassigned".into()) }
    }
    /// The AI profile to run on `seat`.
    fn ai_profile(&self, seat: &SeatRecord) -> String;
    /// A seat's controller changes (load, handover, a leave); the game moves what it must (a partner game: wingmen).
    fn on_occupant_change(&mut self, seat: MatchSeat, from: &Occupant, to: &Occupant, tick: u64) {}
    /// Whether a save of one kind may load into a session of another (§ 9): only when the game's world bytes are the
    /// same in both modes. Default: false (the same kind always loads).
    fn accepts_kind(&self, saved: &SaveKind, running: &SaveKind) -> bool { false }
    /// Whether a save made on other content may load (§ 10 step 4). Default: false.
    fn accept_content_change(&self, saved: &ContentCheck) -> bool { false }
}
```

`RolePatch` is game-encoded bytes. It is part of the start record, so in lockstep every seat applies the same bytes on
the same tick and the patch is inside the start vote; in a server world only the server applies it and the clients see
the result in their full state. The roles themselves (a partner game's Reclaimers, the wingman tree) are entirely the game's.

### 7.5 Identity rebinding

An `Identity` is `{ kind: IdentityKind, id_hash: [u8; 16] }`, where `id_hash` is the keyed BLAKE3 (key: a 32-byte
random **chain salt** made at the match start and stored in the save's `ChainLink`) of the player's account id: on
Steam builds the Steam id the session's Steam authentication verified; elsewhere a random profile id the client keeps in
its user directory and declares at join. A declared id is not proof: a reservation made on it is a convenience the host
can override, never a lock. The session computes a joining
player's hash under the save's salt and matches it against the seats' last human occupants. The display name is copied
at save time for the lobby only; it never identifies anyone. A different salt per match means two saves of different
matches cannot be joined on the same player by the hash alone.

On start, the engine's session map `PeerId -> MatchSeat` replaces the saved occupants for this session; games read the
current occupant through the seat table, never through a saved `PeerId`.

### 7.6 Scores and stints

Scores stay with the seat: the rules state keys player rows by the rules `SeatId` already (`LedgerBook`, whose
`SeatGeneration` already counts occupants), and team scores by team. On load the rules state is restored as saved; a
seat that changes occupant keeps its row and its totals, and the end-of-match stats can split a seat's row by stint
(`Stint { session: u32, from_tick: u64, to_tick: u64, occupant: Occupant }`). The engine opens a stint on every occupant
change and closes it at the next change or the save.

## 8. Mid-game seat handover [NEW]

A human who joins a running match (from a loaded save or not) sees the claimable seats under the policy of § 7.3.

- **Server world.** The claim is sent to the server; the server picks the next tick `K`, the AI controller stops after
  stepping `K - 1`, the player's input becomes the seat's input from `K` on, the game's `on_occupant_change` runs at `K`,
  and the player's client gets a full state as for any join. The reverse (a human leaves or times out past the resume
  grace) hands the seat back to the AI under `AiHoldsThenHandsOver` and `AiKeeps`, or leaves it vacant under `Vacant`.
- **Lockstep, `HostInputs`.** The AI's in-process seat link leaves the seat on frame `K` and the human's seat joins it on
  `K + 1` (the existing rule: a leave and a join of one seat are never in the same frame, spec 120 § 7.2); tick `K + 1`
  is filled per `MissingInputPolicy` until the human's first input. The human catches up from the newest checkpoint
  (spec 120 § 7.4). The seat generation bumps, so the AI's resume token dies.
- **Lockstep, `InSim`.** A seat-control command in frame `K` switches the world's controller flag; the human joins on `K + 1`.

## 9. Single player from a multiplayer save, and back [NEW]

A **local session** is a host that admits nobody over the network: the same server-world or lockstep code with no socket
(`LocalMatch::from_save(save, my_seats)`). The player claims one seat (or more, if the game allows); every other open seat
follows the empty-seat policy, which defaults to AI for a local session whatever the save says (a `Vacant` seat would stall
a lockstep world). Concretely:

- a `ServerWorld` save runs as a listen server with no transport; the local player is the host's own player;
- a `Lockstep` save runs a lockstep host with every seat on an in-process link (the local player's seat at delay 0, AI
  seats per § 6.3); the frames are logged as in multiplayer, so the session chains and replays the same way;
- the local session writes saves of the kind it ran, with flag bit 2 set; they load into a multiplayer lobby like any
  other. Crossing kinds (a lockstep save into a server-world session, as a partner game's Strategy move needs for its older saves,
  or the reverse) loads only when the game says its world bytes are the same in both modes
  (`MatchSaveHooks::accepts_kind`; refused otherwise with `match_save_kind`).

## 10. Simulation-version policy [NEW over REG]

A `DetState` snapshot is today "not saved content: it lives as long as a match, recorded by the same build" (`regia_detsim`
`state.rs`). A match save turns it into saved content, so versions get a policy. On load, in this order:

1. **Container version**: older is migrated by the engine; newer is refused (`match_save_newer_format`).
2. **Game**: `game_id` differs: refused (`match_save_other_game`).
3. **Simulation**: `sim_tag` differs: refused (`match_save_other_sim`). `sim_version` equal: loaded. Older: the game's
   registered migrators run in order (`SimSaveMigrations::register(tag, from_version, fn(&mut MigrateCtx))`; one step
   per version, each rewriting the `world` section and any game section it names, and the rules section if its own
   version moved). Newer, or older with a missing step: refused with `match_save_sim_version`, whose message names the
   saved version, the running version, the game version that wrote the save and the first missing step.
4. **Content**: `content_hash`, level or rule set differ while the sim version matched: refused
   (`match_save_content_mismatch`, naming which) unless the game's hook `accept_content_change(&ContentCheck)` returns
   true (a balance patch the game knows is safe).
5. **State check** after loading (§ 4.5). After a migration the saved `state_check` cannot apply; the migrated world's
   own check replaces it and the header records `migrated_from: (sim_version, SaveId)` in `ChainLink`.

Every refusal shows the player one sentence with both versions, and the agent error carries both as fields. A
**sim-version bump** (a partner game's Stage B, spec 25 § 7.12) therefore costs the game one migrator step or a clear refusal of old
saves; the engine never loads an unmigrated world into a newer step function. Replays across a migration boundary need
the old build for the earlier sessions (§ 11.3).

## 11. Session chaining for replays [NEW over REG]

### 11.1 Chain records

```rust
pub struct ChainLink {
    /// The match (random at its start).
    pub match_id: [u8; 16],
    /// The salt for identities (§ 7.5).
    pub salt: [u8; 32],
    /// This save's session.
    pub session_index: u32,
    /// The save this session was loaded from; `None` for the session that started the match.
    pub parent: Option<SaveId>,
    /// The session log the writing session records (§ 11.2), when it records one.
    pub log: Option<LogRef>,
    /// Set when this session's world was migrated from an older sim version.
    pub migrated_from: Option<(u32, SaveId)>,
}

pub struct LogRef { pub log_id: [u8; 16], pub first_tick: u64 }
```

### 11.2 Session logs

Each session may record a log from the tick it started at:

- **Lockstep and deterministic server worlds**: the `.detlog` input log (`regia_detsim::replay::InputLog`) of the
  session: per tick, every seat's input (lockstep: the frame inputs; server world: the inputs the server stepped, which
  the journal already records per tick). `.detlog` version 2 adds to its header `start_save: Option<SaveId>`,
  `log_id: [u8; 16]` and the content hash, and gets its first `format-hashes` row (it has none today). Version 1 logs read
  unchanged with no start save.
- **Non-deterministic server worlds** (ECS replication games): the client-view `.netdemo` recording; version 2 adds the
  same three header fields. Optional for v0.8 (§ 16, M5 stretch).

### 11.3 Replaying a chain

`regia match chain <dir>` (and agent `match.chain`) builds the chain from the saves' `ChainLink` and the logs' headers:
a tree, because one session can save several times and a later session may load any of them. A replay of one path
loads the first save (or the match start), plays its session log to the tick of the next save on the path, checks the
replayed world against that save's `state_check` (a deterministic world must match bit for bit; a mismatch is
`match_chain_diverged` naming the session and tick), loads the next save, and so on. A segment written by another sim
version is refused with `replay_needs_sim_version` unless that build is the one running. The `regia` binary checks the
chain's structure only (hashes, links, tick ranges); stepping the world needs the game's code, which a game links from
its own tool binary through the same registry the desync replay uses (`DesyncReplayRegistry`, spec 120 § 7.6) [REG].

## 12. Interplay with other features

| Feature | Rule |
|---|---|
| Host migration (spec 120 § 10.5) | A successor's promoted world is a valid save source; saving is refused during the hand-off itself (`match_save_migrating`). A loaded match has a journal like any other |
| Multiplayer pause (plan item N) | A save taken while paused records `paused`; the loaded match starts paused with the same pauser, and the resume countdown runs as after any pause. The pause work item owns the rest |
| Desync (spec 120 § 7.6) | No save during a verdict. A desync bundle's snapshot and a match save's world are the same bytes for the same tick; `regia net desync-replay` accepts a `.matchsave` as its snapshot source |
| Autosave | `MatchSavePlugin` autosaves every `autosave_minutes` (default 5, 0 off) to a ring of 3 per match, and on host request before quitting. Android `Suspended` autosaves a local session as the framework does for game saves [REG] |
| Rules flow | A save is allowed in any phase; the rule set may forbid it per phase (`allow_save` in `.rules.ron`, a v0.8 batch field; default: allowed except during a round-end transition); a forbidden save is `match_save_forbidden` |
| Steam Cloud | Saves go through `SaveStore` like game saves; the cloud quota is the game's |

## 13. Agent protocol and CLI [NEW]

Methods (book page `book/agents/match-saves.md`, `book/COVERAGE.md` rows inside the method table):

| Method | Params | Result |
|---|---|---|
| `match.save` | `label?`, `path?` | `{ save_id, path, tick, bytes }` once written |
| `match.saves` | `game?` | the save list: path, label, tick, kind, session index, seats summary, written time |
| `match.save_info` | `path` | the header, sections (name, version, length) and the seat table, without loading the world |
| `match.load` | `path`, `mode: "host" \| "local"`, `seats?` (local: which seats the caller plays) | `{ lobby: true }` for host, `{ tick }` once a local session runs |
| `match.seats` | | the lobby's or the running match's seat table: occupant, claim, reservation, closed, stints |
| `match.claim` | `seat`, `peer?` (host only: assign another peer) | the updated seat |
| `match.assign_ai` | `seat` | the updated seat (host only) |
| `match.roles` | `edits?` | the reassignable roles; with `edits`, the hook's verdict |
| `match.start` | | `{ tick }` of the first stepped tick |
| `match.verify` | `path` | the § 4.5 and § 10 checks; with a game hook registered, also the world load and state check |
| `match.chain` | `dir` | the chain tree and per path the replay verdict (structure only without a game hook) |

Error codes (lowercase, documented on the page): `match_save_newer_format`, `match_save_corrupt`, `match_save_too_large`,
`match_save_other_game`, `match_save_other_sim`, `match_save_sim_version`, `match_save_content_mismatch`,
`match_save_state_mismatch`, `match_save_forbidden`, `match_save_migrating`, `match_save_desync`,
`match_save_not_started`, `match_save_io`, `match_save_kind`, `match_seat_unknown`, `match_seat_taken`, `match_seat_closed`, `match_seat_reserved`,
`match_seat_limit`, `match_not_host`, `match_roles_refused`, `match_start_incomplete`, `match_chain_diverged`,
`match_chain_broken`, `replay_needs_sim_version`.

CLI: `regia match info <file>`, `regia match verify <file>`, `regia match upgrade <file>`, `regia match chain <dir>`
(structure checks; `book_cli_coverage` rows).

## 14. Project questions (recommendations)

| # | Question | Recommendation |
|---|---|---|
| Q1 | Do a partner game's real-time replicated modes (Deathmatch and the like) need the server-world save path? | The engine path is mode-agnostic, so they get it at no extra engine cost; a partner game decides per mode whether its menus offer "Save" (its answer: Strategy first, Deathmatch later or never). Nothing to build for them beyond § 5 |
| Q2 | Should the host send the save to every human player, so anyone can host the next session? | Yes for co-op and campaign (default on), off for competitive modes; the file goes over the journal's bulk budget share. Without it "you don't need the same players" still holds, but only the old host can resume |
| Q3 | Returning players: reserved seats by default (`ReturningFirst`)? | Yes, with the host able to override and a 120 s hold |
| Q4 | Saves in competitive or ranked play | Off by default for ranked rule sets (`allow_save: false`); unranked allowed. Saves are not signed (§ 4.5) |
| Q5 | Who may save in multiplayer | The host, plus autosave; a vote to save is a game feature |
| Q6 | Account ids in save files | A per-match salted hash only (§ 7.5); no raw Steam id, no address. Someone holding the file and a candidate Steam id can test that one id: acceptable for a game save? Recommendation: yes |
| Q7 | Saves across a partner sim-version bump | A partner game writes one migrator step per bump for Strategy saves (campaigns span weeks); old replays need the old build |

## 15. Acceptance (what the build changes prove)

Every row fails on the change's base and passes after. Inputs are scripted per seat and tick; no wall-clock checks.

1. **Format**: write, read back equal; byte-identical rewrite; each corrupted section and the trailer refused with the
   section named; every cap refused; a container version + 1 refused; the v1 corpus fixture loads; the fuzz target runs
   clean for its gate budget.
2. **Server world, 4 seats**: a match of a deterministic test world (the journal's `ShadowWorld` test world) on a real
   `NetServer` with 4 clients, saved at tick N; loaded on a **new host** with 2 **different** clients claiming seats 0 and
   1 and AI on seats 2 and 3 (the AI's inputs scripted); the world digest after every tick from N + 1 to N + 600 equals
   a reference run that never stopped, fed the same per-seat inputs; every client's first frame after the load is a
   full state; good-wifi and bad-wifi.
3. **Lockstep, 4 seats** (the owner's example): a 4-seat lockstep match saved at tick N, loaded with 2 different humans
   (new identities, new peer ids) and 2 AI seats, continues **bit-identically** (world hash equal at every tick to
   N + 1,200) to a reference run given the same inputs; the start vote rejects a seat fed a corrupted state and reloads
   it; a second variant uses a deterministic sample AI on seats 2 and 3 in both runs.
4. **Single player**: the same two saves load in a local session with the caller on seat 0 and AI on the rest, and
   continue bit-identically to the reference (inputs of seats 1-3 from the script), with no socket opened.
5. **AI on every seat**: a save loads with no human at all (every seat AI, commander-role seat included) and steps 600
   ticks; the lobby offers every non-closed seat to AI.
6. **Lobby**: a returning identity gets its seat reserved under `ReturningFirst`, not under `Open`; a closed seat is
   never offered; the role hook's patch is applied on every seat at `T + 1` and is in the start vote; scores stay with
   the seat across an occupant change; stints recorded.
7. **Mid-game handover**: under `AiHoldsThenHandsOver` a human joining at tick K takes an AI seat at an agreed tick in
   both modes, the world stays in step, the AI's resume token dies; under `AiKeeps` the claim is refused with
   `match_seat_taken`.
8. **Version policy**: a save with sim version v-1 and a registered migrator loads; without one it is refused with both
   versions named; content mismatch refused naming the field.
9. **Chain**: three sessions (save, load with other players, save, load single player, save) replay end to end from
   their `.detlog` logs, with each boundary's state check matching; a tampered middle log gives `match_chain_diverged`
   at the right session and tick.
10. **Agent**: every method of § 13 answers, every error code is produced by a test.

## 16. Plan (v0.8 changes, item M)

Briefs: the build machines' `queue/staged/v08/20-v08-msave-format.job` to `25-v08-msave-e2e.job`. M2 and M3 run in parallel;
about 25 work hours in all, as the plan estimated.

| Lane | Hours | Depends on | Builds |
|---|---|---|---|
| M1 `v08-msave-format` | 4-5 | the v0.7.0 tag | § 4, § 10, the `.detlog` v2 header (§ 11.2), `regia_rules::save_state`, check-formats rows, corpus, fuzz, `regia match info`, `verify`, `upgrade`, `match.save_info`/`match.verify`, acceptance rows 1 and 8 |
| M2 `v08-msave-server-world` | 4-5 | M1, N302 and N303 on the base | § 5, autosave, `.rules.ron` v2 `allow_save`, `match.save`/`match.saves`/`match.load` (host), acceptance row 2 |
| M3 `v08-msave-lockstep` | 4-5 | M1 | § 6, § 6.3 `HostInputs`, acceptance row 3 |
| M4 `v08-msave-lobby` | 4-5 | M2, M3 | § 7, § 8, lobby keys v3, `match.seats`/`claim`/`assign_ai`/`roles`/`start`, acceptance rows 5, 6, 7 |
| M5 `v08-msave-local-chain` | 3-4 | M4 | § 9, § 11, `regia match chain`, `match.chain`, acceptance rows 4 and 9; stretch: `.netdemo` v2 |
| M6 `v08-msave-e2e` | 3-4 | M5 (and the pause work item's spec, if landed) | a sample (`samples/match_saves`), the user guide page, the net-soak scenario (save every 30 s on bad-wifi for 10 min, load each), § 12 interplay rows (migration, pause, desync), acceptance row 10 |

## 17. Provenance (for the build changes' `docs/provenance.md` rows)

| Element | Source | Lanes |
|---|---|---|
| Content-addressed, section-hashed container | BLAKE3 specification (O'Connor et al., 2020); the PNG chunk layout (ISO/IEC 15948) as the public pattern for typed, length-prefixed sections | M1 |
| Deterministic continuation from a snapshot plus per-tick inputs | G. Fiedler, "Deterministic Lockstep" (2014); M. Terrano and P. Bettner, "1500 Archers on a 28.8: Network Programming in Age of Empires and Beyond" (GDC 2001), saved games as a snapshot plus the command stream | M2, M3, M5 |
| Keyed hash of account ids per match | BLAKE3 keyed mode (the specification above) | M4 |
| Seat claims, AI take-over and handover, chains, the policies | Regia's own design ([NEW]; this spec and ADR-10109) | M4, M5 |

## 18. Corrections to existing specs

- Spec 120 § 10.5: a pointer to this spec (the journal's full state is also the server-world save's world section).
- Spec 14 § B7: a pointer to this spec (match saves are a separate, ECS-free format; game saves are unchanged).
- Spec 12 § 4a: the format batch 3 rows of this spec (`match-save` proposed; `.detlog` v2; lobby keys v3; the rules
  `allow_save` field).
