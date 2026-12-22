// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 WittyWilla and contributors

//! What stands between FFmpeg and a live stream over HTTP. Left to itself FFmpeg asks for the key of an
//! encrypted HLS playlist the moment it sees one: no option of its HLS demuxer turns that off. It also makes
//! its own connections, so it would go wherever a playlist or a redirect sends it.
//!
//! So FFmpeg is pointed at a gate instead: a small server on this machine's loopback address, for that one
//! stream. Every playlist FFmpeg reads has been read here first and written out again, naming only addresses
//! of the gate. A key is refused before FFmpeg sees it, and a playlist can't lead FFmpeg anywhere else.
//! FFmpeg's command line no longer holds the stream's address either, which can hold a login.

use std::{
    collections::{HashMap, VecDeque},
    convert::Infallible,
    net::SocketAddr,
    pin::Pin,
    sync::{Arc, Mutex, OnceLock},
    task::{Context, Poll},
    time::Duration,
};

use bytes::{Bytes, BytesMut};
use futures_core::Stream as FStream;
use futures_util::StreamExt;
use http_body_util::{BodyExt, Full, StreamBody, combinators::UnsyncBoxBody};
use hyper::{
    Method, Request, Response, StatusCode,
    body::{Frame, Incoming},
    header,
};
use hyper_util::rt::{TokioIo, TokioTimer};
use tokio::{net::TcpListener, task::AbortHandle, task::JoinSet};
use tokio_util::sync::{CancellationToken, WaitForCancellationFutureOwned};
use url::Url;

use crate::{
    error::{EncryptedError, Error, Result, SCRAMBLED_REASON},
    helperenv::{check_reach, client},
    hls::{hls_key_protection, parse_hls_attrs, playlist_lines},
    iptv::{relay, relay_as},
    mpegts::{self, Guard, PACKET_SIZE, parse_packet},
    noaddress::reqwest_text,
    tuner::{ByteStream, Env, Stream},
};

/// More than any real live playlist.
const MAX_PLAYLIST: usize = 2 << 20;
/// How many addresses of one stream are remembered: minutes of a live stream, and a playlist can't grow
/// memory past it.
const MAX_NAMES: usize = 4096;
/// The longest address remembered. With `MAX_NAMES` it bounds what one stream can hold.
const MAX_ADDRESS: usize = 8 << 10;
/// How much of an answer is looked at before any of it is passed on.
const SNIFF: usize = 32 << 10;
/// How long a server may take to answer.
const ANSWER: Duration = Duration::from_secs(30);
/// The redirects followed for one address.
const MAX_HOPS: usize = 10;
/// The connections FFmpeg may have open at once: it uses a few.
const MAX_CONNECTIONS: usize = 32;

type Body = UnsyncBoxBody<Bytes, std::io::Error>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Segment,
    /// Read and rewritten.
    Playlist,
    /// What the channel names: a playlist if it reads as one, else a stream.
    Entry,
}

/// The addresses of one stream, under the names FFmpeg knows them by.
#[derive(Default)]
struct Names {
    named: HashMap<String, (String, Kind)>,
    by_address: HashMap<String, String>,
    order: VecDeque<String>,
    serial: u64,
}

impl Names {
    /// Gives an address its name. The same address keeps its name, so FFmpeg sees a live playlist as the
    /// same playlist each time it reads it. `fragment` is the ending of a segment that is part of an MP4,
    /// whatever its server calls it.
    fn name(&mut self, address: String, kind: Kind, fragment: Option<&str>) -> String {
        if let Some(n) = self.by_address.get(&address) {
            if let Some(a) = self.named.get_mut(n)
                && a.1 == Kind::Segment
            {
                a.1 = kind;
            }
            return n.clone();
        }
        self.serial += 1;
        let ending = match (ending(&address, kind), fragment) {
            (".ts", Some(f)) => f,
            (e, _) => e,
        };
        let n = format!("{}{ending}", self.serial);
        self.named.insert(n.clone(), (address.clone(), kind));
        self.by_address.insert(address, n.clone());
        self.order.push_back(n.clone());
        // The oldest go first, and segments before playlists: a live stream's old segments are never asked for
        // again. The first name is the channel's own, and stays.
        if self.order.len() > MAX_NAMES
            && let Some(i) = self.order.iter().position(|n| self.named.get(n).is_some_and(|a| a.1 == Kind::Segment)).or(Some(1))
            && let Some(old) = self.order.remove(i)
            && let Some((address, _)) = self.named.remove(&old)
        {
            self.by_address.remove(&address);
        }
        n
    }
}

