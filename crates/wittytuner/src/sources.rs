// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 WittyMediaServer and contributors

//! The data behind the tuner screens (screens.json), which every app draws: the tuners, the ones a search
//! found, the form that adds one, one tuner and what can be done to it, its channels, the guide sources and
//! the channels a guide hasn't matched. A row's action calls the module's routes by operation.

use crate::{
    admin::Filter,
    manager::{Manager, TunerView},
    routes::app,
};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use witty::{
    Cx, Problem,
    module::{SourceAnswer, SourceRequest},
};
use wittytuner_core::CAPTURE_DRIVERS;
use wittytuner_core::Driver;

/// The tuners.
pub const TUNERS: &str = "wittytuner.tuners";
/// This machine's capture devices, for the step opened on purpose.
pub const CAPTURE: &str = "wittytuner.capture";
/// Tuners a search found.
pub const FOUND: &str = "wittytuner.found";
/// The kinds of tuner that can be added.
pub const DRIVERS: &str = "wittytuner.drivers";
/// The form that adds one tuner.
pub const ADD: &str = "wittytuner.addForm";
/// The form that changes one tuner.
pub const EDIT: &str = "wittytuner.editForm";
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

/// The channels to watch, where WittyTV isn't.
pub const WATCH: &str = "wittytuner.watch";
/// What the tuners add up to.
pub const OVERVIEW: &str = "wittytuner.overview";
/// The ways to narrow a tuner's channels.
pub const FILTERS: &str = "wittytuner.filters";
/// The choices of one way to narrow them.
pub const FACET: &str = "wittytuner.facet";
/// The tuners added so far, in the setup.
pub const SETUP_TUNERS: &str = "wittytuner.setupTuners";
/// The setup's channels step.
pub const SETUP_CHANNELS: &str = "wittytuner.setupChannels";
/// The setup's try step.
pub const SETUP_TRY: &str = "wittytuner.setupTry";
/// The Back and Next rows of a setup step.
pub const SETUP_NAV: &str = "wittytuner.setupNav";
/// The fields that add a guide source.
pub const GUIDE_FORM: &str = "wittytuner.guideForm";

/// The page of one tuner.
pub const PAGE_TUNER: &str = "wittytuner-tuner";
/// The page that picks one way to narrow a tuner's channels.
pub const PAGE_FILTER: &str = "wittytuner-filter";
/// The setup wizard's first step: the kind.
pub const PAGE_SETUP: &str = "wittytuner-setup";
/// The setup's details step.
pub const PAGE_SETUP_DETAILS: &str = "wittytuner-setup-details";
/// The setup's channels step.
pub const PAGE_SETUP_CHANNELS: &str = "wittytuner-setup-channels";
/// The setup's try step.
pub const PAGE_SETUP_TRY: &str = "wittytuner-setup-try";
/// The setup's guide step.
pub const PAGE_SETUP_GUIDE: &str = "wittytuner-setup-guide";
/// The setup's last step.
pub const PAGE_SETUP_DONE: &str = "wittytuner-setup-done";
/// WittyTV's guide.
pub const TV_GUIDE: &str = "/tv";
/// The page that changes a tuner's settings.
pub const PAGE_EDIT: &str = "wittytuner-edit";
/// What dish switches, shared cables and motors need.
pub const PAGE_DISH: &str = "wittytuner-dish";
/// The step for a capture device, which says what adding one shows.
pub const PAGE_CAPTURE: &str = "wittytuner-capture";
/// The page that adds one.
pub const PAGE_ADD: &str = "wittytuner-add";

