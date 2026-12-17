// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 WittyWilla and contributors

//! The rule that every driver passes the guard, and what the driver list says about itself.
//! (Ports of TestEveryDriverPassesTheGuard and TestDriversDescribeThemselves.)
#![allow(missing_docs)]

mod f2support;

use async_trait::async_trait;
use bytes::Bytes;
use futures_util::StreamExt;
use wittytuner_core::error::{Error, is_encrypted};
use wittytuner_core::{
    ByteStream, Channel, Config, Env, Info, ProgressFn, ScanOptions, Source, Stream, checked, drivers, mpegts, new_source, secret_fields,
};

/// A driver that forgot about the guard.
struct Fake(Vec<u8>);

#[async_trait]
impl Source for Fake {
    fn info(&self) -> Info {
        Info::default()
    }
    async fn channels(&self) -> wittytuner_core::Result<Vec<Channel>> {
        Ok(vec![])
    }
    async fn scan(&self, _: ScanOptions, _: ProgressFn<'_>) -> wittytuner_core::Result<Vec<Channel>> {
        Ok(vec![])
    }
    async fn open(&self, _: &Channel) -> wittytuner_core::Result<Stream> {
        let b = Bytes::from(self.0.clone());
        let r: ByteStream = Box::pin(futures_util::stream::iter(b.chunks(1880).map(|c| Ok(Bytes::copy_from_slice(c))).collect::<Vec<_>>()));
        Ok(Stream::from_reader(r))
    }
}

#[tokio::test]
async fn every_driver_passes_the_guard() {
    let s = checked(Box::new(Fake(f2support::ts_packets(0x100, true, 3000))));
    let marked = Channel { name: "L".into(), encrypted: "marked".into(), ..Channel::default() };
    let err = s.open(&marked).await.expect_err("a marked channel must not reach the driver");
    assert!(is_encrypted(&err), "{err}");
    let mut st = s.open(&Channel { name: "L".into(), ..Channel::default() }).await.expect("opens");
    assert!(st.guard.is_some(), "raw MPEG-TS must get a guard whatever the driver does");
    let mut failed = None;
    while let Some(c) = st.reader.as_mut().unwrap().next().await {
        if let Err(e) = c {
            failed = Some(e);
            break;
        }
    }
    assert!(failed.is_some_and(|e| mpegts::is_scrambled(&e)));
}

#[test]
#[ignore = "needs every driver merged (network, satip, dvb, v4l2, capture, command, demo, backend, xtream): run it once the forks are merged"]
fn drivers_describe_themselves() {
    let want =
        ["iptv", "stream", "network", "satip", "dvb", "v4l2", "dshow", "avfoundation", "bda", "backend", "command", "xtream", "demo"];
    let list = drivers(&Env::default());
    for d in &list {
        assert!(want.contains(&d.id.as_str()), "unexpected driver {}", d.id);
        assert!(!d.name.is_empty() && !d.description.is_empty() && !d.status.is_empty(), "{} describes itself poorly", d.id);
    }
    for id in want {
        assert!(list.iter().any(|d| d.id == id), "driver {id} missing");
    }
    assert_eq!(secret_fields("backend").len(), 1, "the backend's password is a secret");
    assert_eq!(secret_fields("xtream"), vec!["password".to_string()], "the provider's password is a secret");
    assert!(new_source("nope", Config::default(), Env::default()).is_err(), "unknown driver");
    assert!(new_source("bda", Config::default(), Env::default()).is_err(), "a planned driver cannot be used");
    assert!(matches!(new_source("nope", Config::default(), Env::default()), Err(Error::Msg(_))));
}

#[test]
fn the_playlist_drivers_are_listed() {
    let list = drivers(&Env::default());
    for id in ["iptv", "stream"] {
        let d = list.iter().find(|d| d.id == id).expect(id);
        assert!(d.available && !d.fields.is_empty());
    }
}
