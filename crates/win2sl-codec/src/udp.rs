use crate::error::CodecError;

pub const MAX_REQ_CHANNELS_PER_PACKET: usize = 512;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChannelRequestPacket {
    pub seq: u16,
    pub n_seq: u16,
    pub channels: Vec<u16>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UdpFrame<'a> {
    ResendRequest {
        packet_no: u8,
    },
    ChannelRequest(ChannelRequestPacket),
    KeepAlive {
        pkt_no: u8,
        orig_pkt_no: u8,
    },
    Waveform {
        pkt_no: u8,
        orig_pkt_no: u8,
        blocks: Vec<&'a [u8]>,
    },
    LoggerControl {
        pkt_no: u8,
        orig_pkt_no: u8,
        type_id: u8,
        payload: &'a [u8],
    },
}

pub fn parse_udp_packet<'a>(
    buf: &'a [u8],
    accept_logger: bool,
    no_pno: bool,
) -> Result<UdpFrame<'a>, CodecError> {
    if buf.is_empty() {
        return Err(CodecError::Truncated {
            expected: 1,
            actual: 0,
        });
    }
    if buf.len() == 1 {
        return Ok(UdpFrame::ResendRequest { packet_no: buf[0] });
    }
    if buf.len() >= 8 && &buf[0..4] == b"REQ\0" {
        return Ok(UdpFrame::ChannelRequest(parse_req_packet(buf)?));
    }
    if no_pno {
        if buf.len() < 6 {
            return Err(CodecError::Truncated {
                expected: 6,
                actual: buf.len(),
            });
        }
        return Ok(UdpFrame::Waveform {
            pkt_no: 0,
            orig_pkt_no: 0,
            blocks: vec![buf],
        });
    }
    if buf.len() < 3 {
        return Err(CodecError::Truncated {
            expected: 3,
            actual: buf.len(),
        });
    }

    let pkt_no = buf[0];
    let orig_pkt_no = buf[1];
    let marker = buf[2];

    if marker == 0xFF {
        return Ok(UdpFrame::KeepAlive {
            pkt_no,
            orig_pkt_no,
        });
    }
    if marker == 0xA0 {
        let mut blocks = Vec::new();
        let mut pos = 3usize;
        while pos < buf.len() {
            if pos + 2 > buf.len() {
                return Err(CodecError::Truncated {
                    expected: pos + 2,
                    actual: buf.len(),
                });
            }
            let sz = usize::from(u16::from_be_bytes([buf[pos], buf[pos + 1]]));
            if sz < 8 || pos + sz > buf.len() {
                return Err(CodecError::InvalidFrame(format!(
                    "merged sub-block size {sz} invalid at offset {pos}"
                )));
            }
            blocks.push(&buf[pos + 2..pos + sz]);
            pos += sz;
        }
        if blocks.is_empty() {
            return Err(CodecError::InvalidFrame(
                "0xA0 merged frame contains zero sub-blocks".to_string(),
            ));
        }
        return Ok(UdpFrame::Waveform {
            pkt_no,
            orig_pkt_no,
            blocks,
        });
    }
    if marker >= 0xA1 {
        if !accept_logger {
            return Err(CodecError::InvalidFrame(format!(
                "logger packet 0x{marker:02X} rejected without accept_logger"
            )));
        }
        // Strip the logger type ID byte (0xA1/0xA2) before decoding BCD waveform payload.
        if marker == 0xA1 || marker == 0xA2 {
            if buf.len() < 9 {
                return Err(CodecError::Truncated {
                    expected: 9,
                    actual: buf.len(),
                });
            }
            return Ok(UdpFrame::Waveform {
                pkt_no,
                orig_pkt_no,
                blocks: vec![&buf[3..]],
            });
        }
        return Ok(UdpFrame::LoggerControl {
            pkt_no,
            orig_pkt_no,
            type_id: marker,
            payload: &buf[3..],
        });
    }

    if buf.len() < 8 {
        return Err(CodecError::Truncated {
            expected: 8,
            actual: buf.len(),
        });
    }
    Ok(UdpFrame::Waveform {
        pkt_no,
        orig_pkt_no,
        blocks: vec![&buf[2..]],
    })
}

pub fn encode_unmerged_udp(pkt_no: u8, orig_pkt_no: u8, second_block: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(2 + second_block.len());
    out.push(pkt_no);
    out.push(orig_pkt_no);
    out.extend_from_slice(second_block);
    out
}