/// The commands.
pub const CMD_ADD_FOUND: &str = "wittytuner:found.add";
/// Adds a capture device picked in its own step.
pub const CMD_ADD_CAPTURE: &str = "wittytuner:capture.add";
/// Adds a tuner from the form.
#[allow(dead_code)]
pub const CMD_ADD: &str = "wittytuner:tuner.add";
/// Changes a tuner from the form.
#[allow(dead_code)]
pub const CMD_UPDATE: &str = "wittytuner:tuner.update";
/// Shows or hides every channel of a tuner.
pub const CMD_SHOW_ALL: &str = "wittytuner:tuner.showAll";
/// Tunes one channel for a few seconds.
pub const CMD_TEST: &str = "wittytuner:tuner.test";
/// Removes a tuner.
pub const CMD_REMOVE: &str = "wittytuner:tuner.remove";
/// Reads a tuner's channels again.
pub const CMD_REFRESH: &str = "wittytuner:tuner.refresh";
/// Scans for channels.
pub const CMD_SCAN: &str = "wittytuner:tuner.scan";
/// Checks the channels.
pub const CMD_HEALTH: &str = "wittytuner:tuner.health";
/// Stops a check, keeping what it found.
pub const CMD_HEALTH_STOP: &str = "wittytuner:tuner.healthStop";
/// Tries again a channel once seen to be encrypted.
pub const CMD_CHECK_AGAIN: &str = "wittytuner:channel.checkAgain";
/// Shows or hides a channel.
pub const CMD_CHANNEL: &str = "wittytuner:channel.enabled";
/// Adds a guide source.
#[allow(dead_code)]
pub const CMD_GUIDE_ADD: &str = "wittytuner:guide.add";
/// Removes a guide source.
pub const CMD_GUIDE_REMOVE: &str = "wittytuner:guide.remove";
/// Reads a guide source now.
pub const CMD_GUIDE_REFRESH: &str = "wittytuner:guide.refresh";
/// Matches channels to the guide.
pub const CMD_AUTOMATCH: &str = "wittytuner:guide.automatch";
/// Matches one channel to a guide channel.
pub const CMD_MATCH: &str = "wittytuner:channel.guide";

/// One row of a source.
pub type Row = BTreeMap<String, Value>;

pub fn row(id: &str, title: &str, subtitle: &str, icon: &str) -> Row {
    let mut r: Row = [("id", json!(id)), ("kind", json!("view")), ("title", json!(title)), ("icon", json!(icon))]
        .into_iter()
        .map(|(k, v)| (k.to_owned(), v))
        .collect();
    if !subtitle.is_empty() {
        r.insert("subtitle".into(), json!(subtitle));
    }
    r
}

pub fn command(r: &mut Row, op: &str, item: &str, params: Value, confirm: &str) {
    let mut a = json!({ "type": "command", "op": op, "item": item, "params": params });
    if !confirm.is_empty() {
        a["confirm"] = json!(confirm);
    }
    r.insert("action".into(), a);
}

