// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 WittyWilla and contributors

//! The common way to reach tuners: [`Source`] (one configured tuner), [`Driver`] (one kind of tuner),
//! [`Channel`], [`Stream`], discovery, and the rule that every raw MPEG-TS stream passes the guard.

use std::collections::HashMap;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use bytes::Bytes;
use futures_core::Stream as FStream;
use serde::{Deserialize, Serialize};

use crate::error::{EncryptedError, Error, Result};
use crate::mpegts::{Guard, GuardHandle};
use crate::programs::{Programs, SystemPrograms};

/// HTTP headers as (name, value) pairs, in the order they are sent.
pub type Headers = Vec<(String, String)>;

/// A stream of raw bytes (MPEG-TS), handed on without copying.
pub type ByteStream = Pin<Box<dyn FStream<Item = std::io::Result<Bytes>> + Send>>;

fn is_false(b: &bool) -> bool {
    !*b
}
fn is_zero<T: Default + PartialEq>(n: &T) -> bool {
    *n == T::default()
}

/// One channel a source offers.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Channel {
    /// Stable within the source.
    pub id: String,
    /// The channel number as the source writes it.
    pub number: String,
    /// Its name.
    pub name: String,
    /// Its group.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub group: String,
    /// Its call sign.
    #[serde(rename = "callsign", skip_serializing_if = "String::is_empty")]
    pub call_sign: String,
    /// How the driver finds it again.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub locator: String,
    /// An address given by the source.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub logo: String,
    /// XMLTV channel id.
    #[serde(rename = "epgId", skip_serializing_if = "String::is_empty")]
    pub epg_id: String,
    /// High definition.
    #[serde(skip_serializing_if = "is_false")]
    pub hd: bool,
    /// A radio channel.
    #[serde(skip_serializing_if = "is_false")]
    pub radio: bool,
    /// MPEG program number.
    #[serde(skip_serializing_if = "is_zero")]
    pub program: i64,
    /// Why this channel cannot be tuned ("" = it can).
    #[serde(skip_serializing_if = "String::is_empty")]
    pub encrypted: String,
    /// The source says for itself whether this channel is protected, so no `encrypted` reason means it is
    /// clear. Otherwise nobody knows until the channel is first tuned.
    #[serde(skip_serializing_if = "is_false")]
    pub checked: bool,
    /// An ATSC 3.0 (NextGen TV) broadcast.
    #[serde(skip_serializing_if = "is_false")]
    pub atsc3: bool,
    /// As the source names it: HEVC, MPEG2...
    #[serde(rename = "videoCodec", skip_serializing_if = "String::is_empty")]
    pub video_codec: String,
    /// AC4, AC3...
    #[serde(rename = "audioCodec", skip_serializing_if = "String::is_empty")]
    pub audio_codec: String,
    /// Why the device says this channel may not be recorded.
    #[serde(rename = "noRecord", skip_serializing_if = "String::is_empty")]
    pub no_record: String,
    /// The source keeps what it showed for this many days.
    #[serde(rename = "catchupDays", skip_serializing_if = "is_zero")]
    pub catchup_days: i64,
    /// How to ask for it (default, append, shift, flussonic or xc).
    #[serde(skip_serializing_if = "String::is_empty")]
    pub catchup: String,
    /// The source's own template for the address, which can hold a login as `locator` can.
    #[serde(rename = "catchupSource", skip_serializing_if = "String::is_empty")]
    pub catchup_source: String,
    /// Unix seconds, set by the host, only to ask `open` for what the channel showed then.
    #[serde(rename = "archiveStart", skip_serializing_if = "is_zero")]
    pub archive_start: i64,
    /// Unix seconds, see `archive_start`.
    #[serde(rename = "archiveEnd", skip_serializing_if = "is_zero")]
    pub archive_end: i64,
    /// The user agent the address wants (#EXTVLCOPT, the "address|User-Agent=..." form).
    #[serde(rename = "userAgent", skip_serializing_if = "String::is_empty")]
    pub user_agent: String,
    /// The referrer the address wants.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub referrer: String,
    /// Other addresses for the same channel, tried in turn when one won't open. Like `locator`, they can
    /// hold a login.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub alternates: Vec<String>,
    /// The playlist's tvg-language.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub language: String,
    /// The playlist's tvg-country.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub country: String,
    /// How many minutes its guide is moved by (tvg-shift, in hours).
    #[serde(rename = "guideShift", skip_serializing_if = "is_zero")]
    pub guide_shift: i64,
}

