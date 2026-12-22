// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 WittyWilla and contributors

//! The guided setup asks two things the rest doesn't: what a source says before it is saved, and whether one
//! of its channels really plays. Both go through the same drivers and the same guard as everything else, so a
//! source added by hand meets the same checks as one a search found, and an encrypted channel is refused here
//! as it is everywhere. Doctor findings (the `channels` check) are here too.

use crate::{
    fail::{Fail, public_text},
    manager::{Manager, lock},
};
use futures_util::StreamExt;
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::io::AsyncWriteExt;
use witty::module::CheckResult;
use wittytuner_core::error::{ENCRYPTED_EXPLAIN, Error, refusal_message};

/// Where encrypted channels are explained: a page of this module.
pub const HELP_PAGE: &str = "/page/wittytuner-encrypted";

/// What a source said when asked for its channels, before it was saved.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CheckInfo {
    /// What it says it is.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub detail: String,
    /// Tuners in the device, or streams the provider allows.
    #[serde(skip_serializing_if = "is_zero")]
    pub max_streams: i64,
    /// Channels.
    pub channels: usize,
    /// Marked as protected by the source itself.
    pub encrypted: usize,
    /// A few names, so people can see it's the source they meant.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub sample: Vec<String>,
    /// It names guide data of its own.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub own_guide: bool,
}

fn is_zero(n: &i64) -> bool {
    *n == 0
}

/// Why a source didn't check out, in words for the page.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Problem {
    /// settings, unreachable, not-a-tuner, unreadable, empty, encrypted, busy, no-signal, no-picture or other.
    pub kind: String,
    /// What happened.
    pub message: String,
    /// What might help.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub hint: String,
    /// Where encrypted channels are explained.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub help_url: String,
}

fn problem(kind: &str, message: impl Into<String>, hint: &str) -> Problem {
    Problem { kind: kind.into(), message: message.into(), hint: hint.into(), help_url: String::new() }
}

/// The first letter capital, a full stop at the end.
pub fn sentence(s: &str) -> String {
    let s = s.trim();
    if s.is_empty() {
        return "It didn't work, and gave no reason.".into();
    }
    let mut c = s.chars();
    let first: String = c.next().map(|f| f.to_uppercase().collect()).unwrap_or_default();
    let mut out = first + c.as_str();
    if !out.ends_with('.') {
        out.push('.');
    }
    out
}

fn addressed(driver: &str) -> bool {
    matches!(driver, "network" | "satip" | "backend")
}

/// Turns a failed check into words for the page. What a connection said stays out: it names what's on the network.
pub fn check_problem(driver: &str, f: &Fail, settings: bool) -> Problem {
    let text = f.words();
    match f {
        Fail::Encrypted(_) => Problem { help_url: HELP_PAGE.into(), ..problem("encrypted", f.words(), "") },
        Fail::Busy => problem("busy", "Every tuner in this device is in use.", "Stop watching or recording on it, then try again."),
        _ if settings => problem("settings", sentence(&text), ""),
        Fail::Unreachable => match driver {
            d if addressed(d) => problem(
                "unreachable",
                "Nothing answered at that address.",
                "Check the address, that the device is switched on, and that it's on the same network as this server.",
            ),
            "xtream" => problem(
                "unreachable",
                "The provider's server didn't answer.",
                "Check the server address, including its port, and that this server can reach the internet.",
            ),
            "iptv" => problem(
                "unreachable",
                "The playlist's address didn't answer.",
                "Check the address, and that this server can reach the internet or the machine it's on.",
            ),
            _ => problem("unreachable", "It couldn't be reached.", "Check the address and that it's switched on."),
        },
        _ if addressed(driver) => problem(
            "not-a-tuner",
            format!("Something answered at that address, but not as this kind of device: {text}."),
            "Check the address is the device's own, and that you chose the right kind of device. A router or a computer's web page answers too, but isn't a tuner.",
        ),
        _ if driver == "xtream" => {
            problem("unreadable", sentence(&text), "Check the server address, user name and password your provider gave you.")
        }
        _ if driver == "iptv" || driver == "stream" => problem(
            "unreadable",
            sentence(&text),
            "Check the address or the file. A playlist is an M3U or M3U8 file: a web page about one isn't the playlist itself.",
        ),
        _ => problem("other", sentence(&text), ""),
    }
}

/// The channel a test tuned.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TestChannel {
    /// Its id.
    pub id: i64,
    /// Its number.
    pub number: String,
    /// Its name.
    pub name: String,
}

/// What tuning one channel for a few seconds showed.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct TestResult {
    /// It played.
    pub ok: bool,
    /// The channel tried.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub channel: Option<TestChannel>,
    /// Why it didn't.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub problem: Option<Problem>,
    /// Seconds to the first of the stream.
    pub seconds: f64,
    /// Such as "H.264, 1920x1080".
    #[serde(skip_serializing_if = "String::is_empty")]
    pub video: String,
    /// Such as "AAC, 2 channels".
    #[serde(skip_serializing_if = "String::is_empty")]
    pub audio: String,
    /// The guard watched enough of it to know it isn't encrypted.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub clear: bool,
}

