// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 WittyWilla and contributors

//! Catch-up: many IPTV sources keep what a channel showed for a few days, and play it back from an
//! address of its own. Playlists say how to build that address in one of a handful of ways that common
//! IPTV players made usual, and those are the ones read here. The address built is held to every rule a
//! live one is.

use std::collections::HashMap;
use std::sync::LazyLock;

use jiff::tz::TimeZone;
use jiff::{SignedDuration, Timestamp};
use regex::Regex;
use url::Url;

use crate::error::{Error, Result};
use crate::tuner::Channel;

/// `catchup` mode: the channel's `catchup_source` is the whole address.
pub const DEFAULT: &str = "default";
/// `catchup` mode: `catchup_source` goes on the end of the live address.
pub const APPEND: &str = "append";
/// `catchup` mode: the live address with `utc=` and `lutc=` added.
pub const SHIFT: &str = "shift";
/// `catchup` mode: a Flussonic-style server's own archive paths.
pub const FLUSSONIC: &str = "flussonic";
/// `catchup` mode: an Xtream-style panel's `/timeshift/` path.
pub const XC: &str = "xc";

/// Longer than any source keeps; a bigger number is a mistake.
pub const MAX_CATCHUP_DAYS: i64 = 365;

/// Longer than any programme, so a request for more is a mistake (seconds).
pub const MAX_ARCHIVE_SPAN: i64 = 24 * 3600;

/// A playlist's word for its catch-up kind, as one of ours, or "" when it's one nothing here can play.
pub fn catchup_mode(raw: &str) -> &'static str {
    match raw.trim().to_lowercase().as_str() {
        "default" => DEFAULT,
        "append" => APPEND,
        "shift" | "timeshift" => SHIFT,
        "flussonic" | "flussonic-hls" | "flussonic-ts" | "fs" => FLUSSONIC,
        "xc" => XC,
        _ => "",
    }
}

/// Reads a playlist entry's catch-up attributes, falling back on those of the #EXTM3U line, which some
/// playlists give once for every channel. A channel gets catch-up only when it's complete: a way of
/// asking, a number of days, and a template where the way needs one. Half of one would only fail later,
/// on a person pressing play. Returns (mode, days, source); mode is "" for none.
pub fn m3u_catchup(attrs: &HashMap<String, String>, header: &HashMap<String, String>) -> (String, i64, String) {
    let pick = |keys: &[&str]| -> String {
        for m in [attrs, header] {
            for k in keys {
                if let Some(v) = m.get(*k) {
                    let v = v.trim();
                    if !v.is_empty() {
                        return v.to_string();
                    }
                }
            }
        }
        String::new()
    };
    let raw = pick(&["catchup", "catchup-type"]);
    let mut days = pick(&["catchup-days", "timeshift"]).parse::<i64>().unwrap_or(0);
    let source = pick(&["catchup-source"]);
    let mut mode = catchup_mode(&raw);
    if raw.is_empty() && days > 0 {
        // Only a number of days: the old timeshift="7" form, which means shift unless a template says
        // otherwise.
        mode = if source.is_empty() { SHIFT } else { DEFAULT };
    }
    days = days.min(MAX_CATCHUP_DAYS);
    if mode.is_empty() || days <= 0 || ((mode == DEFAULT || mode == APPEND) && source.is_empty()) {
        return (String::new(), 0, String::new());
    }
    (mode.to_string(), days, source)
}

const NANOS: i128 = 1_000_000_000;

fn ts_secs(s: i64) -> Result<Timestamp> {
    Timestamp::from_second(s).map_err(|_| Error::msg("that time can't be read"))
}

fn diff_secs(a: Timestamp, b: Timestamp) -> i64 {
    ((a.as_nanosecond() - b.as_nanosecond()) / NANOS) as i64
}

fn plural(n: i64, one: &'static str, many: &'static str) -> &'static str {
    if n == 1 { one } else { many }
}

