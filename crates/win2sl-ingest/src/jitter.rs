use std::cmp::Ordering;
use std::collections::{BTreeMap, HashMap};
use std::time::{Duration, Instant};

use crate::metrics::IngestMetrics;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct SecondKey {
    pub second_ns: i64,
    pub is_leap_second: bool,
}

impl Ord for SecondKey {
    fn cmp(&self, other: &Self) -> Ordering {
        // POSIX 23:59:60 shares the same integer epoch as 00:00:00, so leap seconds sort first.
        self.second_ns
            .cmp(&other.second_ns)
            .then_with(|| (!self.is_leap_second).cmp(&(!other.is_leap_second)))
    }
}

impl PartialOrd for SecondKey {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BufferedChannelSecond {
    pub second_ns: i64,
    pub is_leap_second: bool,
    pub sample_rate: u32,
    pub samples: Vec<i32>,
    pub minute_packed: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReadySecond {
    pub channel_id: u16,
    pub second_ns: i64,
    pub is_leap_second: bool,
    pub sample_rate: u32,
    pub samples: Vec<i32>,
    pub minute_packed: bool,
}

impl ReadySecond {
    pub fn effective_sample_rate_hz(&self) -> f64 {
        if self.minute_packed {
            1.0
        } else {
            f64::from(self.sample_rate)
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InsertOutcome {
    Accepted,
    Duplicate,
    Late,
}

#[derive(Debug, Default)]
struct ChannelJitterState {
    pending: BTreeMap<SecondKey, (BufferedChannelSecond, Instant)>,
    watermark: Option<SecondKey>,
    last_activity: Option<Instant>,
}

#[derive(Debug)]
pub struct JitterBuffer {
    channels: HashMap<u16, ChannelJitterState>,
    dedup: HashMap<(u16, SecondKey), Instant>,
    dedup_duration: Duration,
    dedup_prune_threshold: usize,
    last_dedup_prune: Option<Instant>,
    pending_total: usize,
    earliest_received_at: Option<Instant>,
}

impl JitterBuffer {
    pub fn new(dedup_secs: u64) -> Self {
        Self {
            channels: HashMap::new(),
            dedup: HashMap::new(),
            dedup_duration: Duration::from_secs(dedup_secs),
            dedup_prune_threshold: 16_384,
            last_dedup_prune: None,
            pending_total: 0,
            earliest_received_at: None,
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn insert(
        &mut self,
        channel_id: u16,
        second_ns: i64,
        sample_rate: u32,
        samples: Vec<i32>,
        minute_packed: bool,
        now: Instant,
        metrics: &IngestMetrics,
    ) -> InsertOutcome {
        self.insert_with_leap(
            channel_id,
            second_ns,
            false,
            sample_rate,
            samples,
            minute_packed,
            now,
            metrics,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn insert_with_leap(
        &mut self,
        channel_id: u16,
        second_ns: i64,
        is_leap_second: bool,
        sample_rate: u32,
        samples: Vec<i32>,
        minute_packed: bool,
        now: Instant,
        metrics: &IngestMetrics,
    ) -> InsertOutcome {
        let key = SecondKey {
            second_ns,
            is_leap_second,
        };
        if !self.dedup_duration.is_zero()
            && self
                .dedup
                .get(&(channel_id, key))
                .is_some_and(|seen| now.saturating_duration_since(*seen) < self.dedup_duration)
        {
            metrics.inc_duplicate_seconds();
            return InsertOutcome::Duplicate;
        }

        let slot = self.channels.entry(channel_id).or_default();
        if slot.pending.contains_key(&key) {
            metrics.inc_duplicate_seconds();
            return InsertOutcome::Duplicate;
        }
        if slot.watermark.is_some_and(|w| key <= w) {
            metrics.inc_late_drops();
            return InsertOutcome::Late;
        }

        slot.pending.insert(
            key,
            (
                BufferedChannelSecond {
                    second_ns,
                    is_leap_second,
                    sample_rate,
                    samples,
                    minute_packed,
                },
                now,
            ),
        );
        slot.last_activity = Some(now);
        self.pending_total = self.pending_total.saturating_add(1);
        self.earliest_received_at = Some(self.earliest_received_at.map_or(now, |t| t.min(now)));
        if !self.dedup_duration.is_zero() {
            if self.dedup.len() >= self.dedup_prune_threshold {
                self.prune_dedup(now);
            }
            self.dedup.insert((channel_id, key), now);
        }
        InsertOutcome::Accepted
    }

    pub fn drain_ready_channels(
        &mut self,
        channel_ids: &[u16],
        now: Instant,
        jitter_duration: Duration,
    ) -> Vec<ReadySecond> {
        self.maybe_prune_dedup(now);
        if channel_ids.is_empty() || self.pending_total == 0 {
            return Vec::new();
        }
        let jitter_ns = i64::try_from(jitter_duration.as_nanos()).unwrap_or(i64::MAX);
        let mut ready = Vec::new();
        let mut drained_total = 0usize;

        for &channel_id in channel_ids {
            if let Some(slot) = self.channels.get_mut(&channel_id) {
                drained_total += drain_channel_slot(
                    channel_id,
                    slot,
                    now,
                    jitter_duration,
                    jitter_ns,
                    &mut ready,
                );
            }
        }
        self.pending_total = self.pending_total.saturating_sub(drained_total);
        if self.pending_total == 0 {
            self.earliest_received_at = None;
        }
        sort_ready_seconds(&mut ready);
        ready
    }

    pub fn drain_ready(&mut self, now: Instant, jitter_duration: Duration) -> Vec<ReadySecond> {
        self.maybe_prune_dedup(now);
        let jitter_ns = i64::try_from(jitter_duration.as_nanos()).unwrap_or(i64::MAX);
        let mut ready = Vec::new();
        let mut remaining = 0usize;
        let mut earliest: Option<Instant> = None;

        for (&channel_id, slot) in &mut self.channels {
            drain_channel_slot(
                channel_id,
                slot,
                now,
                jitter_duration,
                jitter_ns,
                &mut ready,
            );
            remaining += slot.pending.len();
            if !slot.pending.is_empty()
                && let Some(slot_earliest) = slot.pending.values().map(|(_, t)| *t).min()
            {
                earliest = Some(earliest.map_or(slot_earliest, |e| e.min(slot_earliest)));
            }
        }
        self.pending_total = remaining;
        self.earliest_received_at = earliest;

        // Prune stale empty channels when channel count grows large to bound map size.
        if self.channels.len() > 4096 {
            let stale_after = self.dedup_duration.max(Duration::from_secs(60));
            self.channels.retain(|_, slot| {
                !slot.pending.is_empty()
                    || slot
                        .last_activity
                        .is_some_and(|t| now.saturating_duration_since(t) < stale_after)
            });
        }

        sort_ready_seconds(&mut ready);
        ready
    }

    pub fn flush_all(&mut self) -> Vec<ReadySecond> {
        let mut ready = Vec::new();
        for (&channel_id, slot) in &mut self.channels {
            let pending = std::mem::take(&mut slot.pending);
            for (ts, (sec, _)) in pending {
                slot.watermark = Some(slot.watermark.map_or(ts, |w| w.max(ts)));
                ready.push(ReadySecond {
                    channel_id,
                    second_ns: sec.second_ns,
                    is_leap_second: sec.is_leap_second,
                    sample_rate: sec.sample_rate,
                    samples: sec.samples,
                    minute_packed: sec.minute_packed,
                });
            }
        }
        self.pending_total = 0;
        self.earliest_received_at = None;
        sort_ready_seconds(&mut ready);
        ready
    }

    pub fn next_deadline(&self, jitter_duration: Duration) -> Option<Instant> {
        self.earliest_received_at
            .map(|earliest| earliest + jitter_duration)
    }

    pub fn pending_count(&self) -> usize {
        self.pending_total
    }

    fn maybe_prune_dedup(&mut self, now: Instant) {
        if self
            .last_dedup_prune
            .is_none_or(|last| now.saturating_duration_since(last) >= Duration::from_secs(1))
        {
            self.prune_dedup(now);
        }
    }

    fn prune_dedup(&mut self, now: Instant) {
        if self.dedup_duration.is_zero() {
            self.dedup.clear();
        } else {
            self.dedup
                .retain(|_, seen| now.saturating_duration_since(*seen) < self.dedup_duration);
        }
        self.last_dedup_prune = Some(now);
        self.dedup_prune_threshold = self.dedup.len().saturating_mul(2).max(16_384);
    }
}

fn drain_channel_slot(
    channel_id: u16,
    slot: &mut ChannelJitterState,
    now: Instant,
    jitter_duration: Duration,
    jitter_ns: i64,
    ready: &mut Vec<ReadySecond>,
) -> usize {
    if slot.pending.is_empty() {
        return 0;
    }
    let max_ts = slot.pending.keys().next_back().copied();
    let horizon_cutoff = max_ts.map(|m| SecondKey {
        second_ns: m.second_ns.saturating_sub(jitter_ns),
        is_leap_second: m.is_leap_second,
    });
    let aged_cutoff = slot
        .pending
        .iter()
        .filter(|(_, (_, received_at))| {
            now.saturating_duration_since(*received_at) >= jitter_duration
        })
        .map(|(&key, _)| key)
        .max();
    let cutoff = match (horizon_cutoff, aged_cutoff) {
        (Some(h), Some(a)) => Some(h.max(a)),
        (h, a) => h.or(a),
    };
    let Some(cutoff_ts) = cutoff else {
        return 0;
    };
    let drain_keys: Vec<SecondKey> = slot.pending.range(..=cutoff_ts).map(|(&k, _)| k).collect();
    let mut drained = 0usize;
    for ts in drain_keys {
        if let Some((sec, _)) = slot.pending.remove(&ts) {
            slot.watermark = Some(slot.watermark.map_or(ts, |w| w.max(ts)));
            ready.push(ReadySecond {
                channel_id,
                second_ns: sec.second_ns,
                is_leap_second: sec.is_leap_second,
                sample_rate: sec.sample_rate,
                samples: sec.samples,
                minute_packed: sec.minute_packed,
            });
            drained += 1;
        }
    }
    drained
}

fn sort_ready_seconds(ready: &mut [ReadySecond]) {
    if ready.len() > 1 {
        ready.sort_by_key(|r| {
            (
                SecondKey {
                    second_ns: r.second_ns,
                    is_leap_second: r.is_leap_second,
                },
                r.channel_id,
            )
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NS: i64 = 1_000_000_000;

    #[test]
    fn reorders_out_of_order_suppresses_duplicates_and_drops_late() {
        let t0 = Instant::now();
        let metrics = IngestMetrics::new();
        let mut jitter = JitterBuffer::new(10);

        assert_eq!(
            jitter.insert(0x0100, 102 * NS, 10, vec![1; 10], false, t0, &metrics),
            InsertOutcome::Accepted
        );
        assert_eq!(
            jitter.insert(
                0x0100,
                100 * NS,
                10,
                vec![2; 10],
                false,
                t0 + Duration::from_millis(100),
                &metrics
            ),
            InsertOutcome::Accepted
        );
        assert_eq!(
            jitter.insert(
                0x0100,
                101 * NS,
                10,
                vec![3; 10],
                false,
                t0 + Duration::from_millis(200),
                &metrics
            ),
            InsertOutcome::Accepted
        );
        // Duplicate while still buffered.
        assert_eq!(
            jitter.insert(
                0x0100,
                101 * NS,
                10,
                vec![3; 10],
                false,
                t0 + Duration::from_millis(300),
                &metrics
            ),
            InsertOutcome::Duplicate
        );

        assert!(
            jitter
                .drain_ready(t0 + Duration::from_secs(4), Duration::from_secs(5))
                .is_empty()
        );

        let ready = jitter.drain_ready(t0 + Duration::from_secs(5), Duration::from_secs(5));
        let ts_seq: Vec<i64> = ready.iter().map(|r| r.second_ns / NS).collect();
        assert_eq!(ts_seq, vec![100, 101, 102]);

        // Duplicate within dedup window after drain.
        assert_eq!(
            jitter.insert(
                0x0100,
                102 * NS,
                10,
                vec![1; 10],
                false,
                t0 + Duration::from_secs(6),
                &metrics
            ),
            InsertOutcome::Duplicate
        );
        // Never-seen second behind watermark is dropped as late.
        assert_eq!(
            jitter.insert(
                0x0100,
                99 * NS,
                10,
                vec![9; 10],
                false,
                t0 + Duration::from_secs(6),
                &metrics
            ),
            InsertOutcome::Late
        );
        // Expired dedup entry behind watermark is also dropped as late.
        assert_eq!(
            jitter.insert(
                0x0100,
                102 * NS,
                10,
                vec![1; 10],
                false,
                t0 + Duration::from_secs(12),
                &metrics
            ),
            InsertOutcome::Late
        );

        let snap = metrics.snapshot();
        assert_eq!(snap.duplicate_seconds, 2);
        assert_eq!(snap.late_drops, 2);
    }

    #[test]
    fn drains_when_stream_advances_past_jitter_horizon_and_handles_minute_packed() {
        let t0 = Instant::now();
        let metrics = IngestMetrics::new();
        let mut jitter = JitterBuffer::new(10);

        for sec in 100..=105 {
            jitter.insert(
                0x0200,
                sec * NS,
                20,
                vec![sec as i32; 20],
                false,
                t0,
                &metrics,
            );
        }
        let drained = jitter.drain_ready(t0, Duration::from_secs(5));
        assert_eq!(drained.len(), 1);
        assert_eq!(drained[0].second_ns, 100 * NS);
        assert_eq!(jitter.pending_count(), 5);

        jitter.insert(0x0300, 120 * NS, 60, vec![7; 60], true, t0, &metrics);
        let flushed = jitter.flush_all();
        assert_eq!(flushed.len(), 6);
        let minute_blk = flushed.last().expect("minute block");
        assert!(minute_blk.minute_packed);
        assert_eq!(minute_blk.effective_sample_rate_hz(), 1.0);
    }

    #[test]
    fn leap_second_and_midnight_do_not_collide() {
        let t0 = Instant::now();
        let metrics = IngestMetrics::new();
        let mut jitter = JitterBuffer::new(10);
        // 2016-12-31T23:59:60Z and 2017-01-01T00:00:00Z share POSIX second 1_483_228_800.
        let midnight_ns = 1_483_228_800 * NS;

        assert_eq!(
            jitter.insert_with_leap(
                0x0100,
                midnight_ns - NS,
                false,
                10,
                vec![1; 10],
                false,
                t0,
                &metrics,
            ),
            InsertOutcome::Accepted
        );
        assert_eq!(
            jitter.insert_with_leap(
                0x0100,
                midnight_ns,
                true,
                10,
                vec![2; 10],
                false,
                t0,
                &metrics,
            ),
            InsertOutcome::Accepted
        );
        assert_eq!(
            jitter.insert_with_leap(
                0x0100,
                midnight_ns,
                false,
                10,
                vec![3; 10],
                false,
                t0,
                &metrics,
            ),
            InsertOutcome::Accepted
        );

        let drained = jitter.drain_ready(t0 + Duration::from_secs(5), Duration::from_secs(5));
        assert_eq!(drained.len(), 3);
        assert_eq!(
            drained
                .iter()
                .map(|r| (r.second_ns, r.is_leap_second, r.samples[0]))
                .collect::<Vec<_>>(),
            vec![
                (midnight_ns - NS, false, 1),
                (midnight_ns, true, 2),
                (midnight_ns, false, 3),
            ]
        );
        assert_eq!(metrics.snapshot().duplicate_seconds, 0);
        assert_eq!(metrics.snapshot().late_drops, 0);
    }

    #[test]
    fn drain_ready_channels_tracks_o1_deadlines_and_prunes_stale_channels() {
        let t0 = Instant::now();
        let metrics = IngestMetrics::new();
        let mut jitter = JitterBuffer::new(10);

        for idx in 0..4100u16 {
            assert_eq!(
                jitter.insert(
                    idx,
                    100 * NS,
                    10,
                    vec![i32::from(idx); 10],
                    false,
                    t0,
                    &metrics,
                ),
                InsertOutcome::Accepted
            );
        }
        assert_eq!(jitter.pending_count(), 4100);
        assert_eq!(
            jitter.next_deadline(Duration::from_secs(2)),
            Some(t0 + Duration::from_secs(2))
        );

        // Zero-jitter targeted drain emits only touched channels and resets O(1) counters cleanly.
        let quick = jitter.drain_ready_channels(&[10, 20], t0, Duration::ZERO);
        assert_eq!(quick.len(), 2);
        assert_eq!(jitter.pending_count(), 4098);

        // Full sweep well past retention prunes stale empty channel slots (>4096 cap).
        let later = t0 + Duration::from_secs(120);
        let drained = jitter.drain_ready(later, Duration::from_secs(2));
        assert_eq!(drained.len(), 4098);
        assert_eq!(jitter.pending_count(), 0);
        assert_eq!(jitter.next_deadline(Duration::from_secs(2)), None);
        assert_eq!(jitter.channels.len(), 0);
    }
}
