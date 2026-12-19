// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 WittyWilla and contributors

use std::pin::Pin;
use std::task::{Context, Poll};

use bytes::{Bytes, BytesMut};
use futures_core::Stream as FStream;

use super::demux::{Demux, crc32};
use super::guard::GuardHandle;
use super::tables::{parse_pat, parse_pmt};
use super::{PACKET_SIZE, PID_EIT, PID_PAT, PID_PSIP, PID_SDT, for_each_packet, parse_packet};
use crate::error::Error;
use crate::tuner::ByteStream;

/// Passes one programme from a stream that carries many: its PAT (rewritten to list only it), PMT, audio
/// and video, and the guide tables.
pub struct ProgramFilter {
    inner: ByteStream,
    program: u16,
    pmt: u16,
    keep: [u64; 128],
    dem: Demux,
    carry: Vec<u8>,
    out: BytesMut,
    cc: u8,
    guard: Option<GuardHandle>,
}

fn set(keep: &mut [u64; 128], pid: u16) {
    let p = (pid & 0x1fff) as usize;
    keep[p / 64] |= 1 << (p % 64);
}

fn has(keep: &[u64; 128], pid: u16) -> bool {
    let p = (pid & 0x1fff) as usize;
    keep[p / 64] & (1 << (p % 64)) != 0
}

impl ProgramFilter {
    /// Keeps only this programme of `inner`.
    pub fn new(inner: ByteStream, program: u16) -> Self {
        let mut keep = [0u64; 128];
        for p in [PID_EIT, PID_PSIP, PID_SDT, 0x14] {
            set(&mut keep, p);
        }
        ProgramFilter {
            inner,
            program,
            pmt: 0,
            keep,
            dem: Demux::new(&[PID_PAT]),
            carry: Vec::with_capacity(PACKET_SIZE),
            out: BytesMut::new(),
            cc: 0,
            guard: None,
        }
    }

    /// Says which guard watches the stream underneath, so [`fatal`](Self::fatal) can pass its reason on.
    pub fn with_guard(mut self, g: GuardHandle) -> Self {
        self.guard = Some(g);
        self
    }

    /// Passes on a guard's reason from underneath.
    pub fn fatal(&self) -> Option<Error> {
        self.guard.as_ref().and_then(GuardHandle::fatal)
    }

    /// Builds the single-programme PAT.
    fn pat_packet(&mut self) -> [u8; PACKET_SIZE] {
        let mut sec = vec![0x00, 0xb0, 0x0d, 0x00, 0x01, 0xc1, 0x00, 0x00, (self.program >> 8) as u8, self.program as u8];
        sec.extend([0xe0 | (self.pmt >> 8) as u8, self.pmt as u8]);
        sec.extend(crc32(&sec).to_be_bytes());
        let mut p = [0xffu8; PACKET_SIZE];
        p[..5].copy_from_slice(&[0x47, 0x40, 0x00, 0x10 | (self.cc & 0x0f), 0x00]);
        self.cc = self.cc.wrapping_add(1);
        p[5..5 + sec.len()].copy_from_slice(&sec);
        p
    }

    fn consume(&mut self, b: &[u8]) {
        let mut carry = std::mem::take(&mut self.carry);
        for_each_packet(&mut carry, b, &mut |p| self.packet(p));
        self.carry = carry;
    }

    fn packet(&mut self, p: &[u8]) {
        let Some(h) = parse_packet(p) else { return };
        let program = self.program;
        let mut new_pmt: Option<u16> = None;
        let cur = self.pmt;
        let keep = &mut self.keep;
        self.dem.feed(&h, &mut |pid, s| {
            if pid == PID_PAT {
                for pr in parse_pat(s) {
                    if pr.number == program && pr.pmt_pid != new_pmt.unwrap_or(cur) {
                        new_pmt = Some(pr.pmt_pid);
                        set(keep, pr.pmt_pid);
                    }
                }
            } else if let Some(m) = parse_pmt(s)
                && m.program == program
            {
                set(keep, m.pcr);
                for e in &m.streams {
                    set(keep, e.pid);
                }
            }
        });
        if let Some(pid) = new_pmt {
            self.pmt = pid;
            self.dem.add(pid);
        }
        if h.pid == PID_PAT {
            if self.pmt != 0 && h.start {
                let pat = self.pat_packet();
                self.out.extend_from_slice(&pat);
            }
        } else if has(&self.keep, h.pid) {
            self.out.extend_from_slice(p);
        }
    }
}

impl FStream for ProgramFilter {
    type Item = std::io::Result<Bytes>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        loop {
            match self.inner.as_mut().poll_next(cx) {
                Poll::Ready(Some(Ok(b))) => {
                    self.consume(&b);
                    if !self.out.is_empty() {
                        let out = self.out.split().freeze();
                        return Poll::Ready(Some(Ok(out)));
                    }
                }
                Poll::Ready(Some(Err(e))) => return Poll::Ready(Some(Err(e))),
                Poll::Ready(None) => return Poll::Ready(None),
                Poll::Pending => return Poll::Pending,
            }
        }
    }
}
