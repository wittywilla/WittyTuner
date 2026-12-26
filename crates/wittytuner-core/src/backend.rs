// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 WittyWilla and contributors

//! External backends: TV servers that own the tuners and offer them over an open protocol. Two are
//! spoken here: an HTTP API with an M3U channel list and XMLTV guide, and SVDRP (text commands) with an
//! HTTP streaming plugin.

use std::time::Duration;

use async_trait::async_trait;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;
use tokio::time::timeout;
use url::Url;

use crate::error::EncryptedError;
use crate::error::{Error, Result};
use crate::iptv::{basic_auth, first_non_empty, open_http_stream, parse_m3u};
use crate::network::device_base;
use crate::noaddress::reqwest_error;
use crate::tuner::{Channel, Config, Driver, Env, Field, Headers, Info, ProgressFn, ScanOptions, Source, Stream, no_scan};

/// The most of a playlist that is read: far more than any real one.
const MAX_PLAYLIST: usize = 64 << 20;

/// The drivers this module registers: `backend`.
pub fn drivers() -> Vec<Driver> {
    vec![Driver::new(
        "backend",
        "Another TV server",
        "mock",
        "TV software you already run, here or on another computer, that has its own tuners. Its channels are taken over the network.",
        vec![
            Field::new("protocol", "How it shares its channels", "select")
                .required()
                .default_value("http-m3u")
                .options(&["http-m3u", "svdrp"])
                .labels(&["A channel list on a web address (M3U)", "SVDRP"])
                .help("The TV server's own settings or manual say which it offers."),
            Field::new("address", "Server address", "text").required().help("http://host:port for HTTP; host for SVDRP."),
            Field::new("username", "User name", "text"),
            Field::new("password", "Password", "password"),
            Field::new("playlistPath", "Channel list path", "text").default_value("/playlist/channels.m3u").help("HTTP only."),
            Field::new("guidePath", "Guide path", "text").default_value("/xmltv/channels").help("HTTP only."),
            Field::new("svdrpPort", "SVDRP port", "number").default_value("6419"),
            Field::new("streamPort", "Streaming port", "number")
                .default_value("3000")
                .help("SVDRP only: the HTTP streaming plugin's port."),
            Field::new("streams", "Streams at once", "number"),
        ],
        build,
    )]
}

fn build(c: Config, e: Env) -> Result<Box<dyn Source>> {
    if c.opt("protocol") == "svdrp" {
        let host = c.opt("address").trim().to_string();
        if host.is_empty() || host.contains(['/', '?', '#', '@', ' ']) {
            return Err(Error::msg("the SVDRP address is a host name or address"));
        }
        return Ok(Box::new(Backend { cfg: c, env: e, base: String::new(), host }));
    }
    let base = device_base(c.opt("address"))?;
    if !c.opt("playlistPath").starts_with('/') {
        return Err(Error::msg("the channel list path starts with /"));
    }
    Ok(Box::new(Backend { cfg: c, env: e, base, host: String::new() }))
}

struct Backend {
    cfg: Config,
    env: Env,
    base: String,
    host: String,
}

/// The host of a URL without the brackets an IPv6 address is written in.
fn hostname(u: &Url) -> String {
    u.host_str().unwrap_or("").trim_start_matches('[').trim_end_matches(']').to_string()
}

impl Backend {
    fn headers(&self) -> Headers {
        basic_auth(self.cfg.opt("username"), self.cfg.opt("password"))
    }

    /// Asks for the channel list: LSTC answers lines such as
    /// `250-1 Name;Provider:freq:params:src:rate:vpid:apid:tpid:ca:sid:nid:tid:rid`.
    async fn svdrp_channels(&self) -> Result<Vec<Channel>> {
        let port = first_non_empty(&[self.cfg.opt("svdrpPort"), "6419"]);
        let addr = if self.host.contains(':') { format!("[{}]:{port}", self.host) } else { format!("{}:{port}", self.host) };
        let conn = match timeout(Duration::from_secs(8), TcpStream::connect(&addr)).await {
            Ok(Ok(c)) => c,
            Ok(Err(e)) => return Err(Error::msg(format!("the TV server could not be reached: {e}"))),
            Err(_) => return Err(Error::msg("the TV server could not be reached: i/o timeout")),
        };
        let stream_port = first_non_empty(&[self.cfg.opt("streamPort"), "3000"]);
        let host = self.host.clone();
        // The whole conversation has twenty seconds.
        timeout(Duration::from_secs(20), async move {
            let (rd, mut wr) = conn.into_split();
            let mut r = BufReader::new(rd);
            let mut line = String::new();
            if r.read_line(&mut line).await.is_err() || !line.starts_with("220") {
                return Err(Error::msg("that does not answer like an SVDRP server"));
            }
            wr.write_all(b"LSTC\r\n").await?;
            let mut out = Vec::new();
            loop {
                line.clear();
                if r.read_line(&mut line).await? == 0 {
                    return Err(Error::Io(std::io::ErrorKind::UnexpectedEof.into()));
                }
                let l = line.trim_end_matches(['\r', '\n']);
                if l.len() < 4 || !l.is_char_boundary(4) {
                    continue;
                }
                if !l.starts_with("250") {
                    return Err(Error::msg(format!("the server said: {l}")));
                }
                if let Some(c) = parse_svdrp_channel(&l[4..], &host, &stream_port) {
                    out.push(c);
                }
                if l.as_bytes()[3] == b' ' {
                    break;
                }
            }
            let _ = wr.write_all(b"QUIT\r\n").await;
            Ok(out)
        })
        .await
        .map_err(|_| Error::msg("i/o timeout"))?
    }
}

