use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use super::*;
use crate::testhttp::{Resp, Server, serve, ts_packet};
use crate::tuner::new_source;

/// A stand-in for an Xtream-style panel, with generated channels.
struct Panel {
    user: String,
    pass: String,
    /// The answer to the account question.
    account: String,
    categories: String,
    streams: String,
    /// Stream paths asked for.
    asked: Vec<String>,
}

type Shared = Arc<Mutex<Panel>>;

async fn fake_panel() -> (Shared, Server) {
    let p = Arc::new(Mutex::new(Panel {
        user: "viewer one".into(),
        pass: "p/ss?&".into(),
        account: r#"{"user_info":{"auth":1,"status":"Active","max_connections":"2"},"server_info":{"timezone":"UTC"}}"#.into(),
        categories: r#"[{"category_id":"1","category_name":"News"},{"category_id":2,"category_name":" Sport "},{"category_id":"3","category_name":null}]"#.into(),
        streams: r#"[
{"num":"5","name":"News One","stream_type":"live","stream_id":"101","stream_icon":"http://logo.test/1.png","epg_channel_id":"news.test","category_id":"1","tv_archive":"1","tv_archive_duration":"3"},
{"num":6,"name":"Sport","stream_type":"live","stream_id":102,"stream_icon":"file:///etc/passwd","epg_channel_id":null,"category_id":2,"tv_archive":1,"tv_archive_duration":7},
{"num":null,"name":"Radio","stream_type":"radio_streams","stream_id":103,"stream_icon":"","category_id":null,"tv_archive":0,"tv_archive_duration":"5"},
{"num":"8","name":"No archive days","stream_type":"live","stream_id":"104","category_id":"9","tv_archive":"1","tv_archive_duration":""},
{"num":"9","name":"Odd fields","stream_type":"live","stream_id":"105","category_id":[1,2],"tv_archive":"yes","tv_archive_duration":{"days":3}},
{"num":"10","name":"Nameless id","stream_type":"live","stream_id":null}
]"#.into(),
        asked: Vec::new(),
    }));
    let p2 = p.clone();
    let srv = serve(move |r| {
        let mut p = p2.lock().unwrap();
        if r.path() == "/player_api.php" {
            if r.param("username").as_deref() != Some(&p.user) || r.param("password").as_deref() != Some(&p.pass) {
                return Resp::text(r#"{"user_info":{"auth":0}}"#);
            }
            return match r.param("action").unwrap_or_default().as_str() {
                "" => Resp::text(p.account.clone()),
                "get_live_categories" => Resp::text(p.categories.clone()),
                "get_live_streams" => Resp::text(p.streams.clone()),
                _ => Resp::status(400),
            };
        }
        if r.path().starts_with("/live/") || r.path().starts_with("/timeshift/") {
            p.asked.push(r.path().to_string());
            if r.path().ends_with(".m3u8") {
                return Resp::text("#EXTM3U\n#EXT-X-KEY:METHOD=AES-128,URI=\"k\"\n#EXTINF:4,\nseg1.ts\n");
            }
            return Resp::bytes(ts_packet(0x100, false).repeat(50));
        }
        Resp::status(404)
    })
    .await;
    (p, srv)
}

fn new_xtream(srv: &Server, p: &Shared, extra: &[(&str, &str)]) -> Box<dyn Source> {
    let (user, pass) = {
        let p = p.lock().unwrap();
        (p.user.clone(), p.pass.clone())
    };
    let mut o: HashMap<String, String> =
        [("url".to_string(), format!("{}/", srv.url())), ("username".into(), user), ("password".into(), pass)].into();
    for (k, v) in extra {
        o.insert(k.to_string(), v.to_string());
    }
    new_source("xtream", Config { name: "Provider".into(), options: o }, Env::default()).unwrap()
}