pub fn encode_merged_udp(
    pkt_no: u8,
    orig_pkt_no: u8,
    second_blocks: &[&[u8]],
) -> Result<Vec<u8>, CodecError> {
    let mut out = vec![pkt_no, orig_pkt_no, 0xA0];
    for block in second_blocks {
        let sz = u16::try_from(2 + block.len())
            .map_err(|_| CodecError::InvalidFrame("merged sub-block exceeds u16".to_string()))?;
        if sz < 8 {
            return Err(CodecError::InvalidFrame(
                "sub-block shorter than 6B".to_string(),
            ));
        }
        out.extend_from_slice(&sz.to_be_bytes());
        out.extend_from_slice(block);
    }
    Ok(out)
}

pub fn parse_req_packet(buf: &[u8]) -> Result<ChannelRequestPacket, CodecError> {
    if buf.len() < 8 {
        return Err(CodecError::Truncated {
            expected: 8,
            actual: buf.len(),
        });
    }
    if &buf[0..4] != b"REQ\0" {
        return Err(CodecError::InvalidFrame(
            "missing REQ\\0 header".to_string(),
        ));
    }
    let seq = u16::from_be_bytes([buf[4], buf[5]]);
    let n_seq = u16::from_be_bytes([buf[6], buf[7]]);
    let ch_bytes = &buf[8..];
    if !ch_bytes.len().is_multiple_of(2) {
        return Err(CodecError::InvalidFrame(
            "REQ channel list has odd byte count".to_string(),
        ));
    }
    let mut channels = Vec::with_capacity(ch_bytes.len() / 2);
    for pair in ch_bytes.as_chunks::<2>().0 {
        channels.push(u16::from_be_bytes(*pair));
    }
    Ok(ChannelRequestPacket {
        seq,
        n_seq,
        channels,
    })
}

pub fn encode_req_packets(channels: Option<&[u16]>) -> Vec<Vec<u8>> {
    match channels {
        None => vec![build_req_wire(0, 0, &[])],
        Some([]) => vec![build_req_wire(1, 1, &[])],
        Some(list) => {
            let n_seq = list.len().div_ceil(MAX_REQ_CHANNELS_PER_PACKET) as u16;
            list.chunks(MAX_REQ_CHANNELS_PER_PACKET)
                .enumerate()
                .map(|(i, chunk)| build_req_wire((i + 1) as u16, n_seq, chunk))
                .collect()
        }
    }
}

