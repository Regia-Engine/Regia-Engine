# Lobby hub fan-out and request policy (agents)

A release hub serves hundreds of players who only open the server list. Three things keep that cheap
(partner requests R60, R61, R75; ADR-11065):

- **Browsers that leave, or never join.** `HubLobbyBackend::close` (and dropping the backend, and
  `HubLobbyBackend::goodbye` for a shared one) sends the goodbye, so the hub drops the session, its
  presence row and its lobby seat at once instead of after the idle timeout. A server list that does
  not need a session uses `HubLobbyBackend::list_once` (blocking, off the frame thread) or drives a
  `HubListOnce` on its own clock: one sealed `ListOnce` request instead of a `Hello`, answered with
  the lobby cards and a done marker; the hub allocates no session and no presence row, answers from
  one snapshot per directory generation shared by every list, and drops the link
  `LIST_ONCE_LINGER_MS` (2 s) after the answer if the client did not say goodbye. A `ListOnce` sent
  on a link that already holds a session (after `Hello`) is answered on that session's directory
  stream instead: a fresh snapshot (with presence rows when the session sees presence) and the done
  marker, and the session keeps its link, presence row and lobby seat (ADR-11881). A link that lists
  once and then says `Hello` becomes a session and no longer lingers.
- **Fan-out that does not grow with every session.** `HubSettings::presence` =
  `PresencePolicy::OnRequest` sends presence rows only to sessions that asked
  (`HubClientConfig::watch_presence`, `HubLobbyBackend::watch_presence`): presence-only changes (a
  session connecting or disconnecting, presence updates, or joining/leaving an unlisted lobby) cost
  one presence delta per watcher, and a browser's snapshot holds lobby cards only. Joining or
  leaving a listed lobby updates its card's `member_count` (or owner/existence), so it moves the
  directory generation and sends every session a cards-only directory delta. `HubSettings::flush_ms`
  batches directory changes (including listed-lobby member-count changes): a flush runs at most once
  per interval, and the changes inside it go out as one delta per session (a `List` is still answered
  at once). Sessions at the same cursor share one build of their pages. The request gate
  (`AdmitGate`) sweeps its address table at most once per `GATE_SWEEP_MS` (250 ms) instead of twice
  per request.
- **A request policy before publication.** `HubHost::set_request_policy` (or
  `HubServer::set_request_policy`) installs a `HubRequestPolicy` (a closure works, or the ready
  `GameProtocolPolicy`). The core calls it for `Create` (every creation path: a listen lobby, a
  dedicated server's own lobby and a player's delegated lobby), `SetData`, `SetServer`, `SetMemberData`,
  `Join`, `List`, `ListOnce`, `Offer` and `AskReach`, after the address and identity gate and its own
  checks and before anything changes, with the proposed merged data for writes. A refusal leaves the
  room as it was: nothing reaches a directory snapshot or delta, a room event or a reach plan. The
  view never shows an invite token, a reach ticket, a join code or a candidate address.
- **Handles and chat through the same policy.** The policy also sees `HubRequestView::Handle` at Hello
  (the cleaned handle, with the proved key and no session, for new sessions and reconnects) and
  `HubRequestView::Chat` for every global and lobby chat line (the room for a lobby line, `None` for
  global chat). A refused handle answers the Hello with the policy's code, so a `HubHost` client ends in
  `HubLinkState::Ended(code)`. Handles are allowed or refused, never rewritten. Chat is checked after the
  hub's own length, membership, mute and rate checks and before anything changes: a refused line uses no
  rate allowance and leaves no history. `HubRequestPolicy::check_chat` may return `Ok(Some(text))` to
  rewrite a line; the rewrite is trimmed and checked like the original (else `hub_chat_invalid`), and
  history and every recipient, the sender included, get the rewritten text. Both refusals count under
  `request_policy.refused`. A policy whose catch-all arm refuses now also refuses Hello and chat: give it
  arms that allow `Handle` and `Chat` (ADR-14494).

`lobby.hub_load` reports all three.

## Method

| Method | Params | Result |
|---|---|---|
| `lobby.hub_load` | `hub` (optional label) | `{ hubs: [ load report ] }` |

Read-only. A report is what `HubHost::publish(label, state)` stored (the same reports as
`lobby.hub_status`).

One load report:

