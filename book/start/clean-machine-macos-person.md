# A clean Mac, from the book (a person)

This page is a checklist for a person who did not build the engine. Starting from a Mac user account with
no Rust and no engine tools, it gets you to a project packaged in the editor as an unsigned macOS `.app`,
and you use only this book. An agent runs the same steps with `scripts/clean-machine-macos-agent.sh`
([A clean Mac, from the book (agents)](../agents/clean-machine-macos.md)), in the same order (ADR-12529).
When both runs pass, the book alone is enough on macOS, whether a person or an agent reads it.

The checklist points at book pages; it does not repeat their commands. Read the page and section a row
names, and type what that page says in Terminal. When the book is unclear, wrong or silent, do what you
would do on your own, and write it in the record form below. Those notes are what the run is for.

## Before you start

- **The Mac.** Apple Silicon (M1 or later) with macOS 13 or newer, as [install.md § 2](install.md) asks.
  Use a new user account (**System Settings ▸ Users & Groups ▸ Add User**) that has never had Rust,
  Homebrew or the engine in it, or a Mac that never had them. Sign in to that account at the Mac itself,
  not over a remote shell: the Xcode tools install through a dialog on the screen. You need a network
  connection, an administrator's password for that dialog, and at least 40 GB free on the disk.
- **The engine archive.** One file, `regia-engine-<version>.tar.gz`, in your `Downloads` folder. Whoever
  asked you to run this gives it to you. Nothing else from the engine is on the account.
- **Time.** Most of the time goes to two builds: the engine tools in step 4 (about 30 minutes on an
  Apple M5, longer on older chips) and the package in the editor (about 7 minutes on the same Mac). Keep
  the Mac on power and awake while they run.
- **The observer.** Someone may watch, but they do not type, and they do not answer questions about the
  steps. If you would ask a question, write it in the record form instead.
- **Signing.** The game you package is ad-hoc signed and not notarized ([macOS](../user-guide/macos.md)).
  Nothing on this page asks for an Apple ID, a Developer ID or a keychain. If any step asks for one, stop
  and record it.

## The checklist

The **Agent step** column names the matching step in the agent script's plan
(`scripts/clean-machine-macos-agent.sh --dry-run`), so the two runs can be compared row by row. Rows
marked `person only` have no agent step.

| # | Agent step | Read | Do | Done when |
|---|---|---|---|---|
| 0 | `step 0` | This page, "Before you start" | Open Terminal (Applications ▸ Utilities). Check that `cargo`, `rustc`, `rustup`, `regia`, `regia-editor` and `brew` are not found, and that your home folder has no `.cargo` or `.rustup` folder. | None of them exists. If one does, the account is not clean: stop and record it. |
| 1 | `harness: the archive is downloaded to ~/Downloads` | This page, "Before you start" | Put the archive in `~/Downloads` and, in Terminal, go to that folder. | Terminal is in `~/Downloads` and lists the archive. |
| 2 | `step 1` | [install.md § 0](install.md), "Get the engine" | Unpack the archive and go into its folder, using the version in the archive's name. | Terminal is in the `regia-engine-<version>` folder. |
| 3 | `step 2` | [install.md § 1](install.md), "Rust" | Install rustup with the command there, in the same Terminal window. | The installer finished. |
| 4 | `step 3` | [install.md § 2](install.md), "Native build tools and graphics", the macOS part | Run the two macOS lines there, one at a time. The first opens a dialog: click **Install**, accept the license, and wait for it to finish before you run the second. | The dialog said the software was installed (or that the tools are already installed), and the second line added the target without an error. |
| 5 | `step 4` | [install.md § 3](install.md), "Build the tools" | Build the tools and add them to `PATH`, from the engine folder. Add the `PATH` line to `~/.zshrc`, as the page says, because the package step opens a second Terminal window. | Cargo printed `Finished` for the release build. A warning that stripping debug info with `rust-objcopy` failed is a known issue, not a failure: copy it into the record. |
| 6 | `step 5` | [install.md § 3](install.md), "Build the tools", the release check | Check the engine folder against the release. | No error line. |
| 7 | `step 6` | [install.md § 4](install.md), "Check the machine" | Run the check for the Mac. | No failed check. Warnings are fine: copy them into the record. |
| 8 | `harness: cd ~` | [getting-started.md § 1](../getting-started.md), "Create the project" | Go to your home folder, not the engine folder, in the same Terminal window. | Terminal is in your home folder. |
| 9 | `step 7` | [getting-started.md § 1](../getting-started.md), "Create the project" | Create the first-person example project from that section ("Rooftop Run"). | It printed the path of the new `rooftop_run` folder. |
| 10 | `grant build` | [Cook and package](../agents/cook-package.md) (its opening paragraph) and [Safety](../agents/safety.md), "Permission profiles" | In `rooftop_run/.regia/agent.toml`, give the project the `build` permission: keep the default permissions and add `build`. Create the folder and the file if they are not there. Finder hides names that start with a dot; ⌘⇧. shows them. | The file's `permissions` list holds `build`. |
| 11 | `headless editor` | [Quickstart for a person § 3](quickstart-human.md), "Run it" (opening the project in the editor) | From your home folder, run `regia-editor --project rooftop_run` (leave `regia run` alone). The agent starts the editor without a window; you use the window. | The editor window shows the project's startup level. |
| 12 | `package in the editor` | [Cook and package](../agents/cook-package.md), "`agent.package`", and [Jobs](../agents/jobs.md) | Open a second Terminal window (⌘N) in `rooftop_run`, leaving the editor running. Ask the editor to package the game with `platform` set to `macos`, `profile` set to `dev` and `confirm` set to true (the parameter table there), then ask for the job's status until it is finished. | The job is finished, its state is `done`, and its result has `"ok": true` and an `artifact`. |
| 13 | `the unsigned .app` | [macOS](../user-guide/macos.md), "Package a game" and "Installing an unsigned game" | In Finder, open `rooftop_run/dist/macos`. Select the app and choose **File ▸ Get Info**. | The folder holds an app named after the project and a `.dmg` beside it, and Get Info shows **Kind: Application (Apple silicon)**. |
| 14 | `end the editor` | [The editor on macOS](../user-guide/editor-guide/macos.md), "Keys" (Quit) | Quit the editor. | The first Terminal window's prompt is back. |
| 15 | `person only` | [Installing a game on a Mac](../user-guide/install-macos.md), "First run of an unsigned game (today)" | Optional: open the `.dmg`, drag the game onto `Applications` and open it there. A build made on this Mac carries no download mark, so macOS may open it without the **Open Anyway** step; write down which happened. | The game window opens. Quitting it (⌘Q) closes it. |