/// What asking again about a stream found.
#[derive(Debug, Default)]
pub struct Rechecked {
    /// Why the stream is now encrypted, or "".
    pub why: String,
    /// How long until it's worth asking again.
    pub next: Duration,
    /// A failure to find out, which says nothing about the stream (`why` and `next` still stand).
    pub error: Option<Error>,
}

/// Asks again about a stream that can change while it plays: says why the stream is now encrypted (or ""),
/// how long until it is worth asking again, and whether finding out failed.
pub type Recheck = Arc<dyn Fn() -> Pin<Box<dyn Future<Output = Rechecked> + Send>> + Send + Sync>;

/// An open channel: `reader` for raw MPEG-TS, else `input` for FFmpeg.
#[derive(Default)]
pub struct Stream {
    /// Raw MPEG-TS, if the driver hands it over itself.
    pub reader: Option<ByteStream>,
    /// FFmpeg input options, if the host should open the stream.
    pub input: Vec<String>,
    /// FFmpeg output options, when `input` is a device whose raw picture has to be encoded. Empty copies.
    pub encode: Vec<String>,
    /// Watches `reader` for scrambling and collects guide data. Set `on_event` on it before reading.
    pub guard: Option<GuardHandle>,
    /// An `input` stream was inspected on opening and found clear.
    pub verified: bool,
    /// Looks again at an `input` stream that can change while it plays.
    pub recheck: Option<Recheck>,
}

impl Stream {
    /// A stream of raw MPEG-TS, not yet guarded.
    pub fn from_reader(reader: ByteStream) -> Self {
        Stream { reader: Some(reader), ..Default::default() }
    }
    /// A stream for FFmpeg to open.
    pub fn from_input(input: Vec<String>) -> Self {
        Stream { input, ..Default::default() }
    }
    /// Releases what the stream holds (dropping it does the same).
    pub fn close(self) {}
}

impl std::fmt::Debug for Stream {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Stream")
            .field("reader", &self.reader.is_some())
            .field("input", &self.input)
            .field("guard", &self.guard.is_some())
            .field("verified", &self.verified)
            .field("recheck", &self.recheck.is_some())
            .finish()
    }
}

/// Wraps raw MPEG-TS so an encrypted stream is stopped.
pub fn guarded(reader: ByteStream) -> Stream {
    let (g, h) = Guard::new(reader);
    Stream { reader: Some(Box::pin(g)), guard: Some(h), ..Default::default() }
}

/// Describes a configured source.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Info {
    /// The driver's id.
    pub driver: String,
    /// The source's name.
    pub name: String,
    /// How many channels it can stream at once; 0 = no known limit.
    pub max_streams: i64,
    /// Model, address: shown in Settings.
    pub detail: String,
    /// An XMLTV address the source offers.
    pub guide_url: String,
}

/// How far a scan has got.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Progress {
    /// 0 to 100.
    pub percent: i64,
    /// Channels found so far.
    pub found: i64,
    /// What it is doing.
    #[serde(skip_serializing_if = "String::is_empty", default)]
    pub message: String,
}

/// Tunes a scan.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ScanOptions {
    /// Antenna | Cable: for tuners that ask.
    pub source: String,
}

/// Where a scan reports its progress.
pub type ProgressFn<'a> = &'a (dyn Fn(Progress) + Send + Sync);