pub fn escape(s: &str) -> String {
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
    SourceAnswer {
        next: (end < total).then(|| end.to_string()),
        items,
        total: Some(i64::try_from(total).unwrap_or(i64::MAX)),
        ..Default::default()
    }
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
            OVERVIEW => self.overview_rows().await,
            FILTERS => self.filter_rows(param(req, "tuner").parse().unwrap_or(0), &param(req, "filter")),
            FACET => self.facet_rows(param(req, "tuner").parse().unwrap_or(0), &param(req, "facet"), &param(req, "filter")),
            SETUP_TUNERS => self.setup_tuner_rows().await,
            SETUP_CHANNELS => self.setup_channel_rows(param(req, "tuner").parse().unwrap_or(0)),
            SETUP_TRY => self.setup_try_rows(param(req, "tuner").parse().unwrap_or(0)).await,
            SETUP_NAV => {
                let mut rows = self.setup_nav_rows(param(req, "tuner").parse().unwrap_or(0), &param(req, "step"));
                // The last step ends at the guide, where there is one: WittyTV, which keeps it, answers.
                if param(req, "step") == "done" && !rows.is_empty() && self.guide_index().await.is_ok() {
                    let mut r = row("watch", "Watch TV", "The TV guide, with the channels you just set up", "tv");
                    r.insert("route".into(), json!(TV_GUIDE));
                    rows.insert(0, r);
                }
                rows
            }
            GUIDE_FORM => self.guide_form_rows(),
            TUNERS => {
                let kinds = self.kinds().await;
                self.tuners()
                    .iter()
                    .map(|t| {
                        let kind = kinds.get(&t.driver).map_or_else(|| t.driver.clone(), |k| k.0.clone());
                        let mut r = row(&format!("tuner-{}", t.id), &t.name, &kind, "tv");
                        r.insert("trailing".into(), json!(state_word(t)));
                        r.insert("route".into(), json!(format!("/page/{PAGE_TUNER}?item={}&name={}", t.id, escape(&t.name))));
                        r
                    })
                    .collect()
            }
            FOUND => {
                let list = self.found().await;
                // An empty list alone would read as "there is nothing", when the search never finished.
                let late = self.search_late.load(std::sync::atomic::Ordering::Relaxed).then(|| {
                    row(
                        "search-late",
                        "The search took too long and was stopped",
                        "Some devices don't answer a search: add yours by hand with its address.",
                        "info",
                    )
                });
                list.iter()
                    .map(|f| {
                        let key = crate::manager::found_key(f);
                        let mut r = row(&format!("found-{key}"), &f.name, &f.detail, "search");
                        r.insert("trailing".into(), json!("Add"));
                        command(&mut r, CMD_ADD_FOUND, &key, json!({}), "");
                        r
                    })
                    .chain(late)
                    .collect()
            }
            DRIVERS => {
                let setup = param(req, "flow") == "setup";
                let (capture, mut kinds): (Vec<_>, Vec<_>) = self
                    .drivers()
                    .await
                    .into_iter()
                    .filter(|d| d.available && !d.planned)
                    .partition(|d| CAPTURE_DRIVERS.contains(&d.id.as_str()));
                // What most people have comes first: a tuner on the network, then a playlist or a provider.
                kinds.sort_by_key(|d| ["network", "iptv", "xtream"].iter().position(|id| *id == d.id).unwrap_or(usize::MAX));
                let mut rows: Vec<Row> = kinds.drain(..).map(|d| driver_row(&d, setup)).collect();
                if !capture.is_empty() {
                    let mut r = row(
                        "driver-capture",
                        "Capture device",
                        "A capture card, camera or screen on this server. Everyone allowed to watch would see and hear it.",
                        "warning",
                    );
                    let flow = if setup { "setup" } else { "tuners" };
                    r.insert("route".into(), json!(format!("/page/{PAGE_CAPTURE}?item={flow}")));
                    rows.push(r);
                }
                rows
            }
            CAPTURE => {
                let setup = param(req, "flow") == "setup";
                let mut rows: Vec<Row> = self
                    .capture_devices()
                    .await
                    .iter()
                    .map(|f| {
                        let key = crate::manager::found_key(f);
                        let mut r = row(&format!("capture-{key}"), &f.name, &f.detail, "warning");
                        r.insert("trailing".into(), json!("Add"));
                        let ask = format!("Everyone allowed to watch would see and hear what {} picks up. Add it?", f.name);
                        command(&mut r, CMD_ADD_CAPTURE, &key, json!({}), &ask);
                        r
                    })
                    .collect();
                let kinds = self.drivers().await;
                rows.extend(
                    kinds
                        .iter()
                        .filter(|d| d.available && !d.planned && CAPTURE_DRIVERS.contains(&d.id.as_str()))
                        .map(|d| driver_row(d, setup)),
                );
                rows
            }
            ADD => self.add_form(&param(req, "driver")).await,
            EDIT => self.edit_form(param(req, "tuner").parse().unwrap_or(0)).await,
            TUNER => self.tuner_rows(param(req, "tuner").parse().unwrap_or(0)).await,
            CHANNELS => {
                let mut f = Filter::parse(&param(req, "filter"));
                for facet in crate::admin::FACETS {
                    let v = param(req, facet);
                    if !v.trim().is_empty() {
                        f = f.with(facet, v.trim());
                    }
                }
                self.channel_list(param(req, "tuner").parse().unwrap_or(0), &param(req, "q"), &f)
            }
            // With no tuner there is nothing to match; the guide sources there are can still be removed.
            GUIDES => (!self.tuners().is_empty())
                .then(|| {
                    let mut r = row(
                        "automatch",
                        "Match channels to the guide",
                        "Finds each channel's guide listing by its name, number and call sign.",
                        "guide",
                    );
                    command(&mut r, CMD_AUTOMATCH, "all", json!({}), "");
                    r
                })
                .into_iter()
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
                                format!("{} programs, {}", g.programmes, g.place)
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
            REVIEW if self.tuners().is_empty() => Vec::new(),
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
                        let mut r = row(&format!("review-{}", c.id), format!("{} {}", c.number, c.name).trim(), &sub, "guide");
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
        form(&d, &d.name, &BTreeMap::new())
    }

    /// The same settings of a tuner that is there already, as they are now.
    async fn edit_form(&self, id: i64) -> Vec<Row> {
        let Ok(t) = self.tuner(id) else { return Vec::new() };
        let Some(d) = self.drivers().await.into_iter().find(|d| d.id == t.driver) else { return Vec::new() };
        let mut rows = form(&d, &t.name, &t.options);
        let mut on = row("enabled", "Turned on", "A tuner that is off offers no channels.", "check");
        on.insert("control".into(), json!({ "type": "switch", "name": "enabled", "value": t.enabled }));
        let mut max = row("maxStreams", "Channels at once", "0 uses what the device says, or the module's setting.", "settings");
        max.insert("control".into(), json!({ "type": "field", "name": "maxStreams", "value": t.max_streams.to_string() }));
        rows.extend([on, max]);
        rows
    }

    async fn tuner_rows(&self, id: i64) -> Vec<Row> {
        let Ok(t) = self.tuner(id) else { return Vec::new() };
        let sid = id.to_string();
        let kinds = self.kinds().await;
        let kind = kinds.get(&t.driver).map_or_else(|| t.driver.clone(), |k| k.0.clone());
        let mut head =
            row("state", &t.name, &format!("{kind}{}", if t.detail.is_empty() { String::new() } else { format!(", {}", t.detail) }), "tv");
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
                "warning",
            );
            r.insert("route".into(), json!("/page/wittytuner-encrypted"));
            rows.push(r);
        }
        let scan = self.scan_progress(id);
        if scan.running {
            rows.push(row("scan", &format!("Scanning: {}%", scan.percent), &scan.message, "history"));
        } else if !scan.error.is_empty() {
            rows.push(row("scan", "The last scan failed", &scan.error, "warning"));
        }
        let mut r = row("refresh", "Read the channel list again", "", "history");
        command(&mut r, CMD_REFRESH, &sid, json!({}), "");
        rows.push(r);
        let scans = self.source_scans(id);
        if scans && !scan.running {
            let mut r = row("scanbtn", "Scan for channels", "Can take several minutes, and the tuner can't be used meanwhile.", "search");
            command(&mut r, CMD_SCAN, &sid, json!({}), "");
            rows.push(r);
        }
        match self.health_of(id) {
            Some(h) if h.running => rows.extend(crate::admin::checking_rows(&sid, &h)),
            h => {
                let sub = h.map(|h| format!("Last check: {} working, {} failing", h.ok, h.failing)).unwrap_or_default();
                let mut r = row("healthbtn", "Check every channel", &sub, "check");
                command(&mut r, CMD_HEALTH, &sid, json!({}), "");
                rows.push(r);
            }
        }
        rows.push(edit_row(&t));
        let mut r = row("remove", "Remove this tuner", "Its channels and guide go with it.", "close");
        command(&mut r, CMD_REMOVE, &sid, json!({}), &format!("Remove {}?", t.name));
        rows.push(r);
        rows
    }

    /// How soon a tuner's page is worth asking for again: while it scans or its channels are checked.
    pub(crate) fn follow(&self, id: i64) -> Option<i64> {
        (self.scan_progress(id).running || self.health_of(id).is_some_and(|h| h.running)).then_some(3)
    }

    pub(crate) fn source_scans(&self, id: i64) -> bool {
        self.tuner_rec(id).is_ok_and(|t| wittytuner_core::scans(&t.driver))
    }

    fn channel_list(&self, id: i64, q: &str, f: &Filter) -> Vec<Row> {
        let q = q.trim().to_lowercase();
        let Ok(rows) = self.channel_rows(id) else { return Vec::new() };
        rows.iter()
            .filter(|c| f.allows(c))
            .filter(|c| q.is_empty() || c.view.name.to_lowercase().contains(&q) || c.view.number.contains(&q))
            .map(|c| {
                let v = &c.view;
                let mut sub = Vec::new();
                let seen = v.security == "encrypted" && self.only_seen_encrypted(v.id);
                if seen {
                    sub.push("Encrypted when last tried. Select to check it again".to_string());
                } else if v.security == "encrypted" {
                    sub.push("Encrypted: can't be played here".to_string());
                }
                if c.auto_hidden {
                    sub.push("Hidden because it stopped working. Show it to keep it".to_string());
                } else if v.health == "failing" {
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
                    format!("{} {}", v.number, v.name).trim(),
                    &sub.join(", "),
                    if v.radio { "radio" } else { "tv" },
                );
                r.insert("trailing".into(), json!(if v.enabled { "Shown" } else { "Hidden" }));
                if seen {
                    command(&mut r, CMD_CHECK_AGAIN, &v.id.to_string(), json!({}), "");
                } else {
                    command(&mut r, CMD_CHANNEL, &v.id.to_string(), json!({"enabled": !v.enabled}), "");
                }
                r
            })
            .collect()
    }
}

