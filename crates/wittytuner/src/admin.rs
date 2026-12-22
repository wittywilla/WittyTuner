// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 WittyWilla and contributors

//! What the administrator's screens add to the plain lists: the overview, the channel filters, the labels of
//! how well a kind of tuner has been tried, and the steps of the setup wizard. Every row is chosen on the
//! server; an app only draws it and follows its route or runs its command.

use crate::{
    manager::{ChannelRow, Manager, TunerView},
    sources::{
        CMD_HEALTH, CMD_HEALTH_STOP, CMD_REFRESH, CMD_SCAN, CMD_SHOW_ALL, CMD_TEST, PAGE_FILTER, PAGE_SETUP, PAGE_SETUP_CHANNELS,
        PAGE_SETUP_DETAILS, PAGE_SETUP_DONE, PAGE_SETUP_GUIDE, PAGE_SETUP_TRY, PAGE_TUNER, Row, command, edit_row, escape, row,
    },
};
use serde_json::json;
use std::collections::BTreeMap;

/// How well a kind of tuner has been tried, in words. `status` is the driver's own: tested, mock or untested.
pub fn status_label(status: &str, planned: bool) -> &'static str {
    if planned {
        return "Planned, not ready yet";
    }
    match status {
        "tested" => "Tested with real devices",
        "mock" => "Tried against stand-ins, not a real device",
        "untested" => "Not tried with a real device yet",
        _ => "Not tried yet",
    }
}

/// The short form, for the end of a row.
pub fn status_short(status: &str, planned: bool) -> &'static str {
    if planned {
        return "Planned";
    }
    match status {
        "tested" => "Tested",
        "mock" => "Stand-ins only",
        _ => "Untried",
    }
}

/// The facets channels can be narrowed by, as they are named in a page's `of`.
pub const FACETS: [&str; 3] = ["group", "country", "language"];

fn hex(b: u8) -> Option<u8> {
    char::from(b).to_digit(16).and_then(|d| u8::try_from(d).ok())
}

fn unescape(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%'
            && i + 2 < b.len()
            && let (Some(h), Some(l)) = (hex(b[i + 1]), hex(b[i + 2]))
        {
            out.push(h * 16 + l);
            i += 3;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// What narrows a tuner's channels: a group, a country and a language, each empty for "any".
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Filter {
    /// The channel's group.
    pub group: String,
    /// The playlist's country.
    pub country: String,
    /// The playlist's language.
    pub language: String,
}

impl Filter {
    /// Reads `group=News&country=US`, every value written with `%XX` where needed.
    pub fn parse(s: &str) -> Filter {
        let mut f = Filter::default();
        for part in s.split('&') {
            if let Some((k, v)) = part.split_once('=') {
                let v = unescape(v).trim().to_owned();
                match k {
                    "group" => f.group = v,
                    "country" => f.country = v,
                    "language" => f.language = v,
                    _ => {}
                }
            }
        }
        f
    }

    /// The text `parse` reads back.
    pub fn encode(&self) -> String {
        FACETS.iter().filter(|k| !self.get(k).is_empty()).map(|k| format!("{k}={}", escape(self.get(k)))).collect::<Vec<_>>().join("&")
    }

    /// One facet's value.
    pub fn get(&self, facet: &str) -> &str {
        match facet {
            "group" => &self.group,
            "country" => &self.country,
            "language" => &self.language,
            _ => "",
        }
    }

    /// This filter with one facet set (empty clears it).
    pub fn with(&self, facet: &str, value: &str) -> Filter {
        let mut f = self.clone();
        match facet {
            "group" => f.group = value.into(),
            "country" => f.country = value.into(),
            "language" => f.language = value.into(),
            _ => {}
        }
        f
    }

    /// Nothing narrows.
    pub fn is_empty(&self) -> bool {
        self.group.is_empty() && self.country.is_empty() && self.language.is_empty()
    }

    /// Whether a channel is let through. Names are compared without regard to case.
    pub fn allows(&self, c: &ChannelRow) -> bool {
        let same = |want: &str, have: &str| want.is_empty() || want.eq_ignore_ascii_case(have.trim());
        same(&self.group, &c.view.group) && same(&self.country, &c.country) && same(&self.language, &c.language)
    }
}

/// The value a channel has for a facet.
fn facet_of<'a>(c: &'a ChannelRow, facet: &str) -> &'a str {
    match facet {
        "group" => c.view.group.trim(),
        "country" => c.country.trim(),
        "language" => c.language.trim(),
        _ => "",
    }
}

