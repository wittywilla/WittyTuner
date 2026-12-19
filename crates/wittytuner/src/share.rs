// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 WittyWilla and contributors

//! One upstream per channel, shared by every viewer. A channel that is already playing is not opened again:
//! a second viewer attaches to the running source, so two viewers cost one tuner or one provider
//! connection, and the tuner limit counts upstreams, not viewers.
//!
//! The upstream is read by one task, which cuts the bytes into whole 188-byte packets and hands every
//! packet chunk (a reference count, no copy) to each viewer's own bounded queue. The task never waits for a
//! viewer: a viewer whose queue is full has its backlog dropped and skips ahead to the next PAT, so a slow
//! viewer never stalls a fast one. A new viewer starts at the next PAT, with the latest PAT and PMT in front,
//! so what it gets can be decoded from its first byte. The upstream closes a short grace after the last
//! viewer leaves; an archive (catch-up) stream is never shared and closes at once.
//!
//! Nothing here runs on a timer: the grace period is one sleep that starts when the last viewer goes.

use crate::{
    fail::{Fail, public_text},
    manager::{Held, lock},
};
use bytes::Bytes;
use futures_util::{Stream as FStream, StreamExt};
use std::{
    collections::{HashMap, VecDeque},
    pin::Pin,
    sync::{Arc, Mutex, Weak},
    task::{Context, Poll, Waker},
    time::Duration,
};
use tokio::task::JoinHandle;
use wittytuner_core::{
    ByteStream, Recheck,
    error::SCRAMBLED_REASON,
    mpegts::{GuardHandle, is_scrambled},
};

/// Tells what a stream showed: why it is encrypted, or "" for clear.
pub(crate) type Noter = Arc<dyn Fn(&str) + Send + Sync>;

/// An MPEG-TS packet.
const PKT: usize = 188;
/// Its first byte.
const SYNC: u8 = 0x47;
/// The most PMTs kept for the start of a new viewer.
const MAX_PMTS: usize = 8;

/// What bounds sharing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ShareLimits {
    /// How long an upstream stays open after its last viewer left.
    pub grace: Duration,
    /// How much one viewer may be behind before it skips ahead.
    pub queue_bytes: usize,
    /// How much a new viewer waits through for a PAT before it starts anyway.
    pub wait_bytes: usize,
}

impl Default for ShareLimits {
    fn default() -> Self {
        ShareLimits { grace: Duration::from_secs(5), queue_bytes: 4 << 20, wait_bytes: 512 << 10 }
    }
}

/// The channels playing now, by the module's channel id.
pub(crate) type Upstreams = Mutex<HashMap<i64, Arc<Upstream>>>;

/// How an upstream ended.
#[derive(Clone)]
enum Ending {
    Eof,
    Failed(String),
}

/// Whether a viewer has found its start yet.
#[derive(PartialEq, Eq, Clone, Copy)]
enum Join {
    Waiting,
    Live,
}

/// One viewer's queue.
struct Queue {
    items: VecDeque<Bytes>,
    bytes: usize,
    waker: Option<Waker>,
    join: Join,
    /// Bytes let by while waiting for a PAT.
    seen: usize,
    /// How often it fell behind and skipped ahead.
    skipped: u64,
    ended: Option<Ending>,
    told: bool,
}

impl Queue {
    fn put(&mut self, b: Bytes) {
        self.bytes += b.len();
        self.items.push_back(b);
        if let Some(w) = self.waker.take() {
            w.wake();
        }
    }

    fn end(&mut self, e: Ending) {
        self.ended.get_or_insert(e);
        if let Some(w) = self.waker.take() {
            w.wake();
        }
    }
}

/// What the PAT and PMTs last said, kept so a new viewer can be given them first.
#[derive(Default)]
struct Tables {
    carry: Vec<u8>,
    pat: Option<Bytes>,
    pmt_pids: Vec<u16>,
    pmts: Vec<(u16, Bytes)>,
}

struct State {
    reader: Option<ByteStream>,
    task: Option<JoinHandle<()>>,
    held: Option<Held>,
    viewers: usize,
    queues: Vec<Arc<Mutex<Queue>>>,
    idle: u64,
    closed: bool,
    flowing: bool,
    tables: Tables,
}