/// One configured tuner. Cancelling a call is dropping its future.
#[async_trait]
pub trait Source: Send + Sync {
    /// What this source is.
    fn info(&self) -> Info;
    /// What the source knows now, without tuning anything.
    async fn channels(&self) -> Result<Vec<Channel>>;
    /// Looks for channels. It may take minutes.
    async fn scan(&self, opts: ScanOptions, progress: ProgressFn<'_>) -> Result<Vec<Channel>>;
    /// Starts a channel. [`Error::Busy`] when no tuner is free, [`Error::Encrypted`] when the channel is
    /// encrypted.
    async fn open(&self, ch: &Channel) -> Result<Stream>;
    /// Releases what the source holds.
    async fn close(&self) -> Result<()> {
        Ok(())
    }
    /// What the source needs for fetching its guide (header name, value).
    fn guide_headers(&self) -> Headers {
        Vec::new()
    }
    /// Says whether this source would use an address for a channel.
    async fn check_locator(&self, _locator: &str) -> Result<()> {
        Err(Error::msg("this kind of tuner takes no addresses from anywhere else"))
    }
}

/// What a driver gets from its host.
#[derive(Clone)]
pub struct Env {
    /// For short requests.
    pub http: reqwest::Client,
    /// For long-lived streams: it must have no overall timeout.
    pub stream: reqwest::Client,
    /// How to run FFmpeg and other programs.
    pub programs: Arc<dyn Programs>,
    /// This stream's playlist came from elsewhere, so nothing it names may lead back to this machine.
    pub refuse_here: bool,
    /// The owner has allowed the custom command driver.
    pub allow_commands: bool,
}

impl Default for Env {
    fn default() -> Self {
        crate::tls::install();
        Env {
            http: reqwest::Client::builder().timeout(Duration::from_secs(20)).build().unwrap_or_default(),
            stream: reqwest::Client::new(),
            programs: Arc::new(SystemPrograms::default()),
            refuse_here: false,
            allow_commands: false,
        }
    }
}

impl Env {
    /// The FFmpeg to use, if any.
    pub fn ffmpeg(&self) -> Option<&str> {
        self.programs.ffmpeg()
    }
}

/// One tuner's settings.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Config {
    /// The tuner's name.
    pub name: String,
    /// Driver-specific options.
    pub options: HashMap<String, String>,
}

impl Config {
    /// An option's value, or "" when it isn't set.
    pub fn opt(&self, key: &str) -> &str {
        self.options.get(key).map(String::as_str).unwrap_or("")
    }
}

/// Describes one setting of a driver; forms are drawn from these.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Field {
    /// The option's key.
    pub key: String,
    /// What a person reads.
    pub label: String,
    /// text | url | path | password | select | number | textarea | toggle
    pub kind: String,
    /// A sentence of help.
    #[serde(skip_serializing_if = "String::is_empty", default)]
    pub help: String,
    /// What it is when left empty.
    #[serde(skip_serializing_if = "String::is_empty", default)]
    pub default: String,
    /// Must be filled in.
    #[serde(skip_serializing_if = "is_false", default)]
    pub required: bool,
    /// The choices, for a select.
    #[serde(skip_serializing_if = "Vec::is_empty", default)]
    pub options: Vec<String>,
    /// What a person reads for each choice, in the same order; empty when the choices say it themselves.
    #[serde(skip_serializing_if = "Vec::is_empty", default)]
    pub labels: Vec<String>,
    /// An example, shown while it is empty.
    #[serde(skip_serializing_if = "String::is_empty", default)]
    pub example: String,
    /// Forms show it only while another setting has, or hasn't, a value.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub shown: Option<Shown>,
}

/// When a form shows a setting.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Shown {
    /// The other setting's key.
    pub key: String,
    /// Its value.
    pub value: String,
    /// It must not have that value.
    #[serde(skip_serializing_if = "is_false", default)]
    pub not: bool,
}

impl Field {
    /// A field with the three things every field has.
    pub fn new(key: &str, label: &str, kind: &str) -> Self {
        Field { key: key.into(), label: label.into(), kind: kind.into(), ..Default::default() }
    }
    /// Sets the help text.
    pub fn help(mut self, h: &str) -> Self {
        self.help = h.into();
        self
    }
    /// Sets the default.
    pub fn default_value(mut self, d: &str) -> Self {
        self.default = d.into();
        self
    }
    /// Marks it required.
    pub fn required(mut self) -> Self {
        self.required = true;
        self
    }
    /// Sets the choices.
    pub fn options(mut self, o: &[&str]) -> Self {
        self.options = o.iter().map(|s| s.to_string()).collect();
        self
    }
    /// Sets the example an empty field shows.
    pub fn example(mut self, e: &str) -> Self {
        self.example = e.into();
        self
    }
    /// Says what a person reads for each choice.
    pub fn labels(mut self, l: &[&str]) -> Self {
        self.labels = l.iter().map(|s| s.to_string()).collect();
        self
    }
    /// Shows it only while another setting has this value.
    pub fn shown_when(mut self, key: &str, value: &str) -> Self {
        self.shown = Some(Shown { key: key.into(), value: value.into(), not: false });
        self
    }
    /// Shows it only while another setting has a different value.
    pub fn shown_unless(mut self, key: &str, value: &str) -> Self {
        self.shown = Some(Shown { key: key.into(), value: value.into(), not: true });
        self
    }
}

