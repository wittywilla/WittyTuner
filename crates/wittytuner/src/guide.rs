// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 WittyWilla and contributors

//! Guide sources and matching. A guide source is an XMLTV address (or a file on this machine) the owner
//! added, or one a tuner or its playlist names. Each read is sent to WittyTV in parts (`tv.guide.ingest`
//! `put`); WittyTV keeps the programmes, and answers which channels it matched by id or name. This module
//! matches the rest: its channels to the guide's channel ids (`ids`), by name, number and call sign, and
//! remembers what was matched by hand.

use crate::{
    fail::{Fail, public_text},
    host::GuideId,
    manager::{Manager, lock, may_lead_home, web_guide},
    store::{GuideRec, now},
};
use bytes::Bytes;
use flate2::write::GzDecoder;
use futures_util::{Stream as FStream, StreamExt, stream};
use serde::{Deserialize, Serialize};
use std::{io::Write, pin::Pin, sync::Arc, time::Duration};
use tokio::io::AsyncReadExt;
use wittytuner_core::{
    helperenv::client,
    matching::{self, Entry, Index},
    xmltv::MAX_BYTES,
};

/// How long one source may take, from asking to WittyTV having read it.
const MAX_TIME: Duration = Duration::from_secs(600);
/// How long a source may say nothing before it is given up on.
const IDLE: Duration = Duration::from_secs(60);
/// The most of a document sent in one part (the contract allows 1 MiB of text).
const PART: usize = 900_000;
/// A guide is called old after this.
const STALE_AFTER: i64 = 2 * 24 * 3600;
/// How long the guide's channel list read from WittyTV is used again.
const CACHE_FOR: Duration = Duration::from_secs(30);

/// A guide source as a person sees it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GuideView {
    /// Its id.
    pub id: i64,
    /// Its name.
    pub name: String,
    /// Where it is, without any login: a web address's host, or "a file on this server".
    pub place: String,
    /// When it was last read.
    pub last_fetch: Option<i64>,
    /// Why it last failed.
    pub last_error: String,
    /// Programmes it gave.
    pub programmes: i64,
    /// The tuner it belongs to.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tuner_id: Option<i64>,
    /// Of the guide's channels, how many came from it.
    pub channels: usize,
    /// How far ahead its programmes go (Unix seconds).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub until: Option<i64>,
    /// A warning when it is old or running out.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub warning: String,
}

/// The guide's channels as WittyTV lists them.
pub struct GuideIndex {
    /// For matching.
    pub index: Index,
    /// As listed.
    pub list: Vec<GuideId>,
}

/// A channel on the review screen.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReviewChannel {
    /// Its id.
    pub id: i64,
    /// Its name.
    pub name: String,
    /// Its number.
    pub number: String,
    /// Its group.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub group: String,
    /// Its tuner.
    pub tuner: String,
    /// The guide id it is matched to.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub guide_id: String,
    /// The guide channel's name.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub guide_name: String,
    /// How sure it is.
    pub score: i64,
    /// What it went by.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub how: String,
    /// `matched`, `unsure` or `none`.
    pub state: String,
    /// The likeliest guide channels.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub suggestions: Vec<matching::Match>,
}

/// The review screen's data.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Review {
    /// The channels to look at.
    pub channels: Vec<ReviewChannel>,
    /// How many there are in all.
    pub total: usize,
    /// Matched.
    pub matched: usize,
    /// Unsure.
    pub unsure: usize,
    /// None.
    pub none: usize,
    /// The guide's channels.
    pub guide_channels: usize,
}

type Chunks = Pin<Box<dyn FStream<Item = Result<Bytes, String>> + Send>>;

/// What a place shows of itself: never a login, a path or a query.
pub fn place_of(url: &str) -> String {
    match url.split_once("://") {
        Some((scheme, rest)) => {
            let host = rest.split(['/', '?', '#']).next().unwrap_or("");
            let host = host.rsplit('@').next().unwrap_or(host);
            format!("{scheme}://{host}")
        }
        None => "a file on this server".into(),
    }
}

