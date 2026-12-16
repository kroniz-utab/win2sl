use std::collections::HashSet;
use std::net::{Ipv4Addr, SocketAddr};

use win2sl_codec::{CenturyPivot, ChannelMappingOptions, TzOffset};

use crate::error::IngestError;

pub const MAX_RESEND_DELAY_SECS: u8 = 60;
pub const MAX_JITTER_SECS: u64 = 60;
pub const DEFAULT_SO_RCVBUF_BYTES: usize = 262_144;

#[derive(Debug, Clone)]
pub struct IngestConfig {
    pub bind_addr: SocketAddr,
    pub so_rcvbuf_bytes: usize,
    pub multicast_group: Option<Ipv4Addr>,
    pub multicast_iface: Option<Ipv4Addr>,
    pub accept_logger: bool,
    pub no_resend: bool,
    pub no_pno: bool,
    pub resend_delay_secs: u8,
    pub max_hosts: usize,
    pub request_host: Option<SocketAddr>,
    pub request_channels: Option<Vec<u16>>,
    pub ts_past_limit_secs: Option<u64>,
    pub ts_future_limit_secs: Option<u64>,
    pub ts_all_accept: bool,
    pub tz_offset: TzOffset,
    pub century_pivot: CenturyPivot,
    pub minute_packed_channels: HashSet<u16>,
    pub jitter_secs: u64,
    pub dedup_secs: u64,
    pub max_flush_latency_secs: u64,
    pub mseed_version: u8,
    pub record_len: usize,
    pub emit_raw_seconds: bool,
    pub channel_capacity: usize,
    pub mapping_options: ChannelMappingOptions,
}

impl Default for IngestConfig {
    fn default() -> Self {
        Self {
            bind_addr: SocketAddr::from(([0, 0, 0, 0], 18_000)),
            so_rcvbuf_bytes: DEFAULT_SO_RCVBUF_BYTES,
            multicast_group: None,
            multicast_iface: None,
            accept_logger: false,
            no_resend: false,
            no_pno: false,
            resend_delay_secs: 1,
            max_hosts: 100,
            request_host: None,
            request_channels: None,
            ts_past_limit_secs: None,
            ts_future_limit_secs: None,
            ts_all_accept: false,
            tz_offset: TzOffset::UTC,
            century_pivot: CenturyPivot::DEFAULT,
            minute_packed_channels: HashSet::new(),
            jitter_secs: 5,
            dedup_secs: 10,
            max_flush_latency_secs: 5,
            mseed_version: 2,
            record_len: 512,
            emit_raw_seconds: false,
            channel_capacity: 4096,
            mapping_options: ChannelMappingOptions::default(),
        }
    }
}

impl IngestConfig {
    pub fn validate(&self) -> Result<(), IngestError> {
        if self.resend_delay_secs > MAX_RESEND_DELAY_SECS {
            return Err(IngestError::InvalidConfig(format!(
                "resend_delay_secs {} exceeds max {}",
                self.resend_delay_secs, MAX_RESEND_DELAY_SECS
            )));
        }
        if self.jitter_secs > MAX_JITTER_SECS {
            return Err(IngestError::InvalidConfig(format!(
                "jitter_secs {} exceeds max {}",
                self.jitter_secs, MAX_JITTER_SECS
            )));
        }
        if self.max_hosts == 0 {
            return Err(IngestError::InvalidConfig(
                "max_hosts must be at least 1".to_string(),
            ));
        }
        if self.so_rcvbuf_bytes == 0 {
            return Err(IngestError::InvalidConfig(
                "so_rcvbuf_bytes must be greater than 0".to_string(),
            ));
        }
        if self.channel_capacity == 0 {
            return Err(IngestError::InvalidConfig(
                "channel_capacity must be at least 1".to_string(),
            ));
        }
        match self.mseed_version {
            2 => {
                if !(128..=1_048_576).contains(&self.record_len)
                    || !self.record_len.is_power_of_two()
                {
                    return Err(IngestError::InvalidConfig(format!(
                        "miniSEED v2 record_len {} must be a power of two in 128..=1048576",
                        self.record_len
                    )));
                }
            }
            3 => {
                if !(40..=10_485_760).contains(&self.record_len) {
                    return Err(IngestError::InvalidConfig(format!(
                        "miniSEED v3 record_len {} must be in 40..=10485760",
                        self.record_len
                    )));
                }
            }
            v => {
                return Err(IngestError::InvalidConfig(format!(
                    "unsupported mseed_version {v}; expected 2 or 3"
                )));
            }
        }
        if let Some(group) = self.multicast_group {
            if !group.is_multicast() {
                return Err(IngestError::InvalidConfig(format!(
                    "multicast_group {group} is not a multicast IPv4 address"
                )));
            }
            if !self.bind_addr.is_ipv4() {
                return Err(IngestError::InvalidConfig(
                    "IPv4 multicast requires an IPv4 bind_addr".to_string(),
                ));
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_validation_rejects_out_of_bounds_fields() {
        let valid = IngestConfig::default();
        assert!(valid.validate().is_ok());

        let mut cfg = valid.clone();
        cfg.resend_delay_secs = 61;
        assert!(matches!(cfg.validate(), Err(IngestError::InvalidConfig(_))));

        let mut cfg = valid.clone();
        cfg.jitter_secs = 61;
        assert!(matches!(cfg.validate(), Err(IngestError::InvalidConfig(_))));

        let mut cfg = valid.clone();
        cfg.max_hosts = 0;
        assert!(matches!(cfg.validate(), Err(IngestError::InvalidConfig(_))));

        let mut cfg = valid.clone();
        cfg.record_len = 500;
        assert!(matches!(cfg.validate(), Err(IngestError::InvalidConfig(_))));

        let mut cfg = valid.clone();
        cfg.mseed_version = 4;
        assert!(matches!(cfg.validate(), Err(IngestError::InvalidConfig(_))));

        let mut cfg = valid.clone();
        cfg.multicast_group = Some(Ipv4Addr::new(127, 0, 0, 1));
        assert!(matches!(cfg.validate(), Err(IngestError::InvalidConfig(_))));

        let mut cfg = valid;
        cfg.bind_addr = "[::1]:18000".parse().expect("ipv6");
        cfg.multicast_group = Some(Ipv4Addr::new(239, 255, 1, 1));
        assert!(matches!(cfg.validate(), Err(IngestError::InvalidConfig(_))));
    }
}