#[tokio::test]
async fn xtream_channels() {
    let (p, srv) = fake_panel().await;
    let s = new_xtream(&srv, &p, &[]);
    let list = s.channels().await.unwrap();
    assert_eq!(list.len(), 5, "{list:?}");
    let live = |id: &str| format!("{}/live/viewer%20one/p%2Fss%3F&/{id}.ts", srv.url());
    let ch = |id: &str, number: &str, name: &str| Channel {
        id: id.into(),
        number: number.into(),
        name: name.into(),
        locator: live(id),
        ..Default::default()
    };
    let want = [
        Channel {
            group: "News".into(),
            logo: "http://logo.test/1.png".into(),
            epg_id: "news.test".into(),
            catchup: "xc".into(),
            catchup_days: 3,
            ..ch("101", "5", "News One")
        },
        Channel { group: "Sport".into(), catchup: "xc".into(), catchup_days: 7, ..ch("102", "6", "Sport") },
        Channel { radio: true, ..ch("103", "103", "Radio") },
        ch("104", "8", "No archive days"),
        ch("105", "9", "Odd fields"),
    ];
    for (i, w) in want.iter().enumerate() {
        assert_eq!(&list[i], w, "channel {i}");
    }
    let info = s.info();
    assert!(info.max_streams == 2 && info.driver == "xtream", "{info:?}");
    let g = Url::parse(&info.guide_url).unwrap();
    let q: HashMap<_, _> = g.query_pairs().into_owned().collect();
    assert_eq!(g.path(), "/xmltv.php");
    assert_eq!(q["username"], "viewer one");
    assert_eq!(q["password"], "p/ss?&");
    assert!(info.guide_url.starts_with(&format!("{}/", srv.url())));
    assert!(!info.detail.contains("p/ss"), "the detail shows the password: {}", info.detail);

    let hls = new_xtream(&srv, &p, &[("output", "m3u8")]);
    let list = hls.channels().await.unwrap();
    assert!(list[0].locator.ends_with("/101.m3u8"), "{list:?}");
    // The HLS gate holds: the fake panel's HLS is encrypted.
    let e = hls.open(&list[0]).await.unwrap_err();
    assert!(matches!(e, Error::Encrypted(_)), "encrypted HLS from a panel: {e}");
}

