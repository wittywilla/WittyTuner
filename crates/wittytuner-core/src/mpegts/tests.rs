// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 WittyWilla and contributors

//! The Go package's tests, with the same inputs and expectations.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures_util::StreamExt;
use jiff::Timestamp;
use proptest::prelude::*;

use super::testutil::{chunked, packets, section, ts_packet};
use super::*;

fn utc(y: i16, mo: i8, d: i8, h: i8, mi: i8) -> Timestamp {
    jiff::tz::TimeZone::UTC.to_timestamp(jiff::civil::date(y, mo, d).at(h, mi, 0, 0)).unwrap()
}

fn feed_all(d: &mut Demux, data: &[u8], on: &mut dyn FnMut(u16, &[u8])) {
    for p in data.as_chunks::<PACKET_SIZE>().0 {
        let h = parse_packet(p).expect("bad packet");
        d.feed(&h, on);
    }
}

#[test]
fn pat() {
    let s = section(0, 1, &[0, 0, 0xe0, 0x10, 0, 3, 0xe1, 0x00, 0, 4, 0xe1, 0x10]);
    let got = parse_pat(&s);
    assert_eq!(got, vec![Program { number: 3, pmt_pid: 0x100 }, Program { number: 4, pmt_pid: 0x110 }]);
}

#[test]
fn demux_long_section_across_packets() {
    let sec = section(0x42, 1, &[0x55; 400]);
    let mut got = Vec::new();
    let mut d = Demux::new(&[0x11]);
    feed_all(&mut d, &packets(0x11, &sec), &mut |_, s| got = s.to_vec());
    assert_eq!(got, sec, "section not put back together");
}

#[test]
fn demux_rejects_bad_checksum() {
    let mut sec = section(0, 1, &[0, 3, 0xe1, 0x00]);
    *sec.last_mut().unwrap() ^= 0xff;
    let mut called = false;
    let mut d = Demux::new(&[0]);
    let data = packets(0, &sec);
    d.feed(&parse_packet(&data).unwrap(), &mut |_, _| called = true);
    assert!(!called, "a damaged section must be dropped");
}

pub(super) fn pmt_body(pcr: u16, ca: bool, streams: &[ES]) -> Vec<u8> {
    let prog: Vec<u8> = if ca { vec![0x09, 4, 0x01, 0x00, 0xe1, 0x00] } else { vec![] };
    let mut b = vec![0xe0 | (pcr >> 8) as u8, pcr as u8, 0xf0 | (prog.len() >> 8) as u8, prog.len() as u8];
    b.extend(prog);
    for e in streams {
        b.extend([e.stream_type, 0xe0 | (e.pid >> 8) as u8, e.pid as u8, 0xf0, 0]);
    }
    b
}

fn es(stream_type: u8, pid: u16) -> ES {
    ES { stream_type, pid }
}

#[test]
fn pmt_and_ca() {
    let clear = section(2, 5, &pmt_body(0x101, false, &[es(0x1b, 0x101), es(0x0f, 0x102)]));
    let p = parse_pmt(&clear).unwrap();
    assert!(p.program == 5 && !p.ca && p.pcr == 0x101 && p.streams.len() == 2 && p.has_video() && p.hd(), "{p:?}");
    let enc = section(2, 6, &pmt_body(0x101, true, &[es(0x02, 0x101)]));
    assert!(parse_pmt(&enc).is_some_and(|p| p.ca), "the CA descriptor was missed");
    let radio = section(2, 7, &pmt_body(0x101, false, &[es(0x03, 0x101)]));
    assert!(!parse_pmt(&radio).unwrap().has_video(), "a radio service has no video");
}

