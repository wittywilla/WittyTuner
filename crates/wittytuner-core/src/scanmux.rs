// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 WittyWilla and contributors

//! Reads a whole multiplex for a while and works out its channels from what the stream says: PAT and PMT
//! always, plus DVB's SDT or ATSC's VCT for names. Encrypted services are listed, marked.

use std::collections::HashMap;
use std::time::Duration;

use bytes::Bytes;
use futures_core::Stream;
use futures_util::StreamExt;

use crate::mpegts::{
    Demux, PACKET_SIZE, PID_PAT, PID_PSIP, PID_SDT, PMT, Program, Service, VirtualChannel, for_each_packet, parse_packet, parse_pat,
    parse_pmt, parse_sdt, parse_vct,
};

/// One programme found in a multiplex.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MuxService {
    /// The programme number.
    pub program: u16,
    /// The PID of its PMT.
    pub pmt: u16,
    /// The PIDs it uses: the PMT, the clock, then its streams.
    pub pids: Vec<u16>,
    /// Its name.
    pub name: String,
    /// Who provides it.
    pub provider: String,
    /// Probably high definition.
    pub hd: bool,
    /// Has no picture.
    pub radio: bool,
    /// Why it is encrypted ("" = it isn't marked).
    pub encrypted: String,
    /// ATSC major channel number (0 = none).
    pub major: u16,
    /// ATSC minor channel number.
    pub minor: u16,
    /// ATSC source id.
    pub source: u16,
}

impl MuxService {
    /// Picks what a viewer would dial.
    pub fn number(&self, fallback: &str) -> String {
        if self.major > 0 { format!("{}.{}", self.major, self.minor) } else { fallback.to_string() }
    }
}

#[derive(Default)]
struct State {
    pat: Vec<Program>,
    pmts: HashMap<u16, PMT>,
    sdt: HashMap<u16, Service>,
    vct: HashMap<u16, VirtualChannel>,
}

impl State {
    fn complete(&self) -> bool {
        !self.pat.is_empty()
            && self
                .pat
                .iter()
                .all(|p| self.pmts.contains_key(&p.number) && (self.sdt.contains_key(&p.number) || self.vct.contains_key(&p.number)))
    }
}

/// Reads `r` for up to `wait` (stopping early when everything the PAT lists is known) and says which
/// services it carries, in programme order. Dropping the future cancels the scan.
pub async fn scan_mux<S>(mut r: S, wait: Duration) -> Vec<MuxService>
where
    S: Stream<Item = std::io::Result<Bytes>> + Unpin,
{
    let mut st = State::default();
    let mut d = Demux::new(&[PID_PAT, PID_SDT, PID_PSIP]);
    let mut carry: Vec<u8> = Vec::with_capacity(PACKET_SIZE);
    let deadline = tokio::time::Instant::now() + wait;
    while !st.complete() {
        let Ok(Some(Ok(b))) = tokio::time::timeout_at(deadline, r.next()).await else { break };
        let mut add = Vec::new();
        for_each_packet(&mut carry, &b, &mut |p| {
            if let Some(h) = parse_packet(p) {
                d.feed(&h, &mut |pid, s| match pid {
                    PID_PAT => {
                        let p = parse_pat(s);
                        if !p.is_empty() {
                            add.extend(p.iter().map(|x| x.pmt_pid));
                            st.pat = p;
                        }
                    }
                    PID_SDT => st.sdt.extend(parse_sdt(s).into_iter().map(|x| (x.id, x))),
                    PID_PSIP => st.vct.extend(parse_vct(s).into_iter().map(|x| (x.program, x))),
                    _ if s[0] == 2 => {
                        if let Some(m) = parse_pmt(s) {
                            st.pmts.insert(m.program, m);
                        }
                    }
                    _ => {}
                });
            }
            // The Go code added the PMT PIDs the moment the PAT came in.
            for pid in add.drain(..) {
                d.add(pid);
            }
        });
    }
    summarize(&st)
}

fn summarize(st: &State) -> Vec<MuxService> {
    let mut out = Vec::new();
    for p in &st.pat {
        let mut sv = MuxService { program: p.number, pmt: p.pmt_pid, name: format!("Program {}", p.number), ..Default::default() };
        if let Some(m) = st.pmts.get(&p.number) {
            sv.hd = m.hd();
            sv.radio = !m.has_video();
            if m.ca {
                sv.encrypted = "the broadcast marks it as conditional access".into();
            }
            sv.pids.extend([p.pmt_pid, m.pcr]);
            sv.pids.extend(m.streams.iter().map(|e| e.pid));
        }
        if let Some(x) = st.sdt.get(&p.number) {
            if !x.name.is_empty() {
                sv.name = x.name.clone();
            }
            if x.free_ca {
                sv.encrypted = "the broadcast marks it as conditional access".into();
            }
            sv.provider = x.provider.clone();
        }
        if let Some(x) = st.vct.get(&p.number) {
            if x.hidden {
                continue;
            }
            if !x.name.is_empty() {
                sv.name = x.name.clone();
            }
            sv.major = x.major;
            sv.minor = x.minor;
            sv.source = x.source_id;
            if x.encrypted {
                sv.encrypted = "the broadcast marks it as access controlled".into();
            }
        }
        out.push(sv);
    }
    out.sort_by_key(|s| s.program);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mpegts::testutil::{chunked, sec_packet, section};

    #[tokio::test]
    async fn scan_mux_lists_services() {
        let pat = section(0, 1, &[0, 3, 0xe1, 0x00, 0, 4, 0xe2, 0x00]);
        let clear = section(2, 3, &[0xe1, 0x01, 0xf0, 0, 0x1b, 0xe1, 0x01, 0xf0, 0, 0x0f, 0xe1, 0x02, 0xf0, 0]);
        let enc = section(2, 4, &[0xe2, 0x01, 0xf0, 6, 0x09, 4, 1, 0, 0xe3, 0, 0x02, 0xe2, 0x01, 0xf0, 0]);
        let mut data = Vec::new();
        for _ in 0..2 {
            data.extend(sec_packet(0, &pat));
            data.extend(sec_packet(0x100, &clear));
            data.extend(sec_packet(0x200, &enc));
        }
        let got = scan_mux(chunked(data, 1000), Duration::from_secs(1)).await;
        assert!(
            got.len() == 2 && got[0].program == 3 && got[0].hd && got[0].encrypted.is_empty() && !got[1].encrypted.is_empty(),
            "{got:?}"
        );
    }

    #[tokio::test]
    async fn the_wait_ends_a_stream_that_says_nothing() {
        let pending: crate::tuner::ByteStream = Box::pin(futures_util::stream::pending());
        let got = scan_mux(pending, Duration::from_millis(50)).await;
        assert!(got.is_empty());
    }

    #[test]
    fn numbers() {
        let s = MuxService { major: 5, minor: 1, ..Default::default() };
        assert_eq!(s.number("9"), "5.1");
        assert_eq!(MuxService::default().number("9"), "9");
    }
}
