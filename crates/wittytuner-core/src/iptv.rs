// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 WittyWilla and contributors

//! The `iptv` (M3U playlist) and `stream` (one address) drivers, and what they share with others: reading
//! playlists, holding addresses to the rules, opening HTTP streams (and checking HLS for keys), and relaying
//! the rest through FFmpeg.

use std::collections::HashMap;
use std::io::{self, BufRead, Read};
use std::net::IpAddr;
use std::ops::Deref;
use std::pin::Pin;
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use base64::Engine as _;
use bytes::{Bytes, BytesMut};
use futures_core::Stream as FStream;
use futures_util::StreamExt;
use regex::bytes::Regex as BytesRegex;
use sha1::{Digest, Sha1};
use tokio::io::AsyncReadExt;
use tokio::process::{Child, ChildStdout};
use tokio::time::timeout_at;
use tokio_util::io::ReaderStream;
use url::{Host, Url};

use crate::error::{EncryptedError, Error, Result, is_encrypted};
use crate::helperenv::{check_reach, literal_ip, local_playlist};
use crate::hls::{hls_protection, hls_variants};
use crate::noaddress::{reqwest_text, scrub};
use crate::tuner::{
    ByteStream, Channel, Config, Driver, Env, Field, Found, Headers, Info, ProgressFn, Rechecked, ScanOptions, Source, Stream, guarded,
    no_scan, web_logo,
};

/// The drivers this module registers: `iptv` and `stream`.
pub fn drivers() -> Vec<Driver> {
    vec![
        Driver::new(
            "iptv",
            "IPTV playlist (M3U)",
            "tested",
            "Channels from an M3U or M3U8 playlist, from an address or a file. Bring your own playlist: none is included.",
            vec![
                Field::new("playlist", "Playlist address or file", "url")
                    .required()
                    .help("http(s):// address, or a file in the module's \"files\" folder on the server."),
                Field::new("guide", "Guide address (XMLTV)", "url")
                    .help("Optional. If empty, the guide address inside the playlist is used."),
                Field::new("userAgent", "User agent", "text").help("Optional. A few providers ask for a particular one."),
                Field::new("streams", "Streams at once", "number").help("Optional. Many providers allow only one or two."),
            ],
            |c, e| {
                let p = c.opt("playlist").trim().to_string();
                check_playlist_place(&p)?;
                Ok(Box::new(Iptv::playlist(c, e, p)))
            },
        ),
        Driver::new(
            "stream",
            "IPTV single stream",
            "tested",
            "One channel from one address: HTTP, HLS, RTSP, RTP or UDP.",
            vec![
                Field::new("url", "Stream address", "url").required(),
                Field::new("number", "Channel number", "text"),
                Field::new("userAgent", "User agent", "text"),
            ],
            |c, e| {
                let u = c.opt("url").trim().to_string();
                check_stream_url(&u, true)?;
                Ok(Box::new(Iptv::single(c, e, u)))
            },
        ),
    ]
}

/// Looks for devices of this kind: there is nothing to find for playlists.
pub async fn discover(_env: Env) -> Vec<Found> {
    Vec::new()
}

/// The most a playlist may be, before and after unzipping.
const MAX_PLAYLIST: u64 = 64 << 20;

/// Says a playlist's place is something the driver can read: a web address or a file on the server.
pub fn check_playlist_place(p: &str) -> Result<()> {
    if p.contains("://") {
        return match Url::parse(p) {
            Ok(u) if matches!(u.scheme(), "http" | "https") && u.host_str().is_some_and(|h| !h.is_empty()) => Ok(()),
            _ => Err(Error::msg("playlists come from http(s) addresses or files on the server")),
        };
    }
    match std::fs::metadata(p) {
        Ok(m) if !m.is_dir() => Ok(()),
        _ => Err(Error::msg("that playlist file was not found on the server")),
    }
}

/// The address a host is typed as, if it is one (Go's `net.ParseIP` on the host).
fn host_ip(u: &Url) -> Option<IpAddr> {
    match u.host()? {
        Host::Ipv4(a) => Some(IpAddr::V4(a)),
        Host::Ipv6(a) => Some(IpAddr::V6(a)),
        Host::Domain(d) => literal_ip(d),
    }
}

fn canonical(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V6(v6) => v6.to_ipv4_mapped().map_or(ip, IpAddr::V4),
        v4 => v4,
    }
}

fn is_loopback(ip: IpAddr) -> bool {
    canonical(ip).is_loopback()
}

fn is_unspecified(ip: IpAddr) -> bool {
    canonical(ip).is_unspecified()
}

fn is_link_local(ip: IpAddr) -> bool {
    match canonical(ip) {
        IpAddr::V4(a) => a.is_link_local(),
        IpAddr::V6(a) => a.is_unicast_link_local(),
    }
}

/// Allows the kinds of address FFmpeg should open for a channel. A playlist can come from anywhere, so
/// nothing it lists may make the server read its own files or reach the cloud metadata addresses. `local`
/// allows this machine (the owner typed the address, or the playlist itself is local).
pub fn check_stream_url(raw: &str, local: bool) -> Result<()> {
    let not_an_address = || Error::msg("that is not a stream address");
    // A control character is no part of an address, and a URL reader that skips them would let one hide a line break.
    if raw.bytes().any(|b| b < 0x20 || b == 0x7f) {
        return Err(not_an_address());
    }
    // `udp://@:1234` is the usual way of writing "listen on this port", and has no host to check.
    for listen in ["udp://@:", "rtp://@:"] {
        if let Some(rest) = raw.strip_prefix(listen) {
            let port = rest.split(['?', '/']).next().unwrap_or("");
            return if port.parse::<u16>().is_ok_and(|p| p > 0) { Ok(()) } else { Err(not_an_address()) };
        }
    }
    let u = Url::parse(raw).map_err(|_| not_an_address())?;
    if u.host_str().is_none_or(str::is_empty) {
        return Err(not_an_address());
    }
    match u.scheme() {
        "http" | "https" | "rtsp" | "rtsps" | "rtp" | "udp" | "rtmp" | "rtmps" | "srt" => {}
        s => return Err(Error::msg(format!("{s} addresses are not allowed for channels"))),
    }
    let ip = host_ip(&u);
    if ip.is_some_and(is_link_local) {
        return Err(Error::msg("that address is not allowed for a channel"));
    }
    if !local {
        let host = u.host_str().unwrap_or("");
        if host.eq_ignore_ascii_case("localhost") || ip.is_some_and(|ip| is_loopback(ip) || is_unspecified(ip)) {
            return Err(Error::msg("a playlist from elsewhere may not point at this server"));
        }
    }
    Ok(())
}

