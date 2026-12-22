// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 WittyWilla and contributors

//! WittyTuner's drivers and parsers: network tuners, M3U playlists and single streams, Linux DVB, V4L2
//! capture, Windows and macOS capture devices, SAT>IP, external backends over open protocols and a custom
//! command, plus the MPEG-TS, guide (XMLTV) and channel-matching code they share.
//!
//! A driver lists channels and opens one as either raw MPEG-TS (a [`ByteStream`]) or FFmpeg input options.
//! Encrypted and copy-protected channels are detected and refused: nothing here decrypts or bypasses
//! anything.
//!
//! Cancellation is by dropping the future (what Go did with a context). Dropping a [`Stream`] closes it.

pub mod backend;
pub mod bda;
pub mod capture;
pub mod catchup;
pub mod command;
pub mod demo;
pub mod dish;
pub mod dvb;
pub mod error;
pub mod gate;
pub mod helperenv;
pub mod hls;
pub mod iptv;
pub mod matching;
pub mod mpegts;
pub mod network;
pub mod noaddress;
pub mod programs;
pub mod satip;
pub mod scanmux;
pub mod settings;
#[cfg(test)]
pub(crate) mod testhttp;
pub mod tls;
pub mod tuner;
pub mod v4l2;
pub mod xmltv;
pub mod xtream;

pub use error::{Error, Result};
pub use programs::{Programs, SystemPrograms};
pub use tuner::*;
