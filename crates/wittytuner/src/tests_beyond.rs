// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 WittyWilla and contributors

//! Tests of what goes beyond the Go module: one upstream shared by every viewer of a channel, and the
//! scheduled channel-list refresh and health pass. A fake source stands in for the tuner or provider; the
//! clock is paused where time matters, and nothing here asserts on wall-clock time.

use crate::{
    fail::Fail,
    manager::lock,
    share::{ShareLimits, Upstream, Viewer, fixtures::*},
    tests::{Rig, rig},
};
use async_trait::async_trait;
use bytes::Bytes;
use futures_util::StreamExt;
use std::{
    collections::HashSet,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering::SeqCst},
    },
    time::Duration,
};
use tokio::sync::mpsc::{UnboundedSender, unbounded_channel};
use wittytuner_core::{
    ByteStream, Channel, Info, ProgressFn, ScanOptions, Source, Stream,
    error::{Error, Result as CResult},
};

const PKT: usize = 188;

/// A tuner that counts what it is asked. A live one gives streams the test feeds; the others give a burst
/// of packets, enough for a health check.
#[derive(Default)]
struct FakeSource {
    opens: AtomicUsize,
    reads: AtomicUsize,
    live: bool,
    list: Mutex<Vec<Channel>>,
    dead: Mutex<HashSet<String>>,
    feeds: Mutex<Vec<UnboundedSender<std::io::Result<Bytes>>>>,
}

impl FakeSource {
    fn opens(&self) -> usize {
        self.opens.load(SeqCst)
    }

    fn feed(&self, n: usize) -> UnboundedSender<std::io::Result<Bytes>> {
        self.feeds.lock().unwrap()[n].clone()
    }
}

#[async_trait]
impl Source for FakeSource {
    fn info(&self) -> Info {
        Info { driver: "iptv".into(), name: "Fake".into(), ..Info::default() }
    }
    async fn channels(&self) -> CResult<Vec<Channel>> {
        self.reads.fetch_add(1, SeqCst);
        Ok(self.list.lock().unwrap().clone())
    }
    async fn scan(&self, _o: ScanOptions, _p: ProgressFn<'_>) -> CResult<Vec<Channel>> {
        Ok(Vec::new())
    }
    async fn open(&self, ch: &Channel) -> CResult<Stream> {
        self.opens.fetch_add(1, SeqCst);
        if self.dead.lock().unwrap().contains(&ch.name) {
            return Err(Error::msg("nothing answers"));
        }
        if self.live {
            let (tx, mut rx) = unbounded_channel();
            self.feeds.lock().unwrap().push(tx);
            let s: ByteStream = Box::pin(futures_util::stream::poll_fn(move |cx| rx.poll_recv(cx)));
            return Ok(Stream::from_reader(s));
        }
        let one = Bytes::from(video(0, 64));
        Ok(Stream::from_reader(Box::pin(futures_util::stream::iter([Ok(one)]))))
    }
}

impl Rig {
    /// Puts a fake in the place of the tuner's source.
    fn fake(&self, tuner: i64, live: bool) -> Arc<FakeSource> {
        let f = Arc::new(FakeSource { live, ..FakeSource::default() });
        let list = self.m.store.with(|_, ch| ch[&tuner].iter().map(|c| c.ch.clone()).collect());
        *f.list.lock().unwrap() = list;
        lock(&self.m.sources).insert(tuner, f.clone());
        f
    }

    fn channel(&self, name: &str) -> i64 {
        self.m.all_channels().into_iter().find(|c| c.name == name).unwrap().id
    }

    fn row(&self, tuner: i64, name: &str) -> crate::manager::ChannelRow {
        self.m.channel_rows(tuner).unwrap().into_iter().find(|c| c.view.name == name).unwrap()
    }

    fn streams_at_once(&self, tuner: i64, n: i64) {
        self.m.store.change(|st, _, _| st.tuners.iter_mut().find(|t| t.id == tuner).unwrap().max_streams = n);
    }

    fn limits(&self, grace: u64, queue: usize) {
        *lock(&self.m.share) = ShareLimits { grace: Duration::from_secs(grace), queue_bytes: queue, ..ShareLimits::default() };
    }

    fn upstream(&self, channel: i64) -> Arc<Upstream> {
        lock(&self.m.ups).get(&channel).cloned().expect("the channel is playing")
    }
}

fn pid_of(b: &[u8]) -> u16 {
    (u16::from(b[1] & 0x1f) << 8) | u16::from(b[2])
}

