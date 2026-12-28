use std::collections::HashSet;
use std::io::Read;

use crate::error::CodecError;
use crate::time::{CenturyPivot, TzOffset, WinCalendarTime, decode_optional_bcd_byte};

pub const HEADER_4B_LIMIT: u32 = 4096;
pub const HEADER_5B_LIMIT: u32 = 1_048_576;
const MAX_STREAM_BLOCK_BYTES: usize = 64 * 1024 * 1024;
const STREAM_READ_CHUNK_BYTES: usize = 64 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum WinFormat {
    Win1,
    Win32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[repr(u8)]
pub enum SampleSizeCode {
    HalfByte = 0,
    OneByte = 1,
    TwoByte = 2,
    ThreeByte = 3,
    FourByteDiff = 4,
    FourByteAbs = 5,
}

impl SampleSizeCode {
    pub const fn from_u8(code: u8) -> Result<Self, CodecError> {
        match code {
            0 => Ok(Self::HalfByte),
            1 => Ok(Self::OneByte),
            2 => Ok(Self::TwoByte),
            3 => Ok(Self::ThreeByte),
            4 => Ok(Self::FourByteDiff),
            5 => Ok(Self::FourByteAbs),
            _ => Err(CodecError::InvalidSampleSize(code)),
        }
    }

    pub const fn as_u8(self) -> u8 {
        self as u8
    }

    pub fn payload_len(self, sample_rate: u32) -> Option<usize> {
        let sr = sample_rate as usize;
        if sr == 0 {
            return None;
        }
        let diff_bytes = match self {
            Self::HalfByte => Some(sr / 2),
            Self::OneByte => sr.checked_sub(1),
            Self::TwoByte => (sr - 1).checked_mul(2),
            Self::ThreeByte => (sr - 1).checked_mul(3),
            Self::FourByteDiff | Self::FourByteAbs => (sr - 1).checked_mul(4),
        }?;
        4usize.checked_add(diff_bytes)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ChannelHeader {
    pub channel_id: u16,
    pub sample_size: SampleSizeCode,
    pub sample_rate: u32,
    pub header_len: usize,
    pub total_len: usize,
    pub org_id: Option<u8>,
    pub net_id: Option<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct ChannelBlock {
    pub channel_id: u16,
    pub sample_size: SampleSizeCode,
    pub sample_rate: u32,
    pub org_id: Option<u8>,
    pub net_id: Option<u8>,
    pub samples: Vec<i32>,
    pub minute_packed: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct SecondBlock {
    pub format: WinFormat,
    pub time: WinCalendarTime,
    pub raw_byte7: u8,
    pub raw_bytes8_11: [u8; 4],
    pub channels: Vec<ChannelBlock>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StreamEvent {
    SecondBlock(SecondBlock),
    MonitorPacket {
        time: WinCalendarTime,
        byte_len: usize,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecodeOptions {
    pub tz_offset: TzOffset,
    pub century_pivot: CenturyPivot,
    pub minute_packed_channels: HashSet<u16>,
    pub decode_win32_centiseconds: bool,
    pub recognize_monitor_packets: bool,
}

impl Default for DecodeOptions {
    fn default() -> Self {
        Self {
            tz_offset: TzOffset::UTC,
            century_pivot: CenturyPivot::DEFAULT,
            minute_packed_channels: HashSet::new(),
            decode_win32_centiseconds: false,
            recognize_monitor_packets: true,
        }
    }
}

pub fn parse_channel_header(buf: &[u8]) -> Result<ChannelHeader, CodecError> {
    if buf.len() < 4 {
        return Err(CodecError::Truncated {
            expected: 4,
            actual: buf.len(),
        });
    }
    let channel_id = u16::from_be_bytes([buf[0], buf[1]]);
    let b2 = buf[2];
    let is_5b = (b2 & 0x80) != 0;
    let ss = SampleSizeCode::from_u8((b2 >> 4) & 0x07)?;
    let (sample_rate, header_len) = if is_5b {
        if buf.len() < 5 {
            return Err(CodecError::Truncated {
                expected: 5,
                actual: buf.len(),
            });
        }
        let sr = (u32::from(b2 & 0x0f) << 16) | (u32::from(buf[3]) << 8) | u32::from(buf[4]);
        (sr, 5usize)
    } else {
        let sr = (u32::from(b2 & 0x0f) << 8) | u32::from(buf[3]);
        (sr, 4usize)
    };

    if sample_rate == 0 || sample_rate >= HEADER_5B_LIMIT {
        return Err(CodecError::InvalidSampleRate(sample_rate));
    }
    let payload_len = ss
        .payload_len(sample_rate)
        .ok_or(CodecError::InvalidSampleRate(sample_rate))?;
    let total_len = header_len
        .checked_add(payload_len)
        .ok_or(CodecError::InvalidSampleRate(sample_rate))?;
    Ok(ChannelHeader {
        channel_id,
        sample_size: ss,
        sample_rate,
        header_len,
        total_len,
        org_id: None,
        net_id: None,
    })
}

pub fn decode_channel_block(
    buf: &[u8],
    minute_packed_channels: &HashSet<u16>,
) -> Result<(ChannelBlock, usize), CodecError> {
    let hdr = parse_channel_header(buf)?;
    if buf.len() < hdr.total_len {
        return Err(CodecError::Truncated {
            expected: hdr.total_len,
            actual: buf.len(),
        });
    }
    let payload = &buf[hdr.header_len..hdr.total_len];
    let sr = hdr.sample_rate as usize;
    let first = i32::from_be_bytes([payload[0], payload[1], payload[2], payload[3]]);
    let diffs = &payload[4..];

    let mut samples = Vec::with_capacity(sr);
    samples.push(first);
    let mut prev = first;

    match hdr.sample_size {
        SampleSizeCode::HalfByte => {
            for idx in 0..(sr - 1) {
                let byte = diffs[idx / 2];
                let nib = if idx % 2 == 0 {
                    ((byte & 0xf0) as i8) >> 4
                } else {
                    ((byte << 4) as i8) >> 4
                };
                prev = prev.wrapping_add(i32::from(nib));
                samples.push(prev);
            }
        }
        SampleSizeCode::OneByte => {
            for &b in diffs.iter().take(sr - 1) {
                prev = prev.wrapping_add(i32::from(b as i8));
                samples.push(prev);
            }
        }
        SampleSizeCode::TwoByte => {
            for &chunk in diffs.as_chunks::<2>().0.iter().take(sr - 1) {
                let d = i16::from_be_bytes(chunk);
                prev = prev.wrapping_add(i32::from(d));
                samples.push(prev);
            }
        }
        SampleSizeCode::ThreeByte => {
            for &chunk in diffs.as_chunks::<3>().0.iter().take(sr - 1) {
                let sign = if chunk[0] & 0x80 != 0 { 0xff } else { 0x00 };
                let d = i32::from_be_bytes([sign, chunk[0], chunk[1], chunk[2]]);
                prev = prev.wrapping_add(d);
                samples.push(prev);
            }
        }
        SampleSizeCode::FourByteDiff => {
            for &chunk in diffs.as_chunks::<4>().0.iter().take(sr - 1) {
                let d = i32::from_be_bytes(chunk);
                prev = prev.wrapping_add(d);
                samples.push(prev);
            }
        }
        SampleSizeCode::FourByteAbs => {
            for &chunk in diffs.as_chunks::<4>().0.iter().take(sr - 1) {
                let val = i32::from_be_bytes(chunk);
                samples.push(val);
            }
        }
    }

    let minute_packed = hdr.sample_rate == 60 && minute_packed_channels.contains(&hdr.channel_id);
    Ok((
        ChannelBlock {
            channel_id: hdr.channel_id,
            sample_size: hdr.sample_size,
            sample_rate: hdr.sample_rate,
            org_id: hdr.org_id,
            net_id: hdr.net_id,
            samples,
            minute_packed,
        },
        hdr.total_len,
    ))
}

pub fn choose_sample_size(samples: &[i32]) -> SampleSizeCode {
    if samples.len() <= 1 {
        return SampleSizeCode::HalfByte;
    }
    let mut max_code = SampleSizeCode::HalfByte;
    let mut prev = samples[0];
    for &sample in &samples[1..] {
        let diff = i64::from(sample) - i64::from(prev);
        let code = if (-8..=7).contains(&diff) {
            SampleSizeCode::HalfByte
        } else if (-128..=127).contains(&diff) {
            SampleSizeCode::OneByte
        } else if (-32_768..=32_767).contains(&diff) {
            SampleSizeCode::TwoByte
        } else if (-8_388_608..=8_388_607).contains(&diff) {
            SampleSizeCode::ThreeByte
        } else {
            return SampleSizeCode::FourByteAbs;
        };
        if code > max_code {
            max_code = code;
        }
        prev = sample;
    }
    max_code
}

pub fn encode_channel_block(channel_id: u16, samples: &[i32]) -> Result<Vec<u8>, CodecError> {
    let ss = choose_sample_size(samples);
    encode_channel_block_with_code(channel_id, samples, ss)
}

pub fn encode_channel_block_with_code(
    channel_id: u16,
    samples: &[i32],
    sample_size: SampleSizeCode,
) -> Result<Vec<u8>, CodecError> {
    if samples.is_empty() {
        return Err(CodecError::InvalidSampleRate(0));
    }
    let sr = u32::try_from(samples.len()).map_err(|_| CodecError::InvalidSampleRate(u32::MAX))?;
    if sr >= HEADER_5B_LIMIT {
        return Err(CodecError::InvalidSampleRate(sr));
    }

    let payload_len = sample_size
        .payload_len(sr)
        .ok_or(CodecError::InvalidSampleRate(sr))?;
    let header_len = if sr >= HEADER_4B_LIMIT { 5 } else { 4 };
    let mut out = Vec::with_capacity(header_len + payload_len);
    out.extend_from_slice(&channel_id.to_be_bytes());
    let ss_bits = (sample_size.as_u8() & 0x07) << 4;
    if sr >= HEADER_4B_LIMIT {
        out.push(0x80 | ss_bits | (((sr >> 16) as u8) & 0x0f));
        out.push((sr >> 8) as u8);
        out.push(sr as u8);
    } else {
        out.push(ss_bits | (((sr >> 8) as u8) & 0x0f));
        out.push(sr as u8);
    }

    out.extend_from_slice(&samples[0].to_be_bytes());
    let mut prev = samples[0];

    match sample_size {
        SampleSizeCode::HalfByte => {
            let mut idx = 0usize;
            while idx < samples.len() - 1 {
                let d0 = i64::from(samples[idx + 1]) - i64::from(prev);
                if !(-8..=7).contains(&d0) {
                    return Err(CodecError::EncodeOverflow(format!("diff {d0} exceeds C=0")));
                }
                prev = samples[idx + 1];
                let hi = (d0 as i8 as u8) << 4;
                let lo = if idx + 2 < samples.len() {
                    let d1 = i64::from(samples[idx + 2]) - i64::from(prev);
                    if !(-8..=7).contains(&d1) {
                        return Err(CodecError::EncodeOverflow(format!("diff {d1} exceeds C=0")));
                    }
                    prev = samples[idx + 2];
                    (d1 as i8 as u8) & 0x0f
                } else {
                    0
                };
                out.push(hi | lo);
                idx += 2;
            }
        }
        SampleSizeCode::OneByte => {
            for &s in &samples[1..] {
                let d = i64::from(s) - i64::from(prev);
                let v = i8::try_from(d)
                    .map_err(|_| CodecError::EncodeOverflow(format!("diff {d} exceeds C=1")))?;
                out.push(v as u8);
                prev = s;
            }
        }
        SampleSizeCode::TwoByte => {
            for &s in &samples[1..] {
                let d = i64::from(s) - i64::from(prev);
                let v = i16::try_from(d)
                    .map_err(|_| CodecError::EncodeOverflow(format!("diff {d} exceeds C=2")))?;
                out.extend_from_slice(&v.to_be_bytes());
                prev = s;
            }
        }
        SampleSizeCode::ThreeByte => {
            for &s in &samples[1..] {
                let d = i64::from(s) - i64::from(prev);
                if !(-8_388_608..=8_388_607).contains(&d) {
                    return Err(CodecError::EncodeOverflow(format!("diff {d} exceeds C=3")));
                }
                let bytes = (d as i32).to_be_bytes();
                out.extend_from_slice(&bytes[1..4]);
                prev = s;
            }
        }
        SampleSizeCode::FourByteDiff => {
            for &s in &samples[1..] {
                let d = i64::from(s) - i64::from(prev);
                let v = i32::try_from(d)
                    .map_err(|_| CodecError::EncodeOverflow(format!("diff {d} exceeds C=4")))?;
                out.extend_from_slice(&v.to_be_bytes());
                prev = s;
            }
        }
        SampleSizeCode::FourByteAbs => {
            for &s in &samples[1..] {
                out.extend_from_slice(&s.to_be_bytes());
            }
        }
    }

    Ok(out)
}

pub fn decode_win1_second_block(
    buf: &[u8],
    options: &DecodeOptions,
) -> Result<SecondBlock, CodecError> {
    if buf.len() < 6 {
        return Err(CodecError::Truncated {
            expected: 6,
            actual: buf.len(),
        });
    }
    let bcd: [u8; 6] = [buf[0], buf[1], buf[2], buf[3], buf[4], buf[5]];
    let time = WinCalendarTime::decode_bcd6(&bcd, options.century_pivot)?;
    let channels = decode_win1_channels(&buf[6..], &options.minute_packed_channels)?;
    Ok(SecondBlock {
        format: WinFormat::Win1,
        time,
        raw_byte7: 0,
        raw_bytes8_11: [0; 4],
        channels,
    })
}

pub fn decode_win1_file_block(
    buf: &[u8],
    options: &DecodeOptions,
) -> Result<(StreamEvent, usize), CodecError> {
    if buf.len() < 10 {
        return Err(CodecError::Truncated {
            expected: 10,
            actual: buf.len(),
        });
    }
    let block_size = u32::from_be_bytes([buf[0], buf[1], buf[2], buf[3]]) as usize;
    if block_size < 10 {
        return Err(CodecError::InvalidHeader(format!(
            "WIN1 block size {block_size} < 10"
        )));
    }
    if buf.len() < block_size {
        return Err(CodecError::Truncated {
            expected: block_size,
            actual: buf.len(),
        });
    }
    let body = &buf[4..block_size];
    match decode_win1_second_block(body, options) {
        Ok(sec) => Ok((StreamEvent::SecondBlock(sec), block_size)),
        Err(err) => {
            if options.recognize_monitor_packets && is_mon_payload(&body[6..]) {
                let bcd: [u8; 6] = [body[0], body[1], body[2], body[3], body[4], body[5]];
                let time = WinCalendarTime::decode_bcd6(&bcd, options.century_pivot)?;
                return Ok((
                    StreamEvent::MonitorPacket {
                        time,
                        byte_len: block_size,
                    },
                    block_size,
                ));
            }
            Err(err)
        }
    }
}

/// Whether `payload` (a MON second block without its time header) is one or more complete channel
/// blocks: a 2-byte channel number, then five variable-length intervals.
pub fn is_mon_payload(payload: &[u8]) -> bool {
    let mut rest = payload;
    loop {
        match skip_mon_channel(rest) {
            Some([]) => return true,
            Some(next) => rest = next,
            None => return false,
        }
    }
}

fn skip_mon_channel(block: &[u8]) -> Option<&[u8]> {
    let mut rest = block.get(2..)?;
    for _ in 0..5 {
        // The two low bits of the first byte give the width of the min/max pair.
        let len = [2, 3, 5, 7][usize::from(rest.first()? & 0b11)];
        rest = rest.get(len..)?;
    }
    Some(rest)
}

pub fn decode_win32_block(
    buf: &[u8],
    options: &DecodeOptions,
) -> Result<(SecondBlock, usize), CodecError> {
    if buf.len() < 16 {
        return Err(CodecError::Truncated {
            expected: 16,
            actual: buf.len(),
        });
    }
    let bcd7: [u8; 7] = [buf[0], buf[1], buf[2], buf[3], buf[4], buf[5], buf[6]];
    let raw_byte7 = buf[7];
    let subsec_ns = if options.decode_win32_centiseconds {
        decode_optional_bcd_byte(raw_byte7)
            .filter(|&cs| cs < 100)
            .map(|cs| u32::from(cs) * 10_000_000)
            .unwrap_or(0)
    } else {
        0
    };
    let time = WinCalendarTime::decode_bcd7(&bcd7, subsec_ns)?;
    let raw_bytes8_11 = [buf[8], buf[9], buf[10], buf[11]];
    let payload_size = u32::from_be_bytes([buf[12], buf[13], buf[14], buf[15]]) as usize;
    let total = 16usize
        .checked_add(payload_size)
        .ok_or_else(|| CodecError::InvalidHeader("WIN32 payload size overflow".to_string()))?;
    if buf.len() < total {
        return Err(CodecError::Truncated {
            expected: total,
            actual: buf.len(),
        });
    }

    let payload = &buf[16..total];
    let mut channels = Vec::new();
    let mut pos = 0usize;
    while pos < payload.len() {
        if pos + 2 > payload.len() {
            return Err(CodecError::Truncated {
                expected: pos + 2,
                actual: payload.len(),
            });
        }
        let org_id = payload[pos];
        let net_id = payload[pos + 1];
        let (mut ch, used) =
            decode_channel_block(&payload[pos + 2..], &options.minute_packed_channels)?;
        ch.org_id = Some(org_id);
        ch.net_id = Some(net_id);
        channels.push(ch);
        pos += 2 + used;
    }

    Ok((
        SecondBlock {
            format: WinFormat::Win32,
            time,
            raw_byte7,
            raw_bytes8_11,
            channels,
        },
        total,
    ))
}

fn decode_win1_channels(
    payload: &[u8],
    minute_packed_channels: &HashSet<u16>,
) -> Result<Vec<ChannelBlock>, CodecError> {
    let mut channels = Vec::new();
    let mut pos = 0usize;
    while pos < payload.len() {
        let (ch, used) = decode_channel_block(&payload[pos..], minute_packed_channels)?;
        channels.push(ch);
        pos += used;
    }
    Ok(channels)
}

pub fn encode_win1_second_block(block: &SecondBlock) -> Result<Vec<u8>, CodecError> {
    let mut out = Vec::new();
    out.extend_from_slice(&block.time.encode_bcd6()?);
    for ch in &block.channels {
        out.extend_from_slice(&encode_channel_block_with_code(
            ch.channel_id,
            &ch.samples,
            ch.sample_size,
        )?);
    }
    Ok(out)
}

pub fn encode_win1_file_block(block: &SecondBlock) -> Result<Vec<u8>, CodecError> {
    let body = encode_win1_second_block(block)?;
    let size = u32::try_from(4 + body.len())
        .map_err(|_| CodecError::InvalidHeader("WIN1 block size overflow".to_string()))?;
    let mut out = Vec::with_capacity(size as usize);
    out.extend_from_slice(&size.to_be_bytes());
    out.extend_from_slice(&body);
    Ok(out)
}

pub fn encode_win32_block(block: &SecondBlock) -> Result<Vec<u8>, CodecError> {
    let mut payload = Vec::new();
    for ch in &block.channels {
        payload.push(ch.org_id.unwrap_or(0));
        payload.push(ch.net_id.unwrap_or(0));
        payload.extend_from_slice(&encode_channel_block_with_code(
            ch.channel_id,
            &ch.samples,
            ch.sample_size,
        )?);
    }
    let payload_len = u32::try_from(payload.len())
        .map_err(|_| CodecError::InvalidHeader("WIN32 payload size overflow".to_string()))?;
    let mut out = Vec::with_capacity(16 + payload.len());
    out.extend_from_slice(&block.time.encode_bcd7()?);
    out.push(block.raw_byte7);
    out.extend_from_slice(&block.raw_bytes8_11);
    out.extend_from_slice(&payload_len.to_be_bytes());
    out.extend_from_slice(&payload);
    Ok(out)
}

pub fn encode_win32_file(blocks: &[SecondBlock]) -> Result<Vec<u8>, CodecError> {
    let mut out = vec![0u8; 4];
    for block in blocks {
        out.extend_from_slice(&encode_win32_block(block)?);
    }
    Ok(out)
}

pub fn detect_format(prefix: &[u8], pivot: CenturyPivot) -> Result<WinFormat, CodecError> {
    if prefix.len() >= 11 && prefix[0..4] == [0, 0, 0, 0] {
        let bcd7: [u8; 7] = [
            prefix[4], prefix[5], prefix[6], prefix[7], prefix[8], prefix[9], prefix[10],
        ];
        if WinCalendarTime::decode_bcd7(&bcd7, 0).is_ok() {
            return Ok(WinFormat::Win32);
        }
    }
    if prefix.len() >= 10 {
        let sz = u32::from_be_bytes([prefix[0], prefix[1], prefix[2], prefix[3]]);
        if sz >= 10 {
            let bcd6: [u8; 6] = [
                prefix[4], prefix[5], prefix[6], prefix[7], prefix[8], prefix[9],
            ];
            if WinCalendarTime::decode_bcd6(&bcd6, pivot).is_ok() {
                return Ok(WinFormat::Win1);
            }
        }
    }
    Err(CodecError::InvalidHeader(
        "input is neither WIN1 nor WIN32".to_string(),
    ))
}

pub struct WinStreamReader<R: Read> {
    reader: R,
    options: DecodeOptions,
    format: Option<WinFormat>,
    pending_byte: Option<u8>,
    eof: bool,
}

impl<R: Read> WinStreamReader<R> {
    pub fn new(reader: R, options: DecodeOptions) -> Self {
        Self {
            reader,
            options,
            format: None,
            pending_byte: None,
            eof: false,
        }
    }

    pub fn detected_format(&self) -> Option<WinFormat> {
        self.format
    }

    fn read_up_to_buffered(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        let mut start = 0usize;
        if let Some(byte) = self.pending_byte.take() {
            buf[0] = byte;
            start = 1;
        }
        let read = read_up_to(&mut self.reader, &mut buf[start..])?;
        Ok(start + read)
    }

    pub fn next_event(&mut self) -> Result<Option<StreamEvent>, CodecError> {
        if self.eof {
            return Ok(None);
        }
        let fmt = match self.format {
            Some(f) => f,
            None => {
                let mut lead = [0u8; 11];
                let n = read_up_to(&mut self.reader, &mut lead)?;
                if n == 0 {
                    self.eof = true;
                    return Ok(None);
                }
                if n < 10 {
                    return Err(CodecError::Truncated {
                        expected: 10,
                        actual: n,
                    });
                }
                let fmt = detect_format(&lead[..n], self.options.century_pivot)?;
                self.format = Some(fmt);
                return match fmt {
                    WinFormat::Win1 => {
                        let block_size =
                            u32::from_be_bytes([lead[0], lead[1], lead[2], lead[3]]) as usize;
                        if block_size < 10 {
                            return Err(CodecError::InvalidHeader(format!(
                                "WIN1 block size {block_size} < 10"
                            )));
                        }
                        if block_size > MAX_STREAM_BLOCK_BYTES {
                            return Err(CodecError::InvalidHeader(format!(
                                "WIN1 block size {block_size} exceeds limit {MAX_STREAM_BLOCK_BYTES}"
                            )));
                        }
                        let mut block = Vec::with_capacity(block_size.min(STREAM_READ_CHUNK_BYTES));
                        if block_size < n {
                            // Keep the 11th lookahead byte when the first block is an empty 10-byte WIN1 block.
                            block.extend_from_slice(&lead[..block_size]);
                            self.pending_byte = Some(lead[block_size]);
                        } else {
                            block.extend_from_slice(&lead[..n]);
                            if block.len() < block_size {
                                read_remaining_chunked(&mut self.reader, &mut block, block_size)?;
                            }
                        }
                        let (ev, _) = decode_win1_file_block(&block, &self.options)?;
                        Ok(Some(ev))
                    }
                    WinFormat::Win32 => {
                        // Bytes [4..11] of lead already hold the 7B BCD; read the remaining 9B of the 16B header.
                        let mut hdr16 = [0u8; 16];
                        if n < 11 {
                            return Err(CodecError::Truncated {
                                expected: 11,
                                actual: n,
                            });
                        }
                        hdr16[..7].copy_from_slice(&lead[4..11]);
                        self.reader.read_exact(&mut hdr16[7..16])?;
                        self.read_win32_with_hdr(hdr16)
                    }
                };
            }
        };

        match fmt {
            WinFormat::Win1 => {
                let mut len_buf = [0u8; 4];
                let n = self.read_up_to_buffered(&mut len_buf)?;
                if n == 0 {
                    self.eof = true;
                    return Ok(None);
                }
                if n < 4 {
                    return Err(CodecError::Truncated {
                        expected: 4,
                        actual: n,
                    });
                }
                let block_size = u32::from_be_bytes(len_buf) as usize;
                if block_size < 10 {
                    return Err(CodecError::InvalidHeader(format!(
                        "WIN1 block size {block_size} < 10"
                    )));
                }
                if block_size > MAX_STREAM_BLOCK_BYTES {
                    return Err(CodecError::InvalidHeader(format!(
                        "WIN1 block size {block_size} exceeds limit {MAX_STREAM_BLOCK_BYTES}"
                    )));
                }
                let mut block = Vec::with_capacity(block_size.min(STREAM_READ_CHUNK_BYTES));
                block.extend_from_slice(&len_buf);
                read_remaining_chunked(&mut self.reader, &mut block, block_size)?;
                let (ev, _) = decode_win1_file_block(&block, &self.options)?;
                Ok(Some(ev))
            }
            WinFormat::Win32 => {
                let mut hdr16 = [0u8; 16];
                let n = read_up_to(&mut self.reader, &mut hdr16)?;
                if n == 0 {
                    self.eof = true;
                    return Ok(None);
                }
                if n < 16 {
                    return Err(CodecError::Truncated {
                        expected: 16,
                        actual: n,
                    });
                }
                self.read_win32_with_hdr(hdr16)
            }
        }
    }

    fn read_win32_with_hdr(&mut self, hdr16: [u8; 16]) -> Result<Option<StreamEvent>, CodecError> {
        let payload_size =
            u32::from_be_bytes([hdr16[12], hdr16[13], hdr16[14], hdr16[15]]) as usize;
        let total = 16usize
            .checked_add(payload_size)
            .filter(|&t| t <= MAX_STREAM_BLOCK_BYTES)
            .ok_or_else(|| {
                CodecError::InvalidHeader(format!(
                    "WIN32 block size {} exceeds limit {MAX_STREAM_BLOCK_BYTES}",
                    16usize.saturating_add(payload_size)
                ))
            })?;
        let mut block = Vec::with_capacity(total.min(STREAM_READ_CHUNK_BYTES));
        block.extend_from_slice(&hdr16);
        read_remaining_chunked(&mut self.reader, &mut block, total)?;
        let (sec, _) = decode_win32_block(&block, &self.options)?;
        Ok(Some(StreamEvent::SecondBlock(sec)))
    }
}

fn read_remaining_chunked<R: Read>(
    reader: &mut R,
    dst: &mut Vec<u8>,
    target_len: usize,
) -> Result<(), CodecError> {
    let mut chunk = [0u8; STREAM_READ_CHUNK_BYTES];
    while dst.len() < target_len {
        let want = (target_len - dst.len()).min(chunk.len());
        match reader.read(&mut chunk[..want]) {
            Ok(0) => {
                return Err(CodecError::Truncated {
                    expected: target_len,
                    actual: dst.len(),
                });
            }
            Ok(n) => dst.extend_from_slice(&chunk[..n]),
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(err.into()),
        }
    }
    Ok(())
}

fn read_up_to<R: Read>(reader: &mut R, buf: &mut [u8]) -> std::io::Result<usize> {
    let mut filled = 0usize;
    while filled < buf.len() {
        match reader.read(&mut buf[filled..]) {
            Ok(0) => break,
            Ok(n) => filled += n,
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(err),
        }
    }
    Ok(filled)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn sample_block(format: WinFormat, ch: u16, samples: Vec<i32>) -> SecondBlock {
        let ss = choose_sample_size(&samples);
        SecondBlock {
            format,
            time: WinCalendarTime {
                year: 2025,
                month: 5,
                day: 1,
                hour: 12,
                minute: 34,
                second: 56,
                subsec_ns: 0,
            },
            raw_byte7: 0,
            raw_bytes8_11: [0; 4],
            channels: vec![ChannelBlock {
                channel_id: ch,
                sample_size: ss,
                sample_rate: samples.len() as u32,
                org_id: (format == WinFormat::Win32).then_some(1),
                net_id: (format == WinFormat::Win32).then_some(2),
                samples,
                minute_packed: false,
            }],
        }
    }

    #[test]
    fn roundtrip_all_sample_size_codes_and_5b_headers() {
        let cases = [
            (0x0100, SampleSizeCode::HalfByte, vec![10, 17, 9, 10, 8]),
            (0x0101, SampleSizeCode::OneByte, vec![0, 127, -1, -129, -2]),
            (0x0102, SampleSizeCode::TwoByte, vec![100, 32_867, -1 + 100]),
            (0x0103, SampleSizeCode::ThreeByte, vec![0, 8_388_607, -1]),
            (
                0x0104,
                SampleSizeCode::FourByteDiff,
                vec![0, 100_000_000, -100_000_000],
            ),
            (
                0x0105,
                SampleSizeCode::FourByteAbs,
                vec![i32::MIN, i32::MAX, i32::MIN, 0, i32::MAX],
            ),
        ];

        for (ch, code, samples) in cases {
            let encoded = encode_channel_block_with_code(ch, &samples, code).expect("encode");
            let (decoded, used) = decode_channel_block(&encoded, &HashSet::new()).expect("decode");
            assert_eq!(used, encoded.len());
            assert_eq!(decoded.sample_size, code);
            assert_eq!(decoded.samples, samples);
        }

        let hi_rate: Vec<i32> = (0..5000).map(|i| i % 100).collect();
        let encoded_5b = encode_channel_block(0x5000, &hi_rate).expect("5B encode");
        assert_ne!(encoded_5b[2] & 0x80, 0);
        let (decoded_5b, used_5b) =
            decode_channel_block(&encoded_5b, &HashSet::new()).expect("5B decode");
        assert_eq!(used_5b, encoded_5b.len());
        assert_eq!(decoded_5b.sample_rate, 5000);
        assert_eq!(decoded_5b.samples, hi_rate);
    }

    #[test]
    fn win32_nonzero_bytes_7_to_11_and_stream_reader() {
        let mut block = sample_block(WinFormat::Win32, 0xABCD, vec![i32::MIN, i32::MAX, 42]);
        block.raw_byte7 = 0x25;
        block.raw_bytes8_11 = [0x01, 0x02, 0x03, 0x04];
        let file_bytes = encode_win32_file(&[block.clone()]).expect("encode win32");

        let opts = DecodeOptions {
            decode_win32_centiseconds: true,
            ..DecodeOptions::default()
        };
        let mut reader = WinStreamReader::new(Cursor::new(file_bytes), opts);
        let ev = reader.next_event().expect("read").expect("some");
        match ev {
            StreamEvent::SecondBlock(sb) => {
                assert_eq!(sb.time.subsec_ns, 250_000_000);
                assert_eq!(sb.raw_bytes8_11, [1, 2, 3, 4]);
                assert_eq!(sb.channels[0].org_id, Some(1));
                assert_eq!(sb.channels[0].net_id, Some(2));
                assert_eq!(sb.channels[0].samples, vec![i32::MIN, i32::MAX, 42]);
            }
            StreamEvent::MonitorPacket { .. } => panic!("unexpected MON"),
        }
        assert!(reader.next_event().expect("eof").is_none());
    }

    #[test]
    fn minute_packed_and_monitor_packet_skip() {
        let minute_samples: Vec<i32> = (0..60).collect();
        let encoded = encode_channel_block(0x0300, &minute_samples).expect("encode");
        let mut minute_set = HashSet::new();
        minute_set.insert(0x0300);
        let (decoded, _) = decode_channel_block(&encoded, &minute_set).expect("decode");
        assert!(decoded.minute_packed);

        // Synthetic MON block: size + 6B BCD + ch 0x0200 + 5 compressed pairs (k=0, 2B each).
        let mut mon = vec![0, 0, 0, 22, 0x25, 0x05, 0x01, 0x00, 0x00, 0x00, 0x02, 0x00];
        for _ in 0..5 {
            mon.extend_from_slice(&[0x00, 0x12]);
        }
        let (ev, used) = decode_win1_file_block(&mon, &DecodeOptions::default()).expect("mon skip");
        assert_eq!(used, 22);
        assert!(matches!(
            ev,
            StreamEvent::MonitorPacket { byte_len: 22, .. }
        ));
    }

    #[test]
    fn mon_payload_needs_complete_channel_blocks_and_nothing_else() {
        // Channel number, then one interval of each width (2, 3, 5, 7 bytes) and one more.
        let mut block = vec![0xAB, 0xCD];
        for (code, len) in [(0u8, 2), (1, 3), (2, 5), (3, 7), (0, 2)] {
            let mut interval = vec![0xFF; len];
            interval[0] = 0xFC | code;
            block.extend(interval);
        }
        assert!(is_mon_payload(&block));
        assert!(is_mon_payload(&block.repeat(3)));
        assert!(!is_mon_payload(&[]));
        for cut in 1..block.len() {
            assert!(!is_mon_payload(&block[..cut]), "cut at {cut}");
        }
        for extra in 1..=3 {
            let mut long = block.clone();
            long.resize(block.len() + extra, 0);
            assert!(!is_mon_payload(&long), "{extra} trailing bytes");
        }
    }

    #[test]
    fn corrupt_inputs_return_err_without_panic() {
        let opts = DecodeOptions::default();
        assert!(decode_win1_second_block(&[], &opts).is_err());
        assert!(decode_win1_file_block(&[0, 0, 0, 5, 0, 0], &opts).is_err());
        assert!(parse_channel_header(&[0x01, 0x02, 0x60, 0x10]).is_err());
        assert!(parse_channel_header(&[0x01, 0x02, 0x00, 0x00]).is_err());
        assert!(decode_win32_block(&[0x20, 0x25, 0x05, 0x01], &opts).is_err());
    }

    #[test]
    fn stream_reader_handles_empty_first_win1_block_and_huge_corrupt_len() {
        let empty_first = SecondBlock {
            format: WinFormat::Win1,
            time: WinCalendarTime {
                year: 2025,
                month: 5,
                day: 1,
                hour: 12,
                minute: 0,
                second: 0,
                subsec_ns: 0,
            },
            raw_byte7: 0,
            raw_bytes8_11: [0; 4],
            channels: Vec::new(),
        };
        let second = sample_block(WinFormat::Win1, 0x0100, vec![10, 11, 12]);
        let mut bytes = encode_win1_file_block(&empty_first).expect("empty");
        assert_eq!(bytes.len(), 10);
        bytes.extend_from_slice(&encode_win1_file_block(&second).expect("second"));

        let mut reader = WinStreamReader::new(Cursor::new(bytes), DecodeOptions::default());
        let first_ev = reader.next_event().expect("ev1").expect("some1");
        assert!(matches!(first_ev, StreamEvent::SecondBlock(ref sb) if sb.channels.is_empty()));
        let second_ev = reader.next_event().expect("ev2").expect("some2");
        match second_ev {
            StreamEvent::SecondBlock(sb) => assert_eq!(sb.channels[0].samples, vec![10, 11, 12]),
            StreamEvent::MonitorPacket { .. } => panic!("unexpected MON"),
        }
        assert!(reader.next_event().expect("eof").is_none());

        // Huge corrupt length must fail with InvalidHeader before attempting huge allocation.
        let huge = [
            0xFF, 0xFF, 0xFF, 0xFF, 0x25, 0x05, 0x01, 0x00, 0x00, 0x00, 0x00,
        ];
        let mut huge_reader = WinStreamReader::new(Cursor::new(huge), DecodeOptions::default());
        assert!(matches!(
            huge_reader.next_event(),
            Err(CodecError::InvalidHeader(_))
        ));
    }
}
