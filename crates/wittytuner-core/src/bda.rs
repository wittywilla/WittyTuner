// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 WittyWilla and contributors

//! Digital tuner cards and USB sticks on Windows, through Microsoft's Broadcast Driver Architecture. The
//! COM filter graph is in `win` (Windows only); what to try and in which order is here, so it can be tested
//! anywhere. Plans, scans and kept tunings are the Linux driver's (`dvb`). Built from Microsoft's
//! documentation and not yet tried with a real card.

use std::time::Duration;

use async_trait::async_trait;

use crate::dish::{self, Dish, Feed};
use crate::dvb::{
    Frontend, TuneError, Tuning, band_plan, check_dish, is_satellite, needs_transponders, open_program, plan_of, scan_plan, with_dish,
};
use crate::error::{Error, Result};
use crate::tuner::{ByteStream, Channel, Config, Driver, Env, Field, Found, Info, ProgressFn, ScanOptions, Source, Stream};

#[cfg(test)]
mod tests;
#[cfg(windows)]
mod win;

/// The broadcast systems Windows' network providers tune.
const SYSTEMS: [&str; 7] = ["atsc", "qam-us", "dvbt", "dvbt2", "dvbc", "dvbs", "dvbs2"];

/// The drivers this module registers.
pub fn drivers() -> Vec<Driver> {
    vec![
        Driver::new(
            "bda",
            "Windows digital tuner (DVB-T/T2/C/S/S2, ATSC, cable)",
            "untested",
            "Tuner cards and USB sticks on this Windows machine, through the card's own Windows driver. Built from Microsoft's documentation and not yet tried with a real card. Dish switches (DiSEqC), shared cables (Unicable, JESS) and dish motors work only with cards whose Windows driver has Microsoft's standard way of sending dish commands; a card that lacks it says so when it tunes.",
            vec![
                Field::new("device", "Tuner", "text").help("Search finds these. Empty is the first tuner Windows lists."),
                Field::new("system", "Broadcast system", "select").required().default_value("atsc").options(&SYSTEMS),
                Field::new("bandwidth", "Bandwidth (MHz)", "select").default_value("8").options(&["6", "7", "8"]).help("DVB-T and DVB-T2."),
                Field::new("transponders", "Satellite and cable transponders", "textarea").example("11362000 h 22000000").help(
                    "One per line: kHz, h or v, symbol rate, then the dish input if there are several. For cable: kHz, then symbol rate. The rate is in symbols per second. No lists are included.",
                ),
            ]
            .into_iter()
            .chain(dish::fields())
            .collect(),
            |c, _| {
                if !SYSTEMS.contains(&c.opt("system")) {
                    return Err(Error::msg("unknown broadcast system"));
                }
                if c.opt("device").len() > 1000 || c.opt("device").contains(['\r', '\n', '\0']) {
                    return Err(Error::msg("that tuner name cannot be used"));
                }
                check_dish(&c)?;
                Ok(Box::new(Bda { cfg: c }))
            },
        )
        .on(&["windows"])
        .scanning(),
    ]
}

/// A tuner of this Windows machine.
pub struct Bda {
    cfg: Config,
}

impl Bda {
    /// What the dish needs, for a satellite tuning.
    fn feed(&self, t: &Tuning) -> Result<Option<Feed>> {
        if is_satellite(&t.system) { Dish::of(&self.cfg)?.feed(t).map(Some) } else { Ok(None) }
    }
}

/// The modulations to try for a tuning, the one that is known or likeliest first. Windows' drivers have no
/// "work it out" setting as Linux's have.
fn tries(t: &Tuning) -> Vec<Tuning> {
    let all: &[&str] = match t.system.as_str() {
        "atsc" => &["vsb8"],
        "qam-us" => &["qam256", "qam64"],
        "dvbc" => &["qam256", "qam64", "qam128"],
        "dvbs" => &["qpsk"],
        "dvbs2" => &["8psk", "qpsk"],
        _ => &[""], // the broadcast itself says
    };
    let mut order: Vec<&str> = all.to_vec();
    order.sort_by_key(|m| *m != t.modulation); // stable
    order.into_iter().map(|m| Tuning { modulation: m.into(), ..t.clone() }).collect()
}

