// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 WittyWilla and contributors

//! Finds a channel's entry in guide data: by its guide id, its name, its number and its call sign,
//! forgiving the ways playlists and guides write them differently ("UK: Name One HD" and "Name One",
//! "nameone.uk" and "NameOne.uk"). Every answer has a score from 0 to 100 saying how sure it is, and what
//! it went by.

use std::collections::{HashMap, HashSet};

use serde::{Deserialize, Serialize};

/// One channel of the guide.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Entry {
    /// The guide's id for it.
    pub id: String,
    /// Its display name.
    pub name: String,
    /// Its other display names: numbers and call signs are often among them.
    pub aliases: Vec<String>,
}

/// What is known of a channel to match.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Channel {
    /// Its name.
    pub name: String,
    /// Its number.
    pub number: String,
    /// Its call sign.
    pub call_sign: String,
    /// What its source says, which may not be in the guide as written.
    pub guide_id: String,
}

/// A guide entry for a channel, how sure the match is, and what it went by: "id", "name", "callsign",
/// "number" or "similar" ("search" for [`Index::search`]).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Match {
    /// The guide entry's id.
    pub id: String,
    /// The guide entry's name.
    pub name: String,
    /// 0 to 100.
    pub score: i32,
    /// What it went by.
    pub how: String,
}

/// The score from which a match is made without asking, when nothing else comes close.
pub const SURE: i32 = 80;

/// A word in more guide names than this says nothing about which one is meant.
const COMMON_TOKEN: usize = 400;

/// Guide data ready to be searched many times.
#[derive(Debug, Clone)]
pub struct Index {
    entries: Vec<Entry>,
    by_id: HashMap<String, usize>,
    by_id_low: HashMap<String, Vec<usize>>,
    by_name: HashMap<String, Vec<usize>>,
    by_word: HashMap<String, Vec<usize>>,
    words: Vec<Vec<String>>,
}

fn append_once(l: &mut Vec<usize>, i: usize) {
    if l.last() != Some(&i) {
        l.push(i);
    }
}

impl Index {
    /// Indexes a guide's channels.
    pub fn new(entries: Vec<Entry>) -> Self {
        let mut x = Index {
            by_id: HashMap::new(),
            by_id_low: HashMap::new(),
            by_name: HashMap::new(),
            by_word: HashMap::new(),
            words: Vec::with_capacity(entries.len()),
            entries: Vec::new(),
        };
        for (i, e) in entries.iter().enumerate() {
            x.by_id.insert(e.id.clone(), i);
            x.by_id_low.entry(loose_id(&e.id)).or_default().push(i);
            let mut seen: HashSet<String> = HashSet::new();
            for n in std::iter::once(&e.name).chain(e.aliases.iter()) {
                let k = key(n);
                if !k.is_empty() {
                    append_once(x.by_name.entry(k).or_default(), i);
                }
                for w in words(n) {
                    if !seen.contains(&w) {
                        seen.insert(w.clone());
                        x.by_word.entry(w).or_default().push(i);
                    }
                }
            }
            x.words.push(words(&e.name));
        }
        x.entries = entries;
        x
    }

    /// Whether the guide has this id exactly.
    pub fn has(&self, id: &str) -> bool {
        self.by_id.contains_key(id)
    }

    /// The guide's entry with this id.
    pub fn entry(&self, id: &str) -> Option<&Entry> {
        self.by_id.get(id).map(|&i| &self.entries[i])
    }

    /// How many channels the guide has.
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Whether the guide has no channels.
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    fn put(&self, score: &mut HashMap<usize, Match>, i: usize, s: i32, how: &str) {
        if score.get(&i).is_none_or(|r| s > r.score) {
            score.insert(i, Match { id: self.entries[i].id.clone(), name: self.entries[i].name.clone(), score: s, how: how.to_string() });
        }
    }