/// The row that opens a tuner's settings.
pub(crate) fn edit_row(t: &TunerView) -> Row {
    let mut r = row("edit", "Change its settings", "Its name, and how it is reached and connected.", "settings");
    r.insert("route".into(), json!(format!("/page/{PAGE_EDIT}?item={}&name={}", t.id, escape(&t.name))));
    r
}

/// The row that explains dish switches, for kinds of tuner that have them.
pub(crate) fn dish_help() -> Row {
    let mut r = row("dish", "Satellite dish with a switch, a shared cable or a motor?", "What to fill in, with examples.", "info");
    r.insert("route".into(), json!(format!("/page/{PAGE_DISH}")));
    r
}

/// A tuner's name and settings as controls. `now` is what they are, for a tuner that is there already; what it
/// lacks starts at the default. A password is never in it, only that there is one.
pub(crate) fn form(d: &Driver, name: &str, now: &BTreeMap<String, String>) -> Vec<Row> {
    let mut rows = Vec::new();
    // First, so that nothing typed is lost by going to read it.
    if d.fields.iter().any(|f| f.key == "dishSwitch") {
        rows.push(dish_help());
    }
    let mut r = row("name", "Name", "What you will call it", "settings");
    r.insert("control".into(), json!({ "type": "field", "name": "name", "value": name }));
    rows.push(r);
    for f in &d.fields {
        let mut r = row(&format!("f-{}", f.key), &f.label, &f.help, "settings");
        let value = now.get(&f.key).filter(|v| !v.is_empty()).unwrap_or(&f.default);
        let mut c = match f.kind.as_str() {
            "select" => {
                let label = |i: usize, o: &String| f.labels.get(i).unwrap_or(o).clone();
                let options: Vec<Value> = f.options.iter().enumerate().map(|(i, o)| json!({"value": o, "label": label(i, o)})).collect();
                json!({ "type": "select", "value": value, "options": options })
            }
            "toggle" => json!({ "type": "switch", "value": wittytuner_core::settings::on(value) }),
            "password" => json!({ "type": "secret", "hasValue": !value.is_empty() }),
            "textarea" => json!({ "type": "field", "value": value, "multiline": true }),
            _ => json!({ "type": "field", "value": value }),
        };
        c["name"] = json!(format!("options.{}", f.key));
        if !f.example.is_empty() {
            c["placeholder"] = json!(f.example);
        }
        if let Some(s) = &f.shown {
            c["showIf"] = json!({ "name": format!("options.{}", s.key), "equals": s.value, "not": s.not });
        }
        r.insert("control".into(), c);
        rows.push(r);
    }
    rows
}

