// SPDX-License-Identifier: MPL-2.0
//! Directional wire-service measurements using the peer's packet arrival stamps (ADR-13198).

use crate::ack::AckFrame;
use crate::cc::PACING_BURST_PACKETS;

/// A busy connection periodically verifies that its access rate still applies.
const REFRESH_MS: u64 = 6 * super::DISPERSION_WINDOW_MS;
/// Serialization time, at a path's measured access rate, of the padded members of a refresh
/// train. Long enough for a dispersion sample (48 ms) with room to spare; a full train takes
/// about 340 ms on a 64 kbit/s uplink and overflows a small access queue, delaying or dropping
/// the inputs behind it.
const REFRESH_TRAIN_MS: f64 = 64.0;
/// Time for the initial train to return receiver timestamps before later traffic can supersede it.
const FEEDBACK_GRACE_MS: u64 = 700;
/// Keepalive intervals after the train's departure with nothing heard from the peer before a
/// bulk join's live updates stop waiting for the train's feedback.
/// One interval can pass on a short path before the peer's first packet arrives; two leave room for it.
const UNHEARD_RELAX_INTERVALS: u64 = 2;

#[derive(Debug, Default, Clone, Copy)]
struct Member {
    wire_bytes: usize,
    delivered: bool,
    arrival_ms: Option<u16>,
}

#[derive(Debug, Default)]
struct Train {
    first_seq: u64,
    sent_ms: Option<u64>,
    packets: [Member; PACING_BURST_PACKETS],
    count: usize,
    longest_span_ms: u16,
}

impl Train {
    fn outstanding(&self, next: u64, largest_acked: Option<u64>) -> u64 {
        let acked = largest_acked.map_or(self.first_seq, |s| s.saturating_add(1).max(self.first_seq));
        next.saturating_sub(acked)
    }
}

#[derive(Debug, Default)]
pub(super) struct DeliveryProbe {
    train: Option<Train>,
    engaged: bool,
    replication: bool,
    rx_burst: Option<(u64, usize)>,
    prompt_feedback: bool,
    sampled_ms: Option<u64>,
    attempted_ms: u64,
    order_started_ms: Option<u64>,
    /// Virtual departure time after charging every accepted IP datagram.
    next_ms: f64,
    rate: Option<f64>,
    /// Dispersion rate of the latest sampled train, whatever its verdict. A wide verdict leaves
    /// `rate` empty, but the train's spread still measures the path.
    train_rate: Option<f64>,
}

impl DeliveryProbe {
    pub(super) fn reset_path(&mut self) {
        *self = Self {
            replication: self.replication,
            ..Self::default()
        };
    }

    pub(super) fn use_replication(&mut self) {
        self.replication = true;
    }

    pub(super) fn needs_padding(&self) -> bool {
        !self.replication
    }

    /// Pings and padding fill a train that a packet of application data started. A connection
    /// with nothing to send (a handshake's confirming record, a resume) sends nothing extra,
    /// and its first data still leaves at once.
    pub(super) fn pads_train(&self) -> bool {
        self.needs_padding() && self.train.as_ref().is_some_and(|t| t.count > 0)
    }

    /// Length the members after a train's timing marker are padded to. A first train, and a
    /// refresh on a path without a measured access rate, pad each to three quarters of the MTU
    /// (margin for outer transport protection). A refresh on a path with a measured rate spreads
    /// [`REFRESH_TRAIN_MS`] of that rate, at least the half MTU a sample needs, over its padded
    /// members, so the train costs the path a few ticks of queue.
    pub(super) fn pad_target(&self, mtu: usize) -> usize {
        let full = mtu - mtu.div_ceil(4);
        match (self.sampled_ms, self.rate) {
            (Some(_), Some(rate)) => {
                let bytes = (rate * REFRESH_TRAIN_MS / 1_000.0).max((mtu / 2) as f64);
                let members = (PACING_BURST_PACKETS - 1) as f64;
                ((bytes / members).ceil() as usize).min(full)
            }
            _ => full,
        }
    }

