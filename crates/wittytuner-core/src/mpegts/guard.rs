// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 WittyWilla and contributors

use std::fmt;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};

use bytes::Bytes;
use futures_core::Stream as FStream;

use super::demux::Demux;
use super::tables::{Event, parse_atsc_eit, parse_eit, parse_mgt};
use super::{PACKET_SIZE, PID_EIT, PID_PSIP, for_each_packet, parse_packet};
use crate::error::Error;
use crate::tuner::ByteStream;

/// How many scrambled packets end a stream, and in how many. A few stray bits must not stop a clear
/// channel; a real encrypted one sets them on nearly all of its audio and video.
const SCRAMBLE_WINDOW: u64 = 2048;
const SCRAMBLE_LIMIT: u64 = 512;

/// The error inside the `io::Error` a stopped stream returns.
#[derive(Debug)]
struct ScrambledMarker;

impl fmt::Display for ScrambledMarker {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("the stream is scrambled")
    }
}
impl std::error::Error for ScrambledMarker {}

/// Whether an I/O error from a guarded stream means the guard stopped it for scrambling (map it to
/// [`Error::Scrambled`]).
pub fn is_scrambled(e: &std::io::Error) -> bool {
    e.get_ref().is_some_and(|i| i.is::<ScrambledMarker>())
}

fn scrambled_err() -> std::io::Error {
    std::io::Error::new(std::io::ErrorKind::InvalidData, ScrambledMarker)
}

/// A callback for the guide events going by.
pub type OnEvent = Arc<dyn Fn(Event) + Send + Sync>;

#[derive(Default)]
struct Shared {
    fatal: AtomicBool,
    packets: AtomicU64,
    bypass: AtomicBool,
    on_event: Mutex<Option<OnEvent>>,
}

/// The way to reach a [`Guard`] once it is boxed into a stream.
#[derive(Clone)]
pub struct GuardHandle {
    shared: Arc<Shared>,
}

impl fmt::Debug for GuardHandle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GuardHandle").field("fatal", &self.is_fatal()).finish()
    }
}

impl GuardHandle {
    /// Receives the guide data going by. Set it before reading.
    pub fn set_on_event(&self, f: OnEvent) {
        *self.shared.on_event.lock().unwrap_or_else(|e| e.into_inner()) = Some(f);
    }
    /// Why the guard stopped the stream, if it did.
    pub fn fatal(&self) -> Option<Error> {
        self.is_fatal().then_some(Error::Scrambled)
    }
    /// Whether the guard stopped the stream.
    pub fn is_fatal(&self) -> bool {
        self.shared.fatal.load(Ordering::Relaxed)
    }
    /// Enough of the stream has gone by, unscrambled, to call it clear.
    pub fn verified(&self) -> bool {
        !self.is_fatal() && self.shared.packets.load(Ordering::Relaxed) >= SCRAMBLE_WINDOW
    }
    /// Stops looking: the stream passes untouched. For handing it to a server that watches it for
    /// itself: looking twice would cost twice, and only the server's look counts.
    pub fn bypass(&self) {
        self.shared.bypass.store(true, Ordering::Relaxed);
    }
}

/// Passes a transport stream through unchanged, while watching it. When the stream turns out to be
/// encrypted it stops with an error for which [`is_scrambled`] is true. It also collects the guide data
/// going by, which costs almost nothing.
pub struct Guard {
    inner: ByteStream,
    shared: Arc<Shared>,
    dem: Demux,
    carry: Vec<u8>,
    seen: u64,
    bad: u64,
}

impl Guard {
    /// Watches `inner`.
    pub fn new(inner: ByteStream) -> (Guard, GuardHandle) {
        let shared = Arc::new(Shared::default());
        let g = Guard {
            inner,
            shared: shared.clone(),
            dem: Demux::new(&[PID_EIT, PID_PSIP]),
            carry: Vec::with_capacity(PACKET_SIZE),
            seen: 0,
            bad: 0,
        };
        (g, GuardHandle { shared })
    }

    fn inspect(&mut self, b: &[u8]) {
        let Guard { shared, dem, carry, seen, bad, .. } = self;
        for_each_packet(carry, b, &mut |p| packet(shared, dem, seen, bad, p));
    }
}

fn packet(shared: &Shared, dem: &mut Demux, seen: &mut u64, bad: &mut u64, p: &[u8]) {
    let Some(h) = parse_packet(p) else { return };
    if h.pid == 0x1fff {
        return;
    }
    *seen += 1;
    shared.packets.fetch_add(1, Ordering::Relaxed);
    if h.scrambled {
        *bad += 1;
        if *bad >= SCRAMBLE_LIMIT {
            shared.fatal.store(true, Ordering::Relaxed);
            return;
        }
    }
    if *seen >= SCRAMBLE_WINDOW {
        *seen = 0;
        *bad = 0;
    }
    if !dem.wants(h.pid) {
        return;
    }
    let mut add: Vec<u16> = Vec::new();
    let mut cb: Option<Option<OnEvent>> = None;
    dem.feed(&h, &mut |pid, s| {
        if pid == PID_PSIP && s[0] == 0xc7 {
            add.extend(parse_mgt(s));
            return;
        }
        let f = cb.get_or_insert_with(|| shared.on_event.lock().unwrap_or_else(|e| e.into_inner()).clone());
        let Some(f) = f else { return };
        if s[0] == 0xcb {
            parse_atsc_eit(s).into_iter().for_each(|e| f(e));
        } else if pid == PID_EIT {
            parse_eit(s).into_iter().for_each(|e| f(e));
        }
    });
    for p in add {
        dem.add(p);
    }
}

impl FStream for Guard {
    type Item = std::io::Result<Bytes>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        if self.shared.fatal.load(Ordering::Relaxed) {
            return Poll::Ready(Some(Err(scrambled_err())));
        }
        match self.inner.as_mut().poll_next(cx) {
            Poll::Ready(Some(Ok(b))) => {
                if !self.shared.bypass.load(Ordering::Relaxed) {
                    self.inspect(&b);
                    if self.shared.fatal.load(Ordering::Relaxed) {
                        return Poll::Ready(Some(Err(scrambled_err())));
                    }
                }
                Poll::Ready(Some(Ok(b)))
            }
            other => other,
        }
    }
}
