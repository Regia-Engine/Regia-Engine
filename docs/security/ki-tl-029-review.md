# KI-TL-029 security review: `diagnostics.report_sources`

Status: **pre-review, row stays open.** Work item `v09-security-tl029-x05`, 2026-11-27, ADR-11306.

KI-TL-029 (v0.6.0 Known issues, ADR-8058): "`diagnostics.report_sources` cache keys do not validate payloads or
authorize upload." The fix belongs to work item `v09-ki-tools-diag`. That brief requires two tests:

- `ki_tl_029_rejects_bad_payload`
- `ki_tl_029_rejects_unauthorized`

## What was reviewed

The fix has not been written. On 2026-11-27 there was no `v09-ki-tools-diag` branch, report or queue entry, and
neither test name existed in any source file on any local or remote branch (`git grep ki_tl_029` over every ref
matched only the planning briefs). On resume (2026-11-28), a fresh `git fetch origin` and a remote-head listing still found no
`v09-ki-tools-diag` branch; no matching report or queue job was present either. The implementation
review remains blocked on that change, and this pre-review does not close KI-TL-029.

This review therefore covers the surface at the integration base `22909f29dc`:

- `crates/regia_framework/src/report_sources.rs` (`ReportSourceDirs::list`, `read_key`)
- `crates/regia_agent/src/report_sources.rs` (the `diagnostics.report_sources` handler)
- `crates/regia_render/src/pipeline_cache.rs` (`read_key`, `decode`, `FPCH_MAX_BYTES`)
- `crates/regia_agent_core/src/schema.rs` (permission class) and `crates/regia_agent_core/src/contract.rs` (heavy-call class)
- `crates/regia_agent_content/src/report_outbox.rs` and `regia_crash` (where uploads happen)

It states what the two tests must prove, and the criteria a reviewer applies to the fix when it lands. The row
closes only after that second review.

## Findings at the base

| # | Severity | Finding | Where |
|---|---|---|---|
| R1 | High (the KI) | `pipeline_key` is filled from a header-only parse. `pipeline_cache::read_key` checks the magic, the version and that the key is canonical. It does not check the declared payload length or the BLAKE3 checksum, which `pipeline_cache::decode` does check. A truncated, torn or forged cache therefore reports a valid-looking key. A host collector that picks files to attach by key would pick it. | `regia_framework/src/report_sources.rs` `read_key`; `regia_render/src/pipeline_cache.rs` `read_key` |
| R2 | High (the KI) | No authorization step exists between discovery and upload. `diagnostics.report_sources` is `Permission::Read`. A read-only profile, any scoped tool token holding Read, and a hosted agent session in Ask mode can all call it. The handler uploads nothing, so the gap is in whatever consumes the list. The book page leaves consent and transmission policy to the host, and no API connects a listed artifact to the crash reporter's consent and endpoint gate (`CrashReporter::enabled`). | `regia_agent/src/schema.rs` (`diagnostics.report_sources`); `book/agents/report-sources.md` |
| R3 | Medium | The result has absolute host paths, with the user's home folder, and the GPU vendor, device and driver strings. Log files have the home folder removed (`scrub_home`), but these paths do not. A local agent is trusted (threat model, "Trusted by design"), but a hosted agent can forward its results to a remote service. | `regia_agent/src/report_sources.rs` |
| R4 | Medium (for the fix) | The 64 KiB header prefix budget cannot validate a payload: a checksum needs the whole payload, and that can be up to `FPCH_MAX_BYTES` (512 MiB) per file, with up to 4096 entries per root. The handler runs on the frame thread (`Outcome::Done`). A full-payload check in this handler, without a total byte budget, would stall the editor on a large cache directory. | `regia_agent/src/dispatch.rs` (`diagnostics.report_sources`); `ReportSourceOptions` |
| R5 | Low | Time-of-check gap: `symlink_metadata` decides that the entry is a regular file, then `File::open` follows whatever stands at the path at open time. If a link or FIFO replaces the file in between, the open follows the link, or blocks on the FIFO. Only a same-user process can do this, and that is trusted, so this matters only if the fix starts reading whole files. The reader should then check the opened handle's metadata and cap the read. | `regia_framework/src/report_sources.rs` `read_key` |
| R6 | Info | The existing protections hold and must survive the fix: callers cannot supply a path (`report_sources_refuses_caller_supplied_paths`), links and reparse points are skipped, scans are bounded and do not recurse, and the call is rate-limited as a heavy call. | `regia_agent/src/report_sources.rs` tests; `regia_framework/tests/report_sources.rs` |

## What the two tests must prove

### `ki_tl_029_rejects_bad_payload`

Fail-before on `22909f29dc`, pass-after on the fix. The fixture writes a cache file with a valid `FPCH` header and
key and a bad payload, in three cases: payload shorter than declared, payload longer than declared, and right length
with a flipped byte (checksum mismatch). For each case, assert all of these:

1. The artifact's `pipeline_key` is `null`, or the artifact is marked not accepted (the chosen policy must be the same
   in Rust and JSON).
2. The issue code is new and documented (for example `invalid_payload`), not the existing `invalid_header`. Codes are
   lowercase ASCII, digits and `_`, and appear in the book page's issue table and in `errors.explain` if they are
   JSON-RPC errors.
3. A control file in the same directory, written by `pipeline_cache::encode`, still reports its key. This shows the
   check is not simply refusing every file.
4. Nothing was uploaded (see the counter in the next test).
5. The read is bounded: a file larger than the caller's byte budget is reported as truncated or over budget, never
   read whole. Use a deterministic byte counter, not a timer.

### `ki_tl_029_rejects_unauthorized`

Fail-before, pass-after. With a valid cache and a valid log present:

1. A caller without the permission the fix chooses for upload (a read-only profile, a scoped token with Read only, and
   a hosted session in Ask mode) gets a documented error code from the upload or accept step. Use the existing `F0012`
   or a new code that the contract, `errors.explain` and the book page all list.
2. Nothing is uploaded: a counting test transport, or the outbox ledger, shows zero sends and zero queued rows after
   the call. No network crate (brief rule). The existing `regia_crash` test transports are the model.
3. The same call by an authorized caller, with crash-report consent and an endpoint configured, uploads or queues
   exactly the validated artifact. This shows the refusal comes from authorization, not from a broken path.
4. Consent still applies: an authorized caller without consent or without an endpoint uploads nothing
   (`CrashReporter::enabled`).
5. `diagnostics.report_sources` stays read-only and keeps refusing caller-supplied paths.

## Merge criteria for the fix

- Both tests exist with the names above, and the report pastes their fail-before and pass-after output.
- Payload checks reuse `pipeline_cache::decode`. The fix must not grow a second parser of the `FPCH` layout.
- The frame thread does not read whole payloads without a total byte budget. Run the check off the frame, or bound
  it by a caller budget with a `truncated` flag. A `tracing` span covers the scan.
- Upload authorization sits next to the existing consent and endpoint gate, not in the discovery API. Discovery stays
  `Permission::Read` and uploads nothing.
- New error and issue codes are documented in `book/agents/report-sources.md`. The ADR-8058 consequences sentence
  "no upload policy or payload validation" is amended by the fix's ADR.
- No frozen-format change: the `FPCH` layout is unchanged. No new dependency.
- R3 and R5 are addressed or written down as residuals in the fix's ADR.

## Verdict

KI-TL-029 stays **open**. This change could not review the fix because it does not exist yet. This file is owed a
second pass on the `v09-ki-tools-diag` head, by this change's owner or by the security reviewer the lead assigns, before
the v0.9 known-issue list drops the row.
