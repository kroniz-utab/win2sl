use std::fs;
use std::path::PathBuf;

use crust_mseed::{DecodedSamples, SourceId, detect_record_len, parse_record};
use tempfile::tempdir;
use win2sl_codec::{
    ChannelBlock, ChannelTable, DecodeOptions, SampleSizeCode, SecondBlock, TzOffset,
    WinCalendarTime, WinFormat, encode_win1_file_block, encode_win32_file,
};
use win2sl_export::{
    ConvertOptions, InputSource, InspectOptions, SdsConfig, StationXmlOptions,
    export_inputs_to_sds, export_reader_to_sds, export_reader_to_writer, export_sources_to_writer,
    infer_sample_rates_from_files, inspect_files, sds_path, write_stationxml,
};

fn build_block(
    format: WinFormat,
    time: WinCalendarTime,
    channel_id: u16,
    samples: Vec<i32>,
) -> SecondBlock {
    SecondBlock {
        format,
        time,
        raw_byte7: 0,
        raw_bytes8_11: [0; 4],
        channels: vec![ChannelBlock {
            channel_id,
            sample_size: SampleSizeCode::FourByteAbs,
            sample_rate: samples.len() as u32,
            org_id: (format == WinFormat::Win32).then_some(1),
            net_id: (format == WinFormat::Win32).then_some(2),
            samples,
            minute_packed: false,
        }],
    }
}

#[test]
fn end_to_end_win_to_sds_with_jst_utc_midnight_split_and_append_dedup() {
    let dir = tempdir().expect("tempdir");
    let in_dir = dir.path().join("inputs");
    let sds_dir = dir.path().join("sds");
    fs::create_dir_all(&in_dir).expect("mkdir");

    let ch_bytes = b"5A11 1 0 N.KTBR U 4 21 175 m/s 0.5 0.62 0 2e-6 12.25 47.5 312 0 0\n";
    let table = ChannelTable::parse_ch_bytes(ch_bytes).expect("ch");

    // 2025-05-02 08:59:58..09:00:01 JST == 2025-05-01 23:59:58..2025-05-02 00:00:01 UTC.
    let mut f1_bytes = Vec::new();
    for sec in [58u8, 59u8] {
        let sb = build_block(
            WinFormat::Win1,
            WinCalendarTime {
                year: 2025,
                month: 5,
                day: 2,
                hour: 8,
                minute: 59,
                second: sec,
                subsec_ns: 0,
            },
            0x5A11,
            (0..100).map(|i| i + i32::from(sec)).collect(),
        );
        f1_bytes.extend_from_slice(&encode_win1_file_block(&sb).expect("enc1"));
    }
    let f2_bytes = encode_win32_file(&[
        build_block(
            WinFormat::Win32,
            WinCalendarTime {
                year: 2025,
                month: 5,
                day: 2,
                hour: 9,
                minute: 0,
                second: 0,
                subsec_ns: 0,
            },
            0x5A11,
            vec![1000; 100],
        ),
        build_block(
            WinFormat::Win32,
            WinCalendarTime {
                year: 2025,
                month: 5,
                day: 2,
                hour: 9,
                minute: 0,
                second: 1,
                subsec_ns: 0,
            },
            0x5A11,
            vec![2000; 100],
        ),
    ])
    .expect("enc2");

    let f1 = in_dir.join("01_before_midnight.cnt");
    let f2 = in_dir.join("02_after_midnight.cnt");
    fs::write(&f1, f1_bytes).expect("write f1");
    fs::write(&f2, f2_bytes).expect("write f2");

    let mut conv_opts = ConvertOptions {
        tz_offset: TzOffset::JST,
        ..ConvertOptions::default()
    };
    conv_opts
        .mapping_options
        .net_map
        .insert("N".to_string(), "JP".to_string());

    let inputs = vec![in_dir.clone()];
    let sum1 =
        export_inputs_to_sds(&inputs, &table, SdsConfig::new(&sds_dir), &conv_opts).expect("sds1");
    assert_eq!(sum1.blocks_decoded, 4);
    assert!(sum1.records_written >= 2);
    assert_eq!(sum1.records_skipped_duplicate, 0);

    let sid = SourceId::from_nslc("JP", "KTBR", "", "EHZ").expect("sid");
    let day121 = sds_path(&sds_dir, &sid, 2025, 121);
    let day122 = sds_path(&sds_dir, &sid, 2025, 122);
    assert!(day121.exists());
    assert!(day122.exists());

    // Re-running identical inputs in Append mode skips every record.
    let sum2 =
        export_inputs_to_sds(&inputs, &table, SdsConfig::new(&sds_dir), &conv_opts).expect("sds2");
    assert_eq!(sum2.records_written, 0);
    assert_eq!(sum2.records_skipped_duplicate, sum1.records_written);

    // Inspect reports both files and mixed format warning.
    let mut inspect_opts = InspectOptions {
        tz_offset: TzOffset::JST,
        ..InspectOptions::default()
    };
    inspect_opts.mapping_options = conv_opts.mapping_options.clone();
    let report = inspect_files(&inputs, Some(&table), &inspect_opts).expect("inspect");
    assert_eq!(report.block_count, 4);
    assert_eq!(report.channels.len(), 1);
    assert_eq!(report.channels[0].sample_count, 400);
    assert!(report.warnings.iter().any(|w| w.contains("mixed WIN")));

    // Export as miniSEED v3 via InputSource.
    let v3_opts = ConvertOptions {
        mseed_version: 3,
        record_len: 4096,
        sort_time: true,
        ..conv_opts
    };
    let mut v3_buf = Vec::new();
    let sum_v3 = export_sources_to_writer(
        &[InputSource::Directory(in_dir)],
        &table,
        &v3_opts,
        &mut v3_buf,
    )
    .expect("v3");
    assert!(sum_v3.records_written >= 1);
    let (ver, reclen) = detect_record_len(&v3_buf).expect("detect v3");
    assert_eq!(ver, 3);
    let parsed_v3 = parse_record(&v3_buf[..reclen]).expect("parse v3");
    assert_eq!(parsed_v3.header.format_version, 3);
    assert!(matches!(
        parsed_v3.decode_samples().expect("decode v3"),
        DecodedSamples::I32(v) if v.len() == 400
    ));
}