/// Builds a source from its settings.
pub type Build = fn(Config, Env) -> Result<Box<dyn Source>>;

/// Describes one kind of tuner.
#[derive(Clone, Serialize)]
pub struct Driver {
    /// The id, as in settings.
    pub id: String,
    /// What a person calls it.
    pub name: String,
    /// What it is.
    pub description: String,
    /// How well this has been tested: "tested", "mock" (against mock servers, no real device) or
    /// "untested".
    pub status: String,
    /// Platforms it can run on, as Go's GOOS names them (darwin, linux, windows); empty = all.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub platforms: Vec<String>,
    /// Its settings.
    pub fields: Vec<Field>,
    /// `scan` does more than list what is known.
    pub scans: bool,
    /// Planned drivers are listed so people can see they are known about.
    #[serde(skip_serializing_if = "is_false")]
    pub planned: bool,
    /// Worked out for this machine.
    pub available: bool,
    /// Why not, or a note.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub note: String,
    #[serde(skip)]
    pub(crate) build: Option<Build>,
}

impl Driver {
    /// A driver that can be built.
    pub fn new(id: &str, name: &str, status: &str, description: &str, fields: Vec<Field>, build: Build) -> Self {
        Driver {
            id: id.into(),
            name: name.into(),
            description: description.into(),
            status: status.into(),
            platforms: Vec::new(),
            fields,
            scans: false,
            planned: false,
            available: false,
            note: String::new(),
            build: Some(build),
        }
    }
    /// Limits it to platforms (GOOS names).
    pub fn on(mut self, platforms: &[&str]) -> Self {
        self.platforms = platforms.iter().map(|s| s.to_string()).collect();
        self
    }
    /// Says `scan` does more than list.
    pub fn scanning(mut self) -> Self {
        self.scans = true;
        self
    }
}

impl std::fmt::Debug for Driver {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Driver({})", self.id)
    }
}

/// The platform's name the way Go's GOOS spells it (what drivers list in `platforms`).
pub fn goos() -> &'static str {
    match std::env::consts::OS {
        "macos" => "darwin",
        o => o,
    }
}

/// Turns GOOS values into the names people know.
pub fn platform_names(goos: &[String]) -> Vec<String> {
    goos.iter()
        .map(|g| match g.as_str() {
            "darwin" => "macOS".to_string(),
            "linux" => "Linux".to_string(),
            "windows" => "Windows".to_string(),
            "freebsd" => "FreeBSD".to_string(),
            o => o.to_string(),
        })
        .collect()
}

/// Every driver, in the order they are registered (the file order of the Go code, so lists look the same).
fn registry() -> Vec<Driver> {
    let mut v = Vec::new();
    v.extend(crate::backend::drivers());
    v.extend(crate::bda::drivers());
    v.extend(crate::capture::drivers());
    v.extend(crate::command::drivers());
    v.extend(crate::demo::drivers());
    v.extend(crate::dvb::drivers());
    v.extend(crate::iptv::drivers());
    v.extend(crate::network::drivers());
    v.extend(crate::satip::drivers());
    v.extend(crate::v4l2::drivers());
    v.extend(crate::xtream::drivers());
    v
}

fn rank(d: &Driver) -> i32 {
    if d.planned {
        2
    } else if !d.available {
        1
    } else {
        0
    }
}