fn facet_title(facet: &str) -> &'static str {
    match facet {
        "group" => "Group",
        "country" => "Country",
        _ => "Language",
    }
}

/// What the overview counts.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Overview {
    /// Tuners and playlists.
    pub tuners: usize,
    /// Of them switched on.
    pub tuners_on: usize,
    /// Of them that failed the last time they were read.
    pub tuners_failing: usize,
    /// Channels still listed by their source.
    pub channels: usize,
    /// Of them shown.
    pub shown: usize,
    /// Of the shown, known to work.
    pub healthy: usize,
    /// Of the shown, failing.
    pub failing: usize,
    /// Of the shown, never checked.
    pub unchecked: usize,
    /// Channels known to be encrypted.
    pub encrypted: usize,
    /// Guide sources.
    pub guide_sources: usize,
    /// Of them that have a warning or failed.
    pub guide_trouble: usize,
    /// Shown channels with a guide match.
    pub matched: usize,
}

impl Manager {
    /// The label of each kind of tuner: its name, how well it has been tried, and whether it is only planned.
    pub async fn kinds(&self) -> BTreeMap<String, (String, String, bool)> {
        self.drivers().await.into_iter().map(|d| (d.id, (d.name, d.status, d.planned))).collect()
    }

    /// Counts for the overview.
    pub async fn overview(&self) -> Overview {
        let mut o = Overview::default();
        for t in self.tuners() {
            o.tuners += 1;
            if t.enabled {
                o.tuners_on += 1;
            }
            if !t.last_error.is_empty() {
                o.tuners_failing += 1;
            }
            let Ok(rows) = self.channel_rows(t.id) else { continue };
            for c in rows.iter().filter(|c| !c.missing) {
                o.channels += 1;
                if c.view.security == "encrypted" {
                    o.encrypted += 1;
                }
                if !c.view.enabled {
                    continue;
                }
                o.shown += 1;
                match c.view.health.as_str() {
                    "ok" => o.healthy += 1,
                    "failing" => o.failing += 1,
                    _ => o.unchecked += 1,
                }
                if !c.view.epg_id.is_empty() {
                    o.matched += 1;
                }
            }
        }
        let guides = self.guides().await;
        o.guide_sources = guides.len();
        o.guide_trouble = guides.iter().filter(|g| !g.warning.is_empty() || !g.last_error.is_empty()).count();
        o
    }

    /// The overview as rows.
    pub async fn overview_rows(&self) -> Vec<Row> {
        let o = self.overview().await;
        let mut rows = Vec::new();
        let mut r = row(
            "tuners",
            &plural(o.tuners, "tuner or playlist", "tuners and playlists"),
            &format!("{} on, {} not working", o.tuners_on, o.tuners_failing),
            "tv",
        );
        r.insert("trailing".into(), json!(if o.tuners_failing > 0 { "Needs a look" } else { "Fine" }));
        rows.push(r);
        let mut r = row(
            "channels",
            &plural(o.channels, "channel", "channels"),
            &format!("{} shown, {} hidden, {} encrypted (can't be played here)", o.shown, o.channels - o.shown, o.encrypted),
            "list",
        );
        r.insert("trailing".into(), json!(format!("{} shown", o.shown)));
        rows.push(r);
        let mut r = row(
            "health",
            &format!("{} working, {} failing", o.healthy, o.failing),
            &format!("{} shown channels have not been checked yet", o.unchecked),
            if o.failing > 0 { "warning" } else { "check" },
        );
        r.insert(
            "trailing".into(),
            json!(if o.failing > 0 {
                "Failing"
            } else if o.healthy > 0 {
                "Working"
            } else {
                "Unchecked"
            }),
        );
        rows.push(r);
        let guide = if o.guide_sources == 0 {
            "No guide source yet".to_owned()
        } else {
            format!("{} of {} shown channels have a guide match", o.matched, o.shown)
        };
        let mut r = row(
            "guide",
            &plural(o.guide_sources, "guide source", "guide sources"),
            &if o.guide_trouble > 0 { format!("{guide}. {} need a look.", o.guide_trouble) } else { guide },
            "guide",
        );
        r.insert(
            "trailing".into(),
            json!(if o.guide_trouble > 0 {
                "Needs a look"
            } else if o.guide_sources == 0 {
                "None"
            } else {
                "Fine"
            }),
        );
        rows.push(r);
        rows
    }