/// One opened channel and everyone watching it.
pub struct Upstream {
    pub(crate) tuner: i64,
    pub(crate) channel: i64,
    pub(crate) verified: bool,
    pub(crate) home: bool,
    pub(crate) recheck: Option<Recheck>,
    guard: Option<GuardHandle>,
    note: Option<Noter>,
    shared: bool,
    limits: ShareLimits,
    map: Weak<Upstreams>,
    state: Mutex<State>,
}

/// What opening a channel gave, as far as sharing it needs.
pub(crate) struct Fresh {
    pub tuner: i64,
    pub channel: i64,
    pub verified: bool,
    pub home: bool,
    pub recheck: Option<Recheck>,
    pub guard: Option<GuardHandle>,
    pub note: Option<Noter>,
    pub reader: Option<ByteStream>,
    pub held: Held,
}

impl Upstream {
    /// A new upstream with one viewer: the one who opened it. A shared one is found by the next viewer of
    /// its channel; an unshared one (an archive) is the opener's alone.
    pub(crate) fn new(f: Fresh, shared: bool, limits: ShareLimits, map: &Arc<Upstreams>) -> Arc<Upstream> {
        Arc::new(Upstream {
            tuner: f.tuner,
            channel: f.channel,
            verified: f.verified,
            home: f.home,
            recheck: f.recheck,
            guard: f.guard,
            note: f.note,
            shared,
            limits,
            map: Arc::downgrade(map),
            state: Mutex::new(State {
                reader: f.reader,
                task: None,
                held: Some(f.held),
                viewers: 1,
                queues: Vec::new(),
                idle: 0,
                closed: false,
                flowing: false,
                tables: Tables::default(),
            }),
        })
    }

    /// Adds a viewer, unless the upstream has closed.
    pub(crate) fn try_join(&self) -> bool {
        let mut st = lock(&self.state);
        if st.closed {
            return false;
        }
        st.viewers += 1;
        st.idle += 1; // a grace period that is running is over
        true
    }

    /// A viewer has gone. The last one closes the upstream, after the grace period.
    pub(crate) fn leave(self: &Arc<Self>) {
        let epoch = {
            let mut st = lock(&self.state);
            st.viewers = st.viewers.saturating_sub(1);
            if st.viewers > 0 || st.closed {
                return;
            }
            st.idle += 1;
            st.idle
        };
        let grace = if self.shared { self.limits.grace } else { Duration::ZERO };
        let Ok(rt) = tokio::runtime::Handle::try_current() else { return self.close() };
        if grace.is_zero() {
            return self.close();
        }
        let me = self.clone();
        rt.spawn(async move {
            tokio::time::sleep(grace).await;
            let idle = {
                let st = lock(&me.state);
                st.viewers == 0 && st.idle == epoch && !st.closed
            };
            if idle {
                tracing::debug!(topic = "tuner", channel = me.channel, "the last viewer left: the channel's upstream closed");
                me.close();
            }
        });
    }

    /// Ends the upstream: the source is dropped, the tuner is free, and every viewer's stream ends.
    pub(crate) fn close(self: &Arc<Self>) {
        self.end(Ending::Eof, true);
    }

    fn end(self: &Arc<Self>, how: Ending, abort: bool) {
        let (task, held, reader) = {
            let mut st = lock(&self.state);
            if st.closed {
                return;
            }
            st.closed = true;
            for q in &st.queues {
                lock(q).end(how.clone());
            }
            (st.task.take(), st.held.take(), st.reader.take())
        };
        if abort && let Some(t) = task {
            t.abort();
        }
        drop((held, reader));
        if let Some(map) = self.map.upgrade() {
            let mut m = lock(&map);
            if m.get(&self.channel).is_some_and(|u| Arc::ptr_eq(u, self)) {
                m.remove(&self.channel);
            }
        }
    }

    /// Some bytes have come from the source: it works.
    pub(crate) fn flowing(&self) -> bool {
        let st = lock(&self.state);
        st.flowing && !st.closed
    }

    /// How many viewers it has.
    #[cfg(test)]
    pub(crate) fn viewers(&self) -> usize {
        lock(&self.state).viewers
    }

    /// Whether it has closed.
    #[cfg(test)]
    pub(crate) fn closed(&self) -> bool {
        lock(&self.state).closed
    }

