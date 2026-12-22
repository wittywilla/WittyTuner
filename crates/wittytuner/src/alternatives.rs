// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 WittyWilla and contributors

//! `clearAlternatives` of the `tv.tuner` `channels` answer: for a channel that is encrypted, or would play
//! without sound, the same station from a source known to play clear (an ATSC 1.0 version, another tuner or a
//! playlist), best first. Never a channel not known to be watchable.

use std::collections::HashMap;
use wittytuner_core::ChannelView;

/// The most alternatives one channel names.
const MOST: usize = 8;

/// Endings that make "WTST", "WTST-HD" and "WTST ATSC3" one station.
const SUFFIXES: [&str; 8] = ["atsc30", "atsc3", "nextgen", "nextgentv", "ngtv", "4k", "hd", "dt"];

/// A name with case, spaces and punctuation set aside and the usual endings taken off.
fn station_key(name: &str) -> String {
    let mut k: String = name.to_lowercase().chars().filter(|c| c.is_alphanumeric()).collect();
    loop {
        let before = k.len();
        for s in SUFFIXES {
            if k.len() > s.len() + 1 && k.ends_with(s) {
                k.truncate(k.len() - s.len());
            }
        }
        if k.len() == before {
            return k;
        }
    }
}

/// The key of a channel's name, or of its call sign when it has one.
fn name_key(c: &ChannelView) -> String {
    station_key(if c.call_sign.is_empty() { &c.name } else { &c.call_sign })
}

/// Antenna sources, where a number names a station.
fn over_the_air(c: &ChannelView) -> bool {
    c.driver == "network" || c.driver == "dvb"
}

/// The over-the-air number, which names one programme of a station: "5.1" and "5-1" are the same,
/// but "5.2" is another programme of that station and never stands in for "5.1".
fn ota_number(c: &ChannelView) -> Option<String> {
    if !over_the_air(c) {
        return None;
    }
    let n = c.number.trim().replace('-', ".");
    (!n.is_empty()).then_some(n)
}

/// The audio is one the server cannot play, so the channel would play without sound.
fn silent(c: &ChannelView) -> bool {
    c.audio_codec.eq_ignore_ascii_case("ac4") || c.audio_codec.eq_ignore_ascii_case("ac-4")
}

/// Whether a channel wants an alternative.
fn needs(c: &ChannelView) -> bool {
    c.security == "encrypted" || !c.encrypted.is_empty() || silent(c)
}

/// Whether a channel may be offered: on, known clear, and with sound.
fn offerable(c: &ChannelView) -> bool {
    c.enabled && c.security == "clear" && c.encrypted.is_empty() && !silent(c)
}

