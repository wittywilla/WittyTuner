// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 WittyWilla and contributors

//! Reads XMLTV guide files as they stream by, so a very large guide needs very little memory.

use std::io::{BufRead, BufReader, Read};

use jiff::Timestamp;
use quick_xml::Reader;
use quick_xml::events::{BytesStart, Event};

use crate::error::{Error, Result};

/// A `<channel>` element.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Channel {
    /// The guide's id for the channel.
    pub id: String,
    /// Its display names.
    pub names: Vec<String>,
    /// The address of its icon.
    pub icon: String,
}

/// A `<programme>` element.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Programme {
    /// The channel's guide id.
    pub channel: String,
    /// When it starts.
    pub start: Timestamp,
    /// When it ends; `None` when the guide leaves it out (the next programme's start ends it).
    pub stop: Option<Timestamp>,
    /// Its title.
    pub title: String,
    /// Its sub-title (the episode's name).
    pub sub: String,
    /// Its description.
    pub desc: String,
    /// Its first category.
    pub category: String,
    /// Its first rating.
    pub rating: String,
    /// The season number, counted from 1.
    pub season: Option<i64>,
    /// The episode number, counted from 1.
    pub episode: Option<i64>,
    /// The year it was made (0 when not given).
    pub year: i32,
}

/// Bounds what [`parse`] will read, even from a compressed file.
pub const MAX_BYTES: u64 = 1 << 30;

/// An element, kept only as far down as a channel or programme needs.
#[derive(Default)]
struct Node {
    name: String,
    attrs: Vec<(String, String)>,
    text: String,
    kids: Vec<Node>,
}

impl Node {
    fn attr(&self, k: &str) -> &str {
        self.attrs.iter().find(|(n, _)| n == k).map_or("", |(_, v)| v.as_str())
    }
    fn texts(&self, name: &str) -> impl Iterator<Item = &str> {
        let name = name.to_string();
        self.kids.iter().filter(move |k| k.name == name).map(|k| k.text.as_str())
    }
}

/// Reads a guide, gzipped or not, calling back for each element. A callback returning `false` stops the
/// read (pass `&mut |_| true` for one you don't care about). Unknown elements are ignored; one bad
/// programme does not end the read.
pub fn parse<R: Read>(r: R, on_channel: &mut dyn FnMut(Channel) -> bool, on_programme: &mut dyn FnMut(Programme) -> bool) -> Result<()> {
    parse_limited(r, MAX_BYTES, on_channel, on_programme)
}

/// [`parse`] with a different limit on the bytes read (after decompression).
pub fn parse_limited<R: Read>(
    r: R,
    limit: u64,
    on_channel: &mut dyn FnMut(Channel) -> bool,
    on_programme: &mut dyn FnMut(Programme) -> bool,
) -> Result<()> {
    let mut br = BufReader::new(r);
    let gz = br.fill_buf().map(|m| m.len() >= 2 && m[0] == 0x1f && m[1] == 0x8b).unwrap_or(false);
    if gz {
        run(BufReader::new(flate2::bufread::MultiGzDecoder::new(br).take(limit)), on_channel, on_programme)
    } else {
        run(BufReader::new(br.take(limit)), on_channel, on_programme)
    }
}

/// Counts the lines read, so an error can say where it is.
struct Lines<R> {
    inner: R,
    line: u64,
}

impl<R: BufRead> std::io::Read for Lines<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let n = self.fill_buf()?.len().min(buf.len());
        buf[..n].copy_from_slice(&self.inner.fill_buf()?[..n]);
        self.consume(n);
        Ok(n)
    }
}

impl<R: BufRead> BufRead for Lines<R> {
    fn fill_buf(&mut self) -> std::io::Result<&[u8]> {
        self.inner.fill_buf()
    }
    fn consume(&mut self, amt: usize) {
        if let Ok(b) = self.inner.fill_buf() {
            self.line += b[..amt.min(b.len())].iter().filter(|c| **c == b'\n').count() as u64;
        }
        self.inner.consume(amt);
    }
}

fn syntax(e: impl std::fmt::Display) -> Error {
    Error::msg(format!("XML syntax error: {e}"))
}

