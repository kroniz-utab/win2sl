use std::collections::HashMap;
use std::io;
use std::net::{Ipv4Addr, SocketAddr};
use std::ops::ControlFlow;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crust_mseed::{NsTime, SourceId};
use tokio::net::UdpSocket;
use tokio::sync::{mpsc, watch};
use tokio::task::JoinHandle;
use win2sl_codec::udp::{UdpFrame, encode_req_packets, parse_udp_packet};
use win2sl_codec::win::{DecodeOptions, decode_win1_second_block, is_mon_payload};
use win2sl_codec::{ChannelTable, WinCalendarTime};

use crate::config::IngestConfig;
use crate::error::IngestError;
use crate::jitter::{InsertOutcome, JitterBuffer, ReadySecond};
use crate::metrics::IngestMetrics;
use crate::packer::{ContiguousPacker, IngestFrame, RawFlush, RawGap, RawSecond};
use crate::receiver::{HostTracker, bind_udp_socket, check_timestamp_window};

pub type EngineHandles = (
    mpsc::Receiver<IngestFrame>,
    Arc<IngestMetrics>,
    JoinHandle<Result<(), IngestError>>,
);

#[derive(Debug, Clone)]
pub struct ChannelTableHandle {
    tx: watch::Sender<Arc<ChannelTable>>,
}

impl ChannelTableHandle {
    pub fn new(initial: ChannelTable) -> Self {
        let (tx, _) = watch::channel(Arc::new(initial));
        Self { tx }
    }

    pub fn update(&self, next: ChannelTable) {
        let _ = self.tx.send(Arc::new(next));
    }

    pub fn current(&self) -> Arc<ChannelTable> {
        self.tx.borrow().clone()
    }

    pub fn subscribe(&self) -> watch::Receiver<Arc<ChannelTable>> {
        self.tx.subscribe()
    }
}

pub struct IngestEngine;

impl IngestEngine {
    pub fn spawn(
        config: IngestConfig,
        table_handle: ChannelTableHandle,
        shutdown_rx: watch::Receiver<bool>,
    ) -> Result<EngineHandles, IngestError> {
        config.validate()?;
        let socket = bind_udp_socket(&config)?;
        Self::spawn_with_socket(config, socket, table_handle, shutdown_rx)
    }

    pub fn spawn_with_socket(
        config: IngestConfig,
        socket: UdpSocket,
        table_handle: ChannelTableHandle,
        shutdown_rx: watch::Receiver<bool>,
    ) -> Result<EngineHandles, IngestError> {
        Self::spawn_with_source(config, Source::Udp(socket), table_handle, shutdown_rx)
    }

    /// Ingest WIN1 second blocks (`[BCD time][channel blocks]`, as `raw2mq` publishes over MQTT)
    /// that arrive without UDP framing, so there are no packet numbers and no resends.
    ///
    /// The engine flushes and ends once every payload sender is dropped.
    pub fn spawn_with_payloads(
        mut config: IngestConfig,
        payloads: mpsc::Receiver<Vec<u8>>,
        table_handle: ChannelTableHandle,
        shutdown_rx: watch::Receiver<bool>,
    ) -> Result<EngineHandles, IngestError> {
        config.no_pno = true;
        config.request_host = None;
        Self::spawn_with_source(
            config,
            Source::Payloads(payloads),
            table_handle,
            shutdown_rx,
        )
    }

    fn spawn_with_source(
        config: IngestConfig,
        source: Source,
        table_handle: ChannelTableHandle,
        shutdown_rx: watch::Receiver<bool>,
    ) -> Result<EngineHandles, IngestError> {
        config.validate()?;
        let (tx, rx) = mpsc::channel(config.channel_capacity);
        let metrics = Arc::new(IngestMetrics::new());
        let table_rx = table_handle.subscribe();
        let join = tokio::spawn(run_loop(
            config,
            source,
            table_rx,
            shutdown_rx,
            tx,
            Arc::clone(&metrics),
        ));
        Ok((rx, metrics, join))
    }
}

enum Source {
    Udp(UdpSocket),
    Payloads(mpsc::Receiver<Vec<u8>>),
}

