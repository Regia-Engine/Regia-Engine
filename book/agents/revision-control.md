# Revision control

ADR-7837. Code: `regia_editor::vcs` (`git` driver, `VcsStatus` cache, `panel`, `agent`). Spec: the v0.6
editor addendum § 18.1-18.2 (spec 19).

The editor drives **git** through its own command-line program. Every call is an argument vector (never a
shell string), runs in the repository's top directory with `GIT_TERMINAL_PROMPT=0`, and handles no
credentials: git's own configuration (identity, hooks, signing) applies as it does in a terminal. The
program is `git` from `PATH`, or the preference `vcs.git_command` (a path or a name; only the owner sets
it: `editor.prefs_set` refuses it with `pref_owner_only`). Other systems are out of scope for v0.6; the
`RevisionControl` trait leaves room for them. A project that is not in a git work tree shows
**No revision control**: no badges, and every method below except `editor.vcs_status` and
`editor.vcs_setup` answers `no_revision_control`. Setup, below, gives it revision control in one step.

Paths in and out are **project-relative**, `/`-separated (`assets/props/crate.mesh.ron`). A project that
is a subdirectory of a larger repository sees only its own files, with its own paths.

## Setting up revision control

ADR-13415. A project without revision control gets it in one step: **Set up revision control** in the
Revision Control window's no-repository state, the **Set up revision control (git)** option of the project
browser's New project, `editor.vcs_setup`, or `editor.new_project { revision_control: true }`. Setup:

1. runs `git init` in the project directory (refused with `already_set_up` when the project is already
   inside a git work tree, including a larger repository);
2. writes the author name and email, when given, into the new repository's own configuration (the window's
   optional **Author name** and **Author email** fields; both or neither);
3. appends the missing ignore rules to `.gitignore`: `/target`, `/.regia` (per-user editor state),
   `/build` and `/dist`;
4. appends a git LFS line for each binary source and cooked format to `.gitattributes`, for example
   `*.png filter=lfs diff=lfs merge=lfs -text lockable`: images, models, audio, video, fonts and the
   engine's binary cooked, baked and recorded formats, all of them **lockable** (File locks, below);
5. enables git LFS for the repository when it is installed (`lfs` in the answer; without it the files are
   ordinary blobs, still marked binary and lockable);
6. stages everything that is not ignored and makes the first commit, "Set up revision control".

Existing `.gitignore` and `.gitattributes` lines are kept; only the missing ones are added (`ignore_added`,
`attributes_added`). When the first commit fails (most often `no_identity`: git has no user name and email
and none was given), the new repository is removed again so setup can run once more. The status is clean
afterwards. From New project, a setup failure is a line in the project's warning and the project stays open.

## Where the state shows

- **Content Browser**: a list row ends with the path's letter in brackets, a tile shows it in its top-left
  corner (theme colors; the letter is always there, so color is never the only cue). The row menu's
  **Show history** opens the file's history in the Revision Control window.
- **Outliner**: a level row under the search box names the open level file and its letter (`·` when clean).
- **Status bar**: `⎇ <branch> · N changed` (or `clean`, or `No revision control`); a click opens the window.

| Letter | State | Meaning |
|---|---|---|
| `M` | `modified` | changed since the last commit (staged or not) |
| `A` | `added` | new and staged |
| `D` | `deleted` | deleted (staged or not) |
| `R` | `renamed` | renamed or copied (staged) |
| `?` | `untracked` | not tracked |
| `!` | `conflicted` | a merge conflict |
| `I` | `ignored` | matched by an ignore rule (a directory badges everything inside it) |

The badges come from a cache (`VcsStatus`). A background `git status --porcelain=v2` runs only when a change
notification moves its key: the project, the Content Browser's index generation, the asset watcher's reload
and error counts, the open level's path and saved state (a save makes the level clean, so a saved edit
shows `M` at once), or an explicit refresh (the window opening, its Refresh button). Idle frames start no
git process; `editor.vcs_status` reports `polls_started` and `polls_finished`. Every method below, and every
panel operation, refreshes the cache synchronously when it is done.