fn run<R: BufRead>(src: R, on_channel: &mut dyn FnMut(Channel) -> bool, on_programme: &mut dyn FnMut(Programme) -> bool) -> Result<()> {
    let mut rd = Reader::from_reader(Lines { inner: src, line: 1 });
    let cfg = rd.config_mut();
    // The decoder is not strict: a stray end tag or a bare ampersand is not the end of a guide.
    cfg.check_end_names = false;
    cfg.allow_unmatched_ends = true;
    cfg.allow_dangling_amp = true;
    let mut buf = Vec::new();
    loop {
        buf.clear();
        let ev = match rd.read_event_into(&mut buf) {
            Ok(ev) => ev,
            Err(e) => return Err(syntax(format!("line {}: {e}", rd.get_ref().line))),
        };
        let (start, empty) = match &ev {
            Event::Eof => return Ok(()),
            Event::Start(s) => (s, false),
            Event::Empty(s) => (s, true),
            _ => continue,
        };
        let name = local(start);
        if name != "channel" && name != "programme" {
            continue;
        }
        let node = read_node(&mut rd, start, empty)?;
        if name == "channel" {
            let c = channel(&node);
            if c.id.is_empty() {
                continue;
            }
            if !on_channel(c) {
                return Ok(());
            }
        } else if let Some(p) = convert(&node)
            && !on_programme(p)
        {
            return Ok(());
        }
    }
}

fn local(s: &BytesStart<'_>) -> String {
    s.local_name().as_ref().to_string()
}

fn node_of(s: &BytesStart<'_>) -> Node {
    let attrs = s.html_attributes().flatten().map(|a| (a.key.local_name().as_ref().to_string(), unescape(&a.value))).collect();
    Node { name: local(s), attrs, ..Default::default() }
}

/// How deep a channel or programme matters: programme > rating > value.
const KEEP_DEPTH: usize = 3;
/// How deeply a guide may nest before it is given up on.
const MAX_DEPTH: usize = 64;

fn read_node<R: BufRead>(rd: &mut Reader<Lines<R>>, first: &BytesStart<'_>, empty: bool) -> Result<Node> {
    let root = node_of(first);
    if empty {
        return Ok(root);
    }
    // Every open element's name, and a node for each of the first `KEEP_DEPTH`. An end tag closes back to
    // the element it names, so a tag left open doesn't swallow the programmes after it.
    let mut open = vec![root.name.clone()];
    let mut stack = vec![root];
    let mut buf = Vec::new();
    loop {
        buf.clear();
        let kept = open.len() <= KEEP_DEPTH;
        let ev = match rd.read_event_into(&mut buf) {
            Ok(ev) => ev,
            Err(e) => return Err(syntax(format!("line {}: {e}", rd.get_ref().line))),
        };
        match ev {
            Event::Start(s) => {
                if open.len() >= MAX_DEPTH {
                    return Err(syntax("elements nested too deeply"));
                }
                if open.len() < KEEP_DEPTH {
                    stack.push(node_of(&s));
                }
                open.push(local(&s));
            }
            Event::Empty(s) if open.len() < KEEP_DEPTH => {
                let n = node_of(&s);
                if let Some(p) = stack.last_mut() {
                    p.kids.push(n);
                }
            }
            Event::End(e) => {
                let name = e.local_name().as_ref().to_string();
                // An end tag naming nothing that is open is left alone.
                let Some(at) = open.iter().rposition(|n| *n == name) else { continue };
                open.truncate(at);
                while stack.len() > at {
                    let Some(n) = stack.pop() else { break };
                    match stack.last_mut() {
                        Some(p) => p.kids.push(n),
                        None => return Ok(n),
                    }
                }
            }
            Event::Text(t) if kept => {
                if let Some(n) = stack.last_mut() {
                    n.text.push_str(&t);
                }
            }
            Event::CData(t) if kept => {
                if let Some(n) = stack.last_mut() {
                    n.text.push_str(&t);
                }
            }
            Event::GeneralRef(r) if kept => {
                if let Some(n) = stack.last_mut() {
                    push_entity(&mut n.text, &r);
                }
            }
            Event::Eof => return Err(syntax(format!("line {}: unexpected EOF", rd.get_ref().line))),
            _ => {}
        }
    }
}

/// A named or numbered character, or the reference as written when it names none.
pub(crate) fn push_entity(text: &mut String, name: &str) {
    match entity(name) {
        Some(c) => text.push(c),
        None => {
            text.push('&');
            text.push_str(name);
            text.push(';');
        }
    }
}