    /// A viewer's stream. The first one starts the read of the source.
    pub(crate) fn subscribe(self: &Arc<Self>) -> Result<Viewer, Fail> {
        let mut st = lock(&self.state);
        if st.closed {
            return Err(Fail::NotFound);
        }
        if let Some(r) = st.reader.take() {
            st.task = Some(tokio::spawn(pump(self.clone(), r)));
        } else if st.task.is_none() {
            return Err(Fail::NotFound);
        }
        let q = Arc::new(Mutex::new(Queue {
            items: VecDeque::new(),
            bytes: 0,
            waker: None,
            join: Join::Waiting,
            seen: 0,
            skipped: 0,
            ended: None,
            told: false,
        }));
        st.queues.push(q.clone());
        Ok(Viewer { q, up: self.clone() })
    }

    /// Bytes from the source, to every viewer.
    fn push(&self, b: Bytes) {
        let mut guard = lock(&self.state);
        let st = &mut *guard;
        if st.closed {
            return;
        }
        st.flowing = true;
        let Some(chunk) = st.tables.align(b) else { return };
        let cap = self.limits.queue_bytes;
        let mut boundary: Option<Option<usize>> = None;
        let mut start: Option<Bytes> = None;
        for q in &st.queues {
            let mut q = lock(q);
            if q.join == Join::Live {
                if q.bytes == 0 || q.bytes + chunk.len() <= cap {
                    q.put(chunk.clone());
                    continue;
                }
                // Behind by more than the allowance: what is waiting is dropped, and the viewer starts again at the next PAT.
                q.items.clear();
                q.bytes = 0;
                q.join = Join::Waiting;
                q.seen = 0;
                q.skipped += 1;
            }
            let at = *boundary.get_or_insert_with(|| first_pat(&chunk));
            match at {
                Some(i) => {
                    let s = start.get_or_insert_with(|| st.tables.prelude(Some(&chunk[i * PKT..(i + 1) * PKT])));
                    q.put(s.clone());
                    if (i + 1) * PKT < chunk.len() {
                        q.put(chunk.slice((i + 1) * PKT..));
                    }
                    q.join = Join::Live;
                }
                None => {
                    q.seen += chunk.len();
                    if q.seen >= self.limits.wait_bytes {
                        // No PAT for a long while: start anyway, with the tables if they are known.
                        if let Some(t) = st.tables.known() {
                            q.put(t);
                        }
                        q.put(chunk.clone());
                        q.join = Join::Live;
                    }
                }
            }
        }
        st.tables.learn(&chunk);
    }
}

/// Reads the source for everyone.
async fn pump(up: Arc<Upstream>, mut reader: ByteStream) {
    // The guard's own look is kept on the channel, so a playlist channel that says nothing is found clear
    // by playing it, and a scrambled one is found encrypted.
    let tell = |why: &str| {
        if let Some(n) = &up.note {
            n(why);
        }
    };
    let clear = || up.guard.as_ref().is_some_and(GuardHandle::verified);
    let mut told = false;
    let how = loop {
        match reader.next().await {
            Some(Ok(b)) => {
                up.push(b);
                if !told && clear() {
                    told = true;
                    tell("");
                }
            }
            Some(Err(e)) => {
                if is_scrambled(&e) {
                    tell(SCRAMBLED_REASON);
                }
                break Ending::Failed(public_text(&e.to_string()));
            }
            None => {
                if !told && clear() {
                    tell("");
                }
                break Ending::Eof;
            }
        }
    };
    up.end(how, false);
}

/// A viewer's stream of MPEG-TS.
pub struct Viewer {
    q: Arc<Mutex<Queue>>,
    up: Arc<Upstream>,
}

impl Viewer {
    /// How often this viewer fell behind and skipped ahead.
    #[cfg(test)]
    pub(crate) fn skipped(&self) -> u64 {
        lock(&self.q).skipped
    }

    /// How much is waiting for it.
    #[cfg(test)]
    pub(crate) fn queued(&self) -> usize {
        lock(&self.q).bytes
    }
}

