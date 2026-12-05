// SPDX-License-Identifier: MPL-2.0
//! ADR-12283: a connection that sees the tail of its back-to-back bursts lost far more often than
//! their first packet spreads the tail over the rest of the tick, when its endpoint polls again at
//! `Connection::spread_release_ms`. Virtual millisecond time; the packets move directly between
//! two sans-IO connections through a model of a drop-tail queue another flow keeps full: the first
//! packet of a tick's burst finds room on two ticks in three, a packet right behind it in the same
//! burst never does, and a packet sent alone later in the tick finds room on four ticks in five.
use regia_net::connection::{Channel, Connection, LinkConfig};

const TICK_HZ: u32 = 30;
const TICKS: u64 = 600;

fn link() -> LinkConfig {
    let mut config = LinkConfig::default();
    // The controller's pacing is not what is tested here: every poll may send what it holds.
    config.rate.enabled = false;
    config.rate.first_flight = false;
    config
}

fn tick_ms(k: u64) -> u64 {
    k * 1000 / u64::from(TICK_HZ)
}

/// Where a packet entered the modelled queue.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Arrival {
    /// The first packet of a tick's poll.
    Head,
    /// A later packet of the same poll.
    Tail,
    /// A packet of a poll between ticks (a released tail).
    Released,
}

fn admitted(arrival: Arrival, tick: u64) -> bool {
    match arrival {
        Arrival::Head => !tick.is_multiple_of(3),
        Arrival::Tail => false,
        Arrival::Released => !tick.is_multiple_of(5),
    }
}

/// What one run saw.
struct Run {
    /// Ticks from which at least one part arrived (index = tick).
    delivered: Vec<bool>,
    /// The first tick whose poll sent one packet and held the rest.
    first_hold: Option<u64>,
    /// `(release - tick start)` of every hold, milliseconds.
    release_offsets: Vec<u64>,
    /// Ticks after the first hold whose poll still sent both parts back to back (probes).
    whole_after_hold: u64,
    sender: Connection,
}

fn run(spread: bool) -> Run {
    let mut a = Connection::new(link());
    let mut b = Connection::new(link());
    a.set_tick_rate(TICK_HZ);
    b.set_tick_rate(TICK_HZ);
    a.set_spread_unreliable(spread);
    assert_eq!(a.spread_unreliable(), spread);
    let mut delivered = vec![false; TICKS as usize];
    let (mut first_hold, mut release_offsets, mut whole_after_hold) = (None, Vec::new(), 0);
    let mut tick = 0;
    for now in 0..tick_ms(TICKS) {
        let mut sent = Vec::new();
        if tick < TICKS && now == tick_ms(tick) {
            // Two parts of one snapshot, each carrying the tick: too large to share a packet.
            for (part, len) in [(0u8, 900usize), (1, 700)] {
                let mut bytes = vec![part; len];
                bytes[..8].copy_from_slice(&tick.to_le_bytes());
                a.send(Channel::Unreliable, bytes, 0).expect("queued");
            }
            let packets = a.poll(now, &[]);
            match a.spread_release_ms() {
                Some(at) => {
                    first_hold.get_or_insert(tick);
                    release_offsets.push(at - now);
                    assert_eq!(packets.len(), 1, "tick {tick}: one packet, the rest held");
                }
                None => {
                    assert_eq!(packets.len(), 2, "tick {tick}: both parts back to back");
                    if first_hold.is_some() {
                        whole_after_hold += 1;
                    }
                }
            }
            for (i, p) in packets.into_iter().enumerate() {
                let arrival = if i == 0 { Arrival::Head } else { Arrival::Tail };
                sent.push((arrival, p));
            }
            tick += 1;
        } else if a.spread_release_ms().is_some_and(|at| at <= now) {
            for p in a.poll(now, &[]) {
                sent.push((Arrival::Released, p));
            }
            assert_eq!(a.spread_release_ms(), None, "the release sent what was held");
        }
        let current = tick.saturating_sub(1);
        for (arrival, p) in sent {
            if admitted(arrival, current) {
                b.receive(&p, now).expect("valid packet");
            }
        }
        while let Some((channel, bytes)) = b.next_message() {
            assert_eq!(channel, Channel::Unreliable);
            let mut id = [0u8; 8];
            id.copy_from_slice(&bytes[..8]);
            delivered[u64::from_le_bytes(id) as usize] = true;
        }
        // The way back is clean: acknowledgments arrive at once.
        for p in b.poll(now, &[]) {
            a.receive(&p, now).expect("valid ack");
        }
    }
    Run {
        delivered,
        first_hold,
        release_offsets,
        whole_after_hold,
        sender: a,
    }
}

fn lost_share(delivered: &[bool]) -> f64 {
    delivered.iter().filter(|d| !**d).count() as f64 / delivered.len().max(1) as f64
}

#[test]
fn a_burst_whose_tail_is_lost_is_spread_over_the_tick() {
    let r = run(true);
    let first = r
        .first_hold
        .expect("the tail's loss was seen and the burst spread");
    // 64 outcomes of each place, and the loss verdicts of the latest ones, take a few seconds.
    assert!(first < 150, "spreading started at tick {first}");
    assert!(r.sender.spreading_unreliable());
    // Two parts: the second leaves half of the 34 ms lifetime later.
    assert!(
        r.release_offsets.iter().all(|&o| o == 17),
        "{:?}",
        r.release_offsets
    );
    // One burst in 16 still leaves whole, so the comparison stays current.
    let spread_ticks = TICKS - first;
    assert!(
        r.whole_after_hold >= spread_ticks / 16 - 1 && r.whole_after_hold <= spread_ticks / 16 + 1,
        "{} whole bursts in {spread_ticks} ticks",
        r.whole_after_hold
    );
    assert_eq!(r.sender.stats().spread_holds, r.release_offsets.len() as u64);
    // Before: a tick whose first packet found no room lost both parts (a third of the ticks).
    // Spread: both are lost only when the head and the released tail both find none.
    let before = lost_share(&r.delivered[..first as usize]);
    let after = lost_share(&r.delivered[first as usize..]);
    assert!(
        before > 0.3,
        "back to back: {before:.3} of the ticks delivered nothing"
    );
    assert!(after < 0.12, "spread: {after:.3} of the ticks delivered nothing");
}

#[test]
fn an_endpoint_that_polls_once_a_tick_never_holds() {
    let r = run(false);
    assert_eq!(r.first_hold, None);
    assert_eq!(r.sender.stats().spread_holds, 0);
    // The signal is still measured (the connection reports it), but nothing waits on it.
    assert!(r.sender.spreading_unreliable());
    assert!(lost_share(&r.delivered) > 0.3);
}
