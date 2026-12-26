# Upgrade guide from v0.9.1 to the weekly releases

## New

- `docs/guide/upgrade-weekly.md` shows how a project on v0.9.1 moves to the weekly releases: the steps, every file format
  that moved, the network wire, every public API change by crate with old and new code, behavior that changed without a
  compile error, and what is deprecated (ADR-17238).
- The xtask test `weekly_guide_truth` fails when a format step or a breaking-change row added since v0.9.1 is missing
  from the guide.

## Upgrade

- Start with [the guide](../../guide/upgrade-weekly.md).
