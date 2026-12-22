// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 WittyWilla and contributors

//! The satellite dish between a tuner card and the sky: which LNB, switch input, user band or motor position a
//! transponder needs, and the messages that ask for it. Everything here is worked out without a card, so it can
//! be tested anywhere; `dvb` and `bda` hand the steps to theirs.
//!
//! Switches and motors follow Eutelsat's DiSEqC Bus Functional Specification 4.2 and Positioner Application
//! Note 1.0; one cable for several receivers follows EN 50494 (Unicable) and EN 50607 (JESS).

use std::collections::HashMap;
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

use crate::dvb::Tuning;
use crate::error::{Error, Result};
use crate::tuner::{Config, Field};

#[cfg(test)]
mod tests;

/// The pause around each part of a DiSEqC message (at least 15 ms).
const GAP: Duration = Duration::from_millis(15);
/// How long a switch that has just been given power needs before it listens (at least 100 ms).
const POWER_UP: Duration = Duration::from_millis(100);
/// Between the raised voltage and a shared cable's message, and after it. The cable is everybody's, so short.
const SHARED_GAP: Duration = Duration::from_millis(10);
/// How long a dish motor is given when nobody knows how far it has to turn.
const UNKNOWN_TURN: Duration = Duration::from_secs(20);

/// The choices of the "how is the dish connected" setting, and what a person reads.
const SWITCHES: [(&str, &str); 9] = [
    ("none", "One dish, one satellite (no switch)"),
    ("burst", "Old two-way switch (tone burst A or B)"),
    ("switch4", "Switch with up to 4 inputs (DiSEqC 1.0)"),
    ("switch16", "Switch with up to 16 inputs (DiSEqC 1.1)"),
    ("switch64", "A 16-way switch with 4-way switches (DiSEqC 1.1 and 1.0)"),
    ("unicable", "One cable for several receivers (Unicable, EN 50494)"),
    ("jess", "One cable for several receivers (JESS or Unicable II, EN 50607)"),
    ("motor", "Dish motor with stored positions (DiSEqC 1.2)"),
    ("usals", "Dish motor that finds satellites itself (USALS)"),
];

/// The satellite settings both card drivers have.
pub fn fields() -> Vec<Field> {
    let ids: Vec<&str> = SWITCHES.iter().map(|s| s.0).collect();
    let names: Vec<&str> = SWITCHES.iter().map(|s| s.1).collect();
    vec![
        Field::new("lnbLow", "LNB low frequency (kHz)", "number").default_value("9750000").help("Satellite only."),
        Field::new("lnbHigh", "LNB high frequency (kHz)", "number").default_value("10600000").help("Satellite only."),
        Field::new("lnbSwitch", "LNB switch frequency (kHz)", "number").default_value("11700000").help("Satellite only."),
        Field::new("dishSwitch", "How the satellite dish is connected", "select")
            .default_value("none")
            .options(&ids)
            .labels(&names)
            .help("Satellite only. The switch, LNB or motor usually has its kind printed on it."),
        Field::new("dishInputs", "Which input holds which satellite", "textarea")
            .shown_unless("dishSwitch", "none")
            .example("1 19.2E")
            .help("One per line: the input (A is 1), then a name. Use either in the list above."),
        Field::new("userBand", "One shared cable: user band number", "number")
            .shown_unless("dishSwitch", "none")
            .example("1")
            .help("From 1, and different for each receiver. If the label starts at 0, add one."),
        Field::new("userBandFrequency", "One shared cable: user band frequency (MHz)", "number")
            .shown_unless("dishSwitch", "none")
            .example("1210")
            .help("Printed beside that number on the LNB or switch."),
        Field::new("userBandPin", "One shared cable: PIN", "number")
            .shown_unless("dishSwitch", "none")
            .help("Only if the user band is locked: 0 to 255. Empty for none."),
        Field::new("dishLatitude", "Where the dish is: latitude", "text")
            .shown_when("dishSwitch", "usals")
            .example("48.2")
            .help("In degrees, with a minus south of the equator. It stays on this server."),
        Field::new("dishLongitude", "Where the dish is: longitude", "text")
            .shown_when("dishSwitch", "usals")
            .example("16.4")
            .help("In degrees, with a minus west of Greenwich. It stays on this server."),
    ]
}

