# Installing a Regia Engine game on a Mac

This page is for the person who receives the `.dmg`: a player, a tester, or you on a second Mac. It lists
the exact first-run steps for a game built with `regia package --platform macos` ([macOS](macos.md)),
what Gatekeeper does with the build today, and what changes once builds are signed and notarized. The
last section is the scripted check that proves the steps work on a Mac with no developer setup.

A Mac with Apple Silicon and macOS 13 or newer is needed. Nothing else has to be installed: no Xcode, no
command-line tools, no Homebrew, no Rust. The game links only libraries that ship with macOS.

## First run of an unsigned game (today)

Builds are signed ad hoc and not notarized until the Apple Developer account exists (ADR-8821). macOS
treats a downloaded app that is not notarized as unverified.

1. Download the `.dmg` and double-click it. It mounts as a disk with the game and an `Applications` link.
2. Drag the game onto `Applications`.
3. Double-click the game in `Applications`. macOS says it cannot verify the app. Click **Done** (or **OK**).
   Do not move it to the Trash.
4. Open **System Settings > Privacy & Security** and scroll to **Security**. Click **Open Anyway** next to the
   message about the game, confirm with your password or Touch ID, and click **Open Anyway** once more.
5. The game starts. Later starts open with a double-click and no questions.

On macOS 15 and newer the old right-click **Open** shortcut no longer approves a build; step 4 is the way.
A Mac that is locked down so a standard account cannot approve apps needs an administrator for step 4.

The same approval from Terminal, for testers who prefer it:

```sh
xattr -dr com.apple.quarantine "/Applications/<Name>.app"
```

That removes the "downloaded from the internet" mark, which is what **Open Anyway** ends in. A start that
was already refused is remembered by path: in the scripted run below, clearing the mark on the refused
path was not enough, and a fresh copy of the app at a new path started at once. If the game still does not
open after the command, delete it from `Applications`, drag it again from the `.dmg`, and run the command
before the first double-click.

Where the game keeps its files: settings and logs under
`~/Library/Application Support/RegiaEngine/<exe>/`, caches under `~/Library/Caches/RegiaEngine/<exe>/`.
Deleting the app and those two folders removes everything.

## What Gatekeeper says

Measured with `scripts/macos-clean-install.sh` on an Apple M5, macOS 26.6, for the `sim_bridge` sample
packaged by this tree (ad-hoc signature, no Developer ID, no notarization):

| Check | Result for the unsigned build |
|---|---|
| `codesign --verify --deep --strict` | valid on disk, satisfies its Designated Requirement |
| `codesign -dvv` | `Signature=adhoc`, `flags=0x2(adhoc)`, `TeamIdentifier=not set`, arm64 only |
| `spctl --assess --type execute -vv <app>` | `rejected` (exit status 3) |
| `spctl --assess --type open --context context:primary-signature -vv <dmg>` | `rejected source=no usable signature` (exit status 3) |
| `syspolicy_check distribution <app>` | warning: ad-hoc signed apps are not suitable for distribution |
| A quarantined copy started from a shell | held: the process sits at `_dyld_start`, writes nothing, and the system policy daemon logs `Prompt shown ... waiting for response` |
| A quarantined copy opened with `open` (a double-click) | held the same way; the process runs from a randomized read-only `AppTranslocation` path |
| The same app with the quarantine mark cleared (a fresh path) | starts, answers the agent protocol, draws frames |

The wording of the dialog on screen was not captured: screen capture needs a permission that an ssh
session does not have. The owner's check below includes reading it.

## What changes once signing and notarization land

The macOS signing work item (staged job `12-macos-signing-notarization`) makes the commands that
`regia package --platform macos --sign-dry-run` prints run for real: a Developer ID signature with the
hardened runtime, a signed disk image, `notarytool submit --wait` and `stapler staple`. Expected from
Apple's documented behavior, and to be re-measured with the same script when that change lands:

- `spctl --assess --type execute` reports `accepted` with source `Notarized Developer ID`.
- The disk image assesses as accepted too.
- A first double-click shows at most Apple's one-time "downloaded from the Internet, open it?" question;
  there is no **Open Anyway** step and no Terminal command.
- The scripted run's quarantined start answers the agent inside the wait (`started_without_prompt`) and the
  script skips the approve-and-copy step on its own.

Until then, a build that needs the six steps above is the expected state, not a defect.

## Check the install path yourself

`scripts/macos-clean-install.sh` replays the steps above on one Mac without an administrator account.
"Clean" is simulated: a fresh `HOME` from `mktemp -d`, `PATH=/usr/bin:/bin:/usr/sbin:/sbin` (the script
fails if `cargo`, `rustc`, `rustup` or `brew` resolve there), `DEVELOPER_DIR` pointing at nothing so
`xcrun` finds no tools, and the game started through `env -i`.

```sh
regia package --platform macos                     # in the game project; writes dist/macos/<slug>-macos.dmg
scripts/macos-clean-install.sh --regia /path/to/regia dist/macos/<slug>-macos.dmg
```

What it does, in order, and what each step proves:

1. Copies the `.dmg` to a `Downloads` folder and sets `com.apple.quarantine` on it the way a browser does
   (`0083;<time>;Safari;<uuid>`).
2. Mounts it with `hdiutil attach`, checks the `.app` and the `Applications` link, copies the app to a
   temporary `Applications` folder with `ditto`, and sets the same mark on the copy (Finder does that for a
   copy out of a quarantined image).
3. Reads `Info.plist`, runs `otool -L` and fails on any library outside `/usr/lib`, `/System/Library` or
   the bundle, and runs `codesign --verify --deep --strict`.
4. Records the Gatekeeper verdict (`spctl`, `syspolicyd` prompt lines) in the log and the JSON report.
5. Starts the game with the quarantine kept. If no agent answers within `--gk-wait` seconds (default 15),
   it records `blocked_waiting_for_approval`, stops the process, copies the app to a new path with the mark
   cleared, and starts that copy.
6. Waits for the agent endpoint, then `agent.hello`, `play.wait_until` on `Time.frame >= 3`, `play.expect`
   on the same condition, and `seeing.screenshot` to `first-frame.png` (a PNG over 8 KiB, so not a blank
   frame).
7. Stops the game with SIGTERM, unmounts, and deletes the temporary folder (`--keep` keeps it).

Options: `--launch open` (a double-click through LaunchServices; records the held start and fails the
first-frame checks, as it must for an unsigned build), `--launch open-cleared`, `--frames N`, `--timeout S`,
`--out DIR` (log, `clean-install.json`, `first-frame.png`), and `--dry-run` (prints the plan on any host).
It exits 0 when every check passes, 1 when one fails, and 2 for usage or a non-Mac host; the codes are
`clean_install_usage`, `clean_install_needs_macos`, `clean_install_dmg_missing` and
`clean_install_regia_missing`.

Use a project that does not fetch or cook anything when it starts. The `third_person` sample downloads a
model and runs a cook at start-up, which waits on the network and on build tools a clean Mac does not have;
`sim_bridge` and the `regia new` templates start without either.

### The check only the owner can make

The script cannot stand in for these; do them once on a second Mac (or a new macOS user) and write the
results in the release notes:

1. A Mac that never had Xcode, Homebrew or Rust: download the `.dmg` in Safari from where it will be
   distributed, and follow the first-run steps above exactly. Note the wording of the dialog in step 3.
2. A standard (non-administrator) account: does **Open Anyway** ask for an administrator?
3. macOS 13 (the minimum): the build is set for 13.0 and has not been started on it.
4. After signing lands: the same download, expecting no **Open Anyway**.
