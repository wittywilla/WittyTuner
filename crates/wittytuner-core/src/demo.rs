// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 WittyWilla and contributors

//! The demo tuner: a network tuner that runs inside WittyTuner on this machine, for trying live TV with
//! no hardware and no internet, for demonstrations, and for testing. It answers the same discovery (UDP)
//! and HTTP lineup protocol a network tuner box does, so everything after "add a tuner" is the real network
//! tuner's code: the lineup, a scan, tuning over HTTP, the busy and error answers, the guard that refuses
//! encrypted streams. Its channels are made as they're watched, by FFmpeg: test patterns with the channel's
//! name and a clock, and clips from a folder the owner chooses, looped. It has a guide of its own, so the
//! guide, recordings and catching up to live all work. It can drop its signal now and then, and tune slowly,
//! to see how that's handled. Everything about it says it's a demo.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use bytes::{Bytes, BytesMut};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream, UdpSocket};
use tokio::sync::{Notify, watch};

use crate::error::{Error, Result};
use crate::programs::Programs;
use crate::tuner::{Channel, Config, Driver, Env, Field, Found, Info, ProgressFn, ScanOptions, Source, Stream};

/// What the demo tuner calls itself in discover.json.
pub const DEMO_MODEL: &str = "WITTYDEMO";

/// Its device id in discovery.
const DEMO_DEVICE_ID: u32 = 0x1057_D3E0;

/// Where the demo tuner answers unless told otherwise.
pub const DEMO_DEFAULT_PORT: &str = "47601";

/// The network tuner discovery port, which the demo answers on this machine only.
const HDHR_PORT: u16 = 65001;

/// The drivers this module registers: the demo tuner.
pub fn drivers() -> Vec<Driver> {
    let fields = vec![
        Field::new("tuners", "Tuners", "number")
            .default_value("2")
            .help("How many channels it can show at once, as a real tuner box has a few."),
        Field::new("clips", "Folder of clips (optional)", "path")
            .help("Video files in this folder (inside the module's \"files\" folder) become channels of their own, played in a loop."),
        Field::new("slowTune", "Slow tuning (seconds)", "number")
            .default_value("0")
            .help("Wait this long before a channel starts, as a weak signal does. For testing."),
        Field::new("dropEvery", "Lose the signal every (minutes)", "number")
            .default_value("0")
            .help("Cut the stream off now and then, to see how the server copes. 0 never does."),
        Field::new("port", "Port", "number")
            .default_value(DEMO_DEFAULT_PORT)
            .help("Where on this machine the demo tuner answers. Change it only if another program uses it."),
    ];
    vec![
        Driver::new(
            "demo",
            "Demo tuner (built in)",
            "tested",
            "A pretend network tuner on this server, with test channels and a guide of its own. For trying live TV without a tuner or the internet. Nothing it shows is real TV.",
            fields,
            build,
        )
        .scanning(),
    ]
}

/// The demo device is found by the network driver's own search (it answers on the discovery port), so
/// there is nothing of its own to look for.
pub async fn discover(_env: Env) -> Vec<Found> {
    Vec::new()
}

fn build(c: Config, e: Env) -> Result<Box<dyn Source>> {
    let dev = demo_device(&c.options, &e)?;
    let mut opts = HashMap::new();
    opts.insert("address".to_string(), dev.base().trim_start_matches("http://").to_string());
    let inner = match crate::tuner::new_source("network", Config { name: c.name.clone(), options: opts }, e) {
        Ok(s) => s,
        Err(err) => {
            dev.release();
            return Err(err);
        }
    };
    Ok(Box::new(DemoTuner { inner, dev, released: Mutex::new(false) }))
}

/// The network tuner driver, pointed at the demo device.
struct DemoTuner {
    inner: Box<dyn Source>,
    dev: Arc<DemoDev>,
    released: Mutex<bool>,
}

#[async_trait]
impl Source for DemoTuner {
    fn info(&self) -> Info {
        let mut i = self.inner.info();
        i.driver = "demo".into();
        i.max_streams = self.dev.settings().tuners;
        i.detail = format!("Demo tuner at {}, {} tuners", self.dev.base().trim_start_matches("http://"), i.max_streams);
        i.guide_url = format!("{}/guide.xml", self.dev.base());
        i
    }
    /// Names each demo channel's guide id, so the guide fills without matching.
    async fn channels(&self) -> Result<Vec<Channel>> {
        let mut list = self.inner.channels().await?;
        for c in &mut list {
            c.epg_id = demo_guide_id(&c.number);
        }
        Ok(list)
    }
    async fn scan(&self, opts: ScanOptions, progress: ProgressFn<'_>) -> Result<Vec<Channel>> {
        let mut list = self.inner.scan(opts, progress).await?;
        for c in &mut list {
            c.epg_id = demo_guide_id(&c.number);
        }
        Ok(list)
    }
    async fn open(&self, ch: &Channel) -> Result<Stream> {
        self.inner.open(ch).await
    }
    async fn close(&self) -> Result<()> {
        let mut done = self.released.lock().unwrap_or_else(|p| p.into_inner());
        if !*done {
            *done = true;
            self.dev.release();
        }
        Ok(())
    }
    fn guide_headers(&self) -> crate::tuner::Headers {
        self.inner.guide_headers()
    }
    async fn check_locator(&self, locator: &str) -> Result<()> {
        self.inner.check_locator(locator).await
    }
}

