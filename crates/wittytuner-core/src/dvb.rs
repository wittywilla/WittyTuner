// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 WittyWilla and contributors

//! Linux DVB: tuner cards and USB sticks under /dev/dvb. The ioctls are in `sys` (Linux only); band
//! plans and channel files are here, so they can be tested anywhere. Built from the kernel's DVB API
//! documentation and not yet tried with real hardware.

use std::collections::HashMap;
use std::sync::LazyLock;
use std::time::Duration;

use async_trait::async_trait;
use regex::Regex;

use crate::dish::{self, Dish};
use crate::error::{EncryptedError, Error, Result};
use crate::mpegts::ProgramFilter;
use crate::network::first_non_empty;
use crate::scanmux::scan_mux;
use crate::tuner::{
    ByteStream, Channel, Config, Driver, Env, Field, Found, Info, Progress, ProgressFn, ScanOptions, Source, Stream, guarded,
};

/// Why a tuner that heard nothing says so.
const NO_LOCK: &str = "the tuner found no signal";

#[cfg(target_os = "linux")]
pub(crate) mod sys;
#[cfg(test)]
mod tests;

/// The drivers this module registers.
pub fn drivers() -> Vec<Driver> {
    vec![
        Driver::new(
            "dvb",
            "Linux DVB (DVB-T/T2/C/S/S2, ATSC, ISDB-T)",
            "untested",
            "Tuner cards and USB sticks on this Linux machine. Built from the kernel's documentation and not yet tried with real hardware, dish switches (DiSEqC), shared cables (Unicable, JESS) and dish motors included.",
            vec![
                Field::new("adapter", "Adapter", "number").default_value("0").help("0 for /dev/dvb/adapter0."),
                Field::new("system", "Broadcast system", "select")
                    .required()
                    .default_value("atsc")
                    .options(&["atsc", "qam-us", "dvbt", "dvbt2", "dvbc", "dvbs", "dvbs2", "isdbt"]),
                Field::new("bandwidth", "Bandwidth (MHz)", "select").default_value("8").options(&["6", "7", "8"]).help("DVB-T and DVB-T2."),
                Field::new("channelsConf", "Channels file (dvbv5 or zap format)", "textarea")
                    .help("Optional: paste the output of dvbv5-scan instead of scanning here."),
                Field::new("transponders", "Satellite and cable transponders", "textarea").example("11362000 h 22000000").help(
                    "One per line: kHz, h or v, symbol rate, then the dish input if there are several. For cable: kHz, then symbol rate. The rate is in symbols per second. No lists are included.",
                ),
            ]
            .into_iter()
            .chain(dish::fields())
            .collect(),
            |c, e| {
                let a: i64 = first_non_empty(&[c.opt("adapter"), "0"])
                    .parse()
                    .ok()
                    .filter(|a| (0..=255).contains(a))
                    .ok_or_else(|| Error::msg("the adapter is a number such as 0"))?;
                let sys = c.opt("system");
                if band_plan(sys, 0).is_none() && !needs_transponders(sys) {
                    return Err(Error::msg("unknown broadcast system"));
                }
                check_dish(&c)?;
                Ok(Box::new(Dvb { cfg: c, env: e, adapter: a }))
            },
        )
        .on(&["linux"])
        .scanning(),
    ]
}

/// Whether a system is scanned from the owner's own list rather than a band plan.
pub fn needs_transponders(system: &str) -> bool {
    is_satellite(system) || system == "dvbc"
}

/// What a channel needs to be found again. Frequency is in Hz; for satellite, kHz as broadcasters publish
/// it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Tuning {
    /// The broadcast system.
    pub system: String,
    /// Hz (kHz for satellite).
    pub frequency: i64,
    /// Hz.
    pub bandwidth: i64,
    /// Symbols per second.
    pub symbol_rate: i64,
    /// h or v, for satellite.
    pub pol: String,
    /// Modulation, where the band plan says.
    pub modulation: String,
    /// The dish switch's input or motor's position, for satellite. "" without a switch.
    pub input: String,
}

