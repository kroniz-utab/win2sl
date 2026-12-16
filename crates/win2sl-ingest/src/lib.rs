#![forbid(unsafe_code)]
#![cfg_attr(not(test), deny(clippy::unwrap_used, clippy::expect_used))]

//! Reusable async real-time WIN UDP ingestion, resend tracking, jitter reordering,
//! and contiguous miniSEED packing engine.

pub mod config;
pub mod engine;
pub mod error;
pub mod jitter;
pub mod metrics;
pub mod packer;
pub mod receiver;

pub use config::IngestConfig;
pub use engine::{ChannelTableHandle, EngineHandles, IngestEngine};
pub use error::IngestError;
pub use jitter::{BufferedChannelSecond, InsertOutcome, JitterBuffer, ReadySecond, SecondKey};
pub use metrics::{IngestMetrics, IngestMetricsSnapshot};
pub use packer::{ContiguousPacker, IngestFrame, PackedRecord, RawFlush, RawGap, RawSecond};
pub use receiver::{HostTracker, PendingResend, bind_udp_socket, check_timestamp_window};
