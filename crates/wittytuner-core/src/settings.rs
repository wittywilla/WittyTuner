// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 WittyWilla and contributors

//! The checks every driver's settings get before a source is made from them: a choice is one of the list's,
//! a number is a number in range, and nothing typed is without end. Forms draw the same fields, but a value
//! can also come from a route or a stored file, so it is checked here.

use crate::error::{Error, Result};
use crate::tuner::{Config, Driver, Field};

/// The longest one-line setting.
pub const MAX_VALUE: usize = 4096;
/// The longest setting of many lines: a channels file is the big one.
pub const MAX_TEXT: usize = 1 << 20;
/// The most settings one tuner keeps.
pub const MAX_OPTIONS: usize = 64;

/// The values a number may have. What isn't listed is any number from 0 to a thousand million.
fn range(driver: &str, key: &str) -> (f64, f64) {
    match (driver, key) {
        ("dvb", "adapter") => (0.0, 255.0),
        // LNB oscillators and the switch between them, in kHz.
        (_, "lnbLow" | "lnbHigh" | "lnbSwitch") => (1.0, 30_000_000.0),
        ("v4l2", "input") => (0.0, 63.0),
        ("dshow", "crossbar") => (0.0, 15.0),
        ("avfoundation", "framerate") => (1.0, 240.0),
        _ => (0.0, 1e9),
    }
}

fn check_field(driver: &str, f: &Field, value: &str) -> Result<()> {
    let wrong = |why: String| Err(Error::msg(format!("{}: {why}", f.label)));
    let max = if f.kind == "textarea" { MAX_TEXT } else { MAX_VALUE };
    if value.len() > max {
        return wrong("that is too long".into());
    }
    if f.kind != "textarea" && value.chars().any(char::is_control) {
        return wrong("that has characters that can't be used".into());
    }
    if value.is_empty() {
        return Ok(());
    }
    match f.kind.as_str() {
        // The dish connection says what is wrong in its own words (`Dish::of`).
        "select" if f.key != "dishSwitch" && !f.options.iter().any(|o| o == value) => wrong("choose one from the list".into()),
        "toggle" if !matches!(value, "0" | "1" | "true" | "false") => wrong("that is on or off".into()),
        // The demo tuner checks its own numbers, with its own words.
        "number" if driver != "demo" => {
            let (low, high) = range(driver, &f.key);
            match value.trim().parse::<f64>() {
                Ok(n) if n.is_finite() && n >= low && n <= high => Ok(()),
                _ => wrong(format!("a number from {low} to {high}")),
            }
        }
        _ => Ok(()),
    }
}

/// Checks a tuner's settings against its driver's fields.
pub fn check(driver: &Driver, cfg: &Config) -> Result<()> {
    if cfg.options.len() > MAX_OPTIONS || cfg.options.iter().any(|(k, v)| k.len() > 64 || v.len() > MAX_TEXT) {
        return Err(Error::msg("there are too many settings, or one is too long"));
    }
    driver.fields.iter().try_for_each(|f| check_field(&driver.id, f, cfg.opt(&f.key)))
}

/// Whether an on/off setting is on.
pub fn on(value: &str) -> bool {
    matches!(value, "1" | "true")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tuner::{Env, drivers};

    fn check_of(driver: &str, options: &[(&str, &str)]) -> Result<()> {
        let d = drivers(&Env::default()).into_iter().find(|d| d.id == driver).expect("a driver");
        let options = options.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
        check(&d, &Config { options, ..Default::default() })
    }

    #[test]
    fn choices_numbers_and_lengths_are_held_to_their_field() {
        assert!(check_of("dvb", &[("system", "dvbt2"), ("bandwidth", "7")]).is_ok());
        for (k, v) in [("system", "fm"), ("bandwidth", "9"), ("lnbLow", "0"), ("lnbHigh", "-1"), ("adapter", "256")] {
            assert!(check_of("dvb", &[(k, v)]).is_err(), "{k}={v}");
        }
        for (k, v) in [("input", "64"), ("input", "one"), ("standard", "hd"), ("interlaced", "maybe"), ("audio", "hw:1\n")] {
            assert!(check_of("v4l2", &[(k, v)]).is_err(), "{k}={v:?}");
        }
        let long = "x".repeat(MAX_VALUE + 1);
        assert!(check_of("network", &[("address", &long)]).is_err());
    }
}
