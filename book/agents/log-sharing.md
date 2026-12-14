# Log sharing with the Regia team (opt-in)

Regia keeps every log on the user's machine **unless the user says yes**. The question, asked once during setup, is:

> Send crash and error logs to the Regia team? (default: no)

No answer means no. Only Regia's own tools (the `regia` command and the editor) send, only on Linux, Windows and
macOS, and only Regia's own session logs and crash reports, scrubbed first. A game made with Regia never sends its
players' logs to the Regia team. What exactly is sent, and what never is:
[What Regia sends (only if you say yes)](../user-guide/log-sharing.md). Contract: spec 28 § 10, ADR-10631.

## Rules for assistants

1. Never answer the question for the user, and never turn sharing on because it would help you debug. Ask the
   question word for word, say the default is no, and record exactly what the user said.
2. Record the answer with `regia logs on` (yes) or `regia logs off` (no) in the user's terminal or yours. The
   setup flow labels this step **(Consent · log_sharing)**.
3. Before `regia logs send`, show the user `regia logs send --dry-run` (the file list and the manifest) and send
   with `--yes` only after they agree.
4. Do not document or set `REGIA_LOG_URL`; it exists for tests.

## Commands

```sh
regia logs status --json          # the setting, the install id's first 8 characters, the outbox
regia logs ask                    # asks on a terminal and saves the answer (no terminal: logs_needs_terminal)
regia logs on --tester octo-cat   # yes; --tester is the GitHub login the user chose to give (optional)
regia logs off                    # no; deletes the install id and every report still waiting
regia logs send --dry-run --json  # what one report would hold; sends nothing
regia logs send --summary "editor froze when saving" --yes
```

`regia logs send` builds one report whatever the setting (the user asked for it), lists every file with its size
and the manifest, asks `Send this report? [y/N]` on a terminal, and refuses without a terminal unless `--yes` is
given (`logs_send_needs_confirm`). `--no-doctor` leaves the `regia doctor --redact` text out. With `--json`, stdout is
one object: `{ok: true, sent, result: "sent"|"queued"|"dropped", outbox_sent, outbox_left, report}` or
`{ok: false, error: {code, message}}`. A report the relay cannot take now (HTTP 429, a 5xx, no network) waits in the
outbox and is retried on later editor launches with backoff (1, 5, 30 minutes, then hourly). Only HTTP 202 counts as
sent; 400, 413 and every other status (a proxy's 200 too) drop it and log why. Automatic reports (crash, stall,
unclean) leave the outbox only while sharing is on: if the setting reads off they stay queued, unsent, until sharing is
turned on again or `regia logs off` deletes the outbox. A `manual` report (this command, or a confirmed `logs.send`)
leaves whatever the setting.

`regia doctor` shows a `log sharing` row in its `host` section with the current setting. `regia new` asks the
question on a terminal when it was never answered; without a terminal it prints one line on stderr and asks nothing.

## Agent protocol

| Method | Tool | Permission | Does |
|---|---|---|---|
| `logs.sharing_status` | `log_sharing_status` | read | `{setting, answer, enabled, supported, install, tester, question, outbox}`; `setting` is `on`, `off`, `not_answered` (off) or `unsupported` |
| `logs.sharing_set` | `set_log_sharing` | review | `{enabled, user_answered: true, tester?, dry_run?}` saves the user's answer; off deletes the install id and the outbox |
| `logs.send` | `send_logs` | review | `{summary?, confirm?}`: without `confirm: true` only previews `{queued: false, preview}`; with it, queues the report and sends it on a background thread (`{queued: true, id, preview}`); poll `logs.sharing_status` for the outbox |

`review` is not in the default permission profile and a tool scope never holds it: by default an assistant cannot
turn sharing on or send a report through the protocol. It runs the `regia logs` commands the user sees instead, or
the user grants `review` in `.regia/agent.toml`.

Check what an answer would change without saving it (`dry_run`), then save the user's answer the same way
without `dry_run`:

```json
{ "method": "logs.sharing_set", "params": { "enabled": true, "user_answered": true, "dry_run": true } }
```

Preview a report (nothing is queued or sent without `confirm: true`):

```json
{ "method": "logs.send", "params": { "summary": "the editor froze while saving" } }
```

## Errors

| Code | Meaning | Fix |
|---|---|---|
| `logs_needs_user_answer` | `logs.sharing_set` without `user_answered: true` | Ask the user the question; pass their answer |
| `logs_bad_params` | `logs.sharing_set` without `enabled` | Pass `enabled: true` or `false` |
| `logs_bad_tester` | `tester` / `--tester` is not a GitHub login | Letters, digits and hyphens, at most 40 |
| `logs_unsupported_platform` | Android, iOS or another platform | Nothing is sent there; nothing to do |
| `logs_no_config_dir` | No user config folder is known | Set `HOME` (`APPDATA` on Windows) or `REGIA_CONFIG_DIR` |
| `logs_io` | The setting or the outbox could not be written | Check the config and data folders are writable |
| `logs_needs_terminal` | `regia logs ask` without a terminal | Ask the user yourself, then `regia logs on` or `off` |
| `logs_send_needs_confirm` | `regia logs send` without a terminal and without `--yes` | Show `--dry-run`, then `--yes` if the user agrees |

## Where the files are

- The answer: `<user config>/regia/log-sharing.txt` (`%APPDATA%\regia` on Windows, `$XDG_CONFIG_HOME/regia` or
  `~/.config/regia` elsewhere; `REGIA_CONFIG_DIR` overrides it). Read fail-closed: only `send_logs = yes` is on.
- The outbox: `<user data>/RegiaEngine/log-relay/outbox/` (at most 16 reports and 50 MB), and `sent.txt` (crash
  reports already sent) beside it.
- What a report reads: `<user data>/RegiaEngine/regia/logs` and `<user data>/RegiaEngine/regia-editor/logs`, files
  named like session logs (`YYYY-MM-DD_HH-MM-SS.log`) or crash reports (`crash-*.txt`) only.

<!-- example-calls (ADR-12468) -->
## Example calls

One line per method, in the `method.name { params }` form of the guide (the `params` of a JSON-RPC call; on the command line, `regia agent call <method> '<params json>'`). The values are illustrative: the method's row above says what each param takes.

```json
logs.sharing_status
```
