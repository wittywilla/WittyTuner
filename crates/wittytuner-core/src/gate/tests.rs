// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 WittyWilla and contributors

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use proptest::prelude::*;

use super::*;
use crate::testhttp::{Resp, Server, serve as site, ts_packet};

type Why = Arc<Mutex<Option<String>>>;

async fn gate(address: &str, input: &[&str], home: bool) -> (Gate, Why) {
    let why = Why::default();
    let w = why.clone();
    let mut input: Vec<String> = input.iter().map(|s| (*s).to_owned()).collect();
    input.extend(["-i".to_owned(), address.to_owned()]);
    let told = Box::new(move |s: &str| *w.lock().unwrap() = Some(s.to_owned()));
    (Gate::new(address, &input, home, told).await.unwrap(), why)
}

fn entry(g: &Gate) -> String {
    format!("{}{}", g.shared.prefix, g.entry)
}

async fn get(url: &str) -> (u16, Vec<u8>) {
    let r = reqwest::get(url).await.unwrap();
    (r.status().as_u16(), r.bytes().await.unwrap().to_vec())
}

fn base() -> Url {
    Url::parse("http://upstream.invalid/live/l.m3u8").unwrap()
}

fn clear(g: &Gate, text: &str) -> String {
    match g.shared.rewrite(&base(), text.as_bytes()).unwrap() {
        Read::Clear(s) => s,
        Read::Locked(why) => panic!("{why}"),
    }
}

/// The addresses a rewritten playlist names.
fn addresses(text: &str) -> Vec<String> {
    text.lines().filter(|l| !l.starts_with('#')).map(str::to_owned).collect()
}

async fn answers(status: u16, body: impl Into<Vec<u8>>) -> Server {
    let body = body.into();
    site(move |_| Resp { status, body: body.clone(), headers: vec![] }).await
}