const AT_HOME: &str = "a playlist from elsewhere may not point at this server";

/// The first half of [`check_opening`], with no network: the rules from the address alone, and the name
/// whose answer is still to be asked for (none for an address typed as one, or the owner's own).
pub fn check_opening_names(raw: &str, local: bool) -> Result<Option<String>> {
    check_stream_url(raw, local)?;
    if local {
        return Ok(None);
    }
    let u = Url::parse(raw).map_err(|_| Error::msg("that is not a stream address"))?;
    if host_ip(&u).is_some() {
        return Ok(None);
    }
    let host = u.host_str().unwrap_or("");
    // A reader of addresses that is more generous than ours can read these as an address, and what
    // FFmpeg opens could be this machine: 2130706433, 127.1, 0x7f.1. No real name ends in a number.
    if numeric_name(host) {
        return Err(Error::msg(AT_HOME));
    }
    Ok(Some(host.strip_suffix('.').unwrap_or(host).to_string()))
}

/// The second half of [`check_opening`]: what the name led to.
pub fn check_resolved(ips: &[IpAddr]) -> Result<()> {
    if ips.iter().any(|ip| is_loopback(*ip) || is_unspecified(*ip) || is_link_local(*ip)) {
        return Err(Error::msg(AT_HOME));
    }
    Ok(())
}

/// [`check_stream_url`] for a stream about to be opened, which can afford to ask where a name really
/// leads. A playlist's thousands of channels can't.
///
/// It looks once, apart from the connection, so a name that changes its answer gets round it. What holds
/// is the client's check on each connection (the host's own, and [`crate::helperenv`] in a helper). This
/// gives a clear message early, and covers what FFmpeg opens by itself as far as it can.
pub async fn check_opening(raw: &str, local: bool) -> Result<()> {
    let Some(host) = check_opening_names(raw, local)? else { return Ok(()) };
    match tokio::time::timeout(Duration::from_secs(3), tokio::net::lookup_host((host.as_str(), 0))).await {
        Ok(Ok(found)) => check_resolved(&found.map(|a| a.ip()).collect::<Vec<_>>()),
        // It leads nowhere from here; going through a proxy, it might yet lead somewhere fine.
        _ => Ok(()),
    }
}

/// Whether a host's last label is a number, which other readers of addresses take for one.
pub fn numeric_name(host: &str) -> bool {
    let last = host.strip_suffix('.').unwrap_or(host);
    let last = last.rsplit_once('.').map_or(last, |(_, l)| l);
    if let Some(rest) = last.strip_prefix("0x").or_else(|| last.strip_prefix("0X")) {
        return rest.bytes().all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c) || (b'A'..=b'F').contains(&c));
    }
    !last.is_empty() && last.bytes().all(|c| c.is_ascii_digit())
}

/// One channel of a playlist.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct M3uEntry {
    /// What the playlist says about it.
    pub channel: Channel,
    /// Its address.
    pub url: String,
}

impl Deref for M3uEntry {
    type Target = Channel;
    fn deref(&self) -> &Channel {
        &self.channel
    }
}

/// A parsed playlist.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct M3u {
    /// The guide address the playlist names.
    pub guide_url: String,
    /// Its channels.
    pub entries: Vec<M3uEntry>,
    /// Entries past [`MAX_ENTRIES`], counted and left out.
    pub skipped: usize,
}

/// The most channels one playlist or provider gives: far more than the biggest real list, and it keeps a
/// playlist of nothing but addresses from using gigabytes of memory.
pub const MAX_ENTRIES: usize = 100_000;

/// The longest line of a playlist.
const MAX_LINE: usize = 2 << 20;

/// The first of these that isn't empty ("" if none is).
pub fn first_non_empty(v: &[&str]) -> String {
    v.iter().find(|s| !s.is_empty()).map_or_else(String::new, |s| (*s).to_string())
}

/// Reads an extended M3U playlist. Comments it does not understand are skipped, so one odd line does not
/// lose a channel list.
pub fn parse_m3u(r: impl Read) -> Result<M3u> {
    let mut r = io::BufReader::new(r);
    let mut out = M3u::default();
    let mut cur: Option<M3uEntry> = None;
    let mut drm = String::new();
    let mut num = 0;
    let mut first = true;
    let mut catchup_defaults: HashMap<String, String> = HashMap::new(); // from #EXTM3U, for every channel that says nothing itself
    // What #EXTVLCOPT, #KODIPROP and #EXTHTTP lines say about the next address.
    let (mut ua, mut referrer) = (String::new(), String::new());
    let mut buf = Vec::new();
    loop {
        buf.clear();
        let n = (&mut r).take(MAX_LINE as u64 + 1).read_until(b'\n', &mut buf)?;
        if n == 0 {
            break;
        }
        if buf.len() > MAX_LINE {
            return Err(Error::msg("a line of the playlist is too long"));
        }
        let text = String::from_utf8_lossy(&buf);
        let mut line = text.trim();
        if first {
            line = line.trim_start_matches('\u{feff}');
            first = false;
        }
        if line.is_empty() {
            continue;
        }
        if let Some(rest) = line.strip_prefix("#EXTM3U") {
            let attrs = parse_attrs(rest);
            for k in ["url-tvg", "x-tvg-url", "tvg-url"] {
                if let Some(v) = attrs.get(k).filter(|v| !v.is_empty())
                    && out.guide_url.is_empty()
                {
                    out.guide_url = v.split(',').next().unwrap_or("").to_string();
                }
            }
            catchup_defaults = attrs;
        } else if let Some(rest) = line.strip_prefix("#EXTINF:") {
            let (head, title) = split_extinf(rest);
            let attrs = parse_attrs(head);
            let a = |k: &str| attrs.get(k).map(String::as_str).unwrap_or("");
            let mut ch = Channel {
                name: first_non_empty(&[title, a("tvg-name")]),
                epg_id: a("tvg-id").to_string(),
                logo: web_logo(a("tvg-logo")),
                group: a("group-title").to_string(),
                number: first_non_empty(&[a("tvg-chno"), a("channel-number")]),
                ..Channel::default()
            };
            (ch.catchup, ch.catchup_days, ch.catchup_source) = crate::catchup::m3u_catchup(&attrs, &catchup_defaults);
            // A playlist may say a channel isn't to be recorded.
            let yes = |v: &str| matches!(v.to_ascii_lowercase().as_str(), "1" | "true" | "yes");
            let no = |v: &str| matches!(v.to_ascii_lowercase().as_str(), "0" | "false" | "no");
            if yes(a("no-record")) || no(a("recordable")) {
                ch.no_record = "the playlist says it isn't to be recorded".to_string();
            }
            ch.language = clip_attr(a("tvg-language"));
            ch.country = clip_attr(a("tvg-country"));
            let shift = catchup_defaults.get("tvg-shift").map(String::as_str).unwrap_or("");
            ch.guide_shift = guide_shift(&first_non_empty(&[a("tvg-shift"), shift]));
            let v = first_non_empty(&[a("user-agent"), a("http-user-agent")]);
            if !v.is_empty() {
                ua = v;
            }
            let v = first_non_empty(&[a("http-referrer"), a("http-referer"), a("referrer")]);
            if !v.is_empty() {
                referrer = v;
            }
            cur = Some(M3uEntry { channel: ch, url: String::new() });
        } else if let Some(rest) = line.strip_prefix("#EXTGRP:") {
            if let Some(c) = cur.as_mut().filter(|c| c.channel.group.is_empty()) {
                c.channel.group = rest.trim().to_string();
            }
        } else if line.starts_with('#') {
            let l = line.to_lowercase();
            // Licence lines mean a DRM-protected stream.
            if ["license_key", "license_type", "widevine", "playready", "fairplay", "clearkey", "drm"].iter().any(|w| l.contains(w)) {
                drm = "the playlist lists a DRM license for it".into();
            }
            let (u, r) = m3u_headers(line);
            if !u.is_empty() || !r.is_empty() {
                ua = first_non_empty(&[&u, &ua]);
                referrer = first_non_empty(&[&r, &referrer]);
            }
        } else {
            let mut e = cur.take().unwrap_or_default();
            let mut addr = line.to_string();
            // "address|User-Agent=...&Referer=..." names its headers after the address.
            if let Some((a, opts)) = line.split_once('|')
                && a.contains("://")
            {
                addr = a.trim().to_string();
                let (u, r) = pipe_headers(opts);
                ua = first_non_empty(&[&u, &ua]);
                referrer = first_non_empty(&[&r, &referrer]);
            }
            e.channel.user_agent = clip_header(&ua);
            e.channel.referrer = clip_header(&referrer);
            ua.clear();
            referrer.clear();
            if e.channel.name.is_empty() {
                e.channel.name = addr.clone();
            }
            if e.channel.number.is_empty() {
                num += 1;
                e.channel.number = num.to_string();
            }
            // Addresses often carry a login token that changes, and two entries can share one (SD and HD
            // names), so the name is part of the id.
            e.channel.id = id_of(&format!("{}|{}", first_non_empty(&[&e.channel.epg_id, &addr]), e.channel.name));
            e.channel.locator = addr.clone();
            e.channel.encrypted = std::mem::take(&mut drm);
            e.url = addr;
            if out.entries.len() < MAX_ENTRIES {
                out.entries.push(e);
            } else {
                out.skipped += 1;
            }
        }
    }
    Ok(out)
}