impl Tuning {
    /// How a tuning is kept with a channel.
    pub fn locator(&self, program: i64) -> String {
        let Tuning { system, frequency, bandwidth, symbol_rate, pol, modulation, input } = self;
        let mut s = format!("{system}:{frequency}:{bandwidth}:{symbol_rate}:{pol}:{modulation}:{program}");
        if !input.is_empty() {
            s.push(':');
            s.push_str(input);
        }
        s
    }

    /// A channel's id on this multiplex. One satellite frequency can carry two multiplexes, told apart by
    /// polarisation, and two satellites can use the same one, told apart by the dish's input.
    fn channel_id(&self, program: impl std::fmt::Display) -> String {
        let at = if self.input.is_empty() { "" } else { "@" };
        format!("{}{}{at}{}-{program}", self.frequency, self.pol, self.input)
    }
}

/// Reads a kept tuning back.
pub fn parse_locator(s: &str) -> Result<(Tuning, i64)> {
    let bad = || Error::msg("bad tuning");
    let p: Vec<&str> = s.split(':').collect();
    if !(7..=8).contains(&p.len()) {
        return Err(bad());
    }
    let n = |x: &str| x.parse::<i64>().map_err(|_| bad());
    Ok((
        Tuning {
            system: p[0].into(),
            frequency: n(p[1])?,
            bandwidth: n(p[2])?,
            symbol_rate: n(p[3])?,
            pol: p[4].into(),
            modulation: p[5].into(),
            input: p.get(7).copied().unwrap_or_default().into(),
        },
        n(p[6])?,
    ))
}

/// The standard channel-to-frequency formulas, not lists of stations: they say where a channel could be,
/// and a scan finds what is there. `bw` is in Hz. `None` for a system that has no band plan.
pub fn band_plan(system: &str, bw: i64) -> Option<Vec<Tuning>> {
    Some(match system {
        // US and Canada RF 2-36 (repacked band).
        "atsc" => rf_plan("atsc", "vsb8", 6_000_000, us_vhf_uhf(36)),
        // US cable channels 2-135 as HRC-free standard plan.
        "qam-us" => {
            let mut f = us_vhf_uhf(13);
            f.extend((14..=22).map(|ch| 123_000_000 + (ch - 14) * 6_000_000));
            f.extend((23..=94).map(|ch| 219_000_000 + (ch - 23) * 6_000_000));
            f.extend((100..=135).map(|ch| 651_000_000 + (ch - 100) * 6_000_000));
            rf_plan("qam-us", "qam256", 6_000_000, f)
        }
        "dvbt" => rf_plan("dvbt", "", bw, europe_uhf(bw)),
        "dvbt2" => rf_plan("dvbt2", "", bw, europe_uhf(bw)),
        // Japan UHF 13-62: centre 473.143 MHz + 6 MHz per channel.
        "isdbt" => rf_plan("isdbt", "", 6_000_000, (13..=62).map(|ch| 473_142_857 + (ch - 13) * 6_000_000).collect()),
        _ => return None,
    })
}

fn us_vhf_uhf(last: i64) -> Vec<i64> {
    (2..=last)
        .map(|ch| match ch {
            ..=4 => 57_000_000 + (ch - 2) * 6_000_000,
            5..=6 => 79_000_000 + (ch - 5) * 6_000_000,
            7..=13 => 177_000_000 + (ch - 7) * 6_000_000,
            _ => 473_000_000 + (ch - 14) * 6_000_000,
        })
        .collect()
}

fn europe_uhf(bw: i64) -> Vec<i64> {
    let mut f = Vec::new();
    if bw == 7_000_000 {
        // VHF band III 7 MHz, as Australia and parts of Europe use.
        f.extend((5..=12).map(|ch| 177_500_000 + (ch - 5) * 7_000_000));
    }
    // UHF 21-48 in the post-700 MHz band plan: 474 MHz + 8 MHz per channel.
    f.extend((21..=48).map(|ch| 474_000_000 + (ch - 21) * 8_000_000));
    f
}

