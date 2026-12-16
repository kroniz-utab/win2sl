use thiserror::Error;

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum CodecError {
    #[error("truncated input: expected at least {expected} bytes, got {actual}")]
    Truncated { expected: usize, actual: usize },

    #[error("invalid BCD byte 0x{byte:02X} at offset {offset}")]
    InvalidBcd { offset: usize, byte: u8 },

    #[error("invalid calendar timestamp: {0}")]
    InvalidTimestamp(String),

    #[error("invalid timezone offset: {0}")]
    InvalidTimezone(String),

    #[error("invalid century pivot {0}: expected 0..=99")]
    InvalidCenturyPivot(u8),

    #[error("invalid sample size code {0}: expected 0..=5")]
    InvalidSampleSize(u8),

    #[error("invalid sample rate {0}: expected 1..=1048575 Hz")]
    InvalidSampleRate(u32),

    #[error("invalid block header: {0}")]
    InvalidHeader(String),

    #[error("invalid WIN32 file magic")]
    InvalidWin32Magic,

    #[error("invalid UDP frame: {0}")]
    InvalidFrame(String),

    #[error("cannot encode sample value with requested code: {0}")]
    EncodeOverflow(String),

    #[error("invalid channel table line {line}: {reason}")]
    InvalidChannelTable { line: usize, reason: String },

    #[error("mseed conversion error: {0}")]
    Mseed(String),

    #[error("I/O error: {0}")]
    Io(String),
}

impl From<std::io::Error> for CodecError {
    fn from(err: std::io::Error) -> Self {
        Self::Io(err.to_string())
    }
}

#[cfg(feature = "mseed")]
impl From<crust_mseed::MseedError> for CodecError {
    fn from(err: crust_mseed::MseedError) -> Self {
        Self::Mseed(err.to_string())
    }
}