fn channel(n: &Node) -> Channel {
    let mut icon = String::new();
    for k in n.kids.iter().filter(|k| k.name == "icon") {
        let src = k.attr("src");
        if !src.is_empty() {
            icon = src.to_string();
        }
    }
    Channel { id: n.attr("id").to_string(), names: n.texts("display-name").map(str::to_string).collect(), icon }
}

fn convert(n: &Node) -> Option<Programme> {
    let channel = n.attr("channel");
    let start = parse_time(n.attr("start"))?;
    let mut titles = n.texts("title");
    let title = titles.next();
    if channel.is_empty() || title.is_none() {
        return None;
    }
    // A guide may leave the end out: the next programme's start ends it.
    let stop = parse_time(n.attr("stop"));
    let title = title?.trim().to_string();
    if title.is_empty() {
        return None;
    }
    let first = |name: &str| n.texts(name).next().map(|s| s.trim().to_string()).unwrap_or_default();
    let rating =
        n.kids.iter().find(|k| k.name == "rating").and_then(|r| r.texts("value").last()).map(|s| s.trim().to_string()).unwrap_or_default();
    let date = n.texts("date").next().unwrap_or("");
    let year = date.get(..4).and_then(|y| y.parse::<i32>().ok()).unwrap_or(0);
    let (mut season, mut episode) = (None, None);
    for e in n.kids.iter().filter(|k| k.name == "episode-num") {
        match e.attr("system") {
            "xmltv_ns" => {
                (season, episode) = parse_ns(&e.text);
                break;
            }
            "onscreen" if season.is_none() => (season, episode) = parse_onscreen(&e.text),
            _ => {}
        }
    }
    Some(Programme {
        channel: channel.to_string(),
        start,
        stop,
        title,
        sub: first("sub-title"),
        desc: first("desc"),
        category: first("category"),
        rating,
        season,
        episode,
        year,
    })
}

/// Reads "20061231235959 +0100"; every part after the date is optional, and a missing zone means UTC.
pub fn parse_time(s: &str) -> Option<Timestamp> {
    let s = s.trim();
    if s.is_empty() {
        return None;
    }
    let (mut digits, mut zone) = match s.split_once(' ') {
        Some((d, z)) => (d, z),
        None => (s, ""),
    };
    if !s.contains(' ') && digits.len() > 14 {
        digits = s.get(..14)?;
        zone = &s[14..];
    }
    if digits.len() < 8 || digits.len() > 14 {
        return None;
    }
    let mut d = digits.to_string();
    while d.len() < 14 {
        d.push('0');
    }
    if !d.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let n = |a: usize, b: usize| d[a..b].parse::<i8>().ok();
    let year: i16 = d[0..4].parse().ok()?;
    let dt = jiff::civil::DateTime::new(year, n(4, 6)?, n(6, 8)?, n(8, 10)?, n(10, 12)?, n(12, 14)?, 0).ok()?;
    let zone = zone.trim();
    let mut off = 0i64;
    if zone.len() == 5 && (zone.starts_with('+') || zone.starts_with('-')) {
        let h = zone.get(1..3).and_then(|v| v.parse::<i64>().ok());
        let m = zone.get(3..5).and_then(|v| v.parse::<i64>().ok());
        if let (Some(h), Some(m)) = (h, m) {
            off = h * 3600 + m * 60;
            if zone.starts_with('-') {
                off = -off;
            }
        }
    }
    let utc = jiff::tz::TimeZone::UTC.to_timestamp(dt).ok()?.as_second();
    Timestamp::from_second(utc - off).ok()
}

/// Reads xmltv_ns "1 . 4 . 0/1": zero-based season and episode.
fn parse_ns(s: &str) -> (Option<i64>, Option<i64>) {
    let p: Vec<&str> = s.split('.').collect();
    if p.len() < 2 {
        return (None, None);
    }
    let first = |v: &str| {
        let v = v.trim();
        let v = v.split('/').next().unwrap_or("");
        v.trim().parse::<i64>().ok().map(|n| n + 1)
    };
    (first(p[0]), first(p[1]))
}

/// Reads S01E05 and the like.
fn parse_onscreen(s: &str) -> (Option<i64>, Option<i64>) {
    let u = s.replace(' ', "").to_uppercase();
    let (Some(si), Some(ei)) = (u.find('S'), u.find('E')) else { return (None, None) };
    if ei <= si + 1 {
        return (None, None);
    }
    let a = u[si + 1..ei].parse::<i64>();
    let end = ei + 1 + u.as_bytes()[ei + 1..].iter().take_while(|b| b.is_ascii_digit()).count();
    let b = u[ei + 1..end].parse::<i64>();
    match (a, b) {
        (Ok(a), Ok(b)) => (Some(a), Some(b)),
        _ => (None, None),
    }
}