fn rf_plan(system: &str, modulation: &str, bw: i64, freqs: Vec<i64>) -> Vec<Tuning> {
    freqs
        .into_iter()
        .map(|f| Tuning { system: system.into(), frequency: f, bandwidth: bw, modulation: modulation.into(), ..Default::default() })
        .collect()
}

/// The most transponders one tuner lists.
pub const MAX_TRANSPONDERS: usize = 500;

/// Reads the owner's own list: "11362000 h 22000000", then the dish input or satellite if there are several.
pub fn parse_transponders(system: &str, text: &str, dish: &Dish) -> Result<Vec<Tuning>> {
    let mut out = Vec::new();
    for line in text.split('\n') {
        let f: Vec<&str> = line.split_whitespace().collect();
        if f.is_empty() || f[0].starts_with('#') {
            continue;
        }
        let mut t = Tuning { system: system.into(), ..Default::default() };
        let v: i64 = f[0].parse().ok().filter(|v| *v > 0).ok_or_else(|| Error::msg(format!("could not read the frequency in {line:?}")))?;
        t.frequency = v;
        let rate = if system == "dvbc" {
            t.frequency = v * 1000;
            if f.len() < 2 {
                return Err(Error::msg(format!("{line:?} needs a symbol rate")));
            }
            f[1]
        } else {
            if f.len() < 3 || (f[1] != "h" && f[1] != "v") {
                return Err(Error::msg(format!("{line:?} needs a polarisation (h or v) and a symbol rate")));
            }
            t.pol = f[1].into();
            t.input = dish.choose(&f[3..].join(" ")).map_err(|e| Error::msg(format!("{line:?}: {e}")))?;
            f[2]
        };
        t.symbol_rate = rate.parse().map_err(|_| Error::msg(format!("could not read the symbol rate in {line:?}")))?;
        if out.len() >= MAX_TRANSPONDERS {
            return Err(Error::msg("that is more transponders than one scan takes"));
        }
        out.push(t);
    }
    if out.is_empty() {
        return Err(Error::msg("add transponders first: this system cannot be scanned from a band plan"));
    }
    Ok(out)
}

static CONF_SECTION: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^\[(.+)\]$").expect("a fixed pattern"));

fn flush(system: &str, dish: &Dish, name: &str, cur: &mut Option<HashMap<String, String>>, out: &mut Vec<Channel>) -> Result<()> {
    if let Some(kv) = cur.take() {
        out.extend(channel_from_conf(system, dish, name, &kv)?);
    }
    Ok(())
}

/// Reads a file from dvbv5-scan (the [name] / key = value format) or the older colon-separated zap format.
/// Encrypted entries are kept, marked, so people can see why they do not play. With a dish switch the file must
/// say which input each satellite channel is on, in a way this dish has.
pub fn parse_channels_conf(system: &str, text: &str, dish: &Dish) -> Result<Vec<Channel>> {
    let mut out: Vec<Channel> = Vec::new();
    let mut cur: Option<HashMap<String, String>> = None;
    let mut name = String::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if let Some(m) = CONF_SECTION.captures(line) {
            flush(system, dish, &name, &mut cur, &mut out)?;
            name = m[1].to_string();
            cur = Some(HashMap::new());
            continue;
        }
        if let Some(kv) = cur.as_mut() {
            if let Some((k, v)) = line.split_once('=') {
                kv.insert(k.trim().to_uppercase(), v.trim().to_string());
            }
            continue;
        }
        // Zap format: name:frequency:...:video:audio:program
        let p: Vec<&str> = line.split(':').collect();
        if p.len() >= 4
            && let Ok(f) = p[1].parse::<i64>()
        {
            let last = p[p.len() - 1];
            let prog: i64 = last.parse().unwrap_or(0);
            let t = Tuning { system: system.into(), frequency: f, ..Default::default() };
            out.push(Channel {
                id: format!("{}-{last}", p[1]),
                name: p[0].into(),
                number: (out.len() + 1).to_string(),
                program: prog,
                locator: t.locator(prog),
                ..Default::default()
            });
        }
    }
    flush(system, dish, &name, &mut cur, &mut out)?;
    Ok(out)
}

