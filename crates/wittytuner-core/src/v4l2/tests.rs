// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 WittyWilla and contributors

//! Port of TestV4L2 (tuner_test.go).

use super::*;

fn card(o: &[(&str, &str)], name: &str) -> V4l2 {
    V4l2::new(Config { name: name.into(), options: o.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect() }, Env::default())
}

#[tokio::test]
async fn v4l2_channels_and_input() {
    assert!(frequency_line("nope").is_err(), "bad line");
    let v = card(
        &[("device", "/dev/video1"), ("audio", "hw:1,0"), ("standard", "ntsc"), ("channels", "Channel 5=77.25\nChannel 7=175.25")],
        "Card",
    );
    let ch = v.channels().await.unwrap();
    assert!(ch.len() == 2 && ch[1].name == "Channel 7" && ch[1].locator == "175.250", "{ch:?}");
    let got = v.input().join(" ");
    for want in ["-f v4l2", "-standard NTSC", "-i /dev/video1", "-f alsa", "-i hw:1,0"] {
        assert!(got.contains(want), "{got} lacks {want}");
    }
    let v = card(&[("device", "/dev/video0")], "");
    assert_eq!(v.channels().await.unwrap().len(), 1, "a capture input is one channel");
}

#[test]
fn v4l2_device_names_are_checked() {
    let mk = |dev: &str, audio: &str| {
        crate::tuner::new_source(
            "v4l2",
            Config {
                options: [("device".to_string(), dev.to_string()), ("audio".to_string(), audio.to_string())].into(),
                ..Default::default()
            },
            Env::default(),
        )
    };
    if cfg!(target_os = "linux") {
        assert!(mk("/dev/video0", "").is_ok());
        assert!(mk("/dev/video0/../x", "").is_err());
        assert!(mk("/etc/passwd", "").is_err());
        assert!(mk("/dev/video0", "-f lavfi").is_err());
        assert!(mk("/dev/video0", "file:'/tmp/x',raw").is_err(), "no ALSA plugin that touches files");
        assert!(mk("/dev/videox", "").is_err());
    } else {
        assert!(mk("/dev/video0", "").is_err(), "V4L2 is Linux only");
    }
}

#[tokio::test]
async fn a_capture_card_is_encoded_and_deinterlaced_as_set() {
    assert!(crate::capture::encode_args(true).join(" ").contains("-vf yadif"));
    let plain = crate::capture::encode_args(false).join(" ");
    assert!(plain.contains("-c:v mpeg2video") && !plain.contains("yadif") && !plain.contains("copy"));
}