/// Captures what is logged, to check a refusal is said and the login is not.
#[derive(Clone, Default)]
struct Logged(Arc<Mutex<Vec<u8>>>);
impl std::io::Write for Logged {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(b);
        Ok(b.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}
impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for Logged {
    type Writer = Logged;
    fn make_writer(&'a self) -> Logged {
        self.clone()
    }
}

#[tokio::test]
async fn xtream_account_problems() {
    let cases: [(&str, &str, u16, &str); 11] = [
        ("auth 0", r#"{"user_info":{"auth":0}}"#, 200, "refused that username or password"),
        ("auth \"0\"", r#"{"user_info":{"auth":"0","status":"Active"}}"#, 200, "refused that username or password"),
        ("nothing", "", 200, "refused that username or password"),
        ("an empty list", "[]", 200, "refused that username or password"),
        ("no user", r#"{"server_info":{}}"#, 200, "refused that username or password"),
        ("forbidden", "", 403, "refused that username or password"),
        ("expired", r#"{"user_info":{"auth":1,"status":"Expired"}}"#, 200, "has expired"),
        ("banned", r#"{"user_info":{"auth":"1","status":"Banned"}}"#, 200, "is banned"),
        ("disabled", r#"{"user_info":{"auth":1,"status":"Disabled"}}"#, 200, "is disabled"),
        ("not a panel", "<html>hello</html>", 200, "didn't answer as an Xtream Codes panel"),
        ("broken", "", 500, "answered 500"),
    ];
    for (name, account, status, want) in cases {
        let account = account.to_string();
        let srv = serve(move |_| Resp { status, body: account.clone().into_bytes(), headers: vec![] }).await;
        let logged = Logged::default();
        let sub = tracing_subscriber::fmt().with_writer(logged.clone()).with_max_level(tracing::Level::DEBUG).finish();
        let _guard = tracing::subscriber::set_default(sub);
        let s = new_source(
            "xtream",
            Config {
                name: String::new(),
                options: [("url", srv.url().as_str()), ("username", "the-user"), ("password", "secret-pass")]
                    .iter()
                    .map(|(k, v)| (k.to_string(), v.to_string()))
                    .collect(),
            },
            Env::default(),
        )
        .unwrap();
        let e = s.channels().await.unwrap_err().to_string();
        assert!(e.contains(want), "{name}: got {e}, want {want}");
        assert!(!e.contains("secret-pass"), "{name}: the error shows the password: {e}");
        // A refusal is said where the server's owner sees it, without the login.
        let refused = status != 500 && name != "not a panel";
        let got = String::from_utf8_lossy(&logged.0.lock().unwrap()).into_owned();
        assert_eq!(refused, got.contains("the IPTV provider refused the account") && got.contains("WARN"), "{name}: logged: {got}");
        assert!(!got.contains("secret-pass") && !got.contains("the-user"), "{name}: logged: {got}");
    }
    // A wrong password, as the fake panel answers it.
    let (p, srv) = fake_panel().await;
    let s = new_xtream(&srv, &p, &[("password", "wrong")]);
    assert_eq!(s.channels().await.unwrap_err().to_string(), REFUSED);
    p.lock().unwrap().streams = r#"{"user_info":{"auth":1}}"#.into();
    let e = new_xtream(&srv, &p, &[]).channels().await.unwrap_err().to_string();
    assert!(e.contains("no channel list"), "an object for a list: {e}");
    p.lock().unwrap().streams = r#"[{"stream_id":1,"name":"a"},{"stream_id":2,"#.into();
    let e = new_xtream(&srv, &p, &[]).channels().await.unwrap_err().to_string();
    assert!(e.contains("cut short"), "a list cut short: {e}");
    {
        let mut p = p.lock().unwrap();
        p.streams = "[]".into();
        p.categories = "null".into();
    }
    let e = new_xtream(&srv, &p, &[]).channels().await.unwrap_err().to_string();
    assert!(e.contains("no live channels"), "no channels: {e}");
    {
        let mut p = p.lock().unwrap();
        p.streams = r#"[{"stream_id":1,"name":"a","category_id":"1"}]"#.into();
        p.categories = r#"{"error":"x"}"#.into();
    }
    let list = new_xtream(&srv, &p, &[]).channels().await.expect("odd categories cost only the groups");
    assert!(list.len() == 1 && list[0].group.is_empty(), "{list:?}");
}

#[tokio::test]
async fn xtream_catchup() {
    let (p, srv) = fake_panel().await;
    let s = new_xtream(&srv, &p, &[]);
    let list = s.channels().await.unwrap();
    let mut ch = list[0].clone();
    let now = jiff::Timestamp::now().as_second();
    let start = (now - 2 * 3600) / 60 * 60;
    ch.archive_start = start;
    ch.archive_end = start + 20 * 60;
    let st = s.open(&ch).await.unwrap();
    assert!(st.guard.is_some());
    st.close();
    let z = jiff::tz::TimeZone::UTC.to_datetime(jiff::Timestamp::from_second(start).unwrap());
    let want = format!(
        "/timeshift/viewer%20one/p%2Fss%3F&/20/{:04}-{:02}-{:02}:{:02}-{:02}/101.ts",
        z.year(),
        z.month(),
        z.day(),
        z.hour(),
        z.minute()
    );
    assert_eq!(p.lock().unwrap().asked, vec![want]);
    // A channel the panel keeps nothing for has no catch-up to ask for.
    let mut radio = list[2].clone();
    radio.archive_start = start;
    let e = s.open(&radio).await.unwrap_err().to_string();
    assert!(e.contains("no catch-up"), "no archive: {e}");
    ch.archive_start = now - 4 * 24 * 3600;
    ch.archive_end = 0;
    let e = s.open(&ch).await.unwrap_err().to_string();
    assert!(e.contains("the last 3 days"), "too old: {e}");
}

/// A provider's list of `n` live channels, as the panel sends it.
fn many_streams(n: usize) -> String {
    let mut b = String::from("[");
    for i in 0..n {
        if i > 0 {
            b.push(',');
        }
        let num = if i % 2 == 0 { format!("\"{}\"", i + 1) } else { (i + 1).to_string() };
        b.push_str(&format!(
            r#"{{"num":{num},"name":"Channel {}","stream_type":"live","stream_id":{},"stream_icon":"http://logo.test/{i}.png","epg_channel_id":"c{i}.test","category_id":"{}","tv_archive":{},"tv_archive_duration":"2","added":"1700000000","custom_sid":null,"direct_source":""}}"#,
            i + 1,
            1000 + i,
            1 + i % 2,
            i % 2
        ));
    }
    b.push(']');
    b
}

/// A big provider's list is read as it comes, and its cost grows with its length, not faster.
/// The check compares a list ten times bigger against a small one in the same run: a wall-clock
/// budget would fail on a busy build machine, but a ratio does not. Linear reading costs about 10x,
/// anything quadratic about 100x; the fastest of three runs of each keeps load spikes out.
#[tokio::test]
async fn xtream_many_channels() {
    let (p, srv) = fake_panel().await;
    const N: usize = 12000;
    let small = many_streams(N / 10);
    let big = many_streams(N);
    let s = new_xtream(&srv, &p, &[]);
    let fastest = |streams: &str| {
        p.lock().unwrap().streams = streams.to_string();
        let s = &s;
        async move {
            let mut best = std::time::Duration::MAX;
            let mut list = Vec::new();
            for _ in 0..3 {
                let began = std::time::Instant::now();
                list = s.channels().await.unwrap();
                best = best.min(began.elapsed());
            }
            (best, list)
        }
    };
    let (t_small, _) = fastest(&small).await;
    let (t_big, list) = fastest(&big).await;
    assert_eq!(list.len(), N);
    let floor = std::time::Duration::from_millis(20);
    assert!(t_big < t_small.max(floor) * 40, "{} channels took {t_small:?}, {N} took {t_big:?}", N / 10);
    let last = &list[N - 1];
    assert!(
        last.id == (1000 + N - 1).to_string()
            && last.number == N.to_string()
            && last.group == "Sport"
            && last.catchup == "xc"
            && last.catchup_days == 2,
        "{last:?}"
    );
}

#[test]
fn xtream_server_address() {
    for (raw, want) in [
        ("http://provider.example:8080", "http://provider.example:8080"),
        ("http://provider.example:8080/", "http://provider.example:8080"),
        ("https://provider.example/player_api.php", "https://provider.example"),
        ("http://provider.example/panel/player_api.php/", "http://provider.example/panel"),
        (" http://provider.example/get.php ", "http://provider.example"),
        ("provider.example:8080", ""),
        ("ftp://provider.example", ""),
        ("http://u:p@provider.example", ""),
        ("http://provider.example/get.php?username=u", ""),
        ("http://169.254.169.254", ""),
        ("", ""),
    ] {
        let got = xtream_server(raw);
        if want.is_empty() {
            assert!(got.is_err(), "{raw:?} should be refused, got {got:?}");
        } else {
            assert_eq!(got.as_deref().ok(), Some(want), "{raw:?}");
        }
    }
    let make = |o: &[(&str, &str)]| {
        new_source(
            "xtream",
            Config { name: String::new(), options: o.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect() },
            Env::default(),
        )
    };
    assert!(
        make(&[("url", "http://provider.example"), ("username", "u"), ("password", "p"), ("output", "mkv")]).is_err(),
        "an output format that isn't offered"
    );
    assert!(make(&[("url", "http://provider.example"), ("username", "u")]).is_err(), "a password is required");
}

#[tokio::test]
async fn xtream_check_locator_stays_on_the_provider() {
    let s = new_source(
        "xtream",
        Config {
            name: String::new(),
            options: [("url", "http://provider.example:8080"), ("username", "u"), ("password", "p")]
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
        },
        Env::default(),
    )
    .unwrap();
    for (loc, ok) in [
        ("http://provider.example:8080/live/u/p/1.ts", true),
        ("http://PROVIDER.example:8080/live/u/p/1.ts", true),
        ("http://other.example/live/u/p/1.ts", false),
        ("http://provider.example:9090/live/u/p/1.ts", false),
        ("file:///etc/passwd", false),
    ] {
        assert_eq!(s.check_locator(loc).await.is_ok(), ok, "{loc}");
    }
}

#[test]
fn flexible_numbers() {
    let cases: [(&str, &str, i64); 12] = [
        (r#""5""#, "5", 5),
        ("5", "5", 5),
        ("5.0", "5.0", 5),
        (r#""5.0""#, "5.0", 5),
        ("null", "", 0),
        (r#""""#, "", 0),
        (r#""abc""#, "abc", 0),
        ("true", "true", 0),
        ("[1]", "", 0),
        (r#"{"a":1}"#, "", 0),
        (r#""A""#, "A", 0),
        ("-1", "-1", -1),
    ];
    for (raw, s, n) in cases {
        #[derive(Deserialize)]
        struct V {
            s: FlexString,
            n: FlexInt,
        }
        let v: V = serde_json::from_str(&format!(r#"{{"s":{raw},"n":{raw}}}"#)).unwrap_or_else(|e| panic!("{raw}: {e}"));
        assert_eq!((v.s.0.as_str(), v.n.0), (s, n), "{raw}");
    }
}
