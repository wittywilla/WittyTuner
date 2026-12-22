// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 WittyWilla and contributors

//! V4L2: analogue TV tuner and capture cards on Linux. FFmpeg captures; the tuner's frequency and input
//! are set directly (`dvb::sys`). Not yet tried with real hardware.

use async_trait::async_trait;

use crate::capture::frequency_line;
use crate::error::{Error, Result};
use crate::network::first_non_empty;
use crate::tuner::{Channel, Config, Driver, Env, Field, Found, Info, ProgressFn, ScanOptions, Source, Stream, no_scan};

#[cfg(test)]
mod tests;

/// The drivers this module registers.
pub fn drivers() -> Vec<Driver> {
    vec![
        Driver::new(
            "v4l2",
            "Analogue and capture cards (V4L2)",
            "untested",
            "Analogue TV tuners, composite, S-Video and HDMI capture on Linux. HDMI that is protected by HDCP is not for capturing, and this makes no attempt to. Not yet tried with a real card.",
            vec![
                Field::new("device", "Video device", "path").required().default_value("/dev/video0"),
                Field::new("audio", "ALSA audio device", "text").help("Such as hw:1,0. Optional."),
                Field::new("input", "Input number", "number").default_value("0"),
                Field::new("standard", "TV standard", "select").options(&["", "ntsc", "pal", "secam"]).help("Optional."),
                Field::new("channels", "Analogue channels", "textarea")
                    .help("Tuners only, one per line: name=frequency in MHz, such as Channel 5=77.25. Leave empty for a capture input."),
                Field::new("interlaced", "The picture is interlaced", "toggle").default_value("1"),
            ],
            |c, e| {
                let dev = c.opt("device");
                let rest = dev.strip_prefix("/dev/video");
                if rest.is_none_or(|r| r.is_empty() || r.len() > 4 || !r.bytes().all(|b| b.is_ascii_digit())) {
                    return Err(Error::msg("the video device looks like /dev/video0"));
                }
                if !alsa_name(c.opt("audio")) {
                    return Err(Error::msg("that audio device cannot be used"));
                }
                let lines = c.opt("channels").split('\n').map(str::trim).filter(|l| !l.is_empty());
                for (i, line) in lines.enumerate() {
                    if i >= MAX_CHANNELS {
                        return Err(Error::msg("that is more analogue channels than a card has"));
                    }
                    frequency_line(line)?;
                }
                Ok(Box::new(V4l2 { cfg: c, _env: e }))
            },
        )
        .on(&["linux"]),
    ]
}

/// The most analogue channels one card lists.
const MAX_CHANNELS: usize = 500;

/// An ALSA device as cards are named (`hw:1,0`, `plughw:CARD=Device,DEV=0`, `default`). Some ALSA devices
/// are plugins that read or write files, so nothing with a path or a quote in it is taken.
fn alsa_name(n: &str) -> bool {
    n.is_empty()
        || (n.len() <= 100
            && !n.starts_with('-')
            && !n.starts_with("file")
            && !n.starts_with("tee")
            && n.bytes().all(|b| b.is_ascii_alphanumeric() || b"_,:=.-".contains(&b)))
}

/// A V4L2 card.
pub struct V4l2 {
    cfg: Config,
    _env: Env,
}

impl V4l2 {
    /// A card with these settings.
    pub fn new(cfg: Config, env: Env) -> Self {
        V4l2 { cfg, _env: env }
    }

    /// The FFmpeg input options that capture it.
    pub fn input(&self) -> Vec<String> {
        let mut v: Vec<String> = ["-f", "v4l2", "-thread_queue_size", "1024"].map(String::from).into();
        let std = self.cfg.opt("standard");
        if !std.is_empty() {
            v.extend(["-standard".to_string(), std.to_uppercase()]);
        }
        v.extend(["-i".to_string(), self.cfg.opt("device").to_string()]);
        let a = self.cfg.opt("audio");
        if !a.is_empty() {
            v.extend(["-f", "alsa", "-thread_queue_size", "1024", "-i"].map(String::from));
            v.push(a.to_string());
        }
        v
    }
}