/// Reads until `n` bytes have come.
async fn read(v: &mut Viewer, n: usize) -> Vec<u8> {
    let mut out = Vec::new();
    while out.len() < n {
        out.extend_from_slice(&v.next().await.expect("the stream goes on").expect("no error"));
    }
    out
}

// ---- one upstream per channel ----

#[tokio::test(start_paused = true)]
async fn two_viewers_of_one_channel_use_one_tuner() {
    let r = rig();
    let id = r.tuner().await;
    let fake = r.fake(id, true);
    r.streams_at_once(id, 1);
    r.limits(5, 1 << 20);
    let one = r.channel("Channel One");
    let a = r.m.open(one, 0, 0, &[]).await.unwrap();
    let b = r.m.open(one, 0, 0, &[]).await.unwrap();
    assert_ne!(a.slot, b.slot, "each viewer has a slot of its own");
    assert_eq!(fake.opens(), 1, "one source for both");
    assert_eq!(r.m.status()[0].in_use, 1, "the limit counts upstreams, not viewers");
    // Releasing one viewer leaves the other watching.
    r.m.release(&a.slot);
    let up = r.upstream(one);
    assert_eq!((up.viewers(), up.closed()), (1, false));
    assert_eq!(r.m.status()[0].in_use, 1);
}

#[tokio::test(start_paused = true)]
async fn a_new_channel_is_refused_when_tuners_are_full_but_another_viewer_of_a_playing_one_is_not() {
    let r = rig();
    let id = r.tuner().await;
    let fake = r.fake(id, true);
    r.streams_at_once(id, 1);
    let (one, two) = (r.channel("Channel One"), r.channel("Channel Two HD"));
    r.m.open(one, 0, 0, &[]).await.unwrap();
    assert_eq!(r.m.open(two, 0, 0, &[]).await.unwrap_err(), Fail::Busy, "a third channel has no tuner");
    r.m.open(one, 0, 0, &[]).await.expect("a viewer of the playing channel needs none");
    assert_eq!(fake.opens(), 1, "the refused channel never reached the source");
    assert_eq!(r.m.status()[0].in_use, 1);
}

#[tokio::test(start_paused = true)]
async fn an_archive_is_one_per_viewer() {
    let r = rig();
    let id = r.tuner().await;
    let fake = r.fake(id, true);
    let one = r.channel("Channel One");
    r.m.store.change(|_, ch, _| ch.get_mut(&id).unwrap().iter_mut().for_each(|c| c.ch.catchup_days = 3));
    let from = crate::store::now() - 3600;
    r.m.open(one, from, 0, &[]).await.unwrap();
    r.m.open(one, from, 0, &[]).await.unwrap();
    assert_eq!(fake.opens(), 2, "an archive stream is never shared");
    assert_eq!(r.m.status()[0].in_use, 2);
    assert_eq!(r.m.open(one, from, 0, &[]).await.unwrap_err(), Fail::Busy, "the default limit is two");
    assert!(lock(&r.m.ups).is_empty(), "nothing to join");
}

#[tokio::test(start_paused = true)]
async fn a_slow_viewer_skips_ahead_and_never_stalls_a_fast_one() {
    let r = rig();
    let id = r.tuner().await;
    let fake = r.fake(id, true);
    let cap = 20 * PKT;
    r.limits(5, cap);
    let one = r.channel("Channel One");
    r.m.open(one, 0, 0, &[]).await.unwrap();
    let up = r.upstream(one);
    let mut fast = up.subscribe().unwrap();
    let mut slow = up.subscribe().unwrap();
    let tx = fake.feed(0);
    let (mut sent, mut got) = (0, 0);
    for i in 0..60u8 {
        let chunk = with_tables(i.wrapping_mul(8), 6);
        sent += chunk.len();
        tx.send(Ok(Bytes::from(chunk))).unwrap();
        got += read(&mut fast, sent - got).await.len();
        assert!(slow.queued() <= cap, "a viewer's queue stays inside its allowance");
    }
    assert_eq!(got, sent, "the fast viewer got every byte");
    assert_eq!(fast.skipped(), 0);
    assert!(slow.skipped() > 0, "the slow one fell behind and skipped ahead");
    let first = slow.next().await.unwrap().unwrap();
    assert_eq!(pid_of(&first), 0, "it picks up again at a PAT");
}

