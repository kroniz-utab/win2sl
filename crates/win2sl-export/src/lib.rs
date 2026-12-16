#![forbid(unsafe_code)]
#![cfg_attr(not(test), deny(clippy::unwrap_used, clippy::expect_used))]

//! Pure sync clean-room SDS Archive writer, miniSEED v2/v3 batch and stream exporter,
//! FDSN StationXML 1.2 emitter, and WIN/WIN32 metadata inspector.

pub mod convert;
pub mod error;
pub mod inspect;
pub mod pack;
pub mod sds;
pub mod stationxml;

pub use convert::{
    ConvertOptions, ConvertSummary, InputSource, collect_win_files, collect_win_files_with_options,
    export_inputs_to_sds, export_inputs_to_writer, export_reader_to_sds, export_reader_to_writer,
    export_sources_to_sds, export_sources_to_writer,
};
pub use error::ExportError;
pub use inspect::{
    ChannelInspectSummary, InspectOptions, InspectReport, inspect_files, inspect_reader,
};
pub use pack::pack_samples_with_fallback;
pub use sds::{OnExisting, SdsConfig, SdsWriteStats, SdsWriter, sds_path};
pub use stationxml::{StationXmlOptions, infer_sample_rates_from_files, write_stationxml};
