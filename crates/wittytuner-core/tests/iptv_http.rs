// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 WittyWilla and contributors

//! The `iptv` and `stream` drivers against fake servers on 127.0.0.1: what they open, refuse, and look at again.
//! (Ports of tuner_test.go, audit_test.go, recheck_test.go, limits_test.go, noaddress_test.go, helperenv_test.go.)
#![allow(missing_docs)]

mod f2support;

use std::collections::HashMap;
use std::io::Write;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::time::Duration;

use f2support::{Resp, serve, ts_packets};
use futures_util::StreamExt;
use wittytuner_core::error::{ENCRYPTED_LABEL, Error, is_encrypted, refusal_message};
use wittytuner_core::iptv::{HLS_RECHECK_MAX, HLS_RECHECK_MIN, HLS_VARIANTS_PER_CHECK, MAX_HLS_VARIANTS, open_http_stream_with};
use wittytuner_core::{Channel, Config, Env, Stream, mpegts, new_source};

const SAMPLE: &str = "#EXTM3U url-tvg=\"http://guide.test/epg.xml.gz,http://other.test/x\"
#EXTINF:-1 tvg-id=\"one.test\" tvg-chno=\"12\" tvg-logo=\"http://logo.test/1.png\" group-title=\"News, Weather\",News One, Live
#EXTVLCOPT:http-user-agent=Thing
http://stream.test/one.m3u8

#EXTINF:-1 tvg-name=\"Fallback\",
http://stream.test/two.ts
#EXTPROP:inputstream.adaptive.license_type=com.widevine.alpha
#EXTINF:-1,Locked Channel
https://stream.test/locked.mpd
#EXTINF:-1,Bad
file:///etc/passwd
rtsp://camera.test/1
";

fn cfg(name: &str, opts: &[(&str, &str)]) -> Config {
    Config { name: name.into(), options: opts.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect() }
}

async fn open_stream(url: &str) -> Result<Stream, Error> {
    let s = new_source("stream", cfg("S", &[("url", url)]), Env::default()).expect("a stream tuner");
    let ch = s.channels().await.expect("channels");
    assert_eq!(ch.len(), 1);
    s.open(&ch[0]).await
}

async fn read_all(st: &mut Stream) -> Result<usize, std::io::Error> {
    let mut n = 0;
    let r = st.reader.as_mut().expect("a reader");
    while let Some(c) = r.next().await {
        n += c?.len();
    }
    Ok(n)
}

fn gzip(b: &[u8]) -> Vec<u8> {
    let mut e = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    e.write_all(b).unwrap();
    e.finish().unwrap()
}

#[tokio::test]
async fn iptv_from_address_and_file() {
    let srv = serve(|r| {
        assert_eq!(r.header("User-Agent"), "Agent/1");
        Resp::ok(gzip(SAMPLE.as_bytes()))
    })
    .await;
    let s = new_source("iptv", cfg("P", &[("playlist", &srv.url()), ("userAgent", "Agent/1")]), Env::default()).unwrap();
    let ch = s.channels().await.unwrap();
    assert_eq!(ch.len(), 4, "{ch:?}"); // file:/// is dropped
    assert_eq!(s.info().guide_url, "http://guide.test/epg.xml.gz");
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("p.m3u");
    std::fs::write(&path, SAMPLE).unwrap();
    let s2 = new_source("iptv", cfg("", &[("playlist", path.to_str().unwrap())]), Env::default()).unwrap();
    assert_eq!(s2.channels().await.unwrap().len(), 4);
    assert!(new_source("iptv", cfg("", &[("playlist", "ftp://x.test/a")]), Env::default()).is_err(), "ftp playlist");
    assert!(new_source("iptv", cfg("", &[]), Env::default()).is_err(), "a playlist is required");
}