/// Text from bytes that may end inside a character: the whole characters, and the rest left to the next call.
fn take_text(pending: &mut Vec<u8>, all: bool) -> String {
    let cut = match std::str::from_utf8(pending) {
        Ok(_) => pending.len(),
        Err(e) if e.error_len().is_some() || all => pending.len(),
        Err(e) => e.valid_up_to(),
    };
    let rest = pending.split_off(cut);
    let s = String::from_utf8_lossy(pending).into_owned();
    *pending = rest;
    s
}

impl Manager {
    /// The guide sources.
    pub async fn guides(&self) -> Vec<GuideView> {
        let list = self.store.with(|s, _| s.guides.clone());
        let idx = self.guide_index().await.ok();
        let t = now();
        let mut out: Vec<GuideView> = list
            .iter()
            .map(|g| {
                let key = g.tuner_id.unwrap_or(g.id).to_string();
                let mine: Vec<&GuideId> = idx.as_ref().map(|i| i.list.iter().filter(|e| e.source == key).collect()).unwrap_or_default();
                let until = mine.iter().filter_map(|e| e.until.parse::<i64>().ok()).max().filter(|u| *u > 0);
                let warning = if g.last_fetch.is_some_and(|f| t - f > STALE_AFTER) && !g.last_error.is_empty() {
                    "This guide hasn't been read for over two days, and the last try failed."
                } else if g.last_fetch.is_some() && until.is_some_and(|u| u < t + 12 * 3600) {
                    "This guide's programmes run out within 12 hours. It may have stopped being updated."
                } else {
                    ""
                };
                GuideView {
                    id: g.id,
                    name: g.name.clone(),
                    place: place_of(&g.url),
                    last_fetch: g.last_fetch,
                    last_error: g.last_error.clone(),
                    programmes: g.programmes,
                    tuner_id: g.tuner_id,
                    channels: mine.len(),
                    until,
                    warning: warning.into(),
                }
            })
            .collect();
        out.sort_by_key(|a| a.name.to_lowercase());
        out
    }

    /// Adds a guide source of the owner's own, and reads it in the background.
    pub fn add_guide(self: &Arc<Self>, name: &str, place: &str) -> Result<GuideView, Fail> {
        let place = place.trim();
        let name = name.trim();
        self.check_place(place)?;
        if name.chars().count() > 100 || place.len() > 2000 {
            return Err(Fail::bad("that is too long"));
        }
        if self.store.with(|s, _| s.guides.iter().any(|g| g.url == place && g.tuner_id.is_none())) {
            return Err(Fail::bad("that guide source is already there"));
        }
        let id = self.store.next_id();
        let name = if name.is_empty() { place_of(place) } else { name.to_string() };
        let rec = GuideRec { id, name: name.clone(), url: place.into(), ..Default::default() };
        self.store.change(|s, _, _| s.guides.push(rec));
        let _ = self.store.flush();
        self.fetch_in_background(id);
        tracing::info!(topic = "guide", source = id, "guide source added");
        Ok(GuideView { id, name, place: place_of(place), ..Default::default() })
    }

    /// Removes a guide source, and what WittyTV kept from it.
    pub async fn delete_guide(&self, id: i64) -> Result<(), Fail> {
        let g = self.store.with(|s, _| s.guides.iter().find(|g| g.id == id).cloned()).ok_or(Fail::NotFound)?;
        self.store.change(|s, _, _| s.guides.retain(|g| g.id != id));
        let _ = self.store.flush();
        let key = g.tuner_id.unwrap_or(g.id).to_string();
        // A tuner's own guide shares its source with the tuner: the tuner's other guide, if any, keeps it.
        if let Err(e) = self.host.guide_forget(&key).await {
            tracing::warn!(topic = "guide", "what the guide kept from a removed source stayed: {e}");
        }
        self.drop_cache();
        Ok(())
    }

