// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 WittyWilla and contributors

//! Helpers that build transport streams for tests (here and in the drivers' tests).

use bytes::Bytes;

use super::{PACKET_SIZE, crc32};
use crate::tuner::ByteStream;

/// Adds the length and checksum to a long-form section.
pub(crate) fn section(table: u8, ext: u16, body: &[u8]) -> Vec<u8> {
    let mut s = vec![table, 0xb0, 0, (ext >> 8) as u8, ext as u8, 0xc1, 0, 0];
    s.extend_from_slice(body);
    let n = s.len() - 3 + 4;
    s[1] |= (n >> 8) as u8;
    s[2] = n as u8;
    let crc = crc32(&s);
    s.extend(crc.to_be_bytes());
    s
}

/// Splits a section into TS packets.
pub(crate) fn packets(pid: u16, mut sec: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut first = true;
    let mut cc = 0u8;
    while !sec.is_empty() {
        let mut p = [0xffu8; PACKET_SIZE];
        p[0] = 0x47;
        p[1] = (pid >> 8) as u8;
        p[2] = pid as u8;
        p[3] = 0x10 | cc;
        cc = (cc + 1) & 0x0f;
        let mut off = 4;
        if first {
            p[1] |= 0x40;
            p[4] = 0;
            off = 5;
            first = false;
        }
        let n = sec.len().min(PACKET_SIZE - off);
        p[off..off + n].copy_from_slice(&sec[..n]);
        sec = &sec[n..];
        out.extend_from_slice(&p);
    }
    out
}

/// A whole section in one packet (the start of a payload unit), padded with 0xff.
pub(crate) fn sec_packet(pid: u16, sec: &[u8]) -> Vec<u8> {
    let mut p = vec![0xffu8; PACKET_SIZE];
    p[..5].copy_from_slice(&[0x47, 0x40 | (pid >> 8) as u8, pid as u8, 0x10, 0]);
    p[5..5 + sec.len()].copy_from_slice(sec);
    p
}

/// A packet of filler on `pid`, scrambled or not.
pub(crate) fn ts_packet(pid: u16, scrambled: bool) -> Vec<u8> {
    let mut p = vec![0x47u8; PACKET_SIZE];
    p[1] = (pid >> 8) as u8;
    p[2] = pid as u8;
    p[3] = 0x10;
    if scrambled {
        p[3] |= 0x80;
    }
    p
}

/// A stream that hands `data` over in chunks of `size` bytes.
pub(crate) fn chunked(data: Vec<u8>, size: usize) -> ByteStream {
    let b = Bytes::from(data);
    let chunks: Vec<std::io::Result<Bytes>> = (0..b.len()).step_by(size).map(|i| Ok(b.slice(i..(i + size).min(b.len())))).collect();
    Box::pin(futures_util::stream::iter(chunks))
}
