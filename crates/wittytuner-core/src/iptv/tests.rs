// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 WittyWilla and contributors

//! Ports of the Go tests of playlists, addresses and processes (tuner_test.go, audit_test.go, limits_test.go,
//! lookup_test.go, proc_log_test.go, fuzz_parsers_test.go, fuzz_text_test.go).

use std::collections::HashMap;
use std::net::IpAddr;

use proptest::prelude::*;

use super::*;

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

// A playlist's logo is a web address or nothing.
#[test]
fn parse_m3u_logos() {
    let logos = [
        ("http://logo.test/1.png", "http://logo.test/1.png"),
        ("HTTPS://logo.test/2.png", "HTTPS://logo.test/2.png"),
        ("file:///etc/passwd", ""),
        ("/etc/passwd", ""),
        (r"C:\Users\someone\a.png", ""),
        ("cache:a.jpg", ""),
        ("ftp://logo.test/a.png", ""),
    ];
    let mut b = String::from("#EXTM3U\n");
    for (i, (logo, _)) in logos.iter().enumerate() {
        b.push_str(&format!("#EXTINF:-1 tvg-logo={logo:?},{logo}\nhttp://stream.test/{i}.ts\n"));
    }
    let m = parse_m3u(b.as_bytes()).unwrap();
    assert_eq!(m.entries.len(), logos.len());
    for e in &m.entries {
        let want = logos.iter().find(|(n, _)| *n == e.name).unwrap().1;
        assert_eq!(e.logo, want, "{}", e.name);
    }
}

#[test]
fn parse_m3u_sample() {
    let m = parse_m3u(SAMPLE.as_bytes()).unwrap();
    assert_eq!(m.guide_url, "http://guide.test/epg.xml.gz");
    assert_eq!(m.entries.len(), 5, "{:?}", m.entries);
    let a = &m.entries[0];
    assert_eq!(
        (a.name.as_str(), a.epg_id.as_str(), a.number.as_str(), a.group.as_str(), a.logo.as_str(), a.url.as_str()),
        ("News One, Live", "one.test", "12", "News, Weather", "http://logo.test/1.png", "http://stream.test/one.m3u8")
    );
    assert_eq!(m.entries[1].name, "Fallback");
    assert!(!m.entries[2].encrypted.is_empty(), "a stream with a DRM licence line must be marked");
    assert!(m.entries[1].encrypted.is_empty() && m.entries[3].encrypted.is_empty(), "the marker must not carry over to other channels");
}

#[test]
fn stream_url_rules() {
    for u in
        ["http://a.test/x", "https://a.test/x", "rtsp://a.test/x", "udp://239.0.0.1:1234", "rtp://239.0.0.1:1234", "http://192.168.1.5/x"]
    {
        assert!(check_stream_url(u, false).is_ok(), "{u}");
    }
    for u in [
        "file:///etc/passwd",
        "concat:a|b",
        "subfile,,start,0,end,0,,:/etc/passwd",
        "gopher://a.test",
        "data:text/plain,hi",
        "http://169.254.169.254/latest/meta-data",
        "http://localhost/x",
        "http://127.0.0.1/x",
        "http://[::1]/x",
    ] {
        assert!(check_stream_url(u, false).is_err(), "{u} should be refused");
    }
    assert!(check_stream_url("http://127.0.0.1/x", true).is_ok(), "the owner's own local playlist may name this machine");
    assert!(check_stream_url("http://169.254.169.254/", true).is_err(), "metadata addresses are never allowed");
}

