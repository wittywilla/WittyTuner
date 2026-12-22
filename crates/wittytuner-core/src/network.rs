// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 WittyWilla and contributors

//! Network tuners: boxes on the home network with an HTTP interface, in the style of HDHomeRun devices.
//! The interface is documented by the maker: discover.json, lineup.json, lineup_status.json, lineup.post
//! and MPEG-TS over HTTP. Devices are found by the UDP discovery protocol on port 65001 and, for devices
//! that emulate one, SSDP.

use std::collections::{BTreeSet, HashMap};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use futures_util::StreamExt;
use serde::Deserialize;
use tokio::net::UdpSocket;
use tokio::time::Instant;

use crate::error::{EncryptedError, Error, Result};
use crate::tuner::{Channel, Config, Driver, Env, Field, Found, Info, Progress, ProgressFn, ScanOptions, Source, Stream, guarded};

#[cfg(test)]
mod tests;
#[cfg(test)]
pub(crate) mod testserver;

/// The model name the built-in demo tuner gives itself.
const DEMO_MODEL: &str = "WITTYDEMO";

/// The drivers this module registers.
pub fn drivers() -> Vec<Driver> {
    vec![
        Driver::new(
            "network",
            "Network tuner (HDHomeRun-style)",
            "mock",
            "Antenna or cable boxes on your network that stream over HTTP. Usually found by themselves.",
            vec![
                Field::new("address", "Address", "text").required().help(
                    "The device's address, such as 192.168.1.50 or hdhomerun.local. The HDHomeRun app or your router's list of devices shows it.",
                ),
                Field::new("source", "Signal", "select").options(&["Antenna", "Cable"]).default_value("Antenna").help("Which signal a channel scan looks at."),
            ],
            |c, e| {
                let base = device_base(c.opt("address"))?;
                Ok(Box::new(NetTuner::new(c, e, base)))
            },
        )
        .scanning(),
    ]
}

/// Turns what someone typed into `http://host[:port]` (or https).
pub fn device_base(addr: &str) -> Result<String> {
    let mut addr = addr.trim().trim_end_matches('/').to_string();
    if addr.is_empty() {
        return Err(Error::msg("fill in the device's address"));
    }
    if !addr.contains("://") {
        addr = format!("http://{addr}");
    }
    match url::Url::parse(&addr) {
        Ok(u) if u.host_str().is_some() && matches!(u.scheme(), "http" | "https") => {
            let host = u.host_str().unwrap_or_default();
            let port = u.port().map(|p| format!(":{p}")).unwrap_or_default();
            Ok(format!("{}://{host}{port}", u.scheme()))
        }
        _ => Err(Error::msg("that is not a device address")),
    }
}

/// The first of these that isn't empty (or "").
pub(crate) fn first_non_empty<'a>(v: &[&'a str]) -> &'a str {
    v.iter().copied().find(|s| !s.is_empty()).unwrap_or("")
}