#[tokio::test(start_paused = true)]
async fn a_late_joiners_first_bytes_are_the_tables() {
    let r = rig();
    let id = r.tuner().await;
    let fake = r.fake(id, true);
    r.limits(5, 1 << 20);
    let one = r.channel("Channel One");
    r.m.open(one, 0, 0, &[]).await.unwrap();
    let up = r.upstream(one);
    let mut a = up.subscribe().unwrap();
    let tx = fake.feed(0);
    tx.send(Ok(Bytes::from(with_tables(0, 2)))).unwrap();
    read(&mut a, 4 * PKT).await;
    tx.send(Ok(Bytes::from(video(2, 4)))).unwrap();
    read(&mut a, 4 * PKT).await;
    // Joins in the middle of a picture: nothing is given until the next PAT.
    let mut b = up.subscribe().unwrap();
    tx.send(Ok(Bytes::from(video(6, 4)))).unwrap();
    read(&mut a, 4 * PKT).await;
    assert_eq!(b.queued(), 0, "it waits for a PAT");
    tx.send(Ok(Bytes::from(with_tables(1, 2)))).unwrap();
    read(&mut a, 4 * PKT).await;
    let first = b.next().await.unwrap().unwrap();
    assert_eq!(first.len(), 2 * PKT, "the latest PAT and PMT");
    assert_eq!((pid_of(&first[..PKT]), pid_of(&first[PKT..])), (0, PMT_PID));
    let rest = read(&mut b, 3 * PKT).await;
    assert_eq!((pid_of(&rest), pid_of(&rest[PKT..])), (PMT_PID, VIDEO_PID), "then the stream goes on after its PAT");
}

#[tokio::test(start_paused = true)]
async fn a_viewer_with_no_pat_in_sight_starts_anyway() {
    let r = rig();
    let id = r.tuner().await;
    let fake = r.fake(id, true);
    *lock(&r.m.share) = ShareLimits { wait_bytes: 8 * PKT, ..ShareLimits::default() };
    let one = r.channel("Channel One");
    r.m.open(one, 0, 0, &[]).await.unwrap();
    let up = r.upstream(one);
    let mut a = up.subscribe().unwrap();
    let tx = fake.feed(0);
    tx.send(Ok(Bytes::from(with_tables(0, 2)))).unwrap();
    read(&mut a, 4 * PKT).await;
    let mut b = up.subscribe().unwrap();
    tx.send(Ok(Bytes::from(video(2, 8)))).unwrap();
    read(&mut a, 8 * PKT).await;
    let first = b.next().await.unwrap().unwrap();
    assert_eq!(pid_of(&first), 0, "the tables known so far come first");
    assert_eq!(pid_of(&read(&mut b, 8 * PKT).await), VIDEO_PID);
}

#[tokio::test(start_paused = true)]
async fn the_upstream_closes_after_the_last_viewer_and_the_grace_period() {
    let r = rig();
    let id = r.tuner().await;
    let fake = r.fake(id, true);
    r.limits(5, 1 << 20);
    let one = r.channel("Channel One");
    let a = r.m.open(one, 0, 0, &[]).await.unwrap();
    let body = r.m.stream_body(&a.slot).unwrap();
    fake.feed(0).send(Ok(Bytes::from(with_tables(0, 2)))).unwrap();
    let mut data = body.into_data_stream();
    assert_eq!(data.next().await.unwrap().unwrap().len(), PKT, "through the stream route");
    let up = r.upstream(one);
    drop(data); // the host stopped reading: the slot goes
    assert_eq!(up.viewers(), 0);
    assert!(!up.closed(), "it stays for a moment");
    assert_eq!(r.m.status()[0].in_use, 1);
    assert!(r.m.busy());
    tokio::time::sleep(Duration::from_secs(4)).await;
    assert!(!up.closed());
    // Someone comes back inside the grace period: no new source, and the first count is forgotten.
    let b = r.m.open(one, 0, 0, &[]).await.unwrap();
    assert_eq!(fake.opens(), 1);
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert!(!up.closed(), "the first grace period no longer applies");
    r.m.release(&b.slot);
    tokio::time::sleep(Duration::from_secs(4)).await;
    assert!(!up.closed());
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert!(up.closed());
    assert_eq!(r.m.status()[0].in_use, 0, "the tuner is free");
    assert!(lock(&r.m.ups).is_empty());
    let c = r.m.open(one, 0, 0, &[]).await.unwrap();
    assert_eq!(fake.opens(), 2, "a channel nobody watches is opened again");
    r.m.release(&c.slot);
}