fn build_req_wire(seq: u16, n_seq: u16, channels: &[u16]) -> Vec<u8> {
    let mut out = Vec::with_capacity(8 + channels.len() * 2);
    out.extend_from_slice(b"REQ\0");
    out.extend_from_slice(&seq.to_be_bytes());
    out.extend_from_slice(&n_seq.to_be_bytes());
    for &ch in channels {
        out.extend_from_slice(&ch.to_be_bytes());
    }
    out
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResendBitmap {
    quadrants: [u64; 4],
    last_pkt_no: Option<u8>,
}

impl Default for ResendBitmap {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PacketSequenceOutcome {
    pub is_duplicate_resend: bool,
    pub missing: Vec<u8>,
}

impl ResendBitmap {
    pub const fn new() -> Self {
        Self {
            quadrants: [0; 4],
            last_pkt_no: None,
        }
    }

    pub const fn is_seen(&self, pkt_no: u8) -> bool {
        let q = (pkt_no >> 6) as usize;
        let bit = pkt_no & 0x3f;
        ((self.quadrants[q] >> bit) & 1) != 0
    }

    const fn mark_seen(&mut self, pkt_no: u8) {
        let q = (pkt_no >> 6) as usize;
        let bit = pkt_no & 0x3f;
        self.quadrants[q] |= 1u64 << bit;
    }

    pub fn observe(&mut self, pkt_no: u8, orig_pkt_no: u8) -> PacketSequenceOutcome {
        let is_duplicate_resend = pkt_no != orig_pkt_no && self.is_seen(orig_pkt_no);
        // Clear opposite quadrant ahead of wraparound so old sequence flags expire.
        let opposite = (((pkt_no >> 6) + 2) & 3) as usize;
        self.quadrants[opposite] = 0;
        self.mark_seen(pkt_no);
        self.mark_seen(orig_pkt_no);

        let mut missing = Vec::new();
        if pkt_no == orig_pkt_no {
            match self.last_pkt_no {
                None => self.last_pkt_no = Some(pkt_no),
                Some(prev) => {
                    let delta = pkt_no.wrapping_sub(prev);
                    // Ignore late out-of-order arrivals behind prev so last_pkt_no stays monotonic.
                    if delta != 0 && delta < 192 {
                        if delta > 1 && delta < 64 {
                            for step in 1..delta {
                                let candidate = prev.wrapping_add(step);
                                if !self.is_seen(candidate) {
                                    missing.push(candidate);
                                }
                            }
                        }
                        self.last_pkt_no = Some(pkt_no);
                    }
                }
            }
        }
        PacketSequenceOutcome {
            is_duplicate_resend,
            missing,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dispatch_unmerged_merged_keepalive_and_logger_frames() {
        let unmerged = encode_unmerged_udp(5, 5, &[0x25, 0x05, 0x01, 0, 0, 0, 0x01, 0x02]);
        assert!(matches!(
            parse_udp_packet(&unmerged, false, false),
            Ok(UdpFrame::Waveform { blocks, .. }) if blocks.len() == 1
        ));

        let b1 = [0x25, 0x05, 0x01, 0, 0, 0, 1, 2];
        let b2 = [0x25, 0x05, 0x01, 0, 0, 1, 3, 4];
        let merged = encode_merged_udp(7, 7, &[&b1, &b2]).expect("merged");
        assert!(matches!(
            parse_udp_packet(&merged, false, false),
            Ok(UdpFrame::Waveform { blocks, .. }) if blocks == vec![&b1[..], &b2[..]]
        ));

        assert!(matches!(
            parse_udp_packet(&[10, 10, 0xFF], false, false),
            Ok(UdpFrame::KeepAlive { .. })
        ));

        let logger_wave = [11, 11, 0xA1, 0x25, 0x05, 0x01, 0, 0, 0, 0x01];
        assert!(parse_udp_packet(&logger_wave, false, false).is_err());
        assert!(matches!(
            parse_udp_packet(&logger_wave, true, false),
            Ok(UdpFrame::Waveform { blocks, .. }) if blocks[0].len() == 7 && blocks[0][0] == 0x25
        ));

        let logger_ctrl = [12, 12, 0xA8, 1, 2, 3];
        assert!(matches!(
            parse_udp_packet(&logger_ctrl, true, false),
            Ok(UdpFrame::LoggerControl { type_id: 0xA8, .. })
        ));
    }

    #[test]
    fn req_packet_splits_above_512_channels() {
        assert_eq!(
            parse_req_packet(&encode_req_packets(None)[0]).expect("all"),
            ChannelRequestPacket {
                seq: 0,
                n_seq: 0,
                channels: vec![],
            }
        );
        let chs: Vec<u16> = (0..600).collect();
        let pkts = encode_req_packets(Some(&chs));
        assert_eq!(pkts.len(), 2);
        let p1 = parse_req_packet(&pkts[0]).expect("p1");
        let p2 = parse_req_packet(&pkts[1]).expect("p2");
        assert_eq!((p1.seq, p1.n_seq, p1.channels.len()), (1, 2, 512));
        assert_eq!((p2.seq, p2.n_seq, p2.channels.len()), (2, 2, 88));
    }

    #[test]
    fn resend_bitmap_wraparound_and_duplicate_detection() {
        let mut bm = ResendBitmap::new();
        assert!(bm.observe(254, 254).missing.is_empty());
        let outcome = bm.observe(1, 1);
        assert_eq!(outcome.missing, vec![255, 0]);
        assert!(!outcome.is_duplicate_resend);
        let dup = bm.observe(2, 254);
        assert!(dup.is_duplicate_resend);
    }

    #[test]
    fn resend_bitmap_out_of_order_does_not_regress_last_pkt_no() {
        let mut bm = ResendBitmap::new();
        assert!(bm.observe(10, 10).missing.is_empty());
        assert_eq!(bm.observe(12, 12).missing, vec![11]);
        // Late packet 11 must not pull last_pkt_no back to 11.
        assert!(bm.observe(11, 11).missing.is_empty());
        assert!(bm.observe(13, 13).missing.is_empty());
    }
}
