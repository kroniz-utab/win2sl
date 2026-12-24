use std::net::SocketAddr;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crust_mseed::{DecodedSamples, Encoding, parse_record};
use tokio::net::UdpSocket;
use tokio::sync::{mpsc, watch};
use tokio::time::timeout;
use win2sl_codec::udp::{
    ChannelRequestPacket, encode_merged_udp, encode_unmerged_udp, parse_req_packet,
};
use win2sl_codec::win::{
    ChannelBlock, SecondBlock, WinFormat, choose_sample_size, encode_win1_second_block,
};
use win2sl_codec::{ChannelTable, TzOffset, WinCalendarTime};
use win2sl_ingest::{
    ChannelTableHandle, IngestConfig, IngestEngine, IngestFrame, PackedRecord, bind_udp_socket,
};

fn loopback_config() -> IngestConfig {
    IngestConfig {
        bind_addr: SocketAddr::from(([127, 0, 0, 1], 0)),
        jitter_secs: 0,
        max_flush_latency_secs: 1,
        resend_delay_secs: 0,
        ..Default::default()
    }
}

fn make_second_block(unix_secs: i64, channel_id: u16, samples: Vec<i32>) -> Vec<u8> {
    let time = WinCalendarTime::from_unix_nanos(unix_secs * 1_000_000_000, TzOffset::UTC)
        .expect("calendar time");
    let ss = choose_sample_size(&samples);
    let blk = SecondBlock {
        format: WinFormat::Win1,
        time,
        raw_byte7: 0,
        raw_bytes8_11: [0; 4],
        channels: vec![ChannelBlock {
            channel_id,
            sample_size: ss,
            sample_rate: samples.len() as u32,
            org_id: None,
            net_id: None,
            samples,
            minute_packed: false,
        }],
    };
    encode_win1_second_block(&blk).expect("encode second block")
}

async fn drain_frames(rx: &mut mpsc::Receiver<IngestFrame>) -> Vec<IngestFrame> {
    let mut frames = Vec::new();
    while let Some(frame) = timeout(Duration::from_secs(5), rx.recv())
        .await
        .expect("recv frame timeout")
    {
        frames.push(frame);
    }
    frames
}

fn collect_samples_by_station(frames: &[IngestFrame], station_id: &str) -> Vec<i32> {
    let mut out = Vec::new();
    for frame in frames {
        if let IngestFrame::Packed(PackedRecord {
            station_id: sid,
            bytes,
            ..
        }) = frame
            && sid == station_id
        {
            let parsed = parse_record(bytes).expect("parse mseed");
            if let DecodedSamples::I32(vals) = parsed.decode_samples().expect("decode mseed") {
                out.extend(vals);
            }
        }
    }
    out
}