/// Keeps a name's usual ending, as FFmpeg looks at it, and only ever one from this list.
fn ending(address: &str, kind: Kind) -> &'static str {
    const KNOWN: [&str; 18] = [
        ".m3u8", ".ts", ".m4s", ".mp4", ".m4a", ".m4v", ".aac", ".ac3", ".eac3", ".mp3", ".mkv", ".mpg", ".mpeg", ".vtt", ".webvtt",
        ".ogg", ".wav", ".flac",
    ];
    let own = Url::parse(address).ok().and_then(|u| {
        let file = u.path().rsplit('/').next().unwrap_or("").to_lowercase();
        let dot = file.rfind('.')?;
        KNOWN.into_iter().find(|k| *k == &file[dot..])
    });
    own.unwrap_or(match kind {
        Kind::Segment => ".ts",
        Kind::Playlist => ".m3u8",
        Kind::Entry => "",
    })
}

/// What a playlist turned out to be.
#[derive(Debug, PartialEq, Eq)]
enum Read {
    /// The playlist FFmpeg may see.
    Clear(String),
    /// Why the stream may not be played.
    Locked(String),
}

type Refused = Box<dyn FnOnce(&str) + Send>;

struct Shared {
    home: bool,
    user_agent: String,
    headers: Vec<(String, String)>,
    /// `http://127.0.0.1:port/secret/`, or what comes after the port when `at` is not wanted.
    prefix: String,
    path: String,
    names: Mutex<Names>,
    why: OnceLock<String>,
    stopped: CancellationToken,
    refused: Mutex<Option<Refused>>,
}

/// The gate of one stream. It closes, with any request still going through it, when it is dropped.
pub struct Gate {
    shared: Arc<Shared>,
    entry: String,
    server: AbortHandle,
}

impl Drop for Gate {
    fn drop(&mut self) {
        self.server.abort();
    }
}

/// The address in FFmpeg's options of a stream that belongs behind the gate: any over HTTP but a DASH
/// manifest, which is checked on opening, and only at home: FFmpeg resolves it in ways that a playlist
/// written again can't follow.
fn gated(st: &Stream) -> Option<&str> {
    if st.reader.is_some() || (st.verified && st.recheck.is_none()) {
        return None;
    }
    let at = st.input.iter().position(|a| a == "-i")?;
    let address = st.input.get(at + 1)?;
    matches!(Url::parse(address).ok()?.scheme(), "http" | "https").then_some(address.as_str())
}

/// Brings a stream FFmpeg would open itself to MPEG-TS, converting nothing, with the gate in between where it
/// is needed. `home` says the owner, or a playlist on the home network, named the stream, so it may lead
/// there; anything else stays on the internet. `refused` hears why, when the stream turns out to be protected
/// as it plays; the stream then ends with an error.
pub async fn transport(env: &Env, mut st: Stream, home: bool, refused: impl FnOnce(&str) + Send + 'static) -> Result<Stream> {
    if st.reader.is_some() || st.input.is_empty() {
        return Ok(st);
    }
    let gate = match gated(&st) {
        Some(address) => Some(Gate::new(address, &st.input, home, Box::new(refused)).await?),
        None => None,
    };
    let input = gate.as_ref().map_or_else(|| st.input.clone(), |g| g.args(&st.input));
    let input: Vec<&str> = input.iter().map(String::as_str).collect();
    let mut out = if st.encode.is_empty() {
        relay(env, &input).await?
    } else {
        let output: Vec<&str> = st.encode.iter().map(String::as_str).collect();
        relay_as(env, &input, &output).await?
    };
    if let (Some(gate), Some(inner)) = (gate, out.reader.take()) {
        let stopped = Box::pin(gate.shared.stopped.clone().cancelled_owned());
        out.reader = Some(Box::pin(Gated { inner: Some(inner), gate, stopped }));
    }
    out.verified = st.verified;
    out.recheck = st.recheck.take();
    Ok(out)
}

/// What FFmpeg makes of a stream that comes through a gate.
struct Gated {
    inner: Option<ByteStream>,
    gate: Gate,
    stopped: Pin<Box<WaitForCancellationFutureOwned>>,
}

