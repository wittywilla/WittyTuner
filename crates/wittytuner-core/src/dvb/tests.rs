// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 WittyWilla and contributors

//! Ports of TestBandPlans, TestLocatorRoundTrip and TestChannelsConf (tuner_test.go).

use std::collections::HashMap;
use std::sync::Mutex;

use super::*;
use crate::mpegts::testutil::{chunked, sec_packet, section};

fn cfg(o: &[(&str, &str)]) -> Config {
    Config { options: o.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect(), ..Default::default() }
}

fn no_switch() -> Dish {
    Dish::of(&Config::default()).unwrap()
}

fn two_dishes() -> Dish {
    Dish::of(&cfg(&[("dishSwitch", "switch4"), ("dishInputs", "1 19.2E\n2 13E")])).unwrap()
}

/// A card that hears what it is told to, and keeps what it was asked.
#[derive(Default)]
struct Card {
    /// The multiplexes by frequency and polarisation.
    air: HashMap<(i64, &'static str), Vec<u8>>,
    /// The modulation it finds.
    modulation: &'static str,
    /// The frequency at which it says it is in use.
    busy: i64,
    asked: Mutex<Vec<i64>>,
}

#[async_trait]
impl Frontend for Card {
    async fn open_tuned(&self, t: &Tuning, _wait: Duration) -> std::result::Result<(ByteStream, Tuning), TuneError> {
        self.asked.lock().unwrap().push(t.frequency);
        if t.frequency == self.busy {
            return Err(Error::Busy.into());
        }
        match self.air.iter().find(|((f, p), _)| *f == t.frequency && *p == t.pol) {
            Some((_, b)) => Ok((chunked(b.clone(), 1000), Tuning { modulation: self.modulation.into(), ..t.clone() })),
            None => Err(TuneError::NoLock("signal quality 12%".into())),
        }
    }
}

/// A multiplex of one clear TV programme and one with a conditional access descriptor.
fn mux(clear: u8, locked: u8) -> Vec<u8> {
    let mut b = sec_packet(0, &section(0, 1, &[0, clear, 0xe1, 0x00, 0, locked, 0xe2, 0x00]));
    b.extend(sec_packet(0x100, &section(2, clear.into(), &[0xe1, 0x01, 0xf0, 0, 0x1b, 0xe1, 0x01, 0xf0, 0])));
    b.extend(sec_packet(0x200, &section(2, locked.into(), &[0xe2, 0x01, 0xf0, 6, 0x09, 4, 1, 0, 0xe3, 0, 0x02, 0xe2, 0x01, 0xf0, 0])));
    b
}

fn at(system: &str, frequency: i64, pol: &str) -> Tuning {
    Tuning { system: system.into(), frequency, pol: pol.into(), symbol_rate: 27_500_000, ..Default::default() }
}

#[tokio::test]
async fn a_scan_passes_over_silence_and_keeps_the_tuning_that_worked() {
    let card = Card { air: HashMap::from([((482_000_000, ""), mux(3, 4))]), modulation: "qam64", ..Default::default() };
    let plan = [at("dvbc", 474_000_000, ""), at("dvbc", 482_000_000, ""), at("dvbc", 490_000_000, "")];
    let told = Mutex::new(Vec::new());
    let found =
        scan_plan(&card, &plan, &no_switch(), &|p: Progress| told.lock().unwrap().push((p.percent, p.found, p.message))).await.unwrap();
    assert_eq!(*card.asked.lock().unwrap(), [474_000_000, 482_000_000, 490_000_000]);
    assert_eq!(found.iter().map(|c| c.id.as_str()).collect::<Vec<_>>(), ["482000000-3", "482000000-4"]);
    assert!(found[0].encrypted.is_empty() && !found[1].encrypted.is_empty(), "{found:?}");
    let (t, program) = parse_locator(&found[0].locator).unwrap();
    assert!(t.modulation == "qam64" && t.frequency == 482_000_000 && program == 3, "{t:?}");
    let told = told.into_inner().unwrap();
    assert_eq!(told[0], (0, 0, "474.0 MHz".into()));
    assert_eq!(told.last().unwrap(), &(100, 2, String::new()));
}

#[tokio::test]
async fn one_satellite_frequency_can_carry_two_multiplexes() {
    let card = Card { air: HashMap::from([((11_362_000, "h"), mux(3, 4)), ((11_362_000, "v"), mux(3, 4))]), ..Default::default() };
    let plan = [at("dvbs", 11_362_000, "h"), at("dvbs", 11_362_000, "v")];
    let found = scan_plan(&card, &plan, &no_switch(), &|_| {}).await.unwrap();
    let ids: std::collections::HashSet<_> = found.iter().map(|c| &c.id).collect();
    assert!(found.len() == 4 && ids.len() == 4, "{ids:?}");
}

/// The same transponder, polarisation and programme on two satellites are two channels, each kept with its input;
/// without a switch ids and tunings are what they always were.
#[tokio::test]
async fn the_same_transponder_on_two_satellites_never_clashes() {
    let card = Card { air: HashMap::from([((11_362_000, "h"), mux(3, 4))]), ..Default::default() };
    let dish = two_dishes();
    let list = "11362000 h 27500000 19.2E\n11362000 h 27500000 13e";
    let plan = parse_transponders("dvbs", list, &dish).unwrap();
    let told = Mutex::new(Vec::new());
    let found = scan_plan(&card, &plan, &dish, &|p: Progress| told.lock().unwrap().push(p.message)).await.unwrap();
    let ids: Vec<_> = found.iter().map(|c| c.id.as_str()).collect();
    assert_eq!(ids, ["11362000h@1-3", "11362000h@1-4", "11362000h@2-3", "11362000h@2-4"]);
    assert_eq!(told.into_inner().unwrap()[..2], ["11362.0 MHz, 19.2E", "11362.0 MHz, 13E"]);
    assert_eq!(parse_locator(&found[2].locator).unwrap().0.input, "2");

    let plan = parse_transponders("dvbs", "11362000 h 27500000", &no_switch()).unwrap();
    let found = scan_plan(&card, &plan, &no_switch(), &|_| {}).await.unwrap();
    assert_eq!((found[0].id.as_str(), found[0].locator.as_str()), ("11362000h-3", "dvbs:11362000:0:27500000:h::3"));
}

#[test]
fn a_channels_file_says_which_input_each_channel_is_on() {
    let file = |sat: &str| format!("[One]\nFREQUENCY = 11362000\nPOLARIZATION = HORIZONTAL\nSERVICE_ID = 3\n{sat}");
    let got = parse_channels_conf("dvbs2", &file("SAT_NUMBER = 1"), &two_dishes()).unwrap();
    assert_eq!((got[0].id.as_str(), parse_locator(&got[0].locator).unwrap().0.input.as_str()), ("11362000h@2-3", "2"));
    for wrong in ["", "SAT_NUMBER = 4", "SAT_NUMBER = x"] {
        let e = parse_channels_conf("dvbs2", &file(wrong), &two_dishes()).unwrap_err().to_string();
        assert!(e.contains("SAT_NUMBER") && e.contains("One"), "{e}");
    }
    assert_eq!(parse_channels_conf("dvbs2", &file("SAT_NUMBER = 1"), &no_switch()).unwrap()[0].id, "11362000-3");
}

#[test]
fn dish_settings_are_checked_while_the_form_is_open() {
    let sat = |more: &[(&str, &str)]| {
        let mut c = cfg(&[("system", "dvbs2"), ("dishSwitch", "switch4"), ("dishInputs", "1 19.2E\n2 13E")]);
        c.options.extend(more.iter().map(|(k, v)| (k.to_string(), v.to_string())));
        check_dish(&c)
    };
    assert!(sat(&[]).is_ok() && sat(&[("transponders", "11362000 h 22000000 13E")]).is_ok());
    let e = sat(&[("transponders", "11362000 h 22000000 28.2E")]).unwrap_err().to_string();
    assert!(e.contains("28.2E") && e.contains("inputs 1 to 4"), "{e}");
    assert!(sat(&[("transponders", "11362000 h 22000000")]).unwrap_err().to_string().contains("several satellites"));
    assert!(sat(&[("dishInputs", "5 19.2E")]).is_err());
    // An aerial has no dish, whatever is left in the settings.
    assert!(sat(&[("system", "dvbt"), ("dishInputs", "5 19.2E")]).is_ok());
}

#[tokio::test]
async fn a_card_in_use_ends_the_scan() {
    let card = Card { busy: 482_000_000, ..Default::default() };
    let plan = [at("dvbt", 474_000_000, ""), at("dvbt", 482_000_000, ""), at("dvbt", 490_000_000, "")];
    assert!(matches!(scan_plan(&card, &plan, &no_switch(), &|_| {}).await, Err(Error::Busy)));
    assert_eq!(card.asked.lock().unwrap().len(), 2);
}

#[tokio::test]
async fn a_kept_channel_without_a_signal_says_what_was_measured() {
    let ch = Channel { locator: at("dvbs", 11_362_000, "h").locator(3), ..Default::default() };
    let e = open_program(&Card::default(), &ch).await.err().unwrap().to_string();
    assert_eq!(e, "no signal on 11362.0 MHz: the tuner found no signal (signal quality 12%)");
}

#[test]
fn band_plans() {
    let atsc = band_plan("atsc", 0).unwrap();
    assert!(
        atsc[0].frequency == 57_000_000 && atsc.last().unwrap().frequency == 605_000_000,
        "ATSC RF 2 and 36: {} {}",
        atsc[0].frequency,
        atsc.last().unwrap().frequency
    );
    // RF 7 and RF 14 are known fixed points.
    assert!(atsc[5].frequency == 177_000_000 && atsc[12].frequency == 473_000_000, "{} {}", atsc[5].frequency, atsc[12].frequency);
    let dvbt = band_plan("dvbt", 8_000_000).unwrap();
    assert!(dvbt[0].frequency == 474_000_000 && dvbt[0].bandwidth == 8_000_000, "{:?}", dvbt[0]);
    assert!(band_plan("dvbs", 0).is_none());
}

#[test]
fn band_plans_for_every_system_have_channels() {
    for s in ["atsc", "qam-us", "dvbt", "dvbt2", "isdbt"] {
        assert!(!band_plan(s, 7_000_000).unwrap().is_empty(), "{s}");
    }
    // 7 MHz adds VHF band III before the UHF channels.
    assert_eq!(band_plan("dvbt", 7_000_000).unwrap()[0].frequency, 177_500_000);
}

#[test]
fn locator_round_trip() {
    let input = Tuning { system: "dvbs2".into(), frequency: 11_362_000, symbol_rate: 22_000_000, pol: "h".into(), ..Default::default() };
    let (got, prog) = parse_locator(&input.locator(7)).unwrap();
    assert!(got == input && prog == 7, "{got:?} {prog}");
    let switched = Tuning { input: "5.2".into(), ..input };
    assert_eq!(parse_locator(&switched.locator(7)).unwrap().0, switched);
    assert!(parse_locator("nonsense").is_err(), "bad locator");
}

#[test]
fn channels_conf() {
    let text = "[CHANNEL]\n\t# comment\n[News One]\n\tDELIVERY_SYSTEM = ATSC\n\tVCHANNEL = 5.1\n\tSERVICE_ID = 3\n\tFREQUENCY = 177000000\n[Locked]\n\tFREQUENCY = 177000000\n\tSERVICE_ID = 4\n\tCA_ID = 256\n";
    let got = parse_channels_conf("atsc", text, &no_switch()).unwrap();
    assert!(
        got.len() == 2 && got[0].name == "News One" && got[0].number == "5.1" && got[0].program == 3 && got[0].encrypted.is_empty(),
        "{got:?}"
    );
    assert!(!got[1].encrypted.is_empty(), "CA_ID must mark the channel");
    let zap = parse_channels_conf("atsc", "KIDS:177000000:8VSB:49:52:3\n", &no_switch()).unwrap();
    assert!(zap.len() == 1 && zap[0].name == "KIDS" && zap[0].program == 3, "{zap:?}");
    let tp = parse_transponders("dvbs2", "11362000 h 22000000\n# note\n12187000 v 27500000\n", &no_switch()).unwrap();
    assert!(tp.len() == 2 && tp[1].pol == "v" && tp[1].symbol_rate == 27_500_000, "{tp:?}");
    assert!(parse_transponders("dvbs2", "abc", &no_switch()).is_err(), "bad line");
    assert!(parse_transponders("dvbc", "", &no_switch()).is_err(), "empty list");
    // Cable lists are in kHz.
    assert_eq!(parse_transponders("dvbc", "346000 6900000", &no_switch()).unwrap()[0].frequency, 346_000_000);
}

#[test]
fn lnb_chooses_the_oscillator() {
    let d = Dvb::new(Config::default(), Env::default(), 0);
    let low = Tuning { frequency: 11_362_000, ..Default::default() };
    let high = Tuning { frequency: 12_187_000, ..Default::default() };
    assert_eq!(d.lnb(&low), (11_362_000 - 9_750_000, false));
    assert_eq!(d.lnb(&high), (12_187_000 - 10_600_000, true));
}

/// The form's settings as a person first sees them: what each starts at, and what can be chosen.
#[test]
fn the_settings_start_where_the_form_says() {
    let env = Env::default();
    let all = crate::tuner::drivers(&env);
    let field = |driver: &str, name: &str| {
        let d = all.iter().find(|d| d.id == driver).unwrap();
        let f = d.fields.iter().find(|f| f.key == name).unwrap_or_else(|| panic!("{driver} has no {name}"));
        (f.default.clone(), f.options.clone())
    };
    let systems = ["atsc", "qam-us", "dvbt", "dvbt2", "dvbc", "dvbs", "dvbs2", "isdbt"];
    assert_eq!(field("dvb", "system"), ("atsc".into(), systems.map(String::from).into()));
    assert_eq!(field("dvb", "bandwidth"), ("8".into(), ["6", "7", "8"].map(String::from).into()));
    assert_eq!(field("v4l2", "standard"), (String::new(), ["", "ntsc", "pal", "secam"].map(String::from).into()));
    for (driver, name, at) in [
        ("dvb", "lnbLow", "9750000"),
        ("dvb", "lnbHigh", "10600000"),
        ("dvb", "lnbSwitch", "11700000"),
        ("dvb", "dishSwitch", "none"),
        ("bda", "dishSwitch", "none"),
        ("v4l2", "device", "/dev/video0"),
        ("v4l2", "input", "0"),
    ] {
        assert_eq!(field(driver, name).0, at, "{driver} {name}");
    }
}

/// What a person chose decides what is scanned and how a satellite dish is asked.
#[test]
fn the_settings_do_what_they_say() {
    let with = |o: &[(&str, &str)]| {
        let options = o.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
        Dvb::new(Config { options, ..Default::default() }, Env::default(), 0)
    };
    let wide = with(&[("system", "dvbt")]).plan().unwrap();
    assert!(wide[0].bandwidth == 8_000_000 && wide[0].frequency == 474_000_000, "8 MHz unless something else is chosen");
    let narrow = with(&[("system", "dvbt2"), ("bandwidth", "7")]).plan().unwrap();
    assert!(narrow.iter().all(|t| t.system == "dvbt2" && t.bandwidth == 7_000_000) && narrow[0].frequency == 177_500_000);
    assert!(with(&[("system", "smoke")]).plan().is_err());
    let dish = with(&[("system", "dvbs2"), ("lnbLow", "9000000"), ("lnbHigh", "10000000"), ("lnbSwitch", "11000000")]);
    let at = |frequency| dish.lnb(&Tuning { frequency, ..Default::default() });
    assert_eq!((at(10_900_000), at(11_100_000)), ((1_900_000, false), (1_100_000, true)));
}

#[test]
fn the_driver_checks_its_settings() {
    let mk = |o: &[(&str, &str)]| {
        crate::tuner::new_source(
            "dvb",
            Config { options: o.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect(), ..Default::default() },
            Env::default(),
        )
    };
    if cfg!(target_os = "linux") {
        assert!(mk(&[("system", "atsc")]).is_ok());
        assert!(mk(&[("system", "nope")]).is_err());
        assert!(mk(&[("system", "atsc"), ("adapter", "300")]).is_err());
        assert!(mk(&[("system", "dvbs2")]).is_ok());
    } else {
        assert!(mk(&[("system", "atsc")]).is_err(), "DVB is Linux only");
    }
}