fn channel_from_conf(system: &str, dish: &Dish, name: &str, kv: &HashMap<String, String>) -> Result<Option<Channel>> {
    let get = |k: &str| kv.get(k).map(String::as_str).unwrap_or("");
    let Some(f) = get("FREQUENCY").parse::<i64>().ok().filter(|f| *f > 0) else { return Ok(None) };
    let prog: i64 = get("SERVICE_ID").parse().unwrap_or(0);
    let mut t = Tuning {
        system: system.into(),
        frequency: f,
        symbol_rate: get("SYMBOL_RATE").parse().unwrap_or(0),
        bandwidth: get("BANDWIDTH_HZ").parse().unwrap_or(0),
        ..Default::default()
    };
    match get("POLARIZATION").to_uppercase().as_str() {
        "HORIZONTAL" => t.pol = "h".into(),
        "VERTICAL" => t.pol = "v".into(),
        _ => {}
    }
    if dish.switched() && is_satellite(system) {
        // The file counts the switch's inputs from 0.
        let named = get("SAT_NUMBER").parse::<u32>().map(|n| n.saturating_add(1).to_string()).unwrap_or_default();
        t.input = dish.choose(&named).map_err(|_| {
            Error::msg(format!(
                "the channels file doesn't say which dish input {name:?} is on, or names one this dish doesn't have: SAT_NUMBER is the input, counted from 0"
            ))
        })?;
    }
    let mut c = Channel {
        id: if t.input.is_empty() { format!("{}-{}", get("FREQUENCY"), get("SERVICE_ID")) } else { t.channel_id(get("SERVICE_ID")) },
        name: name.into(),
        number: get("VCHANNEL").into(),
        program: prog,
        locator: t.locator(prog),
        ..Default::default()
    };
    if let Some(ca) = kv.get("CA_ID") {
        c.checked = true;
        if !ca.is_empty() && ca != "0" {
            c.encrypted = "the channel file lists a conditional access system for it".into();
        }
    }
    Ok(Some(c))
}

/// A DVB adapter.
pub struct Dvb {
    cfg: Config,
    #[allow(dead_code)] // kept with the adapter for the tuning helpers; nothing reads it yet
    env: Env,
    adapter: i64,
}

/// Why a tuner could not be opened and tuned.
#[derive(Debug)]
pub(crate) enum TuneError {
    /// The tuner found no signal, and what it measured, if it says.
    #[cfg_attr(not(any(target_os = "linux", windows)), allow(dead_code))]
    NoLock(String),
    /// Anything else.
    Other(Error),
}

impl From<Error> for TuneError {
    fn from(e: Error) -> Self {
        TuneError::Other(e)
    }
}

impl Dvb {
    /// An adapter with these settings.
    pub fn new(cfg: Config, env: Env, adapter: i64) -> Self {
        Dvb { cfg, env, adapter }
    }

    /// What a scan should try.
    pub fn plan(&self) -> Result<Vec<Tuning>> {
        plan_of(&self.cfg)
    }

    /// What a satellite tuner is told: the difference between the transponder and the LNB's oscillator.
    pub fn lnb(&self, t: &Tuning) -> (i64, bool) {
        let (low, high, sw) = dish::lnb_settings(&self.cfg);
        if t.frequency >= sw { (t.frequency - high, true) } else { (t.frequency - low, false) }
    }
}

#[async_trait]
impl Frontend for Dvb {
    #[cfg(target_os = "linux")]
    async fn open_tuned(&self, t: &Tuning, wait: Duration) -> std::result::Result<(ByteStream, Tuning), TuneError> {
        Ok((linux::open_tuned(self, t, wait).await?, t.clone()))
    }

    #[cfg(not(target_os = "linux"))]
    async fn open_tuned(&self, _t: &Tuning, _wait: Duration) -> std::result::Result<(ByteStream, Tuning), TuneError> {
        Err(Error::msg("DVB tuner cards are read through Linux").into())
    }
}