/// An HTTP client's error without the address it quotes (a stream's address can hold a login) and
/// without the wrapping: the cause at the bottom of it.
pub(crate) fn http_err(e: &reqwest::Error) -> String {
    let mut cur: &(dyn std::error::Error + 'static) = e;
    let mut depth = 0;
    while let Some(s) = cur.source() {
        cur = s;
        depth += 1;
    }
    if depth > 0 {
        return cur.to_string();
    }
    match e.url() {
        Some(u) => e.to_string().replace(u.as_str(), "").replace(" for url ()", ""),
        None => e.to_string(),
    }
}

#[derive(Debug, Clone, Default, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub(crate) struct DiscoverJson {
    #[serde(rename = "FriendlyName")]
    pub friendly_name: String,
    #[serde(rename = "ModelNumber")]
    pub model_number: String,
    #[serde(rename = "DeviceID")]
    pub device_id: String,
    #[serde(rename = "BaseURL")]
    pub base_url: String,
    #[serde(rename = "LineupURL")]
    pub lineup_url: String,
    #[serde(rename = "TunerCount")]
    pub tuner_count: i64,
    #[serde(rename = "FirmwareVersion")]
    pub firmware: String,
    #[serde(rename = "Legacy")]
    pub legacy: i64,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct LineupEntry {
    #[serde(rename = "GuideNumber")]
    guide_number: String,
    #[serde(rename = "GuideName")]
    guide_name: String,
    /// Comma-separated: "drm" is copy protection.
    #[serde(rename = "Tags")]
    tags: String,
    #[serde(rename = "URL")]
    url: String,
    // Not in the maker's published guide, but sent by devices in use.
    #[serde(rename = "VideoCodec")]
    video_codec: String,
    #[serde(rename = "AudioCodec")]
    audio_codec: String,
    #[serde(rename = "HD")]
    hd: i64,
    #[serde(rename = "DRM")]
    drm: i64,
}

impl LineupEntry {
    /// The published marking is a tag, and some firmware sends a field.
    fn protected(&self) -> bool {
        self.drm != 0 || self.tags.split(',').any(|t| t.trim().eq_ignore_ascii_case("drm"))
    }
    /// These devices name the codecs of a channel, and only ATSC 3.0 uses these.
    fn atsc3(&self) -> bool {
        self.video_codec.eq_ignore_ascii_case("hevc")
            || self.audio_codec.eq_ignore_ascii_case("ac4")
            || self.audio_codec.eq_ignore_ascii_case("ac-4")
    }
}

/// GETs a JSON document (at most 16 MiB).
pub(crate) fn drop_nulls(v: &mut serde_json::Value) {
    match v {
        serde_json::Value::Object(o) => {
            o.retain(|_, x| !x.is_null());
            o.values_mut().for_each(drop_nulls);
        }
        serde_json::Value::Array(a) => a.iter_mut().for_each(drop_nulls),
        _ => {}
    }
}

async fn get_json<T: serde::de::DeserializeOwned>(client: &reqwest::Client, addr: &str) -> Result<T> {
    let res = client.get(addr).send().await.map_err(|e| Error::msg(http_err(&e)))?;
    if !res.status().is_success() {
        return Err(Error::msg(format!("the device answered {}", status_line(res.status()))));
    }
    let mut body = Vec::new();
    let mut s = res.bytes_stream();
    while let Some(chunk) = s.next().await {
        let c = chunk.map_err(|e| Error::msg(http_err(&e)))?;
        body.extend_from_slice(&c);
        if body.len() > 16 << 20 {
            body.truncate(16 << 20);
            break;
        }
    }
    // Like Go's decoder, what follows the first document is not read.
    match serde_json::Deserializer::from_slice(&body).into_iter::<serde_json::Value>().next() {
        // A `null` field means the same as a field that isn't there.
        Some(Ok(mut v)) => {
            drop_nulls(&mut v);
            serde_json::from_value(v).map_err(Error::msg)
        }
        Some(Err(e)) => Err(Error::msg(e)),
        None => Err(Error::msg("EOF")),
    }
}

/// "200 OK", as Go writes a status.
pub(crate) fn status_line(s: reqwest::StatusCode) -> String {
    format!("{} {}", s.as_u16(), s.canonical_reason().unwrap_or("")).trim_end().to_string()
}

/// How long a scan waits between asking the device how far it is, in milliseconds.
static SCAN_POLL_MS: AtomicU64 = AtomicU64::new(2000);

/// Sets how long a scan waits between asking the device how far it is (tests make it short).
pub fn set_scan_poll(d: Duration) {
    SCAN_POLL_MS.store(d.as_millis() as u64, Ordering::Relaxed);
}

/// One configured network tuner.
pub struct NetTuner {
    cfg: Config,
    env: Env,
    base: String,
    /// What the device said about itself; streams opened together may both fill it in.
    dev: Mutex<DiscoverJson>,
}

impl NetTuner {
    /// A tuner at `base` (see [`device_base`]).
    pub fn new(cfg: Config, env: Env, base: String) -> Self {
        NetTuner { cfg, env, base, dev: Mutex::new(DiscoverJson::default()) }
    }

    fn dev(&self) -> DiscoverJson {
        self.dev.lock().unwrap_or_else(|p| p.into_inner()).clone()
    }

    async fn discover(&self) -> Result<()> {
        {
            let d = self.dev.lock().unwrap_or_else(|p| p.into_inner());
            if !d.device_id.is_empty() || !d.model_number.is_empty() {
                return Ok(());
            }
        }
        let d: DiscoverJson = get_json(&self.env.http, &format!("{}/discover.json", self.base))
            .await
            .map_err(|e| Error::msg(format!("no tuner answered at {}: {e}", self.base)))?;
        tracing::info!(topic = "tuner", model = %d.model_number, firmware = %d.firmware, tuners = d.tuner_count, legacy = d.legacy, "network tuner");
        *self.dev.lock().unwrap_or_else(|p| p.into_inner()) = d;
        Ok(())
    }

    /// The address from the lineup, but always on the device's own host, the one it was added by: a
    /// lineup is data from the network, not a reason to go elsewhere. A device may name itself in its
    /// lineup differently from how it was added (current firmware writes http://hdhr-<id>.local:5004/...,
    /// older firmware its IP address, and either can be added by the other): that's the same device, so
    /// its port and path are kept and the host is the known one. A lineup naming some other machine is
    /// refused.
    async fn stream_url(&self, ch: &Channel) -> Result<String> {
        let base = url::Url::parse(&self.base).map_err(Error::msg)?;
        let base_host = base.host_str().unwrap_or_default().to_string();
        let u = match url::Url::parse(&ch.locator) {
            Ok(u) if u.host_str().is_some() => u,
            _ => return Ok(format!("http://{}/auto/v{}", join_host_port(&base_host, "5004"), path_escape(&ch.number))),
        };
        let other = || Error::msg("the device's channel list points at another address");
        if !matches!(u.scheme(), "http" | "https") || !u.username().is_empty() || u.password().is_some() {
            return Err(other());
        }
        let mut u = u;
        let host = u.host_str().unwrap_or_default().to_string();
        if !host.eq_ignore_ascii_case(&base_host) {
            if self.discover().await.is_err() || !self.own_name(&host) {
                return Err(other());
            }
            let port = match u.port() {
                Some(p) => p.to_string(),
                None => if u.scheme() == "https" { "443" } else { "80" }.to_string(),
            };
            // Host and port are replaced together, as one authority.
            let authority = join_host_port(&base_host, &port);
            let rest = &u[url::Position::BeforePath..];
            u = url::Url::parse(&format!("{}://{authority}{rest}", u.scheme())).map_err(Error::msg)?;
        }
        Ok(u.to_string())
    }

    /// A name the device gives itself, in its discover.json (BaseURL, LineupURL) or by the maker's naming
    /// (hdhr-<device id>.local, <device id>.local, hdhomerun.local).
    fn own_name(&self, host: &str) -> bool {
        let dev = self.dev();
        let host = host.trim_end_matches('.').to_lowercase();
        if host.is_empty() {
            return false;
        }
        for a in [&dev.base_url, &dev.lineup_url] {
            if let Ok(u) = url::Url::parse(a)
                && let Some(h) = u.host_str()
                && h.eq_ignore_ascii_case(&host)
            {
                return true;
            }
        }
        let id = dev.device_id.trim().to_lowercase();
        host == "hdhomerun.local" || (!id.is_empty() && (host == format!("hdhr-{id}.local") || host == format!("{id}.local")))
    }
}

/// `host:port`, with an IPv6 host in brackets.
fn join_host_port(host: &str, port: &str) -> String {
    let h = host.trim_start_matches('[').trim_end_matches(']');
    if h.contains(':') { format!("[{h}]:{port}") } else { format!("{h}:{port}") }
}

/// Go's url.PathEscape.
fn path_escape(s: &str) -> String {
    const SET: &percent_encoding::AsciiSet = &percent_encoding::NON_ALPHANUMERIC
        .remove(b'-')
        .remove(b'_')
        .remove(b'.')
        .remove(b'~')
        .remove(b'$')
        .remove(b'&')
        .remove(b'+')
        .remove(b'=')
        .remove(b':')
        .remove(b'@');
    percent_encoding::utf8_percent_encode(s, SET).to_string()
}

#[async_trait]
impl Source for NetTuner {
    fn info(&self) -> Info {
        let d = self.dev();
        let mut i = Info {
            driver: "network".into(),
            name: self.cfg.name.clone(),
            max_streams: d.tuner_count,
            detail: self.base.clone(),
            guide_url: String::new(),
        };
        if !d.model_number.is_empty() {
            i.detail = format!("{} {} at {}", d.friendly_name, d.model_number, self.base).trim().to_string();
        }
        i
    }

    async fn channels(&self) -> Result<Vec<Channel>> {
        self.discover().await?;
        let d = self.dev();
        if d.legacy != 0 {
            return Err(Error::msg(format!(
                "{} is an older model that its maker calls legacy: it has no channel list or streams over HTTP, which is how WittyTuner uses network tuners, so it can't be used here yet",
                first_non_empty(&[&d.model_number, "this device"])
            )));
        }
        let lineup: Vec<LineupEntry> = get_json(&self.env.http, &format!("{}/lineup.json", self.base))
            .await
            .map_err(|e| Error::msg(format!("the channel list could not be read: {e}")))?;
        let mut out = Vec::with_capacity(lineup.len());
        for l in lineup {
            if l.guide_number.is_empty() {
                continue;
            }
            let mut c = Channel {
                id: l.guide_number.clone(),
                number: l.guide_number.clone(),
                name: first_non_empty(&[&l.guide_name, &l.guide_number]).to_string(),
                locator: l.url.clone(),
                hd: l.hd != 0,
                checked: true,
                atsc3: l.atsc3(),
                video_codec: l.video_codec.clone(),
                audio_codec: l.audio_codec.clone(),
                ..Default::default()
            };
            if l.protected() {
                c.encrypted = "the device marks it as copy protected".into();
            }
            out.push(c);
        }
        Ok(out)
    }

    /// Asks the device to look for channels, and follows its progress.
    async fn scan(&self, opts: ScanOptions, progress: ProgressFn<'_>) -> Result<Vec<Channel>> {
        self.discover().await?;
        let source = first_non_empty(&[&opts.source, self.cfg.opt("source"), "Antenna"]).to_string();
        if source != "Antenna" && source != "Cable" {
            return Err(Error::msg("the signal is Antenna or Cable"));
        }
        let res = self
            .env
            .http
            .post(format!("{}/lineup.post?scan=start&source={source}", self.base))
            .send()
            .await
            .map_err(|e| Error::msg(format!("the scan could not start: {}", http_err(&e))))?;
        if res.status().as_u16() >= 400 {
            return Err(Error::msg(format!("the device refused the scan: {} (it may be busy)", status_line(res.status()))));
        }
        drop(res);
        #[derive(Deserialize, Default)]
        #[serde(default)]
        struct Status {
            #[serde(rename = "ScanInProgress")]
            scan_in_progress: i64,
            #[serde(rename = "Progress")]
            progress: i64,
            #[serde(rename = "Found")]
            found: i64,
        }
        // A device that never says it is done is not waited for without end.
        let until = tokio::time::Instant::now() + SCAN_WAIT;
        loop {
            if tokio::time::Instant::now() >= until {
                return Err(Error::msg("the device's scan did not finish in time"));
            }
            let st: Status = get_json(&self.env.http, &format!("{}/lineup_status.json", self.base)).await?;
            if st.scan_in_progress != 0 {
                progress(Progress { percent: st.progress.clamp(0, 100), found: st.found.max(0), message: String::new() });
            }
            if st.scan_in_progress == 0 {
                // A device says nothing of progress once it's done: it's done.
                let ch = self.channels().await;
                if let Ok(c) = &ch {
                    progress(Progress { percent: 100, found: c.len() as i64, message: String::new() });
                }
                return ch;
            }
            tokio::time::sleep(Duration::from_millis(SCAN_POLL_MS.load(Ordering::Relaxed))).await;
        }
    }

    async fn open(&self, ch: &Channel) -> Result<Stream> {
        if !ch.encrypted.is_empty() {
            return Err(Error::Encrypted(EncryptedError { channel: ch.name.clone(), why: ch.encrypted.clone() }));
        }
        let addr = self.stream_url(ch).await?;
        let res =
            self.env.stream.get(&addr).send().await.map_err(|e| Error::msg(format!("the tuner could not be reached: {}", http_err(&e))))?;
        if res.status().as_u16() != 200 {
            let status = res.status();
            // The device explains itself in a header, as its maker's guide lists.
            let code = res.headers().get("X-HDHomeRun-Error").and_then(|v| v.to_str().ok()).unwrap_or("").to_string();
            let num = code.split(' ').next().unwrap_or("").to_string();
            // What the device said goes in the log as it said it: these lines are what a report needs.
            let d = self.dev();
            tracing::info!(topic = "tuner", channel = %ch.number, status = %status_line(status), device_error = %code, model = %d.model_number, firmware = %d.firmware, "the network tuner refused a channel");
            drop(res);
            match num.as_str() {
                "811" => {
                    return Err(Error::Encrypted(EncryptedError {
                        channel: ch.name.clone(),
                        why: "the device says it needs copy protection".into(),
                    }));
                }
                "803" | "804" | "805" | "809" => return Err(Error::Busy),
                "801" => return Err(Error::msg("the device no longer has this channel: scan again")),
                "806" => return Err(Error::msg("the tuner could not tune this channel: the signal may be too weak")),
                "807" => return Err(Error::msg("the tuner found no picture on this channel: the signal may be too weak")),
                _ => {}
            }
            if status.as_u16() == 503 {
                return Err(Error::Busy);
            }
            return Err(Error::msg(format!("the tuner answered {} {code}", status_line(status))));
        }
        let body = res.bytes_stream().map(|r| r.map_err(std::io::Error::other));
        Ok(guarded(Box::pin(body)))
    }

    async fn check_locator(&self, locator: &str) -> Result<()> {
        // It may ask the device what it calls itself, which takes a moment at most.
        let ch = Channel { locator: locator.to_string(), ..Default::default() };
        match tokio::time::timeout(Duration::from_secs(5), self.stream_url(&ch)).await {
            Ok(r) => r.map(|_| ()),
            Err(_) => Err(Error::msg("the device did not answer in time")),
        }
    }
}

// --------------------------------------------------------------------------
// Discovery
// --------------------------------------------------------------------------

/// How long a device's own scan is followed.
const SCAN_WAIT: Duration = Duration::from_secs(20 * 60);

const HDHR_PORT: u16 = 65001;
pub(crate) const HDHR_DISCOVER_REQ: u16 = 0x0002;
pub(crate) const HDHR_DISCOVER_RES: u16 = 0x0003;
pub(crate) const HDHR_TAG_TYPE: u8 = 0x01;
pub(crate) const HDHR_TAG_ID: u8 = 0x02;
pub(crate) const HDHR_TAG_TUNERS: u8 = 0x10;
pub(crate) const HDHR_TAG_BASE_URL: u8 = 0x2a;
pub(crate) const HDHR_TYPE_TUNER: u32 = 0x0000_0001;

/// CRC-32 (IEEE), as the discovery packets use.
fn crc32_ieee(b: &[u8]) -> u32 {
    const TABLE: [u32; 256] = {
        let mut t = [0u32; 256];
        let mut i = 0;
        while i < 256 {
            let mut c = i as u32;
            let mut k = 0;
            while k < 8 {
                c = if c & 1 != 0 { 0xedb8_8320 ^ (c >> 1) } else { c >> 1 };
                k += 1;
            }
            t[i] = c;
            i += 1;
        }
        t
    };
    let mut c = !0u32;
    for &x in b {
        c = TABLE[((c ^ x as u32) & 0xff) as usize] ^ (c >> 8);
    }
    !c
}

/// Frames a discovery packet: type, length, tags, little-endian CRC.
pub(crate) fn hdhr_packet(typ: u16, tags: &[u8]) -> Vec<u8> {
    let mut b = Vec::with_capacity(8 + tags.len());
    b.extend_from_slice(&typ.to_be_bytes());
    b.extend_from_slice(&(tags.len() as u16).to_be_bytes());
    b.extend_from_slice(tags);
    let crc = crc32_ieee(&b);
    b.extend_from_slice(&crc.to_le_bytes());
    b
}

/// The packet that asks every tuner on the network to answer.
pub(crate) fn hdhr_discover_request() -> Vec<u8> {
    let mut tags = vec![HDHR_TAG_TYPE, 4];
    tags.extend_from_slice(&HDHR_TYPE_TUNER.to_be_bytes());
    tags.extend_from_slice(&[HDHR_TAG_ID, 4, 0xff, 0xff, 0xff, 0xff]);
    hdhr_packet(HDHR_DISCOVER_REQ, &tags)
}

/// What a device says in answer to the search.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct HdhrReply {
    pub id: u32,
    pub tuners: i64,
    pub base_url: String,
}

