# WittyTuner: the module layer in Rust (`crates/wittytuner`)

The driver and parser half is `crates/wittytuner-core` (see `RUST-PORT-CORE.md`). This is the module half: a single
process (`wittytuner`) for module API 7. No `.go` file is left; `go.mod`, the old manifests, the web bundle and the Go
workflows are gone. Every test uses fakes (a fake server, playlists and guides in a temporary folder); nothing plays
sound, touches a real tuner or a media folder, or uses port 9797.

## How it is built

| Part | File | What it does |
|---|---|---|
| Storage | `store.rs` | Atomic JSON files in the data folder (`state.json`, `channels-<tuner>.json`), debounced; no database. |
| Server | `host.rs` | The `Host` trait: `tv.guide.ingest` (`ids`, `put`, `forget`), the `channels-changed` event, tools, settings. `LiveHost` keeps the latest call's client for work that outlives a call. |
| Tuners | `manager.rs` | Add, change, remove, refresh, scans, discovery; channels re-keyed by name and group; vanished channels kept hidden for 7 days. |
| Streams | `stream.rs` | `open` within each tuner's limit with backups, slots, `release`, `recheck`, `note`, `status`; every stream is raw MPEG-TS (a stream FFmpeg would open is copied to MPEG-TS first). |
| Checks | `health.rs`, `check.rs` | Channel health (2 workers, never the last tuner), source checks, the 8 s channel test, the doctor check. |
| Guide | `guide.rs` | Reads XMLTV (plain or gzip) as it arrives, sends it to WittyTV in parts of at most 900 000 bytes, matches channels by id, name and call sign, remembers hand-made matches. |
| `tv.tuner` | `feature.rs` | The six calls of `features/tv.tuner.json`, which is also shipped as the module's contract. |
| Routes | `routes.rs`, `api.json` | The module's own routes; `/stream/{slot}` is host-only (`x-witty-auth: host`): apps and tickets get 404 WM3007. |
| Screens | `sources.rs`, `screens.json` | SDUI 9 pages and commands, drawn the same on every app. |

Rules held everywhere: `sourceId` is the tuner's id as a whole number in text; channels carry `tunerName`, `driver` and
`guideShift` (left out at 0); a logo is http or https only; no address, path or login appears in an answer, a refusal or
a log line shown to people (`fail::public_text`); refusals are `encrypted`, `busy`, `not-found`, `no-archive`,
`unreachable`. Overrides (number, name, guide and logo choices) and merges are WittyTV's and are not stored here. HTTP
clients use rustls with `ring` only (no aws-lc), so it builds for Windows without a C toolchain.

Idle costs nothing: no timer runs when nothing is tuned. The process starts on demand and stops after 2 minutes idle
(`busy()` is true only while a stream (its upstream too, for the grace after the last viewer), scan, check or guide read runs). The guide refreshes from a manifest job every 30
minutes, which reads only the sources due (default every 12 hours).

## Rows

"Done" means the behaviour exists and the named test (or the check) proves it. "Partial" says what is missing.

