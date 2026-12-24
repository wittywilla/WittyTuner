// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 WittyWilla and contributors

//! Capture devices through FFmpeg: V4L2 on Linux (`v4l2`), DirectShow on Windows and AVFoundation on
//! macOS. They show one picture, so each is one channel. FFmpeg opens them; a device name never reaches a
//! shell.

use std::sync::LazyLock;
use std::time::Duration;

use async_trait::async_trait;
use regex::Regex;
use tokio::io::AsyncReadExt;

use crate::error::{Error, Result};
use crate::network::first_non_empty;
use crate::tuner::{Channel, Config, Driver, Env, Field, Found, Info, ProgressFn, ScanOptions, Source, Stream, goos, no_scan};

#[cfg(test)]
mod tests;

/// The drivers this module registers.
pub fn drivers() -> Vec<Driver> {
    vec![
        Driver::new(
            "dshow",
            "Windows capture card (DirectShow)",
            "untested",
            "Analogue capture cards, HDMI capture and USB video on Windows. HDMI that is protected by HDCP is not for capturing, and this makes no attempt to.",
            vec![
                Field::new("video", "Video device", "text").required().help("The name Windows gives it. Search finds these."),
                Field::new("audio", "Audio device", "text"),
                Field::new("crossbar", "Crossbar input", "number").help("Optional: which input of the card."),
                Field::new("interlaced", "The picture is interlaced", "toggle").default_value("1"),
            ],
            |c, e| {
                check_device_name(&[c.opt("video"), c.opt("audio")])?;
                Ok(Box::new(Capture { cfg: c, _env: e, driver: "dshow".into() }))
            },
        )
        .on(&["windows"]),
        Driver::new(
            "avfoundation",
            "macOS capture device (AVFoundation)",
            "untested",
            "Capture cards and USB video on macOS. HDMI that is protected by HDCP is not for capturing, and this makes no attempt to.",
            vec![
                Field::new("video", "Video device", "text").required().help("The name macOS gives it. Search finds these."),
                Field::new("audio", "Audio device", "text"),
                Field::new("framerate", "Frame rate", "number").default_value("30"),
            ],
            |c, e| {
                check_device_name(&[c.opt("video"), c.opt("audio")])?;
                Ok(Box::new(Capture { cfg: c, _env: e, driver: "avfoundation".into() }))
            },
        )
        .on(&["darwin"]),
    ]
}

/// Refuses what FFmpeg would read as something other than a device: an option, a chained input, or a
/// filter.
pub fn check_device_name(names: &[&str]) -> Result<()> {
    for n in names {
        if n.starts_with('-') || n.contains(['\r', '\n', '"']) || n.len() > 400 {
            return Err(Error::msg("that device name cannot be used"));
        }
    }
    Ok(())
}

/// How a device's raw picture and sound become MPEG-TS, with encoders every FFmpeg has. An interlaced
/// picture is deinterlaced here, so whoever plays it doesn't have to be told. No `-map`: with two inputs
/// (a picture and a sound device) FFmpeg takes one of each.
pub fn encode_args(interlaced: bool) -> Vec<String> {
    let mut v: Vec<&str> =
        vec!["-c:v", "mpeg2video", "-pix_fmt", "yuv420p", "-b:v", "12M", "-maxrate", "15M", "-bufsize", "4M", "-g", "15"];
    if interlaced {
        v.extend(["-vf", "yadif"]);
    }
    v.extend(["-c:a", "mp2", "-b:a", "192k"]);
    v.into_iter().map(String::from).collect()
}

/// A capture device: one picture, one channel.
pub struct Capture {
    cfg: Config,
    _env: Env,
    driver: String,
}

impl Capture {
    /// A device of the `dshow` or `avfoundation` driver.
    pub fn new(cfg: Config, env: Env, driver: &str) -> Self {
        Capture { cfg, _env: env, driver: driver.into() }
    }

    /// The FFmpeg input options that capture it.
    pub fn input(&self) -> Vec<String> {
        let o = |k: &str| self.cfg.opt(k);
        if self.driver == "dshow" {
            let mut v: Vec<String> = ["-f", "dshow", "-rtbufsize", "256M"].map(String::from).into();
            if !o("crossbar").is_empty() {
                v.extend(["-crossbar_video_input_pin_number".to_string(), o("crossbar").to_string()]);
            }
            let mut dev = format!("video={}", o("video"));
            if !o("audio").is_empty() {
                dev.push_str(&format!(":audio={}", o("audio")));
            }
            v.extend(["-i".to_string(), dev]);
            v
        } else {
            let mut dev = o("video").to_string();
            if !o("audio").is_empty() {
                dev.push(':');
                dev.push_str(o("audio"));
            }
            ["-f", "avfoundation", "-framerate", first_non_empty(&[o("framerate"), "30"]), "-i", &dev].map(String::from).to_vec()
        }
    }
}

#[async_trait]
impl Source for Capture {
    fn info(&self) -> Info {
        Info {
            driver: self.driver.clone(),
            name: self.cfg.name.clone(),
            max_streams: 1,
            detail: self.cfg.opt("video").into(),
            ..Default::default()
        }
    }

    async fn channels(&self) -> Result<Vec<Channel>> {
        Ok(vec![Channel {
            id: "capture".into(),
            number: "1".into(),
            name: first_non_empty(&[&self.cfg.name, self.cfg.opt("video")]).into(),
            checked: true,
            ..Default::default()
        }])
    }

    async fn scan(&self, _o: ScanOptions, progress: ProgressFn<'_>) -> Result<Vec<Channel>> {
        no_scan(self, progress).await
    }

