// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 WittyWilla and contributors

//! `tv.tuner` v1, which this module provides to WittyTV: the channels, opening one within its tuner's
//! limit, releasing it, looking at it again, what the host's guard saw, and how busy each source is.
//! The contract is `features/tv.tuner.json`; the answers here are checked against it in the tests.

use crate::routes::app;
use serde::Deserialize;
use serde_json::{Value, json};
use witty::{Cx, Problem};

/// The feature's name.
pub const NAME: &str = "tv.tuner";

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
struct OpenReq {
    channel: i64,
    archive_start: i64,
    archive_end: i64,
    /// A list of channel ids to try in turn, or `true` for "WittyTV has none to name".
    backups: Value,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct SlotReq {
    slot: String,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct NoteReq {
    channel: i64,
    encrypted: String,
    clear: bool,
}

fn bad(e: serde_json::Error) -> Problem {
    Problem::new(400, "bad-request", "That request isn't understood", e.to_string())
}

/// `channels`
pub async fn channels(cx: Cx, _q: Value) -> Result<Value, Problem> {
    Ok(json!({ "channels": app(Some(&cx))?.all_channels() }))
}

/// `open`
pub async fn open(cx: Cx, q: Value) -> Result<Value, Problem> {
    let r: OpenReq = serde_json::from_value(q).map_err(bad)?;
    if r.channel < 1 {
        return Err(Problem::new(400, "bad-request", "That request isn't understood", "a channel is needed"));
    }
    let backups: Vec<i64> = r.backups.as_array().map(|a| a.iter().filter_map(Value::as_i64).collect()).unwrap_or_default();
    let ans = app(Some(&cx))?.open(r.channel, r.archive_start, r.archive_end, &backups).await?;
    Ok(serde_json::to_value(ans).unwrap_or_default())
}

/// `release`
pub async fn release(cx: Cx, q: Value) -> Result<Value, Problem> {
    let r: SlotReq = serde_json::from_value(q).map_err(bad)?;
    app(Some(&cx))?.release(&r.slot);
    Ok(json!({"ok": true}))
}

/// `recheck`
pub async fn recheck(cx: Cx, q: Value) -> Result<Value, Problem> {
    let r: SlotReq = serde_json::from_value(q).map_err(bad)?;
    let (why, next) = app(Some(&cx))?.recheck(&r.slot).await?;
    Ok(json!({"why": why, "next": next}))
}

/// `note`
pub async fn note(cx: Cx, q: Value) -> Result<Value, Problem> {
    let r: NoteReq = serde_json::from_value(q).map_err(bad)?;
    app(Some(&cx))?.note(r.channel, &r.encrypted, r.clear);
    Ok(json!({"ok": true}))
}

/// `status`
pub async fn status(cx: Cx, _q: Value) -> Result<Value, Problem> {
    Ok(json!({ "sources": app(Some(&cx))?.status() }))
}
