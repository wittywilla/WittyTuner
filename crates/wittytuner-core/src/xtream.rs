// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 WittyWilla and contributors

//! Xtream-style panels: an IPTV provider's account, reached through the player API many providers run.
//! The channel list comes as JSON rather than a playlist, which carries what a playlist often leaves
//! out: categories, guide ids and how far back each channel's archive goes. Streams are opened as an
//! IPTV playlist's are, under the same rules.

use std::collections::HashMap;
use std::sync::Mutex;

use async_trait::async_trait;
use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, utf8_percent_encode};
use serde::{Deserialize, Deserializer};
use serde_json::value::RawValue;
use url::Url;

use crate::catchup::{MAX_CATCHUP_DAYS, XC};
use crate::error::{EncryptedError, Error, Result};
use crate::helperenv::{check_reach, local_playlist};
use crate::iptv::{MAX_ENTRIES, check_stream_url, first_non_empty, open_address};
use crate::noaddress::reqwest_error;
use crate::tuner::{Channel, Config, Driver, Env, Field, Info, ProgressFn, ScanOptions, Source, Stream, no_scan, web_logo};

/// The drivers this module registers: `xtream`.
pub fn drivers() -> Vec<Driver> {
    vec![Driver::new(
        "xtream",
        "IPTV provider account (Xtream Codes API)",
        "mock",
        "Channels, guide and catch-up from an IPTV provider's account on an Xtream Codes-style panel. Bring your own account: none is included. Tried against a stand-in panel only.",
        vec![
            Field::new("url", "Server address", "url").required().help("The provider's address, such as http://provider.example:8080."),
            Field::new("username", "User name", "text").required(),
            Field::new("password", "Password", "password").required(),
            Field::new("output", "Stream format", "select")
                .default_value("ts")
                .options(&["ts", "m3u8"])
                .help("MPEG-TS suits most providers; some only send HLS."),
            Field::new("userAgent", "User agent", "text").help("Optional. A few providers ask for a particular one."),
        ],
        build,
    )]
}

fn build(c: Config, e: Env) -> Result<Box<dyn Source>> {
    let base = xtream_server(c.opt("url"))?;
    let ext = c.opt("output").to_string();
    if ext != "ts" && ext != "m3u8" {
        return Err(Error::msg("the stream format is ts or m3u8"));
    }
    let (user, pass) = (c.opt("username").to_string(), c.opt("password").to_string());
    let local = local_playlist(&base);
    Ok(Box::new(Xtream { cfg: c, env: e, local, base, user, pass, ext, max_streams: Mutex::new(0) }))
}

/// A panel's address as the owner typed it, without what people often paste along with it: a trailing
/// slash or the API's own file name.
pub fn xtream_server(raw: &str) -> Result<String> {
    let mut addr = raw.trim().trim_end_matches('/').to_string();
    for file in ["/player_api.php", "/get.php", "/xmltv.php"] {
        if let Some(a) = addr.strip_suffix(file) {
            addr = a.to_string();
        }
    }
    let wrong = || Error::msg("the server address is an http:// or https:// address, such as http://provider.example:8080");
    let u = Url::parse(&addr).map_err(|_| wrong())?;
    if u.host_str().is_none_or(str::is_empty)
        || (u.scheme() != "http" && u.scheme() != "https")
        || !u.username().is_empty()
        || u.password().is_some()
        || u.query().is_some()
    {
        return Err(wrong());
    }
    let host = match u.port() {
        Some(p) => format!("{}:{p}", u.host_str().unwrap_or("")),
        None => u.host_str().unwrap_or("").to_string(),
    };
    let base = format!("{}://{}{}", u.scheme(), host, u.path().strip_suffix('/').unwrap_or(u.path()));
    // The owner typed it, so it may be at home; never anywhere no stream may come from.
    check_stream_url(&base, true)?;
    Ok(base)
}

struct Xtream {
    cfg: Config,
    env: Env,
    base: String,
    user: String,
    pass: String,
    ext: String,
    /// The panel is on the owner's own network.
    local: bool,
    max_streams: Mutex<i64>,
}

/// What a query value is escaped like (Go's QueryEscape): unreserved stay, a space is a plus.
const QUERY: &AsciiSet = &NON_ALPHANUMERIC.remove(b'-').remove(b'_').remove(b'.').remove(b'~');
/// What a path segment is escaped like (Go's PathEscape).
const SEGMENT: &AsciiSet = &NON_ALPHANUMERIC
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

fn query_escape(s: &str) -> String {
    utf8_percent_encode(s, QUERY).to_string().replace("%20", "+")
}

const REFUSED: &str = "the provider refused that username or password";
const MAX_ACCOUNT: usize = 1 << 20;
/// Far more than the biggest channel list, which is read as it comes.
const MAX_LIST: usize = 256 << 20;

