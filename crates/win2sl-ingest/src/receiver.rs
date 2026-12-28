use std::collections::{HashMap, VecDeque};
use std::net::{Ipv4Addr, SocketAddr};
use std::time::{Duration, Instant};

use socket2::{Domain, Protocol, Socket, Type};
use tokio::net::UdpSocket;
use win2sl_codec::udp::{PacketSequenceOutcome, ResendBitmap};

use crate::config::IngestConfig;
use crate::error::IngestError;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PendingResend {
    pub target: SocketAddr,
    pub pkt_no: u8,
    pub send_at: Instant,
}

#[derive(Debug)]
struct HostState {
    bitmap: ResendBitmap,
    last_seen_seq: u64,
    newest_pkt_no: Option<u8>,
    /// Resend requests this sender may still get: one per datagram received. Sender addresses can
    /// be forged, so more would let anyone flood a third party through us.
    resend_credit: u8,
}

#[derive(Debug)]
pub struct HostTracker {
    max_hosts: usize,
    resend_delay: Duration,
    no_resend: bool,
    hosts: HashMap<SocketAddr, HostState>,
    pending: VecDeque<PendingResend>,
    access_seq: u64,
}

impl HostTracker {
    pub fn new(max_hosts: usize, resend_delay: Duration, no_resend: bool) -> Self {
        Self {
            max_hosts: max_hosts.max(1),
            resend_delay,
            no_resend,
            hosts: HashMap::new(),
            pending: VecDeque::new(),
            access_seq: 0,
        }
    }

    pub fn len(&self) -> usize {
        self.hosts.len()
    }

    pub fn is_empty(&self) -> bool {
        self.hosts.is_empty()
    }

    pub fn contains_host(&self, addr: &SocketAddr) -> bool {
        self.hosts.contains_key(addr)
    }

    pub fn observe(
        &mut self,
        sender: SocketAddr,
        pkt_no: u8,
        orig_pkt_no: u8,
        now: Instant,
    ) -> PacketSequenceOutcome {
        self.access_seq = self.access_seq.wrapping_add(1);
        if !self.hosts.contains_key(&sender) && self.hosts.len() >= self.max_hosts {
            self.evict_lru();
        }
        let seq = self.access_seq;
        let state = self.hosts.entry(sender).or_insert_with(|| HostState {
            bitmap: ResendBitmap::new(),
            last_seen_seq: seq,
            newest_pkt_no: None,
            resend_credit: 0,
        });
        state.last_seen_seq = seq;
        state.resend_credit = state.resend_credit.saturating_add(1);
        let outcome = state.bitmap.observe(pkt_no, orig_pkt_no);
        // Resent packets count too, or a gap they reveal would look newer than the sender.
        if state
            .newest_pkt_no
            .is_none_or(|prev| pkt_no.wrapping_sub(prev) < 128)
        {
            state.newest_pkt_no = Some(pkt_no);
            // A number that left the window must not come back to life in the next pass.
            self.pending
                .retain(|p| p.target != sender || pkt_no.wrapping_sub(p.pkt_no) < 128);
        }
        if !self.no_resend {
            let send_at = now + self.resend_delay;
            for &missing_no in &outcome.missing {
                let already_queued = self
                    .pending
                    .iter()
                    .any(|p| p.target == sender && p.pkt_no == missing_no);
                if !already_queued {
                    self.pending.push_back(PendingResend {
                        target: sender,
                        pkt_no: missing_no,
                        send_at,
                    });
                }
            }
        }
        outcome
    }

    pub fn pop_due_resends(&mut self, now: Instant) -> Vec<(SocketAddr, u8)> {
        let mut due = Vec::new();
        let mut remaining = VecDeque::with_capacity(self.pending.len());
        while let Some(entry) = self.pending.pop_front() {
            if entry.send_at > now {
                remaining.push_back(entry);
                continue;
            }
            let Some(host) = self.hosts.get_mut(&entry.target) else {
                continue;
            };
            // Entries outside the sender's window were already dropped by `observe`.
            if host.bitmap.is_seen(entry.pkt_no) {
                continue;
            }
            if host.resend_credit == 0 {
                // The sender's next datagram pays for it.
                remaining.push_back(entry);
                continue;
            }
            host.resend_credit -= 1;
            due.push((entry.target, entry.pkt_no));
        }
        self.pending = remaining;
        due
    }

    pub fn next_resend_deadline(&self) -> Option<Instant> {
        self.pending
            .iter()
            .filter(|p| {
                self.hosts
                    .get(&p.target)
                    .is_some_and(|host| host.resend_credit > 0)
            })
            .map(|p| p.send_at)
            .min()
    }

