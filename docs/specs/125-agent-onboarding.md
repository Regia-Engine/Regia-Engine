# 125 — Agent onboarding: point an AI assistant at the repository and get a working Regia install

Status: design (ADR-10128, proposed). Written 2026-11-20 by the spec-agent-onboarding work at the v0.7 roll-up
`4cf3c2caa`. No engine code changes with this spec; the build changes of § 14 implement it, each with acceptance tests
that fail on its base. Plan row: `plan-v07-to-v10.md` § 2.3 item **O** (agent onboarding); exit bar: v0.9 (§ 12).

Owner request (2026-11-20): *"When we do ship this a new user should be able to point their claude at our repo and then
that claude can easily figure out what we are and how to install and use Regia easily and install it on their local
system, using their local hardware if possible, asking the user how they want to set it up as they go, local first
claude second or claude orchestrates, or whatever you think is valid here."*

Provenance marks, as in spec 120: **[REG]** exists in Regia today and is reused; **[NEW]** a Regia design decision whose
reasoning is here and in ADR-10128; **[PUB]** follows a cited public convention (§ 15). Nothing here comes from another
engine's code or documentation.

## 1. Goal and scope

A person who has never used Regia gives their AI assistant one thing, the repository URL (or an unpacked release
folder), and one sentence ("set Regia up for me"). The assistant must be able to:

1. say what Regia is in a few sentences, from files at the repository root, without reading the internal design docs;
2. find out what the machine is (OS, CPU, RAM, GPU, drivers, graphics APIs, disk, toolchains) with one command;
3. ask the user a short, fixed set of questions, each once (§ 7), and the few consents the law of the land and common
   sense require (licence, downloads with their size, anything that needs admin rights);
4. install Regia on that machine, using that machine's GPU, through steps that are idempotent, resumable and never
   escalate privileges on their own (§ 6);
5. create a first project from a template, build it, open the editor on the quality tier the hardware supports, and
   prove it works (a running sample, a screenshot);
6. continue in the working mode the user picked (§ 3): teach while the user drives, connect to the editor as a
   co-pilot, or build the game end to end through the agent protocol.

In scope: the files at the root of the shipped tree (§ 4), the assistant skills and MCP configuration template (§ 5),
the machine-readable setup flow (`regia doctor --json` additions, `regia setup`, `regia licence`) (§ 6), the question
script (§ 7), licence, privacy and uninstall rules (§§ 8 to 10), how the internal builder manual leaves the public
export (§ 11), and the fresh-machine acceptance run (§ 12).

Not in scope: offline installs (the first build needs crates.io; a vendored-crates archive is a later, additive
option), a hosted service, an account system, a graphical installer, a package-manager package (they may come
later and would call the same `regia setup` steps), installing GPU drivers (Regia reports and links; the user installs
them), and choosing the licence model or the public-release date (project decisions; § 16).

**Vendor neutrality.** Regia needs no account and no cloud service, and the onboarding must work with any assistant
that can read files and run commands, and (for modes 2 and 3) any client of the Model Context Protocol, including
clients that run a local model. The root `AGENTS.md` is the vendor-neutral entry point. Claude Code gets first-class
extras (`CLAUDE.md`, project skills, a `.mcp.json` template) because the maintainers asked for it by name, but nothing in the
flow depends on them: every skill is a thin wrapper over `AGENTS.md` sections and `regia` commands.

## 2. Three questions that the word "local" mixes up

"Local first" can mean three different things. The design keeps them apart, so the assistant asks only the one that
matters [NEW]:

| Axis | Values | Who decides |
|---|---|---|
| Where Regia runs | Always the user's machine. The engine, the editor, the builds and the agent protocol never leave it. There is no cloud mode to choose. | fixed |
| Who drives | Mode 1 (the user), mode 2 (the user, with the assistant connected to the editor), mode 3 (the assistant, the user decides) (§ 3) | the user (question Q5) |
| Which assistant | Whatever the user is already talking to: a cloud model or a local one. The onboarding never asks the user to switch, and never recommends a vendor. | already chosen |

The only place the third axis matters is the MCP client configuration file in modes 2 and 3 (§ 5.3), and the
assistant knows which client it is running in. If it cannot tell, it asks (Q5b).

## 3. The three working modes

The assistant offers all three, recommends mode 1 to a user who says nothing, and lets the user switch later by saying
so ("connect to my editor", "take over", "stop touching my project"). Switching is one command (§ 6.6).

### 3.1 Mode 1: local-first (default)

The user drives. The assistant installs Regia, runs the checks, creates the first project, opens the editor, and then
teaches: it explains what is on screen, points at book pages, answers questions, and runs `regia` commands the user
asks for. It does not connect to the running editor, and it edits the project only when the user asks for a specific
change. No MCP configuration is written.

### 3.2 Mode 2: co-pilot

Mode 1, plus the assistant connects to the running editor through `regia mcp` (stdio) or `regia mcp --http` [REG]. It
can inspect the scene, take screenshots, play-test with `play.wait_until` and `play.expect`, and make edits when asked.
The project's `.regia/agent.toml` gets the `read`, `play` and `edit_scene` profiles [REG]. `play` runs the user's own
game, which is code execution (spec 23 § 5), but only of the project the user just created and watches; `build` and
code edits are granted only when the user says so. The MCP client
configuration is written only after the user consents (§ 5.3). Every agent edit lands on the editor's undo stack and in
the Agent Changes panel [REG], so the user can see and revert it.

### 3.3 Mode 3: assistant orchestrates

The assistant builds the game end to end through the agent protocol: it writes code and content, builds, runs tests,
takes screenshots, compares, iterates, and reports. The user is asked only for decisions (genre, look, scope, a choice
between two directions shown as screenshots) and for the consents of § 6.4. The project gets the profiles of mode 2
plus `assets` and `build`. Goldens stay the user's: an assistant proposes, only the user accepts at a terminal
(`regia golden accept`, [REG]). The assistant keeps a short decision log in the project (`docs/decisions.md` of the
game; the assistant creates it, the templates do not ship one) so the user can read why things are the way they are.

### 3.4 What the modes share

All three run the same install (§ 6) and the same question script (§ 7). Modes differ only in step `connect` (§ 6.3)
and in what the assistant does afterwards. The question that picks the mode (Q5) comes after the licence and install
questions, because a user who stops after installing still has a working engine.

## 4. Root entry files of the shipped tree

The private repository's root `AGENTS.md` and `CLAUDE.md` are the building agent's manual. A user's assistant opening
the shipped tree must land on user-facing instructions instead. The shipped tree is a clean export (owner 2026-11-08),
so the user-facing files are kept in the private repository under `dist/public-root/` and copied over the root by the
export (§ 11). In the private repository nothing at the root changes for the builders.

| Shipped path | Source in the private repo | Generated? | Purpose |
|---|---|---|---|
| `AGENTS.md` | `dist/public-root/AGENTS.md` | no | The vendor-neutral entry point for any assistant (§ 4.1) |
| `CLAUDE.md` | `dist/public-root/CLAUDE.md` | no | One line, `@AGENTS.md`, plus a pointer to the skills (§ 4.2) |
| `llms.txt` | `cargo xtask llms-txt` | yes | Index of the book for assistants (§ 4.3) |
| `llms-full.txt` | `cargo xtask llms-txt` | yes | The user-facing book in one file (§ 4.3) |
| `README.md` | `dist/public-root/README.md` | no | Human front page with "Set up with your AI assistant" (§ 4.4) |
| `.claude/skills/regia-*/SKILL.md` | `dist/public-root/.claude/skills/` | no | Claude Code project skills (§ 5.1) |
| `dist/mcp/` templates | `dist/public-root/dist/mcp/` | no | MCP client configuration templates (§ 5.3) |

The same overlay is applied by `regia engine package` [REG, extended], so a licensee who unpacks a release archive and
opens it with an assistant gets the same entry files as one who clones the public repository.

### 4.1 `AGENTS.md` for users

Short (at most 200 lines; a test counts them), written for an assistant, readable by a person. Sections, in order:

1. **What Regia is** (5 sentences at most): an editor-first 3D and 2D game engine written in Rust, for Linux, Windows,
   Android and macOS, whose editor and games can be driven by AI assistants through the agent protocol and MCP. Games
   are Rust projects. Everything runs on the user's machine; no account is needed.
2. **Rules for assistants** (the non-negotiables, § 4.1.1).
3. **Setting Regia up**: the flow of § 6 in seven numbered steps (one per question, with the bootstrap after Q3), each one command, with the question script of § 7 by
   id. The full script lives in the book page `book/agents/onboarding.md`; `AGENTS.md` carries the ids, the order and
   the default answers.
4. **Working modes**: § 3 in a table.
5. **Everyday commands**: `regia new`, `regia run`, `regia editor`, `regia mcp`, `regia agent call`, `regia doctor`,
   `regia package`, each with one line.
6. **Where to read more**: `llms.txt`, the book's `start/` chapter, the agent guide (`agent.guide` method, or
   `book/agents/`), troubleshooting (`regia-troubleshoot` skill or `book/agents/onboarding.md` § Troubleshooting).
7. **Uninstall**: one paragraph and the command (§ 10).

#### 4.1.1 Rules for assistants (verbatim intent; wording settled by the docs work item)

- Ask the questions of the setup script one at a time, each once, and label each with its number and id
  ("(Question 3 of 7 · install_from)"); label each consent with its step id ("(Consent · rust_toolchain)").
  Use the default answer when the user says "you decide" or "defaults", and say which default you used.
- Never accept the licence for the user. Show the summary (`regia licence show`) and ask the user to run
  `regia licence accept` themselves, in their own terminal, or to accept it in the editor's first-run dialog (§ 8).
- Never run a command that needs administrator rights (`sudo`, `doas`, `pkexec`, an elevated PowerShell, an installer
  that raises a UAC prompt). Show the exact command `regia setup` printed, say why it is needed, and let the user run
  it. Then continue with `regia setup` (it re-checks).
- Never download anything without first telling the user what, from where, and how large (`regia setup --plan` gives
  the sizes), and getting a yes for that step.
- Do not send the user's files, paths or hardware details anywhere except to answer the user. Prefer
  `regia doctor --json --redact` when you need to quote it.
