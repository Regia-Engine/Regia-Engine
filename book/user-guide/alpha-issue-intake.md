# Reporting a problem during the alpha

This page is for alpha testers. It says where a report goes, what to put in it, and what to leave
out. A good report lets us run your problem on our own machines: the engine version, your machine,
the steps, and the files Regia wrote when it happened.

You need no new account for this. Public reports use the issue tracker of Regia's public
repository, which needs a GitHub account. A report you cannot post in public has its own route,
described below.

## Where to send

| What happened | Where it goes |
|---|---|
| A bug, a crash, a wrong picture, slow frames, a confusing message, a mistake in this book | A new issue at <https://github.com/Regia-Engine/Regia-Engine/issues> (search first: if the problem is already there, add your details to it) |
| A security problem: a way to run code, read files or reach another player's machine through Regia | A private report at <https://github.com/Regia-Engine/Regia-Engine/security/advisories/new>. Only the maintainers see it. Do not open a public issue for it. If that form is not turned on yet, email the contact address in the [security policy](security.md) |
| A report whose files you do not want in public (a crash in a project you cannot share) | A private report at <https://github.com/Regia-Engine/Regia-Engine/security/advisories/new> with the text, or `regia logs send` for Regia's own logs (below) |

**Regia's own logs, privately.** The `regia` command can send Regia's own crash reports and logs
to the Regia team, scrubbed and only when you say so. Run `regia logs send --dry-run` to see the
file list without sending anything, then `regia logs send --summary "what you were doing"` to send
it. It never sends your projects, assets or feedback bundles. If you posted an issue, put the
issue number in the summary so the two meet. Everything it sends, and everything it never sends,
is listed in [What Regia sends](log-sharing.md). It works on Linux, Windows and macOS.

## What to send

Copy this into the issue and fill it in. Leave a line empty rather than guessing.

```text
Severity: blocker | major | minor | docs
Platform: Linux / Windows / macOS / Android / iOS, with the OS version and the device

Engine version (regia --version):

Steps to reproduce:
1.
2.
3.

Expected:

Actual:

How often: every time / sometimes (about N in 10) / once

Attached: regia engine info --json, regia doctor --json --redact, bundles, crash reports
```

**Severity** is how badly it stops you:

- **blocker**: you cannot go on (a crash on start, a project that no longer opens, lost work);
- **major**: a feature is broken and there is no easy way around it;
- **minor**: wrong or ugly, but you can work around it;
- **docs**: this book or a message is wrong, missing or unclear.

**Steps to reproduce** start from something we can open: a new project from `regia new`, one of
the samples, or the smallest project that still shows the problem. Delete what is not needed to
make it happen, zip the rest and attach it. If the project cannot be shared, say so and send the
steps alone.

**Expected** and **Actual** are one or two sentences each. A screenshot or a short screen
recording helps for anything you can see.

### Commands to run

Run these in a terminal in your project folder, on the machine where the problem happens, and paste
their output into the issue (or attach it as a file). The JSON output is what our tools read.

```sh
regia --version
regia engine info --json
regia doctor --json --redact             # your machine, with your home folder, user name and GPU ids hidden
```

`--redact` matters: without it, `regia doctor` prints paths that contain your user name. See
[regia doctor](doctor.md).

`regia engine info` prints your project's engine folder, which sits under your home folder. It has
no `--redact`: replace your home folder in its output with `~` before you paste it.

### Files Regia writes when something goes wrong

Attach the ones that belong to the run that went wrong (look at the time in the file name).

| File | Written when | Where |
|---|---|---|
| `feedback-<UTC time>-<category>.zip` | a player picks *Send feedback* in a game that has the feedback prompt | the game's `feedback` folder |
| `feedback-<UTC time>-crash.zip` (ends in `-crash.zip`) | a game crashes | the game's `feedback` folder |
| `crash-<time>.txt` (and `crash-<time>-native.txt` on macOS and Android) | Regia, the editor or a game crashes | the `logs` folder |
| `build_info.json` | a game is packaged; it names the exact build | next to the packaged game, and inside each bundle |
| The editor's crash report | the editor crashes; on the next start it offers *View report*, *Copy to clipboard* and *Open folder* | *Open folder* shows it |

The folders, for a game or tool named `<game>`:

- **Linux:** `~/.local/share/RegiaEngine/<game>/feedback` and `~/.local/share/RegiaEngine/<game>/logs`.
- **Windows:** `%LOCALAPPDATA%\RegiaEngine\<game>\feedback` and `%APPDATA%\RegiaEngine\<game>\logs`.
- **macOS, Android, iOS:** the paths differ; [Feedback and bug reports](feedback.md) and the
  platform pages list them.

What a bundle holds is listed in [Feedback and bug reports](feedback.md): a screenshot, the last
30 seconds of frame times, the log tail, your settings, the GPU and driver, and the build. Open it
before you attach it; it is an ordinary ZIP file.

## Do not send

Regia's reports are scrubbed before they are written, but read what you attach before a public
post. Do not send:

- passwords, API keys, access tokens, session cookies or private keys, and do not paste a
  configuration file that holds them;
- the agent token or anything else from a project's `.regia/` folder (it holds the agent token,
  autosaves and review state);
- your email address, your real name, or anyone else's;
- files from a project you are not allowed to share (another studio's assets, licensed content);
- a full home-folder path with your user name: write `~` for your home folder, or `/home/<you>/`
  and `C:\Users\<you>\`;
- output of `regia doctor` without `--redact`;
- output of `regia engine info` before you have replaced your home folder in it with `~`.

If you posted one of these by mistake, edit the issue to remove it, and change the password or key
right away: an edit does not remove what other people have already seen.

## What happens next

A maintainer reads every new issue, labels it, and asks for anything that is missing. Crash and
feedback bundles are triaged with the team's own tools. When a fix lands, the issue names the
release that carries it; the release notes list it too.