/// The longest prefix of `s` of at most `n` bytes that ends on a character.
fn cut(s: &str, n: usize) -> &str {
    let mut n = n.min(s.len());
    while !s.is_char_boundary(n) {
        n -= 1;
    }
    &s[..n]
}

/// Keeps a playlist's word about a channel short.
pub fn clip_attr(s: &str) -> String {
    cut(s.trim(), 80).to_string()
}

/// Keeps a header value to one short line: a playlist can't add headers of its own by hiding a line break
/// in one.
pub fn clip_header(s: &str) -> String {
    let s = s.trim();
    let s = s.find(['\r', '\n', '\0']).map_or(s, |i| &s[..i]);
    cut(s, 512).to_string()
}

/// Reads tvg-shift, in hours ("-1", "+2", "5.5"), as minutes within a day.
pub fn guide_shift(v: &str) -> i64 {
    match v.replacen(',', ".", 1).trim().parse::<f64>() {
        Ok(f) if (-24.0..=24.0).contains(&f) => (f * 60.0) as i64,
        _ => 0,
    }
}

/// Reads the user agent and referrer a comment line sets for the next address: `#EXTVLCOPT:http-user-agent=...`,
/// `#EXTVLCOPT:http-referrer=...`, `#KODIPROP`'s stream_headers and `#EXTHTTP:{"User-Agent": ...}`.
pub fn m3u_headers(line: &str) -> (String, String) {
    let Some((tag, rest)) = line.split_once(':') else { return (String::new(), String::new()) };
    let (mut ua, mut referrer) = (String::new(), String::new());
    match tag.to_uppercase().as_str() {
        "#EXTVLCOPT" => {
            let (k, v) = rest.split_once('=').unwrap_or((rest, ""));
            match k.trim().to_lowercase().as_str() {
                "http-user-agent" => return (v.to_string(), String::new()),
                "http-referrer" | "http-referer" => return (String::new(), v.to_string()),
                _ => {}
            }
        }
        "#KODIPROP" => {
            let (k, v) = rest.split_once('=').unwrap_or((rest, ""));
            if k.trim().to_lowercase().ends_with(".stream_headers") {
                return pipe_headers(v);
            }
        }
        "#EXTHTTP" => {
            if let Ok(h) = serde_json::from_str::<HashMap<String, String>>(rest) {
                for (k, v) in h {
                    match k.to_lowercase().as_str() {
                        "user-agent" => ua = v,
                        "referer" | "referrer" => referrer = v,
                        _ => {}
                    }
                }
            }
        }
        _ => {}
    }
    (ua, referrer)
}

/// Reads "User-Agent=...&Referer=...", as written after an address's "|".
pub fn pipe_headers(s: &str) -> (String, String) {
    let (mut ua, mut referrer) = (String::new(), String::new());
    for part in s.split('&') {
        let (k, v) = part.split_once('=').unwrap_or((part, ""));
        let v = query_unescape(v).unwrap_or_else(|| v.to_string());
        match k.trim().to_lowercase().as_str() {
            "user-agent" => ua = v,
            "referer" | "referrer" => referrer = v,
            _ => {}
        }
    }
    (ua, referrer)
}

/// `+` is a space and `%XX` is a byte, as in a query; `None` when a `%` isn't followed by two hex digits.
fn query_unescape(s: &str) -> Option<String> {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'%' => {
                let hex = b.get(i + 1..i + 3)?;
                let v = u8::from_str_radix(std::str::from_utf8(hex).ok()?, 16).ok()?;
                if !hex.iter().all(u8::is_ascii_hexdigit) {
                    return None;
                }
                out.push(v);
                i += 3;
            }
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            c => {
                out.push(c);
                i += 1;
            }
        }
    }
    Some(String::from_utf8_lossy(&out).into_owned())
}

/// A stable id for a channel: the start of a hash of what names it.
pub fn id_of(s: &str) -> String {
    use std::fmt::Write as _;
    Sha1::digest(s.as_bytes())[..8].iter().fold(String::with_capacity(16), |mut o, b| {
        let _ = write!(o, "{b:02x}");
        o
    })
}