    fn channels_with_filter(&self, tuner: i64) -> Vec<ChannelRow> {
        self.channel_rows(tuner).unwrap_or_default().into_iter().filter(|c| !c.missing).collect()
    }

    /// The route of a tuner's page, narrowed by a filter.
    pub fn tuner_route(&self, tuner: &TunerView, f: &Filter) -> String {
        let of = if f.is_empty() { String::new() } else { format!("&of={}", escape(&f.encode())) };
        format!("/page/{PAGE_TUNER}?item={}&name={}{of}", tuner.id, escape(&tuner.name))
    }

    /// The filters of a tuner's channels, one row for each facet that has something to choose from.
    pub fn filter_rows(&self, tuner: i64, filter: &str) -> Vec<Row> {
        let Ok(t) = self.tuner(tuner) else { return Vec::new() };
        let f = Filter::parse(filter);
        let all = self.channels_with_filter(tuner);
        let mut rows = Vec::new();
        for facet in FACETS {
            let mut values: Vec<&str> = all.iter().map(|c| facet_of(c, facet)).filter(|v| !v.is_empty()).collect();
            values.sort_unstable_by_key(|v| v.to_lowercase());
            values.dedup_by(|a, b| a.eq_ignore_ascii_case(b));
            if values.is_empty() && f.get(facet).is_empty() {
                continue;
            }
            let mut r = row(&format!("facet-{facet}"), facet_title(facet), &plural(values.len(), "choice", "choices"), "filter");
            r.insert("trailing".into(), json!(if f.get(facet).is_empty() { "Any" } else { f.get(facet) }));
            r.insert(
                "route".into(),
                json!(format!(
                    "/page/{PAGE_FILTER}?item={tuner}&name={}{}",
                    facet_title(facet),
                    if f.is_empty() { String::new() } else { format!("&of={}", escape(&f.encode())) }
                )),
            );
            rows.push(r);
        }
        if !f.is_empty() {
            let n = all.iter().filter(|c| f.allows(c)).count();
            let mut r = row("clear", "Show every channel again", &format!("{n} of {} match now", all.len()), "close");
            r.insert("route".into(), json!(self.tuner_route(&t, &Filter::default())));
            rows.push(r);
        }
        rows
    }

    /// The choices of one facet, each opening the tuner's page narrowed by it.
    pub fn facet_rows(&self, tuner: i64, facet: &str, filter: &str) -> Vec<Row> {
        let Ok(t) = self.tuner(tuner) else { return Vec::new() };
        let facet = facet.to_lowercase();
        if !FACETS.contains(&facet.as_str()) {
            return Vec::new();
        }
        let f = Filter::parse(filter);
        // Counted among the channels the other filters let through, so a choice never leads to nothing.
        let others = f.with(&facet, "");
        let all = self.channels_with_filter(tuner);
        let mut count: BTreeMap<String, (String, usize)> = BTreeMap::new();
        for c in all.iter().filter(|c| others.allows(c)) {
            let v = facet_of(c, &facet);
            if !v.is_empty() {
                count.entry(v.to_lowercase()).or_insert_with(|| (v.to_owned(), 0)).1 += 1;
            }
        }
        let total = all.iter().filter(|c| others.allows(c)).count();
        let mut any = row("any", &format!("Any {}", facet_title(&facet).to_lowercase()), &plural(total, "channel", "channels"), "list");
        if f.get(&facet).is_empty() {
            any.insert("trailing".into(), json!("Chosen"));
        }
        any.insert("route".into(), json!(self.tuner_route(&t, &others)));
        let mut rows = vec![any];
        for (i, (_, (v, n))) in count.iter().enumerate() {
            let mut r = row(&format!("v{i}"), v, &plural(*n, "channel", "channels"), "filter");
            if f.get(&facet).eq_ignore_ascii_case(v) {
                r.insert("trailing".into(), json!("Chosen"));
            }
            r.insert("route".into(), json!(self.tuner_route(&t, &others.with(&facet, v))));
            rows.push(r);
        }
        rows
    }

    /// The tuners added so far, each leading on to the next step.
    pub async fn setup_tuner_rows(&self) -> Vec<Row> {
        let kinds = self.kinds().await;
        self.tuners()
            .iter()
            .map(|t| {
                let (name, status, planned) = kinds.get(&t.driver).cloned().unwrap_or_else(|| (t.driver.clone(), String::new(), false));
                let mut r =
                    row(&format!("tuner-{}", t.id), &t.name, &format!("{name}: {}", status_label(&status, planned).to_lowercase()), "tv");
                r.insert("trailing".into(), json!("Continue"));
                r.insert("route".into(), json!(step_route(PAGE_SETUP_CHANNELS, t)));
                r
            })
            .collect()
    }