#[tokio::test]
async fn loopback_packet_variants_and_logger_mode() {
    let table = ChannelTable::parse_win2sl_map_bytes(b"0100 JP.STA1.00.EHZ EHZ\n").expect("map");

    // Verify accept_logger=false rejects 0xA1 and 0xA8 frames.
    let mut cfg_no_logger = loopback_config();
    cfg_no_logger.accept_logger = false;
    let sock1 = bind_udp_socket(&cfg_no_logger).expect("bind");
    let addr1 = sock1.local_addr().expect("addr");
    let (shutdown_tx1, shutdown_rx1) = watch::channel(false);
    let (mut rx1, metrics1, join1) = IngestEngine::spawn_with_socket(
        cfg_no_logger,
        sock1,
        ChannelTableHandle::new(table.clone()),
        shutdown_rx1,
    )
    .expect("spawn");

    let sender1 = UdpSocket::bind("127.0.0.1:0").await.expect("sender");
    let sec_a1 = make_second_block(1_700_000_000, 0x0100, vec![10, 11, 12]);
    let mut logger_a1 = vec![1, 1, 0xA1];
    logger_a1.extend_from_slice(&sec_a1);
    sender1.send_to(&logger_a1, addr1).await.expect("send a1");
    sender1
        .send_to(&[2, 2, 0xA8, 1, 2, 3], addr1)
        .await
        .expect("send a8");

    tokio::time::sleep(Duration::from_millis(50)).await;
    shutdown_tx1.send(true).expect("shutdown");
    let frames1 = drain_frames(&mut rx1).await;
    join1.await.expect("join").expect("ok");
    assert!(frames1.is_empty());
    assert_eq!(metrics1.snapshot().decode_errors, 2);

    // Verify accept_logger=true handles <0xA0, 0xA0 merged, 0xFF, 0xA1/0xA2, and 0xA8/0xA9.
    let mut cfg = loopback_config();
    cfg.accept_logger = true;
    let sock = bind_udp_socket(&cfg).expect("bind");
    let addr = sock.local_addr().expect("addr");
    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let (mut rx, metrics, join) =
        IngestEngine::spawn_with_socket(cfg, sock, ChannelTableHandle::new(table), shutdown_rx)
            .expect("spawn");

    let sender = UdpSocket::bind("127.0.0.1:0").await.expect("sender");
    let b0 = make_second_block(1_700_000_000, 0x0100, vec![1; 10]);
    let b1 = make_second_block(1_700_000_001, 0x0100, vec![2; 10]);
    let b2 = make_second_block(1_700_000_002, 0x0100, vec![3; 10]);
    let b3 = make_second_block(1_700_000_003, 0x0100, vec![4; 10]);
    let b4 = make_second_block(1_700_000_004, 0x0100, vec![5; 10]);

    sender
        .send_to(&encode_unmerged_udp(10, 10, &b0), addr)
        .await
        .expect("send unmerged");
    sender
        .send_to(
            &encode_merged_udp(11, 11, &[&b1, &b2]).expect("merged"),
            addr,
        )
        .await
        .expect("send merged");
    sender
        .send_to(&[12, 12, 0xFF], addr)
        .await
        .expect("send keepalive");

    let mut pkt_a1 = vec![13, 13, 0xA1];
    pkt_a1.extend_from_slice(&b3);
    sender.send_to(&pkt_a1, addr).await.expect("send a1");

    let mut pkt_a2 = vec![14, 14, 0xA2];
    pkt_a2.extend_from_slice(&b4);
    sender.send_to(&pkt_a2, addr).await.expect("send a2");

    sender
        .send_to(&[15, 15, 0xA8, 0xAA], addr)
        .await
        .expect("send a8");
    sender
        .send_to(&[16, 16, 0xA9, 0xBB], addr)
        .await
        .expect("send a9");

    tokio::time::sleep(Duration::from_millis(80)).await;
    shutdown_tx.send(true).expect("shutdown");
    let frames = drain_frames(&mut rx).await;
    join.await.expect("join").expect("ok");

    let mut expected = Vec::new();
    for v in 1..=5 {
        expected.extend([v; 10]);
    }
    assert_eq!(collect_samples_by_station(&frames, "JP.STA1"), expected);

    let snap = metrics.snapshot();
    assert_eq!(snap.packets_received, 7);
    assert_eq!(snap.keepalives, 1);
    assert_eq!(snap.logger_control_skipped, 2);
    assert_eq!(snap.decode_errors, 0);
}

