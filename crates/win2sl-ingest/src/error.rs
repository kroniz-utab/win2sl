use thiserror::Error;

#[derive(Debug, Error)]
pub enum IngestError {
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),

    #[error("codec error: {0}")]
    Codec(#[from] win2sl_codec::CodecError),

    #[error("miniSEED error: {0}")]
    Mseed(#[from] crust_mseed::MseedError),

    #[error("invalid ingest configuration: {0}")]
    InvalidConfig(String),
}