/// Replaces `&name;` and `&#n;` by what they stand for; what it doesn't know stays as written.
fn unescape(raw: &str) -> String {
    if !raw.contains('&') {
        return raw.to_string();
    }
    let mut out = String::with_capacity(raw.len());
    let mut rest = raw;
    while let Some(i) = rest.find('&') {
        out.push_str(&rest[..i]);
        rest = &rest[i..];
        match rest.find(';').and_then(|e| entity(&rest[1..e]).map(|c| (c, e))) {
            Some((c, e)) => {
                out.push(c);
                rest = &rest[e + 1..];
            }
            None => {
                out.push('&');
                rest = &rest[1..];
            }
        }
    }
    out.push_str(rest);
    out
}

const LATIN1: [&str; 96] = [
    "nbsp", "iexcl", "cent", "pound", "curren", "yen", "brvbar", "sect", "uml", "copy", "ordf", "laquo", "not", "shy", "reg", "macr",
    "deg", "plusmn", "sup2", "sup3", "acute", "micro", "para", "middot", "cedil", "sup1", "ordm", "raquo", "frac14", "frac12", "frac34",
    "iquest", "Agrave", "Aacute", "Acirc", "Atilde", "Auml", "Aring", "AElig", "Ccedil", "Egrave", "Eacute", "Ecirc", "Euml", "Igrave",
    "Iacute", "Icirc", "Iuml", "ETH", "Ntilde", "Ograve", "Oacute", "Ocirc", "Otilde", "Ouml", "times", "Oslash", "Ugrave", "Uacute",
    "Ucirc", "Uuml", "Yacute", "THORN", "szlig", "agrave", "aacute", "acirc", "atilde", "auml", "aring", "aelig", "ccedil", "egrave",
    "eacute", "ecirc", "euml", "igrave", "iacute", "icirc", "iuml", "eth", "ntilde", "ograve", "oacute", "ocirc", "otilde", "ouml",
    "divide", "oslash", "ugrave", "uacute", "ucirc", "uuml", "yacute", "thorn", "yuml",
];

const SPECIAL: &[(&str, char)] = &[
    ("quot", '"'),
    ("amp", '&'),
    ("lt", '<'),
    ("gt", '>'),
    ("apos", '\''),
    ("OElig", '\u{152}'),
    ("oelig", '\u{153}'),
    ("Scaron", '\u{160}'),
    ("scaron", '\u{161}'),
    ("Yuml", '\u{178}'),
    ("fnof", '\u{192}'),
    ("circ", '\u{2c6}'),
    ("tilde", '\u{2dc}'),
    ("ensp", '\u{2002}'),
    ("emsp", '\u{2003}'),
    ("thinsp", '\u{2009}'),
    ("zwnj", '\u{200c}'),
    ("zwj", '\u{200d}'),
    ("lrm", '\u{200e}'),
    ("rlm", '\u{200f}'),
    ("ndash", '\u{2013}'),
    ("mdash", '\u{2014}'),
    ("lsquo", '\u{2018}'),
    ("rsquo", '\u{2019}'),
    ("sbquo", '\u{201a}'),
    ("ldquo", '\u{201c}'),
    ("rdquo", '\u{201d}'),
    ("bdquo", '\u{201e}'),
    ("dagger", '\u{2020}'),
    ("Dagger", '\u{2021}'),
    ("bull", '\u{2022}'),
    ("hellip", '\u{2026}'),
    ("permil", '\u{2030}'),
    ("prime", '\u{2032}'),
    ("Prime", '\u{2033}'),
    ("lsaquo", '\u{2039}'),
    ("rsaquo", '\u{203a}'),
    ("oline", '\u{203e}'),
    ("frasl", '\u{2044}'),
    ("euro", '\u{20ac}'),
    ("trade", '\u{2122}'),
    ("larr", '\u{2190}'),
    ("uarr", '\u{2191}'),
    ("rarr", '\u{2192}'),
    ("darr", '\u{2193}'),
    ("harr", '\u{2194}'),
];

