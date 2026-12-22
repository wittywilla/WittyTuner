// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 WittyWilla and contributors

//! Checking channels: opens each the way watching it would, makes sure something arrives, and keeps the
//! answer. A long IPTV playlist is full of channels that have stopped working; this is what finds them.

use crate::{
    fail::Fail,
    manager::{Manager, lock, normalize_name},
    store::now,
};
use futures_util::StreamExt;
use serde::{Deserialize, Serialize};
use std::{
    collections::{HashMap, VecDeque},
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::task::JoinSet;
use wittytuner_core::ByteStream;

/// How long one channel may take to show it works.
const CHECK_TIME: Duration = Duration::from_secs(30);

/// How a tuner's channel check is going.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct HealthState {
    /// Going on now.
    pub running: bool,
    /// Channels done.
    pub done: usize,
    /// Channels to do.
    pub total: usize,
    /// Working.
    pub ok: usize,
    /// Failing.
    pub failing: usize,
    /// When it began.
    #[serde(skip_serializing_if = "is_zero", default)]
    pub started: i64,
    /// The channels being opened this moment.
    #[serde(skip)]
    pub now: Vec<i64>,
}

/// One channel's place in a check: `ok`, `failing`, `checking` or `not started`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ChannelState {
    /// The channel.
    pub id: i64,
    /// Where it stands.
    pub state: &'static str,
}

fn is_zero(n: &i64) -> bool {
    *n == 0
}

/// Reads the start of a stream: at least `need` bytes must arrive.
pub async fn read_some(reader: &mut ByteStream, need: usize) -> Result<usize, String> {
    let mut got = 0;
    while got < need {
        match reader.next().await {
            Some(Ok(b)) => got += b.len(),
            Some(Err(e)) => return Err(format!("the stream stopped at once: {}", crate::fail::public_text(&e.to_string()))),
            None if got == 0 => return Err("the stream ended at once".into()),
            None => return Err("the stream ended almost at once".into()),
        }
    }
    Ok(got)
}

impl Manager {
    /// Opens a channel the way watching it would, makes sure something arrives, and keeps the answer.
    pub async fn check_channel(&self, id: i64) -> Result<(), Fail> {
        self.check_channel_within(id, CHECK_TIME).await
    }

    /// As `check_channel`, giving up after `within`. A channel that is playing already answers for itself, and no tuner is taken.
    pub(crate) async fn check_channel_within(&self, id: i64, within: Duration) -> Result<(), Fail> {
        if lock(&self.ups).get(&id).is_some_and(|u| u.flowing()) {
            self.note_health(id, None);
            return Ok(());
        }
        let r = tokio::time::timeout(within, async {
            let mut o = self.open_channel(id, 0, 0).await?;
            let Some(reader) = o.stream.reader.as_mut() else { return Ok(()) };
            read_some(reader, 188 * 64).await.map(drop).map_err(Fail::Bad)
        })
        .await
        .unwrap_or_else(|_| Err(Fail::bad("nothing arrived from it in time")));
        self.note_health(id, r.as_ref().err());
        r
    }

    /// Checks every enabled channel of a tuner, a few at a time and in the background. Starting it again
    /// while it runs changes nothing.
    pub fn start_health(self: &Arc<Self>, tuner: i64) -> Result<HealthState, Fail> {
        let t = self.tuner_rec(tuner)?;
        let ids: Vec<i64> = self.store.with(|_, ch| {
            ch.get(&tuner)
                .map(|l| l.iter().filter(|c| c.enabled && c.encrypted().is_empty() && c.missing_since == 0).map(|c| c.id).collect())
                .unwrap_or_default()
        });
        {
            let mut h = lock(&self.health);
            if h.get(&tuner).is_some_and(|s| s.running) {
                return Ok(h[&tuner].clone());
            }
            h.insert(tuner, HealthState { running: true, total: ids.len(), started: now(), ..Default::default() });
        }
        // Two at a time at most, and one fewer than the tuner allows, so a check doesn't take the last tuner from someone watching.
        let allows = usize::try_from(self.limit_of(&t, None)).unwrap_or(1);
        let workers = allows.saturating_sub(1).clamp(1, 2);
        tracing::info!(topic = "tuner", tuner, channels = ids.len(), workers, "channel check started");
        let queue: Arc<Mutex<VecDeque<i64>>> = Arc::new(Mutex::new(ids.into()));
        let me = self.clone();
        let h = tokio::spawn(async move {
            let began = std::time::Instant::now();
            let mut set = JoinSet::new();
            for _ in 0..workers {
                let (me, queue) = (me.clone(), queue.clone());
                set.spawn(async move {
                    loop {
                        let next = lock(&queue).pop_front();
                        let Some(id) = next else { break };
                        if let Some(s) = lock(&me.health).get_mut(&tuner) {
                            s.now.push(id);
                        }
                        let r = me.check_channel(id).await;
                        if let Some(s) = lock(&me.health).get_mut(&tuner) {
                            s.now.retain(|c| *c != id);
                            s.done += 1;
                            match r {
                                Ok(()) => s.ok += 1,
                                Err(Fail::Busy) => {}
                                Err(_) => s.failing += 1,
                            }
                        }
                    }
                });
            }
            while set.join_next().await.is_some() {}
            let sum = {
                let mut h = lock(&me.health);
                let s = h.entry(tuner).or_default();
                s.running = false;
                s.clone()
            };
            let _ = me.store.flush();
            tracing::info!(topic = "tuner", tuner, total = sum.total, checked = sum.done, ok = sum.ok, failing = sum.failing, took = ?began.elapsed(), "channel check finished");
        });
        lock(&self.health_tasks).insert(tuner, h);
        Ok(lock(&self.health)[&tuner].clone())
    }