    fn evict_lru(&mut self) {
        let Some(victim) = self
            .hosts
            .iter()
            .min_by_key(|(_, state)| state.last_seen_seq)
            .map(|(addr, _)| *addr)
        else {
            return;
        };
        self.hosts.remove(&victim);
        self.pending.retain(|p| p.target != victim);
    }
}

pub fn bind_udp_socket(cfg: &IngestConfig) -> Result<UdpSocket, IngestError> {
    cfg.validate()?;
    let sock = Socket::new(
        Domain::for_address(cfg.bind_addr),
        Type::DGRAM,
        Some(Protocol::UDP),
    )?;
    sock.set_reuse_address(true)?;
    sock.set_recv_buffer_size(cfg.so_rcvbuf_bytes)?;
    sock.bind(&cfg.bind_addr.into())?;
    if let Some(group) = cfg.multicast_group {
        let iface = cfg.multicast_iface.unwrap_or(Ipv4Addr::UNSPECIFIED);
        sock.join_multicast_v4(&group, &iface)?;
    }
    sock.set_nonblocking(true)?;
    let std_sock: std::net::UdpSocket = sock.into();
    Ok(UdpSocket::from_std(std_sock)?)
}

pub fn check_timestamp_window(
    block_ns: i64,
    now_ns: i64,
    past_limit_secs: Option<u64>,
    future_limit_secs: Option<u64>,
    ts_all_accept: bool,
) -> bool {
    if ts_all_accept {
        return true;
    }
    if let Some(past) = past_limit_secs {
        let past_ns = secs_to_nanos_saturated(past);
        if block_ns < now_ns.saturating_sub(past_ns) {
            return false;
        }
    }
    if let Some(future) = future_limit_secs {
        let future_ns = secs_to_nanos_saturated(future);
        if block_ns > now_ns.saturating_add(future_ns) {
            return false;
        }
    }
    true
}