/// Reads an answer to the search; `None` when it is damaged or not an answer.
pub(crate) fn parse_hdhr_reply(b: &[u8]) -> Option<HdhrReply> {
    if b.len() < 8 || u16::from_be_bytes([b[0], b[1]]) != HDHR_DISCOVER_RES {
        return None;
    }
    let n = u16::from_be_bytes([b[2], b[3]]) as usize;
    if 4 + n + 4 > b.len() || u32::from_le_bytes([b[4 + n], b[5 + n], b[6 + n], b[7 + n]]) != crc32_ieee(&b[..4 + n]) {
        return None;
    }
    let mut r = HdhrReply::default();
    let mut tags = &b[4..4 + n];
    while tags.len() >= 2 {
        let tag = tags[0];
        let mut l = tags[1] as usize;
        let mut i = 2;
        if l & 0x80 != 0 {
            if tags.len() < 3 {
                return None;
            }
            l = (l & 0x7f) | ((tags[2] as usize) << 7);
            i = 3;
        }
        if i + l > tags.len() {
            return None;
        }
        let v = &tags[i..i + l];
        match tag {
            HDHR_TAG_ID if l == 4 => r.id = u32::from_be_bytes([v[0], v[1], v[2], v[3]]),
            HDHR_TAG_TUNERS if l == 1 => r.tuners = v[0] as i64,
            HDHR_TAG_BASE_URL => r.base_url = String::from_utf8_lossy(v).into_owned(),
            _ => {}
        }
        tags = &tags[i + l..];
    }
    (r.id != 0).then_some(r)
}

