# Date tags in `regia upgrade-project`

## Fixed

- `regia upgrade-project --engine git:<url>#YYYY.MM.DD` moves a project's engine pin to the date tag of the running
  release. It used to stop with `engine_source_version_mismatch`, because it read the date as an engine version.
- A date-tag pin gets the warning `engine_pin_stale` only when it is older than the running release (ADR-17287).

## Changed

- A tag that starts like a date and is not a valid one, such as `2026.13.40` or `2026.1.2`, is refused with the new code
  `engine_tag_invalid`. A project that already pins such a tag gets the same code as a warning.
