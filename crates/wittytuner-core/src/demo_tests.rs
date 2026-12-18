// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 WittyWilla and contributors

//! The demo tuner's tests: the port of demo_test.go, plus the device's own protocol.

use std::collections::HashMap;
use std::sync::Arc;

use futures_util::StreamExt;

use super::*;
use crate::programs::SystemPrograms;

/// An FFmpeg for the demo tuner's tests: WMS_FFMPEG, else one on the PATH. None means skip.
fn demo_ffmpeg() -> Option<String> {
    if let Ok(f) = std::env::var("WMS_FFMPEG")
        && !f.is_empty()
    {
        return Some(f);
    }
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .map(|d| d.join(if cfg!(windows) { "ffmpeg.exe" } else { "ffmpeg" }))
        .find(|p| p.is_file())
        .map(|p| p.to_string_lossy().to_string())
}

fn env_with(ffmpeg: &str) -> Env {
    set_demo_programs(Arc::new(SystemPrograms { ffmpeg: Some(ffmpeg.to_string()) }));
    Env { programs: Arc::new(SystemPrograms { ffmpeg: Some(ffmpeg.to_string()) }), ..Env::default() }
}

/// A port nothing on this machine uses right now, from the system, so tests running beside other
/// programs (a shared build machine) never fight over a fixed one.
fn free_port() -> String {
    let l = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
    l.local_addr().unwrap().port().to_string()
}

fn opts(kv: &[(&str, &str)]) -> HashMap<String, String> {
    kv.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()
}

fn client() -> reqwest::Client {
    reqwest::Client::builder().no_proxy().build().unwrap()
}

async fn get_json(dev: &DemoDev, path: &str) -> serde_json::Value {
    let r = client().get(format!("{}{path}", dev.base())).send().await.unwrap();
    assert_eq!(r.status(), 200, "{path}");
    serde_json::from_slice(&r.bytes().await.unwrap()).unwrap()
}

// TestDemoSettingsChecked
#[tokio::test]
async fn demo_settings_checked() {
    for o in [
        opts(&[("tuners", "0")]),
        opts(&[("tuners", "99")]),
        opts(&[("slowTune", "-1")]),
        opts(&[("dropEvery", "x")]),
        opts(&[("clips", "/no/such/folder")]),
        opts(&[("port", "80")]),
    ] {
        assert!(demo_device(&o, &Env::default()).is_err(), "{o:?} was accepted");
    }
    // A port another program holds is a clear message.
    let ln = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = ln.local_addr().unwrap().port().to_string();
    let err = demo_device(&opts(&[("port", &port)]), &Env::default()).err().expect("busy port accepted");
    assert!(err.to_string().contains("another program"), "busy port: {err}");
}

#[test]
fn settings_defaults_and_limits() {
    let s = read_demo_settings(&HashMap::new()).unwrap();
    assert_eq!(s, DemoSettings { tuners: 2, ..Default::default() });
    let s = read_demo_settings(&opts(&[("tuners", "8"), ("slowTune", "30"), ("dropEvery", "600")])).unwrap();
    assert_eq!((s.tuners, s.slow_tune.as_secs(), s.drop_every.as_secs()), (8, 30, 600 * 60));
    assert!(read_demo_settings(&opts(&[("slowTune", "31")])).is_err());
    assert!(read_demo_settings(&opts(&[("dropEvery", "601")])).is_err());
}

// TestDemoTunerTakesAFreePort: another program on the usual port gives the next free one, kept in the options.
#[tokio::test]
async fn demo_tuner_takes_a_free_port() {
    let Ok(busy) = std::net::TcpListener::bind(("127.0.0.1", 47601)) else {
        eprintln!("the usual port is already taken here, which is what this test makes");
        return;
    };
    let mut o = HashMap::new();
    let got = choose_demo_port(&mut o);
    // (Another test of this module may have a demo tuner on the usual port by now: then it is the answer.)
    assert!(!got.is_empty() && o["port"] == got, "port {got:?}, options {o:?}");
    let d = demo_device(&o, &Env::default()).expect("the chosen port can't be used");
    d.release();
    // A port someone chose is theirs, busy or not.
    let mut mine = opts(&[("port", DEMO_DEFAULT_PORT)]);
    assert_eq!(choose_demo_port(&mut mine), DEMO_DEFAULT_PORT);
    drop(busy);
}

