# 124 — Multiplayer pause: the host-authoritative pause for networked games

Status: design (ADR-10154, proposed). Written 2026-11-20 by the spec-multiplayer-pause work on the v0.7 single-player
pause head `daf949099` (game-pause-key-and-screen, ADR-10104), with the freeze audit `bd98ab47d`
(game-pause-freeze-everything, ADR-10105), reading `regia_net` and `regia_rules` at the v0.7 integration head
(work branch `integ-v07c`). No engine code changes with this spec; the v0.8 build changes of § 20 implement it, each with
acceptance tests that fail on its base. Plan row: `plan-v07-to-v10.md` § 2.3 item **N** (v0.8).

Owner request (2026-11-20): *"I want multiplayer pause built into v0.8."* ADR-10104 item 6 sketched it: the server owns
the pause, a client's key becomes a request, the server applies a per-game policy, freezes its simulation at a tick
every client agrees on, shows who paused, and resumes with a synchronized countdown.

**A partner game's rules** (the partner game session, 2026-11-20). A partner game is the first user, so every rule below is a
configuration of the engine policy (§ 5.4 shows a partner game's as a policy file), not partner code:

1. Pausing freezes everything, physics included, and shows "Paused".
2. Unpausing runs a 3 s countdown for everyone.
3. Who can pause in multiplayer: the host and game-defined roles (a partner game: commanders). Anyone else's Pause key sends a
   pause **request** to those players, with an accept/decline UI and an event.
4. A per-player budget in multiplayer: 3 pauses **or** 10 minutes of total pause time per match, whichever runs out
   first. The 10 minutes are a match total, not a per-pause cap.
5. Single player has no limit.
6. When a pause reaches the pauser's 10-minute total it times out and resumes with a **10 s** countdown instead of 3 s.
7. Saving while paused is allowed and is the expected time to save a match. Match saves (spec 123) record the paused
   state and the per-player budgets.

Provenance marks, as in spec 120: **[REG]** exists in Regia today and is reused; **[NEW]** a Regia design decision
whose reasoning is here and in ADR-10154; **[PUB]** derived from a cited public source (§ 21). Nothing here comes from
another engine's code, and nothing is copied from a partner game (its rules above are requirements, not code).

## 1. Goal and scope

When a player with the right pauses a networked match, **every participant's world stops at the same simulation tick**,
everything the v0.7 pause freezes (physics, animation, VFX, game audio, video, timers, AI; ADR-10105) stays frozen,
every screen shows who paused, and the match resumes for everyone after a countdown. The pause is invisible to the
simulation: a match paused and resumed any number of times steps exactly the ticks, with exactly the inputs, of a run
that was never paused. Who may pause, who may resume, what it costs and how long it may last are a per-game, per-mode
policy.

In scope (engine):

- the **pause policy** (§ 5): pause rights by host, game-defined role, admin or any player; request routing to the
  players who hold the right; votes; per-player budgets of pause count and total pause time with either-first
  semantics; separate countdowns for a normal resume and for a timeout; an auto-resume timer; resume rights;
  anti-abuse limits; per game and per mode, from code, the rule set or the project manifest;
- the **pause ledger** (§ 6): one deterministic state machine for every session kind, keyed by seat, on its own
  control clock, which keeps counting while the world is frozen;
- the **server-run world first** (§ 7; a partner game Strategy moves there): the server freezes at an agreed tick, clients
  freeze and settle their proxies on it, the network keeps running, and the clients' clocks restart at the server's
  resume instant so prediction continues in step;
- **lockstep second** (§ 8): the pause is a control record in the frame stream that every peer applies on the same
  step;
- the **replaceable networked Paused screen** (§ 9) with the pauser, the countdown, the budgets and the requests;
- **sessions** (§ 10): late join, disconnect, reconnect, and host migration while paused;
- **match saves** taken while paused (§ 11; spec 123);
- **input, chat and messages** while paused (§ 12);
- **anti-abuse** (§ 13): rate limits, cooldowns, and the client that never resumes;
- the **agent methods**, error codes and book pages (§ 14); **net-soak scenarios** for pause storms (§ 15).

Out of scope (the game's): which roles exist and who holds them (the engine reads a seat-to-role table the game
fills), the look of a game's own pause screen, what the game shows besides the engine's screen, and whether a mode
offers a pause at all.

## 2. Terms

| Term | Meaning |
|---|---|
| **world tick** | The simulation tick the world has stepped. Frozen while paused. In a server-run world it is the server's `NetTick`; in lockstep it is the game's world step (`MatchFlow::match_tick` for rules games) |
| **control tick** (`ctl`) | A counter at the world's tick rate that advances whether or not the world is paused. Budgets, countdowns, timers and cooldowns are measured in control ticks, never on the wall clock. In lockstep it is the frame step (`MatchFlow::step`); in a server-run world the server's pause authority advances it on real time at the tick rate (§ 7.3) |
| **seat** | A place in the match: the `MatchSeat(u16)` value of spec 123 § 2 (the lockstep `SeatId` value; rules games use `team << 8 \| slot`). The ledger keys every row by it |
| **pauser** | The seat (or the host, an admin, or the engine) a pause is charged to and named after |
| **pause right** | Permission to pause directly (§ 5.1) |
| **request** | A pause asked for by a seat without the right, routed to the players who hold it (§ 5.2) |
| **budget** | A seat's allowance per match: pauses started and control ticks spent paused (§ 5.3) |
| **countdown** | The control ticks between a resume decision and the first world tick stepped again. **Resume countdown** (a partner game: 3 s) after a player resumes; **timeout countdown** (a partner game: 10 s) after a budget, timer or orphan timeout |
| **agreed tick** `T` | The last world tick stepped before the pause. Every participant shows the world at `T` while paused, and the first tick stepped after the pause is `T + 1` |
| **settle** | A client's move from the world it was showing to the world at `T` (§ 7.4) |
| **authority** | The process that runs the policy: the server (dedicated or listen host) of a server-run world, the lockstep host |

## 3. What exists today [REG]

| Part | Where | What this spec does with it |
|---|---|---|
| The single-player pause: `TogglePause` action, `Time::paused`, input contexts reduced to `Pause` + `Menu` + `keep_contexts`, cursor release, the replaceable screen, `GamePaused`/`GameResumed`, run conditions, agent `game.pause*` | `regia_framework::game_pause` (ADR-10104) | Kept as the local half. In a networked session the key goes to the authority instead of being refused with `networked_session` (§ 7.1) |
| Everything time-driven follows `Time::paused`: audio game buses, video, the sim host, coroutines, VFX streaks; the renderer's scene hold can follow the pause (pixels held) | ADR-10105 | Clients set `Time::paused` when they have settled on `T` (§ 7.4); the freeze is therefore the single-player freeze |
| A lockstep pause with per-seat budgets: `MatchFlow::pause_as`/`resume_as`/`host_set_paused`, `FlowSettings::max_pauses_per_seat` and `max_pause_ticks_per_seat` (either first), `friendly_unpause_ticks` (anyone may resume after 60 s), `pause_used` rows carried on seat moves; the step clock advances while the match tick freezes | `regia_rules::match_flow` (ADR-8012, ADR-8332, ADR-8657) | Its ledger becomes the shared `regia_rules::pause` ledger (§ 6); `MatchFlow` keeps its inputs and fields and delegates (§ 8.4). It has no countdown, no request routing, no roles and no timeout countdown; the budget timeout resumes at once; `leave` ends the pauser's pause; between matches the ready gate keeps it paused |
| The net runtime: `NetSet::Receive` (`PreUpdate`), `Apply`, `Gameplay`, `Predict`, `Send` (all `FixedUpdate`), `Flush` and `Interpolate` (`PostUpdate`) | `regia_net::plugin`, `runtime` | **A plain `Time::paused` stops `Apply` and `Send`**: no fixed step runs, so no frame goes out and no message (chat included) is delivered. § 7.3 adds the paused pump |
| The client tick estimate never moves backward (slew; a forward jump over 8 ticks is a counted resync) | spec 120 § 9.1 (ADR-8077, ADR-10096) | A frozen server tick would hold the estimate back by the whole pause. § 7.5 handles the client's three clocks on resume |
| Host migration: the replication journal (`JournalHost`, `ShadowWorld`, full state every 5 s plus a per-tick log), the hand-off (`HandoffHost`, `NetServer::start_at_tick`), lockstep re-host (`HostMigration`, 600-frame cache) | spec 120 § 10.5 (N301 ADR-8809, N302 ADR-8853, N303 ADR-8901) | The ledger rides the journal and the frames, so a successor starts paused at `T` (§ 10.5) |
| Match saves: `MatchSaveHeader::paused: Option<PauseRecord { by_seat, since_tick }>` | spec 123 § 4.3 (ADR-10109; not built) | Extended to the paused state and every seat's budget (§ 11, a correction to spec 123) |
| Hostile-input policy, flood guard, per-peer caps; issuer from the connection, never from the message | spec 120 § 11.2-11.3, ADR-8332 | Pause control messages use them (§ 13) |
| Soak harness: profiles, bars, `result.json`, the time harness (prediction in virtual time), the lockstep workload | `regia_net_soak` (ADR-7899, ADR-8030, ADR-8185, ADR-8209) | New pause scenarios and bars (§ 15) |

## 4. Where it lives

| Part | Crate and module | Layer |
|---|---|---|
| Policy, ledger, control inputs, events, refusal codes | `regia_rules::pause` | deterministic, serde, no IO, no ECS, no new dependency (`regia_rules` already depends only on `serde`, `thiserror`, `tracing`, `regia_detsim`). Both `regia_net` (which depends on `regia_rules`) and `MatchFlow` use it |
| Server-run world: the authority on `NetServer`, the client mirror, the paused pump, settle, clock re-anchor, message hold | `regia_net::pause` (core: sans-IO; `ecs` feature: `NetPausePlugin`) | net core + ECS adapter |
| Lockstep: control records in frames, seat requests on the stream, the ledger stepped per frame, desync fold | `regia_net::lockstep` (`pause` submodule) | net core |
| Journal control record, successor promotion paused | `regia_net::migration`, `regia_net::handoff` | net core |
| The key, `Time::paused`, contexts, the networked screen, the request prompt | `regia_framework::game_pause` (`net` feature path) | ECS |
| Match-save `pause` section | written by `regia_rules::pause::PauseSave`, carried by `regia_net::match_save` (spec 123) | core |
| Agent methods | `regia_agent` (`game_pause.rs` extended, `net_pause.rs` for the test-build inject) | ECS |

## 5. The pause policy [NEW]

```rust
/// Who may pause, what it costs, and how the match resumes (spec 124 § 5). Fixed at match start; every
/// participant of a lockstep match runs the same one (its hash is in the start record).
pub struct PausePolicy {
    /// Pausing in this mode at all. `false`: every pause is refused with `pause_policy_off`.
    pub enabled: bool,
    /// Who pauses directly (any match is enough).
    pub rights: Vec<PauseRight>,
    /// What a press from a seat without a right does.
    pub without_right: WithoutRight,
    /// Per-seat budget; `None` fields do not limit.
    pub budget: PauseBudget,
    /// Who may resume, and when anyone may.
    pub resume: ResumeRights,
    /// Countdown lengths in seconds (converted to control ticks with the match's tick rate, rounded up).
    pub countdown: Countdowns,
    /// End every pause after this many seconds with the timeout countdown. `None`: no timer.
    pub auto_resume_after_s: Option<f32>,
    /// A pause whose pauser and every seat allowed to resume it are gone ends after this many seconds
    /// (timeout countdown). Default 60.
    pub orphan_resume_after_s: f32,
    /// When the pauser leaves the match: `Keep` the pause (default; § 10.2) or `Resume` it (resume countdown;
    /// `MatchFlow`'s behavior today, where `leave` ends the pauser's pause).
    pub on_pauser_leave: OnPauserLeave,
    /// Rate limits and cooldowns (§ 13).
    pub abuse: AbuseLimits,
    /// What happens to game messages and commands while paused (§ 12).
    pub while_paused: WhilePaused,
    /// How a loaded match starts (§ 11.3).
    pub on_load: LoadedStart,
}

pub enum PauseRight {
    /// The host (listen server's player, or the lockstep host's seat).
    Host,
    /// Seats the game gives this role (a partner game: "commander"); opaque to the engine, at most 64 bytes.
    Role(String),
    /// The server's admin set (dedicated-server operators; the game marks admins).
    Admin,
    /// Every seated player.
    AnyPlayer,
}

pub enum WithoutRight {
    /// Refused with `pause_no_right`.
    Refuse,
    /// A request to the seats that may pause directly (§ 5.2).
    Request(RequestRouting),
    /// Starts a vote, or votes yes on the one running (§ 5.2).
    Vote(VoteRule),
}

pub struct RequestRouting {
    /// Who receives it: every connected seat holding a right (`Holders`), the host only, or the admins only.
    pub to: RequestTo,
    /// The request expires after this many seconds. Default 15.
    pub expires_after_s: f32,
    /// Who the granted pause is charged to and named after.
    pub charge: ChargeTo,
}

pub enum RequestTo { Holders, Host, Admins }
/// `Approver` (default): the accepting player used their right. `Requester`: the asker's own budget.
pub enum ChargeTo { Approver, Requester }

pub struct VoteRule {
    /// `Majority` (default), `All`, or `AtLeast(n)` of the connected human seats.
    pub needed: VoteNeeded,
    /// The vote closes after this many seconds. Default 20.
    pub window_s: f32,
}

pub struct PauseBudget {
    /// Pauses a seat may start per match. `None`: no limit.
    pub max_pauses: Option<u16>,
    /// Seconds a seat may spend paused per match, summed over its pauses. `None`: no limit.
    pub max_total_s: Option<f32>,
    /// Who never spends budget: any of `Host`, `Admin`, `Role(..)`. Default: none (the host is a player).
    pub exempt: Vec<PauseRight>,
    /// A seat taken over by a different player starts a fresh row; a returning player gets theirs back.
    /// Default true (the rules crate's current behavior, ADR-8657).
    pub fresh_for_new_occupant: bool,
}

pub struct ResumeRights {
    /// The pauser (for a granted request: the approver and the requester) may resume. Default true.
    pub pauser: bool,
    /// The host may resume any pause. Default true.
    pub host: bool,
    /// Admins may resume any pause. Default true.
    pub admins: bool,
    /// Any seat holding a pause right may resume. Default false.
    pub holders: bool,
    /// After this many seconds paused, anyone seated may resume. `None` (default): never.
    /// (`MatchFlow`'s `friendly_unpause_ticks`, 60 s, maps here.)
    pub anyone_after_s: Option<f32>,
    /// What a press from a seat that may not resume does: `Refuse`, `Request` (to the seats that may
    /// resume, default), or `Vote`.
    pub without_right: WithoutRight,
}

pub struct Countdowns {
    /// After a player's resume. Default 3.0.
    pub resume_s: f32,
    /// After a budget, auto-resume or orphan timeout. Default 10.0.
    pub timeout_s: f32,
    /// A seat with the right may pause again during a resume countdown (a new pause, charged). Default true.
    /// A timeout countdown can only be stopped by a seat other than the one that timed out.
    pub interruptible: bool,
}
```

`AbuseLimits`, `WhilePaused` and `LoadedStart` are in § 13, § 12 and § 11.3. Every duration in seconds is converted
once, at match start, to control ticks: `ceil(s * tick_hz)` (`PausePolicy::resolve(tick_hz) -> TickPolicy`; for
example `max_total_ticks = ceil(max_total_s * tick_hz)`); the ledger reads only the `TickPolicy` and never a float, so
the policy is deterministic in lockstep.

### 5.1 Rights

A seat holds a right when any `rights` entry matches it: `Host` for the host's seat, `Role(r)` when the game's role
table gives the seat role `r`, `Admin` for a seat in the admin set, `AnyPlayer` for any seated human. AI seats and
spectators never hold a right and never send requests. The role table is game data the authority owns:
`PauseRoles { roles: BTreeMap<seat, Vec<String>>, admins: BTreeSet<seat>, host: Option<seat> }`, set through
`NetPause::set_roles` (server-run world) or as a control record (lockstep, so every peer agrees). A role change while
paused takes effect at once for requests and resume rights; it never ends a pause.

### 5.2 Requests and votes

A press by a seat without a right, under `WithoutRight::Request`:

1. The authority checks the abuse limits (§ 13), then picks the recipients: the connected seats that hold a right
   (`Holders`), or the host, or the admins. None connected: refused with `pause_no_recipient`.
2. It records `PauseRequest { id, from, at_ctl, expires_ctl, recipients }` and sends `PauseRequested` to every
   recipient and the requester. The match keeps running.
3. The first `accept` from a recipient pauses the match (§ 6.2) with `kind: Granted { requester, approver }`, charged
   per `charge`. A `decline` removes that recipient; when every recipient has declined, or at `expires_ctl`, the
   request ends (`RequestDeclined`, `RequestExpired`) and the requester's cooldown starts.
4. One open request per requester; at most `abuse.max_open_requests` (8) at once.

Under `WithoutRight::Vote`, the press starts a vote (or votes yes on the open one); the other connected human seats
vote through the screen; the vote passes when `needed` is met (`kind: Voted { initiator }`, charged to the initiator)
and fails at `window_s` or when it can no longer pass. One vote at a time; one ballot per seat.

Resume requests (`ResumeRights::without_right = Request`) work the same way, routed to the seats that may resume this
pause; an accept starts the resume countdown.

### 5.3 Budgets (either first)

The ledger keeps one row per seat: `BudgetRow { seat, pauses: u16, paused_ticks: u64, occupant: Option<PauseIdentity> }`. `PauseIdentity([u8; 32])`
is opaque to `regia_rules`; `regia_net` fills it with spec 123's identity hash (§ 7.5 there), so the rules crate needs
no dependency on `regia_net`.

- **Start.** A pause is refused when the charged seat has `pauses >= max_pauses` (`pause_budget_count`) or
  `paused_ticks >= max_total_ticks` (`pause_budget_time`): either limit, whichever is reached first. A granted pause
  is accepted only if the seat it is charged to has budget left.
- **Charge.** `pauses` counts on the pause's start. `paused_ticks` counts one per control tick while the match is
  paused and the pause is charged to the seat. The countdown is **not** charged; neither are control ticks with no
  authority (a host migration gap, § 10.5).
- **Time-out.** When the charged seat's `paused_ticks` reaches `max_total_ticks` during a pause, the pause ends with
  the **timeout countdown** (`BudgetTimedOut`). The 10 minutes are a match total: a seat with 7 minutes used gets a
  3-minute pause at most, then 10 s of countdown.
- **Exempt.** Seats matching `budget.exempt`, admin pauses with no seat, engine pauses (a loaded match) and pauses in
  a local (single-player) session are never charged and never time out on the budget.
- **Seat moves.** Rows move with the player on a seat swap or team change (as `MatchFlow`'s crate-private
  `carry_seat_state` does today). `fresh_for_new_occupant`: a different human (by `PauseIdentity`) taking a seat starts a fresh row; the old
  row is kept under that identity, so leaving and rejoining never resets a budget.

### 5.4 a partner game's rules as a policy

```ron
// Regia.toml [game.pause_policy] or a .rules.ron v2 `pause:` patch; the same fields either way.
(
    enabled: true,
    rights: [Host, Role("commander")],
    without_right: Request(to: Holders, expires_after_s: 15.0, charge: Approver),
    budget: (max_pauses: Some(3), max_total_s: Some(600.0), exempt: [], fresh_for_new_occupant: true),
    resume: (pauser: true, host: true, admins: true, holders: false, anyone_after_s: None,
             without_right: Request(to: Holders, expires_after_s: 15.0, charge: Approver)),
    countdown: (resume_s: 3.0, timeout_s: 10.0, interruptible: true),
    auto_resume_after_s: None,
    orphan_resume_after_s: 60.0,
)
```

The `.rules.ron` reader reads and writes a newtype of a struct unwrapped (`Request(to: Holders, ...)`, the same as
`Scored(enemy: ...)`). `Regia.toml` uses its own table shape for the same fields (spec 124 § 5.5).

Single player: the local session reads `countdown.resume_s` only (a partner game sets 3.0; the engine default for a local
session is 0.0, which keeps v0.7's immediate resume). Budgets, rights and requests never apply locally (rule 5).

### 5.5 Per game and per mode

The policy in force for a session is resolved once, at match start, from the first source that has one:

1. **Code**: `NetPause::set_policy(policy)` (or `PausePolicySet` in a lockstep start record) before the match starts.
   A game with several modes picks the policy per mode here.
2. **The rule set**: the `.rules.ron` v2 `pause:` patch of the match's rule set (§ 18), applied over 3 or 4.
3. **The project manifest**: `Regia.toml` `[game.pause_policy]`, with per-mode tables
   `[game.pause_policy.modes.<mode>]` patched over it; `<mode>` is the string the game passes to
   `NetPause::set_mode` (a partner game: `"strategy"`, `"deathmatch"`). Not a frozen format (ADR-10104 item 1); additive keys.
4. **The engine default** for a networked session: host only (`rights: [Host]`), `without_right: Request` to the host,
   no budget, resume by the pauser or host, countdowns 3 s and 10 s, no auto-resume, orphan 60 s.

The resolved policy, its source (`code`, `rules`, `manifest`, `default`) and its 64-bit hash (`PausePolicy::hash`:
`regia_rules::canon::fnv1a64` over the canonical encoding of the tick-resolved policy) are sent to every client at
join (§ 17) and shown by `game.pause_policy`. A policy change mid-match is refused (`pause_policy_locked`); a new match
(`MatchFlow::open_between`, a new load) may change it.

## 6. The pause ledger [NEW]

`regia_rules::pause::PauseLedger` is the single state machine every session kind runs. It is deterministic: a step
takes the control inputs for one control tick, sorted by (seat, kind, sequence), and gives the same state and events
on every peer in any arrival order. It never reads a clock; it is stepped.

### 6.1 States

```rust
pub enum PausePhase {
    Running { since_ctl: u64 },
    Paused { pause: ActivePause },
    Countdown { pause: ActivePause, kind: CountdownKind, ends_ctl: u64 },
}

pub struct ActivePause {
    /// Monotonic per match.
    pub id: u32,
    pub kind: PauseKind,            // Direct, Granted { requester, approver }, Voted { initiator }, Admin, Loaded, Engine
    /// The seat it is charged to and named after; `None` for admin, loaded and engine pauses.
    pub charged: Option<u16>,
    /// The banner name (display only, never grants anything; control characters dropped, 24 chars).
    pub by_name: String,
    /// The agreed tick: the last world tick stepped before the pause.
    pub at_world_tick: u64,
    pub since_ctl: u64,
    /// Control ticks this pause has been paused (countdown excluded).
    pub paused_ticks: u64,
}

pub enum CountdownKind { Resume { by: Option<u16> }, BudgetTimeout, AutoResume, Orphan }
```

### 6.2 Control inputs and transitions

| Input (`PauseCtl`) | From | Effect when allowed | Refusal codes |
|---|---|---|---|
| `Pause` | a seat, the host, an admin | `Running` or an interruptible `Countdown` -> `Paused` at the current world tick (from a `Countdown` it is a new pause, charged) | `pause_no_right` (with `WithoutRight::Refuse`), `pause_budget_count`, `pause_budget_time`, `pause_too_soon` (`Running` for less than `min_running_s`, counted from entering `Running`), `pause_rate_limited`, `pause_policy_off`, `pause_no_players`, `pause_already` (in `Paused`), `pause_countdown_locked` (the countdown is not interruptible, or the issuer is the charged seat of the pause a `BudgetTimeout`, `AutoResume` or `Orphan` countdown is ending) |
| `Request` | a seat without the right | opens a request (§ 5.2) | `pause_request_open`, `pause_request_cooldown`, `pause_no_recipient`, `pause_requests_full` |
| `Answer { id, accept }` | a recipient | accept: as `Pause` charged per `charge`; decline: § 5.2 | `pause_request_unknown`, `pause_not_recipient`, `pause_budget_*` (of the charged seat) |
| `Vote { yes }` | a human seat | § 5.2 | `pause_vote_none`, `pause_vote_cast` |
| `Resume` | a seat allowed to resume | `Paused` -> `Countdown { Resume }` | `pause_resume_denied`, `pause_not_paused` (in `Running`), `pause_countdown_running` (in `Countdown`) |
| `CancelRequest { id }` | the requester | closes it, no cooldown | `pause_request_unknown` |
| `SetRoles`, `SetAdmins` | the authority | § 5.1 | — |
| `Load { saved }` | the authority | § 11.3 | — |

Per control tick, in this order: the tick's inputs in sorted order; then charge the active pause (the tick a pause
starts on is charged, as `MatchFlow::step` charges the step a pause input lands on today); budget time-out;
auto-resume timer; orphan check; request and vote expiry; then `Countdown` reaching `ends_ctl` -> `Running` (event
`Resumed { at_world_tick, next_world_tick }`). A pause that starts on control tick `c` with `k` budget ticks left is
therefore paused on ticks `c … c + k − 1` and its timeout countdown starts on `c + k − 1`. The world steps on a control tick only in `Running`, so the first world
tick stepped after any pause is `at_world_tick + 1`.

Events (`PauseEvent`): `Paused`, `Requested`, `RequestAnswered`, `RequestDeclined`, `RequestExpired`, `VoteOpened`,
`VoteCast`, `VotePassed`, `VoteFailed`, `CountdownStarted { kind, ticks }`, `CountdownInterrupted`, `BudgetTimedOut`,
`AutoResumed`, `OrphanResumed`, `Resumed`, `Refused { seat, code }`. Capped like `RulesEvent` (`push_capped`).

### 6.3 Caps and digest

At most 256 budget rows, 8 open requests, 16 recipients a request, one vote, 64-byte role names, 8 roles a seat, 24-char
banner names. `PauseLedger::digest()` is a 64-bit hash of the whole state, written with `regia_detsim::golden::StateHasher`
(the way the rules crate's `proof.rs` `hash_flow` hashes `MatchFlow`); lockstep folds it into the desync vote (§ 8.3).

## 7. Server-run world (first) [NEW]

### 7.1 The press

With `NetPausePlugin` installed and the session not `Offline`, `game_pause`'s `TogglePause` no longer refuses with
`networked_session`: it sends `PauseCtl::Pause` (or `Request`, `Vote`, `Resume`, per the local view of the rights) to
the authority on the pause frame (§ 17). The player sees "Pause requested…" until the authority's answer; nothing
freezes locally before the authority's `PauseState`. A listen host's own press is applied in-process. The issuer of
every control input is the connection's seat (ADR-8332), never a field of the message.

### 7.2 The agreed tick

The authority applies control inputs between ticks, never inside one. On a pause it:

1. takes `T` = the last world tick it stepped and stops stepping (sets `Time::paused` on the server app; a headless
   server without `game_pause` uses `NetPause`'s own freeze of its fixed schedule);
2. sends `PauseState { at_world_tick: T, .. }` (§ 17) on the reliable ordered class. The record names `T`, so its
   order relative to the state frames does not matter;
3. **delivers the world at `T`**: state goes on the unreliable state channel every `send_every_ticks` ticks
   (`NetSettings`, default 2), so `T` may not have been a send tick and a lost delta is never resent once state
   frames stop. The paused pump (§ 7.3) therefore sends the state of `T` (deltas against each client's acknowledged
   baselines, as any send) and repeats it until that client acknowledges `T` on the `ACK` path, then stops;
4. **keeps the inputs it already has.** Clients predict ahead by their input lead, so the server's input buffer may
   already hold commands for `T + 1 … T + lead`. They stay buffered and are stepped after the resume, exactly as
   without a pause; a client sends no new input while paused (its fixed loop is stopped, § 7.4). Nothing is dropped,
   nothing is re-stamped, and the client's predictions past `T` stay valid, because the server will step those ticks
   with those inputs.

**Send alignment (ADRs 11572, 17190 and 17466).** The server implementation gathers world state before the
freeze. If the last scheduled gather skipped a degraded seat, the authority keeps controls queued. The next
gather uses the ordinary cadence and detail budget for all seats. This gives the authority a common send tick
even when different seats normally skip different ticks. The frozen pump can then rely on the transport for
delivery without stepping the simulation.

### 7.3 The paused pump (server and client)

`Time::paused` stops `FixedUpdate`, and with it `NetSet::Apply`, `Predict` and `Send` (`regia_net::plugin`). Game
message handlers run there too. The world stays frozen (ADR-10105 holds audio, media, coroutines and the sim host), but
the session must not: a **paused pump** (systems in `Update`, run only while `NetPause` is paused, on
`regia_app::RealTime` accumulated at the tick rate, at most 4 control steps a frame) runs on **both** ends:

- **Traffic while paused never touches `NetNode::tick`.** `TICK` frames at or below the applied tick are dropped as
  duplicates and `server_send` advances the node tick, so the pump does not use them. Control rides `TAG_PAUSE`
  records (§ 17); messages the policy delivers while paused (chat; § 12) ride `RUMSG` frames (the reliable-unordered
  class, not tick-deduplicated). Messages with `WHILE_PAUSED = Hold` stay in the sender's outbox until the next fixed
  step (the existing outbox caps apply).
- **Delivery.** A message delivered by the pump is readable in `Update` through the same `NetMessages<M>` resource;
  the pump clears it at its next step (the fixed-step `net_apply` clears it while running). Game code that reads chat
  in `FixedUpdate` must read it in `Update` too, or mark the system to run in the pump.
- **State.** The server pump sends the state of `T` until acknowledged (§ 7.2) and nothing after it; the client pump
  applies state frames for ticks up to `T` to proxies (no prediction step runs; § 7.4).
- **Clocks.** The server pump advances the control tick and steps the ledger once per control tick (budgets, timers,
  requests, countdowns). The per-link misbehavior score, which leaks on `NetTick` (`link.score.leak_to(tick)` in
  `runtime.rs`), leaks on control ticks while paused, or a paused peer would keep its score for the whole pause.
- **Sessions.** Transport timeouts, interruption and resume (spec 120 § 10.1-10.3) run exactly as when running: a
  paused match never keeps a silent peer longer than `timeout_ms`.

`NetSet::Receive` (`PreUpdate`) and `NetSet::Flush` (`PostUpdate`) run every frame already. The host-migration journal
records no world ticks while paused; it sends the ledger as a control record on every change (§ 10.5).

### 7.4 The client while paused: freeze, settle the proxies, hold

On `PauseState { paused, at_world_tick: T }` a client:

1. shows the networked Paused screen at once (§ 9), reduces input contexts (ADR-10104) and sets `Time::paused`. Its
   fixed loop stops, so its prediction stops at the tick it had reached, `P` (about `T + lead`), and no further input
   is sampled or sent. The own predicted entities keep the pose they had: those predictions stay valid (§ 7.2 item 4);
2. keeps applying the state frames that still arrive for ticks up to `T` through the pump. Corrections for predicted
   entities among them wait for the first predicted step after the resume, which reconciles them through the normal
   rollback path (spec 120 § 9.4) as if they had arrived then;
3. **settles the proxies**: the proxy clock (`InterpClock`, which runs on `RealTime` in `PostUpdate` and would keep
   advancing through the pause) advances until its render time reaches `T`, then holds there; it never extrapolates
   past `T` while paused;
4. when the proxies are at `T`, or after `settle_limit_ms` (default 500) with the newest state it has, calls
   `SceneHold::set_follow_pause(true)` (ADR-10105): from here the world's pixels are held.

The settle shows at most the interpolation delay of proxy motion (about 100 ms by default) under the Paused screen. The
own pawn shows where the player last saw it, up to `lead` ticks ahead of the frozen server world, as during play. A
client that joined or resumed while paused starts settled (§ 10).

### 7.5 Resume: countdown and the three client clocks

When the ledger enters `Countdown { ends_ctl }` the authority sends `PauseState { countdown: { kind, resume_world_tick:
T + 1, ticks: C } }`. The server steps `T + 1` when its control clock reaches `ends_ctl`. Each client shows the
countdown (3, 2, 1; or the timeout's 10 … 1) and, at its start, restores the gameplay input contexts, so keys held
during the countdown are live on the first tick (captured, not stepped). The client has three clocks, and each is
handled by an existing mechanism or one small addition:

1. **Prediction clock** (`ClientPrediction`: started by `start_clock`, steered by the server's margin feedback in
   `clock_control`, with `resync` on a jump). It stopped at `P` with the fixed loop. The client clears `Time::paused`
   at the server's resume instant in local time, `r0 + C·dt − one_way` (`r0`: when the countdown arrived; `dt`: the
   tick length; `one_way`: half the smoothed round trip). Both ends were stopped for the same span, so the client's
   tick is again about `lead` ticks ahead of the server's and its next input (`P + 1`) arrives in time, as it did
   before the pause. No tick is renumbered. `clock_control` drops margin records that span the pause (their numbers
   describe the old instant) and restarts its calm window; a pause is never a `resync` and never counts in
   `PredictionStats::resyncs`.
2. **Proxy clock** (`InterpClock`). It held at `T`. It is restarted with `InterpClock::restart()` when the first state
   after `T` arrives, so the interpolation delay is rebuilt from fresh samples rather than spent as a jump.
3. **Sans-IO tick estimate** (`ClockFilter` behind `NetClient::estimated_server_tick`, spec 120 § 9.1; used by
   `NetClient` games, not by the ECS prediction path). It gains `reanchor(tick, at)`: a new epoch at `T + 1` at the
   resume instant, keeping the round-trip samples and dropping the tick samples. It is not a backward step and not a
   counted resync.

If `C·dt` is shorter than `one_way` (a 0 s countdown, or `rtt-extreme`), the client resumes at once and its first
inputs are late, as after any stall; the margin feedback raises the lead and the missing-input policy covers them. The
server does not wait.

Bars (§ 16 row 3): the world digest after every tick equals a never-paused run fed the same per-tick inputs; on
`good-wifi` no client input for `T + 1 … T + 30` is missing at the server; on every profile no clock moves backward,
and `PredictionStats::resyncs` and `snaps` equal a never-paused run's.

### 7.6 Listen host and dedicated server

A listen host is the authority and a player: its own presses are applied in-process; its screen and countdown run from
the same `PauseState` the clients get. A dedicated server is never paused while no human is seated (`pause_no_players`);
if the last human leaves while paused, the orphan rule ends the pause (§ 10.2). Admin pauses on a dedicated server
(through its console or the agent) are uncharged.

## 8. Lockstep (second) [NEW over REG]

### 8.1 The pause in the frame stream

Every peer holds the world, so every peer runs the ledger. The **host** applies the policy and stamps its decisions as
control records into the frame of the step they take effect on (wire 7 frame body: a presence bit after the
membership section and before the `gap` bit, § 17); seats send their control
inputs to the host on the lockstep stream (`KIND_PAUSE_CTL`). Every peer applies a frame's control records on that
frame's step, in the frame's order, then steps the ledger, so every peer pauses and resumes on the same step.

Frames keep flowing while paused: the step clock (`MatchFlow::step`, the control tick) advances, the world does not
(`FlowStep::ran == false`). Inputs in frames built while paused are ignored by the world. Silent-seat detection, input
delay control and the RTT matrix keep running.

### 8.2 Countdown and inputs

A resume stamped in the frame of step `R` with a countdown of `C` steps makes step `R + C` the first world step again,
with that frame's inputs; seats restore gameplay contexts at the countdown's start, so the inputs captured for
`R + C − delay … R + C` are real (the same rule spec 123 § 6.2 uses for start-from-save). No clock re-anchor is
needed: lockstep's step clock never stopped.

### 8.3 Agreement

The ledger's digest is folded into each seat's desync vote hash (a keyed mix of the world hash and the ledger digest)
while a policy is set, so a peer whose ledger diverged is caught by the existing quorum (spec 120 § 7.6) at the next
vote; the desync bundle names the subsystem `pause_ledger` in its subsystem rows. The policy hash is in the match's
start record: seats with another policy are refused at start (`pause_policy_mismatch`).

A seat that did not see every frame cannot rebuild the ledger from frames: a late joiner's catch-up is the state at
`state_tick` plus the frames after it, a seat repaired after a desync gets a state transfer, and the re-host frame
cache holds 600 frames. The ledger's bytes therefore ride the catch-up (`KIND_CATCHUP` / `KIND_STATE_CHUNK`) and the
quorum repair's state transfer as an engine section after the game's state (§ 17); the receiving seat loads it with the
state, and its digest must match at its first vote.

### 8.4 `MatchFlow`

`MatchFlow` keeps `FlowInput::Pause`, `Resume` and `HostPause` (old input bytes still decode), its public fields
(`paused`, `paused_by`, `paused_by_seat`, `paused_at_tick`, `paused_for_ticks`, `pause_used`) and its
`RulesError::{AlreadyPaused, NotPaused, UnpauseHeld, PauseBudget}` errors.

- **Without a policy** (`MatchFlow::set_pause_policy(None)`, the default) its own pause code runs unchanged; every
  existing rules test keeps passing as it is. No delegation, no mapping.
- **With a policy** the ledger owns the friendly pause: the pause inputs become ledger inputs (the issuer's seat as
  `team << 8 | slot`), refusals map to the existing `RulesError` variants where one fits (`AlreadyPaused` for
  `pause_already`, `NotPaused`, `UnpauseHeld` for `pause_resume_denied`, `PauseBudget` for both budget codes) and to a
  new `RulesError::Pause(PauseRefusal)` otherwise, and the public pause fields mirror the ledger after each step
  (`pause_used` counts saturate at `u8::MAX`). The **ready gate stays the flow's**: between matches
  (`open_between`, cleared at launch) the flow is paused whatever the ledger says, and the mirror writes the ledger's
  fields only while not between. `leave` of the pauser follows `on_pauser_leave` (`Resume` reproduces today's
  release). The step clock is the control tick and the match tick is the world tick.

### 8.5 Lockstep re-host while paused

Every seat holds the ledger (it is derived from the frames). The re-host's `Resuming { in_ticks }` countdown
(spec 120 § 10.5, `resume_lead_ms`) brings the frame stream back; the match is **still paused** after it. The steps
the frame stream skipped during the election are not control ticks (they were never built), so they are not charged.
A pause countdown that the host loss interrupted restarts in full on the new host.

## 9. The networked Paused screen [NEW over REG]

The v0.7 screen setting (`pause_screen`: `default`, `none`, a `.ui.ron` template, or `PauseScreen::custom`) applies
unchanged; in a networked session the engine publishes a `PauseView` resource that every screen, default or custom,
reads:

```rust
pub struct PauseView {
    pub phase: PauseViewPhase,                  // Running, Settling, Paused, Countdown
    pub by: Option<PauserView>,                 // seat, name, roles, kind (direct, granted, voted, admin, loaded)
    pub countdown: Option<CountdownView>,       // kind, seconds_left (whole seconds for the big number), ticks_left
    pub my_rights: MyRights,                    // pause, resume, request_pause, request_resume, vote
    pub budgets: Vec<BudgetView>,               // per seat: name, pauses_left, seconds_left, exhausted
    pub time_left_s: Option<f32>,               // before the pauser's budget or the auto-resume timer ends this pause
    pub requests: Vec<RequestView>,             // open requests the local player can answer, and their own
    pub vote: Option<VoteView>,
    pub at_world_tick: u64,
}
```

The **default networked screen** adds to the v0.7 screen: "Paused by <name>" (with the role when the game names one),
a budget line for the local player ("2 pauses, 4:12 left"), a time-out warning from 60 s before the pauser's budget or
the timer ends this pause ("Resuming automatically in 0:58"), the countdown (a large number, "Resuming in 3"; a
timeout says "Pause time used up: resuming in 10"), Resume (shown when `my_rights.resume`), "Ask to resume" (when it
would be a request), and Quit to menu (leaves the session after a confirmation; the match goes on). A spectator sees a
read-only variant.

Requests while **running** are a non-modal prompt for the recipients ("<name> asks to pause" with Accept and Decline,
the expiry as a bar), on a UI layer that does not take gameplay input; the optional actions `PauseAccept` and
`PauseDecline` in the `Pause` context can answer it (unbound by default). The requester sees "Pause requested from
<names>" and the outcome. UI commands: `pause.resume`, `pause.request_resume`, `pause.accept`, `pause.decline`,
`pause.vote_yes`, `pause.vote_no`, `pause.quit_to_menu`.

Accessibility (as ADR-10104): Dialog role and heading; the countdown is a polite live region announced once a second;
an incoming request is an assertive announcement; every button is focusable with the gamepad. Strings in
`locales/{en,de,fr,es}/game_pause.ftl` (new keys), overridable by the game's localization. Events for game code:
`NetPauseEvent` (each `PauseEvent` with seat names resolved).

## 10. Sessions while paused [NEW over REG]

### 10.1 Late join

A player who joins while paused is admitted as usual. Its first state is a full state at `T` (spec 120 § 10.3 fresh
join). The server sends `Policy` and `PauseState` to every client at its accept, paused or not, and a client with
`NetPausePlugin` starts its prediction clock only once it holds a `PauseState` (the records travel on another stream
than the state, so their order is not guaranteed). A joiner of a paused match therefore starts settled and paused,
with its proxies at `T` and no input sent. Its seat's budget row is the seat's (fresh or the returning identity's, § 5.3). In lockstep the catch-up
(spec 120 § 7.4) carries the ledger with the state (§ 8.3), and the joiner's ledger digest must match at its first
vote.

### 10.2 Disconnect and the orphan rule

A disconnect does not end a pause. When the pauser leaves (or is interrupted past `interrupt_ms`), the seats allowed
to resume per `ResumeRights` still may (by default the host). When neither the pauser nor any seat allowed to resume
is connected for `orphan_resume_after_s` (60 s), the pause ends with the timeout countdown (`OrphanResumed`). The
pauser's budget keeps being charged while it is gone, up to its budget time-out, so leaving does not dodge the cost.

### 10.3 Reconnect and resume

A reconnect through the resume ticket (spec 120 § 10.3) keeps the `PeerId` and seat; the first frame after it is a
full state (baselines dropped) and `PauseState`. Its proxies show `T` from that state and its predicted entities are
reset to the server's state at `T`; their predictions restart from `T + 1` when the match resumes (the resume path
of spec 120 § 10.3 restarts the prediction clock). A client interrupted during a countdown takes the countdown it
receives (§ 7.5) or, if the countdown ended, rejoins the running match as any resumed client does.

### 10.4 Interruption versus pause

Interruption markers (`NetInterrupted`, `Absent` seats) and the "reconnecting" banner are independent of the pause;
the Paused screen shows interrupted players as "reconnecting" in its player list.

### 10.5 Host migration while paused

- **Replication games (N302/N303).** The journal sends a **control record** (`JournalControl { ctl_tick, ledger }`,
  § 17) to each successor on every ledger change and with every full state; the successor keeps the newest. A
  promotion (`JournalSuccessor::promote`, `Promotion` gains `pause: Option<PauseLedger>`) starts the new server at
  world tick `T` **paused**, with the ledger (`NetServer::start_at_tick(T + 1)`: the next tick it steps is `T + 1`,
  once the pause ends); `HandoffHost` sends `PauseState` to every resuming client before any
  `TICK` frame. The successor inherits the paused state and the tick. The control clock continues from the journaled
  control tick: the migration gap is not charged and is not a countdown. If the old host was the pauser, the orphan
  rule (§ 10.2) applies with the new host allowed to resume.
- **Lockstep (N301).** § 8.5.
- **Rule.** A migration never resumes a paused match, and a pause never blocks a migration. A countdown interrupted by
  a migration restarts in full on the successor. Saving is refused during the hand-off itself
  (`match_save_migrating`, spec 123 § 12).

## 11. Match saves while paused [NEW over spec 123]

### 11.1 Saving

Saving while paused is allowed and is the expected time to save (partner rule 7): the world is frozen at `T`, so the save
is the world after `T` with no tick-boundary wait. A save during a countdown is a save of the paused match (the
countdown is not stored). Every save, paused or running, records every seat's budget.

### 11.2 What the save stores (correction to spec 123 § 4.3 and § 4.4; inside match-save v1)

- `MatchSaveHeader::paused` becomes `Option<PauseRecord>` with
  `PauseRecord { kind: SavedPauseKind, by_seat: Option<MatchSeat>, by_name: String, at_world_tick: u64,
  paused_ticks: u64 }` (`SavedPauseKind`: `direct`, `granted`, `voted`, `admin`, `loaded`, `engine`).
- A new section **kind 7 `pause`** (optional in the container; written whenever the match has a policy): the fixed
  encoding `PauseSave::to_section_bytes` writes (`regia_rules` has no `postcard`; caps checked before allocation) of
  `PauseSave { policy_hash: u64, policy_source: u8, ctl_tick: u64, rows: Vec<BudgetRow>, identities:
  Vec<(Identity, BudgetRow)> }`, section version 1, body owned by `regia_rules::pause`. Open requests and votes are not
  saved.

Both are part of match-save v1, which work item v08-msave-format (spec 123 M1) builds: it reserves the section kind and the
header fields; the pause work items fill them (§ 20). No separate format row.

### 11.3 Loading

`LoadedStart` (per policy): `Paused` (default for networked sessions), `Countdown` (start with the resume countdown),
or `Running` (default for a local session). Under `Paused` the loaded match starts in a `Loaded` pause (uncharged) that
the host (or an admin) resumes with the resume countdown; the screen shows "Saved while paused by <name>" when the save
had a pause. The budget rows load from the `pause` section by seat and by identity (spec 123 § 7.5). A loaded match
continues the saved budgets: a seat that had used 3 pauses cannot pause again in the next session. A save whose
`policy_hash` differs from the policy now in force keeps the budget rows (counts and seconds are policy-independent)
and the screen names the change; `match.verify` reports it.

## 12. Input, chat and messages while paused [NEW over REG]

- **Input.** Gameplay contexts are reduced as in v0.7 (`Pause` + `Menu` + `keep_contexts`); a game keeps `Chat` (and,
  if it wants players to look around, a camera context, in which case it calls `SceneHold::set_follow_pause(false)`). Gameplay
  inputs are not sent while paused (§ 7.4) and are dropped by the server if they are (§ 7.2).
- **Messages.** `NetMessage` gains a defaulted associated const `WHILE_PAUSED: PausedDelivery` (`Deliver` or `Hold`;
  additive, like `CHANNEL` and `RATE_LIMIT`). Default `Hold` for game messages; engine control is always delivered;
  a game sets `Deliver` on its chat type. `Deliver` messages travel through the paused pump (§ 7.3) and are read in
  `Update`. `Hold` messages stay in the sender's outbox until the first fixed step after the resume, within the
  existing outbox caps (`MAX_RELIABLE_QUEUE`, `MAX_RELIABLE_QUEUE_BYTES`); a send past them fails as it does today.
- **Commands** (spec 120 § 6.2, RTS orders): `while_paused.commands: Refuse | Queue`. `Refuse` (default) answers
  `paused` in the server feedback; `Queue` keeps them, in arrival order per seat, and applies them at `T + 1` (planning
  during a pause; project question Q3). In lockstep, queued commands ride the first frame after the countdown.
- **Voice chat** keeps running (real-time transport; ADR-10105 exempts it).
- **Lobby hub chat** (`regia_net::lobby::hub`) is unaffected.
- **UI audio**: the `Ui` and `Music` buses play on (ADR-10105 exemptions), so the countdown can tick audibly.

## 13. Anti-abuse [NEW over REG]

```rust
pub struct AbuseLimits {
    /// Control inputs per seat: a token bucket of this many per second … Default 4.
    pub ctl_per_s: u8,
    /// … with this burst. Default 8. Over it: dropped, counted (`pause_rate_limited`).
    pub ctl_burst: u8,
    /// Drops in 10 s that count as a flood breach (spec 120 § 11.2's hostile-input policy). Default 64.
    pub breach_after: u16,
    /// The world runs at least this long after a resume (counted from entering `Running`, after the
    /// countdown) before a seat may pause again. Default 5.0. Host and admins included; `pause_too_soon`.
    /// A pause during a countdown is governed by `Countdowns::interruptible` instead.
    pub min_running_s: f32,
    /// After a declined or expired request, its requester waits this long. Default 10.0.
    pub request_cooldown_s: f32,
    /// After a failed vote, a new vote waits this long. Default 30.0.
    pub vote_cooldown_s: f32,
    /// Open requests at once. Default 8.
    pub max_open_requests: u8,
}
```

The client that never resumes is ended by, in order: its budget time-out (§ 5.3), the auto-resume timer, the resume
rights of the host and admins, the `anyone_after_s` rule, and the orphan rule (§ 10.2). Hostile peers: the issuer is
the connection's seat (never a message field); unknown request ids, answers from non-recipients and resumes without
the right are refused and change nothing; every control frame is decoded with caps checked before any allocation and
never panics (fuzz target, § 17). A seat that spams presses under a budget gains nothing: refused presses cost nothing
and change nothing.

## 14. Agent protocol [NEW over REG]

Book page `book/agents/net-pause.md` (and `game-pause.md` points to it), guide topic `net-pause`, `book/COVERAGE.md`
rows inside the method table, error codes on the page.

| Method | Params | Result |
|---|---|---|
| `game.pause` | `{}` | In a networked session: what the local player's key does: `{ outcome: "paused" \| "requested" \| "voted" \| "refused", request_id?, reason? }`; offline unchanged (ADR-10104) |
| `game.resume` | `{}` | Networked: `{ outcome: "countdown" \| "requested" \| "refused", ticks?, reason? }` |
| `game.pause_state` | `{}` | gains `network: { mode, authority, phase, at_world_tick, ctl_tick, by, kind, countdown, my_rights, requests, vote, settle: { settled, waited_ms } }` (null offline) |
| `game.pause_budgets` | `{ seat? }` | `{ policy: { max_pauses, max_total_s, exempt }, rows: [{ seat, name, pauses_used, pauses_left, seconds_used, seconds_left, exhausted }] }`: a partner game's budget read-out |
| `game.pause_policy` | `{}` | the resolved policy, its `source` and `hash`, the mode name |
| `game.pause_answer` | `{ request_id, accept }` | the ledger's verdict |
| `game.pause_vote` | `{ yes }` | the vote's state |
| `net.lockstep` | (existing) | gains `pause: { phase, step, ledger_digest }` (lockstep sessions) |
| `net.pause_inject` | `{ seat, ctl }` | test builds only (as `net.desync_inject`): inject a control input as a seat on the authority, for tests and soak runs; release builds refuse `pause_inject_disabled` |

Error codes (`F0002` with `data.reason`, lowercase): `pause_no_right`, `pause_budget_count`, `pause_budget_time`,
`pause_too_soon`, `pause_rate_limited`, `pause_policy_off`, `pause_policy_locked`, `pause_policy_mismatch`,
`pause_no_players`, `pause_no_recipient`, `pause_request_open`, `pause_request_cooldown`, `pause_requests_full`,
`pause_request_unknown`, `pause_not_recipient`, `pause_vote_none`, `pause_vote_cast`, `pause_resume_denied`,
`pause_not_paused`, `pause_already`, `pause_countdown_running`, `pause_countdown_locked`, `pause_migrating`, `pause_inject_disabled`, and `paused`
(a game command sent while paused under `while_paused.commands: Refuse`, § 12; `regia_net::pause::NET_REFUSAL_CODES`
lists the net layer's codes beside `PauseRefusal::CODES`); `networked_session` stays for apps without `NetPausePlugin`. F0018 during a render-out, as for `game.pause`.

User guide: `book/user-guide/multiplayer-pause.md` (setting a policy per mode, a partner game's preset as the worked example,
custom screens with `PauseView`, chat while paused).

## 15. Net-soak scenarios (`regia_net_soak`) [NEW]

Each runs on the in-process network in virtual time (seeded; no sleeps), in the nightly plan, and the first two in the
gate plan. `net.pause_inject` (or the harness's direct ledger hook) scripts the presses.

| Scenario | Shape | Bars (functions of `result.json`) |
|---|---|---|
| `pause-storm` | 16 clients on `bad-wifi`; every client presses Pause/Resume/Request at 10 per second with seeded jitter for 60 s; a partner game's policy | `pause_ledger_agree` (every client's ledger digest equals the server's after each `PauseState`), `pause_budget_exact` (charged pauses and ticks equal an offline replay of the accepted inputs), `pause_control_bytes_per_peer` <= 2 kB/s, the harness's six bars (no involuntary disconnects …) |
| `pause-cycle` | 16 clients on `mixed`; pause for 5-40 s every 30 s for 10 minutes (direct, granted, budget time-out) | `pause_world_identical` (world digest per world tick equals a never-paused reference fed the same per-tick inputs), `pause_settle_ms` p99 <= interpolation delay + RTT p99 + 2 ticks, `pause_resume_missing_inputs` (0 on good-wifi rows; on others no worse than the never-paused run), `pause_clock_backward` = 0, `pause_resyncs` equal to the never-paused run |
| `pause-never-resume` | the pauser goes silent while paused; then the pauser stays connected and never resumes | the orphan and budget time-outs fire at their control tick ± 0; the match resumes |
| `pause-join` | joins and resume-ticket reconnects during pauses and countdowns on `flappy` | every joiner settles on `T`; `reconnect_within_grace`; no joiner steps a tick the others did not |
| `pause-migrate` | listen host lost while paused, and during a countdown (N302/N303 journal) | the successor is paused at the same `T` with the same ledger digest; the countdown restarts in full; no tick lost |
| `lockstep-mix+pause` | the lockstep workload at 8 and 40 seats with presses and requests | frame-chain agreement, ledger in the vote, no desync verdict; the existing lockstep bars |

## 16. Acceptance (what the build changes prove)

Every row fails on the change's base and passes after. Inputs are scripted per seat and tick; no wall-clock checks.

1. **Policy and ledger** (a partner game's rules): with § 5.4's policy, a commander's fourth pause is refused
   (`pause_budget_count`); a commander with 9 minutes used gets a 1-minute pause, then `BudgetTimedOut` and a
   600-tick countdown at 60 Hz, while a player's resume gives 180; a wingman's press opens a request to the host and
   the commanders, the first accept pauses charged to the approver; a local session has no budget; the same control
   inputs in any arrival order per tick give the same digest; random control streams never break the invariants
   (property test).
2. **Server world, agreed tick**: a real `NetServer` with 4 clients on `good-wifi` and `bad-wifi`; a client's pause
   freezes the server after tick `T`; every client's proxies settle on the server's state at `T` and hold; no client
   samples or sends an input while paused and the server steps no tick past `T`; inputs for `T + 1 …` sent before
   the pause are stepped after it unchanged; a chat-type (`Deliver`) message flows while paused (read in `Update`) and
   a `Hold` message is sent after the resume; a 25 s pause disconnects nobody.
3. **Resume**: the countdown starts on every client within one RTT of the server; the world digest per tick matches a
   never-paused reference for 600 ticks after; good-wifi: no missing input at `T + 1 … T + 30`; no clock moves
   backward; `PredictionStats::resyncs` and `snaps` equal the reference's (the `timed` harness).
4. **Lockstep**: a pause stamped at step `S` freezes every seat's world on `S`; resume with `C` steps restarts every
   seat on `R + C`; a seat fed a corrupted ledger is caught by the vote; `MatchFlow`'s existing pause tests pass
   unchanged; the lockstep re-host while paused keeps the pause.
5. **Sessions**: late join and resume-ticket reconnect while paused start settled on `T`; the pauser leaving keeps the
   pause, the host may resume, the orphan rule fires at 60 s; a dedicated server with no human refuses a pause.
6. **Host migration**: a listen host lost while paused: the successor is paused at `T` with the same ledger digest, the
   clients resume to it paused, the gap is not charged.
7. **Screen**: the default networked screen shows the pauser's name, the countdown, the budget line and the request
   prompt (layout and accessibility tree checked; no golden needed); a custom screen reads `PauseView`.
8. **Match saves**: a save taken while paused records `paused` and every budget row; loaded, the match starts in a
   `Loaded` pause, the host resumes with the countdown, and the budgets continue (a seat with 3 pauses used is
   refused).
9. **Anti-abuse**: rate limit, cooldowns, too-soon, forged issuer and hostile frames refused with their codes; the
   fuzz target runs clean for its gate budget.
10. **Agent**: every method of § 14 answers and every error code is produced by a test.
11. **Soak**: the § 15 scenarios pass their bars; the gate plan's verdict table is unchanged elsewhere.

## 17. Wire 7 reservations (for v08-net-wire7-step, 8126)

`regia_net` moves to wire 7 once in v0.8 (8126). The pause needs these, which 8126 reserves and the pause work items fill
before the format batch 3 freeze (never a wire 8):

| Where | Id | Direction | Content |
|---|---|---|---|
| Replication runtime frame tag | `TAG_PAUSE = 10` (free: 1-4, 7, 9 in `runtime.rs`, 5-6 in `predict.rs`, 8 in `entropy.rs`) | both | The reliable-unordered class (`RUMSG`'s stream), so a stalled replication stream never holds a pause back and the frame never touches `NetNode::tick`; each `State` carries a sequence and a receiver keeps the newest. Records (`kind u8`): `0x01 State` (server: phase, pause, countdown, `at_world_tick`, `ctl_tick`, budget rows, open requests, vote, ledger digest), `0x02 Ctl` (client: one `PauseCtl` with a client sequence), `0x03 Refused` (server to the issuer: sequence, code), `0x04 Policy` (server, at join and match start: the resolved policy, source, hash, mode), `0x05 Roles` (server: the role table summary the screen needs). Reserved `0x06-0x0F` |
| Lockstep frame body | one presence bit after the membership section, before the `gap` bit | host to seats | A varint count of control records (`kind varint`, length, bytes): the host's stamped `PauseCtl` decisions for this step |
| Lockstep stream payload | `KIND_PAUSE_CTL = 0x16` (0x10-0x15, 0x20-0x22 and 0x30-0x34 are taken; 0x14 is the re-host roster) | both | Seat to host: control inputs; host to seat: refusals |
| Lockstep catch-up and repair state | an engine section after the game state in `KIND_CATCHUP`/`KIND_STATE_CHUNK` and the quorum repair transfer | host to seat | The ledger's bytes (§ 8.3) |
| Journal payload | a `control` record kind on the bulk stream | host to successor | `JournalControl { ctl_tick, ledger }` |

Caps: a `State` record at most 16 KiB (256 rows); a `Ctl` record at most 128 bytes; at most 16 control records a
lockstep frame. A fuzz target `net_pause_frames` covers every decoder above. The match save needs no wire field.

**Built (envelopes, wire 7, ADR-10449).** Every row above is reserved with its id, its caps
and a decoder; nothing acts on a record yet. `regia_net::pause_wire` holds `TAG_PAUSE` and `PauseFrame` (a `State`
body is capped at 16 KiB less 16 bytes, so the frame stays one bridge part); a well-formed frame is read and dropped at
either end. The lockstep frame body's control section and `KIND_PAUSE_CTL` carry `lockstep::ControlRecord`s (kind 1 the
pause, 2-15 reserved, at most 16 a frame, 128 bytes each); the catch-up head counts the engine sections' bytes
(`LockstepHost::catch_up_with_sections`, `LockstepSeat::take_engine_sections`; the quorum repair's transfer is a
catch-up). The journal control record is kind 0x46 (`migration::encode_journal_control`, `JournalSuccessor::control`).
The fuzz target is `net.pause_frames`.

**Built (the journal's control record, host side, ADR-16229).** `JournalHost::record_control(ctl_tick, ledger)` keeps
the newest record and sends it to each successor once, and again with every full state it starts (the first one, a
reseed and the periodic ones), since a full state clears the successor's copy. It travels after the appointment and
the full state's start, inside the successor's budget.

## 18. Formats (format batch 3)

| Format | Change | Lane |
|---|---|---|
| `rules-ron` 1 -> 2 | An optional `pause:` patch (the `PausePolicy` fields, all optional) on a rule set. Folds into the **same** v2 step as spec 123's `allow_save` (FORMAT-BATCH-3.md): whichever of v08-msave-server-world and v08-mpause-ledger lands second adds its fields to the v2 shape, with no second bump. Migrator: number only (v1 files have no `pause`) | v08-mpause-ledger (30) |
| match-save v1 | `PauseRecord` fields and the `pause` section kind 7 (§ 11.2), inside v1 before it freezes | reserved by v08-msave-format (20), filled by v08-mpause-sessions-soak (34) |
| net wire 7 | § 17 | reserved by 8126, filled by 31 and 32 |
| `Regia.toml` `[game.pause_policy]` | additive manifest keys; not a frozen format (ADR-10104 item 1, ADR-7070); `docs/formats/regia-toml-game.md` gains the table; `regia package` copies it with `[game]` | 30 |

## 19. Project questions (recommendations)

| # | Question | Recommendation |
|---|---|---|
| Q1 | A granted request: whose budget pays, the approver's or the requester's? | The approver's (`ChargeTo::Approver`): they used their right, and a partner game's wingmen have no budget to spend. A game can choose `Requester` |
| Q2 | Is the host exempt from the budget? | No (`exempt: []`): the host is a player and a partner game's rule is per player. Admin pauses on a dedicated server are uncharged |
| Q3 | Commands (RTS orders) while paused: refuse, or queue for `T + 1` (planning during a pause)? | Refuse by default; a partner game decides for Strategy (`while_paused.commands: Queue` is one line) |
| Q4 | Does the countdown count against the budget? | No. Only paused time does, so a partner game's "10 minutes" is 10 minutes of frozen game |
| Q5 | A loaded match: start paused for the host to resume (default), or start with the countdown? | Start paused: players arriving at different times all see the same frozen world |
| Q6 | Can a player pause during someone else's resume countdown? | Yes for a seat with the right and budget (a new, charged pause); never the seat whose budget just timed out |
| Q7 | Pause in competitive or ranked modes | The rule set's `pause` patch sets it (e.g. `rights: [Admin]` only, or `enabled: false`); the engine has no ranked notion |

## 20. Plan (v0.8 changes, item N)

Briefs: `queue/staged/v08/30-v08-mpause-ledger.job` to `34-v08-mpause-sessions-soak.job`. 31 and 32 run in parallel;
about 23 work hours (the plan's 15 predates a partner game's requests, budgets and countdown rules).

| Lane | Hours | Depends on | Builds |
|---|---|---|---|
| 30 `v08-mpause-ledger` | 4-5 | the v0.7.0 tag | § 5, § 6 in `regia_rules::pause`; `MatchFlow` delegation (§ 8.4); `.rules.ron` v2 `pause` patch; `Regia.toml` `[game.pause_policy]` and modes; acceptance row 1 |
| 31 `v08-mpause-server-world` | 5 | 30 and 8126 (wire 7) | § 7, § 10.1-10.4 basics, § 12 in `regia_net::pause` and `regia_framework::game_pause`; acceptance rows 2, 3 and the server-world part of 9 |
| 32 `v08-mpause-lockstep` | 4 | 30 and 8126 | § 8 (control records, `KIND_PAUSE_CTL`, vote fold, re-host while paused); acceptance row 4 |
| 33 `v08-mpause-screen-agent` | 4-5 | 31 | § 9, § 14, the book pages, the `net_game` sample's pause; acceptance rows 7, 10 |
| 34 `v08-mpause-sessions-soak` | 5 | 31, 32, v08-msave-format (20) and v08-msave-server-world (21; it needs N302/N303) | § 10 (orphan, migration), § 11, § 15; acceptance rows 5, 6, 8, 11 |

Format and wire rows must be in by Wed 12-16 (FORMAT-BATCH-3.md): 30's `rules-ron` fields, 20's reservation of the
match-save `pause` section, 31's and 32's wire-7 contents.

## 21. Provenance (for the build changes' `docs/provenance.md` rows)

| Element | Source | Lanes |
|---|---|---|
| Pausing a deterministic simulation by command in the shared input stream; every peer applies it on the same turn | M. Terrano and P. Bettner, "1500 Archers on a 28.8: Network Programming in Age of Empires and Beyond" (GDC 2001); G. Fiedler, "Deterministic Lockstep" (2014) | 30, 32 |
| Re-anchoring the client clock estimate after a gap from a filtered one-way delay | D. Mills et al., RFC 5905 (NTPv4) § 10 clock filter, as spec 120 § 9.1 already uses | 31 |
| Holding client prediction and interpolation across a server pause, keeping the inputs already sent ahead | G. Fiedler, "State Synchronization" (2015); Y. Bernier, "Latency Compensating Methods in Client/Server In-game Protocol Design and Optimization" (GDC 2001) | 31 |
| Token-bucket rate limiting of control messages | J. Turner, "New directions in communications (or which way to the information age?)", IEEE Communications Magazine 24(10), 1986 (the leaky/token bucket) | 31, 32 |
| Policy, budgets with either-first limits, request routing, countdown kinds, orphan rule, the paused pump | Regia's own design ([NEW]; this spec and ADR-10154) | 30, 31, 34 |

## 22. Corrections to existing specs (the build changes apply them)

- Spec 123 § 4.3 and § 4.4: the `PauseRecord` fields and the `pause` section of § 11.2 (work item 20 reserves them).
- Spec 123 § 12, row "Multiplayer pause": "the loaded match starts in a `Loaded` pause (spec 124 § 11.3)" replaces
  "starts paused with the same pauser".
- Spec 120 § 10.5: a pointer to § 10.5 here (a successor inherits a pause). Spec 120 § 13.3: the `game.pause_*`
  network fields and `net.pause_inject`.
- Spec 14 Part B (game pause): a pointer to this spec (done by this change).
- ADR-10104 item 5: networked sessions refuse the pause only when `NetPausePlugin` is not installed.

**Built (work item v08-mpause-server-world, ADR-11572).** `regia_net::pause`: the sans-IO `PauseAuthority` and
`PauseMirror`, the wire 7 `TAG_PAUSE` record bodies (`State`, `Ctl`, `Refused`, `Policy`, `Roles`) with caps checked
before allocation (fuzz target `net.pause_frames`, selector 7), the `NetPause` resource with `set_policy`, `set_mode`,
`set_roles`, `set_admins` and `view()`, `NetPauseEvent`, and the paused pump in `NetProcess::tick`
(`net_pause_before_tick`, `net_pause_paused_pump`, `net_pause_after_tick`), and `NetMessage::WHILE_PAUSED`
(`PausedDelivery`, default `Hold`, derive flag `#[net(deliver_while_paused)]`): `Deliver` messages go out and are applied
by the paused pump on the reliable-unordered class. ADR-11572 item 7 is built by ADR-11890 items 7-10 (below).
Also in ADR-11890: the client pump delivers only `Deliver` messages and moves neither `NetNode::tick` nor
`local_ticks`; match seats through `NetPause::bind_seat` and `set_auto_seat`; a dormant peer's paused messages are
held under the outbox bound; a client's `paused_commands` follows the policy; the mode name is cut to `MAX_MODE_BYTES`
bytes on both ends. Built since (ADR-11890 items 7-10): `NetPausePlugin` (control step in `FixedUpdate`, the pump in `Update` on
`RealTime`, at most 4 steps a frame), the `game_pause` glue (press to the authority, `PauseSource::Network`, the
screen's pauser and countdown, `SceneHold::set_follow_pause` once settled), the `InterpClock` hold
(`set_hold_at`; after the pause `rebase_after_hold` instead of `restart`, which would step the render time backward),
`ClockFilter::reanchor` (`NetClient::reanchor_clock`) and `clock_control` dropping margin records that span the pause.
