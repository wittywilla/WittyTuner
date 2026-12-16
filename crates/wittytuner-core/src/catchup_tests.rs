use super::*;

// A fixed clock: 12:00 UTC, asking for 10:00 to 11:00.
fn now() -> Timestamp {
    "2026-11-11T12:00:00Z".parse().unwrap()
}
fn start() -> i64 {
    now().as_second() - 7200
}
fn end() -> i64 {
    now().as_second() - 3600
}

fn archive_of(mut ch: Channel) -> Channel {
    ch.archive_start = start();
    ch.archive_end = end();
    if ch.catchup_days == 0 {
        ch.catchup_days = 3;
    }
    ch
}

fn chan(catchup: &str, locator: &str, source: &str) -> Channel {
    Channel { catchup: catchup.into(), locator: locator.into(), catchup_source: source.into(), ..Default::default() }
}

#[test]
fn archive_url_for_every_mode() {
    let (s, e, n) = (start(), end(), now().as_second());
    let cases: Vec<(&str, Channel, String)> = vec![
        (
            "default, brace placeholders",
            chan("default", "http://live.test/1.ts", "http://archive.test/{utc}/{utcend}/{lutc}/{duration}/{offset}/{Y}{m}{d}{H}{M}{S}.ts"),
            format!("http://archive.test/{s}/{e}/{n}/3600/7200/20261111100000.ts"),
        ),
        (
            "default, dollar placeholders",
            chan(
                "default",
                "http://live.test/1.ts",
                "http://archive.test/a.m3u8?s=${start}&e=${end}&n=${now}&t=${timestamp}&d=${duration}&o=${offset}&b=${(b)yyyy-MM-dd:HH-mm-ss}&x=${(e)yyyyMMddHHmmss}",
            ),
            format!("http://archive.test/a.m3u8?s={s}&e={e}&n={n}&t={n}&d=3600&o=7200&b=2026-11-11:10-00-00&x=20261111110000"),
        ),
        (
            "default, formats and units",
            chan(
                "default",
                "http://live.test/1.ts",
                "http://archive.test/{utc:Y-m-d_H-M-S}/{utcend:YmdHM}/{lutc:H}/{duration:60}/{offset:3600}.ts",
            ),
            "http://archive.test/2026-11-11_10-00-00/202611111100/12/60/2.ts".into(),
        ),
        (
            "default, relative to the live address",
            chan("default", "http://live.test/ch/1.m3u8?token=a", "/archive/1.m3u8?from={utc}"),
            format!("http://live.test/archive/1.m3u8?from={s}"),
        ),
        (
            "append to an address with a query",
            chan("append", "http://live.test/ch.m3u8?token=a", "?utc={utc}&lutc={lutc}"),
            format!("http://live.test/ch.m3u8?token=a&utc={s}&lutc={n}"),
        ),
        (
            "append to one without",
            chan("append", "http://live.test/ch.m3u8", "?utc={utc}"),
            format!("http://live.test/ch.m3u8?utc={s}"),
        ),
        ("shift", chan("shift", "http://live.test/ch.ts", ""), format!("http://live.test/ch.ts?utc={s}&lutc={n}")),
        (
            "shift after a query",
            chan("shift", "http://live.test/ch.ts?token=a", ""),
            format!("http://live.test/ch.ts?token=a&utc={s}&lutc={n}"),
        ),
        (
            "flussonic index",
            chan("flussonic", "http://fs.test/news/index.m3u8?token=a", ""),
            format!("http://fs.test/news/archive-{s}-3600.m3u8?token=a"),
        ),
        (
            "flussonic named list",
            chan("flussonic", "https://fs.test/news/video.m3u8", ""),
            format!("https://fs.test/news/video-{s}-3600.m3u8"),
        ),
        (
            "flussonic mpegts",
            chan("flussonic", "http://fs.test/news/mpegts?token=a", ""),
            format!("http://fs.test/news/timeshift_abs-{s}.ts?token=a"),
        ),
        (
            "flussonic with its own template",
            chan("flussonic", "http://fs.test/news/index.m3u8", "http://fs.test/news/index-{utc}-{duration}.m3u8"),
            format!("http://fs.test/news/index-{s}-3600.m3u8"),
        ),
        (
            "xc from /live/",
            chan("xc", "http://xc.test:8080/live/user/pass/42.ts", ""),
            "http://xc.test:8080/timeshift/user/pass/60/2026-11-11:10-00/42.ts".into(),
        ),
        (
            "xc from a short address",
            chan("xc", "http://xc.test/user/pass/42", ""),
            "http://xc.test/timeshift/user/pass/60/2026-11-11:10-00/42.ts".into(),
        ),
        (
            "xc stays HLS",
            chan("xc", "http://xc.test/live/user/pass/42.m3u8", ""),
            "http://xc.test/timeshift/user/pass/60/2026-11-11:10-00/42.m3u8".into(),
        ),
        (
            "xc keeps an escaped login",
            chan("xc", "http://xc.test/live/a%20b/p%2Fq/42.ts", ""),
            "http://xc.test/timeshift/a%20b/p%2Fq/60/2026-11-11:10-00/42.ts".into(),
        ),
    ];
    for (name, ch, want) in cases {
        match archive_url(&archive_of(ch), now()) {
            Err(e) => panic!("{name}: {e}"),
            Ok(got) => assert_eq!(got, want, "{name}"),
        }
    }
}