// TestDemoChannelsWithoutDrawtext
#[cfg(unix)]
#[tokio::test]
async fn demo_channels_without_drawtext() {
    struct Listing(&'static str);
    impl Programs for Listing {
        fn ffmpeg(&self) -> Option<&str> {
            None
        }
        fn command(&self, _p: &str, _a: &[String]) -> tokio::process::Command {
            let mut c = tokio::process::Command::new("printf");
            c.arg("%s").arg(format!(" TSC drawbox  V->V  Draw a box.\n .. {}  V->V  A filter.\n", self.0));
            c
        }
    }
    assert!(!drawtext_in(&Listing("scale"), "ffmpeg-scale").await, "an FFmpeg listing only drawbox and scale was taken to have drawtext");
    assert!(drawtext_in(&Listing("drawtext"), "ffmpeg-drawtext").await, "an FFmpeg listing drawtext was taken not to have it");
    let c = DemoChannel { number: "1".into(), name: "News".into(), source: "testsrc2=size=640x360:rate=25".into(), ..Default::default() };
    assert!(!demo_args(&c, "").join(" ").contains("drawtext"), "no font, yet drawtext");
    assert!(demo_args(&c, "/fonts/Sans.ttf").join(" ").contains("drawtext=fontfile='/fonts/Sans.ttf'"), "a font, yet no drawtext");
}

#[test]
fn clips_get_their_own_arguments() {
    let c =
        DemoChannel { number: "11".into(), name: "Demo Clips 1".into(), source: "/clips/a.mp4".into(), clip: true, ..Default::default() };
    let a = demo_args(&c, "").join(" ");
    assert!(
        a.contains("-stream_loop -1 -i /clips/a.mp4")
            && a.contains("-map 0:a:0? -map 1:a -shortest")
            && a.contains("service_name=Demo Clips 1")
    );
}

// TUN-102: the font on Windows is looked for in WINDIR.
#[test]
fn font_lookup_uses_windir() {
    let w = font_candidates("windows", Some(r"D:\Win"));
    assert_eq!(w.len(), 2);
    assert!(w[0].to_string_lossy().starts_with(r"D:\Win") && w[0].to_string_lossy().ends_with("arial.ttf"));
    assert!(font_candidates("windows", None)[0].to_string_lossy().starts_with(r"C:\Windows"));
    assert!(font_candidates("windows", Some(""))[0].to_string_lossy().starts_with(r"C:\Windows"));
    assert!(font_candidates("darwin", None)[0].to_string_lossy().contains("Arial"));
    assert!(font_candidates("linux", None)[0].to_string_lossy().contains("DejaVu"));
}

#[test]
fn filter_text_drops_what_would_break_a_filter() {
    assert_eq!(filter_text("1 O'Neil: [A]; 100%, \\ x\n"), "1 ONeil A 100  x");
}

#[test]
fn guide_has_every_channel_and_the_same_titles() {
    let xml = guide_xml(&patterns());
    for c in patterns() {
        assert!(xml.contains(&format!("<channel id=\"{}\">", demo_guide_id(&c.number))));
    }
    assert!(xml.contains("channel=\"demo1.wittytuner\"") && xml.contains("<title>"));
    assert_eq!(demo_guide_id("7"), "demo7.wittytuner");
    // Four days of half hours for every pattern channel (a day or so less around a clock change).
    let n = xml.matches("<programme ").count();
    assert!(n >= patterns().len() * (4 * 24 * 2 - 2), "{n} programmes");
}

#[test]
fn discovery_answer_is_framed_with_a_crc() {
    let b = discovery_answer("http://127.0.0.1:47601", 2);
    assert_eq!(u16::from_be_bytes([b[0], b[1]]), HDHR_DISCOVER_RES);
    let n = u16::from_be_bytes([b[2], b[3]]) as usize;
    assert_eq!(b.len(), 4 + n + 4);
    assert_eq!(u32::from_le_bytes(b[4 + n..].try_into().unwrap()), crc32_ieee(&b[..4 + n]));
    assert_eq!(crc32_ieee(b"123456789"), 0xCBF4_3926);
}

// The device's own protocol, without FFmpeg: lineup, errors, scan, discovery.
#[tokio::test]
async fn device_speaks_the_lineup_protocol() {
    let port = free_port();
    let dev = demo_device(&opts(&[("port", port.as_str()), ("tuners", "1")]), &Env::default()).unwrap();
    let d = get_json(&dev, "/discover.json").await;
    assert_eq!(d["ModelNumber"], DEMO_MODEL);
    assert_eq!(d["TunerCount"], 1);
    assert_eq!(d["BaseURL"], dev.base());
    let lineup = get_json(&dev, "/lineup.json").await;
    let list = lineup.as_array().unwrap();
    assert_eq!(list.len(), patterns().len());
    assert_eq!(list[4]["Tags"], "drm");
    assert_eq!(list[0]["URL"], format!("{}/auto/v1", dev.base()));

    let c = client();
    let r = c.get(format!("{}/auto/v9", dev.base())).send().await.unwrap();
    assert_eq!(r.status(), 403);
    assert!(r.headers()["x-hdhomerun-error"].to_str().unwrap().starts_with("811"));
    let r = c.get(format!("{}/auto/v77", dev.base())).send().await.unwrap();
    assert_eq!(r.status(), 404);
    assert!(r.headers()["x-hdhomerun-error"].to_str().unwrap().starts_with("801"));
    assert_eq!(c.get(format!("{}/nothing", dev.base())).send().await.unwrap().status(), 404);

    // A scan starts, runs, and reports its progress.
    assert_eq!(get_json(&dev, "/lineup_status.json").await["ScanInProgress"], 0);
    let r = c.post(format!("{}/lineup.post?scan=start&source=Antenna", dev.base())).send().await.unwrap();
    assert_eq!(r.status(), 200);
    let st = get_json(&dev, "/lineup_status.json").await;
    assert_eq!(st["ScanInProgress"], 1);
    assert!(st["Progress"].as_i64().unwrap() < 100);

    // Discovery, if this machine's discovery port was ours to take.
    if dev.answers_discovery() {
        let sock = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let mut tags = vec![HDHR_TAG_TYPE, 4, 0, 0, 0, HDHR_TYPE_TUNER, HDHR_TAG_ID, 4, 0xff, 0xff, 0xff, 0xff];
        let req = hdhr_packet(HDHR_DISCOVER_REQ, &tags);
        tags.clear();
        sock.send_to(&req, ("127.0.0.1", HDHR_PORT)).await.unwrap();
        let mut buf = [0u8; 1500];
        let (n, _) = tokio::time::timeout(Duration::from_secs(5), sock.recv_from(&mut buf)).await.unwrap().unwrap();
        assert_eq!(&buf[..n], discovery_answer(&dev.base(), 1).as_slice());
    }
    dev.release();
}

// Without FFmpeg known, a channel says so instead of hanging.
#[tokio::test]
async fn stream_without_ffmpeg_says_so() {
    struct None_;
    impl Programs for None_ {
        fn ffmpeg(&self) -> Option<&str> {
            None
        }
        fn command(&self, p: &str, a: &[String]) -> tokio::process::Command {
            SystemPrograms::default().command(p, a)
        }
    }
    let env = Env { programs: Arc::new(None_), ..Env::default() };
    let port = free_port();
    let dev = demo_device(&opts(&[("port", port.as_str())]), &env).unwrap();
    // set_demo_programs from another test may have given it one: only an unset device is checked.
    if shared_programs().is_none() {
        let r = client().get(format!("{}/auto/v1", dev.base())).send().await.unwrap();
        // Another test may set them between the look above and the request: then nothing is checked.
        assert!(r.status() == 503 || shared_programs().is_some(), "{}", r.status());
    }
    dev.release();
}

// TestDemoTunerEndToEnd (the device half: the network driver half is in the end-to-end test below).
#[tokio::test]
async fn device_streams_mpegts_and_is_busy_when_full() {
    let Some(ff) = demo_ffmpeg() else {
        eprintln!("no FFmpeg: set WMS_FFMPEG");
        return;
    };
    let port = free_port();
    let dev = demo_device(&opts(&[("port", port.as_str()), ("tuners", "1")]), &env_with(&ff)).unwrap();
    let c = client();
    let r = tokio::time::timeout(Duration::from_secs(60), c.get(format!("{}/auto/v1", dev.base())).send()).await.unwrap().unwrap();
    assert_eq!(r.status(), 200);
    assert_eq!(r.headers()["content-type"], "video/mp2t");
    let mut body = r.bytes_stream();
    let mut got = Vec::new();
    while got.len() < 188 * 500 {
        let chunk = tokio::time::timeout(Duration::from_secs(60), body.next()).await.unwrap().expect("stream ended").unwrap();
        got.extend_from_slice(&chunk);
    }
    assert_eq!(got[0], 0x47);
    // One tuner, in use: the next channel is busy, as a real box says.
    let r = c.get(format!("{}/auto/v2", dev.base())).send().await.unwrap();
    assert_eq!(r.status(), 503);
    assert!(r.headers()["x-hdhomerun-error"].to_str().unwrap().starts_with("805"));
    drop(body);
    // Its guide.
    let guide = c.get(format!("{}/guide.xml", dev.base())).send().await.unwrap().text().await.unwrap();
    assert!(guide.contains("channel=\"demo1.wittytuner\"") && guide.contains("<title>"));
    dev.release();
}

// TestDemoTunerSlowAndDropping
#[tokio::test]
async fn device_tunes_slowly() {
    let Some(ff) = demo_ffmpeg() else {
        eprintln!("no FFmpeg: set WMS_FFMPEG");
        return;
    };
    let port = free_port();
    let dev = demo_device(&opts(&[("port", port.as_str()), ("slowTune", "2")]), &env_with(&ff)).unwrap();
    let began = Instant::now();
    let r = client().get(format!("{}/auto/v1", dev.base())).send().await.unwrap();
    let mut body = r.bytes_stream();
    let first = tokio::time::timeout(Duration::from_secs(60), body.next()).await.unwrap().expect("stream ended").unwrap();
    assert!(!first.is_empty());
    assert!(began.elapsed() >= Duration::from_secs(2), "tuned in {:?} with slow tuning of 2s", began.elapsed());
    drop(body);
    dev.release();
}

// TestDemoTunerEndToEnd: the lineup through the network driver's own code, tuning through the guard,
// busy on one tuner, the protected channel refused, the guide.
#[tokio::test]
async fn demo_tuner_end_to_end() {
    let Some(ff) = demo_ffmpeg() else { return };
    let env = env_with(&ff);
    let port = free_port();
    let s = crate::tuner::new_source(
        "demo",
        Config { name: "Demo tuner".into(), options: opts(&[("port", port.as_str()), ("tuners", "1")]) },
        env,
    )
    .unwrap();
    let list = s.channels().await.unwrap();
    assert_eq!(list.len(), patterns().len());
    let (mut news, mut protected) = (Channel::default(), Channel::default());
    for c in &list {
        assert_eq!(c.epg_id, demo_guide_id(&c.number), "{}", c.name);
        match c.number.as_str() {
            "1" => news = c.clone(),
            "9" => protected = c.clone(),
            _ => {}
        }
    }
    assert!(!protected.encrypted.is_empty(), "the protected demo channel isn't marked");
    let info = s.info();
    assert!(info.driver == "demo" && info.max_streams == 1 && info.guide_url.ends_with("/guide.xml"), "{info:?}");

    let mut st = tokio::time::timeout(Duration::from_secs(60), s.open(&news)).await.unwrap().unwrap();
    let mut got = 0usize;
    let mut first = None;
    let r = st.reader.as_mut().unwrap();
    while got < 188 * 500 {
        let b = tokio::time::timeout(Duration::from_secs(60), r.next()).await.unwrap().unwrap().unwrap();
        first.get_or_insert(b[0]);
        got += b.len();
    }
    assert_eq!(first, Some(0x47));
    assert!(matches!(s.open(&list[1]).await, Err(Error::Busy)), "a second channel on one tuner");
    drop(st);
    assert!(crate::error::is_encrypted(&s.open(&protected).await.unwrap_err()));
    let body = client().get(&info.guide_url).send().await.unwrap().text().await.unwrap();
    assert!(body.contains("channel=\"demo1.wittytuner\"") && body.contains("<title>"));
    s.close().await.unwrap();
}