impl Drop for DemoTuner {
    fn drop(&mut self) {
        let mut done = self.released.lock().unwrap_or_else(|p| p.into_inner());
        if !*done {
            *done = true;
            self.dev.release();
        }
    }
}

/// What the owner chose.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DemoSettings {
    /// How many channels can play at once (1 to 8).
    pub tuners: i64,
    /// A folder of clips ("" = none).
    pub clips: String,
    /// How long a channel takes to start.
    pub slow_tune: Duration,
    /// About how often the signal is lost (zero = never).
    pub drop_every: Duration,
}

fn atoi(v: &str) -> Option<i64> {
    v.parse::<i64>().ok()
}

/// Reads and checks the demo tuner's options.
pub fn read_demo_settings(o: &HashMap<String, String>) -> Result<DemoSettings> {
    let get = |k: &str| o.get(k).map(|s| s.trim()).unwrap_or("");
    let mut s = DemoSettings { tuners: 2, ..Default::default() };
    let v = get("tuners");
    if !v.is_empty() {
        match atoi(v) {
            Some(n) if (1..=8).contains(&n) => s.tuners = n,
            _ => return Err(Error::msg("the demo tuner has from 1 to 8 tuners")),
        }
    }
    let v = get("slowTune");
    if !v.is_empty() && v != "0" {
        match atoi(v) {
            Some(n) if (0..=30).contains(&n) => s.slow_tune = Duration::from_secs(n as u64),
            _ => return Err(Error::msg("slow tuning is from 0 to 30 seconds")),
        }
    }
    let v = get("dropEvery");
    if !v.is_empty() && v != "0" {
        match atoi(v) {
            Some(n) if (0..=600).contains(&n) => s.drop_every = Duration::from_secs(n as u64 * 60),
            _ => return Err(Error::msg("losing the signal is every 0 to 600 minutes")),
        }
    }
    let v = get("clips");
    if !v.is_empty() {
        if !Path::new(v).is_dir() {
            return Err(Error::msg("that folder of clips was not found on the server"));
        }
        s.clips = v.to_string();
    }
    Ok(s)
}

#[derive(Default)]
struct ScanState {
    running: bool,
    started: Option<Instant>,
}

#[derive(Default)]
struct DevState {
    set: DemoSettings,
    users: i64,
    playing: i64,
    scan: ScanState,
    programs: Option<Arc<dyn Programs>>,
}

/// The demo device: its HTTP server, its discovery answer and its streams.
pub struct DemoDev {
    port: String,
    state: Mutex<DevState>,
    /// Said when it has ended.
    stop: watch::Sender<bool>,
    /// Says the last user let go.
    idle: Notify,
    discovery: bool,
}

static DEVICES: OnceLock<Mutex<HashMap<String, Arc<DemoDev>>>> = OnceLock::new();
static PROGRAMS: OnceLock<Mutex<Option<Arc<dyn Programs>>>> = OnceLock::new();

fn devices() -> std::sync::MutexGuard<'static, HashMap<String, Arc<DemoDev>>> {
    DEVICES.get_or_init(Default::default).lock().unwrap_or_else(|p| p.into_inner())
}

fn shared_programs() -> std::sync::MutexGuard<'static, Option<Arc<dyn Programs>>> {
    PROGRAMS.get_or_init(Default::default).lock().unwrap_or_else(|p| p.into_inner())
}

/// Says which FFmpeg (and how to start it) the demo tuner makes its channels with.
pub fn set_demo_programs(programs: Arc<dyn Programs>) {
    *shared_programs() = Some(programs.clone());
    // Never both locks at once: demo_device takes them the other way round.
    for d in devices().values() {
        d.state.lock().unwrap_or_else(|p| p.into_inner()).programs = Some(programs.clone());
    }
}

/// Fills in a demo tuner's port when nobody chose one: the usual one when it's free (or a demo tuner here
/// already answers on it), else the next free one after it. Another program on the usual port, such as a
/// second server on this machine, would otherwise stop the demo tuner from being added at all. The port is
/// kept in `o`, so the tuner stays on it after a restart.
pub fn choose_demo_port(o: &mut HashMap<String, String>) -> String {
    if let Some(p) = o.get("port").map(|s| s.trim()).filter(|s| !s.is_empty()) {
        return p.to_string();
    }
    let base: u16 = DEMO_DEFAULT_PORT.parse().unwrap_or(47601);
    let devs = devices();
    for n in base..base + 100 {
        let p = n.to_string();
        if devs.contains_key(&p) || std::net::TcpListener::bind(("127.0.0.1", n)).is_ok() {
            o.insert("port".into(), p.clone());
            return p;
        }
    }
    String::new()
}