impl FStream for Viewer {
    type Item = std::io::Result<Bytes>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let mut q = lock(&self.q);
        if let Some(b) = q.items.pop_front() {
            q.bytes -= b.len();
            return Poll::Ready(Some(Ok(b)));
        }
        match q.ended.clone() {
            Some(Ending::Failed(why)) if !q.told => {
                q.told = true;
                Poll::Ready(Some(Err(std::io::Error::other(why))))
            }
            Some(_) => Poll::Ready(None),
            None => {
                q.waker = Some(cx.waker().clone());
                Poll::Pending
            }
        }
    }
}

impl Drop for Viewer {
    fn drop(&mut self) {
        lock(&self.up.state).queues.retain(|q| !Arc::ptr_eq(q, &self.q));
    }
}

fn is_aligned(b: &[u8]) -> bool {
    b.len() >= PKT && b.len().is_multiple_of(PKT) && b[0] == SYNC && b[b.len() - PKT] == SYNC
}

fn pid(p: &[u8]) -> u16 {
    (u16::from(p[1] & 0x1f) << 8) | u16::from(p[2])
}

/// The section a packet starts, when it holds all of it (a PAT or PMT nearly always does).
fn section(p: &[u8]) -> Option<&[u8]> {
    if p[1] & 0x40 == 0 {
        return None;
    }
    let mut at = match (p[3] >> 4) & 3 {
        1 => 4,
        3 => 5 + usize::from(p[4]),
        _ => return None,
    };
    at += 1 + usize::from(*p.get(at)?);
    let len = (usize::from(*p.get(at + 1)? & 0x0f) << 8) | usize::from(*p.get(at + 2)?);
    p.get(at..at + 3 + len)
}

/// The first packet of a chunk that starts a whole PAT.
fn first_pat(chunk: &[u8]) -> Option<usize> {
    chunk.chunks_exact(PKT).position(|p| pid(p) == 0 && section(p).is_some_and(|s| s[0] == 0))
}

impl Tables {
    /// Cuts bytes into whole packets. A chunk that already is whole (what a source nearly always sends) passes as it is.
    fn align(&mut self, b: Bytes) -> Option<Bytes> {
        if self.carry.is_empty() && is_aligned(&b) {
            return Some(b);
        }
        self.carry.extend_from_slice(&b);
        let c = &mut self.carry;
        let mut i = 0;
        while i < c.len() && !(c[i] == SYNC && (i + PKT >= c.len() || c[i + PKT] == SYNC)) {
            i += 1;
        }
        c.drain(..i);
        let n = c.len() / PKT;
        if n == 0 {
            return None;
        }
        let out = Bytes::copy_from_slice(&c[..n * PKT]);
        c.drain(..n * PKT);
        Some(out)
    }

    /// Keeps the latest PAT and PMTs a chunk carries.
    fn learn(&mut self, chunk: &[u8]) {
        for p in chunk.chunks_exact(PKT) {
            let id = pid(p);
            if id == 0 {
                if let Some(s) = section(p).filter(|s| s[0] == 0 && s.len() >= 12) {
                    self.pmt_pids = s[8..s.len() - 4]
                        .chunks_exact(4)
                        .filter(|e| e[0] != 0 || e[1] != 0)
                        .map(|e| (u16::from(e[2] & 0x1f) << 8) | u16::from(e[3]))
                        .take(MAX_PMTS)
                        .collect();
                    self.pmts.retain(|(p, _)| self.pmt_pids.contains(p));
                    self.pat = Some(Bytes::copy_from_slice(p));
                }
            } else if self.pmt_pids.contains(&id) && section(p).is_some_and(|s| s[0] == 2) {
                let copy = Bytes::copy_from_slice(p);
                match self.pmts.iter_mut().find(|(i, _)| *i == id) {
                    Some(e) => e.1 = copy,
                    None => self.pmts.push((id, copy)),
                }
            }
        }
    }

    /// The tables to put first: the PAT given, else the latest one, then the latest PMTs.
    fn prelude(&self, pat: Option<&[u8]>) -> Bytes {
        let mut v = Vec::with_capacity(PKT * (1 + self.pmts.len()));
        match pat {
            Some(p) => v.extend_from_slice(p),
            None => {
                if let Some(p) = &self.pat {
                    v.extend_from_slice(p);
                }
            }
        }
        for (_, p) in &self.pmts {
            v.extend_from_slice(p);
        }
        Bytes::from(v)
    }

