// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 WittyWilla and contributors

//! The bytes of switch and motor messages are those of Eutelsat's DiSEqC Bus Functional Specification 4.2 and
//! Positioner Application Note 1.0. Those for one shared cable follow the layouts of EN 50494 and EN 50607.

use super::*;

fn cfg(o: &[(&str, &str)]) -> Config {
    Config { options: o.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect(), ..Default::default() }
}

fn dish(o: &[(&str, &str)]) -> Dish {
    Dish::of(&cfg(o)).unwrap()
}

fn refusal(o: &[(&str, &str)]) -> String {
    Dish::of(&cfg(o)).unwrap_err().to_string()
}

fn at(frequency: i64, pol: &str, input: &str) -> Tuning {
    Tuning { system: "dvbs2".into(), frequency, pol: pol.into(), input: input.into(), ..Default::default() }
}

/// A made-up card that writes down what it is told, in order.
#[derive(Default)]
struct Card {
    heard: Vec<String>,
    refuses: bool,
}

impl Gear for Card {
    fn tone(&mut self, on: bool) -> Result<()> {
        self.heard.push(if on { "tone" } else { "no tone" }.into());
        Ok(())
    }
    fn high_voltage(&mut self, high: bool) -> Result<()> {
        self.heard.push(if high { "18 V" } else { "13 V" }.into());
        Ok(())
    }
    fn send(&mut self, m: &[u8]) -> Result<()> {
        if self.refuses {
            return Err(Error::msg("no DiSEqC here"));
        }
        self.heard.push(m.iter().map(|b| format!("{b:02X}")).collect::<Vec<_>>().join(" "));
        Ok(())
    }
    fn burst(&mut self, b: bool) -> Result<()> {
        self.heard.push(if b { "burst B" } else { "burst A" }.into());
        Ok(())
    }
    fn wait(&mut self, t: Duration) {
        self.heard.push(format!("{} ms", t.as_millis()));
    }
}

fn heard(steps: &[Step]) -> Vec<String> {
    let mut c = Card::default();
    tell(steps, &mut c).unwrap();
    c.heard
}

/// The specification's table of port group 0: bit 3 option, bit 2 satellite, bit 1 horizontal, bit 0 high band.
#[test]
fn committed_switch_bytes() {
    let mut want = 0xF0;
    for input in 0..4 {
        for (horizontal, high) in [(false, false), (false, true), (true, false), (true, true)] {
            assert_eq!(committed(input, horizontal, high), [0xE0, 0x10, 0x38, want]);
            want = want.wrapping_add(1);
        }
    }
    assert_eq!((uncommitted(0), uncommitted(15)), (vec![0xE0, 0x10, 0x39, 0xF0], vec![0xE0, 0x10, 0x39, 0xFF]));
    assert_eq!(repeated(uncommitted(4)), [0xE1, 0x10, 0x39, 0xF4]);
}

/// The application note's table 2 (tenths of a degree) and its way of writing whole degrees; the first nibble
/// is E for east and D for west, as motors have it.
#[test]
fn motor_bytes() {
    assert_eq!(goto_stored(1), [0xE0, 0x31, 0x6B, 0x01]);
    for (tenth, nibble) in [0x0, 0x2, 0x3, 0x5, 0x6, 0x8, 0xA, 0xB, 0xD, 0xE].into_iter().enumerate() {
        assert_eq!(goto_angle(160 + tenth as i64), [0xE0, 0x31, 0x6E, 0xE1, nibble]);
    }
    assert_eq!(goto_angle(-625), [0xE0, 0x31, 0x6E, 0xD3, 0xE8]);
}

#[test]
fn a_motor_turns_a_little_farther_than_the_satellite_is_away() {
    assert_eq!(motor_angle(50.0, 10.0, 10.0), Some(0));
    assert_eq!(motor_angle(50.0, 0.0, 10.0), Some(111));
    assert_eq!(motor_angle(50.0, 0.0, -10.0), Some(-111));
    // South of the equator the same satellite is on the other hand.
    assert_eq!(motor_angle(-50.0, 0.0, 10.0), Some(-111));
    assert_eq!(motor_angle(50.0, 0.0, 90.0), None);
    assert_eq!(motor_angle(50.0, 179.0, -179.0), motor_angle(50.0, 0.0, 2.0));
}

/// Worked by hand from EN 50494: 11362 MHz horizontal is 1612 MHz after the LNB; with a user band at 1210 MHz
/// that is step (1612 + 1210 + 2) / 4 - 350 = 356, which the LNB moves to 1212 MHz.
#[test]
fn unicable_bytes() {
    let one = Band { number: 0, mhz: 1210, pin: None };
    assert_eq!(unicable(one, false, true, false, 1_612_000), Some((vec![0xE0, 0x10, 0x5A, 0x09, 0x64], 1_212_000)));
    let last = Band { number: 7, mhz: 1210, pin: Some(200) };
    assert_eq!(unicable(last, true, false, true, 1_612_000), Some((vec![0xE0, 0x10, 0x5C, 0xF5, 0x64, 200], 1_212_000)));
    // A step of 0 would switch the user band off.
    assert_eq!(unicable(one, false, true, false, 190_000), None);
    assert_eq!(unicable(one, false, true, false, 9_000_000), None);
}

