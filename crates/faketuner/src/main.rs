// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 WittyWilla and contributors

//! A tuner module for tests, which is never packaged: a release builds only the `wittytuner` program. Its
//! folder is `module/`. Its channels say how they behave when they are opened:
//!
//! 1 plays, 2 is scrambled, 3 answers a route that must be refused, 4 turns out to be encrypted when it is
//! looked at again, 5 is busy, 6 is encrypted, 7 plays one stream at a time until it is let go. Anything else
//! isn't there. Two broken channels are listed beside them, and a third, which breaks the contract, when the
//! setting `breakContract` is on.

use serde_json::{Value, json};
use std::{
    collections::HashMap,
    sync::{LazyLock, Mutex, MutexGuard, PoisonError},
};
use witty::{
    Cx, Module, Problem,
    web::{Body, Path, Response, Router, get, header},
};
use wittytuner_core::mpegts::{PACKET_SIZE, crc32};

#[cfg(test)]
mod tests;

/// The feature it gives.
const FEATURE: &str = "tv.tuner";
/// How many packets a stream has.
const PACKETS: usize = 2000;
/// The PIDs of the one programme's PMT and picture.
const PMT: u16 = 0x100;
const PICTURE: u16 = 0x101;

/// The slots that are open, and their channels.
#[derive(Default)]
struct Tuner {
    slots: HashMap<String, i64>,
    serial: u64,
}

static TUNER: LazyLock<Mutex<Tuner>> = LazyLock::new(Mutex::default);

fn tuner() -> MutexGuard<'static, Tuner> {
    TUNER.lock().unwrap_or_else(PoisonError::into_inner)
}

fn not_found() -> Problem {
    Problem::new(404, "not-found", "Not found", "")
}

fn busy() -> Problem {
    Problem::new(503, "busy", "Every tuner is in use", "all of this device's tuners are in use")
}

/// One channel, with what every channel needs.
fn channel(id: i64, name: &str) -> Value {
    json!({
        "id": id, "tunerId": 1, "tunerName": "Box", "driver": "network", "sourceId": "1",
        "number": id.to_string(), "name": name, "security": "unknown", "enabled": true,
    })
}

/// The seven channels, then the broken ones.
fn channels(break_contract: bool) -> Value {
    let names = ["Clear", "Scrambled", "Wrong route", "Encrypted later", "Busy", "Encrypted", "One at a time"];
    let mut all: Vec<Value> = names.iter().zip(1..).map(|(n, id)| channel(id, n)).collect();
    all[0]["logoUrl"] = "https://logos.test/1.png".into();
    // What the contract lets through and nobody should believe: a name without end, and logos that aren't
    // on the web.
    let mut long = channel(8, &"n".repeat(5000));
    long["logoUrl"] = "file:///etc/passwd".into();
    let mut empty = channel(9, "");
    empty["logoUrl"] = "javascript:alert(1)".into();
    all.extend([long, empty]);
    if break_contract {
        all.push(channel(0, "No id"));
    }
    json!({ "channels": all })
}

/// Opens a channel the way its number says.
fn open(t: &mut Tuner, id: i64) -> Result<Value, Problem> {
    match id {
        1..=4 | 7 => {}
        5 => return Err(busy()),
        6 => return Err(Problem::new(403, "encrypted", "Encrypted: can't be played here", "its playlist uses DRM")),
        _ => return Err(not_found()),
    }
    if id == 7 && t.slots.values().any(|c| *c == 7) {
        return Err(busy());
    }
    t.serial += 1;
    let slot = format!("f{}", t.serial);
    t.slots.insert(slot.clone(), id);
    let route = if id == 3 { "/stream/../../../etc/passwd".to_owned() } else { format!("/stream/{slot}") };
    let mut a = json!({ "slot": slot, "channel": id, "route": route, "home": true });
    match id {
        3 => a["verified"] = true.into(),
        4 => a["recheck"] = true.into(),
        _ => {}
    }
    Ok(a)
}

