use std::sync::atomic::{AtomicU64, Ordering};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct IngestMetricsSnapshot {
    pub packets_received: u64,
    pub keepalives: u64,
    pub logger_control_skipped: u64,
    pub resends_requested: u64,
    pub duplicate_resends: u64,
    pub duplicate_seconds: u64,
    pub late_drops: u64,
    pub unmapped_channels: u64,
    pub records_packed: u64,
    pub monitor_packets_skipped: u64,
    pub decode_errors: u64,
    pub ts_window_drops: u64,
}

#[derive(Debug, Default)]
pub struct IngestMetrics {
    packets_received: AtomicU64,
    keepalives: AtomicU64,
    logger_control_skipped: AtomicU64,
    resends_requested: AtomicU64,
    duplicate_resends: AtomicU64,
    duplicate_seconds: AtomicU64,
    late_drops: AtomicU64,
    unmapped_channels: AtomicU64,
    records_packed: AtomicU64,
    monitor_packets_skipped: AtomicU64,
    decode_errors: AtomicU64,
    ts_window_drops: AtomicU64,
}

impl IngestMetrics {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn snapshot(&self) -> IngestMetricsSnapshot {
        IngestMetricsSnapshot {
            packets_received: self.packets_received.load(Ordering::Relaxed),
            keepalives: self.keepalives.load(Ordering::Relaxed),
            logger_control_skipped: self.logger_control_skipped.load(Ordering::Relaxed),
            resends_requested: self.resends_requested.load(Ordering::Relaxed),
            duplicate_resends: self.duplicate_resends.load(Ordering::Relaxed),
            duplicate_seconds: self.duplicate_seconds.load(Ordering::Relaxed),
            late_drops: self.late_drops.load(Ordering::Relaxed),
            unmapped_channels: self.unmapped_channels.load(Ordering::Relaxed),
            records_packed: self.records_packed.load(Ordering::Relaxed),
            monitor_packets_skipped: self.monitor_packets_skipped.load(Ordering::Relaxed),
            decode_errors: self.decode_errors.load(Ordering::Relaxed),
            ts_window_drops: self.ts_window_drops.load(Ordering::Relaxed),
        }
    }

    pub(crate) fn inc_packets_received(&self) {
        self.packets_received.fetch_add(1, Ordering::Relaxed);
    }

    pub(crate) fn inc_keepalives(&self) {
        self.keepalives.fetch_add(1, Ordering::Relaxed);
    }

    pub(crate) fn inc_logger_control_skipped(&self) {
        self.logger_control_skipped.fetch_add(1, Ordering::Relaxed);
    }

    pub(crate) fn inc_resends_requested(&self) {
        self.resends_requested.fetch_add(1, Ordering::Relaxed);
    }

    pub(crate) fn inc_duplicate_resends(&self) {
        self.duplicate_resends.fetch_add(1, Ordering::Relaxed);
    }

    pub(crate) fn inc_duplicate_seconds(&self) {
        self.duplicate_seconds.fetch_add(1, Ordering::Relaxed);
    }

    pub(crate) fn inc_late_drops(&self) {
        self.late_drops.fetch_add(1, Ordering::Relaxed);
    }

    pub(crate) fn inc_unmapped_channels(&self) {
        self.unmapped_channels.fetch_add(1, Ordering::Relaxed);
    }

    pub(crate) fn add_records_packed(&self, n: u64) {
        self.records_packed.fetch_add(n, Ordering::Relaxed);
    }

    pub(crate) fn inc_monitor_packets_skipped(&self) {
        self.monitor_packets_skipped.fetch_add(1, Ordering::Relaxed);
    }

    pub(crate) fn inc_decode_errors(&self) {
        self.decode_errors.fetch_add(1, Ordering::Relaxed);
    }

    pub(crate) fn inc_ts_window_drops(&self) {
        self.ts_window_drops.fetch_add(1, Ordering::Relaxed);
    }
}