impl Xtream {
    fn query(&self, action: &str) -> String {
        // Values encode sorted by key, as Go's url.Values does.
        let mut q = String::new();
        if !action.is_empty() {
            q.push_str(&format!("action={}&", query_escape(action)));
        }
        q.push_str(&format!("password={}&username={}", query_escape(&self.pass), query_escape(&self.user)));
        q
    }

    /// For the panel's API. The host builds the client (helperenv::helper_env_for("xtream", ..) gives one
    /// that follows no redirect to this machine); a panel on the internet is also checked here before it
    /// is asked, so it can't be a literal address of this machine.
    fn client(&self) -> Result<reqwest::Client> {
        if !self.local {
            check_reach(false, &self.base)?;
        }
        Ok(self.env.http.clone())
    }

    /// Asks the panel one question. Its answer can hold the login, so nothing it says, and no address,
    /// goes into an error.
    async fn api(&self, action: &str) -> Result<reqwest::Response> {
        let url = format!("{}/player_api.php?{}", self.base, self.query(action));
        let mut req = self.client()?.get(url);
        let ua = self.cfg.opt("userAgent");
        if !ua.is_empty() {
            req = req.header("User-Agent", ua);
        }
        let res =
            req.send().await.map_err(|e| Error::msg(format!("the provider could not be reached: {}", reqwest_error(&e))))?;
        let code = res.status().as_u16();
        if code == 401 || code == 403 {
            self.refused("refused");
            return Err(Error::msg(REFUSED));
        }
        if code != 200 {
            return Err(Error::msg(format!("the provider answered {}", res.status())));
        }
        Ok(res)
    }

    /// Says the provider turned the account away, so the owner sees why channels stopped. Only the
    /// tuner's name and why: never the login, nor the panel's address, which can carry it.
    fn refused(&self, why: &str) {
        tracing::warn!(topic = "tuner", tuner = %self.cfg.name, why, "the IPTV provider refused the account");
    }

    /// Checks the login, and learns how many streams it may have at once.
    async fn account(&self) -> Result<()> {
        let res = self.api("").await?;
        let body = read_limited(res, MAX_ACCOUNT).await?;
        // Panels answer a wrong login in several ways: with auth 0, with nothing, or with an empty list.
        if matches!(String::from_utf8_lossy(&body).trim(), "" | "[]" | "{}" | "null") {
            self.refused("refused");
            return Err(Error::msg(REFUSED));
        }
        #[derive(Deserialize)]
        struct Info {
            #[serde(default)]
            auth: FlexInt,
            #[serde(default)]
            status: FlexString,
            #[serde(default)]
            max_connections: FlexInt,
        }
        #[derive(Deserialize)]
        struct Account {
            user_info: Option<Info>,
        }
        let acct: Account = serde_json::from_slice(&body).map_err(|_| Error::msg("that address didn't answer as an Xtream Codes panel"))?;
        let Some(u) = acct.user_info.filter(|u| u.auth.0 != 0) else {
            self.refused("refused");
            return Err(Error::msg(REFUSED));
        };
        let st = u.status.0.to_lowercase();
        let why = match st.as_str() {
            "expired" => Some("the provider says this account has expired"),
            "banned" => Some("the provider says this account is banned"),
            "disabled" => Some("the provider says this account is disabled"),
            _ => None,
        };
        if let Some(why) = why {
            self.refused(&st);
            return Err(Error::msg(why));
        }
        *self.max_streams.lock().unwrap_or_else(|e| e.into_inner()) = u.max_connections.0.max(0);
        Ok(())
    }

    async fn categories(&self) -> Result<HashMap<String, String>> {
        let res = self.api("get_live_categories").await?;
        // Category names only label channels, so a panel that sends something odd instead of a list
        // still gives its channels, without groups.
        let Ok(body) = read_limited(res, MAX_ACCOUNT * 8).await else { return Ok(HashMap::new()) };
        #[derive(Deserialize)]
        struct Category {
            #[serde(default)]
            category_id: FlexString,
            #[serde(default)]
            category_name: FlexString,
        }
        let list: Vec<Category> = serde_json::from_slice(&body).unwrap_or_default();
        Ok(list
            .into_iter()
            .filter(|c| !c.category_id.0.is_empty())
            .map(|c| (c.category_id.0, c.category_name.0.trim().to_string()))
            .collect())
    }

    /// Reads the channel list one channel at a time, as it arrives: a big provider lists tens of
    /// thousands, and the whole answer is never held at once.
    async fn streams(&self, mut each: impl FnMut(XtreamStream)) -> Result<()> {
        let res = self.api("get_live_streams").await?;
        let mut els = Elements::new(res, MAX_LIST);
        els.open().await?;
        while let Some(raw) = els.next().await? {
            let s: XtreamStream = if raw.trim_ascii() == b"null" {
                XtreamStream::default()
            } else {
                serde_json::from_slice(&raw).map_err(|_| Error::msg("the provider's channel list was cut short or can't be read"))?
            };
            each(s);
        }
        Ok(())
    }

