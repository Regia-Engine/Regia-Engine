// SPDX-License-Identifier: MPL-2.0
//! The send budget's credit across polls (ADR-16250): the [`Pacer`] buckets refill from elapsed
//! time and keep both debt and credit between polls, so how often the sender polls does not
//! change what it may send, and a fragmented message larger than the bucket leaves whole and is
//! paid back by the next polls instead of being starved or split.

use super::{PACING_BURST_PACKETS, Pacer};

const PACKET: usize = 1200;
/// A message of five fragments, sent together once the bucket is out of debt.
const MESSAGE: usize = 5 * PACKET;
const RATE: f64 = 20_000.0;
const TICK_MS: u64 = 16;

/// A saturating sender polling every `poll_ms` for `run_ms`: the bytes it sent and the most debt
/// the bucket carried.
fn saturate(poll_ms: u64, run_ms: u64) -> (f64, f64) {
    let mut budget = Pacer::with_gain(PACKET, 1.0);
    let depth = budget.depth(RATE, TICK_MS, 1, PACKET);
    let mut sent = 0.0;
    let mut most_debt: f64 = 0.0;
    let mut now = 0;
    while now <= run_ms {
        budget.refill(now, RATE, depth);
        while budget.ready() {
            budget.spend(MESSAGE);
            sent += MESSAGE as f64;
        }
        most_debt = most_debt.max(-budget.tokens);
        now += poll_ms;
    }
    (sent, most_debt)
}

#[test]
fn send_budget_is_the_same_at_any_poll_interval_up_to_the_bucket_depth() {
    let run_ms = 10_000;
    let target = RATE * run_ms as f64 / 1000.0;
    let depth = Pacer::with_gain(0, 1.0).depth(RATE, TICK_MS, 1, PACKET);
    assert_eq!(depth, (PACING_BURST_PACKETS * PACKET) as f64);
    for poll_ms in [1, 4, 16, 50, 100, 200] {
        let (sent, debt) = saturate(poll_ms, run_ms);
        // At most one message plus the first burst over the target; under it by at most the
        // message the last poll could not afford yet.
        assert!(
            sent <= target + (MESSAGE + PACKET) as f64 && sent >= target - MESSAGE as f64,
            "polling every {poll_ms} ms sent {sent} bytes, the rate gives {target}"
        );
        // The message larger than the depth left whole: the bucket went into debt and the debt
        // carried into the next polls.
        assert!(debt > 0.0, "polling every {poll_ms} ms never carried debt");
    }
}

#[test]
fn debt_carries_across_polls_and_is_paid_back_by_elapsed_time() {
    let mut b = Pacer::with_gain(PACKET, 1.0);
    let depth = b.depth(RATE, TICK_MS, 1, PACKET);
    b.refill(0, RATE, depth);
    assert!(b.ready());
    b.spend(MESSAGE);
    // 4800 bytes of debt at 20 kB/s: 240 ms, however many polls come in between.
    let mut ready_at = None;
    for now in 1..=400 {
        b.refill(now, RATE, depth);
        if b.ready() {
            ready_at = Some(now);
            break;
        }
    }
    let debt = (MESSAGE - PACKET) as f64;
    let expected = (debt * 1000.0 / RATE) as u64;
    let at = ready_at.expect("the debt is paid back");
    assert!(
        at.abs_diff(expected) <= 1,
        "ready again at {at} ms, the debt pays back at {expected} ms"
    );
    // A poll after a long gap earns at most the depth: credit is bounded, not reset.
    let mut c = Pacer::with_gain(0, 1.0);
    c.refill(0, RATE, depth);
    c.refill(10_000, RATE, depth);
    let mut n = 0;
    while c.ready() {
        c.spend(PACKET);
        n += 1;
    }
    assert_eq!(n, PACING_BURST_PACKETS, "a long gap earned more than the depth");
}
