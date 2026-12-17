// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 WittyMediaServer and contributors

//! The data behind the tuner screens (screens.json), which every app draws: the tuners, the ones a search
//! found, the form that adds one, one tuner and what can be done to it, its channels, the guide sources and
//! the channels a guide hasn't matched. A row's action calls the module's routes by operation.

use crate::{
    manager::{Manager, TunerView},
    routes::app,
};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use witty::{
    Cx, Problem,
    module::{SourceAnswer, SourceRequest},
};

/// The tuners.
pub const TUNERS: &str = "wittytuner.tuners";
/// Tuners a search found.
pub const FOUND: &str = "wittytuner.found";
/// The kinds of tuner that can be added.
pub const DRIVERS: &str = "wittytuner.drivers";
/// The form that adds one tuner.
pub const ADD: &str = "wittytuner.addForm";
/// One tuner.
pub const TUNER: &str = "wittytuner.tuner";
/// A tuner's channels.
pub const CHANNELS: &str = "wittytuner.channels";
/// The guide sources.
pub const GUIDES: &str = "wittytuner.guides";
/// Channels the guide hasn't matched.
pub const REVIEW: &str = "wittytuner.review";
/// What encrypted channels are.
pub const HELP: &str = "wittytuner.help";

/// The page of one tuner.
pub const PAGE_TUNER: &str = "wittytuner-tuner";
/// The page that adds one.
pub const PAGE_ADD: &str = "wittytuner-add";

/// The commands.
pub const CMD_ADD_FOUND: &str = "wittytuner.found.add";
/// Adds a tuner from the form.
#[allow(dead_code)]
pub const CMD_ADD: &str = "wittytuner.tuner.add";
/// Removes a tuner.
pub const CMD_REMOVE: &str = "wittytuner.tuner.remove";
/// Reads a tuner's channels again.
pub const CMD_REFRESH: &str = "wittytuner.tuner.refresh";
/// Scans for channels.
pub const CMD_SCAN: &str = "wittytuner.tuner.scan";
/// Checks the channels.
pub const CMD_HEALTH: &str = "wittytuner.tuner.health";
/// Shows or hides a channel.
pub const CMD_CHANNEL: &str = "wittytuner.channel.enabled";
/// Adds a guide source.
#[allow(dead_code)]
pub const CMD_GUIDE_ADD: &str = "wittytuner.guide.add";
/// Removes a guide source.
pub const CMD_GUIDE_REMOVE: &str = "wittytuner.guide.remove";
/// Reads a guide source now.
pub const CMD_GUIDE_REFRESH: &str = "wittytuner.guide.refresh";
/// Matches channels to the guide.
pub const CMD_AUTOMATCH: &str = "wittytuner.guide.automatch";
/// Matches one channel to a guide channel.
pub const CMD_MATCH: &str = "wittytuner.channel.guide";

type Row = BTreeMap<String, Value>;

fn row(id: &str, title: &str, subtitle: &str, icon: &str) -> Row {
    let mut r: Row = [("id", json!(id)), ("kind", json!("view")), ("title", json!(title)), ("icon", json!(icon))]
        .into_iter()
        .map(|(k, v)| (k.to_owned(), v))
        .collect();
    if !subtitle.is_empty() {
        r.insert("subtitle".into(), json!(subtitle));
    }
    r
}

fn command(r: &mut Row, op: &str, item: &str, params: Value, confirm: &str) {
    let mut a = json!({ "type": "command", "op": op, "item": item, "params": params });
    if !confirm.is_empty() {
        a["confirm"] = json!(confirm);
    }
    r.insert("action".into(), a);
}

fn escape(s: &str) -> String {
    s.bytes().fold(String::new(), |mut o, b| {
        if b.is_ascii_alphanumeric() || b"-_.~".contains(&b) {
            o.push(char::from(b));
        } else {
            o.push_str(&format!("%{b:02X}"));
        }
        o
    })
}

fn param(req: &SourceRequest, k: &str) -> String {
    match req.params.get(k) {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Number(n)) => n.to_string(),
        _ => String::new(),
    }
}

/// One page of rows.
pub fn page(req: &SourceRequest, all: Vec<Row>) -> SourceAnswer {
    let start = req.cursor.as_deref().and_then(|c| c.parse::<usize>().ok()).unwrap_or(0).min(all.len());
    let left = all.len() - start;
    let take = match req.limit {
        Some(l) if l > 0 => usize::try_from(l).map_or(left, |l| l.min(left)),
        _ => left,
    };
    let total = all.len();
    let items: Vec<Row> = all.into_iter().skip(start).take(take).collect();
    let end = start + items.len();
    SourceAnswer { next: (end < total).then(|| end.to_string()), items, total: Some(i64::try_from(total).unwrap_or(i64::MAX)) }
}

fn state_word(t: &TunerView) -> String {
    if !t.enabled {
        "Off".into()
    } else if !t.last_error.is_empty() {
        "Not working".into()
    } else if t.in_use > 0 {
        format!("{} in use", t.in_use)
    } else {
        format!("{} channels", t.channels)
    }
}