#[test]
fn sdt() {
    let (name, prov) = (b"Channel One".to_vec(), b"Provider".to_vec());
    let mut d = vec![0x48, (3 + name.len() + prov.len()) as u8, 1, prov.len() as u8];
    d.extend(&prov);
    d.push(name.len() as u8);
    d.extend(&name);
    let mut entry = vec![0, 42, 0xfc, 0x80 | 0x10, d.len() as u8];
    entry.extend(d);
    let mut body = vec![0, 1, 0xff];
    body.extend(entry);
    let got = parse_sdt(&section(0x42, 1, &body));
    assert!(
        got.len() == 1 && got[0].id == 42 && got[0].name == "Channel One" && got[0].provider == "Provider" && got[0].free_ca,
        "{got:?}"
    );
}

#[test]
fn eit() {
    let (title, desc) = (b"News at Ten".to_vec(), b"The day's stories".to_vec());
    let mut sd = vec![b'e', b'n', b'g', title.len() as u8];
    sd.extend(&title);
    sd.push(desc.len() as u8);
    sd.extend(&desc);
    let mut d = vec![0x4d, sd.len() as u8];
    d.extend(sd);
    d.extend([0x55, 4, b'g', b'b', b'r', 9]); // minimum age 12
    // 2026-10-30 is MJD 61343.
    let mjd = 40587 + utc(2026, 10, 30, 0, 0).as_second() / 86400;
    let mut ev = vec![0, 1, (mjd >> 8) as u8, mjd as u8, 0x22, 0x00, 0x00, 0x00, 0x30, 0x00, 0x80 | (d.len() >> 8) as u8, d.len() as u8];
    ev.extend(d);
    let mut body = vec![0, 1, 0, 1, 0, 0x4e];
    body.extend(ev);
    let got = parse_eit(&section(0x4e, 77, &body));
    assert_eq!(got.len(), 1, "{got:?}");
    let e = &got[0];
    assert!(
        e.service_id == 77
            && e.start == utc(2026, 10, 30, 22, 0)
            && e.duration == Duration::from_secs(30 * 60)
            && e.title == "News at Ten"
            && e.desc == "The day's stories"
            && e.rating == "12",
        "{e:?}"
    );
}

fn mss(text: &str) -> Vec<u8> {
    let mut b = vec![1, b'e', b'n', b'g', 1, 0, 0, text.len() as u8];
    b.extend(text.as_bytes());
    b
}

#[test]
fn atsc_eit() {
    let title = mss("Evening News");
    let start = utc(2026, 10, 30, 22, 0).as_second() - GPS_EPOCH;
    let mut ev = vec![0u8; 10];
    ev[2..6].copy_from_slice(&(start as u32).to_be_bytes());
    ev[6..9].copy_from_slice(&[0, 0x07, 0x08]); // 1800 seconds
    ev[9] = title.len() as u8;
    ev.extend(&title);
    ev.extend([0xf0, 0]);
    let mut body = vec![0, 1];
    body.extend(ev);
    let got = parse_atsc_eit(&section(0xcb, 9, &body));
    assert!(
        got.len() == 1
            && got[0].service_id == 9
            && got[0].atsc
            && got[0].title == "Evening News"
            && got[0].duration == Duration::from_secs(1800),
        "{got:?}"
    );
    assert_eq!(got[0].start, utc(2026, 10, 30, 22, 0));
}

#[test]
fn multiple_string_skips_huffman() {
    let b = [1, b'e', b'n', b'g', 1, 1, 0, 2, 0xaa, 0xbb];
    assert_eq!(multiple_string(&b), "", "compressed strings should come out empty");
}

#[test]
fn vct() {
    let mut entry = vec![0u8; 32];
    for (i, c) in "WKID".chars().enumerate() {
        entry[2 * i..2 * i + 2].copy_from_slice(&(c as u16).to_be_bytes());
    }
    let (major, minor) = (5u32, 1u32);
    entry[14..18].copy_from_slice(&(0xfu32 << 28 | major << 18 | minor << 8 | 4).to_be_bytes());
    entry[24..26].copy_from_slice(&[0, 3]);
    entry[26] = 0x20;
    entry[27] = 2;
    entry[28..30].copy_from_slice(&[0, 9]);
    let mut body = vec![0, 1];
    body.extend(entry);
    let got = parse_vct(&section(0xc8, 1, &body));
    assert_eq!(got.len(), 1, "{got:?}");
    let v = &got[0];
    assert!(v.name == "WKID" && v.major == 5 && v.minor == 1 && v.program == 3 && v.source_id == 9 && v.encrypted, "{v:?}");
}