#[tokio::test(start_paused = true)]
async fn a_source_that_ends_ends_every_viewer_and_frees_the_tuner() {
    let r = rig();
    let id = r.tuner().await;
    let fake = r.fake(id, true);
    let one = r.channel("Channel One");
    let a = r.m.open(one, 0, 0, &[]).await.unwrap();
    let b = r.m.open(one, 0, 0, &[]).await.unwrap();
    let up = r.upstream(one);
    let (mut va, mut vb) = (up.subscribe().unwrap(), up.subscribe().unwrap());
    let tx = fake.feed(0);
    tx.send(Ok(Bytes::from(with_tables(0, 2)))).unwrap();
    tx.send(Err(std::io::Error::other("the provider hung up"))).unwrap();
    read(&mut va, 4 * PKT).await;
    assert!(va.next().await.unwrap().is_err(), "the failure is told");
    assert!(va.next().await.is_none());
    read(&mut vb, 4 * PKT).await;
    assert!(vb.next().await.unwrap().is_err());
    assert_eq!(r.m.status()[0].in_use, 0, "its tuner is free at once, before anyone releases");
    r.m.release(&a.slot);
    r.m.release(&b.slot);
}

#[tokio::test(start_paused = true)]
async fn a_channel_that_turns_out_to_be_encrypted_is_not_joined() {
    let r = rig();
    let id = r.tuner().await;
    r.fake(id, true);
    let one = r.channel("Channel One");
    r.m.open(one, 0, 0, &[]).await.unwrap();
    r.m.note(one, "a licence is needed", false);
    assert!(matches!(r.m.open(one, 0, 0, &[]).await.unwrap_err(), Fail::Encrypted(_)));
}

// ---- the scheduled refresh and health pass ----

#[tokio::test]
async fn a_stale_channel_list_is_read_again_by_the_job() {
    let r = rig();
    let id = r.tuner().await;
    let fake = r.fake(id, false);
    fake.list.lock().unwrap().push(Channel {
        id: "four".into(),
        number: "4".into(),
        name: "Channel Four".into(),
        locator: "http://192.0.2.10/four.ts".into(),
        ..Channel::default()
    });
    assert_eq!(r.m.refresh_stale(24, false).await, 0, "it was read when it was added");
    assert_eq!(fake.reads.load(SeqCst), 0);
    let two_days_ago = crate::store::now() - 48 * 3600;
    r.m.store.change(|st, _, _| st.tuners[0].last_refresh = Some(two_days_ago));
    assert_eq!(r.m.refresh_stale(0, false).await, 0, "0 hours is off");
    assert_eq!(r.m.channel_rows(id).unwrap().len(), 3);
    assert_eq!(r.m.refresh_stale(24, false).await, 1);
    assert_eq!(r.m.channel_rows(id).unwrap().len(), 4, "the new channel is there");
    assert_eq!(r.m.refresh_stale(24, false).await, 0, "and it is not due again");
    assert_eq!(fake.reads.load(SeqCst), 1);
    assert_eq!(r.m.refresh_stale(0, true).await, 1, "by hand it reads anyway");
}

#[tokio::test]
async fn a_dead_channel_is_hidden_after_enough_passes_and_comes_back() {
    let r = rig();
    let id = r.tuner().await;
    let fake = r.fake(id, false);
    fake.dead.lock().unwrap().insert("Channel One".into());
    for pass in 1..=3 {
        assert_eq!(r.m.health_pass(3, 3, true).await, 3);
        let one = r.row(id, "Channel One");
        if pass < 3 {
            assert!(one.view.enabled && !one.auto_hidden, "pass {pass}: not yet");
        } else {
            assert!(!one.view.enabled && one.auto_hidden, "the third dead pass hides it");
        }
        assert!(r.row(id, "Channel Three").view.enabled, "the others stay");
    }
    assert_eq!(r.row(id, "Channel One").view.health, "failing");
    // It works again.
    fake.dead.lock().unwrap().clear();
    r.m.health_pass(3, 3, true).await;
    let one = r.row(id, "Channel One");
    assert!(one.view.enabled && !one.auto_hidden, "found alive, it is shown again");
    // One alive pass in between starts the count again.
    fake.dead.lock().unwrap().insert("Channel One".into());
    r.m.health_pass(3, 3, true).await;
    fake.dead.lock().unwrap().clear();
    r.m.health_pass(3, 3, true).await;
    fake.dead.lock().unwrap().insert("Channel One".into());
    r.m.health_pass(3, 3, true).await;
    r.m.health_pass(3, 3, true).await;
    assert!(r.row(id, "Channel One").view.enabled, "two in a row are not three");
}

