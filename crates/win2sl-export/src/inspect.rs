use std::collections::{BTreeMap, HashSet};
use std::fs::File;
use std::io::{BufReader, Read};
use std::path::PathBuf;

use win2sl_codec::{
    CenturyPivot, ChannelMappingOptions, ChannelTable, DecodeOptions, StreamEvent, TzOffset,
    WinFormat, WinStreamReader,
};

use crate::convert::{
    collect_win_files_with_options, decode_options_from, effective_sample_rate, is_real_io_error,
};
use crate::error::ExportError;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InspectOptions {
    pub tz_offset: TzOffset,
    pub century_pivot: CenturyPivot,
    pub minute_packed_channels: HashSet<u16>,
    pub mapping_options: ChannelMappingOptions,
    pub strict: bool,
}

impl Default for InspectOptions {
    fn default() -> Self {
        Self {
            tz_offset: TzOffset::UTC,
            century_pivot: CenturyPivot::DEFAULT,
            minute_packed_channels: HashSet::new(),
            mapping_options: ChannelMappingOptions::default(),
            strict: false,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct ChannelInspectSummary {
    pub channel_id: u16,
    pub sample_rate_hz: f64,
    pub block_count: usize,
    pub sample_count: u64,
    pub source_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct InspectReport {
    pub format: Option<WinFormat>,
    pub start_ns: Option<i64>,
    pub end_ns: Option<i64>,
    pub block_count: usize,
    pub monitor_packets: usize,
    pub channels: Vec<ChannelInspectSummary>,
    pub warnings: Vec<String>,
}

pub fn inspect_reader<R: Read>(
    reader: R,
    table: Option<&ChannelTable>,
    options: &InspectOptions,
) -> Result<InspectReport, ExportError> {
    let mut state = InspectAccumulator::new(table, options);
    state.ingest_reader(reader)?;
    Ok(state.finish())
}

pub fn inspect_files(
    inputs: &[PathBuf],
    table: Option<&ChannelTable>,
    options: &InspectOptions,
) -> Result<InspectReport, ExportError> {
    let decode_opts = decode_options_from(
        options.tz_offset,
        options.century_pivot,
        &options.minute_packed_channels,
    );
    let files = collect_win_files_with_options(inputs, &decode_opts)?;
    let mut state = InspectAccumulator::new(table, options);
    for path in &files {
        let file = File::open(path)?;
        state.ingest_reader(BufReader::new(file))?;
    }
    Ok(state.finish())
}

struct InspectAccumulator<'a> {
    table: Option<&'a ChannelTable>,
    options: &'a InspectOptions,
    decode_opts: DecodeOptions,
    format: Option<WinFormat>,
    start_ns: Option<i64>,
    end_ns: Option<i64>,
    block_count: usize,
    monitor_packets: usize,
    channels: BTreeMap<u16, ChannelInspectSummary>,
    warnings: Vec<String>,
    warned_messages: HashSet<String>,
}

impl<'a> InspectAccumulator<'a> {
    fn new(table: Option<&'a ChannelTable>, options: &'a InspectOptions) -> Self {
        let decode_opts = decode_options_from(
            options.tz_offset,
            options.century_pivot,
            &options.minute_packed_channels,
        );
        Self {
            table,
            options,
            decode_opts,
            format: None,
            start_ns: None,
            end_ns: None,
            block_count: 0,
            monitor_packets: 0,
            channels: BTreeMap::new(),
            warnings: Vec::new(),
            warned_messages: HashSet::new(),
        }
    }

    fn push_warning_once(&mut self, msg: String) {
        if self.warned_messages.insert(msg.clone()) {
            self.warnings.push(msg);
        }
    }

    fn ingest_reader<R: Read>(&mut self, reader: R) -> Result<(), ExportError> {
        let mut stream = WinStreamReader::new(reader, self.decode_opts.clone());
        loop {
            match stream.next_event() {
                Ok(Some(StreamEvent::SecondBlock(sb))) => {
                    match self.format {
                        None => self.format = Some(sb.format),
                        Some(prev) if prev != sb.format => {
                            self.push_warning_once(format!(
                                "mixed WIN formats detected ({prev:?} and {:?})",
                                sb.format
                            ));
                        }
                        _ => {}
                    }
                    self.block_count += 1;
                    let block_start = sb.time.to_ns_time(self.options.tz_offset)?;
                    let resolve_ts = sb.time.to_unix_nanos(self.options.tz_offset)?;
                    let start_val = block_start.as_nanos();
                    self.start_ns = Some(match self.start_ns {
                        Some(prev) => prev.min(start_val),
                        None => start_val,
                    });

                    let mut block_end = start_val;
                    for ch in &sb.channels {
                        let sr = effective_sample_rate(ch);
                        if !ch.samples.is_empty() {
                            let last = block_start
                                .sample_time((ch.samples.len() - 1) as i64, sr)
                                .as_nanos();
                            block_end = block_end.max(last);
                        }

                        let source_id = self.table.and_then(|tbl| {
                            tbl.resolve(
                                ch.channel_id,
                                sr,
                                Some(resolve_ts),
                                &self.options.mapping_options,
                            )
                            .map(|r| r.seed_string())
                        });

                        let mut rate_change_warn = None;
                        let entry = self.channels.entry(ch.channel_id).or_insert_with(|| {
                            ChannelInspectSummary {
                                channel_id: ch.channel_id,
                                sample_rate_hz: sr,
                                block_count: 0,
                                sample_count: 0,
                                source_id: source_id.clone(),
                            }
                        });
                        if (entry.sample_rate_hz - sr).abs() > 1e-9 {
                            rate_change_warn = Some(format!(
                                "channel {:04X}: sample rate changed from {} Hz to {} Hz",
                                ch.channel_id, entry.sample_rate_hz, sr
                            ));
                            entry.sample_rate_hz = sr;
                        }
                        if entry.source_id.is_none() && source_id.is_some() {
                            entry.source_id = source_id;
                        }
                        entry.block_count += 1;
                        entry.sample_count += ch.samples.len() as u64;
                        if let Some(msg) = rate_change_warn {
                            self.push_warning_once(msg);
                        }
                    }

                    self.end_ns = Some(match self.end_ns {
                        Some(prev) => prev.max(block_end),
                        None => block_end,
                    });
                }
                Ok(Some(StreamEvent::MonitorPacket { time, byte_len })) => {
                    if self.format.is_none() {
                        self.format = stream.detected_format();
                    }
                    self.monitor_packets += 1;
                    self.warnings
                        .push(format!("MON monitor packet at {time} ({byte_len} bytes)"));
                }
                Ok(None) => break,
                Err(err) if is_real_io_error(&err) => return Err(ExportError::Codec(err)),
                Err(err) => {
                    if self.options.strict {
                        return Err(ExportError::Strict(err.to_string()));
                    }
                    self.warnings.push(format!(
                        "stopped inspecting after corrupt/truncated block: {err}"
                    ));
                    break;
                }
            }
        }
        Ok(())
    }

    fn finish(self) -> InspectReport {
        InspectReport {
            format: self.format,
            start_ns: self.start_ns,
            end_ns: self.end_ns,
            block_count: self.block_count,
            monitor_packets: self.monitor_packets,
            channels: self.channels.into_values().collect(),
            warnings: self.warnings,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;
    use win2sl_codec::{
        ChannelBlock, SampleSizeCode, SecondBlock, WinCalendarTime, encode_win32_file,
    };

    #[test]
    fn inspects_win32_stream_and_resolves_channel_table() {
        let table = ChannelTable::parse_win2sl_map_bytes(b"5A11 JP.KTBR..EHZ EHZ\n").expect("map");
        let b1 = SecondBlock {
            format: WinFormat::Win32,
            time: WinCalendarTime {
                year: 2025,
                month: 5,
                day: 1,
                hour: 0,
                minute: 0,
                second: 0,
                subsec_ns: 0,
            },
            raw_byte7: 0,
            raw_bytes8_11: [0; 4],
            channels: vec![
                ChannelBlock {
                    channel_id: 0x5A11,
                    sample_size: SampleSizeCode::OneByte,
                    sample_rate: 100,
                    org_id: Some(1),
                    net_id: Some(2),
                    samples: vec![1; 100],
                    minute_packed: false,
                },
                ChannelBlock {
                    channel_id: 0x5A12,
                    sample_size: SampleSizeCode::OneByte,
                    sample_rate: 20,
                    org_id: Some(1),
                    net_id: Some(2),
                    samples: vec![2; 20],
                    minute_packed: false,
                },
            ],
        };
        let b2 = SecondBlock {
            time: WinCalendarTime {
                year: 2025,
                month: 5,
                day: 1,
                hour: 0,
                minute: 0,
                second: 1,
                subsec_ns: 0,
            },
            ..b1.clone()
        };
        let raw = encode_win32_file(&[b1, b2]).expect("encode");

        let report = inspect_reader(Cursor::new(raw), Some(&table), &InspectOptions::default())
            .expect("inspect");
        assert_eq!(report.format, Some(WinFormat::Win32));
        assert_eq!(report.block_count, 2);
        assert_eq!(report.monitor_packets, 0);
        assert_eq!(report.channels.len(), 2);
        assert_eq!(report.channels[0].channel_id, 0x5A11);
        assert_eq!(report.channels[0].sample_rate_hz, 100.0);
        assert_eq!(report.channels[0].sample_count, 200);
        assert_eq!(
            report.channels[0].source_id.as_deref(),
            Some("JP.KTBR..EHZ")
        );
        assert_eq!(report.channels[1].channel_id, 0x5A12);
        assert_eq!(report.channels[1].sample_count, 40);
        assert_eq!(report.channels[1].source_id, None);
    }
}