#[async_trait]
impl Source for V4l2 {
    fn info(&self) -> Info {
        Info {
            driver: "v4l2".into(),
            name: self.cfg.name.clone(),
            max_streams: 1,
            detail: self.cfg.opt("device").into(),
            ..Default::default()
        }
    }

    async fn channels(&self) -> Result<Vec<Channel>> {
        let text = self.cfg.opt("channels").trim();
        if text.is_empty() {
            return Ok(vec![Channel {
                id: "capture".into(),
                number: "1".into(),
                name: first_non_empty(&[&self.cfg.name, "Capture"]).into(),
                checked: true,
                ..Default::default()
            }]);
        }
        let mut out = Vec::new();
        for line in text.split('\n') {
            let line = line.trim();
            if line.is_empty() {
                continue;
            }
            let (name, f) = frequency_line(line)?;
            out.push(Channel {
                id: format!("{f:.3}"),
                number: (out.len() + 1).to_string(),
                name,
                locator: format!("{f:.3}"),
                checked: true,
                ..Default::default()
            });
        }
        Ok(out)
    }

    async fn scan(&self, _o: ScanOptions, progress: ProgressFn<'_>) -> Result<Vec<Channel>> {
        no_scan(self, progress).await
    }

    async fn open(&self, ch: &Channel) -> Result<Stream> {
        let input: i32 = first_non_empty(&[self.cfg.opt("input"), "0"]).parse().unwrap_or(0);
        let freq: f64 = ch.locator.parse().unwrap_or(0.0);
        let device = self.cfg.opt("device").to_string();
        tokio::task::spawn_blocking(move || set_v4l2(&device, input, freq))
            .await
            .map_err(Error::msg)?
            .map_err(|e| Error::msg(format!("the card could not be set up: {e}")))?;
        let interlaced = crate::settings::on(self.cfg.opt("interlaced"));
        Ok(Stream { encode: crate::capture::encode_args(interlaced), ..Stream::from_input(self.input()) })
    }
}

#[cfg(target_os = "linux")]
fn set_v4l2(device: &str, input: i32, mhz: f64) -> std::io::Result<()> {
    crate::dvb::sys::set_v4l2(device, input, mhz)
}

#[cfg(not(target_os = "linux"))]
fn set_v4l2(_device: &str, _input: i32, _mhz: f64) -> std::io::Result<()> {
    Err(std::io::Error::other("V4L2 is on Linux"))
}

/// Looks for V4L2 capture nodes on this machine.
pub async fn discover(_env: Env) -> Vec<Found> {
    #[cfg(target_os = "linux")]
    {
        let mut dirs: Vec<_> = std::fs::read_dir("/sys/class/video4linux")
            .map(|d| {
                d.flatten().map(|e| e.path()).filter(|p| p.file_name().is_some_and(|n| n.to_string_lossy().starts_with("video"))).collect()
            })
            .unwrap_or_default();
        dirs.sort();
        let mut out = Vec::new();
        for d in dirs {
            // Capture nodes only: index 0 of a device is its picture.
            if let Ok(idx) = std::fs::read_to_string(d.join("index"))
                && idx.trim() != "0"
            {
                continue;
            }
            let name = std::fs::read_to_string(d.join("name")).unwrap_or_default();
            let base = d.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
            let dev = format!("/dev/{base}");
            out.push(Found {
                driver: "v4l2".into(),
                name: first_non_empty(&[name.trim(), &dev]).to_string(),
                detail: dev.clone(),
                options: [("device".to_string(), dev)].into(),
            });
        }
        out
    }
    #[cfg(not(target_os = "linux"))]
    {
        Vec::new()
    }
}
