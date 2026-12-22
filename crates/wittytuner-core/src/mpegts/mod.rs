// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 WittyWilla and contributors

//! Reads the parts of an MPEG transport stream a TV tuner needs: the scrambling bits, what the stream
//! says it carries (PAT, PMT, SDT, ATSC VCT) and the programme guide inside it (DVB EIT, ATSC PSIP).
//!
//! It never decrypts anything. Scrambled packets are only counted, so that a stream can be refused.

mod demux;
mod filter;
mod guard;
mod tables;
mod text;

#[cfg(test)]
mod tests;
#[cfg(test)]
pub(crate) mod testutil;

pub use demux::{CRC32_OK, Demux, crc32};
pub use filter::ProgramFilter;
pub use guard::{Guard, GuardHandle, is_scrambled};
pub use tables::{
    ES, Event, GPS_EPOCH, PMT, Program, Service, VirtualChannel, parse_atsc_eit, parse_eit, parse_mgt, parse_pat, parse_pmt, parse_sdt,
    parse_vct,
};
pub use text::{dvb_text, multiple_string};

/// The size of one transport stream packet.
pub const PACKET_SIZE: usize = 188;

/// The PID of the Program Association Table.
pub const PID_PAT: u16 = 0x0000;
/// The PID of DVB's Service Description Table.
pub const PID_SDT: u16 = 0x0011;
/// The PID of DVB's Event Information Table.
pub const PID_EIT: u16 = 0x0012;
/// The PID of ATSC's PSIP tables.
pub const PID_PSIP: u16 = 0x1FFB;

/// What a packet's first four bytes say.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Header<'a> {
    /// The packet's PID.
    pub pid: u16,
    /// A payload unit starts in this packet.
    pub start: bool,
    /// The scrambling control bits are set.
    pub scrambled: bool,
    /// There is a payload.
    pub has_payload: bool,
    /// The payload (empty when there is none).
    pub payload: &'a [u8],
}

/// Reads one packet. `None` for anything out of sync (or marked with a transport error).
pub fn parse_packet(p: &[u8]) -> Option<Header<'_>> {
    if p.len() < PACKET_SIZE || p[0] != 0x47 {
        return None;
    }
    if p[1] & 0x80 != 0 {
        return None; // transport error
    }
    let ctl = (p[3] >> 4) & 3;
    let mut off = 4usize;
    if ctl & 2 != 0 {
        off += 1 + p[4] as usize;
    }
    let (has_payload, payload) = if ctl & 1 != 0 && off < PACKET_SIZE { (true, &p[off..PACKET_SIZE]) } else { (false, &p[..0]) };
    Some(Header {
        pid: (u16::from(p[1] & 0x1f) << 8) | u16::from(p[2]),
        start: p[1] & 0x40 != 0,
        scrambled: p[3] & 0xc0 != 0,
        has_payload,
        payload,
    })
}

/// Walks a buffer packet by packet, finding the next sync byte when sync is lost. `carry` holds a
/// packet cut short by the end of the previous chunk (at most 187 bytes, allocated once).
pub(crate) fn for_each_packet(carry: &mut Vec<u8>, mut b: &[u8], f: &mut dyn FnMut(&[u8])) {
    if !carry.is_empty() {
        let need = PACKET_SIZE - carry.len();
        if b.len() < need {
            carry.extend_from_slice(b);
            return;
        }
        carry.extend_from_slice(&b[..need]);
        f(carry);
        carry.clear();
        b = &b[need..];
    }
    while b.len() >= PACKET_SIZE {
        if b[0] != 0x47 {
            // Lost sync: look for the next packet start.
            let i = b[1..].iter().position(|&c| c == 0x47).map_or(b.len(), |p| p + 1);
            b = &b[i..];
            continue;
        }
        f(&b[..PACKET_SIZE]);
        b = &b[PACKET_SIZE..];
    }
    if !b.is_empty() {
        carry.clear();
        carry.extend_from_slice(b);
    }
}
