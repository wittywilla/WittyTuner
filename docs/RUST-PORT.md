# WittyTuner: the module layer in Rust (`crates/wittytuner`)

The driver and parser half is `crates/wittytuner-core`, see [RUST-PORT-CORE.md](RUST-PORT-CORE.md). This is the module
half: one process, `wittytuner`, for module API 7. Every test uses fakes (a fake server, playlists and guides in a
temporary folder); nothing plays sound, touches a real tuner or a media folder, or uses port 9797.

## Build facts

- HTTP clients use rustls with `ring` only (no aws-lc), so the crate builds for Windows without a C toolchain.
- `cargo check --target x86_64-pc-windows-msvc` cannot complete on the Mac (`ring` needs a Windows-targeting clang). Windows CI or `windows-pc` has to confirm it.
- `crates/faketuner` is a `tv.tuner` module for tests of whoever watches through it. Its folder is `crates/faketuner/module`. Releases build only the `wittytuner` program, so it is never packaged.
- The contract examples for `tv.tuner` `open` and `recheck` name a channel and a slot the `witty test` harness has not created, so they answer `not-found`. This is a fixture gap, not a module fault.

## Open

- TUN-010, scans: the DVB and BDA scans run only against a made-up card. Real DVB, BDA, SAT>IP and network scans need hardware.
- TUN-033, the stream route: no read test against a host yet, as `witty-host` is not a dependency of this crate.
- Change a tuner on its page (`wittytuner-edit`, `tuner.update`): built, untested.
- Channel editing, renumbering, merging and logo choice are WittyTV's. They are not built here.
- Unproven: DVB, SAT>IP and network tuner scans and streams from real devices, and the host's own read of the stream route.
- Windows: the crate has not been run on Windows, and no tuner card has been tried.

## Gaps in the contracts

- `tv.tuner` `open` has no field for an FFmpeg input, so every stream is copied to MPEG-TS first (needs FFmpeg).
- `backups` is a boolean in the contract. This module accepts a list of channel ids and tries them in order; `true` alone names none.
- The emit type must match `^[a-z][a-z0-9-]{0,63}$`, so the event is `channels-changed`, not `channelsChanged`.
- The catalogue's `setup.skip` and `setup.done` are still marked pending: the pages offer them, and a server that doesn't serve them yet answers 501.
- SDUI 9 has no `Answer` with `replace`/`go` yet, so the wizard is one page per step.
- A guide source of the owner's own is a source id of its own, not tied to a tuner.

## Windows

Built with `ring` only. The `dvb` and `v4l2` drivers are Linux only; capture cards, network tuners and digital tuner cards (`bda`) are the Windows kinds. The symbol rate is given to the card's driver in thousands, which Microsoft's pages and existing programs disagree on: check it with a card.

## For the second SDK pin

Nothing here waits for it: only the pins in `crates/wittytuner/Cargo.toml` and `crates/faketuner/Cargo.toml` move.