/// What an entity or character reference (without the & and ;) stands for.
fn entity(name: &str) -> Option<char> {
    if let Some(num) = name.strip_prefix('#') {
        let n = match num.strip_prefix(['x', 'X']) {
            Some(h) => u32::from_str_radix(h, 16).ok()?,
            None => num.parse::<u32>().ok()?,
        };
        return char::from_u32(n).filter(|&c| c != '\0');
    }
    if let Some(i) = LATIN1.iter().position(|&n| n == name) {
        return char::from_u32(160 + i as u32);
    }
    SPECIAL.iter().find(|(n, _)| *n == name).map(|&(_, c)| c)
}

#[cfg(test)]
mod tests {
    use std::io::Write;

    use proptest::prelude::*;

    use super::*;

    const PLAIN: &str = r#"<?xml version="1.0"?><tv><channel id="a"><display-name>A</display-name><icon src="https://example.com/a.png"/></channel><programme start="20261123180000 +0100" stop="20261123190000 +0100" channel="a"><title>News</title><episode-num system="xmltv_ns">1.2.</episode-num></programme></tv>"#;

    fn all(b: &[u8]) -> (Vec<Channel>, Vec<Programme>) {
        let (mut cs, mut ps) = (vec![], vec![]);
        parse(
            b,
            &mut |c| {
                cs.push(c);
                true
            },
            &mut |p| {
                ps.push(p);
                true
            },
        )
        .unwrap();
        (cs, ps)
    }

    fn gzip(b: &[u8]) -> Vec<u8> {
        let mut w = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        w.write_all(b).unwrap();
        w.finish().unwrap()
    }

    #[test]
    fn reads_channels_and_programmes_plain_and_gzipped() {
        for data in [PLAIN.as_bytes().to_vec(), gzip(PLAIN.as_bytes())] {
            let (cs, ps) = all(&data);
            assert_eq!(cs, vec![Channel { id: "a".into(), names: vec!["A".into()], icon: "https://example.com/a.png".into() }]);
            assert_eq!(ps.len(), 1);
            let p = &ps[0];
            assert_eq!((p.channel.as_str(), p.title.as_str()), ("a", "News"));
            assert_eq!(p.start.as_second(), 1_795_453_200); // 2026-11-23 17:00:00 UTC
            assert_eq!(p.stop.map(|s| s.as_second()), Some(1_795_456_800));
            assert_eq!((p.season, p.episode), (Some(2), Some(3)));
        }
    }

    #[test]
    fn details_entities_and_bad_programmes() {
        let xml = r#"<tv>
 <programme start="20261123180000" channel="a"><title> Fish &amp; Chips &eacute;&#33; </title><sub-title>Sub</sub-title><desc>D&nbsp;x</desc><category>Food</category><date>2019-05</date><rating system="x"><value> 12 </value></rating><episode-num system="onscreen">S02 E05</episode-num></programme>
 <programme start="bad" channel="a"><title>Skipped</title></programme>
 <programme start="20261123180000" channel=""><title>No channel</title></programme>
 <programme start="20261123180000" channel="a"/>
 <programme start="20261123190000" channel="a"><title>   </title></programme>
 <programme start="2026112319" stop="nonsense" channel="b"><title>Open ended</title></programme>
 <channel><display-name>No id</display-name></channel>
</tv>"#;
        let (cs, ps) = all(xml.as_bytes());
        assert!(cs.is_empty());
        assert_eq!(ps.len(), 2);
        let p = &ps[0];
        assert_eq!(p.title, "Fish & Chips é!");
        assert_eq!((p.sub.as_str(), p.desc.as_str(), p.category.as_str(), p.rating.as_str()), ("Sub", "D\u{a0}x", "Food", "12"));
        assert_eq!((p.year, p.season, p.episode, p.stop), (2019, Some(2), Some(5), None));
        assert_eq!(ps[1].title, "Open ended");
        assert_eq!(ps[1].stop, None);
    }

    #[test]
    fn a_callback_returning_false_stops_the_read() {
        let mut n = 0;
        let xml = PLAIN.replace("</tv>", "<programme start=\"20261123200000\" channel=\"a\"><title>Two</title></programme></tv>");
        parse(xml.as_bytes(), &mut |_| true, &mut |_| {
            n += 1;
            false
        })
        .unwrap();
        assert_eq!(n, 1);
    }

    #[test]
    fn the_limit_ends_a_guide_with_an_error() {
        let r = parse_limited(PLAIN.as_bytes(), 40, &mut |_| true, &mut |_| true);
        assert!(r.is_err());
    }