impl FStream for Gated {
    type Item = std::io::Result<Bytes>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        if self.inner.is_none() {
            return Poll::Ready(None);
        }
        if self.stopped.as_mut().poll(cx).is_ready() {
            self.inner = None; // which ends FFmpeg
            let why = self.gate.shared.why.get().cloned().unwrap_or_default();
            let e = Error::Encrypted(EncryptedError { channel: String::new(), why });
            return Poll::Ready(Some(Err(std::io::Error::new(std::io::ErrorKind::InvalidData, e))));
        }
        self.inner.as_mut().map_or(Poll::Ready(None), |i| i.as_mut().poll_next(cx))
    }
}

impl Gate {
    async fn new(address: &str, input: &[String], home: bool, refused: Refused) -> Result<Gate> {
        let l = TcpListener::bind("127.0.0.1:0").await.map_err(|e| Error::msg(format!("the stream can't be checked as it plays: {e}")))?;
        let at: SocketAddr = l.local_addr()?;
        let mut b = [0_u8; 16];
        getrandom::fill(&mut b).map_err(|e| Error::msg(format!("the stream can't be checked as it plays: {e}")))?;
        let secret: String = b.iter().map(|x| format!("{x:02x}")).collect();
        let option = |name: &str| {
            let i = input.iter().position(|a| a == name)?;
            input.get(i + 1).cloned()
        };
        let mut names = Names::default();
        let entry = names.name(address.to_owned(), Kind::Entry, None);
        let shared = Arc::new(Shared {
            home,
            user_agent: option("-user_agent").unwrap_or_default(),
            headers: option("-headers").map(|h| ffmpeg_headers(&h)).unwrap_or_default(),
            prefix: format!("http://{at}/{secret}/"),
            path: format!("/{secret}/"),
            names: Mutex::new(names),
            why: OnceLock::new(),
            stopped: CancellationToken::new(),
            refused: Mutex::new(Some(refused)),
        });
        let server = tokio::spawn(serve(l, shared.clone())).abort_handle();
        Ok(Gate { shared, entry, server })
    }

    /// FFmpeg's input options with the gate in place of the stream: it needs nothing but plain HTTP to this
    /// machine, and what the stream's server wants to see stays here.
    fn args(&self, input: &[String]) -> Vec<String> {
        let mut out = Vec::with_capacity(input.len());
        let mut all = input.iter();
        while let Some(a) = all.next() {
            match a.as_str() {
                "-user_agent" | "-headers" => {
                    all.next();
                }
                "-protocol_whitelist" => {
                    all.next();
                    out.extend([a.clone(), "http,tcp".to_owned()]);
                }
                "-i" => {
                    all.next();
                    out.extend([a.clone(), format!("{}{}", self.shared.prefix, self.entry)]);
                }
                _ => out.push(a.clone()),
            }
        }
        out
    }
}

/// `Name: value` lines, as FFmpeg's `-headers` takes them.
fn ffmpeg_headers(s: &str) -> Vec<(String, String)> {
    s.lines()
        .filter_map(|l| l.split_once(':'))
        .map(|(k, v)| (k.trim().to_owned(), v.trim().to_owned()))
        .filter(|(k, _)| !k.is_empty())
        .collect()
}

async fn serve(l: TcpListener, shared: Arc<Shared>) {
    // They end with this task, as a set of tasks does when it is dropped.
    let mut all = JoinSet::new();
    loop {
        while all.try_join_next().is_some() {}
        if all.len() >= MAX_CONNECTIONS {
            all.join_next().await;
        }
        let Ok((c, _)) = l.accept().await else {
            tokio::time::sleep(Duration::from_millis(100)).await; // out of handles, most likely
            continue;
        };
        let shared = shared.clone();
        all.spawn(async move {
            let service = hyper::service::service_fn(move |r| {
                let shared = shared.clone();
                async move { Ok::<_, Infallible>(shared.answer(r).await) }
            });
            let mut http = hyper::server::conn::http1::Builder::new();
            http.timer(TokioTimer::new()).header_read_timeout(Duration::from_secs(60)).max_buf_size(16 << 10);
            let _ = http.serve_connection(TokioIo::new(c), service).await;
        });
    }
}