#[test]
fn parse_m3u_headers_and_alternatives() {
    let src = "#EXTM3U x-tvg-url=\"http://g.test/guide.xml.gz\" tvg-shift=\"1\"
#EXTINF:-1 tvg-id=\"one.test\" tvg-name=\"One\" tvg-language=\"English\" tvg-country=\"UK\" group-title=\"News\",One HD
#EXTVLCOPT:http-user-agent=Player/2.0
#EXTVLCOPT:http-referrer=https://site.test/
http://a.test/one.m3u8
#EXTINF:-1 tvg-id=\"one.test\" tvg-shift=\"-2.5\",One HD
http://b.test/one.m3u8
#EXTINF:-1 tvg-id=\"two.test\",Two
http://a.test/two.ts|User-Agent=Box%2F1&Referer=https://r.test/
#EXTINF:-1 tvg-id=\"three.test\",Three
#EXTHTTP:{\"User-Agent\":\"Json/1\"}
http://a.test/three.ts
";
    let m = parse_m3u(src.as_bytes()).unwrap();
    assert_eq!(m.guide_url, "http://g.test/guide.xml.gz");
    assert_eq!(m.entries.len(), 4);
    let one = &m.entries[0];
    assert_eq!(one.user_agent, "Player/2.0");
    assert_eq!(one.referrer, "https://site.test/");
    assert_eq!((one.language.as_str(), one.country.as_str(), one.guide_shift), ("English", "UK", 60));
    assert!(
        m.entries[1].user_agent.is_empty() && m.entries[1].guide_shift == -150,
        "a channel's headers ran on to the next: {:?}",
        m.entries[1]
    );
    let two = &m.entries[2];
    assert_eq!((two.url.as_str(), two.user_agent.as_str(), two.referrer.as_str()), ("http://a.test/two.ts", "Box/1", "https://r.test/"));
    assert_eq!(m.entries[3].user_agent, "Json/1");
    // A line break in a header value can't add a header of its own.
    assert_eq!(clip_header("a\r\nX-Evil: 1"), "a");
}

#[tokio::test]
async fn the_same_channel_at_a_second_address_is_one_channel_with_a_fallback() {
    let src = "#EXTM3U\n#EXTINF:-1 tvg-id=\"one.test\",One HD\nhttp://a.test/one.m3u8\n#EXTINF:-1 tvg-id=\"one.test\",One HD\nhttp://b.test/one.m3u8\n#EXTINF:-1 tvg-id=\"two.test\",Two\nhttp://a.test/two.ts\n";
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("p.m3u");
    std::fs::write(&file, src).unwrap();
    let cfg = Config { name: String::new(), options: [("playlist".to_string(), file.to_str().unwrap().to_string())].into() };
    let s = Iptv::playlist(cfg, Env::default(), file.to_str().unwrap().to_string());
    let list = s.channels().await.unwrap();
    assert_eq!(list.len(), 2);
    assert_eq!(list[0].alternates, vec!["http://b.test/one.m3u8".to_string()]);
}

// A playlist of nothing but addresses made every line a channel, with no end. Only the first MAX_ENTRIES
// are kept, and the rest are counted.
#[test]
fn m3u_keeps_at_most_max_entries() {
    let extra = 1234;
    let m = parse_m3u("a\n".repeat(MAX_ENTRIES + extra).as_bytes()).unwrap();
    assert_eq!((m.entries.len(), m.skipped), (MAX_ENTRIES, extra));
}

#[test]
fn a_line_that_is_too_long_is_an_error_not_a_crash() {
    let long = format!("#EXTM3U\n{}\n", "x".repeat(MAX_LINE + 10));
    assert!(parse_m3u(long.as_bytes()).is_err());
}

fn opening(raw: &str, local: bool, names: &HashMap<&str, &str>) -> Result<()> {
    match check_opening_names(raw, local)? {
        None => Ok(()),
        Some(host) => match names.get(host.as_str()) {
            Some(ip) => check_resolved(&[ip.parse::<IpAddr>().unwrap()]),
            None => Ok(()), // no such host
        },
    }
}

// A playlist from elsewhere names this machine by a name as easily as by its address.
#[test]
fn playlist_from_elsewhere_cant_lead_home_by_name() {
    let names: HashMap<&str, &str> = [
        ("sneaky.example", "127.0.0.1"),
        ("wide.example", "0.0.0.0"),
        ("meta.example", "169.254.169.254"),
        ("fine.example", "93.184.216.34"),
    ]
    .into();
    for u in ["http://sneaky.example/x", "https://sneaky.example./x", "http://wide.example/x", "http://meta.example/x"] {
        assert!(opening(u, false, &names).is_err(), "{u} went through");
    }
    for u in ["http://fine.example/x", "http://unknown.example/x"] {
        assert!(opening(u, false, &names).is_ok(), "{u}");
    }
    // One the owner's own network or playlist names is theirs to choose.
    assert!(opening("http://sneaky.example/x", true, &names).is_ok());
}

