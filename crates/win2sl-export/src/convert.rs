use std::cmp::Ordering;
use std::collections::{BTreeMap, HashSet};
use std::fs::{self, File};
use std::io::{BufReader, Read, Write};
use std::path::{Path, PathBuf};

use crust_mseed::{NsTime, SourceId, parse_header};
use win2sl_codec::{
    CenturyPivot, ChannelBlock, ChannelMappingOptions, ChannelTable, CodecError, DecodeOptions,
    StreamEvent, TzOffset, WinStreamReader,
};

use crate::error::ExportError;
use crate::pack::{pack_samples_with_fallback, validate_mseed_params};
use crate::sds::{SdsConfig, SdsWriter};

const MAX_BUFFER_SAMPLES: usize = 1_000_000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InputSource {
    File(PathBuf),
    Directory(PathBuf),
    Stdin,
}

impl InputSource {
    pub fn from_path(path: impl Into<PathBuf>) -> Self {
        let p = path.into();
        if p.is_dir() {
            Self::Directory(p)
        } else {
            Self::File(p)
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConvertOptions {
    pub tz_offset: TzOffset,
    pub century_pivot: CenturyPivot,
    pub minute_packed_channels: HashSet<u16>,
    pub mapping_options: ChannelMappingOptions,
    pub include_unmapped: bool,
    pub strict: bool,
    pub mseed_version: u8,
    pub record_len: usize,
    pub channels_filter: Option<HashSet<u16>>,
    pub stations_filter: Option<HashSet<String>>,
    pub start_ns: Option<i64>,
    pub end_ns: Option<i64>,
    pub sort_time: bool,
}

impl Default for ConvertOptions {
    fn default() -> Self {
        Self {
            tz_offset: TzOffset::UTC,
            century_pivot: CenturyPivot::DEFAULT,
            minute_packed_channels: HashSet::new(),
            mapping_options: ChannelMappingOptions::default(),
            include_unmapped: false,
            strict: false,
            mseed_version: 2,
            record_len: 512,
            channels_filter: None,
            stations_filter: None,
            start_ns: None,
            end_ns: None,
            sort_time: false,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ConvertSummary {
    pub blocks_decoded: usize,
    pub monitor_packets_skipped: usize,
    pub records_written: usize,
    pub records_skipped_duplicate: usize,
    pub warnings: Vec<String>,
}

pub(crate) fn decode_options_from(
    tz_offset: TzOffset,
    century_pivot: CenturyPivot,
    minute_packed_channels: &HashSet<u16>,
) -> DecodeOptions {
    DecodeOptions {
        tz_offset,
        century_pivot,
        minute_packed_channels: minute_packed_channels.clone(),
        decode_win32_centiseconds: false,
        recognize_monitor_packets: true,
    }
}

pub(crate) fn is_real_io_error(err: &CodecError) -> bool {
    // WinStreamReader surfaces EOF mid-block via read_exact's UnexpectedEof message.
    matches!(err, CodecError::Io(msg) if !msg.contains("failed to fill whole buffer"))
}

pub(crate) fn effective_sample_rate(ch: &ChannelBlock) -> f64 {
    if ch.minute_packed {
        1.0
    } else {
        f64::from(ch.sample_rate)
    }
}

pub fn collect_win_files(inputs: &[PathBuf]) -> Result<Vec<PathBuf>, ExportError> {
    collect_win_files_with_options(inputs, &DecodeOptions::default())
}

pub fn collect_win_files_with_options(
    inputs: &[PathBuf],
    decode_options: &DecodeOptions,
) -> Result<Vec<PathBuf>, ExportError> {
    let mut paths = Vec::new();
    for input in inputs {
        collect_path_recursive(input, &mut paths)?;
    }

    let mut keyed: Vec<(Option<i64>, PathBuf)> = paths
        .into_iter()
        .map(|p| (peek_first_timestamp_ns(&p, decode_options), p))
        .collect();

    keyed.sort_by(|(ta, pa), (tb, pb)| match (ta, tb) {
        (Some(a), Some(b)) => a.cmp(b).then_with(|| pa.cmp(pb)),
        (Some(_), None) => Ordering::Less,
        (None, Some(_)) => Ordering::Greater,
        (None, None) => pa.cmp(pb),
    });

    Ok(keyed.into_iter().map(|(_, p)| p).collect())
}

fn collect_path_recursive(path: &Path, out: &mut Vec<PathBuf>) -> Result<(), ExportError> {
    let meta = fs::metadata(path)?;
    if meta.is_dir() {
        let mut children: Vec<PathBuf> = fs::read_dir(path)?
            .map(|entry| entry.map(|e| e.path()))
            .collect::<Result<Vec<_>, _>>()?;
        children.sort();
        for child in children {
            collect_path_recursive(&child, out)?;
        }
    } else {
        out.push(path.to_path_buf());
    }
    Ok(())
}

fn peek_first_timestamp_ns(path: &Path, decode_options: &DecodeOptions) -> Option<i64> {
    let file = File::open(path).ok()?;
    let mut reader = WinStreamReader::new(BufReader::new(file), decode_options.clone());
    let mut mon_ts = None;
    loop {
        match reader.next_event() {
            Ok(Some(StreamEvent::SecondBlock(sb))) => {
                return sb.time.to_unix_nanos(decode_options.tz_offset).ok();
            }
            Ok(Some(StreamEvent::MonitorPacket { time, .. })) => {
                if mon_ts.is_none() {
                    mon_ts = time.to_unix_nanos(decode_options.tz_offset).ok();
                }
            }
            Ok(None) | Err(_) => return mon_ts,
        }
    }
}

pub fn export_inputs_to_sds(
    inputs: &[PathBuf],
    table: &ChannelTable,
    sds_config: SdsConfig,
    options: &ConvertOptions,
) -> Result<ConvertSummary, ExportError> {
    let sds = Box::new(SdsWriter::new(sds_config)?);
    run_paths_pipeline::<std::io::Sink>(inputs, false, table, options, ExportSink::Sds(sds))
}

pub fn export_inputs_to_writer<W: Write>(
    inputs: &[PathBuf],
    table: &ChannelTable,
    options: &ConvertOptions,
    writer: &mut W,
) -> Result<ConvertSummary, ExportError> {
    validate_mseed_params(options.mseed_version, options.record_len)?;
    let sink = writer_sink(options.sort_time, writer);
    run_paths_pipeline(inputs, false, table, options, sink)
}

pub fn export_reader_to_sds<R: Read>(
    reader: R,
    table: &ChannelTable,
    sds_config: SdsConfig,
    options: &ConvertOptions,
) -> Result<ConvertSummary, ExportError> {
    let sds = Box::new(SdsWriter::new(sds_config)?);
    run_reader_pipeline::<R, std::io::Sink>(reader, table, options, ExportSink::Sds(sds))
}

pub fn export_reader_to_writer<R: Read, W: Write>(
    reader: R,
    table: &ChannelTable,
    options: &ConvertOptions,
    writer: &mut W,
) -> Result<ConvertSummary, ExportError> {
    validate_mseed_params(options.mseed_version, options.record_len)?;
    let sink = writer_sink(options.sort_time, writer);
    run_reader_pipeline(reader, table, options, sink)
}

pub fn export_sources_to_sds(
    sources: &[InputSource],
    table: &ChannelTable,
    sds_config: SdsConfig,
    options: &ConvertOptions,
) -> Result<ConvertSummary, ExportError> {
    let (paths, has_stdin) = partition_sources(sources);
    let sds = Box::new(SdsWriter::new(sds_config)?);
    run_paths_pipeline::<std::io::Sink>(&paths, has_stdin, table, options, ExportSink::Sds(sds))
}

pub fn export_sources_to_writer<W: Write>(
    sources: &[InputSource],
    table: &ChannelTable,
    options: &ConvertOptions,
    writer: &mut W,
) -> Result<ConvertSummary, ExportError> {
    validate_mseed_params(options.mseed_version, options.record_len)?;
    let (paths, has_stdin) = partition_sources(sources);
    let sink = writer_sink(options.sort_time, writer);
    run_paths_pipeline(&paths, has_stdin, table, options, sink)
}

fn writer_sink<W: Write>(sort_time: bool, writer: &mut W) -> ExportSink<'_, W> {
    if sort_time {
        ExportSink::Sorted {
            writer,
            records: Vec::new(),
        }
    } else {
        ExportSink::Direct(writer)
    }
}

fn run_paths_pipeline<W: Write>(
    paths: &[PathBuf],
    include_stdin: bool,
    table: &ChannelTable,
    options: &ConvertOptions,
    sink: ExportSink<'_, W>,
) -> Result<ConvertSummary, ExportError> {
    let decode_opts = decode_options_from(
        options.tz_offset,
        options.century_pivot,
        &options.minute_packed_channels,
    );
    let files = collect_win_files_with_options(paths, &decode_opts)?;
    let mut pipeline = ExportPipeline::new(table, options, sink);
    for path in &files {
        let file = File::open(path)?;
        pipeline.ingest_reader(BufReader::new(file), &decode_opts)?;
    }
    if include_stdin {
        let stdin = std::io::stdin();
        let locked = stdin.lock();
        pipeline.ingest_reader(locked, &decode_opts)?;
    }
    pipeline.finish()
}

fn run_reader_pipeline<R: Read, W: Write>(
    reader: R,
    table: &ChannelTable,
    options: &ConvertOptions,
    sink: ExportSink<'_, W>,
) -> Result<ConvertSummary, ExportError> {
    let decode_opts = decode_options_from(
        options.tz_offset,
        options.century_pivot,
        &options.minute_packed_channels,
    );
    let mut pipeline = ExportPipeline::new(table, options, sink);
    pipeline.ingest_reader(reader, &decode_opts)?;
    pipeline.finish()
}

fn partition_sources(sources: &[InputSource]) -> (Vec<PathBuf>, bool) {
    let mut paths = Vec::new();
    let mut has_stdin = false;
    for src in sources {
        match src {
            InputSource::File(p) | InputSource::Directory(p) => paths.push(p.clone()),
            InputSource::Stdin => has_stdin = true,
        }
    }
    (paths, has_stdin)
}

struct PendingSegment {
    source_id: SourceId,
    sample_rate_hz: f64,
    start_time: NsTime,
    samples: Vec<i32>,
}

enum ExportSink<'a, W: Write> {
    Sds(Box<SdsWriter>),
    Direct(&'a mut W),
    Sorted {
        writer: &'a mut W,
        records: Vec<(i64, bool, SourceId, Vec<u8>)>,
    },
}

struct ExportPipeline<'a, W: Write> {
    table: &'a ChannelTable,
    options: &'a ConvertOptions,
    sink: ExportSink<'a, W>,
    pending: BTreeMap<SourceId, PendingSegment>,
    seq_by_source: BTreeMap<SourceId, u32>,
    warned_messages: HashSet<String>,
    summary: ConvertSummary,
}

impl<'a, W: Write> ExportPipeline<'a, W> {
    fn new(table: &'a ChannelTable, options: &'a ConvertOptions, sink: ExportSink<'a, W>) -> Self {
        Self {
            table,
            options,
            sink,
            pending: BTreeMap::new(),
            seq_by_source: BTreeMap::new(),
            warned_messages: HashSet::new(),
            summary: ConvertSummary::default(),
        }
    }

    fn push_warning_once(&mut self, msg: String) {
        if self.warned_messages.insert(msg.clone()) {
            self.summary.warnings.push(msg);
        }
    }

    fn ingest_reader<R: Read>(
        &mut self,
        reader: R,
        decode_opts: &DecodeOptions,
    ) -> Result<(), ExportError> {
        let mut stream = WinStreamReader::new(reader, decode_opts.clone());
        loop {
            match stream.next_event() {
                Ok(Some(StreamEvent::SecondBlock(sb))) => {
                    self.summary.blocks_decoded += 1;
                    let block_start = sb.time.to_ns_time(self.options.tz_offset)?;
                    let resolve_ts = sb.time.to_unix_nanos(self.options.tz_offset)?;
                    let is_leap_second = sb.time.second == 60;
                    for ch in &sb.channels {
                        self.process_channel(ch, block_start, resolve_ts, is_leap_second)?;
                    }
                }
                Ok(Some(StreamEvent::MonitorPacket { time, byte_len })) => {
                    self.summary.monitor_packets_skipped += 1;
                    self.summary.warnings.push(format!(
                        "skipped MON monitor packet at {time} ({byte_len} bytes)"
                    ));
                }
                Ok(None) => break,
                Err(err) if is_real_io_error(&err) => return Err(ExportError::Codec(err)),
                Err(err) => {
                    if self.options.strict {
                        return Err(ExportError::Strict(err.to_string()));
                    }
                    self.summary.warnings.push(format!(
                        "stopped reading after corrupt/truncated block: {err}"
                    ));
                    break;
                }
            }
        }
        Ok(())
    }

    fn process_channel(
        &mut self,
        ch: &ChannelBlock,
        block_start: NsTime,
        resolve_ts: i64,
        is_leap_second: bool,
    ) -> Result<(), ExportError> {
        if let Some(filter) = &self.options.channels_filter
            && !filter.contains(&ch.channel_id)
        {
            return Ok(());
        }

        let sr = effective_sample_rate(ch);
        let (sid, station, legacy_sta) = match self.table.resolve(
            ch.channel_id,
            sr,
            Some(resolve_ts),
            &self.options.mapping_options,
        ) {
            Some(resolved) => {
                for w in resolved.warnings.clone() {
                    self.push_warning_once(w);
                }
                let sid = match resolved.to_source_id() {
                    Ok(s) => s,
                    Err(err) => {
                        if self.options.strict {
                            return Err(ExportError::Strict(format!(
                                "invalid SourceId for channel {:04X}: {err}",
                                ch.channel_id
                            )));
                        }
                        self.push_warning_once(format!(
                            "skipped channel {:04X}: invalid SourceId ({err})",
                            ch.channel_id
                        ));
                        return Ok(());
                    }
                };
                let legacy = resolved.legacy_station_id();
                (sid, resolved.station, legacy)
            }
            None => {
                if self.options.include_unmapped {
                    let sid = fallback_source_id(ch.channel_id, sr, &self.options.mapping_options)?;
                    self.push_warning_once(format!(
                        "unmapped channel {:04X}: mapped to fallback {}",
                        ch.channel_id,
                        sid.to_seed_string()
                    ));
                    let legacy = format!("{}.{}", sid.network(), sid.station());
                    let sta = sid.station().to_string();
                    (sid, sta, legacy)
                } else if self.options.strict {
                    return Err(ExportError::Strict(format!(
                        "unmapped channel {:04X}",
                        ch.channel_id
                    )));
                } else {
                    self.push_warning_once(format!(
                        "skipped unmapped channel {:04X}",
                        ch.channel_id
                    ));
                    return Ok(());
                }
            }
        };

        if let Some(sta_filter) = &self.options.stations_filter
            && !sta_filter.contains(&station)
            && !sta_filter.contains(&legacy_sta)
        {
            return Ok(());
        }

        let Some((chunk_start, slice)) = trim_sample_window(
            block_start,
            sr,
            &ch.samples,
            self.options.start_ns,
            self.options.end_ns,
        ) else {
            return Ok(());
        };

        if is_leap_second {
            if let Some(seg) = self.pending.remove(&sid) {
                self.flush_segment(seg, false)?;
            }
            return self.flush_segment(
                PendingSegment {
                    source_id: sid,
                    sample_rate_hz: sr,
                    start_time: chunk_start,
                    samples: slice.to_vec(),
                },
                true,
            );
        }

        let tol_ns = ((0.5e9 / sr) as i64).clamp(1, 1_000);
        let need_flush = match self.pending.get(&sid) {
            Some(seg) => {
                let rate_match = (seg.sample_rate_hz - sr).abs() < 1e-9;
                let expected = seg
                    .start_time
                    .sample_time(seg.samples.len() as i64, seg.sample_rate_hz);
                let time_match = (chunk_start.as_nanos() - expected.as_nanos()).abs() <= tol_ns;
                !rate_match || !time_match || seg.samples.len() >= MAX_BUFFER_SAMPLES
            }
            None => false,
        };

        if need_flush && let Some(seg) = self.pending.remove(&sid) {
            self.flush_segment(seg, false)?;
        }

        match self.pending.get_mut(&sid) {
            Some(seg) => seg.samples.extend_from_slice(slice),
            None => {
                self.pending.insert(
                    sid.clone(),
                    PendingSegment {
                        source_id: sid,
                        sample_rate_hz: sr,
                        start_time: chunk_start,
                        samples: slice.to_vec(),
                    },
                );
            }
        }

        Ok(())
    }

    fn flush_segment(
        &mut self,
        seg: PendingSegment,
        is_leap_second: bool,
    ) -> Result<(), ExportError> {
        if seg.samples.is_empty() {
            return Ok(());
        }
        if let ExportSink::Sds(sds) = &mut self.sink {
            return sds.write_samples_with_leap(
                &seg.source_id,
                seg.start_time,
                is_leap_second,
                seg.sample_rate_hz,
                &seg.samples,
            );
        }

        let next_seq = self.seq_by_source.get(&seg.source_id).copied().unwrap_or(1);
        let packed = pack_samples_with_fallback(
            &seg.source_id,
            seg.start_time,
            seg.sample_rate_hz,
            &seg.samples,
            self.options.mseed_version,
            self.options.record_len,
            next_seq,
        )?;
        self.seq_by_source
            .insert(seg.source_id, next_seq.wrapping_add(packed.len() as u32));

        match &mut self.sink {
            ExportSink::Sds(_) => unreachable!(),
            ExportSink::Direct(writer) => {
                for rec in packed {
                    writer.write_all(&rec)?;
                    self.summary.records_written += 1;
                }
            }
            ExportSink::Sorted { records, .. } => {
                for rec in packed {
                    let hdr = parse_header(&rec)?;
                    records.push((
                        hdr.start_time.as_nanos(),
                        !is_leap_second,
                        hdr.source_id,
                        rec,
                    ));
                }
            }
        }
        Ok(())
    }

    fn finish(mut self) -> Result<ConvertSummary, ExportError> {
        let pending = std::mem::take(&mut self.pending);
        for (_, seg) in pending {
            self.flush_segment(seg, false)?;
        }

        match &mut self.sink {
            ExportSink::Sds(sds) => {
                sds.flush()?;
                let stats = sds.stats();
                self.summary.records_written = stats.records_written;
                self.summary.records_skipped_duplicate = stats.records_skipped_duplicate;
            }
            ExportSink::Direct(writer) => {
                writer.flush()?;
            }
            ExportSink::Sorted { writer, records } => {
                records.sort_by(|a, b| {
                    a.0.cmp(&b.0)
                        .then(a.1.cmp(&b.1))
                        .then_with(|| a.2.cmp(&b.2))
                });
                for (_, _, _, rec) in records.iter() {
                    writer.write_all(rec)?;
                    self.summary.records_written += 1;
                }
                writer.flush()?;
            }
        }

        Ok(self.summary)
    }
}

fn trim_sample_window(
    block_start: NsTime,
    sample_rate_hz: f64,
    samples: &[i32],
    start_ns: Option<i64>,
    end_ns: Option<i64>,
) -> Option<(NsTime, &[i32])> {
    if samples.is_empty() {
        return None;
    }
    let n = samples.len();
    let lo = match start_ns {
        Some(s) if block_start.as_nanos() < s => {
            if block_start
                .sample_time((n - 1) as i64, sample_rate_hz)
                .as_nanos()
                < s
            {
                return None;
            }
            let mut l = 1usize;
            let mut r = n;
            while l < r {
                let mid = l + (r - l) / 2;
                if block_start
                    .sample_time(mid as i64, sample_rate_hz)
                    .as_nanos()
                    < s
                {
                    l = mid + 1;
                } else {
                    r = mid;
                }
            }
            l
        }
        _ => 0,
    };

    let hi = match end_ns {
        Some(e) => {
            if block_start.as_nanos() >= e {
                return None;
            }
            if block_start
                .sample_time((n - 1) as i64, sample_rate_hz)
                .as_nanos()
                < e
            {
                n
            } else {
                let mut l = 1usize;
                let mut r = n;
                while l < r {
                    let mid = l + (r - l) / 2;
                    if block_start
                        .sample_time(mid as i64, sample_rate_hz)
                        .as_nanos()
                        < e
                    {
                        l = mid + 1;
                    } else {
                        r = mid;
                    }
                }
                l
            }
        }
        None => n,
    };

    if lo >= hi {
        return None;
    }
    let adjusted_start = if lo == 0 {
        block_start
    } else {
        block_start.sample_time(lo as i64, sample_rate_hz)
    };
    Some((adjusted_start, &samples[lo..hi]))
}

fn fallback_source_id(
    channel_id: u16,
    sample_rate_hz: f64,
    opts: &ChannelMappingOptions,
) -> Result<SourceId, ExportError> {
    let band = if sample_rate_hz >= 80.0 {
        "E"
    } else if sample_rate_hz >= 10.0 {
        "S"
    } else if sample_rate_hz >= 1.0 {
        "L"
    } else {
        "V"
    };
    let sta = format!("W{channel_id:04X}");
    Ok(SourceId::new(
        &opts.default_network,
        sta,
        &opts.default_location,
        band,
        "H",
        "Z",
    )?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    use crust_mseed::{detect_record_len, parse_record};
    use tempfile::tempdir;
    use win2sl_codec::{
        SampleSizeCode, SecondBlock, WinCalendarTime, WinFormat, encode_win1_file_block,
        encode_win32_file,
    };

    fn make_block(format: WinFormat, sec: u8, channels: Vec<(u16, Vec<i32>)>) -> SecondBlock {
        SecondBlock {
            format,
            time: WinCalendarTime {
                year: 2025,
                month: 5,
                day: 1,
                hour: 12,
                minute: 0,
                second: sec,
                subsec_ns: 0,
            },
            raw_byte7: 0,
            raw_bytes8_11: [0; 4],
            channels: channels
                .into_iter()
                .map(|(channel_id, samples)| ChannelBlock {
                    channel_id,
                    sample_size: SampleSizeCode::OneByte,
                    sample_rate: samples.len() as u32,
                    org_id: (format == WinFormat::Win32).then_some(1),
                    net_id: (format == WinFormat::Win32).then_some(2),
                    samples,
                    minute_packed: false,
                })
                .collect(),
        }
    }

    fn sample_table() -> ChannelTable {
        ChannelTable::parse_win2sl_map_bytes(b"0100 JP.STA1..HHZ HHZ\n0200 JP.STA2..HHZ HHZ\n")
            .expect("map")
    }

    fn parse_stream_headers(bytes: &[u8]) -> Vec<crust_mseed::RecordHeader<'_>> {
        let mut out = Vec::new();
        let mut pos = 0usize;
        while pos < bytes.len() {
            let (_, reclen) = detect_record_len(&bytes[pos..]).expect("detect");
            let hdr = parse_header(&bytes[pos..pos + reclen]).expect("hdr");
            out.push(hdr);
            pos += reclen;
        }
        out
    }

    #[test]
    fn sort_time_interleaves_channels_chronologically() {
        let table = sample_table();
        let mut win_bytes = Vec::new();
        for s in 0..8u8 {
            let b = make_block(
                WinFormat::Win1,
                s,
                vec![
                    (0x0100, vec![i32::from(s); 100]),
                    (0x0200, vec![i32::from(s) + 10; 100]),
                ],
            );
            win_bytes.extend_from_slice(&encode_win1_file_block(&b).expect("encode"));
        }

        let opts = ConvertOptions {
            sort_time: true,
            ..ConvertOptions::default()
        };
        let mut out = Vec::new();
        let summary = export_reader_to_writer(Cursor::new(win_bytes), &table, &opts, &mut out)
            .expect("export");
        assert_eq!(summary.blocks_decoded, 8);
        assert!(summary.records_written >= 4);

        let headers = parse_stream_headers(&out);
        assert_eq!(headers.len(), summary.records_written);
        for pair in headers.windows(2) {
            let k0 = (pair[0].start_time.as_nanos(), &pair[0].source_id);
            let k1 = (pair[1].start_time.as_nanos(), &pair[1].source_id);
            assert!(k0 <= k1, "records out of chronological order");
        }
        let mut seen_channels = HashSet::new();
        for h in &headers {
            seen_channels.insert(h.source_id.clone());
        }
        assert_eq!(seen_channels.len(), 2);
    }

    #[test]
    fn collects_files_recursively_in_chronological_order() {
        let dir = tempdir().expect("tempdir");
        let sub = dir.path().join("nested");
        fs::create_dir_all(&sub).expect("mkdir");

        // Name file "a_late.cnt" lexicographically before "z_early.cnt" to verify timestamp sort.
        let late = encode_win32_file(&[make_block(
            WinFormat::Win32,
            10,
            vec![(0x0100, vec![1; 10])],
        )])
        .expect("late");
        let early =
            encode_win32_file(&[make_block(WinFormat::Win32, 2, vec![(0x0100, vec![2; 10])])])
                .expect("early");
        let p_late = dir.path().join("a_late.cnt");
        let p_early = sub.join("z_early.cnt");
        fs::write(&p_late, late).expect("write late");
        fs::write(&p_early, early).expect("write early");

        let sorted = collect_win_files(&[dir.path().to_path_buf()]).expect("collect");
        assert_eq!(sorted, vec![p_early, p_late]);
    }

    #[test]
    fn resilient_vs_strict_handles_unmapped_mon_and_corrupt_tail() {
        let table = ChannelTable::parse_win2sl_map_bytes(b"0100 JP.STA1..HHZ HHZ\n").expect("map");
        let mut bytes = Vec::new();
        // Valid block with mapped 0x0100 and unmapped 0x0999.
        let b1 = make_block(
            WinFormat::Win1,
            0,
            vec![(0x0100, vec![1, 2, 3, 4]), (0x0999, vec![5, 6, 7, 8])],
        );
        bytes.extend_from_slice(&encode_win1_file_block(&b1).expect("b1"));
        // Synthetic MON packet (0x0200 + 5 intervals of 2B).
        let mut mon = vec![0, 0, 0, 22, 0x25, 0x05, 0x01, 0x12, 0x00, 0x01, 0x02, 0x00];
        for _ in 0..5 {
            mon.extend_from_slice(&[0x00, 0x12]);
        }
        bytes.extend_from_slice(&mon);
        // Truncated corrupt trailing block.
        bytes.extend_from_slice(&[0x00, 0x00, 0x00, 0x20, 0x25, 0x05]);

        let mut out = Vec::new();
        let resilient_summary = export_reader_to_writer(
            Cursor::new(&bytes),
            &table,
            &ConvertOptions::default(),
            &mut out,
        )
        .expect("resilient");
        assert_eq!(resilient_summary.blocks_decoded, 1);
        assert_eq!(resilient_summary.monitor_packets_skipped, 1);
        assert_eq!(resilient_summary.records_written, 1);
        assert!(resilient_summary.warnings.len() >= 3);

        // Strict rejects unmapped channel.
        let strict_opts = ConvertOptions {
            strict: true,
            ..ConvertOptions::default()
        };
        let mut out_strict = Vec::new();
        let err =
            export_reader_to_writer(Cursor::new(&bytes), &table, &strict_opts, &mut out_strict)
                .expect_err("strict must fail on unmapped");
        assert!(matches!(err, ExportError::Strict(_)));

        // Strict with include_unmapped still fails on corrupt trailing bytes, while MON alone is skipped.
        let strict_inc = ConvertOptions {
            strict: true,
            include_unmapped: true,
            ..ConvertOptions::default()
        };
        let mut out_strict2 = Vec::new();
        let err2 =
            export_reader_to_writer(Cursor::new(&bytes), &table, &strict_inc, &mut out_strict2)
                .expect_err("strict must fail on corrupt block");
        assert!(matches!(err2, ExportError::Strict(_)));

        // Without corrupt tail, strict + include_unmapped succeeds and skips MON cleanly.
        let valid_with_mon = &bytes[..bytes.len() - 6];
        let mut out_ok = Vec::new();
        let sum_ok = export_reader_to_writer(
            Cursor::new(valid_with_mon),
            &table,
            &strict_inc,
            &mut out_ok,
        )
        .expect("mon is typed skip even in strict");
        assert_eq!(sum_ok.monitor_packets_skipped, 1);
        assert_eq!(sum_ok.records_written, 2);
    }

    #[test]
    fn filters_channels_stations_time_window_and_minute_packed() {
        let table = sample_table();
        let minute_ch = ChannelBlock {
            channel_id: 0x0100,
            sample_size: SampleSizeCode::OneByte,
            sample_rate: 60,
            org_id: None,
            net_id: None,
            samples: (0..60).collect(),
            minute_packed: false,
        };
        let mut sb = make_block(WinFormat::Win1, 0, vec![]);
        sb.channels = vec![minute_ch];
        let bytes = encode_win1_file_block(&sb).expect("encode");

        let t0 = WinCalendarTime {
            year: 2025,
            month: 5,
            day: 1,
            hour: 12,
            minute: 0,
            second: 0,
            subsec_ns: 0,
        }
        .to_unix_nanos(TzOffset::UTC)
        .expect("t0");

        let mut minute_set = HashSet::new();
        minute_set.insert(0x0100);
        let mut sta_filter = HashSet::new();
        sta_filter.insert("STA1".to_string());

        let opts = ConvertOptions {
            minute_packed_channels: minute_set,
            stations_filter: Some(sta_filter),
            start_ns: Some(t0 + 10_000_000_000),
            end_ns: Some(t0 + 25_000_000_000),
            ..ConvertOptions::default()
        };

        let mut out = Vec::new();
        export_reader_to_writer(Cursor::new(bytes), &table, &opts, &mut out).expect("export");
        let rec = parse_record(&out).expect("parse");
        assert_eq!(rec.header.sample_rate_hz(), 1.0);
        assert_eq!(rec.header.sample_count, 15);
        assert_eq!(rec.header.start_time.as_nanos(), t0 + 10_000_000_000);
    }
}