#[tokio::test]
async fn every_address_is_rewritten() {
    let (g, _) = gate("http://upstream.invalid/live/l.m3u8", &[], true).await;
    let s = clear(
        &g,
        r#"#EXTM3U
#EXT-X-VERSION:6
#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID="a",NAME="English, main",URI="audio/en.m3u8"
#EXT-X-I-FRAME-STREAM-INF:BANDWIDTH=1,URI="http://elsewhere.invalid/iframe.m3u8"
#EXT-X-SESSION-DATA:DATA-ID="x",URI="http://elsewhere.invalid/data.json"
#EXT-X-STREAM-INF:BANDWIDTH=1000,AUDIO="a"
low/index.m3u8?t=1
#EXT-X-STREAM-INF:BANDWIDTH=2000
https://cdn.invalid/high.m3u8
"#,
    );
    assert!(!s.contains("invalid") && !s.contains("elsewhere"), "an address got through:\n{s}");
    assert!(s.contains(r#"NAME="English, main""#) && s.contains(r#"BANDWIDTH=1000,AUDIO="a""#), "{s}");
    for want in
        ["http://upstream.invalid/live/audio/en.m3u8", "http://upstream.invalid/live/low/index.m3u8?t=1", "https://cdn.invalid/high.m3u8"]
    {
        let names = g.shared.names();
        assert_eq!(names.named[&names.by_address[want]].1, Kind::Playlist, "{want}");
    }

    let s = clear(
        &g,
        r#"#EXTM3U
#EXT-X-TARGETDURATION:6
#EXT-X-MAP:URI="init.bin",BYTERANGE="100@0"
#EXT-X-KEY:METHOD=NONE
#EXTINF:6,
seg1.m4s
#EXT-X-PART:DURATION=1,URI="part.m4s"
#EXT-X-SOMETHING-NEW:Uri = "http://elsewhere.invalid/x"
#EXT-X-BYTERANGE:100@200
#EXTINF:6,
../seg2
"#,
    );
    for tag in ["#EXT-X-KEY:METHOD=NONE\n", "#EXT-X-BYTERANGE:100@200\n", r#"BYTERANGE="100@0""#] {
        assert!(s.contains(tag), "a tag was lost: {tag}\n{s}");
    }
    assert!(!s.contains("part.m4s") && !s.contains("#EXT-X-PART") && !s.contains("elsewhere"), "{s}");
    assert!(s.contains(".mp4\"") && addresses(&s).iter().all(|a| a.ends_with(".m4s")), "FFmpeg goes by these endings:\n{s}");
    assert_eq!(
        s,
        clear(
            &g,
            "#EXTM3U\n#EXT-X-TARGETDURATION:6\n#EXT-X-MAP:URI=\"init.bin\",BYTERANGE=\"100@0\"\n#EXT-X-KEY:METHOD=NONE\n#EXTINF:6,\nseg1.m4s\n#EXT-X-BYTERANGE:100@200\n#EXTINF:6,\n../seg2\n"
        ),
        "an address keeps its name"
    );
}

/// Each of these is a key, however it is dressed up.
#[tokio::test]
async fn every_kind_of_key_is_refused() {
    let (g, _) = gate("http://upstream.invalid/l.m3u8", &[], true).await;
    for l in [
        r#"#EXT-X-KEY:METHOD=AES-128,URI="key""#,
        r#"#EXT-X-KEY:METHOD=SAMPLE-AES,URI="key""#,
        r#"#EXT-X-KEY:METHOD=SAMPLE-AES-CTR,KEYFORMAT="com.example",URI="key""#,
        r#"#EXT-X-SESSION-KEY:METHOD=SAMPLE-AES,URI="key""#,
        r#"#EXT-X-KEY:METHOD=AES-128,URI="key",IV="METHOD=NONE""#,
        r#"#EXT-X-KEY:URI="METHOD=NONE",METHOD=AES-128"#,
        r#"#EXT-X-KEY:METHOD=NONE,METHOD=AES-128,URI="key""#,
        r#"#EXT-X-KEY:URI="key""#,
        "#EXT-X-KEY:",
        "  #EXT-X-KEY:METHOD=AES-128,URI=\"key\"  ",
        // FFmpeg ends a line at these too.
        "#EXTINF:1,x\r#EXT-X-KEY:METHOD=AES-128,URI=\"key\"",
        "#EXTINF:1,x\0#EXT-X-KEY:METHOD=AES-128,URI=\"key\"",
        // After an address that can't be followed.
        "file:///x\n#EXT-X-KEY:METHOD=AES-128,URI=\"key\"",
    ] {
        let text = format!("#EXTM3U\n{l}\n#EXTINF:1,\nseg.ts\n");
        assert!(matches!(g.shared.rewrite(&base(), text.as_bytes()), Ok(Read::Locked(_))), "{l}");
        assert!(!crate::hls::hls_protection(text.as_bytes()).is_empty(), "the first look sees it too: {l}");
    }
    for l in ["#EXT-X-KEY:METHOD=NONE", r#"#EXT-X-KEY:METHOD="NONE""#] {
        clear(&g, &format!("#EXTM3U\n{l}\n"));
    }
}

/// A playlist can't send FFmpeg to a file, or to anything else that isn't the web.
#[tokio::test]
async fn other_kinds_of_address_are_refused() {
    let (g, _) = gate("http://upstream.invalid/l.m3u8", &[], true).await;
    for r in [
        "file:///etc/passwd",
        "concat:a|b",
        "data:text/plain,x",
        "ftp://h/x",
        "http://",
        "crypto+http://h/x",
        "pipe:0",
        "lavfi:testsrc",
        "file:///c:/x",
    ] {
        for text in [
            format!("#EXTM3U\n#EXTINF:1,\n{r}\n"),
            format!("#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=1\n{r}\n"),
            format!("#EXTM3U\n#EXT-X-MAP:URI=\"{r}\"\n"),
        ] {
            assert!(g.shared.rewrite(&base(), text.as_bytes()).is_err(), "{text}");
        }
    }
}

/// The stream's address and login are the gate's business, not on FFmpeg's command line.
#[tokio::test]
async fn the_command_line_holds_only_the_gate() {
    let options = [
        "-protocol_whitelist",
        "http,https,tcp,tls",
        "-reconnect",
        "1",
        "-user_agent",
        "Box/1",
        "-headers",
        "Cookie: id=1\r\nX-Token: abc\r\n",
    ];
    let address = "https://user:secret@tv.invalid/live.m3u8?key=hunter2";
    let (g, _) = gate(address, &options, true).await;
    let mut input: Vec<String> = options.map(str::to_owned).into();
    input.extend(["-i".into(), address.into()]);
    let args = g.args(&input).join(" ");
    for s in ["secret", "hunter2", "Cookie", "X-Token", "Box/1", "https", "tls", "tv.invalid"] {
        assert!(!args.contains(s), "{s} is on the command line: {args}");
    }
    assert_eq!(args, format!("-protocol_whitelist http,tcp -reconnect 1 -i {}", entry(&g)));
}

#[tokio::test]
async fn the_server_gets_what_it_wants_to_see() {
    let seen = Arc::new(Mutex::new(vec![]));
    let s = seen.clone();
    let server = site(move |r| {
        let h = |k: &str| r.headers.get(k).cloned().unwrap_or_default();
        s.lock().unwrap().push((r.path().to_owned(), h("user-agent"), h("cookie"), h("range")));
        match r.path() {
            "/live.m3u8" => Resp::text("#EXTM3U\n#EXT-X-TARGETDURATION:1\n#EXTINF:1,\nseg.ts\n"),
            _ => Resp { status: 206, body: b"abc".to_vec(), headers: vec![("Content-Range".into(), "bytes 2-4/10".into())] },
        }
    })
    .await;
    let (g, _) = gate(&format!("{}/live.m3u8", server.url()), &["-user_agent", "Box/1", "-headers", "Cookie: id=1\r\n"], true).await;
    let (code, body) = get(&entry(&g)).await;
    assert_eq!(code, 200);
    let segment = addresses(&String::from_utf8(body).unwrap()).remove(0);
    let r = reqwest::Client::new().get(&segment).header("Range", "bytes=2-4").send().await.unwrap();
    assert_eq!((r.status().as_u16(), r.headers()["content-range"].to_str().unwrap()), (206, "bytes 2-4/10"));
    assert_eq!(r.text().await.unwrap(), "abc");
    let want = [("/live.m3u8", ""), ("/seg.ts", "bytes=2-4")].map(|(p, r)| (p.into(), "Box/1".into(), "id=1".into(), r.into()));
    assert_eq!(*seen.lock().unwrap(), want);
}

/// A login goes to the server it is for, not to where that one sends the request on.
#[tokio::test]
async fn a_login_is_not_sent_on_to_another_host() {
    let cookie = Arc::new(Mutex::new(None));
    let c = cookie.clone();
    let other = site(move |r| {
        *c.lock().unwrap() = Some(r.headers.get("cookie").cloned());
        Resp::text("x")
    })
    .await;
    let to = format!("http://localhost:{}/b.ts", other.addr.port());
    let first = site(move |_| Resp { status: 302, body: vec![], headers: vec![("Location".into(), to.clone())] }).await;
    let (g, _) = gate(&format!("{}/a.ts", first.url()), &["-headers", "Cookie: id=1\r\n"], true).await;
    assert_eq!(get(&entry(&g)).await, (200, b"x".to_vec()));
    assert_eq!(*cookie.lock().unwrap(), Some(None));
}

#[tokio::test]
async fn it_needs_its_secret() {
    let asked = Arc::new(AtomicUsize::new(0));
    let a = asked.clone();
    let server = site(move |_| {
        a.fetch_add(1, Ordering::SeqCst);
        Resp::text("x")
    })
    .await;
    let (g, _) = gate(&format!("{}/a.ts", server.url()), &[], true).await;
    let host = g.shared.prefix.strip_suffix(&g.shared.path).unwrap();
    for p in ["/".into(), format!("/{}", g.entry), format!("/wrong/{}", g.entry), format!("{}none.ts", g.shared.path)] {
        assert_eq!(get(&format!("{host}{p}")).await.0, 404, "{p}");
    }
    assert_eq!(reqwest::Client::new().post(entry(&g)).send().await.unwrap().status(), 404);
    assert_eq!(asked.load(Ordering::SeqCst), 0);
}

/// A segment that turns out to be a playlist would have FFmpeg following its addresses by itself.
#[tokio::test]
async fn a_playlist_dressed_as_a_segment_is_refused() {
    for body in [
        "#EXTM3U\n#EXTINF:1,\nhttp://192.0.2.1/secret\n",
        "\u{feff}#EXTM3U\n",
        "ffconcat version 1.0\nfile /etc/passwd\n",
        "<MPD></MPD>",
        "<?xml version=\"1.0\"?>",
    ] {
        let server = answers(200, body).await;
        let (g, _) = gate(&format!("{}/live.m3u8", server.url()), &[], true).await;
        let at = Url::parse(&server.url()).unwrap();
        let Ok(Read::Clear(text)) = g.shared.rewrite(&at, b"#EXTM3U\n#EXTINF:1,\nseg.ts\n") else { panic!() };
        assert_eq!(get(&addresses(&text)[0]).await, (502, vec![]), "{body}");
    }
    // Nor may the channel itself become a manifest once it was looked at.
    let server = answers(200, "<MPD><BaseURL>http://192.0.2.1/</BaseURL></MPD>").await;
    let (g, _) = gate(&format!("{}/film.mp4", server.url()), &[], true).await;
    assert_eq!(get(&entry(&g)).await, (502, vec![]));
}

/// The first look saw a video file. A second look at the same address can't turn into an encrypted playlist
/// that FFmpeg alone reads.
#[tokio::test]
async fn a_stream_that_turns_into_a_key_is_refused_for_good() {
    for status in [200, 404] {
        let server = answers(status, "#EXTM3U\n#EXT-X-KEY:METHOD=AES-128,URI=\"k\"\n#EXTINF:1,\ns.ts\n").await;
        let (g, why) = gate(&format!("{}/film.mp4", server.url()), &[], true).await;
        assert_eq!(get(&entry(&g)).await, (403, vec![]), "a key that comes with a {status} is still a key");
        assert!(why.lock().unwrap().as_deref().unwrap().contains("encrypted"));
        drop(server);
        assert_eq!(get(&entry(&g)).await.0, 403, "refused is refused from then on");
    }
}

#[tokio::test]
async fn a_scrambled_segment_is_refused_and_a_clear_one_passes_whole() {
    let server = answers(200, ts_packet(0x100, true).repeat(200)).await;
    let (g, why) = gate(&format!("{}/s.ts", server.url()), &[], true).await;
    assert_eq!(get(&entry(&g)).await.0, 403);
    assert_eq!(why.lock().unwrap().as_deref(), Some(SCRAMBLED_REASON));

    let bytes = ts_packet(0x100, false).repeat(2000);
    let server = answers(200, bytes.clone()).await;
    let (g, why) = gate(&format!("{}/s.ts", server.url()), &[], true).await;
    assert!(get(&entry(&g)).await == (200, bytes));
    assert_eq!(*why.lock().unwrap(), None);
}

/// Scrambling that starts long after the first look ends the stream all the same.
#[tokio::test]
async fn a_stream_that_turns_scrambled_as_it_plays_is_stopped() {
    let mut bytes = ts_packet(0x100, false).repeat(4000);
    bytes.extend(ts_packet(0x100, true).repeat(4000));
    let server = answers(200, bytes).await;
    let (g, why) = gate(&format!("{}/live.ts", server.url()), &[], true).await;
    let r = reqwest::get(entry(&g)).await.unwrap();
    assert_eq!(r.status(), 200, "it starts clear");
    assert!(r.bytes().await.is_err(), "it is cut short");
    assert_eq!(why.lock().unwrap().as_deref(), Some(SCRAMBLED_REASON));
    assert_eq!(get(&entry(&g)).await.0, 403, "and stays refused");
}

/// A playlist from the internet can't use the gate to reach this machine or the home network, by address, by
/// name, or by a redirect.
#[tokio::test]
async fn from_the_internet_it_stays_there() {
    let asked = Arc::new(AtomicUsize::new(0));
    let a = asked.clone();
    let server = site(move |_| {
        a.fetch_add(1, Ordering::SeqCst);
        Resp::text("x")
    })
    .await;
    let port = server.addr.port();
    for host in ["127.0.0.1", "localhost", "[::ffff:127.0.0.1]"] {
        let (g, _) = gate(&format!("http://{host}:{port}/a.ts"), &[], false).await;
        assert_eq!(get(&entry(&g)).await.0, 502, "{host}");
    }
    assert_eq!(asked.load(Ordering::SeqCst), 0);
}

/// Even a stream at home can't ask a cloud host about itself, by its own address or by a redirect.
#[tokio::test]
async fn at_home_it_refuses_a_cloud_hosts_own_address() {
    let to = "http://169.254.169.254/latest/meta-data/";
    let server = site(move |_| Resp { status: 302, body: vec![], headers: vec![("Location".into(), to.into())] }).await;
    for address in [to.to_owned(), format!("{}/a.ts", server.url())] {
        let (g, _) = gate(&address, &[], true).await;
        let e = g.shared.ask(&address, None).await.unwrap_err().to_string();
        assert!(e.contains("refusing"), "{e}");
        assert_eq!(get(&entry(&g)).await.0, 502);
    }
}

/// Addresses a playlist makes up can't grow memory for ever, and playlists are never forgotten.
#[tokio::test]
async fn it_remembers_a_bounded_number() {
    let (g, _) = gate("http://upstream.invalid/l.m3u8", &[], true).await;
    let mut text = String::from("#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=1\nvariant.m3u8\n");
    for i in 0..MAX_NAMES * 2 {
        text.push_str(&format!("#EXTINF:1,\nseg{i}.ts\n"));
    }
    clear(&g, &text);
    let names = g.shared.names();
    assert!(names.named.len() <= MAX_NAMES && names.by_address.len() <= MAX_NAMES && names.order.len() <= MAX_NAMES);
    assert!(names.named.contains_key(&g.entry), "the entry was forgotten");
    assert_eq!(names.named[&names.by_address["http://upstream.invalid/live/variant.m3u8"]].1, Kind::Playlist);
}

/// Nor can a playlist of nothing but playlists, or one with addresses without end.
#[tokio::test]
async fn playlists_and_long_addresses_are_bounded_too() {
    let (g, _) = gate("http://upstream.invalid/l.m3u8", &[], true).await;
    let mut text = String::from("#EXTM3U\n");
    for i in 0..MAX_NAMES * 2 {
        text.push_str(&format!("#EXT-X-STREAM-INF:BANDWIDTH=1\nv{i}.m3u8\n"));
    }
    clear(&g, &text);
    {
        let names = g.shared.names();
        assert!(names.named.len() <= MAX_NAMES && names.by_address.len() <= MAX_NAMES && names.order.len() <= MAX_NAMES);
        assert!(names.named.contains_key(&g.entry), "the entry was forgotten");
    }
    let long = format!("#EXTM3U\n#EXTINF:1,\n{}.ts\n", "a".repeat(MAX_ADDRESS));
    assert!(g.shared.rewrite(&base(), long.as_bytes()).is_err());
}

#[tokio::test]
async fn it_closes_with_its_stream() {
    let server = answers(200, "x").await;
    let (g, _) = gate(&format!("{}/a.ts", server.url()), &[], true).await;
    let at = entry(&g);
    assert_eq!(get(&at).await.0, 200);
    drop(g);
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(reqwest::Client::new().get(&at).send().await.is_err());
}

/// The whole point, with the real FFmpeg: it is reading a live stream when a key appears. It never asks for
/// the key, and the stream is refused as soon as FFmpeg next reads the playlist.
#[tokio::test(flavor = "multi_thread")]
async fn ffmpeg_never_sees_a_key_that_comes_later() {
    use std::process::Command;
    let Some(ffmpeg) = ["ffmpeg", "/opt/homebrew/bin/ffmpeg"].into_iter().find(|p| Command::new(p).arg("-version").output().is_ok()) else {
        eprintln!("left out: this needs FFmpeg");
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("seg.ts");
    let made = Command::new(ffmpeg)
        .args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-y",
            "-f",
            "lavfi",
            "-i",
            "testsrc=s=64x64:r=5:d=1",
            "-c:v",
            "mpeg2video",
            "-f",
            "mpegts",
        ])
        .arg(&file)
        .status()
        .unwrap();
    assert!(made.success());
    let segment = std::fs::read(&file).unwrap();
    let (locked, keys, segments) = (Arc::new(AtomicBool::new(false)), Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
    let began = std::time::Instant::now();
    let (l, k, n) = (locked.clone(), keys.clone(), segments.clone());
    let server = site(move |r| match r.path() {
        "/live.m3u8" => {
            let first = began.elapsed().as_secs();
            let key = if l.load(Ordering::SeqCst) { "#EXT-X-KEY:METHOD=AES-128,URI=\"/key\"\n" } else { "" };
            let mut text = format!("#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:1\n#EXT-X-MEDIA-SEQUENCE:{first}\n{key}");
            for i in first..first + 3 {
                text.push_str(&format!("#EXTINF:1,\nseg{i}.ts\n"));
            }
            Resp::text(text)
        }
        "/key" => {
            k.fetch_add(1, Ordering::SeqCst);
            Resp::bytes(vec![0; 16])
        }
        _ => {
            n.fetch_add(1, Ordering::SeqCst);
            Resp::bytes(segment.clone())
        }
    })
    .await;
    let address = format!("{}/live.m3u8", server.url());
    let programs = Arc::new(crate::programs::SystemPrograms { ffmpeg: Some(ffmpeg.into()) });
    let env = Env { programs, ..Env::default() };
    let why = Why::default();
    let w = why.clone();
    let st = Stream::from_input(crate::iptv::http_input(&address, "", &vec![]));
    let st = transport(&env, st, true, move |s| *w.lock().unwrap() = Some(s.to_owned())).await.unwrap();
    let mut reader = st.reader.unwrap();
    let end = tokio::time::timeout(Duration::from_secs(25), async {
        let mut got = 0;
        loop {
            match reader.next().await {
                Some(Ok(b)) => {
                    got += b.len();
                    if segments.load(Ordering::SeqCst) >= 2 {
                        locked.store(true, Ordering::SeqCst);
                    }
                }
                other => return (got, other.map(|r| r.unwrap_err().to_string())),
            }
        }
    })
    .await
    .expect("the stream ends once the key appears");
    assert!(end.0 > 0, "FFmpeg read the stream through the gate");
    assert!(end.1.is_some_and(|e| e.contains("Encrypted")), "it says why it ended");
    assert!(why.lock().unwrap().as_deref().unwrap().contains("encrypted"));
    assert!(reader.next().await.is_none());
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(keys.load(Ordering::SeqCst), 0, "FFmpeg asked for the key");
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(256))]

    /// Whatever comes out names only the gate: no line FFmpeg would read as an address, and no tag holding one,
    /// can point anywhere else.
    #[test]
    fn whatever_comes_out_names_only_the_gate(parts in proptest::collection::vec(prop_oneof![
        Just("#EXTM3U\n".to_owned()),
        Just("#EXT-X-STREAM-INF:BANDWIDTH=1\na.m3u8\n".to_owned()),
        Just("#EXT-X-MAP:URI=\"i.mp4\"\n#EXTINF:1,\ns.m4s\n".to_owned()),
        Just("#EXT-X-MEDIA:URI=\"a\",NAME=\"b".to_owned()),
        Just("#EXT-X-KEY:METHOD=NONE\r\n".to_owned()),
        Just("#EXT-X-MAP:=,=\"\",,URI".to_owned()),
        "[#EXT:XMAPURI=\",\r\n\0 a-z/:.]{0,40}",
        any::<String>(),
    ], 0..12)) {
        let shared = Shared {
            home: true,
            user_agent: String::new(),
            headers: vec![],
            prefix: "http://127.0.0.1:1/s/".into(),
            path: "/s/".into(),
            names: Mutex::default(),
            why: OnceLock::new(),
            stopped: CancellationToken::new(),
            refused: Mutex::new(None),
        };
        if let Ok(Read::Clear(out)) = shared.rewrite(&base(), parts.concat().as_bytes()) {
            for l in out.split(['\n', '\r', '\0']).map(str::trim).filter(|l| !l.is_empty()) {
                if !l.starts_with('#') {
                    prop_assert!(l.starts_with(&shared.prefix), "{l:?} of {out:?}");
                    continue;
                }
                let (tag, rest) = l.split_once(':').unwrap_or((l, ""));
                match tag {
                    "#EXT-X-KEY" => prop_assert_eq!(rest, "METHOD=NONE"),
                    "#EXT-X-MAP" | "#EXT-X-MEDIA" | "#EXT-X-STREAM-INF" => {
                        for a in parse_hls_attrs(rest).iter().filter(|a| a.key == "URI") {
                            prop_assert!(a.value.starts_with(&shared.prefix), "{l:?}");
                        }
                    }
                    _ => prop_assert!(keeps(tag), "{l:?}"),
                }
            }
        }
    }
}