    /// How a tuner's check is going, if one has run.
    pub fn health_of(&self, tuner: i64) -> Option<HealthState> {
        lock(&self.health).get(&tuner).cloned()
    }

    /// Ends a tuner's check, keeping the results so far.
    pub fn stop_health(&self, tuner: i64) {
        if let Some(t) = lock(&self.health_tasks).remove(&tuner) {
            t.abort();
        }
        if let Some(s) = lock(&self.health).get_mut(&tuner) {
            s.running = false;
            s.now.clear();
        }
        let _ = self.store.flush();
    }

    /// Where each channel a check covers stands.
    pub fn channel_states(&self, tuner: i64) -> Result<Vec<ChannelState>, Fail> {
        let checking = self.health_of(tuner).map(|h| h.now).unwrap_or_default();
        Ok(self
            .channel_rows(tuner)?
            .iter()
            .filter(|c| c.view.enabled && !c.missing && c.view.security != "encrypted")
            .map(|c| {
                let state = match c.view.health.as_str() {
                    _ if checking.contains(&c.view.id) => "checking",
                    "ok" => "ok",
                    "failing" => "failing",
                    _ => "not started",
                };
                ChannelState { id: c.view.id, state }
            })
            .collect())
    }

    /// Channels across every tuner that look like one station: the same guide id, or failing that the same
    /// name once case, spaces and a closing "HD" are set aside. Encrypted channels are left out. Merging them
    /// is WittyTV's.
    pub fn duplicates(&self) -> Vec<DupGroup> {
        let rows: Vec<(String, DupChannel)> = self.store.with(|s, ch| {
            s.tuners
                .iter()
                .filter(|t| t.enabled)
                .flat_map(|t| {
                    ch.get(&t.id).into_iter().flatten().filter(|c| c.enabled && c.missing_since == 0 && c.encrypted().is_empty()).map(|c| {
                        (
                            c.ch.epg_id.to_lowercase(),
                            DupChannel {
                                id: c.id,
                                tuner_id: t.id,
                                tuner: t.name.clone(),
                                number: c.ch.number.clone(),
                                name: c.ch.name.clone(),
                                health: c.health.clone(),
                                hd: c.ch.hd,
                            },
                        )
                    })
                })
                .collect()
        });
        let mut by_guide: HashMap<String, Vec<DupChannel>> = HashMap::new();
        for (g, c) in &rows {
            if !g.is_empty() {
                by_guide.entry(g.clone()).or_default().push(c.clone());
            }
        }
        let mut taken = std::collections::HashSet::new();
        let mut out = Vec::new();
        let mut add = |reason: &str, mut g: Vec<DupChannel>, taken: &mut std::collections::HashSet<i64>| {
            if g.len() < 2 || out.len() >= 500 {
                return;
            }
            g.sort_by_key(rank);
            for c in &g {
                taken.insert(c.id);
            }
            out.push(DupGroup { reason: reason.into(), suggested: g[0].id, channels: g });
        };
        let mut keys: Vec<_> = by_guide.keys().cloned().collect();
        keys.sort();
        for k in keys {
            add("same guide id", by_guide.remove(&k).unwrap_or_default(), &mut taken);
        }
        let mut by_name: HashMap<String, Vec<DupChannel>> = HashMap::new();
        for (_, c) in rows {
            let k = normalize_name(&c.name);
            if !k.is_empty() && !taken.contains(&c.id) {
                by_name.entry(k).or_default().push(c);
            }
        }
        let mut keys: Vec<_> = by_name.keys().cloned().collect();
        keys.sort();
        for k in keys {
            add("same name", by_name.remove(&k).unwrap_or_default(), &mut taken);
        }
        out
    }
}

/// Puts the copy to keep first: one that works, in HD, from the first tuner added.
fn rank(c: &DupChannel) -> (u8, u8, i64, i64) {
    let h = match c.health.as_str() {
        "ok" => 0,
        "" => 1,
        _ => 2,
    };
    (h, u8::from(!c.hd), c.tuner_id, c.id)
}

/// One channel of a group of likely duplicates.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DupChannel {
    /// Its id.
    pub id: i64,
    /// Its tuner.
    pub tuner_id: i64,
    /// The tuner's name.
    pub tuner: String,
    /// Its number.
    pub number: String,
    /// Its name.
    pub name: String,
    /// How its last check went.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub health: String,
    /// High definition.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub hd: bool,
}

/// Channels that look like the same station.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DupGroup {
    /// `same guide id` or `same name`.
    pub reason: String,
    /// The channels.
    pub channels: Vec<DupChannel>,
    /// The one to keep.
    pub suggested: i64,
}