// Minutes are rounded up, so the end of a programme isn't cut off.
#[test]
fn xc_archive_rounds_up() {
    let mut ch = archive_of(chan("xc", "http://xc.test/live/u/p/1.ts", ""));
    ch.archive_end = ch.archive_start + 3601;
    let got = archive_url(&ch, now()).unwrap();
    assert!(got.contains("/61/"), "{got}");
}

#[test]
fn archive_url_refusals() {
    let day = 24 * 3600;
    let n = now().as_second();
    let shift = Channel { catchup: "shift".into(), catchup_days: 2, locator: "http://live.test/ch.ts".into(), ..Default::default() };
    let with = |s: i64, e: i64, mut ch: Channel| {
        ch.archive_start = s;
        ch.archive_end = e;
        ch
    };
    let live = "http://live.test/ch.ts";
    let c = |catchup: &str, days: i64, locator: &str, source: &str| Channel {
        catchup: catchup.into(),
        catchup_days: days,
        locator: locator.into(),
        catchup_source: source.into(),
        ..Default::default()
    };
    let cases: Vec<(&str, Channel, &str)> = vec![
        ("inside the window", with(n - 2 * day + 60, 0, shift.clone()), ""),
        ("an hour ago, up to now", with(n - 3600, 0, shift.clone()), ""),
        ("a programme still on", with(n - 600, n + 600, shift.clone()), ""),
        ("older than the source keeps", with(n - 2 * day - 60, 0, shift.clone()), "keeps the last 2 days"),
        ("not shown yet", with(n + 60, n + 120, shift.clone()), "hasn't been shown yet"),
        ("ends before it starts", with(n - 600, n - 1200, shift.clone()), "ends before it starts"),
        ("longer than a day", with(n - day + 60, n + day, shift.clone()), "longer than a day"),
        ("no catch-up", with(n - 600, 0, c("", 0, live, "")), "no catch-up"),
        ("days but no way", with(n - 600, 0, c("", 2, live, "")), "no catch-up"),
        ("a way but no days", with(n - 600, 0, c("shift", 0, live, "")), "no catch-up"),
        ("one day, said so", with(n - day - 60, 0, c("shift", 1, live, "")), "the last 1 day"),
        ("an unknown kind", with(n - 600, 0, c("vod", 2, live, "")), "isn't a kind"),
        ("default without a template", with(n - 600, 0, c("default", 2, live, "")), "no template"),
        ("an unknown placeholder", with(n - 600, 0, c("default", 2, "", "http://a.test/{catchup-id}")), "{catchup-id}"),
        ("a bad unit", with(n - 600, 0, c("default", 2, "", "http://a.test/{duration:0}")), "{duration:0}"),
        ("flussonic that isn't", with(n - 600, 0, c("flussonic", 2, "http://fs.test/stream", "")), "Flussonic"),
        ("xc that isn't", with(n - 600, 0, c("xc", 2, "http://xc.test/a/b/c/d/e.ts", "")), "Xtream"),
    ];
    for (name, ch, want) in cases {
        let r = archive_url(&ch, now());
        if want.is_empty() {
            assert!(r.is_ok(), "{name}: {r:?}");
        } else {
            let e = r.expect_err(name).to_string();
            assert!(e.contains(want), "{name}: got {e:?}, want {want:?}");
        }
    }
}

fn attrs(pairs: &[(&str, &str)]) -> HashMap<String, String> {
    pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()
}

// The Go test ran a whole playlist; here the attribute maps its parser would build go in directly (the
// iptv parser's own use of this is covered in its tests).
#[test]
fn parse_m3u_catchup() {
    let header = attrs(&[("catchup", "shift"), ("catchup-days", "3")]);
    let want = |m: &str, d: i64, s: &str| (m.to_string(), d, s.to_string());
    let cases = [
        (attrs(&[("tvg-id", "a")]), want("shift", 3, "")),
        (
            attrs(&[("catchup", "default"), ("catchup-days", "7"), ("catchup-source", "http://archive.test/b?s={utc}")]),
            want("default", 7, "http://archive.test/b?s={utc}"),
        ),
        (attrs(&[("catchup-type", "flussonic")]), want("flussonic", 3, "")),
        (attrs(&[("catchup", "append")]), want("", 0, "")),
        (attrs(&[("catchup", "vod"), ("catchup-days", "2")]), want("", 0, "")),
        (attrs(&[("catchup", "xc"), ("catchup-days", "9999")]), want("xc", MAX_CATCHUP_DAYS, "")),
    ];
    // The playlist's header gives `catchup="shift"` for all; an entry's own attributes win key by key.
    for (a, w) in cases {
        // "append" in the entry has no template of its own, and the header has none either.
        assert_eq!(m3u_catchup(&a, &header), w, "{a:?}");
    }
    let none = HashMap::new();
    let old = [
        (attrs(&[("timeshift", "5")]), want("shift", 5, "")),
        (attrs(&[("timeshift", "4"), ("catchup-source", "http://archive.test/g/{utc}")]), want("default", 4, "http://archive.test/g/{utc}")),
        (attrs(&[]), want("", 0, "")),
        (attrs(&[("catchup", "shift")]), want("", 0, "")),
    ];
    for (a, w) in old {
        assert_eq!(m3u_catchup(&a, &none), w, "{a:?}");
    }
}

#[test]
fn modes_are_the_playlists_words() {
    for (raw, want) in [("Timeshift", "shift"), ("fs", "flussonic"), ("flussonic-hls", "flussonic"), (" XC ", "xc"), ("vod", "")] {
        assert_eq!(catchup_mode(raw), want);
    }
}