impl Manager {
    /// The rows of a source.
    pub async fn rows(&self, source: &str, req: &SourceRequest) -> Vec<Row> {
        match source {
            TUNERS => self
                .tuners()
                .iter()
                .map(|t| {
                    let mut r = row(&format!("tuner-{}", t.id), &t.name, &t.driver, "tv");
                    r.insert("trailing".into(), json!(state_word(t)));
                    r.insert("route".into(), json!(format!("/page/{PAGE_TUNER}?item={}&name={}", t.id, escape(&t.name))));
                    r
                })
                .collect(),
            FOUND => self
                .found()
                .await
                .iter()
                .map(|f| {
                    let key = crate::manager::found_key(f);
                    let mut r = row(&format!("found-{key}"), &f.name, &f.detail, "search");
                    r.insert("trailing".into(), json!("Add"));
                    command(&mut r, CMD_ADD_FOUND, &key, json!({}), "");
                    r
                })
                .collect(),
            DRIVERS => self
                .drivers()
                .await
                .iter()
                .filter(|d| d.available && !d.planned)
                .map(|d| {
                    let mut r = row(&format!("driver-{}", d.id), &d.name, &d.description, "plug");
                    r.insert("route".into(), json!(format!("/page/{PAGE_ADD}?item={}&name={}", d.id, escape(&d.name))));
                    r
                })
                .collect(),
            ADD => self.add_form(&param(req, "driver")).await,
            TUNER => self.tuner_rows(param(req, "tuner").parse().unwrap_or(0)),
            CHANNELS => self.channel_list(param(req, "tuner").parse().unwrap_or(0), &param(req, "q")),
            GUIDES => std::iter::once({
                let mut r = row(
                    "automatch",
                    "Match channels to the guide",
                    "Finds each channel's guide listing by its name, number and call sign.",
                    "guide",
                );
                command(&mut r, CMD_AUTOMATCH, "all", json!({}), "");
                r
            })
            .chain(
                self.guides()
                    .await
                    .iter()
                    .map(|g| {
                        let sub = if !g.warning.is_empty() {
                            g.warning.clone()
                        } else if !g.last_error.is_empty() {
                            g.last_error.clone()
                        } else {
                            format!("{} programmes, {}", g.programmes, g.place)
                        };
                        let mut r = row(&format!("guide-{}", g.id), &g.name, &sub, "guide");
                        if g.tuner_id.is_none() {
                            command(
                                &mut r,
                                CMD_GUIDE_REMOVE,
                                &g.id.to_string(),
                                json!({}),
                                &format!("Remove the guide source {}?", g.name),
                            );
                            r.insert("trailing".into(), json!("Remove"));
                        } else {
                            command(&mut r, CMD_GUIDE_REFRESH, &g.id.to_string(), json!({}), "");
                            r.insert("trailing".into(), json!("Read now"));
                        }
                        r
                    })
                    .collect::<Vec<_>>(),
            )
            .collect(),
            REVIEW => match self.review(false, 200).await {
                Ok(rv) => rv
                    .channels
                    .iter()
                    .map(|c| {
                        let best = c.suggestions.first();
                        let sub = match best {
                            Some(b) => format!("Best guess: {} ({}%)", b.name, b.score),
                            None => "No guess".into(),
                        };
                        let mut r = row(&format!("review-{}", c.id), &format!("{} {}", c.number, c.name).trim().to_string(), &sub, "guide");
                        if let Some(b) = best {
                            r.insert("trailing".into(), json!("Use it"));
                            command(&mut r, CMD_MATCH, &c.id.to_string(), json!({"epg": b.id}), "");
                        }
                        r
                    })
                    .collect(),
                Err(e) => vec![row("none", "The guide isn't ready", &e.words(), "warning")],
            },
            HELP => {
                let h = crate::help::encrypted_help();
                let mut out = Vec::new();
                for (i, s) in h.sections.iter().enumerate() {
                    let body = s.paragraphs.iter().chain(&s.bullets).cloned().collect::<Vec<_>>().join("\n\n");
                    out.push(row(&format!("help-{i}"), &s.heading, &body, "info"));
                }
                out.push(row("checked", &format!("Checked {}", h.checked), &h.note, "info"));
                out
            }
            _ => Vec::new(),
        }
    }

    async fn add_form(&self, driver: &str) -> Vec<Row> {
        let Some(d) = self.drivers().await.into_iter().find(|d| d.id == driver) else { return Vec::new() };
        let mut name = row("name", "Name", "What you will call it", "edit");
        name.insert("control".into(), json!({ "type": "field", "name": "name", "value": d.name }));
        let mut rows = vec![name];
        for f in &d.fields {
            let mut r = row(&format!("f-{}", f.key), &f.label, &f.help, "edit");
            let name = format!("options.{}", f.key);
            let c = match f.kind.as_str() {
                "select" => {
                    json!({ "type": "select", "name": name, "value": f.default, "options": f.options.iter().map(|o| json!({"value": o, "label": o})).collect::<Vec<_>>() })
                }
                "toggle" => json!({ "type": "switch", "name": name, "value": f.default == "true" }),
                "password" => json!({ "type": "field", "name": name, "value": f.default, "secret": true }),
                _ => json!({ "type": "field", "name": name, "value": f.default }),
            };
            r.insert("control".into(), c);
            rows.push(r);
        }
        rows
    }