#[tokio::test]
async fn loopback_wraparound_resend_and_duplicate_suppression() {
    let table = ChannelTable::parse_win2sl_map_bytes(b"0100 JP.STA1.00.EHZ EHZ\n").expect("map");
    let mut cfg = loopback_config();
    cfg.resend_delay_secs = 0;
    let sock = bind_udp_socket(&cfg).expect("bind");
    let addr = sock.local_addr().expect("addr");
    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let (mut rx, metrics, join) =
        IngestEngine::spawn_with_socket(cfg, sock, ChannelTableHandle::new(table), shutdown_rx)
            .expect("spawn");

    let sender = UdpSocket::bind("127.0.0.1:0").await.expect("sender");
    let s254 = make_second_block(1_700_000_000, 0x0100, vec![10; 10]);
    let s255 = make_second_block(1_700_000_001, 0x0100, vec![20; 10]);
    let s0 = make_second_block(1_700_000_002, 0x0100, vec![30; 10]);
    let s1 = make_second_block(1_700_000_003, 0x0100, vec![40; 10]);

    sender
        .send_to(&encode_unmerged_udp(254, 254, &s254), addr)
        .await
        .expect("send 254");
    // Skip 255 and 0, jump to 1 across u8 wraparound.
    sender
        .send_to(&encode_unmerged_udp(1, 1, &s1), addr)
        .await
        .expect("send 1");

    let mut requested = Vec::new();
    let mut buf = [0u8; 64];
    for _ in 0..2 {
        let (n, _) = timeout(Duration::from_secs(2), sender.recv_from(&mut buf))
            .await
            .expect("resend timeout")
            .expect("recv");
        assert_eq!(n, 1);
        requested.push(buf[0]);
    }
    assert_eq!(requested, vec![255, 0]);

    // Retransmit 255 and 0, then send a duplicate resend of 255 and a duplicate second for 1.
    sender
        .send_to(&encode_unmerged_udp(2, 255, &s255), addr)
        .await
        .expect("resend 255");
    sender
        .send_to(&encode_unmerged_udp(3, 0, &s0), addr)
        .await
        .expect("resend 0");
    sender
        .send_to(&encode_unmerged_udp(4, 255, &s255), addr)
        .await
        .expect("dup resend 255");
    sender
        .send_to(&encode_unmerged_udp(5, 5, &s1), addr)
        .await
        .expect("dup second");

    tokio::time::sleep(Duration::from_millis(60)).await;
    shutdown_tx.send(true).expect("shutdown");
    let frames = drain_frames(&mut rx).await;
    join.await.expect("join").expect("ok");

    let snap = metrics.snapshot();
    assert_eq!(snap.resends_requested, 2);
    assert_eq!(snap.duplicate_resends, 1);
    assert_eq!(snap.duplicate_seconds, 1);
    assert!(!frames.is_empty());
}

/// Sender addresses can be forged, so nobody may get more requests than the datagrams sent in
/// their name.
#[tokio::test]
async fn loopback_never_sends_more_resend_requests_than_datagrams_received() {
    let cfg = loopback_config();
    let sock = bind_udp_socket(&cfg).expect("bind");
    let dst = sock.local_addr().expect("addr");
    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let table = ChannelTableHandle::new(ChannelTable::default());
    let (_rx, _metrics, join) =
        IngestEngine::spawn_with_socket(cfg, sock, table, shutdown_rx).expect("spawn");

    let sender = UdpSocket::bind("127.0.0.1:0").await.expect("sender");
    let mut buf = [0u8; 8];
    let mut requests = 0;
    for i in 0..20u8 {
        // A keepalive that skips 62 packet numbers.
        let pkt_no = i.wrapping_mul(63);
        sender
            .send_to(&[pkt_no, pkt_no, 0xFF], dst)
            .await
            .expect("send");
        while timeout(Duration::from_millis(50), sender.recv_from(&mut buf))
            .await
            .is_ok()
        {
            requests += 1;
        }
    }
    assert!(requests > 0, "gaps were not requested at all");
    assert!(requests <= 20, "{requests} requests for 20 datagrams");
    shutdown_tx.send(true).expect("shutdown");
    join.await.expect("join").expect("ok");
}

#[tokio::test]
async fn loopback_req_splits_above_512_channels() {
    let target = UdpSocket::bind("127.0.0.1:0").await.expect("target");
    let target_addr = target.local_addr().expect("target addr");

    let mut cfg = loopback_config();
    cfg.request_host = Some(target_addr);
    cfg.request_channels = Some((0..600).collect());

    let sock = bind_udp_socket(&cfg).expect("bind");
    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let (_rx, _metrics, join) = IngestEngine::spawn_with_socket(
        cfg,
        sock,
        ChannelTableHandle::new(ChannelTable::default()),
        shutdown_rx,
    )
    .expect("spawn");

    let mut packets = Vec::new();
    let mut buf = [0u8; 2048];
    for _ in 0..2 {
        let (n, _) = timeout(Duration::from_secs(2), target.recv_from(&mut buf))
            .await
            .expect("req timeout")
            .expect("recv");
        packets.push(parse_req_packet(&buf[..n]).expect("parse req"));
    }

    assert_eq!(
        packets[0],
        ChannelRequestPacket {
            seq: 1,
            n_seq: 2,
            channels: (0..512).collect(),
        }
    );
    assert_eq!(
        packets[1],
        ChannelRequestPacket {
            seq: 2,
            n_seq: 2,
            channels: (512..600).collect(),
        }
    );

    shutdown_tx.send(true).expect("shutdown");
    join.await.expect("join").expect("ok");
}