/// How a satellite tuner's dish is connected, for its page; "" when there is nothing to say.
pub fn words(cfg: &Config) -> &'static str {
    let id = cfg.opt("dishSwitch").trim();
    if !matches!(cfg.opt("system"), "dvbs" | "dvbs2") || id == "none" {
        return "";
    }
    SWITCHES.iter().find(|s| s.0 == id).map_or("", |s| s.1)
}

/// The LNB's low and high oscillators and where it switches between them, in kHz.
pub fn lnb_settings(cfg: &Config) -> (i64, i64, i64) {
    let num = |k: &str, def: i64| cfg.opt(k).parse::<i64>().ok().filter(|v| *v > 0).unwrap_or(def);
    (num("lnbLow", 9_750_000), num("lnbHigh", 10_600_000), num("lnbSwitch", 11_700_000))
}

/// What sits between the card and the LNBs.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Switch {
    None,
    Burst,
    Committed,
    Uncommitted,
    /// An uncommitted switch and a committed one, whichever comes first.
    Both,
    Unicable(Band),
    Jess(Band),
    /// A motor's stored positions.
    Stored,
    /// A motor that is told the angle: where the dish is, in degrees north and east.
    Angle {
        latitude: f64,
        longitude: f64,
    },
}

/// One receiver's place on a shared cable.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Band {
    /// As the messages count it, from 0.
    number: u8,
    mhz: i64,
    pin: Option<u8>,
}

/// One satellite the dish can receive.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Satellite {
    input: String,
    name: String,
}

/// How a tuner's dish is connected, as its settings say.
#[derive(Debug, Clone, PartialEq)]
pub struct Dish {
    switch: Switch,
    satellites: Vec<Satellite>,
    lnb: (i64, i64, i64),
}

/// One thing a card is told before it tunes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Step {
    /// The continuous 22 kHz tone, on or off.
    Tone(bool),
    /// 18 V (true) or 13 V.
    HighVoltage(bool),
    /// Say nothing for this long.
    Wait(Duration),
    /// A DiSEqC message.
    Send(Vec<u8>),
    /// The tone burst of old switches: B (true) or A.
    Burst(bool),
}

/// A motor's journey.
#[derive(Debug, Clone, PartialEq)]
pub struct Aim {
    input: String,
    /// Where the satellite stands, in degrees east, when it is known.
    degrees: Option<f64>,
}

/// What a card must be told for one transponder, and what it then tunes.
#[derive(Debug, Clone, PartialEq)]
pub struct Feed {
    /// The frequency on the cable, in kHz.
    pub khz: i64,
    /// 18 V (horizontal) or 13 V while it is received.
    pub high_voltage: bool,
    /// The 22 kHz tone while it is received.
    pub tone: bool,
    /// What to do first, in order. Empty without a switch.
    pub steps: Vec<Step>,
    /// What to say once more when no signal comes: on a shared cable two receivers can speak at once.
    pub again: Vec<Step>,
    /// Whether the cable is shared, so the frequency is the user band's.
    pub shared: bool,
    /// Where a motor has to turn the dish.
    pub aim: Option<Aim>,
}

/// The part of a card that talks to the dish.
pub trait Gear {
    /// Turns the continuous tone on or off.
    fn tone(&mut self, on: bool) -> Result<()>;
    /// Chooses 18 V (true) or 13 V.
    fn high_voltage(&mut self, high: bool) -> Result<()>;
    /// Sends a DiSEqC message.
    fn send(&mut self, message: &[u8]) -> Result<()>;
    /// Sends tone burst B (true) or A.
    fn burst(&mut self, b: bool) -> Result<()>;
    /// Says nothing for a while.
    fn wait(&mut self, time: Duration) {
        std::thread::sleep(time);
    }
}