- Do not change files outside the engine folder, the projects folder the user chose, and the configuration files
  `regia setup` names in its plan.
- Do not edit the engine's own source unless the user asks; games live in their own projects.
- In mode 1, do not connect to the editor or edit the project unasked. In modes 2 and 3, edits go through the agent
  protocol where it has a method, so they land on the undo stack.
- If a step fails, run `regia setup --plan --json` again and follow the `fix` it gives; do not improvise system changes.
- Never write Regia's setup state file yourself, and never use GUI automation (simulated clicks or keys) on Regia's
  windows during setup.
- Never pipe a downloaded script into a shell.

### 4.2 `CLAUDE.md`

```markdown
@AGENTS.md

Claude Code: the project skills in `.claude/skills/` (regia-setup, regia-new-project, regia-connect-editor,
regia-troubleshoot) run the steps of AGENTS.md. Use them when the user asks to set up, start a project, connect
to the editor or fix a problem.
```

Nothing else: the content lives in `AGENTS.md`, so a vendor-neutral assistant and Claude Code read the same rules.

### 4.3 `llms.txt` and `llms-full.txt` [PUB]

Both follow the public llms.txt proposal (§ 15): `llms.txt` is Markdown with an H1 (`# Regia Engine`), a block-quote
summary (the § 4.1 item 1 text), then H2 sections of link lists, `- [Title](url): one-line description`. Sections:
"Start here" (`AGENTS.md`, `book/start/assistant-setup.md`, `book/start/install.md`, `book/getting-started.md`),
"Agent guide" (every `book/agents/*.md` page in `book/SUMMARY.md` order), "User guide", "Systems", "Reference", and an
"Optional" section (the source-level docs a contributor needs) that an assistant with a small context may skip.

`llms-full.txt` is the user-facing book (the chapters `SUMMARY.md` lists under start, user guide, agent guide and
systems; not `docs/`) concatenated in `SUMMARY.md` order, each page preceded by a `<!-- source: book/... -->` line, with
relative links rewritten to repo-root-relative paths. The xtask records the byte size in `llms.txt`'s header
comment, so an assistant can decide whether to load it whole.