#[tokio::test]
async fn loopback_5000hz_5b_header_and_c5_steim1_fallback() {
    let table =
        ChannelTable::parse_win2sl_map_bytes(b"5000 JP.HI5K.00.EHZ EHZ\n0105 JP.C5ST.00.HHZ HHZ\n")
            .expect("map");
    let cfg = loopback_config();
    let sock = bind_udp_socket(&cfg).expect("bind");
    let addr = sock.local_addr().expect("addr");
    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let (mut rx, _metrics, join) =
        IngestEngine::spawn_with_socket(cfg, sock, ChannelTableHandle::new(table), shutdown_rx)
            .expect("spawn");

    let sender = UdpSocket::bind("127.0.0.1:0").await.expect("sender");
    let hi_samples: Vec<i32> = (0..5000).map(|i| (i % 50) - 25).collect();
    let hi_blk = make_second_block(1_700_000_000, 0x5000, hi_samples.clone());
    assert_ne!(hi_blk[8] & 0x80, 0);
    sender
        .send_to(&encode_unmerged_udp(1, 1, &hi_blk), addr)
        .await
        .expect("send 5000hz");

    let c5_pattern = [i32::MIN, i32::MAX, i32::MIN, 0, i32::MAX];
    let c5_samples: Vec<i32> = (0..20).map(|i| c5_pattern[i % c5_pattern.len()]).collect();
    let c5_blk = make_second_block(1_700_000_000, 0x0105, c5_samples.clone());
    sender
        .send_to(&encode_unmerged_udp(2, 2, &c5_blk), addr)
        .await
        .expect("send c5");

    tokio::time::sleep(Duration::from_millis(80)).await;
    shutdown_tx.send(true).expect("shutdown");
    let frames = drain_frames(&mut rx).await;
    join.await.expect("join").expect("ok");

    assert_eq!(collect_samples_by_station(&frames, "JP.HI5K"), hi_samples);
    assert_eq!(collect_samples_by_station(&frames, "JP.C5ST"), c5_samples);
    let c5_rec = frames
        .iter()
        .find_map(|f| match f {
            IngestFrame::Packed(r) if r.station_id == "JP.C5ST" => Some(r),
            _ => None,
        })
        .expect("c5 packed record");
    assert_eq!(
        parse_record(&c5_rec.bytes).expect("parse").header.encoding,
        Encoding::Steim1
    );
}

#[tokio::test]
async fn loopback_out_of_order_jitter_and_hotswap_and_raw_mode() {
    let initial = ChannelTable::parse_win2sl_map_bytes(b"0100 XX.STA1..EHZ EHZ\n").expect("map1");
    let updated = ChannelTable::parse_win2sl_map_bytes(b"0100 JP.STA2.00.HHZ HHZ\n").expect("map2");
    let handle = ChannelTableHandle::new(initial);

    let mut cfg = loopback_config();
    cfg.jitter_secs = 1;
    let sock = bind_udp_socket(&cfg).expect("bind");
    let addr = sock.local_addr().expect("addr");
    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let (mut rx, metrics, join) =
        IngestEngine::spawn_with_socket(cfg, sock, handle.clone(), shutdown_rx).expect("spawn");

    let sender = UdpSocket::bind("127.0.0.1:0").await.expect("sender");
    let b0 = make_second_block(1_700_000_000, 0x0100, vec![100; 10]);
    let b1 = make_second_block(1_700_000_001, 0x0100, vec![200; 10]);
    let b2 = make_second_block(1_700_000_002, 0x0100, vec![300; 10]);

    // Send out of order within the 1s jitter window.
    sender
        .send_to(&encode_unmerged_udp(1, 1, &b2), addr)
        .await
        .expect("send b2");
    sender
        .send_to(&encode_unmerged_udp(2, 2, &b0), addr)
        .await
        .expect("send b0");
    sender
        .send_to(&encode_unmerged_udp(3, 3, &b1), addr)
        .await
        .expect("send b1");

    // Wait for 1s jitter + 1s max flush latency to emit pre-swap record.
    let first_frame = timeout(Duration::from_secs(5), rx.recv())
        .await
        .expect("first timeout")
        .expect("first frame");
    let IngestFrame::Packed(first_rec) = first_frame else {
        panic!("expected PackedRecord");
    };
    assert_eq!(first_rec.station_id, "XX.STA1");
    assert_eq!(first_rec.source_id.as_urn(), "FDSN:XX_STA1__E_H_Z");
    let mut expected_pre = vec![100; 10];
    expected_pre.extend([200; 10]);
    expected_pre.extend([300; 10]);
    let decoded_pre = match parse_record(&first_rec.bytes)
        .expect("parse")
        .decode_samples()
        .expect("decode")
    {
        DecodedSamples::I32(v) => v,
        other => panic!("unexpected: {other:?}"),
    };
    assert_eq!(decoded_pre, expected_pre);

    // Hot-swap ChannelTable mid-stream and send another second.
    handle.update(updated);
    let b3 = make_second_block(1_700_000_003, 0x0100, vec![400; 10]);
    sender
        .send_to(&encode_unmerged_udp(4, 4, &b3), addr)
        .await
        .expect("send b3");

    // Unmapped channel increments unmapped_channels.
    let unmapped = make_second_block(1_700_000_003, 0x9999, vec![1; 5]);
    sender
        .send_to(&encode_unmerged_udp(5, 5, &unmapped), addr)
        .await
        .expect("send unmapped");

    tokio::time::sleep(Duration::from_millis(80)).await;
    shutdown_tx.send(true).expect("shutdown");
    let rest = drain_frames(&mut rx).await;
    join.await.expect("join").expect("ok");

    assert_eq!(rest.len(), 1);
    let IngestFrame::Packed(post_rec) = &rest[0] else {
        panic!("expected PackedRecord");
    };
    assert_eq!(post_rec.station_id, "JP.STA2");
    assert_eq!(post_rec.source_id.as_urn(), "FDSN:JP_STA2_00_H_H_Z");
    assert_eq!(metrics.snapshot().unmapped_channels, 1);
}