    /// Reads a source in the background.
    pub fn fetch_in_background(self: &Arc<Self>, id: i64) {
        let me = self.clone();
        tokio::spawn(async move {
            if let Err(e) = me.fetch_guide(id).await {
                tracing::warn!(topic = "guide", source = id, "guide refresh failed: {}", e.words());
            }
        });
    }

    /// Reads the sources not read for a while (the guide-refresh job).
    pub async fn refresh_due(self: &Arc<Self>) {
        let hours = self.learn().await.prefs.guide_hours;
        let t = now();
        let due: Vec<i64> =
            self.store.with(|s, _| s.guides.iter().filter(|g| g.last_fetch.is_none_or(|f| t - f >= hours * 3600)).map(|g| g.id).collect());
        for id in due {
            if let Err(e) = self.fetch_guide(id).await {
                tracing::warn!(topic = "guide", source = id, "guide refresh failed: {}", e.words());
            }
        }
    }

    /// Checks where guide data may come from: a web address, or a file in an allowed folder.
    fn check_place(&self, place: &str) -> Result<(), Fail> {
        if place.contains("://") {
            return if web_guide(place) {
                Ok(())
            } else {
                Err(Fail::bad("guide data comes from an http(s) address or a file on the server"))
            };
        }
        self.file_at(place, false).map(drop)
    }

    async fn open_guide(&self, g: &GuideRec) -> Result<Chunks, Fail> {
        if !g.url.contains("://") {
            // Looked at again at every read: the file may have become a link to somewhere else.
            let path = self.file_at(&g.url, false)?;
            let f = tokio::fs::File::open(path).await.map_err(|_| Fail::bad("that guide file could not be read"))?;
            let s = stream::unfold(f, |mut f| async move {
                let mut buf = vec![0u8; 64 << 10];
                match f.read(&mut buf).await {
                    Ok(0) => None,
                    Ok(n) => {
                        buf.truncate(n);
                        Some((Ok(Bytes::from(buf)), f))
                    }
                    Err(_) => Some((Err("the guide file could not be read".to_string()), f)),
                }
            });
            return Ok(Box::pin(s));
        }
        // A guide a tuner or its playlist named stays on the internet unless the tuner is at home.
        let home = match g.tuner_id {
            Some(t) => self.tuner_rec(t).map(|t| may_lead_home(&t)).unwrap_or(false),
            None => true,
        };
        if g.tuner_id.is_some() && !web_guide(&g.url) {
            return Err(Fail::bad("a playlist's guide has to be a web address"));
        }
        let c = client(home, None, false);
        let mut req = c.get(&g.url).header("User-Agent", "WittyMediaServer");
        for (k, v) in &g.headers {
            req = req.header(k, v);
        }
        let res = req.send().await.map_err(|e| Fail::of(&wittytuner_core::noaddress::reqwest_error(&e)))?;
        if !res.status().is_success() {
            return Err(Fail::bad(format!("the guide source answered {}", res.status().as_u16())));
        }
        Ok(Box::pin(res.bytes_stream().map(|r| r.map_err(|e| public_text(&wittytuner_core::noaddress::reqwest_text(&e))))))
    }