    /// The channels step: what was read, show or hide them all, read again or scan, then on.
    pub fn setup_channel_rows(&self, id: i64) -> Vec<Row> {
        let Ok(t) = self.tuner(id) else { return Vec::new() };
        let sid = id.to_string();
        let all = self.channels_with_filter(id);
        let shown = all.iter().filter(|c| c.view.enabled).count();
        let enc = all.iter().filter(|c| c.view.security == "encrypted").count();
        let mut rows = Vec::new();
        let mut head = row(
            "summary",
            &plural(all.len(), "channel", "channels"),
            &format!("{shown} shown, {} hidden, {enc} encrypted (can't be played here)", all.len() - shown),
            if t.last_error.is_empty() { "list" } else { "warning" },
        );
        head.insert("trailing".into(), json!(if t.last_error.is_empty() { "Read" } else { "Not working" }));
        rows.push(head);
        if !t.last_error.is_empty() {
            rows.push(row("error", "It isn't working", &t.last_error, "warning"));
        }
        let mut r = row("refresh", "Read the channel list again", "", "history");
        command(&mut r, CMD_REFRESH, &sid, json!({}), "");
        rows.push(r);
        if self.source_scans(id) && !self.scan_progress(id).running {
            let mut r = row("scan", "Scan for channels", "Can take several minutes, and the tuner can't be used meanwhile.", "search");
            command(&mut r, CMD_SCAN, &sid, json!({}), "");
            rows.push(r);
        }
        rows.push(edit_row(&t));
        let mut r = row("showall", "Show every channel", "Channels that are shown are offered to WittyTV.", "check");
        command(&mut r, CMD_SHOW_ALL, &sid, json!({"enabled": true}), "");
        rows.push(r);
        let mut r = row("hideall", "Hide every channel", "Then show only the ones you want, below.", "close");
        command(&mut r, CMD_SHOW_ALL, &sid, json!({"enabled": false}), &format!("Hide every channel of {}?", t.name));
        rows.push(r);
        rows
    }

    /// The try step: what the tuner said when it was added, one channel tried for a few seconds, a check of all.
    pub async fn setup_try_rows(&self, id: i64) -> Vec<Row> {
        let Ok(t) = self.tuner(id) else { return Vec::new() };
        let sid = id.to_string();
        let kinds = self.kinds().await;
        let (name, status, planned) = kinds.get(&t.driver).cloned().unwrap_or_else(|| (t.driver.clone(), String::new(), false));
        let mut head = row(
            "state",
            &t.name,
            &format!(
                "{name}{}: {}",
                if t.detail.is_empty() { String::new() } else { format!(", {}", t.detail) },
                status_label(&status, planned).to_lowercase()
            ),
            if t.last_error.is_empty() { "tv" } else { "warning" },
        );
        head.insert(
            "trailing".into(),
            json!(if t.last_error.is_empty() { format!("{} channels", t.channels) } else { "Not working".into() }),
        );
        let mut rows = vec![head];
        if !t.last_error.is_empty() {
            rows.push(row("error", "It isn't working", &t.last_error, "warning"));
        }
        let mut r = row(
            "try",
            "Try a channel for a few seconds",
            "Tunes the first channel that isn't encrypted and listens, without playing any sound.",
            "play",
        );
        command(&mut r, CMD_TEST, &sid, json!({}), "");
        rows.push(r);
        let last = crate::manager::lock(&self.tries).get(&id).cloned();
        if let Some(res) = last {
            let which = res.channel.as_ref().map(|c| format!("{} {}", c.number, c.name).trim().to_owned()).unwrap_or_default();
            if res.ok {
                let mut bits = Vec::new();
                if !res.video.is_empty() {
                    bits.push(res.video.clone());
                }
                if !res.audio.is_empty() {
                    bits.push(res.audio.clone());
                }
                bits.push(format!("first of the stream after {:.1} seconds", res.seconds));
                if res.clear {
                    bits.push("not encrypted".into());
                }
                let mut r = row("result", &format!("It played: {which}"), &bits.join(", "), "check");
                r.insert("trailing".into(), json!("Works"));
                rows.push(r);
            } else if let Some(p) = &res.problem {
                let stopped = res.stages.iter().find(|s| s.outcome == "failed").map(|s| match s.stage.as_str() {
                    "open" => "Stopped while opening it.",
                    "data" => "It opened, but no usable data came.",
                    _ => "Data came, but it couldn't be read as picture or sound.",
                });
                let sub = [stopped.unwrap_or_default(), p.hint.as_str()].join(" ").trim().to_owned();
                let mut r = row("result", &p.message, &sub, "warning");
                r.insert("trailing".into(), json!("Didn't play"));
                if !p.help_url.is_empty() {
                    r.insert("route".into(), json!(p.help_url));
                }
                rows.push(r);
            }
        }
        match self.health_of(id) {
            Some(h) if h.running => rows.extend(checking_rows(&sid, &h)),
            h => {
                let sub = h
                    .map(|h| format!("Last check: {} working, {} failing", h.ok, h.failing))
                    .unwrap_or_else(|| "Opens each shown channel in turn. It can take a while.".into());
                let mut r = row("healthbtn", "Check every channel", &sub, "check");
                command(&mut r, CMD_HEALTH, &sid, json!({}), "");
                rows.push(r);
            }
        }
        rows
    }