/// Starts the demo device on its port, or finds it running, with these settings.
pub fn demo_device(o: &HashMap<String, String>, env: &Env) -> Result<Arc<DemoDev>> {
    let set = read_demo_settings(o)?;
    let port = o.get("port").map(|s| s.trim()).filter(|s| !s.is_empty()).unwrap_or(DEMO_DEFAULT_PORT).to_string();
    match atoi(&port) {
        Some(n) if (1024..=65535).contains(&n) => {}
        _ => return Err(Error::msg("the demo tuner's port is a number from 1024 to 65535")),
    }
    let programs = env_programs(env);
    let mut devs = devices();
    // One whose runtime has gone serves nobody: a new one takes its place.
    if let Some(d) = devs.get(&port).filter(|d| !d.stop.is_closed()) {
        let mut st = d.state.lock().unwrap_or_else(|p| p.into_inner());
        st.set = set;
        st.users += 1;
        drop(st);
        return Ok(d.clone());
    }
    let rt = tokio::runtime::Handle::try_current().map_err(|_| Error::msg("the demo tuner needs the module's runtime"))?;
    let busy = || Error::msg(format!("the demo tuner can't use port {port}, which another program is using: choose another port"));
    let std_ln = std::net::TcpListener::bind(("127.0.0.1", port.parse::<u16>().unwrap_or(0))).map_err(|_| busy())?;
    std_ln.set_nonblocking(true).map_err(Error::Io)?;
    let _guard = rt.enter();
    let ln = TcpListener::from_std(std_ln).map_err(Error::Io)?;
    // Discovery, on this machine only. Another program may hold the port, which only means the demo tuner
    // isn't found by searching: it is still there to add.
    let udp = std::net::UdpSocket::bind(("127.0.0.1", HDHR_PORT)).ok().and_then(|s| {
        s.set_nonblocking(true).ok()?;
        UdpSocket::from_std(s).ok()
    });
    let (stop, rx) = watch::channel(false);
    let dev = Arc::new(DemoDev {
        port: port.clone(),
        state: Mutex::new(DevState { set, users: 1, programs: Some(programs), ..Default::default() }),
        stop,
        idle: Notify::new(),
        discovery: udp.is_some(),
    });
    tokio::spawn(serve(dev.clone(), ln, rx.clone()));
    if let Some(u) = udp {
        tokio::spawn(answer_discovery(dev.clone(), u, rx));
    }
    devs.insert(port, dev.clone());
    Ok(dev)
}

/// The programs the demo runs FFmpeg with: the one set by [`set_demo_programs`], else the host's.
fn env_programs(env: &Env) -> Arc<dyn Programs> {
    shared_programs().clone().unwrap_or_else(|| env.programs.clone())
}

impl DemoDev {
    /// Where the device answers.
    pub fn base(&self) -> String {
        format!("http://127.0.0.1:{}", self.port)
    }

    /// Whether this device answers the discovery search (another program may hold that port).
    pub fn answers_discovery(&self) -> bool {
        self.discovery
    }

    /// What the owner chose.
    pub fn settings(&self) -> DemoSettings {
        self.state.lock().unwrap_or_else(|p| p.into_inner()).set.clone()
    }

    /// Lets go of the device; the last one stops it. It stops a moment later, and is taken up again as it is
    /// when asked for meanwhile: its port is never asked for while it still holds it.
    pub fn release(&self) {
        let _devs = devices();
        let mut st = self.state.lock().unwrap_or_else(|p| p.into_inner());
        st.users -= 1;
        if st.users <= 0 {
            self.idle.notify_one();
        }
    }

    fn channels(&self) -> Vec<DemoChannel> {
        let mut out = patterns();
        let set = self.settings();
        if set.clips.is_empty() {
            return out;
        }
        let Ok(rd) = std::fs::read_dir(&set.clips) else { return out };
        let mut entries: Vec<_> = rd.filter_map(|e| e.ok()).collect();
        entries.sort_by_key(|e| e.file_name());
        let mut n = 0;
        for e in entries {
            let name = e.file_name().to_string_lossy().to_string();
            let path = Path::new(&name);
            let ext = path.extension().map(|x| format!(".{}", x.to_string_lossy().to_lowercase())).unwrap_or_default();
            if e.file_type().map(|t| t.is_dir()).unwrap_or(true) || !CLIP_KINDS.contains(&ext.as_str()) || n >= MAX_DEMO_CLIPS {
                continue;
            }
            n += 1;
            let title = path.file_stem().map(|s| s.to_string_lossy().to_string()).unwrap_or_default();
            out.push(DemoChannel {
                number: (10 + n).to_string(),
                name: format!("Demo Clips {n}"),
                source: Path::new(&set.clips).join(&name).to_string_lossy().to_string(),
                clip: true,
                protected: false,
                topics: vec![title],
            });
        }
        out
    }

    fn find(&self, number: &str) -> Option<DemoChannel> {
        self.channels().into_iter().find(|c| c.number == number)
    }
}

/// One of the demo tuner's channels.
#[derive(Debug, Clone, Default)]
pub struct DemoChannel {
    /// Its number.
    pub number: String,
    /// Its name.
    pub name: String,
    /// A lavfi source, or a clip's path.
    pub source: String,
    /// `source` is a clip.
    pub clip: bool,
    /// Marked as copy protected.
    pub protected: bool,
    /// What its guide shows.
    pub topics: Vec<String>,
}