    /// Reads one source now and sends it to WittyTV as it arrives. One read of a source at a time.
    pub async fn fetch_guide(self: &Arc<Self>, id: i64) -> Result<i64, Fail> {
        let g = self.store.with(|s, _| s.guides.iter().find(|g| g.id == id).cloned()).ok_or(Fail::NotFound)?;
        if !lock(&self.fetching).insert(id) {
            return Ok(g.programmes);
        }
        let task = self.host.task_start("Updating the TV guide").await;
        let r =
            tokio::time::timeout(MAX_TIME, self.push_guide(&g)).await.unwrap_or_else(|_| Err(Fail::bad("the guide took too long to read")));
        lock(&self.fetching).remove(&id);
        let said = match &r {
            Ok(n) => format!("{n} programmes"),
            Err(e) => e.words(),
        };
        self.host.task_end(task, r.is_ok(), &said).await;
        let (msg, n) = match &r {
            Ok(n) => (String::new(), *n),
            Err(Fail::Unreachable) => ("the guide's address could not be reached: check it, and that the computer it's on is on".into(), 0),
            Err(e) => (e.words(), 0),
        };
        self.store.change(|s, _, _| {
            if let Some(x) = s.guides.iter_mut().find(|x| x.id == id) {
                x.last_fetch = Some(now());
                x.last_error = msg.clone();
                if r.is_ok() {
                    x.programmes = n;
                }
            }
        });
        let _ = self.store.flush();
        self.drop_cache();
        if r.is_ok() {
            tracing::info!(topic = "guide", source = id, programmes = n, "guide fetched");
            if let Err(e) = self.auto_match().await {
                tracing::debug!(topic = "guide", "channels could not be matched to the guide: {}", e.words());
            }
            self.host.channels_changed().await;
        }
        r
    }

    async fn push_guide(&self, g: &GuideRec) -> Result<i64, Fail> {
        let source = g.tuner_id.unwrap_or(g.id).to_string();
        let mut input = self.open_guide(g).await?;
        let mut gz: Option<GzDecoder<Vec<u8>>> = None;
        let mut first = true;
        let mut total: u64 = 0;
        let mut pending: Vec<u8> = Vec::new();
        let mut queued: Option<String> = None;
        let mut part = 0u32;
        let mut answer = None;
        loop {
            let next = tokio::time::timeout(IDLE, input.next()).await.map_err(|_| Fail::bad("the guide stopped sending"))?;
            let Some(chunk) = next else { break };
            let chunk = chunk.map_err(|e| Fail::bad(format!("the guide could not be read: {e}")))?;
            total += chunk.len() as u64;
            if total > MAX_BYTES {
                return Err(Fail::bad("the guide is too big"));
            }
            if first {
                first = false;
                if chunk.starts_with(&[0x1f, 0x8b]) {
                    gz = Some(GzDecoder::new(Vec::new()));
                }
            }
            match &mut gz {
                Some(d) => {
                    d.write_all(&chunk).map_err(|_| Fail::bad("the guide could not be unpacked"))?;
                    pending.append(d.get_mut());
                }
                None => pending.extend_from_slice(&chunk),
            }
            while pending.len() >= PART {
                let mut head: Vec<u8> = pending.drain(..PART).collect();
                let text = take_text(&mut head, false);
                // What was cut in the middle of a character goes back in front.
                head.append(&mut pending);
                pending = head;
                if let Some(q) = queued.replace(text) {
                    self.send_part(&source, part, false, &q).await?;
                    part += 1;
                }
            }
        }
        if let Some(d) = gz {
            let mut rest = d.finish().map_err(|_| Fail::bad("the guide could not be unpacked"))?;
            pending.append(&mut rest);
        }
        let tail = take_text(&mut pending, true);
        let (before, last) = match (queued.take(), tail) {
            (Some(q), t) if t.is_empty() => (None, q),
            (Some(q), t) => (Some(q), t),
            (None, t) => (None, t),
        };
        if let Some(b) = before {
            self.send_part(&source, part, false, &b).await?;
            part += 1;
        }
        let a =
            self.host.guide_put(&source, part, true, &last).await.map_err(|e| Fail::bad(format!("the guide could not be kept: {e}")))?;
        answer.replace(a);
        let a = answer.unwrap_or_default();
        for (cid, key) in &a.matched {
            let Ok(cid) = cid.parse::<i64>() else { continue };
            self.store.change(|_, ch, dirty| {
                for (t, list) in ch.iter_mut() {
                    if let Some(c) = list.iter_mut().find(|c| c.id == cid && c.ch.epg_id.is_empty() && c.epg_how != "manual") {
                        c.ch.epg_id = key.clone();
                        c.epg_how = "name".into();
                        c.epg_score = 90;
                        dirty.insert(*t);
                    }
                }
            });
        }
        self.store.flush_soon();
        Ok(a.programmes)
    }