/// The part of a tuner card that differs between systems: tuning it and reading the whole multiplex.
#[async_trait]
pub(crate) trait Frontend: Send + Sync {
    /// Tunes, waits for a signal and hands over the multiplex, with the tuning that worked: it can say more
    /// than the one asked for (a modulation that had to be tried).
    async fn open_tuned(&self, t: &Tuning, wait: Duration) -> std::result::Result<(ByteStream, Tuning), TuneError>;
}

/// What a scan with these settings should try.
pub(crate) fn plan_of(cfg: &Config) -> Result<Vec<Tuning>> {
    let sys = cfg.opt("system");
    if needs_transponders(sys) {
        return parse_transponders(sys, cfg.opt("transponders"), &Dish::of(cfg)?);
    }
    let bw: i64 = first_non_empty(&[cfg.opt("bandwidth"), "8"]).parse().unwrap_or(0);
    band_plan(sys, bw * 1_000_000).ok_or_else(|| Error::msg("unknown broadcast system"))
}

/// What a tuner is, and how its dish is connected if that needs saying.
pub(crate) fn with_dish(what: String, cfg: &Config) -> String {
    match dish::words(cfg) {
        "" => what,
        dish => format!("{what}, {dish}"),
    }
}

/// Whether a system is a satellite's.
pub(crate) fn is_satellite(system: &str) -> bool {
    matches!(system, "dvbs" | "dvbs2")
}

/// Refuses dish settings that can't be used, and transponders that name a satellite nobody listed, while the
/// person is still looking at the form.
pub(crate) fn check_dish(cfg: &Config) -> Result<()> {
    if is_satellite(cfg.opt("system")) && Dish::of(cfg)?.switched() && !cfg.opt("transponders").trim().is_empty() {
        plan_of(cfg)?;
    }
    Ok(())
}

/// A tuning's frequency in MHz (satellite ones are kept in kHz).
pub(crate) fn mhz(t: &Tuning) -> f64 {
    t.frequency as f64 / if is_satellite(&t.system) { 1e3 } else { 1e6 }
}

#[async_trait]
impl Source for Dvb {
    fn info(&self) -> Info {
        Info {
            driver: "dvb".into(),
            name: self.cfg.name.clone(),
            max_streams: 1,
            detail: with_dish(format!("/dev/dvb/adapter{}, {}", self.adapter, self.cfg.opt("system")), &self.cfg),
            ..Default::default()
        }
    }

    async fn channels(&self) -> Result<Vec<Channel>> {
        let text = self.cfg.opt("channelsConf");
        if text.trim().is_empty() {
            return Ok(Vec::new());
        }
        parse_channels_conf(self.cfg.opt("system"), text, &Dish::of(&self.cfg)?)
    }

    async fn scan(&self, _o: ScanOptions, progress: ProgressFn<'_>) -> Result<Vec<Channel>> {
        scan_plan(self, &self.plan()?, &Dish::of(&self.cfg)?, progress).await
    }

    async fn open(&self, ch: &Channel) -> Result<Stream> {
        open_program(self, ch).await
    }
}

/// Tries each frequency in the plan: lock, read what is there, move on.
pub(crate) async fn scan_plan(card: &impl Frontend, plan: &[Tuning], dish: &Dish, progress: ProgressFn<'_>) -> Result<Vec<Channel>> {
    let mut out: Vec<Channel> = Vec::new();
    for (i, want) in plan.iter().enumerate() {
        let mut message = format!("{:.1} MHz", mhz(want));
        if !want.input.is_empty() {
            message.push_str(&format!(", {}", dish.name_of(&want.input)));
        }
        progress(Progress { percent: (i * 100 / plan.len()) as i64, found: out.len() as i64, message });
        let (r, t) = match card.open_tuned(want, Duration::from_secs(3)).await {
            Ok(r) => r,
            Err(TuneError::NoLock(heard)) => {
                tracing::debug!(topic = "tuner", mhz = mhz(want), heard, "no signal on this frequency");
                continue;
            }
            Err(TuneError::Other(e)) => return Err(e),
        };
        for sv in scan_mux(r, Duration::from_secs(10)).await {
            if sv.radio && t.system == "atsc" {
                continue;
            }
            out.push(Channel {
                id: t.channel_id(sv.program),
                number: sv.number(&(out.len() + 1).to_string()),
                name: sv.name.clone(),
                group: sv.provider.clone(),
                hd: sv.hd,
                radio: sv.radio,
                encrypted: sv.encrypted.clone(),
                checked: true,
                program: sv.program as i64,
                locator: t.locator(sv.program as i64),
                ..Default::default()
            });
        }
    }
    progress(Progress { percent: 100, found: out.len() as i64, message: String::new() });
    Ok(out)
}

