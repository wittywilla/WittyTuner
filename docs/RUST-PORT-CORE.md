# WittyTuner: the driver and parser crate (`crates/wittytuner-core`)

The crate holds the drivers and what they give (channels, streams, the guide), and the MPEG-TS, guide matching, XMLTV and
multiplex-scan code. The module layer (`crates/wittytuner`, see [RUST-PORT.md](RUST-PORT.md)) calls it. The tests use fake
servers on 127.0.0.1; nothing plays sound and port 9797 is never used.

## Public API (what the module layer calls)

- `Source` (async trait, `Send + Sync`): `info() -> Info`, `channels()`, `scan(ScanOptions, &dyn Fn(Progress))`, `open(&Channel) -> Stream`
  (`Error::Busy`, `Error::Encrypted`), `close()`, `guide_headers() -> Headers`, `check_locator(&str)`. Cancel = drop the future.
- `Stream { reader: Option<ByteStream>, input: Vec<String>, guard: Option<GuardHandle>, verified, recheck: Option<Recheck> }`;
  `ByteStream = Pin<Box<dyn Stream<Item = io::Result<Bytes>> + Send>>` (zero copy). Raw MPEG-TS always passes the guard
  (`new_source` wraps every driver in `Checked`).
- `drivers(&Env) -> Vec<Driver>`, `new_source(driver, Config, Env) -> Box<dyn Source>`, `secret_fields`, `discover / discover_network /
  discover_here(&Env) -> Vec<Found>` (all finders run together; a panicking finder is logged and found nothing).
- `Env { http, stream: reqwest::Client, programs: Arc<dyn Programs>, refuse_here, allow_commands }`; `Programs { ffmpeg(), command(program, args) -> tokio::process::Command }`
  (`SystemPrograms` is the plain implementation). `demo::set_demo_programs` hands the demo tuner the host's.
- `Channel` (what a driver lists, serde names as Go's) and `ChannelView` (what the module layer exposes: id, tunerId, sourceId, number,
  name, group, callsign, logoUrl (http/https only), hd, radio, security clear|encrypted|unknown, encrypted, atsc3, videoCodec, audioCodec,
  noRecord, program, enabled, epgId, catchupDays, health, healthMsg, plus `key`, the driver's own channel id). **`sourceId` is a whole
  number as a string (`^[0-9]{1,18}$`)**: it is the host's channel id; the driver's text id is `key` (test `tuner::tests::source_ids_are_whole_numbers`).
- Pure functions: `iptv::parse_m3u`, `xtream`, `catchup::{archive_url, m3u_catchup}`, `hls::{hls_protection, hls_variants}`,
  `xmltv::parse`, `mpegts::*` (PAT/PMT/SDT/EIT/VCT/MGT/ATSC EIT, DVB and ATSC text, `Guard`, `ProgramFilter`), `matching::Index`,
  `helperenv::{helper_env, helper_env_for, local_playlist}`, `noaddress::without_address`, `dvb::{parse_channels_conf, Tuning}`.

## Windows

- Streams, process spawning (`creation_flags(CREATE_NO_WINDOW)`), the demo font (`%WINDIR%\Fonts`), dshow capture listing and local playlist paths (`C:\...`) are written for Windows. DVB and V4L2 are Linux only.
- The relay test is `cfg(unix)` and uses `sh`.
- `cargo check --target x86_64-pc-windows-msvc` could not complete on the Mac: the build script of `aws-lc-sys` (reqwest's rustls provider) needs a Windows C toolchain. The `cfg(windows)` code is not compiled there; Windows CI must run it.

## Open

- No real broadcast capture has been run. The xmltv parser is checked against its own fixtures, not against a large real guide file.
- TUN-110, files only from this machine: partial.
- TUN-102, env var log level: partial. Only the level rule is here; reading the variables and installing a subscriber is the module layer's.
- Satellite dishes (`dish.rs`, both card drivers): built, untested. Switches (tone burst, DiSEqC 1.0 and 1.1), one shared cable (EN 50494, EN 50607) and motors (1.2, USALS) are written. Not done: a motor behind a switch, a different LNB on each input, two-way DiSEqC (2.x). No real card or dish has been tried.
- Discovery (UDP 65001, SSDP): a real broadcast on a real LAN is unproven.
- Demo tuner: the end-to-end run through the network driver (lineup, scan, open, busy, encrypted refusal) is not written yet. Discovery by search finding the demo needs the network driver's search. `dropEvery` has no test.
- Windows: not run.
