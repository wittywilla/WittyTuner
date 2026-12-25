// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 WittyWilla and contributors

//! Live streams with the real FFmpeg, from a web server on this machine: a playlist's channels opened,
//! tested, checked and stopped the way they are when someone watches. Without FFmpeg they are left out.

use crate::{
    fail::Fail,
    host::Tools,
    tests::{Fake, Rig, rig_with},
};
use futures_util::StreamExt;
use std::{
    collections::BTreeMap,
    net::SocketAddr,
    process::Command,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst},
    },
    time::{Duration, Instant},
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
    task::JoinHandle,
};

/// Where a program is, if this machine has it.
fn tool(name: &str) -> Option<String> {
    [name.to_owned(), format!("/opt/homebrew/bin/{name}")].into_iter().find(|p| Command::new(p).arg("-version").output().is_ok())
}

/// A second of MPEG-2 picture and sound that nothing plays.
fn segment(ffmpeg: &str) -> Vec<u8> {
    let out = Command::new(ffmpeg)
        .args(["-hide_banner", "-loglevel", "error", "-f", "lavfi", "-i", "testsrc=s=64x64:r=25:d=1"])
        .args(["-f", "lavfi", "-i", "anullsrc=d=1", "-shortest", "-c:v", "mpeg2video", "-c:a", "mp2", "-f", "mpegts", "-"])
        .output()
        .expect("FFmpeg runs");
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    out.stdout
}

/// A provider: `/<name>/live.m3u8` is a live playlist, `/hang/...` never answers, anything else is gone.
struct Provider {
    addr: SocketAddr,
    locked: Arc<AtomicBool>,
    keys: Arc<AtomicUsize>,
    asked: Arc<Mutex<Vec<String>>>,
    task: JoinHandle<()>,
}