#[tokio::test]
async fn open_http_kinds() {
    let srv = serve(|r| match r.path.as_str() {
        "/clear.m3u8" => Resp::ok("#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXTINF:4,\nseg1.ts\n"),
        "/aes.m3u8" => Resp::ok("#EXTM3U\n#EXT-X-KEY:METHOD=AES-128,URI=\"k\"\n#EXTINF:4,\nseg1.ts\n"),
        "/drm.m3u8" => Resp::ok(
            "#EXTM3U\n#EXT-X-KEY:METHOD=SAMPLE-AES,KEYFORMAT=\"com.apple.streamingkeydelivery\",URI=\"skd://x\"\n#EXTINF:4,\nseg1.ts\n",
        ),
        "/none.m3u8" => Resp::ok("#EXTM3U\n#EXT-X-KEY:METHOD=NONE\n#EXTINF:4,\nseg1.ts\n"),
        "/master.m3u8" => Resp::ok("#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=1\naes.m3u8\n"),
        "/live.ts" => Resp::ok(ts_packets(0x100, false, 200)),
        "/locked.ts" => Resp::ok(ts_packets(0x100, true, 2000)),
        "/dtcp" => Resp::ok(ts_packets(0x100, false, 50)).typed("application/x-dtcp1; CONTENTFORMAT=video/mpeg"),
        "/drm.mpd" => Resp::ok(
            r#"<?xml version="1.0"?><MPD><Period><AdaptationSet><ContentProtection schemeIdUri="urn:x"/></AdaptationSet></Period></MPD>"#,
        ),
        "/busy" => Resp::status(503),
        "/gone" => Resp::status(404),
        "/video.mp4" => Resp::ok("....ftypisom"),
        _ => Resp::status(404),
    })
    .await;
    let u = srv.url();

    let st = open_stream(&format!("{u}/clear.m3u8")).await.expect("clear HLS");
    assert!(!st.input.is_empty());
    let joined = st.input.join(" ");
    assert!(!joined.contains("crypto"), "FFmpeg must not be able to decrypt: {joined}");
    assert!(joined.contains("-protocol_whitelist http,https,tcp,tls"), "no whitelist: {joined}");

    for p in ["/aes.m3u8", "/drm.m3u8", "/master.m3u8", "/dtcp", "/drm.mpd"] {
        let err = open_stream(&format!("{u}{p}")).await.expect_err(p);
        assert!(matches!(err, Error::Encrypted(_)), "{p} should be refused as encrypted, got {err}");
    }
    open_stream(&format!("{u}/none.m3u8")).await.expect("METHOD=NONE is not encrypted");

    let mut st = open_stream(&format!("{u}/live.ts")).await.unwrap();
    assert!(st.reader.is_some() && st.guard.is_some(), "raw TS goes through the guard");
    assert_eq!(read_all(&mut st).await.unwrap(), 200 * 188);

    let mut st = open_stream(&format!("{u}/locked.ts")).await.unwrap();
    let err = read_all(&mut st).await.expect_err("a scrambled stream must stop");
    assert!(mpegts::is_scrambled(&err), "{err}");
    let m = refusal_message("Ch", Error::Scrambled).to_string();
    assert!(m.contains("does not decrypt") && m.contains(ENCRYPTED_LABEL), "{m}");

    assert!(matches!(open_stream(&format!("{u}/busy")).await, Err(Error::Busy)), "503");
    assert!(open_stream(&format!("{u}/gone")).await.is_err(), "404");
    let st = open_stream(&format!("{u}/video.mp4")).await.expect("other formats go to FFmpeg");
    assert!(!st.input.is_empty());
}

#[tokio::test]
async fn srt_passphrase_refused() {
    let s = new_source("stream", cfg("", &[("url", "srt://a.test:9000?passphrase=secretsecret")]), Env::default()).unwrap();
    let ch = s.channels().await.unwrap();
    let err = s.open(&ch[0]).await.expect_err("refused");
    assert!(is_encrypted(&err), "{err}");
}

#[tokio::test]
async fn drm_entry_refused_before_any_request() {
    let s = new_source("stream", cfg("", &[("url", "http://never.test/x")]), Env::default()).unwrap();
    let ch = Channel {
        name: "L".into(),
        locator: "http://never.test/x".into(),
        encrypted: "the playlist lists a DRM licence for it".into(),
        ..Channel::default()
    };
    assert!(matches!(s.open(&ch).await, Err(Error::Encrypted(_))));
}