/// Tells a card each step in turn. It blocks its thread while it waits.
pub fn tell(steps: &[Step], gear: &mut impl Gear) -> Result<()> {
    for s in steps {
        match s {
            Step::Tone(on) => gear.tone(*on)?,
            Step::HighVoltage(high) => gear.high_voltage(*high)?,
            Step::Wait(t) => gear.wait(*t),
            Step::Send(m) => gear.send(m)?,
            Step::Burst(b) => gear.burst(*b)?,
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------------------------------------
// The messages
// ---------------------------------------------------------------------------------------------------------

/// The two bits every switch message ends with: horizontal, and the high band.
fn signal_bits(horizontal: bool, high_band: bool) -> u8 {
    (u8::from(horizontal) << 1) | u8::from(high_band)
}

/// Write to port group 0: a 1.0 switch's input, from 0 to 3.
fn committed(input: u8, horizontal: bool, high_band: bool) -> Vec<u8> {
    vec![0xE0, 0x10, 0x38, 0xF0 | ((input & 3) << 2) | signal_bits(horizontal, high_band)]
}

/// Write to port group 1: a 1.1 switch's input, from 0 to 15.
fn uncommitted(input: u8) -> Vec<u8> {
    vec![0xE0, 0x10, 0x39, 0xF0 | (input & 15)]
}

/// The same message marked as a repeat.
fn repeated(mut m: Vec<u8>) -> Vec<u8> {
    m[0] = 0xE1;
    m
}

/// Drive the motor to a stored position.
fn goto_stored(position: u8) -> Vec<u8> {
    vec![0xE0, 0x31, 0x6B, position]
}

/// Drive the motor to an angle in tenths of a degree from its middle, east (as seen north of the equator)
/// counting as positive. The fraction is coded as the application note's table 2 says.
fn goto_angle(tenths: i64) -> Vec<u8> {
    const FRACTION: [u8; 10] = [0x0, 0x2, 0x3, 0x5, 0x6, 0x8, 0xA, 0xB, 0xD, 0xE];
    let (way, size) = (if tenths > 0 { 0xE0 } else { 0xD0 }, tenths.unsigned_abs());
    let (whole, part) = ((size / 10).min(255) as u8, (size % 10) as usize);
    vec![0xE0, 0x31, 0x6E, way | (whole >> 4), (whole << 4) | FRACTION[part]]
}

/// How far a motor turns from its middle for a satellite, in tenths of a degree (see `goto_angle`), or `None`
/// when the satellite is below the horizon.
fn motor_angle(latitude: f64, longitude: f64, satellite: f64) -> Option<i64> {
    /// The Earth's radius over that of the satellites' orbit.
    const RATIO: f64 = 6378.0 / 42164.0;
    let (away, lat) = ((satellite - longitude).to_radians(), latitude.to_radians());
    if away.cos() * lat.cos() <= RATIO {
        return None;
    }
    let turn = away.sin().atan2(away.cos() - lat.cos() * RATIO).to_degrees();
    // South of the equator the dish looks north, and the motor turns the other way round.
    Some(((if latitude < 0.0 { -turn } else { turn }) * 10.0).round() as i64)
}

/// EN 50494's channel change: the message and the frequency on the cable in kHz. `lnb_khz` is what the LNB
/// would have given.
fn unicable(band: Band, second_dish: bool, horizontal: bool, high_band: bool, lnb_khz: i64) -> Option<(Vec<u8>, i64)> {
    // The LNB tunes in steps of 4 MHz: the nearest one is asked for, and the card makes up the rest.
    let t = (lnb_khz + band.mhz * 1000 + 2000).div_euclid(4000) - 350;
    if !(1..1024).contains(&t) {
        return None;
    }
    let bits = (band.number << 5) | (u8::from(second_dish) << 4) | (signal_bits(horizontal, high_band) << 2) | (t >> 8) as u8;
    let mut m = vec![0xE0, 0x10, if band.pin.is_some() { 0x5C } else { 0x5A }, bits, (t & 0xFF) as u8];
    m.extend(band.pin);
    Some((m, (t + 350) * 4000 - lnb_khz))
}

/// EN 50607's channel change, as `unicable`. The steps are of 1 MHz.
fn jess(band: Band, input: u8, horizontal: bool, high_band: bool, lnb_khz: i64) -> Option<(Vec<u8>, i64)> {
    let t = (lnb_khz + 500).div_euclid(1000) - 100;
    if !(1..2048).contains(&t) {
        return None;
    }
    let mut m = vec![
        if band.pin.is_some() { 0x71 } else { 0x70 },
        (band.number << 3) | (t >> 8) as u8,
        (t & 0xFF) as u8,
        ((input & 63) << 2) | signal_bits(horizontal, high_band),
    ];
    m.extend(band.pin);
    Some((m, band.mhz * 1000))
}

// ---------------------------------------------------------------------------------------------------------
// The settings
// ---------------------------------------------------------------------------------------------------------

/// Reads a place in the sky, such as 19.2E or 0.8W, as degrees east.
fn orbital(s: &str) -> Option<f64> {
    let s = s.trim().to_ascii_uppercase().replace('°', "");
    let (number, sign) = s.strip_suffix('E').map(|n| (n, 1.0)).or_else(|| s.strip_suffix('W').map(|n| (n, -1.0)))?;
    let number = number.trim();
    if number.is_empty() || !number.bytes().all(|b| b.is_ascii_digit() || b == b'.') {
        return None;
    }
    number.parse::<f64>().ok().filter(|v| *v <= 180.0).map(|v| v * sign)
}

/// An input counted from 1, or a letter as switches have them.
fn numbered(s: &str, most: u8) -> Option<u8> {
    let n = match s.as_bytes() {
        [l @ (b'a'..=b'd' | b'A'..=b'D')] => l.to_ascii_uppercase() - b'A' + 1,
        b if !b.is_empty() && b.iter().all(u8::is_ascii_digit) => s.parse().ok()?,
        _ => return None,
    };
    (1..=most).contains(&n).then_some(n)
}

impl Switch {
    /// How many numbered inputs there are.
    fn inputs(&self) -> u8 {
        match self {
            Switch::None => 1,
            Switch::Burst | Switch::Unicable(_) => 2,
            Switch::Committed => 4,
            Switch::Uncommitted => 16,
            Switch::Jess(_) => 64,
            Switch::Stored => 255,
            Switch::Both | Switch::Angle { .. } => 0,
        }
    }

    /// An input as it is kept with a channel, or `None` when there is no such input.
    fn input(&self, s: &str) -> Option<String> {
        match self {
            Switch::Both => {
                let (far, near) = s.split_once('.')?;
                Some(format!("{}.{}", numbered(far, 16)?, numbered(near, 4)?))
            }
            Switch::Angle { .. } => {
                let d = orbital(s)?;
                Some(format!("{}{}", d.abs(), if d < 0.0 { "W" } else { "E" }))
            }
            _ => numbered(s, self.inputs()).map(|n| n.to_string()),
        }
    }

    /// What may be written as an input, for a refusal.
    fn takes(&self) -> String {
        match self {
            Switch::Both => {
                "write both inputs with a dot between: the 16-way switch's (1 to 16), then the 4-way switch's (1 to 4), such as 5.2".into()
            }
            Switch::Angle { .. } => "write the satellite's place in the sky, such as 19.2E or 0.8W".into(),
            Switch::Stored => "the motor's stored positions are numbered 1 to 255".into(),
            _ => format!("this kind of connection has inputs 1 to {}", self.inputs()),
        }
    }
}

fn degrees(cfg: &Config, key: &str, what: &str, most: f64) -> Result<f64> {
    let v = cfg.opt(key).trim().replace(',', ".");
    if v.is_empty() {
        return Err(Error::msg(format!("a USALS motor needs to know where the dish is: fill in its {what}")));
    }
    v.parse::<f64>()
        .ok()
        .filter(|d| d.abs() <= most)
        .ok_or_else(|| Error::msg(format!("the {what} is in degrees, from -{most} to {most}, such as 16.4")))
}

fn band(cfg: &Config, most: u8) -> Result<Band> {
    let number = cfg.opt("userBand").trim();
    if number.is_empty() {
        return Err(Error::msg("one cable for several receivers needs a user band number: each receiver has its own"));
    }
    let number = number
        .parse::<u8>()
        .ok()
        .filter(|n| (1..=most).contains(n))
        .ok_or_else(|| Error::msg(format!("the user band number is from 1 to {most} with this kind of cable sharing")))?;
    let mhz = cfg.opt("userBandFrequency").trim();
    if mhz.is_empty() {
        return Err(Error::msg("fill in the user band's frequency in MHz: it is printed beside its number on the LNB or switch"));
    }
    let mhz = mhz
        .parse::<i64>()
        .ok()
        .filter(|f| (950..=2150).contains(f))
        .ok_or_else(|| Error::msg("the user band's frequency is in MHz, from 950 to 2150, such as 1210"))?;
    let pin = match cfg.opt("userBandPin").trim() {
        "" => None,
        p => Some(p.parse::<u8>().map_err(|_| Error::msg("the user band PIN is a number from 0 to 255, or empty for none"))?),
    };
    Ok(Band { number: number - 1, mhz, pin })
}

impl Dish {
    /// Reads the settings, saying in words what can't be used.
    pub fn of(cfg: &Config) -> Result<Dish> {
        let switch = match cfg.opt("dishSwitch").trim() {
            "" | "none" => Switch::None,
            "burst" => Switch::Burst,
            "switch4" => Switch::Committed,
            "switch16" => Switch::Uncommitted,
            "switch64" => Switch::Both,
            "unicable" => Switch::Unicable(band(cfg, 8)?),
            "jess" => Switch::Jess(band(cfg, 32)?),
            "motor" => Switch::Stored,
            "usals" => Switch::Angle {
                latitude: degrees(cfg, "dishLatitude", "latitude", 81.0)?,
                longitude: degrees(cfg, "dishLongitude", "longitude", 180.0)?,
            },
            _ => return Err(Error::msg("choose how the satellite dish is connected from the list")),
        };
        let mut dish = Dish { switch, satellites: Vec::new(), lnb: lnb_settings(cfg) };
        if switch != Switch::None {
            for line in cfg.opt("dishInputs").lines().map(str::trim).filter(|l| !l.is_empty() && !l.starts_with('#')) {
                dish.add(line)?;
            }
        }
        Ok(dish)
    }

    fn add(&mut self, line: &str) -> Result<()> {
        let (first, rest) = line.split_once(char::is_whitespace).unwrap_or((line, ""));
        let input = self
            .switch
            .input(first.trim_end_matches([':', '=']))
            .ok_or_else(|| Error::msg(format!("there is no input {first:?} for a satellite in {line:?}: {}", self.switch.takes())))?;
        let name = rest.trim().trim_start_matches([':', '=']).trim();
        if name.chars().count() > 40 {
            return Err(Error::msg(format!("the satellite name in {line:?} is too long: 40 characters at most")));
        }
        if self.satellites.iter().any(|s| s.input == input) {
            return Err(Error::msg(format!("input {input} is listed twice: each input holds one satellite")));
        }
        if !name.is_empty() {
            if self.satellites.iter().any(|s| s.name.eq_ignore_ascii_case(name)) {
                return Err(Error::msg(format!("two inputs are called {name:?}: give each satellite its own name")));
            }
            if self.switch.input(name).is_some_and(|other| other != input) {
                return Err(Error::msg(format!("the name {name:?} for input {input} reads as another input: choose a different name")));
            }
        }
        self.satellites.push(Satellite { input, name: name.into() });
        Ok(())
    }

    /// Whether channels have to say which input they are on.
    pub fn switched(&self) -> bool {
        self.switch != Switch::None
    }

    /// The input a transponder line names, by its number or the satellite's name. A line that names none is on
    /// the only satellite there is. Without a switch the answer is always "".
    pub fn choose(&self, named: &str) -> Result<String> {
        let named = named.trim();
        if !self.switched() {
            return Ok(String::new());
        }
        if named.is_empty() {
            return match (self.satellites.as_slice(), &self.switch) {
                ([one], _) => Ok(one.input.clone()),
                ([], Switch::Both) => Ok("1.1".into()),
                ([], Switch::Angle { .. }) => Err(Error::msg("say which satellite it is on, such as 19.2E, at the end of the line")),
                ([], _) => Ok("1".into()),
                _ => Err(Error::msg("several satellites are listed: end the line with the input or the satellite's name")),
            };
        }
        if let Some(s) = self.satellites.iter().find(|s| s.name.eq_ignore_ascii_case(named)) {
            return Ok(s.input.clone());
        }
        self.switch
            .input(named)
            .ok_or_else(|| Error::msg(format!("no satellite is called {named:?} in the list of inputs, and {}", self.switch.takes())))
    }

    /// What people call an input: the satellite's name if it has one.
    pub fn name_of(&self, input: &str) -> String {
        if input.is_empty() {
            return String::new();
        }
        match self.satellites.iter().find(|s| s.input == input && !s.name.is_empty()) {
            Some(s) => s.name.clone(),
            None if matches!(self.switch, Switch::Angle { .. }) => input.into(),
            None => format!("input {input}"),
        }
    }

    /// What to tell a card for a transponder.
    pub fn feed(&self, t: &Tuning) -> Result<Feed> {
        let (low, high, split) = self.lnb;
        let high_band = t.frequency >= split;
        let horizontal = t.pol == "h";
        let khz = t.frequency - if high_band { high } else { low };
        let plain = Feed { khz, high_voltage: horizontal, tone: high_band, steps: Vec::new(), again: Vec::new(), shared: false, aim: None };
        // Channels found before there was a switch are on its first input.
        let input = match (&self.switch, t.input.as_str()) {
            (Switch::None, i) => i,
            (Switch::Angle { .. }, "") => {
                return Err(Error::msg(
                    "this channel was found before the dish had a motor, so nobody knows which satellite it is on: scan again",
                ));
            }
            (Switch::Both, "") => "1.1",
            (_, "") => "1",
            (_, i) => i,
        };
        if !self.switched() {
            return match input {
                "" | "1" => Ok(plain),
                other => Err(Error::msg(format!(
                    "this channel was found on dish input {other}, but the tuner is now set to have no switch: change how the dish is connected, or scan again"
                ))),
            };
        }
        let known = self.switch.input(input).filter(|i| i == input).ok_or_else(|| {
            Error::msg(format!(
                "this channel was found on dish input {input:?}, which the way the dish is now connected doesn't have: scan again ({})",
                self.switch.takes()
            ))
        })?;
        // The messages count from 0.
        let number = known.parse::<u8>().unwrap_or(1).saturating_sub(1);
        let mut steps = vec![Step::Tone(false), Step::HighVoltage(horizontal), Step::Wait(POWER_UP)];
        let mut aim = None;
        match self.switch {
            Switch::None => {}
            Switch::Burst => steps.push(Step::Burst(number == 1)),
            // The burst after the message is for an old switch behind or instead of a 1.0 one.
            Switch::Committed => {
                steps.extend([Step::Send(committed(number, horizontal, high_band)), Step::Wait(GAP), Step::Burst(number & 1 == 1)]);
            }
            Switch::Uncommitted => steps.push(Step::Send(uncommitted(number))),
            Switch::Both => {
                // Either switch can be the nearer one, and the farther hears nothing until the nearer lets it.
                let (a, b) = known.split_once('.').unwrap_or(("1", "1"));
                let n = |s: &str| s.parse::<u8>().unwrap_or(1).saturating_sub(1);
                let (first, second) = (uncommitted(n(a)), committed(n(b), horizontal, high_band));
                steps.extend([
                    Step::Send(first.clone()),
                    Step::Wait(POWER_UP),
                    Step::Send(second.clone()),
                    Step::Wait(POWER_UP),
                    Step::Send(repeated(first)),
                    Step::Wait(POWER_UP),
                    Step::Send(repeated(second)),
                ]);
            }
            Switch::Unicable(b) | Switch::Jess(b) => {
                let asked = if matches!(self.switch, Switch::Jess(_)) {
                    jess(b, number, horizontal, high_band, khz.abs())
                } else {
                    unicable(b, number == 1, horizontal, high_band, khz.abs())
                };
                let (message, khz) = asked.ok_or_else(|| {
                    Error::msg("that transponder's frequency can't be asked for over one cable: check it, and the LNB frequencies")
                })?;
                // Between messages every receiver keeps the cable at 13 V without a tone, or nobody else could speak.
                let again = vec![
                    Step::HighVoltage(true),
                    Step::Wait(SHARED_GAP),
                    Step::Send(message),
                    Step::Wait(SHARED_GAP),
                    Step::HighVoltage(false),
                ];
                let mut steps = vec![Step::Tone(false), Step::HighVoltage(false), Step::Wait(POWER_UP)];
                steps.extend(again.iter().cloned());
                return Ok(Feed { khz, high_voltage: false, tone: false, steps, again, shared: true, aim: None });
            }
            Switch::Stored => {
                steps.push(Step::Send(goto_stored(number.saturating_add(1))));
                aim = Some(Aim { degrees: orbital(&self.name_of(&known)), input: known });
            }
            Switch::Angle { latitude, longitude } => {
                let place = orbital(&known).unwrap_or_default();
                let angle = motor_angle(latitude, longitude, place)
                    .ok_or_else(|| Error::msg(format!("the satellite at {known} is below the horizon where the dish is")))?;
                steps.push(Step::Send(goto_angle(angle)));
                aim = Some(Aim { input: known, degrees: Some(place) });
            }
        }
        steps.extend([Step::Wait(GAP), Step::Tone(high_band)]);
        Ok(Feed { steps, aim, ..plain })
    }
}

/// How long a motor needs from one place to another, on the slow side of what they do.
fn turn_time(from: Option<f64>, to: Option<f64>) -> Duration {
    match (from, to) {
        // The motor turns a little farther than the satellites are apart, at about 1.5 degrees a second.
        (Some(a), Some(b)) => Duration::from_secs_f64(((a - b).abs() * 1.2 / 1.5 + 2.0).min(75.0)),
        _ => UNKNOWN_TURN,
    }
}

/// Where each card's dish was last sent, and when it gets there.
static AIMED: LazyLock<Mutex<HashMap<String, (Aim, Instant)>>> = LazyLock::new(Mutex::default);

/// Notes where a card's motor has just been sent, and says how long to wait before it is there: a transponder
/// looked for on the way could be another satellite's. Asking again on the way waits only for the rest of it.
pub fn turning(card: &str, aim: &Aim) -> Duration {
    turning_at(card, aim, Instant::now())
}

fn turning_at(card: &str, aim: &Aim, now: Instant) -> Duration {
    let mut all = AIMED.lock().unwrap_or_else(|e| e.into_inner());
    let there = match all.get(card) {
        Some((last, there)) if last.input == aim.input => *there,
        // It may still be on its way somewhere else, so what is left of that is added.
        Some((last, there)) => now + turn_time(last.degrees, aim.degrees) + there.saturating_duration_since(now),
        None => now + UNKNOWN_TURN,
    };
    all.insert(card.into(), (aim.clone(), there));
    there.saturating_duration_since(now)
}

/// How long to wait before a shared cable's message is said once more: not the same for everyone, so two
/// receivers that spoke at once don't do so again.
pub fn patience() -> Duration {
    Duration::from_millis(900 + u64::from(getrandom::u32().unwrap_or(0) % 400))
}