fn secs_to_nanos_saturated(secs: u64) -> i64 {
    i64::try_from(secs)
        .unwrap_or(i64::MAX)
        .saturating_mul(1_000_000_000)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn host_tracker_wraparound_delayed_resend_and_suppression() {
        let sender: SocketAddr = "127.0.0.1:40001".parse().expect("addr");
        let t0 = Instant::now();
        let mut tracker = HostTracker::new(100, Duration::from_secs(1), false);

        assert!(!tracker.observe(sender, 254, 254, t0).is_duplicate_resend);
        let outcome = tracker.observe(sender, 1, 1, t0);
        assert_eq!(outcome.missing, vec![255, 0]);
        assert!(
            tracker
                .pop_due_resends(t0 + Duration::from_millis(500))
                .is_empty()
        );

        // Packet 255 arrives late before resend deadline; only 0 should be requested.
        assert!(
            !tracker
                .observe(sender, 255, 255, t0 + Duration::from_millis(600))
                .is_duplicate_resend
        );
        let due = tracker.pop_due_resends(t0 + Duration::from_secs(1));
        assert_eq!(due, vec![(sender, 0)]);

        // Duplicate resend for already-seen 255 is flagged.
        assert!(
            tracker
                .observe(sender, 2, 255, t0 + Duration::from_secs(2))
                .is_duplicate_resend
        );
    }

    fn due_pkt_nos(tracker: &mut HostTracker, now: Instant) -> Vec<u8> {
        let due = tracker.pop_due_resends(now);
        due.into_iter().map(|(_, pkt_no)| pkt_no).collect()
    }

    #[test]
    fn host_tracker_requests_a_whole_burst_lost_on_a_steady_feed_at_once() {
        let sender: SocketAddr = "127.0.0.1:40001".parse().expect("addr");
        let t0 = Instant::now();
        let mut tracker = HostTracker::new(100, Duration::ZERO, false);
        // Packet numbers wrap once and end at 43.
        for i in 0..300u16 {
            tracker.observe(sender, i as u8, i as u8, t0);
        }
        // Packets 44-107 are lost: the longest gap that is still requested.
        tracker.observe(sender, 108, 108, t0);
        assert_eq!(
            due_pkt_nos(&mut tracker, t0),
            (44..108).collect::<Vec<u8>>()
        );
    }

    #[test]
    fn host_tracker_requests_a_loss_revealed_by_a_resent_packet() {
        let sender: SocketAddr = "127.0.0.1:40001".parse().expect("addr");
        let t0 = Instant::now();
        let mut tracker = HostTracker::new(100, Duration::ZERO, false);
        tracker.observe(sender, 10, 10, t0);
        tracker.observe(sender, 12, 5, t0);
        assert_eq!(due_pkt_nos(&mut tracker, t0), [11]);
    }

    #[test]
    fn host_tracker_drops_a_request_that_left_the_window_for_good() {
        let sender: SocketAddr = "127.0.0.1:40001".parse().expect("addr");
        let t0 = Instant::now();
        let mut tracker = HostTracker::new(100, Duration::from_secs(1), false);
        // 1 is lost and queued; 129 pushes it out, and 66 is in the next pass, near 1 again.
        for pkt_no in [0, 2, 129, 0, 66] {
            tracker.observe(sender, pkt_no, pkt_no, t0);
        }
        assert!(due_pkt_nos(&mut tracker, t0 + Duration::from_secs(1)).is_empty());
    }

    #[test]
    fn host_tracker_requests_an_early_loss_as_more_datagrams_arrive() {
        let sender: SocketAddr = "127.0.0.1:40001".parse().expect("addr");
        let t0 = Instant::now();
        let mut tracker = HostTracker::new(100, Duration::ZERO, false);
        tracker.observe(sender, 0, 0, t0);
        // Packets 1-3 are lost, after only two datagrams.
        tracker.observe(sender, 4, 4, t0);
        assert_eq!(due_pkt_nos(&mut tracker, t0), [1, 2]);
        // The rest waits for a datagram, not for a timer that would fire again and again.
        assert_eq!(tracker.next_resend_deadline(), None);
        tracker.observe(sender, 5, 5, t0);
        assert_eq!(due_pkt_nos(&mut tracker, t0), [3]);
    }

    #[test]
    fn host_tracker_limits_requests_per_sender_with_any_delay() {
        let a: SocketAddr = "127.0.0.1:40001".parse().expect("a");
        let b: SocketAddr = "127.0.0.1:40002".parse().expect("b");
        for delay in [Duration::ZERO, Duration::from_secs(1)] {
            let mut now = Instant::now();
            let mut tracker = HostTracker::new(100, delay, false);
            let mut to_a = 0;
            for i in 0..100u8 {
                let pkt_no = i.wrapping_mul(63);
                tracker.observe(a, pkt_no, pkt_no, now);
                // A steady sender does not pay for the other one.
                tracker.observe(b, i, i, now);
                now += Duration::from_secs(2);
                to_a += tracker.pop_due_resends(now).len();
            }
            assert!((1..=100).contains(&to_a), "{to_a} requests, {delay:?}");
        }
    }

    #[test]
    fn host_tracker_respects_no_resend_and_lru_cap() {
        let h1: SocketAddr = "127.0.0.1:40001".parse().expect("h1");
        let h2: SocketAddr = "127.0.0.1:40002".parse().expect("h2");
        let h3: SocketAddr = "127.0.0.1:40003".parse().expect("h3");
        let t0 = Instant::now();

        let mut no_resend_tracker = HostTracker::new(2, Duration::ZERO, true);
        no_resend_tracker.observe(h1, 1, 1, t0);
        no_resend_tracker.observe(h1, 5, 5, t0);
        assert!(no_resend_tracker.pop_due_resends(t0).is_empty());

        let mut lru_tracker = HostTracker::new(2, Duration::from_secs(1), false);
        lru_tracker.observe(h1, 10, 10, t0);
        lru_tracker.observe(h2, 10, 10, t0);
        // Touch h1 so h2 becomes least-recently-used.
        lru_tracker.observe(h1, 11, 11, t0);
        lru_tracker.observe(h3, 10, 10, t0);
        assert_eq!(lru_tracker.len(), 2);
        assert!(lru_tracker.contains_host(&h1));
        assert!(!lru_tracker.contains_host(&h2));
        assert!(lru_tracker.contains_host(&h3));
    }

    #[test]
    fn timestamp_window_filters_past_and_future_unless_all_accept() {
        let now = 1_700_000_000_000_000_000i64;
        assert!(check_timestamp_window(
            now - 5_000_000_000,
            now,
            Some(10),
            Some(10),
            false
        ));
        assert!(!check_timestamp_window(
            now - 11_000_000_000,
            now,
            Some(10),
            Some(10),
            false
        ));
        assert!(!check_timestamp_window(
            now + 11_000_000_000,
            now,
            Some(10),
            Some(10),
            false
        ));
        assert!(check_timestamp_window(
            now - 1_000_000_000_000,
            now,
            Some(10),
            Some(10),
            true
        ));
    }
}
