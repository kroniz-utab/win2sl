# Provenance

AI tools were used to write this project. Upstream source was read during development, including ERI WIN_pkg (GPL-2.0) and SeisComP (AGPL-3.0). This is not a clean-room implementation. Licence notices are in [NOTICE](NOTICE).

Relationship is one of: **own work**, **adapted** (includes copied or translated), **interface facts only** (names, formats, layouts), **reference read** (the source was read while the code was written).

| Area | Source and version | Source licence | Relationship | Status |
| :--- | :--- | :--- | :--- | :--- |
| `win2sl-codec/src/win.rs`: monitor packet detection | WIN_pkg manual page raw_mon(1W) | n/a | interface facts only | Rewritten from a specification by an implementer who did not see the earlier code, which followed WIN_pkg `winlib.c` |
| `win2sl-codec/src/udp.rs`: resend tracking | WIN_pkg manual page recvt(1W); RFC 1982 | n/a | interface facts only | Rewritten from a specification by an implementer who did not see the earlier code, which followed WIN_pkg `recvt.c` |
| `win2sl-codec`: WIN/WIN32 formats and UDP framing | ERI WIN_pkg 3.0.17 manuals and source; NIED WIN32 format | GPL-2.0 (WIN_pkg) | reference read | No adaptation recorded |
| `win2sl-codec`: sample size and format naming | okadak0806/win2zarr `win_decode` (commit `70cfd7b`) | Apache-2.0 | reference read | Some names match; no copied code confirmed |
| `win2sl-codec`: decoding behaviour | tktmyd/fwin | MIT | reference read | No adaptation recorded |
| `win2sl-codec/src/time.rs`: date conversions | Howard Hinnant's date algorithms | public domain | adapted | Credited in NOTICE |
| `win2sl-codec/src/channel_table.rs`: table format | WIN channel table format | n/a | interface facts only | No adaptation recorded |
| Station test fixtures in `win2sl-codec` and `win2sl-export` | this project | Apache-2.0 | own work | Invented values; earlier versions used entries of the WIN_pkg channel table |
| `win2sl-export`: StationXML and SDS output | FDSN StationXML 1.2; SeisComP `fdsnxml2inv` behaviour and SDS layout | AGPL-3.0 (SeisComP) | reference read | No adaptation recorded |
| `win2sl-ingest` (uses the codec above) | this project | Apache-2.0 | own work | No adaptation recorded |
| `win2sl` facade | this project | Apache-2.0 | own work | Re-exports only |
| `crust-mseed` (dependency) | [seedcrust-sdk](https://github.com/kroniz-utab/seedcrust-sdk) | Apache-2.0 and MIT | unmodified dependency | Notices are in that repository; the published 0.1.3 package lacks them |