| Row | State | Proof or gap |
|---|---|---|
| TUN-001 encrypted help | done | `GET /help/encrypted`, source `wittytuner.help`, page `wittytuner-encrypted`; `the_screens_rows_draw_and_every_command_exists`. No brand names. |
| TUN-002 drivers | done | `GET /drivers`; `the_demo_tuner_is_off_until_the_owner_allows_it`. |
| TUN-003 discover | done (module half) | `GET /discover`, source `wittytuner.found`; demo offered once. Real network finders unproven here. |
| TUN-004 list tuners | done | `a_tuner_is_added_and_its_channels_answer_the_contract`. |
| TUN-005 add tuner | done | `passwords_are_masked_and_a_masked_one_keeps_the_stored`; `POST /tuners` and `POST /tuners/new/{driver}` (the form). |
| TUN-006 check settings | done | `a_source_that_cannot_be_read_says_what_kind_of_problem_it_is`. |
| TUN-007 change tuner | done | `passwords_are_masked_and_a_masked_one_keeps_the_stored`. |
| Change a tuner on its page | built, untested | Page `wittytuner-edit`, source `wittytuner.editForm`, command `wittytuner:tuner.update`; `a_tuners_form_shows_what_is_set`. |
| TUN-008 remove tuner | done | `deleting_a_tuner_forgets_its_guide`. |
| TUN-009 refresh | done | `a_changed_channel_id_keeps_its_record_and_a_vanished_one_is_kept_hidden`. Overrides are WittyTV's. |
| TUN-010 scan | partial | start/progress/finish proven (`a_scan_reports_progress_and_ends`); the DVB and BDA scan runs against a made-up card (`dvb/tests.rs`); real DVB, BDA, SAT>IP and network scans need hardware. |
| TUN-011 scan progress | done | `a_scan_reports_progress_and_ends`. |
| TUN-012 test a channel | done | `check.rs`: 8 seconds are read, the guard looks at them and FFprobe says what they hold. `testing_a_channel_says_what_arrived` tests a live HLS channel with the real FFmpeg, and one that is off the air. |
| TUN-013 list channels | done | `a_tuner_is_added_and_its_channels_answer_the_contract`. |
| TUN-014 show/hide all | done | `hiding_and_showing_channels_and_the_doctor`. |
| TUN-015..017 health check | done | `health.rs`. `a_channel_check_tries_every_channel_and_keeps_what_it_found`, `stopping_a_channel_check_ends_it_and_keeps_what_it_found`, over live HLS channels with the real FFmpeg. |
| TUN-018 edit a channel | WittyTV's | Not stored here. |
| TUN-019 bulk | done for the tuner | Enable/disable (`PUT /channels/enabled`, `PUT /tuners/{id}/channels/enabled`; the setup's `wittytuner:tuner.showAll`; `the_setup_wizard_steps_from_the_kind_to_the_end`). Renumber and merge belong to WittyTV, which owns overrides and merges; they are not built here. |
| TUN-020 duplicates | done for the tuner | The read-only list (`duplicates_group_by_name_and_health`). Merging belongs to WittyTV. |
| TUN-021..024 guide sources | done | `a_guide_goes_in_parts_that_rejoin_to_the_original_and_each_fits`, `a_gzipped_guide_is_read_too`, `guide_places_are_checked_and_never_shown_in_full`, `deleting_a_tuner_forgets_its_guide`. |
| TUN-025 guide ids | done | `GET /guides/ids` from `tv.guide.ingest` `ids`. |
| TUN-026 review | done | `channels_are_matched_to_the_guide_and_a_manual_match_is_remembered`. |
| TUN-029 add a found tuner | done | `POST /found/{key}`; the key is a hash of what was found, so no address is in a row. |
| TUN-030 setup step | done | The step (`extends.setup`) opens `wittytuner-setup`, a six-page wizard (below). **Skip for now** runs the catalogue's `setup.skip` and the last page's **Finish setup** runs `setup.done`, both for `{module: wittytuner, step: tv}`. `the_setup_wizard_steps_from_the_kind_to_the_end`, `the_pages_sources_commands_and_routes_agree_and_every_icon_exists`. The SDK's catalogue still marks both commands pending: a server that doesn't serve them yet answers 501, and `witty check` warns. |
| TUN-031 channels | done | `a_tuner_is_added_and_its_channels_answer_the_contract` validates against the contract. |
| BIM-139 keys never reach FFmpeg | done | `gate.rs` stands between FFmpeg and every stream over HTTP. `every_kind_of_key_is_refused`, `a_playlist_dressed_as_a_segment_is_refused`, `a_scrambled_segment_is_refused_and_a_clear_one_passes_whole`, `a_stream_that_turns_into_a_key_is_refused_for_good`, `ffmpeg_never_sees_a_key_that_comes_later`. |
| BIM-140 addresses stay out of FFmpeg | done | `every_address_is_rewritten`, `the_command_line_holds_only_the_gate`, `it_needs_its_secret`, `whatever_comes_out_names_only_the_gate` (random playlists). |
| BIM-141 what the stream's server needs | done | `the_server_gets_what_it_wants_to_see`, `a_login_is_not_sent_on_to_another_host`, `every_address_is_rewritten`. |
| BIM-142 internet and home kept apart | done | `from_the_internet_it_stays_there`, `at_home_it_refuses_a_cloud_hosts_own_address`. |
| BIM-143 DASH | done | `a_dash_stream_opens_at_home`, `dash_from_the_internet_is_refused`. |
| BIM-144 bounded names | done | `it_remembers_a_bounded_number`, `every_address_is_rewritten`. |
| BIM-181 guide from the broadcast | done | `mpegts::tests`: `eit`, `atsc_eit`, `vct`, `sdt`, `dvb_text_cases`, `guard_collects_guide`. |
| BIM-182 scrambling guard | done | `mpegts::tests`: `guard_stops_an_encrypted_stream`, `guard_ignores_null_packets`, `guard_passes_a_clear_stream_unchanged`. |
| BIM-134 clear alternatives | done | `clearAlternatives` on `tv.tuner` `channels` (`alternatives.rs`): channels that are encrypted or would play without sound (AC-4) list up to 8 same-station channels known clear, ranked call sign, the same over-the-air number (5.1 = 5-1; another programme such as 5.2 never counts), name; then healthy first; then ATSC 1.0 first. Tests `an_encrypted_atsc3_channel_gets_its_atsc1_twin`, `a_channel_with_unplayable_sound_gets_one`, `what_is_not_known_to_play_clear_is_never_offered`, `ranking_is_station_then_health_then_atsc1`, `at_most_eight_and_none_when_empty`, `another_programme_of_the_station_is_not_an_alternative`, `clear_alternatives_answer_the_contract`. Silent means AC-4 audio; the module cannot see the server's decoders or a run's findings. |
| BIM-135 unencrypted ATSC 3.0 plays | done | A network-tuner channel the device names as HEVC / AC-4 (`atsc3`) and does not mark protected is listed as ATSC 3.0, opens through the manager, streams through the stream route's body, and shows `clear` (the device checked it, and the host's `note` keeps it); the one the device marks protected is refused. Test `a_clear_atsc3_channel_plays_and_shows_clear` (`tests_playing.rs`, a fake device on 127.0.0.1).",
"| BIM-136 playlist channel checked by playing | done | A playlist channel with no licence lines shows `unknown`. The host's guard decides what a stream shows and reports it with `note`; the module never inspects the stream it hands over. Test `a_playlist_channel_is_found_clear_by_playing_it` (`tests_playing.rs`) stands in for the host: it opens through the manager, reads the stream to the end, runs wittytuner-core's guard (the same logic the host runs) over the bytes, and reports with `note`. A clear stream ends `clear`; a scrambled one is stopped by the guard, ends `encrypted`, and the next open is refused with problem code `encrypted`. Also proven through the real `note` call with the contract checked: test `a_hosts_note_through_the_contract_marks_a_played_channel` (`tests_host.rs`) runs the module as the child of a `witty-host`, calls `tv.tuner` `channels` and `note` as the server would (request and answer checked against `features/tv.tuner.json`), sees `unknown` become `clear` (and `encrypted` for a scrambled stream), and gets 400 `WM3002` for a malformed note. `open` is not called there: the host's egress never reaches 127.0.0.1.",