    /// The tables to start with when no PAT shows up, if they are known.
    fn known(&self) -> Option<Bytes> {
        self.pat.as_ref().map(|_| self.prelude(None))
    }
}

/// Packets for tests: the PAT and PMT of one program, and payload on other PIDs.
#[cfg(test)]
pub(crate) mod fixtures {
    use super::{PKT, SYNC};

    /// The PMT's PID.
    pub const PMT_PID: u16 = 0x100;
    /// A payload PID.
    pub const VIDEO_PID: u16 = 0x101;

    /// A packet with a payload on `pid`, starting `section` when there is one.
    pub fn packet(pid: u16, cc: u8, section: Option<&[u8]>) -> [u8; PKT] {
        let mut p = [0xffu8; PKT];
        p[0] = SYNC;
        p[1] = ((pid >> 8) as u8 & 0x1f) | if section.is_some() { 0x40 } else { 0 };
        p[2] = pid as u8;
        p[3] = 0x10 | (cc & 0x0f);
        if let Some(s) = section {
            p[4] = 0;
            p[5..5 + s.len()].copy_from_slice(s);
        }
        p
    }

    /// A PAT naming one program on `PMT_PID`.
    pub fn pat() -> Vec<u8> {
        let mut s = vec![0x00, 0xb0, 0x0d, 0x00, 0x01, 0xc1, 0x00, 0x00, 0x00, 0x01, 0xe0 | (PMT_PID >> 8) as u8, PMT_PID as u8];
        s.extend_from_slice(&[0, 0, 0, 0]);
        s
    }

    /// A PMT.
    pub fn pmt() -> Vec<u8> {
        let mut s = vec![0x02, 0xb0, 0x0d, 0x00, 0x01, 0xc1, 0x00, 0x00, 0xe1, 0x01, 0xf0, 0x00];
        s.extend_from_slice(&[0, 0, 0, 0]);
        s
    }

    /// PAT, PMT and `payload` video packets, numbered from `cc`.
    pub fn with_tables(cc: u8, payload: usize) -> Vec<u8> {
        let mut v = packet(0, cc, Some(&pat())).to_vec();
        v.extend_from_slice(&packet(PMT_PID, cc, Some(&pmt())));
        for i in 0..payload {
            v.extend_from_slice(&packet(VIDEO_PID, cc.wrapping_add(i as u8), None));
        }
        v
    }

    /// `n` video packets, with no tables.
    pub fn video(cc: u8, n: usize) -> Vec<u8> {
        (0..n).flat_map(|i| packet(VIDEO_PID, cc.wrapping_add(i as u8), None)).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::{fixtures::*, *};

    #[test]
    fn a_pat_is_found_and_a_payload_packet_is_not() {
        let a = packet(0, 0, Some(&pat()));
        let b = packet(VIDEO_PID, 0, None);
        let both = [b, a].concat();
        assert_eq!(first_pat(&both), Some(1));
        assert_eq!(first_pat(&b), None);
    }

    #[test]
    fn tables_are_learnt_and_come_first_for_a_new_viewer() {
        let mut t = Tables::default();
        t.learn(&with_tables(0, 2));
        let pre = t.prelude(None);
        assert_eq!(pre.len(), 2 * PKT, "the PAT and the PMT");
        assert_eq!(pid(&pre[..PKT]), 0);
        assert_eq!(pid(&pre[PKT..]), PMT_PID);
    }

    #[test]
    fn unaligned_bytes_are_cut_into_whole_packets() {
        let mut t = Tables::default();
        let a = video(0, 3);
        assert!(t.align(Bytes::copy_from_slice(&a[..100])).is_none());
        let out = t.align(Bytes::copy_from_slice(&a[100..400])).unwrap();
        assert_eq!(out.len(), 2 * PKT);
        let out = t.align(Bytes::copy_from_slice(&a[400..])).unwrap();
        assert_eq!(out.len(), PKT);
        assert!(t.carry.is_empty());
    }

    #[test]
    fn garbage_before_the_first_sync_is_dropped() {
        let mut t = Tables::default();
        let mut a = vec![1, 2, 3];
        a.extend_from_slice(&video(0, 2));
        let out = t.align(Bytes::from(a)).unwrap();
        assert_eq!(out.len(), 2 * PKT);
        assert_eq!(out[0], SYNC);
    }
}