/// Keeps discovery to the local network: a reply cannot send the server off to the internet, or to where
/// a cloud host answers about itself.
pub(crate) fn lan_host(host: &str) -> bool {
    let Ok(ip) = host.parse::<IpAddr>() else { return false };
    let ip = ip.to_canonical();
    let local = match ip {
        IpAddr::V4(a) => a.is_private() || a.is_loopback() || a.is_link_local(),
        IpAddr::V6(a) => a.is_unique_local() || a.is_loopback() || a.is_unicast_link_local(),
    };
    local && !ip.is_unspecified() && !is_cloud_metadata(ip)
}

/// Addresses a cloud host answers questions about itself on. No tuner lives there.
fn is_cloud_metadata(ip: IpAddr) -> bool {
    matches!(ip, IpAddr::V4(a) if a == Ipv4Addr::new(169, 254, 169, 254) || a == Ipv4Addr::new(100, 100, 100, 200))
        || matches!(ip, IpAddr::V6(a) if a == "fd00:ec2::254".parse::<std::net::Ipv6Addr>().unwrap_or(std::net::Ipv6Addr::UNSPECIFIED))
}

/// Reads the address in an answer to a search. Anyone on the network can answer, and name anything, so it
/// must be the machine that answered, by its address: otherwise a device could send this server off to
/// fetch addresses elsewhere.
pub(crate) fn discovered_at(loc: &str, from: SocketAddr) -> Option<url::Url> {
    let u = url::Url::parse(loc).ok()?;
    if u.scheme() != "http" || !u.username().is_empty() || u.password().is_some() {
        return None;
    }
    let host: IpAddr = match u.host()? {
        url::Host::Ipv4(a) => IpAddr::V4(a),
        url::Host::Ipv6(a) => IpAddr::V6(a),
        url::Host::Domain(_) => return None,
    };
    if host.to_canonical() != from.ip().to_canonical() || !lan_host(&host.to_string()) {
        return None;
    }
    Some(u)
}

