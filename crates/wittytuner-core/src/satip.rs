// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 WittyWilla and contributors

//! SAT>IP (SES specification 1.2.2): servers announce themselves over SSDP and tune from an RTSP address
//! such as
//!
//! ```text
//! rtsp://server/?src=1&freq=11362&pol=h&msys=dvbs2&mtype=8psk&sr=22000&fec=23&pids=0,17,18
//! ```
//!
//! FFmpeg speaks the RTSP. A relay copies its output to MPEG-TS, so the guard sees every packet.

use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use async_trait::async_trait;
use futures_util::StreamExt;
use quick_xml::Reader;
use quick_xml::events::Event;

use crate::error::{EncryptedError, Error, Result};
use crate::iptv::{parse_m3u, relay};
use crate::network::{PROBE_AT_ONCE, first_non_empty, http_err, no_redirect_client, ssdp_search, status_line};
use crate::scanmux::scan_mux;
use crate::tuner::{Channel, Config, Driver, Env, Field, Found, Info, Progress, ProgressFn, ScanOptions, Source, Stream};

#[cfg(test)]
mod tests;

/// The most of a channel list that is read.
const MAX_PLAYLIST: usize = 64 << 20;

/// The drivers this module registers.
pub fn drivers() -> Vec<Driver> {
    vec![
        Driver::new(
            "satip",
            "SAT>IP",
            "untested",
            "Satellite, terrestrial and cable from a SAT>IP server. Built from the published specification and not yet tried with a real server.",
            vec![
                Field::new("server", "Server address", "text").required().help("Such as 192.168.1.60."),
                Field::new("playlist", "Channel list address (M3U)", "url").help("Optional. Many servers offer one."),
                Field::new("transponders", "Transponders to scan", "textarea").help(
                    "One tuning per line, as SAT>IP parameters: src=1&freq=11362&pol=h&msys=dvbs2&mtype=8psk&sr=22000&fec=23. No lists are included: see your satellite's or provider's published details.",
                ),
                Field::new("transport", "Transport", "select").options(&["udp", "tcp"]).default_value("udp"),
            ],
            |c, e| {
                let host = c.opt("server").trim().to_string();
                if host.is_empty() || host.contains(['/', '?', '#', '@', ' ']) {
                    return Err(Error::msg("the server is an address such as 192.168.1.60"));
                }
                Ok(Box::new(Satip { cfg: c, env: e, host }))
            },
        )
        .scanning(),
    ]
}

/// A SAT>IP server.
pub struct Satip {
    cfg: Config,
    env: Env,
    host: String,
}

/// Tuning parameters as a query: keys in order, values as given (Go's url.Values).
pub type Tuning = BTreeMap<String, Vec<String>>;

fn bad_escape(s: &str) -> bool {
    let b = s.as_bytes();
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && !(i + 2 < b.len() && b[i + 1].is_ascii_hexdigit() && b[i + 2].is_ascii_hexdigit()) {
            return true;
        }
        i += 1;
    }
    false
}

/// Accepts only SAT>IP's own parameters, so a line in the settings cannot add other options to the address.
pub fn check_tuning(line: &str) -> Result<Tuning> {
    let raw = line.trim().trim_start_matches('?');
    if bad_escape(raw) || raw.contains(';') {
        return Err(Error::msg(format!("could not read {line:?}")));
    }
    let mut q = Tuning::new();
    for (k, v) in url::form_urlencoded::parse(raw.as_bytes()) {
        q.entry(k.into_owned()).or_default().push(v.into_owned());
    }
    const ALLOWED: [&str; 19] = [
        "src", "fe", "freq", "pol", "ro", "msys", "mtype", "plts", "sr", "fec", "bw", "tmode", "gi", "plp", "t2id", "sm", "c2tft", "ds",
        "specinv",
    ];
    for k in q.keys() {
        if !ALLOWED.contains(&k.to_lowercase().as_str()) {
            return Err(Error::msg(format!("{k:?} is not a SAT>IP tuning setting")));
        }
    }
    if get(&q, "freq").is_empty() {
        return Err(Error::msg(format!("{line:?} has no freq")));
    }
    Ok(q)
}

/// The first value of a key, or "".
fn get<'a>(q: &'a Tuning, k: &str) -> &'a str {
    q.get(k).and_then(|v| v.first()).map(String::as_str).unwrap_or("")
}

impl Satip {
    /// A server at `host` with these settings.
    pub fn new(cfg: Config, env: Env, host: String) -> Self {
        Satip { cfg, env, host }
    }