fn pattern(number: &str, name: &str, source: &str, topics: &[&str]) -> DemoChannel {
    DemoChannel {
        number: number.into(),
        name: name.into(),
        source: source.into(),
        clip: false,
        protected: source.is_empty(),
        topics: topics.iter().map(|s| s.to_string()).collect(),
    }
}

/// The test channels every demo tuner has.
pub fn patterns() -> Vec<DemoChannel> {
    vec![
        pattern(
            "1",
            "Demo News",
            "smptehdbars=size=640x360:rate=25",
            &["Morning Headlines", "The Daily Briefing", "World Report", "Business Update", "Evening News", "Late Edition"],
        ),
        pattern(
            "2",
            "Demo Pattern",
            "testsrc2=size=640x360:rate=25",
            &["Test Card Classics", "Signal Hour", "The Pattern Show", "Calibration Corner"],
        ),
        pattern(
            "3",
            "Demo Life",
            "life=size=640x360:rate=25:mold=10:ratio=0.1:life_color=#3cb371:death_color=#1e2a3a",
            &["Nature Watch", "Life in Motion", "Cells at Play", "The Long Evolution"],
        ),
        pattern("4", "Demo Colors", "testsrc=size=640x360:rate=25", &["Color Theory", "Rainbow Hour", "Spectrum", "Counting Down"]),
        pattern("9", "Demo Protected", "", &["A Protected Program"]),
    ]
}

/// How many clips become channels, as each one playing costs a decoder.
const MAX_DEMO_CLIPS: usize = 6;

const CLIP_KINDS: [&str; 8] = [".mp4", ".mkv", ".webm", ".ogv", ".mov", ".m4v", ".ts", ".avi"];

/// A demo channel's id in its guide.
pub fn demo_guide_id(number: &str) -> String {
    format!("demo{number}.wittytuner")
}

// ---------------------------------------------------------------------------------------------------------
// Discovery
// ---------------------------------------------------------------------------------------------------------

const HDHR_DISCOVER_REQ: u16 = 0x0002;
const HDHR_DISCOVER_RES: u16 = 0x0003;
const HDHR_TAG_TYPE: u8 = 0x01;
const HDHR_TAG_ID: u8 = 0x02;
const HDHR_TAG_TUNERS: u8 = 0x10;
const HDHR_TAG_BASE_URL: u8 = 0x2a;
const HDHR_TYPE_TUNER: u8 = 0x01;

fn crc32_ieee(b: &[u8]) -> u32 {
    let mut crc = !0u32;
    for &x in b {
        crc ^= x as u32;
        for _ in 0..8 {
            crc = if crc & 1 != 0 { (crc >> 1) ^ 0xEDB8_8320 } else { crc >> 1 };
        }
    }
    !crc
}

/// Frames a discovery packet: type, length, tags, little-endian CRC.
fn hdhr_packet(typ: u16, tags: &[u8]) -> Vec<u8> {
    let mut b = Vec::with_capacity(8 + tags.len());
    b.extend_from_slice(&typ.to_be_bytes());
    b.extend_from_slice(&(tags.len() as u16).to_be_bytes());
    b.extend_from_slice(tags);
    let crc = crc32_ieee(&b);
    b.extend_from_slice(&crc.to_le_bytes());
    b
}

/// The answer to the network tuner discovery question, as a box gives it.
pub fn discovery_answer(base: &str, tuners: i64) -> Vec<u8> {
    let mut tags = vec![HDHR_TAG_TYPE, 4, 0, 0, 0, HDHR_TYPE_TUNER, HDHR_TAG_ID, 4];
    tags.extend_from_slice(&DEMO_DEVICE_ID.to_be_bytes());
    tags.extend_from_slice(&[HDHR_TAG_TUNERS, 1, tuners as u8]);
    tags.extend_from_slice(&[HDHR_TAG_BASE_URL, base.len() as u8]);
    tags.extend_from_slice(base.as_bytes());
    hdhr_packet(HDHR_DISCOVER_RES, &tags)
}

async fn answer_discovery(dev: Arc<DemoDev>, sock: UdpSocket, mut stop: watch::Receiver<bool>) {
    let mut buf = [0u8; 1500];
    let mut faults = 0;
    loop {
        tokio::select! {
            _ = stop.changed() => return,
            r = sock.recv_from(&mut buf) => {
                // Windows reports a reply nobody waited for as an error here; a socket that only errs is given up.
                let Ok((n, from)) = r else {
                    faults += 1;
                    if faults > 1000 {
                        return;
                    }
                    continue;
                };
                if n < 8 || u16::from_be_bytes([buf[0], buf[1]]) != HDHR_DISCOVER_REQ {
                    continue;
                }
                let _ = sock.send_to(&discovery_answer(&dev.base(), dev.settings().tuners), from).await;
            }
        }
    }
}

// ---------------------------------------------------------------------------------------------------------
// The HTTP side
// ---------------------------------------------------------------------------------------------------------

