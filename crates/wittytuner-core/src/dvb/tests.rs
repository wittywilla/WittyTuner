// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 WittyWilla and contributors

//! Ports of TestBandPlans, TestLocatorRoundTrip and TestChannelsConf (tuner_test.go).

use super::*;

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
    assert!(parse_locator("nonsense").is_err(), "bad locator");
}

#[test]
fn channels_conf() {
    let text = "[CHANNEL]\n\t# comment\n[News One]\n\tDELIVERY_SYSTEM = ATSC\n\tVCHANNEL = 5.1\n\tSERVICE_ID = 3\n\tFREQUENCY = 177000000\n[Locked]\n\tFREQUENCY = 177000000\n\tSERVICE_ID = 4\n\tCA_ID = 256\n";
    let got = parse_channels_conf("atsc", text);
    assert!(
        got.len() == 2 && got[0].name == "News One" && got[0].number == "5.1" && got[0].program == 3 && got[0].encrypted.is_empty(),
        "{got:?}"
    );
    assert!(!got[1].encrypted.is_empty(), "CA_ID must mark the channel");
    let zap = parse_channels_conf("atsc", "KIDS:177000000:8VSB:49:52:3\n");
    assert!(zap.len() == 1 && zap[0].name == "KIDS" && zap[0].program == 3, "{zap:?}");
    let tp = parse_transponders("dvbs2", "11362000 h 22000000\n# note\n12187000 v 27500000\n").unwrap();
    assert!(tp.len() == 2 && tp[1].pol == "v" && tp[1].symbol_rate == 27_500_000, "{tp:?}");
    assert!(parse_transponders("dvbs2", "abc").is_err(), "bad line");
    assert!(parse_transponders("dvbc", "").is_err(), "empty list");
    // Cable lists are in kHz.
    assert_eq!(parse_transponders("dvbc", "346000 6900000").unwrap()[0].frequency, 346_000_000);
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
