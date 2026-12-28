# win2sl

Rust crates for WIN/WIN32 seismic telemetry: waveform codec, UDP ingestion and
SDS/miniSEED export, plus the `win2sl` facade.

| Crate | Description |
| :--- | :--- |
| [`win2sl-codec`](crates/win2sl-codec) | WIN/WIN32 codec, UDP framing, Channel Table, UTC/leap-second calendar |
| [`win2sl-ingest`](crates/win2sl-ingest) | Async UDP ingestion, resend tracking, jitter reordering |
| [`win2sl-export`](crates/win2sl-export) | SDS archive writer, miniSEED batch export, StationXML emitter |
| [`win2sl`](crates/win2sl) | Facade re-exporting the three crates |

## Quick start

```bash
cargo add win2sl
```

Or only the codec:

```bash
cargo add win2sl-codec
```

## Development

```bash
cargo test --workspace
```

## License

Apache-2.0. See [LICENSE](LICENSE), [NOTICE](NOTICE) and [PROVENANCE.md](PROVENANCE.md).
