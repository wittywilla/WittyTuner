// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 WittyWilla and contributors

//! The page commands (`wittytuner:<name>`, module API `uiCommand`): what the buttons of the tuner pages and the
//! setup do. Each one is for an administrator and answers 200 with an SDUI Answer: `{"refresh": true}` when
//! there is nothing more to say, and `errors` (by control name) when a form's field can't be kept.

use crate::{fail::Fail, manager::Manager, routes};
use serde_json::{Value, json};
use std::{collections::BTreeMap, sync::Arc};
use witty::{
    Cx, Problem,
    module::{CommandAnswer, CommandRequest},
};

/// The names a page's commands have, as the module registers them.
pub const NAMES: [&str; 14] = [
    "found.add",
    "tuner.add",
    "tuner.showAll",
    "tuner.test",
    "tuner.remove",
    "tuner.refresh",
    "tuner.scan",
    "tuner.health",
    "channel.enabled",
    "channel.guide",
    "guide.add",
    "guide.remove",
    "guide.refresh",
    "guide.automatch",
];

/// The Answer for an object: what an app is told.
pub(crate) fn answer(v: Value) -> CommandAnswer {
    match v {
        Value::Object(m) => m.into_iter().collect(),
        _ => CommandAnswer::new(),
    }
}

/// Ask for the page again, with a short note.
pub(crate) fn refresh(message: &str) -> CommandAnswer {
    let mut a = json!({"refresh": true});
    if !message.is_empty() {
        a["message"] = json!(message);
        a["tone"] = json!("success");
    }
    answer(a)
}

/// A form's wrong field: 200, and the form stays open.
pub(crate) fn errors(field: &str, message: &str) -> CommandAnswer {
    answer(json!({"errors": {field: message}}))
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

async fn changed(a: &Arc<Manager>) {
    a.host.channels_changed().await;
}

/// Runs one command, named without the module's prefix.
pub async fn run(cx: Cx, name: &'static str, q: CommandRequest) -> Result<CommandAnswer, Problem> {
    routes::admin(&cx)?;
    let a = routes::app(Some(&cx))?;
    match name {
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
                Ok(_) => Ok(answer(json!({"refresh": true, "close": true, "message": "Tuner added", "tone": "success"}))),
                // A form says what was wrong and what might help, as the check does, not only that it failed.
                Err(f @ Fail::Bad(_)) if !tuner_name.trim().is_empty() => {
                    let p = crate::check::check_problem(&driver, &f, true);
                    let said = if p.hint.is_empty() { p.message } else { format!("{} {}", p.message, p.hint) };
                    Ok(errors("name", &said))
                }
                Err(f) => Err(f.into()),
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
        "channel.enabled" => {
            a.set_enabled(&[id(&q)?], flag(&q, "enabled"));
            changed(&a).await;
            Ok(refresh(""))
        }
        "channel.guide" => {
            a.set_match(id(&q)?, &text(&q, "epg"))?;
            changed(&a).await;
            Ok(refresh(""))
        }
        "guide.add" => match a.add_guide(&text(&q, "name"), &text(&q, "place")) {
            Ok(_) => Ok(answer(json!({"refresh": true, "close": true, "message": "Guide source added", "tone": "success"}))),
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