    /// Lists the likeliest guide entries for a channel, best first, at most `n`.
    pub fn best(&self, c: &Channel, n: usize) -> Vec<Match> {
        let mut score: HashMap<usize, Match> = HashMap::new();
        if !c.guide_id.is_empty() {
            if let Some(&i) = self.by_id.get(&c.guide_id) {
                self.put(&mut score, i, 100, "id");
            }
            for &i in self.by_id_low.get(&loose_id(&c.guide_id)).into_iter().flatten() {
                self.put(&mut score, i, 95, "id");
            }
        }
        let k = key(&c.name);
        for &i in self.by_name.get(&k).into_iter().flatten() {
            self.put(&mut score, i, 90, "name");
        }
        let cs = key(&c.call_sign);
        if !cs.is_empty() {
            for &i in self.by_name.get(&cs).into_iter().flatten() {
                self.put(&mut score, i, 85, "callsign");
            }
        }
        let w = words(&c.name);
        // The number, as a guide often lists it among a channel's names, says which of several channels
        // of a similar name is meant; by itself it says little.
        let num = c.number.trim();
        let by_num: &[usize] = if num.is_empty() { &[] } else { self.by_name.get(&key(num)).map_or(&[], Vec::as_slice) };
        // Names that share a telling word with this one, scored by how alike they are.
        let mut cand: HashSet<usize> = HashSet::new();
        for word in &w {
            if let Some(l) = self.by_word.get(word)
                && l.len() <= COMMON_TOKEN
            {
                cand.extend(l.iter().copied());
            }
        }
        for &i in &cand {
            let mut sim = similarity(&w, &self.words[i]);
            if sim < 0.5 {
                continue;
            }
            // Words in the same order are a little closer: "Echo Atlas Sprt" is Echo Atlas Sport.
            if !w.is_empty() && !self.words[i].is_empty() && w[0] == self.words[i][0] {
                sim = (sim + 0.03).min(1.0);
            }
            let mut s = (sim * 85.0) as i32;
            let mut how = "similar";
            if by_num.contains(&i) {
                s = (s + 10).min(89);
                how = "number";
            }
            self.put(&mut score, i, s, how);
        }
        for &i in by_num {
            if !score.contains_key(&i) && k.is_empty() {
                self.put(&mut score, i, 50, "number");
            }
        }
        let mut out: Vec<Match> = score.into_values().collect();
        out.sort_by(|a, b| b.score.cmp(&a.score).then_with(|| a.name.cmp(&b.name)).then_with(|| a.id.cmp(&b.id)));
        out.truncate(n);
        out
    }

    /// Lists guide entries whose names hold every word of a query, best first, at most `n`.
    pub fn search(&self, q: &str, n: usize) -> Vec<Match> {
        let w = words(q);
        let lq = q.trim().to_lowercase();
        let mut out = Vec::new();
        for (i, e) in self.entries.iter().enumerate() {
            let hay = format!("{} {} {}", e.id, e.name, e.aliases.join(" ")).to_lowercase();
            let mut ok = !w.is_empty() || !lq.is_empty();
            for word in &w {
                if !hay.contains(word.as_str()) {
                    ok = false;
                    break;
                }
            }
            if w.is_empty() && !lq.is_empty() && !hay.contains(&lq) {
                ok = false;
            }
            if !ok {
                continue;
            }
            out.push(Match {
                id: e.id.clone(),
                name: e.name.clone(),
                score: (similarity(&w, &self.words[i]) * 100.0) as i32,
                how: "search".into(),
            });
        }
        out.sort_by_key(|r| std::cmp::Reverse(r.score)); // stable
        out.truncate(n);
        out
    }
}

/// The match to make without asking: the best, when it is sure enough and the next is well behind (two
/// equally good answers are for a person to choose between).
pub fn pick(list: &[Match]) -> Option<&Match> {
    let first = list.first()?;
    if first.score < SURE {
        return None;
    }
    if list.len() > 1 && list[1].score >= first.score - 5 && list[1].id != first.id {
        return None;
    }
    Some(first)
}

/// What playlists add to a name that says nothing about the channel.
const NOISE: &[&str] = &[
    "hd", "fhd", "uhd", "sd", "4k", "8k", "hevc", "h264", "h265", "1080p", "1080i", "720p", "576p", "480p", "50fps", "60fps", "tv",
    "channel", "the", "backup", "alt", "raw", "vip", "live",
];

/// Splits a name into the words that say which channel it is: lower case, letters and numbers only,
/// without "HD", "1080p" and the like, and without a playlist's country prefix ("UK: ", "US | ", "[DE] ").
pub fn words(name: &str) -> Vec<String> {
    let name = strip_prefix(name);
    name.to_lowercase()
        .split(|c: char| !c.is_alphanumeric() && c != '+')
        .map(|f| f.trim_matches('+'))
        .filter(|f| !f.is_empty() && !NOISE.contains(f))
        .map(str::to_string)
        .collect()
}

