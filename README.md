<div align="center">

<h1><img src="waveform.svg" alt="win2sl" width="100%"></h1>

**Decode WIN and WIN32 seismic telemetry in Rust, reorder UDP packets and export miniSEED, SDS archives and StationXML.**

[![crates.io](https://img.shields.io/crates/v/win2sl?style=flat-square)](https://crates.io/crates/win2sl) · [API reference](https://docs.rs/win2sl)

**[Quick start](#quick-start)** · **[Crates](#crates)** · **[Development](#development)**

</div>

## Quick start

Start with `win2sl::codec` for a saved packet. Add `win2sl::ingest` for live UDP traffic and `win2sl::export` for archives. For a running CrustComP receiver, see [WinCrust](https://github.com/kroniz-utab/wincrust).

Add the combined crate to your Cargo project.

```bash
cargo add win2sl
```

For the codec alone, add this dependency instead.

```bash
cargo add win2sl-codec
```

## Crates

| Crate | Description |
| :--- | :--- |
| [`win2sl-codec`](crates/win2sl-codec) | WIN/WIN32 codec, UDP framing, Channel Table, UTC/leap-second calendar |
| [`win2sl-ingest`](crates/win2sl-ingest) | Async UDP ingestion, resend tracking, jitter reordering |
| [`win2sl-export`](crates/win2sl-export) | SDS archive writer, miniSEED batch export, StationXML emitter |
| [`win2sl`](crates/win2sl) | Facade re-exporting the three crates |

## Development

```bash
cargo test --workspace
```

## License

Apache-2.0. See [LICENSE](LICENSE), [NOTICE](NOTICE) and [PROVENANCE.md](PROVENANCE.md).