| Field | Meaning |
|---|---|
| `label` | The report's label. |
| `sessions` | Hub sessions. |
| `presence.policy` | `all` (every session gets presence rows, the default) or `on_request`. |
| `presence.watchers` | Sessions that get presence rows. |
| `flush.interval_ms` | `HubSettings::flush_ms` (0: every update). |
| `flush.flushes` | Directory flushes run. |
| `flush.session_updates`, `flush.snapshots` | Session directory updates those flushes queued, and how many were snapshots. |
| `list_once` | `ListOnce` requests answered (session-free, and on a link that holds a session). |
| `goodbyes` | Sessions that ended with the client's goodbye. |
| `gate.addresses`, `gate.sweeps` | Addresses the request gate tracks, and sweeps of its table. |
| `request_policy.name` | The policy's name (`game_protocol` for `GameProtocolPolicy`, `custom` by default), or `null`. |
| `request_policy.refused` | Refusals by the policy, by its own code. |

```json
{ "method": "lobby.hub_load", "params": {} }
{ "method": "lobby.hub_load", "params": { "hub": "hub" } }
```

## Errors

| Code | When |
|---|---|
| `hub_bad_params` | Params are not an object, carry a key other than `hub`, or `hub` is not a non-empty string. |
| `hub_unknown` | No report has that label; `lobby.hub_status` with `{}` lists them. |

## Hub codes

| Code | Meaning |
|---|---|
| `hub_policy_refused` | The request policy refused with a code that is not a valid code (empty, over 64 bytes, not lowercase ASCII, digits and `_`, or starting with `hub_`). |
| `hub_policy_failed` | The request policy panicked (where panics unwind); the request is refused and the hub keeps serving. |
| `hub_list_once_used` | A second `ListOnce` on one link after one was already answered (a rate-limited or policy-refused `ListOnce` does not consume the slot). |
| `hub_timeout` | A session-free list got no answer in time (a hub older than v0.8.1 drops `ListOnce` as an unknown request). |
| `hub_closed` | The link state after `close` or `goodbye` (`HubLinkState::Ended`). |

A policy's own codes (`GameProtocolPolicy`: `protocol_mismatch` for a missing, malformed, deleted or
disallowed protocol, `listing_text_invalid` for a value the text check refused, `game_not_allowed`
for another game's lobby while `other_games` is off) reach the client in the `Reply` of a `Create`,
`Join`, `List` or `ListOnce`, and as `Refused` for the other requests; `HubLobbyBackend::last_error`
and `HubError::sent_code` give them as sent. A join refused by the policy is only answered with the
policy's code after the lobby's own visibility checks, so it never tells an outsider a private lobby
exists.

## Verify

`cargo test -p regia_net --test hub_partner_requests` (close and drop end the session at once;
`ListOnce` makes no session and no presence row, is once answered per link while rate-limited or
policy-refused attempts can retry on the same link, and a silent answered link goes after the linger;
a `ListOnce` on a session's link keeps the session, its seat and a mirroring client's presence rows,
and a `Hello` after a session-free `ListOnce` cancels the linger;
presence on request costs per watcher for presence-only churn — including unlisted-lobby joins and
leaves — while listed-lobby joins and leaves send cards-only directory deltas with updated
`member_count`; the flush interval batches 10 changes into one update for 500 browsers; the policy
refuses old, missing, other-game and bad-text listings and downgrades before publication, never
reveals a private lobby, never sees a ticket or token, and 4,000 hostile requests never publish a
refused state). `cargo test -p regia_agent
--test lobby_hub_load` reads the counters through the agent protocol. `cargo test -p regia_net --test
hub_policy_dedicated` covers the dedicated-server hub: the policy refuses a dedicated server's own lobby
and a delegated lobby before either is listed or assigned, checks a server's offer and a listen confirm,
and a session that moves to wire 2 gets its snapshot at the next flush. The fuzz target
`net.lobby_hub_policy` runs hostile request sequences against a hub with a policy
([Fuzzing](fuzzing.md)). `taskset -c 0 cargo test -p regia_net --test hub_partner_requests -- --ignored
--nocapture` prints the 500, 1,000 and 2,000-browser fan-out measurement on one CPU.
`cargo test -p regia_net --test hub_text_policy` covers handles and chat: a refused handle fails the
Hello with the policy's code (also through `HubHost`), a rewritten chat line reaches the other members
as rewritten, a refused line costs no rate allowance, a rewrite that fails the hub's text checks is
`hub_chat_invalid`, and `GameProtocolPolicy` allows every handle and line.

See also [Lobby hub status (agents)](net-lobby-hub.md) and
[Lobby hub process (agents)](net-lobby-hub-binary.md).