    /// The Back and Next rows of a step, which follow the tuner being set up.
    pub fn setup_nav_rows(&self, id: i64, step: &str) -> Vec<Row> {
        let Ok(t) = self.tuner(id) else { return Vec::new() };
        let (back, next): (Option<Hop>, Option<Hop>) = match step {
            "channels" => (Some((PAGE_SETUP, "Choose another tuner")), Some((PAGE_SETUP_TRY, "Next: try it"))),
            "try" => (Some((PAGE_SETUP_CHANNELS, "Back to the channels")), Some((PAGE_SETUP_GUIDE, "Next: the guide"))),
            "guide" => (Some((PAGE_SETUP_TRY, "Back to trying it")), Some((PAGE_SETUP_DONE, "Next: finish"))),
            "done" => (Some((PAGE_SETUP_GUIDE, "Back to the guide")), None),
            _ => (None, None),
        };
        let number = |s: &str| match s {
            PAGE_SETUP => 1,
            PAGE_SETUP_DETAILS => 2,
            PAGE_SETUP_CHANNELS => 3,
            PAGE_SETUP_TRY => 4,
            PAGE_SETUP_GUIDE => 5,
            _ => 6,
        };
        let mut rows = Vec::new();
        if let Some((page, label)) = next {
            let mut r = row("next", label, &format!("Step {} of 6", number(page)), "play");
            r.insert("route".into(), json!(step_route(page, &t)));
            rows.push(r);
        }
        if let Some((page, label)) = back {
            let mut r = row("back", label, &format!("Step {} of 6", number(page)), "list");
            r.insert("route".into(), json!(if page == PAGE_SETUP { format!("/page/{PAGE_SETUP}") } else { step_route(page, &t) }));
            rows.push(r);
        }
        rows
    }

    /// The fields that add a guide source: its name and where it is.
    pub fn guide_form_rows(&self) -> Vec<Row> {
        let mut name = row("name", "Name", "What you will call it", "settings");
        name.insert("control".into(), json!({ "type": "field", "name": "name", "value": "" }));
        let mut place = row(
            "place",
            "Address or file",
            "A web address, or a file in this module's \"files\" folder on the server. XMLTV, plain or gzipped.",
            "guide",
        );
        place.insert("control".into(), json!({ "type": "field", "name": "place", "value": "", "required": true }));
        vec![name, place]
    }
}

/// A running check of a tuner's channels, and the way to stop it.
pub(crate) fn checking_rows(tuner: &str, h: &crate::health::HealthState) -> [Row; 2] {
    let at = row(
        "health",
        &format!("Checking channels: {} of {}", h.done, h.total),
        &format!("{} working, {} failing", h.ok, h.failing),
        "history",
    );
    let mut stop = row("healthstop", "Stop checking", "What was found so far is kept.", "close");
    command(&mut stop, CMD_HEALTH_STOP, tuner, json!({}), "");
    [at, stop]
}

/// A page to go to and what to call the way there.
type Hop<'a> = (&'a str, &'a str);

fn step_route(page: &str, t: &TunerView) -> String {
    format!("/page/{page}?item={}&name={}", t.id, escape(&t.name))
}

fn plural(n: usize, one: &str, many: &str) -> String {
    format!("{n} {}", if n == 1 { one } else { many })
}