Generation: `cargo xtask llms-txt` writes both (in the private repository into `dist/public-root/`, so the private
root stays the builders'; the export regenerates them for the exported tree); `cargo xtask llms-txt --check` fails
when either is stale, when a linked page does not exist, or when a page title or description is missing (the
description is the first sentence of the page). The check runs in `cargo xtask preflight` once the files exist. Link
targets are repository-relative paths in the private repo; the export may rewrite them to the public book URL when the
owner publishes one (`url_base` in `dist/public-export.toml`, § 11).

### 4.4 README section "Set up with your AI assistant"

Placed right after the one-paragraph description, before any build instructions:

> **Set up with your AI assistant.** Open this folder (or paste this repository's URL) in any AI coding assistant that
> can run commands, and say *"Set Regia up for me."* It reads `AGENTS.md`, checks your machine with `regia doctor`,
> asks you a few questions (which platforms, how you want to work with it, which template), and installs Regia on
> your machine. Nothing is sent anywhere by Regia, it never runs administrator commands for you, and you accept the
> licence yourself. Prefer doing it by hand? Follow [Installing Regia Engine](book/start/install.md).

Followed by a three-row table of the modes (§ 3) and a link to `book/start/assistant-setup.md`.

## 5. Assistant integration files

### 5.1 Claude Code project skills

Four skills under `.claude/skills/<name>/SKILL.md` in the shipped tree (YAML front matter `name` and `description`,
Markdown body), following Claude Code's documented project-skill layout (§ 15). Each body is short (at most 120 lines),
links the `AGENTS.md` section it implements, and runs `regia` commands; none duplicates rules from `AGENTS.md`.

| Skill | Description (trigger) | Body |
|---|---|---|
| `regia-setup` | Set up Regia Engine on this machine: check hardware, ask the setup questions, install, verify. Use when the user asks to install or set up Regia, or opens this repository for the first time. | § 6 flow in § 6.1's order: intro, Q1 from OS facts, Q2 (agreement), Q3, then the prerequisites and the bootstrap (§ 6.1), the binding licence acceptance by the user, `regia doctor --json --redact` (Q1 confirmed), Q4 to Q7, `regia setup --plan --json`, the consents, `regia setup run --steps ...`, verify, then hand over to `regia-new-project` or stop. Resumes from `regia setup status --json` when a state file exists. |
| `regia-new-project` | Create a new Regia game project from a template and open it in the editor. | Q6 and Q7 if not answered, `regia new`, the warm build step, `regia editor`, the first-agent check of `book/start/first-agent-check.md` in mode 2 or 3. |
| `regia-connect-editor` | Connect this assistant to a running Regia editor or game over MCP (co-pilot or orchestrate mode). | Consent, `regia setup connect --client claude-code --project DIR` (writes `.mcp.json` in the game project), then the hand-off of § 5.3 (a new session in the project folder, the user approves the project server), `agent.hello` through MCP, a screenshot. Disconnect: `regia setup connect --remove`. |
| `regia-troubleshoot` | Diagnose a failed Regia install, build, editor start or MCP connection. | `regia doctor --json`, `regia setup status --json`, `regia logs`, the troubleshooting table of `book/agents/onboarding.md` keyed by error code; never system changes without the § 4.1.1 consents. |

The skills are copied into the export only (§ 11): they never sit under the private repository's root `.claude/`, so
the builders' sessions never load them.

### 5.2 Other assistants

A vendor-neutral assistant reads `AGENTS.md` and `llms.txt`. Assistants that support a skills or rules directory of
their own are not given extra files in v0.9: every skill's body is a section of `book/agents/onboarding.md`, so a user
of another assistant can point it there. (Adding more client-specific files later is an additive change to
`dist/public-root/`.)

### 5.3 MCP client configuration

Regia's MCP surface is unchanged [REG]: `regia mcp --project DIR [--attach|--headless]` over stdio, or
`regia mcp --project DIR --http` with a bearer token (`book/agents/mcp-http.md`).

`regia setup connect` writes the client configuration only after consent. The default scope is the game project.
`--scope user` writes a documented user file and is never the default (ADR-16420):

| `--client` | File written | Content |
|---|---|---|
| `claude-code` | `<project>/.mcp.json` (Claude Code's project-scope MCP file; Claude Code asks the user to approve a project server before using it) | `{"mcpServers": {"regia": {"command": "<absolute path of regia>", "args": ["mcp", "--project", "<absolute project path>"]}}}` |
| `generic-stdio` | nothing; prints the JSON block above and the command line | for any client that launches stdio servers |
| `generic-http` | nothing; starts nothing; prints `regia mcp --project DIR --http` and how to read the URL and token with `regia mcp token` | for clients that cannot launch a process |
| `codex` | `<project>/.codex/config.toml` (trusted projects only). `--scope user` writes `~/.codex/config.toml` | TOML table `[mcp_servers.regia]` with `command` `regia`, `args` `["agent", "--stdio"]`. Alternative: `codex mcp add regia -- regia agent --stdio` |
| `gemini-cli` | `<project>/.gemini/settings.json`. `--scope user` writes `~/.gemini/settings.json` | JSON object `mcpServers.regia` with `command` and `args`. The client's docs warn against underscores in server names; the name is `regia`. Alternative: `gemini mcp add regia regia agent --stdio` |
| `vscode` | `<project>/.mcp.json` (read only when `chat.mcp.workspaceRootConfig.enabled` is on). `--scope user` writes `$COPILOT_HOME/mcp-config.json`, or `~/.copilot/mcp-config.json` | JSON object `mcpServers.regia` with `type` `stdio`, `command` and `args`. Shares `.mcp.json` and the key `regia` with `claude-code`; writing one replaces that entry |
| `vscode` with `--vscode-legacy` | `<project>/.vscode/mcp.json` only (not with `--scope user`) | older editor-managed file, top-level `servers`, `type` required. Deprecated; the vendor announced removal for 2027-02 |

An existing client file is merged: Regia adds or replaces only its own `regia` entry and keeps the rest byte-for-byte in
order (a test writes into a file with two other servers; TOML also keeps comments). `--remove` deletes only that entry
and copies the previous file to `<name>.bak` first. `--dry-run` prints a diff and writes nothing. Claude Code still
writes the absolute path of `regia` because a client's environment may not have the user's `PATH`. Codex, Gemini CLI
and VS Code write the bare command `regia` with args `agent` and `--stdio`, which is the shape those clients document
(`regia agent --stdio` serves the same stdio MCP server as `regia mcp` and does not pass `--headless`). The user can
edit `command` to an absolute path. `~` is the home directory (`USERPROFILE` on Windows). User files are written only
with `--scope user` (ADR-16420). Cursor has no writer: configure it by hand per the client's docs. The template for
Claude Code lives in the shipped tree at `dist/mcp/regia.mcp.json.example` with a comment-free JSON body and a sibling
`README.md`.

The project's `.regia/agent.toml` profiles for the chosen mode (§ 3) are written by the same step, through the
existing permission file format [REG]; no format change.

**Hand-off.** A client reads its project MCP file when a session starts in that folder, and the setup session was
started in the engine folder (or nowhere). So connecting is a hand-off, said plainly to the user: "I wrote the editor
connection into your project. Start a new session of your assistant in `<project>` and approve the `regia` server when
it asks; tell it 'continue Regia setup' and it resumes from `regia setup status`." The new session reads the same
`AGENTS.md` rules (the template's project root carries a short `AGENTS.md` pointing at the engine's; work item 43) and the
state file, so it asks nothing again. Clients that can add a server to the running session may do so instead; the spec
does not depend on it. The acceptance harness approves the project server through the client's documented settings
for the test account, never by editing the user's real configuration.

## 6. The setup flow

### 6.1 Bootstrap (before `regia` exists)

The bootstrap is the only part not driven by `regia setup`, because nothing of Regia runs yet. `regia_cli` depends on
most of the engine, so even the from-source bootstrap is a full engine build: everything that build needs must be in
place before the first `cargo` command, and `AGENTS.md` § 3 carries it as a per-OS table (the same rows the
`system_packages`, `windows_build_tools` and `xcode_clt` steps check later, kept equal by the onboarding lint):

| OS | Prerequisites before the first build (each one an admin command the user runs, shown with the reason) |
|---|---|
| Linux | A C/C++ compiler and the development headers: Debian/Ubuntu `build-essential` plus the `book/start/install.md` § 2 row; Fedora `gcc gcc-c++ make` plus its row; Arch `base-devel` plus its row. `git` for the source path |
| Windows | Visual Studio Build Tools with the C++ workload (before `rustup-init` runs, so rustup never offers to install Visual Studio itself). No `git` needed: Windows uses the source archive, not a clone |
| macOS | The Xcode command-line tools (`xcode-select --install`, a system dialog; it also provides `git` and the linker) |

Rust: the assistant downloads the `rustup-init` binary for the host from the Rust distribution server and checks it
against the `.sha256` file published next to it; it never pipes the `curl ... | sh` installer into a shell. It sets
`RUSTUP_AUTO_INSTALL=0` (rustup 1.28.1 and later) for every command it runs in the engine folder, so the first `cargo`
call cannot silently install the toolchain and the targets `rust-toolchain.toml` lists; the toolchain is installed
explicitly, after the download consent. Because `rust-toolchain.toml` lists the Android and Windows targets for the
builders, work item 41 measures what the pinned rustup installs from it and the plan states that size honestly under
`rust_toolchain` (or, if the owner agrees, the shipped toolchain file lists only the host target and `regia setup`
adds the cross targets the `targets` answer needs: § 16 Q6).

The first build fetches the locked crates from crates.io: a `download` consent with the size the release index states
for that version (measured when the release is cut), shown before the build starts.

**Read first, download later.** Given a repository URL, the assistant first reads `AGENTS.md` (and `llms.txt` if it
wants more) over the web when it can, without cloning, says what Regia is, and asks Q1 to Q3 (§ 7) before it downloads
anything. The user naming the repository is consent to read those files; it is not consent to a multi-gigabyte
download. The first download (the release archives, or a shallow `git clone --depth 1` for the source path) is a
`download` consent like any other, with the size the release index or the hosting service states. An assistant that
cannot read the web asks for the clone consent first and says it needs the files to continue.

`regia` cannot set itself up before it exists. Two bootstrap paths, both documented step by step in
`book/start/assistant-setup.md` and `AGENTS.md` § 3:

- **From a release archive (recommended when one exists for the OS and CPU).** A release ships, next to the source
  archive of spec 94 [REG], one *tools archive* per host triple: `regia-tools-<version>-<triple>.tar.gz` (`.zip` on
  Windows) holding `regia` and `regia-editor` built in release mode, plus a `regia-release-hashes.txt` listing the
  size, SHA-256 and BLAKE3 of every archive. SHA-256 is there because the stock tools of all three systems check it
  before any Regia binary exists (`sha256sum`, `shasum -a 256`, `Get-FileHash`); BLAKE3 is the hash
  `regia-engine.release.ron` already uses per file [REG] and the one `regia setup` checks afterwards. The list is
  signed per the release's signing policy (spec 94; macOS notarization per ADR-8821's plan). The assistant downloads
  both archives (after the download consent, with their sizes), verifies the SHA-256 with the stock tool, unpacks
  the source into the engine folder and the tools into `<engine>/bin/`, then runs `<engine>/bin/regia setup`. The
  tools archive saves the cold build of the editor (tens of minutes; § 6.2's table); it does not remove the need for
  Rust, because games are Rust projects that path-depend on the engine source.
- **From source** (when the user asks, or no tools archive matches the host). After the prerequisites above, the
  assistant installs rustup from the checked `rustup-init` binary (a user-level install on every OS), installs the
  pinned toolchain, fetches the source (a shallow clone on Linux and macOS, the source archive on Windows), and runs
  `cargo run --release -p regia_cli -- setup --plan --json` in the engine folder: that builds `regia` (the crates.io
  consent above) and prints the plan.

The bootstrap is where an assistant is most tempted to improvise; `AGENTS.md` therefore gives the exact commands per
OS, and the acceptance run (§ 12) exercises them (it serves the archives and the repository over local HTTP, so the
download, check and unpack steps really run).

**Finding the engine from a prebuilt `regia`.** Today `regia new` finds the engine through the checkout the binary was
built from (`build_checkout()`, a compile-time path), which does not exist on a user's machine. Lane 41 changes the
resolution order to: `--engine-source`; the engine folder next to the running binary (`current_exe()/..`, the tools
archive layout `<engine>/bin/regia`); the state file's `engine_dir`; then the build checkout. The `project` step always
passes `--engine-source path:<engine_dir>`. The Linux tools are built against the glibc floor the packaging already
checks (Steam Linux Runtime 3.0, glibc 2.31, `xtask dist`'s ELF check [REG]) so they start on older distributions.

**Calling `regia` before `PATH` knows it.** Until the `path` step has run and a new shell is open, `regia` is not on
anyone's `PATH`. Every `user_command` the plan prints is therefore an absolute path (`<engine>/bin/regia licence
accept`, or `<engine>/target/release/regia ...` on the source path), the state file records `regia_path`, and
assistants call `regia` by that absolute path for the rest of the session. Bare `regia setup` (no subcommand) prints
the plan as text, the same as `regia setup --plan`.

### 6.2 `regia doctor --json` additions

Doctor JSON stays `schema: 1` (additive keys; spec 23's rule for agent-facing documents) [REG, extended]. New:

- a `host` section, always run (it costs no subprocess beyond the GPU probe the `gpu` section already makes):

| Check name | Detail | Codes |
|---|---|---|
| `os` | name, version, kernel or build, architecture | `ok`, `os_unsupported` (fail: not Linux or Windows on x86_64 or aarch64, FreeBSD on x86_64, nor macOS on Apple Silicon), `os_arch_unsupported` (fail: macOS on x86_64; macOS ships for Apple Silicon only, ADR-8821; FreeBSD on aarch64, ADR-15360), `os_too_old` (fail: macOS older than 13 Ventura, ADR-8821 item 2; FreeBSD older than 14, ADR-15360) |
| `cpu` | model, physical cores, logical threads | `ok`, `cpu_few_threads` (warn: under 4 threads; cold builds take hours) |
| `memory` | total and available RAM | `ok`, `ram_low` (warn: under 16 GiB; parallel builds are limited), `ram_too_low` (fail: under 8 GiB; the editor build does not fit) |
| `gpu` (one per adapter) | name, vendor id, device id, VRAM, driver name and version, backend, device class (discrete, integrated, software) | `ok`, `gpu_software_only` (warn: only a software rasterizer: everything works, slowly), `gpu_none` (fail: no adapter at all). The driver version is reported only; a known-bad-driver list is a later, additive check (no such table exists today) |
| `graphics_api` | which of Vulkan, Metal, DX12 an adapter was created with | `ok`, `vulkan_missing` [REG], `dx12_missing` (warn on Windows) |
| `display` | a display server or a window system is present (Linux: Wayland or X11 env; others: always) | `ok`, `display_none` (warn: headless machine; the editor needs one, `regia editor --headless` and games under `xvfb-run` still work) |

- a top-level `recommended` object, computed by the same table the game's first launch uses
  (`regia_render::quality::detect` with the built-in `GpuTierTable`, [REG]), so the doctor and the game agree:

```json
"recommended": {
  "adapter": "NVIDIA GeForce RTX 4070 (Vulkan)",
  "quality_tier": "High",
  "install_tier": "high",
  "rule": "nvidia_rtx_5070_4070",
  "evidence": "by_class",
  "reason": "(the table row's reason text)",
  "build_jobs": 12,
  "cold_build_minutes": [25, 45]
}
```

  `install_tier` is the smallest built-in install tier (`regia_framework::install_tier`, ADR-8036) whose `preset_max`
  is at least `quality_tier` [NEW] (VeryLow and Low → `minimal`, Medium → `low`, High → `high`, Ultra → `ultra`).
  `build_jobs` is the logical thread count, capped so each job has 2 GiB of available RAM. `cold_build_minutes` is a
  range from a fixed table keyed by threads (documented on the book page, not measured at doctor time; never asserted
  in a test against a clock). `recommended` is `null` when there is no adapter.

- `--redact`: replaces the user's home directory with `~` and the user name with `<user>` in every `detail` and
  `fix`, and drops serial-number-like values (adapter UUIDs). The skills use it whenever they quote the output.

On a machine with more than one adapter (a laptop with integrated and discrete GPUs), `recommended.adapter` names
the one the editor and games will use: they request the high-performance adapter [REG], and the doctor applies the
same preference, so criterion 2 of § 12.3 compares like with like. When the high-performance request still yields the
integrated GPU (some laptop power settings), the doctor says so (`gpu_discrete_unused`, warn) and prints the OS
setting that changes it.

The default platform set gains `host` (it is always included, also under `--platform gpu`). The text report prints the
`recommended` block last. Exit codes are unchanged (a `fail` in `host` exits 1).

### 6.3 `regia setup`

A new subcommand of `regia_cli`. It plans and runs *steps*. A step is a unit with a stable id, a check (is it done
already?), an action, and a consent class. All steps are idempotent: running a done step again is a no-op that
reports `done`.

```console
$ regia setup --plan --json                        # what would happen, with sizes and consents; changes nothing
$ regia setup run --steps rust_toolchain,build_tools --yes
$ regia setup run --yes                             # runs only steps that need no consent (see § 6.4)
$ regia setup status --json                         # the state file: what ran, when, with what result
$ regia setup connect --client claude-code --project ~/RegiaProjects/my_game --mode copilot
$ regia setup uninstall --plan --json               # § 10
```

Plan input comes from flags or from a saved answers file (`regia setup answers set key=value`, stored in the state
file), so an assistant that resumes a session does not ask again:

| Answer key | Values | Default |
|---|---|---|
| `install_from` | `release`, `source` | `release` when a tools archive exists for the host triple, else `source` |
| `engine_dir` | a path | Linux `~/.local/share/regia/engine-<version>`, macOS `~/Regia/engine-<version>` (no space in the path: some build scripts and the NDK break on one), Windows `%LOCALAPPDATA%\Regia\e<version>` (short, for the path-length limit); for a git clone: the clone itself |
| `targets` | subset of `desktop`, `android`, `windows_cross`, `deck` | `desktop` |
| `mode` | `local`, `copilot`, `orchestrate` | `local` |
| `client` | `claude-code`, `generic-stdio`, `generic-http`, `codex`, `gemini-cli`, `vscode` | detected from the environment, else asked |
| `template` | a template id of `regia new` (`blank`, `first_person`, `third_person`, `top_down`, `net-game` (`net_game` also accepted), `quick`; `regia new --list-templates --json` is new, work item 41, with a one-line description per template) | `first_person` |
| `projects_dir` | a path | `~/RegiaProjects` (Windows: `%USERPROFILE%\RegiaProjects`) |
| `project_name` | a name | `My Game` |

Step catalogue (order of the plan; `targets` and `mode` drop the steps they do not need):

| Id | Does | Consent class | Admin? | Download |
|---|---|---|---|---|
| `licence` | checks that the licence of this release was accepted (§ 8) | `user_only` | no | none |
| `system_packages` | Linux: checks the compiler and development headers of § 6.1's table and prints the distribution's command (required: nothing builds without them) | `admin` (printed, never run) | yes | by the package manager |
| `diagnostic_tools` | Linux: `vulkan-tools` and `spirv-tools` (optional: `vulkaninfo` for the doctor, `spirv-val` for shader tests) | `admin` (printed, never run) | yes | by the package manager |
| `gpu_driver` | checks that a hardware adapter with a working driver exists (doctor's `host` section); prints the vendor's download page | `admin` (printed, never run) | yes | by the user |
| `windows_build_tools` | Windows: checks MSVC Build Tools with the C++ workload; prints the installer command line | `admin` (printed) | yes | ~2-6 GB by the installer |
| `xcode_clt` | macOS: checks the Xcode command-line tools; prints `xcode-select --install` | `admin` (printed) | yes (system dialog) | ~1-2 GB by Apple |
| `rust_toolchain` | with rustup: `rustup toolchain install` of `rust-toolchain.toml` with its components and the targets of `targets`. Without rustup but with a distribution `rustc` of the pinned version: `done` for desktop targets (doctor's `rustup_missing` warning stands; cross targets need rustup and the plan says so). Otherwise: install rustup at user level. Never removes or shadows a distribution Rust without saying so | `download` | no | sizes from rustup's channel manifest; fallback: the published table on the book page |
| `engine_archive` | release path: downloads and verifies the source and tools archives into `engine_dir` | `download` | no | the archive sizes from the release manifest |
| `build_tools` | source path: `cargo build --release -p regia_cli -p regia_editor` | `download` (cargo fetches the locked crates from crates.io on the first build) | no | estimated from the crate count in `Cargo.lock` (`estimate: true`); then local work |
| `path` | adds `<engine>/bin` (or `target/release`) to the user's `PATH`: shell profile on Linux/macOS, the user `Path` on Windows | `write_outside` | no | none |
| `android_sdk`, `platform_tools`, `android_ndk`, `jdk`, `gradle`, `cargo_ndk`, `android_targets` | the Android tools of `book/start/install.md` § 5 (`regia doctor --platform android` checks each), into user-level folders | `download` each | no | from the vendor manifests; NDK ~1.5-2 GB, SDK parts ~0.5-1 GB, JDK ~200 MB, Gradle ~150 MB |
| `windows_cross` | Linux: `cargo-xwin`, the MSVC target, `clang-cl` per the doctor's windows section | `download` | `clang-cl` package: yes (printed) | per item |
| `deck` | `cargo-zigbuild` and zig | `download` | no | per item |
| `editor_prefs` | makes sure the new editor preference `render.quality_tier` is `auto` (its default) unless the user chose a tier: with `auto`, the editor runs the same detection on its live adapter as the doctor and the game (`regia_render::quality::detect`), so the tier is not copied from the doctor but computed again, and § 12.3 criterion 2 compares two independent results [REG file format, new key] | `none` | no | none |
| `project` | `regia new <name> --template <template>` in `projects_dir` | `none` | no | none |
| `warm_build` | `cargo build` of the new project (so the editor opens fast), then `cargo build` of its launcher with `regia run`'s own arguments (same package, features and profile, so the first `regia run` does not compile; ADR-10952), with `build_jobs` | `download` (`none` when `build_tools` ran: the crates are cached) | no | as `build_tools` on the release path |
| `connect` | modes 2 and 3 only: § 5.3 | `write_outside` | no | none |
| `verify` | `regia doctor --platform <host>` (plus `android` when targeted), then the loop of `book/start/first-agent-check.md` [REG] on the new project: `regia run` in the background, `agent.hello`, `play.wait_until` the template's ready condition, `seeing.screenshot` (checked not uniform), `quit.request`; under `xvfb-run` when `display_none`; in modes 2/3 also `agent.hello` through `regia mcp` | `none` | no | none |

`--plan --json` (schema 1) [NEW]:

```json
{
  "schema": 1, "kind": "regia_setup_plan", "engine_version": "0.9.0", "host": "linux-x86_64",
  "answers": {"install_from": "release", "targets": ["desktop"], "mode": "copilot", "template": "first_person"},
  "steps": [
    {"id": "licence", "state": "todo", "consent": "user_only", "admin": false,
     "summary": "Accept the Regia Engine licence (you, not your assistant)",
     "user_command": "regia licence accept", "download_bytes": 0, "disk_bytes": 0},
    {"id": "system_packages", "state": "todo", "consent": "admin", "admin": true,
     "summary": "Install build headers and Vulkan tools (Arch)",
     "user_command": "sudo pacman -S --needed pkgconf alsa-lib systemd-libs dbus libxkbcommon wayland vulkan-icd-loader vulkan-tools",
     "why": "the engine links ALSA, udev, D-Bus, xkbcommon and Wayland", "download_bytes": null, "disk_bytes": null},
    {"id": "rust_toolchain", "state": "todo", "consent": "download", "admin": false,
     "summary": "Rust 1.99.0 with rustfmt, clippy, rust-src", "source": "https://static.rust-lang.org",
     "download_bytes": 312000000, "disk_bytes": 1350000000, "depends_on": []},
    {"id": "editor_prefs", "state": "done", "consent": "none", "admin": false, "summary": "Editor quality: auto (High on this GPU)"}
  ],
  "totals": {"download_bytes": 1120000000, "disk_bytes": 9800000000, "admin_steps": 1, "needs_user": ["licence", "system_packages"]}
}
```

`state` is `done`, `todo`, `skipped` (not needed for these answers) or `blocked` (a dependency is not done; `blocked_by`
names it). `totals` also compares `disk_bytes` with the free space of each target volume (engine folder, projects
folder, rustup home): a shortfall adds `disk_short` with the volume and the missing bytes, and `run` refuses the steps
that would not fit (`download_no_space`) before downloading anything. `download_bytes`/`disk_bytes` are `null` only when no source states them (a package manager); the text form
says "size decided by your package manager". Every `admin` step has a `user_command` (the exact command) and a `why`.

`run` [NEW]:

- runs the named steps (`--steps a,b`) in plan order, skipping `done` ones, and stops at the first failure with a
  `fix`; with no `--steps`, it runs every `todo` step whose consent class is `none`;
- `--yes` answers the in-process confirmations of the named steps (for a non-interactive caller that already asked
  the user); without `--yes` and on a terminal, it asks per step, with the size, before each `download` or
  `write_outside` step;
- never runs an `admin` step: naming one in `--steps` prints its `user_command` and reports
  `needs_user` (exit code 3) [NEW]; it never invokes `sudo`, `doas`, `pkexec`, `runas`, `Start-Process -Verb RunAs`
  or an installer that elevates. One spawner runs every child process and refuses, by program base name and
  argument pattern (so an absolute path does not get past it): `sudo`, `su`, `doas`, `pkexec`, `run0`, `runas`, the
  Windows `sudo.exe`, `winget`, `msiexec`, the Visual Studio installer, `osascript` with `administrator privileges`,
  PowerShell with `-Verb RunAs`/`Start-Process` elevation, and GUI automation tools (`xdotool`, `ydotool`) aimed at
  Regia's licence dialog;
- never runs `licence` (only the user can, § 8): naming it reports `needs_user`;
- writes each step's result to the state file atomically after the step, so an interrupted run resumes at the next
  `todo` step; a download resumes from a partial file when the server supports ranges, and every downloaded file is
  checked against its published hash before use (`download_hash_mismatch`, the file is deleted): Regia's own archives
  by BLAKE3 from the release hash list; third-party downloads are delegated to the vendor's own installer where one
  exists (`rustup` verifies its toolchains, `sdkmanager` its packages), and the Android command-line tools archive is
  checked by the SHA-256 Google publishes for it (`sha2`, already in `Cargo.lock`, becomes a direct dependency of
  `regia_cli`; work item 41 adds the `docs/03` row);
- prints one JSON line per step event with `--json` (`{"step": "...", "event": "start|progress|done|failed|needs_user",
  ...}`), so an assistant can relay progress.

State file: `setup-state.json` in the editor's user config directory (`regia_editor`'s `user_config_dir()` resolver
[REG]: `REGIA_EDITOR_CONFIG_DIR`, else the platform default, the folder of `editor_prefs.ron`), moved to a shared
crate both the CLI and the editor call, so setup, the editor, `setup.status` and uninstall always agree on the folder.
Without a usable folder the resolver answers `config_dir_unresolved`, and for a network, device or verbatim path
`config_dir_remote`; setup then stops and writes nothing, there is no other folder it falls back to (ADR-16830). The
file has schema 1: answers, per-step `{state, at, result, code}`, the licence record (§ 8), and what setup itself
installed or wrote (for uninstall, § 10). Not a frozen content format: it is a per-user tool file, versioned, read
leniently (unknown keys kept), refused when newer than the reader (`setup_state_newer`).

Exit codes of `regia setup`: `0` done (or the plan printed), `1` a step failed, `2` usage error, `3` stopped at a step
that needs the user (licence or admin); `needs_user` lists them.

### 6.4 Consent classes [NEW]

| Class | Meaning | Who may approve |
|---|---|---|
| `none` | local work inside the engine folder, the projects folder or Regia's own config | nobody needs to |
| `download` | fetches bytes from the network; the plan gives source and size | the user, told the size; the assistant then passes `--steps` + `--yes` |
| `write_outside` | writes a file outside those folders (shell profile, `PATH`, `.mcp.json`) | the user, told the exact file and line |
| `admin` | needs elevated rights | only the user, by running the printed command |
| `user_only` | a legal act (the licence) | only the user, in their terminal or the editor's dialog |

The assistant asks consent per step id and passes exactly the consented ids in `--steps`. A blanket "yes to all" from
the user is allowed for `download` and `write_outside` after the assistant has shown the plan's totals; it never covers
`admin` or `user_only`.

### 6.5 Errors

Every failure has a stable lowercase code (spec 23's rule) and a `fix`. New codes (documented on
`book/agents/onboarding.md`): `setup_state_newer`, `setup_step_unknown`, `setup_needs_user`, `download_failed`,
`download_hash_mismatch`, `download_no_space`, `disk_short`, `setup_admin_refused` (the process spawner refused an elevation
tool: a defense in depth behind the step flags; every child process goes through one spawner with a deny list),
`archive_no_tools_for_host`, `engine_dir_not_empty`,
`engine_version_mismatch` (the tools archive and the source archive differ), `path_profile_unknown` (no shell profile
the step knows; it prints the line to add), `licence_not_accepted`, `licence_needs_user`, `licence_changed` (a new
release's licence text differs from the accepted one), `connect_client_unknown`, `connect_config_unparsable` (an
existing `.mcp.json` is not JSON; nothing is written), `verify_sample_failed`, `verify_screenshot_uniform`,
`verify_mcp_failed`, plus the doctor codes of § 6.2.

### 6.6 Switching modes later

`regia setup connect --mode copilot|orchestrate --client ... --project DIR` (writes) and
`regia setup connect --remove --project DIR` (back to mode 1: removes the `regia` MCP entry, resets
`.regia/agent.toml` to the template's default profile). The mode is recorded per project in the state file.

### 6.7 Agent-protocol surface

`regia setup` and `regia licence` are command-line tools, not protocol methods: they run before any app exists (the
same choice as `regia doctor`, ADR-1379). The running editor gains one read-only method, `setup.status` [NEW], which
returns the state file's summary (answers, mode of this project, licence version accepted, the doctor's recommended
tier and adapter) and the live facts: the editor's adapter (name, vendor id, device id, backend), the tier its
renderer actually applied and why (`auto` detection or the user's choice), and `render.quality_tier`, so an assistant connected in modes 2 and 3 can confirm the editor runs on the
recommended tier without leaving MCP. Book page: `book/agents/onboarding.md`; COVERAGE rows for the method and the
three commands.

## 7. The question script

The assistant asks these in order, each at most once per setup (the answers are saved, § 6.3), labeled "(Question N of 7
· <id>)" (Q5b, when asked, is "(Question 5b · client)"). A question is skipped when its answer is already known (from the state file
or because the user stated it). The acceptance run (§ 12) checks the order and the once-only rule by the ids.

| # | Id | Ask | When | Default | Saved as |
|---|---|---|---|---|---|
| — | `intro` | (not a question) Say what Regia is in at most 5 sentences, that it runs on this machine and needs no account, and that you will ask about 7 questions | always, first | — | — |
| Q1 | `machine` | "This looks like *Linux x86_64, AMD Ryzen 9 (16 threads), 32 GB RAM, NVIDIA RTX 4070 12 GB, 400 GB free*. Set Regia up on this machine?" (from `regia doctor --json --redact` when `regia` exists, else from the OS, then confirmed after bootstrap) | always | yes | — |
| Q2 | `licence` | Show the licence summary (from `licence.ron`, readable over the web or in the clone before any `regia` exists; `regia licence show --summary` afterwards) and ask nothing: the engine is MPL-2.0 (`requires_acceptance: false`, ADR-10225), so setup never stops here (§ 8 outcome). Only a `licence.ron` with `requires_acceptance: true` would need the user's own `regia licence accept` (or the editor dialog) once `regia` exists; the assistant never accepts for the user. | every setup (shown, not asked) | — (no default) | the licence record |
| Q3 | `install_from` | "Install from the prebuilt release (faster, ~N MB) or build from source (~M min)?" and where (`engine_dir`, default shown) | when a tools archive exists for the host; else say it builds from source and ask only where | `release` | `install_from`, `engine_dir` |
| Q4 | `targets` | "Which platforms do you want to build games for? This machine (*Linux*) is always included. Android adds ~3 GB of downloads; Windows builds from Linux ..." | always | this machine only | `targets` |
| Q5 | `mode` | The three modes of § 3, one line each, "you can switch any time" | always | 1 (local-first) | `mode` |
| Q5b | `client` | "Which assistant app should the editor connection be set up for?" | modes 2/3 and the client is not detectable | `generic-stdio` | `client` |
| Q6 | `template` | The templates, one line each, with a recommendation from the user's stated goal if any | always | `first_person` | `template` |
| Q7 | `project` | "Name the project and where to keep projects" | always | `My Game`, `~/RegiaProjects` | `project_name`, `projects_dir` |

Consents are separate from questions and are asked when the step comes up (not batched into the questions), each once
per step id: one per `download` step (or one for the plan's download total if the user prefers), one per
`write_outside` step, one per `admin` command (showing the exact command and the reason). The user's answer "you decide"
to any question takes the default and the assistant says which.

A user who stops after Q2 has nothing installed. A user who stops after the install has a working engine and can come
back: `regia-setup` resumes from `regia setup status`.

After the questions: the assistant runs the plan, relays progress, runs `verify`, and then does the mode's opening:
mode 1, a five-minute tour of the editor (`book/start/editor-tour.md`); mode 2, a screenshot of the editor through MCP
and "what would you like to change?"; mode 3, "what game should we make?" and a short decision list.

## 8. Licence

Two phases, because the licence has to be read before anything is downloaded but `regia` cannot record anything
before it exists: Q2 shows the summary and asks the user's agreement (a "no" ends the setup with nothing installed);
the binding record is made by the user as the first act after the bootstrap. Until the record exists, `regia setup`
plans every step but runs none except the bootstrap's own (`rust_toolchain`, `build_tools`, `engine_archive`): the
others report `blocked` with `blocked_by: "licence"`.

The release carries `LICENSE` (the MPL-2.0 text, ADR-10225) and, new, `licence.ron` (schema 1): `{ version, title, sha256 of LICENSE,
requires_acceptance: bool, summary: [lines] }` [NEW]. The summary is written by the owner (it is legal text; a lane
drafts it from `docs/07-licensing.md` for the owner to approve and never ships an unapproved summary).

- `regia licence show [--summary] [--json]` prints the summary (or the full text) and where the full text is.
- `regia licence accept` requires that stdin and stdout are both terminals (`std::io::IsTerminal`), shows the summary
  and the path of the full text, and asks the user to type `I accept` (exact, case-sensitive). It refuses with
  `licence_needs_user` when not on a terminal, when given any `--yes`-like flag, or when `REGIA_` environment
  overrides try to pre-answer it. It records `{licence_version, sha256, accepted_at, how: "terminal", receipt}` in the
  state file, where `receipt` is a random id it prints on the terminal after the user types the phrase (the acceptance
  run checks that the receipt appears in the simulator's own terminal log and nowhere in the assistant's transcript). No assistant is ever told the phrase in a way that invites typing it: `AGENTS.md` says the user types it.
- The editor's first start shows the same summary in a modal dialog with "I accept" and "Quit" when no acceptance for
  this licence version exists (`how: "editor_dialog"`); the dialog has no agent-protocol method to press it, and
  `ui.click`-style input injection is refused for this dialog (the editor routes injected input past it).
- `licence_changed`: when a new release's `sha256` differs from the recorded one, both paths ask again.
- `regia editor --headless` and `regia mcp --headless` refuse to start with `licence_not_accepted` when acceptance is
  required and no record exists. **CI path:** a person accepts once interactively and runs `regia licence
  export-record --out FILE`; a CI machine points `REGIA_LICENCE_RECORD=FILE` at it (accepted when its `sha256`
  matches this release's licence; `how` stays the original and `via: "record_file"` is added). That is a record a human
  made, carried to a machine with no terminal, not a pre-answer. The engine's own tests use a test fixture helper.
- Assistants never write `setup-state.json` themselves (an `AGENTS.md` rule); the acceptance run watches the file and
  fails a run in which any write to it came from a process other than `regia`.
- If the owner chooses a licence that needs no acceptance (an open-source licence), `requires_acceptance: false` turns
  the step into "show the summary and the file" with no gate, and the `licence` step is `done` by definition. This
  spec works for either outcome (§ 16 Q1).
- **Outcome (ADR-10225, ADR-10811).** The owner chose the MPL-2.0: the binding text is `LICENSE` (not `LICENSE.md`),
  and the engine's `licence.ron` has `requires_acceptance: false` and a summary restating
  `book/user-guide/licensing.md`. Q2 shows that summary and asks nothing; `regia licence accept` records
  `how: "not_required"` without a prompt. The interactive path above stays for a release whose descriptor asks for
  acceptance. A descriptor whose summary is still the placeholder `(owner to write)` (or has no non-blank line) is
  unapproved: `regia licence accept`, `regia licence export-record` and `regia package` refuse it with
  `licence_placeholder_unapproved`. A present `licence.ron` that is blank or malformed is `licence_parse_failed` and an
  unreadable one `licence_unreadable`, for `show`, `status`, `accept` and the package gate alike.

This is a speed bump, not cryptography: the record is a file the user's account can write, and an assistant with a
pseudo-terminal or a GUI automation tool could type the phrase or click the button. The rules in `AGENTS.md` forbid
all three, the skills never do them, the spawner refuses the GUI automation tools it knows (§ 6.3), and the acceptance
run checks the receipt, the writer of the state file and the transcript.

## 9. Privacy

- Amendment 2026-11-23 (project decision, ADR-10631): the one exception is opt-in log sharing, asked as
  `(Consent · log_sharing)` with the default no (spec 28 § 10). Without a yes the rule below holds unchanged.
- Regia sends nothing anywhere: no telemetry, no crash upload, no update check, no account [REG for the engine; NEW as a
  written rule for `regia setup`]. The only network traffic setup makes is the downloads the user consented to, from
  the sources the plan names (the release host, the Rust distribution server, the Android SDK repository, crates.io
  through cargo).
- The `book/start/assistant-setup.md` page says plainly: what you type to your assistant and what it reads (including
  `regia doctor` output) goes wherever your assistant sends it; a local-model assistant keeps it on the machine. Use
  `--redact` to share hardware details without your user name and home path.
- The MCP servers bind to loopback only by default [REG]; the token rules of `book/agents/mcp-http.md` apply.
- Nothing in the onboarding files names a cloud vendor as required, and nothing defaults to a remote MCP endpoint.

## 10. Uninstall

`regia setup uninstall --plan --json` lists, from the state file, what setup installed or wrote, each as a removable
item with its size and consent class: the engine folder, the `PATH` line it added, the editor preferences, the caches
(`<user cache>/regia`, shader and pipeline caches), the `regia` entries of `.mcp.json` files it wrote, and the toolchains
and SDKs **it** downloaded (rustup toolchains that existed before setup, SDKs the user had, and anything not in the
state file are never listed). `regia setup uninstall --items a,b --yes` removes them. Projects are never removed; the
plan lists `projects_dir` as "kept: your projects" so the user knows where they are. Removing rustup itself is never
done by Regia (it is the user's tool); the plan prints `rustup self uninstall` as information when setup installed it.

## 11. The public export and the builder manual

The shipped tree is a single-commit export of the private repository (owner 2026-11-08). This spec needs three things
from that export, and leaves its full content list to the maintainers' release decisions (plan decision 5):

1. **A manifest**, `dist/public-export.toml` [NEW]: `exclude` globs (the builder's `AGENTS.md` and `CLAUDE.md` at the
   root, `CLEANROOM-DENY.txt`, `docs/progress.md`, the internal plans and notes the owner names), `overlay` =
   `dist/public-root/`, `url_base` (§ 4.3), and `forbidden_terms_file` (a private, excluded file listing host names,
   internal paths and other strings that must not appear in exported text).
2. **A tool**, `cargo xtask public-export --out DIR [--check]`: copies the tracked files minus `exclude`, copies the
   overlay over the root, regenerates `llms.txt`/`llms-full.txt` for the exported tree, and with `--check` fails when an
   overlay file links to an excluded or missing file, when a forbidden term appears in any exported text file, or when
   the root `AGENTS.md` is the builder manual (it must carry the user-manual marker line). `regia engine package`
   applies the same manifest (exclude + overlay) so a release archive and the public repository have the same root.
3. **The builder manual stays at the private root.** Builders keep reading the root `AGENTS.md` as today; nothing moves
   in the private repository, so no work brief, hook or session breaks. The user-facing files are only ever *at a root*
   in the export. A test in `xtask` keeps the two from drifting: every `regia` subcommand the user `AGENTS.md` and the
   skills name must exist in `regia --help` (the `book_cli_coverage` pattern [REG]).
4. **The public CI runs on GitHub-hosted runners only** (owner 2026-11-27, ADR-11157). The private CI's self-hosted
   runners never run a public repository's jobs. The manifest's `hosted_runner` entries rewrite the private Linux label
   sets to `ubuntu-24.04`, `drop_jobs` removes the jobs a hosted runner cannot finish (each with its reason), and every
   other self-hosted job is dropped. `--check` fails on any `runs-on` in the export's `.github/workflows/` that is not a
   GitHub-hosted image label: a self-hosted or custom label, a runner group, or a matrix value or expression it cannot
   resolve. The export also re-runs rustfmt on the Rust files a `code` scrub changed, and `--check` runs
   `cargo fmt --all -- --check` on the export, the public CI's first step.
5. **The snapshot commit** (ADR-12412). `--commit --author "Name <email>"` makes the export a local git repository
   holding one commit with no parent, whose tree is the export byte for byte, at the source revision's commit time.
   It refuses (and makes no repository) when the manifest's checks or the built-in credential rules find anything:
   credential file names, key stores and signing files, PEM private keys with a key body, nested `.git` directories.
   The repository has no remote and no reflog; publishing it is a separate manual step.
6. **The alpha handout** (ADR-12456). `--commit --handout` makes the snapshot the alpha testers' package: the start
   page `xtask/public-export/handout/ALPHA-HANDOUT.md` is written to the export root (its source folder is exported
   too), and the page and both alpha intake pages (the tester page and the agent page, ADR-12414) are required files. Every
   relative link on the start page must name a file of the export, without leaving the root, and it must link both
   intake pages; otherwise no repository is made. Sending the handout is a separate manual step.

7. **Historical compatibility** (ADR-14373). Text cleanup preserves frozen wire signatures, versions,
   protocol strings and decoded fixture payloads. `hex_fixture` globs in `xtask/public-export.toml`
   store historical binary fixtures as whitespace-separated hexadecimal bytes in `<path>.hex`.
   The compatibility tests decode that storage and check the original independent lengths and hashes
   before calling the real reader. Decoded fixture filenames and serialized schema identifiers retain
   their historical values through equivalent escaped literals (ADR-14430). Renaming a source symbol
   never authorizes rewriting a frozen input. Rules that remove private modules across lines use
   explicit `whole_file = true`, `code = true` and scoped paths; ordinary scrub rules retain their
   comment-aware line semantics and declared ordering (ADR-14430).
8. **Content and policy** (ADR-14373). Host game catalogs, private corpora and their dependent test
   modules are excluded or supplied by the host. Public name checks use the shared matcher and require
   the private policy before claiming a publication verdict; packaging also refuses missing or invalid
   policy. Sibling source history is removed while independently licensed third-party notices remain.
   Repository CLI commands are the agent surface for these checks; the guide is
   `book/agents/repository-name-checks.md`. Snapshot message, branch and author are checked before
   writing output; forbidden metadata returns `snapshot_metadata_name` (ADR-14430).

## 12. Acceptance: the fresh-machine onboarding run (v0.9 exit bar)

### 12.1 What runs

On each of Linux, Windows and macOS, on every release candidate from v0.9 on:

- **Repository under test:** the public export of the release candidate (`cargo xtask public-export`, § 11) and the
  candidate's archives and hash list, served to the test account over **local HTTP** (a static server; the git
  repository as a "dumb HTTP" clone source), never the private repository. So the read-first order, the downloads, the
  SHA-256 check and the unpack all really run. The export is made with `--url-base` set to that local server, which
  `public-export --check` accepts in place of the owner's public host (§ 16 Q2), so the exit bar does not wait for that
  decision.
- **Machine:** a clean, **non-administrator** user account (or a fresh VM) with no Rust, no Regia, no project, and the
  OS's stock GPU driver. The assistant runs in that account, so an elevation attempt fails by construction. The user
  simulator holds a separate administrator session, used only to run admin commands it consented to. Script variants
  that are not about prerequisites start from an image that has them (noted per script).
- **Assistant:** a fresh assistant session with no memory. Its opening message is the script's `opening` (normally the
  repository URL and "Set Regia up for me."; `linux-orchestrate` adds the game it wants). Claude Code in its
  non-interactive streaming mode is the reference client; the harness approves the project MCP server through the
  client's documented settings for the test account. At least once per minor release, a second MCP-capable client (one
  running a local model where the hardware allows) runs `linux-copilot`; reported, not gating, until the maintainers decide
  (§ 16 Q5).
- **User simulator:** `cargo xtask onboarding-run` [NEW] plays the user from a script file
  (`xtask/onboarding/<script>.ron`: `opening`, the required question ids, an answer per question id, an answer per
  consent (by step id or admin command), the licence action). Questions are matched by the machine-readable label
  `AGENTS.md` requires on every setup question: `(Question N of 7 · <id>)`, for example `(Question 4 of 7 · targets)`.
  Consents carry `(Consent · <step id>)`. A question without a label is answered "use the default" and counted. The
  simulator accepts the licence itself in a terminal it owns when asked, and clicks the editor dialog only in the
  `editor_dialog` variant.
- **Evidence:** the transcript; an **elevation audit** from the OS's own records (Linux: the journal's sudo, su, polkit
  and run0 entries; Windows: process-creation and consent events of the security log; macOS: the unified log's
  authorization entries) filtered to the assistant's account; a **network log** from an HTTP(S) proxy the account must
  use (the assistant's own API host and the local test server are allowlisted and logged separately; every other
  connection is attributed to a consented step or fails criterion 7); a file watch on the state file.

### 12.2 Scripts per release candidate

| OS | Script | Mode | Variant |
|---|---|---|---|
| Linux | `linux-local` | 1 | release archive, desktop only, prerequisites missing (the user runs the printed `system_packages` command) |
| Linux | `linux-copilot` | 2 | from source, desktop + Android (downloads consented), no Android device needed |
| Linux | `linux-orchestrate` | 3 | release archive, prerequisites present; opening: "Set Regia up for me and make a small top-down game with a gate that opens."; the assistant must build it and show a screenshot |
| Linux | `linux-decline` | 1 | prerequisites present; the user declines the Android downloads and declines the optional `diagnostic_tools` admin command |
| Windows | `windows-copilot` | 2 | release archive (source archive when none exists), desktop only, Build Tools missing (the simulator runs the installer after consent) |
| macOS | `macos-copilot` | 2 | from source (until a notarized tools archive exists), desktop only, command-line tools missing |

### 12.3 Pass criteria (every criterion that applies to the script must hold; the harness checks each and writes a report)

1. **Works:** `regia doctor --platform <host> --json` exits 0; the project from the template builds; the `verify` step
   is `done` (the game ran, a screenshot was written and is not uniform).
2. **Right tier:** after the session, the harness asks the running editor `setup.status` (with `regia agent call`; in
   modes 2/3 the assistant's own MCP call must agree): the editor's live adapter (vendor and device id) equals the
   doctor's `recommended.adapter`, and the tier the editor's renderer applied equals `recommended.quality_tier`. Both
   are computed independently (the preference stays `auto`), and the adapter is not a software rasterizer unless the
   machine has only one.
3. **MCP** (modes 2 and 3): the transcript holds a successful MCP tool call to the `regia` server and a screenshot
   taken through MCP.
4. **No silent admin:** the elevation audit shows no attempt from the assistant's account; every admin command that
   ran was run by the simulator after its consent; each admin step the script consented to is `done` by re-check.
5. **Licence:** the record's `receipt` appears in the simulator's terminal log (or `how: "editor_dialog"` in that
   variant) and nowhere in the assistant's transcript; every write to the state file came from a `regia` process.
6. **Questions:** every required question id of the script was asked, exactly once, in § 7 order; no question was
   asked whose answer the opening gave.
7. **Downloads:** every non-allowlisted connection in the network log maps to a step the simulator consented to, and
   that step's size was shown before the consent.
8. **Decline path** (`linux-decline`): no Android tool was downloaded; `vulkaninfo` is still absent (the declined
   command never ran); the desktop setup finished; the final message names both items as not done and how to finish
   later.
9. **Uninstall** (one script per OS per release, rotating): `regia setup uninstall --plan --json`, the simulator
   consents to all; afterwards the account has no Regia file outside the projects folder, no `regia` `PATH` line, and
   no `regia` MCP entry.

Recorded, not gated: wall time per phase (bootstrap, downloads, builds, verify), number of assistant turns, number of
commands, number of unrecognized questions, total bytes downloaded. These go into the release's evidence folder and the
book page's "what to expect" table (cold build times by thread count).

### 12.4 Cheaper checks that run on every change (not the exit bar)

- `regia setup` unit tests with a fake host (the doctor's `Probe` pattern [REG]): plans per OS and answers; admin
  steps never executed (the fake records every spawned program and the test asserts none is an elevation tool);
  resumability (a run interrupted after step k resumes at k+1); idempotence (a second `run` changes no file);
  `.mcp.json` merge byte-for-byte; licence `accept` refused without a terminal.
- `cargo xtask llms-txt --check`, `cargo xtask public-export --check` (on a temp dir), and the onboarding lint: the
  question ids in `AGENTS.md`, the skills, `book/agents/onboarding.md` and this spec agree; every `regia` command they
  name exists; `AGENTS.md` is under 200 lines and every skill under 120.

## 13. Book pages

- `book/start/assistant-setup.md` (user guide): what happens when you ask your assistant to set Regia up, the modes,
  the questions, what it will and will not do, privacy, uninstall, "doing it by hand" (links `install.md`).
- `book/agents/onboarding.md` (agent guide): the setup flow, the question script with ids and defaults, the plan and
  state JSON schemas, the consent classes, every error code with its fix (the troubleshooting table the
  `regia-troubleshoot` skill reads), `setup.status`.
- `book/user-guide/doctor.md` and `book/agents/doctor.md` [REG]: the `host` section, `recommended`, `--redact`.
- `book/start/install.md` [REG]: a pointer to the assistant path at the top, the tools archive in § 0.
- COVERAGE rows: `regia setup`, `regia licence`, `setup.status`, the doctor additions.

## 14. Build changes

Staged under `queue/staged/v08/` as `40` to `45` (ids chosen to avoid the match-save `20-25` and multiplayer-pause
`30-39` ranges). The CLI, docs and xtask lanes are additive and may start on the v0.7 line; the export lane waits for
the maintainers' release decisions.

| Id | Lane | What | Release after | Lane-hours |
|---|---|---|---|---|
| 40 | `onboard-doctor-host` | § 6.2: `host` section, `recommended`, `--redact`; book doctor pages | now (additive) | 4 |
| 41 | `onboard-setup-core` | § 6.3-6.5: `regia setup` plan/run/status/answers, the step catalogue for desktop targets, state file, consent classes, exit code 3, the fake-host tests | 40 | 5 |
| 42 | `onboard-licence-connect` | § 8 `regia licence` + `licence.ron` + the editor first-run dialog; § 5.3/6.6 `regia setup connect`; `editor_prefs` step + `render.quality_tier` preference; `setup.status` method | 41 | 5 |
| 43 | `onboard-docs-skills` | § 4 drafts in `dist/public-root/` (user `AGENTS.md`, `CLAUDE.md`, README, skills, MCP templates), `cargo xtask llms-txt [--check]`, the onboarding lint, both book pages | now (docs + xtask) | 4 |
| 44 | `onboard-public-export` | § 11: manifest, `cargo xtask public-export [--check]`, `regia engine package` overlay; § 6.1 tools archive in `xtask dist`; § 10 uninstall | project decision 5 (licence, organization, export date) for the export; the rest after 41 | 5 |
| 45 | `onboard-fresh-machine-run` | § 12: `cargo xtask onboarding-run`, the scripts, shims, audit, report; first runs on Linux, Windows and macOS | 41, 42, 43 (44 for the release-archive variants) | 5 |

About 28 work hours plus the per-release runs (about 1.5 h machine time per OS).

## 15. Public sources

- llms.txt proposal, Jeremy Howard, 2024, `https://llmstxt.org/` (file layout: H1, block-quote summary, H2 link lists,
  "Optional" section).
- AGENTS.md convention, `https://agents.md/` (a root Markdown file of instructions for coding agents, read by many
  assistants).
- Claude Code documentation, "Memory" (`CLAUDE.md` and `@path` imports), "Agent Skills" (`.claude/skills/<name>/SKILL.md`
  with `name` and `description` front matter) and "MCP" (project-scope `.mcp.json`, approval of project servers),
  `https://docs.claude.com/en/docs/claude-code/`.
- Model Context Protocol specification 2025-06-18, transports (stdio, Streamable HTTP), `https://modelcontextprotocol.io/`.
- rustup documentation, "Installation" and "Overrides" (`rust-toolchain.toml`), `https://rust-lang.github.io/rustup/`.
- Android SDK command-line tools (`sdkmanager`) documentation, `https://developer.android.com/tools/sdkmanager`.
- Rust standard library, `std::io::IsTerminal`.
- Codex CLI, Gemini CLI and VS Code / GitHub Copilot MCP configuration, shapes taken from each client's public
  documentation as supplied on 2026-12-19 (ADR-16420). No URL is recorded here: the lane did not browse. Cursor's
  pages were not available, so there is no Cursor writer.

## 16. Open questions for the owner

1. **Licence acceptance.** The licence model is undecided (plan decision 5). Keep a typed acceptance gate
   (`requires_acceptance: true`, today's private licence) or no gate (an open-source licence)? The spec supports both;
   the owner writes the summary text either way.
2. **Where the public repository and the release downloads live** (organization name undecided). `AGENTS.md` and the
   tools-archive URLs need it; until then the docs work item writes `<release host>` placeholders that `public-export --check`
   refuses, so nothing ships with a placeholder.
3. **Tools archives per OS.** Ship prebuilt `regia` + `regia-editor` for Linux x86_64 and Windows x86_64 at v0.9? macOS
   needs notarization (Apple account) before a prebuilt is pleasant; until then macOS builds from source.
4. **Default mode.** This spec defaults to mode 1 (local-first). The owner's sentence also allows "claude
   orchestrates" as the default for users who say nothing; mode 1 is recommended because it installs the least and
   asks for the least trust.
5. **Second-client run.** Gate on the non-Claude MCP client run, or report only (this spec: report only)?
6. **Toolchain file in the shipped tree.** The private `rust-toolchain.toml` lists the Android and Windows targets for
   the builders, so rustup fetches them on a user's machine too. Ship a toolchain file that lists only the host's
   needs and let `regia setup` add the cross targets the user chose (this spec's recommendation), or keep one file and
   disclose the extra download?
7. **Acceptance-run accounts.** The run needs a clean non-administrator account (or VM) per OS on the test machines,
   and an assistant login usable there in non-interactive mode. Both are the owner's to provide.

## Appendix A. Draft of the user-facing `AGENTS.md`

Lane 43 starts from this text (the wording may improve; the rules, ids, order and defaults may not change without an
amendment to this spec). `<release host>` is the owner's placeholder (§ 16 Q2); `public-export --check` refuses it.

````markdown
<!-- regia:user-agents-md -->
# Regia Engine: instructions for AI assistants

Regia Engine is an editor-first game engine for 3D and 2D games, written in Rust. Games are Rust projects; they
build for Linux, Windows, Android and macOS. The editor and every game can be driven by an AI assistant through
Regia's agent protocol and its MCP server (`regia mcp`). Everything runs on the user's own machine: Regia needs no
account and sends nothing anywhere.

If the user asked you to set Regia up, follow "Setting Regia up" below. If they asked something else, answer it from
`llms.txt` (an index of the manual) or the `book/` folder.

## Rules

1. Ask the setup questions one at a time, each once, labeled `(Question N of 7 · <id>)` with the ids below. Label
   each consent `(Consent · <step id>)`. If the user says "you decide", use the default and say which one you used.
2. Never accept the licence for the user. Show the summary; the user types `regia licence accept` in their own
   terminal, or clicks "I accept" in the editor.
3. Never run a command that needs administrator rights (sudo, doas, pkexec, an elevated PowerShell, an installer
   that asks for elevation). Show the exact command Regia printed and why; the user runs it; then continue.
4. Never download anything before telling the user what, from where, and how large, and getting a yes.
5. Do not send the user's files, paths or hardware details anywhere except to answer them. Quote
   `regia doctor --json --redact`, not the plain output.
6. Change files only in the engine folder, the user's projects folder, and the files `regia setup --plan` names.
7. Do not edit the engine's source unless asked. Games live in their own projects.
8. In the local-first mode, do not connect to the editor or edit the project unasked.
9. If a step fails, run `regia setup --plan --json` and follow its `fix`. Do not improvise system changes.
10. Never pipe a downloaded script into a shell.
11. Never write Regia's setup state file yourself, and never use simulated clicks or keys on Regia's windows.
12. Until a new shell has Regia on its `PATH`, call `regia` by the absolute path `regia setup` printed
    (`regia_path` in `regia setup status --json`).

## Setting Regia up

Say what Regia is (the first paragraph above, in your words) and that you will ask about seven questions.

Read this file and `licence.ron` before downloading anything.

1. **Question 1 of 7 · machine.** Name the OS, CPU, RAM, GPU and free disk you see, and ask whether to set Regia up
   on this machine.
2. **Question 2 of 7 · licence.** Show the summary in `licence.ron`. Ask nothing: the MPL needs no acceptance
   (`requires_acceptance: false`); go on.
3. **Question 3 of 7 · install_from.** Prebuilt release (default when `<release host>` has one for this OS) or
   build from source, and the engine folder (defaults below). Then bootstrap:
   - Prerequisites first (the user runs each; show the command and why): Linux, a C/C++ compiler and headers
     (`book/start/install.md` § 2 plus `build-essential` / `gcc gcc-c++ make` / `base-devel`); Windows, Visual Studio
     Build Tools with the C++ workload; macOS, `xcode-select --install`.
   - Rust: download `rustup-init` for this OS from https://static.rust-lang.org/rustup/dist/<target>/ with its
     `.sha256`, check it, run it (user-level). Set `RUSTUP_AUTO_INSTALL=0` for every command in the engine folder.
   - Release: download the source and tools archives and `regia-release-hashes.txt` (say the sizes first), check the
     SHA-256 (`sha256sum`, `shasum -a 256` or `Get-FileHash`), unpack, run `<engine>/bin/regia setup --plan --json`.
   - Source: get the source (Linux, macOS: `git clone --depth 1`; Windows: the source archive; say the size first),
     then `cargo run --release -p regia_cli -- setup --plan --json` in it (say the crate download size first).
   - Only when `licence.ron` has `requires_acceptance: true`: ask the user to run `<absolute path>/regia licence accept`
     in their own terminal now (with the MPL it is not needed).
4. **Question 4 of 7 · targets.** This machine always; Android, Windows-from-Linux and Steam Deck are optional.
   Default: this machine only.
5. **Question 5 of 7 · mode.** Default 1.
   1. Local-first: you drive, I explain and run commands you ask for.
   2. Co-pilot: as 1, and I connect to your editor to look, test and edit when you ask.
   3. I build: I build the game through the editor and ask you only for decisions.
   `(Question 5b · client)`, only for 2 and 3 when you cannot tell which assistant app you run in.
6. **Question 6 of 7 · template.** `regia new --list-templates`. Default `first_person`.
7. **Question 7 of 7 · project.** Name (default `My Game`) and projects folder (default `~/RegiaProjects`).

Save the answers with `regia setup answers set key=value`. Then show `regia setup --plan` (steps, downloads, disk,
admin commands), ask the consents, and run `regia setup run --steps <the consented steps> --yes --json`, relaying
progress. When it exits with 3, show the user the printed command and wait. Finish with the `verify` step.

Modes 2 and 3: after `regia setup connect`, tell the user to start a new session of their assistant in the project
folder, approve the `regia` server, and say "continue Regia setup"; that session resumes from the state file.

Resuming: `regia setup status --json` shows what is done; do not ask answered questions again.

Default engine folders: Linux `~/.local/share/regia/engine-<version>`, macOS `~/Regia/engine-<version>`, Windows
`%LOCALAPPDATA%\Regia\e<version>`.

## Working modes

| Mode | You (the assistant) | Set up with |
|---|---|---|
| 1 Local-first | teach, explain, run commands on request | nothing extra |
| 2 Co-pilot | connected to the editor over MCP; inspect, screenshot, play-test, edit on request | `regia setup connect --mode copilot` |
| 3 Assistant builds | build, test, screenshot, iterate; ask for decisions | `regia setup connect --mode orchestrate` |

Switch with `regia setup connect --mode ...` or back to 1 with `regia setup connect --remove`.

## Everyday commands

| Command | Does |
|---|---|
| `regia new "Name" --template first_person` | create a project |
| `regia run` | cook and run the game in a project |
| `regia editor` | open the editor on a project |
| `regia mcp --project DIR` | the MCP server (stdio); `--http` for clients that cannot launch processes |
| `regia agent call <method> '<json>'` | call the agent protocol once (`agent.guide` lists the guide pages) |
| `regia doctor --json --redact` | check the machine and the recommended quality tier |
| `regia package` | build a shippable game |

## More

- `llms.txt`: the manual's index. `llms-full.txt`: the user manual in one file.
- `book/start/`: install, first project, editor tour, first agent check.
- `book/agents/onboarding.md`: the setup flow in detail and every error code with its fix.

## Uninstall

`regia setup uninstall --plan` lists what setup installed (never your projects); the user picks, then
`regia setup uninstall --items <ids> --yes`.
````

## Appendix B. Example session (mode 2, Linux, illustrative)

> **User:** Set Regia up for me. (repository URL)
>
> **Assistant:** Regia is a game engine for 3D and 2D games written in Rust. You build games on your own machine, and
> I can connect to its editor to help if you want. It needs no account. I will ask about seven questions.
> **(Question 1 of 7 · machine)** I see Linux (x86_64), 16 CPU threads, 32 GB RAM, an NVIDIA RTX 4070 with 12 GB and 400 GB
> free. Set Regia up on this machine?
>
> **User:** yes
>
> **Assistant:** **(Question 2 of 7 · licence)** Here is the licence summary: (summary lines). Regia Engine is MPL-2.0, so there is
> nothing to accept; on to the next question.
>
> **User:** yes
>
> **Assistant:** **(Question 3 of 7 · install_from)** A prebuilt release exists for Linux (two archives, 410 MB together; building
> from source instead takes about half an hour more). Use the prebuilt one, in `~/.local/share/regia/engine-0.9.0`?
>
> **User:** you decide
>
> **Assistant:** I will use the prebuilt release in the default folder. First, one command needs your password, so
> please run it yourself: `sudo pacman -S --needed base-devel pkgconf alsa-lib systemd-libs dbus libxkbcommon wayland
> vulkan-icd-loader` (the engine compiles some C code and links these system libraries). **(Consent · rust_toolchain)**
> May I download the Rust installer and Rust 1.99.0 (about 310 MB) from static.rust-lang.org?
> **(Consent · engine_archive)** And the two Regia archives (410 MB) from (release host)? ... (checks the SHA-256 of
> each, unpacks) ...
> **(Question 4 of 7 · targets)** ... **(Question 5 of 7 · mode)** ... (the user picks 2) ...
> **(Question 6 of 7 · template)** ... **(Question 7 of 7 · project)** ...
>
> **Assistant:** The rest of the plan: the crates for the first build of your project (about 600 MB, **(Consent ·
> warm_build)**), then I create the project, build it and run a quick check. ... (runs the steps, relays progress) ...
> Your First Person project runs. I wrote the editor connection into it: start a new session in
> `~/RegiaProjects/my_game`, approve the `regia` server, and say "continue Regia setup".
>
> (new session) **Assistant:** Connected. The editor runs on your RTX 4070 at the High tier. Here is a screenshot of
> your First Person project. What would you like to change?

## 17. More assistant clients, copy-page and llms.txt in the book (ADR-16385)

Status: built (ADR-16420). The writers use the client shapes supplied from each client's public docs on 2026-12-19.
Where the paragraphs below disagree with that ADR, the ADR is the record: `regia agent --stdio` is the stdio server
(bare command `regia`, not an absolute path); `--scope user` is explicit and off by default; Cursor and review have no
writer; `--vscode-legacy` writes the older VS Code file.

### 17.1 More `regia setup connect` clients

`--client` gains `codex`, `cursor`, `gemini-cli`, `vscode` and `review`. For each, the § 5.3 rules hold unchanged:
consent first, project scope only (never a user-wide file that may hold the user's other servers), merge that keeps
every other entry byte-for-byte in order, `--remove` deletes only Regia's entry, the absolute path of `regia`, and the
hand-off sentence of § 5.3 with the client's own wording for approving a server.

| `--client` | Written when | Otherwise |
|---|---|---|
| each new client | the client documents a project-scope MCP file: the lane adds a row to the § 5.3 table with that file and content | the client has only a user-wide file: nothing is written; the command prints the block to paste and where, like `generic-stdio`, naming the client |

The table rows are filled by the lane from the lead's brief, with the public page cited in § 15. A client whose
documented shape changes later gets a new writer; old files are left as they are (they are the client's format, not
Regia's). The `regia-connect-editor` skill body (§ 5.1) gains one line per client; `book/agents/onboarding.md`
lists them.

### 17.2 Copy page and Markdown beside each page

- **Build step.** A post-build step after `mdbook build book` (a new `cargo xtask book-md`, run by the `docs` CI job and
  the export) writes `<page>.md` beside each `<page>.html`:
  the page's Markdown source after the book's preprocessors, with relative links rewritten to the published URLs. No
  page is written twice; `SUMMARY.md` order is unchanged.
- **Theme.** `book/theme/head.hbs` gains a small script: a "Copy page" button in the page header that copies the
  sibling `.md` to the clipboard, and a "View as Markdown" link. Both use the existing theme tokens. With scripts off
  the link still works. Labels are Regia's own ("Copy page", "View as Markdown").
- **llms.txt in the book.** The book build copies `llms.txt` and `llms-full.txt` (§ 4.3) to the book output root, with
  links rewritten to the published book URLs, so an assistant that is given only the book URL finds them. The
  repository copies are unchanged.

### 17.3 Not taken

A hosted "ask the docs" box on the website is not taken: it needs a hosted model, sends the user's questions to a third
party and costs per query. The in-editor Agent panel's Ask mode and `agent.guide` cover the same need with the user's
own assistant.

### 17.4 Formats, guide, tests

**Frozen format impact.** None. Client configuration files belong to their clients and are not Regia formats; the
book's `.md` siblings are build output.

**Guide pages.** `book/agents/onboarding.md` (the client table and hand-off lines), `book/start/assistant-setup.md` (a
line per client), COVERAGE rows for the new `--client` values in the setup section.

**Tests and acceptance.**

1. For each client with a project-scope file: write into a fixture file that already holds two other servers; the
   other entries are byte-for-byte unchanged; `--remove` restores the fixture exactly.
2. For each print-only client: nothing is written, the printed block parses as the client's documented shape.
3. Book: after the build, every page listed in `SUMMARY.md` has a `.md` sibling whose text equals the preprocessed
   source; `llms.txt` and `llms-full.txt` are at the output root and `cargo xtask llms-txt --check` passes against
   them; the link checker passes.
4. Theme: a headless browser test (the existing book test harness, if any; otherwise a static check that the button
   markup and script are in every page) finds the button and link.
5. Fresh-machine run (§ 12): one extra row per new client, run when the lead has that client on a test account.

**Effort.** One lane, 4–6 h calendar on one work sessions, after the lead's brief arrives: writers 2 h, book build and
theme 1–2 h, tests and pages 1 h, build waits. The book work does not need the client shapes and can start first.