#[async_trait]
impl Source for Backend {
    fn info(&self) -> Info {
        let mut i = Info {
            driver: "backend".into(),
            name: self.cfg.name.clone(),
            detail: first_non_empty(&[&self.base, &self.host]),
            max_streams: self.cfg.opt("streams").parse().unwrap_or(0),
            ..Default::default()
        };
        if !self.base.is_empty() {
            i.guide_url = format!("{}{}", self.base, self.cfg.opt("guidePath"));
        }
        i
    }

    fn guide_headers(&self) -> Headers {
        self.headers()
    }

    async fn channels(&self) -> Result<Vec<Channel>> {
        if !self.host.is_empty() {
            return self.svdrp_channels().await;
        }
        let mut req = self.env.http.get(format!("{}{}", self.base, self.cfg.opt("playlistPath")));
        for (k, v) in self.headers() {
            req = req.header(k, v);
        }
        let res = req.send().await.map_err(|e| Error::msg(format!("the TV server could not be reached: {}", reqwest_error(&e))))?;
        let status = res.status();
        if status.as_u16() == 401 || status.as_u16() == 403 {
            return Err(Error::msg("the TV server refused the user name and password"));
        }
        if status.as_u16() != 200 {
            return Err(Error::msg(format!("the TV server answered {status}")));
        }
        let body = read_limited(res, MAX_PLAYLIST).await?;
        let m = parse_m3u(&body[..])?;
        let base = Url::parse(&self.base).ok();
        let base_host = base.as_ref().map(hostname).unwrap_or_default();
        let mut out = Vec::with_capacity(m.entries.len());
        for e in m.entries {
            // Stream addresses must stay on the TV server's own host; those from a playlist with embedded
            // passwords are not kept in that form.
            let Ok(mut u) = Url::parse(&e.url) else { continue };
            if hostname(&u) != base_host {
                continue;
            }
            let _ = u.set_username("");
            let _ = u.set_password(None);
            let mut c = e.channel;
            c.locator = u.to_string();
            out.push(c);
        }
        if out.is_empty() {
            return Err(Error::msg("no channels came from the TV server"));
        }
        Ok(out)
    }

    async fn scan(&self, _o: ScanOptions, p: ProgressFn<'_>) -> Result<Vec<Channel>> {
        no_scan(self, p).await
    }

    async fn open(&self, ch: &Channel) -> Result<Stream> {
        if !ch.encrypted.is_empty() {
            return Err(Error::Encrypted(EncryptedError { channel: ch.name.clone(), why: ch.encrypted.clone() }));
        }
        open_http_stream(&self.env, ch, "", &self.headers()).await
    }

    async fn check_locator(&self, locator: &str) -> Result<()> {
        let not_stream = || Error::msg("that is not a stream address");
        let u = Url::parse(locator).map_err(|_| not_stream())?;
        if u.scheme() != "http" && u.scheme() != "https" {
            return Err(not_stream());
        }
        let host = if self.host.is_empty() { Url::parse(&self.base).map(|b| hostname(&b)).map_err(Error::msg)? } else { self.host.clone() };
        if !hostname(&u).eq_ignore_ascii_case(&host) {
            return Err(Error::msg("streams stay on the TV server's own host"));
        }
        Ok(())
    }
}

/// Reads at most `limit` bytes of a response body, as the Go code did with a limited reader.
async fn read_limited(mut res: reqwest::Response, limit: usize) -> Result<Vec<u8>> {
    let mut body = Vec::new();
    while let Some(chunk) =
        res.chunk().await.map_err(|e| Error::msg(format!("the TV server could not be reached: {}", reqwest_error(&e))))?
    {
        let room = limit - body.len();
        if chunk.len() >= room {
            body.extend_from_slice(&chunk[..room]);
            break;
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

/// Reads one SVDRP channel line (after "250-"): `number name;group:freq:params:src:rate:vpid:apid:tpid:ca:sid:nid:tid:rid`.
pub fn parse_svdrp_channel(s: &str, host: &str, port: &str) -> Option<Channel> {
    let (number, rest) = s.split_once(' ')?;
    let f: Vec<&str> = rest.split(':').collect();
    if f.len() < 13 {
        return None;
    }
    let mut name = f[0];
    let mut group = "";
    if let Some((n, p)) = name.split_once(';') {
        name = n;
        group = p;
    }
    if let Some((n, _)) = name.split_once(',') {
        name = n;
    }
    // source-nid-tid-sid(-rid) identifies a channel in VDR's own notation.
    let mut id = format!("{}-{}-{}-{}", f[3], f[10], f[11], f[9]);
    if f[12] != "0" && !f[12].is_empty() {
        id.push('-');
        id.push_str(f[12]);
    }
    let hostport = if host.contains(':') { format!("[{host}]:{port}") } else { format!("{host}:{port}") };
    let locator = match Url::parse(&format!("http://{hostport}")) {
        Ok(mut u) => {
            u.set_path(&format!("/TS/{id}"));
            u.to_string()
        }
        Err(_) => format!("http://{hostport}/TS/{id}"),
    };
    let mut c = Channel {
        id,
        number: number.to_string(),
        name: name.to_string(),
        group: group.to_string(),
        checked: true,
        program: f[9].parse().unwrap_or(0),
        locator,
        ..Default::default()
    };
    if f[8] != "0" && !f[8].is_empty() {
        c.encrypted = "the TV server lists a conditional access system for it".into();
    }
    if f[5] == "0" {
        c.radio = true;
    }
    Some(c)
}

#[cfg(test)]
#[path = "backend_tests.rs"]
mod tests;
