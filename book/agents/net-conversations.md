# Conversations over the network

`regia_framework::conversation::net` runs a [conversation](conversation.md) for a whole session: **the server runs
it, every peer presents it** (ADR-3243, spec 56 § 14). The server steps the conversation on the session tick and
evaluates every condition and event; each peer receives the current line (conversation, line id, speaker), the
server tick it starts at and the server's planned length, and shows the caption and plays the voice in its own
locale at that tick. A peer that joins, or walks into the audience, mid-line starts the line at the right offset.
The only thing a client sends is a pick. It needs the `net` feature of `regia` (and `client`, like every
conversation).

| Method | Permission | What it does |
|---|---|---|
| `net.conversation_state` | read | The server's runs and counters; this peer's runs, shown lines and counters. |

## Setting it up

<!-- ignore-reason: a fragment of a game's App and server setup; mode and the world come from the game -->
```rust,ignore
app.add_plugins((NetPlugin { mode }, ConversationPlugin, NetConversationPlugin));
// On the server:
let library = world.resource::<ConversationLibrary>().clone();
let run = world.resource_mut::<NetConversations>().start(&library, NetConversationStart::new("gate"))?;
// On any peer, after NetConversationChoiceOffered { can_choose: true, .. }:
world.resource_mut::<NetConversationClient>().pick(run, 1)?;
```

Add `NetConversationPlugin` on **every** process of a session, in the same order relative to other net messages:
it registers `NetConversationMessage` and `ConversationPick`, which are part of the protocol hash. A game that does
not add it keeps its hash. The host of a listen server (or an offline game) presents and picks through the same
`NetConversationClient` as a remote peer; it is `PeerId::SERVER` (0) in member lists.

## Timing

A line starts `lead_ticks` (default 6) after the server reaches it, so the message is there first. Each line lasts
the server's planned length (its clip in the server's locale, else the authored or estimated length), and every
peer shows it for that long, whatever its own locale. A peer later than the start tick (a slow link, a late
joiner) starts the caption that far in the past and seeks the voice through the `VoicePlayer` capability contract
(`VoicePlayer::supports_seek` and `VoicePlayer::play_from`, ADR-16590): both the engine audio path
(`AudioVoicePlayer`) and any seek-capable `ConversationVoice` override seek to `offset_us` (returning
`VoiceSeekResult::PastEnd` without starting when `offset_us` is at or past the clip's end), while a non-seeking
`ConversationVoice` override returns `VoiceSeekResult::Unsupported` without restarting the clip from 0 (recorded on
`NetConversationClient::last_voice_seek` and `voice_seek_unsupported`). A line that ended before a peer could show it
is counted in `lines_missed`.

## Choices

Per run (`ChoiceRules`):

| Policy | Who picks | Ends |
|---|---|---|
| `initiator` | the initiating player (the host when none is given and the process has local players); anyone in the audience once the initiator leaves it | the pick, or `timeout_ticks` |
| `first_pick` | any participant | the first valid pick, or `timeout_ticks` |
| `vote` | every participant (a later vote replaces an earlier one) | an option with more than half of the participants' votes (`majority`), everyone voted (`all_voted`), or `timeout_ticks` (default 600: `timeout`) |

Ties (and a timeout without a pick) follow the tie rule: `lowest_index`, `initiator` (the initiator's vote if it is
among the tied), or `seeded` (a draw from `seed`, run and choice: the same on every run). A disconnected peer or one
that leaves the audience loses its vote and no longer counts, so a vote never waits for it; a choice nobody can pick
is decided on the next tick (`no_choosers`). Options whose condition is false are hidden as in single player, or offered
disabled with `show_disabled`.

## Audience

`Audience::All`, `Radius { center, radius }` (a position from `set_peer_position`, else the peer's relevance
viewpoints; a member leaves at 1.1 × radius; the listen-server host needs a position set for `PeerId::SERVER`), `Peers(list)`, or `Relevant { anchor }` (the peers whose relevance holds
the anchor entity, such as the speaking NPC). A peer entering gets the run so far (`catch_ups`); a connected peer
leaving gets `End { left_audience }`.

## `net.conversation_state`

```json
{ "method": "net.conversation_state", "params": { "history": 8 } }
```

| Param | Type | Meaning |
|---|---|---|
| `history` | integer 0..256 | Shown lines to list, newest last (default 16). |

The answer: `mode`; `server` (on a server, else null): `config.lead_ticks`, `runs` (each `run`, `conversation`,
`state` = `running` / `line` / `choice` / `done`, `policy`, `tie`, `initiator`, `audience`, `members`, `line` with
`seq`, `line`, `speaker`, `start_tick`, `end_tick`, `planned_us`, and `choice` with `options` (`index`, `text`,
`enabled`, `votes`), `start_tick`, `deadline_tick`, `voters`, `eligible`) and `stats`; `client`: `est_tick` (this
peer's estimate of the server tick), `runs`, `history` (`run`, `seq`, `line`, `speaker`, `start_tick`,
`presented_tick`, `offset_us`), `last_refusal`, `last_voice_seek`, `voice_seeks` and `stats`.
`last_voice_seek` is null until playback is attempted. It then contains `run`, `clip`, `offset_us`,
and `outcome` (`started`, `unsupported`, `past_end`, or `failed`). The `voice_seeks` counters
track the three outcomes that skip playback.

Verify a shared conversation by calling it on two processes: their `history` entries have the same `line` and
`start_tick`, and `presented_tick` equals `start_tick` unless the peer joined late (then `offset_us` =
(`presented_tick` − `start_tick`) × tick length).

### Refused picks

Counted in `server.stats.refused` by code, and sent back to the picker (`client.last_refusal.reason`):

| Code | Meaning |
|---|---|
| `pick_unknown_run` | No run with that id (also after the last run ended). |
| `pick_no_choice` | The run is not waiting for that choice. |
| `pick_stale_choice` | The pick names a choice already decided. |
| `pick_not_participant` | The sender is not in the run's audience. |
| `pick_not_allowed` | The policy does not let the sender pick (not the initiator). |
| `pick_option_out_of_range` | The option index is not one of the offered options (a forged index). |
| `pick_option_disabled` | The option is offered disabled. |
| `pick_too_early` | The choice has not started yet (a pick before its start tick). |

### Errors

| Code | Meaning |
|---|---|
| `F0003` / `net_conversation_not_installed` | `NetConversationPlugin` is not in this app. |
| `F0002` | `history` out of range. |

## Tests

`crates/regia_framework/tests/net_conversation.rs` runs a server and clients over the in-memory transport at fixed
ticks: two clients see the same line sequence at the same ticks; a late joiner starts mid-line at the right offset;
the initiator's pick wins and another player's is refused; a vote resolves by majority, by everyone voting and by
timeout with each tie rule; forged and disabled options are refused and counted; a server condition branches the
same for all clients; a disconnect during a vote does not stall it; the plugin off leaves the protocol hash
unchanged; a pick after the last run ended is answered; a stalled server does not make a client skip a line.
`tests/net_conversation_fuzz.rs` fuzzes both messages.