const LISTEN: Duration = Duration::from_secs(8);
const MAX_KEPT: u64 = 4 << 20;
const PROBE_TIME: Duration = Duration::from_secs(15);

fn codec_name(c: &str) -> String {
    match c.to_lowercase().as_str() {
        "h264" => "H.264".into(),
        "hevc" => "HEVC".into(),
        "mpeg2video" => "MPEG-2".into(),
        "aac" => "AAC".into(),
        "ac3" => "Dolby Digital (AC-3)".into(),
        "eac3" => "Dolby Digital Plus".into(),
        "ac4" => "AC-4".into(),
        "mp2" => "MPEG audio".into(),
        "" => "unknown".into(),
        o => o.to_uppercase(),
    }
}

impl Manager {
    /// Makes a source from these settings and asks it for its channels, without keeping anything. A source
    /// that only finds channels by scanning answers with none, which isn't a fault.
    pub async fn check(&self, driver: &str, name: &str, options: &BTreeMap<String, String>) -> Result<CheckInfo, (Fail, bool)> {
        let name = if name.trim().is_empty() { "New source" } else { name.trim() };
        let s = self.make_source(driver, name, options).await.map_err(|f| (f, true))?;
        let list = s.channels().await.map_err(|e| (Fail::of(&e), false));
        let info = s.info();
        let _ = s.close().await;
        let list = list?;
        let mut out = CheckInfo {
            detail: public_text(&info.detail),
            max_streams: info.max_streams,
            channels: list.len(),
            own_guide: crate::manager::web_guide(&info.guide_url),
            ..Default::default()
        };
        for c in &list {
            if !c.encrypted.is_empty() {
                out.encrypted += 1;
            } else if out.sample.len() < 5 && !c.name.is_empty() {
                out.sample.push(c.name.clone());
            }
        }
        Ok(out)
    }

    /// Tunes one of a tuner's channels for a few seconds, as a viewer would, and says what arrived. Channel 0
    /// picks one: the first not known to be encrypted, TV before radio.
    pub async fn test_channel(self: &Arc<Self>, tuner: i64, channel: i64) -> Result<TestResult, Fail> {
        let rows = self.channel_rows(tuner)?;
        let pick = if channel != 0 {
            rows.iter().find(|c| c.view.id == channel).ok_or(Fail::NotFound)?
        } else {
            let enc = rows.iter().filter(|c| c.view.security == "encrypted").count();
            let tv = rows.iter().find(|c| c.view.security != "encrypted" && c.view.enabled && !c.view.radio);
            let radio = rows.iter().find(|c| c.view.security != "encrypted" && c.view.enabled && c.view.radio);
            match tv.or(radio) {
                Some(c) => c,
                None => {
                    let p = if enc > 0 {
                        problem("encrypted", "Every channel this source lists is encrypted, so none can be tried here.", ENCRYPTED_EXPLAIN)
                    } else {
                        problem("empty", "There are no channels to try yet.", "Read the channel list, or scan for channels, first.")
                    };
                    return Ok(TestResult { problem: Some(p), ..Default::default() });
                }
            }
        };
        let mut res = TestResult {
            channel: Some(TestChannel { id: pick.view.id, number: pick.view.number.clone(), name: pick.view.name.clone() }),
            ..Default::default()
        };
        let t0 = Instant::now();
        let mut o = match self.open_channel(pick.view.id, 0, 0).await {
            Ok(o) => o,
            Err(f) => {
                let mut p = check_problem(&pick.view.driver, &f, false);
                if matches!(p.kind.as_str(), "not-a-tuner" | "settings") {
                    p = problem("other", sentence(&f.words()), "");
                }
                res.problem = Some(p);
                return Ok(res);
            }
        };
        let Some(mut reader) = o.stream.reader.take() else {
            res.problem = Some(problem("other", "This channel can't be tried here.", ""));
            return Ok(res);
        };
        let tmp = std::env::temp_dir().join(format!("wittytuner-test-{}-{}.ts", std::process::id(), tuner));
        let mut file =
            tokio::fs::File::create(&tmp).await.map_err(|_| Fail::bad("there was nowhere to keep a few seconds of the stream"))?;
        let (mut got, mut first, mut err) = (0u64, None, None);
        let _ = tokio::time::timeout(LISTEN, async {
            while got < MAX_KEPT {
                match reader.next().await {
                    Some(Ok(b)) => {
                        first.get_or_insert_with(|| t0.elapsed());
                        got += b.len() as u64;
                        if file.write_all(&b).await.is_err() {
                            break;
                        }
                    }
                    Some(Err(e)) => {
                        err = Some(e);
                        break;
                    }
                    None => break,
                }
            }
        })
        .await;
        let _ = file.flush().await;
        drop(file);
        res.seconds = first.map_or(0.0, |d| d.as_secs_f64());
        if let Some(g) = &o.stream.guard {
            if let Some(e) = g.fatal() {
                let Fail::Encrypted(why) = Fail::of(&refusal_message(&pick.view.name, e)) else {
                    unreachable!("a stopped stream is a refusal")
                };
                self.note_stream(pick.view.id, &why);
                let _ = std::fs::remove_file(&tmp);
                res.problem = Some(Problem { help_url: HELP_PAGE.into(), ..problem("encrypted", Fail::Encrypted(why).words(), "") });
                return Ok(res);
            }
            res.clear = g.verified();
        }
        drop(reader);
        // A stream that comes through the gate is stopped there, and says so in its error.
        let locked = err.as_ref().and_then(|e| e.get_ref()).and_then(|e| e.downcast_ref::<Error>()).map(Fail::of);
        if let Some(f @ Fail::Encrypted(_)) = locked {
            let _ = std::fs::remove_file(&tmp);
            res.clear = false;
            res.problem = Some(Problem { help_url: HELP_PAGE.into(), ..problem("encrypted", f.words(), "") });
            return Ok(res);
        }
        if got == 0 {
            let msg = match &err {
                Some(e) => format!("The stream stopped before anything arrived: {}.", public_text(&e.to_string())),
                None => format!("The tuner answered, but sent nothing in {} seconds.", LISTEN.as_secs()),
            };
            res.problem = Some(problem("no-signal", msg, "The signal may be too weak. Check the aerial or cable, or try another channel."));
            let _ = std::fs::remove_file(&tmp);
            return Ok(res);
        }
        let ffprobe = lock(&self.cfg).tools.ffprobe.clone();
        if let Some(p) = ffprobe {
            match probe_file(&p, &tmp).await {
                Ok((v, a)) => {
                    res.video = v;
                    res.audio = a;
                }
                Err(timed_out) if timed_out => {
                    res.problem = Some(problem(
                        "unreachable",
                        "The channel didn't answer in time.",
                        "Something arrived, but it couldn't be examined in time. Try again.",
                    ));
                    let _ = std::fs::remove_file(&tmp);
                    return Ok(res);
                }
                Err(_) => {}
            }
            if res.video.is_empty() && res.audio.is_empty() && !pick.view.radio {
                res.problem = Some(problem(
                    "no-picture",
                    "Something arrived, but no picture or sound could be found in it.",
                    "The signal may be too weak, or the channel off the air. Try another channel.",
                ));
            }
        }
        let _ = std::fs::remove_file(&tmp);
        res.ok = res.problem.is_none();
        Ok(res)
    }