#[tokio::test]
async fn open_falls_back_to_alternatives() {
    let seen: Arc<std::sync::Mutex<(String, String)>> = Arc::default();
    let seen2 = seen.clone();
    let srv = serve(move |r| {
        if r.path == "/dead" {
            return Resp::status(404);
        }
        *seen2.lock().unwrap() = (r.header("User-Agent"), r.header("Referer"));
        let mut p = [0u8; 188];
        p[0] = 0x47;
        Resp::ok(p.repeat(10))
    })
    .await;
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("p.m3u");
    std::fs::write(&file, "#EXTM3U\n").unwrap();
    let s = new_source("iptv", cfg("", &[("playlist", file.to_str().unwrap())]), Env::default()).unwrap();
    let ch = Channel {
        name: "X".into(),
        locator: format!("{}/dead", srv.url()),
        alternates: vec![format!("{}/live", srv.url())],
        user_agent: "UA/9".into(),
        referrer: "https://ref.test/".into(),
        ..Channel::default()
    };
    s.open(&ch).await.expect("the alternative opens");
    assert_eq!(*seen.lock().unwrap(), ("UA/9".to_string(), "https://ref.test/".to_string()));
    // All down: the first address's error, in words that say what to try.
    let ch = Channel { alternates: vec![format!("{}/dead", srv.url())], user_agent: String::new(), referrer: String::new(), ..ch };
    let err = s.open(&ch).await.expect_err("all down");
    assert!(err.to_string().contains("out of date"), "{err}");
}

#[tokio::test]
async fn hls_with_every_variant_gone() {
    let srv = serve(|r| {
        if r.path == "/master.m3u8" { Resp::ok("#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=1000\nvideo.m3u8\n") } else { Resp::status(404) }
    })
    .await;
    let ch = Channel { name: "X".into(), locator: format!("{}/master.m3u8", srv.url()), ..Channel::default() };
    let err = open_http_stream_with(&Env::default(), &ch, "", &vec![], Duration::from_secs(20)).await.expect_err("gone");
    assert!(err.to_string().contains("isn't there"), "{err}");
}

// FFmpeg may pick any variant of a stream, so a clear first one says nothing.
#[tokio::test]
async fn every_hls_variant_is_checked() {
    const CLEAR: &str = "#EXTM3U\n#EXT-X-TARGETDURATION:6\n#EXTINF:6,\nseg.ts\n";
    const LOCKED: &str = "#EXTM3U\n#EXT-X-KEY:METHOD=AES-128,URI=\"https://k/k\"\n#EXTINF:6,\nseg.ts\n";
    let many = format!("#EXTM3U\n{}", "#EXT-X-STREAM-INF:BANDWIDTH=1\nclear.m3u8\n".repeat(MAX_HLS_VARIANTS + 1));
    let srv = serve(move |r| match r.path.as_str() {
        "/clear.m3u8" => Resp::ok(CLEAR),
        "/locked.m3u8" => Resp::ok(LOCKED),
        "/both-clear.m3u8" => Resp::ok("#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=1\nclear.m3u8\n#EXT-X-STREAM-INF:BANDWIDTH=2\nclear.m3u8\n"),
        "/second-locked.m3u8" => Resp::ok("#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=1\nclear.m3u8\n#EXT-X-STREAM-INF:BANDWIDTH=2\nlocked.m3u8\n"),
        "/audio-locked.m3u8" => Resp::ok("#EXTM3U\n#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"a\",NAME=\"a\",URI=\"locked.m3u8\"\n#EXT-X-STREAM-INF:BANDWIDTH=1,AUDIO=\"a\"\nclear.m3u8\n"),
        "/one-unread.m3u8" => Resp::ok("#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=1\nclear.m3u8\n#EXT-X-STREAM-INF:BANDWIDTH=2\ngone.m3u8\n"),
        "/many.m3u8" => Resp::ok(many.clone()),
        _ => Resp::status(404),
    })
    .await;
    let u = srv.url();
    let st = open_stream(&format!("{u}/both-clear.m3u8")).await.expect("all clear");
    assert!(st.verified);
    for p in ["/second-locked.m3u8", "/audio-locked.m3u8"] {
        let err = open_stream(&format!("{u}{p}")).await.expect_err(p);
        assert!(matches!(err, Error::Encrypted(_)), "{p} should be refused as encrypted, got {err}");
    }
    // It may still play, but nobody can say it's clear.
    for p in ["/one-unread.m3u8", "/many.m3u8"] {
        let st = open_stream(&format!("{u}{p}")).await.unwrap_or_else(|e| panic!("{p}: {e}"));
        assert!(!st.verified, "{p} was not read all the way through, and was called clear");
    }
}

