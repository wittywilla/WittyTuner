// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 WittyWilla and contributors

//! Opening channels, within each tuner's limit. WittyTV asks for a channel through `tv.tuner` `open`, and gets
//! back an MPEG-TS route (`GET /stream/{slot}`, host-only) that the host's transcoder reads, once. The host
//! watches every stream itself: it only believes what its own guard sees, so nothing here says a channel is clear.
//! A stream that FFmpeg would have to open itself is brought to MPEG-TS by a copy through the host's FFmpeg
//! (nothing is converted), so every stream the module gives is raw MPEG-TS. A channel that is playing is
//! opened once, however many watch it (`share.rs`): a slot is one viewer of an upstream.

use crate::{
    fail::Fail,
    manager::{Held, Manager, lock, may_lead_home, web_guide},
    share::{Fresh, Upstream, Viewer},
    store::{ChanRec, TunerRec, now},
};
use bytes::Bytes;
use futures_util::Stream as FStream;
use serde::{Deserialize, Serialize};
use std::{
    pin::Pin,
    sync::{Arc, atomic::Ordering},
    task::{Context, Poll},
    time::Duration,
};
use witty::web::Body;
use wittytuner_core::{Channel, Stream, catchup::MAX_ARCHIVE_SPAN, gate::transport};

/// How long a stream the host never fetched is held.
const UNTAKEN: Duration = Duration::from_secs(90);

/// How long a device or provider may take to start a channel: a channel with other addresses tries each in turn.
const OPEN_TIME: Duration = Duration::from_secs(90);
/// The most backups tried for one channel.
const MAX_BACKUPS: usize = 16;

/// A viewer the host holds, from its opening to its release. Several slots can share one upstream.
pub struct Slot {
    pub(crate) tuner: i64,
    pub(crate) channel: i64,
    pub(crate) up: Arc<Upstream>,
    pub(crate) taken: bool,
}

impl Drop for Slot {
    fn drop(&mut self) {
        self.up.leave();
    }
}

/// What a request to open found: a channel opened for it, or one already playing.
enum Got {
    Fresh(Box<Opened>),
    Shared(Arc<Upstream>),
}

/// An opened stream, before it has a slot.
pub struct Opened {
    pub(crate) stream: Stream,
    pub(crate) tuner: TunerRec,
    pub(crate) chan: ChanRec,
    pub(crate) home: bool,
    pub(crate) held: Held,
}

/// A slot's id: unique by its counter, and not guessable, so a slot can't be named by anyone the host
/// didn't hand it to. The route is host-only (`x-witty-auth: host`); this only keeps a guess from finding a slot.
pub(crate) fn slot_id(n: u64) -> String {
    let mut b = [0u8; 8];
    // Without the system's randomness the counter alone still keeps slots apart.
    let _ = getrandom::fill(&mut b);
    format!("s{n}-{}", b.iter().map(|x| format!("{x:02x}")).collect::<String>())
}

/// What `tv.tuner` `open` answers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OpenAnswer {
    /// The slot to release.
    pub slot: String,
    /// The channel that opened: a backup, perhaps.
    pub channel: i64,
    /// The stream's route under this module, `/stream/<slot>`, with no query. The host reads it for its
    /// transcoder (source feature `tv.tuner`); it is never a device or provider address.
    pub route: String,
    /// Inspected on opening and found clear.
    #[serde(skip_serializing_if = "std::ops::Not::not", default)]
    pub verified: bool,
    /// It can change while it plays: ask `recheck`.
    #[serde(skip_serializing_if = "std::ops::Not::not", default)]
    pub recheck: bool,
    /// It may lead to the home network.
    #[serde(skip_serializing_if = "std::ops::Not::not", default)]
    pub home: bool,
}

/// What `tv.tuner` `status` says of one source.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SourceStatus {
    /// The tuner's id, as a whole number in text.
    pub source_id: String,
    /// Its name.
    pub name: String,
    /// How many channels it can stream at once.
    pub tuners: i64,
    /// How many are streaming.
    pub in_use: i64,
}

/// A stream that ends, releases its slot.
struct Release {
    inner: Viewer,
    slots: Arc<std::sync::Mutex<std::collections::HashMap<String, Slot>>>,
    id: String,
}

