// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 WittyWilla and contributors

//! Port of TestCaptureParsing (tuner_test.go), and the bda row: listed as planned, never available.

use super::*;
use crate::tuner::drivers as all;

fn dev(driver: &str, o: &[(&str, &str)]) -> Capture {
    Capture::new(
        Config { options: o.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect(), ..Default::default() },
        Env::default(),
        driver,
    )
}

#[test]
fn capture_parsing() {
    let (v, a) = parse_dshow_devices(
        "[dshow @ 000001] \"USB Capture\" (video)\n[dshow @ 000001]   Alternative name \"@device_pnp_x\"\n[dshow @ 000001] \"Line In (USB)\" (audio)\n",
    );
    assert!(v == ["USB Capture"] && a == ["Line In (USB)"], "{v:?} {a:?}");
    let (v, a) = parse_dshow_devices(
        "[dshow @ 01] DirectShow video devices (some may be both video and audio devices)\n[dshow @ 01]  \"Old Card\"\n[dshow @ 01]     Alternative name \"@x\"\n[dshow @ 01] DirectShow audio devices\n[dshow @ 01]  \"Old Sound\"\n",
    );
    assert!(v == ["Old Card"] && a == ["Old Sound"], "old format: {v:?} {a:?}");
    let (v, a) = parse_avf_devices(
        "[AVFoundation indev @ 0x7f] AVFoundation video devices:\n[AVFoundation indev @ 0x7f] [0] FaceTime Camera\n[AVFoundation indev @ 0x7f] [1] USB Capture\n[AVFoundation indev @ 0x7f] AVFoundation audio devices:\n[AVFoundation indev @ 0x7f] [0] Built-in Mic\n",
    );
    assert!(v.len() == 2 && v[1] == "USB Capture" && a.len() == 1, "{v:?} {a:?}");
    assert!(
        check_device_name(&["-f lavfi"]).is_err() && check_device_name(&["a\nb"]).is_err() && check_device_name(&["a\"b"]).is_err(),
        "names that could be read as options must be refused"
    );
    let got = dev("dshow", &[("video", "USB Capture"), ("audio", "Line In")]).input().join(" ");
    assert!(got.contains("-i video=USB Capture:audio=Line In"), "{got}");
    let got = dev("avfoundation", &[("video", "USB"), ("audio", "Mic")]).input().join(" ");
    assert!(got.contains("-i USB:Mic"), "{got}");
}

#[tokio::test]
async fn a_capture_device_is_one_channel_and_checks_its_name_on_open() {
    let c = dev("avfoundation", &[("video", "USB Capture")]);
    let ch = c.channels().await.unwrap();
    assert!(ch.len() == 1 && ch[0].id == "capture" && ch[0].checked && ch[0].name == "USB Capture", "{ch:?}");
    assert!(c.open(&ch[0]).await.unwrap().input.contains(&"-framerate".to_string()));
    assert!(dev("dshow", &[("video", "-f lavfi")]).open(&ch[0]).await.is_err());
}

/// The Windows digital tuner driver is listed as planned and cannot be added.
#[test]
fn bda_is_planned_and_cannot_be_added() {
    let d = all(&Env::default()).into_iter().find(|d| d.id == "bda").expect("listed");
    assert!(d.planned && !d.available && d.status == "planned", "{d:?}");
    let e = crate::tuner::new_source("bda", Config::default(), Env::default()).err().expect("cannot be added").to_string();
    assert!(e.contains("not available"), "{e}");
}