/// Worked by hand from EN 50607: 1612 MHz is step 1512 (5E8 hexadecimal).
#[test]
fn jess_bytes() {
    let one = Band { number: 0, mhz: 1210, pin: None };
    assert_eq!(jess(one, 0, true, false, 1_612_000), Some((vec![0x70, 0x05, 0xE8, 0x02], 1_210_000)));
    let last = Band { number: 31, mhz: 2096, pin: Some(0) };
    assert_eq!(jess(last, 63, true, true, 1_612_000), Some((vec![0x71, 0xFD, 0xE8, 0xFF, 0x00], 2_096_000)));
    assert_eq!(jess(one, 0, true, false, 100_000), None);
}

#[test]
fn without_a_switch_the_card_is_told_nothing_first() {
    let f = dish(&[]).feed(&at(12_187_000, "v", "")).unwrap();
    assert_eq!((f.khz, f.high_voltage, f.tone, f.steps.len(), f.shared), (1_587_000, false, true, 0, false));
}

#[test]
fn each_kind_of_switch_is_told_in_its_order() {
    let told = |kind: &str, t: Tuning| heard(&dish(&[("dishSwitch", kind)]).feed(&t).unwrap().steps);
    assert_eq!(told("burst", at(11_362_000, "h", "2")), ["no tone", "18 V", "100 ms", "burst B", "15 ms", "no tone"]);
    assert_eq!(
        told("switch4", at(12_187_000, "v", "3")),
        ["no tone", "13 V", "100 ms", "E0 10 38 F9", "15 ms", "burst A", "15 ms", "tone"]
    );
    assert_eq!(told("switch16", at(11_362_000, "h", "16"))[3..], ["E0 10 39 FF", "15 ms", "no tone"]);
    assert_eq!(
        told("switch64", at(11_362_000, "h", "5.2"))[3..],
        ["E0 10 39 F4", "100 ms", "E0 10 38 F6", "100 ms", "E1 10 39 F4", "100 ms", "E1 10 38 F6", "15 ms", "no tone"]
    );
    assert_eq!(told("motor", at(11_362_000, "h", "255"))[3], "E0 31 6B FF");
}

/// The cable belongs to every receiver: 18 V only around the message, 13 V and no tone before and after.
#[test]
fn a_shared_cable_is_let_go_after_each_message() {
    let d = dish(&[("dishSwitch", "unicable"), ("userBand", "1"), ("userBandFrequency", "1210")]);
    let f = d.feed(&at(11_362_000, "h", "1")).unwrap();
    assert_eq!(heard(&f.steps), ["no tone", "13 V", "100 ms", "18 V", "10 ms", "E0 10 5A 09 64", "10 ms", "13 V"]);
    assert_eq!(heard(&f.again), ["18 V", "10 ms", "E0 10 5A 09 64", "10 ms", "13 V"]);
    assert_eq!((f.khz, f.high_voltage, f.tone, f.shared), (1_212_000, false, false, true));
    let p = patience();
    assert!((900..1300).contains(&p.as_millis()), "{p:?}");
}

#[test]
fn a_card_that_refuses_is_told_nothing_more() {
    let mut c = Card { refuses: true, ..Default::default() };
    let steps = dish(&[("dishSwitch", "switch4")]).feed(&at(11_362_000, "h", "1")).unwrap().steps;
    assert!(tell(&steps, &mut c).is_err());
    assert_eq!(c.heard, ["no tone", "18 V", "100 ms"]);
}

#[test]
fn satellites_are_listed_by_input_and_chosen_by_either() {
    let d = dish(&[("dishSwitch", "switch4"), ("dishInputs", "A 19.2E\n# spare\n2: 13E\n\n03")]);
    for (named, input) in [("19.2e", "1"), ("1", "1"), ("b", "2"), ("13E", "2"), ("3", "3"), ("4", "4")] {
        assert_eq!(d.choose(named).unwrap(), input, "{named}");
    }
    assert!(d.choose("").unwrap_err().to_string().contains("several satellites"));
    assert!(d.choose("5").is_err() && d.choose("28.2E").is_err());
    assert_eq!((d.name_of("2"), d.name_of("3"), d.name_of("")), ("13E".into(), "input 3".into(), String::new()));
    assert_eq!(dish(&[("dishSwitch", "burst"), ("dishInputs", "2 13E")]).choose("").unwrap(), "2");
    assert_eq!(dish(&[("dishSwitch", "switch64")]).choose("16.d").unwrap(), "16.4");
    assert_eq!(dish(&[]).choose("anything").unwrap(), "");
}

