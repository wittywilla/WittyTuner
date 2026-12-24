// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 WittyWilla and contributors

//! The page commands (`wittytuner:<name>`, module API `uiCommand`): what the buttons of the tuner pages and the
//! setup do. Each one is for an administrator and answers 200 with a typed SDUI `Answer`: `Answer::refresh()` when
//! there is nothing more to say, and `errors` (by control name) when a form's field can't be kept.

use crate::{fail::Fail, manager::Manager, routes};
use serde_json::Value;
use std::{collections::BTreeMap, sync::Arc};
use witty::{Answer, Cx, Problem, module::CommandRequest};

/// The names a page's commands have, as the module registers them.
pub const NAMES: [&str; 18] = [
    "found.add",
    "capture.add",
    "tuner.add",
    "tuner.update",
    "tuner.showAll",
    "tuner.test",
    "tuner.remove",
    "tuner.refresh",
    "tuner.scan",
    "tuner.health",
    "tuner.healthStop",
    "channel.enabled",
    "channel.checkAgain",
    "channel.guide",
    "guide.add",
    "guide.remove",
    "guide.refresh",
    "guide.automatch",
];

/// Ask for the page again, with a short note.
pub(crate) fn refresh(message: &str) -> Answer {
    let a = Answer::refresh();
    if message.is_empty() { a } else { a.with_message(message, "success") }
}

/// The layer it came from closes, the page is asked for again, and a note says what was done.
fn done_and_close(message: &str) -> Answer {
    Answer::refresh().with_close().with_message(message, "success")
}

/// A form's wrong field: 200, and the form stays open.
pub(crate) fn errors(field: &str, message: &str) -> Answer {
    Answer::errors([(field, message)])
}

/// The item as an id.
fn id(q: &CommandRequest) -> Result<i64, Problem> {
    q.item.as_deref().and_then(|i| i.trim().parse().ok()).ok_or_else(|| Problem::mismatch("the command needs the item's ID"))
}

fn text(q: &CommandRequest, key: &str) -> String {
    q.params.get(key).and_then(Value::as_str).unwrap_or_default().to_owned()
}

fn flag(q: &CommandRequest, key: &str) -> bool {
    q.params.get(key).and_then(Value::as_bool).unwrap_or(false)
}

/// The tuner's settings: `options` as an object, or `options.<key>` one by one.
pub(crate) fn options(q: &CommandRequest) -> BTreeMap<String, String> {
    let show = |v: &Value| v.as_str().map_or_else(|| v.to_string(), str::to_owned);
    let mut o: BTreeMap<String, String> = BTreeMap::new();
    if let Some(m) = q.params.get("options").and_then(Value::as_object) {
        o.extend(m.iter().map(|(k, v)| (k.clone(), show(v))));
    }
    for (k, v) in &q.params {
        if let Some(key) = k.strip_prefix("options.") {
            o.insert(key.to_owned(), show(v));
        }
    }
    o
}

/// What was wrong with a tuner's form and what might help, as the check says it, so the form stays open.
fn wrong(driver: &str, name: &str, f: Fail) -> Result<Answer, Problem> {
    if !matches!(f, Fail::Bad(_)) || name.trim().is_empty() {
        return Err(f.into());
    }
    let p = crate::check::check_problem(driver, &f, true);
    let said = if p.hint.is_empty() { p.message } else { format!("{} {}", p.message, p.hint) };
    Ok(errors("name", &said))
}

async fn changed(a: &Arc<Manager>) {
    a.host.channels_changed().await;
}