async fn serve(dev: Arc<DemoDev>, ln: TcpListener, stop: watch::Receiver<bool>) {
    loop {
        let r = tokio::select! {
            _ = dev.idle.notified() => None,
            r = ln.accept() => Some(r),
        };
        let Some(r) = r else {
            let mut devs = devices();
            if dev.state.lock().unwrap_or_else(|p| p.into_inner()).users > 0 {
                continue;
            }
            // The port is free before anyone can find the device gone.
            drop(ln);
            if devs.get(&dev.port).is_some_and(|d| Arc::ptr_eq(d, &dev)) {
                devs.remove(&dev.port);
            }
            let _ = dev.stop.send(true);
            return;
        };
        let Ok((conn, from)) = r else { continue };
        let (dev, stop) = (dev.clone(), stop.clone());
        tokio::spawn(async move {
            let mut stop2 = stop.clone();
            tokio::select! {
                _ = stop2.changed() => {}
                _ = handle(dev, conn, from, stop) => {}
            }
        });
    }
}

struct Request {
    method: String,
    path: String,
    query: String,
}

/// Reads the request line and headers (nothing else is needed: the demo takes no bodies).
async fn read_request(conn: &mut TcpStream) -> Option<Request> {
    let mut buf = Vec::with_capacity(1024);
    let mut chunk = [0u8; 1024];
    let read = async {
        loop {
            let n = conn.read(&mut chunk).await.ok()?;
            if n == 0 {
                return None;
            }
            buf.extend_from_slice(&chunk[..n]);
            if buf.windows(4).any(|w| w == b"\r\n\r\n") {
                return Some(());
            }
            if buf.len() > 16 << 10 {
                return None;
            }
        }
    };
    tokio::time::timeout(Duration::from_secs(10), read).await.ok()??;
    let text = String::from_utf8_lossy(&buf);
    let mut parts = text.lines().next()?.split_whitespace();
    let method = parts.next()?.to_string();
    let target = parts.next()?;
    let (path, query) = target.split_once('?').unwrap_or((target, ""));
    Some(Request { method, path: path.to_string(), query: query.to_string() })
}

async fn respond(conn: &mut TcpStream, status: u16, extra: &[(&str, &str)], ctype: &str, body: &[u8]) {
    let reason = match status {
        200 => "OK",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        503 => "Service Unavailable",
        _ => "Error",
    };
    let mut head =
        format!("HTTP/1.1 {status} {reason}\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\nConnection: close\r\n", body.len());
    for (k, v) in extra {
        head.push_str(&format!("{k}: {v}\r\n"));
    }
    head.push_str("\r\n");
    let _ = conn.write_all(head.as_bytes()).await;
    let _ = conn.write_all(body).await;
    let _ = conn.shutdown().await;
}

async fn fail(conn: &mut TcpStream, status: u16, hdhr: Option<&str>, text: &str) {
    let extra: Vec<(&str, &str)> = hdhr.map(|h| ("X-HDHomeRun-Error", h)).into_iter().collect();
    respond(conn, status, &extra, "text/plain; charset=utf-8", format!("{text}\n").as_bytes()).await;
}

async fn handle(dev: Arc<DemoDev>, mut conn: TcpStream, _from: SocketAddr, _stop: watch::Receiver<bool>) {
    let Some(req) = read_request(&mut conn).await else { return };
    let is_get = req.method == "GET";
    match (req.method.as_str(), req.path.as_str()) {
        ("GET", "/discover.json") => {
            let body = serde_json::json!({
                "FriendlyName": "Demo tuner", "ModelNumber": DEMO_MODEL, "DeviceID": format!("{DEMO_DEVICE_ID:08X}"),
                "BaseURL": dev.base(), "LineupURL": format!("{}/lineup.json", dev.base()), "TunerCount": dev.settings().tuners,
                "FirmwareVersion": "demo",
            });
            respond(&mut conn, 200, &[], "application/json", body.to_string().as_bytes()).await;
        }
        ("GET", "/lineup.json") => {
            let list: Vec<_> = dev
                .channels()
                .iter()
                .map(|c| {
                    serde_json::json!({
                        "GuideNumber": c.number, "GuideName": c.name, "Tags": if c.protected { "drm" } else { "" },
                        "URL": format!("{}/auto/v{}", dev.base(), c.number), "VideoCodec": "H264", "AudioCodec": "AAC",
                        "HD": 0, "DRM": 0, "Favorite": 0,
                    })
                })
                .collect();
            respond(&mut conn, 200, &[], "application/json", serde_json::Value::Array(list).to_string().as_bytes()).await;
        }
        ("GET", "/lineup_status.json") => {
            let body = lineup_status(&dev);
            respond(&mut conn, 200, &[], "application/json", body.to_string().as_bytes()).await;
        }
        ("POST", "/lineup.post") => {
            if req.query.split('&').any(|p| p == "scan=start") {
                let mut st = dev.state.lock().unwrap_or_else(|p| p.into_inner());
                st.scan.running = true;
                st.scan.started = Some(Instant::now());
            }
            respond(&mut conn, 200, &[], "text/plain", b"").await;
        }
        ("GET", "/guide.xml") => {
            let body = guide_xml(&dev.channels());
            respond(&mut conn, 200, &[], "application/xml", body.as_bytes()).await;
        }
        ("GET", p) if p.starts_with("/auto/") => stream(&dev, &mut conn, &p["/auto/".len()..]).await,
        _ if is_get => fail(&mut conn, 404, None, "404 page not found").await,
        _ => fail(&mut conn, 405, None, "method not allowed").await,
    }
}