/// Separates the duration and attributes from the title: the title follows the first comma outside quotes.
pub fn split_extinf(s: &str) -> (&str, &str) {
    let mut quoted = false;
    for (i, c) in s.char_indices() {
        match c {
            '"' => quoted = !quoted,
            ',' if !quoted => return (&s[..i], s[i + 1..].trim()),
            _ => {}
        }
    }
    (s, "")
}

/// Reads key="value" pairs.
pub fn parse_attrs(mut s: &str) -> HashMap<String, String> {
    let mut out = HashMap::new();
    while let Some(i) = s.find("=\"") {
        let start = s[..i].rfind([' ', '\t']).map_or(0, |p| p + 1);
        let key = s[start..i].to_lowercase();
        let rest = &s[i + 2..];
        let Some(j) = rest.find('"') else { break };
        out.insert(key, rest[..j].to_string());
        s = &rest[j + 1..];
    }
    out
}

/// A configured `iptv` or `stream` source.
pub struct Iptv {
    cfg: Config,
    env: Env,
    playlist: String,
    single: String,
    guide: Mutex<String>,
}

impl Iptv {
    fn playlist(cfg: Config, env: Env, playlist: String) -> Self {
        Iptv { cfg, env, playlist, single: String::new(), guide: Mutex::new(String::new()) }
    }

    fn single(cfg: Config, env: Env, single: String) -> Self {
        Iptv { cfg, env, playlist: String::new(), single, guide: Mutex::new(String::new()) }
    }

    fn local_playlist(&self) -> bool {
        local_playlist(&self.playlist)
    }

    async fn load(&self) -> Result<M3u> {
        let body: Vec<u8> = if self.playlist.contains("://") {
            let mut req = self.env.http.get(&self.playlist);
            let ua = self.cfg.opt("userAgent");
            if !ua.is_empty() {
                req = req.header(reqwest::header::USER_AGENT, ua);
            }
            let res = req.send().await.map_err(|e| Error::msg(format!("the playlist could not be fetched: {}", reqwest_text(&e))))?;
            if res.status() != reqwest::StatusCode::OK {
                return Err(Error::msg(format!("the playlist could not be fetched: the server answered {}", res.status())));
            }
            let mut stream = res.bytes_stream();
            let mut body = Vec::new();
            // A list cut short is an error: half a list would hide the other half's channels.
            while let Some(c) = stream.next().await {
                let c = c.map_err(|e| Error::msg(format!("the playlist could not be fetched: {}", reqwest_text(&e))))?;
                let room = (MAX_PLAYLIST as usize).saturating_sub(body.len());
                body.extend_from_slice(&c[..c.len().min(room)]);
                if c.len() >= room {
                    break;
                }
            }
            body
        } else {
            let mut f = tokio::fs::File::open(&self.playlist)
                .await
                .map_err(|e| Error::msg(format!("that playlist file could not be opened: {}", e.kind())))?;
            let mut body = Vec::new();
            (&mut f).take(MAX_PLAYLIST).read_to_end(&mut body).await?;
            body
        };
        // Reading a big playlist is work that must not hold the others up.
        tokio::task::spawn_blocking(move || {
            if body.starts_with(&[0x1f, 0x8b]) {
                parse_m3u(flate2::read::MultiGzDecoder::new(body.as_slice()).take(MAX_PLAYLIST))
            } else {
                parse_m3u(body.as_slice())
            }
        })
        .await
        .map_err(|e| Error::msg(e.to_string()))?
    }
}

/// How many other addresses one channel keeps.
const MAX_ALTERNATES: usize = 4;

#[async_trait]
impl Source for Iptv {
    fn info(&self) -> Info {
        let guide = self.guide.lock().map(|g| g.clone()).unwrap_or_default();
        Info {
            driver: if self.single.is_empty() { "iptv" } else { "stream" }.into(),
            name: self.cfg.name.clone(),
            guide_url: first_non_empty(&[self.cfg.opt("guide"), &guide]),
            max_streams: self.cfg.opt("streams").parse().unwrap_or(0),
            ..Info::default()
        }
    }

    async fn channels(&self) -> Result<Vec<Channel>> {
        if !self.single.is_empty() {
            let name = first_non_empty(&[&self.cfg.name, "Stream"]);
            return Ok(vec![Channel {
                id: id_of(&self.single),
                number: first_non_empty(&[self.cfg.opt("number"), "1"]),
                name,
                locator: self.single.clone(),
                ..Channel::default()
            }]);
        }
        let m = self.load().await?;
        if let Ok(mut g) = self.guide.lock() {
            g.clone_from(&m.guide_url);
        }
        if m.skipped > 0 {
            tracing::warn!(tuner = %self.cfg.name, kept = m.entries.len(), left_out = m.skipped, "the playlist lists more channels than WittyTuner reads: the rest were left out");
        }
        let local = self.local_playlist();
        let mut out: Vec<Channel> = Vec::with_capacity(m.entries.len());
        let mut at: HashMap<String, usize> = HashMap::with_capacity(m.entries.len());
        for e in m.entries {
            if check_stream_url(&e.url, local).is_err() {
                continue;
            }
            // The same channel listed again at another address is a fallback for it, tried when the first
            // won't open, rather than a second channel of the same name.
            if let Some(&i) = at.get(&e.channel.id) {
                if e.url != out[i].locator && out[i].alternates.len() < MAX_ALTERNATES && !out[i].alternates.contains(&e.url) {
                    out[i].alternates.push(e.url);
                }
                continue;
            }
            at.insert(e.channel.id.clone(), out.len());
            out.push(e.channel);
        }
        if out.is_empty() {
            return Err(Error::msg("no usable channels in that playlist"));
        }
        Ok(out)
    }

    async fn scan(&self, _opts: ScanOptions, progress: ProgressFn<'_>) -> Result<Vec<Channel>> {
        no_scan(self, progress).await
    }