// What a reader of addresses more generous than ours can read as an address, and it would be this machine.
#[test]
fn names_that_are_really_addresses() {
    let none = HashMap::new();
    for h in ["0", "127.1", "2130706433", "0x7f000001", "0x7f.1", "0177.0.0.1", "017700000001", "2130706433.", "0X7F.1"] {
        assert!(opening(&format!("rtsp://{h}/x"), false, &none).is_err(), "{h} went through");
        assert!(opening(&format!("rtsp://{h}/x"), true, &none).is_ok(), "{h} from the owner");
    }
    // A name with no answer here leads nowhere by itself, and may go through a proxy.
    for h in ["unknown.example", "stream.example", "a1.b2", "0x7f.example", "1.2.3.example"] {
        assert!(opening(&format!("http://{h}/x"), false, &none).is_ok(), "{h}");
    }
}

#[test]
fn what_the_proc_end_says() {
    use tracing::Level;
    assert_eq!(end_level(true, false, true), Level::WARN, "ended by itself");
    assert_eq!(end_level(false, false, true), Level::DEBUG, "stopped on purpose");
    assert_eq!(end_level(true, true, true), Level::DEBUG, "the caller left");
    assert_eq!(end_level(true, false, false), Level::DEBUG, "a clean end");
}

#[test]
fn stderr_tail_is_bounded() {
    let s = StderrTail::default();
    for _ in 0..100 {
        s.write(&vec![b'x'; 4 << 10]);
        assert!(s.held() <= 2 * STDERR_KEEP, "holding {}", s.held());
    }
    s.write(b"the end");
    let got = s.text();
    assert!(got.len() <= STDERR_KEEP && got.ends_with("the end"), "{} bytes", got.len());
    s.write(&vec![b'y'; 3 * STDERR_KEEP]);
    assert_eq!(s.text().len(), STDERR_KEEP, "after one huge write");
}

#[cfg(unix)]
mod relay {
    use std::sync::Arc;

    use futures_util::StreamExt;

    use super::*;
    use crate::programs::Programs;

    /// A "ffmpeg" that is a shell script printing three packets of one PID and recording its arguments.
    struct Fake(String);
    impl Programs for Fake {
        fn ffmpeg(&self) -> Option<&str> {
            Some("sh")
        }
        fn command(&self, program: &str, args: &[String]) -> tokio::process::Command {
            let mut c = tokio::process::Command::new(program);
            c.arg("-c").arg(&self.0).arg("fake").args(args);
            c
        }
    }

    #[tokio::test]
    async fn relay_runs_the_program_and_guards_its_output() {
        let script = r#"printf '%s ' "$@" >&2; i=0; while [ $i -lt 3 ]; do printf 'G'; head -c 187 /dev/zero; i=$((i+1)); done"#;
        let env = Env { programs: Arc::new(Fake(script.into())), ..Env::default() };
        let mut st = relay(&env, &["-i", "udp://239.0.0.1:1234"]).await.unwrap();
        assert!(st.guard.is_some(), "a relay's output passes the guard");
        let mut n = 0;
        while let Some(c) = st.reader.as_mut().unwrap().next().await {
            n += c.unwrap().len();
        }
        assert_eq!(n, 3 * 188);
    }

    #[tokio::test]
    async fn relay_without_ffmpeg_says_so() {
        let err = relay(&Env::default(), &["-i", "x"]).await.unwrap_err();
        assert_eq!(err.to_string(), "FFmpeg is needed for this stream");
    }
}

#[test]
fn basic_auth_header() {
    assert!(basic_auth("", "x").is_empty());
    assert_eq!(basic_auth("u", "p"), vec![("Authorization".to_string(), "Basic dTpw".to_string())]);
}

#[test]
fn guide_shift_in_minutes() {
    assert_eq!(
        (guide_shift("+2"), guide_shift("-2.5"), guide_shift("5,5"), guide_shift("25"), guide_shift("x"), guide_shift("")),
        (120, -150, 330, 0, 0, 0)
    );
}