## Record form

Copy this table into a text file and fill it in as you go: the result (`ok`, `failed`, or `ok after a
fix`), the minutes the step took, and every place where the book was not enough (the page and section,
what was missing or wrong, and what you did instead). Write `none` when the book was enough.

Also write down the Mac's model and chip (**Apple menu ▸ About This Mac**), the memory, the macOS version,
whether the account was new or the Mac was new, whether the Xcode command-line tools were already
installed, the archive's version, and the date.

| # | Agent step | Result | Minutes | Where the book was not enough |
|---|---|---|---|---|
| 0 | `step 0` | | | |
| 1 | `harness: the archive is downloaded to ~/Downloads` | | | |
| 2 | `step 1` | | | |
| 3 | `step 2` | | | |
| 4 | `step 3` | | | |
| 5 | `step 4` | | | |
| 6 | `step 5` | | | |
| 7 | `step 6` | | | |
| 8 | `harness: cd ~` | | | |
| 9 | `step 7` | | | |
| 10 | `grant build` | | | |
| 11 | `headless editor` | | | |
| 12 | `package in the editor` | | | |
| 13 | `the unsigned .app` | | | |
| 14 | `end the editor` | | | |
| 15 | `person only` | | | |

## What counts as a pass

The run passes when rows 0 to 14 are `ok` or `ok after a fix`, and every fix is written down. Each fix is
a gap in the book, which then gets a book change, and the agent script picks that change up from the
book's own fences. Row 15 is a bonus: it shows that the packaged game starts, which the agent run does not
check (it records Gatekeeper's verdict instead).

## Known differences from the agent run

- The agent cannot approve the Xcode tools dialog, so its run needs the tools installed beforehand and
  replaces that one book line with a check that they are there. You run the book's line and approve the
  dialog (row 4).
- The agent runs in an empty folder used as a home, with a bare `PATH`, on a Mac that may have other
  tools installed for other users. You use a new account or a new Mac.
- The agent holds the Mac awake for the whole run. You keep it on power and awake.
- The agent starts the editor without a window, and it waits for the editor's ready line. You wait for
  the window.
- The agent checks the bundle with command-line tools the book does not ask a person to run: the
  executable is arm64 only, the signature is ad-hoc with no team, there is no stapled ticket, and
  Gatekeeper's verdict is recorded. You check the app's kind in Get Info (row 13).
- The agent ends the editor with `agent.shutdown`. You quit it.

## After the run

Delete the user account you made for the run (**System Settings ▸ Users & Groups**), or, on a Mac you keep,
the engine folder, `rooftop_run`, `~/.cargo`, `~/.rustup` and the game in `Applications`. The game's own
files are listed on [Installing a game on a Mac](../user-guide/install-macos.md).

## Keeping this page right

`cargo test -p regia_cli --test clean_machine_macos_person_checklist` runs the agent script's dry run
and checks five things:

- The checklist has one row for each step of the agent's plan, in the plan's order.
- Every book row names and links the page and section the script reads.
- The record form lists the same rows.
- The page copies none of the plan's commands.
- The book's contents list this page, and every link on it resolves.

If the agent script gains, loses or reorders a step, the test fails until this page follows.