    /// The RTSP address that tunes `tuning` and asks for `pids`.
    pub fn tune_url(&self, tuning: &Tuning, pids: &str) -> String {
        // Commas stay literal: servers expect pids=0,17,18.
        let mut ser = url::form_urlencoded::Serializer::new(String::new());
        for (k, vs) in tuning {
            for v in vs {
                ser.append_pair(k, v);
            }
        }
        format!("rtsp://{}/?{}&pids={pids}", self.host, ser.finish())
    }

    fn input(&self, addr: &str) -> Vec<String> {
        let transport = first_non_empty(&[self.cfg.opt("transport"), "udp"]);
        ["-rtsp_transport", transport, "-protocol_whitelist", "rtsp,rtp,udp,tcp", "-i", addr].map(String::from).to_vec()
    }

    /// A channel list from the server is only a list of tunings of this server. It can't send FFmpeg to
    /// something else on the network.
    fn on_server(&self, u: &url::Url) -> bool {
        let host = match self.host.rsplit_once(':') {
            Some((h, p)) if p.chars().all(|c| c.is_ascii_digit()) && !h.is_empty() && (!h.contains(':') || h.starts_with('[')) => h,
            _ => &self.host,
        };
        u.username().is_empty()
            && u.password().is_none()
            && u.host_str().is_some_and(|h| h.trim_matches(['[', ']']).eq_ignore_ascii_case(host.trim_matches(['[', ']'])))
    }
}

#[async_trait]
impl Source for Satip {
    fn info(&self) -> Info {
        Info { driver: "satip".into(), name: self.cfg.name.clone(), detail: self.host.clone(), ..Default::default() }
    }

    /// Reads the server's M3U when there is one. Otherwise channels come from a scan.
    async fn channels(&self) -> Result<Vec<Channel>> {
        let addr = self.cfg.opt("playlist").trim();
        if addr.is_empty() {
            return Ok(Vec::new());
        }
        let res = self.env.http.get(addr).send().await.map_err(|e| Error::msg(http_err(&e)))?;
        if res.status() != reqwest::StatusCode::OK {
            return Err(Error::msg(format!("the SAT>IP server's channel list couldn't be read ({})", status_line(res.status()))));
        }
        let mut body = Vec::new();
        let mut s = res.bytes_stream();
        while let Some(c) = s.next().await {
            let c = c.map_err(|e| Error::msg(http_err(&e)))?;
            body.extend_from_slice(&c[..c.len().min(MAX_PLAYLIST - body.len())]);
            if body.len() >= MAX_PLAYLIST {
                break;
            }
        }
        let m = parse_m3u(body.as_slice())?;
        Ok(m.entries.into_iter().map(|e| e.channel).collect())
    }

    /// Tunes each transponder in turn and reads what is on it.
    async fn scan(&self, _o: ScanOptions, progress: ProgressFn<'_>) -> Result<Vec<Channel>> {
        let lines: Vec<&str> =
            self.cfg.opt("transponders").split('\n').map(str::trim).filter(|l| !l.is_empty() && !l.starts_with('#')).collect();
        if lines.is_empty() {
            let ch = self.channels().await?;
            // An address that lists nothing yet isn't a fault; having neither is.
            if ch.is_empty() && self.cfg.opt("playlist").is_empty() {
                return Err(Error::msg("add transponders or a channel list address first"));
            }
            return Ok(ch);
        }
        if lines.len() > crate::dvb::MAX_TRANSPONDERS {
            return Err(Error::msg("that is more transponders than one scan takes"));
        }
        if self.env.ffmpeg().is_none() {
            return Err(Error::msg("FFmpeg is needed to scan"));
        }
        let mut out: Vec<Channel> = Vec::new();
        for (i, line) in lines.iter().enumerate() {
            let q = check_tuning(line)?;
            progress(Progress {
                percent: (i * 100 / lines.len()) as i64,
                found: out.len() as i64,
                message: format!("Transponder {}", get(&q, "freq")),
            });
            let input = self.input(&self.tune_url(&q, "all"));
            let input: Vec<&str> = input.iter().map(String::as_str).collect();
            let mut st = relay(&self.env, &input).await?;
            let found = match st.reader.take() {
                Some(r) => scan_mux(r, Duration::from_secs(12)).await,
                None => Vec::new(),
            };
            drop(st);
            for sv in found {
                let pids: BTreeSet<u16> = [0u16, 17, 18].into_iter().chain(sv.pids.iter().copied()).collect();
                let ps = pids.iter().map(u16::to_string).collect::<Vec<_>>().join(",");
                out.push(Channel {
                    id: format!("{}-{}", get(&q, "freq"), sv.program),
                    number: sv.number(&(out.len() + 1).to_string()),
                    name: sv.name.clone(),
                    group: sv.provider.clone(),
                    hd: sv.hd,
                    radio: sv.radio,
                    encrypted: sv.encrypted.clone(),
                    checked: true,
                    program: sv.program as i64,
                    locator: self.tune_url(&q, &ps),
                    ..Default::default()
                });
            }
        }
        progress(Progress { percent: 100, found: out.len() as i64, message: String::new() });
        Ok(out)
    }

