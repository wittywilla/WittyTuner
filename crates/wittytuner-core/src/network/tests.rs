// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 WittyWilla and contributors

//! Ports of hdhomerun_test.go, discovery_test.go, probe_test.go, fuzz_parsers_test.go (FuzzHDHRReply)
//! and the network tests of tuner_test.go.

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::atomic::{AtomicI64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use bytes::Bytes;
use futures_util::StreamExt;
use proptest::prelude::*;

use super::testserver::{Resp, RespBody, TestServer};
use super::*;
use crate::error::is_encrypted;
use crate::tuner::new_source;

fn ts_packet(pid: u16, scrambled: bool) -> Vec<u8> {
    let mut p = vec![0x47u8; 188];
    p[1] = (pid >> 8) as u8;
    p[2] = pid as u8;
    p[3] = 0x10;
    if scrambled {
        p[3] |= 0x80;
    }
    p
}

async fn read_some(st: &mut Stream, n: usize) {
    let r = st.reader.as_mut().expect("a reader");
    let mut got = 0;
    while got < n {
        match r.next().await {
            Some(Ok(b)) => got += b.len(),
            other => panic!("read {got} of {n}: {other:?}"),
        }
    }
}

// --- the maker's device, in this process ---

struct Fake {
    api: TestServer,
    stream: TestServer,
    id: u32,
    host: String,
    in_use: Arc<AtomicI64>,
    opened: Arc<AtomicUsize>,
    udp: Option<SocketAddr>,
}

struct InUse(Arc<AtomicI64>);
impl Drop for InUse {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

fn lineup(host: &str, stream_port: u16) -> serde_json::Value {
    let u = |n: &str| format!("http://{host}:{stream_port}/auto/v{n}");
    serde_json::json!([
        {"GuideNumber": "2.1", "GuideName": "WEMU-HD", "VideoCodec": "MPEG2", "AudioCodec": "AC3", "HD": 1, "URL": u("2.1")},
        {"GuideNumber": "4.1", "GuideName": "KTST", "VideoCodec": "H264", "AudioCodec": "AC3", "HD": 1, "Tags": "favorite", "Favorite": 1, "URL": u("4.1")},
        {"GuideNumber": "102.1", "GuideName": "WEMU 3.0", "VideoCodec": "HEVC", "AudioCodec": "AC4", "HD": 1, "URL": u("102.1")},
        {"GuideNumber": "104.1", "GuideName": "KTST 3.0", "VideoCodec": "HEVC", "AudioCodec": "AC4", "HD": 1, "DRM": 1, "Tags": "drm", "URL": u("104.1")},
    ])
}

impl Fake {
    async fn new(tuners: i64, by_name: bool, legacy: bool) -> Fake {
        let id: u32 = 0x1053_C0CA;
        let host = if by_name { format!("hdhr-{id:08x}.local") } else { "127.0.0.1".to_string() };
        let in_use = Arc::new(AtomicI64::new(0));
        let opened = Arc::new(AtomicUsize::new(0));
        let stream_port = Arc::new(OnceLock::<u16>::new());
        let api_addr = Arc::new(OnceLock::<SocketAddr>::new());
        let (iu, op, sp) = (in_use.clone(), opened.clone(), stream_port.clone());
        let hostc = host.clone();
        let stream = TestServer::start(move |req| {
            op.fetch_add(1, Ordering::SeqCst);
            let ch = req.path.strip_prefix("/auto/v").unwrap_or("").to_string();
            let known = lineup(&hostc, sp.get().copied().unwrap_or(0))
                .as_array()
                .unwrap()
                .iter()
                .find(|l| l["GuideNumber"] == ch.as_str())
                .cloned();
            let Some(l) = known else { return Resp::status(404).with("X-HDHomeRun-Error", "801 Unknown Channel") };
            if l.get("DRM").is_some() {
                return Resp::status(503).with("X-HDHomeRun-Error", "811 Content Protection Required");
            }
            if iu.fetch_add(1, Ordering::SeqCst) >= tuners {
                iu.fetch_sub(1, Ordering::SeqCst);
                return Resp::status(503).with("X-HDHomeRun-Error", "805 All Tuners In Use");
            }
            let guard = InUse(iu.clone());
            let s = futures_util::stream::unfold((0u8, guard), |(cc, g)| async move {
                tokio::time::sleep(Duration::from_millis(5)).await;
                let mut out = Vec::with_capacity(188 * 500);
                let mut cc = cc;
                for _ in 0..500 {
                    out.extend_from_slice(&[0x47, 0x01, 0x00, 0x10 | (cc & 0x0f)]);
                    out.extend_from_slice(&[0u8; 184]);
                    cc = cc.wrapping_add(1);
                }
                Some((Ok::<_, std::io::Error>(Bytes::from(out)), (cc, g)))
            });
            Resp { status: 200, headers: vec![("Content-Type".into(), "video/mp2t".into())], body: RespBody::Stream(Box::pin(s)) }
        })
        .await;
        stream_port.set(stream.addr.port()).unwrap();
        let (hostc, aa) = (host.clone(), api_addr.clone());
        let scanned = Arc::new(Mutex::new((false, 0i64)));
        let sport = stream.addr.port();
        let api = TestServer::start(move |req| {
            let base = format!("http://{}:{}", hostc, aa.get().map(|a| a.port()).unwrap_or(0));
            match req.path.as_str() {
                "/discover.json" => {
                    let d = if legacy {
                        serde_json::json!({"FriendlyName": "HDHomeRun", "ModelNumber": "HDHR3-US", "DeviceID": format!("{id:08X}"), "Legacy": 1, "TunerCount": 2})
                    } else {
                        serde_json::json!({"FriendlyName": "HDHomeRun CONNECT 4K", "ModelNumber": "HDHR5-4K", "FirmwareName": "hdhomerun5_atsc3", "FirmwareVersion": "20251023",
                            "DeviceID": format!("{id:08X}"), "DeviceAuth": "emuAuthStr0123456789abcd", "BaseURL": base, "LineupURL": format!("{base}/lineup.json"), "TunerCount": tuners})
                    };
                    Resp::json(d.to_string())
                }
                "/lineup.json" => Resp::json(lineup(&hostc, sport).to_string()),
                "/lineup.post" => {
                    if req.method != "POST" || req.query.get("scan").map(String::as_str) != Some("start") || req.query.get("source").map(String::as_str) != Some("Antenna") {
                        return Resp::status(400);
                    }
                    *scanned.lock().unwrap() = (true, 0);
                    Resp::ok("")
                }
                "/lineup_status.json" => {
                    let mut s = scanned.lock().unwrap();
                    s.1 += 1;
                    if s.0 && s.1 < 3 {
                        return Resp::json(serde_json::json!({"ScanInProgress": 1, "Progress": 40 * s.1, "Found": s.1}).to_string());
                    }
                    // Done, as a device says it: no Progress at all.
                    Resp::json(serde_json::json!({"ScanInProgress": 0, "ScanPossible": 1, "Source": "Antenna", "SourceList": ["Antenna"]}).to_string())
                }
                _ => Resp::status(404),
            }
        })
        .await;
        api_addr.set(api.addr).unwrap();
        Fake { api, stream, id, host, in_use, opened, udp: None }
    }

    /// What someone types to add it, or what discovery stores: host:port of its API.
    fn address(&self) -> String {
        self.api.addr.to_string()
    }

    /// Answers discovery on 127.0.0.1.
    async fn listen_udp(&mut self) -> DiscoverOptions {
        let pc = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let addr = pc.local_addr().unwrap();
        self.udp = Some(addr);
        let (id, tuners, address) = (self.id, 4u8, self.address());
        tokio::spawn(async move {
            let mut buf = [0u8; 1500];
            loop {
                let Ok((n, from)) = pc.recv_from(&mut buf).await else { return };
                let b = &buf[..n];
                // A request as libhdhomerun sends one: type 2, its length, tags, a little-endian CRC.
                if n < 8 || u16::from_be_bytes([b[0], b[1]]) != HDHR_DISCOVER_REQ || u16::from_be_bytes([b[2], b[3]]) as usize + 8 != n {
                    continue;
                }
                if u32::from_le_bytes([b[n - 4], b[n - 3], b[n - 2], b[n - 1]]) != crc32_ieee(&b[..n - 4]) {
                    continue;
                }
                let tag = |t: u8, v: &[u8]| {
                    let mut o = vec![t, v.len() as u8];
                    o.extend_from_slice(v);
                    o
                };
                let mut p = Vec::new();
                p.extend(tag(HDHR_TAG_TYPE, &HDHR_TYPE_TUNER.to_be_bytes()));
                p.extend(tag(HDHR_TAG_ID, &id.to_be_bytes()));
                p.extend(tag(HDHR_TAG_TUNERS, &[tuners]));
                p.extend(tag(0x2B, b"emuAuthStr0123456789abcd")); // device auth
                // The base URL as the device gives it: with its port, so the search asks the right one.
                p.extend(tag(HDHR_TAG_BASE_URL, format!("http://{address}").as_bytes()));
                p.extend(tag(0x27, format!("http://{address}/lineup.json").as_bytes())); // lineup URL
                let _ = pc.send_to(&hdhr_packet(HDHR_DISCOVER_RES, &p), from).await;
            }
        });
        DiscoverOptions {
            port: addr.port(),
            targets: Some(vec![IpAddr::V4(Ipv4Addr::LOCALHOST)]),
            names: vec![],
            listen: "127.0.0.1:0".parse().unwrap(),
            ssdp: false,
        }
    }
}

fn add(address: &str) -> Box<dyn Source> {
    new_source("network", Config { name: "Box".into(), options: [("address".to_string(), address.to_string())].into() }, Env::default())
        .unwrap()
}

/// Found by the maker's search, it's added by the address the search found.
#[tokio::test]
async fn hdhomerun_found_by_search() {
    let mut f = Fake::new(4, false, false).await;
    let opts = f.listen_udp().await;
    let found = discover_with_options(&Env::default(), &opts).await;
    assert_eq!(found.len(), 1, "{found:?}");
    assert_eq!(found[0].driver, "network");
    assert_eq!(found[0].options["address"], f.address());
    assert!(found[0].detail.contains("HDHR5-4K, 4 tuners"), "{:?}", found[0]);
    let s = add(&found[0].options["address"]);
    assert_eq!(s.channels().await.unwrap().len(), 4);
}

/// The maker's documents show a device naming itself hdhr-<id>.local: its lineup's addresses are then by
/// name, while setup added it by the address the search found. That's the same device, and its channels
/// play, from the address it was added by.
#[tokio::test]
async fn hdhomerun_lineup_by_name() {
    let f = Fake::new(2, true, false).await;
    let s = add(&f.address());
    let ch = s.channels().await.unwrap();
    assert_eq!(ch.len(), 4);
    assert!(ch[0].locator.contains(".local"), "{:?}", ch[0]);
    let mut st = s.open(&ch[0]).await.expect("a lineup naming the device itself must play");
    read_some(&mut st, 188 * 1000).await;
    drop(st);
    // Some other name is still not the device.
    let other = Channel {
        name: "X".into(),
        number: "2.1".into(),
        locator: format!("http://elsewhere.local:{}/auto/v2.1", f.stream.addr.port()),
        ..Default::default()
    };
    let e = s.open(&other).await.unwrap_err().to_string();
    assert!(e.contains("another address"), "{e}");
    s.check_locator(&ch[0].locator).await.expect("the server's check of a stored address");
    assert!(f.host.ends_with(".local"));
}

/// Added by a name (as hdhomerun.local can be), its lineup by address: the same.
#[tokio::test]
async fn hdhomerun_added_by_name() {
    let f = Fake::new(2, false, false).await;
    let s = add(&format!("localhost:{}", f.api.addr.port()));
    let ch = s.channels().await.unwrap();
    let mut st = s.open(&ch[0]).await.unwrap();
    read_some(&mut st, 188 * 1000).await;
}

/// Two viewers at once on a two-tuner device; a third is told every tuner is in use, which the device says
/// with 503 and 805; and a tuner let go is free again.
#[tokio::test]
async fn hdhomerun_tuners_in_use() {
    let f = Fake::new(2, false, false).await;
    let s = add(&f.address());
    let ch = s.channels().await.unwrap();
    assert_eq!(s.info().max_streams, 2, "{:?}", s.info());
    let mut a = s.open(&ch[0]).await.unwrap();
    let mut b = s.open(&ch[1]).await.unwrap();
    read_some(&mut a, 188 * 1000).await;
    read_some(&mut b, 188 * 1000).await;
    assert!(matches!(s.open(&ch[2]).await, Err(Error::Busy)), "a third viewer");
    drop(a);
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        match s.open(&ch[2]).await {
            Ok(mut c) => {
                read_some(&mut c, 188 * 1000).await;
                break;
            }
            Err(Error::Busy) if Instant::now() < deadline => tokio::time::sleep(Duration::from_millis(20)).await,
            Err(e) => panic!("a tuner let go: {e}"),
        }
    }
    drop(b);
    assert!(f.in_use.load(Ordering::SeqCst) >= 0);
}

/// The ATSC 3.0 channel the device marks DRM is refused with the words for it, and never asked for.
#[tokio::test]
async fn hdhomerun_drm_channel() {
    let f = Fake::new(2, false, false).await;
    let s = add(&f.address());
    let ch = s.channels().await.unwrap();
    let drm = ch.iter().find(|c| c.number == "104.1").unwrap().clone();
    let atsc3 = ch.iter().find(|c| c.number == "102.1").unwrap().clone();
    assert!(!drm.encrypted.is_empty() && drm.atsc3 && atsc3.encrypted.is_empty() && atsc3.atsc3, "{drm:?} {atsc3:?}");
    let e = s.open(&drm).await.unwrap_err();
    assert!(is_encrypted(&e) && e.to_string().contains(crate::error::ENCRYPTED_LABEL), "{e}");
    assert_eq!(f.opened.load(Ordering::SeqCst), 0, "the device was asked for a protected channel");
    // Asked anyway (an old list without the mark), the device's 811 says the same.
    let mut again = drm.clone();
    again.encrypted.clear();
    // The wrapper refuses only what is marked; the driver itself reads the device's answer.
    let e = s.open(&again).await.unwrap_err();
    assert!(is_encrypted(&e), "{e}");
}

/// A scan ends at 100%: a device that's done says nothing of progress.
#[tokio::test]
async fn hdhomerun_scan_ends() {
    let f = Fake::new(2, false, false).await;
    set_scan_poll(Duration::from_millis(1));
    let s = add(&f.address());
    let last = Mutex::new(Progress::default());
    let got = s.scan(ScanOptions::default(), &|p| *last.lock().unwrap() = p).await.unwrap();
    let last = last.lock().unwrap().clone();
    assert!(got.len() == 4 && last.percent == 100 && last.found == 4, "{} {last:?}", got.len());
}

/// An older model without HTTP streaming says so, instead of seeming not to be a tuner at all.
#[tokio::test]
async fn hdhomerun_legacy() {
    let f = Fake::new(2, false, true).await;
    let e = add(&f.address()).channels().await.unwrap_err().to_string();
    assert!(e.contains("HDHR3-US") && e.contains("legacy"), "{e}");
}

// --- tuner_test.go ---

struct Mock {
    srv: TestServer,
    polls: Arc<AtomicUsize>,
}

async fn mock_device() -> Mock {
    let polls = Arc::new(AtomicUsize::new(0));
    let url = Arc::new(OnceLock::<String>::new());
    let (p, u) = (polls.clone(), url.clone());
    let srv = TestServer::start(move |req| {
        let url = u.get().cloned().unwrap_or_default();
        match req.path.as_str() {
            "/discover.json" => {
                Resp::ok(format!(r#"{{"FriendlyName":"Box","ModelNumber":"M1","DeviceID":"1234ABCD","TunerCount":2,"BaseURL":"{url}"}}"#))
            }
            "/lineup.json" => Resp::ok(format!(
                r#"[{{"GuideNumber":"5.1","GuideName":"WKID","HD":1,"VideoCodec":"MPEG2","URL":"{url}/auto/v5.1"}},
                {{"GuideNumber":"7.1","GuideName":"LOCK","DRM":1,"URL":"{url}/auto/v7.1"}},
                {{"GuideNumber":"8.1","GuideName":"TAGD","Tags":"favorite, drm","URL":"{url}/auto/v8.1"}},
                {{"GuideNumber":"105.1","GuideName":"WKID3","VideoCodec":"HEVC","AudioCodec":"AC4","URL":"{url}/auto/v105.1"}},
                {{"GuideNumber":"12.1","GuideName":"WEAK","URL":"{url}/auto/v12.1"}},
                {{"GuideNumber":"13.1","GuideName":"NEED","URL":"{url}/auto/v13.1"}},
                {{"GuideNumber":"9.1","GuideName":"BUSY","URL":"{url}/auto/v9.1"}},
                {{"GuideNumber":"11.1","GuideName":"AWAY","URL":"http://203.0.113.9/auto/v11.1"}}]"#
            )),
            "/lineup.post" => {
                assert!(
                    req.method == "POST"
                        && req.query.get("scan").map(String::as_str) == Some("start")
                        && req.query.get("source").map(String::as_str) == Some("Cable"),
                    "scan request: {req:?}"
                );
                Resp::ok("")
            }
            "/lineup_status.json" => {
                let n = p.fetch_add(1, Ordering::SeqCst) + 1;
                if n < 3 {
                    Resp::ok(format!(r#"{{"ScanInProgress":1,"Progress":{},"Found":{}}}"#, n * 30, n))
                } else {
                    Resp::ok(r#"{"ScanInProgress":0}"#)
                }
            }
            "/auto/v5.1" => Resp::ok(ts_packet(0x100, false).repeat(100)),
            "/auto/v12.1" => Resp::status(503).with("X-HDHomeRun-Error", "806 Tune Failed"),
            "/auto/v13.1" => Resp::status(503).with("X-HDHomeRun-Error", "811 Content Protection Required"),
            "/auto/v9.1" => Resp::status(503).with("X-HDHomeRun-Error", "805 All Tuners In Use"),
            _ => Resp::status(404),
        }
    })
    .await;
    url.set(srv.url()).unwrap();
    Mock { srv, polls }
}

#[tokio::test]
async fn network_tuner() {
    let m = mock_device().await;
    set_scan_poll(Duration::from_millis(1));
    let s = add(&m.srv.url());
    let ch = s.channels().await.unwrap();
    assert!(ch.len() == 8 && ch[0].hd && ch[0].name == "WKID" && ch[0].number == "5.1" && ch[0].checked, "{ch:?}");
    let by_name = |n: &str| ch.iter().find(|c| c.name == n).unwrap().clone();
    assert!(!by_name("TAGD").encrypted.is_empty(), "the maker's documented \"drm\" tag must mark the channel");
    let a = by_name("WKID3");
    assert!(a.atsc3 && a.audio_codec == "AC4" && a.encrypted.is_empty(), "unencrypted ATSC 3.0 is an ordinary channel: {a:?}");
    assert!(!by_name("WKID").atsc3, "ATSC 1.0 is not ATSC 3.0");
    let e = s.open(&by_name("WEAK")).await.unwrap_err();
    assert!(!is_encrypted(&e) && !matches!(e, Error::Busy) && e.to_string().contains("signal"), "a failed tune is not encryption: {e}");
    let e = s.open(&by_name("NEED")).await.unwrap_err();
    assert!(is_encrypted(&e), "811 is the device saying the channel is protected: {e}");
    assert!(s.info().max_streams == 2 && s.info().detail.contains("M1"), "{:?}", s.info());
    assert!(!ch[1].encrypted.is_empty(), "DRM: 1 must mark the channel");
    let mut st = s.open(&ch[0]).await.unwrap();
    let mut data = 0;
    let r = st.reader.as_mut().unwrap();
    while let Some(b) = r.next().await {
        data += b.unwrap().len();
    }
    assert_eq!(data, 100 * 188);
    drop(st);
    assert!(matches!(s.open(&ch[1]).await, Err(Error::Encrypted(_))), "copy protected channel");
    assert!(matches!(s.open(&by_name("BUSY")).await, Err(Error::Busy)), "busy");
    let e = s.open(&by_name("AWAY")).await.unwrap_err().to_string();
    assert!(e.contains("another address"), "a lineup must not send the server elsewhere: {e}");
    let seen = Mutex::new(Vec::new());
    let got = s.scan(ScanOptions { source: "Cable".into() }, &|p| seen.lock().unwrap().push(p)).await.unwrap();
    let seen = seen.lock().unwrap();
    assert!(
        got.len() == 8 && m.polls.load(Ordering::SeqCst) == 3 && seen.len() == 3 && seen[1].percent == 60,
        "scan: {} channels, {} polls, {seen:?}",
        got.len(),
        m.polls.load(Ordering::SeqCst)
    );
}

#[test]
fn hdhr_discovery_packets() {
    let req = hdhr_discover_request();
    assert_eq!(u16::from_be_bytes([req[0], req[1]]), HDHR_DISCOVER_REQ);
    let n = req.len();
    assert_eq!(u32::from_le_bytes([req[n - 4], req[n - 3], req[n - 2], req[n - 1]]), crc32_ieee(&req[..n - 4]), "crc");
    let url = "http://192.168.1.5:80";
    let mut tags = vec![
        HDHR_TAG_TYPE,
        4,
        0,
        0,
        0,
        1,
        HDHR_TAG_ID,
        4,
        0x12,
        0x34,
        0x56,
        0x78,
        HDHR_TAG_TUNERS,
        1,
        3,
        HDHR_TAG_BASE_URL,
        url.len() as u8,
    ];
    tags.extend_from_slice(url.as_bytes());
    let r = parse_hdhr_reply(&hdhr_packet(HDHR_DISCOVER_RES, &tags)).expect("a reply");
    assert!(r.id == 0x12345678 && r.tuners == 3 && r.base_url == url, "{r:?}");
    let mut bad = hdhr_packet(HDHR_DISCOVER_RES, &tags);
    bad[6] ^= 1;
    assert!(parse_hdhr_reply(&bad).is_none(), "a damaged reply must be dropped");
    assert!(parse_hdhr_reply(&[0, 3]).is_none(), "short");
}

#[test]
fn crc32_is_the_ieee_one() {
    assert_eq!(crc32_ieee(b"123456789"), 0xCBF4_3926);
}

#[test]
fn ssdp_location_reads_web_addresses_only() {
    let msg = "HTTP/1.1 200 OK\r\nST: x\r\nLocation: http://192.168.1.9:8875/desc.xml\r\n\r\n";
    assert_eq!(ssdp_location(msg.as_bytes()), "http://192.168.1.9:8875/desc.xml");
    assert_eq!(ssdp_location(b"LOCATION: file:///etc/passwd\r\n"), "");
}

/// A device on the network names where to look. It may only name itself.
#[test]
fn discovery_only_believes_the_sender() {
    let sa = |ip: &str| SocketAddr::new(ip.parse().unwrap(), 1900);
    let from = sa("192.168.1.60");
    let cases: Vec<(&str, SocketAddr, bool)> = vec![
        ("http://192.168.1.60:8875/desc.xml", from, true),
        ("http://192.168.1.60/desc.xml", from, true),
        ("http://[fe80::1]/d", sa("fe80::1"), true),
        ("http://169.254.10.1/d", sa("169.254.10.1"), true),
        ("http://192.168.1.61/desc.xml", from, false),
        ("http://127.0.0.1:8096/anything", from, false),
        ("http://169.254.169.254/latest/meta-data/", from, false),
        ("http://169.254.169.254/latest/meta-data/", sa("169.254.169.254"), false),
        ("http://8.8.8.8/x", sa("8.8.8.8"), false),
        ("http://media.example/x", from, false),
        ("https://192.168.1.60/desc.xml", from, false),
        ("ftp://192.168.1.60/desc.xml", from, false),
        ("http://user:pw@192.168.1.60/desc.xml", from, false),
        ("http://[::ffff:192.168.1.60]/desc.xml", from, true),
    ];
    for (loc, from, ok) in cases {
        assert_eq!(discovered_at(loc, from).is_some(), ok, "{loc} from {from}");
    }
}

/// A device that answers with a redirect doesn't get the server to ask somewhere else.
#[tokio::test]
async fn discovery_follows_no_redirect() {
    let asked = Arc::new(AtomicUsize::new(0));
    let a = asked.clone();
    let elsewhere = TestServer::start(move |_| {
        a.fetch_add(1, Ordering::SeqCst);
        Resp::ok(r#"{"DeviceID":"1","FriendlyName":"Elsewhere"}"#)
    })
    .await;
    let target = format!("{}/secret", elsewhere.url());
    let device = TestServer::start(move |_| Resp::status(302).with("Location", &target)).await;
    let env = Env::default();
    let (name, _) = crate::satip::describe(&env, &format!("{}/desc.xml", device.url())).await;
    assert_eq!(name, "");
    let d = discover_device(&no_redirect_client(Duration::from_secs(2)), &device.addr.to_string()).await;
    assert!(d.is_err() || d.unwrap().device_id.is_empty());
    assert_eq!(asked.load(Ordering::SeqCst), 0, "the other address was asked");
}

/// Devices that answer the search but never the question (a TV or a NAS speaking SSDP) were asked one
/// after another, two seconds each, so six of them used up the whole search before a tuner was asked.
/// They're asked a few at a time now.
#[tokio::test]
async fn the_search_asks_devices_together() {
    let mut servers = Vec::new();
    let mut hosts = Vec::new();
    for _ in 0..7 {
        let s = TestServer::start(|_| Resp::hang()).await;
        hosts.push(s.addr.to_string());
        servers.push(s);
    }
    let tuner =
        TestServer::start(|_| Resp::ok(r#"{"DeviceID":"1234ABCD","FriendlyName":"Box","ModelNumber":"HDTC-2US","TunerCount":2}"#)).await;
    hosts.push(tuner.addr.to_string());
    let start = Instant::now();
    let found = tokio::time::timeout(Duration::from_secs(10), probe_devices(&Env::default(), hosts)).await.unwrap();
    let took = start.elapsed();
    assert!(found.len() == 1 && found[0].name == "Box", "found {found:?} in {took:?}");
    assert!(took < Duration::from_secs(5), "took {took:?}: still one after another");
}

proptest! {
    /// FuzzHDHRReply: whatever arrives, the parser answers and never panics.
    #[test]
    fn fuzz_hdhr_reply(b in proptest::collection::vec(any::<u8>(), 0..300)) {
        let _ = parse_hdhr_reply(&b);
    }

    #[test]
    fn fuzz_hdhr_reply_framed(body in proptest::collection::vec(any::<u8>(), 0..200)) {
        let _ = parse_hdhr_reply(&hdhr_packet(HDHR_DISCOVER_RES, &body));
    }
}

#[test]
fn hdhr_reply_seeds() {
    for body in [vec![0x02, 0x04, 0x12, 0x34, 0x56, 0x78, 0x10, 0x01, 0x02], b"\x2ahttp://".to_vec(), vec![0xff; 16]] {
        let _ = parse_hdhr_reply(&hdhr_packet(HDHR_DISCOVER_RES, &body));
    }
    let _ = parse_hdhr_reply(&[0xff; 16]);
}

#[test]
fn device_base_cases() {
    for (i, want) in
        [("192.168.1.5", "http://192.168.1.5"), ("http://box:5004/", "http://box:5004"), ("https://x.test/a/b", "https://x.test")]
    {
        assert_eq!(device_base(i).unwrap(), want, "{i}");
    }
    assert!(device_base("ftp://x").is_err());
}