#[test]
fn what_cannot_be_used_is_refused_with_a_reason() {
    for (settings, says) in [
        (vec![("dishSwitch", "smoke")], "from the list"),
        (vec![("dishSwitch", "burst"), ("dishInputs", "3 13E")], "inputs 1 to 2"),
        (vec![("dishSwitch", "switch4"), ("dishInputs", "0 13E")], "inputs 1 to 4"),
        (vec![("dishSwitch", "switch64"), ("dishInputs", "5 13E")], "such as 5.2"),
        (vec![("dishSwitch", "switch4"), ("dishInputs", "1 a\n1 b")], "listed twice"),
        (vec![("dishSwitch", "switch4"), ("dishInputs", "1 a\n2 A")], "its own name"),
        (vec![("dishSwitch", "switch4"), ("dishInputs", "1 2")], "reads as another input"),
        (vec![("dishSwitch", "unicable")], "user band number"),
        (vec![("dishSwitch", "unicable"), ("userBand", "9"), ("userBandFrequency", "1210")], "from 1 to 8"),
        (vec![("dishSwitch", "jess"), ("userBand", "33"), ("userBandFrequency", "1210")], "from 1 to 32"),
        (vec![("dishSwitch", "jess"), ("userBand", "1")], "frequency in MHz"),
        (vec![("dishSwitch", "jess"), ("userBand", "1"), ("userBandFrequency", "1210000")], "from 950 to 2150"),
        (vec![("dishSwitch", "jess"), ("userBand", "1"), ("userBandFrequency", "1210"), ("userBandPin", "256")], "0 to 255"),
        (vec![("dishSwitch", "usals")], "latitude"),
        (vec![("dishSwitch", "usals"), ("dishLatitude", "NaN"), ("dishLongitude", "0")], "latitude"),
        (vec![("dishSwitch", "usals"), ("dishLatitude", "48,2"), ("dishLongitude", "200")], "longitude"),
    ] {
        let e = refusal(&settings);
        assert!(e.contains(says), "{settings:?}: {e}");
    }
}

/// Changing how the dish is connected never quietly tunes another satellite.
#[test]
fn a_kept_channel_is_not_looked_for_on_the_wrong_satellite() {
    let t = at(11_362_000, "h", "3");
    assert!(dish(&[]).feed(&t).unwrap_err().to_string().contains("scan again"));
    assert!(dish(&[("dishSwitch", "burst")]).feed(&t).unwrap_err().to_string().contains("scan again"));
    // One found before there was a switch is on its first input.
    let old = at(11_362_000, "h", "");
    assert_eq!(heard(&dish(&[("dishSwitch", "switch4")]).feed(&old).unwrap().steps)[3], "E0 10 38 F2");
    assert_eq!(heard(&dish(&[("dishSwitch", "switch64")]).feed(&old).unwrap().steps)[3], "E0 10 39 F0");
    let usals = [("dishSwitch", "usals"), ("dishLatitude", "50"), ("dishLongitude", "0")];
    assert!(dish(&usals).feed(&old).unwrap_err().to_string().contains("scan again"));
    assert!(dish(&usals).feed(&at(11_362_000, "h", "120E")).unwrap_err().to_string().contains("horizon"));
    assert_eq!(heard(&dish(&usals).feed(&at(11_362_000, "h", "10E")).unwrap().steps)[3], "E0 31 6E E0 B2");
}

#[test]
fn a_turning_dish_is_waited_for_once() {
    let aim = |input: &str, degrees| Aim { input: input.into(), degrees };
    let (now, east, west) = (Instant::now(), aim("1", Some(19.2)), aim("2", Some(4.2)));
    let card = "a card of this test";
    assert_eq!(turning_at(card, &east, now), UNKNOWN_TURN);
    // Asked again on the way, only the rest is waited for, and nothing once it is there.
    assert_eq!(turning_at(card, &east, now + Duration::from_secs(5)), UNKNOWN_TURN - Duration::from_secs(5));
    let later = now + Duration::from_secs(60);
    assert_eq!(turning_at(card, &east, later), Duration::ZERO);
    // 15 degrees at 1.5 a second, a little over.
    assert_eq!(turning_at(card, &west, later), Duration::from_secs(14));
    assert_eq!(turn_time(Some(-90.0), Some(90.0)), Duration::from_secs(75));
}

#[test]
fn both_card_drivers_ask_about_the_dish_in_plain_words() {
    for d in crate::dvb::drivers().into_iter().chain(crate::bda::drivers()) {
        let f = d.fields.iter().find(|f| f.key == "dishSwitch").unwrap();
        assert!(f.options.len() == f.labels.len() && f.options[0] == f.default, "{}", d.id);
        for key in d.fields.iter().filter_map(|f| f.shown.as_ref()) {
            assert!(key.key == "dishSwitch" && f.options.contains(&key.value));
        }
    }
}
