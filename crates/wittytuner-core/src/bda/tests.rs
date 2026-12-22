// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 WittyWilla and contributors

use super::*;
use crate::dvb::parse_locator;

fn tuning(system: &str, frequency: i64, modulation: &str) -> Tuning {
    Tuning { system: system.into(), frequency, symbol_rate: 27_500_000, modulation: modulation.into(), ..Default::default() }
}

#[test]
fn every_system_has_something_to_try_and_what_worked_comes_first() {
    for s in SYSTEMS {
        assert!(!tries(&tuning(s, 474_000_000, "")).is_empty(), "{s}");
    }
    let order = |t: &Tuning| tries(t).into_iter().map(|t| t.modulation).collect::<Vec<_>>();
    assert_eq!(order(&tuning("dvbc", 346_000_000, "")), ["qam256", "qam64", "qam128"]);
    assert_eq!(order(&tuning("dvbc", 346_000_000, "qam64")), ["qam64", "qam256", "qam128"]);
    // The modulation that locked is kept with the channel.
    let kept = tuning("dvbs2", 11_362_000, "qpsk").locator(9);
    assert_eq!(order(&parse_locator(&kept).unwrap().0), ["qpsk", "8psk"]);
}

#[test]
fn us_channels_are_numbered() {
    assert_eq!(us_channel("atsc", 57_000_000), Some(2));
    assert_eq!(us_channel("atsc", 605_000_000), Some(36));
    assert_eq!(us_channel("qam-us", 219_000_000), Some(23));
    assert_eq!(us_channel("qam-us", 651_000_000), Some(100));
    assert_eq!(us_channel("atsc", 1), None);
    assert_eq!(us_channel("dvbt", 474_000_000), None);
}

#[test]
fn a_tuning_a_card_cannot_be_asked_for_is_refused() {
    assert!(check(&tuning("dvbs", 11_362_000, "")).is_ok());
    assert_eq!(khz(&tuning("dvbs", 11_362_000, "")), 11_362_000);
    assert_eq!(khz(&tuning("dvbt", 474_000_000, "")), 474_000);
    for t in [
        tuning("isdbt", 473_142_857, ""),
        tuning("dvbt", 0, ""),
        tuning("dvbt", -5, ""),
        tuning("dvbs", i64::MAX, ""),
        Tuning { symbol_rate: 0, ..tuning("dvbc", 346_000_000, "") },
        Tuning { symbol_rate: i64::MAX, ..tuning("dvbt", 474_000_000, "") },
    ] {
        assert!(check(&t).is_err(), "{t:?}");
    }
}

#[test]
fn the_driver_is_for_windows_and_checks_its_settings() {
    let d = drivers().remove(0);
    assert!(d.id == "bda" && d.platforms == ["windows"] && d.scans && !d.planned);
    let build = d.build.unwrap();
    let with = |k: &str, v: &str| Config {
        name: "Card".into(),
        options: [("system".to_string(), "atsc".to_string()), (k.into(), v.into())].into(),
    };
    assert!(build(with("device", ""), Env::default()).is_ok());
    assert!(build(with("system", "isdbt"), Env::default()).is_err());
    assert!(build(with("device", "a\nb"), Env::default()).is_err());
}

#[tokio::test]
async fn an_encrypted_channel_is_never_tuned() {
    let b = Bda { cfg: Config::default() };
    let ch = Channel { encrypted: "marked".into(), locator: tuning("dvbt", 474_000_000, "").locator(1), ..Default::default() };
    assert!(matches!(b.open(&ch).await, Err(Error::Encrypted(_))));
}

/// On a shared cable the card sees only the user band, in the low band at 13 V, whatever the transponder is.
#[test]
fn a_shared_cable_is_tuned_at_the_user_bands_frequency() {
    let options = [("dishSwitch", "jess"), ("userBand", "1"), ("userBandFrequency", "2096")];
    let cfg = Config { options: options.map(|(k, v)| (k.to_string(), v.to_string())).into(), ..Default::default() };
    let t = Tuning { pol: "h".into(), ..tuning("dvbs2", 12_187_000, "8psk") };
    let feed = Dish::of(&cfg).unwrap().feed(&t).unwrap();
    let ((low, high, split), seen) = as_windows_sees(&t, Some(&feed), dish::lnb_settings(&cfg));
    assert_eq!((seen.frequency - low, low == high, seen.frequency < split, seen.pol.as_str()), (2_096_000, true, true, "v"));
    let plain = Dish::of(&Config::default()).unwrap().feed(&t).unwrap();
    assert_eq!(as_windows_sees(&t, Some(&plain), (1, 2, 3)), ((1, 2, 3), t));
}