/// A client that doesn't follow redirects: a device may name itself and nothing else.
pub(crate) fn no_redirect_client(timeout: Duration) -> reqwest::Client {
    crate::tls::install();
    reqwest::Client::builder().redirect(reqwest::redirect::Policy::none()).timeout(timeout).build().unwrap_or_default()
}

pub(crate) async fn discover_device(client: &reqwest::Client, host: &str) -> Result<DiscoverJson> {
    get_json(client, &format!("http://{host}/discover.json")).await
}

/// Where discovery asks and listens. The defaults are the maker's; tests point them at a device of their
/// own.
#[derive(Debug, Clone)]
pub struct DiscoverOptions {
    /// The UDP port the search is sent to (the maker's is 65001).
    pub port: u16,
    /// Where the search is sent: every broadcast address and this machine. `None` = those.
    pub targets: Option<Vec<IpAddr>>,
    /// Names the maker's devices answer to by multicast DNS: asked by name, the question goes through the
    /// system's own resolver, which a firewall that stops the UDP search's answers lets through.
    pub names: Vec<String>,
    /// Where the search's own socket listens. Tests keep it on this machine, so a firewall never stops
    /// to ask about a test program.
    pub listen: SocketAddr,
    /// Also ask by SSDP, which devices that emulate one answer.
    pub ssdp: bool,
}