| TUN-032 open | done | Refusals and backups (`refused_opens_say_why_without_addresses`); the answer is the route alone (`an_open_answer_is_only_a_route_and_slots_cant_be_guessed`); a live HLS channel plays, a backup in place of a dead one: `a_live_channel_plays_as_mpeg_ts_until_a_key_appears`. |
| TUN-033 stream | partial | `GET /stream/{slot}` host-only (`the_stream_route_is_host_only`); a body once, release on end. Unproven against a host: no witty-host read test yet, as `witty-host` is not a dependency of this crate. |
| TUN-034 release | done | `release` drops the slot (frees the tuner); contract shape. |
| TUN-035 recheck | done | `asking_again_finds_a_key_that_came_later`. The gate (`gate.rs`) finds a key sooner, as FFmpeg reads the playlist. |
| TUN-036 note | done | `refused_opens_say_why_without_addresses` (encrypted then clear). |
| TUN-037 settings page | done | Screens `wittytuner` (tuners, found, kinds, guides, review) and `settings.json`. |
| TUN-038 setup wizard | done (screens) | Pages `wittytuner-setup` (kind: found devices, kinds, tuners already added, skip), `-setup-details` (the form), `-setup-channels`, `-setup-try`, `-setup-guide`, `-setup-done`, each with Back and Next rows from `wittytuner.setupNav`. The SDK has no `Answer` with `replace`/`go` yet, so one page per step, joined by routes; all rows are focusable lists, so a remote works. `the_setup_wizard_steps_from_the_kind_to_the_end`. |
| TUN-039 help route | done | Page `wittytuner-encrypted`. |
| TUN-057 refresh schedule | done | Job `guide-refresh` every 30 min; per source due after `guideRefreshHours`. |
| TUN-058 guide warning | done | `GuideView.warning` (stale over 2 days with an error, or ends within 12 hours). |
| TUN-062 doctor | done | `hiding_and_showing_channels_and_the_doctor`. |
| TUN-063 uninstall | done | `data_survives_a_restart_and_goes_with_an_uninstall`; `data.uninstall: ask`. |
| TUN-064 start-up | done | Sources start when first wanted, so starting costs nothing: `a_saved_tuner_plays_after_a_restart`; the demo tuner is offered only when the owner allows it: `the_demo_tuner_is_off_until_the_owner_allows_it`. |
| TUN-065 guide job | done | Manifest job, not a loop. |
| TUN-066 health workers | done | See TUN-015. |
| TUN-067 guide index cache | done | 30 s cache (`guide_index`), dropped when channels or guide change. |
| TUN-070 streams at once | done | `settings.json` and per-tuner `maxStreams`; `status_and_the_limit`. |
| TUN-089 setup row | done | See TUN-030: skipped is `setup.skip`, done is `setup.done`. `the_setup_wizard_steps_from_the_kind_to_the_end`. |
| TUN-090 overview | done | Section `overview` on the tuners page and the last setup page: tuners (on, not working), channels (shown, hidden, encrypted), working and failing, guide sources and matches. `the_overview_counts_tuners_channels_health_and_the_guide`. |
| TUN-091, 092 filters | done | Source params `group`, `country`, `language` (and `filter`, which holds several) on `wittytuner.channels`, applied on the server beside `q`; the tuner page's Filters rows open `wittytuner-filter`, whose choices are counted among what the other filters let through. `channels_are_filtered_by_group_country_and_language_on_the_server`, `filter_rows_offer_only_what_the_channels_have_and_lead_back_to_the_tuner`, `a_filter_reads_back_what_it_wrote`. SDK gap: `FilterBar` knows only the library filters (genre, decade, ...), not these, and `SearchBox` on a module page opens the global search, so the name/number search is a source param with no field drawn. |
| TUN-093 list actions | done for the tuner | Show/hide, check and scan are there. Renumber and merge belong to WittyTV. |
| TUN-094 guide review | done | Source `wittytuner.review` takes the best guess with one press; search is `GET /guides/search`. |
| TUN-095 logo picker | WittyTV's | Overrides are not stored here. |
| TUN-096 status labels | done | Tuner rows, the tuner page and the kinds list say how well the kind has been tried, from the driver's `status` (`a_tuner_says_how_well_its_kind_has_been_tried`). |
| TUN-097, 098 wizard and messages | done (screens) | Found devices and kinds are step 1; adding checks the settings first, and a refusal says what happened and what might help (`Problem.fix`); the try step shows the last try (played, or why not, with a link to the encrypted-channels page) and the tuner's own state (`the_setup_wizard_steps_from_the_kind_to_the_end`). The Problem text itself is drawn by the host, so how an app shows it is unproven here. |
| TUN-099 streams at once | done | `settings.json`. |
| TUN-100 manifest | done | `witty.json`, `witty check --strict`. |
| TUN-101 SDUI pages | done | `screens.json`, tested by `the_screens_rows_draw_and_every_command_exists`. |
| TUN-102 environment | done | The data folder comes from the SDK; `WMS_TUNER_COMMANDS=1` still allows the command driver. |
| TUN-103 store | done | JSON files; `data_survives_a_restart_and_goes_with_an_uninstall`. No 0.9 migration (by decision). |
| TUN-104, 105 workflows | done | Generated by `witty workflows --force` (`ci.yml`, `release.yml`). |
| TUN-106, 107 web and SDUI-writer scripts | not applicable | No web bundle and no TypeScript writer remain. |
| TUN-108 help text | done | `help.rs`, with a checked date, no product names. |
| TUN-109 internet playlist names | done | `guide::place_of` shows only the scheme and host; a playlist from the internet may only name web addresses. |

