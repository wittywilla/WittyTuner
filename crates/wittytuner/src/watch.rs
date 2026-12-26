// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 WittyWilla and contributors

//! Watching a channel without WittyTV: a plain list of the channels by number, each played in the app's own player.
//! Where WittyTV is installed it does all of this, with its guide and what it keeps from whom, so nothing here
//! plays then. Without a guide nobody can say what age a broadcast is for, so a profile with limits isn't given any.

use crate::{
    fail::Fail,
    manager::{Manager, lock},
    routes::app,
    sources::{Row, row},
};
use serde::Deserialize;
use serde_json::json;
use std::{
    collections::BTreeMap,
    sync::Arc,
    time::{Duration, Instant},
};
use witty::{
    Cx, Problem,
    host::{LiveWindow, RouteSource, TranscodeRequest, TranscodeRequestProfile},
    module::{Person, PlayOpen, PlayRef, Playing, PlayingKind},
    web::{Path, Query, Response, StatusCode, header},
};
use wittytuner_core::ChannelView;

/// The page that lists the channels to watch, in the menu only where WittyTV isn't.
#[cfg(test)]
pub const PAGE_WATCH: &str = "wittytuner-watch";
/// How far back a viewer can go, in seconds.
const WINDOW: f64 = 600.0;
/// A stream started when play was pressed is the one the player then asks for, for this long.
const FRESH: Duration = Duration::from_secs(60);
/// The most streams remembered; the server ends those nobody reads by itself.
const MOST_KEPT: usize = 64;
/// How often a tuner is asked for again once the person's own other stream let it go.
const TRIES: u32 = 8;

/// A stream started for one player.
#[derive(Debug, Clone)]
pub struct Kept {
    viewer: String,
    person: String,
    channel: i64,
    session: String,
    url: String,
    at: Instant,
}

/// The name a player asks for a channel by.
pub fn key_of(channel: i64) -> String {
    format!("channel/{channel}")
}

/// The channel of a player's key.
pub fn channel_of(key: &str) -> Option<i64> {
    let n = key.strip_prefix("channel/")?;
    // Written as key_of writes it, and no other way: it goes into an address.
    n.parse().ok().filter(|id: &i64| *id > 0 && id.to_string() == n)
}

fn forbidden(why: &str) -> Problem {
    Problem::new(403, "forbidden", why, "")
}

/// Whether this person may watch here. `guide` is the server's answer to who keeps the guide: only a clear "nobody"
/// counts as WittyTV not being there.
pub fn may_watch(person: Option<&Person>, guide: Result<(), u16>) -> Result<&Person, Problem> {
    let person = person.ok_or_else(|| Problem::new(401, "unauthorized", "Sign in first", ""))?;
    if guide != Err(404) {
        return Err(forbidden("Channels are watched in WittyTV"));
    }
    let limited = person.limited || person.max_age.is_some() || !person.channels_off.is_empty();
    if limited && !person.admin {
        return Err(forbidden("Live TV isn't available for this profile: without a guide, nobody can say what is suitable"));
    }
    Ok(person)
}

/// [`may_watch`] for whoever is calling.
async fn viewer(cx: &Cx) -> Result<Person, Problem> {
    let guide = cx.host_as_module().get_feature("tv.guide.ingest").await.map(drop).map_err(|p| p.status);
    may_watch(cx.person(), guide).cloned()
}

/// Whether whoever is calling may watch here.
pub async fn allowed(cx: &Cx) -> bool {
    viewer(cx).await.is_ok()
}

/// What a number sorts by: 5.2 after 5.1 and before 10, and a channel with none after all of them.
fn order(number: &str) -> (bool, Vec<u32>) {
    let parts: Vec<u32> = number.split(|c: char| !c.is_ascii_digit()).filter_map(|p| p.parse().ok()).collect();
    (parts.is_empty(), parts)
}