impl Source {
    /// Stands in for the sender address of a payload, which has none.
    const NO_PEER: SocketAddr = SocketAddr::new(std::net::IpAddr::V4(Ipv4Addr::UNSPECIFIED), 0);

    /// Receive one datagram or payload into `buf`. `None` means no more will come. Cancel safe.
    async fn recv(&mut self, buf: &mut Vec<u8>) -> io::Result<Option<(usize, SocketAddr)>> {
        match self {
            Self::Udp(socket) => socket.recv_from(buf).await.map(Some),
            Self::Payloads(rx) => Ok(rx.recv().await.map(|payload| {
                *buf = payload;
                (buf.len(), Self::NO_PEER)
            })),
        }
    }

    /// Take what is already queued, without waiting.
    fn try_recv(&mut self, buf: &mut Vec<u8>) -> Option<(usize, SocketAddr)> {
        match self {
            Self::Udp(socket) => socket.try_recv_from(buf).ok(),
            Self::Payloads(rx) => {
                *buf = rx.try_recv().ok()?;
                Some((buf.len(), Self::NO_PEER))
            }
        }
    }

    async fn send_to(&self, packet: &[u8], target: SocketAddr) -> io::Result<usize> {
        match self {
            Self::Udp(socket) => socket.send_to(packet, target).await,
            Self::Payloads(_) => Err(io::ErrorKind::Unsupported.into()),
        }
    }
}

struct RawStreamState {
    source_id: SourceId,
    station: String,
    channel: String,
    expected_next_ns: i64,
}

struct PipelineState {
    decode_opts: DecodeOptions,
    hosts: HostTracker,
    jitter: JitterBuffer,
    packer: ContiguousPacker,
    raw_streams: HashMap<u16, RawStreamState>,
    jitter_duration: Duration,
    max_flush_latency: Duration,
    req_packets: Vec<Vec<u8>>,
    next_req_at: Option<Instant>,
}