/// Lists every kind of tuner, marked for what works on this machine.
pub fn drivers(env: &Env) -> Vec<Driver> {
    let mut out = registry();
    for d in &mut out {
        d.available = !d.planned && (d.platforms.is_empty() || d.platforms.iter().any(|p| p == goos()));
        if d.id == "command" && !env.allow_commands {
            d.available = false;
            d.note = "Runs a program on the server, so it is off until the server is started with WMS_TUNER_COMMANDS=1.".into();
        }
        if !d.available && d.note.is_empty() {
            d.note = format!("Needs {}.", platform_names(&d.platforms).join(" or "));
        }
    }
    out.sort_by_key(rank); // stable
    out
}

/// Makes a source from its settings. Required settings are checked here.
pub fn new_source(driver: &str, mut cfg: Config, env: Env) -> Result<Box<dyn Source>> {
    for d in drivers(&env) {
        if d.id != driver {
            continue;
        }
        if !d.available {
            return Err(Error::msg(format!("{} is not available here: {}", d.name, d.note)));
        }
        for f in &d.fields {
            // A field left empty takes its default, a required one too.
            if cfg.opt(&f.key).trim().is_empty() && !f.default.is_empty() {
                cfg.options.insert(f.key.clone(), f.default.clone());
            }
            if f.required && cfg.opt(&f.key).trim().is_empty() {
                return Err(Error::msg(format!("{}: fill in {}", d.name, f.label)));
            }
        }
        if cfg.name.len() > 200 {
            return Err(Error::msg("the name is too long"));
        }
        crate::settings::check(&d, &cfg)?;
        let build = d.build.ok_or_else(|| Error::msg("unknown kind of tuner"))?;
        return Ok(Box::new(Checked(build(cfg, env)?)));
    }
    Err(Error::msg("unknown kind of tuner"))
}

/// The one way a driver reaches the host, so the rule about encrypted channels holds for every driver,
/// custom commands included: a channel known to be protected is never opened, and raw MPEG-TS always
/// passes the guard.
pub struct Checked(pub Box<dyn Source>);

/// Wraps any source the same way [`new_source`] does.
pub fn checked(s: Box<dyn Source>) -> Box<dyn Source> {
    Box::new(Checked(s))
}

#[async_trait]
impl Source for Checked {
    fn info(&self) -> Info {
        self.0.info()
    }
    async fn channels(&self) -> Result<Vec<Channel>> {
        self.0.channels().await
    }
    async fn scan(&self, opts: ScanOptions, progress: ProgressFn<'_>) -> Result<Vec<Channel>> {
        self.0.scan(opts, progress).await
    }
    async fn open(&self, ch: &Channel) -> Result<Stream> {
        if !ch.encrypted.is_empty() {
            return Err(Error::Encrypted(EncryptedError { channel: ch.name.clone(), why: ch.encrypted.clone() }));
        }
        let mut st = self.0.open(ch).await?;
        if st.guard.is_none()
            && let Some(r) = st.reader.take()
        {
            st = guarded(r);
        }
        Ok(st)
    }
    async fn close(&self) -> Result<()> {
        self.0.close().await
    }
    fn guide_headers(&self) -> Headers {
        self.0.guide_headers()
    }
    async fn check_locator(&self, locator: &str) -> Result<()> {
        self.0.check_locator(locator).await
    }
}

/// Whether scanning with a driver does more than list what it knows.
pub fn scans(driver: &str) -> bool {
    registry().iter().any(|d| d.id == driver && d.scans)
}

/// Settings a driver treats as passwords, never sent back to a browser.
pub fn secret_fields(driver: &str) -> Vec<String> {
    registry().into_iter().filter(|d| d.id == driver).flat_map(|d| d.fields).filter(|f| f.kind == "password").map(|f| f.key).collect()
}

/// The kinds that capture whatever a device on this machine picks up.
pub const CAPTURE_DRIVERS: [&str; 3] = ["avfoundation", "dshow", "v4l2"];

/// A tuner discovered on this network or machine, ready to add.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Found {
    /// The driver to add it with.
    pub driver: String,
    /// What it calls itself.
    pub name: String,
    /// Model, address.
    #[serde(skip_serializing_if = "String::is_empty", default)]
    pub detail: String,
    /// The options to add it with.
    pub options: HashMap<String, String>,
}