## The Revision Control window

View ▸ Revision Control, the palette command `view.toggle_revision_control`, or the status bar slot.

- **Branch** picker: choosing another branch switches to it; refused with `dirty_tree` while tracked files
  have staged or unstaged changes (untracked files travel with the switch). **New branch** + **Create
  branch** creates one at `HEAD` and switches to it.
- **Other branch** picker with **Merge into current…** and **Delete branch…**; each asks first.
  Merge brings the other branch into the current one (a fast-forward when the current branch has no
  commits of its own, else a merge commit); it is refused with `dirty_tree` while tracked files have
  changes, and a merge that stops on conflicts is undone (`merge --abort`) and answers `merge_conflicts`
  with the conflicted paths, leaving the branch as it was. Delete refuses the current branch; a branch
  whose commits are not in the current one asks again (**Delete anyway**, `force: true`) because its
  commits are lost. The open level reloads when a merge changed its file.
- **Changes** tab: the **Staged** list (index against `HEAD`) with **Unstage**, and the **Changes** list
  (working tree: changed, deleted, untracked and conflicted files) with **Stage** and **Discard…**. Each row
  has a checkbox named by its path (the buttons act on the checked rows), its letter, and **Diff**.
  Discard asks first: it drops the unstaged changes (tracked files return to their staged or committed
  contents) and deletes untracked files; it cannot be undone and is not on the undo stack.
- **Diff**: a unified text diff (`+` lines in the theme's ok color, `-` lines in its error color) for text
  files; for binary files the sizes before and after. A RON asset or graph shows the structural,
  side by side diff of the asset diff window (`editor.asset_diff` returns the same changes) by default: a
  Staged row compares `HEAD` with the index, a Changes row compares the index with the working tree. The
  **Structural** and **Text** toggles beside the file name switch between it and the unified text. A RON
  asset missing on one side (added, deleted, untracked) or not valid RON shows the text with a note saying why
  there is no structural view.
- **The hooks other panels read.** Each answer of the status poll fills, once and without another git call:
  the status bar slot's text (`editor.status_bar` reports it as `revision: { label, tooltip }`, for example
  `main · 2 changed`), the revision line of the Content Browser's asset tooltip and `editor.asset_details`
  (`modified`, `untracked`, ...; `unchanged` for a path git does not list; `not tracked` without revision
  control) and the Outliner's Revision column.
- **Commit message** and **Commit**: the staged assets are validated first (below); then git commits the
  staged changes with the message (through stdin, so any length and any characters).
- **Amend last commit…** asks first, then replaces the last commit with one holding its changes plus the
  staged ones, validated as a commit is. A message in the field replaces the old message; an empty field
  keeps it. Amending rewrites history: do not amend a commit others already have.
- **History** tab: the project's log, or one file's (following renames) after Show history; **All
  history** goes back to the project's. Columns: short id, date, author, summary.