fn whole(b: impl Into<Bytes>) -> Body {
    Full::new(b.into()).map_err(|e| match e {}).boxed_unsync()
}

fn only(status: StatusCode) -> Response<Body> {
    let mut r = Response::new(whole(Bytes::new()));
    *r.status_mut() = status;
    r
}

impl Shared {
    fn names(&self) -> std::sync::MutexGuard<'_, Names> {
        self.names.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Ends the stream for good: it is protected.
    fn stop(&self, why: &str) {
        if self.why.set(why.to_owned()).is_ok() {
            let hears = self.refused.lock().unwrap_or_else(std::sync::PoisonError::into_inner).take();
            if let Some(f) = hears {
                f(why);
            }
            self.stopped.cancel();
        }
    }

    async fn answer(self: &Arc<Self>, r: Request<Incoming>) -> Response<Body> {
        let Some(name) = r.uri().path().strip_prefix(&self.path).filter(|_| matches!(*r.method(), Method::GET | Method::HEAD)) else {
            return only(StatusCode::NOT_FOUND);
        };
        if self.why.get().is_some() {
            return only(StatusCode::FORBIDDEN);
        }
        let Some((address, kind)) = self.names().named.get(name).cloned() else { return only(StatusCode::NOT_FOUND) };
        let range = r.headers().get(header::RANGE).and_then(|v| v.to_str().ok()).map(str::to_owned);
        match self.pass(&address, kind, range, r.method() == Method::HEAD).await {
            Ok(r) => r,
            Err(e) => {
                tracing::debug!(topic = "tuner", why = %e, "a live stream's server gave something that wasn't passed on");
                only(StatusCode::BAD_GATEWAY)
            }
        }
    }

    /// Asks the stream's server. Each redirect is looked at before it is followed, and what may hold a login
    /// isn't sent on to another host.
    async fn ask(&self, address: &str, range: Option<&str>) -> Result<reqwest::Response> {
        static CLIENTS: [OnceLock<reqwest::Client>; 2] = [OnceLock::new(), OnceLock::new()];
        let http = CLIENTS[usize::from(self.home)].get_or_init(|| client(self.home, None, true));
        let first = Url::parse(address).map_err(|_| Error::msg("that isn't an address"))?;
        let mut at = first.clone();
        for _ in 0..=MAX_HOPS {
            check_reach(self.home, at.as_str())?;
            let mut r = http.get(at.clone());
            for (k, v) in &self.headers {
                let login = ["cookie", "authorization"].iter().any(|l| k.eq_ignore_ascii_case(l));
                if !login || at.host_str() == first.host_str() {
                    r = r.header(k, v);
                }
            }
            if !self.user_agent.is_empty() {
                r = r.header(header::USER_AGENT, &self.user_agent);
            }
            if let Some(v) = range {
                r = r.header(header::RANGE, v);
            }
            let res = tokio::time::timeout(ANSWER, r.send())
                .await
                .map_err(|_| Error::msg("it didn't answer in time"))?
                .map_err(|e| Error::Msg(reqwest_text(&e)))?;
            let next = res.headers().get(header::LOCATION).and_then(|l| l.to_str().ok()).filter(|_| res.status().is_redirection());
            let Some(next) = next else { return Ok(res) };
            at = Url::parse(&resolve(&at, next)?).map_err(|_| Error::msg("that isn't an address"))?;
        }
        Err(Error::msg("too many redirects"))
    }