    fn live_url(&self, id: &str) -> String {
        let e = |s: &str| utf8_percent_encode(s, SEGMENT).to_string();
        format!("{}/live/{}/{}/{}.{}", self.base, e(&self.user), e(&self.pass), e(id), self.ext)
    }
}

#[derive(Deserialize, Default)]
struct XtreamStream {
    #[serde(default)]
    num: FlexString,
    #[serde(default)]
    name: FlexString,
    #[serde(default, rename = "stream_type")]
    kind: FlexString,
    #[serde(default, rename = "stream_id")]
    id: FlexString,
    #[serde(default, rename = "stream_icon")]
    icon: FlexString,
    #[serde(default, rename = "epg_channel_id")]
    epg_id: FlexString,
    #[serde(default, rename = "category_id")]
    category: FlexString,
    #[serde(default, rename = "tv_archive")]
    archive: FlexInt,
    #[serde(default, rename = "tv_archive_duration")]
    archive_for: FlexInt,
}

#[async_trait]
impl Source for Xtream {
    fn info(&self) -> Info {
        let max = *self.max_streams.lock().unwrap_or_else(|e| e.into_inner());
        Info {
            driver: "xtream".into(),
            name: self.cfg.name.clone(),
            detail: self.base.clone(),
            max_streams: max,
            guide_url: format!("{}/xmltv.php?{}", self.base, self.query("")),
        }
    }

    async fn channels(&self) -> Result<Vec<Channel>> {
        self.account().await?;
        let groups = self.categories().await?;
        let mut out: Vec<Channel> = Vec::new();
        self.streams(|s| {
            let id = s.id.0.trim().to_string();
            if id.is_empty() || out.len() >= MAX_ENTRIES {
                return;
            }
            let mut ch = Channel {
                number: first_non_empty(&[s.num.0.trim(), &id]),
                name: first_non_empty(&[s.name.0.trim(), &id]),
                group: groups.get(&s.category.0).cloned().unwrap_or_default(),
                logo: web_logo(&s.icon.0),
                epg_id: s.epg_id.0.trim().to_string(),
                radio: s.kind.0 == "radio_streams",
                locator: self.live_url(&id),
                id,
                ..Default::default()
            };
            if s.archive.0 == 1 && s.archive_for.0 > 0 {
                ch.catchup = XC.to_string();
                ch.catchup_days = s.archive_for.0.min(MAX_CATCHUP_DAYS);
            }
            out.push(ch);
        })
        .await?;
        if out.is_empty() {
            return Err(Error::msg("the provider lists no live channels for this account"));
        }
        Ok(out)
    }

    async fn scan(&self, _o: ScanOptions, p: ProgressFn<'_>) -> Result<Vec<Channel>> {
        no_scan(self, p).await
    }

    /// Plays a channel as an IPTV playlist's channel is played, catch-up included.
    async fn open(&self, ch: &Channel) -> Result<Stream> {
        open_address(&self.env, ch, self.local, self.cfg.opt("userAgent"), &Vec::new()).await
    }

    /// A provider's channels stay on its own server, where the account is.
    async fn check_locator(&self, locator: &str) -> Result<()> {
        let u = Url::parse(locator).ok().filter(|u| u.scheme() == "http" || u.scheme() == "https");
        let Some(u) = u else { return Err(Error::msg("that is not a stream address")) };
        let base = Url::parse(&self.base).map_err(Error::msg)?;
        let host = |u: &Url| match u.port() {
            Some(p) => format!("{}:{p}", u.host_str().unwrap_or("")),
            None => u.host_str().unwrap_or("").to_string(),
        };
        // Compared as Go compared them: the host with its port, as written (an explicit default port
        // counts, as it did there).
        if !host(&u).eq_ignore_ascii_case(&host(&base)) {
            return Err(Error::msg("streams stay on the provider's own server"));
        }
        check_stream_url(locator, self.local)
    }
}

/// Reads at most `limit` bytes of a response body.
async fn read_limited(mut res: reqwest::Response, limit: usize) -> Result<Vec<u8>> {
    let mut body = Vec::new();
    loop {
        match res.chunk().await {
            Ok(Some(chunk)) => {
                let room = limit - body.len();
                if chunk.len() >= room {
                    body.extend_from_slice(&chunk[..room]);
                    return Ok(body);
                }
                body.extend_from_slice(&chunk);
            }
            Ok(None) => return Ok(body),
            Err(e) => return Err(Error::msg(format!("the provider could not be reached: {}", reqwest_error(&e)))),
        }
    }
}

