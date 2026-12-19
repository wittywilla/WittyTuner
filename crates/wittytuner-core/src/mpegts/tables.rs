// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 WittyWilla and contributors

use std::time::Duration;

use jiff::Timestamp;

use super::text::{dvb_text, multiple_string};

fn u16at(s: &[u8], i: usize) -> u16 {
    (u16::from(s[i]) << 8) | u16::from(s[i + 1])
}

fn pid_at(s: &[u8], i: usize) -> u16 {
    (u16::from(s[i] & 0x1f) << 8) | u16::from(s[i + 1])
}

/// Where a section's content ends (before its CRC), from its own length field.
fn section_end(s: &[u8]) -> usize {
    (3 + ((usize::from(s[1] & 0x0f) << 8) | usize::from(s[2]))).saturating_sub(4)
}

/// One entry of the PAT.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Program {
    /// The programme (service) number.
    pub number: u16,
    /// The PID of its PMT.
    pub pmt_pid: u16,
}

/// Reads a Program Association Table section.
pub fn parse_pat(s: &[u8]) -> Vec<Program> {
    let mut out = Vec::new();
    if s.len() < 12 || s[0] != 0 {
        return out;
    }
    let end = section_end(s);
    let mut i = 8;
    while i + 4 <= end && i + 4 <= s.len() {
        let n = u16at(s, i);
        if n != 0 {
            out.push(Program { number: n, pmt_pid: pid_at(s, i + 2) });
        }
        i += 4;
    }
    out
}

/// An elementary stream in a PMT.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ES {
    /// The stream type.
    pub stream_type: u8,
    /// Its PID.
    pub pid: u16,
}

/// Says what a programme is made of.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PMT {
    /// The programme number.
    pub program: u16,
    /// The PID that carries the clock.
    pub pcr: u16,
    /// Its streams.
    pub streams: Vec<ES>,
    /// A conditional access descriptor: the programme may be encrypted.
    pub ca: bool,
}

const CA_DESCRIPTOR: u8 = 0x09;

/// Reads a Program Map Table section.
pub fn parse_pmt(s: &[u8]) -> Option<PMT> {
    if s.len() < 16 || s[0] != 2 {
        return None;
    }
    let end = section_end(s);
    if end > s.len() {
        return None;
    }
    let mut p = PMT { program: u16at(s, 3), pcr: pid_at(s, 8), ..Default::default() };
    let info = (usize::from(s[10] & 0x0f) << 8) | usize::from(s[11]);
    let mut i = 12;
    if i + info > end {
        return None;
    }
    p.ca = has_descriptor(&s[i..i + info], CA_DESCRIPTOR);
    i += info;
    while i + 5 <= end {
        let es = ES { stream_type: s[i], pid: pid_at(s, i + 1) };
        let n = (usize::from(s[i + 3] & 0x0f) << 8) | usize::from(s[i + 4]);
        i += 5;
        if i + n > end {
            return None;
        }
        if has_descriptor(&s[i..i + n], CA_DESCRIPTOR) {
            p.ca = true;
        }
        i += n;
        p.streams.push(es);
    }
    Some(p)
}

fn has_descriptor(mut b: &[u8], tag: u8) -> bool {
    while b.len() >= 2 {
        let n = b[1] as usize;
        if b[0] == tag {
            return true;
        }
        if 2 + n > b.len() {
            return false;
        }
        b = &b[2 + n..];
    }
    false
}

impl PMT {
    /// Whether a programme has a picture (radio services do not).
    pub fn has_video(&self) -> bool {
        self.streams.iter().any(|e| matches!(e.stream_type, 0x01 | 0x02 | 0x10 | 0x1b | 0x24 | 0x80 | 0xea))
    }

    /// Guesses from the codec: only MPEG-4 and later usually mean HD here.
    pub fn hd(&self) -> bool {
        self.streams.iter().any(|e| e.stream_type == 0x1b || e.stream_type == 0x24)
    }
}

/// An entry of DVB's SDT.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Service {
    /// The service id (the programme number).
    pub id: u16,
    /// Its name.
    pub name: String,
    /// Who provides it.
    pub provider: String,
    /// The service type.
    pub service_type: u8,
    /// Conditional access: encrypted.
    pub free_ca: bool,
}

