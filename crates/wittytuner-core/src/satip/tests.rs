// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 WittyWilla and contributors

//! Ports of satip_test.go, TestSATIP (tuner_test.go) and TestSATIPPlaylistErrorPageIsNotChannels.

use std::sync::Arc;

use super::*;
use crate::network::testserver::{Resp, TestServer};
use crate::programs::SystemPrograms;
use crate::tuner::new_source;

fn satip_at(host: &str) -> Satip {
    Satip::new(Config::default(), Env::default(), host.to_string())
}

/// A channel list from a SAT>IP server names its tunings; it can't send FFmpeg somewhere else.
#[tokio::test]
async fn satip_tuning_stays_on_its_server() {
    let env = Env { programs: Arc::new(SystemPrograms { ffmpeg: Some("no-such-program".into()) }), ..Env::default() };
    let s = new_source("satip", Config { name: "S".into(), options: [("server".to_string(), "192.0.2.60:554".to_string())].into() }, env)
        .unwrap();
    for loc in ["rtsp://192.168.1.1/?src=1&freq=1", "rtsp://user:pw@192.168.1.1:554/x", "rtsp://[::1]/x"] {
        let e = s.open(&Channel { name: "C".into(), locator: loc.into(), ..Default::default() }).await.unwrap_err().to_string();
        assert!(e.contains("its server"), "{loc}: {e}");
    }
    for loc in ["rtsp://192.0.2.60/?src=1", "rtsp://192.0.2.60:554/?src=1", "RTSP://192.0.2.60/?src=1"] {
        if let Err(e) = s.open(&Channel { name: "C".into(), locator: loc.into(), ..Default::default() }).await {
            assert!(!e.to_string().contains("its server"), "{loc}: {e}");
        }
    }
}

#[tokio::test]
async fn satip_tuning_url_and_checks() {
    let s = satip_at("192.168.1.60");
    let q = check_tuning("src=1&freq=11362&pol=h&msys=dvbs2&sr=22000&fec=23").unwrap();
    let u = s.tune_url(&q, "0,17,18");
    assert!(u.starts_with("rtsp://192.168.1.60/?") && u.contains("freq=11362") && u.ends_with("&pids=0,17,18"), "{u}");
    assert!(check_tuning("freq=1&x=2").is_err(), "unknown settings must be refused");
    assert!(check_tuning("src=1").is_err(), "no frequency");
    let bad =
        new_source("satip", Config { options: [("server".to_string(), "a/b".to_string())].into(), ..Default::default() }, Env::default());
    assert!(bad.is_err(), "bad host");
    let e = satip_at("").open(&Channel { encrypted: "x".into(), ..Default::default() }).await.unwrap_err();
    assert!(matches!(e, Error::Encrypted(_)), "{e}");
}

/// A SAT>IP server's error page isn't a channel list: each line of it became a channel.
#[tokio::test]
async fn satip_playlist_error_page_is_not_channels() {
    let srv = TestServer::start(|_| Resp::status(404)).await;
    let s = Satip::new(
        Config { options: [("playlist".to_string(), format!("{}/channels.m3u", srv.url()))].into(), ..Default::default() },
        Env::default(),
        "127.0.0.1".into(),
    );
    let got = s.channels().await;
    assert!(got.is_err(), "an error page gave {} channels", got.map(|c| c.len()).unwrap_or(0));
}

#[test]
fn satip_description_is_read() {
    let xml = br#"<root xmlns="urn:x"><device><friendlyName>Dish Box</friendlyName><X_SATIPCAP xmlns="urn:y">DVBS2-4</X_SATIPCAP></device></root>"#;
    assert_eq!(parse_description(xml), Some(("Dish Box".into(), "DVBS2-4".into())));
}