#[tokio::test]
async fn loopback_raw_mode_no_pno_and_ts_window_drops() {
    let table = ChannelTable::parse_win2sl_map_bytes(b"0100 JP.RAW1.00.EHZ EHZ\n").expect("map");
    let mut cfg = loopback_config();
    cfg.no_pno = true;
    cfg.emit_raw_seconds = true;
    cfg.ts_past_limit_secs = Some(30);
    cfg.ts_future_limit_secs = Some(30);

    let sock = bind_udp_socket(&cfg).expect("bind");
    let addr = sock.local_addr().expect("addr");
    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let (mut rx, metrics, join) =
        IngestEngine::spawn_with_socket(cfg, sock, ChannelTableHandle::new(table), shutdown_rx)
            .expect("spawn");

    let sender = UdpSocket::bind("127.0.0.1:0").await.expect("sender");
    let now_secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock")
        .as_secs() as i64;

    let stale = make_second_block(now_secs - 120, 0x0100, vec![9; 5]);
    let valid = make_second_block(now_secs, 0x0100, vec![1, 2, 3, 4, 5]);
    sender.send_to(&stale, addr).await.expect("send stale");
    sender.send_to(&valid, addr).await.expect("send valid");

    let frame = timeout(Duration::from_secs(2), rx.recv())
        .await
        .expect("raw timeout")
        .expect("raw frame");
    shutdown_tx.send(true).expect("shutdown");
    join.await.expect("join").expect("ok");

    match frame {
        IngestFrame::Raw(raw) => {
            assert_eq!(raw.channel_id, 0x0100);
            assert_eq!(raw.station, "RAW1");
            assert_eq!(raw.channel, "EHZ");
            assert_eq!(raw.samples, vec![1, 2, 3, 4, 5]);
        }
        other => panic!("expected RawSecond, got {other:?}"),
    }
    assert_eq!(metrics.snapshot().ts_window_drops, 1);
}