impl Manager {
    /// The channels that can be watched, by number: shown, still listed by their source, and not encrypted.
    pub fn watchable(&self) -> Vec<ChannelView> {
        let mut all: Vec<ChannelView> =
            self.all_channels().into_iter().filter(|c| c.enabled && c.encrypted.is_empty() && c.security != "encrypted").collect();
        all.sort_by_cached_key(|c| (order(&c.number), c.name.to_lowercase(), c.id));
        all
    }

    /// The rows of the watching page.
    pub fn watch_rows(&self, q: &str) -> Vec<Row> {
        let q = q.trim().to_lowercase();
        let all = self.watchable();
        let several = all.iter().any(|c| c.tuner_id != all[0].tuner_id);
        all.iter()
            .filter(|c| q.is_empty() || c.name.to_lowercase().contains(&q) || c.number.contains(&q))
            .map(|c| {
                let mut sub = Vec::new();
                if c.health == "failing" {
                    sub.push("Didn't work when last checked");
                }
                if !c.group.is_empty() {
                    sub.push(&c.group);
                }
                if several {
                    sub.push(&c.tuner_name);
                }
                let title = title(c);
                let mut r = row(&format!("watch-{}", c.id), &title, &sub.join(", "), if c.radio { "radio" } else { "tv" });
                r.insert("action".into(), json!({"type": "play", "params": {"module": "wittytuner", "key": key_of(c.id)}}));
                r
            })
            .collect()
    }
}

/// A channel's number and name, as a player shows them.
fn title(c: &ChannelView) -> String {
    let t: String = format!("{} {}", c.number, c.name).trim().chars().filter(|c| !c.is_control()).take(200).collect();
    if t.trim().is_empty() { "Live TV".into() } else { t }
}

/// What the server is asked to make of an opened channel.
fn request(slot: &str, radio: bool) -> TranscodeRequest {
    TranscodeRequest {
        profile: if radio { TranscodeRequestProfile::AudioHls } else { TranscodeRequestProfile::Auto },
        route: Some(RouteSource {
            operation_id: "tunerStream".into(),
            path: BTreeMap::from([("slot".to_owned(), slot.to_owned())]),
            ..RouteSource::default()
        }),
        live: Some(LiveWindow { window: WINDOW, start_over: None }),
        // The picture as it came, where every player can show it.
        copy_video: (!radio).then_some(true),
        ..TranscodeRequest::default()
    }
}

/// Ends the streams a person has that `which` picks, and says whether there were any.
async fn end(a: &Manager, cx: &Cx, which: impl Fn(&Kept) -> bool) -> bool {
    let gone: Vec<Kept> = {
        let mut all = lock(&a.watching);
        let (gone, left) = all.drain(..).partition(|k| which(k));
        *all = left;
        gone
    };
    for k in &gone {
        if let Err(p) = cx.host_as_module().end_transcode(&k.session).await
            && p.status != 404
        {
            tracing::debug!(topic = "tuner", "a stream couldn't be ended: {}", p.title);
        }
    }
    !gone.is_empty()
}

/// Opens a channel and has the server make a stream of it, for one player.
async fn tune(a: &Arc<Manager>, cx: &Cx, person: &Person, c: &ChannelView, viewer: &str) -> Result<Kept, Problem> {
    end(a, cx, |k| k.viewer == viewer && k.person == person.id).await;
    let mut opened = a.open(c.id, 0, 0, &[]).await;
    // Every tuner is taken: the person's own last channel lets its tuner go for the next one.
    if matches!(opened, Err(Fail::Busy)) && end(a, cx, |k| k.person == person.id).await {
        for _ in 0..TRIES {
            tokio::time::sleep(Duration::from_millis(250)).await;
            opened = a.open(c.id, 0, 0, &[]).await;
            if !matches!(opened, Err(Fail::Busy)) {
                break;
            }
        }
    }
    let opened = opened?;
    // As the person: the server serves a stream to whom it was started for, and holds it to their limits.
    let made = match cx.host().transcode(&request(&opened.slot, c.radio)).await {
        Ok(m) => m,
        Err(p) => {
            a.release(&opened.slot);
            return Err(p);
        }
    };
    let Some(session) = made.session.filter(|_| made.url.starts_with("/api/")) else {
        a.release(&opened.slot);
        return Err(Problem::new(502, "unavailable", "The server didn't start a stream", ""));
    };
    let kept = Kept { viewer: viewer.into(), person: person.id.clone(), channel: c.id, session, url: made.url, at: Instant::now() };
    let mut all = lock(&a.watching);
    let extra = (all.len() + 1).saturating_sub(MOST_KEPT);
    all.drain(..extra);
    all.push(kept.clone());
    Ok(kept)
}