/// A name with everything but its telling words taken out, for exact comparison.
pub fn key(name: &str) -> String {
    words(name).concat()
}

/// Takes a playlist's country or provider tag off the front of a name.
fn strip_prefix(s: &str) -> &str {
    let s = s.trim();
    if (s.starts_with('[') || s.starts_with('('))
        && let Some(i) = s.find([']', ')'])
        && i > 0
        && i <= 6
    {
        return s[i + 1..].trim();
    }
    for sep in [":", "|", " - "] {
        if let Some(i) = s.find(sep)
            && (2..=4).contains(&i)
            && is_tag(&s[..i])
        {
            return s[i + sep.len()..].trim();
        }
    }
    s
}

fn is_tag(s: &str) -> bool {
    let s = s.trim();
    (2..=4).contains(&s.len()) && s.chars().all(|r| r.is_uppercase() || r.is_numeric())
}

/// A guide id as guides and playlists disagree about writing it: case, and what follows an "@"
/// ("nameone.uk@HD").
fn loose_id(id: &str) -> String {
    let l = id.trim().to_lowercase();
    l.split('@').next().unwrap_or("").to_string()
}

/// How alike two names' words are, 0 to 1: the share of letter pairs they have in common, so "Sky Sports
/// Main Event" and "Sky Sport Main Event" are close.
fn similarity(a: &[String], b: &[String]) -> f64 {
    if a.is_empty() || b.is_empty() {
        return 0.0;
    }
    let (ja, jb) = (a.join(" "), b.join(" "));
    let (pa, pb) = (pairs(&ja), pairs(&jb));
    if pa.is_empty() || pb.is_empty() {
        return if a.concat() == b.concat() { 1.0 } else { 0.0 };
    }
    let mut left: HashMap<(char, char), i32> = HashMap::new();
    for p in &pb {
        *left.entry(*p).or_default() += 1;
    }
    let mut common = 0;
    for p in &pa {
        if let Some(c) = left.get_mut(p)
            && *c > 0
        {
            *c -= 1;
            common += 1;
        }
    }
    let mut d = 2.0 * f64::from(common) / (pa.len() + pb.len()) as f64;
    // The same words in another order are a different name ("Vista Harbor" isn't "Harbor Vista"): close,
    // never as close as the name itself.
    if ja != jb && same_words(a, b) {
        d = d.min(0.9);
    }
    // Numbers must agree: "Channel 4" isn't "Channel 5", however alike the letters are.
    if !same_numbers(a, b) {
        d *= 0.5;
    }
    d
}

fn pairs(s: &str) -> Vec<(char, char)> {
    let r: Vec<char> = s.chars().collect();
    r.windows(2).filter(|w| w[0] != ' ' && w[1] != ' ').map(|w| (w[0], w[1])).collect()
}

fn same_numbers(a: &[String], b: &[String]) -> bool {
    let nums = |l: &[String]| l.iter().filter(|w| w.chars().any(|c| c.is_numeric())).cloned().collect::<Vec<_>>().join(" ");
    nums(a) == nums(b)
}

