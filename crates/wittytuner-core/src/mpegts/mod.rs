// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 WittyWilla and contributors

//! TODO: port of mpegts (stub). Only the Guard API is fixed here: other modules depend on it.

use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};

use bytes::Bytes;
use futures_core::Stream as FStream;

use crate::tuner::ByteStream;

/// A guide event.
#[derive(Debug, Clone, Default)]
pub struct Event;

/// Passes a transport stream through unchanged while watching it (stub).
pub struct Guard {
    inner: ByteStream,
    _shared: Arc<()>,
}

/// The way to reach a [`Guard`] once it is boxed into a stream.
#[derive(Clone, Default)]
pub struct GuardHandle {
    _shared: Arc<()>,
}

impl Guard {
    /// Watches `inner`.
    pub fn new(inner: ByteStream) -> (Guard, GuardHandle) {
        let s = Arc::new(());
        (Guard { inner, _shared: s.clone() }, GuardHandle { _shared: s })
    }
}

impl FStream for Guard {
    type Item = std::io::Result<Bytes>;
    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        self.inner.as_mut().poll_next(cx)
    }
}