#[tokio::test]
async fn guard_stops_an_encrypted_stream() {
    let data: Vec<u8> = (0..1000).flat_map(|_| ts_packet(0x100, true)).collect();
    let (mut g, h) = Guard::new(chunked(data, 4096));
    let mut err = None;
    while let Some(r) = g.next().await {
        if let Err(e) = r {
            err = Some(e);
            break;
        }
    }
    assert!(err.as_ref().is_some_and(is_scrambled), "an encrypted stream must be stopped: {err:?}");
    assert!(matches!(h.fatal(), Some(crate::Error::Scrambled)));
}

/// The filler of a multiplex says nothing about the programme, whatever its bits are.
#[tokio::test]
async fn guard_ignores_null_packets() {
    let data: Vec<u8> = (0..3000).flat_map(|_| ts_packet(0x1fff, true)).collect();
    let (g, h) = Guard::new(chunked(data.clone(), 4096));
    let out: Vec<u8> = g.map(|r| r.unwrap()).collect::<Vec<_>>().await.concat();
    assert!(out == data && h.fatal().is_none() && !h.verified(), "nor does it show the stream is clear");
}

#[tokio::test]
async fn guard_passes_a_clear_stream_unchanged() {
    // The odd stray bit is not encryption.
    let data: Vec<u8> = (0..3000).flat_map(|i| ts_packet(0x100, i % 100 == 0)).collect();
    // Small reads split packets, which must not matter.
    let (g, h) = Guard::new(chunked(data.clone(), 100));
    let out: Vec<u8> = g.map(|r| r.unwrap()).collect::<Vec<_>>().await.concat();
    assert!(out == data && h.fatal().is_none(), "a clear stream must pass untouched");
    assert!(h.verified());
}

#[tokio::test]
async fn guard_collects_guide() {
    let title = b"Show";
    let mut sd = vec![b'e', b'n', b'g', title.len() as u8];
    sd.extend(title);
    sd.push(0);
    let mut d = vec![0x4d, sd.len() as u8];
    d.extend(sd);
    let mjd = 61000u16;
    let mut ev = vec![0, 1, (mjd >> 8) as u8, mjd as u8, 0x20, 0, 0, 0, 0x30, 0, 0x80, d.len() as u8];
    ev.extend(d);
    let mut body = vec![0, 1, 0, 1, 0, 0x4e];
    body.extend(ev);
    let data = packets(PID_EIT, &section(0x4e, 77, &body));
    let (g, h) = Guard::new(chunked(data, 1000));
    let got = Arc::new(Mutex::new(Vec::new()));
    let sink = got.clone();
    h.set_on_event(Arc::new(move |e| sink.lock().unwrap().push(e)));
    g.map(|r| r.unwrap()).collect::<Vec<_>>().await;
    let got = got.lock().unwrap();
    assert!(got.len() == 1 && got[0].title == "Show" && got[0].service_id == 77, "{got:?}");
}

#[tokio::test]
async fn guard_bypass_stops_looking() {
    let data: Vec<u8> = (0..1000).flat_map(|_| ts_packet(0x100, true)).collect();
    let (g, h) = Guard::new(chunked(data.clone(), 4096));
    h.bypass();
    let out: Vec<u8> = g.map(|r| r.unwrap()).collect::<Vec<_>>().await.concat();
    assert_eq!(out, data);
    assert!(!h.is_fatal());
}