/// Cuts a JSON array into its elements as the body arrives, so the list is never held whole.
struct Elements {
    res: reqwest::Response,
    buf: Vec<u8>,
    pos: usize,
    read: usize,
    limit: usize,
    eof: bool,
}

fn cut_short() -> Error {
    Error::msg("the provider's channel list was cut short or can't be read")
}

impl Elements {
    fn new(res: reqwest::Response, limit: usize) -> Self {
        Elements { res, buf: Vec::new(), pos: 0, read: 0, limit, eof: false }
    }

    async fn fill(&mut self) -> bool {
        if self.eof {
            return false;
        }
        if self.pos > 0 {
            self.buf.drain(..self.pos);
            self.pos = 0;
        }
        match self.res.chunk().await {
            Ok(Some(c)) => {
                let room = self.limit - self.read;
                let take = c.len().min(room);
                self.buf.extend_from_slice(&c[..take]);
                self.read += take;
                if take < c.len() || self.read >= self.limit {
                    self.eof = true;
                }
                true
            }
            _ => {
                self.eof = true;
                false
            }
        }
    }

    /// The next byte that isn't white space, left in place.
    async fn peek(&mut self) -> Option<u8> {
        loop {
            while self.pos < self.buf.len() {
                let b = self.buf[self.pos];
                if !b.is_ascii_whitespace() {
                    return Some(b);
                }
                self.pos += 1;
            }
            if !self.fill().await {
                return None;
            }
        }
    }

    /// Reads the opening bracket.
    async fn open(&mut self) -> Result<()> {
        match self.peek().await {
            Some(b'[') => {
                self.pos += 1;
                Ok(())
            }
            _ => Err(Error::msg("the provider sent no channel list")),
        }
    }

    /// The next element's text, or None at the closing bracket.
    async fn next(&mut self) -> Result<Option<Vec<u8>>> {
        let first = match self.peek().await {
            Some(b) => b,
            None => return Err(cut_short()),
        };
        if first == b']' {
            self.pos += 1;
            return Ok(None);
        }
        if first == b',' {
            self.pos += 1;
            if self.peek().await.is_none() {
                return Err(cut_short());
            }
        }
        // Scan one value to its end.
        let (mut depth, mut in_str, mut esc) = (0usize, false, false);
        let mut i = self.pos;
        loop {
            if i >= self.buf.len() {
                let off = i - self.pos;
                if !self.fill().await {
                    return Err(cut_short());
                }
                i = self.pos + off;
                continue;
            }
            let b = self.buf[i];
            if in_str {
                if esc {
                    esc = false;
                } else if b == b'\\' {
                    esc = true;
                } else if b == b'"' {
                    in_str = false;
                    if depth == 0 {
                        i += 1;
                        break;
                    }
                }
            } else {
                match b {
                    b'"' => in_str = true,
                    b'{' | b'[' => depth += 1,
                    b'}' | b']' => {
                        if depth == 0 {
                            break; // the list's own end, after a bare value
                        }
                        depth -= 1;
                        if depth == 0 {
                            i += 1;
                            break;
                        }
                    }
                    b',' if depth == 0 => break,
                    _ => {}
                }
            }
            i += 1;
        }
        let el = self.buf[self.pos..i].to_vec();
        self.pos = i;
        match self.peek().await {
            Some(b',') | Some(b']') => Ok(Some(el)),
            _ => Err(cut_short()),
        }
    }
}

/// A JSON value panels send as a string one day and a number the next, or null. Anything else is read as
/// nothing, so one odd channel doesn't lose the list.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct FlexString(pub String);

impl<'de> Deserialize<'de> for FlexString {
    fn deserialize<D: Deserializer<'de>>(d: D) -> std::result::Result<Self, D::Error> {
        let raw = Box::<RawValue>::deserialize(d)?;
        let b = raw.get().trim();
        Ok(FlexString(match b.as_bytes().first() {
            None | Some(b'n') | Some(b'{') | Some(b'[') => String::new(),
            Some(b'"') => serde_json::from_str::<String>(b).map_err(serde::de::Error::custom)?,
            // a number or true/false, as written
            _ => b.to_string(),
        }))
    }
}

/// A number panels send as a number or as a string holding one: 5, "5", "5.0". What isn't a number is 0.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct FlexInt(pub i64);

impl<'de> Deserialize<'de> for FlexInt {
    fn deserialize<D: Deserializer<'de>>(d: D) -> std::result::Result<Self, D::Error> {
        let s = FlexString::deserialize(d)?;
        let lim = (1i64 << 53) as f64;
        Ok(FlexInt(match s.0.trim().parse::<f64>() {
            Ok(n) if (-lim..=lim).contains(&n) => n as i64,
            _ => 0,
        }))
    }
}

#[cfg(test)]
#[path = "testhttp.rs"]
mod testhttp;

#[cfg(test)]
#[path = "xtream_tests.rs"]
mod tests;