fn for_descriptors(mut b: &[u8], mut f: impl FnMut(u8, &[u8])) {
    while b.len() >= 2 {
        let n = b[1] as usize;
        if 2 + n > b.len() {
            return;
        }
        f(b[0], &b[2..2 + n]);
        b = &b[2 + n..];
    }
}

/// Reads a Service Description Table section.
pub fn parse_sdt(s: &[u8]) -> Vec<Service> {
    let mut out = Vec::new();
    if s.len() < 15 || (s[0] != 0x42 && s[0] != 0x46) {
        return out;
    }
    let end = section_end(s);
    if end > s.len() {
        return out;
    }
    let mut i = 11;
    while i + 5 <= end {
        let mut sv = Service { id: u16at(s, i), free_ca: s[i + 3] & 0x10 != 0, ..Default::default() };
        let n = (usize::from(s[i + 3] & 0x0f) << 8) | usize::from(s[i + 4]);
        i += 5;
        if i + n > end {
            break;
        }
        for_descriptors(&s[i..i + n], |tag, d| {
            if tag == 0x48 && d.len() >= 3 {
                sv.service_type = d[0];
                let pl = d[1] as usize;
                if 2 + pl < d.len() {
                    sv.provider = dvb_text(&d[2..2 + pl]);
                    let nl = d[2 + pl] as usize;
                    if 3 + pl + nl <= d.len() {
                        sv.name = dvb_text(&d[3 + pl..3 + pl + nl]);
                    }
                }
            }
        });
        i += n;
        out.push(sv);
    }
    out
}

/// A programme from the broadcast's own guide.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Event {
    /// The DVB service, or the ATSC source id when `atsc` is set.
    pub service_id: u16,
    /// An ATSC event.
    pub atsc: bool,
    /// When it starts.
    pub start: Timestamp,
    /// How long it lasts.
    pub duration: Duration,
    /// Its title.
    pub title: String,
    /// Its short description.
    pub desc: String,
    /// The minimum age, as text ("12"), if the broadcast says.
    pub rating: String,
}

/// Reads a DVB Event Information Table section.
pub fn parse_eit(s: &[u8]) -> Vec<Event> {
    let mut out = Vec::new();
    if s.len() < 18 || !(0x4e..=0x6f).contains(&s[0]) {
        return out;
    }
    let end = section_end(s);
    if end > s.len() {
        return out;
    }
    let service = u16at(s, 3);
    let mut i = 14;
    while i + 12 <= end {
        let start = mjd_time(&s[i + 2..i + 7]);
        let duration = bcd_duration(&s[i + 7..i + 10]);
        let n = (usize::from(s[i + 10] & 0x0f) << 8) | usize::from(s[i + 11]);
        i += 12;
        if i + n > end {
            break;
        }
        let (mut title, mut desc, mut rating) = (String::new(), String::new(), String::new());
        for_descriptors(&s[i..i + n], |tag, d| match tag {
            // short event
            0x4d if d.len() >= 5 => {
                let tl = d[3] as usize;
                if 4 + tl < d.len() {
                    title = dvb_text(&d[4..4 + tl]);
                    let dl = d[4 + tl] as usize;
                    if 5 + tl + dl <= d.len() {
                        desc = dvb_text(&d[5 + tl..5 + tl + dl]);
                    }
                }
            }
            // parental rating: minimum age = value + 3
            0x55 if d.len() >= 4 && d[3] > 0 && d[3] <= 0x0f => rating = (u32::from(d[3]) + 3).to_string(),
            _ => {}
        });
        i += n;
        if let (false, Some(start)) = (title.is_empty(), start) {
            out.push(Event { service_id: service, atsc: false, start, duration, title, desc, rating });
        }
    }
    out
}

fn mjd_time(b: &[u8]) -> Option<Timestamp> {
    let mjd = i64::from(u16at(b, 0));
    if mjd == 0xffff {
        return None;
    }
    let (h, m, s) = (bcd(b[2]), bcd(b[3]), bcd(b[4]));
    // MJD 40587 is 1970-01-01.
    Timestamp::from_second((mjd - 40587) * 86400 + h * 3600 + m * 60 + s).ok()
}

fn bcd(b: u8) -> i64 {
    i64::from(b >> 4) * 10 + i64::from(b & 0x0f)
}

fn bcd_duration(b: &[u8]) -> Duration {
    Duration::from_secs((bcd(b[0]) * 3600 + bcd(b[1]) * 60 + bcd(b[2])) as u64)
}

