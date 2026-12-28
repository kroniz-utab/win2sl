# Changelog

The format follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/).

## [Unreleased]

## 2026-12-28

`win2sl-codec` 0.1.1 and `win2sl-ingest` 0.1.2. `win2sl-export` and `win2sl` are not published yet; their changes are listed here too.

### Changed

- Monitor (MON) packet detection was rewritten, without a change in behaviour.
- A queued resend request is dropped once its number leaves the window of 128.
- Packet numbers are compared with RFC 1982 arithmetic over a window of 128. Gaps of up to 64 packets are requested again (was 62), including gaps revealed by resent packets.
- Test fixtures use an invented station.
- StationXML names `win2sl` as its source.
- `LICENSE` is now the official Apache-2.0 text, and every crate ships it with `NOTICE`.
- `NOTICE` and the crate descriptions state which references were read. The clean-room claim is removed.
- Added `PROVENANCE.md`, `CONTRIBUTING.md`, `SECURITY.md` and a licence check in CI.
- `crust-mseed` 0.1.4 or newer comes from crates.io.
- The declared minimum Rust version is 1.88. The code already needed it.
