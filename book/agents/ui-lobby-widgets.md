# Lobby widgets: room, chat, join status (agents)

ADR-10308. Code: `regia_ui::game_widgets::{lobby_room, lobby_chat, join_status}`, driven by
`regia_framework::game_ui`. Guide topic: `agent.guide {"topic": "ui-lobby-widgets"}`. The lobby list beside them is on
the [Game widgets](ui-game-widgets.md) page.

Three replaceable widgets cover what a player sees between the server list and the match:

- `LobbyRoom`: the lobby this machine is in. Players with their team and ready flag, the local player's ready and
  switch-team buttons, and the host's controls: start match, close or open the lobby to joins, kick a player.
- `LobbyChat`: the lobby's text chat. A line list, a text field and a send button (Enter in the field also sends).
- `JoinStatus`: where a join is (searching, joining the lobby, waiting for the host, starting, connecting, the content
  handshake, loading, joining) with a cancel button. When a join fails it shows the failure screen: a title for the
  refusal, its code and side, the line to show the player, and for a content handshake refusal every item that
  differs (`pack:<name>`, `mod:<id>`) with what differs about it. Retry and back buttons sit under them.

Each widget is a plain component fed plain data, like the lobby list. Its buttons send a message (`LobbyRoomRequest`,
`LobbyChatRequest`, `JoinStatusRequest`). `regia_framework::game_ui` fills the widgets from `regia_net::Lobbies` and
the `NetSession` client, and acts on their requests, unless the widget is `manual`; a game with its own lobby service
sets `manual: true`, writes the fields and reads the messages itself. Spawn them from code (`spawn_lobby_room`,
`spawn_lobby_chat`, `spawn_join_status`) or place them in a `.ui.ron` file (v12, ADR-10499): `lobby_room((teams: [(id: 1,
name: "Red")], labels: (start: "Go")))`, `lobby_chat((max_lines: 20))`, `join_status((localized: true))`. The file holds
the words, the teams and the line count; the reads below return the same fields for both kinds.

Every button is focusable. A gamepad reaches all of it through the focus graph: the first d-pad press lands on the
room's ready button, or on cancel or retry in the join status; left and right walk a button row, up from the room's
buttons reaches each player's kick button, and South presses. The chat field takes text from the keyboard.

## Reading the widgets

The three methods only read, so they need just the `read` permission. Without `entity` each reads the widget with the
lowest entity bits; `ui.query` finds the others by node name (`lobby_room`, `lobby_chat`, `join_status`). To press a
button, use `ui.click` with its node name (below) or send gamepad input, then watch the reply with `play.wait_until`.

### `ui.lobby_room`

`ui.lobby_room { entity? }`

Reply: `{ entity, room: { id, name, detail, max_players, members: [{ id, name, team, ready, host, local }], is_host,
can_start, joinable, started } | null, teams: [{ id, name }], next_team, status, error, manual }`. `room` is `null`
while not in a lobby. `next_team` is the team the switch button moves the local player to. `status` is `idle`, `busy`
or `error`; `error` is the code of the last failed request: a lobby code (`not_owner`, `not_in_lobby`, ...), a launch
code (`net_not_running`, `no_transport`), or `kick_unsupported` when nothing can kick (below). Ids are strings.

```json
{"method": "ui.lobby_room", "params": {}}
```

Buttons: `lobby_room.ready`, `lobby_room.team`, `lobby_room.lock`, `lobby_room.start`, `lobby_room.leave`, and
`lobby_room.kick.<row>` per player row (only the host sees kick, start and lock; nobody can kick themselves).

### `ui.lobby_chat`

`ui.lobby_chat { entity? }`

Reply: `{ entity, lines: [{ from, text, local, system }], total, enabled, error, manual }`. `lines` are the drawn ones,
oldest first; `total` counts all the widget keeps. `enabled` is `false` while there is no chat channel (the driver
turns it off outside a lobby), and the widget then shows its "not available" line. `error` is the last send's code
(`chat_invalid`, `not_in_lobby`). Names and text are drawn literally: a player called `loc:menu-start` shows as that.

Buttons and fields: `lobby_chat.input` (a text field, at most 256 characters) and `lobby_chat.send`.

### `ui.lobby_join`

`ui.lobby_join { entity? }`

Reply: `{ entity, stage, step, steps, target, failure: { code, side, message, items: [{ item, status }] } | null,
manual }`. `stage` is one of `idle`, `searching`, `joining_lobby`, `in_lobby`, `starting`, `connecting`, `handshaking`,
`loading`, `joining`, `in_game`, `failed`; `step` is its place among `steps` (6), `null` when idle, in game or failed.
`failure.code` is the refusal's code (`content_mismatch`, `version_mismatch`, `protocol_mismatch`, `server_full`,
`bad_password`, ...), a lobby code (`lobby_full`, `lobby_not_found`), or `kicked` and `lost` when the lobby removed this
player. `side` is `client_older`, `server_older`, `content_differs` or `unordered` when the refusal says. For
`content_mismatch`, `items` lists every item the server's content handshake reported (at most 32).

```json
{"method": "ui.lobby_join", "params": {}}
```

Buttons: `join_status.cancel` (during a join), `join_status.retry` and `join_status.back` (on the failure screen).
Cancel disconnects a session client that is still connecting and leaves the lobby; retry joins the last lobby a widget
joined again; back clears the failure screen.

## What the driver does

`regia_framework::game_ui::LobbyRoomBridge` holds the choices: `team_key` (the member data key holding a player's team,
`team` by default), `teams` (the teams to offer; empty leaves each room's own), `kick` (a `fn(&mut World, u64) ->
Result<(), String>` that removes a member) and `chat_lines` (100). The lobby platforms behind `Lobbies` have no kick
call, so without a `kick` hook the host's kick reports `kick_unsupported`. "Start match" goes where
`LobbyListBridge::server` says, as the lobby list's launch does.

The join stage comes from the session client first (`connecting`, `handshaking`, `loading`, `joining`, `in_game`), then
the lobby (`starting` once the host published the session, else `in_lobby`), then a join a widget started
(`joining_lobby`), then matchmaking (`searching`). A refusal the session client receives after it got past
`disconnected` becomes the failure, read by `JoinFailure::from_refusal`.

## Localization

Each widget's words are in its labels (`LobbyRoomLabels`, `LobbyChatLabels`, `JoinStatusLabels`). A word that starts
with `loc:` is a localization key. `*Labels::localized()` uses the keys of `regia_ui::game_widgets::LOBBY_WIDGETS_FTL`,
the default US English Fluent source: add it to the game's bundle, or translate it.

## Errors

| Code | When |
|---|---|
| `no_game_widget` | The app, or the named node, has no such widget. |
| `bad_entity`, `unknown_entity` | `entity` is not entity bits, or names no entity. |

<!-- example-calls (ADR-12468) -->
## Example calls

One line per method, in the `method.name { params }` form of the guide (the `params` of a JSON-RPC call; on the command line, `regia agent call <method> '<params json>'`). The values are illustrative: the method's row above says what each param takes.

```json
ui.lobby_chat
```
