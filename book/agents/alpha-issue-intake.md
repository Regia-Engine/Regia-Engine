# Alpha issue intake (agents)

When an alpha tester asks an agent to report a problem, the agent gathers the same report a person
would write by hand on [Reporting a problem during the alpha](../user-guide/alpha-issue-intake.md):
the engine version, the machine, the steps, and the files Regia wrote. It then drafts the issue for
the tester to read and post. The agent never posts the issue itself and never sends logs without
the tester's yes.

The tracker is the issue list of the public repository,
<https://github.com/Regia-Engine/Regia-Engine/issues>. Security problems go to
<https://github.com/Regia-Engine/Regia-Engine/security/advisories/new> instead, never to a public
issue; when that form is not turned on yet, the tester emails the contact address in the
[security policy](../user-guide/security.md).

## Gather the report

1. **Identify the engine and the machine** (command line from the project folder, JSON on stdout):

   ```sh
   regia --version
   regia engine info --json --project .
   regia doctor --json --redact
   ```

   Run `regia engine info` from the project folder (`--project .`), so the project path is not
   printed in full. Always pass `--redact` to `regia doctor` for a report: it hides the home path,
   the user name and GPU ids. Unredacted output stays on the machine. `regia engine info` has no
   `--redact`, and its `project.pin.sources` and `project.pin.sites[].source` hold the absolute engine folder
   under the tester's home: replace the home folder with `~` in that output before it goes into the
   draft.

2. **Find the files** with the agent connection to the running game or editor:

   | Method | What it gives the report |
   |---|---|
   | `platform.paths` | the host folders: `logs`, `crash_reports` and `feedback`, so the tester knows where the files are |
   | `diagnostics.crash_reports` | the pending `crash-*.txt` panic reports (`{ "name": … }` reads one) |
   | `feedback.list` | the feedback and crash bundles, with size, time and category |
   | `feedback.capture` | a new bundle of the current state (`{ "category": "bug", "note": "…", "screenshot": true }`) when the problem is on screen now |
   | `editor.crash_reports`, `editor.crash_report_read` | the editor's own crash reports, when the editor is the program that crashed |

   ```json
   { "jsonrpc": "2.0", "id": 1, "method": "platform.paths" }
   { "jsonrpc": "2.0", "id": 2, "method": "feedback.list", "params": {} }
   { "jsonrpc": "2.0", "id": 3, "method": "diagnostics.crash_reports", "params": {} }
   ```

   Pick the files whose times match the run that went wrong. See
   [Feedback bundles](feedback.md), [Crash reports](crash-reports.md) and
   [Editor crash reports](editor-crash-reports.md) for every field.

3. **Draft the issue** with the template on the tester page: Severity, Platform, the engine
   version, Steps to reproduce, Expected, Actual, how often, and the list of attachments. Write
   the steps from what the tester did, starting from `regia new` or the smallest project that still
   shows the problem.

4. **Check the draft before the tester posts it.** Read every line and every attached text file
   for what the tester page's "Do not send" list names: credentials, the agent token or other
   files from `.regia/`, email addresses, real names, home paths with a user name (`regia engine
   info` prints the engine folder unredacted; replace the home folder in it with `~`), and project
   files the tester may not share. Bundles and crash reports are scrubbed when they are written,
   but a note, a pasted log or pasted `regia engine info` output is not.

5. **Hand over.** Show the tester the draft and the file list, and let them post it. A report that
   must stay private goes to the security-advisory form above, or, for Regia's own logs, through
   `regia logs send` after the tester has seen `regia logs send --dry-run` (or `logs.send` without
   `confirm` for a preview); see [Log sharing (agents)](log-sharing.md).

## Rules

- No account is created and no credential is asked for: the tester posts from their own GitHub
  account.
- Nothing leaves the machine unless the tester says yes to that exact file list.
- `feedback.capture` writes a local file only; the engine uploads nothing.