    /// Starts a stream. Plain MPEG-TS over HTTP comes through here, so the guard can watch it; HLS is
    /// checked for encryption first and handed to FFmpeg, without the crypto protocol it would need to
    /// decrypt anything.
    async fn open(&self, ch: &Channel) -> Result<Stream> {
        let local = !self.single.is_empty() || self.local_playlist();
        // The tuner's own user agent is for the playlist; one the playlist names for a channel wins.
        let ua = first_non_empty(&[&ch.user_agent, self.cfg.opt("userAgent")]);
        let headers: Headers = if ch.referrer.is_empty() { Vec::new() } else { vec![("Referer".into(), ch.referrer.clone())] };
        let first = match open_address(&self.env, ch, local, &ua, &headers).await {
            Ok(st) => return Ok(st),
            Err(e) if ch.archive_start != 0 => return Err(e),
            Err(e) => e,
        };
        // Other addresses for the same channel, in the playlist's order, when the first one is down. An
        // encrypted stream is never a reason to look elsewhere: it is the answer.
        if is_encrypted(&first) {
            return Err(first);
        }
        for alt in &ch.alternates {
            let mut c = ch.clone();
            c.locator.clone_from(alt);
            match open_address(&self.env, &c, local, &ua, &headers).await {
                Ok(st) => {
                    tracing::info!(topic = "tuner", channel = %ch.name, why = %first, "a channel's first address didn't open, so another one is playing");
                    return Ok(st);
                }
                Err(e) => {
                    if is_encrypted(&e) {
                        return Err(e);
                    }
                }
            }
        }
        Err(first)
    }

    /// The addresses this source would use for a channel.
    async fn check_locator(&self, locator: &str) -> Result<()> {
        if !self.single.is_empty() {
            return if locator == self.single { Ok(()) } else { Err(Error::msg("this channel has only one address")) };
        }
        check_stream_url(locator, self.local_playlist())
    }
}

/// Opens a channel's address, or the address of what it showed earlier when the host asks for that.
/// Whichever it is, it's held to the same rules: `local` says the owner chose where the channel list came
/// from, so it may lead home.
pub async fn open_address(env: &Env, ch: &Channel, local: bool, ua: &str, headers: &Headers) -> Result<Stream> {
    if !ch.encrypted.is_empty() {
        return Err(Error::Encrypted(EncryptedError { channel: ch.name.clone(), why: ch.encrypted.clone() }));
    }
    let mut ch = ch.clone();
    if ch.archive_start != 0 {
        ch.locator = crate::catchup::archive_url(&ch, jiff::Timestamp::now())?;
    }
    check_opening(&ch.locator, local).await?;
    let u = Url::parse(&ch.locator).map_err(|_| Error::msg("that is not a stream address"))?;
    match u.scheme() {
        "http" | "https" => {
            let mut env = env.clone();
            if !local {
                env.refuse_here = true;
                check_reach(false, &ch.locator)?;
            }
            open_http_stream(&env, &ch, ua, headers).await
        }
        // A relay turns the rest into MPEG-TS, so the guard can read them too.
        "rtp" | "udp" => relay(env, &["-protocol_whitelist", "udp,rtp", "-i", &ch.locator]).await,
        "rtmp" | "rtmps" => relay(env, &["-protocol_whitelist", "rtmp,rtmps,tcp,tls", "-i", &ch.locator]).await,
        "srt" => {
            // A passphrase here would have FFmpeg decrypting the stream.
            if u.query_pairs().any(|(k, _)| k == "passphrase") {
                return Err(Error::Encrypted(EncryptedError {
                    channel: ch.name.clone(),
                    why: "its address asks for a decryption passphrase".into(),
                }));
            }
            relay(env, &["-protocol_whitelist", "srt,udp", "-i", &ch.locator]).await
        }
        _ => relay(env, &["-rtsp_transport", "tcp", "-protocol_whitelist", "rtsp,rtsps,rtp,udp,tcp,tls", "-i", &ch.locator]).await,
    }
}

/// Builds FFmpeg's options for an HTTP(S) address, leaving out the crypto protocol. That isn't enough by
/// itself: with these options the FFmpeg builds we ship and Ubuntu's still ask for the key of AES-128 and
/// SAMPLE-AES playlists, and no option of their HLS demuxer turns that off. What keeps encrypted HLS out is
/// reading the playlists ourselves, on opening and again while the stream runs ([`hls_recheck`]).
pub fn http_input(addr: &str, ua: &str, headers: &Headers) -> Vec<String> {
    let mut input: Vec<String> =
        ["-protocol_whitelist", "http,https,tcp,tls", "-reconnect", "1", "-reconnect_streamed", "1", "-reconnect_delay_max", "5"]
            .map(String::from)
            .into();
    if !ua.is_empty() {
        input.extend(["-user_agent".to_string(), ua.to_string()]);
    }
    if !headers.is_empty() {
        let b: String = headers.iter().map(|(k, v)| format!("{k}: {v}\r\n")).collect();
        input.extend(["-headers".to_string(), b]);
    }
    input.extend(["-i".to_string(), addr.to_string()]);
    input
}

/// How long working out what a stream is may take: its first bytes, its playlist and every variant's. A
/// server that sends its headers and then nothing would otherwise hold the opening, and the tuner with it,
/// until the module stopped.
pub const STREAM_PROBE_TIMEOUT: Duration = Duration::from_secs(20);

const STALLED: &str = "the stream's server answered, then sent nothing for a while: the channel may be off the air";

/// More variants than a real channel has, each one a request.
pub const MAX_HLS_VARIANTS: usize = 32;

/// The most of a playlist that is read.
const MAX_PLAYLIST_READ: usize = 2 << 20;

fn bytes_contain(hay: &[u8], needle: &[u8]) -> bool {
    hay.windows(needle.len()).any(|w| w == needle)
}

/// The redirects followed by hand for a stream that came from elsewhere.
const MAX_HOPS: usize = 10;

fn by_hand_client(stream: bool) -> &'static reqwest::Client {
    static CLIENTS: [OnceLock<reqwest::Client>; 2] = [OnceLock::new(), OnceLock::new()];
    CLIENTS[usize::from(stream)]
        .get_or_init(|| crate::helperenv::client(false, if stream { None } else { Some(Duration::from_secs(30)) }, true))
}

/// Sends a GET. A stream from elsewhere (`env.refuse_here`) goes through a client that refuses addresses
/// that lead back to this machine, and follows redirects only to where it could have been sent in the first
/// place.
async fn get(env: &Env, stream: bool, url: &str, ua: &str, headers: &Headers) -> std::result::Result<reqwest::Response, Error> {
    let request = |client: &reqwest::Client, url: &str| {
        let mut r = client.get(url);
        for (k, v) in headers {
            r = r.header(k.as_str(), v.as_str());
        }
        if !ua.is_empty() {
            r = r.header(reqwest::header::USER_AGENT, ua);
        }
        r
    };
    if !env.refuse_here {
        let client = if stream { &env.stream } else { &env.http };
        return request(client, url).send().await.map_err(|e| Error::Msg(reqwest_text(&e)));
    }
    let client = by_hand_client(stream);
    let mut current = Url::parse(url).map_err(|_| Error::msg("that is not a stream address"))?;
    for hop in 0..=MAX_HOPS {
        if hop > 0 {
            check_opening(current.as_str(), false).await?;
        }
        check_reach(false, current.as_str())?;
        let res = request(client, current.as_str()).send().await.map_err(|e| Error::Msg(reqwest_text(&e)))?;
        if !res.status().is_redirection() {
            return Ok(res);
        }
        let Some(next) = res.headers().get(reqwest::header::LOCATION).and_then(|l| l.to_str().ok()).and_then(|l| current.join(l).ok())
        else {
            return Ok(res);
        };
        if !matches!(next.scheme(), "http" | "https") {
            return Err(Error::msg("too many or unsafe redirects"));
        }
        current = next;
    }
    Err(Error::msg("too many redirects"))
}