/// `playOpen`: what the app's own player plays for a channel's key.
pub async fn play(cx: Cx, ask: PlayOpen) -> Result<Playing, Problem> {
    let person = viewer(&cx).await?;
    let a = app(Some(&cx))?;
    let all = a.watchable();
    let at = channel_of(ask.key.as_deref().unwrap_or_default()).and_then(|id| all.iter().position(|c| c.id == id));
    let at = at.ok_or_else(|| Problem::from(Fail::NotFound))?;
    let c = &all[at];
    tune(&a, &cx, &person, c, &ask.session).await?;
    // Channel up and down are the player's next and previous, round the ends.
    let step = |n: usize| {
        (all.len() > 1).then(|| &all[n % all.len()]).map(|c| PlayRef {
            key: Some(key_of(c.id)),
            title: Some(title(c)),
            ..PlayRef::default()
        })
    };
    Ok(Playing {
        kind: if c.radio { PlayingKind::Music } else { PlayingKind::Video },
        stream: format!("/channels/{}/live.m3u8?viewer={}", c.id, ask.session),
        content_type: Some("application/vnd.apple.mpegurl".into()),
        title: title(c),
        live: Some(true),
        next: step(at + 1),
        previous: step(at + all.len() - 1),
        ..Playing::default()
    })
}

/// Which player asks for a playlist.
#[derive(Deserialize, Default)]
#[serde(default)]
pub struct Viewer {
    viewer: String,
}

/// `GET /channels/{id}/live.m3u8?viewer=`: on to the server's stream of the channel. One started when play was pressed
/// is used the first time; after that, a player asks because its stream broke, and gets a new one.
pub async fn playlist(cx: Cx, Path(id): Path<i64>, Query(q): Query<Viewer>) -> Result<Response, Problem> {
    let person = viewer(&cx).await?;
    let a = app(Some(&cx))?;
    let c = a.watchable().into_iter().find(|c| c.id == id).ok_or(Fail::NotFound)?;
    let ready = lock(&a.watching)
        .iter_mut()
        .find(|k| k.viewer == q.viewer && k.person == person.id && k.channel == id && !k.url.is_empty() && k.at.elapsed() < FRESH)
        .map(|k| std::mem::take(&mut k.url));
    let url = match ready {
        Some(url) => url,
        None => {
            let made = tune(&a, &cx, &person, &c, &q.viewer).await?;
            if let Some(k) = lock(&a.watching).iter_mut().find(|k| k.session == made.session) {
                k.url.clear();
            }
            made.url
        }
    };
    // The playlist that names the sound tracks and subtitles too.
    let url = if c.radio { url } else { url.replacen("/index.m3u8", "/master.m3u8", 1) };
    let mut r = Response::default();
    *r.status_mut() = StatusCode::FOUND;
    let to = url.parse().map_err(|_| Problem::new(502, "unavailable", "The server didn't start a stream", ""))?;
    r.headers_mut().insert(header::LOCATION, to);
    r.headers_mut().insert(header::CACHE_CONTROL, "no-store".parse().expect("a header value"));
    Ok(r)
}