/// A finder of tuners: takes the host's environment, says what it found.
pub type Finder = fn(Env) -> Pin<Box<dyn Future<Output = Vec<Found>> + Send>>;

/// Looks for tuners: on the local network and among this machine's tuner cards. Everything is asked
/// together; it takes a couple of seconds. Capture devices (cameras, microphones, screen capture, capture
/// cards) are never part of this: see [`discover_capture`].
pub async fn discover(env: &Env) -> Vec<Found> {
    discover_with(
        env,
        vec![
            |e| Box::pin(crate::network::discover(e)),
            |e| Box::pin(crate::satip::discover(e)),
            |e| Box::pin(crate::dvb::discover(e)),
            |e| Box::pin(crate::bda::discover(e)),
        ],
    )
    .await
}

/// The part of [`discover`] that only needs a network.
pub async fn discover_network(env: &Env) -> Vec<Found> {
    discover_with(env, vec![|e| Box::pin(crate::network::discover(e)), |e| Box::pin(crate::satip::discover(e))]).await
}

/// The part of [`discover`] that looks at this machine's own tuner cards.
pub async fn discover_here(env: &Env) -> Vec<Found> {
    discover_with(env, vec![|e| Box::pin(crate::dvb::discover(e)), |e| Box::pin(crate::bda::discover(e))]).await
}

/// This machine's capture devices, which may be its own camera, microphone or screen. Only for the step an
/// administrator opens on purpose, never for a search.
pub async fn discover_capture(env: &Env) -> Vec<Found> {
    discover_with(env, vec![|e| Box::pin(crate::v4l2::discover(e)), |e| Box::pin(crate::capture::discover(e))]).await
}

/// How long one kind of search may take; the others' answers are kept when one is slow.
pub const FINDER_TIME: Duration = Duration::from_secs(20);
/// The most tuners one kind of search is believed about.
pub const MAX_FOUND_EACH: usize = 64;

/// Runs finders together and gathers what they found, in the order given. What answers on the network
/// isn't to be trusted to parse cleanly: a finder that panics is logged and found nothing.
pub async fn discover_with(env: &Env, finders: Vec<Finder>) -> Vec<Found> {
    let tasks: Vec<_> = finders.into_iter().map(|f| tokio::spawn(tokio::time::timeout(FINDER_TIME, f(env.clone())))).collect();
    let mut out = Vec::new();
    for t in tasks {
        match t.await {
            Ok(Ok(r)) => out.extend(r.into_iter().take(MAX_FOUND_EACH)),
            Ok(Err(_)) => tracing::warn!("a tuner search took too long and was left out"),
            Err(e) => tracing::error!(panic = %e, "tuner discovery crashed"),
        }
    }
    out
}

/// For drivers whose channel list simply is what they know.
pub async fn no_scan(s: &dyn Source, progress: ProgressFn<'_>) -> Result<Vec<Channel>> {
    let ch = s.channels().await;
    if let Ok(c) = &ch {
        progress(Progress { percent: 100, found: c.len() as i64, message: String::new() });
    } else {
        progress(Progress { percent: 100, found: 0, message: String::new() });
    }
    ch
}

/// A source's logo address if it is a web address (http or https), else "".
pub fn web_logo(s: &str) -> String {
    let s = s.trim();
    let l = s.to_ascii_lowercase();
    if l.starts_with("http://") || l.starts_with("https://") { s.to_string() } else { String::new() }
}