#[tokio::test]
async fn an_admin_override_sticks_and_a_manual_hide_stays() {
    let r = rig();
    let id = r.tuner().await;
    let fake = r.fake(id, false);
    fake.dead.lock().unwrap().insert("Channel One".into());
    for _ in 0..3 {
        r.m.health_pass(3, 3, true).await;
    }
    let one = r.channel("Channel One");
    assert!(r.row(id, "Channel One").auto_hidden);
    r.m.set_enabled(&[one], true); // the administrator shows it anyway
    for _ in 0..6 {
        r.m.health_pass(3, 3, true).await;
    }
    let row = r.row(id, "Channel One");
    assert!(row.view.enabled && !row.auto_hidden, "it is never hidden for being dead again");
    // A channel the administrator hid is not the module's to show.
    let three = r.channel("Channel Three");
    r.m.set_enabled(&[three], false);
    r.m.health_pass(3, 3, true).await;
    assert!(!r.row(id, "Channel Three").view.enabled, "alive, but hidden by choice");
    // Hiding it by hand takes the override away, like any hide.
    r.m.set_enabled(&[one], false);
    r.m.set_enabled(&[one], true);
    for _ in 0..3 {
        r.m.health_pass(3, 3, true).await;
    }
    assert!(r.row(id, "Channel One").auto_hidden, "an ordinary channel again");
}

#[tokio::test]
async fn a_source_that_is_down_hides_nothing() {
    let r = rig();
    let mut list = String::from("#EXTM3U\n");
    for n in 1..=6 {
        list.push_str(&format!("#EXTINF:-1 tvg-chno=\"{n}\",Channel {n}\nhttp://192.0.2.10/{n}.ts\n"));
    }
    let o = std::collections::BTreeMap::from([("playlist".to_string(), r.file("six.m3u", &list))]);
    let id = r.m.create("iptv", "Six", o, true, 0).await.unwrap().id;
    let fake = r.fake(id, false);
    for n in 1..=6 {
        fake.dead.lock().unwrap().insert(format!("Channel {n}"));
    }
    for _ in 0..5 {
        r.m.health_pass(3, 3, true).await;
    }
    assert!(
        r.m.channel_rows(id).unwrap().iter().all(|c| c.view.enabled && !c.auto_hidden),
        "every channel failing is the provider, not the channels"
    );
}

#[tokio::test(start_paused = true)]
async fn a_pass_tries_nothing_while_a_channel_plays() {
    let r = rig();
    let id = r.tuner().await;
    let fake = r.fake(id, true);
    let one = r.channel("Channel One");
    r.m.open(one, 0, 0, &[]).await.unwrap();
    assert_eq!(r.m.health_pass(3, 3, true).await, 0);
    assert_eq!(fake.opens(), 1, "the playing channel is the only one opened");
}

#[tokio::test]
async fn a_pass_never_takes_a_tuners_last_stream_and_waits_for_its_interval() {
    let r = rig();
    let id = r.tuner().await;
    let fake = r.fake(id, false);
    r.streams_at_once(id, 1);
    assert_eq!(r.m.health_pass(3, 3, true).await, 0, "a tuner with one stream would lose its last");
    assert_eq!(fake.opens(), 0);
    r.streams_at_once(id, 0);
    assert_eq!(r.m.health_pass(3, 3, false).await, 3, "due at the first run");
    assert_eq!(r.m.health_pass(3, 3, false).await, 0, "and not again before its interval");
    assert_eq!(r.m.health_pass(0, 3, false).await, 0, "0 days is off");
    assert_eq!(fake.opens(), 3);
}

#[test]
fn the_schedule_is_declared_with_settings_that_match_the_defaults() {
    let settings: serde_json::Value = serde_json::from_str(include_str!("../../../settings.json")).unwrap();
    let p = crate::host::Prefs::default();
    for (key, want) in
        [("channelRefreshHours", p.refresh_hours), ("healthCheckDays", p.health_days), ("hideDeadAfterPasses", p.dead_passes)]
    {
        assert_eq!(settings["properties"][key]["default"], want, "{key}");
        assert!(settings["properties"][key]["minimum"] == 0, "{key} can be turned off");
    }
    let manifest: serde_json::Value = serde_json::from_str(include_str!("../../../witty.json")).unwrap();
    let jobs: Vec<&str> = manifest["extends"]["jobs"].as_array().unwrap().iter().map(|j| j["id"].as_str().unwrap()).collect();
    for job in ["guide-refresh", "channels-refresh", "channels-health"] {
        assert!(jobs.contains(&job), "{job}");
    }
}