// A stream that sends its headers and the start of a playlist, then nothing, held the opening, and with
// it the tuner, for good. Probing it now gives up.
#[tokio::test]
async fn opening_a_stream_that_stalls_gives_up() {
    for (name, ct, first) in [("a playlist", "application/vnd.apple.mpegurl", "#EXTM3U\n"), ("nothing at all", "video/mp2t", "")] {
        let srv = serve(move |_| Resp::ok(first).typed(ct).hanging()).await;
        let ch = Channel { name: "Stalls".into(), locator: format!("{}/live.m3u8", srv.url()), ..Channel::default() };
        let r = tokio::time::timeout(
            Duration::from_secs(5),
            open_http_stream_with(&Env::default(), &ch, "", &vec![], Duration::from_millis(300)),
        )
        .await
        .unwrap_or_else(|_| panic!("{name}: still opening after 5 s"));
        assert!(r.is_err(), "{name}: a stream that sent nothing was opened");
    }
}

// A stream's address can hold a login, and this error reaches whoever tried to tune.
#[tokio::test]
async fn a_stream_that_cant_be_reached_doesnt_name_itself() {
    let addr = "http://user:SECRET@127.0.0.1:1/live/USERNAME/PASSWORD/1.ts?key=KEYVALUE";
    let err = open_stream(addr).await.expect_err("it opened");
    let m = err.to_string();
    for word in ["SECRET", "USERNAME", "PASSWORD", "KEYVALUE", "/live/"] {
        assert!(!m.contains(word), "{word:?} is in {m:?}");
    }
    assert!(m.contains("could not be reached"), "{m}");
}

const CLEAR_MEDIA: &str = "#EXTM3U\n#EXT-X-TARGETDURATION:6\n#EXTINF:6,\nseg.ts\n";
const LOCKED_MEDIA: &str = "#EXTM3U\n#EXT-X-TARGETDURATION:6\n#EXT-X-KEY:METHOD=SAMPLE-AES,URI=\"key\"\n#EXTINF:6,\nseg.ts\n";

// A live playlist that adds a key partway through, as an opening check can't see.
#[tokio::test]
async fn recheck_finds_a_key_that_comes_later() {
    for (name, master) in [("a media playlist", ""), ("behind a master", "#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=1\nmedia.m3u8\n")] {
        let locked = Arc::new(AtomicBool::new(false));
        let l = locked.clone();
        let srv = serve(move |r| {
            let media = || Resp::ok(if l.load(Ordering::Relaxed) { LOCKED_MEDIA } else { CLEAR_MEDIA });
            match r.path.as_str() {
                "/media.m3u8" => media(),
                "/live.m3u8" if master.is_empty() => media(),
                "/live.m3u8" => Resp::ok(master),
                _ => Resp::status(404),
            }
        })
        .await;
        let st = open_stream(&format!("{}/live.m3u8", srv.url())).await.unwrap();
        let recheck = st.recheck.clone().expect("a recheck");
        assert!(st.verified, "{name}");
        let r = recheck().await;
        assert!(r.why.is_empty() && r.error.is_none(), "{name}: clear so far: {r:?}");
        assert_eq!(r.next, Duration::from_secs(6), "{name}: it should go by the playlist's own target duration");
        locked.store(true, Ordering::Relaxed);
        let r = recheck().await;
        assert!(r.error.is_none() && r.why.contains("DRM"), "{name}: the key went unnoticed: {r:?}");
    }
}

// A failure to find out says nothing: a clear stream goes on, and a key still counts when it comes with an error.
#[tokio::test]
async fn recheck_through_failures() {
    let mode = Arc::new(std::sync::Mutex::new("clear"));
    let m = mode.clone();
    let srv = serve(move |_| match *m.lock().unwrap() {
        "down" => Resp::status(503),
        "key with an error" => Resp { status: 500, ..Resp::ok(LOCKED_MEDIA) },
        _ => Resp::ok(CLEAR_MEDIA),
    })
    .await;
    let st = open_stream(&format!("{}/live.m3u8", srv.url())).await.unwrap();
    let recheck = st.recheck.clone().unwrap();
    let r = recheck().await;
    assert!(r.why.is_empty() && r.error.is_none(), "{r:?}");
    *mode.lock().unwrap() = "down";
    let r = recheck().await;
    assert!(r.why.is_empty() && r.error.is_some(), "a failure: {r:?}");
    assert!(r.next >= HLS_RECHECK_MIN, "it should still say when to try again: {:?}", r.next);
    *mode.lock().unwrap() = "key with an error";
    assert!(!recheck().await.why.is_empty(), "a key came back and went unnoticed");
}