proptest! {
    // Playlists come from other machines, some of them on the internet. Reading them must never panic, and
    // must never let what they say slip past the checks.
    #[test]
    fn parse_m3u_never_lets_a_playlist_say_too_much(s in "[ -~\n\r\t\u{e9}\u{feff}]{0,400}") {
        let seeds = [
            "#EXTM3U url-tvg=\"https://example.com/g.xml\"\n#EXTINF:-1 tvg-id=\"a\" tvg-logo=\"file:///etc/passwd\" group-title=\"News\",A\nhttp://example.com/a.ts\n",
            "#EXTINF:-1 http-user-agent=\"x\",B\n#EXTVLCOPT:http-referrer=https://r.example/\nhttps://example.com/b.m3u8|User-Agent=a%0d%0aX-Evil:1&Referer=b\n",
            "#EXTHTTP:{\"User-Agent\":\"a\\r\\nX: y\"}\n#KODIPROP:inputstream.adaptive.stream_headers=User-Agent=z\nrtsp://198.51.100.1/live\n",
        ];
        for text in seeds.iter().map(|x| x.to_string()).chain([s]) {
            if let Ok(m) = parse_m3u(text.as_bytes()) {
                for e in &m.entries {
                    for h in [&e.user_agent, &e.referrer] {
                        prop_assert!(!h.contains(['\r', '\n', '\0']) && h.len() <= 512, "{h:?}");
                    }
                    if e.locator.contains(['\r', '\n', '\0']) {
                        prop_assert!(check_stream_url(&e.locator, true).is_err(), "{:?}", e.locator);
                    }
                    let l = e.logo.to_lowercase();
                    prop_assert!(l.is_empty() || l.starts_with("http://") || l.starts_with("https://"), "{:?}", e.logo);
                }
            }
            let _ = parse_attrs(&text);
        }
    }

    #[test]
    fn m3u_headers_never_carry_a_line_break(line in "\\PC{0,80}") {
        for prefix in ["", "#EXTVLCOPT:http-user-agent=", "#EXTHTTP:{\"Referer\":\"", "#KODIPROP:x.stream_headers=User-Agent="] {
            let (ua, r) = m3u_headers(&format!("{prefix}{line}"));
            for h in [clip_header(&ua), clip_header(&r)] {
                prop_assert!(!h.contains(['\r', '\n', '\0']), "{h:?}");
            }
        }
    }

    #[test]
    fn a_stream_url_of_a_forbidden_kind_is_never_taken(s in "\\PC{0,60}", scheme in prop::sample::select(vec!["file:", "concat:", "subfile:", "data:", "pipe:", "crypto:", "http://127.0.0.1/", "http://2130706433/", "rtsp://[::1]:554/"])) {
        let raw = format!("{scheme}{s}");
        if check_stream_url(&raw, false).is_ok() {
            let low = raw.to_lowercase();
            for bad in ["file:", "concat:", "subfile:", "data:", "pipe:", "crypto:"] {
                prop_assert!(!low.starts_with(bad), "{raw:?}");
            }
            if let Ok(u) = Url::parse(&raw)
                && let Some(ip) = host_ip(&u)
            {
                prop_assert!(!is_loopback(ip), "{raw:?}");
            }
        }
    }

    #[test]
    fn playlist_and_tuner_text_never_panics(s in "\\PC{0,200}") {
        let _ = parse_m3u(s.as_bytes());
        let _ = parse_attrs(&s);
        let _ = split_extinf(&s);
        let _ = crate::hls::parse_hls_attrs(&s);
    }
}

/// A DASH manifest could send FFmpeg to the home network.
#[test]
fn dash_from_the_internet_is_refused() {
    let plain = br#"<MPD><Period><BaseURL>http://192.168.1.1/admin</BaseURL></Period></MPD>"#;
    let e = check_dash(plain, true, "Live").unwrap_err();
    assert!(!is_encrypted(&e) && e.to_string().contains("internet") && !e.to_string().contains("192.168"), "{e}");
    assert!(check_dash(plain, false, "Live").is_ok());
    for from_internet in [true, false] {
        assert!(is_encrypted(&check_dash(b"<MPD><ContentProtection/></MPD>", from_internet, "Live").unwrap_err()));
    }
}