- **Stashes** tab: **Stash message** (optional) and **Stash changes** set the project's uncommitted
  changes aside, new (untracked) files included, and return its files to the last commit. Each entry (0 is
  the newest) has **Apply**, which brings its changes back and keeps it listed (refused with `dirty_tree`
  while tracked files have changes; conflicts answer `merge_conflicts`), and **Drop…**, which asks first
  and deletes it. After a stash or an apply the open level reloads when its file changed; a level with
  unsaved edits asks first (the asset watcher's reload prompt). Git can restore tracked files before an
  untracked-file collision makes an apply fail with `git_failed`; this partial apply also refreshes the
  editor and asks before replacing unsaved level edits. The colliding file and stash entry stay.

Keyboard: every control is a focusable widget (Tab / Shift+Tab, Space or Enter presses, the picker opens
with Space); the text fields are named by their labels. The window scales with `appearance.ui_scale`.

### Validation before commit

Commit (the window's button and `editor.vcs_commit`) runs the project's asset validators
(`config/validation.ron`, as the Content Browser's Validate does) on the staged files that are assets of
the loaded registry (deletions are skipped). An error refuses the commit with `validation_failed` and hands
the report to the Problems panel; warnings refuse it with `validation_warnings` until the window's **Commit
anyway** (or `allow_warnings: true`). A refused commit shows an **Open Problems** button under the result
line (and beside **Commit anyway**) that brings the Problems tab forward; it goes away with the next
operation (KI-ED-062, ADR-10192). With no registry loaded nothing is validated and `validated` is empty.
git's own hooks still run after that, as configured.

## Methods

| Method | Params | Answers |
|---|---|---|
| `editor.vcs_status` | — | `{ state, system, branch, detached, head, files: [{ path, orig_path, state, staged, unstaged }], staged: [path], unstaged: [path], changed, polls_started, polls_finished, error }`; `state` is `ready`, `no_project`, `no_revision_control` or `unavailable` (then `error: { code, message }`) |
| `editor.vcs_stage` | `paths` | `{ staged, unstaged }` after staging (new, changed and deleted files alike) |
| `editor.vcs_unstage` | `paths` | `{ staged, unstaged }`; the working-tree changes stay |
| `editor.vcs_discard` | `paths`, `confirm: true` | `{ discarded, staged, unstaged }` |
| `editor.vcs_commit` | `message`, `paths?` (staged first), `allow_warnings?` | `{ commit, validated, warnings }` |
| `editor.vcs_diff` | `path`, `staged?` | `{ path, staged, kind, text, old_size, new_size, truncated }`; `kind` is `text`, `binary` or `unchanged`; an untracked file is all `+` lines; text over 512 KiB is cut (`truncated`) |
| `editor.vcs_log` | `path?`, `limit?` (default 100, at most 500), `open?` | `{ path, entries: [{ id, author, email, date, summary }] }`, newest first; `open: true` also shows it in the window's History tab |
| `editor.vcs_branch` | `action` (`list`, `switch`, `create`, `delete`, `merge`), `name?`, `switch?` (create; default true), `confirm?` (delete and merge need `true`), `force?` (delete an unmerged branch) | `{ current, branches, merge? }`; `merge: { head, up_to_date, fast_forward }` after a merge |
| `editor.vcs_setup` | `author_name?`, `author_email?` (both or neither) | `{ root, ignore_added, attributes_added, lfs, commit, committed }` |
| `editor.vcs_amend` | `message?` (default: keep the old one), `paths?` (staged first), `allow_warnings?`, `confirm: true` | `{ commit, validated, warnings }` |
| `editor.vcs_stash` | `action` (`list`, `push`, `apply`, `drop`), `message?` (push), `index?` (apply, drop), `confirm?` (drop needs `true`) | `{ stashes: [{ index, id, message, date }], entry? }`; `entry` is the new entry after a push and the applied or dropped one |
| `editor.vcs_fetch` | — | `{ job, op }` at once (`op` is `fetch`). The job is `agent.job_status`: `message` is `fetching`, then `done`. `git fetch --prune` runs on a worker |
| `editor.vcs_pull` | — | `{ job, op }` at once (`op` is `pull`). A work tree with a change that is not ignored is `dirty_conflict` and nothing runs. Otherwise `git fetch`, then `git merge --ff-only` with the upstream |
| `editor.vcs_push` | — | `{ job, op }` at once (`op` is `push`). `git push` runs on a worker. Uncommitted files are not part of the push |

`editor.vcs_status`, `editor.vcs_diff` and `editor.vcs_log` are read-only; the others need the `assets`
permission. `editor.new_project` takes `revision_control: true` to run setup on the new project; its answer
then has `revision_control` (the setup answer, or `null` when setup failed and `warning` says why).

```json
{"method": "editor.vcs_stage", "params": {"paths": ["assets/a.txt", "assets/new.txt"]}}
{"method": "editor.vcs_commit", "params": {"message": "Tune the crate material"}}
{"method": "editor.vcs_log", "params": {"path": "assets/a.txt"}}
{"method": "editor.vcs_branch", "params": {"action": "create", "name": "feature/lighting"}}
{"method": "editor.vcs_setup", "params": {"author_name": "Sam Doe", "author_email": "sam@example.com"}}
{"method": "editor.vcs_branch", "params": {"action": "merge", "name": "feature/lighting", "confirm": true}}
{"method": "editor.vcs_branch", "params": {"action": "delete", "name": "feature/lighting", "confirm": true}}
{"method": "editor.vcs_amend", "params": {"message": "Tune the crate material and its roughness", "confirm": true}}
{"method": "editor.vcs_stash", "params": {"action": "push", "message": "lighting experiment"}}
{"method": "editor.vcs_stash", "params": {"action": "apply", "index": 0}}
{"method": "editor.vcs_stash", "params": {"action": "drop", "index": 0, "confirm": true}}
{"method": "editor.vcs_fetch", "params": {}}
{"method": "editor.vcs_pull", "params": {}}
{"method": "editor.vcs_push", "params": {}}
```

## Error codes

| Code | When |
|---|---|
| `no_project` | no project is open |
| `no_revision_control` | the project is not in a git work tree |
| `git_not_found` | the git program is missing (install git or set `vcs.git_command`) |
| `git_failed` | git exited with an error (its first lines are in the message) |
| `invalid_path` | a path is empty, absolute, contains `..`, starts with `-`, or `paths` is missing |
| `nothing_staged` | a commit with an empty index |
| `empty_message` | a commit without a message, or an amend with a blank one |
| `conflicts` | a commit, amend, stash push, merge while another merge is already in progress, or a discard of a conflicted path |
| `confirm_required` | `editor.vcs_discard`, `editor.vcs_amend`, a branch delete or merge, or a stash drop without `confirm: true` |
| `validation_failed` | a staged asset failed validation; the commit was not made |
| `validation_warnings` | validation reported warnings and `allow_warnings` was not set |
| `invalid_branch` | a branch name git refuses (or one starting with `-`), or a missing `name` |
| `unknown_branch` | switch to, delete or merge a branch that does not exist |
| `branch_exists` | create a branch that exists |
| `dirty_tree` | switch, merge or stash apply while tracked files have changes |
| `invalid_action` | `editor.vcs_branch` with an action other than `list`, `switch`, `create`, `delete`, `merge`, or `editor.vcs_stash` with one other than `list`, `push`, `apply`, `drop` |
| `already_set_up` | `editor.vcs_setup` on a project already inside a git work tree |
| `invalid_identity` | only one of `author_name` and `author_email`, or one that is blank or spans lines |
| `no_identity` | setup's first commit failed because git has no user name and email (the new repository is removed) |
| `branch_current` | delete or merge the current branch |
| `not_merged` | delete a branch whose commits are not in the current branch, without `force: true` |
| `merge_conflicts` | a merge or stash apply stopped on conflicts (the conflicted paths are in the message); a merge is undone |
| `no_commits` | merge, amend or stash push on a repository without commits |
| `nothing_to_stash` | stash push with no uncommitted changes in the project |
| `stash_not_found` | stash apply or drop of an index that is not listed, or without `index` |
| `dirty_conflict` | pull while the work tree has a change that is not ignored; nothing is fetched or merged. Distinct from `dirty_tree` |
| `push_rejected` | `git push` was rejected, including a non-fast-forward update |
| `not_fast_forward` | a pull stopped because the histories diverged; the commits it fetched stay under the upstream name |
| `auth_failed` | git could not authenticate or could not read from the remote. The editor does not prompt; git's own credentials apply, and remote calls set `GIT_SSH_COMMAND=ssh -o BatchMode=yes` |
| `cancelled` | fetch, pull or push was cancelled; the work tree is unchanged. A cancelled push may still have reached the server |
| `remote_busy` | a fetch, pull or push is already running |

## Fetch, pull and push

The Revision Control window shows **Fetch**, **Pull** and **Push** when the status is ready (ADR-10192). Each one
is a cancellable job (`vcs:<n>`, thread `vcs-remote`). `agent.job_status` and the window use the same progress
line (`fetching`, `pulling`, `pushing`, then `done`) and, on failure, the same code and message. A second request
while one is running answers `remote_busy`. Pull refuses a work tree that has any change that is not ignored
(`dirty_conflict`). Fetch still runs in that state. Push runs `git push`. A successful pull refreshes open
documents from disk.

After a job the window shows the upstream with the commits to push and to pull (`origin/main: 1 ahead, 2
behind`). **Cancel**, or `agent.job_cancel`, ends the git process and the job ends `cancelled`. A pull is `git fetch`,
then `git merge --ff-only`. Only the fetch can be cancelled: the merge writes the work tree and always runs to its
end. A cancel that arrives after the command ended changes nothing, and the job ends `done`.
Systems other than git are not in the editor. File locking is below.

## File locks (git LFS)

For projects that use git LFS file locking, the editor locks a binary asset when you start to edit it, shows
who holds each lock, and refuses to overwrite a file someone else locks (ADR-7864).

**When it is available.** Locking is on when the repository's attributes mark paths `lockable`
(`.gitattributes` at the repository top or in the project directory, or `.git/info/attributes`), for
example `*.psd filter=lfs diff=lfs merge=lfs -text lockable`, and `git lfs version` runs. Otherwise the
File Locks window and `editor.vcs_locks` say "not available" with the reason, no lock is ever asked for, no
badge shows and no save is blocked.

**Lock on edit.** The first edit that makes a lockable file unsaved (in any asset editor, or the level)
reads the lock list once, in the background. The edit itself does not wait. When the list has arrived:

- someone else holds it: a warning says saving will be blocked;
- otherwise the preference `vcs.lock_on_edit` decides: `ask` (default) shows "Lock this file?" with Lock and
  Not now; `always` queues `git lfs lock` on a worker (`vcs-lock-op`) and the window shows "Locking..." until
  it answers; `never` does nothing. `editor.vcs_lock` and `editor.vcs_unlock` still answer in one call: they
  wait for that worker, so the git command is not on the caller's thread.

It happens once each time the file turns unsaved; a file you already lock is never asked for again.

**Badges.** Content Browser rows show `[Locked by you]` or `[Locked by <name>: saving is blocked]`; tiles show
`L` (yours) or `X` (someone else's) in the top-right corner. With the preference `vcs.lockable_read_only`,
lockable files you do not lock show `[Read-only until you lock it (lockable)]` and `RO`.

**Save guard.** Saving the level (File ▸ Save, `editor.save_level`) or the other documents with Save all, to a
file someone else locks, is refused with `locked_by_other`; the file is not touched. An asset editor's own Save
button is guarded too: the editors write through the editor's atomic writer, which refuses a file someone else
locks with `cannot write <file>: locked by <owner> (locked_by_other)` in the editor's save error line.
`atomic_write::guard_direct_write` and `write_direct` use that same refusal, and File → Export selection to glTF
refuses a locked `out` before it snapshots the scene (`locked_by_other`). The level's prompt offers
**Save anyway as a copy**: the level is written next to it as `<name> (copy).level.ron` (then `(copy 2)`, ...),
and the open level keeps its path. Agents save a copy with `editor.save_level { path }`.

Deleting is guarded the same way. The Content Browser's Delete, Delete anyway and Replace references, and
`editor.delete_asset`, refuse a file someone else locks, or a folder with such a file in it, with
`cannot delete <file>: locked by <owner> (locked_by_other)`. An undo step or a save that would remove a locked
file leaves it on disk (`atomic_write::guard_remove` and `atomic_write::remove_file`), and `editor.level_storage_set` refuses to convert
a level folder with a locked file in it. Renaming or moving a file does not check locks.

**Unlock.** The Content Browser's context menu has Lock and Unlock on lockable files. After a commit, the
committed files you still lock are offered in the File Locks window (**Unlock committed files**); **Unlock
all mine** (the window, or the palette command `vcs.unlock_all_mine`) releases every lock you hold. Another
user's lock is never forced.

**File Locks window.** Palette `view.toggle_file_locks`: the lockable patterns, every lock with its owner,
Refresh, Unlock per row of yours, Unlock all mine. Every control is a focusable widget (Tab, Space/Enter).

The lock list is read in the background when the project opens, again when it is older than one minute
(`locks::REFRESH_EVERY`; a lock someone took or released since then shows and guards without a Refresh), and on
demand (first edit, Refresh, `editor.vcs_locks`); nothing runs per frame. `git lfs lock` and `unlock` run on
the worker `vcs-lock-op`. The File Locks window shows "Locking..." or "Unlocking..." and does not wait. A cancel
starts no further git LFS call and the job ends `cancelled`. Locks the server gave out or released before the cancel
stay in the list, so it matches the server and you can still release them.

| Method | Params | Result |
|---|---|---|
| `editor.vcs_locks` | `paths?` (answered in `query`), `refresh?` (default true: read the list from git LFS first) | `{ support, reason, patterns, locks: [{ path, id, owner, mine, locked_at }], mine, theirs, unlock_offer, prompts: [{ kind, path, owner }], lock_calls, unlock_calls, query: [{ path, lockable, locked, owner, mine, read_only }] }`; `support` is `available`, `unavailable` (with `reason`) or `unknown` |
| `editor.vcs_lock` | `paths` | `{ locked: [{ path, id, owner, mine, locked_at }] }`; a file you already lock is answered without a new call |
| `editor.vcs_unlock` | `paths`, or `all_mine: true` | `{ unlocked: [path] }` |

`editor.vcs_locks` is read-only; `editor.vcs_lock` and `editor.vcs_unlock` need the `assets` permission.

```json
{"method": "editor.vcs_locks", "params": {"paths": ["assets/art/hero.psd"]}}
{"method": "editor.vcs_lock", "params": {"paths": ["assets/art/hero.psd"]}}
{"method": "editor.vcs_unlock", "params": {"all_mine": true}}
```

### Lock error codes

Besides `no_project`, `no_revision_control`, `git_not_found` and `invalid_path` above:

| Code | When |
|---|---|
| `locking_unavailable` | no path is marked `lockable`, or git LFS is not installed |
| `not_lockable` | lock of a file no `lockable` pattern matches |
| `locked_by_other` | lock of a file someone else holds, or a save (`editor.save_level`, File ▸ Save, Save all) to it, or a delete of it |
| `not_locked_by_you` | unlock of a file you do not lock (other users' locks are never forced) |
| `lfs_failed` | git LFS exited with an error (its message is included), or answered unreadable JSON |
| `cancelled` | the lock or unlock was cancelled; files the server answered for before the cancel keep their new state in the list |

<!-- example-calls (ADR-12468) -->
## Example calls

One line per method, in the `method.name { params }` form of the guide (the `params` of a JSON-RPC call; on the command line, `regia agent call <method> '<params json>'`). The values are illustrative: the method's row above says what each param takes.

```json
editor.vcs_diff {"path": "<path>"}
editor.vcs_discard {"paths": ["assets/models/crate.glb"], "confirm": true}
editor.vcs_status
editor.vcs_unstage {"paths": ["assets/models/crate.glb"]}
editor.vcs_fetch
editor.vcs_pull
editor.vcs_push
```
