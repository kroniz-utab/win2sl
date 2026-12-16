use std::collections::HashMap;
use std::time::{Duration, Instant};

use crust_mseed::{Encoding, MseedError, NsTime, PackOptions, SampleSlice, SourceId};
use win2sl_codec::ResolvedChannel;

use crate::error::IngestError;

const GAP_TOLERANCE_NS: i64 = 1_000_000;
const RATE_TOLERANCE_HZ: f64 = 1e-6;

#[derive(Debug, Clone, PartialEq)]
pub struct PackedRecord {
    pub source_id: SourceId,
    pub station_id: String,
    pub start_time: NsTime,
    pub sample_rate_hz: f64,
    pub sample_count: u32,
    pub mseed_version: u8,
    pub bytes: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct RawSecond {
    pub channel_id: u16,
    pub source_id: SourceId,
    pub station: String,
    pub channel: String,
    pub start_time: NsTime,
    pub sample_rate_hz: f64,
    pub samples: Vec<i32>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct RawGap {
    pub channel_id: u16,
    pub source_id: SourceId,
    pub station: String,
    pub channel: String,
    pub gap_ns: i64,
    pub gap_samples: i32,
}

#[derive(Debug, Clone, PartialEq)]
pub struct RawFlush {
    pub channel_id: u16,
    pub source_id: SourceId,
    pub station: String,
    pub channel: String,
}

#[derive(Debug, Clone, PartialEq)]
pub enum IngestFrame {
    Packed(PackedRecord),
    Raw(RawSecond),
    RawGap(RawGap),
    RawFlush(RawFlush),
}

#[derive(Debug)]
struct StreamBuffer {
    source_id: SourceId,
    station_id: String,
    start_time: NsTime,
    sample_rate_hz: f64,
    samples: Vec<i32>,
    expected_next_ns: NsTime,
    first_buffered_at: Instant,
}

#[derive(Debug)]
pub struct ContiguousPacker {
    mseed_version: u8,
    record_len: usize,
    buffers: HashMap<SourceId, StreamBuffer>,
    channel_sources: HashMap<u16, SourceId>,
    seq_counters: HashMap<SourceId, u32>,
    earliest_buffered_at: Option<Instant>,
}

impl ContiguousPacker {
    pub fn new(mseed_version: u8, record_len: usize) -> Self {
        Self {
            mseed_version,
            record_len,
            buffers: HashMap::new(),
            channel_sources: HashMap::new(),
            seq_counters: HashMap::new(),
            earliest_buffered_at: None,
        }
    }

    fn record_buffered_at(&mut self, ts: Instant) {
        self.earliest_buffered_at = Some(self.earliest_buffered_at.map_or(ts, |e| e.min(ts)));
    }

    fn recompute_earliest_buffered_at(&mut self) {
        self.earliest_buffered_at = self.buffers.values().map(|b| b.first_buffered_at).min();
    }

    pub fn push(
        &mut self,
        channel_id: u16,
        resolved: &ResolvedChannel,
        start_time: NsTime,
        sample_rate_hz: f64,
        samples: &[i32],
        now: Instant,
    ) -> Result<Vec<PackedRecord>, IngestError> {
        self.push_with_leap(
            channel_id,
            resolved,
            start_time,
            false,
            sample_rate_hz,
            samples,
            now,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn push_with_leap(
        &mut self,
        channel_id: u16,
        resolved: &ResolvedChannel,
        start_time: NsTime,
        is_leap_second: bool,
        sample_rate_hz: f64,
        samples: &[i32],
        now: Instant,
    ) -> Result<Vec<PackedRecord>, IngestError> {
        if samples.is_empty() {
            return Ok(Vec::new());
        }
        let source_id = resolved.to_source_id()?;
        let station_id = resolved.legacy_station_id();
        let mut out = Vec::new();

        if let Some(prev_sid) = self.channel_sources.insert(channel_id, source_id.clone())
            && prev_sid != source_id
            && let Some(prev_buf) = self.buffers.remove(&prev_sid)
        {
            self.flush_buffer(prev_buf, &mut out)?;
        }

        if is_leap_second {
            if let Some(prev_buf) = self.buffers.remove(&source_id) {
                self.flush_buffer(prev_buf, &mut out)?;
            }
            let leap_buf = StreamBuffer {
                source_id,
                station_id,
                start_time,
                sample_rate_hz,
                samples: samples.to_vec(),
                expected_next_ns: start_time,
                first_buffered_at: now,
            };
            self.flush_buffer(leap_buf, &mut out)?;
            if self.buffers.is_empty() {
                self.earliest_buffered_at = None;
            }
            return Ok(out);
        }

        let needs_flush = self.buffers.get(&source_id).is_some_and(|buf| {
            let rate_changed = (buf.sample_rate_hz - sample_rate_hz).abs() > RATE_TOLERANCE_HZ;
            let gap_ns = start_time
                .as_nanos()
                .saturating_sub(buf.expected_next_ns.as_nanos())
                .abs();
            rate_changed || gap_ns > GAP_TOLERANCE_NS
        });

        if needs_flush && let Some(prev_buf) = self.buffers.remove(&source_id) {
            self.flush_buffer(prev_buf, &mut out)?;
        }

        if let Some(buf) = self.buffers.get_mut(&source_id) {
            buf.samples.extend_from_slice(samples);
            buf.expected_next_ns = buf
                .start_time
                .sample_time(buf.samples.len() as i64, buf.sample_rate_hz);
        } else {
            self.buffers.insert(
                source_id.clone(),
                StreamBuffer {
                    source_id: source_id.clone(),
                    station_id,
                    start_time,
                    sample_rate_hz,
                    samples: samples.to_vec(),
                    expected_next_ns: start_time.sample_time(samples.len() as i64, sample_rate_hz),
                    first_buffered_at: now,
                },
            );
        }

        if let Some(mut buf) = self.buffers.remove(&source_id) {
            self.drain_full_records(&mut buf, now, &mut out)?;
            if !buf.samples.is_empty() {
                let first_buffered_at = buf.first_buffered_at;
                self.buffers.insert(source_id, buf);
                self.record_buffered_at(first_buffered_at);
            } else if self.buffers.is_empty() {
                self.earliest_buffered_at = None;
            }
        }

        Ok(out)
    }

    pub fn flush_expired(
        &mut self,
        now: Instant,
        max_latency: Duration,
    ) -> Result<Vec<PackedRecord>, IngestError> {
        let mut expired: Vec<SourceId> = self
            .buffers
            .iter()
            .filter(|(_, buf)| now.saturating_duration_since(buf.first_buffered_at) >= max_latency)
            .map(|(sid, _)| sid.clone())
            .collect();
        expired.sort();
        let mut out = Vec::new();
        for sid in expired {
            if let Some(buf) = self.buffers.remove(&sid) {
                self.flush_buffer(buf, &mut out)?;
            }
        }
        self.recompute_earliest_buffered_at();
        Ok(out)
    }

    pub fn flush_expired_resilient(
        &mut self,
        now: Instant,
        max_latency: Duration,
    ) -> (Vec<PackedRecord>, u64) {
        let mut expired: Vec<SourceId> = self
            .buffers
            .iter()
            .filter(|(_, buf)| now.saturating_duration_since(buf.first_buffered_at) >= max_latency)
            .map(|(sid, _)| sid.clone())
            .collect();
        expired.sort();
        let res = self.flush_sids_resilient(expired);
        self.recompute_earliest_buffered_at();
        res
    }

    pub fn flush_all(&mut self) -> Result<Vec<PackedRecord>, IngestError> {
        let mut sids: Vec<SourceId> = self.buffers.keys().cloned().collect();
        sids.sort();
        let mut out = Vec::new();
        for sid in sids {
            if let Some(buf) = self.buffers.remove(&sid) {
                self.flush_buffer(buf, &mut out)?;
            }
        }
        self.earliest_buffered_at = None;
        Ok(out)
    }

    pub fn flush_all_resilient(&mut self) -> (Vec<PackedRecord>, u64) {
        let mut sids: Vec<SourceId> = self.buffers.keys().cloned().collect();
        sids.sort();
        let res = self.flush_sids_resilient(sids);
        self.earliest_buffered_at = None;
        res
    }

    fn flush_sids_resilient(&mut self, sids: Vec<SourceId>) -> (Vec<PackedRecord>, u64) {
        let mut out = Vec::new();
        let mut errors = 0u64;
        for sid in sids {
            if let Some(buf) = self.buffers.remove(&sid)
                && let Err(err) = self.flush_buffer(buf, &mut out)
            {
                errors += 1;
                tracing::warn!(source_id = %sid, error = %err, "dropping unflushable stream buffer");
            }
        }
        (out, errors)
    }

    pub fn next_flush_deadline(&self, max_latency: Duration) -> Option<Instant> {
        self.earliest_buffered_at
            .map(|earliest| earliest + max_latency)
    }

    fn drain_full_records(
        &mut self,
        buf: &mut StreamBuffer,
        now: Instant,
        out: &mut Vec<PackedRecord>,
    ) -> Result<(), IngestError> {
        // Below one full Steim record's worst-case capacity, samples always fit in a single record.
        let min_probe = ((self.record_len.saturating_sub(64)) / 64)
            .saturating_mul(15)
            .saturating_sub(2);
        if buf.samples.len() <= min_probe {
            return Ok(());
        }

        let mut offset = 0usize;
        let mut emitted = false;
        while offset < buf.samples.len() {
            let remaining = &buf.samples[offset..];
            let rec_start = buf
                .start_time
                .sample_time(offset as i64, buf.sample_rate_hz);
            let seq = self.peek_seq(&buf.source_id);
            let (rec_bytes, consumed, more_left) = pack_one_record(
                self.mseed_version,
                self.record_len,
                &buf.source_id,
                rec_start,
                buf.sample_rate_hz,
                seq,
                remaining,
            )?;
            if !more_left {
                break;
            }
            self.commit_seq(&buf.source_id);
            out.push(PackedRecord {
                source_id: buf.source_id.clone(),
                station_id: buf.station_id.clone(),
                start_time: rec_start,
                sample_rate_hz: buf.sample_rate_hz,
                sample_count: consumed as u32,
                mseed_version: self.mseed_version,
                bytes: rec_bytes,
            });
            offset += consumed;
            emitted = true;
        }

        if emitted {
            buf.samples.drain(..offset);
            buf.start_time = buf
                .start_time
                .sample_time(offset as i64, buf.sample_rate_hz);
            buf.expected_next_ns = buf
                .start_time
                .sample_time(buf.samples.len() as i64, buf.sample_rate_hz);
            buf.first_buffered_at = now;
        }
        Ok(())
    }

    fn flush_buffer(
        &mut self,
        buf: StreamBuffer,
        out: &mut Vec<PackedRecord>,
    ) -> Result<(), IngestError> {
        let mut offset = 0usize;
        while offset < buf.samples.len() {
            let remaining = &buf.samples[offset..];
            let rec_start = buf
                .start_time
                .sample_time(offset as i64, buf.sample_rate_hz);
            let seq = self.peek_seq(&buf.source_id);
            let (rec_bytes, consumed, _) = pack_one_record(
                self.mseed_version,
                self.record_len,
                &buf.source_id,
                rec_start,
                buf.sample_rate_hz,
                seq,
                remaining,
            )?;
            self.commit_seq(&buf.source_id);
            out.push(PackedRecord {
                source_id: buf.source_id.clone(),
                station_id: buf.station_id.clone(),
                start_time: rec_start,
                sample_rate_hz: buf.sample_rate_hz,
                sample_count: consumed as u32,
                mseed_version: self.mseed_version,
                bytes: rec_bytes,
            });
            offset += consumed;
        }
        Ok(())
    }

    fn peek_seq(&self, sid: &SourceId) -> u32 {
        self.seq_counters.get(sid).copied().unwrap_or(1)
    }

    fn commit_seq(&mut self, sid: &SourceId) {
        let entry = self.seq_counters.entry(sid.clone()).or_insert(1);
        *entry = (*entry + 1) % 1_000_000;
    }
}

fn pack_one_record(
    mseed_version: u8,
    record_len: usize,
    source_id: &SourceId,
    start_time: NsTime,
    sample_rate_hz: f64,
    seq: u32,
    samples: &[i32],
) -> Result<(Vec<u8>, usize, bool), IngestError> {
    let seq_bytes = format_seq(seq);
    for encoding in [Encoding::Steim2, Encoding::Steim1, Encoding::Int32] {
        let max_slice = max_samples_upper_bound(encoding, record_len).min(samples.len());
        let mut opts = PackOptions::new(source_id.clone(), start_time, sample_rate_hz);
        opts.encoding = encoding;
        opts.record_len = record_len;
        opts.flush = true;
        opts.sequence_number = seq_bytes;

        match crust_mseed::pack_records(
            mseed_version,
            &opts,
            SampleSlice::I32(&samples[..max_slice]),
        ) {
            Ok((recs, _)) => {
                let rec_count = recs.len();
                let Some(rec) = recs.into_iter().next() else {
                    return Err(IngestError::Mseed(MseedError::InvalidHeader(
                        "pack_records returned zero records for non-empty input".to_string(),
                    )));
                };
                let hdr = crust_mseed::parse_header(&rec)?;
                let consumed = hdr.sample_count as usize;
                let more_left = rec_count > 1 || max_slice < samples.len();
                return Ok((rec, consumed, more_left));
            }
            Err(MseedError::InvalidSteimCompression(_) | MseedError::BufferTooSmall { .. })
                if encoding != Encoding::Int32 =>
            {
                continue;
            }
            Err(err) => return Err(IngestError::Mseed(err)),
        }
    }
    Err(IngestError::Mseed(MseedError::InvalidHeader(
        "all miniSEED encodings failed".to_string(),
    )))
}

fn max_samples_upper_bound(encoding: Encoding, record_len: usize) -> usize {
    let frames = (record_len / 64).max(1);
    match encoding {
        Encoding::Steim2 => frames.saturating_mul(91),
        Encoding::Steim1 => frames.saturating_mul(52),
        _ => (record_len / 4).max(1),
    }
}

fn format_seq(seq: u32) -> [u8; 6] {
    let s = format!("{:06}", seq % 1_000_000);
    let mut out = [b'0'; 6];
    out.copy_from_slice(s.as_bytes());
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crust_mseed::{DecodedSamples, Encoding, parse_record};
    use win2sl_codec::SensorCalibration;

    fn test_resolved(ch: u16, net: &str, sta: &str, cha: &str) -> ResolvedChannel {
        ResolvedChannel {
            channel_id: ch,
            network: net.to_string(),
            station: sta.to_string(),
            location: String::new(),
            channel: cha.to_string(),
            azimuth_deg: 0.0,
            dip_deg: -90.0,
            calibration: Some(SensorCalibration {
                sensitivity: 200.0,
                unit: win2sl_codec::SensorUnit::VelocityMs,
                period_s: 1.0,
                damping: 0.7,
                preamp_gain_db: 0.0,
                adc_v_per_lsb: 1e-6,
                p_corr_s: 0.0,
                s_corr_s: 0.0,
            }),
            coordinates: None,
            warnings: Vec::new(),
        }
    }

    fn decode_all_i32(records: &[PackedRecord]) -> Vec<i32> {
        let mut all = Vec::new();
        for rec in records {
            let parsed = parse_record(&rec.bytes).expect("parse packed record");
            match parsed.decode_samples().expect("decode packed samples") {
                DecodedSamples::I32(v) => all.extend(v),
                other => panic!("unexpected sample type: {other:?}"),
            }
        }
        all
    }

    #[test]
    fn steim2_to_steim1_and_int32_fallback_preserve_exact_samples() {
        let t0 = Instant::now();
        let start = NsTime::from_unix_secs(1_700_000_000, 0).expect("time");
        let resolved = test_resolved(0x0100, "JP", "STA1", "HHZ");

        // Large-step C=5 pattern overflows 30-bit Steim2 diffs and falls back to Steim1.
        let mut p2 = ContiguousPacker::new(2, 512);
        let pattern = [i32::MIN, 0, i32::MAX, 0];
        let mut large_samples = Vec::with_capacity(200);
        for i in 0..200 {
            large_samples.push(pattern[i % pattern.len()]);
        }
        let mut records = p2
            .push(0x0100, &resolved, start, 100.0, &large_samples, t0)
            .expect("push");
        records.extend(p2.flush_all().expect("flush"));
        assert!(!records.is_empty());
        for rec in &records {
            assert_eq!(rec.bytes.len(), 512);
            let parsed = parse_record(&rec.bytes).expect("parse");
            assert_eq!(parsed.header.encoding, Encoding::Steim1);
        }
        assert_eq!(decode_all_i32(&records), large_samples);

        // Record size leaving <64 data bytes in v3 forces Steim2 -> Steim1 -> Int32 fallback.
        let mut packer_v3 = ContiguousPacker::new(3, 80);
        let small = vec![10, 20, 30, 40];
        let mut v3_recs = packer_v3
            .push(0x0100, &resolved, start, 10.0, &small, t0)
            .expect("push v3");
        v3_recs.extend(packer_v3.flush_all().expect("flush v3"));
        assert_eq!(v3_recs.len(), 1);
        let parsed_v3 = parse_record(&v3_recs[0].bytes).expect("parse v3");
        assert_eq!(parsed_v3.header.encoding, Encoding::Int32);
        assert_eq!(decode_all_i32(&v3_recs), small);
    }

    #[test]
    fn flushes_on_gap_rate_change_latency_and_source_id_hotswap() {
        let t0 = Instant::now();
        let base = NsTime::from_unix_secs(1_700_000_000, 0).expect("time");
        let res_a = test_resolved(0x0100, "XX", "STA1", "EHZ");
        let res_b = test_resolved(0x0100, "JP", "STA2", "HHZ");
        let mut packer = ContiguousPacker::new(2, 512);

        // Two contiguous 20 Hz seconds stay buffered until a gap forces immediate flush.
        assert!(
            packer
                .push(0x0100, &res_a, base, 20.0, &[1; 20], t0)
                .expect("s0")
                .is_empty()
        );
        assert!(
            packer
                .push(
                    0x0100,
                    &res_a,
                    base.sample_time(20, 20.0),
                    20.0,
                    &[2; 20],
                    t0
                )
                .expect("s1")
                .is_empty()
        );

        // Gap at +3s flushes the 40 buffered samples.
        let gap_flushed = packer
            .push(
                0x0100,
                &res_a,
                NsTime::from_unix_secs(1_700_000_003, 0).expect("t3"),
                20.0,
                &[3; 20],
                t0,
            )
            .expect("gap push");
        assert_eq!(gap_flushed.len(), 1);
        assert_eq!(gap_flushed[0].sample_count, 40);
        assert_eq!(gap_flushed[0].station_id, "XX.STA1");

        // Rate change (20 Hz -> 40 Hz) at contiguous +4s flushes the 20 samples.
        let rate_flushed = packer
            .push(
                0x0100,
                &res_a,
                NsTime::from_unix_secs(1_700_000_004, 0).expect("t4"),
                40.0,
                &[4; 40],
                t0,
            )
            .expect("rate push");
        assert_eq!(rate_flushed.len(), 1);
        assert_eq!(rate_flushed[0].sample_count, 20);
        assert_eq!(rate_flushed[0].sample_rate_hz, 20.0);

        // Max latency flush clears buffered 40 Hz block after 5s.
        assert!(
            packer
                .flush_expired(t0 + Duration::from_secs(4), Duration::from_secs(5))
                .expect("not expired")
                .is_empty()
        );
        let latency_flushed = packer
            .flush_expired(t0 + Duration::from_secs(5), Duration::from_secs(5))
            .expect("expired");
        assert_eq!(latency_flushed.len(), 1);
        assert_eq!(latency_flushed[0].sample_count, 40);
        assert_eq!(latency_flushed[0].sample_rate_hz, 40.0);

        // SourceId hot-swap flushes previous SourceId buffer cleanly.
        assert!(
            packer
                .push(
                    0x0100,
                    &res_a,
                    NsTime::from_unix_secs(1_700_000_005, 0).expect("t5"),
                    20.0,
                    &[5; 20],
                    t0,
                )
                .expect("pre-swap")
                .is_empty()
        );
        let swap_flushed = packer
            .push(
                0x0100,
                &res_b,
                NsTime::from_unix_secs(1_700_000_006, 0).expect("t6"),
                20.0,
                &[6; 20],
                t0,
            )
            .expect("post-swap");
        assert_eq!(swap_flushed.len(), 1);
        assert_eq!(swap_flushed[0].station_id, "XX.STA1");

        let shutdown_flushed = packer.flush_all().expect("shutdown");
        assert_eq!(shutdown_flushed.len(), 1);
        assert_eq!(shutdown_flushed[0].station_id, "JP.STA2");
    }
}
