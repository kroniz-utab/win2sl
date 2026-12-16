use std::path::PathBuf;

use thiserror::Error;
use win2sl_codec::CodecError;

#[derive(Debug, Error)]
pub enum ExportError {
    #[error("codec error: {0}")]
    Codec(#[from] CodecError),

    #[error("miniSEED error: {0}")]
    Mseed(#[from] crust_mseed::MseedError),

    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),

    #[error("SDS target file already exists: {0}")]
    FileExists(PathBuf),

    #[error("invalid export configuration: {0}")]
    InvalidConfig(String),

    #[error("strict validation failed: {0}")]
    Strict(String),
}