/// The time an archive request asks for, once it's known the source keeps it. No end means up to now, as
/// far as a day.
fn archive_span(ch: &Channel, now: Timestamp) -> Result<(Timestamp, Timestamp)> {
    if ch.catchup.is_empty() || ch.catchup_days <= 0 {
        return Err(Error::msg("this channel has no catch-up: its source keeps nothing it has shown"));
    }
    let start = ts_secs(ch.archive_start)?;
    if start > now {
        return Err(Error::msg("that hasn't been shown yet"));
    }
    let days = ch.catchup_days.min(MAX_CATCHUP_DAYS);
    if start.as_nanosecond() < now.as_nanosecond() - days as i128 * 24 * 3600 * NANOS {
        return Err(Error::msg(format!(
            "that's too long ago: this channel's source keeps the last {days} {}",
            plural(days, "day", "days")
        )));
    }
    // Up to now, or a day's worth when that's longer: no programme is.
    let mut end = now;
    if let Ok(day) = start.checked_add(SignedDuration::from_secs(MAX_ARCHIVE_SPAN))
        && day < end
    {
        end = day;
    }
    if ch.archive_end != 0 {
        end = ts_secs(ch.archive_end)?;
    }
    if end <= start {
        return Err(Error::msg("the archive request ends before it starts"));
    }
    if end.as_nanosecond() - start.as_nanosecond() > MAX_ARCHIVE_SPAN as i128 * NANOS {
        return Err(Error::msg("the archive request is longer than a day"));
    }
    Ok((start, end))
}

/// The address of what a channel showed from `archive_start` to `archive_end`, built the way its source
/// says. It refuses a channel with no catch-up, and a time the source no longer keeps or hasn't shown yet.
pub fn archive_url(ch: &Channel, now: Timestamp) -> Result<String> {
    let (start, end) = archive_span(ch, now)?;
    let t = Times { start, end, now };
    let live = ch.locator.as_str();
    match ch.catchup.as_str() {
        DEFAULT => template(live, &ch.catchup_source, &t),
        APPEND => {
            if ch.catchup_source.is_empty() {
                return Err(Error::msg("this channel's catch-up has no template"));
            }
            let mut tail = expand(&ch.catchup_source, &t)?;
            if tail.starts_with('?') && live.contains('?') {
                tail = format!("&{}", &tail[1..]);
            }
            Ok(format!("{live}{tail}"))
        }
        SHIFT => {
            let sep = if live.contains('?') { "&" } else { "?" };
            Ok(format!("{live}{sep}utc={}&lutc={}", t.start.as_second(), t.now.as_second()))
        }
        FLUSSONIC => {
            if !ch.catchup_source.is_empty() {
                return template(live, &ch.catchup_source, &t);
            }
            flussonic(live, &t)
        }
        XC => {
            if !ch.catchup_source.is_empty() {
                return template(live, &ch.catchup_source, &t);
            }
            xc(live, &t)
        }
        other => Err(Error::msg(format!("{other:?} catch-up isn't a kind this can play"))),
    }
}

struct Times {
    start: Timestamp,
    end: Timestamp,
    now: Timestamp,
}

impl Times {
    fn duration(&self) -> i64 {
        diff_secs(self.end, self.start)
    }
    fn offset(&self) -> i64 {
        diff_secs(self.now, self.start)
    }
}

/// Fills a template that is the whole address, or one relative to the live one.
fn template(live: &str, tmpl: &str, t: &Times) -> Result<String> {
    if tmpl.is_empty() {
        return Err(Error::msg("this channel's catch-up has no template"));
    }
    let addr = expand(tmpl, t)?;
    if !live.is_empty()
        && let Ok(base) = Url::parse(live)
        && let Ok(u) = base.join(&addr)
    {
        return Ok(u.to_string());
    }
    Ok(addr)
}

static TOKEN: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\$\{([^{}]*)\}|\{([^{}]*)\}").expect("a fixed pattern"));