    async fn open(&self, _ch: &Channel) -> Result<Stream> {
        check_device_name(&[self.cfg.opt("video"), self.cfg.opt("audio")])?;
        let interlaced = self.driver == "dshow" && crate::settings::on(self.cfg.opt("interlaced"));
        Ok(Stream { encode: encode_args(interlaced), ..Stream::from_input(self.input()) })
    }
}

// Quoted device names in FFmpeg's device listing.
static DSHOW_LINE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#""([^"]+)"\s*\((video|audio)\)"#).expect("a fixed pattern"));
static AVF_LINE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\[(\d+)\]\s+(.+)$").expect("a fixed pattern"));

/// Reads the output of `ffmpeg -list_devices true -f dshow`: (video, audio).
pub fn parse_dshow_devices(out: &str) -> (Vec<String>, Vec<String>) {
    let (mut video, mut audio) = (Vec::new(), Vec::new());
    let mut section = "";
    let mut last = String::new();
    for line in out.split('\n') {
        let line = line.trim_end_matches(['\r', ' ']);
        if line.contains("DirectShow video devices") {
            section = "video";
        } else if line.contains("DirectShow audio devices") {
            section = "audio";
        }
        if line.contains("Alternative name") {
            // FFmpeg splits `video=a:audio=b` at colons, so a device named with one is asked for by its other name.
            if let (Some(i), Some(j)) = (line.find('"'), line.rfind('"'))
                && j > i + 1
            {
                let other = &line[i + 1..j];
                for list in [&mut video, &mut audio] {
                    if list.last().is_some_and(|n: &String| n.contains(':') && last == *n) {
                        list.pop();
                        list.push(other.to_string());
                    }
                }
            }
            continue;
        }
        if let Some(m) = DSHOW_LINE.captures(line) {
            last = m[1].to_string();
            if &m[2] == "video" {
                video.push(m[1].to_string())
            } else {
                audio.push(m[1].to_string())
            }
            continue;
        }
        // Older FFmpeg lists names under headings.
        if let Some(i) = line.find('"')
            && !section.is_empty()
            && let Some(j) = line.rfind('"')
            && j > i
        {
            let name = line[i + 1..j].to_string();
            last.clone_from(&name);
            if section == "video" { video.push(name) } else { audio.push(name) }
        }
    }
    (video, audio)
}

/// Reads the output of `ffmpeg -f avfoundation -list_devices true`: (video, audio).
pub fn parse_avf_devices(out: &str) -> (Vec<String>, Vec<String>) {
    let (mut video, mut audio) = (Vec::new(), Vec::new());
    let mut section = "";
    for line in out.split('\n') {
        let line = line.trim_end_matches(['\r', ' ']);
        if line.contains("AVFoundation video devices") {
            section = "video";
            continue;
        } else if line.contains("AVFoundation audio devices") {
            section = "audio";
            continue;
        }
        if let Some(m) = AVF_LINE.captures(line) {
            // Skip the [AVFoundation indev @ 0x...] prefix: only the last bracket counts.
            // A colon separates picture from sound in `-i`, so such a device goes by its number.
            let name = if m[2].contains(':') { m[1].to_string() } else { m[2].to_string() };
            match section {
                "video" => video.push(name),
                "audio" => audio.push(name),
                _ => {}
            }
        }
    }
    (video, audio)
}

/// Looks for capture devices (Windows and macOS), by asking FFmpeg to list them.
pub async fn discover(env: Env) -> Vec<Found> {
    let Some(ffmpeg) = env.ffmpeg().map(str::to_string) else { return Vec::new() };
    let (driver, args): (&str, Vec<String>) = match goos() {
        "windows" => ("dshow", ["-hide_banner", "-list_devices", "true", "-f", "dshow", "-i", "dummy"].map(String::from).into()),
        "darwin" => ("avfoundation", ["-hide_banner", "-f", "avfoundation", "-list_devices", "true", "-i", ""].map(String::from).into()),
        _ => return Vec::new(),
    };
    let mut cmd = env.programs.command(&ffmpeg, &args);
    cmd.stdin(std::process::Stdio::null()).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::piped()).kill_on_drop(true);
    let Ok(mut child) = cmd.spawn() else { return Vec::new() };
    let mut text = String::new();
    if let Some(mut err) = child.stderr.take() {
        // FFmpeg reports an error here even when the listing worked: only what it printed counts.
        let mut buf = Vec::new();
        let _ = tokio::time::timeout(Duration::from_secs(8), err.read_to_end(&mut buf)).await;
        text = String::from_utf8_lossy(&buf).into_owned();
    }
    let _ = child.kill().await;
    let (video, audio) = if driver == "dshow" { parse_dshow_devices(&text) } else { parse_avf_devices(&text) };
    video
        .into_iter()
        .map(|v| {
            let mut f = Found { driver: driver.into(), name: v.clone(), options: [("video".to_string(), v)].into(), ..Default::default() };
            // Only the sound that goes by the picture's own name: never some other microphone.
            if let Some(a) = audio.iter().find(|a| a.contains(f.name.as_str())) {
                f.options.insert("audio".into(), a.clone());
                f.detail = format!("Sound from {a}");
            }
            f
        })
        .collect()
}

/// Reads a line of the analogue channel list: "name=frequency in MHz".
pub fn frequency_line(line: &str) -> Result<(String, f64)> {
    let Some((name, v)) = line.split_once('=') else {
        return Err(Error::msg(format!("{line:?} should look like Channel 5=77.25")));
    };
    match v.trim().parse::<f64>() {
        Ok(f) if f > 0.0 && f <= 3000.0 => Ok((name.trim().to_string(), f)),
        _ => Err(Error::msg(format!("could not read the frequency in {line:?}"))),
    }
}