impl FStream for Release {
    type Item = std::io::Result<Bytes>;
    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        Pin::new(&mut self.inner).poll_next(cx)
    }
}

impl Drop for Release {
    fn drop(&mut self) {
        lock(&self.slots).remove(&self.id);
    }
}

impl Manager {
    /// How many channels a tuner streams at once: the owner's limit, else the device's, else the owner's default.
    pub(crate) fn limit_of(&self, t: &TunerRec, device: Option<i64>) -> i64 {
        if t.max_streams > 0 {
            return t.max_streams;
        }
        let dev = device.or_else(|| lock(&self.sources).get(&t.id).map(|s| s.info().max_streams)).unwrap_or(0);
        if dev > 0 { dev } else { lock(&self.cfg).prefs.streams_at_once.max(1) }
    }

    /// Closes the streams of a tuner that nobody is watching any more.
    pub(crate) fn free_idle(&self, tuner: i64) {
        let open: Vec<_> = lock(&self.ups).values().filter(|u| u.tuner == tuner).cloned().collect();
        for u in open {
            if u.close_if_idle() && lock(&self.inuse).get(&tuner).copied().unwrap_or(0) == 0 {
                break;
            }
        }
    }

    /// Opens one channel, with no backups, within its tuner's limit, and keeps what that showed about it.
    pub(crate) async fn open_channel(&self, channel: i64, start: i64, end: i64) -> Result<Opened, Fail> {
        let (t, c) = self.find(channel)?;
        let enc = c.encrypted();
        if !enc.is_empty() {
            return Err(Fail::Encrypted(enc));
        }
        if start != 0 {
            let n = now();
            let days = c.ch.catchup_days;
            if days <= 0
                || start < 0
                || start > n
                || start < n - days * 86400
                || (end != 0 && (end <= start || end - start > MAX_ARCHIVE_SPAN))
            {
                return Err(Fail::NoArchive);
            }
        }
        if !t.enabled {
            return Err(Fail::bad("that tuner is turned off"));
        }
        let (s, t) = self.source(t.id).await?;
        let home = may_lead_home(&t);
        // FFmpeg makes its own connections for anything but HTTP, and those can't be held to the internet,
        // so a list from the internet only gets to name web addresses.
        if !home && !web_guide(&c.ch.locator) {
            return Err(Fail::bad(
                "a playlist from the internet can only name web addresses. To use this channel, keep the playlist on your home network, or add it as a single stream",
            ));
        }
        let limit = self.limit_of(&t, Some(s.info().max_streams));
        if lock(&self.inuse).get(&t.id).copied().unwrap_or(0) as i64 >= limit {
            self.free_idle(t.id);
        }
        {
            let mut u = lock(&self.inuse);
            let n = u.entry(t.id).or_default();
            if *n as i64 >= limit {
                return Err(Fail::Busy);
            }
            *n += 1;
        }
        let held = Held { inuse: self.inuse.clone(), tuner: t.id };
        let mut want: Channel = c.ch.clone();
        want.archive_start = start;
        want.archive_end = end;
        let opened = tokio::time::timeout(OPEN_TIME, s.open(&want))
            .await
            .unwrap_or_else(|_| Err(wittytuner_core::error::Error::msg("the tuner or provider didn't answer in time")));
        let stream = match opened {
            Ok(st) => st,
            Err(e) => {
                drop(held);
                let f = Fail::of(&e);
                if start == 0 {
                    self.note_health(c.id, Some(&f));
                }
                if let Fail::Encrypted(why) = &f
                    && !why.is_empty()
                {
                    self.note_stream(c.id, why);
                }
                match &f {
                    Fail::Busy => tracing::debug!(topic = "tuner", tuner = t.id, "channel not opened: busy"),
                    Fail::Encrypted(_) => tracing::info!(topic = "tuner", tuner = t.id, "channel refused: encrypted"),
                    _ => tracing::warn!(topic = "tuner", tuner = t.id, "could not open a tuner channel: {}", f.words()),
                }
                return Err(f);
            }
        };
        let stream = self.to_transport(&t, c.id, stream).await.inspect_err(|f| {
            if start == 0 {
                self.note_health(c.id, Some(f));
            }
        })?;
        if c.health != "ok" && start == 0 {
            self.note_health(c.id, None);
        }
        tracing::debug!(topic = "tuner", tuner = t.id, "channel opened");
        Ok(Opened { stream, tuner: t, chan: c, home, held })
    }