/// A channel as the module layer shows it to WittyTV and the tuner pages (the `tv.tuner` contract's channel).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ChannelView {
    /// This module's id for the channel, from 1.
    pub id: i64,
    /// The tuner it belongs to.
    #[serde(rename = "tunerId")]
    pub tuner_id: i64,
    /// The tuner's name as the owner set it (at most 100 characters).
    #[serde(rename = "tunerName")]
    pub tuner_name: String,
    /// The tuner's driver kind, `^[a-z0-9]{1,32}$`.
    pub driver: String,
    /// The tuner (source) the channel belongs to, as a whole number written as a string (`^[0-9]{1,18}$`).
    /// The guide keys on it: it is the tuner's id, not the channel's.
    #[serde(rename = "sourceId")]
    pub source_id: String,
    /// The channel number.
    pub number: String,
    /// The channel name.
    pub name: String,
    /// Its group.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub group: String,
    /// Its call sign.
    #[serde(rename = "callsign", skip_serializing_if = "String::is_empty")]
    pub call_sign: String,
    /// The source's logo address, only if it is http or https.
    #[serde(rename = "logoUrl", skip_serializing_if = "String::is_empty")]
    pub logo_url: String,
    /// High definition.
    #[serde(skip_serializing_if = "is_false")]
    pub hd: bool,
    /// A radio channel.
    #[serde(skip_serializing_if = "is_false")]
    pub radio: bool,
    /// Why it is encrypted ("" = not known to be).
    #[serde(skip_serializing_if = "String::is_empty")]
    pub encrypted: String,
    /// `encrypted`, `clear` or `unknown` (nobody can tell until it is tuned).
    pub security: String,
    /// An ATSC 3.0 broadcast.
    #[serde(skip_serializing_if = "is_false")]
    pub atsc3: bool,
    /// As the source names it.
    #[serde(rename = "videoCodec", skip_serializing_if = "String::is_empty")]
    pub video_codec: String,
    /// As the source names it.
    #[serde(rename = "audioCodec", skip_serializing_if = "String::is_empty")]
    pub audio_codec: String,
    /// Why this channel may not be recorded.
    #[serde(rename = "noRecord", skip_serializing_if = "String::is_empty")]
    pub no_record: String,
    /// MPEG program number.
    #[serde(skip_serializing_if = "is_zero")]
    pub program: i64,
    /// Shown in the guide.
    pub enabled: bool,
    /// The XMLTV channel id.
    #[serde(rename = "epgId", skip_serializing_if = "String::is_empty")]
    pub epg_id: String,
    /// Minutes the playlist moves this channel's guide by (omitted when 0, at most a day either way).
    #[serde(rename = "guideShift", skip_serializing_if = "is_zero")]
    pub guide_shift: i64,
    /// The source keeps this many days of what it showed.
    #[serde(rename = "catchupDays", skip_serializing_if = "is_zero")]
    pub catchup_days: i64,
    /// What the last check or tune found: `ok`, `failing`, or "" for not yet.
    pub health: String,
    /// Words about `health`.
    #[serde(rename = "healthMsg", skip_serializing_if = "String::is_empty")]
    pub health_msg: String,
    /// Channels of the same station known to play clear, best first; only on channels that are encrypted or
    /// would play without sound. Filled in by the module over all its channels, never by a source.
    #[serde(rename = "clearAlternatives", skip_serializing_if = "Vec::is_empty")]
    pub clear_alternatives: Vec<i64>,
}

/// A tuner id as a `sourceId`: a whole number as a string, `^[0-9]{1,18}$` (negative ids count as 0, huge ones are capped at 18 digits).
pub fn source_id_of(id: i64) -> String {
    id.clamp(0, 999_999_999_999_999_999).to_string()
}

/// Cuts text to at most `n` characters.
pub fn clip(s: &str, n: usize) -> String {
    s.chars().take(n).collect()
}

/// Whether a driver id fits `^[a-z0-9]{1,32}$`.
pub fn is_driver_kind(s: &str) -> bool {
    (1..=32).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
}