impl Default for DiscoverOptions {
    fn default() -> Self {
        DiscoverOptions {
            port: HDHR_PORT,
            targets: None,
            names: vec!["hdhomerun.local".into()],
            listen: SocketAddr::from(([0, 0, 0, 0], 0)),
            ssdp: true,
        }
    }
}

/// Looks for network tuners on this network and machine.
pub async fn discover(env: Env) -> Vec<Found> {
    discover_with_options(&env, &DiscoverOptions::default()).await
}

/// [`discover`] with its places set.
pub async fn discover_with_options(env: &Env, opts: &DiscoverOptions) -> Vec<Found> {
    let udp = async {
        let mut hosts = Vec::new();
        let conn = match UdpSocket::bind(opts.listen).await {
            Ok(c) => c,
            Err(e) => {
                tracing::info!(topic = "tuner", err = %e, "the network tuner search couldn't start");
                return hosts;
            }
        };
        let _ = conn.set_broadcast(true);
        let req = hdhr_discover_request();
        // This machine too: a tuner emulated here (the demo tuner) doesn't hear a broadcast.
        let targets = match &opts.targets {
            Some(t) => t.clone(),
            None => {
                let mut t = broadcast_addrs();
                t.push(IpAddr::V4(Ipv4Addr::LOCALHOST));
                t
            }
        };
        for dst in targets {
            let _ = conn.send_to(&req, SocketAddr::new(dst, opts.port)).await;
        }
        let deadline = Instant::now() + Duration::from_millis(1500);
        let mut buf = [0u8; 2048];
        // Windows reports an earlier packet nobody took as an error on the next read, which says nothing about
        // the answers still to come.
        let mut faults = 0;
        loop {
            let (n, from) = match tokio::time::timeout_at(deadline, conn.recv_from(&mut buf)).await {
                Ok(Ok(got)) => got,
                Ok(Err(_)) if faults < 64 => {
                    faults += 1;
                    continue;
                }
                _ => break,
            };
            if let Some(rep) = parse_hdhr_reply(&buf[..n])
                && lan_host(&from.ip().to_string())
            {
                hosts.push(reply_host(&rep, from));
            }
        }
        hosts
    };
    let ssdp = async {
        if !opts.ssdp {
            return Vec::new();
        }
        ssdp_search("urn:schemas-upnp-org:device:MediaServer:1", Duration::from_millis(1500), opts.listen)
            .await
            .into_iter()
            .filter_map(|loc| url::Url::parse(&loc).ok().and_then(|u| u.host_str().map(|h| (h.to_string(), u.port()))))
            .map(|(h, p)| match p {
                Some(p) => join_host_port(&h, &p.to_string()),
                None => h,
            })
            .collect()
    };
    let names = async {
        let mut hosts = Vec::new();
        for name in &opts.names {
            if let Ok(Ok(addrs)) = tokio::time::timeout(Duration::from_millis(1500), tokio::net::lookup_host((name.as_str(), 0))).await {
                for a in addrs {
                    if a.ip().is_ipv4() && lan_host(&a.ip().to_string()) {
                        hosts.push(a.ip().to_string());
                    }
                }
            }
        }
        hosts
    };
    let (a, b, c) = tokio::join!(udp, ssdp, names);
    let hosts: BTreeSet<String> = a.into_iter().chain(b).chain(c).collect();
    probe_devices(env, hosts.into_iter().collect()).await
}