    async fn send_part(&self, source: &str, part: u32, last: bool, text: &str) -> Result<(), Fail> {
        self.host.guide_put(source, part, last, text).await.map(drop).map_err(|e| Fail::bad(format!("the guide could not be kept: {e}")))
    }

    // ---- matching ----

    /// The guide's channels, as WittyTV lists them, used again for half a minute.
    pub async fn guide_index(&self) -> Result<Arc<GuideIndex>, Fail> {
        if let Some((t, i)) = lock(&self.guide_cache).as_ref()
            && t.elapsed() < CACHE_FOR
        {
            return Ok(i.clone());
        }
        // Not kept when it fails, so the next ask tries again.
        let list = self.host.guide_ids().await.map_err(|e| {
            tracing::debug!(topic = "guide", "the guide's channels couldn't be read: {e}");
            Fail::bad("the server's guide couldn't be read: check that WittyTV is installed and on")
        })?;
        let entries = list
            .iter()
            .map(|g| Entry {
                id: g.id.clone(),
                name: g.name.clone(),
                aliases: if g.aliases.is_empty() { vec![] } else { g.aliases.split('\t').map(str::to_owned).collect() },
            })
            .collect();
        let i = Arc::new(GuideIndex { index: Index::new(entries), list });
        *lock(&self.guide_cache) = Some((std::time::Instant::now(), i.clone()));
        Ok(i)
    }

    fn match_rows(&self) -> Vec<(i64, i64, wittytuner_core::Channel, String, String, i64, String)> {
        // (id, tuner id, channel, tuner name, how, score, epg_src)
        self.store.with(|s, ch| {
            s.tuners
                .iter()
                .filter(|t| t.enabled)
                .flat_map(|t| {
                    ch.get(&t.id)
                        .into_iter()
                        .flatten()
                        .filter(|c| c.enabled && c.missing_since == 0)
                        .map(|c| (c.id, t.id, c.ch.clone(), t.name.clone(), c.epg_how.clone(), c.epg_score, c.epg_src.clone()))
                })
                .collect()
        })
    }

    /// Matches every channel that has no hand-made match: from a match remembered for its name, else from the
    /// guide when one answer is sure. It says how many changed.
    pub async fn auto_match(&self) -> Result<usize, Fail> {
        let gi = self.guide_index().await?;
        if gi.index.is_empty() {
            return Ok(0);
        }
        let rows = self.match_rows();
        let memory = self.store.with(|s, _| s.memory.clone());
        let mut changes: Vec<(i64, String, i64, String)> = Vec::new();
        for (id, _t, c, _tn, how, score, src) in &rows {
            if how == "manual" {
                continue;
            }
            if let Some((g, _)) = memory.get(&matching::key(&c.name))
                && gi.index.has(g)
            {
                if c.epg_id != *g {
                    changes.push((*id, g.clone(), 100, "remembered".into()));
                }
                continue;
            }
            if !c.epg_id.is_empty() && gi.index.has(&c.epg_id) {
                if how.is_empty() && *score != 100 {
                    changes.push((*id, c.epg_id.clone(), 100, "source".into()));
                }
                continue;
            }
            let mc =
                matching::Channel { name: c.name.clone(), number: c.number.clone(), call_sign: c.call_sign.clone(), guide_id: src.clone() };
            if let Some(best) = matching::pick(&gi.index.best(&mc, 3))
                && best.id != c.epg_id
            {
                changes.push((*id, best.id.clone(), i64::from(best.score), best.how.clone()));
            }
        }
        let n = changes.len();
        if n > 0 {
            self.store.change(|_, ch, dirty| {
                let by_id: std::collections::HashMap<i64, &(i64, String, i64, String)> = changes.iter().map(|c| (c.0, c)).collect();
                for (t, list) in ch.iter_mut() {
                    for c in list.iter_mut() {
                        if let Some((_, g, score, how)) = by_id.get(&c.id) {
                            c.ch.epg_id = g.clone();
                            c.epg_score = *score;
                            c.epg_how = how.clone();
                            dirty.insert(*t);
                        }
                    }
                }
            });
            self.store.flush_soon();
            self.host.channels_changed().await;
            tracing::info!(topic = "guide", channels = n, "channels matched to the guide");
        }
        Ok(n)
    }