/// Runs one command, named without the module's prefix.
pub async fn run(cx: Cx, name: &'static str, q: CommandRequest) -> Result<Answer, Problem> {
    routes::admin(&cx)?;
    let a = routes::app(Some(&cx))?;
    match name {
        "capture.add" => {
            a.add_capture(q.item.as_deref().unwrap_or_default()).await?;
            Ok(refresh("Capture device added"))
        }
        "found.add" => {
            a.add_found(q.item.as_deref().unwrap_or_default()).await?;
            Ok(refresh("Tuner added"))
        }
        "tuner.add" => {
            let driver = q.item.clone().unwrap_or_default();
            let tuner_name = text(&q, "name");
            let enabled = q.params.get("enabled").and_then(Value::as_bool).unwrap_or(true);
            let max = q.params.get("maxStreams").and_then(Value::as_i64).unwrap_or(0);
            match a.create(&driver, &tuner_name, options(&q), enabled, max).await {
                Ok(_) => Ok(done_and_close("Tuner added")),
                Err(f) => wrong(&driver, &tuner_name, f),
            }
        }
        "tuner.update" => {
            let tuner = id(&q)?;
            let cur = a.tuner_rec(tuner)?;
            let name = text(&q, "name");
            // What the form doesn't show it doesn't send, and that stays as it was.
            let mut o = cur.options.clone();
            o.extend(options(&q));
            let enabled = q.params.get("enabled").and_then(Value::as_bool);
            // A form's number comes as text; left empty, the device's own limit is used.
            let max = q.params.get("maxStreams").and_then(|v| match v {
                Value::String(s) if s.trim().is_empty() => Some(0),
                Value::String(s) => s.trim().parse().ok(),
                v => v.as_i64(),
            });
            if q.params.contains_key("maxStreams") && !max.is_some_and(|m| (0..=64).contains(&m)) {
                return Ok(errors("maxStreams", "A number from 0 to 64. 0 uses the device's own limit."));
            }
            match a.update(tuner, Some(&name), Some(o), enabled, max).await {
                Ok(_) => Ok(done_and_close("Settings saved")),
                Err(f) => wrong(&cur.driver, &cur.name, f),
            }
        }
        "tuner.showAll" => {
            a.set_all_enabled(id(&q)?, flag(&q, "enabled"))?;
            changed(&a).await;
            Ok(refresh(""))
        }
        "tuner.test" => {
            let tuner = id(&q)?;
            let channel = q.params.get("channel").and_then(Value::as_i64).unwrap_or(0);
            let r = a.test_channel(tuner, channel).await?;
            crate::manager::lock(&a.tries).insert(tuner, r);
            Ok(refresh(""))
        }
        "tuner.remove" => {
            a.delete(id(&q)?).await?;
            Ok(refresh(""))
        }
        "tuner.refresh" => {
            a.refresh(id(&q)?).await?;
            Ok(refresh(""))
        }
        "tuner.scan" => {
            a.start_scan(id(&q)?, &text(&q, "source")).await?;
            Ok(refresh(""))
        }
        "tuner.health" => {
            a.start_health(id(&q)?)?;
            Ok(refresh(""))
        }
        "tuner.healthStop" => {
            a.stop_health(id(&q)?);
            Ok(refresh(""))
        }
        "channel.enabled" => {
            a.set_enabled(&[id(&q)?], flag(&q, "enabled"));
            changed(&a).await;
            Ok(refresh(""))
        }
        "channel.checkAgain" => {
            let channel = id(&q)?;
            a.forget_encrypted(channel);
            let said = match a.check_channel(channel).await {
                Ok(()) => "It plays now".to_owned(),
                Err(f) => crate::check::sentence(&f.words()),
            };
            changed(&a).await;
            Ok(refresh(&said))
        }
        "channel.guide" => {
            a.set_match(id(&q)?, &text(&q, "epg"))?;
            changed(&a).await;
            Ok(refresh(""))
        }
        "guide.add" => match a.add_guide(&text(&q, "name"), &text(&q, "place")) {
            Ok(_) => Ok(done_and_close("Guide source added")),
            Err(Fail::Bad(m)) => Ok(errors("place", &m)),
            Err(f) => Err(f.into()),
        },
        "guide.remove" => {
            a.delete_guide(id(&q)?).await?;
            Ok(refresh(""))
        }
        "guide.refresh" => {
            a.fetch_guide(id(&q)?).await?;
            Ok(refresh(""))
        }
        "guide.automatch" => {
            a.auto_match().await?;
            Ok(refresh(""))
        }
        other => Err(Problem::not_answered(&format!("the command {other}"))),
    }
}