/// Reads up to `limit` bytes of what is left of a body, after `first`.
async fn read_up_to(first: Option<Bytes>, body: &mut (impl FStream<Item = reqwest::Result<Bytes>> + Unpin), limit: usize) -> Vec<u8> {
    let mut out = Vec::new();
    if let Some(f) = first {
        out.extend_from_slice(&f[..f.len().min(limit)]);
    }
    while out.len() < limit {
        match body.next().await {
            Some(Ok(c)) => out.extend_from_slice(&c[..c.len().min(limit - out.len())]),
            _ => break,
        }
    }
    out
}

/// Says whether a DASH stream may be opened. Its manifest names addresses of its own, and FFmpeg goes to them by
/// itself: only the owner's own may.
fn check_dash(manifest: &[u8], from_internet: bool, channel: &str) -> Result<()> {
    if bytes_contain(manifest, b"ContentProtection") {
        return Err(Error::Encrypted(EncryptedError { channel: channel.into(), why: "its DASH manifest uses DRM".into() }));
    }
    if from_internet {
        return Err(Error::msg("a playlist from the internet can't use a DASH stream, as nothing can hold it to the internet"));
    }
    Ok(())
}

/// Reads the start of an address to see what it is.
pub async fn open_http_stream(env: &Env, ch: &Channel, ua: &str, headers: &Headers) -> Result<Stream> {
    open_http_stream_with(env, ch, ua, headers, STREAM_PROBE_TIMEOUT).await
}

/// [`open_http_stream`] with its own time for probing (for tests).
pub async fn open_http_stream_with(env: &Env, ch: &Channel, ua: &str, headers: &Headers, probe_timeout: Duration) -> Result<Stream> {
    let probe_end = tokio::time::Instant::now() + probe_timeout;
    let stalled = || Error::msg(STALLED);
    let res = get(env, true, &ch.locator, ua, headers).await.map_err(|e| Error::msg(format!("the stream could not be reached: {e}")))?;
    let code = res.status().as_u16();
    if code == 503 || code == 429 {
        return Err(Error::Busy);
    }
    if code != 200 {
        return Err(stream_status_error(&res.status().to_string(), code));
    }
    let content_type = res.headers().get(reqwest::header::CONTENT_TYPE).and_then(|v| v.to_str().ok()).unwrap_or("").to_lowercase();
    let mut body = Box::pin(res.bytes_stream());
    // The body is read on past the probe for raw MPEG-TS, so only the probe's reads have a time.
    let stall_end = tokio::time::Instant::now() + probe_timeout;
    let mut head = BytesMut::with_capacity(4096);
    let mut pending: Option<Bytes> = None;
    let read_head = async {
        while head.len() < 4096 {
            match body.next().await {
                Some(Ok(mut c)) => {
                    let need = 4096 - head.len();
                    if c.len() > need {
                        head.extend_from_slice(&c.split_to(need));
                        pending = Some(c);
                    } else {
                        head.extend_from_slice(&c);
                    }
                }
                _ => break,
            }
        }
    };
    timeout_at(stall_end, read_head).await.map_err(|_| stalled())?;
    let head = head.freeze();
    let n = head.len();
    // DTCP-IP: a licensed device sending a stream that only a licensed player may open. It reached us
    // still protected, so it stays that way.
    if content_type.contains("dtcp") {
        return Err(Error::Encrypted(EncryptedError { channel: ch.name.clone(), why: "the device sends it copy protected".into() }));
    }
    if bytes_contain(&head, b"<MPD") {
        let rest = timeout_at(stall_end, read_up_to(pending.take(), &mut body, 2 << 20)).await.map_err(|_| stalled())?;
        check_dash(&[&head[..], &rest[..]].concat(), env.refuse_here, &ch.name)?;
        return Ok(Stream { input: http_input(&ch.locator, ua, headers), verified: true, ..Stream::default() });
    }
    let bom_free = head.strip_prefix(b"\xef\xbb\xbf").unwrap_or(&head);
    if bom_free.starts_with(b"#EXTM3U") || content_type.contains("mpegurl") {
        let rest = timeout_at(stall_end, read_up_to(pending.take(), &mut body, 2 << 20)).await.map_err(|_| stalled())?;
        let mut all = head.to_vec();
        all.extend_from_slice(&rest);
        let why = hls_protection(&all);
        if !why.is_empty() {
            return Err(Error::Encrypted(EncryptedError { channel: ch.name.clone(), why }));
        }
        // FFmpeg may pick any variant, so every one has to be clear. "Verified" is only for a stream that
        // was read all the way through.
        let mut whole = rest.len() < 2 << 20;
        let mut variants = hls_variants(&all);
        if variants.len() > MAX_HLS_VARIANTS {
            variants.truncate(MAX_HLS_VARIANTS);
            whole = false;
        }
        let mut gone = 0; // variants the stream's server says aren't there
        for v in &variants {
            if env.refuse_here
                && let Ok(base) = Url::parse(&ch.locator)
                && let Ok(ru) = base.join(v)
            {
                check_opening(ru.as_str(), false).await?;
            }
            let (why, read, status) =
                timeout_at(probe_end, check_variant(env, &ch.locator, v, ua, headers)).await.map_err(|_| stalled())?;
            if !why.is_empty() {
                return Err(Error::Encrypted(EncryptedError { channel: ch.name.clone(), why }));
            }
            if status == 404 || status == 410 {
                gone += 1;
            }
            whole = whole && read;
        }
        // Every picture it offers is missing: say so now, rather than leave a player waiting.
        if !variants.is_empty() && gone == variants.len() {
            return Err(Error::msg(
                "the channel's playlist names video that isn't there (404). The channel may be off the air, or its address out of date",
            ));
        }
        return Ok(Stream {
            input: http_input(&ch.locator, ua, headers),
            verified: whole,
            recheck: Some(hls_recheck(env.clone(), &ch.locator, ua, headers)),
            ..Stream::default()
        });
    }
    if n >= 188 && head[0] == 0x47 && (n < 376 || head[188] == 0x47) {
        // Raw MPEG-TS: read on, starting with what was already read.
        let first = futures_util::stream::iter([Ok::<_, io::Error>(head)].into_iter().chain(pending.map(Ok)));
        let rest = body.map(|r| r.map_err(|e| io::Error::other(reqwest_text(&e))));
        let reader: ByteStream = Box::pin(first.chain(rest));
        return Ok(guarded(reader));
    }
    if n == 0 {
        return Err(stalled());
    }
    Ok(Stream::from_input(http_input(&ch.locator, ua, headers)))
}

