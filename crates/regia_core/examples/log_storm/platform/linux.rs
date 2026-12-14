// SPDX-License-Identifier: MPL-2.0
//! Optional Linux scheduler counters sampled outside the timed frame loop.

/// Reads cumulative counters for the calling thread, outside the timed frame loop.
pub(super) fn snapshot() -> Option<[u64; 5]> {
    let sched = std::fs::read_to_string("/proc/thread-self/schedstat").ok()?;
    let mut fields = sched.split_whitespace();
    let run = fields.next()?.parse().ok()?;
    let wait = fields.next()?.parse().ok()?;
    let slices = fields.next()?.parse().ok()?;
    let status = std::fs::read_to_string("/proc/thread-self/status").ok()?;
    let count = |name: &str| -> Option<u64> {
        status
            .lines()
            .find_map(|line| line.strip_prefix(name))?
            .trim()
            .parse()
            .ok()
    };
    Some([
        run,
        wait,
        slices,
        count("voluntary_ctxt_switches:")?,
        count("nonvoluntary_ctxt_switches:")?,
    ])
}