/// Fills a template's placeholders, in both the {utc} and ${start} families. Times are in UTC. One it
/// doesn't know is refused rather than sent to the source as it is.
fn expand(tmpl: &str, t: &Times) -> Result<String> {
    let mut bad = String::new();
    let mut out = String::with_capacity(tmpl.len() + 32);
    let mut last = 0;
    for c in TOKEN.captures_iter(tmpl) {
        let whole = c.get(0).expect("group 0");
        out.push_str(&tmpl[last..whole.start()]);
        last = whole.end();
        let v = match c.get(1) {
            Some(n) => dollar_token(n.as_str(), t),
            None => brace_token(c.get(2).map_or("", |m| m.as_str()), t),
        };
        match v {
            Some(v) => out.push_str(&v),
            None => {
                if bad.is_empty() {
                    bad = whole.as_str().to_string();
                }
            }
        }
    }
    out.push_str(&tmpl[last..]);
    if !bad.is_empty() {
        return Err(Error::msg(format!("this channel's catch-up template has {bad}, which isn't known here")));
    }
    Ok(out)
}

fn dollar_token(name: &str, t: &Times) -> Option<String> {
    Some(match name {
        "start" => t.start.as_second().to_string(),
        "end" => t.end.as_second().to_string(),
        "now" | "timestamp" => t.now.as_second().to_string(),
        "duration" => t.duration().to_string(),
        "offset" => t.offset().to_string(),
        _ => {
            if let Some(f) = name.strip_prefix("(b)") {
                return Some(replace_words(&LONG, f, t.start));
            }
            if let Some(f) = name.strip_prefix("(e)") {
                return Some(replace_words(&LONG, f, t.end));
            }
            return None;
        }
    })
}

fn brace_token(name: &str, t: &Times) -> Option<String> {
    let (name, arg) = match name.split_once(':') {
        Some((n, a)) => (n, Some(a)),
        None => (name, None),
    };
    let stamp = |at: Timestamp| match arg {
        Some(a) => replace_words(&SHORT, a, at),
        None => at.as_second().to_string(),
    };
    match name {
        "utc" | "start" => return Some(stamp(t.start)),
        "utcend" | "end" => return Some(stamp(t.end)),
        "lutc" | "now" | "timestamp" => return Some(stamp(t.now)),
        "duration" | "offset" => {
            let mut secs = if name == "offset" { t.offset() } else { t.duration() };
            if let Some(a) = arg {
                let div: i64 = a.parse().ok().filter(|d| *d > 0)?;
                secs /= div;
            }
            return Some(secs.to_string());
        }
        _ => {}
    }
    if arg.is_some() {
        return None;
    }
    SHORT.iter().find(|(w, _)| *w == name).map(|(_, f)| format_part(*f, t.start))
}

