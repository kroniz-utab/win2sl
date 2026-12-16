use crust_mseed::{Encoding, MseedError, NsTime, PackOptions, SampleSlice, SourceId, pack_records};

use crate::error::ExportError;

pub(crate) fn validate_mseed_params(
    mseed_version: u8,
    record_len: usize,
) -> Result<(), ExportError> {
    match mseed_version {
        2 => {
            if !(128..=1_048_576).contains(&record_len) || !record_len.is_power_of_two() {
                return Err(ExportError::InvalidConfig(format!(
                    "miniSEED v2 record_len {record_len} must be a power of two in 128..=1048576"
                )));
            }
        }
        3 => {
            if !(40..=10_485_760).contains(&record_len) {
                return Err(ExportError::InvalidConfig(format!(
                    "miniSEED v3 record_len {record_len} must be in 40..=10485760"
                )));
            }
        }
        _ => {
            return Err(ExportError::InvalidConfig(format!(
                "unsupported miniSEED version {mseed_version}: expected 2 or 3"
            )));
        }
    }
    Ok(())
}

/// Pack integer samples with `Steim2 -> Steim1 -> Int32` per-segment fallback on compression overflow.
pub fn pack_samples_with_fallback(
    source_id: &SourceId,
    start_time: NsTime,
    sample_rate_hz: f64,
    samples: &[i32],
    mseed_version: u8,
    record_len: usize,
    seq_num: u32,
) -> Result<Vec<Vec<u8>>, ExportError> {
    validate_mseed_params(mseed_version, record_len)?;
    if !sample_rate_hz.is_finite() || sample_rate_hz <= 0.0 {
        return Err(ExportError::InvalidConfig(format!(
            "invalid sample rate {sample_rate_hz}: expected finite > 0"
        )));
    }
    if samples.is_empty() {
        return Ok(Vec::new());
    }

    let mut opts = PackOptions::new(source_id.clone(), start_time, sample_rate_hz);
    opts.record_len = record_len;
    opts.pub_version = mseed_version;
    opts.flush = true;
    opts.sequence_number = format_seq(seq_num);

    let mut last_err = None;
    for encoding in [Encoding::Steim2, Encoding::Steim1, Encoding::Int32] {
        opts.encoding = encoding;
        match pack_records(mseed_version, &opts, SampleSlice::I32(samples)) {
            Ok((mut records, _)) => {
                if mseed_version == 2 {
                    for (idx, rec) in records.iter_mut().enumerate() {
                        if rec.len() >= 6 {
                            let seq = seq_num.wrapping_add(idx as u32);
                            rec[..6].copy_from_slice(&format_seq(seq));
                        }
                    }
                }
                return Ok(records);
            }
            Err(
                err @ (MseedError::InvalidSteimCompression(_) | MseedError::BufferTooSmall { .. }),
            ) if encoding != Encoding::Int32 => {
                last_err = Some(err);
            }
            Err(err) => return Err(ExportError::Mseed(err)),
        }
    }

    Err(ExportError::Mseed(last_err.unwrap_or_else(|| {
        MseedError::InvalidSteimCompression("all sample encodings failed".to_string())
    })))
}

fn format_seq(seq_num: u32) -> [u8; 6] {
    let val = seq_num % 1_000_000;
    let s = format!("{val:06}");
    let b = s.as_bytes();
    [b[0], b[1], b[2], b[3], b[4], b[5]]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crust_mseed::{DecodedSamples, parse_record};

    #[test]
    fn falls_back_from_steim2_on_large_step_c5_counts() {
        let sid = SourceId::from_nslc("JP", "TEST", "", "HHZ").expect("sid");
        let t0 = NsTime::from_ymd_hms_ns(2025, 5, 1, 0, 0, 0, 0).expect("t0");
        let samples = vec![i32::MIN, i32::MAX, i32::MIN, 0, 42];
        let recs = pack_samples_with_fallback(&sid, t0, 100.0, &samples, 2, 512, 1).expect("pack");
        assert_eq!(recs.len(), 1);
        let parsed = parse_record(&recs[0]).expect("parse");
        assert_ne!(parsed.header.encoding, Encoding::Steim2);
        assert_eq!(
            parsed.decode_samples().expect("decode"),
            DecodedSamples::I32(samples)
        );
    }

    #[test]
    fn increments_v2_sequence_numbers_across_multiple_records() {
        let sid = SourceId::from_nslc("JP", "TEST", "", "HHZ").expect("sid");
        let t0 = NsTime::from_ymd_hms_ns(2025, 5, 1, 0, 0, 0, 0).expect("t0");
        let samples: Vec<i32> = (0..1200).map(|i| (i * 13) % 500).collect();
        let recs = pack_samples_with_fallback(&sid, t0, 100.0, &samples, 2, 512, 7).expect("pack");
        assert!(recs.len() > 1);
        for (i, rec) in recs.iter().enumerate() {
            let parsed = parse_record(rec).expect("parse");
            let expected = format!("{:06}", 7 + i);
            assert_eq!(
                &parsed.header.v2.expect("v2").sequence_number,
                expected.as_bytes()
            );
        }
    }

    #[test]
    fn tiny_v3_record_len_falls_back_to_int32_on_buffer_too_small() {
        let sid = SourceId::from_nslc("JP", "TEST", "", "HHZ").expect("sid");
        let t0 = NsTime::from_ymd_hms_ns(2025, 5, 1, 0, 0, 0, 0).expect("t0");
        let samples = vec![10, 20, 30, 40];
        let recs = pack_samples_with_fallback(&sid, t0, 10.0, &samples, 3, 80, 1).expect("pack v3");
        assert_eq!(recs.len(), 1);
        let parsed = parse_record(&recs[0]).expect("parse v3");
        assert_eq!(parsed.header.encoding, Encoding::Int32);
        assert_eq!(
            parsed.decode_samples().expect("decode"),
            DecodedSamples::I32(samples)
        );
    }
}