/// One packet. `section` starts one; the rest is filled up.
fn packet(pid: u16, count: usize, scrambled: bool, section: Option<&[u8]>) -> [u8; PACKET_SIZE] {
    let mut p = [0xff_u8; PACKET_SIZE];
    p[0] = 0x47;
    p[1] = (pid >> 8) as u8 & 0x1f;
    p[2] = pid as u8;
    p[3] = 0x10 | (count & 0x0f) as u8;
    if scrambled {
        p[3] |= 0x80;
    }
    if let Some(s) = section {
        p[1] |= 0x40;
        p[4] = 0;
        p[5..5 + s.len()].copy_from_slice(s);
    }
    p
}

/// A table with its length and checksum.
fn table(id: u8, number: u16, body: &[u8]) -> Vec<u8> {
    let len = body.len() + 9;
    let mut s = vec![id, 0xb0 | (len >> 8) as u8, len as u8, (number >> 8) as u8, number as u8, 0xc1, 0, 0];
    s.extend_from_slice(body);
    let sum = crc32(&s);
    s.extend_from_slice(&sum.to_be_bytes());
    s
}

/// A made-up transport stream of one programme. A scrambled one keeps its tables clear, as broadcasts do.
fn stream(scrambled: bool) -> Vec<u8> {
    let pat = table(0, 1, &[0, 1, 0xe0 | (PMT >> 8) as u8, PMT as u8]);
    let (hi, lo) = (0xe0 | (PICTURE >> 8) as u8, PICTURE as u8);
    let pmt = table(2, 1, &[hi, lo, 0xf0, 0, 0x1b, hi, lo, 0xf0, 0]);
    let (mut out, mut pictures) = (Vec::with_capacity(PACKETS * PACKET_SIZE), 0);
    for i in 0..PACKETS {
        match i % 100 {
            0 => out.extend(packet(0, i / 100, false, Some(&pat))),
            1 => out.extend(packet(PMT, i / 100, false, Some(&pmt))),
            _ => {
                out.extend(packet(PICTURE, pictures, scrambled, None));
                pictures += 1;
            }
        }
    }
    out
}

/// The body of an open slot's stream.
fn body(t: &Tuner, slot: &str) -> Result<Vec<u8>, Problem> {
    t.slots.get(slot).map(|c| stream(*c == 2)).ok_or_else(not_found)
}

async fn stream_route(Path(slot): Path<String>) -> Result<Response, Problem> {
    let mut r = Response::new(Body::from(body(&tuner(), &slot)?));
    r.headers_mut().insert(header::CONTENT_TYPE, header::HeaderValue::from_static("video/mp2t"));
    Ok(r)
}

/// The module: what `main` runs, and what the host test runs as its child.
fn module() -> Module {
    let ok = || Ok::<_, Problem>(json!({ "ok": true }));
    Module::new()
        .routes(Router::new().route("/stream/{slot}", get(stream_route)))
        .feature(FEATURE, "channels", |cx: Cx, _| async move {
            let s = cx.host_as_module().get_settings().await?;
            Ok::<_, Problem>(channels(s.values.get("breakContract").and_then(Value::as_bool).unwrap_or(false)))
        })
        .feature(FEATURE, "open", |_, q: Value| async move { open(&mut tuner(), q["channel"].as_i64().unwrap_or(0)) })
        .feature(FEATURE, "release", move |_, q: Value| async move {
            tuner().slots.remove(q["slot"].as_str().unwrap_or(""));
            ok()
        })
        .feature(FEATURE, "recheck", |_, q: Value| async move {
            match tuner().slots.get(q["slot"].as_str().unwrap_or("")) {
                Some(4) => Ok(json!({ "why": "its HLS playlist uses DRM", "next": 1 })),
                Some(_) => Ok(json!({ "why": "", "next": 0 })),
                None => Err(not_found()),
            }
        })
        .feature(FEATURE, "note", move |_, _| async move { ok() })
        .feature(FEATURE, "status", |_, _| async move {
            let n = tuner().slots.len();
            Ok::<_, Problem>(json!({ "sources": [{ "sourceId": "1", "name": "Box", "tuners": 8, "inUse": n }] }))
        })
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> std::process::ExitCode {
    module().run().await
}