    #[test]
    fn times() {
        let t = |s: &str| parse_time(s).map(|t| t.as_second());
        assert_eq!(t("20061231235959 +0100"), Some(1_167_609_599 - 3600));
        assert_eq!(t("20061231235959+0100"), Some(1_167_609_599 - 3600));
        assert_eq!(t("20061231235959"), Some(1_167_609_599));
        assert_eq!(t("20061231"), Some(1_167_523_200));
        assert_eq!(t("2006123123 -0530"), Some(1_167_606_000 + 19800));
        assert_eq!(t("200612"), None);
        assert_eq!(t(""), None);
        assert_eq!(t("20061331000000"), None);
        assert_eq!(t("20060231000000"), None);
        assert_eq!(t("20061231250000"), None);
        assert_eq!(t("2006123x"), None);
    }

    #[test]
    fn episode_numbers() {
        assert_eq!(parse_ns("1 . 4 . 0/1"), (Some(2), Some(5)));
        assert_eq!(parse_ns("0.0."), (Some(1), Some(1)));
        assert_eq!(parse_ns(" . 4"), (None, Some(5)));
        assert_eq!(parse_ns("3"), (None, None));
        assert_eq!(parse_onscreen("S01E05"), (Some(1), Some(5)));
        assert_eq!(parse_onscreen("s 2 e 10 x"), (Some(2), Some(10)));
        assert_eq!(parse_onscreen("Episode 5"), (None, None));
        assert_eq!(parse_onscreen("S1E"), (None, None));
    }

    proptest! {
        // A guide comes from the internet, often gzipped. Reading one, whatever it holds, must not panic.
        #[test]
        fn parse_never_panics(b in proptest::collection::vec(any::<u8>(), 0..400)) {
            for data in [b.clone(), gzip(&b)] {
                let c = std::cell::Cell::new(0);
                let _ = parse(&data[..], &mut |_| { c.set(c.get() + 1); c.get() < 10000 }, &mut |_| { c.set(c.get() + 1); c.get() < 10000 });
            }
        }

        #[test]
        fn parse_mangled_guides_never_panics(cut in 0usize..PLAIN.len(), flip in 0usize..PLAIN.len(), byte in any::<u8>()) {
            let mut d = PLAIN.as_bytes().to_vec();
            d[flip] = byte;
            d.truncate(cut);
            let _ = parse(&d[..], &mut |_| true, &mut |_| true);
        }

        #[test]
        fn parse_time_never_panics(s in ".{0,30}") {
            let _ = parse_time(&s);
        }
    }

    #[test]
    fn seeds_from_the_go_fuzz_test_do_not_panic() {
        let _ = parse(
            &b"<!DOCTYPE tv [<!ENTITY a \"aaaaaaaa\">]><tv><programme start=\"x\" channel=\"&a;\"/></tv>"[..],
            &mut |_| true,
            &mut |_| true,
        );
        let _ = parse(&[0x1f, 0x8b, 0, 0][..], &mut |_| true, &mut |_| true);
        for s in ["20261123180000 +0100", "20261123180000", "2026112318", "", "99999999999999 -9999"] {
            let _ = parse_time(s);
        }
    }
}

#[cfg(test)]
mod repair_tests {
    use super::*;

    #[test]
    fn a_tag_left_open_does_not_swallow_the_next_programme() {
        let xml = "<tv><programme channel=a start=\"20260101000000\"><title>One</title><desc>x</programme>\n\
                   <programme channel=\"a\" start=\"20260101010000\"></stray><title>Two &amp; more</title></programme></tv>";
        let mut titles = Vec::new();
        run(xml.as_bytes(), &mut |_| true, &mut |p| {
            titles.push(p.title);
            true
        })
        .unwrap();
        assert_eq!(titles, ["One", "Two & more"]);
    }
}

#[cfg(test)]
mod refusal_tests {
    #[test]
    fn a_guide_nested_without_end_is_refused() {
        let xml = format!("<tv><programme>{}", "<a>".repeat(200));
        assert!(super::run(xml.as_bytes(), &mut |_| true, &mut |_| true).is_err());
    }

    #[test]
    fn listening_on_a_port_needs_a_real_port() {
        assert!(crate::iptv::check_stream_url("udp://@:1234", false).is_ok());
        assert!(crate::iptv::check_stream_url("udp://@:0", false).is_err());
        assert!(crate::iptv::check_stream_url("rtp://@:x", false).is_err());
    }
}