/// The same words, in any order.
fn same_words(a: &[String], b: &[String]) -> bool {
    let (mut x, mut y) = (a.to_vec(), b.to_vec());
    x.sort();
    y.sort();
    x == y
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use proptest::prelude::*;

    use super::*;

    fn entry(id: &str, name: &str, aliases: &[&str]) -> Entry {
        Entry { id: id.into(), name: name.into(), aliases: aliases.iter().map(|s| s.to_string()).collect() }
    }

    fn guide() -> Vec<Entry> {
        vec![
            entry("bbcone.uk", "BBC One", &["1", "BBC1"]),
            entry("bbctwo.uk", "BBC Two", &["2"]),
            entry("channel4.uk", "Channel 4", &["4"]),
            entry("channel5.uk", "Channel 5", &["5"]),
            entry("skysportsmainevent.uk", "Sky Sports Main Event", &[]),
            entry("wxyz.us", "WXYZ-DT", &["7.1 WXYZ", "WXYZ"]),
            entry("demo.news", "Demo News", &[]),
            entry("perviy.ru", "Первый канал", &[]),
        ]
    }

    fn ch(name: &str) -> Channel {
        Channel { name: name.into(), ..Default::default() }
    }

    #[test]
    fn best() {
        let x = Index::new(guide());
        let cases: Vec<(Channel, &str, &str, i32)> = vec![
            (Channel { name: "Anything".into(), guide_id: "bbcone.uk".into(), ..Default::default() }, "bbcone.uk", "id", 100),
            (Channel { name: "Anything".into(), guide_id: "BBCOne.uk@HD".into(), ..Default::default() }, "bbcone.uk", "id", 95),
            (ch("UK: BBC One HD"), "bbcone.uk", "name", 90),
            (ch("[UK] BBC Two FHD"), "bbctwo.uk", "name", 90),
            (ch("Sky Sport Main Event"), "skysportsmainevent.uk", "similar", SURE),
            (Channel { name: "ABC 7".into(), call_sign: "WXYZ".into(), ..Default::default() }, "wxyz.us", "callsign", 85),
            (ch("Первый канал HD"), "perviy.ru", "name", 90),
        ];
        for (c, want, how, min) in cases {
            let got = x.best(&c, 3);
            assert!(
                !got.is_empty() && got[0].id == want && got[0].score >= min && got[0].how == how,
                "{c:?}: got {got:?}, want {want} by {how} at least {min}"
            );
        }
        // Numbers must agree: Channel 4 isn't a sure match for Channel 5.
        let got = x.best(&ch("Channel 5 HD"), 3);
        assert!(pick(&got).is_some_and(|r| r.id == "channel5.uk"), "Channel 5: {got:?}");
        for r in &got {
            assert!(!(r.id == "channel4.uk" && r.score >= SURE), "Channel 4 scored {} for Channel 5", r.score);
        }
        // The same words in another order lose to the name itself, so the match is still made.
        let y = Index::new(vec![entry("a", "Harbor Vista News 1", &[]), entry("b", "Vista Harbor News 1", &[])]);
        let g = y.best(&ch("PL: Harbor Vista News 1 HD"), 3);
        assert!(pick(&g).is_some_and(|r| r.id == "a"), "word order: {g:?}");
        // With a typo, the same order still wins.
        let g = y.best(&ch("Vista Harbr News 1"), 2);
        assert!(g.len() >= 2 && g[0].id == "b" && g[0].score > g[1].score, "typo and order: {g:?}");
        // Nothing alike: no sure match.
        let g = x.best(&ch("Completely Different"), 3);
        assert!(pick(&g).is_none(), "matched {g:?}");
    }

    fn r(id: &str, score: i32) -> Match {
        Match { id: id.into(), score, ..Default::default() }
    }

    #[test]
    fn pick_needs_a_clear_winner() {
        assert!(pick(&[r("a", 90), r("b", 88)]).is_none(), "two equal answers were picked between");
        assert!(pick(&[r("a", 90), r("b", 60)]).is_some_and(|x| x.id == "a"), "a clear answer wasn't picked");
    }

    #[test]
    fn search() {
        let x = Index::new(guide());
        let got = x.search("sky main", 5);
        assert!(got.len() == 1 && got[0].id == "skysportsmainevent.uk", "search: {got:?}");
        let got = x.search("bbc1", 5);
        assert!(got.len() == 1 && got[0].id == "bbcone.uk", "alias search: {got:?}");
    }

    /// A big guide and a big playlist must match in well under a second's work per thousand.
    #[test]
    fn scale() {
        let kinds = ["News", "Sport", "Movies", "Kids"];
        let big: Vec<Entry> =
            (0..40000).map(|i| entry(&format!("ch{i}.test"), &format!("Channel Network {i} {}", kinds[i % 4]), &[])).collect();
        let x = Index::new(big);
        let start = Instant::now();
        for i in 0..3000 {
            x.best(&ch(&format!("US: Channel Network {} {} HD", i * 7, kinds[(i * 7) % 4])), 3);
        }
        assert!(start.elapsed() < Duration::from_secs(20), "3000 channels against 40000 took {:?}", start.elapsed());
    }

    #[test]
    fn index_lookups() {
        let x = Index::new(guide());
        assert!(x.has("bbcone.uk") && !x.has("nope") && x.len() == 8 && !x.is_empty());
        assert_eq!(x.entry("demo.news").unwrap().name, "Demo News");
    }

    proptest! {
        #[test]
        fn matching_never_panics(name in ".{0,40}", number in ".{0,8}", id in ".{0,20}") {
            let x = Index::new(guide());
            let c = Channel { name: name.clone(), number, call_sign: name.clone(), guide_id: id };
            let _ = x.best(&c, 3);
            let _ = x.search(&name, 3);
        }
    }
}