/// Fills `clear_alternatives` of every channel that needs them. `all` is every channel of every tuner;
/// `enabled` already says the channel and its tuner are on and the channel is listed by its source.
pub fn fill(all: &mut [ChannelView]) {
    if !all.iter().any(needs) {
        return;
    }
    let mut by_call: HashMap<String, Vec<usize>> = HashMap::new();
    let mut by_number: HashMap<String, Vec<usize>> = HashMap::new();
    let mut by_name: HashMap<String, Vec<usize>> = HashMap::new();
    for (i, c) in all.iter().enumerate().filter(|(_, c)| offerable(c)) {
        if !c.call_sign.is_empty() {
            by_call.entry(station_key(&c.call_sign)).or_default().push(i);
        }
        if let Some(n) = ota_number(c) {
            by_number.entry(n).or_default().push(i);
        }
        let k = name_key(c);
        if !k.is_empty() {
            by_name.entry(k).or_default().push(i);
        }
    }
    let health = |c: &ChannelView| match c.health.as_str() {
        "ok" => 0u8,
        "" => 1,
        _ => 2,
    };
    let mut found: Vec<(usize, Vec<i64>)> = Vec::new();
    for (i, c) in all.iter().enumerate().filter(|(_, c)| needs(c)) {
        let mut cands: HashMap<usize, u8> = HashMap::new();
        let mut add = |list: Option<&Vec<usize>>, tier: u8| {
            for &j in list.into_iter().flatten().filter(|&&j| j != i) {
                let t = cands.entry(j).or_insert(tier);
                *t = (*t).min(tier);
            }
        };
        if !c.call_sign.is_empty() {
            add(by_call.get(&station_key(&c.call_sign)), 0);
        }
        if let Some(n) = ota_number(c) {
            add(by_number.get(&n), 1);
        }
        let k = name_key(c);
        if !k.is_empty() {
            add(by_name.get(&k), 2);
        }
        let mut ranked: Vec<(u8, u8, bool, i64)> = cands.into_iter().map(|(j, t)| (t, health(&all[j]), all[j].atsc3, all[j].id)).collect();
        ranked.sort_unstable();
        ranked.dedup_by_key(|r| r.3);
        if !ranked.is_empty() {
            found.push((i, ranked.into_iter().take(MOST).map(|r| r.3).collect()));
        }
    }
    for (i, ids) in found {
        all[i].clear_alternatives = ids;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ch(id: i64, driver: &str, number: &str, name: &str, call: &str, security: &str) -> ChannelView {
        ChannelView {
            id,
            driver: driver.into(),
            number: number.into(),
            name: name.into(),
            call_sign: call.into(),
            security: security.into(),
            enabled: true,
            ..ChannelView::default()
        }
    }

    #[test]
    fn stations_match_across_endings() {
        assert_eq!(station_key("WTST-HD"), station_key("WTST ATSC3"));
        assert_ne!(station_key("WTST"), station_key("WOTHER"));
    }

    #[test]
    fn ranking_is_station_then_health_then_atsc1() {
        let mut enc = ch(1, "network", "7.1", "WSEVEN ATSC3", "WSEVEN", "encrypted");
        enc.atsc3 = true;
        let by_name = ch(2, "iptv", "9", "WSEVEN", "", "clear");
        let by_number = ch(3, "network", "7-1", "Other", "", "clear");
        let mut sick = ch(4, "network", "7.4", "WSEVEN", "WSEVEN", "clear");
        sick.health = "failing".into();
        let mut three = ch(5, "network", "7.3", "WSEVEN HD", "WSEVEN", "clear");
        three.atsc3 = true;
        let mut one = ch(6, "dvb", "7.5", "WSEVEN", "WSEVEN", "clear");
        one.health = "ok".into();
        let mut all = vec![enc, by_name, by_number, sick, three, one];
        fill(&mut all);
        assert_eq!(all[0].clear_alternatives, [6, 5, 4, 3, 2], "call sign (healthy first), then number, then name");
        assert!(all[1..].iter().all(|c| c.clear_alternatives.is_empty()), "clear channels get none");
    }

    #[test]
    fn an_encrypted_atsc3_channel_gets_its_atsc1_twin() {
        let mut enc = ch(1, "network", "5.1", "WKID3", "WKID", "encrypted");
        enc.atsc3 = true;
        let twin = ch(2, "network", "5.1", "WKID", "WKID", "clear");
        let other = ch(3, "network", "6.1", "WOTHER", "WOTHER", "clear");
        let mut all = vec![enc, twin, other];
        fill(&mut all);
        assert_eq!(all[0].clear_alternatives, [2]);
    }

    #[test]
    fn a_channel_with_unplayable_sound_gets_one() {
        let mut silent = ch(1, "network", "5.1", "WKID3", "WKID", "clear");
        silent.audio_codec = "AC4".into();
        silent.atsc3 = true;
        let mut also = ch(2, "network", "8.1", "WKID", "WKID", "clear");
        also.audio_codec = "ac-4".into();
        let twin = ch(3, "iptv", "", "WKID", "", "clear");
        let mut all = vec![silent, also, twin];
        fill(&mut all);
        assert_eq!(all[0].clear_alternatives, [3], "a channel without sound is not offered");
        assert_eq!(all[1].clear_alternatives, [3]);
    }

    #[test]
    fn what_is_not_known_to_play_clear_is_never_offered() {
        let enc = ch(1, "network", "5.1", "WKID3", "WKID", "encrypted");
        let unknown = ch(2, "network", "5.1", "WKID", "WKID", "unknown");
        let mut off = ch(3, "network", "5.1", "WKID", "WKID", "clear");
        off.enabled = false;
        let also_enc = ch(4, "network", "5.1", "WKID", "WKID", "encrypted");
        let mut all = vec![enc, unknown, off, also_enc];
        fill(&mut all);
        assert!(all.iter().all(|c| c.clear_alternatives.is_empty()));
    }

    #[test]
    fn at_most_eight_and_none_when_empty() {
        let mut all = vec![ch(100, "network", "5.1", "WKID3", "WKID", "encrypted")];
        all.extend((1..=12).map(|i| ch(i, "iptv", "", "WKID", "", "clear")));
        fill(&mut all);
        assert_eq!(all[0].clear_alternatives, [1, 2, 3, 4, 5, 6, 7, 8]);
        let json = serde_json::to_value(&all[1]).unwrap();
        assert!(json.get("clearAlternatives").is_none(), "left out when empty");
    }

    #[test]
    fn another_programme_of_the_station_is_not_an_alternative() {
        let enc = ch(1, "network", "5.1", "Main", "", "encrypted");
        let sub = ch(2, "network", "5.2", "Weather", "", "clear");
        let same = ch(3, "network", "5-1", "Main HD", "", "clear");
        let mut all = vec![enc, sub, same];
        fill(&mut all);
        assert_eq!(all[0].clear_alternatives, vec![3]);
    }
}