/// What went wrong reading a playlist.
#[derive(Debug)]
pub enum PlaylistError {
    /// The server answered something other than 200.
    Status(u16),
    /// Anything else.
    Other(Error),
}

impl std::fmt::Display for PlaylistError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            PlaylistError::Status(c) => {
                let s = reqwest::StatusCode::from_u16(*c).map(|s| s.canonical_reason().unwrap_or("").to_string()).unwrap_or_default();
                write!(f, "the playlist answered {c} {s}")
            }
            PlaylistError::Other(e) => write!(f, "{e}"),
        }
    }
}

/// Fetches a playlist. What arrived comes back even with an error: a key in a playlist that was cut short,
/// or came with a bad status, is still a key.
pub async fn read_playlist(env: &Env, addr: &str, ua: &str, headers: &Headers) -> (Vec<u8>, std::result::Result<(), PlaylistError>) {
    let res = match get(env, false, addr, ua, headers).await {
        Ok(r) => r,
        Err(e) => return (Vec::new(), Err(PlaylistError::Other(e))),
    };
    let status = res.status().as_u16();
    let mut body = Box::pin(res.bytes_stream());
    let mut b = Vec::new();
    let mut failed = None;
    while b.len() < MAX_PLAYLIST_READ {
        match body.next().await {
            Some(Ok(c)) => b.extend_from_slice(&c[..c.len().min(MAX_PLAYLIST_READ - b.len())]),
            Some(Err(e)) => {
                failed = Some(Error::Msg(reqwest_text(&e)));
                break;
            }
            None => break,
        }
    }
    let outcome = if let Some(e) = failed {
        Err(PlaylistError::Other(e))
    } else if status != 200 {
        Err(PlaylistError::Status(status))
    } else if b.len() >= MAX_PLAYLIST_READ {
        Err(PlaylistError::Other(Error::msg("the playlist is too long to read")))
    } else {
        Ok(())
    };
    (b, outcome)
}

/// Resolves a variant against its master, for HTTP(S) only.
pub fn variant_url(base: &str, v: &str) -> Option<String> {
    let ru = Url::parse(base).ok()?.join(v).ok()?;
    matches!(ru.scheme(), "http" | "https").then(|| ru.to_string())
}

/// Says why one variant can't be played, or "", and whether it was read (one that wasn't has said nothing
/// either way), and what status it answered with.
async fn check_variant(env: &Env, base: &str, v: &str, ua: &str, headers: &Headers) -> (String, bool, u16) {
    let Some(addr) = variant_url(base, v) else { return (String::new(), false, 0) };
    let (b, err) = read_playlist(env, &addr, ua, headers).await;
    let why = hls_protection(&b);
    if !why.is_empty() {
        return (why, true, 0);
    }
    let status = match &err {
        Err(PlaylistError::Status(c)) => *c,
        _ => 0,
    };
    (String::new(), err.is_ok(), status)
}

/// How often a live playlist is read again: as often as it changes, which its target duration says, within
/// these. A small request, and at most a few per check.
pub const HLS_RECHECK_MAX: Duration = Duration::from_secs(30);
/// The shortest time between two looks.
pub const HLS_RECHECK_MIN: Duration = Duration::from_secs(5);
/// How many variants of a master are read in one check.
pub const HLS_VARIANTS_PER_CHECK: usize = 4;

struct RecheckState {
    turn: usize,
    wait: Duration,
}

fn learn(state: &mut RecheckState, b: &[u8]) {
    static TARGET: OnceLock<BytesRegex> = OnceLock::new();
    let re = TARGET.get_or_init(|| BytesRegex::new(r"(?m)^#EXT-X-TARGETDURATION:\s*(\d+)").expect("a fixed pattern"));
    if let Some(m) = re.captures(b)
        && let Ok(sec) = String::from_utf8_lossy(&m[1]).parse::<u64>()
        && sec < 3600
    {
        state.wait = Duration::from_secs(sec).clamp(HLS_RECHECK_MIN, HLS_RECHECK_MAX);
    }
}

fn same_host(u: &Url, other: &str) -> bool {
    Url::parse(other).is_ok_and(|o| u.host_str().map(str::to_lowercase) == o.host_str().map(str::to_lowercase) && u.port() == o.port())
}

/// Reads a stream's playlists again, as a key can first appear long after opening. A master with many
/// variants has a few read each time, in turn.
pub fn hls_recheck(env: Env, locator: &str, ua: &str, headers: &Headers) -> crate::tuner::Recheck {
    let state = Arc::new(tokio::sync::Mutex::new(RecheckState { turn: 0, wait: HLS_RECHECK_MIN }));
    let (locator, ua, headers) = (locator.to_string(), ua.to_string(), headers.clone());
    Arc::new(move || {
        let (state, env, locator, ua, headers) = (state.clone(), env.clone(), locator.clone(), ua.clone(), headers.clone());
        Box::pin(async move {
            let mut st = state.lock().await;
            let (b, err) = read_playlist(&env, &locator, &ua, &headers).await;
            let why = hls_protection(&b);
            if !why.is_empty() {
                return Rechecked { why, next: Duration::ZERO, error: None };
            }
            if let Err(e) = err {
                return Rechecked { why: String::new(), next: st.wait, error: Some(Error::msg(e)) };
            }
            learn(&mut st, &b);
            let variants = hls_variants(&b);
            let mut failed: Option<Error> = None;
            for i in 0..variants.len().min(HLS_VARIANTS_PER_CHECK) {
                let Some(addr) = variant_url(&locator, &variants[(st.turn + i) % variants.len()]) else { continue };
                // The master was checked on opening, and a new one may name somewhere new.
                if env.refuse_here
                    && Url::parse(&addr).map_or(true, |u| !same_host(&u, &locator))
                    && let Err(e) = check_opening(&addr, false).await
                {
                    failed = Some(e);
                    continue;
                }
                let (b, err) = read_playlist(&env, &addr, &ua, &headers).await;
                let why = hls_protection(&b);
                if !why.is_empty() {
                    return Rechecked { why, next: Duration::ZERO, error: None };
                }
                if let Err(e) = err {
                    failed = Some(Error::msg(e));
                    continue;
                }
                learn(&mut st, &b);
            }
            st.turn += HLS_VARIANTS_PER_CHECK;
            Rechecked { why: String::new(), next: st.wait, error: failed }
        })
    })
}

