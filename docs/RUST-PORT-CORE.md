# WittyTuner: Rust port of the driver and parser half (`crates/wittytuner-core`)

Go source of every file at the repository root (except `module.go`, which only embeds the manifests and is the module
layer's), `mpegts/`, `match/` and `xmltv/` is ported and deleted; the module layer (`api/`, `ui/`, `store/`, `cmd/`, manifests,
web) is not part of this crate. `cargo fmt`, `cargo clippy --all-targets -- -D warnings` and `cargo test` pass
(about 160 tests, proptests included, all against fake servers on 127.0.0.1; nothing plays sound; port 9797 is never used).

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

## Rows not covered here (module layer)

TUN-001, 002 (the list is `drivers()`; the route is the module's), 004-009, 011-026, 029-039, 057, 058, 062, 063, 065-067, 070, 089-101,
103-109: they need `api/`, `store/`, `ui/`, web or CI files. TUN-003, 010, 029, 064, 068 use `discover*`, `Source::scan` and `new_source`.

## Decisions (cross-cutting)

1. Cancellation is dropping the future (Go passed a `context`). Closing a stream is dropping it; child processes use `kill_on_drop`.
2. Errors are one enum (`Busy`, `Encrypted`, `Scrambled`, `Msg`, `Io`); reqwest errors never carry the address (it can hold a login).
3. Registry order is the Go file order (backend, capture, command, demo, dvb, iptv, network, satip, v4l2, xtream), so lists look the same;
   `platforms` keep Go's GOOS names (`darwin`).
4. `unsafe` exists only in `dvb/sys.rs` (Linux DVB and V4L2 ioctls), with a SAFETY comment on each block; everything else is safe code.
5. reqwest with rustls (no default features); tokio current_thread is enough: nothing spawns threads and nothing runs when idle
   (parsers are called on `spawn_blocking` where large).
6. Helper clients (`helperenv`) check what names resolve to and every redirect; see F2 decisions for what a literal IP needs.
7. reqwest leaves a redirect to a scheme it does not speak (e.g. `file:`) unfollowed and returns the 302, where Go returned an error;
   the test accepts either, nothing is fetched.
8. Demo tuner: one lock order (PROGRAMS before DEVICES is never held together) after a deadlock found by running the whole suite in parallel.

## Windows

- Streams, process spawning (`creation_flags(CREATE_NO_WINDOW)`), the demo font (`%WINDIR%\Fonts`), dshow capture listing and local playlist paths
  (`C:\...`) are written for Windows; DVB/V4L2 are Linux only with the same fallbacks as Go's `_other.go` files.
- **`cargo check --target x86_64-pc-windows-msvc` is installed but could not complete on this Mac**: the build script of `aws-lc-sys`
  (reqwest's rustls provider) needs a Windows C toolchain. So the `cfg(windows)` code is not compiled here; CI on Windows must run it.

## Rows and tests by area


### Core (`tuner.rs`, `error.rs`, `programs.rs`)

Tests: `tuner::tests::{encrypted_words_are_the_same_everywhere, drivers_are_ranked_and_the_command_is_off_by_default,
discovery_survives_a_finder_that_panics, source_ids_are_whole_numbers}`, `tests/core_guard.rs::{every_driver_passes_the_guard,
drivers_describe_themselves, the_playlist_drivers_are_listed}` (ports of TestEveryDriverPassesTheGuard and TestDriversDescribeThemselves).
### F1: MPEG-TS, guide matching, XMLTV, multiplex scan

Rust: `crates/wittytuner-core/src/{mpegts/,matching.rs,xmltv.rs,scanmux.rs}`.
Replaces the Go packages `mpegts/`, `match/`, `xmltv/` and the file `scanmux.go` (all deleted).

#### Rows

| Row | What | Rust test(s) | State |
|---|---|---|---|
| TUN-054 | Scrambled transport streams are refused by the guard | `mpegts::tests::guard_stops_an_encrypted_stream`, `guard_passes_a_clear_stream_unchanged`, `guard_bypass_stops_looking`, `the_guard_never_panics` | done for the guard. DASH, DTCP and HLS-key refusal are not in this scope (hls/iptv) |
| TUN-056 | XMLTV streaming read: gzip or plain, size limit, xmltv_ns / onscreen episodes, zoned times, a bad programme skipped | `xmltv::tests::reads_channels_and_programmes_plain_and_gzipped`, `details_entities_and_bad_programmes`, `a_callback_returning_false_stops_the_read`, `the_limit_ends_a_guide_with_an_error`, `times`, `episode_numbers`, `parse_never_panics`, `parse_mangled_guides_never_panics`, `parse_time_never_panics` | done. See decisions 5 and 6 |
| TUN-027 | Guide auto-match (score >= 80, no close second) | `matching::tests::best`, `pick_needs_a_clear_winner` | done for the matching rules (the HTTP route is the module layer's) |
| TUN-028 | Guide search by name, word by word | `matching::tests::search`, `index_lookups`, `scale`, `matching_never_panics` | done |
| TUN-010 / TUN-046 / TUN-045 | Multiplex scan used by the DVB and SAT>IP scans | `scanmux::tests::scan_mux_lists_services`, `the_wait_ends_a_stream_that_says_nothing`, `numbers` | done for `scan_mux`; the drivers that call it are other forks' |
| TUN-111 | Fuzz/limit tests on parsers | `mpegts::tests::parsers_never_panic`, `mutated_sections_never_panic`; the xmltv proptests above | done (proptest inside `cargo test`) |
| (no row) | PAT/PMT/SDT/EIT/VCT/MGT/ATSC EIT/MultipleString/DVB text parsing, demux, program filter | `mpegts::tests::{pat, demux_long_section_across_packets, demux_rejects_bad_checksum, pmt_and_ca, sdt, eit, atsc_eit, multiple_string_skips_huffman, vct, program_filter, dvb_text_cases, crc_of_a_whole_section_is_zero, packets_lose_sync_and_find_it}` | done |

Every Go test of these packages has a Rust twin with the same inputs and expectations. `TestEveryDriverPassesTheGuard`
(tuner_test.go) is the coordinator's; the helper `mpegts::testutil::{ts_packet, section, packets, sec_packet, chunked}`
exists for it and for the drivers' tests (crate-private, `cfg(test)`).

#### Public API

- `mpegts`: `PACKET_SIZE`, `PID_PAT/SDT/EIT/PSIP`, `Header`, `parse_packet`, `crc32`, `Demux`, `parse_pat/pmt/sdt/eit/vct/mgt/atsc_eit`,
  `Program`, `ES`, `PMT` (`has_video`, `hd`), `Service`, `Event`, `VirtualChannel`, `dvb_text`, `multiple_string`,
  `Guard::new(ByteStream) -> (Guard, GuardHandle)`, `GuardHandle::{set_on_event, fatal, is_fatal, verified, bypass}`,
  `is_scrambled(&io::Error)`, `ProgramFilter::{new, with_guard, fatal}`.
- `matching`: `Entry`, `Channel`, `Match`, `Index::{new, has, entry, len, best, search}`, `pick`, `words`, `key`, `SURE`.
- `xmltv`: `Channel`, `Programme`, `parse`, `parse_limited`, `parse_time`, `MAX_BYTES`.
- `scanmux`: `scan_mux(stream, wait) -> Vec<MuxService>`, `MuxService::number`.

#### Decisions

1. **Guard is a `Stream` adapter with a shared handle.** Go's `Guard` was both reader and control surface; here the stream is
   boxed into `Stream.reader` and the control surface is the cloneable `GuardHandle`. `Underneath()` becomes `bypass()`: the guard
   stops looking and passes bytes through, which has the same effect (the server's look is the only one) without handing out the inner stream.
2. **Zero copy on the hot path.** The guard inspects the `Bytes` chunk it passes on and yields the same `Bytes`; only a packet cut
   across chunk edges is copied (<188 bytes, one buffer allocated once). The demux lends sections instead of copying them.
   Demux keeps a PID bitset (no hash lookups per packet).
3. **Scrambled error.** A stopped stream yields `io::Error` wrapping a private marker; `is_scrambled` recognises it and the driver
   layer maps it to `Error::Scrambled` / `refusal_message`.
4. **Times are `jiff::Timestamp`** (Go `time.Time`); a missing programme end is `Option`. EIT events without a valid start are dropped as in Go.
5. **XMLTV decoding.** quick-xml replaces Go's `encoding/xml`. Kept: non-strict reading (unmatched end tags, bare `&`),
   HTML character entities, gzip detection by magic, a read limit, element tree only as deep as programme > rating > value (no recursion,
   so deep nesting cannot overflow the stack). Differences: the HTML entity table holds Latin-1, the usual punctuation, arrows and the
   euro/trade signs, not the Greek letters or maths symbols; a syntax error ends the read with an error, as in Go, but exactly which
   malformed documents count as errors can differ between the two parsers.
6. **Matching and Unicode.** `Words` splits on non-alphanumeric characters using Rust's `char::is_alphanumeric`; Go used category L and Nd. They
   differ only for combining marks and exotic numerals. Result sort ties are broken by name then id (Go left ties to map order).
   The Go type `Result` is named `Match` here so it doesn't shadow `std::result::Result`.
7. **Driver-facing scan.** `scan_mux` takes any `Stream<Item = io::Result<Bytes>> + Unpin` (a `ByteStream`, a file stream) and a
   deadline; cancelling is dropping the future. It needs no thread and sleeps on the deadline when the stream is silent.
8. **Guide events** are delivered through `GuardHandle::set_on_event(Arc<dyn Fn(Event)>)`; the callback is looked up only when a guide
   section completes.

#### Not proven

- No real broadcast capture was run; tests use constructed sections like the Go tests.
- The xmltv parser is checked against its own fixtures, not against a large real guide file.

#### Windows

Nothing here is platform specific (no files, no sockets, no unsafe). `cargo check --target x86_64-pc-windows-msvc` for the whole crate is the coordinator's step.
### F2: iptv, hls, helperenv, noaddress

Rust: `crates/wittytuner-core/src/{iptv.rs, hls.rs, helperenv.rs, noaddress.rs}` and their tests.
Go removed: `iptv.go`, `hlskeys.go`, `helperenv.go`, `helper.go`'s iptv part, `noaddress.go`, and the tests named below.

#### Rows

| Row | What | Rust test | State |
|---|---|---|---|
| TUN-041 | iptv: M3U playlist (tags, `address\|headers`, gzip, alternates max 4, 32 HLS variants, `MAX_ENTRIES`) | `iptv/tests.rs`: `parse_m3u_logos`, `parse_m3u_sample`, `parse_m3u_headers_and_alternatives`, `the_same_channel_at_a_second_address_is_one_channel_with_a_fallback`, `m3u_keeps_at_most_max_entries`; `tests/iptv_http.rs`: `iptv_from_address_and_file`, `open_falls_back_to_alternatives`, `every_hls_variant_is_checked` | done |
| TUN-042 | stream: one address as one channel | `iptv_http.rs`: `open_http_kinds`, `a_stream_that_cant_be_reached_doesnt_name_itself`, `srt_passphrase_refused`; `iptv/tests.rs`: `stream_url_rules`, `relay_*` (unix) | done (relay proven with a stand-in program, not a real FFmpeg) |
| TUN-054 | encrypted refusal: DASH ContentProtection, DTCP, HLS keys, SRT passphrase, scrambled TS through the guard | `open_http_kinds`, `srt_passphrase_refused`, `drm_entry_refused_before_any_request`, `core_guard.rs::every_driver_passes_the_guard`, `hls.rs` tests | done |
| TUN-055 | HLS variants: every variant checked (max 32), recheck on a timer | `every_hls_variant_is_checked`, `hls_with_every_variant_gone`, `hls_variants_past_a_long_line`, `media_renditions_are_variants_too` | done |
| TUN-059 | logos: only web addresses | `parse_m3u_logos`, property test `parse_m3u_never_lets_a_playlist_say_too_much` | done |
| TUN-060 | guide shift per channel (tvg-shift, hours -> minutes) | `parse_m3u_headers_and_alternatives`, `guide_shift_in_minutes` | done |
| TUN-061 | what counts as on this machine | `helperenv.rs::what_counts_as_a_playlist_at_home`, `who_may_be_reached` | done |
| TUN-069 | stream recheck of keys and variants | `recheck_finds_a_key_that_comes_later`, `recheck_through_failures`, `recheck_is_light` | done |
| TUN-071..073 | options `playlist`, `guide`, `userAgent` | `iptv_from_address_and_file` (playlist, userAgent, guide from the playlist header), field list in `iptv::drivers` | done |
| TUN-102 | env var log level | `helperenv.rs::log_level_follows_the_server` (`helper_log_level`) | partial: only the level rule; reading the variables and installing a subscriber is the module layer's |
| TUN-110 | files only from this machine | `check_playlist_place`, `helper_clients`, `redirects_cant_lead_home`, `names_that_are_really_addresses` | partial: see decision 4 |
| TUN-111 | fuzz/limit tests | proptests in `hls.rs`, `iptv/tests.rs`; `a_line_that_is_too_long_is_an_error_not_a_crash` | done for playlists, headers, URLs, HLS. The tuner-text fuzz of dvb/satip/svdrp/capture/HDHR parsers belongs with those modules |
| TUN-100 (part) | web part asks only for declared paths | `tests/webpaths.rs` | done; skips with a message when `integration.json` / `web/app` are not beside the workspace |

#### Go tests not carried over as they were

- `TestProcReaderSaysHowItEnded` third case ("the caller left"): cancelling is dropping the future in Rust, so there is no
  separate "caller left" state to observe. The level decision is the function `end_level`, tested for all four cases; the
  process is waited for and logged in a task that `Drop` starts.
- `TestDriversDescribeThemselves` is written (`tests/core_guard.rs`) and `#[ignore]`d until every driver module is merged.
- `TestXMLTVTogether` belongs to the xmltv port (F1): it exercises only `xmltv::parse`.
- `TestHelperClients`: an address typed as an IP literal never reaches the resolver, so the test uses `localhost` for the
  resolver filter and `check_reach` for literals (see decision 3).

#### Decisions

1. **`Recheck` returns `Rechecked { why, next, error }`** (tuner.rs changed). Go's recheck returns (why, next, err) and the
   interval matters even when finding out failed; a `Result` could not carry both.
2. **Streams from elsewhere (`Env::refuse_here`) go through a client of their own** that follows redirects by hand and
   checks every hop (`check_opening`, `check_reach`), with the helper's DNS filter at "internet only" strength. Go wrapped the
   host's client (`noWayHome`); reqwest clients cannot be wrapped after the fact.
3. **Per-connection address checks.** reqwest has no connect hook that sees an address typed as a literal. The helper client
   filters what names resolve to and every redirect; literal addresses are checked by `check_reach` before a request
   (`open_address` does it for streams from elsewhere). Drivers that fetch from a literal address with a helper client
   built `home = false` should call `helperenv::check_reach(false, url)` first.
4. **`check_stream_url` refuses any control character** in an address up front. Go's `url.Parse` did; the `url` crate silently
   drops tabs and line breaks, which would have let one hide inside an address.
5. **IPv4 spellings.** The `url` crate turns `http://2130706433/` and `http://127.1/` into `127.0.0.1` for http(s), which
   `check_stream_url` then refuses as loopback; other schemes keep the name and are caught by `numeric_name`, as in Go.
6. **Playlist parsing is synchronous** (`parse_m3u(impl Read)`) and runs on `spawn_blocking`, so a 64 MB playlist cannot
   hold up the single-threaded runtime. A line over 2 MiB is an error, as with Go's scanner.
7. **Relay**: FFmpeg's stdout is a `ReaderStream` of 188*348-byte chunks (a few hundred packets per wake-up), the process has
   `kill_on_drop`, stderr's last 8 KiB is kept, and dropping the stream stops the process and logs how it ended (warning
   only when it ended by itself and failed).
8. **Catch-up** is F3's. `catchup.rs` carries two stand-ins (`m3u_catchup`, `archive_url`) with the agreed signatures, so
   this crate compiles alone; the real port replaces them.
9. **Logging** uses `tracing`; `HelperLog`'s slog handler is replaced by `helper_log_level`, which the module layer feeds to
   its subscriber.

#### Windows

- Nothing here is platform specific except the relay test (`cfg(unix)`, uses `sh`) and the `creation_flags` in
  `SystemPrograms` (hides console windows for FFmpeg).
- `check_playlist_place` takes `C:\...` paths (no `://`); `local_playlist` treats any such path as at home, as Go did.
- Not compiled for `x86_64-pc-windows-msvc` here beyond `cargo check` (see the report).

### F3: catch-up, Xtream, backend

Rust: `catchup.rs` (+`catchup_tests.rs`), `xtream.rs` (+`xtream_tests.rs`), `backend.rs` (+`backend_tests.rs`), `testhttp.rs` (test server).

| Row | Rust test | State |
|---|---|---|
| TUN-053, 088 catch-up modes, 365 days, 24 h span | `archive_url_for_every_mode`, `xc_archive_rounds_up`, `archive_url_refusals`, `parse_m3u_catchup`, `modes_are_the_playlists_words`; `tests/iptv_http.rs::open_archive`, `archive_from_elsewhere_cant_lead_home` | done (the by-name resolving case of the Go test is not reproduced: no resolver override) |
| TUN-052, 082 Xtream | `xtream_channels`, `xtream_account_problems`, `xtream_catchup`, `xtream_many_channels`, `xtream_server_address`, `xtream_check_locator_stays_on_the_provider`, `flexible_numbers` (+ home and away) | done |
| TUN-043, 083, 084 backend (http-m3u, SVDRP) | `http_backend`, `backend_settings_and_locators`, `svdrp_backend`, `svdrp_that_is_not_svdrp` | done; status stays "mock" |
| TUN-072 (backend guide) | `http_backend` | done |

### F4: network, SAT>IP, DVB, V4L2, capture, command

Rust: `network.rs`, `satip.rs`, `dvb.rs`, `v4l2.rs`, `capture.rs`, `command.rs` with `*/tests.rs`; `dvb/sys.rs` is the unsafe ioctl module.

| Row | Rust test | State |
|---|---|---|
| TUN-003, 068 discovery (UDP 65001, SSDP) | `the_search_asks_devices_together`, `discovery_only_believes_the_sender`, `discovery_follows_no_redirect`, `hdhr_discovery_packets`, `ssdp_location_reads_web_addresses_only`, `fuzz_hdhr_reply*` | done; real broadcast on a real LAN unproven |
| TUN-044, 074 network driver, Signal | `hdhomerun_*` (7 tests), `network_tuner`, `device_base_cases` | done against fake devices; no real device |
| TUN-045, 075 SAT>IP | `satip_tuning_stays_on_its_server`, `satip_tuning_url_and_checks`, `satip_playlist_error_page_is_not_channels`, `satip_description_is_read` | done (mock) |
| TUN-046, 076-078 DVB | `band_plans`, `band_plans_for_every_system_have_channels`, `locator_round_trip`, `channels_conf`, `lnb_chooses_the_oscillator` | parsing, plans, LNB maths and the scan (against a made-up card, `a_scan_passes_over_silence_and_keeps_the_tuning_that_worked`) done; tuning ioctls are unproven without hardware |
| Satellite dishes (`dish.rs`, both card drivers) | `dish/tests.rs`, `the_same_transponder_on_two_satellites_never_clashes`, `a_shared_cable_is_tuned_at_the_user_bands_frequency` | built, untested: switches (tone burst, DiSEqC 1.0 and 1.1), one shared cable (EN 50494, EN 50607), motors (1.2, USALS). Not done: a motor behind a switch, a different LNB on each input, two-way DiSEqC (2.x). On Windows only through `IBDA_DiseqCommand`. No real card or dish has been tried |
| TUN-047, 079-081 V4L2 | `v4l2_channels_and_input`, `v4l2_device_names_are_checked` | done for settings; ioctls unproven without hardware |
| TUN-048, 049 capture | `capture_parsing`, `a_capture_device_is_one_channel_and_checks_its_name_on_open` | done; listing via `Programs` |
| TUN-050 bda | `bda/tests.rs`, `bda_is_for_windows` | built (`bda.rs`, the COM graph in `bda/win.rs`); no real card has been tried |
| TUN-051, 085 command | `split_command_cases`, `custom_command_is_off_by_default`, `custom_command_streams_and_is_guarded` | done |
| TUN-102 (WMS_TUNER_COMMANDS) | `custom_command_is_off_by_default` | the gate is `Env::allow_commands`; reading the variable is the host's |
### F5: the demo tuner (demo.go -> crates/wittytuner-core/src/demo.rs)

Tests are in `crates/wittytuner-core/src/demo_tests.rs`.

#### Rows

| Row | What | Rust test | State |
|---|---|---|---|
| TUN-040 | Demo driver: tuners (default 2), clips, slow tune 0-30 s, drop every N, port (default 47601), WINDIR font | `demo_settings_checked`, `settings_defaults_and_limits`, `device_speaks_the_lineup_protocol`, `device_streams_mpegts_and_is_busy_when_full`, `device_tunes_slowly`, `font_lookup_uses_windir` | done (see unproven) |
| TUN-086 | `port` setting, default 47601, 1024-65535, next free port chosen by `choose_demo_port` | `demo_tuner_takes_a_free_port`, `demo_settings_checked` | done |
| TUN-087 | `tuners` (1-8, default 2), `clips`, `slowTune` (0-30), `dropEvery` (0-600 min, default off) | `settings_defaults_and_limits`, `demo_settings_checked`, `device_tunes_slowly` | done except dropEvery timing |
| TUN-064 (demo part) | The demo is a normal registered driver (`demo`), started when the host adds it; "only when enabled" is the host's rule | `drivers()` registry | the enabled/build-flag rule is the parent's (api/) |
| TUN-102 (WINDIR) | Font looked up in `%WINDIR%\Fonts` (default `C:\Windows`) on Windows | `font_lookup_uses_windir` | done |

Also tested: drawtext detection per FFmpeg (`demo_channels_without_drawtext`, unix only), FFmpeg arguments with and without a font and for clips, filter text escaping, guide contents, discovery packet framing and CRC, 403/404/503 error answers with the device's error headers, scan start and progress, UDP discovery.

#### Unproven

- End to end through the network driver (`new_source("demo")` -> lineup, scan, open, busy, encrypted refusal): the network driver is F4's; once merged, `build()` uses `new_source("network", address = 127.0.0.1:port)` and the tests must be added (not done yet if this file does not list it under Rows).
- `dropEvery` (random cut-off at 3/4 to 1 of the interval) has no test: it would take minutes; the Go test did not test it either.
- Discovery by search finding the demo (Go `TestDemoTunerScanAndDiscovery`'s second half) needs the network driver's search.
- Windows: not run; `cargo check --target x86_64-pc-windows-msvc` is the parent's check.

#### Decisions

- Own tiny HTTP/1.1 server (tokio TcpListener, `Connection: close`, no keep-alive): five endpoints that only take GET/POST without bodies; it avoids pulling hyper's server side in and keeps idle cost at one blocked `accept`.
- Streams are sent without a Content-Length and end with the connection (valid HTTP/1.1 with `Connection: close`); data goes FFmpeg stdout -> `BytesMut::split().freeze()` -> socket without copying.
- A client going away is noticed by reading its socket while streaming (also during slow tuning); FFmpeg is `kill_on_drop` and also killed explicitly.
- `set_demo_programs(Arc<dyn Programs>)` replaces Go's `SetDemoFFmpeg(ffmpeg, command)`: the host hands over its `Programs`.
- The jitter for dropEvery uses a small hash of the clock, not a `rand` dependency: it only has to spread drops.
- The demo is wrapped around the network driver (`DemoTuner` holds a `Box<dyn Source>`), as Go embedded `netTuner`, so the lineup, scan, guard and busy/encrypted answers are the network driver's.
- Guide programmes are generated with jiff in the local zone (yesterday 00:00 plus four days), the same shape as Go.

#### Windows

- Font: `%WINDIR%\Fonts\arial.ttf` then `segoeui.ttf`, `C:\Windows` when WINDIR is empty.
- Filter paths: backslashes become `/` and `:` becomes `\:` for drawtext.
- Programs are started through the host's `Programs::command`, so console windows stay hidden.
- Discovery binds 127.0.0.1:65001 only; if another program holds it the demo is simply not found by searching.