    /// The `channels` check: tuners whose channels failed their last health check.
    pub fn doctor(&self) -> CheckResult {
        let mut worst: Vec<String> = Vec::new();
        let mut all_failed = false;
        for t in self.tuners() {
            let Some(h) = self.health_of(t.id) else { continue };
            if h.done == 0 || h.failing == 0 {
                continue;
            }
            all_failed |= h.ok == 0;
            worst.push(format!("{} of {} channels from {} failed their health check", h.failing, h.done, t.name));
        }
        if worst.is_empty() {
            return CheckResult { ok: true, detail: None, fix: None };
        }
        CheckResult {
            ok: false,
            detail: Some(format!("{}{}", worst.join("; "), if all_failed { ". At least one tuner has no working channel" } else { "" })),
            fix: Some("Check the source's address and login, or whether your subscription has ended. Those channels won't play until the source answers again.".into()),
        }
    }
}

/// What FFprobe finds in a file: the picture and the sound, in a few words. `Err(true)` when it took too long.
async fn probe_file(ffprobe: &str, file: &std::path::Path) -> Result<(String, String), bool> {
    let mut cmd = tokio::process::Command::new(ffprobe);
    cmd.args(["-v", "error", "-hide_banner", "-i"]).arg(file).args(["-show_streams", "-of", "json"]).kill_on_drop(true);
    cmd.stdin(std::process::Stdio::null()).stderr(std::process::Stdio::null());
    let out = tokio::time::timeout(PROBE_TIME, cmd.output()).await.map_err(|_| true)?.map_err(|_| false)?;
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).map_err(|_| false)?;
    let streams = v.get("streams").and_then(|s| s.as_array()).cloned().unwrap_or_default();
    let of = |t: &str| streams.iter().find(|s| s.get("codec_type").and_then(|x| x.as_str()) == Some(t)).cloned();
    let video = of("video").map(|s| {
        let mut t = codec_name(s.get("codec_name").and_then(|x| x.as_str()).unwrap_or(""));
        let (w, h) = (s.get("width").and_then(|x| x.as_i64()).unwrap_or(0), s.get("height").and_then(|x| x.as_i64()).unwrap_or(0));
        if w > 0 && h > 0 {
            t += &format!(", {w}x{h}");
        }
        t
    });
    let audio = of("audio").map(|s| {
        let mut t = codec_name(s.get("codec_name").and_then(|x| x.as_str()).unwrap_or(""));
        let c = s.get("channels").and_then(|x| x.as_i64()).unwrap_or(0);
        if c > 0 {
            t += &format!(", {c} channels");
        }
        t
    });
    Ok((video.unwrap_or_default(), audio.unwrap_or_default()))
}