async fn run_loop(
    config: IngestConfig,
    mut source: Source,
    table_rx: watch::Receiver<Arc<ChannelTable>>,
    mut shutdown_rx: watch::Receiver<bool>,
    tx: mpsc::Sender<IngestFrame>,
    metrics: Arc<IngestMetrics>,
) -> Result<(), IngestError> {
    let mut recv_buf = vec![0u8; 65_536];
    let now = sim_now();
    let req_packets = if config.request_host.is_some() {
        encode_req_packets(config.request_channels.as_deref())
    } else {
        Vec::new()
    };

    let mut state = PipelineState {
        decode_opts: DecodeOptions {
            tz_offset: config.tz_offset,
            century_pivot: config.century_pivot,
            minute_packed_channels: config.minute_packed_channels.clone(),
            decode_win32_centiseconds: false,
            recognize_monitor_packets: true,
        },
        hosts: HostTracker::new(
            config.max_hosts,
            Duration::from_secs(u64::from(config.resend_delay_secs)),
            config.no_resend,
        ),
        jitter: JitterBuffer::new(config.dedup_secs),
        packer: ContiguousPacker::new(config.mseed_version, config.record_len),
        raw_streams: HashMap::new(),
        jitter_duration: Duration::from_secs(config.jitter_secs),
        max_flush_latency: Duration::from_secs(config.max_flush_latency_secs),
        req_packets,
        next_req_at: config.request_host.map(|_| now),
    };

    if let Some(target) = config.request_host {
        send_req_burst(&source, target, &state.req_packets).await;
        state.next_req_at = Some(now + Duration::from_secs(1));
    }

    let mut touched_channels = Vec::with_capacity(64);
    loop {
        if *shutdown_rx.borrow() {
            break;
        }

        let next_wake = next_deadline(&state);
        tokio::select! {
            recv_res = source.recv(&mut recv_buf) => {
                match recv_res {
                    Ok(Some((len, peer))) => {
                        let now = sim_now();
                        process_datagram(
                            &recv_buf[..len],
                            peer,
                            now,
                            &config,
                            &mut state,
                            &metrics,
                            &mut touched_channels,
                        );
                        if flush_due_resends(&source, now, &mut state, &metrics).await.is_break() {
                            break;
                        }
                        let ready = state.jitter.drain_ready_channels(
                            &touched_channels,
                            now,
                            state.jitter_duration,
                        );
                        if emit_ready(
                            &config,
                            &table_rx,
                            &mut state.packer,
                            &mut state.raw_streams,
                            ready,
                            now,
                            &tx,
                            &metrics,
                        )
                        .await
                        .is_break()
                        {
                            return Ok(());
                        }
                    }
                    Ok(None) => break,
                    Err(err) => {
                        tracing::warn!(error = %err, "UDP recv_from error");
                    }
                }
            }
            _ = wait_until(next_wake) => {
                let now = sim_now();
                if let Some(target) = config.request_host
                    && state.next_req_at.is_some_and(|t| now >= t)
                {
                    send_req_burst(&source, target, &state.req_packets).await;
                    state.next_req_at = Some(now + Duration::from_secs(1));
                }
                let _ = flush_due_resends(&source, now, &mut state, &metrics).await;
                let ready = state.jitter.drain_ready(now, state.jitter_duration);
                if emit_ready(
                    &config,
                    &table_rx,
                    &mut state.packer,
                    &mut state.raw_streams,
                    ready,
                    now,
                    &tx,
                    &metrics,
                )
                .await
                .is_break()
                {
                    return Ok(());
                }
                if !config.emit_raw_seconds {
                    let (expired, errs) = state.packer.flush_expired_resilient(now, state.max_flush_latency);
                    for _ in 0..errs {
                        metrics.inc_decode_errors();
                    }
                    if send_packed(expired, &tx, &metrics).await.is_break() {
                        return Ok(());
                    }
                }
            }
            res = shutdown_rx.changed() => {
                if res.is_err() || *shutdown_rx.borrow() {
                    break;
                }
            }
        }
    }

    // Drain what is already queued in the kernel socket buffer or payload channel before final flush.
    let now = sim_now();
    for _ in 0..1024 {
        let Some((len, peer)) = source.try_recv(&mut recv_buf) else {
            break;
        };
        process_datagram(
            &recv_buf[..len],
            peer,
            now,
            &config,
            &mut state,
            &metrics,
            &mut touched_channels,
        );
    }

    let remaining = state.jitter.flush_all();
    if emit_ready(
        &config,
        &table_rx,
        &mut state.packer,
        &mut state.raw_streams,
        remaining,
        now,
        &tx,
        &metrics,
    )
    .await
    .is_break()
    {
        return Ok(());
    }
    if config.emit_raw_seconds {
        let mut active_channels: Vec<u16> = state.raw_streams.keys().copied().collect();
        active_channels.sort_unstable();
        for ch_id in active_channels {
            if let Some(prev) = state.raw_streams.remove(&ch_id) {
                let _ = tx
                    .send(IngestFrame::RawFlush(RawFlush {
                        channel_id: ch_id,
                        source_id: prev.source_id,
                        station: prev.station,
                        channel: prev.channel,
                    }))
                    .await;
            }
        }
    } else {
        let (final_records, errs) = state.packer.flush_all_resilient();
        for _ in 0..errs {
            metrics.inc_decode_errors();
        }
        let _ = send_packed(final_records, &tx, &metrics).await;
    }
    Ok(())
}

fn sim_now() -> Instant {
    // Use tokio::time::Instant so paused-clock tests drive JitterBuffer and flush timers cleanly.
    tokio::time::Instant::now().into_std()
}

async fn wait_until(deadline: Option<Instant>) {
    match deadline {
        Some(t) => tokio::time::sleep_until(tokio::time::Instant::from_std(t)).await,
        None => std::future::pending().await,
    }
}

fn next_deadline(state: &PipelineState) -> Option<Instant> {
    [
        state.jitter.next_deadline(state.jitter_duration),
        state.packer.next_flush_deadline(state.max_flush_latency),
        state.hosts.next_resend_deadline(),
        state.next_req_at,
    ]
    .into_iter()
    .flatten()
    .min()
}