#[tokio::test]
async fn loopback_spawn_binds_and_emits_wildcard_req() {
    let target = UdpSocket::bind("127.0.0.1:0").await.expect("target");
    let target_addr = target.local_addr().expect("target addr");

    let cfg = IngestConfig {
        bind_addr: SocketAddr::from(([127, 0, 0, 1], 0)),
        request_host: Some(target_addr),
        request_channels: None,
        ..Default::default()
    };

    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let (_rx, _metrics, join) = IngestEngine::spawn(
        cfg,
        ChannelTableHandle::new(ChannelTable::default()),
        shutdown_rx,
    )
    .expect("spawn");

    let mut buf = [0u8; 64];
    let (n, _) = timeout(Duration::from_secs(2), target.recv_from(&mut buf))
        .await
        .expect("req timeout")
        .expect("recv");
    assert_eq!(
        parse_req_packet(&buf[..n]).expect("parse wildcard req"),
        ChannelRequestPacket {
            seq: 0,
            n_seq: 0,
            channels: vec![],
        }
    );

    shutdown_tx.send(true).expect("shutdown");
    join.await.expect("join").expect("ok");
}

#[tokio::test]
async fn loopback_preserves_leap_second_skips_mon_and_isolates_bad_station() {
    let table = ChannelTable::parse_win2sl_map_bytes(b"0100 JP.OKSTA..HHZ\n0101 JP.LONGSTA..HHZ\n")
        .expect("map");
    let cfg = IngestConfig {
        ts_all_accept: true,
        ..loopback_config()
    };
    let socket = bind_udp_socket(&cfg).expect("bind");
    let addr = socket.local_addr().expect("addr");

    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let (mut rx, metrics, join) =
        IngestEngine::spawn_with_socket(cfg, socket, ChannelTableHandle::new(table), shutdown_rx)
            .expect("spawn");

    let sender = UdpSocket::bind("127.0.0.1:0").await.expect("sender");
    let encode_cal = |cal: WinCalendarTime, ch_id: u16, sample: i32| {
        let samples = vec![sample; 20];
        let ss = choose_sample_size(&samples);
        let blk = SecondBlock {
            format: WinFormat::Win1,
            time: cal,
            raw_byte7: 0,
            raw_bytes8_11: [0; 4],
            channels: vec![ChannelBlock {
                channel_id: ch_id,
                sample_size: ss,
                sample_rate: 20,
                org_id: None,
                net_id: None,
                samples,
                minute_packed: false,
            }],
        };
        encode_win1_second_block(&blk).expect("enc")
    };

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

    let p1 = encode_unmerged_udp(1, 1, &encode_cal(t_59, 0x0100, 11));
    let p2 = encode_unmerged_udp(2, 2, &encode_cal(t_60, 0x0100, 22));
    let p3 = encode_unmerged_udp(3, 3, &encode_cal(t_00, 0x0100, 33));
    let p_bad = encode_unmerged_udp(4, 4, &encode_cal(t_00, 0x0101, 99));
    // Synthetic MON packet inside unmerged UDP frame: pkt_no=5 + 6B BCD + ch 0x0200 + 5 MON pairs.
    let mut mon_block = vec![0x16, 0x12, 0x31, 0x23, 0x59, 0x59, 0x02, 0x00];
    for _ in 0..5 {
        mon_block.extend_from_slice(&[0x00, 0x12]);
    }
    let p_mon = encode_unmerged_udp(5, 5, &mon_block);

    for pkt in [&p1, &p2, &p3, &p_bad, &p_mon] {
        sender.send_to(pkt, addr).await.expect("send");
    }

    tokio::time::sleep(Duration::from_millis(100)).await;
    shutdown_tx.send(true).expect("shutdown");
    join.await.expect("join").expect("ok");

    let frames = drain_frames(&mut rx).await;
    let ok_samples = collect_samples_by_station(&frames, "JP.OKSTA");
    let mut expected = vec![11; 20];
    expected.extend(vec![22; 20]);
    expected.extend(vec![33; 20]);
    assert_eq!(ok_samples, expected);

    let snap = metrics.snapshot();
    assert_eq!(snap.monitor_packets_skipped, 1);
    assert!(snap.decode_errors >= 1);
}