    /// Asks the stream's server, then hands on what it may.
    async fn pass(self: &Arc<Self>, address: &str, kind: Kind, range: Option<String>, head_only: bool) -> Result<Response<Body>> {
        let res = self.ask(address, range.as_deref()).await?;
        let (status, headers, base) = (res.status(), res.headers().clone(), res.url().clone());
        let mut body = Box::pin(res.bytes_stream());
        let mut head = BytesMut::new();
        let mut over = read_to(&mut head, &mut body, SNIFF).await;
        if kind == Kind::Playlist || is_playlist(&head) {
            if kind == Kind::Segment {
                return Err(Error::msg("a segment turned out to be a playlist"));
            }
            if matches!(over, Over::No) {
                over = read_to(&mut head, &mut body, MAX_PLAYLIST + 1).await;
            }
            // What arrived is read whatever came with it: a key in a playlist that was cut short, or that came
            // with an error, is still a key.
            let read = self.rewrite(&base, &head);
            if let Ok(Read::Locked(why)) = &read {
                self.stop(why);
                return Ok(only(StatusCode::FORBIDDEN));
            }
            if status != StatusCode::OK {
                return Ok(only(status));
            }
            let Read::Clear(text) = read? else { return Err(Error::msg("it is protected")) };
            match over {
                Over::No => return Err(Error::msg("a playlist too long to read")),
                Over::Failed(e) => return Err(e),
                Over::Yes => {}
            }
            let mut r = Response::new(whole(if head_only { String::new() } else { text }));
            r.headers_mut().insert(header::CONTENT_TYPE, header::HeaderValue::from_static("application/vnd.apple.mpegurl"));
            r.headers_mut().insert(header::CACHE_CONTROL, header::HeaderValue::from_static("no-store"));
            return Ok(r);
        }
        if is_manifest(&head) {
            return Err(Error::msg("a stream turned out to be a text file"));
        }
        if is_scrambled(&head) {
            self.stop(SCRAMBLED_REASON);
            return Ok(only(StatusCode::FORBIDDEN));
        }
        let mut r = if head_only {
            only(status)
        } else {
            let packets = head.first() == Some(&0x47) && head.get(PACKET_SIZE).is_none_or(|b| *b == 0x47);
            let first = futures_util::stream::iter([Ok(head.freeze())]);
            let rest = body.map(|b| b.map_err(|e| std::io::Error::other(reqwest_text(&e))));
            let mut all: ByteStream = Box::pin(first.chain(rest));
            if packets {
                // One that starts clear can turn scrambled at any time.
                let me = self.clone();
                all = Box::pin(Guard::new(all).0.inspect(move |b| {
                    if b.as_ref().is_err_and(mpegts::is_scrambled) {
                        me.stop(SCRAMBLED_REASON);
                    }
                }));
            }
            let mut r = Response::new(StreamBody::new(all.map(|b| b.map(Frame::data))).boxed_unsync());
            *r.status_mut() = status;
            r
        };
        for k in [header::CONTENT_TYPE, header::CONTENT_LENGTH, header::CONTENT_RANGE, header::ACCEPT_RANGES] {
            if let Some(v) = headers.get(&k) {
                r.headers_mut().insert(k, v.clone());
            }
        }
        Ok(r)
    }

    /// Names an address at the gate.
    fn at_gate(&self, base: &Url, r: &str, kind: Kind, fragment: Option<&str>) -> Result<String> {
        let address = resolve(base, r)?;
        Ok(format!("{}{}", self.prefix, self.names().name(address, kind, fragment)))
    }

    /// Reads a playlist. Lines are built again rather than copied, so what FFmpeg reads is only what was read
    /// here.
    fn rewrite(&self, base: &Url, b: &[u8]) -> Result<Read> {
        // A key anywhere counts, whatever is wrong with the lines before it.
        for l in playlist_lines(b) {
            if l.starts_with("#EXT-X-KEY:") || l.starts_with("#EXT-X-SESSION-KEY:") {
                let why = hls_key_protection(&l);
                if !why.is_empty() {
                    return Ok(Read::Locked(why));
                }
            }
        }
        let mut out = String::new();
        let (mut next, mut fragment) = (Kind::Segment, None);
        for l in playlist_lines(b) {
            let (tag, rest) = l.split_once(':').unwrap_or((&l, ""));
            let line = match tag {
                "" if rest.is_empty() => continue,
                "#EXT-X-KEY" => "#EXT-X-KEY:METHOD=NONE".to_owned(),
                "#EXT-X-MAP" => {
                    fragment = Some(".m4s");
                    self.attributes(base, tag, rest, Kind::Segment, Some(".mp4"))?
                }
                "#EXT-X-MEDIA" => self.attributes(base, tag, rest, Kind::Playlist, None)?,
                "#EXT-X-STREAM-INF" => {
                    next = Kind::Playlist;
                    self.attributes(base, tag, rest, Kind::Playlist, None)?
                }
                _ if l.starts_with('#') => {
                    if !keeps(tag) {
                        continue;
                    }
                    l
                }
                _ => {
                    let kind = std::mem::replace(&mut next, Kind::Segment);
                    self.at_gate(base, &l, kind, fragment.filter(|_| kind == Kind::Segment))?
                }
            };
            out.push_str(&line);
            out.push('\n');
        }
        Ok(Read::Clear(out))
    }