/// How many devices that answered the search are asked for their discover.json at a time. One after
/// another, a few that answer the search but never the question (a TV, a NAS that speaks SSDP) used up the
/// whole search before a tuner was asked.
pub(crate) const PROBE_AT_ONCE: usize = 8;

/// The most devices one search takes from the network: what answers isn't to be trusted to stop.
pub(crate) const MAX_SEARCH_ANSWERS: usize = 64;

/// Asks each host for its discover.json, a few at a time, and lists the tuners in the hosts' order.
pub(crate) async fn probe_devices(_env: &Env, mut hosts: Vec<String>) -> Vec<Found> {
    hosts.truncate(MAX_SEARCH_ANSWERS);
    let client = no_redirect_client(Duration::from_secs(2));
    let slots = std::sync::Arc::new(tokio::sync::Semaphore::new(PROBE_AT_ONCE));
    let probes = hosts.iter().map(|h| {
        let (client, slots, h) = (client.clone(), slots.clone(), h.clone());
        async move {
            let Ok(_permit) = slots.acquire().await else { return Err(Error::msg("cancelled")) };
            tokio::time::timeout(Duration::from_secs(2), discover_device(&client, &h))
                .await
                .unwrap_or_else(|_| Err(Error::msg("timed out")))
        }
    });
    let results = futures_util::future::join_all(probes).await;
    let mut out = Vec::new();
    let mut seen = std::collections::HashSet::new(); // one device found two ways is one device
    for (h, r) in hosts.iter().zip(results) {
        let d = match r {
            Ok(d) if !(d.device_id.is_empty() && d.model_number.is_empty()) => d,
            Ok(_) => continue,
            Err(e) => {
                tracing::info!(topic = "tuner", err = %e, "a network tuner answered the search, but not its discover.json");
                continue;
            }
        };
        if !d.device_id.is_empty() && !seen.insert(d.device_id.clone()) {
            continue;
        }
        if d.model_number == DEMO_MODEL {
            if let Some((_, port)) = h.rsplit_once(':') {
                out.push(Found {
                    driver: "demo".into(),
                    name: "Demo tuner (built in)".into(),
                    detail: format!("Pretend channels made on this server, {} tuners", d.tuner_count),
                    options: HashMap::from([("port".to_string(), port.to_string())]),
                });
            }
            continue;
        }
        tracing::info!(topic = "tuner", model = %d.model_number, firmware = %d.firmware, tuners = d.tuner_count, at = %h, "network tuner found");
        out.push(Found {
            driver: "network".into(),
            name: first_non_empty(&[&d.friendly_name, "Network tuner"]).to_string(),
            detail: format!("{}, {} tuners, {h}", d.model_number, d.tuner_count),
            options: HashMap::from([("address".to_string(), h.clone())]),
        });
    }
    out
}

