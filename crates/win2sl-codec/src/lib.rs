#![forbid(unsafe_code)]
#![cfg_attr(not(test), deny(clippy::unwrap_used, clippy::expect_used))]

//! Pure sync clean-room codec for Japanese WIN (`WIN1`) and `WIN32` seismic waveforms,
//! UDP telemetry framing, Channel Table mapping, and leap-second-aware UTC calendar time.

pub mod channel_table;
pub mod error;
pub mod time;
pub mod udp;
pub mod win;

pub use channel_table::{
    ChannelEntry, ChannelMappingOptions, ChannelTable, Coordinates, ResolvedChannel,
    SensorCalibration, SensorUnit,
};
pub use error::CodecError;
pub use time::{CenturyPivot, TzOffset, WinCalendarTime};
pub use udp::{
    ChannelRequestPacket, MAX_REQ_CHANNELS_PER_PACKET, ResendBitmap, UdpFrame, encode_req_packets,
};
pub use win::{
    ChannelBlock, ChannelHeader, DecodeOptions, SampleSizeCode, SecondBlock, StreamEvent,
    WinFormat, WinStreamReader, decode_channel_block, decode_win1_file_block,
    decode_win1_second_block, decode_win32_block, detect_format, encode_channel_block,
    encode_channel_block_with_code, encode_win1_file_block, encode_win1_second_block,
    encode_win32_block, encode_win32_file, parse_channel_header,
};
