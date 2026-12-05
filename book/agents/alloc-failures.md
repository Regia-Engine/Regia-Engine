# Allocation failures and the out-of-memory report

When the global allocator returns null, Rust's `handle_alloc_error` prints
`memory allocation of N bytes failed` and aborts. With one of the engine's allocators installed,
the engine runs a hook first and writes a crash report, so an out-of-memory end leaves the same
report and next-launch upload offer as a panic (partner request R70, ADR-11031).

## Host setup

<!-- ignore-reason: one #[global_allocator] per crate; book-check compiles all pages into one crate and memory.md's TaggingAllocator is already it (integ-v081b) -->
```rust,ignore
// Shipping: no header, no ledger, only the failure hook.
#[global_allocator]
static ALLOC: regia_platform::crash::ReportingAllocator =
    regia_platform::crash::ReportingAllocator::system();
// Dev builds and soaks can keep regia_core::memory::TaggingAllocator: it runs the same hook.
```

`PlatformPlugin` sets the engine's hook (`regia_platform::crash::install_alloc_failure_report`),
which writes one `out_of_memory` report per process to `logs://crash-<timestamp>.txt`. A hook the
host set first with `regia_core::memory::set_alloc_failure_hook(|layout| ...)` stays; it can call
`regia_platform::crash::write_alloc_failure_report(layout)` itself.

- The hook gets the caller's `Layout` (the bytes the program asked for).
- It runs on the allocating thread, inside the allocator. It may allocate a little (a small
  allocation usually succeeds after a large one failed). A failure inside the hook does not run it
  again. A panic in it is caught (and under `panic = "abort"` ends the process).
- The report path takes only `try_lock`s: a failure while the same thread holds the crash context
  or the log ring leaves that part out instead of deadlocking.

## Failures the caller handles

The allocator cannot tell an infallible request (`Vec::with_capacity`) from a fallible one
(`Vec::try_reserve`). Wrap attempts whose failure the code handles in
`regia_core::memory::fallible`:

```rust,wrap
# let mut buf = Vec::<u8>::new();
# let len_from_file = 16;
let ok = regia_core::memory::fallible(|| buf.try_reserve_exact(len_from_file)).is_ok();
```

Failures inside count as `handled` and never reach the hook, so a broken file's size that the
loader refuses writes no crash report.

## `diagnostics.alloc_failures`

`{}` → `{ hook_set, tracking_allocator, failures, handled, hook_calls, last_size, last_align,
largest_size, report }`. Read permission. All counters are 0 when neither engine allocator is the
global allocator (`tracking_allocator` is `true` only for `TaggingAllocator`). `report` is the file
name of the report the engine's hook wrote, or `null`.

```json
{"jsonrpc":"2.0","id":1,"method":"diagnostics.alloc_failures","params":{}}
```

## Verify

`cargo test -p regia_platform --test alloc_failure_report` runs a child with `ReportingAllocator`
that asks for 2^62 bytes: the child aborts with Rust's message and leaves exactly one report with
the headline `out_of_memory` and the size; a refused `try_reserve` inside `fallible` leaves none.