/// Tunes a kept channel and passes on its programme alone.
pub(crate) async fn open_program(card: &impl Frontend, ch: &Channel) -> Result<Stream> {
    if !ch.encrypted.is_empty() {
        return Err(Error::Encrypted(EncryptedError { channel: ch.name.clone(), why: ch.encrypted.clone() }));
    }
    let (t, prog) = parse_locator(&ch.locator)?;
    let (r, _) = match card.open_tuned(&t, Duration::from_secs(5)).await {
        Ok(r) => r,
        Err(TuneError::NoLock(heard)) => {
            let heard = if heard.is_empty() { heard } else { format!(" ({heard})") };
            return Err(Error::msg(format!("no signal on {:.1} MHz: {NO_LOCK}{heard}", mhz(&t))));
        }
        Err(TuneError::Other(e)) => return Err(e),
    };
    let mut st = guarded(r);
    if prog == 0 {
        return Ok(st);
    }
    let mut f = ProgramFilter::new(st.reader.take().expect("guarded"), prog as u16);
    if let Some(g) = st.guard.clone() {
        f = f.with_guard(g);
    }
    st.reader = Some(Box::pin(f));
    Ok(st)
}

/// Looks for DVB adapters on this machine.
pub async fn discover(_env: Env) -> Vec<Found> {
    #[cfg(target_os = "linux")]
    {
        linux::discover()
    }
    #[cfg(not(target_os = "linux"))]
    {
        Vec::new()
    }
}

#[cfg(target_os = "linux")]
mod linux {
    use std::fs::{File, OpenOptions};
    use std::io::Read;
    use std::os::unix::fs::OpenOptionsExt;

    use bytes::BytesMut;
    use tokio::io::unix::AsyncFd;

    use super::sys::{self, cmd, delivery as dsys, prop, val};
    use super::*;
    use crate::dish::{Feed, Gear, Step};

    /// A frontend and demux held open while the dvr is read.
    struct Held {
        dvr: AsyncFd<File>,
        _fe: File,
        _dmx: File,
    }

    /// A frontend as the dish hears it, and how many messages it has sent.
    struct Wire(File, usize);

    impl Gear for Wire {
        fn tone(&mut self, on: bool) -> Result<()> {
            sys::set_tone(&self.0, on).map_err(|e| refused("the 22 kHz tone", &e))
        }
        fn high_voltage(&mut self, high: bool) -> Result<()> {
            sys::set_voltage(&self.0, high).map_err(|e| refused("the dish's voltage", &e))
        }
        fn send(&mut self, message: &[u8]) -> Result<()> {
            sys::send_diseqc(&self.0, message).map_err(|e| refused("dish switch commands (DiSEqC)", &e))?;
            self.1 += 1;
            Ok(())
        }
        fn burst(&mut self, b: bool) -> Result<()> {
            match sys::send_burst(&self.0, b) {
                // After a DiSEqC message the burst is an extra, and some drivers don't have it.
                Err(e) if !unsupported(&e) => Err(refused("a tone burst", &e)),
                Err(e) if self.1 == 0 => Err(refused("a tone burst", &e)),
                _ => Ok(()),
            }
        }
    }