## Beyond Go

Features the Go module never had. One line each, with the tests that prove them.

- **One upstream per channel (`share.rs`).** A second viewer of a playing channel joins its source, so it takes no tuner and no provider connection; the tuner limit counts upstreams, not viewers. `two_viewers_of_one_channel_use_one_tuner`, `a_new_channel_is_refused_when_tuners_are_full_but_another_viewer_of_a_playing_one_is_not`.
- **Archive streams stay one per viewer.** `an_archive_is_one_per_viewer`.
- **A slow viewer never stalls a fast one.** Each viewer has a bounded queue (4 MiB); one that falls behind drops its backlog and starts again at the next PAT. `a_slow_viewer_skips_ahead_and_never_stalls_a_fast_one`.
- **A late joiner starts decodable.** It waits for the next PAT and gets the latest PAT and PMT first; with no PAT in sight it starts anyway with the tables it knows. `a_late_joiners_first_bytes_are_the_tables`, `a_viewer_with_no_pat_in_sight_starts_anyway`, `unaligned_bytes_are_cut_into_whole_packets`.
- **The upstream closes after the last viewer and a 5 second grace.** One sleep that starts when the last viewer goes (no timer while idle); a viewer who returns inside it cancels it. `the_upstream_closes_after_the_last_viewer_and_the_grace_period`.
- **A source that ends or fails ends every viewer and frees its tuner at once.** `a_source_that_ends_ends_every_viewer_and_frees_the_tuner`; a channel found encrypted is not joined (`a_channel_that_turns_out_to_be_encrypted_is_not_joined`).
- **Scheduled channel-list refresh (job `channels-refresh`, hourly tick).** Playlists, providers and network tuners are read again when their list is older than the setting `channelRefreshHours` (default 24, 0 is off). `a_stale_channel_list_is_read_again_by_the_job`.
- **Scheduled health pass (job `channels-health`, 6 hourly tick).** A light pass over IPTV and provider channels every `healthCheckDays` (default 3, 0 is off): one channel at a time, only while nothing is open, never on a tuner that streams only one channel, stalest first; a source where every channel fails is taken to be down and counts for nothing. `a_pass_tries_nothing_while_a_channel_plays`, `a_pass_never_takes_a_tuners_last_stream_and_waits_for_its_interval`, `a_source_that_is_down_hides_nothing`.
- **Dead channels hide themselves and come back.** Dead for `hideDeadAfterPasses` passes in a row (default 3, 0 never hides) hides a channel ("Hidden because it stopped working"); a pass that finds it alive shows it again. `a_dead_channel_is_hidden_after_enough_passes_and_comes_back`.
- **An administrator's override sticks.** Showing a channel the module hid keeps it shown for good; a channel hidden by hand is never shown by the module. `an_admin_override_sticks_and_a_manual_hide_stays`.
- **The schedule is declared.** The jobs and the three settings are in `witty.json` and `settings.json`; the defaults match the code. `the_schedule_is_declared_with_settings_that_match_the_defaults`.