fn process_datagram(
    datagram: &[u8],
    peer: SocketAddr,
    now: Instant,
    config: &IngestConfig,
    state: &mut PipelineState,
    metrics: &IngestMetrics,
    touched_channels: &mut Vec<u16>,
) {
    touched_channels.clear();
    metrics.inc_packets_received();
    let frame = match parse_udp_packet(datagram, config.accept_logger, config.no_pno) {
        Ok(f) => f,
        Err(err) => {
            metrics.inc_decode_errors();
            tracing::debug!(%peer, error = %err, "failed to parse UDP frame");
            return;
        }
    };

    match frame {
        UdpFrame::KeepAlive {
            pkt_no,
            orig_pkt_no,
        } => {
            if !config.no_pno
                && state
                    .hosts
                    .observe(peer, pkt_no, orig_pkt_no, now)
                    .is_duplicate_resend
            {
                metrics.inc_duplicate_resends();
                return;
            }
            metrics.inc_keepalives();
        }
        UdpFrame::LoggerControl {
            pkt_no,
            orig_pkt_no,
            ..
        } => {
            if !config.no_pno
                && state
                    .hosts
                    .observe(peer, pkt_no, orig_pkt_no, now)
                    .is_duplicate_resend
            {
                metrics.inc_duplicate_resends();
                return;
            }
            metrics.inc_logger_control_skipped();
        }
        UdpFrame::Waveform {
            pkt_no,
            orig_pkt_no,
            blocks,
        } => {
            if !config.no_pno
                && state
                    .hosts
                    .observe(peer, pkt_no, orig_pkt_no, now)
                    .is_duplicate_resend
            {
                metrics.inc_duplicate_resends();
                return;
            }
            let now_ns = system_now_ns();
            for block in blocks {
                let sec = match decode_win1_second_block(block, &state.decode_opts) {
                    Ok(s) => s,
                    Err(err) => {
                        if block.len() > 6
                            && is_mon_payload(&block[6..])
                            && WinCalendarTime::decode_bcd6(
                                &[block[0], block[1], block[2], block[3], block[4], block[5]],
                                state.decode_opts.century_pivot,
                            )
                            .is_ok()
                        {
                            metrics.inc_monitor_packets_skipped();
                            continue;
                        }
                        metrics.inc_decode_errors();
                        tracing::debug!(%peer, error = %err, "failed to decode second block");
                        continue;
                    }
                };
                let utc_ns = match sec.time.to_ns_time(config.tz_offset) {
                    Ok(t) => t.as_nanos(),
                    Err(err) => {
                        metrics.inc_decode_errors();
                        tracing::debug!(%peer, error = %err, "invalid block timestamp");
                        continue;
                    }
                };
                if !check_timestamp_window(
                    utc_ns,
                    now_ns,
                    config.ts_past_limit_secs,
                    config.ts_future_limit_secs,
                    config.ts_all_accept,
                ) {
                    metrics.inc_ts_window_drops();
                    continue;
                }
                let is_leap_second = sec.time.second == 60;
                for ch in sec.channels {
                    let ch_id = ch.channel_id;
                    if state.jitter.insert_with_leap(
                        ch_id,
                        utc_ns,
                        is_leap_second,
                        ch.sample_rate,
                        ch.samples,
                        ch.minute_packed,
                        now,
                        metrics,
                    ) == InsertOutcome::Accepted
                    {
                        touched_channels.push(ch_id);
                    }
                }
            }
        }
        UdpFrame::ResendRequest { .. } | UdpFrame::ChannelRequest(_) => {
            tracing::debug!(%peer, "ignoring control request packet on data socket");
        }
    }
}

async fn flush_due_resends(
    source: &Source,
    now: Instant,
    state: &mut PipelineState,
    metrics: &IngestMetrics,
) -> ControlFlow<()> {
    for (target, pkt_no) in state.hosts.pop_due_resends(now) {
        if let Err(err) = source.send_to(&[pkt_no], target).await {
            tracing::warn!(%target, pkt_no, error = %err, "failed to send resend request");
        } else {
            metrics.inc_resends_requested();
        }
    }
    ControlFlow::Continue(())
}