// How often it looks, on the smallest of machines: never much more than its floor, and a master of many
// variants has only a few read each time, but all of them in turn.
#[tokio::test]
async fn recheck_is_light() {
    for (target, want) in [("1", HLS_RECHECK_MIN), ("6", Duration::from_secs(6)), ("600", HLS_RECHECK_MAX), ("nonsense", HLS_RECHECK_MIN)] {
        let srv = serve(move |_| Resp::ok(format!("#EXTM3U\n#EXT-X-TARGETDURATION:{target}\n#EXTINF:6,\nseg.ts\n"))).await;
        let st = open_stream(&format!("{}/live.m3u8", srv.url())).await.unwrap();
        let r = (st.recheck.clone().unwrap())().await;
        assert!(r.error.is_none(), "target {target}: {r:?}");
        assert_eq!(r.next, want, "target {target}");
    }

    const VARIANTS: usize = 10;
    let asked: Arc<Vec<AtomicI64>> = Arc::new((0..VARIANTS).map(|_| AtomicI64::new(0)).collect());
    let a = asked.clone();
    let master: String = std::iter::once("#EXTM3U\n".to_string())
        .chain((0..VARIANTS).map(|i| format!("#EXT-X-STREAM-INF:BANDWIDTH=1\nv{i}.m3u8\n")))
        .collect();
    let srv = serve(move |r| {
        if r.path == "/live.m3u8" {
            return Resp::ok(master.clone());
        }
        if let Some(i) = r.path.strip_prefix("/v").and_then(|p| p.strip_suffix(".m3u8")).and_then(|n| n.parse::<usize>().ok()) {
            a[i].fetch_add(1, Ordering::Relaxed);
            return Resp::ok(CLEAR_MEDIA);
        }
        Resp::status(404)
    })
    .await;
    let st = open_stream(&format!("{}/live.m3u8", srv.url())).await.unwrap();
    let recheck = st.recheck.clone().unwrap();
    asked.iter().for_each(|c| c.store(0, Ordering::Relaxed));
    assert!(recheck().await.error.is_none());
    let read: i64 = asked.iter().map(|c| c.load(Ordering::Relaxed)).sum();
    assert_eq!(read as usize, HLS_VARIANTS_PER_CHECK, "variants read in one check");
    for _ in 0..VARIANTS {
        assert!(recheck().await.error.is_none());
    }
    for (i, c) in asked.iter().enumerate() {
        assert!(c.load(Ordering::Relaxed) > 0, "variant {i} was never looked at");
    }
}

// The helper process has only these to go on, as the server's own checks are in another process.
#[tokio::test]
async fn helper_clients() {
    let srv = serve(|_| Resp::ok("here")).await;
    // By name: the filter on what a name resolves to.
    let url = format!("http://localhost:{}/", srv.addr.port());
    let away = wittytuner_core::helperenv::helper_env(false);
    assert!(away.http.get(&url).send().await.is_err(), "a stream from the internet reached this machine");
    let home = wittytuner_core::helperenv::helper_env(true);
    let res = home.http.get(&url).send().await.expect("at home");
    assert_eq!(res.text().await.unwrap(), "here");
}

// A redirect is a way home too.
#[tokio::test]
async fn redirects_cant_lead_home() {
    let srv = serve(|r| match r.path.as_str() {
        "/meta" => Resp::redirect("http://169.254.169.254/latest"),
        "/scheme" => Resp::redirect("file:///etc/passwd"),
        "/ok" => Resp::ok("fine"),
        _ => Resp::redirect("/ok"),
    })
    .await;
    let home = wittytuner_core::helperenv::helper_env(true);
    assert!(home.http.get(format!("{}/meta", srv.url())).send().await.is_err(), "followed /meta");
    // reqwest leaves a redirect to a scheme it does not speak unfollowed (the 302 itself comes back),
    // where Go errored: either way nothing is fetched from the file.
    match home.http.get(format!("{}/scheme", srv.url())).send().await {
        Err(_) => {}
        Ok(r) => assert_eq!(r.status().as_u16(), 302, "followed /scheme"),
    }
    assert_eq!(home.http.get(format!("{}/start", srv.url())).send().await.unwrap().text().await.unwrap(), "fine");
    // A stream from elsewhere may not name this machine at all.
    let env = Env { refuse_here: true, ..Env::default() };
    let ch = Channel { name: "X".into(), locator: format!("{}/ok", srv.url()), ..Channel::default() };
    assert!(open_http_stream_with(&env, &ch, "", &Vec::new(), Duration::from_secs(5)).await.is_err());
}