/// A scan takes a few seconds and finds what the demo tuner always has, as a real one would.
const DEMO_SCAN_TIME: Duration = Duration::from_secs(5);

fn lineup_status(dev: &DemoDev) -> serde_json::Value {
    let (running, started) = {
        let mut st = dev.state.lock().unwrap_or_else(|p| p.into_inner());
        if st.scan.running && st.scan.started.is_none_or(|s| s.elapsed() >= DEMO_SCAN_TIME) {
            st.scan.running = false;
        }
        (st.scan.running, st.scan.started)
    };
    let mut st = serde_json::json!({"ScanInProgress": 0, "ScanPossible": 1, "Source": "Antenna", "SourceList": ["Antenna", "Cable"]});
    if running && let Some(started) = started {
        let p = (100 * started.elapsed().as_millis() / DEMO_SCAN_TIME.as_millis()).min(100) as usize;
        st["ScanInProgress"] = 1.into();
        st["Progress"] = p.into();
        st["Found"] = (dev.channels().len() * p / 100).into();
    }
    st
}

// ---------------------------------------------------------------------------------------------------------
// FFmpeg and the stream
// ---------------------------------------------------------------------------------------------------------

/// The candidate font files for drawtext on a platform (Go's GOOS names), `windir` being the WINDIR
/// variable.
pub fn font_candidates(os: &str, windir: Option<&str>) -> Vec<PathBuf> {
    match os {
        "windows" => {
            let dir = windir.filter(|d| !d.is_empty()).unwrap_or(r"C:\Windows");
            let fonts = Path::new(dir).join("Fonts");
            vec![fonts.join("arial.ttf"), fonts.join("segoeui.ttf")]
        }
        "darwin" => vec![
            "/System/Library/Fonts/Supplemental/Arial.ttf".into(),
            "/Library/Fonts/Arial.ttf".into(),
            "/System/Library/Fonts/Helvetica.ttc".into(),
        ],
        _ => [
            "/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf",
            "/usr/share/fonts/dejavu/DejaVuSans.ttf",
            "/usr/share/fonts/TTF/DejaVuSans.ttf",
            "/usr/local/share/fonts/dejavu/DejaVuSans.ttf",
            "/usr/share/fonts/liberation/LiberationSans-Regular.ttf",
        ]
        .iter()
        .map(PathBuf::from)
        .collect(),
    }
}

/// A font drawtext can use here, or "" for none: then the channels have no words.
fn font_file() -> &'static str {
    static FONT: OnceLock<String> = OnceLock::new();
    FONT.get_or_init(|| {
        let windir = std::env::var("WINDIR").ok();
        font_candidates(crate::tuner::goos(), windir.as_deref())
            .into_iter()
            .find(|f| f.is_file())
            .map(|f| f.to_string_lossy().to_string())
            .unwrap_or_default()
    })
}

static DRAWTEXT_SEEN: OnceLock<Mutex<HashMap<String, bool>>> = OnceLock::new();

/// Says whether this FFmpeg has the drawtext filter, asked once per FFmpeg. Not every build has it:
/// drawtext needs FreeType, which some FFmpeg builds on a Mac are made without. Without it the channels
/// have no words, rather than FFmpeg refusing the whole channel.
pub async fn drawtext_in(programs: &dyn Programs, ffmpeg: &str) -> bool {
    let seen = DRAWTEXT_SEEN.get_or_init(Default::default);
    if let Some(has) = seen.lock().unwrap_or_else(|p| p.into_inner()).get(ffmpeg) {
        return *has;
    }
    let mut cmd = programs.command(ffmpeg, &["-hide_banner".to_string(), "-filters".to_string()]);
    cmd.stdin(Stdio::null()).stderr(Stdio::null()).kill_on_drop(true);
    let Ok(Ok(out)) = tokio::time::timeout(Duration::from_secs(15), cmd.output()).await else {
        return false; // not remembered: the next channel asks again
    };
    if !out.status.success() {
        return false;
    }
    let has = String::from_utf8_lossy(&out.stdout).lines().any(|l| {
        let mut f = l.split_whitespace();
        f.nth(1) == Some("drawtext")
    });
    seen.lock().unwrap_or_else(|p| p.into_inner()).insert(ffmpeg.to_string(), has);
    has
}

/// Escapes words for drawtext, inside single quotes in a filter graph.
pub fn filter_text(s: &str) -> String {
    s.chars().filter(|&r| !matches!(r, '\'' | '\\' | ':' | '%' | ',' | ';' | '[' | ']') && r >= ' ').collect()
}

fn filter_path(p: &str) -> String {
    let p = if cfg!(windows) { p.replace('\\', "/") } else { p.to_string() };
    p.replace(':', r"\:")
}

/// The seconds since midnight, as the demo channels' clock.
pub fn demo_clock() -> f64 {
    let now = jiff::ZonedDateTime::now();
    let start = now.start_of_day().map(|s| s.timestamp()).unwrap_or(now.timestamp());
    (now.timestamp().as_millisecond() - start.as_millisecond()) as f64 / 1000.0
}

