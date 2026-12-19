// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 WittyWilla and contributors

//! Whole-flow tests of what playing a channel shows about it, as the host does it: a channel is added to a
//! tuner, opened through the manager, its stream is read to the end through the stream route's body, the
//! bytes go through the MPEG-TS guard, and the guard's verdict is reported with `tv.tuner` `note`, which
//! releases the slot. The module's own stream is not inspected (the host's look is the one that counts), so
//! the test stands in for the host with wittytuner-core's guard, the same logic the host runs. The devices
//! and streams are fakes on 127.0.0.1; nothing here calls `note_stream`.

use crate::{
    fail::Fail,
    tests::{Rig, rig},
};
use futures_util::StreamExt;
use std::{collections::BTreeMap, net::SocketAddr};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
    task::JoinHandle,
};
use wittytuner_core::{
    ByteStream,
    mpegts::{Guard, is_scrambled},
};

/// How many packets a fake stream holds: more than the guard needs to call a stream clear, and more than a
/// new viewer waits through for a PAT.
const PACKETS: usize = 6000;

pub(crate) fn ts_packets(scrambled: bool) -> Vec<u8> {
    let mut p = vec![0x47u8; 188];
    p[1] = 0x01;
    p[2] = 0x00;
    p[3] = 0x10 | if scrambled { 0x80 } else { 0 };
    p.repeat(PACKETS)
}

/// A tiny web server: `answer(path, own address)` gives a body, or nothing for "not found".
struct Site {
    addr: SocketAddr,
    task: JoinHandle<()>,
}

impl Site {
    async fn start(answer: impl Fn(&str, &str) -> Option<Vec<u8>> + Send + Sync + 'static) -> Site {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let base = format!("http://{addr}");
        let answer = std::sync::Arc::new(answer);
        let task = tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                let (answer, base) = (answer.clone(), base.clone());
                tokio::spawn(async move {
                    let mut buf = Vec::new();
                    let mut chunk = [0u8; 2048];
                    while !buf.windows(4).any(|w| w == b"\r\n\r\n") {
                        match sock.read(&mut chunk).await {
                            Ok(0) | Err(_) => return,
                            Ok(n) => buf.extend_from_slice(&chunk[..n]),
                        }
                    }
                    let text = String::from_utf8_lossy(&buf).into_owned();
                    let path = text.split(' ').nth(1).unwrap_or("/").split('?').next().unwrap_or("/").to_string();
                    let (status, body) = match answer(&path, &base) {
                        Some(b) => ("200 OK", b),
                        None => ("404 Not Found", Vec::new()),
                    };
                    let head = format!("HTTP/1.1 {status}\r\nConnection: close\r\nContent-Length: {}\r\n\r\n", body.len());
                    if sock.write_all(head.as_bytes()).await.is_ok() && sock.write_all(&body).await.is_ok() {
                        let _ = sock.shutdown().await;
                    }
                });
            }
        });
        Site { addr, task }
    }
}