## Gaps in the contracts

- `tv.tuner` `open` has no field for an FFmpeg input, so every stream is copied to MPEG-TS first (needs FFmpeg).
- `backups` is a boolean in the contract. This module accepts a list of channel ids and tries them in order; `true`
  alone names none.
- The emit type must match `^[a-z][a-z0-9-]{0,63}$`, so the event is `channels-changed`, not `channelsChanged`.
- The catalogue's `setup.skip` and `setup.done` are still marked pending: the pages offer them, and a server that doesn't serve them yet answers 501.
- SDUI 9 has no `Answer` with `replace`/`go` yet, so the wizard is one page per step.
- A guide source of the owner's own is a source id of its own, not tied to a tuner.

## Windows

Built with `ring` only; `cargo check --target x86_64-pc-windows-msvc` is the check. The `dvb` and `v4l2` drivers are
Linux only; capture cards, network tuners and digital tuner cards (`bda`) are the Windows kinds. The workspace
compiles on Windows; it has not been run there, and no tuner card has been tried. The symbol rate is given to
the card's driver in thousands, which Microsoft's pages and existing programs disagree on: check it with a card.

## Fake tuner

`crates/faketuner` is a `tv.tuner` module for tests of whoever watches through it (RT4-178 to 183). Its folder is
`crates/faketuner/module`. Releases build only the `wittytuner` program, so it is never packaged.

## Unproven (needs real hardware or services)

DVB, SAT>IP and network tuner scans and streams from real devices; the host's own read of the stream route.

## Check results (last run)

`cargo fmt --check`, `cargo clippy --all-targets -- -D warnings`, `cargo test` and `witty check --strict` pass.
`witty test` (built from the `wittytv-features` SDK, which knows feature contracts) passes except: the contract examples
for `tv.tuner` `open` and `recheck` name a channel and a slot that the harness has not created, so they answer
`not-found` (a contract/fixture gap, not a module fault). The memory limit was lowered to 128 MB for that test.
`cargo check --target x86_64-pc-windows-msvc` cannot be done from this Mac: `ring` compiles C with a Windows-targeting
clang, which is absent; the Windows CI or `windows-pc` has to confirm it.

## For the second SDK pin

Nothing here waits for it: only the pins in `crates/wittytuner/Cargo.toml` and `crates/faketuner/Cargo.toml` move.
