# Release notes from fragments

`cargo xtask release-notes` turns the release fragments of a revision range into one draft note, lints the fragments,
and moves used fragments out of the way between gates. It is for the person who cuts a tag; a change only writes its
fragment (`docs/releases/unreleased/<lane>.md`, or `docs/releases/v<major>.<minor>.<patch>-<lane>.md` such as `v0.5.1-<lane>.md`, ADR-7624; the older `v0.1.28-<lane>.md` stays valid).

## Build a draft

```text
cargo xtask release-notes --from v0.2.13 --to HEAD --tag v0.2.14 --out docs/releases/v0.2.14-draft.md
```

- The fragments are the files the range **adds** under `docs/releases/` (`--include-modified` adds the modified ones too).
  Release notes, drafts and the README are never fragments.
- Each fragment is read at `--to`. Its `## New`, `## Changed`, `## Fixed`, `## Upgrade` and `## Known issues`
  sections (and any other `##` section) are split into items: a top-level list entry with its continuation lines, or
  a paragraph. A `###` heading names the area of the items under it.
- The note groups items by section and area. Every item keeps its text; it ends with `<!-- src: <fragment> -->`.
  Identical items from several fragments are merged with all their sources.
- Upgrade and Known issues items that only say there is nothing to report (`No API changes.`) become one
  `<!-- none: ... -->` comment; every other item in those sections is copied word for word, and the command checks it.
- The summary at the top is a placeholder (`<!-- SUMMARY: ... -->`) for the owner-voice text. The output has no
  dates and is the same for the same input.
- The command prints `N fragments, M items parsed, K items in the note` and fails if `M` and `K` differ.

## Build a weekly note

A weekly release goes by its date. Its snapshot tag, `YYYY.MM.DD`, is what an app pins. Pass it with `--snapshot`:

```text
cargo xtask release-notes --from v0.9.1 --to HEAD --snapshot 2026.12.24 --out docs/releases/2026.12.24.md
```

The tag then names the note and, with `--archive`, the folder of the used fragments. The note has four more sections.
The first three are always there. When nothing changed, the section says so
(``No format changes since `v0.9.1`.``).

| Section | What fills it |
|---|---|
| `## Theme types` | New, removed and changed public items in the theme sources of `regia_ui` and `regia_editor`. |
| `## Formats` | Rows of `docs/formats/format-hashes.ron` that changed, and the versions of the tool manifest and the render manifest. |
| `## Agent protocol and tool wire` | The protocol version, new, removed and changed methods from the snapshots in `docs/api-snapshots/`, and the changed sources of the tool wire. |
| `## Slipped` | Nothing: list each item that moved to a later weekly, with its new date. |

- A fragment may use the first three headings too. Its items follow the list from the diff.
- A changed tool wire source has no snapshot to compare, so the draft leaves a `<!-- REVIEW: ... -->` marker. Replace
  it with what a running tool sees, or with a statement that it sees no difference.
- The snapshots are read from the two revisions. Regenerate them before you draft the note.

## Check a weekly release

```text
cargo xtask release-contract --tag 2026.12.24 --version-only
cargo xtask release-contract --tag 2026.12.24 --assets <folder with the release files>
```

The command only reads. It never creates a tag, signs a file or publishes anything. It fails when:

- the tag is not a real date in the form `YYYY.MM.DD`, or is older than a snapshot tag that exists;
- the workspace version, which an app compares, does not sort after every released version, has build metadata, or has
  a pre-release suffix on a `0.x` version;
- a crate that reports the version to an app (`agent.hello`, the editor, `regia --version`) does not take it from the
  workspace;
- the note is missing, does not name the snapshot tag, does not state the version (``Engine version: `0.9.2`.``, on a
  line of its own; the draft has it), lacks one of the three sections, has an empty one, does not
  name a change that the diff shows, or still has a draft marker;
- the folder has no `regia-<tag>-linux-x86_64.tar.gz` or no `SHA256SUMS`, or a file and its sum do not match;
- the packaged `regia` or `regia-editor` reports another version or another release tag, or no tag.

A new project pins the tag its `regia` or editor was released with, so build the files of a weekly with the tag set
(ADR-16875):

```text
REGIA_SNAPSHOT_TAG=2026.12.24 cargo build --release --locked -p regia_cli -p regia_editor
```

The variable is read at compile time. The build fails when it is not a date `YYYY.MM.DD` or a version tag
`v<version>`; without it, or with an empty value, the programs report no tag and pin `v<version>`. A build in a container
or over ssh must forward the variable. `--assets` runs the packaged Linux programs, so run it on Linux x86-64.

| Option | Default |
|---|---|
| `--rev REV` | The revision to release: `HEAD`. |
| `--from TAG` | The release to compare with: the last one, by version. |
| `--notes FILE` | `docs/releases/<tag>.md` in the working tree. |
| `--assets DIR` | Not set: the command prints that the files were not checked. |
| `--version-only` | Off. With it, the command checks the tag, the version order and the reported version only. |

The command needs the release tags, so it fails in a tree without git, and a shallow clone must fetch the tags first. Run
the version check right after you raise the version. After a release it fails until the version is raised again.

## Lint the fragments

```text
cargo xtask release-notes --check
```

Rules: a `# ` title; `## Upgrade` and `## Known issues`; at least one of `## New`, `## Changed`, `## Fixed`; no empty
section; an Upgrade that is not empty when the commit that brought the fragment in changed a `docs/api-snapshots/*.txt`;
the naming rule. Findings of old fragments are listed in `xtask/release-notes-baseline.txt` and only counted. Any other
finding fails the command. `--write-baseline` rewrites the list; use it for old fragments only.

The commit that brought a fragment in is the one that adds its file name together with the fewest other fragments: the
lane's own commit or the merge of that change, not a roll-up merge or an archive move. The Upgrade rule reads the git
history, so the command fails in a tree without git, in a shallow clone and on a squashed history. To lint such a tree
anyway, pass `--no-snapshot-rule`: the Upgrade rule is then off, and the summary line says so.

The section map and runbook next to a release note (`v0.6.0-section-map.md`, `v0.5.0-runbook.md`) are not fragments
and are not linted.

## Archive

```text
cargo xtask release-notes --from v0.2.13 --to HEAD --tag v0.2.14 --archive
```

After the note is written, the used fragments that exist in the working tree move to
`docs/releases/fragments/v0.2.14/`. Nothing else is renamed or deleted. `cargo xtask adr-index` reads that folder as the
notes of its tag, so "first named in" stays correct.