impl Drop for Provider {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl Provider {
    async fn start(segment: Vec<u8>) -> Provider {
        let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap();
        let (locked, keys, asked) = (Arc::new(AtomicBool::new(false)), Arc::new(AtomicUsize::new(0)), Arc::new(Mutex::new(vec![])));
        let (lo, ke, a, segment, began) = (locked.clone(), keys.clone(), asked.clone(), Arc::new(segment), Instant::now());
        let task = tokio::spawn(async move {
            while let Ok((mut c, _)) = l.accept().await {
                let (lo, ke, a, segment) = (lo.clone(), ke.clone(), a.clone(), segment.clone());
                tokio::spawn(async move {
                    let mut b = vec![];
                    while !b.ends_with(b"\r\n\r\n") {
                        let Ok(x) = c.read_u8().await else { return };
                        b.push(x);
                    }
                    let text = String::from_utf8_lossy(&b).into_owned();
                    let path = text.split(' ').nth(1).unwrap_or("/").to_owned();
                    a.lock().unwrap().push(path.clone());
                    if path.starts_with("/hang/") {
                        tokio::time::sleep(Duration::from_secs(60)).await;
                        return;
                    }
                    let body = if path.starts_with("/gone/") {
                        None
                    } else if path.ends_with("/live.m3u8") {
                        let first = began.elapsed().as_secs();
                        let key = if lo.load(SeqCst) { "#EXT-X-KEY:METHOD=AES-128,URI=\"/key\"\n" } else { "" };
                        let mut s = format!("#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:1\n#EXT-X-MEDIA-SEQUENCE:{first}\n{key}");
                        for i in first..first + 3 {
                            s.push_str(&format!("#EXT-X-DISCONTINUITY\n#EXTINF:1,\nseg{i}.ts\n"));
                        }
                        Some(s.into_bytes())
                    } else if path == "/key" {
                        ke.fetch_add(1, SeqCst);
                        Some(vec![0; 16])
                    } else {
                        Some(segment.to_vec())
                    };
                    let (status, body) = body.map_or(("404 Not Found", vec![]), |b| ("200 OK", b));
                    let head = format!("HTTP/1.1 {status}\r\nConnection: close\r\nContent-Length: {}\r\n\r\n", body.len());
                    let _ = c.write_all(head.as_bytes()).await;
                    let _ = c.write_all(&body).await;
                    let _ = c.shutdown().await;
                });
            }
        });
        Provider { addr, locked, keys, asked, task }
    }
}

/// A playlist tuner over the provider, with a channel for each name. `None` without FFmpeg.
async fn live(names: &[&str]) -> Option<(Rig, Provider, i64, Vec<i64>)> {
    let (Some(ffmpeg), Some(ffprobe)) = (tool("ffmpeg"), tool("ffprobe")) else {
        eprintln!("left out: this needs FFmpeg and FFprobe");
        return None;
    };
    let p = Provider::start(segment(&ffmpeg)).await;
    let r = rig_with(Fake { tools: Tools { ffmpeg: Some(ffmpeg), ffprobe: Some(ffprobe) }, ..Fake::default() });
    let mut list = String::from("#EXTM3U\n");
    for n in names {
        list.push_str(&format!("#EXTINF:-1,{n}\nhttp://{}/{n}/live.m3u8\n", p.addr));
    }
    let path = r.file("live.m3u", &list);
    let t = r.m.create("iptv", "Live", BTreeMap::from([("playlist".to_owned(), path)]), true, 4).await.unwrap().id;
    let all = r.m.all_channels();
    let ids = names.iter().map(|n| all.iter().find(|c| c.name == *n).unwrap().id).collect();
    Some((r, p, t, ids))
}

#[tokio::test(flavor = "multi_thread")]
async fn a_live_channel_plays_as_mpeg_ts_until_a_key_appears() {
    let Some((r, p, _, ids)) = live(&["gone", "one"]).await else { return };
    // The first is off the air, so its backup plays.
    let o = r.m.open(ids[0], 0, 0, &[ids[1]]).await.unwrap();
    assert_eq!((o.channel, o.recheck, o.home), (ids[1], true, true));
    assert_eq!(o.route, format!("/stream/{}", o.slot));
    assert_eq!(r.m.status()[0].in_use, 1);
    assert_eq!(r.m.recheck(&o.slot).await.unwrap().0, "", "nothing is wrong with it yet");

    let mut body = r.m.stream_body(&o.slot).unwrap().into_data_stream();
    assert!(matches!(r.m.stream_body(&o.slot), Err(Fail::NotFound)), "a slot is read once");
    let mut got = vec![];
    let ended = tokio::time::timeout(Duration::from_secs(25), async {
        while let Some(Ok(b)) = body.next().await {
            got.extend_from_slice(&b);
            if got.len() > 188 * 100 {
                p.locked.store(true, SeqCst);
            }
        }
    })
    .await;
    assert!(ended.is_ok(), "it stops once the key is there");
    assert!(got.len() > 188 * 100 && got.chunks_exact(188).all(|x| x[0] == 0x47), "whole packets of MPEG-TS");
    assert_eq!(p.keys.load(SeqCst), 0, "nothing asked for the key");
    drop(body);
    assert_eq!(r.m.status()[0].in_use, 0, "the tuner is free again");
    let e = r.m.open(ids[1], 0, 0, &[]).await.unwrap_err();
    assert!(matches!(e, Fail::Encrypted(_)), "it is marked: {e:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn asking_again_finds_a_key_that_came_later() {
    let Some((r, p, _, ids)) = live(&["one"]).await else { return };
    let o = r.m.open(ids[0], 0, 0, &[]).await.unwrap();
    p.locked.store(true, SeqCst);
    let (why, _) = r.m.recheck(&o.slot).await.unwrap();
    assert!(why.contains("encrypted"), "{why}");
    r.m.release(&o.slot);
    assert!(matches!(r.m.recheck(&o.slot).await, Err(Fail::NotFound)));
    assert!(matches!(r.m.open(ids[0], 0, 0, &[]).await, Err(Fail::Encrypted(_))));
}

#[tokio::test(flavor = "multi_thread")]
async fn testing_a_channel_says_what_arrived() {
    let Some((r, p, t, ids)) = live(&["one", "gone"]).await else { return };
    let (good, gone) = tokio::join!(r.m.test_channel(t, 0), r.m.test_channel(t, ids[1]));
    let good = good.unwrap();
    assert!(good.ok && good.clear, "{good:?}");
    assert_eq!(good.channel.unwrap().id, ids[0], "it picks the first");
    assert!(
        good.video.contains("MPEG-2") && good.video.contains("64") && good.audio.contains("MPEG audio"),
        "{} / {}",
        good.video,
        good.audio
    );
    let gone = gone.unwrap();
    assert!(!gone.ok && gone.problem.is_some());
    assert!(!format!("{gone:?}").contains(&p.addr.to_string()), "no address is shown");
    assert_eq!(r.m.status()[0].in_use, 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_channel_check_tries_every_channel_and_keeps_what_it_found() {
    let Some((r, _p, t, ids)) = live(&["one", "gone", "two"]).await else { return };
    let s = r.m.start_health(t).unwrap();
    assert!(s.running && s.total == 3, "{s:?}");
    assert_eq!(r.m.start_health(t).unwrap().started, s.started, "starting it again changes nothing");
    assert_eq!(r.m.follow(t), Some(3), "its page follows the check");
    let done = tokio::time::timeout(Duration::from_secs(40), async {
        loop {
            let s = r.m.health_of(t).unwrap();
            if !s.running {
                return s;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!((done.done, done.ok, done.failing), (3, 2, 1));
    assert_eq!(r.m.follow(t), None, "and is left alone when nothing is changing");
    let of = |id: i64| r.m.all_channels().into_iter().find(|c| c.id == id).unwrap().health;
    assert_eq!([of(ids[0]), of(ids[1]), of(ids[2])], ["ok", "failing", "ok"]);
    assert!(!r.m.doctor().ok, "the module's own check names the failing one");
}

#[tokio::test(flavor = "multi_thread")]
async fn stopping_a_channel_check_ends_it_and_keeps_what_it_found() {
    let Some((r, p, t, ids)) = live(&["one", "hang", "hang2"]).await else { return };
    r.m.start_health(t).unwrap();
    tokio::time::timeout(Duration::from_secs(20), async {
        while r.m.health_of(t).unwrap().done < 1 || !p.asked.lock().unwrap().iter().any(|a| a.starts_with("/hang/")) {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    r.m.stop_health(t);
    let s = r.m.health_of(t).unwrap();
    assert!(!s.running && s.done >= 1 && s.done < 3, "{s:?}");
    assert_eq!(r.m.all_channels().into_iter().find(|c| c.id == ids[0]).unwrap().health, "ok");
    tokio::time::timeout(Duration::from_secs(5), async {
        while r.m.status()[0].in_use != 0 {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("its tuners are free again");
}

/// Nothing is opened as the module starts: a saved tuner answers when its channel is first wanted.
#[tokio::test(flavor = "multi_thread")]
async fn a_saved_tuner_plays_after_a_restart() {
    let Some((r, p, t, ids)) = live(&["one"]).await else { return };
    r.m.store.flush().unwrap();
    let store = crate::store::Store::open(Some(r.dir.path().join("data"))).unwrap();
    let again = crate::manager::Manager::new(store, r.host.clone(), false);
    // As the program does at each start: the folders whoever runs the machine named.
    again.allow_folders([r.dir.path().to_owned()]);
    p.asked.lock().unwrap().clear();
    assert_eq!(again.tuners().iter().map(|x| x.id).collect::<Vec<_>>(), [t]);
    assert_eq!(again.all_channels().iter().map(|c| c.id).collect::<Vec<_>>(), ids);
    assert!(p.asked.lock().unwrap().is_empty(), "starting asks nothing of the provider");
    let o = again.open(ids[0], 0, 0, &[]).await.unwrap();
    let mut body = again.stream_body(&o.slot).unwrap().into_data_stream();
    assert_eq!(body.next().await.unwrap().unwrap()[0], 0x47);
}