    /// A stream FFmpeg would open itself is copied to MPEG-TS, so every stream given out is a raw one.
    /// One over HTTP comes through a gate, which stops it when it turns out to be protected as it plays.
    async fn to_transport(&self, t: &TunerRec, channel: i64, st: Stream) -> Result<Stream, Fail> {
        if st.reader.is_some() || st.input.is_empty() {
            return Ok(st);
        }
        let cfg = self.learn().await;
        let env = self.env(&t.driver, &t.options, &cfg);
        let me = self.me.clone();
        let refused = move |why: &str| {
            if let Some(m) = me.upgrade() {
                m.note_stream(channel, why);
            }
        };
        transport(&env, st, may_lead_home(t), refused).await.map_err(|e| Fail::of(&e))
    }

    /// Keeps what opening a channel showed. Being busy says nothing about a channel, and an encrypted one is
    /// labelled as that instead.
    pub(crate) fn note_health(&self, channel: i64, err: Option<&Fail>) {
        let (health, msg) = match err {
            None => ("ok", String::new()),
            Some(Fail::Busy | Fail::Encrypted(_) | Fail::Stopping | Fail::NotFound) => return,
            Some(f) => ("failing", wittytuner_core::clip(&f.words(), 300)),
        };
        self.store.change(|_, ch, dirty| {
            for (t, list) in ch.iter_mut() {
                if let Some(c) = list.iter_mut().find(|c| c.id == channel) {
                    c.health = health.into();
                    c.health_at = now();
                    c.health_msg = msg.clone();
                    dirty.insert(*t);
                    return;
                }
            }
        });
        self.store.flush_soon();
    }

    /// A channel that is playing already, if there is one: the next viewer joins it, and no tuner is taken.
    /// It is refused as a fresh open would be, when the channel has since turned out to be encrypted or its tuner was turned off.
    fn attach(&self, channel: i64) -> Result<Option<Arc<Upstream>>, Fail> {
        let Some(up) = lock(&self.ups).get(&channel).cloned() else { return Ok(None) };
        let (t, c) = self.find(channel)?;
        let enc = c.encrypted();
        if !enc.is_empty() {
            return Err(Fail::Encrypted(enc));
        }
        if !t.enabled {
            return Err(Fail::bad("that tuner is turned off"));
        }
        Ok(up.try_join().then_some(up))
    }

    /// Joins the channel if it is playing, else opens it (within its tuner's limit).
    async fn acquire(&self, channel: i64, start: i64, end: i64) -> Result<Got, Fail> {
        if start == 0
            && let Some(up) = self.attach(channel)?
        {
            tracing::debug!(topic = "tuner", channel, "another viewer joined a channel that is playing");
            return Ok(Got::Shared(up));
        }
        Ok(Got::Fresh(Box::new(self.open_channel(channel, start, end).await?)))
    }

    /// Makes what an open gave into an upstream with its first viewer. If someone opened the same channel
    /// meanwhile, this one is dropped (freeing its tuner) and the viewer joins theirs.
    fn upstream_of(&self, o: Opened, shared: bool) -> Arc<Upstream> {
        let limits = *lock(&self.share);
        let mut map = lock(&self.ups);
        if shared
            && let Some(up) = map.get(&o.chan.id).cloned()
            && up.try_join()
        {
            return up;
        }
        let f = Fresh {
            tuner: o.tuner.id,
            channel: o.chan.id,
            verified: o.stream.verified,
            home: o.home,
            recheck: o.stream.recheck,
            guard: o.stream.guard,
            reader: o.stream.reader,
            held: o.held,
        };
        let up = Upstream::new(f, shared, limits, &self.ups);
        if shared {
            map.insert(o.chan.id, up.clone());
        }
        up
    }