impl Drop for Site {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// What a channel's page shows of its security, found again each time as the host would.
fn security_of(r: &Rig, channel: i64) -> String {
    r.m.all_channels().into_iter().find(|c| c.id == channel).expect("the channel is listed").security
}

fn channel_named(r: &Rig, name: &str) -> i64 {
    r.m.all_channels().into_iter().find(|c| c.name == name).unwrap_or_else(|| panic!("no channel {name}")).id
}

/// What the host's guard makes of the bytes of a stream: whether they ended well, and whether the guard
/// has checked enough of them to call the stream clear.
pub(crate) async fn guard_over(bytes: Vec<u8>) -> (bool, bool) {
    let reader: ByteStream = Box::pin(futures_util::stream::iter([Ok::<_, std::io::Error>(bytes::Bytes::from(bytes))]));
    let (mut guard, handle) = Guard::new(reader);
    let mut well = true;
    while let Some(next) = guard.next().await {
        if let Err(e) = next {
            assert!(is_scrambled(&e), "{e}");
            well = false;
            break;
        }
    }
    (well, handle.verified())
}

/// What the host does with a channel: opens it, reads its stream to the end, looks at the bytes with the
/// guard, reports what it saw with `note` (the contract's payload: `channel`, and `encrypted` or `clear`),
/// and releases the slot. Says whether the stream ended well.
async fn play_to_the_end(r: &Rig, channel: i64) -> bool {
    let opened = r.m.open(channel, 0, 0, &[]).await.expect("the channel opens");
    let body = r.m.stream_body(&opened.slot).expect("the stream route has it");
    let mut data = body.into_data_stream();
    let mut bytes = Vec::new();
    while let Some(next) = data.next().await {
        match next {
            Ok(b) => bytes.extend_from_slice(&b),
            Err(_) => break,
        }
    }
    drop(data);
    let (well, verified) = guard_over(bytes).await;
    // `tv.tuner` `note` hands exactly these to the manager: the channel, why it is encrypted, and whether it is clear.
    if well {
        r.m.note(channel, "", verified);
    } else {
        r.m.note(channel, "the signal itself is scrambled", false);
    }
    r.m.release(&opened.slot);
    well
}

#[tokio::test]
async fn a_playlist_channel_is_found_clear_by_playing_it() {
    let site = Site::start(|path, _| match path {
        "/ok.ts" => Some(ts_packets(false)),
        "/scrambled.ts" => Some(ts_packets(true)),
        _ => None,
    })
    .await;
    let r = rig();
    let list = format!(
        "#EXTM3U\n#EXTINF:-1 tvg-chno=\"1\",Long\nhttp://{a}/ok.ts\n#EXTINF:-1 tvg-chno=\"2\",Sneaky\nhttp://{a}/scrambled.ts\n",
        a = site.addr
    );
    let path = r.file("security.m3u", &list);
    r.m.create("iptv", "Playlist", BTreeMap::from([("playlist".to_string(), path)]), true, 0).await.unwrap();
    let (long, sneaky) = (channel_named(&r, "Long"), channel_named(&r, "Sneaky"));
    // A playlist with no licence lines doesn't say.
    assert_eq!(security_of(&r, long), "unknown");
    assert_eq!(security_of(&r, sneaky), "unknown");

    // Playing the clear one all the way through is what shows it.
    assert!(play_to_the_end(&r, long).await, "the clear stream ends well");
    assert_eq!(security_of(&r, long), "clear");

    // The scrambled one is stopped by the guard, labelled, and refused from then on.
    assert!(!play_to_the_end(&r, sneaky).await, "the guard stops a scrambled stream");
    assert_eq!(security_of(&r, sneaky), "encrypted");
    let refused = r.m.open(sneaky, 0, 0, &[]).await.unwrap_err();
    assert!(matches!(refused, Fail::Encrypted(_)), "{refused:?}");
    assert_eq!(refused.problem().code, "encrypted");
    assert_eq!(security_of(&r, long), "clear", "the other channel is untouched");
}

#[tokio::test]
async fn a_clear_atsc3_channel_plays_and_shows_clear() {
    let site = Site::start(|path, base| match path {
        "/discover.json" => Some(format!(r#"{{"FriendlyName":"Box","ModelNumber":"M","DeviceID":"1","TunerCount":4,"BaseURL":"{base}"}}"#).into_bytes()),
        "/lineup.json" => Some(
            format!(
                r#"[{{"GuideNumber":"11.1","GuideName":"WCLR3","VideoCodec":"HEVC","AudioCodec":"AC4","URL":"{base}/auto/v11.1"}},
                    {{"GuideNumber":"105.1","GuideName":"WLCK3","VideoCodec":"HEVC","AudioCodec":"AC4","Tags":"drm","URL":"{base}/auto/v105.1"}}]"#
            )
            .into_bytes(),
        ),
        "/auto/v11.1" | "/auto/v105.1" => Some(ts_packets(false)),
        _ => None,
    })
    .await;
    let r = rig();
    r.m.create("network", "Box", BTreeMap::from([("address".to_string(), site.addr.to_string())]), true, 0).await.unwrap();
    let all = r.m.all_channels();
    let clear = all.iter().find(|c| c.name == "WCLR3").expect("the channel is listed");
    assert!(clear.atsc3 && clear.encrypted.is_empty(), "the device names HEVC and AC-4 and says nothing against it: {clear:?}");
    let (id, before) = (clear.id, clear.security.clone());
    assert_eq!(before, "clear", "the device checked it");
    assert!(play_to_the_end(&r, id).await, "an unprotected ATSC 3.0 channel is an ordinary channel");
    assert_eq!(security_of(&r, id), "clear");
    // The one the device marks protected is still refused before the device is asked.
    let locked = channel_named(&r, "WLCK3");
    assert_eq!(security_of(&r, locked), "encrypted");
    assert!(matches!(r.m.open(locked, 0, 0, &[]).await.unwrap_err(), Fail::Encrypted(_)));
}