/// A kind of tuner, opening the form that adds one.
fn driver_row(d: &Driver, setup: bool) -> Row {
    let mut r = row(&format!("driver-{}", d.id), &d.name, &d.description, "plug");
    let page = if setup { PAGE_SETUP_DETAILS } else { PAGE_ADD };
    r.insert("route".into(), json!(format!("/page/{page}?item={}&name={}", d.id, escape(&d.name))));
    r
}

/// Gives an SDUI source its rows.
pub async fn source(cx: Cx, name: &'static str, req: SourceRequest) -> Result<SourceAnswer, Problem> {
    if name == WATCH {
        // For everyone who may watch; to anyone else there is nothing in it.
        let rows = match crate::watch::allowed(&cx).await {
            true => app(Some(&cx))?.watch_rows(&param(&req, "q")),
            false => Vec::new(),
        };
        return Ok(page(&req, rows));
    }
    if name != HELP && !cx.person().is_some_and(|p| p.admin) {
        return Ok(SourceAnswer::default());
    }
    let a = app(Some(&cx))?;
    let refresh_sec = (name == TUNER).then(|| a.follow(param(&req, "tuner").parse().unwrap_or(0))).flatten();
    let rows = a.rows(name, &req).await;
    Ok(SourceAnswer { refresh_sec, ..page(&req, rows) })
}