    fn unsupported(e: &std::io::Error) -> bool {
        e.kind() == std::io::ErrorKind::Unsupported || matches!(e.raw_os_error(), Some(libc::ENOTTY | libc::ENOSYS | libc::EOPNOTSUPP))
    }

    fn refused(what: &str, e: &std::io::Error) -> Error {
        if unsupported(e) {
            Error::msg(format!("this tuner's Linux driver can't send {what}, so the dish can't be switched with it"))
        } else {
            Error::msg(format!("the tuner couldn't send {what}: {e}"))
        }
    }

    /// Tells the dish something, off the async threads: the kernel holds each call until it is sent.
    async fn speak(fe: File, steps: Vec<Step>) -> Result<File> {
        tokio::task::spawn_blocking(move || {
            let mut wire = Wire(fe, 0);
            dish::tell(&steps, &mut wire)?;
            Ok(wire.0)
        })
        .await
        .map_err(|_| Error::msg("the tuner stopped"))?
    }

    /// Turns a tuning into properties. A satellite one comes with what the dish needs.
    fn tune_props(t: &Tuning, feed: Option<&Feed>) -> Result<Vec<sys::DtvProperty>> {
        let mut p = vec![prop(cmd::CLEAR, 0)];
        let f = t.frequency as u32;
        match t.system.as_str() {
            "atsc" => p.extend([prop(cmd::DELIVERY_SYSTEM, dsys::ATSC), prop(cmd::MODULATION, val::VSB_8), prop(cmd::FREQUENCY, f)]),
            "qam-us" => {
                p.extend([prop(cmd::DELIVERY_SYSTEM, dsys::DVBC_ANNEX_B), prop(cmd::MODULATION, val::QAM_AUTO), prop(cmd::FREQUENCY, f)])
            }
            "dvbt" | "dvbt2" => {
                let s = if t.system == "dvbt2" { dsys::DVBT2 } else { dsys::DVBT };
                p.extend([
                    prop(cmd::DELIVERY_SYSTEM, s),
                    prop(cmd::FREQUENCY, f),
                    prop(cmd::BANDWIDTH_HZ, t.bandwidth as u32),
                    prop(cmd::INVERSION, val::INVERSION_AUTO),
                ]);
            }
            "isdbt" => {
                p.extend([prop(cmd::DELIVERY_SYSTEM, dsys::ISDBT), prop(cmd::FREQUENCY, f), prop(cmd::BANDWIDTH_HZ, t.bandwidth as u32)])
            }
            "dvbc" => p.extend([
                prop(cmd::DELIVERY_SYSTEM, dsys::DVBC_ANNEX_A),
                prop(cmd::FREQUENCY, f),
                prop(cmd::SYMBOL_RATE, t.symbol_rate as u32),
                prop(cmd::MODULATION, val::QAM_AUTO),
                prop(cmd::INNER_FEC, val::FEC_AUTO),
            ]),
            "dvbs" | "dvbs2" => {
                let s = if t.system == "dvbs2" { dsys::DVBS2 } else { dsys::DVBS };
                let feed = feed.ok_or_else(|| Error::msg("bad tuning"))?;
                let v = if feed.high_voltage { val::VOLTAGE_18 } else { val::VOLTAGE_13 };
                let tone = if feed.tone { val::TONE_ON } else { val::TONE_OFF };
                p.extend([
                    prop(cmd::DELIVERY_SYSTEM, s),
                    prop(cmd::VOLTAGE, v),
                    prop(cmd::TONE, tone),
                    prop(cmd::FREQUENCY, feed.khz as u32),
                    prop(cmd::SYMBOL_RATE, t.symbol_rate as u32),
                    prop(cmd::INNER_FEC, val::FEC_AUTO),
                ]);
            }
            _ => return Err(Error::msg("unknown broadcast system")),
        }
        p.push(prop(cmd::TUNE, 0));
        Ok(p)
    }