// What the archive sends is held to every rule a live stream is. (TestOpenArchive)
#[tokio::test]
async fn open_archive() {
    let asked = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let a2 = asked.clone();
    let srv = serve(move |r| match r.path.split('?').next().unwrap_or("") {
        "/ch.ts" => {
            a2.lock().unwrap().push(r.path.split_once('?').map(|x| x.1).unwrap_or("").to_string());
            Resp::ok(ts_packets(0x100, false, 50))
        }
        "/archive/locked.m3u8" => Resp::ok("#EXTM3U\n#EXT-X-KEY:METHOD=AES-128,URI=\"k\"\n#EXTINF:4,\nseg1.ts\n#EXT-X-ENDLIST\n"),
        _ => Resp::status(404),
    })
    .await;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("list.m3u");
    std::fs::write(&path, format!("#EXTM3U\n#EXTINF:-1 catchup=\"shift\" catchup-days=\"1\",Ch\n{}/ch.ts\n", srv.url())).unwrap();
    let s = new_source("iptv", cfg("", &[("playlist", path.to_str().unwrap())]), Env::default()).unwrap();
    let list = s.channels().await.unwrap();
    assert_eq!(list.len(), 1);
    let mut ch = list[0].clone();
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs() as i64;
    let start = now - 3600;
    ch.archive_start = start;
    let st = s.open(&ch).await.expect("archive");
    assert!(st.guard.is_some());
    drop(st);
    {
        let a = asked.lock().unwrap();
        assert_eq!(a.len(), 1, "{a:?}");
        assert!(a[0].starts_with(&format!("utc={start}&lutc=")), "asked for {a:?}");
    }
    ch.archive_start = now - 48 * 3600;
    let e = s.open(&ch).await.unwrap_err();
    assert!(e.to_string().contains("too long ago"), "outside the window: {e}");
    let locked = Channel {
        name: "Locked".into(),
        locator: format!("{}/ch.ts", srv.url()),
        catchup: "default".into(),
        catchup_days: 1,
        catchup_source: format!("{}/archive/locked.m3u8", srv.url()),
        archive_start: start,
        ..Channel::default()
    };
    let e = s.open(&locked).await.unwrap_err();
    assert!(matches!(e, Error::Encrypted(_)), "an encrypted archive must be refused: {e}");
    assert_eq!(asked.lock().unwrap().len(), 1, "the live address was asked for instead");
}

// A playlist from elsewhere can't send its archive home, any more than its live streams.
// (TestArchiveFromElsewhereCantLeadHome; the name-resolving case needs a resolver override Go had and
// is covered for names by `names_that_are_really_addresses` and the helper clients' resolver test.)
#[tokio::test]
async fn archive_from_elsewhere_cant_lead_home() {
    let s = new_source("iptv", cfg("", &[("playlist", "https://iptv.example/list.m3u")]), Env::default()).unwrap();
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs() as i64;
    for src in ["http://127.0.0.1:1/archive.ts", "file:///etc/passwd"] {
        let ch = Channel {
            name: "Ch".into(),
            locator: "http://stream.example/live.ts".into(),
            catchup: "default".into(),
            catchup_days: 1,
            catchup_source: src.into(),
            archive_start: now - 3600,
            ..Channel::default()
        };
        let e = s.open(&ch).await.unwrap_err();
        assert!(!e.to_string().contains("could not be reached"), "{src}: {e}");
    }
}

#[allow(dead_code)]
fn _unused(_: HashMap<String, String>) {}

/// At home a DASH manifest is the owner's business. (The internet's: `dash_from_the_internet_is_refused`.)
#[tokio::test]
async fn a_dash_stream_opens_at_home() {
    let srv = serve(|_| Resp::ok(r#"<?xml version="1.0"?><MPD><Period></Period></MPD>"#)).await;
    let url = format!("{}/live.mpd", srv.url());
    let st = open_stream(&url).await.expect("the owner's own");
    assert!(st.verified && st.input.contains(&url), "{:?}", st.input);
}
