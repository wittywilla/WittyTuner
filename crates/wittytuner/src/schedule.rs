// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 WittyWilla and contributors

//! What runs on a schedule, and only as a declared job (`witty.json` `extends.jobs`): the channel lists of
//! tuners and IPTV providers are read again, and a light health pass finds the channels that have stopped
//! working. A channel that stays dead for several passes in a row is hidden ("hidden because it stopped
//! working") and shown again by itself when a pass finds it alive; an administrator who shows it anyway is
//! never overruled. The intervals are the owner's settings. No timer runs between jobs.

use crate::{
    fail::Fail,
    manager::{Manager, lock},
    store::now,
};
use std::{sync::Arc, time::Duration};

/// How long one channel may take in a scheduled pass.
const PASS_CHECK: Duration = Duration::from_secs(12);

/// A pass may start this much before an interval is quite over, so the job's own cadence can't push it a whole tick late.
const SLACK: i64 = 6 * 3600;

/// How many channels a pass needs to have checked before "all of them failed" is taken for the source being down.
const OUTAGE_AT: usize = 5;

/// The drivers that read a list from somewhere else, which can change.
pub(crate) fn lists_change(driver: &str) -> bool {
    matches!(driver, "iptv" | "xtream" | "hdhomerun" | "satip" | "network")
}

/// The drivers whose channels are streams that can stop working for good.
pub(crate) fn streams_rot(driver: &str) -> bool {
    matches!(driver, "iptv" | "xtream")
}

/// What one scheduled check found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Found {
    Alive,
    Dead,
    /// Nothing can be said (busy, encrypted, gone).
    Unknown,
}

impl Manager {
    /// Reads the channel lists that are stale. `every_hours` of 0 reads none, unless `all` (run by hand).
    /// Says how many were read.
    pub async fn refresh_stale(self: &Arc<Self>, every_hours: i64, all: bool) -> usize {
        if every_hours <= 0 && !all {
            return 0;
        }
        let t = now();
        let due: Vec<i64> = self.store.with(|s, _| {
            s.tuners
                .iter()
                .filter(|x| x.enabled && lists_change(&x.driver))
                .filter(|x| all || x.last_refresh.is_none_or(|l| t - l >= every_hours * 3600 - SLACK))
                .map(|x| x.id)
                .collect()
        });
        let mut n = 0;
        for id in due {
            match self.refresh(id).await {
                Ok(()) => n += 1,
                Err(e) => tracing::warn!(topic = "tuner", tuner = id, "the scheduled channel read failed: {}", e.words()),
            }
        }
        n
    }

    /// Nothing is being watched, scanned or tried.
    fn quiet(&self) -> bool {
        lock(&self.slots).is_empty() && lock(&self.ups).is_empty() && lock(&self.inuse).values().all(|n| *n == 0)
    }

    /// A light health pass: opens each due channel of the providers, one at a time, and counts the ones
    /// that don't answer. It runs only while nothing is open, stops the moment something is, and leaves a
    /// tuner alone that can stream only one channel (the pass would take the last one). `every_days` of 0
    /// runs none, unless `all` (run by hand). Says how many channels it looked at.
    pub async fn health_pass(self: &Arc<Self>, every_days: i64, hide_after: i64, all: bool) -> usize {
        if every_days <= 0 && !all {
            return 0;
        }
        self.learn().await;
        let t = now();
        let mut looked = 0;
        let tuners: Vec<_> = self.store.with(|s, _| s.tuners.iter().filter(|x| x.enabled && streams_rot(&x.driver)).cloned().collect());
        for tuner in tuners {
            if self.limit_of(&tuner, None) < 2 {
                continue;
            }
            let mut due: Vec<(i64, i64)> = self.store.with(|_, ch| {
                ch.get(&tuner.id)
                    .into_iter()
                    .flatten()
                    .filter(|c| (c.enabled || c.auto_hidden) && c.missing_since == 0 && c.encrypted().is_empty())
                    .filter(|c| all || t - c.pass_at >= every_days * 86400 - SLACK)
                    .map(|c| (c.pass_at, c.id))
                    .collect()
            });
            due.sort_unstable();
            let mut found = Vec::with_capacity(due.len());
            for (_, id) in due {
                if !self.quiet() {
                    break;
                }
                let f = match self.check_channel_within(id, PASS_CHECK).await {
                    Ok(()) => Found::Alive,
                    Err(Fail::Busy | Fail::Encrypted(_) | Fail::Stopping | Fail::NotFound) => Found::Unknown,
                    Err(_) => Found::Dead,
                };
                found.push((id, f));
            }
            looked += found.len();
            // Every channel failing means the source is down, which says nothing about its channels.
            if found.len() >= OUTAGE_AT && found.iter().all(|(_, f)| *f == Found::Dead) {
                tracing::info!(topic = "tuner", tuner = tuner.id, "every channel failed in a health pass: the source is taken to be down");
                found.clear();
            }
            if self.record_pass(&found, hide_after) {
                self.host.channels_changed().await;
            }
        }
        let _ = self.store.flush();
        looked
    }

    /// Keeps what a pass found: a channel dead `hide_after` passes in a row is hidden unless an administrator
    /// showed it; one that works again is shown. Says whether any channel was hidden or shown.
    pub(crate) fn record_pass(&self, found: &[(i64, Found)], hide_after: i64) -> bool {
        let t = now();
        let mut changed = false;
        let found: std::collections::HashMap<i64, Found> = found.iter().copied().collect();
        self.store.change(|_, ch, dirty| {
            for (tuner, list) in ch.iter_mut() {
                for c in list.iter_mut() {
                    let Some(f) = found.get(&c.id) else { continue };
                    match f {
                        Found::Unknown => continue,
                        Found::Alive => {
                            c.fails = 0;
                            if c.auto_hidden {
                                c.auto_hidden = false;
                                c.enabled = true;
                                changed = true;
                                tracing::info!(topic = "tuner", channel = c.id, "a hidden channel works again, so it is shown");
                            }
                        }
                        Found::Dead => {
                            c.fails = c.fails.saturating_add(1);
                            if hide_after > 0 && i64::from(c.fails) >= hide_after && c.enabled && !c.keep && !c.auto_hidden {
                                c.enabled = false;
                                c.auto_hidden = true;
                                changed = true;
                                tracing::info!(topic = "tuner", channel = c.id, "a channel stayed dead, so it is hidden");
                            }
                        }
                    }
                    c.pass_at = t;
                    dirty.insert(*tuner);
                }
            }
        });
        self.store.flush_soon();
        changed
    }
}