    /// Opens a channel (or a stretch of its archive), trying `backups` in order when it won't open (never
    /// from the archive). If none opens, the channel's own refusal is the answer. A channel that is playing
    /// is joined, not opened again; an archive is always the viewer's own.
    pub async fn open(self: &Arc<Self>, channel: i64, start: i64, end: i64, backups: &[i64]) -> Result<OpenAnswer, Fail> {
        self.learn().await;
        let mut got = self.acquire(channel, start, end).await;
        if let Err(first) = &got
            && start == 0
            && !matches!(first, Fail::NotFound | Fail::Stopping)
        {
            let first = first.clone();
            let mut found = None;
            for b in backups.iter().filter(|b| **b != channel).take(MAX_BACKUPS) {
                match self.acquire(*b, 0, 0).await {
                    Ok(o) => {
                        tracing::info!(topic = "tuner", channel, backup = *b, "a channel didn't open, so its backup is playing");
                        found = Some(o);
                        break;
                    }
                    Err(e) => tracing::debug!(topic = "tuner", channel, backup = *b, "a backup didn't open either: {}", e.words()),
                }
            }
            got = found.map(Ok).unwrap_or(Err(first));
        }
        let up = match got? {
            Got::Shared(up) => up,
            Got::Fresh(o) => self.upstream_of(*o, start == 0),
        };
        let id = slot_id(self.seq.fetch_add(1, Ordering::Relaxed));
        let ans = OpenAnswer {
            slot: id.clone(),
            channel: up.channel,
            route: format!("/stream/{id}"),
            verified: up.verified,
            recheck: up.recheck.is_some(),
            home: up.home,
        };
        lock(&self.slots).insert(id.clone(), Slot { tuner: up.tuner, channel: up.channel, up, taken: false });
        // Nobody who never fetches it holds a tuner for ever.
        let me = self.clone();
        tokio::spawn(async move {
            tokio::time::sleep(UNTAKEN).await;
            let mut s = lock(&me.slots);
            if s.get(&id).is_some_and(|x| !x.taken) {
                s.remove(&id);
            }
        });
        Ok(ans)
    }

    /// The body of `GET /stream/{slot}`: the opened channel's MPEG-TS, once. Ending the request ends this
    /// viewer; the channel's upstream closes when its last viewer has gone.
    pub fn stream_body(&self, id: &str) -> Result<Body, Fail> {
        let up = {
            let mut s = lock(&self.slots);
            let slot = s.get_mut(id).filter(|x| !x.taken).ok_or(Fail::NotFound)?;
            slot.taken = true;
            slot.up.clone()
        };
        let inner = match up.subscribe() {
            Ok(v) => v,
            Err(e) => {
                lock(&self.slots).remove(id);
                return Err(e);
            }
        };
        Ok(Body::from_stream(Release { inner, slots: self.slots.clone(), id: id.to_string() }))
    }

    /// Lets a slot go. Doing it again does no harm.
    pub fn release(&self, id: &str) {
        lock(&self.slots).remove(id);
    }

    /// Looks again at a playing stream that can change: why it is encrypted now ("" if not), and seconds until it is worth asking again.
    pub async fn recheck(&self, id: &str) -> Result<(String, u64), Fail> {
        let (r, channel) = {
            let s = lock(&self.slots);
            let slot = s.get(id).ok_or(Fail::NotFound)?;
            (slot.up.recheck.clone().ok_or(Fail::NotFound)?, slot.channel)
        };
        let out = r().await;
        if !out.why.is_empty() {
            self.note_stream(channel, &out.why);
        }
        if let Some(e) = &out.error
            && out.why.is_empty()
        {
            return Err(Fail::of(e));
        }
        Ok((out.why, out.next.as_secs()))
    }

    /// What the host's guard saw a channel's stream show.
    pub fn note(&self, channel: i64, encrypted: &str, clear: bool) {
        if !encrypted.is_empty() {
            self.note_stream(channel, encrypted);
        } else if clear {
            self.note_stream(channel, "");
        }
    }

    /// Tuners in use and free, for each source.
    pub fn status(&self) -> Vec<SourceStatus> {
        self.store.with(|s, _| {
            s.tuners
                .iter()
                .map(|t| SourceStatus {
                    source_id: wittytuner_core::tuner::source_id_of(t.id),
                    name: wittytuner_core::clip(&t.name, 100),
                    tuners: self.limit_of(t, None),
                    in_use: lock(&self.inuse).get(&t.id).copied().unwrap_or(0) as i64,
                })
                .collect()
        })
    }
}
