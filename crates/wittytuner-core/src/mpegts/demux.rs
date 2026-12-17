// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 WittyWilla and contributors

use std::collections::HashMap;

use super::Header;

const fn make_table() -> [u32; 256] {
    let mut t = [0u32; 256];
    let mut i = 0;
    while i < 256 {
        let mut crc = (i as u32) << 24;
        let mut k = 0;
        while k < 8 {
            crc = if crc & 0x8000_0000 != 0 { (crc << 1) ^ 0x04c1_1db7 } else { crc << 1 };
            k += 1;
        }
        t[i] = crc;
        i += 1;
    }
    t
}

static TABLE: [u32; 256] = make_table();

/// What the checksum of a whole long-form section (with its CRC) comes to.
pub const CRC32_OK: u32 = 0;

/// The MPEG-2 section checksum.
pub fn crc32(b: &[u8]) -> u32 {
    let mut crc = 0xffff_ffffu32;
    for &c in b {
        crc = (crc << 8) ^ TABLE[((crc >> 24) as u8 ^ c) as usize];
    }
    crc
}

/// The longest private section allowed by the standard.
const MAX_SECTION: usize = 4096;

/// Puts sections back together from packets of the PIDs it is asked for.
#[derive(Debug, Clone)]
pub struct Demux {
    wanted: [u64; 128],
    partial: HashMap<u16, Vec<u8>>,
}

impl Demux {
    /// Follows these PIDs.
    pub fn new(pids: &[u16]) -> Self {
        let mut d = Demux { wanted: [0; 128], partial: HashMap::new() };
        for &p in pids {
            d.add(p);
        }
        d
    }

    /// Starts following another PID.
    pub fn add(&mut self, pid: u16) {
        let p = (pid & 0x1fff) as usize;
        self.wanted[p / 64] |= 1 << (p % 64);
    }

    /// Whether this PID is followed.
    pub fn wants(&self, pid: u16) -> bool {
        let p = (pid & 0x1fff) as usize;
        self.wanted[p / 64] & (1 << (p % 64)) != 0
    }

    /// Takes one parsed packet; `on` is called with the PID and bytes of every complete, valid section.
    /// The section is only lent: copy it to keep it.
    pub fn feed(&mut self, h: &Header<'_>, on: &mut dyn FnMut(u16, &[u8])) {
        if !self.wants(h.pid) || !h.has_payload || h.scrambled {
            return;
        }
        let mut data = h.payload;
        if h.start {
            let Some((&ptr, rest)) = data.split_first() else { return };
            let ptr = ptr as usize;
            if ptr > rest.len() {
                self.partial.remove(&h.pid);
                return;
            }
            let (tail, new) = rest.split_at(ptr);
            if self.partial.get(&h.pid).is_some_and(|p| !p.is_empty()) {
                self.append(h.pid, tail, on);
            }
            self.partial.remove(&h.pid);
            data = new;
        } else if !self.partial.contains_key(&h.pid) {
            return;
        }
        self.append(h.pid, data, on);
    }

    fn append(&mut self, pid: u16, data: &[u8], on: &mut dyn FnMut(u16, &[u8])) {
        let mut stored = self.partial.remove(&pid);
        let consumed = match &mut stored {
            Some(buf) => {
                buf.extend_from_slice(data);
                sections(pid, buf, on)
            }
            None => sections(pid, data, on),
        };
        let Some(consumed) = consumed else { return };
        match stored {
            Some(mut buf) => {
                buf.drain(..consumed);
                if !buf.is_empty() {
                    self.partial.insert(pid, buf);
                }
            }
            None => {
                if consumed < data.len() {
                    self.partial.insert(pid, data[consumed..].to_vec());
                }
            }
        }
    }
}

/// Emits the complete sections at the start of `buf`; returns how much was used, or `None` when the
/// rest is to be thrown away (stuffing, or a section too long to be real).
fn sections(pid: u16, buf: &[u8], on: &mut dyn FnMut(u16, &[u8])) -> Option<usize> {
    let mut at = 0;
    while buf.len() - at >= 3 {
        let b = &buf[at..];
        if b[0] == 0xff {
            return None; // stuffing to the end of the packet
        }
        let n = 3 + ((usize::from(b[1] & 0x0f) << 8) | usize::from(b[2]));
        if n > MAX_SECTION {
            return None;
        }
        if b.len() < n {
            break;
        }
        if valid_section(&b[..n]) {
            on(pid, &b[..n]);
        }
        at += n;
    }
    Some(at)
}

/// Checks the checksum when the section has one. Long-form sections end in a CRC; the table ids for
/// DVB's TDT/TOT and a few others are short and have none.
fn valid_section(b: &[u8]) -> bool {
    if b[1] & 0x80 == 0 {
        return true;
    }
    b.len() >= 12 && crc32(b) == CRC32_OK
}
