# What Regia sends (only if you say yes)

Regia keeps its logs on your machine. When you set it up, it asks one question:

> Send crash and error logs to the Regia team? (default: no)

If you say no, or never answer, Regia sends nothing, ever. If you say yes, Regia's own tools (the `regia` command
and the editor) send their crash reports and error logs to the Regia team so we can fix the bugs you hit. You can
change your mind at any time:

```sh
regia logs status   # is it on?
regia logs off      # stop; also deletes your install id and anything still waiting to be sent
regia logs on       # start
```

`regia doctor` shows the setting too.

## What is sent

Only when sharing is on (or when you run `regia logs send` and confirm):

- Regia's own session logs and crash reports, from Regia's own log folders;
- when you run `regia logs send`, the `regia doctor --redact` text (OS, CPU, memory, GPU, toolchains), unless you
  add `--no-doctor`;
- a small manifest: Regia's version, `linux`, `windows` or `macos`, why the report was sent (`crash`, `stall`,
  `unclean`, `manual`), the time range, and the file list;
- an install id: a random number made when you said yes, so reports from one install can be grouped. It is not your
  name, account or machine, and `regia logs off` deletes it;
- your GitHub login, only if you gave one with `regia logs on --tester <login>`.

A report is sent after a crash, at the next start of the editor (never from the crashing program itself), and after
the editor did not close properly. One report is at most 9.5 MiB; when there is more, the oldest lines are left out,
but the end of every crash report is kept.

## What is never sent

- Your projects: no assets, models, textures, sounds, scenes, levels, source code, save games, screenshots,
  recordings or feedback bundles. Regia reads only files named like its own logs and crash reports, in its own log
  folders, and nothing else.
- Anything from a game you make: games built with Regia never send their players' logs to the Regia team.
- Secrets and personal details. Before anything is packed, every line is cleaned: your home folder becomes `~`,
  other people's home folders `<home>/<user>`, your user name `<user>`, your computer's name `<host>`, IP addresses
  `<ip>`, email addresses `[email]`, passwords and keys `[redacted]`, and tokens (API keys, the agent connection
  token, passwords in URLs) `<token>`.

## Where it goes

Reports go over HTTPS to `https://regiaengine.com/api/logs`. The website keeps nothing: it forwards each report to
the Regia team's private channel and drops it. The only thing it stores is a rate-limit row per report (a salted
hash of the sender's network address and the time), deleted after a day. A report that cannot be sent right away
waits on your machine (at most 16 reports, 50 MB) and is tried again later; `regia logs off` deletes it.

## Android and iOS

Log sharing is not offered there. Logs stay on the device.

## Send one report yourself

```sh
regia logs send --dry-run                          # shows every file and its size; sends nothing
regia logs send --summary "the editor froze when I saved"
```

`regia logs send` shows what it would send and asks before sending, even when sharing is off.