#[test]
fn stationxml_supports_accelerometer_eri_extra_column_and_epochs() {
    let dir = tempdir().expect("tempdir");
    let ch_bytes = b"\
1001 1 0 0 ACC1 U 0 24 10.0 m/s/s 0.02 0.7 0 1e-6 35.0 139.0 100 0 0 --start=2020-01-01T00:00:00 --end=2020-12-31T23:59:59
1001 1 0 0 ACC1 U 0 24 12.0 m/s/s 0.02 0.7 0 1e-6 35.0 139.0 100 0 0 --start=2021-01-01T00:00:00
";
    let table = ChannelTable::parse_ch_bytes(ch_bytes).expect("parse");

    let sb = build_block(
        WinFormat::Win1,
        WinCalendarTime {
            year: 2021,
            month: 2,
            day: 1,
            hour: 0,
            minute: 0,
            second: 0,
            subsec_ns: 0,
        },
        0x1001,
        vec![0; 100],
    );
    let win_file: PathBuf = dir.path().join("acc.cnt");
    fs::write(&win_file, encode_win1_file_block(&sb).expect("enc")).expect("write");

    let rates =
        infer_sample_rates_from_files(&[win_file], &DecodeOptions::default()).expect("infer");
    let mut xml_opts = StationXmlOptions {
        inferred_sample_rates: rates,
        ..StationXmlOptions::default()
    };
    xml_opts.mapping_options.default_network = "JP".to_string();

    let mut out = Vec::new();
    let warnings = write_stationxml(&table, &xml_opts, &mut out).expect("xml");
    assert!(warnings.is_empty(), "unexpected warnings: {warnings:?}");
    let xml = String::from_utf8(out).expect("utf8");
    assert!(xml.contains("M/S**2"));
    assert!(!xml.contains("m/s/s"));
    assert!(!xml.contains("M/S/S"));
    assert!(xml.contains("<Channel code=\"HNZ\" locationCode=\"\" startDate=\"2020-01-01T00:00:00Z\" endDate=\"2020-12-31T23:59:59Z\">"));
    assert!(
        xml.contains("<Channel code=\"HNZ\" locationCode=\"\" startDate=\"2021-01-01T00:00:00Z\">")
    );
    assert!(!xml.contains("<Zero "));
}