    pub(super) fn received(&mut self, now_ms: u64, bytes: usize, mtu: usize) {
        if self.prompt_feedback || !self.waiting_for_sample() {
            return;
        }
        let previous = self
            .rx_burst
            .filter(|(at, _)| *at == now_ms)
            .map_or(0, |(_, n)| n);
        let total = previous.saturating_add(bytes);
        self.rx_burst = Some((now_ms, total));
        self.prompt_feedback = total >= mtu.saturating_mul(2);
    }

    /// Reserve one more outgoing datagram for live state. A host allocation or
    /// a peer returning a train in one poll allows live state to use the ordinary
    /// pacer while the bulk join still waits for its own outbound acknowledgments.
    pub(super) fn live_state_allowed(&self, next: u64, largest_acked: Option<u64>, host_paced: bool) -> bool {
        self.replication
            && (host_paced
                || self.prompt_feedback
                || self
                    .train
                    .as_ref()
                    .is_some_and(|t| t.outstanding(next, largest_acked) <= PACING_BURST_PACKETS as u64))
    }

    pub(super) fn snapshot_rate(&self, target: f64, tick_ms: u64, mtu: usize) -> f64 {
        self.rate.map_or(target, |rate| {
            // Reserve room for reliable messages, packet headers and feedback.
            // Once a tick carries most of a datagram, the reserve costs at most
            // a quarter of a datagram per tick.
            let reserve = mtu as f64 * 250.0 / tick_ms.max(1) as f64;
            target.min((rate * 0.44).max(rate - reserve))
        })
    }

    pub(super) fn arm(&mut self) {
        self.engaged = true;
        if self.sampled_ms.is_none() {
            self.train.get_or_insert_with(Train::default);
        }
    }

    pub(super) fn refresh(&mut self, now_ms: u64) {
        if self
            .sampled_ms
            .is_some_and(|last| now_ms.saturating_sub(last.max(self.attempted_ms)) >= REFRESH_MS)
        {
            self.train.get_or_insert_with(Train::default);
        }
    }

    pub(super) fn refreshing(&self) -> bool {
        self.sampled_ms.is_some() && self.train.is_some()
    }

    pub(super) fn retry(&mut self) {
        if self.engaged {
            self.arm();
        }
    }

    pub(super) fn next_send_ms(&self, now_ms: u64, burst_ms: f64) -> u64 {
        if self.rate.is_some() {
            now_ms.max((self.next_ms - burst_ms).ceil() as u64)
        } else {
            now_ms
        }
    }

    pub(super) fn charge(&mut self, now_ms: u64, wire_bytes: usize, burst_ms: f64) {
        if let Some(rate) = self.rate {
            // A full datagram may go into debt. Control, input and loss probes that
            // need to leave during that debt extend the next data departure.
            let start = self.next_ms.max(now_ms as f64 - burst_ms);
            self.next_ms = start + wire_bytes as f64 * 1_000.0 / (0.95 * rate);
        }
    }

    pub(super) fn rate(&self) -> Option<f64> {
        self.rate
    }

    /// Wire bytes per second the latest sampled train delivered, narrow or wide (ADR-16242).
    /// Four datagrams of a full MTU spread over several serialization times, so on a path too
    /// fast for a narrow verdict they resolve far higher rates than a pair of small input
    /// datagrams, whose spread on a jittery path is mostly the jitter.
    pub(super) fn train_rate(&self) -> Option<f64> {
        self.train_rate
    }

    pub(super) fn order_started(&mut self, now_ms: u64) {
        self.order_started_ms = Some(now_ms);
    }

    /// A closing fragment can join a departing input after the order has waited
    /// through the burst allowance and the serialization of one full datagram.
    /// The extended deadline is one datagram time past the ordinary deadline.
    pub(super) fn closing_order_due(&self, now_ms: u64, burst_ms: f64, wire_mtu: usize) -> bool {
        let (Some(start), Some(rate)) = (self.order_started_ms, self.rate) else {
            return false;
        };
        let deadline = burst_ms + wire_mtu as f64 * 1_000.0 / rate;
        now_ms.saturating_sub(start) as f64 >= deadline && self.next_send_ms(now_ms, deadline) <= now_ms
    }