    /// Sets (or, with "", forgets) a match made by hand, and remembers it under the channel's name.
    pub fn set_match(&self, channel: i64, epg: &str) -> Result<(), Fail> {
        let epg = epg.trim();
        if epg.chars().count() > 400 {
            return Err(Fail::bad("that guide id is too long"));
        }
        let (_t, c) = self.find(channel)?;
        let key = matching::key(&c.ch.name);
        self.store.change(|s, ch, dirty| {
            for (t, list) in ch.iter_mut() {
                if let Some(r) = list.iter_mut().find(|r| r.id == channel) {
                    if epg.is_empty() {
                        r.ch.epg_id = r.epg_src.clone();
                        r.epg_how.clear();
                        r.epg_score = 0;
                    } else {
                        r.ch.epg_id = epg.into();
                        r.epg_how = "manual".into();
                        r.epg_score = 100;
                    }
                    dirty.insert(*t);
                }
            }
            if !key.is_empty() {
                if epg.is_empty() {
                    s.memory.remove(&key);
                } else {
                    s.memory.insert(key.clone(), (epg.into(), now()));
                }
            }
        });
        self.store.flush_soon();
        Ok(())
    }

    /// Channels with their matches: every one when `all`, else only those with no guide or an unsure match.
    pub async fn review(&self, all: bool, limit: usize) -> Result<Review, Fail> {
        let gi = self.guide_index().await?;
        let rows = self.match_rows();
        let mut out = Review { guide_channels: gi.index.len(), total: rows.len(), ..Default::default() };
        for (id, _t, c, tuner, how, score, src) in rows {
            let key = c.epg_id.clone();
            let (mut how, mut score) = (how, score);
            if !key.is_empty() && how.is_empty() {
                how = "source".into();
                score = 100;
            }
            let entry = gi.index.entry(&key);
            let state = if key.is_empty() || entry.is_none() {
                score = 0;
                out.none += 1;
                "none"
            } else if score < i64::from(matching::SURE) {
                out.unsure += 1;
                "unsure"
            } else {
                out.matched += 1;
                "matched"
            };
            if !all && state == "matched" || out.channels.len() >= limit {
                continue;
            }
            let mc = matching::Channel { name: c.name.clone(), number: c.number.clone(), call_sign: c.call_sign.clone(), guide_id: src };
            out.channels.push(ReviewChannel {
                id,
                name: c.name.clone(),
                number: c.number.clone(),
                group: c.group.clone(),
                tuner,
                guide_id: key,
                guide_name: entry.map(|e| e.name.clone()).unwrap_or_default(),
                score,
                how,
                state: state.into(),
                suggestions: if state != "matched" { gi.index.best(&mc, 3) } else { vec![] },
            });
        }
        Ok(out)
    }

    /// The guide's channels whose names hold every word.
    pub async fn guide_search(&self, q: &str) -> Result<Vec<matching::Match>, Fail> {
        if q.chars().count() > 100 {
            return Err(Fail::bad("that search is too long"));
        }
        Ok(self.guide_index().await?.index.search(q.trim(), 30))
    }
}