/// Runs FFmpeg to bring a stream to MPEG-TS without converting anything.
pub async fn relay(env: &Env, input: &[&str]) -> Result<Stream> {
    relay_as(env, input, &["-map", "0", "-c", "copy"]).await
}

/// As [`relay`], with these output options in place of a copy.
pub async fn relay_as(env: &Env, input: &[&str], output: &[&str]) -> Result<Stream> {
    let Some(ffmpeg) = env.programs.ffmpeg() else { return Err(Error::msg("FFmpeg is needed for this stream")) };
    let mut args: Vec<String> = ["-hide_banner", "-loglevel", "error", "-nostdin"].map(String::from).into();
    args.extend(input.iter().map(|s| (*s).to_string()));
    args.extend(output.iter().map(|s| (*s).to_string()));
    args.extend(["-f", "mpegts", "pipe:1"].map(String::from));
    let mut cmd = env.programs.command(ffmpeg, &args);
    // FFmpeg takes a proxy from its environment, and the gate is on this machine.
    cmd.env("no_proxy", "127.0.0.1");
    cmd.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).kill_on_drop(true);
    let mut child = cmd.spawn()?;
    let stdout = child.stdout.take().ok_or_else(|| Error::msg("the process has no output"))?;
    let tail = Arc::new(StderrTail::default());
    if let Some(mut err) = child.stderr.take() {
        let tail = tail.clone();
        tokio::spawn(async move {
            let mut buf = [0u8; 4096];
            while let Ok(n) = err.read(&mut buf).await {
                if n == 0 {
                    break;
                }
                tail.write(&buf[..n]);
            }
        });
    }
    let reader: ByteStream = Box::pin(ProcStream::new(child, stdout, "ffmpeg", tail));
    Ok(guarded(reader))
}

/// What a process prints at its end is kept for the log, whatever it prints.
const STDERR_KEEP: usize = 8 << 10;

/// Keeps the end of what a process prints, whatever it prints.
#[derive(Debug, Default)]
pub struct StderrTail {
    b: Mutex<Vec<u8>>,
}

impl StderrTail {
    /// Adds what the process printed.
    pub fn write(&self, mut p: &[u8]) {
        let Ok(mut b) = self.b.lock() else { return };
        if p.len() >= STDERR_KEEP {
            b.clear();
            p = &p[p.len() - STDERR_KEEP..];
        }
        b.extend_from_slice(p);
        if b.len() > 2 * STDERR_KEEP {
            let from = b.len() - STDERR_KEEP;
            b.drain(..from);
        }
    }

    /// The end of it, as text.
    pub fn text(&self) -> String {
        let Ok(b) = self.b.lock() else { return String::new() };
        let b = if b.len() > STDERR_KEEP { &b[b.len() - STDERR_KEEP..] } else { &b[..] };
        String::from_utf8_lossy(b).trim().to_string()
    }

    /// How many bytes are held.
    pub fn held(&self) -> usize {
        self.b.lock().map_or(0, |b| b.len())
    }
}

/// How a process's end is told: a warning when it ended by itself and failed, else for debugging only.
pub fn end_level(ended_by_itself: bool, caller_left: bool, failed: bool) -> tracing::Level {
    if ended_by_itself && !caller_left && failed { tracing::Level::WARN } else { tracing::Level::DEBUG }
}

/// A process's output as a stream; dropping it stops the process and says how it ended.
struct ProcStream {
    inner: ReaderStream<ChildStdout>,
    child: Option<Child>,
    what: &'static str,
    stderr: Arc<StderrTail>,
    started: Instant,
    ended: AtomicBool,
}

impl ProcStream {
    fn new(child: Child, stdout: ChildStdout, what: &'static str, stderr: Arc<StderrTail>) -> Self {
        // A packet is 188 bytes; this is a few hundred of them at once, so a busy stream isn't a busy loop.
        ProcStream {
            inner: ReaderStream::with_capacity(stdout, 188 * 348),
            child: Some(child),
            what,
            stderr,
            started: Instant::now(),
            ended: AtomicBool::new(false),
        }
    }
}

impl FStream for ProcStream {
    type Item = io::Result<Bytes>;
    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let p = Pin::new(&mut self.inner).poll_next(cx);
        if matches!(p, Poll::Ready(None | Some(Err(_)))) {
            self.ended.store(true, Ordering::Relaxed);
        }
        p
    }
}

impl Drop for ProcStream {
    fn drop(&mut self) {
        let Some(mut child) = self.child.take() else { return };
        let ended = self.ended.load(Ordering::Relaxed);
        let (what, stderr, started) = (self.what, self.stderr.clone(), self.started);
        let _ = child.start_kill();
        // Waiting for it is for the log, and for not leaving it a zombie; neither is the caller's to wait for.
        if let Ok(h) = tokio::runtime::Handle::try_current() {
            h.spawn(async move {
                let status = child.wait().await;
                let err = match &status {
                    Ok(s) if s.success() => None,
                    Ok(s) => Some(format!("{s}")),
                    Err(e) => Some(e.to_string()),
                };
                let ran = format!("{:?}", started.elapsed());
                let err_text = err.clone().unwrap_or_default();
                if end_level(ended, false, err.is_some()) == tracing::Level::WARN {
                    tracing::warn!(topic = "tuner", process = what, err = %err_text, stderr = %stderr.text(), ran = %ran, "process ended");
                } else {
                    tracing::debug!(topic = "tuner", process = what, err = %err_text, stderr = %stderr.text(), ran = %ran, "process ended");
                }
            });
        }
    }
}

/// The header for a login.
pub fn basic_auth(user: &str, pass: &str) -> Headers {
    if user.is_empty() {
        return Vec::new();
    }
    let token = base64::engine::general_purpose::STANDARD.encode(format!("{user}:{pass}"));
    vec![("Authorization".into(), format!("Basic {token}"))]
}

/// Says what a stream's refusal means, and what might help.
pub fn stream_status_error(status: &str, code: u16) -> Error {
    let m = match code {
        401 | 403 => format!(
            "the stream refused this server ({status}). The link may have expired, so refreshing the playlist can help, or the provider may want a particular user agent or referrer"
        ),
        404 | 410 => format!("the stream isn't there any more ({status}). The playlist may be out of date: refresh it"),
        c if c >= 500 => format!("the provider's server had a problem ({status}). Try again in a moment"),
        _ => format!("the stream answered {status}"),
    };
    Error::Msg(scrub(&m))
}

#[cfg(test)]
mod tests;