impl ChannelView {
    /// `encrypted`, `clear` or `unknown` for a source's channel: the source's own word if it gave one.
    pub fn security_of(ch: &Channel) -> &'static str {
        if !ch.encrypted.is_empty() {
            "encrypted"
        } else if ch.checked {
            "clear"
        } else {
            "unknown"
        }
    }

    /// The view of a source's channel, as stored under `id` for the tuner `tuner_id` (named `tuner_name`, of `driver`).
    pub fn from_channel(id: i64, tuner_id: i64, tuner_name: &str, driver: &str, enabled: bool, ch: &Channel) -> Self {
        ChannelView {
            id,
            tuner_id,
            tuner_name: clip(tuner_name, 100),
            driver: if is_driver_kind(driver) { driver.to_string() } else { "unknown".into() },
            source_id: source_id_of(tuner_id),
            number: ch.number.clone(),
            name: ch.name.clone(),
            group: ch.group.clone(),
            call_sign: ch.call_sign.clone(),
            logo_url: web_logo(&ch.logo),
            hd: ch.hd,
            radio: ch.radio,
            encrypted: ch.encrypted.clone(),
            security: Self::security_of(ch).to_string(),
            atsc3: ch.atsc3,
            video_codec: ch.video_codec.clone(),
            audio_codec: ch.audio_codec.clone(),
            no_record: ch.no_record.clone(),
            program: ch.program,
            enabled,
            epg_id: ch.epg_id.clone(),
            guide_shift: ch.guide_shift.clamp(-1440, 1440),
            catchup_days: ch.catchup_days,
            health: String::new(),
            health_msg: String::new(),
            clear_alternatives: Vec::new(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn source_ids_are_the_tuners_whole_numbers() {
        let ch = Channel { id: "tvg-abc".into(), logo: "ftp://x".into(), guide_shift: 5000, ..Channel::default() };
        for tid in [0, 1, 42, i64::MAX, -5] {
            let v = ChannelView::from_channel(9, tid, "Antenna", "dvb", true, &ch);
            let ok = !v.source_id.is_empty() && v.source_id.len() <= 18 && v.source_id.bytes().all(|b| b.is_ascii_digit());
            assert!(ok, "{}", v.source_id);
            assert_eq!(v.logo_url, "");
            assert_eq!(v.guide_shift, 1440);
        }
        let v = ChannelView::from_channel(7, 3, &"x".repeat(300), "Bad Kind", true, &ch);
        assert_eq!((v.source_id.as_str(), v.id, v.tuner_name.len(), v.driver.as_str()), ("3", 7, 100, "unknown"));
        assert_eq!(web_logo(" https://x/y.png "), "https://x/y.png");
        let json = serde_json::to_value(ChannelView::from_channel(1, 1, "A", "dvb", true, &Channel::default())).unwrap();
        assert!(json.get("guideShift").is_none());
    }

    #[test]
    fn encrypted_words_are_the_same_everywhere() {
        let e = Error::Encrypted(EncryptedError { channel: "Chan".into(), why: "it says so".into() });
        let m = e.to_string();
        assert!(m.starts_with("Chan: Encrypted: can't be played here. The broadcaster protects this channel (it says so)."), "{m}");
        assert!(m.ends_with("Nothing is wrong with your setup."));
        assert!(
            crate::error::is_encrypted(&e) && crate::error::is_encrypted(&Error::Scrambled) && !crate::error::is_encrypted(&Error::Busy)
        );
        let r = crate::error::refusal_message("X", Error::Scrambled);
        assert!(matches!(r, Error::Encrypted(ref e) if e.why == crate::error::SCRAMBLED_REASON && e.channel == "X"));
        assert!(Error::Encrypted(EncryptedError { channel: String::new(), why: String::new() }).to_string().starts_with("This channel: "));
    }

    #[test]
    fn drivers_are_ranked_and_the_command_is_off_by_default() {
        let list = drivers(&Env::default());
        let rank_of = |d: &Driver| {
            if d.planned {
                2
            } else if !d.available {
                1
            } else {
                0
            }
        };
        assert!(list.windows(2).all(|w| rank_of(&w[0]) <= rank_of(&w[1])));
        let cmd = list.iter().find(|d| d.id == "command").unwrap();
        assert!(!cmd.available && cmd.note.contains("WMS_TUNER_COMMANDS=1"));
        assert!(new_source("nope", Config::default(), Env::default()).is_err());
        assert!(new_source("bda", Config::default(), Env::default()).is_ok() == cfg!(windows));
        assert_eq!(platform_names(&["darwin".into(), "windows".into()]).join(" or "), "macOS or Windows");
    }

    #[tokio::test]
    async fn discovery_survives_a_finder_that_panics() {
        let found = discover_with(
            &Env::default(),
            vec![|_| Box::pin(async { panic!("garbage on the network") }), |_| {
                Box::pin(async { vec![Found { driver: "d".into(), name: "n".into(), ..Found::default() }] })
            }],
        )
        .await;
        assert_eq!(found.len(), 1);
    }
}