    pub(super) fn waiting_for_sample(&self) -> bool {
        self.train.is_some() && self.sampled_ms.is_none()
    }

    /// The peer acknowledged a packet sent after the train and none of the train's members.
    pub(super) fn train_lost(&self, largest_acked: Option<u64>) -> bool {
        self.train.as_ref().is_some_and(|t| {
            t.count > 0
                && largest_acked.is_some_and(|acked| acked >= t.first_seq.saturating_add(t.count as u64))
                && t.packets[..t.count].iter().all(|m| !m.delivered)
        })
    }

    pub(super) fn asks_for_timestamps(&self) -> bool {
        self.train.is_some()
    }

    /// Application acknowledgments can leave through the ordinary pacer during a measurement.
    /// A bulk replication sender reserves the initial window, then retries live updates at the
    /// keepalive cadence until the sample or a later acknowledgment releases the window.
    /// Until the peer's first packet arrives, the round trip is at least the train's age: a
    /// peer still unheard [`UNHEARD_RELAX_INTERVALS`] keepalive intervals after the train left is
    /// on a long path whose feedback may not return inside the grace, so live updates leave at the
    /// keepalive cadence from then on instead of waiting the whole grace (ADR-13373).
    pub(super) fn allow_waiting_update(
        &self,
        now_ms: u64,
        last_update_ms: Option<u64>,
        interval_ms: u64,
        peer_heard: bool,
    ) -> bool {
        !self.replication
            || (self
                .train
                .as_ref()
                .and_then(|train| train.sent_ms)
                .is_some_and(|sent| {
                    let age = now_ms.saturating_sub(sent);
                    age > FEEDBACK_GRACE_MS
                        || (!peer_heard && age >= interval_ms.saturating_mul(UNHEARD_RELAX_INTERVALS))
                })
                && last_update_ms.is_none_or(|last| now_ms.saturating_sub(last) >= interval_ms))
    }

    pub(super) fn gathering(&self, now_ms: u64) -> bool {
        self.train
            .as_ref()
            .is_some_and(|t| t.count < t.packets.len() && t.sent_ms.is_none_or(|at| at == now_ms))
    }

    pub(super) fn window_full(&self, now_ms: u64, next: u64, largest_acked: Option<u64>) -> bool {
        self.train.as_ref().is_some_and(|t| {
            self.sampled_ms.is_none()
                && !self.gathering(now_ms)
                && t.outstanding(next, largest_acked) >= t.packets.len() as u64
        })
    }

    pub(super) fn sent(&mut self, now_ms: u64, seq: u64, wire_bytes: usize, data: bool) {
        if !self.gathering(now_ms) {
            return;
        }
        if let Some(t) = &mut self.train {
            if t.count == 0 {
                // Only application data starts a train; an acknowledgment or a ping does not.
                if !data {
                    return;
                }
                self.attempted_ms = now_ms;
                t.first_seq = seq;
                t.sent_ms = Some(now_ms);
            }
            if seq == t.first_seq.saturating_add(t.count as u64) {
                t.packets[t.count].wire_bytes = wire_bytes;
                t.count += 1;
            }
        }
    }

