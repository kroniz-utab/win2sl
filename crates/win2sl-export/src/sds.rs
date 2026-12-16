use std::collections::{HashMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

use crust_mseed::{MseedError, NsTime, SourceId, detect_record_len, parse_header};

use crate::error::ExportError;
use crate::pack::{pack_samples_with_fallback, validate_mseed_params};

const NS_PER_DAY: i64 = 86_400_000_000_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum OnExisting {
    #[default]
    Append,
    Overwrite,
    Fail,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SdsConfig {
    pub root: PathBuf,
    pub mseed_version: u8,
    pub record_len: usize,
    pub on_existing: OnExisting,
    pub max_open_fds: usize,
}

impl SdsConfig {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self {
            root: root.into(),
            ..Self::default()
        }
    }
}

impl Default for SdsConfig {
    fn default() -> Self {
        Self {
            root: PathBuf::from("."),
            mseed_version: 2,
            record_len: 512,
            on_existing: OnExisting::Append,
            max_open_fds: 256,
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SdsWriteStats {
    pub records_written: usize,
    pub records_skipped_duplicate: usize,
    pub files_opened: usize,
}

type DedupKey = (SourceId, i64, u32);

pub fn sds_path(root: &Path, source_id: &SourceId, year: i32, doy: u16) -> PathBuf {
    let net = source_id.network();
    let sta = source_id.station();
    let loc = source_id.location();
    let cha = source_id.channel_code();
    root.join(format!("{year:04}"))
        .join(net)
        .join(sta)
        .join(format!("{cha}.D"))
        .join(format!("{net}.{sta}.{loc}.{cha}.D.{year:04}.{doy:03}"))
}

pub struct SdsWriter {
    config: SdsConfig,
    open_fds: HashMap<PathBuf, (File, u64)>,
    access_tick: u64,
    // Track initialization and duplicate keys independently of FD cache eviction so
    // evicted Overwrite targets reopen in append mode and Append retains prior keys.
    initialized_paths: HashSet<PathBuf>,
    dedup_keys: HashMap<PathBuf, HashSet<DedupKey>>,
    seq_by_source: HashMap<SourceId, u32>,
    stats: SdsWriteStats,
}

impl SdsWriter {
    pub fn new(config: SdsConfig) -> Result<Self, ExportError> {
        validate_mseed_params(config.mseed_version, config.record_len)?;
        if config.max_open_fds == 0 {
            return Err(ExportError::InvalidConfig(
                "max_open_fds must be >= 1".to_string(),
            ));
        }
        Ok(Self {
            config,
            open_fds: HashMap::new(),
            access_tick: 0,
            initialized_paths: HashSet::new(),
            dedup_keys: HashMap::new(),
            seq_by_source: HashMap::new(),
            stats: SdsWriteStats::default(),
        })
    }

    pub fn stats(&self) -> SdsWriteStats {
        self.stats
    }

    pub fn open_fd_count(&self) -> usize {
        self.open_fds.len()
    }

    pub fn flush(&mut self) -> Result<(), ExportError> {
        for (file, _) in self.open_fds.values_mut() {
            file.flush()?;
        }
        Ok(())
    }

    pub fn write_samples(
        &mut self,
        source_id: &SourceId,
        start_time: NsTime,
        sample_rate_hz: f64,
        samples: &[i32],
    ) -> Result<(), ExportError> {
        self.write_samples_with_leap(source_id, start_time, false, sample_rate_hz, samples)
    }

    pub fn write_samples_with_leap(
        &mut self,
        source_id: &SourceId,
        start_time: NsTime,
        is_leap_second: bool,
        sample_rate_hz: f64,
        samples: &[i32],
    ) -> Result<(), ExportError> {
        if !sample_rate_hz.is_finite() || sample_rate_hz <= 0.0 {
            return Err(ExportError::InvalidConfig(format!(
                "invalid sample rate {sample_rate_hz}: expected finite > 0"
            )));
        }
        if samples.is_empty() {
            return Ok(());
        }

        if is_leap_second {
            // Route 23:59:60Z to the closing UTC day instead of colliding with 00:00:00Z of the next day.
            let (year, doy, _, _, _, _) =
                NsTime(start_time.as_nanos().saturating_sub(1_000_000_000)).to_yday_hms_ns()?;
            let next_seq = self.seq_by_source.get(source_id).copied().unwrap_or(1);
            let records = pack_samples_with_fallback(
                source_id,
                start_time,
                sample_rate_hz,
                samples,
                self.config.mseed_version,
                self.config.record_len,
                next_seq,
            )?;
            self.seq_by_source.insert(
                source_id.clone(),
                next_seq.wrapping_add(records.len() as u32),
            );
            let path = sds_path(&self.config.root, source_id, year, doy);
            for rec in records {
                let hdr = parse_header(&rec)?;
                let key: DedupKey = (hdr.source_id, hdr.start_time.as_nanos(), hdr.sample_count);
                self.write_record_to_path(&path, &rec, key)?;
            }
            return Ok(());
        }

        let mut remaining = samples;
        let mut chunk_start = start_time;

        while !remaining.is_empty() {
            let (year, yday, _, _, _, _) = chunk_start.to_yday_hms_ns()?;
            let day_start = NsTime::from_yday_hms_ns(year, i32::from(yday), 0, 0, 0, 0)?;
            let day_end_ns = day_start.as_nanos().saturating_add(NS_PER_DAY);

            let count = split_day_sample_count(chunk_start, sample_rate_hz, remaining, day_end_ns);
            let next_seq = self.seq_by_source.get(source_id).copied().unwrap_or(1);
            let records = pack_samples_with_fallback(
                source_id,
                chunk_start,
                sample_rate_hz,
                &remaining[..count],
                self.config.mseed_version,
                self.config.record_len,
                next_seq,
            )?;
            let new_seq = next_seq.wrapping_add(records.len() as u32);
            self.seq_by_source.insert(source_id.clone(), new_seq);

            for rec in records {
                self.write_record(&rec)?;
            }

            chunk_start = chunk_start.sample_time(count as i64, sample_rate_hz);
            remaining = &remaining[count..];
        }

        Ok(())
    }

    pub fn write_record(&mut self, record_bytes: &[u8]) -> Result<bool, ExportError> {
        let hdr = parse_header(record_bytes)?;
        let (year, doy, _, _, _, _) = hdr.start_time.to_yday_hms_ns()?;
        let path = sds_path(&self.config.root, &hdr.source_id, year, doy);
        let key: DedupKey = (hdr.source_id, hdr.start_time.as_nanos(), hdr.sample_count);
        self.write_record_to_path(&path, record_bytes, key)
    }

    fn write_record_to_path(
        &mut self,
        path: &Path,
        record_bytes: &[u8],
        key: DedupKey,
    ) -> Result<bool, ExportError> {
        let first_touch = !self.initialized_paths.contains(path);
        if first_touch {
            self.prepare_first_touch(path)?;
        }

        if self.config.on_existing == OnExisting::Append {
            let keys = self.dedup_keys.entry(path.to_path_buf()).or_default();
            if !keys.insert(key) {
                self.stats.records_skipped_duplicate += 1;
                return Ok(false);
            }
        }

        self.write_bytes_to_path(path, record_bytes, first_touch)?;
        self.stats.records_written += 1;
        Ok(true)
    }

    fn prepare_first_touch(&mut self, path: &Path) -> Result<(), ExportError> {
        match self.config.on_existing {
            OnExisting::Fail => {
                if path.exists() {
                    return Err(ExportError::FileExists(path.to_path_buf()));
                }
            }
            OnExisting::Overwrite => {}
            OnExisting::Append => {
                if path.exists() {
                    self.evict_one_if_full();
                    let keys = scan_existing_records(path)?;
                    self.dedup_keys.insert(path.to_path_buf(), keys);
                }
            }
        }
        self.initialized_paths.insert(path.to_path_buf());
        Ok(())
    }

    fn write_bytes_to_path(
        &mut self,
        path: &Path,
        bytes: &[u8],
        first_touch: bool,
    ) -> Result<(), ExportError> {
        if let Some((file, tick)) = self.open_fds.get_mut(path) {
            self.access_tick += 1;
            *tick = self.access_tick;
            file.write_all(bytes)?;
            return Ok(());
        }

        self.evict_one_if_full();
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }

        let mut opts = OpenOptions::new();
        opts.write(true);
        let fail_on_existing = first_touch && self.config.on_existing == OnExisting::Fail;
        if first_touch && self.config.on_existing == OnExisting::Overwrite {
            opts.create(true).truncate(true);
        } else if fail_on_existing {
            opts.create_new(true);
        } else {
            opts.create(true).append(true);
        }

        let mut file = opts.open(path).map_err(|err| {
            if fail_on_existing && err.kind() == std::io::ErrorKind::AlreadyExists {
                ExportError::FileExists(path.to_path_buf())
            } else {
                ExportError::Io(err)
            }
        })?;
        self.stats.files_opened += 1;
        file.write_all(bytes)?;
        self.access_tick += 1;
        self.open_fds
            .insert(path.to_path_buf(), (file, self.access_tick));
        Ok(())
    }

    fn evict_one_if_full(&mut self) {
        if self.open_fds.len() < self.config.max_open_fds {
            return;
        }
        let Some(lru_path) = self
            .open_fds
            .iter()
            .min_by_key(|(_, (_, tick))| *tick)
            .map(|(p, _)| p.clone())
        else {
            return;
        };
        self.open_fds.remove(&lru_path);
    }
}

fn split_day_sample_count(
    start_time: NsTime,
    sample_rate_hz: f64,
    samples: &[i32],
    day_end_ns: i64,
) -> usize {
    if samples.is_empty() {
        return 0;
    }
    let last_idx = samples.len() - 1;
    if start_time
        .sample_time(last_idx as i64, sample_rate_hz)
        .as_nanos()
        < day_end_ns
    {
        return samples.len();
    }

    let mut lo = 1usize;
    let mut hi = samples.len();
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        let t = start_time
            .sample_time(mid as i64, sample_rate_hz)
            .as_nanos();
        if t < day_end_ns {
            lo = mid + 1;
        } else {
            hi = mid;
        }
    }
    lo
}

fn scan_existing_records(path: &Path) -> Result<HashSet<DedupKey>, ExportError> {
    let mut file = File::open(path)?;
    let mut keys = HashSet::new();
    let mut buf = Vec::with_capacity(8192);
    let mut cursor = 0usize;
    let mut chunk = [0u8; 8192];
    let mut eof = false;
    let mut records_seen = 0usize;

    loop {
        if cursor > 0 && (cursor >= 4096 || buf.len() - cursor < 4096) {
            buf.copy_within(cursor.., 0);
            buf.truncate(buf.len() - cursor);
            cursor = 0;
        }
        while !eof && buf.len() - cursor < 4096 {
            let n = file.read(&mut chunk)?;
            if n == 0 {
                eof = true;
                break;
            }
            buf.extend_from_slice(&chunk[..n]);
        }

        let avail = &buf[cursor..];
        if avail.is_empty() {
            break;
        }
        if avail.len() < 40 {
            if records_seen == 0 {
                return Err(ExportError::Mseed(MseedError::Truncated {
                    expected: 40,
                    actual: avail.len(),
                }));
            }
            break;
        }

        let reclen = match detect_record_len(avail) {
            Ok((_, len)) => len,
            Err(err) => {
                if records_seen == 0 {
                    return Err(ExportError::Mseed(err));
                }
                break;
            }
        };

        while !eof && buf.len() - cursor < reclen {
            let n = file.read(&mut chunk)?;
            if n == 0 {
                eof = true;
                break;
            }
            buf.extend_from_slice(&chunk[..n]);
        }

        let avail = &buf[cursor..];
        if avail.len() < reclen {
            if records_seen == 0 {
                return Err(ExportError::Mseed(MseedError::Truncated {
                    expected: reclen,
                    actual: avail.len(),
                }));
            }
            break;
        }

        match parse_header(&avail[..reclen]) {
            Ok(hdr) => {
                keys.insert((hdr.source_id, hdr.start_time.as_nanos(), hdr.sample_count));
                records_seen += 1;
                cursor += reclen;
            }
            Err(err) => {
                if records_seen == 0 {
                    return Err(ExportError::Mseed(err));
                }
                break;
            }
        }
    }

    Ok(keys)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crust_mseed::{DecodedSamples, parse_record};
    use tempfile::tempdir;

    fn read_all_records(path: &Path) -> Vec<(NsTime, Vec<i32>)> {
        let data = fs::read(path).expect("read sds file");
        let mut out = Vec::new();
        let mut pos = 0usize;
        while pos < data.len() {
            let (_, reclen) = detect_record_len(&data[pos..]).expect("detect");
            let rec = parse_record(&data[pos..pos + reclen]).expect("parse");
            let samples = match rec.decode_samples().expect("decode") {
                DecodedSamples::I32(v) => v,
                other => panic!("unexpected decoded samples: {other:?}"),
            };
            out.push((rec.header.start_time, samples));
            pos += reclen;
        }
        out
    }

    #[test]
    fn splits_strictly_at_utc_midnight_across_two_doy_files() {
        let dir = tempdir().expect("tempdir");
        let sid = SourceId::from_nslc("JP", "AAKH", "", "HHZ").expect("sid");
        let start = NsTime::from_ymd_hms_ns(2025, 12, 31, 23, 59, 57, 0).expect("start");
        let samples: Vec<i32> = (0..600).collect();

        let mut writer = SdsWriter::new(SdsConfig::new(dir.path())).expect("writer");
        writer
            .write_samples(&sid, start, 100.0, &samples)
            .expect("write");
        writer.flush().expect("flush");

        let day1 = sds_path(dir.path(), &sid, 2025, 365);
        let day2 = sds_path(dir.path(), &sid, 2026, 1);
        assert!(day1.exists());
        assert!(day2.exists());

        let day1_recs = read_all_records(&day1);
        let day2_recs = read_all_records(&day2);

        let mut combined = Vec::new();
        for (t, s) in &day1_recs {
            let (y, doy, _, _, _, _) = t.to_yday_hms_ns().expect("yday");
            assert_eq!((y, doy), (2025, 365));
            let end_t = t.sample_time((s.len() - 1) as i64, 100.0);
            assert_eq!(end_t.to_yday_hms_ns().expect("end yday").0, 2025);
            assert_eq!(end_t.to_yday_hms_ns().expect("end yday").1, 365);
            combined.extend_from_slice(s);
        }
        for (t, s) in &day2_recs {
            let (y, doy, _, _, _, _) = t.to_yday_hms_ns().expect("yday");
            assert_eq!((y, doy), (2026, 1));
            let end_t = t.sample_time((s.len() - 1) as i64, 100.0);
            assert_eq!(end_t.to_yday_hms_ns().expect("end yday").0, 2026);
            assert_eq!(end_t.to_yday_hms_ns().expect("end yday").1, 1);
            combined.extend_from_slice(s);
        }
        assert_eq!(combined, samples);
    }

    #[test]
    fn append_dedup_vs_overwrite_and_fail_including_eviction() {
        let dir = tempdir().expect("tempdir");
        let sid_a = SourceId::from_nslc("JP", "STAA", "", "HHZ").expect("a");
        let sid_b = SourceId::from_nslc("JP", "STAB", "", "HHZ").expect("b");
        let sid_c = SourceId::from_nslc("JP", "STAC", "", "HHZ").expect("c");
        let t0 = NsTime::from_ymd_hms_ns(2025, 5, 1, 0, 0, 0, 0).expect("t0");
        let t1 = NsTime::from_ymd_hms_ns(2025, 5, 1, 0, 1, 0, 0).expect("t1");
        let samples_a1: Vec<i32> = (0..100).collect();
        let samples_a2: Vec<i32> = (100..200).collect();

        // Append writes first, then deduplicates exact replay across a fresh SdsWriter instance.
        let mut w1 = SdsWriter::new(SdsConfig::new(dir.path())).expect("w1");
        w1.write_samples(&sid_a, t0, 100.0, &samples_a1)
            .expect("w1 write");
        assert_eq!(w1.stats().records_written, 1);
        drop(w1);

        let mut w2 = SdsWriter::new(SdsConfig::new(dir.path())).expect("w2");
        w2.write_samples(&sid_a, t0, 100.0, &samples_a1)
            .expect("w2 dup");
        w2.write_samples(&sid_a, t1, 100.0, &samples_a2)
            .expect("w2 new");
        assert_eq!(w2.stats().records_skipped_duplicate, 1);
        assert_eq!(w2.stats().records_written, 1);
        drop(w2);

        let path_a = sds_path(dir.path(), &sid_a, 2025, 121);
        assert_eq!(read_all_records(&path_a).len(), 2);

        // Fail rejects existing target file.
        let fail_cfg = SdsConfig {
            root: dir.path().to_path_buf(),
            on_existing: OnExisting::Fail,
            ..SdsConfig::default()
        };
        let mut w_fail = SdsWriter::new(fail_cfg).expect("w_fail");
        let err = w_fail
            .write_samples(&sid_a, t0, 100.0, &samples_a1)
            .expect_err("must fail on existing");
        assert!(matches!(err, ExportError::FileExists(_)));

        // Overwrite truncates pre-existing file once, then appends after LRU eviction.
        let overwrite_cfg = SdsConfig {
            root: dir.path().to_path_buf(),
            on_existing: OnExisting::Overwrite,
            max_open_fds: 2,
            ..SdsConfig::default()
        };
        let mut w_ov = SdsWriter::new(overwrite_cfg).expect("w_ov");
        w_ov.write_samples(&sid_a, t0, 100.0, &samples_a1)
            .expect("a1");
        w_ov.write_samples(&sid_b, t0, 100.0, &samples_a1)
            .expect("b");
        w_ov.write_samples(&sid_c, t0, 100.0, &samples_a1)
            .expect("c evicts a");
        w_ov.write_samples(&sid_a, t1, 100.0, &samples_a2)
            .expect("a2 reopens without truncating a1");
        assert_eq!(w_ov.open_fd_count(), 2);
        drop(w_ov);

        let recs_a = read_all_records(&path_a);
        assert_eq!(recs_a.len(), 2);
        assert_eq!(recs_a[0].1, samples_a1);
        assert_eq!(recs_a[1].1, samples_a2);
    }

    #[test]
    fn append_handles_trailing_partial_bytes_and_rejects_corrupt_header() {
        let dir = tempdir().expect("tempdir");
        let sid = SourceId::from_nslc("JP", "PART", "", "HHZ").expect("sid");
        let t0 = NsTime::from_ymd_hms_ns(2025, 5, 1, 0, 0, 0, 0).expect("t0");
        let t1 = NsTime::from_ymd_hms_ns(2025, 5, 1, 0, 1, 0, 0).expect("t1");
        let s: Vec<i32> = (0..50).collect();

        let recs0 = pack_samples_with_fallback(&sid, t0, 100.0, &s, 2, 512, 1).expect("pack");
        let path = sds_path(dir.path(), &sid, 2025, 121);
        fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
        let mut raw = recs0[0].clone();
        raw.extend_from_slice(&[0xDE, 0xAD, 0xBE, 0xEF]);
        fs::write(&path, raw).expect("write partial");

        let mut writer = SdsWriter::new(SdsConfig::new(dir.path())).expect("writer");
        writer.write_samples(&sid, t0, 100.0, &s).expect("dup");
        writer.write_samples(&sid, t1, 100.0, &s).expect("new");
        assert_eq!(writer.stats().records_skipped_duplicate, 1);
        assert_eq!(writer.stats().records_written, 1);

        let bad_sid = SourceId::from_nslc("JP", "BAD", "", "HHZ").expect("bad");
        let bad_path = sds_path(dir.path(), &bad_sid, 2025, 121);
        fs::create_dir_all(bad_path.parent().expect("parent")).expect("mkdir");
        fs::write(&bad_path, vec![0xFF; 64]).expect("write bad");
        assert!(writer.write_samples(&bad_sid, t0, 100.0, &s).is_err());
    }

    #[test]
    fn lru_cache_eviction_handles_over_300_channel_days_without_emfile() {
        let dir = tempdir().expect("tempdir");
        let mut writer = SdsWriter::new(SdsConfig::new(dir.path())).expect("writer");
        let base = NsTime::from_ymd_hms_ns(2025, 1, 1, 0, 0, 0, 0).expect("base");
        let samples = vec![1i32, 2, 3, 4, 5];

        for sta_idx in 0..16 {
            let sid = SourceId::from_nslc("JP", &format!("S{sta_idx:04}"), "", "HHZ").expect("sid");
            for day in 0..20i64 {
                let ts = NsTime(base.as_nanos() + day * NS_PER_DAY);
                writer
                    .write_samples(&sid, ts, 100.0, &samples)
                    .expect("write");
            }
        }
        assert!(writer.open_fd_count() <= 256);
        assert_eq!(writer.stats().records_written, 320);
        assert_eq!(writer.stats().files_opened, 320);

        // Second pass hits LRU eviction again on existing 320 files.
        let t2 = NsTime::from_ymd_hms_ns(2025, 1, 1, 1, 0, 0, 0).expect("t2");
        for sta_idx in 0..16 {
            let sid = SourceId::from_nslc("JP", &format!("S{sta_idx:04}"), "", "HHZ").expect("sid");
            for day in 0..20i64 {
                let ts = NsTime(t2.as_nanos() + day * NS_PER_DAY);
                writer
                    .write_samples(&sid, ts, 100.0, &samples)
                    .expect("write2");
            }
        }
        assert!(writer.open_fd_count() <= 256);
        assert_eq!(writer.stats().records_written, 640);
    }
}