    async fn open(&self, ch: &Channel) -> Result<Stream> {
        if !ch.encrypted.is_empty() {
            return Err(Error::Encrypted(EncryptedError { channel: ch.name.clone(), why: ch.encrypted.clone() }));
        }
        let u = match url::Url::parse(&ch.locator) {
            Ok(u) if u.scheme() == "rtsp" => u,
            _ => return Err(Error::msg("this channel's tuning address is not usable")),
        };
        if !self.on_server(&u) {
            return Err(Error::msg("this channel's tuning address isn't on its server"));
        }
        let input = self.input(&ch.locator);
        let input: Vec<&str> = input.iter().map(String::as_str).collect();
        relay(&self.env, &input).await
    }
}

/// Finds servers on the network.
pub async fn discover(env: Env) -> Vec<Found> {
    let locs = ssdp_search("urn:ses-com:device:SatIPServer:1", Duration::from_millis(1500), "0.0.0.0:0".parse().unwrap()).await;
    let slots = std::sync::Arc::new(tokio::sync::Semaphore::new(PROBE_AT_ONCE));
    let jobs = locs.iter().map(|loc| {
        let (slots, env) = (slots.clone(), env.clone());
        async move {
            let u = url::Url::parse(loc).ok()?;
            let _p = slots.acquire().await.ok()?;
            let (name, caps) = describe(&env, loc).await;
            let host = u.host_str().unwrap_or_default().trim_matches(['[', ']']).to_string();
            Some(Found {
                driver: "satip".into(),
                name: first_non_empty(&[&name, "SAT>IP server"]).to_string(),
                detail: format!("{caps} {host}").trim().to_string(),
                options: [("server".to_string(), host)].into(),
            })
        }
    });
    futures_util::future::join_all(jobs).await.into_iter().flatten().collect()
}

/// Asks a server's description for its name and what it can receive. It is asked without following
/// redirects: a server may name itself and nothing else.
pub async fn describe(_env: &Env, loc: &str) -> (String, String) {
    let client = no_redirect_client(Duration::from_secs(2));
    let Ok(res) = client.get(loc).send().await else { return Default::default() };
    if res.status() != reqwest::StatusCode::OK {
        return Default::default();
    }
    let mut body = Vec::new();
    let mut s = res.bytes_stream();
    while let Some(Ok(c)) = s.next().await {
        body.extend_from_slice(&c[..c.len().min((1 << 20) - body.len())]);
        if body.len() >= 1 << 20 {
            break;
        }
    }
    parse_description(&body).unwrap_or_default()
}

/// Reads `root/device/friendlyName` and `root/device/X_SATIPCAP` out of a UPnP description.
fn field_of<'a>(path: &[String], name: &'a mut String, caps: &'a mut String) -> Option<&'a mut String> {
    match path {
        [_, device, field] if device == "device" && field == "friendlyName" => Some(name),
        [_, device, field] if device == "device" && field == "X_SATIPCAP" => Some(caps),
        _ => None,
    }
}

fn parse_description(xml: &[u8]) -> Option<(String, String)> {
    let mut r = Reader::from_reader(xml);
    let mut path: Vec<String> = Vec::new();
    let (mut name, mut caps) = (String::new(), String::new());
    let mut buf = Vec::new();
    loop {
        match r.read_event_into(&mut buf).ok()? {
            Event::Start(e) => path.push(e.local_name().into_inner().to_string()),
            Event::End(_) => {
                path.pop();
            }
            // Text comes in pieces around `&...;` and CDATA sections.
            Event::Text(t) => {
                if let Some(into) = field_of(&path, &mut name, &mut caps) {
                    into.push_str(&t);
                }
            }
            Event::CData(t) => {
                if let Some(into) = field_of(&path, &mut name, &mut caps) {
                    into.push_str(&t);
                }
            }
            Event::GeneralRef(t) => {
                if let Some(into) = field_of(&path, &mut name, &mut caps) {
                    crate::xmltv::push_entity(into, &t);
                }
            }
            Event::Eof => break,
            _ => {}
        }
        buf.clear();
    }
    Some((name, caps))
}