/// The US broadcast or cable channel at a frequency, which the ATSC providers want beside it.
#[cfg_attr(not(any(windows, test)), allow(dead_code))]
fn us_channel(system: &str, frequency: i64) -> Option<i64> {
    let numbers: Vec<i64> = match system {
        "atsc" => (2..=36).collect(),
        "qam-us" => (2..=94).chain(100..=135).collect(),
        _ => return None,
    };
    let plan = band_plan(system, 0)?;
    numbers.into_iter().zip(plan).find(|(_, t)| (t.frequency - frequency).abs() < 1_000_000).map(|(n, _)| n)
}

/// A tuning's frequency in kHz, as BDA takes it. Satellite ones are kept in kHz already.
fn khz(t: &Tuning) -> i64 {
    if is_satellite(&t.system) { t.frequency } else { t.frequency / 1000 }
}

/// Whether a tuning is one a card could be asked for.
fn check(t: &Tuning) -> Result<()> {
    let fits = |v: i64| (0..=i64::from(i32::MAX)).contains(&v);
    if !SYSTEMS.contains(&t.system.as_str()) {
        return Err(Error::msg("unknown broadcast system"));
    }
    if khz(t) <= 0 || !fits(khz(t)) || !fits(t.symbol_rate) || !fits(t.bandwidth) {
        return Err(Error::msg("bad tuning"));
    }
    if needs_transponders(&t.system) && t.symbol_rate < 1000 {
        return Err(Error::msg("this channel's tuning has no symbol rate"));
    }
    Ok(())
}

/// The LNB Windows is told of when several receivers share one cable. The LNB does the tuning then, and the
/// card only ever sees the user band: this turns that into a carrier Windows takes off again, in the low band
/// whatever the user band is.
#[cfg_attr(not(any(windows, test)), allow(dead_code))]
const SHARED_LNB: (i64, i64, i64) = (9_750_000, 9_750_000, 12_700_000);

/// What Windows is asked for: the LNB, and the tuning as the card must see it.
#[cfg_attr(not(any(windows, test)), allow(dead_code))]
fn as_windows_sees(t: &Tuning, feed: Option<&Feed>, lnb: (i64, i64, i64)) -> ((i64, i64, i64), Tuning) {
    match feed {
        Some(f) if f.shared => (SHARED_LNB, Tuning { frequency: SHARED_LNB.0 + f.khz, pol: "v".into(), ..t.clone() }),
        _ => (lnb, t.clone()),
    }
}

#[async_trait]
impl Frontend for Bda {
    #[cfg(windows)]
    async fn open_tuned(&self, t: &Tuning, wait: Duration) -> std::result::Result<(ByteStream, Tuning), TuneError> {
        check(t)?;
        let feed = self.feed(t)?;
        let (lnb, seen) = as_windows_sees(t, feed.as_ref(), dish::lnb_settings(&self.cfg));
        let device = self.cfg.opt("device").trim().to_owned();
        let (stream, got) = win::open_tuned(win::Ask { device, lnb, tries: tries(&seen), wait, feed }).await?;
        // Kept as it was asked for: what the card saw is another receiver's business on a shared cable.
        Ok((stream, Tuning { modulation: got.modulation, ..t.clone() }))
    }

    #[cfg(not(windows))]
    async fn open_tuned(&self, t: &Tuning, _wait: Duration) -> std::result::Result<(ByteStream, Tuning), TuneError> {
        check(t)?;
        let _ = (tries(t), self.feed(t)?);
        Err(Error::msg("these tuner cards are read through Windows").into())
    }
}

#[async_trait]
impl Source for Bda {
    fn info(&self) -> Info {
        Info {
            driver: "bda".into(),
            name: self.cfg.name.clone(),
            max_streams: 1,
            detail: with_dish(format!("Windows tuner, {}", self.cfg.opt("system")), &self.cfg),
            ..Default::default()
        }
    }

    /// Nothing is known before a scan.
    async fn channels(&self) -> Result<Vec<Channel>> {
        Ok(Vec::new())
    }

    async fn scan(&self, _o: ScanOptions, progress: ProgressFn<'_>) -> Result<Vec<Channel>> {
        scan_plan(self, &plan_of(&self.cfg)?, &Dish::of(&self.cfg)?, progress).await
    }

    async fn open(&self, ch: &Channel) -> Result<Stream> {
        open_program(self, ch).await
    }
}

/// Looks for digital tuners on this machine.
pub async fn discover(_env: Env) -> Vec<Found> {
    #[cfg(windows)]
    {
        win::discover().await
    }
    #[cfg(not(windows))]
    {
        Vec::new()
    }
}