/// Where to ask a device that answered discovery: its own address, with the port its base URL names when
/// that URL is the same machine (a device emulated on another port). An answer can't send the question
/// anywhere else.
pub(crate) fn reply_host(r: &HdhrReply, from: SocketAddr) -> String {
    let ip = from.ip().to_string();
    if r.base_url.is_empty() {
        return ip;
    }
    let Ok(u) = url::Url::parse(&r.base_url) else { return ip };
    if u.scheme() != "http" || !u.username().is_empty() || u.password().is_some() {
        return ip;
    }
    let host = match u.host() {
        Some(url::Host::Ipv4(a)) => IpAddr::V4(a),
        Some(url::Host::Ipv6(a)) => IpAddr::V6(a),
        _ => return ip,
    };
    if host.to_canonical() != from.ip().to_canonical() {
        return ip;
    }
    match u.port() {
        Some(p) if p != 80 => join_host_port(&ip, &p.to_string()),
        _ => ip,
    }
}

/// Every address a broadcast to the local networks goes to.
pub(crate) fn broadcast_addrs() -> Vec<IpAddr> {
    let mut out = vec![IpAddr::V4(Ipv4Addr::BROADCAST)];
    let Ok(ifs) = if_addrs::get_if_addrs() else { return out };
    for i in ifs {
        if !i.is_oper_up() {
            continue;
        }
        if let if_addrs::IfAddr::V4(a) = &i.addr {
            let b = a.broadcast.unwrap_or_else(|| Ipv4Addr::from(u32::from(a.ip) | !u32::from(a.netmask)));
            if !a.ip.is_loopback() && !out.contains(&IpAddr::V4(b)) {
                out.push(IpAddr::V4(b));
            }
        }
    }
    out
}

/// Multicasts an M-SEARCH and collects the LOCATION of each answer that names the machine that answered.
pub(crate) async fn ssdp_search(st: &str, wait: Duration, listen: SocketAddr) -> Vec<String> {
    let Ok(conn) = UdpSocket::bind(listen).await else { return Vec::new() };
    let msg = format!(
        "M-SEARCH * HTTP/1.1\r\nHOST: 239.255.255.250:1900\r\nMAN: \"ssdp:discover\"\r\nMX: 1\r\nST: {st}\r\nUSER-AGENT: WittyTuner/1 UPnP/1.1\r\n\r\n"
    );
    let _ = conn.send_to(msg.as_bytes(), SocketAddr::from(([239, 255, 255, 250], 1900))).await;
    let deadline = Instant::now() + wait;
    let mut seen = std::collections::HashSet::new();
    let mut out = Vec::new();
    let mut buf = [0u8; 4096];
    let mut faults = 0;
    loop {
        let (n, from) = match tokio::time::timeout_at(deadline, conn.recv_from(&mut buf)).await {
            Ok(Ok(got)) => got,
            Ok(Err(_)) if faults < 64 => {
                faults += 1;
                continue;
            }
            _ => break,
        };
        let loc = ssdp_location(&buf[..n]);
        if loc.is_empty() || seen.contains(&loc) {
            continue;
        }
        if discovered_at(&loc, from).is_none() {
            continue;
        }
        seen.insert(loc.clone());
        out.push(loc);
        if out.len() >= MAX_SEARCH_ANSWERS {
            break;
        }
    }
    out
}

/// The LOCATION header of an SSDP answer, if it is a web address.
pub(crate) fn ssdp_location(b: &[u8]) -> String {
    for line in String::from_utf8_lossy(b).lines() {
        if let Some((k, v)) = line.split_once(':')
            && k.trim().eq_ignore_ascii_case("location")
        {
            let v = v.trim();
            if v.starts_with("http://") || v.starts_with("https://") {
                return v.to_string();
            }
        }
    }
    String::new()
}