#[tokio::test]
async fn program_filter() {
    let pat = section(0, 1, &[0, 3, 0xe1, 0x00, 0, 4, 0xe2, 0x00]);
    let pmt = section(2, 3, &pmt_body(0x101, false, &[es(0x02, 0x101), es(0x04, 0x102)]));
    let mut data = packets(0, &pat);
    data.extend(packets(0x100, &pmt));
    data.extend(ts_packet(0x101, false));
    data.extend(ts_packet(0x102, false));
    data.extend(ts_packet(0x201, false)); // another programme
    data.extend(packets(0, &pat));
    let f = ProgramFilter::new(chunked(data, 4096), 3);
    let out: Vec<u8> = f.map(|r| r.unwrap()).collect::<Vec<_>>().await.concat();
    let mut pids = std::collections::HashMap::new();
    for p in out.as_chunks::<PACKET_SIZE>().0 {
        let h = parse_packet(p).expect("output out of sync");
        *pids.entry(h.pid).or_insert(0) += 1;
        if h.pid == 0 {
            let mut dem = Demux::new(&[0]);
            let mut progs = vec![];
            dem.feed(&h, &mut |_, s| progs = parse_pat(s));
            assert_eq!(progs, vec![Program { number: 3, pmt_pid: 0x100 }], "the PAT should list only this programme");
        }
    }
    let n = |p: u16| pids.get(&p).copied().unwrap_or(0);
    assert!(n(0x101) == 1 && n(0x102) == 1 && n(0x100) == 1 && n(0x201) == 0, "wrong packets kept: {pids:?}");
}

#[test]
fn dvb_text_cases() {
    let cases: &[(&[u8], &str)] = &[
        (b"\x15caf\xc3\xa9", "café"),
        (b"Plain name", "Plain name"),
        (b"\x05Tab\xe9", "Tabé"),
        (b"Line\x8anext", "Line\nnext"),
        (b"\x10\x00\x01Tab\xe9", "Tabé"),
    ];
    for (i, want) in cases {
        assert_eq!(dvb_text(i), *want, "{i:?}");
    }
}

#[test]
fn crc_of_a_whole_section_is_zero() {
    assert_eq!(crc32(&section(0, 1, &[1, 2, 3])), CRC32_OK);
}

#[test]
fn packets_lose_sync_and_find_it() {
    let mut data = vec![1u8, 2, 3];
    data.extend(ts_packet(0x100, false));
    let mut n = 0;
    let mut carry = Vec::new();
    for_each_packet(&mut carry, &data, &mut |p| {
        assert_eq!(p.len(), PACKET_SIZE);
        n += 1;
    });
    assert_eq!(n, 1);
}

proptest! {
    // The Go FuzzParsers: no parser may panic, whatever it is given.
    #[test]
    fn parsers_never_panic(b in proptest::collection::vec(any::<u8>(), 0..600)) {
        parse_pat(&b);
        parse_pmt(&b);
        parse_sdt(&b);
        parse_eit(&b);
        parse_vct(&b);
        parse_mgt(&b);
        parse_atsc_eit(&b);
        multiple_string(&b);
        dvb_text(&b);
        if b.len() >= PACKET_SIZE {
            parse_packet(&b);
        }
        let mut g = Demux::new(&[0, 0x11, 0x12, 0x1ffb]);
        let mut carry = Vec::new();
        for_each_packet(&mut carry, &b, &mut |p| {
            if let Some(h) = parse_packet(p) {
                g.feed(&h, &mut |_, _| {});
            }
        });
    }

    #[test]
    fn mutated_sections_never_panic(table in prop::sample::select(vec![0u8, 2, 0x42, 0x4e, 0xc8, 0xc7, 0xcb]), body in proptest::collection::vec(any::<u8>(), 0..200), cut in 0usize..220) {
        let mut s = section(table, 1, &body);
        s.truncate(cut.min(s.len()));
        parse_pat(&s); parse_pmt(&s); parse_sdt(&s); parse_eit(&s); parse_vct(&s); parse_mgt(&s); parse_atsc_eit(&s);
    }

    #[test]
    fn the_guard_never_panics(b in proptest::collection::vec(any::<u8>(), 0..2000)) {
        let rt = tokio::runtime::Builder::new_current_thread().build().unwrap();
        rt.block_on(async {
            let (mut g, _h) = Guard::new(chunked(b, 333));
            while g.next().await.is_some() {}
        });
    }
}