#[test]
fn leap_second_sds_split_sort_time_and_truncated_rate_inference() {
    use std::io::Cursor;

    let dir = tempdir().expect("tempdir");
    let sds_dir = dir.path().join("sds");
    let table = ChannelTable::parse_win2sl_map_bytes(b"0100 JP.LEAP..HHZ\n").expect("map");
    let sid = SourceId::from_nslc("JP", "LEAP", "", "HHZ").expect("sid");

    let t_59 = WinCalendarTime {
        year: 2016,
        month: 12,
        day: 31,
        hour: 23,
        minute: 59,
        second: 59,
        subsec_ns: 0,
    };
    let t_60 = WinCalendarTime { second: 60, ..t_59 };
    let t_00 = WinCalendarTime {
        year: 2017,
        month: 1,
        day: 1,
        hour: 0,
        minute: 0,
        second: 0,
        subsec_ns: 0,
    };

    let mut stream = Vec::new();
    for (cal, val) in [(t_59, 10), (t_60, 20), (t_00, 30)] {
        let sb = build_block(WinFormat::Win1, cal, 0x0100, vec![val; 20]);
        stream.extend_from_slice(&encode_win1_file_block(&sb).expect("enc"));
    }

    let summary1 = export_reader_to_sds(
        Cursor::new(&stream),
        &table,
        SdsConfig::new(&sds_dir),
        &ConvertOptions::default(),
    )
    .expect("sds1");
    assert_eq!(summary1.blocks_decoded, 3);
    assert_eq!(summary1.records_written, 3);

    // Idempotent Append re-run must skip all 3 records across 2016.366 and 2017.001.
    let summary2 = export_reader_to_sds(
        Cursor::new(&stream),
        &table,
        SdsConfig::new(&sds_dir),
        &ConvertOptions::default(),
    )
    .expect("sds2");
    assert_eq!(summary2.records_written, 0);
    assert_eq!(summary2.records_skipped_duplicate, 3);

    let decode_samples_from_file = |path: PathBuf| -> Vec<i32> {
        let bytes = fs::read(path).expect("read sds");
        let mut pos = 0usize;
        let mut out = Vec::new();
        while pos < bytes.len() {
            let (_, rlen) = detect_record_len(&bytes[pos..]).expect("rlen");
            let parsed = parse_record(&bytes[pos..pos + rlen]).expect("parse");
            if let DecodedSamples::I32(v) = parsed.decode_samples().expect("decode") {
                out.extend(v);
            }
            pos += rlen;
        }
        out
    };

    let mut exp_366 = vec![10; 20];
    exp_366.extend(vec![20; 20]);
    assert_eq!(
        decode_samples_from_file(sds_path(&sds_dir, &sid, 2016, 366)),
        exp_366
    );
    assert_eq!(
        decode_samples_from_file(sds_path(&sds_dir, &sid, 2017, 1)),
        vec![30; 20]
    );

    // --sort-time output preserves exact chronological order: 23:59:59, 23:59:60, 00:00:00.
    let mut sorted_bytes = Vec::new();
    let sort_opts = ConvertOptions {
        sort_time: true,
        ..ConvertOptions::default()
    };
    export_reader_to_writer(Cursor::new(&stream), &table, &sort_opts, &mut sorted_bytes)
        .expect("sorted");
    let mut pos = 0usize;
    let mut sorted_vals = Vec::new();
    while pos < sorted_bytes.len() {
        let (_, rlen) = detect_record_len(&sorted_bytes[pos..]).expect("rlen");
        let parsed = parse_record(&sorted_bytes[pos..pos + rlen]).expect("parse");
        if let DecodedSamples::I32(v) = parsed.decode_samples().expect("decode") {
            sorted_vals.push(v[0]);
        }
        pos += rlen;
    }
    assert_eq!(sorted_vals, vec![10, 20, 30]);

    // infer_sample_rates_from_files tolerates trailing truncated bytes.
    let mut trunc_stream = stream.clone();
    trunc_stream.extend_from_slice(&[0x00, 0x00, 0x00, 0x40, 0x16]);
    let trunc_path = dir.path().join("trunc.cnt");
    fs::write(&trunc_path, &trunc_stream).expect("write trunc");
    let inferred =
        infer_sample_rates_from_files(&[trunc_path], &DecodeOptions::default()).expect("infer");
    assert_eq!(inferred.get(&0x0100).copied(), Some(20.0));
}