    fn tuner_rows(&self, id: i64) -> Vec<Row> {
        let Ok(t) = self.tuner(id) else { return Vec::new() };
        let sid = id.to_string();
        let mut head = row(
            "state",
            &t.name,
            &format!("{}{}", t.driver, if t.detail.is_empty() { String::new() } else { format!(", {}", t.detail) }),
            "tv",
        );
        head.insert("trailing".into(), json!(state_word(&t)));
        let mut rows = vec![head];
        if !t.last_error.is_empty() {
            rows.push(row("error", "It isn't working", &t.last_error, "warning"));
        }
        if t.encrypted > 0 {
            let mut r = row(
                "encrypted",
                &format!("{} channels are encrypted", t.encrypted),
                "They can't be played here. Why, and what to do.",
                "lock",
            );
            r.insert("route".into(), json!("/page/wittytuner-encrypted"));
            rows.push(r);
        }
        let scan = self.scan_progress(id);
        if scan.running {
            rows.push(row("scan", &format!("Scanning: {}%", scan.percent), &scan.message, "refresh"));
        } else if !scan.error.is_empty() {
            rows.push(row("scan", "The last scan failed", &scan.error, "warning"));
        }
        let mut r = row("refresh", "Read the channel list again", "", "refresh");
        command(&mut r, CMD_REFRESH, &sid, json!({}), "");
        rows.push(r);
        let scans = self.source_scans(id);
        if scans && !scan.running {
            let mut r = row("scanbtn", "Scan for channels", "Can take several minutes, and the tuner can't be used meanwhile.", "search");
            command(&mut r, CMD_SCAN, &sid, json!({}), "");
            rows.push(r);
        }
        match self.health_of(id) {
            Some(h) if h.running => rows.push(row(
                "health",
                &format!("Checking channels: {} of {}", h.done, h.total),
                &format!("{} working, {} failing", h.ok, h.failing),
                "refresh",
            )),
            h => {
                let sub = h.map(|h| format!("Last check: {} working, {} failing", h.ok, h.failing)).unwrap_or_default();
                let mut r = row("healthbtn", "Check every channel", &sub, "check");
                command(&mut r, CMD_HEALTH, &sid, json!({}), "");
                rows.push(r);
            }
        }
        let mut r = row("remove", "Remove this tuner", "Its channels and guide go with it.", "delete");
        command(&mut r, CMD_REMOVE, &sid, json!({}), &format!("Remove {}?", t.name));
        rows.push(r);
        rows
    }

    fn source_scans(&self, id: i64) -> bool {
        self.tuner_rec(id)
            .is_ok_and(|t| matches!(t.driver.as_str(), "dvb" | "hdhomerun" | "satip" | "network" | "v4l2" | "bda" | "capture"))
    }

    fn channel_list(&self, id: i64, q: &str) -> Vec<Row> {
        let q = q.trim().to_lowercase();
        let Ok(rows) = self.channel_rows(id) else { return Vec::new() };
        rows.iter()
            .filter(|c| q.is_empty() || c.view.name.to_lowercase().contains(&q) || c.view.number.contains(&q))
            .map(|c| {
                let v = &c.view;
                let mut sub = Vec::new();
                if v.security == "encrypted" {
                    sub.push("Encrypted: can't be played here".to_string());
                }
                if v.health == "failing" {
                    sub.push(format!("Not working{}", if v.health_msg.is_empty() { String::new() } else { format!(": {}", v.health_msg) }));
                }
                if c.missing {
                    sub.push("The source no longer lists it".into());
                }
                if !v.group.is_empty() {
                    sub.push(v.group.clone());
                }
                let mut r = row(
                    &format!("ch-{}", v.id),
                    &format!("{} {}", v.number, v.name).trim().to_string(),
                    &sub.join(", "),
                    if v.radio { "radio" } else { "tv" },
                );
                r.insert("trailing".into(), json!(if v.enabled { "Shown" } else { "Hidden" }));
                command(&mut r, CMD_CHANNEL, &v.id.to_string(), json!({"enabled": !v.enabled}), "");
                r
            })
            .collect()
    }
}

/// Gives an SDUI source its rows.
pub async fn source(cx: Cx, name: &'static str, req: SourceRequest) -> Result<SourceAnswer, Problem> {
    if name != HELP && !cx.person().is_some_and(|p| p.admin) {
        return Ok(SourceAnswer::default());
    }
    let a = app(Some(&cx))?;
    let rows = a.rows(name, &req).await;
    Ok(page(&req, rows))
}