    pub(super) fn observe(&mut self, frame: &AckFrame, now_ms: u64, tick_ms: u64, mtu: usize) {
        let Some(t) = &mut self.train else { return };
        let members = &mut t.packets[..t.count];
        for (i, member) in members.iter_mut().enumerate() {
            let seq = t.first_seq.saturating_add(i as u64);
            member.delivered |= frame.contains(seq);
            if !member.delivered {
                continue;
            }
            if seq == frame.largest {
                member.arrival_ms = Some(frame.arrival_ms);
            } else if let Some(stamp) = frame.timestamps.iter().find(|stamp| stamp.packet == seq)
                && stamp.after_largest_us.unsigned_abs() < 10_000_000
            {
                member.arrival_ms = Some(
                    frame
                        .arrival_ms
                        .wrapping_add((stamp.after_largest_us / 1_000) as u16),
                );
            }
        }

        // Only the bytes following the first stamped packet serialize during the interval.
        // A hole may have been lost before reaching the bottleneck. The return trip and the
        // offset between the two endpoints' clocks do not enter this measurement.
        let mut stamped = members
            .iter()
            .enumerate()
            .filter_map(|(i, m)| Some((i, m.arrival_ms?)));
        if let Some((first, start)) = stamped.next()
            && let Some((last, end)) = stamped.next_back()
        {
            let span = end.wrapping_sub(start);
            let bytes: usize = members[first + 1..=last]
                .iter()
                .filter(|m| m.delivered)
                .map(|m| m.wire_bytes)
                .sum();
            if span >= t.longest_span_ms && span < 10_000 && bytes >= mtu / 2 {
                let rate = bytes as f64 * 1_000.0 / f64::from(span.max(1));
                if span >= 48 {
                    self.sampled_ms = Some(now_ms);
                    self.rate = (rate < mtu as f64 * 1_000.0 / tick_ms.max(1) as f64 * 1.1).then_some(rate);
                    self.train_rate = Some(rate);
                } else if bytes >= mtu && t.count == PACING_BURST_PACKETS {
                    self.sampled_ms = Some(now_ms);
                    self.rate = None;
                    self.train_rate = Some(rate);
                } else if self.sampled_ms.is_some()
                    && self
                        .rate
                        .is_some_and(|measured| f64::from(span) * 2.0 * measured < bytes as f64 * 1_000.0)
                {
                    // A refresh train sized to the measured rate crossed the path in under half
                    // the time that rate predicts: the access rate no longer applies, and the
                    // next refresh is a full train.
                    self.sampled_ms = Some(now_ms);
                    self.rate = None;
                }
                t.longest_span_ms = span;
            }
        }
        let expired = t.sent_ms.is_some_and(|sent| now_ms.saturating_sub(sent) > 3_000);
        let passed = self.sampled_ms.is_none()
            && frame.largest > t.first_seq.saturating_add(PACING_BURST_PACKETS as u64)
            && t.sent_ms
                .is_some_and(|sent| now_ms.saturating_sub(sent) > FEEDBACK_GRACE_MS);
        if expired
            || passed
            || (t.count == PACING_BURST_PACKETS && members.iter().all(|m| m.arrival_ms.is_some()))
        {
            self.train = None;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn train() -> DeliveryProbe {
        let mut path = DeliveryProbe::default();
        path.arm();
        for seq in 100..104 {
            path.sent(1_000, seq, 1_200, true);
        }
        path
    }

    fn report(seq: u64, delivered: Vec<(u64, u64)>, stamp: u16) -> AckFrame {
        AckFrame {
            largest: seq,
            ranges: delivered,
            arrival_ms: stamp,
            ..Default::default()
        }
    }

    /// A train lost whole is told apart from one whose feedback is late: only an acknowledgment
    /// of a later packet that names none of the members marks it lost.
    #[test]
    fn a_train_is_lost_once_a_later_packet_is_acknowledged_without_its_members() {
        let mut path = train();
        assert!(!path.train_lost(None));
        assert!(!path.train_lost(Some(103)));
        path.observe(&report(104, vec![(104, 104)], 10), 1_050, 33, 1_200);
        assert!(path.train_lost(Some(104)));
        let mut path = train();
        path.observe(&report(104, vec![(102, 104)], 10), 1_050, 33, 1_200);
        assert!(!path.train_lost(Some(104)));
    }

    #[test]
    fn stamps_measure_the_outbound_train_even_when_acks_return_together() {
        let mut path = train();
        path.observe(&report(100, vec![(100, 100)], 65_450), 2_000, 33, 1_200);
        path.observe(&report(103, vec![(100, 103)], 139), 2_000, 33, 1_200);
        assert_eq!(path.rate, Some(16_000.0));
    }

    #[test]
    fn an_unacknowledged_middle_packet_spends_no_measured_capacity() {
        let mut path = train();
        path.observe(&report(100, vec![(100, 100)], 10), 2_000, 33, 1_200);
        path.observe(&report(103, vec![(102, 103), (100, 100)], 160), 2_600, 33, 1_200);
        assert_eq!(path.rate, Some(16_000.0));
    }

    #[test]
    fn idle_credit_and_an_essential_datagram_both_enter_the_next_wake() {
        let mut path = train();
        path.observe(&report(100, vec![(100, 100)], 50), 2_000, 33, 1_200);
        path.observe(&report(103, vec![(100, 103)], 275), 2_000, 33, 1_200);
        assert_eq!(path.next_send_ms(8_000, 100.0), 8_000);
        // Only 100 ms of idle credit survives. The fourth datagram uses the
        // essential class, and ordinary data must wait for those bytes too.
        for _ in 0..4 {
            path.charge(8_000, 1_140, 100.0);
        }
        assert_eq!(path.next_send_ms(8_000, 100.0), 8_100);
    }

    #[test]
    fn a_new_train_can_release_a_previous_access_rate_after_a_path_upgrade() {
        let mut path = train();
        for i in 0..4 {
            path.observe(
                &report(100 + i, vec![(100, 100 + i)], (i * 75) as u16),
                2_000,
                33,
                1_200,
            );
        }
        assert_eq!(path.rate(), Some(16_000.0));
        path.refresh(2_000 + REFRESH_MS - 1);
        assert!(!path.refreshing());
        let now = 2_000 + REFRESH_MS;
        path.refresh(now);
        assert!(path.refreshing());
        assert!(!path.waiting_for_sample());
        for seq in 104..108 {
            path.sent(now, seq, 1_200, true);
        }
        for seq in 104..108 {
            path.observe(&report(seq, vec![(104, seq)], 500), now + 50, 33, 1_200);
        }
        assert_eq!(path.rate(), None);
        assert_eq!(path.next_send_ms(now + 50, 100.0), now + 50);
    }

    /// A path measured at 16 kB/s after its first train (members of 1,200 bytes, 75 ms apart).
    fn measured() -> DeliveryProbe {
        let mut path = train();
        for i in 0..4 {
            path.observe(
                &report(100 + i, vec![(100, 100 + i)], (i * 75) as u16),
                2_000,
                33,
                1_200,
            );
        }
        assert_eq!(path.rate(), Some(16_000.0));
        path
    }

    /// Sends a refresh train at the refresh time: a 100-byte timing marker and three padded
    /// members, stamped at `stamps` by the peer.
    fn refresh_train(path: &mut DeliveryProbe, stamps: [u16; 4]) -> u64 {
        let now = 2_000 + REFRESH_MS;
        path.refresh(now);
        assert!(path.refreshing());
        let pad = path.pad_target(1_200);
        path.sent(now, 104, 100, true);
        for seq in 105..108 {
            path.sent(now, seq, pad + crate::cc::DATAGRAM_OVERHEAD_BYTES, false);
        }
        for (i, stamp) in stamps.into_iter().enumerate() {
            let seq = 104 + i as u64;
            path.observe(&report(seq, vec![(104, seq)], stamp), now + 200, 33, 1_200);
        }
        now
    }

    /// ADR-16165: a refresh on a measured slow path pads about [`REFRESH_TRAIN_MS`] of the measured
    /// rate, not the first train's three quarters of the MTU per member.
    #[test]
    fn a_refresh_on_a_measured_path_pads_a_train_sized_to_the_rate() {
        let mut first = DeliveryProbe::default();
        first.arm();
        assert_eq!(first.pad_target(1_200), 900);
        let path = measured();
        // 64 ms at 16 kB/s is 1,024 bytes over three members.
        assert_eq!(path.pad_target(1_200), 342);
        // Half an MTU at least, so the sample has the bytes it needs.
        let mut thin = measured();
        thin.rate = Some(4_000.0);
        assert_eq!(thin.pad_target(1_200), 200);
        let mut fast = measured();
        fast.rate = None;
        assert_eq!(fast.pad_target(1_200), 900);
    }

    #[test]
    fn a_short_refresh_train_on_the_same_path_measures_the_rate_again() {
        let mut path = measured();
        // 3 x (342 + 28) bytes at 16 bytes per ms.
        refresh_train(&mut path, [500, 523, 546, 569]);
        let rate = path.rate().expect("still a measured access rate");
        assert!((15_000.0..=17_000.0).contains(&rate), "{rate}");
        assert!(!path.refreshing());
    }

    #[test]
    fn a_short_refresh_train_that_crosses_faster_releases_the_rate() {
        let mut path = measured();
        let now = refresh_train(&mut path, [500, 502, 504, 506]);
        assert_eq!(path.rate(), None);
        assert_eq!(path.next_send_ms(now + 200, 100.0), now + 200);
        assert_eq!(path.pad_target(1_200), 900);
    }

    #[test]
    fn producer_allowance_uses_evidence_and_respects_the_existing_cap() {
        let mut path = train();
        assert_eq!(path.snapshot_rate(250_000.0, 33, 1_200), 250_000.0);
        path.observe(&report(100, vec![(100, 100)], 10), 2_000, 33, 1_200);
        path.observe(&report(103, vec![(100, 103)], 235), 2_000, 33, 1_200);
        let allowance = path.snapshot_rate(250_000.0, 33, 1_200);
        assert!(allowance > 0.0 && allowance < 16_000.0);
        assert_eq!(path.snapshot_rate(3_000.0, 33, 1_200), 3_000.0);
    }

    #[test]
    fn a_closing_order_waits_for_serialization_and_repays_essential_bytes() {
        let mut path = train();
        path.observe(&report(100, vec![(100, 100)], 10), 2_000, 33, 1_200);
        path.observe(&report(103, vec![(100, 103)], 235), 2_000, 33, 1_200);
        assert!(!path.closing_order_due(3_000, 100.0, 1_200));
        path.order_started(3_000);
        assert!(!path.closing_order_due(3_174, 100.0, 1_200));
        assert!(path.closing_order_due(3_175, 100.0, 1_200));
        for _ in 0..4 {
            path.charge(3_175, 1_140, 100.0);
        }
        assert!(!path.closing_order_due(3_175, 100.0, 1_200));
        assert!(path.closing_order_due(3_200, 100.0, 1_200));
    }

    #[test]
    fn measured_fragments_share_the_remainder_and_report_the_cut_in_use() {
        use super::super::{Channel, Connection, StreamId};

        let mut link = Connection::new(Default::default());
        link.delivery_probe = train();
        link.delivery_probe
            .observe(&report(100, vec![(100, 100)], 10), 2_000, 33, 1_200);
        link.delivery_probe
            .observe(&report(103, vec![(100, 103)], 235), 2_000, 33, 1_200);
        let full = link.fragment_bytes(0);
        let bytes = vec![7; 80 * full + 1];
        let count = bytes.len().div_ceil(full);
        let smallest = bytes.len() / count;
        link.send(Channel::Stream(StreamId::GAME_RPC), bytes, 0)
            .expect("order");
        assert_eq!(link.reliable_out.len(), count);
        assert!(
            link.reliable_out
                .iter()
                .all(|f| (smallest..=smallest + 1).contains(&f.bytes.len()) && !f.small_cut)
        );
        assert!(!link.cuts_small_fragments());
    }

    #[test]
    fn a_live_slot_and_a_host_allocation_leave_the_join_ack_clock_intact() {
        let mut path = train();
        path.use_replication();
        assert!(path.window_full(1_100, 104, None));
        assert!(path.live_state_allowed(104, None, false));
        assert!(!path.live_state_allowed(105, None, false));
        assert!(path.live_state_allowed(105, None, true));
        path.received(1_110, 1_200, 1_200);
        path.received(1_120, 1_200, 1_200);
        assert!(!path.live_state_allowed(105, None, false));
        path.received(1_120, 1_200, 1_200);
        assert!(path.live_state_allowed(105, None, false));
        assert!(path.window_full(1_121, 105, None));
        assert_eq!(path.rate(), None);
    }

    #[test]
    fn a_full_probe_window_retries_live_state_at_the_keepalive_cadence() {
        use super::super::{Channel, Connection, LinkConfig};

        let config = LinkConfig::default();
        let interval = config.keepalive_ms;
        let mut sender = Connection::new(config);
        sender.set_tick_rate(30);
        sender.delivery_probe = train();
        sender.delivery_probe.use_replication();
        sender.local_seq = 105;
        let start = 1_000 + FEEDBACK_GRACE_MS + 1;
        sender.poll(start, &[]);
        sender.send(Channel::Unreliable, vec![1], 0).expect("live update");
        sender.poll_transmit(start, &[], |_| Err(crate::socket::TxRefused::SocketDrop));
        assert_eq!(sender.ordinary_sent_ms, None);
        sender.poll(start, &[]);
        assert_eq!(sender.ordinary_sent_ms, Some(start));

        for now in [start + interval - 1, start + interval] {
            sender.poll(now, &[]);
            sender.send(Channel::Unreliable, vec![2], 0).expect("live update");
            sender.poll(now, &[]);
            assert!(sender.delivery_probe.waiting_for_sample());
            let expected = if now == start + interval { now } else { start };
            assert_eq!(sender.ordinary_sent_ms, Some(expected));
        }
    }

    #[test]
    fn one_receive_poll_does_not_label_a_fast_link_as_slow() {
        let mut path = train();
        path.observe(&report(100, vec![(100, 100)], 40), 2_000, 33, 1_200);
        path.observe(&report(103, vec![(100, 103)], 40), 2_750, 33, 1_200);
        assert!(path.sampled_ms.is_some());
        assert_eq!(path.rate, None);
    }

    /// A wide verdict sets no pacing rate but keeps the train's own dispersion as a capacity
    /// floor; a new path forgets it.
    #[test]
    fn a_wide_train_keeps_its_dispersion_rate() {
        let mut path = train();
        assert_eq!(path.train_rate(), None);
        path.observe(&report(100, vec![(100, 100)], 40), 2_000, 33, 1_200);
        path.observe(&report(103, vec![(100, 103)], 45), 2_000, 33, 1_200);
        assert_eq!(path.rate(), None);
        assert_eq!(path.train_rate(), Some(720_000.0));
        path.reset_path();
        assert_eq!(path.train_rate(), None);

        let mut path = train();
        path.observe(&report(100, vec![(100, 100)], 10), 2_000, 33, 1_200);
        path.observe(&report(103, vec![(100, 103)], 235), 2_000, 33, 1_200);
        assert_eq!(path.rate(), Some(16_000.0));
        assert_eq!(path.train_rate(), Some(16_000.0));
    }

    /// On a wide path the capacity reading is the larger of the train's rate and the passive
    /// pairs in the window: a pair spread by jitter does not pull it under the train.
    #[test]
    fn a_wide_train_floors_the_passive_capacity_reading() {
        use super::super::Connection;

        let mut link = Connection::new(Default::default());
        link.capacity_samples.push_back((1_900, 57_000.0));
        assert_eq!(link.path_capacity_bytes_per_second(2_000), Some(57_000.0));
        link.delivery_probe = train();
        link.delivery_probe
            .observe(&report(100, vec![(100, 100)], 40), 2_000, 33, 1_200);
        link.delivery_probe
            .observe(&report(103, vec![(100, 103)], 45), 2_000, 33, 1_200);
        assert_eq!(link.path_capacity_bytes_per_second(2_000), Some(720_000.0));
        link.capacity_samples.push_back((2_000, 900_000.0));
        assert_eq!(link.path_capacity_bytes_per_second(2_000), Some(900_000.0));
    }
}
