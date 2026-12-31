# Game-developer walkthrough (agents)

`cargo xtask walkthrough` runs the book's getting-started path the way a stranger would, and writes
a JSON report an agent can read. It is repository tooling for the engine team (ADR-2954),
and it is a **rehearsal**: it runs on an engine machine with that machine's
toolchain and crate caches. The outside-tester check of the v1.0 row (a person who has never seen the
repository, on a clean machine) is arranged by the owner.

With `--release DIR` the same tool runs the book's editor tutorials against a packaged release instead:
[Tutorials against a release](#tutorials-against-a-release). `regia walkthrough MANIFEST`, which every release
has, runs tutorials that are already published again, without the repository:
[Published tutorials](#published-tutorials).

## What it runs

The commands come from the book. A shell fence whose info string is `sh,walkthrough=<stage>`
(optionally `,template=<id>`) in one of these pages, read in this order, is extracted and run
literally by `sh` (POSIX: the `/bin/sh` of Linux, macOS and FreeBSD all run them):

1. [Installing Regia Engine](../start/install.md)
2. [Your first project](../getting-started.md)
3. [Running and iterating](../start/running.md)
4. [Editor tour](../start/editor-tour.md)
5. [Quick start](../user-guide/quick-start.md)
6. [Tutorial: a third-person game](../tutorials/third-person.md)
7. [Tutorial: the arena](../tutorials/arena.md)
8. [Build a networked game](../tutorials/networked-game.md)

The only substitution is `<version>` (the engine version on the archive). A fence tagged with a
template runs for that template only and replaces the untagged fences of its stage for it.

| Stage | Source | Runs |
|---|---|---|
| `engine-package` | harness | `regia engine package --allow-dirty` of the checkout, archived as `regia-engine-<version>.tar.gz` in the stranger's `~/Downloads` |
| `install` | install page | unpack the archive, `cargo build --release -p regia_cli -p regia_editor`, `export PATH` |
| `verify` | install page | `regia engine verify .` |
| `doctor` | install page | `regia doctor` |
| `new` | getting started, quick start, tutorials | `regia new` for every template (each template is a new terminal in `~`) |
| `smoke` | running, quick start, networked game | the game runs 5 frames headless and exits (`--exit-after-frames 5`) |
| `cook` | running | `regia cook` |
| `package` | getting started, quick start | `regia package --platform linux` (`cargo build --release` for `quick`) |
| `run-package` | harness | unpack `dist/linux/*-linux.tar.gz` elsewhere and run its binary with `--exit-after-frames 5` from `~` |
| `upgrade` | running | `regia upgrade-project`; any changed project file fails the stage |
| `android` | running | `cargo ndk -t arm64-v8a check -p my_game_android` (the `blank` project) |

Each template keeps one terminal session: the environment and directory a stage leaves are what its
next stage starts with. The stranger's environment has a temporary `HOME`, no `REGIA_*` or
`FERRITE_*` variables and no repository path on `PATH`; `CARGO_HOME`, `RUSTUP_HOME`, the display, <!-- rename-keep -->
the Vulkan driver choice, the Android SDK variables and the cargo job limits come from the host.
The generated projects share one `CARGO_TARGET_DIR`.

```console
$ xvfb-run -a cargo xtask walkthrough                  # everything, every template
$ cargo xtask walkthrough --list                       # the commands each stage would run
$ xvfb-run -a cargo xtask walkthrough --keep --template blank
$ xvfb-run -a cargo xtask walkthrough --stage smoke --template blank   # rerun one stage on a kept run
```

`--regia PATH` packages the engine with an already built `regia` (the default `cargo run -p regia_cli` can rebuild the engine under the CLI's own feature set: 39 min on a loaded the build server). `report.json` is rewritten after every stage, so a stopped run keeps what it finished. `--work DIR` moves the work directory (default `regia-walkthrough` under the system temp
directory; it may not be inside the repository). Without `--keep` or `--stage` it is deleted at the
end. Exit code 0 when every stage passed, 1 when one failed, 2 when the tool was called wrongly (an unknown
stage or template name, or flags that do not go together).

## The report

`target/walkthrough/report.json` (schema 1), with one log per stage at
`target/walkthrough/<stage>[-<template>].log`:

| Field | Meaning |
|---|---|
| `schema`, `kind` | `1`, `"regia_walkthrough"` |
| `ok` | Every stage reported has `status` `ok` |
| `note` | States that this is a rehearsal, not the outside-tester proof |
| `engine_version`, `work`, `templates` | The archive's version, the work directory, the templates walked |
| `differences_from_clean_machine` | Every way this run is easier than a clean machine (shared target directory, host caches, …) |
| `substitutions` | `[["<version>", "0.2.14"]]` |
| `stages[]` | `stage`, `template`, `status` (`ok`, `failed`, `timeout`, `skipped`), `sources` (`book/<page> (fence #N)` or `harness`), `commands`, `seconds`, `log`, `detail` |
| `findings[]` | The reading pass: `page`, `problem`, `fix` |
| `questions_for_owner[]` | Product questions the run surfaced |

A run with `--stage` merges its stages into the existing report. A walkthrough fence that names an
unknown stage or template, a fence for a harness stage, a stage with no fence, or a template the book
never creates stops the run before anything starts; the xtask unit test
`the_book_has_a_fence_for_every_stage_and_template` checks the same on every test run.

## Tutorials against a release

`cargo xtask walkthrough --release DIR` runs tutorials of the book with the editor and the `regia` of an unpacked
release folder, never with a workspace build (ADR-16894). The editor always runs headless.

```console
$ cargo xtask walkthrough --release ~/regia-1.2.3                        # every tutorial
$ cargo xtask walkthrough --release ~/regia-1.2.3 --tutorial editor-first-scene
$ cargo xtask walkthrough --list --tutorial editor-first-scene           # its steps; runs nothing
```

| Flag | Meaning |
|---|---|
| `--release DIR` | The release folder: an unpacked archive, a source release after its build, or a folder with a macOS app bundle |
| `--tutorial ID` | Only this tutorial (repeatable): the page's file name without `.md`. Default: all |
| `--commit SHA` | The commit the release was built from, for a folder that does not name one |
| `--no-gpu` | Start the editor without a GPU adapter; screenshot checks are then `skipped` |
| `--work DIR` | Where the run makes its own new folder (default: `regia-tutorials` in the system's temporary folder) |
| `--keep` | Keep that folder; it is deleted otherwise |
| `--out DIR` | The report folder (default `target/tutorials`) |
| `--record` | Film each tutorial ([Record a tutorial](#record-a-tutorial)) |

Each tutorial gets a new projects folder and new home, settings, data and cache folders, so it neither reads nor
changes yours. Its programs get no display and no `REGIA_*` variable of yours.

### Write a tutorial

A tutorial is a page in `book/start/` or `book/tutorials/` whose shell fences are tagged
`sh,tutorial=<step-id>`. The page stays the only text. This is a complete one:

````markdown
# Tutorial: a lamp

This tutorial puts one lamp in a level.

## Step 1: a project

Make a project from the blank template and go into it:

```sh,tutorial=new-project
regia new "Lamp Demo" --template blank
cd lamp_demo
```

## Step 2: the lamp

Create an entity and give it a point light:

```sh,tutorial=lamp,screenshot
LAMP=$(regia agent call editor.spawn '{"name":"Lamp"}' | jq .entity)
regia agent call editor.add_component '{"entity":'"$LAMP"',"component":"PointLight"}'
```

## Step 3: play

Press **Play** and wait until the level runs:

```sh,tutorial=play
regia agent call editor.play  # expect /ok == true
regia agent call editor.play_state  # until /mode == "playing"
```
````

- **Step.** The heading above the fence is the step's title and the paragraph above it is its text. With
  "show your work" on, the editor shows both as the caption of the step's calls ([Presenter](presenter.md)).
- **Step id.** Lowercase letters, digits and `-`, unique in the page. Reports name steps by it, so keep it when you
  move a step or insert another one before it. Fences in a row with one id are one step.
- **Commands.** `regia agent call METHOD 'PARAMS'`, any other `regia` command, and `cd`. A value kept with
  `NAME=$(… | jq .field)` can be used in later steps. The first agent call starts the editor on the current folder;
  show `regia editor` itself in a `text` fence.
- **Checks.** `# expect /pointer == JSON` checks the answer once. `# until /pointer == JSON` repeats a read call until it
  holds. A `play.wait_until` call must answer `satisfied`, and an `expect` call `pass`, without a comment.
- **Flags.** `,screenshot`: after the step, the editor's view must not be one flat color. `,optional`: a failure
  is reported but neither stops nor fails the tutorial. `,limit=90s`: the step fails with `step_timeout` when it takes
  longer, 1 to 3600 seconds. Without it a page's agent call has the time it has for a reader, 30 seconds unless the
  method or its `timeout_ms` says otherwise (`F0006` after that). While it is filmed it has ten minutes, because
  the presenter shows it over many pictures; a `timeout_ms` in the page is kept. The runner's own calls, for the
  recording and the `,screenshot` check, wait ten minutes too, and a `regia` command an hour; these only catch a hang.
  `,corner=bottom-right`: from this step on a recording keeps [one corner free](#the-corner-region).
- Every `sh` fence of a tutorial page is tagged; a plain one is refused, because it would not run. A command that is only
  shown goes into a `text` fence.

A failed step stops its tutorial, the steps after it are `skipped`, and the next tutorial runs.

### Record a tutorial

`--record` runs the tutorials as above and films them. The release's editor needs a GPU adapter; nothing appears on
your screen.

```console
$ cargo xtask walkthrough --release ~/regia-1.2.3 --tutorial editor-first-scene --record
$ ls target/tutorials
editor-first-scene.json  editor-first-scene.log  editor-first-scene.vtt  editor-first-scene.webm  report.json  states
```

| Flag | Meaning |
|---|---|
| `--size 1080p`, `1440p`, `4k` | The picture: 1920x1080 (default), 2560x1440 or 3840x2160 |
| `--vertical` | The same sizes upright, 9:16 |
| `--fps N` | Frames per second, 1 to 60 (default 30) |
| `--reading-speed WPM` | Words per minute, 60 to 400 (default 150) |
| `--no-overlay` | Leave captions and pressed keys out of the picture |
| `--retake STEP` | With one `--tutorial`: film this step again |

**What is in the picture.** The editor in its [recording profile](presenter.md#recording-profile): a large interface, the
default dark theme, no counters and no toasts. The pointer goes to the control of each call and hides two seconds after
its last move. The step's title and text are the caption, and the keys of a call are shown with it. The window's
name is the tutorial's own project, never one of yours. Commands of `regia` have no picture: a step of commands alone
is its caption over the editor, and the ones before the page's first call are shown when that call opens the editor.

**Pace.** A step lasts at least as long as its text takes to read at the reading speed, and at least one second. A
step that works longer than that is not cut short.

**The files.** All three have the tutorial's id as their name; `--no-overlay` adds `.no-overlay` and a retake
`.take-<step>`.

- `<id>.webm`: AV1, no sound.
- `<id>.vtt`: WebVTT captions, one cue per filmed step, named by the step's id. The text is the step's text.
- `<id>.json`: the times of the steps, for the cut:

| Field | Meaning |
|---|---|
| `schema`, `kind` | `1`, `"regia_tutorial_recording"` |
| `tutorial`, `page`, `title` | The tutorial |
| `release` | `version`, `commit` |
| `video`, `captions` | The two other files |
| `fps`, `width`, `height`, `frames`, `seconds` | The video |
| `overlay` | Captions and keys are in the picture |
| `complete` | Every step passed. The video of a failed run ends with the failed step |
| `retake` | The step a retake shows, or `null` |
| `steps[]` | `id`, `index`, `title`, `text`, `status`, `filmed`, `start_frame`, `end_frame`, `start_s`, `end_s` |

A step begins at `start_frame` and ends before `end_frame`. Steps do not overlap. With `filmed` false the four times say
nothing.

`words_per_minute` is the reading speed of the take. Two fields of a step are left out when they do not apply:

- `highlight`: `x`, `y`, `width` and `height` of the control the step outlined last, in pixels of the video.
- `corner`: `at` (`bottom_right`, as `presenter.caption` spells it), `percent`, `x`, `y`, `width` and `height` of the
  corner region, which is there from the step's first frame to its last.

#### The corner region

`corner=<place>` in a step's tag keeps an empty 16:9 region of the picture free, for the narrator's picture or anything
else that is laid in when the video is cut. The places are `top-left`, `top-right`, `bottom-left` and `bottom-right`;
`:<percent>` after it is the share of the picture's width, 10 to 40 (default 25). The region stays until another step
moves it or hides it with `corner=off`:

````markdown
```sh,tutorial=new-project,corner=bottom-right:25
```

```sh,tutorial=lamp,corner=top-right:20
```

```sh,tutorial=play,corner=off
```
````

It is in the picture with `--no-overlay` too, so both takes can be cut together. The editor draws only the empty region
([Presenter](presenter.md#the-corner-region)): no person, and it asks for no camera.

**A clean plate.** The run with `--no-overlay` has the same steps at the same frames, so an editor can lay its picture
over the other one's to replace a caption. The pointer and the highlight of a control stay in it.

**A retake.** A full `--record` run keeps the project as it was before each step, in `states` in the report folder.
`--retake STEP` starts there and films only that step, with the same release. Steps between the kept project and
the wanted one run first, unfilmed: a step whose changes were not saved, and one that uses a value or an undo from a
step before it, cannot start on its own. When the commands of an earlier step changed, or the release did, the retake
runs the steps from the first one. The report calls the others `skipped`.

**Privacy.** Your home folder, your account name and this computer's name must not be in a recording. The editor
redacts what it draws ([Privacy](presenter.md#recording)), and the run then looks for the three in every drawn text and
in the two side files. One that is found ends the tutorial with `record_privacy_violation` and deletes its files.
Pictures inside the scene are not read: look at the video before you publish it. The `states` folder is a copy of
the tutorial's own project and home folders; it is not meant to be published.

**From a page to a video.** Write the page, run it without `--record` until it passes, then film it, look at
`<id>.json`, and repeat single steps:

```console
$ cargo xtask walkthrough --release ~/regia-1.2.3 --tutorial a-lamp
$ cargo xtask walkthrough --release ~/regia-1.2.3 --tutorial a-lamp --record --size 1440p
$ cargo xtask walkthrough --release ~/regia-1.2.3 --tutorial a-lamp --record --size 1440p --no-overlay
$ cargo xtask walkthrough --release ~/regia-1.2.3 --tutorial a-lamp --record --size 1440p --retake lamp
```

A finished recording adds `recording` to the tutorial in `report.json`: `video`, `side_file`, `captions`, `frames` and
`seconds`. A recording that fails is the tutorial's `error`, with one of these codes:

| Code | Meaning |
|---|---|
| `record_privacy_violation` | The home folder, account name or computer name was drawn or stands in a side file |
| `record_unsupported` | The release's editor is older than this command and has no recording profile |
| `record_editor_ended` | A step calls the editor again after the page shut it down: a recording films one editor |
| `record_no_editor` | No step called the editor, and the page made no project to open one on |
| `record_failed` | The video or a side file could not be written |

An editor without a GPU adapter answers `presenter_not_mounted` (`presenter.md`), which is the error then.

### The tutorial report

`report.json` in the report folder, rewritten after every tutorial:

| Field | Meaning |
|---|---|
| `schema`, `kind` | `2`, `"regia_tutorials"`. The stage report above keeps schema 1 |
| `ok` | Every selected tutorial ran and passed. `false` in the file of a stopped run |
| `release` | `folder`, `version`, `commit` (`null` when nothing names it), `stamp_source`, and the paths of `editor` and `regia` in the folder |
| `host` | `os`, `arch` |
| `tutorials[]` | `id`, `page`, `title`, `status`, `seconds`, `adapter` (`null`: no GPU), `log` (a file beside the report), `steps`, `error` (the editor did not end cleanly after the last step) |
| `tutorials[].steps[]` | `id`, `index`, `title`, `text`, `line`, `optional`, `status` (`pass`, `fail`, `skipped`; `changed` only for [published tutorials](#published-tutorials)), `seconds`, `checks`, `error`, `reason` (why it was skipped), `log` (the last lines of a failed step), `screenshot` (the view after a failed step, `<tutorial>-<step>.png`) |
| `steps[].checks[]` | `line`, `method`, `kind` (`expect`, `until`, `satisfied`, `pass`, `screenshot`), `status`, `detail` |
| `steps[].error` | `code`, `message`, `line`, `method` |
| `summary` | `tutorials_passed`, `tutorials_failed`, `steps_passed`, `steps_failed`, `steps_skipped` |

Version and commit are read from the release: its stamp file, else what its editor and `regia` print for
`--version`, else `--commit`. Sources that disagree stop the run, because the folder then mixes two builds.

`error.code` is the editor's own code when it refused a call ([Errors](protocol.md#errors)), or one of these:

| Code | Meaning |
|---|---|
| `expect_failed` | A `# expect` value, or an `expect` call, did not hold |
| `until_timeout` | A `# until` value never came |
| `wait_unsatisfied` | A `wait_until` call ended without its condition |
| `screenshot_uniform` | The view is one flat color |
| `mutating_until` | `# until` on a call that changes something |
| `variable_missing` | An unknown `$NAME`, or an answer without the kept field |
| `bad_params` | The parameters are not a JSON object |
| `cli_failed` | A `regia` command or a `cd` failed |
| `no_project` | An agent call before a project folder was entered |
| `editor_start_failed`, `editor_exited`, `connection_failed` | The editor did not start, ended, or stopped answering |
| `step_timeout` | The step took longer than its `limit=`, or no answer came within the bound that catches a hang |
| `bad_answer` | The editor's answer has not the documented form |
| `rpc_<n>` | The editor refused the call without a code of its own; `<n>` is the JSON-RPC number |

Exit code 0 when every tutorial passed, 1 when one failed, 2 when nothing was run because of how the tool was called: an
unknown tutorial, a page that is not well formed (named with its line), a folder that is no release, or flags
of the shell stages.

## Published tutorials

A page or a video that is out in the world keeps showing the editor it was made with. `regia walkthrough MANIFEST` runs
such tutorials again with a newer release and names the steps that are out of date (ADR-16989). It is part of `regia`, so
an unpacked release and the manifest's folder are enough; the engine's repository is not needed. Nothing is published
or sent anywhere, and no page is changed.

```console
$ regia walkthrough published/tutorials.published.json                    # the release this regia is part of
$ regia walkthrough published/tutorials.published.json --release ~/regia-1.3.0 --out rerun
$ regia walkthrough published/tutorials.published.json --tutorial old-lamp --list      # its steps; runs nothing
```

| Flag | Meaning |
|---|---|
| `--release DIR` | The release folder to test. Default: the folder this `regia` is in |
| `--out DIR` | The report folder (default `tutorial-rerun` in the current folder) |
| `--tutorial ID` | Only this tutorial of the manifest (repeatable) |
| `--commit`, `--no-gpu`, `--work`, `--keep`, `--list` | As [above](#tutorials-against-a-release). With `--no-gpu` no picture is compared |

### The manifest

Keep a copy of each page **as it was published** in one folder with its recording, and list them in a JSON file. This one
has two tutorials, and the second is outdated on purpose:

```json
{
  "schema": 1,
  "kind": "regia_published_tutorials",
  "picture_limit": 0.05,
  "tutorials": [
    {
      "id": "a-lamp",
      "page": "a-lamp/page.md",
      "release": { "version": "1.2.3", "commit": null },
      "recording": "a-lamp/a-lamp.webm",
      "side_file": "a-lamp/a-lamp.json"
    },
    {
      "id": "old-lamp",
      "page": "old-lamp/page.md",
      "release": { "version": "1.1.0" }
    }
  ]
}
```

| Field | Meaning |
|---|---|
| `schema`, `kind` | `1`, `"regia_published_tutorials"` |
| `picture_limit` | Optional, 0 or more and below 1: how much of a region may differ before the step is `changed` (default 0.05) |
| `tutorials[].id` | Its name in the report and its files: up to 64 letters, digits, `-` and `_` |
| `tutorials[].page` | The published copy of the page. It runs, not the book's present page of that name |
| `tutorials[].release` | The release it was published with: `version`, and `commit` when it is known |
| `tutorials[].recording`, `tutorials[].side_file` | Optional, both or neither: the video and the side file that [`--record`](#record-a-tutorial) wrote, from a complete run and not a retake |

Paths are relative to the manifest, use `/` and may not leave its folder. An unknown field is refused. A file name that
ends in `.published.json` is a convention, not a rule.

`a-lamp/page.md` is the lamp page from [Write a tutorial](#write-a-tutorial). `old-lamp/page.md` is the same page from an
older release, whose `lamp` step used a call that the editor no longer has:

````markdown
```sh,tutorial=lamp,limit=60s
regia agent call editor.place_lamp '{"name":"Lamp"}'
```
````

### What a rerun reports

A step passes, fails, or is **changed**: all its checks pass, but the control it points at looks different from the
published video. `old-lamp` above fails at `lamp` with the cause `control_gone`; `a-lamp` runs after or before it all the
same.

```json
{ "id": "lamp", "status": "fail", "cause": "control_gone",
  "error": { "code": "F0008", "message": "unknown method editor.place_lamp", "line": 18, "method": "editor.place_lamp" } }
```

| `cause` | The step failed because |
|---|---|
| `control_gone` | what it names is not there: a control, a menu entry, an object, a method |
| `text_changed` | a check read another text |
| `value_differs` | a check read another value |
| `timeout` | it took longer than its `limit=`, or what it waits for never came |
| `crashed` | the editor ended or stopped answering |
| `command_failed` | a `regia` command or a `cd` failed |
| `other` | of something else: see `error.code` |

`report.json` is [the tutorial report](#the-tutorial-report) with these additions:

| Field | Meaning |
|---|---|
| `tutorials[].status`, `steps[].status` | also `changed` |
| `tutorials[].published` | The release in the manifest |
| `tutorials[].not_compared` | Why no picture of the tutorial was compared |
| `steps[].cause` | The table above; only for a failed step |
| `steps[].picture` | `region` (in pixels of the video), `difference`, `limit`, `recorded` and `rerun` (the two frames, `<tutorial>-<step>.recorded.png` and `.rerun.png`, only when changed), `reason` (why this step was not compared) |
| `summary` | also `tutorials_changed` and `steps_changed`, when there are any |

**How pictures are compared.** A tutorial with a recording is filmed again in the same size, speed and pace; the new video
is not kept. For each passed step the last frame of both videos is compared in the step's `highlight` region, in cells of
8x8 pixels. `difference` is the share of cells that differ clearly, 0 to 1. Above the limit the step is `changed`. A step
that outlined no control is not compared, nor is a recording made before side files had `highlight`. If the release cannot
film, the tutorial runs without filming and `not_compared` says why.

**One bad tutorial does not stop the others.** After a crash or a hang the next tutorial starts a new editor, and the
report is written after each one. Two codes are a tutorial's `error` and not a step's: `page_refused`, when this release
can no longer read the published page, and `runner_failed`, when the tutorial could not be run for a reason outside the
release, such as a full disk.

| Exit code | Meaning |
|---|---|
| 0 | Every tutorial passed and looks as published |
| 1 | A tutorial is broken, whether or not pictures changed |
| 2 | Nothing ran: a wrong flag, a manifest that is not well formed or names a missing file, or a folder that is no release |
| 3 | Every tutorial still works, and a picture changed |

A person decides what follows: `changed` can be a new icon that nobody minds, or a reason to film the step again.