    pub(super) async fn open_tuned(d: &Dvb, t: &Tuning, wait: Duration) -> std::result::Result<ByteStream, TuneError> {
        let dir = format!("/dev/dvb/adapter{}", d.adapter);
        let fe = match OpenOptions::new().read(true).write(true).open(format!("{dir}/frontend0")) {
            Ok(f) => f,
            Err(e) if e.kind() == std::io::ErrorKind::ResourceBusy => return Err(Error::Busy.into()),
            Err(e) => return Err(Error::msg(format!("the tuner could not be opened: {e}")).into()),
        };
        let feed = if is_satellite(&t.system) { Some(Dish::of(&d.cfg)?.feed(t)?) } else { None };
        let mut fe = fe;
        if let Some(f) = feed.as_ref().filter(|f| !f.steps.is_empty()) {
            fe = speak(fe, f.steps.clone()).await?;
            if let Some(aim) = &f.aim {
                tokio::time::sleep(dish::turning(&format!("dvb{}", d.adapter), aim)).await;
            }
        }
        let mut again = feed.as_ref().map(|f| f.again.clone()).filter(|s| !s.is_empty());
        let mut props = tune_props(t, feed.as_ref())?;
        sys::set_props(&fe, &mut props).map_err(|e| Error::msg(format!("the tuner refused the tuning: {e}")))?;
        let deadline = tokio::time::Instant::now() + wait;
        let repeat = tokio::time::Instant::now() + dish::patience();
        let mut locked = false;
        while tokio::time::Instant::now() < deadline {
            if sys::has_lock(&fe) {
                locked = true;
                break;
            }
            if tokio::time::Instant::now() >= repeat
                && let Some(steps) = again.take()
            {
                fe = speak(fe, steps).await?;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        if !locked {
            return Err(TuneError::NoLock(String::new()));
        }
        let dmx = OpenOptions::new().read(true).write(true).open(format!("{dir}/demux0")).map_err(Error::from)?;
        // A larger buffer: a busy machine should not drop packets.
        sys::set_demux_buffer(&dmx, 8 << 20);
        sys::start_all_pids(&dmx).map_err(Error::from)?;
        let dvr = OpenOptions::new().read(true).custom_flags(libc::O_NONBLOCK).open(format!("{dir}/dvr0")).map_err(Error::from)?;
        let held = Held { dvr: sys::async_fd(dvr).map_err(Error::from)?, _fe: fe, _dmx: dmx };
        // Packets in reads of 174 at most, handed on without copying; nothing runs while the card is silent.
        let s = futures_util::stream::unfold((held, BytesMut::new()), |(held, mut buf)| async move {
            loop {
                let mut guard = match held.dvr.readable().await {
                    Ok(g) => g,
                    Err(e) => return Some((Err(e), (held, buf))),
                };
                buf.resize(188 * 174, 0);
                match guard.try_io(|fd| fd.get_ref().read(&mut buf[..])) {
                    Ok(Ok(0)) => return None,
                    Ok(Ok(n)) => {
                        buf.truncate(n);
                        let out = buf.split().freeze();
                        return Some((Ok(out), (held, buf)));
                    }
                    Ok(Err(e)) => return Some((Err(e), (held, buf))),
                    Err(_would_block) => buf.clear(),
                }
            }
        });
        Ok(Box::pin(s))
    }

    pub(super) fn discover() -> Vec<Found> {
        let mut dirs: Vec<_> = std::fs::read_dir("/dev/dvb")
            .map(|d| {
                d.flatten()
                    .map(|e| e.path())
                    .filter(|p| p.file_name().is_some_and(|n| n.to_string_lossy().starts_with("adapter")))
                    .collect()
            })
            .unwrap_or_default();
        dirs.sort();
        let mut out = Vec::new();
        for dir in dirs {
            if !dir.join("frontend0").exists() {
                continue;
            }
            let n = dir.file_name().map(|n| n.to_string_lossy().trim_start_matches("adapter").to_string()).unwrap_or_default();
            out.push(Found {
                driver: "dvb".into(),
                name: format!("DVB adapter {n}"),
                detail: dir.to_string_lossy().into_owned(),
                options: [("adapter".to_string(), n)].into(),
            });
        }
        out
    }
}