async fn send_req_burst(source: &Source, target: SocketAddr, req_packets: &[Vec<u8>]) {
    for pkt in req_packets {
        if let Err(err) = source.send_to(pkt, target).await {
            tracing::warn!(%target, error = %err, "failed to send REQ keepalive");
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn emit_ready(
    config: &IngestConfig,
    table_rx: &watch::Receiver<Arc<ChannelTable>>,
    packer: &mut ContiguousPacker,
    raw_streams: &mut HashMap<u16, RawStreamState>,
    ready: Vec<ReadySecond>,
    now: Instant,
    tx: &mpsc::Sender<IngestFrame>,
    metrics: &IngestMetrics,
) -> ControlFlow<()> {
    if ready.is_empty() {
        return ControlFlow::Continue(());
    }
    let table = table_rx.borrow().clone();
    for sec in ready {
        let sr_hz = sec.effective_sample_rate_hz();
        let Some(resolved) = table.resolve(
            sec.channel_id,
            sr_hz,
            Some(sec.second_ns),
            &config.mapping_options,
        ) else {
            metrics.inc_unmapped_channels();
            continue;
        };
        if config.emit_raw_seconds {
            let Ok(source_id) = resolved.to_source_id() else {
                metrics.inc_decode_errors();
                continue;
            };
            if let Some(prev) = raw_streams.get(&sec.channel_id) {
                if prev.source_id != source_id {
                    if tx
                        .send(IngestFrame::RawFlush(RawFlush {
                            channel_id: sec.channel_id,
                            source_id: prev.source_id.clone(),
                            station: prev.station.clone(),
                            channel: prev.channel.clone(),
                        }))
                        .await
                        .is_err()
                    {
                        return ControlFlow::Break(());
                    }
                } else {
                    let gap_ns = sec.second_ns.saturating_sub(prev.expected_next_ns);
                    if gap_ns > 1_000_000 {
                        let gap_samples = (((gap_ns as f64) * 1e-9) * sr_hz)
                            .round()
                            .clamp(1.0, i32::MAX as f64)
                            as i32;
                        if tx
                            .send(IngestFrame::RawGap(RawGap {
                                channel_id: sec.channel_id,
                                source_id: source_id.clone(),
                                station: resolved.station.clone(),
                                channel: resolved.channel.clone(),
                                gap_ns,
                                gap_samples,
                            }))
                            .await
                            .is_err()
                        {
                            return ControlFlow::Break(());
                        }
                    }
                }
            }
            let expected_next_ns = if sec.is_leap_second {
                // Keep POSIX 23:59:60 aligned with 00:00:00 so the next second is not treated as a gap.
                sec.second_ns
            } else {
                NsTime(sec.second_ns)
                    .sample_time(sec.samples.len() as i64, sr_hz)
                    .as_nanos()
            };
            raw_streams.insert(
                sec.channel_id,
                RawStreamState {
                    source_id: source_id.clone(),
                    station: resolved.station.clone(),
                    channel: resolved.channel.clone(),
                    expected_next_ns,
                },
            );
            let raw = RawSecond {
                channel_id: sec.channel_id,
                source_id,
                station: resolved.station,
                channel: resolved.channel,
                start_time: NsTime(sec.second_ns),
                sample_rate_hz: sr_hz,
                samples: sec.samples,
            };
            if tx.send(IngestFrame::Raw(raw)).await.is_err() {
                return ControlFlow::Break(());
            }
        } else {
            match packer.push_with_leap(
                sec.channel_id,
                &resolved,
                NsTime(sec.second_ns),
                sec.is_leap_second,
                sr_hz,
                &sec.samples,
                now,
            ) {
                Ok(records) => {
                    if send_packed(records, tx, metrics).await.is_break() {
                        return ControlFlow::Break(());
                    }
                }
                Err(err) => {
                    metrics.inc_decode_errors();
                    tracing::warn!(channel_id = sec.channel_id, error = %err, "failed to pack miniSEED");
                }
            }
        }
    }
    ControlFlow::Continue(())
}

async fn send_packed(
    records: Vec<crate::packer::PackedRecord>,
    tx: &mpsc::Sender<IngestFrame>,
    metrics: &IngestMetrics,
) -> ControlFlow<()> {
    for rec in records {
        metrics.add_records_packed(1);
        if tx.send(IngestFrame::Packed(rec)).await.is_err() {
            return ControlFlow::Break(());
        }
    }
    ControlFlow::Continue(())
}

fn system_now_ns() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_nanos()).unwrap_or(i64::MAX))
}