/// FFmpeg's command for a channel: picture, stereo sound, MPEG-TS on stdout. `font` is the font its words
/// are drawn in, "" for a channel without words.
pub fn demo_args(c: &DemoChannel, font: &str) -> Vec<String> {
    let mut a: Vec<String> = ["-hide_banner", "-loglevel", "error", "-nostdin"].iter().map(|s| s.to_string()).collect();
    let mut push = |xs: &[&str]| a.extend(xs.iter().map(|s| s.to_string()));
    if c.clip {
        push(&["-re", "-stream_loop", "-1", "-i", &c.source, "-f", "lavfi", "-i", "anullsrc=channel_layout=stereo:sample_rate=48000"]);
    } else {
        push(&["-re", "-f", "lavfi", "-i", &c.source, "-f", "lavfi", "-i", "sine=frequency=440:beep_factor=4:sample_rate=48000"]);
    }
    let mut v = String::from("[0:v]scale=640:360:force_original_aspect_ratio=decrease,pad=640:360:(ow-iw)/2:(oh-ih)/2,setsar=1,fps=25");
    if !font.is_empty() {
        let f = format!("fontfile='{}':fontsize=26:fontcolor=white:box=1:boxcolor=black@0.6:boxborderw=8", filter_path(font));
        v += &format!(",drawtext={f}:text='{}':x=24:y=20", filter_text(&format!("{} {}", c.number, c.name)));
        v += &format!(",drawtext={f}:text='DEMO':x=w-tw-24:y=20");
        v += &format!(",drawtext={f}:text='%{{localtime\\:%X}}':x=w-tw-24:y=h-th-20");
    }
    push(&["-filter_complex", &format!("{v}[v]"), "-map", "[v]"]);
    if c.clip {
        // The clip's own sound when it has some, else silence.
        push(&["-map", "0:a:0?", "-map", "1:a", "-shortest"]);
    } else {
        push(&["-map", "1:a"]);
    }
    let offset = format!("{:.3}", demo_clock());
    let service = format!("service_name={}", c.name);
    push(&[
        "-ac",
        "2",
        "-c:v",
        "libx264",
        "-preset",
        "ultrafast",
        "-tune",
        "zerolatency",
        "-pix_fmt",
        "yuv420p",
        "-g",
        "50",
        "-b:v",
        "900k",
        "-c:a",
        "aac",
        "-b:a",
        "96k",
        // A broadcast's clock runs on whoever tunes in: the time of day, so a stream opened again carries on
        // from where it was, as a recording that rejoins a channel expects.
        "-output_ts_offset",
        &offset,
        "-f",
        "mpegts",
        "-mpegts_service_id",
        "1",
        "-metadata",
        &service,
        "-metadata",
        "service_provider=WittyTuner demo",
        "pipe:1",
    ]);
    a
}

/// Counts a channel as playing while it is held.
struct Playing<'a>(&'a DemoDev);

impl Drop for Playing<'_> {
    fn drop(&mut self) {
        self.0.state.lock().unwrap_or_else(|p| p.into_inner()).playing -= 1;
    }
}

/// How much of FFmpeg's complaints are kept for the log.
const STDERR_KEEP: usize = 8 << 10;