#[tokio::test]
async fn loopback_raw_mode_emits_gap_and_flush_without_leap_false_gap() {
    let table = ChannelTable::parse_win2sl_map_bytes(b"0100 JP.RAW1..EHZ\n").expect("map");
    let cfg = IngestConfig {
        emit_raw_seconds: true,
        ts_all_accept: true,
        ..loopback_config()
    };
    let socket = bind_udp_socket(&cfg).expect("bind");
    let addr = socket.local_addr().expect("addr");

    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let (mut rx, _metrics, join) =
        IngestEngine::spawn_with_socket(cfg, socket, ChannelTableHandle::new(table), shutdown_rx)
            .expect("spawn");

    let sender = UdpSocket::bind("127.0.0.1:0").await.expect("sender");
    let encode_cal = |cal: WinCalendarTime, sample: i32| {
        let samples = vec![sample; 10];
        let ss = choose_sample_size(&samples);
        encode_win1_second_block(&SecondBlock {
            format: WinFormat::Win1,
            time: cal,
            raw_byte7: 0,
            raw_bytes8_11: [0; 4],
            channels: vec![ChannelBlock {
                channel_id: 0x0100,
                sample_size: ss,
                sample_rate: 10,
                org_id: None,
                net_id: None,
                samples,
                minute_packed: false,
            }],
        })
        .expect("enc")
    };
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
    let t_03 = WinCalendarTime { second: 3, ..t_00 };

    for (seq, cal, val) in [(1, t_59, 1), (2, t_60, 2), (3, t_00, 3), (4, t_03, 4)] {
        sender
            .send_to(&encode_unmerged_udp(seq, seq, &encode_cal(cal, val)), addr)
            .await
            .expect("send");
    }

    tokio::time::sleep(Duration::from_millis(100)).await;
    shutdown_tx.send(true).expect("shutdown");
    join.await.expect("join").expect("ok");

    let frames = drain_frames(&mut rx).await;
    assert_eq!(frames.len(), 6, "frames: {frames:?}");
    assert!(matches!(frames[0], IngestFrame::Raw(ref r) if r.samples == vec![1; 10]));
    assert!(matches!(frames[1], IngestFrame::Raw(ref r) if r.samples == vec![2; 10]));
    assert!(matches!(frames[2], IngestFrame::Raw(ref r) if r.samples == vec![3; 10]));
    assert!(matches!(frames[3], IngestFrame::RawGap(ref g) if g.gap_ns == 2_000_000_000));
    assert!(matches!(frames[4], IngestFrame::Raw(ref r) if r.samples == vec![4; 10]));
    assert!(matches!(frames[5], IngestFrame::RawFlush(ref f) if f.channel_id == 0x0100));
}

/// Payloads carry no packet numbers and may exceed the size of a UDP datagram.
#[tokio::test]
async fn payloads_without_udp_framing_are_ingested_until_the_sender_is_dropped() {
    let table = ChannelTable::parse_win2sl_map_bytes(b"0100 JP.RAW1.00.EHZ EHZ\n").expect("map");
    let (payload_tx, payloads) = mpsc::channel(8);
    let (_shutdown_tx, shutdown_rx) = watch::channel(false);
    let (mut rx, metrics, join) = IngestEngine::spawn_with_payloads(
        loopback_config(),
        payloads,
        ChannelTableHandle::new(table),
        shutdown_rx,
    )
    .expect("spawn");

    let now_secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock")
        .as_secs() as i64;
    // Other channels of the same second come first, so the mapped one sits past 64 KiB.
    let wide: Vec<i32> = (0..4000).map(|i| (i % 2) << 30).collect();
    let mut large = make_second_block(now_secs, 0x0200, wide.clone());
    for id in 0x0201..0x0206 {
        large.extend_from_slice(&make_second_block(now_secs, id, wide.clone())[6..]);
    }
    large.extend_from_slice(&make_second_block(now_secs, 0x0100, vec![1, 2, 3])[6..]);
    assert!(large.len() > 65_536);
    payload_tx.send(large).await.expect("large");
    // What raw2mq -j publishes is not WIN.
    payload_tx
        .send(br#"{"t":[25,4,13],"n":1}"#.to_vec())
        .await
        .expect("json");
    let next = make_second_block(now_secs + 1, 0x0100, vec![4, 5, 6]);
    payload_tx.send(next.clone()).await.expect("next");
    payload_tx.send(next).await.expect("redelivered");
    drop(payload_tx);

    let frames = drain_frames(&mut rx).await;
    join.await.expect("join").expect("ok");
    assert_eq!(
        collect_samples_by_station(&frames, "JP.RAW1"),
        vec![1, 2, 3, 4, 5, 6]
    );
    let m = metrics.snapshot();
    assert_eq!((m.packets_received, m.decode_errors), (4, 1));
    assert_eq!(m.resends_requested, 0);
}