    /// Builds a tag again from its attributes, with its address at the gate.
    fn attributes(&self, base: &Url, tag: &str, rest: &str, kind: Kind, fragment: Option<&str>) -> Result<String> {
        let mut all = Vec::new();
        for a in parse_hls_attrs(rest) {
            let named = !a.key.is_empty() && a.key.bytes().all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'-');
            if a.key == "URI" {
                all.push(format!("URI=\"{}\"", self.at_gate(base, &a.value, kind, fragment)?));
            } else if named && a.quoted {
                all.push(format!("{}=\"{}\"", a.key, a.value));
            } else if named && !a.value.contains('"') {
                all.push(format!("{}={}", a.key, a.value));
            }
        }
        Ok(format!("{tag}:{}", all.join(",")))
    }
}

/// How far a body was read.
enum Over {
    /// There may be more.
    No,
    /// To its end.
    Yes,
    /// To where it broke off.
    Failed(Error),
}

/// Reads on until there are `most` bytes. What comes with the last of them is kept too.
async fn read_to(into: &mut BytesMut, body: &mut (impl FStream<Item = reqwest::Result<Bytes>> + Unpin), most: usize) -> Over {
    while into.len() < most {
        match body.next().await {
            Some(Ok(b)) => into.extend_from_slice(&b),
            Some(Err(e)) => return Over::Failed(Error::Msg(reqwest_text(&e))),
            None => return Over::Yes,
        }
    }
    Over::No
}

/// The tags a live stream needs that name no address. Whatever else a playlist holds stays here: FFmpeg has no
/// use for the others it knows, and what it doesn't know has no business in a playlist it reads.
fn keeps(tag: &str) -> bool {
    matches!(
        tag,
        "#EXTM3U"
            | "#EXTINF"
            | "#EXT-X-VERSION"
            | "#EXT-X-TARGETDURATION"
            | "#EXT-X-MEDIA-SEQUENCE"
            | "#EXT-X-DISCONTINUITY"
            | "#EXT-X-DISCONTINUITY-SEQUENCE"
            | "#EXT-X-ENDLIST"
            | "#EXT-X-PLAYLIST-TYPE"
            | "#EXT-X-PROGRAM-DATE-TIME"
            | "#EXT-X-INDEPENDENT-SEGMENTS"
            | "#EXT-X-START"
            | "#EXT-X-BYTERANGE"
            | "#EXT-X-ALLOW-CACHE"
    )
}

/// Finds what a playlist's line or a redirect means, for web addresses only.
fn resolve(base: &Url, r: &str) -> Result<String> {
    let mut u = base.join(r).map_err(|_| Error::msg("it names something that isn't an address"))?;
    if !matches!(u.scheme(), "http" | "https") || u.host_str().is_none_or(str::is_empty) {
        return Err(Error::msg("it names something that isn't a web address"));
    }
    u.set_fragment(None);
    if u.as_str().len() > MAX_ADDRESS {
        return Err(Error::msg("it names an address that is too long"));
    }
    Ok(u.into())
}

/// Text without the marks and space a reader skips at its start.
fn begin(b: &[u8]) -> &[u8] {
    b.strip_prefix(b"\xef\xbb\xbf").unwrap_or(b).trim_ascii_start()
}

fn is_playlist(b: &[u8]) -> bool {
    begin(b).starts_with(b"#EXTM3U")
}

/// Text a demuxer could follow to somewhere else, handed over as a stream.
fn is_manifest(b: &[u8]) -> bool {
    ["#EXT", "ffconcat", "<", "[Script Info]", "file ", "file\t"].iter().any(|p| begin(b).starts_with(p.as_bytes()))
}

/// Reads the start of a transport stream, as the tuner's guard reads a whole one.
fn is_scrambled(b: &[u8]) -> bool {
    if b.first() != Some(&0x47) {
        return false;
    }
    let all: Vec<bool> = b.chunks_exact(PACKET_SIZE).filter_map(parse_packet).filter(|h| h.pid != 0x1fff).map(|h| h.scrambled).collect();
    all.len() >= 32 && all.iter().filter(|s| **s).count() * 2 >= all.len()
}

#[cfg(test)]
mod tests;