async fn stream(dev: &DemoDev, conn: &mut TcpStream, rest: &str) {
    let number = rest.strip_prefix('v').unwrap_or(rest);
    let Some(c) = dev.find(number) else {
        return fail(conn, 404, Some("801 Unknown Channel"), "no such channel").await;
    };
    if c.protected {
        // A real box says this for a protected channel. Nothing is sent: the demo has nothing to protect.
        return fail(conn, 403, Some("811 Content Protection Required"), "protected").await;
    }
    let taken = {
        let mut st = dev.state.lock().unwrap_or_else(|p| p.into_inner());
        if st.playing >= st.set.tuners {
            None
        } else {
            st.playing += 1;
            Some((st.set.clone(), st.programs.clone()))
        }
    };
    let Some((set, programs)) = taken else {
        return fail(conn, 503, Some("805 All Tuners In Use"), "all tuners in use").await;
    };
    let _playing = Playing(dev);
    let Some(programs) = programs else { return fail(conn, 503, None, "FFmpeg isn't known yet").await };
    let Some(ffmpeg) = programs.ffmpeg().map(str::to_string) else {
        return fail(conn, 503, None, "FFmpeg isn't known yet").await;
    };
    if !set.slow_tune.is_zero() {
        // A client that goes away meanwhile is noticed by its socket closing.
        let mut w = [0u8; 1];
        tokio::select! {
            _ = tokio::time::sleep(set.slow_tune) => {}
            r = conn.read(&mut w) => { if matches!(r, Ok(0) | Err(_)) { return } }
        }
    }
    let deadline = (!set.drop_every.is_zero()).then(|| {
        // Lose the signal after about that long: somewhere from three quarters of it to all of it.
        let quarter = set.drop_every / 4;
        let jitter = Duration::from_nanos(rand_below(quarter.as_nanos() as u64 + 1));
        Instant::now() + set.drop_every * 3 / 4 + jitter
    });
    let font = if drawtext_in(programs.as_ref(), &ffmpeg).await { font_file() } else { "" };
    let mut cmd = programs.command(&ffmpeg, &demo_args(&c, font));
    cmd.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).kill_on_drop(true);
    let Ok(mut child) = cmd.spawn() else { return fail(conn, 500, None, "FFmpeg could not start").await };
    let (Some(mut out), Some(mut err)) = (child.stdout.take(), child.stderr.take()) else {
        return fail(conn, 500, None, "FFmpeg could not start").await;
    };
    let tail = Arc::new(Mutex::new(Vec::<u8>::new()));
    let tail2 = tail.clone();
    let err_task = tokio::spawn(async move {
        let mut b = [0u8; 1024];
        while let Ok(n) = err.read(&mut b).await {
            if n == 0 {
                break;
            }
            let mut t = tail2.lock().unwrap_or_else(|p| p.into_inner());
            t.extend_from_slice(&b[..n]);
            let len = t.len();
            if len > STDERR_KEEP {
                t.drain(..len - STDERR_KEEP);
            }
        }
    });
    let head = "HTTP/1.1 200 OK\r\nContent-Type: video/mp2t\r\nConnection: close\r\n\r\n";
    if conn.write_all(head.as_bytes()).await.is_err() {
        return;
    }
    let mut buf = BytesMut::with_capacity(188 * 64 * 4);
    let mut watch = [0u8; 1];
    loop {
        buf.reserve(188 * 64);
        let sleep = async {
            match deadline {
                Some(d) => tokio::time::sleep_until(tokio::time::Instant::from_std(d)).await,
                None => std::future::pending().await,
            }
        };
        let n = tokio::select! {
            r = out.read_buf(&mut buf) => r,
            _ = sleep => break,
            // Nothing is expected from the client: a read that ends means it is gone.
            r = conn.read(&mut watch) => { if matches!(r, Ok(0) | Err(_)) { break } else { continue } }
        };
        match n {
            Ok(0) | Err(_) => {
                let why = String::from_utf8_lossy(&tail.lock().unwrap_or_else(|p| p.into_inner())).to_string();
                tracing::warn!(topic = "tuner", channel = %c.name, stderr = %why, "a demo channel stopped");
                break;
            }
            Ok(_) => {
                let chunk: Bytes = buf.split().freeze();
                if conn.write_all(&chunk).await.is_err() {
                    break;
                }
            }
        }
    }
    let _ = child.start_kill();
    err_task.abort();
    let _ = conn.shutdown().await;
}

/// A cheap, unseeded-quality number below `n`: it only spreads when the signal drops.
fn rand_below(n: u64) -> u64 {
    static COUNTER: AtomicU64 = AtomicU64::new(0x9E37_79B9_7F4A_7C15);
    let t = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos() as u64).unwrap_or(0);
    let mut x = t ^ COUNTER.fetch_add(0x9E37_79B9_7F4A_7C15, Ordering::Relaxed);
    x ^= x >> 33;
    x = x.wrapping_mul(0xff51_afd7_ed55_8ccd);
    x ^= x >> 33;
    x % n.max(1)
}

// ---------------------------------------------------------------------------------------------------------
// The guide
// ---------------------------------------------------------------------------------------------------------

fn esc(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;")
}

/// The demo guide: programmes from yesterday to three days ahead, in half hours and hours, the same every
/// time for the same day.
pub fn guide_xml(channels: &[DemoChannel]) -> String {
    use jiff::ToSpan;
    let mut o = String::from("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<tv generator-info-name=\"WittyTuner demo tuner\">");
    let now = jiff::ZonedDateTime::now();
    let Ok(day) = now.start_of_day().and_then(|d| d.checked_sub(1.day())) else { return o + "</tv>" };
    let Ok(end) = day.checked_add(4.days()) else { return o + "</tv>" };
    for c in channels {
        let id = demo_guide_id(&c.number);
        o += &format!(
            "<channel id=\"{}\"><display-name>{}</display-name><display-name>{}</display-name></channel>",
            esc(&id),
            esc(&c.name),
            esc(&c.number)
        );
    }
    for c in channels {
        let id = demo_guide_id(&c.number);
        let slot = if c.clip { 3600 } else { 1800 };
        let cat = if c.clip {
            "Documentary"
        } else if c.number == "2" || c.number == "4" {
            "Educational"
        } else if c.number == "3" {
            "Nature"
        } else {
            "News"
        };
        let (mut t, mut i) = (day.clone(), 0usize);
        while t.timestamp() < end.timestamp() {
            let mut title = &c.topics[i % c.topics.len()];
            if c.number == "1" {
                title = &c.topics[(t.hour() as usize / 4) % c.topics.len()];
            }
            let Ok(next) = t.checked_add(jiff::SignedDuration::from_secs(slot)) else { break };
            o += &format!(
                "<programme start=\"{}\" stop=\"{}\" channel=\"{}\"><title>{}</title><desc>A demo program on the demo tuner: made on this server, for trying live TV. Nothing here is real TV.</desc><category>{cat}</category></programme>",
                t.strftime("%Y%m%d%H%M%S %z"),
                next.strftime("%Y%m%d%H%M%S %z"),
                esc(&id),
                esc(title)
            );
            t = next;
            i += 1;
        }
    }
    o + "</tv>\n"
}

#[cfg(test)]
#[path = "demo_tests.rs"]
mod tests;