/// An entry of ATSC's channel table.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct VirtualChannel {
    /// The short name.
    pub name: String,
    /// The major channel number.
    pub major: u16,
    /// The minor channel number.
    pub minor: u16,
    /// The MPEG programme number.
    pub program: u16,
    /// The ATSC source id.
    pub source_id: u16,
    /// access_controlled: encrypted.
    pub encrypted: bool,
    /// Hidden from channel lists.
    pub hidden: bool,
    /// The service type.
    pub service_type: u8,
}

/// Reads a terrestrial or cable Virtual Channel Table section.
pub fn parse_vct(s: &[u8]) -> Vec<VirtualChannel> {
    let mut out = Vec::new();
    if s.len() < 16 || (s[0] != 0xc8 && s[0] != 0xc9) {
        return out;
    }
    let end = section_end(s);
    if end > s.len() {
        return out;
    }
    let n = s[9] as usize;
    let mut i = 10;
    let mut k = 0;
    while k < n && i + 32 <= end {
        let name: String =
            char::decode_utf16((0..7).map(|j| u16at(s, i + 2 * j)).filter(|&v| v != 0)).map(|r| r.unwrap_or('\u{fffd}')).collect();
        let w = u32::from_be_bytes([s[i + 14], s[i + 15], s[i + 16], s[i + 17]]);
        out.push(VirtualChannel {
            name,
            major: ((w >> 18) & 0x3ff) as u16,
            minor: ((w >> 8) & 0x3ff) as u16,
            program: u16at(s, i + 24),
            encrypted: s[i + 26] & 0x20 != 0,
            hidden: s[i + 26] & 0x10 != 0,
            service_type: s[i + 27] & 0x3f,
            source_id: u16at(s, i + 28),
        });
        let dl = (usize::from(s[i + 30] & 0x03) << 8) | usize::from(s[i + 31]);
        i += 32 + dl;
        k += 1;
    }
    out
}

/// Lists the PIDs of the ATSC event tables (EIT-0, EIT-1...).
pub fn parse_mgt(s: &[u8]) -> Vec<u16> {
    let mut out = Vec::new();
    if s.len() < 17 || s[0] != 0xc7 {
        return out;
    }
    let end = section_end(s);
    if end > s.len() {
        return out;
    }
    let n = usize::from(u16at(s, 9));
    let mut i = 11;
    let mut k = 0;
    while k < n && i + 11 <= end {
        let typ = u16at(s, i);
        let pid = pid_at(s, i + 2);
        let dl = (usize::from(s[i + 9] & 0x0f) << 8) | usize::from(s[i + 10]);
        i += 11 + dl;
        if (0x0100..=0x017f).contains(&typ) {
            out.push(pid);
        }
        k += 1;
    }
    out
}

/// 1980-01-06 as Unix seconds. ATSC times count seconds from it, ahead of UTC by the leap seconds since
/// then (18 today; the broadcast also states the number in the STT, and a few seconds matter little in
/// a guide).
pub const GPS_EPOCH: i64 = 315_964_800 - 18;

/// Reads an ATSC Event Information Table section.
pub fn parse_atsc_eit(s: &[u8]) -> Vec<Event> {
    let mut out = Vec::new();
    if s.len() < 14 || s[0] != 0xcb {
        return out;
    }
    let end = section_end(s);
    if end > s.len() {
        return out;
    }
    let source = u16at(s, 3);
    let n = s[9] as usize;
    let mut i = 10;
    let mut k = 0;
    while k < n && i + 10 <= end {
        let start = u32::from_be_bytes([s[i + 2], s[i + 3], s[i + 4], s[i + 5]]);
        let length = (usize::from(s[i + 6] & 0x0f) << 16) | (usize::from(s[i + 7]) << 8) | usize::from(s[i + 8]);
        let tl = s[i + 9] as usize;
        i += 10;
        if i + tl + 2 > end {
            break;
        }
        let title = multiple_string(&s[i..i + tl]);
        i += tl;
        let dl = (usize::from(s[i] & 0x0f) << 8) | usize::from(s[i + 1]);
        i += 2 + dl;
        if !title.is_empty()
            && let Ok(start) = Timestamp::from_second(i64::from(start) + GPS_EPOCH)
        {
            out.push(Event {
                service_id: source,
                atsc: true,
                start,
                duration: Duration::from_secs(length as u64),
                title,
                desc: String::new(),
                rating: String::new(),
            });
        }
        k += 1;
    }
    out
}