/// The parts of a date format: the word, and what it writes.
type Words = [(&'static str, Part); 6];

#[derive(Clone, Copy)]
enum Part {
    Year,
    Month,
    Day,
    Hour,
    Minute,
    Second,
}

const LONG: Words = [
    ("yyyy", Part::Year),
    ("MM", Part::Month),
    ("dd", Part::Day),
    ("HH", Part::Hour),
    ("mm", Part::Minute),
    ("ss", Part::Second),
];
const SHORT: Words = [("Y", Part::Year), ("m", Part::Month), ("d", Part::Day), ("H", Part::Hour), ("M", Part::Minute), ("S", Part::Second)];

fn format_part(p: Part, t: Timestamp) -> String {
    let z = TimeZone::UTC.to_datetime(t);
    match p {
        Part::Year => format!("{:04}", z.year()),
        Part::Month => format!("{:02}", z.month()),
        Part::Day => format!("{:02}", z.day()),
        Part::Hour => format!("{:02}", z.hour()),
        Part::Minute => format!("{:02}", z.minute()),
        Part::Second => format!("{:02}", z.second()),
    }
}

/// Writes `t` into a format, leaving whatever isn't one of its words as it is.
fn replace_words(words: &Words, format: &str, t: Timestamp) -> String {
    let mut b = String::new();
    let mut rest = format;
    'outer: while !rest.is_empty() {
        for (w, p) in words {
            if let Some(r) = rest.strip_prefix(w) {
                b.push_str(&format_part(*p, t));
                rest = r;
                continue 'outer;
            }
        }
        let c = rest.chars().next().expect("not empty");
        b.push(c);
        rest = &rest[c.len_utf8()..];
    }
    b
}

fn cant_follow() -> Error {
    Error::msg("this channel's address isn't one Flussonic catch-up can follow")
}

/// Turns a Flussonic live address into its archive: .../index.m3u8 becomes .../archive-START-DURATION.m3u8,
/// .../NAME.m3u8 becomes .../NAME-START-DURATION.m3u8, and .../mpegts or .../NAME.ts becomes
/// .../timeshift_abs-START.ts. A token in the query stays.
fn flussonic(live: &str, t: &Times) -> Result<String> {
    let mut u = Url::parse(live).map_err(|_| cant_follow())?;
    if u.host_str().is_none_or(str::is_empty) {
        return Err(cant_follow());
    }
    let p = u.path().to_string();
    let slash = match p.rfind('/') {
        Some(s) if s > 0 => s,
        _ => return Err(cant_follow()),
    };
    let (dir, file) = (&p[..slash], &p[slash + 1..]);
    let (start, dur) = (t.start.as_second(), t.duration());
    let file = if file == "mpegts" || file.ends_with(".ts") {
        format!("timeshift_abs-{start}.ts")
    } else if let Some(name) = file.strip_suffix(".m3u8") {
        let name = if name == "index" || name.is_empty() { "archive" } else { name };
        format!("{name}-{start}-{dur}.m3u8")
    } else {
        return Err(cant_follow());
    };
    u.set_path(&format!("{dir}/{file}"));
    Ok(u.to_string())
}

fn not_xc() -> Error {
    Error::msg("this channel's address isn't an Xtream Codes one")
}

/// Turns an Xtream-style live address, .../live/USER/PASS/ID.ext or .../USER/PASS/ID, into its archive:
/// .../timeshift/USER/PASS/MINUTES/YYYY-MM-DD:HH-MM/ID.ext, which is .ts unless the live one was HLS.
/// Minutes are rounded up so the end isn't cut off.
fn xc(live: &str, t: &Times) -> Result<String> {
    let mut u = Url::parse(live).map_err(|_| not_xc())?;
    if u.host_str().is_none_or(str::is_empty) {
        return Err(not_xc());
    }
    let path = u.path().strip_prefix('/').unwrap_or(u.path()).to_string();
    let mut parts: Vec<&str> = path.split('/').collect();
    if parts.len() == 4 && parts[0] == "live" {
        parts.remove(0);
    }
    if parts.len() != 3 || parts.iter().any(|p| p.is_empty()) {
        return Err(not_xc());
    }
    let (user, pass, file) = (parts[0], parts[1], parts[2]);
    let (id, ext) = file.split_once('.').unwrap_or((file, ""));
    if id.is_empty() {
        return Err(not_xc());
    }
    let ext = if ext == "m3u8" { "m3u8" } else { "ts" };
    let minutes = (t.duration() + 59) / 60;
    let z = TimeZone::UTC.to_datetime(t.start);
    let p = format!(
        "/timeshift/{user}/{pass}/{minutes}/{:04}-{:02}-{:02}:{:02}-{:02}/{id}.{ext}",
        z.year(),
        z.month(),
        z.day(),
        z.hour(),
        z.minute()
    );
    u.set_path(&p);
    Ok(u.to_string())
}

#[cfg(test)]
#[path = "catchup_tests.rs"]
mod tests;
